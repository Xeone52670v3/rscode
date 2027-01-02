//! Edits applied as a batch against the same edits applied one by one, each moving every tracked item.

use std::sync::Arc;

use super::super::decoration_types::{Stickiness, TextDecoration};
use super::super::folding::{FoldRange, FoldSource, FoldingRegions, tracked};
use super::super::injected_text::{InjectedText, InjectionOwner, WrapWidth};
use super::super::marker_decorations::MarkerDecoration;
use super::super::word_wrap::{BREAK_AFTER, BREAK_BEFORE, Segment, WrapOptions, WrappingIndent};
use super::tests::editor;
use super::*;
use crate::markers::Marker;
use crate::semantic_tokens::{SemanticToken, TokenStyle};

const REASON: EditReason = EditReason::Unknown("test");
const STICKINESS: [Stickiness; 4] =
    [Stickiness::AlwaysGrowsWhenTypingAtEdges, Stickiness::NeverGrowsWhenTypingAtEdges, Stickiness::GrowsOnlyWhenTypingBefore, Stickiness::GrowsOnlyWhenTypingAfter];

/// What follows the text of a model, moved by every edit in turn.
struct OneByOne {
    lines: Vec<String>,
    eol: &'static str,
    folds: Vec<FoldRange>,
    tokens: Vec<SemanticToken>,
    markers: Vec<(Position, Position)>,
    injected: Vec<(Position, bool, usize)>,
    zones: Vec<Option<Position>>,
    decorations: Vec<TextDecoration>,
    anchor: Option<Position>,
    log: Vec<(Position, Position, Position, usize)>,
}

impl OneByOne {
    fn of(editor: &OpenEditor) -> Self {
        let model = editor.text_model();
        OneByOne {
            lines: model.document.lines.clone(),
            eol: model.document.eol,
            folds: editor.folding.regions.ranges().to_vec(),
            tokens: model.semantic_tokens.tokens.clone(),
            markers: model.markers.iter().map(|marker| (marker.start, marker.end)).collect(),
            injected: injected(editor),
            zones: editor.view_zones.iter().map(|zone| zone.anchor).collect(),
            decorations: editor.text_decorations.clone(),
            anchor: editor.selection_anchor,
            log: Vec::new(),
        }
    }

    fn replace(&mut self, start: Position, end: Position, text: &str) -> ContentChange {
        let new_end = end_of(start, text);
        let start_line_len = self.lines[start.line].chars().count();
        self.log.push((start, end, new_end, start_line_len));
        let removed = text_between(&self.lines, start, end);
        let change = ContentChange {
            start_line: start.line + 1,
            start_column: utf16_column(&self.lines[start.line], start.column) + 1,
            end_line: end.line + 1,
            end_column: utf16_column(&self.lines[end.line], end.column) + 1,
            range_offset: document_offset(&self.lines, self.eol.len(), start),
            range_length: removed.replace('\n', self.eol).encode_utf16().count(),
            text: text.replace('\n', self.eol),
        };
        move_folds(&mut self.folds, start, end, new_end, start_line_len);
        self.anchor = self.anchor.map(|anchor| anchor_select::anchor_after_edit(anchor, &removed, start, end, text));
        for (marker_start, marker_end) in &mut self.markers {
            *marker_start = tracked(*marker_start, start, end, new_end, false);
            *marker_end = tracked(*marker_end, start, end, new_end, true).max(*marker_start);
        }
        for (position, at_range_start, _) in &mut self.injected {
            *position = tracked(*position, start, end, new_end, *at_range_start);
        }
        self.injected.sort_by_key(|injection| injection.0);
        for zone in self.zones.iter_mut().flatten() {
            *zone = tracked(*zone, start, end, new_end, false);
        }
        for decoration in &mut self.decorations {
            decoration.track(&EditBatch::one(start, end, new_end));
        }
        let prefix: String = self.lines[start.line].chars().take(start.column).collect();
        let suffix: String = self.lines[end.line].chars().skip(end.column).collect();
        self.lines.splice(start.line..=end.line, (prefix + text + &suffix).split('\n').map(String::from));
        apply_content_change(&mut self.tokens, &change);
        change
    }

