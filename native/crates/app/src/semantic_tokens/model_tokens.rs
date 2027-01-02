//! sparseMultilineTokens.ts and the semantic part of tokenizationTextModelPart.ts: the semantic tokens a text model
//! keeps, moved by its edits.

use super::TokenStyle;
use crate::editor::edit_batch::{EditBatch, shifted};
use crate::editor::{ContentChange, Position};

/// A styled token: 0-based line, UTF-16 columns.
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticToken {
    pub line: usize,
    pub start: u32,
    pub end: u32,
    pub style: TokenStyle,
}

/// `tokenization.setSemanticTokens` and `hasCompleteSemanticTokens` of one model.
#[derive(Debug, Default)]
pub struct ModelSemanticTokens {
    /// Sorted by line, then start.
    pub tokens: Vec<SemanticToken>,
    pub complete: bool,
    /// The changes since the model's document request went out (`_fetchDocumentSemanticTokensNow`'s content
    /// change listener); `None` while no request runs.
    pub pending_changes: Option<Vec<ContentChange>>,
}

impl ModelSemanticTokens {
    pub fn set(&mut self, tokens: Vec<SemanticToken>, complete: bool) {
        self.tokens = tokens;
        self.complete = complete;
    }

    /// `acceptEdit` of the model's content changes, each in the text the ones before it left.
    pub fn accept_edits(&mut self, changes: &[ContentChange]) {
        apply_content_changes(&mut self.tokens, changes);
        if let Some(pending) = &mut self.pending_changes {
            pending.extend_from_slice(changes);
        }
    }
}

/// `SparseMultilineTokens.acceptEdit` of each change: the delete, then the insert, on 0-based lines and UTF-16 columns.
pub fn apply_content_changes(tokens: &mut Vec<SemanticToken>, changes: &[ContentChange]) {
    if tokens.is_empty() {
        return;
    }
    for batch in EditBatch::split(changes.iter().map(replaced_range)) {
        tokens.retain_mut(|token| {
            let range = [token.start, token.end].map(|column| Position::new(token.line, column as usize));
            let moved = batch.track_range(range, |mut range, edit| {
                if edit.start != edit.end {
                    range = accept_delete_range(range, edit.start, edit.end)?;
                }
                if edit.start != edit.new_end {
                    let one_word_character = matches!(changes[edit.index].text.as_bytes(), [c] if c.is_ascii_alphanumeric());
                    range = accept_insert_text(range, edit.start, edit.new_end, one_word_character);
                }
                Some(range)
            });
            let Some([start, end]) = moved else { return false };
            (token.line, token.start, token.end) = (start.line, start.column as u32, end.column as u32);
            true
        });
    }
}

/// Where a change starts and ends, and where its text ends.
fn replaced_range(change: &ContentChange) -> (Position, Position, Position) {
    let start = Position::new(change.start_line - 1, change.start_column - 1);
    let text = change.text.replace("\r\n", "\n").replace('\r', "\n");
    let new_end = match text.rsplit_once('\n') {
        Some((before, last)) => Position::new(start.line + before.matches('\n').count() + 1, last.encode_utf16().count()),
        None => Position::new(start.line, start.column + text.encode_utf16().count()),
    };
    (start, Position::new(change.end_line - 1, change.end_column - 1), new_end)
}

/// `SparseMultilineTokensStorage.acceptDeleteRange` of one token; `None` when nothing of it is left.
fn accept_delete_range([token_start, token_end]: [Position; 2], start: Position, end: Position) -> Option<[Position; 2]> {
    if token_end <= start {
        return Some([token_start, token_end]);
    }
    if token_start >= end {
        return Some([shifted(token_start, end, start), shifted(token_end, end, start)]);
    }
    let ends_after = token_end.line == end.line && token_end > end;
    let new_end = if ends_after { shifted(token_end, end, start) } else { start };
    (ends_after || token_start < start).then_some([token_start.min(start), new_end])
}

/// `SparseMultilineTokensStorage.acceptInsertText` of one token: it grows by one typed word character at its edges.
fn accept_insert_text([token_start, token_end]: [Position; 2], start: Position, new_end: Position, one_word_character: bool) -> [Position; 2] {
    if token_end <= start {
        let grown = usize::from(token_end == start && one_word_character);
        return [token_start, Position::new(token_end.line, token_end.column + grown)];
    }
    if token_start < start {
        return [token_start, if new_end.line == start.line { shifted(token_end, start, new_end) } else { start }];
    }
    if token_start == start && one_word_character {
        return [token_start, token_end];
    }
    [shifted(token_start, start, new_end), shifted(token_end, start, new_end)]
}
