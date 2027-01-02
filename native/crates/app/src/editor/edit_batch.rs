//! Edits that apply one after the other, grouped into batches in text order. A batch moves each position and each line
//! once and leaves it where the edits one by one would.

use std::ops::Range;

use super::cursor::Position;
use super::folding::tracked;

/// `start..end` becomes text ending at `new_end`, in the text the edits applied before it left.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BatchEdit {
    /// Its index in the edits given to `EditBatch::split`.
    pub index: usize,
    pub start: Position,
    pub end: Position,
    pub new_end: Position,
    /// `start` and `end` in the text before the batch.
    pub start_before: Position,
    pub end_before: Position,
    /// `new_end` in the text after the batch.
    pub end_after: Position,
}

/// Lines `old` of the text before a batch became lines `new` of the text after it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LineChange {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

/// Edits that do not overlap, in text order. They apply from the last one to the first (an edit operation, a redo) or
/// from the first one to the last (an undo).
#[derive(Debug)]
pub(crate) struct EditBatch {
    edits: Vec<BatchEdit>,
    last_first: bool,
}

impl EditBatch {
    /// The batches of `edits`, each a (start, end, new end) in the text the edits before it left.
    pub fn split(edits: impl IntoIterator<Item = (Position, Position, Position)>) -> Vec<EditBatch> {
        let mut batches: Vec<EditBatch> = Vec::new();
        for (index, (start, end, new_end)) in edits.into_iter().enumerate() {
            let edit = BatchEdit { index, start, end, new_end, start_before: start, end_before: end, end_after: new_end };
            if !batches.last_mut().is_some_and(|batch| batch.push(edit)) {
                batches.push(EditBatch { edits: vec![edit], last_first: true });
            }
        }
        for batch in &mut batches {
            batch.place();
        }
        batches
    }

    pub fn one(start: Position, end: Position, new_end: Position) -> EditBatch {
        EditBatch::split([(start, end, new_end)]).remove(0)
    }

    /// Takes the next edit when it lies on the batch's side of the one before it.
    fn push(&mut self, edit: BatchEdit) -> bool {
        let previous = self.edits[self.edits.len() - 1];
        let is_first_pair = self.edits.len() == 1;
        if (is_first_pair || self.last_first) && edit.end <= previous.start {
            self.last_first = true;
        } else if (is_first_pair || !self.last_first) && edit.start >= previous.new_end {
            self.last_first = false;
        } else {
            return false;
        }
        self.edits.push(edit);
        true
    }

    /// Puts the edits in text order and works out their places in the text before and after the batch.
    fn place(&mut self) {
        if self.last_first {
            self.edits.reverse();
        }
        for at in 1..self.edits.len() {
            let previous = self.edits[at - 1];
            let edit = &mut self.edits[at];
            if self.last_first {
                edit.end_after = shifted(edit.new_end, previous.end_before, previous.end_after);
            } else {
                edit.start_before = shifted(edit.start, previous.end_after, previous.end_before);
                edit.end_before = shifted(edit.end, previous.end_after, previous.end_before);
            }
        }
    }

    pub fn edits(&self) -> &[BatchEdit] {
        &self.edits
    }

    pub fn last_first(&self) -> bool {
        self.last_first
    }

    /// The edits in the order they apply.
    pub fn applied(&self) -> impl Iterator<Item = &BatchEdit> {
        let last = self.edits.len() - 1;
        (0..=last).map(move |at| &self.edits[if self.last_first { last - at } else { at }])
    }

    /// Where a range goes: `step` moves it through each edit that touches it, `None` when that drops it. The edits
    /// after the range leave it, the ones before it shift it all at once.
    pub fn track_range(&self, mut range: [Position; 2], mut step: impl FnMut([Position; 2], &BatchEdit) -> Option<[Position; 2]>) -> Option<[Position; 2]> {
        let past = |range: [Position; 2], edit: &BatchEdit| range.map(|marker| shifted(marker, edit.end_before, edit.end_after));
        if self.last_first {
            let after = self.edits.partition_point(|edit| edit.start <= range[1]);
            for edit in self.edits[..after].iter().rev() {
                if range[0] > edit.end {
                    return Some(past(range, edit));
                }
                range = step(range, edit)?;
            }
            return Some(range);
        }
        let first = self.edits.partition_point(|edit| edit.end_before < range[0]);
        if let Some(edit) = self.edits[..first].last() {
            range = past(range, edit);
        }
        for edit in &self.edits[first..] {
            if edit.start > range[1] {
                break;
            }
            range = step(range, edit)?;
        }
        Some(range)
    }

    /// `track_range` of one marker, which no step drops.
    pub fn track(&self, marker: Position, mut step: impl FnMut(Position, &BatchEdit) -> Position) -> Position {
        self.track_range([marker; 2], |[marker, _], edit| Some([step(marker, edit); 2])).expect("no step drops a marker")[0]
    }

    /// folding.rs `tracked` through every edit.
    pub fn tracked(&self, marker: Position, stick_to_previous: bool) -> Position {
        self.track(marker, |marker, edit| tracked(marker, edit.start, edit.end, edit.new_end, stick_to_previous))
    }

    /// Per edit, the lines whose line break it replaced: `old` without the edit's last line, `new` likewise.
    pub fn line_breaks(&self) -> Vec<LineChange> {
        let breaks = |edit: &BatchEdit| LineChange {
            old: edit.start_before.line..edit.end_before.line,
            new: edit.end_after.line - (edit.new_end.line - edit.start.line)..edit.end_after.line,
        };
        self.edits.iter().map(breaks).collect()
    }

    /// The touched lines; the edits that share a line are one change.
    pub fn line_changes(&self) -> Vec<LineChange> {
        let mut changes: Vec<LineChange> = Vec::new();
        for LineChange { old, new } in self.line_breaks() {
            match changes.last_mut() {
                Some(last) if last.old.end > old.start => (last.old.end, last.new.end) = (old.end + 1, new.end + 1),
                _ => changes.push(LineChange { old: old.start..old.end + 1, new: new.start..new.end + 1 }),
            }
        }
        changes
    }
}

/// Where a position at or after `from` goes when `from` moves to `to`.
pub(crate) fn shifted(position: Position, from: Position, to: Position) -> Position {
    if position.line == from.line {
        return Position::new(to.line, position.column - from.column + to.column);
    }
    Position::new(position.line - from.line + to.line, position.column)
}

/// Replaces the `old` lines of each change with `new_item` of each of its `new` ones; the items between them move once.
pub(crate) fn splice_lines<T>(items: &mut Vec<T>, changes: &[LineChange], mut new_item: impl FnMut(usize) -> T) {
    if changes.iter().all(|change| change.old.len() == change.new.len()) {
        for line in changes.iter().flat_map(|change| change.new.clone()) {
            items[line] = new_item(line);
        }
        return;
    }
    if let [change] = changes {
        items.splice(change.old.clone(), change.new.clone().map(new_item));
        return;
    }
    let removed: usize = changes.iter().map(|change| change.old.len()).sum();
    let added: usize = changes.iter().map(|change| change.new.len()).sum();
    let count = items.len() - removed + added;
    let mut old = std::mem::replace(items, Vec::with_capacity(count)).into_iter();
    let mut read = 0;
    for change in changes {
        items.extend(old.by_ref().take(change.old.start - read));
        old.by_ref().take(change.old.len()).for_each(drop);
        items.extend(change.new.clone().map(&mut new_item));
        read = change.old.end;
    }
    items.extend(old);
}