    fn check(&self, editor: &mut OpenEditor) {
        let model = editor.text_model();
        assert_eq!(model.document.lines, self.lines);
        assert_eq!(lines_of(editor.folding.regions.ranges()), lines_of(&self.folds));
        assert_eq!(model.semantic_tokens.tokens, self.tokens);
        assert_eq!(model.markers.iter().map(|marker| (marker.start, marker.end)).collect::<Vec<_>>(), self.markers);
        assert_eq!(injected(editor), self.injected);
        assert_eq!(editor.view_zones.iter().map(|zone| zone.anchor).collect::<Vec<_>>(), self.zones);
        assert_eq!(editor.text_decorations, self.decorations);
        assert_eq!(editor.selection_anchor, self.anchor);
        assert_eq!(model.edits.iter().map(|&(_, start, end, new_end, len)| (start, end, new_end, len)).collect::<Vec<_>>(), self.log);
        let mut offset = 0;
        for (line, text) in self.lines.iter().enumerate() {
            assert_eq!(model.utf16_offsets.line_start(line, self.eol.len()), offset);
            offset += text.encode_utf16().count() + self.eol.len();
        }
        drop(model);
        let drawn = segments(editor);
        editor.word_wrap.lines_changed_elsewhere(&self.lines, &editor.injected_text);
        assert_eq!(drawn, segments(editor));
    }
}

fn injected(editor: &OpenEditor) -> Vec<(Position, bool, usize)> {
    editor.injected_text.iter().map(|injection| (injection.position, injection.at_range_start, injection.id)).collect()
}

fn lines_of(folds: &[FoldRange]) -> Vec<(usize, usize)> {
    folds.iter().map(|range| (range.start, range.end)).collect()
}

fn segments(editor: &OpenEditor) -> Vec<Segment> {
    (0..editor.view_line_count()).map(|line| editor.segment(line)).collect()
}

fn move_folds(folds: &mut [FoldRange], start: Position, end: Position, new_end: Position, start_line_len: usize) {
    let line_end = |line: usize| Position::new(line, if line == start.line { start_line_len } else if line == end.line { end.column } else { 0 });
    let mut hidden_until = 0;
    for range in folds {
        let is_hidden = range.end <= hidden_until;
        if range.collapsed && range.end > hidden_until {
            hidden_until = range.end;
        }
        let grows = !is_hidden && (range.collapsed || range.source != FoldSource::Provider);
        range.start = tracked(line_end(range.start - 1), start, end, new_end, grows).line + 1;
        range.end = tracked(line_end(range.end - 1), start, end, new_end, !grows).line + 1;
    }
}

/// `SparseMultilineTokens.acceptEdit` over all tokens for one change.
fn apply_content_change(tokens: &mut Vec<SemanticToken>, change: &ContentChange) {
    let (start_line, end_line) = (change.start_line - 1, change.end_line - 1);
    let (start, end) = (change.start_column as i64 - 1, change.end_column as i64 - 1);
    if start_line != end_line || start != end {
        accept_delete_range(tokens, start_line, start, end_line, end);
    }
    let text = change.text.replace("\r\n", "\n").replace('\r', "\n");
    let eol_count = text.matches('\n').count();
    let first_line_length = text.split('\n').next().map_or(0, |line| line.encode_utf16().count()) as i64;
    let last_line_length = text.rsplit('\n').next().map_or(0, |line| line.encode_utf16().count()) as i64;
    if eol_count == 0 && first_line_length == 0 {
        return;
    }
    let one_word_character = eol_count == 0 && first_line_length == 1 && text.starts_with(|c: char| c.is_ascii_alphanumeric());
    accept_insert_text(tokens, start_line, start, eol_count, first_line_length, last_line_length, one_word_character);
}

fn accept_delete_range(tokens: &mut Vec<SemanticToken>, start_line: usize, start: i64, end_line: usize, end: i64) {
    let deleted_lines = end_line - start_line;
    tokens.retain_mut(|token| {
        let (token_start, token_end) = (token.start as i64, token.end as i64);
        if token.line < start_line || (token.line == start_line && token_end <= start) {
            return true;
        }
        let ends_after = token.line == end_line && token_end > end;
        if token.line == start_line && token_start < start {
            token.end = if ends_after { (token_end - (end - start)) as u32 } else { start as u32 };
        } else if token.line == start_line && token_start == start {
            if !ends_after {
                return false;
            }
            token.end = (token_end - (end - start)) as u32;
        } else if token.line < end_line || (token.line == end_line && token_start < end) {
            if !ends_after {
                return false;
            }
            (token.line, token.start, token.end) = (start_line, start as u32, (start + token_end - end) as u32);
        } else if token.line > end_line {
            token.line -= deleted_lines;
        } else {
            token.line -= deleted_lines;
            (token.start, token.end) = ((token_start - (end - start)) as u32, (token_end - (end - start)) as u32);
        }
        true
    });
}

fn accept_insert_text(tokens: &mut [SemanticToken], line: usize, character: i64, eol_count: usize, first_line_length: i64, last_line_length: i64, one_word_character: bool) {
    for token in tokens {
        let (start, end) = (token.start as i64, token.end as i64);
        if token.line < line || (token.line == line && end < character) {
            continue;
        }
        if token.line == line && end == character {
            if one_word_character {
                token.end += 1;
            }
            continue;
        }
        if token.line == line && start < character && character < end {
            token.end = if eol_count == 0 { (end + first_line_length) as u32 } else { character as u32 };
            continue;
        }
        if token.line == line && start == character && one_word_character {
            continue;
        }
        if token.line != line {
            token.line += eol_count;
            continue;
        }
        token.line += eol_count;
        if eol_count == 0 {
            (token.start, token.end) = ((start + first_line_length) as u32, (end + first_line_length) as u32);
        } else {
            let new_start = last_line_length + (start - character);
            (token.start, token.end) = (new_start as u32, (new_start + end - start) as u32);
        }
    }
}

fn selections_after_one_by_one(edits: &[CursorEdit], before: &[Selection]) -> Vec<Selection> {
    let shifted = |position: Position, replace: &Replace| {
        let new_end = end_of(replace.start, &replace.text);
        if position < replace.end {
            return new_end;
        }
        if position.line == replace.end.line {
            return Position::new(new_end.line, new_end.column + position.column - replace.end.column);
        }
        Position::new(position.line + new_end.line - replace.end.line, position.column)
    };
    let mut all: Vec<(usize, &Replace)> = edits.iter().enumerate().flat_map(|(index, edit)| edit.replaces.iter().map(move |replace| (index, replace))).collect();
    all.sort_by_key(|edit| Reverse((edit.1.start, edit.1.end)));
    edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            let own_start = edit.replaces.iter().map(|replace| replace.start).min().unwrap_or(before[index].start());
            let mut after = edit.after;
            for (_, replace) in all.iter().filter(|(other, replace)| *other != index && replace.start < own_start) {
                after = Selection { anchor: shifted(after.anchor, replace), head: shifted(after.head, replace) };
            }
            after
        })
        .collect()
}

fn random(mut seed: u64) -> impl FnMut(usize) -> usize {
    move |bound| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    }
}

fn random_text(next: &mut impl FnMut(usize) -> usize, max_pieces: usize, pieces: &[&str]) -> String {
    (0..next(max_pieces + 1)).map(|_| pieces[next(pieces.len())]).collect()
}

fn random_lines(next: &mut impl FnMut(usize) -> usize, count: usize) -> Vec<String> {
    (0..count).map(|_| random_text(next, 8, &["a", "b", " ", "(", "\u{e9}", "\u{6f22}", "\u{1f600}", "e\u{301}"])).collect()
}

fn random_position(next: &mut impl FnMut(usize) -> usize, lines: &[String]) -> Position {
    let line = next(lines.len());
    Position::new(line, next(lines[line].chars().count() + 1))
}

/// Edits that may touch but not overlap, in any order.
fn random_edits(next: &mut impl FnMut(usize) -> usize, lines: &[String]) -> Vec<(Position, Position, String, bool)> {
    let mut ends: Vec<Position> = (0..2 + 2 * next(5)).map(|_| random_position(next, lines)).collect();
    ends.sort();
    let mut edits: Vec<_> = ends
        .chunks(2)
        .map(|pair| (pair[0], pair[next(2)], random_text(next, 3, &["x", "7", "\n", "\u{e9}", "\u{1f600}", " "]), false))
        .collect();
    for at in (1..edits.len()).rev() {
        edits.swap(at, next(at + 1));
    }
    edits
}

/// Nested regions of the 1-based lines `first..=last`.
fn random_folds(next: &mut impl FnMut(usize) -> usize, first: usize, last: usize, folds: &mut Vec<FoldRange>) {
    let mut line = first;
    while line < last {
        if next(3) > 0 {
            line += 1;
            continue;
        }
        let end = line + 1 + next(last - line);
        let source = [FoldSource::Provider, FoldSource::UserDefined][next(2)];
        folds.push(FoldRange { collapsed: next(3) == 0, source, ..FoldRange::new(line, end) });
        random_folds(next, line + 1, end, folds);
        line = end + 1;
    }
}

fn random_tokens(next: &mut impl FnMut(usize) -> usize, lines: &[String]) -> Vec<SemanticToken> {
    let mut tokens = Vec::new();
    for (line, text) in lines.iter().enumerate() {
        let len = text.encode_utf16().count() as u32;
        let mut start = next(3) as u32;
        while start < len {
            let end = (start + 1 + next(3) as u32).min(len);
            let style = TokenStyle { foreground: Some(tokens.len().to_string()), ..TokenStyle::default() };
            tokens.push(SemanticToken { line, start, end, style });
            start = end + next(3) as u32;
        }
    }
    tokens
}

/// An editor with something of each kind that follows the text.
fn random_editor(next: &mut impl FnMut(usize) -> usize, line_count: usize) -> OpenEditor {
    let lines = random_lines(next, line_count);
    let mut editor = editor(&lines.join("\n"), ["\n", "\r\n"][next(2)]);
    let mut range = || {
        let (one, other) = (random_position(next, &lines), random_position(next, &lines));
        (one.min(other), one.max(other))
    };
    let marker = Arc::new(Marker::new("o", "file:///a", &serde_json::json!({ "severity": 8, "message": "m" })).expect("a marker with a message"));
    let ranges: Vec<_> = (0..8).map(|_| range()).collect();
    editor.text_model_mut().markers = ranges.iter().map(|&(start, end)| MarkerDecoration { marker: marker.clone(), start, end }).collect();
    editor.text_decorations = (0..8).map(|index| (range(), STICKINESS[index % 4])).map(|((start, end), stickiness)| TextDecoration { stickiness, ..TextDecoration::new("t", start, end) }).collect();
    editor.selection_anchor = Some(range().0);
    let injections = (0..4).map(|id| InjectedText { position: range().0, columns: 2., content: "ab".into(), wrap: WrapWidth::Chars, owner: InjectionOwner::GhostText, id, at_range_start: id % 2 == 0 }).collect();
    editor.set_injected_text(InjectionOwner::GhostText, injections);
    for _ in 0..2 {
        editor.add_view_zone(Some(range().0), 10.);
    }
    let mut folds = Vec::new();
    random_folds(next, 1, line_count, &mut folds);
    editor.folding.update_post(FoldingRegions::new(folds));
    editor.text_model_mut().semantic_tokens.set(random_tokens(next, &lines), true);
    editor.text_model_mut().semantic_tokens.pending_changes = Some(Vec::new());
    if next(2) == 0 {
        let options = WrapOptions {
            column: 5,
            viewport_wrapping: true,
            tab_size: 4,
            indent: WrappingIndent::Same,
            keep_all: false,
            wrap_on_escaped_line_feeds: false,
            columns_for_full_width_char: 2.,
            two_cell_full_width: false,
            break_before: BREAK_BEFORE.into(),
            break_after: BREAK_AFTER.into(),
        };
        editor.word_wrap.configure(Some(options), &lines, &editor.injected_text);
    }
    editor
}

fn random_selections(next: &mut impl FnMut(usize) -> usize, lines: &[String]) -> Vec<Selection> {
    let mut selections = (0..1 + next(3)).map(|_| Selection { anchor: random_position(next, lines), head: random_position(next, lines) }).collect();
    cursor::normalize(&mut selections, &mut 0);
    selections
}

#[test]
fn a_batch_of_edits_leaves_what_the_edits_one_by_one_leave() {
    let mut next = random(0x2545_f491_4f6c_dd1d);
    for round in 0..3_000 {
        // Every 20th document has several chunks of line lengths.
        let line_count = if round % 20 == 0 { 700 } else { 1 + next(9) };
        let mut editor = random_editor(&mut next, line_count);
        let mut one_by_one = OneByOne::of(&editor);

        let mut other = OpenEditor::of_model(editor.model.clone(), false, 1);
        let unfolded = editor.folding.regions.ranges().iter().map(|range| FoldRange { collapsed: false, ..range.clone() }).collect();
        other.folding.update_post(FoldingRegions::new(unfolded));
        other.selections = random_selections(&mut next, &one_by_one.lines);
        let (mut other_folds, mut other_selections) = (other.folding.regions.ranges().to_vec(), other.selections.clone());

        editor.push_undo_stop();
        let (mut applied, mut all_changes) = (Vec::new(), Vec::new());
        for _ in 0..1 + next(3) {
            editor.selections = random_selections(&mut next, &one_by_one.lines);
            one_by_one.folds = editor.folding.regions.ranges().to_vec();
            let (before, lines) = (editor.selections.clone(), one_by_one.lines.clone());
            let mut edits = random_edits(&mut next, &lines);
            let Some(change) = editor.execute_edits(edits.clone(), None, REASON) else { continue };

            edits.retain(|(start, end, text, _)| start != end || !text.is_empty());
            edits.reverse();
            edits.sort_by_key(|edit| Reverse((edit.0, edit.1)));
            let mut changes = Vec::new();
            for (start, end, text, _) in edits {
                applied.push((start, text_between(&one_by_one.lines, start, end), text.clone()));
                changes.push(one_by_one.replace(start, end, &text));
            }
            assert_eq!(change.changes, changes, "round {round}");
            one_by_one.check(&mut editor);

            let eol_len = one_by_one.eol.len();
            let mut selections: Vec<Selection> = before
                .iter()
                .map(|selection| {
                    let offsets = [selection.start(), selection.end()].map(|position| document_offset(&lines, eol_len, position));
                    let [start, end] = track_decoration(offsets, &change).map(|offset| editor.text_model().position_at(offset));
                    let start = if selection.is_empty() { end } else { start };
                    if selection.head < selection.anchor { Selection { anchor: end, head: start } } else { Selection { anchor: start, head: end } }
                })
                .collect();
            cursor::normalize(&mut selections, &mut 0);
            assert_eq!(editor.selections, selections, "round {round}");

            let (marker, sticks) = (next(document_offset(&lines, eol_len, cursor::last_position(&lines)) + 1), next(2) == 0);
            let forces: Vec<bool> = changes.iter().map(|_| next(2) == 0).collect();
            let moved = changes.iter().zip(&forces).fold(marker, |marker, (change, &force)| {
                accept_edit(marker, sticks, change.range_offset, change.range_offset + change.range_length, change.text.encode_utf16().count(), force)
            });
            assert_eq!(track_offset(&offset_batches(&changes), marker, sticks, &forces), moved, "round {round}");
            all_changes.extend(changes);
        }
        if applied.is_empty() {
            continue;
        }

        one_by_one.folds = editor.folding.regions.ranges().to_vec();
        let undone = editor.undo().expect("the edits are on the undo stack").changes;
        let mut changes = Vec::new();
        for (start, removed, inserted) in applied.iter().rev() {
            changes.push(one_by_one.replace(*start, end_of(*start, inserted), removed));
        }
        assert_eq!(undone, changes, "undo in round {round}");
        one_by_one.check(&mut editor);
        all_changes.extend(changes);

        one_by_one.folds = editor.folding.regions.ranges().to_vec();
        let redone = editor.redo().expect("the edits are on the redo stack").changes;
        let mut changes = Vec::new();
        for (start, removed, inserted) in &applied {
            changes.push(one_by_one.replace(*start, end_of(*start, removed), inserted));
        }
        assert_eq!(redone, changes, "redo in round {round}");
        one_by_one.check(&mut editor);
        all_changes.extend(changes);
        assert_eq!(editor.text_model().semantic_tokens.pending_changes.as_ref(), Some(&all_changes));

        other.sync_with_model();
        for &(start, end, new_end, start_line_len) in &one_by_one.log {
            move_folds(&mut other_folds, start, end, new_end, start_line_len);
            for selection in &mut other_selections {
                *selection = Selection { anchor: tracked(selection.anchor, start, end, new_end, false), head: tracked(selection.head, start, end, new_end, false) };
            }
        }
        cursor::normalize(&mut other_selections, &mut 0);
        assert_eq!(lines_of(other.folding.regions.ranges()), lines_of(&other_folds), "round {round}");
        assert_eq!(other.selections, other_selections, "round {round}");
    }
}

#[test]
fn every_cursor_lands_where_the_edits_one_by_one_move_it() {
    let mut next = random(0x9e37_79b9_7f4a_7c15);
    for round in 0..3_000 {
        let line_count = 1 + next(6);
        let lines = random_lines(&mut next, line_count);
        let mut replaces: Vec<Replace> = random_edits(&mut next, &lines).into_iter().map(|(start, end, text, _)| Replace::new(start, end, text)).collect();
        let (mut edits, mut before) = (Vec::new(), Vec::new());
        while let Some(replace) = replaces.pop() {
            before.push(Selection { anchor: replace.start, head: replace.end });
            let after = Selection { anchor: replace.start, head: end_of(replace.start, &replace.text) };
            edits.push(CursorEdit::new(std::iter::once(replace).chain(replaces.pop().filter(|_| round % 2 == 0)).collect(), after));
        }
        let idle = Selection::caret(random_position(&mut next, &lines));
        before.push(idle);
        edits.push(CursorEdit::new(Vec::new(), idle));
        assert_eq!(selections_after(&edits, &before), selections_after_one_by_one(&edits, &before), "round {round}: {edits:?}");
    }
}
