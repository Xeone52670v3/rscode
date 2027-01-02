use std::time::Duration;

use gpui::TestAppContext;
use serde_json::json;

use super::*;
use crate::workbench::goto_symbol::tests::{answer, open, run};

fn range(line: usize, start: usize, end: usize) -> Value {
    json!({ "startLineNumber": line, "startColumn": start, "endLineNumber": line, "endColumn": end })
}

/// Answers the pending `$provideDocumentHighlights` calls in the order sent, one answer each.
fn answer_each(receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, answers: Vec<Value>, cx: &mut gpui::VisualTestContext) {
    let calls: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(calls.len(), answers.len());
    for (call, answer) in calls.into_iter().zip(answers) {
        let _ = call.reply.expect("a call").send(Ok(answer));
    }
    cx.run_until_parked();
}

fn highlights(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> Vec<(usize, Range<usize>)> {
    workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().highlights.clone())
}

fn set_occurrences(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, value: &str) {
    let value = json!(value);
    workbench.update(cx, |workbench, cx| {
        let before = workbench.model_creation_options();
        let change = workbench.settings.lock().unwrap().update_value("editor.occurrencesHighlight", Some(&value), config::service::Target::User, None, &[]).unwrap();
        workbench.configuration_changed(&change, before, cx);
    });
}

/// `open` loads no language extensions. Without an association, b.md is also plaintext,
/// so the first file's provider is asked again and a Markdown override never applies.
fn open_markdown(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext, dir: &Path) {
    let path = dir.join("b.md");
    std::fs::write(&path, "baz\nbaz\n").unwrap();
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.update_setting("files.associations", json!({ "*.md": "markdown" }));
        workbench.open_file(path, true, window, cx);
        assert_eq!(workbench.editors.active().unwrap().document().language_id, "markdown");
    });
    cx.run_until_parked();
}

/// wordHighlighter.ts `_run` without text focus and without a query: a cursor moved from elsewhere (the Outline, a
/// tree) highlights nothing; with the focus back the word under it is highlighted.
#[gpui::test]
fn a_cursor_moved_without_text_focus_highlights_nothing(cx: &mut TestAppContext) {
    let (workbench, cx, _, _) = open(cx, "highlights-focus", "foo\n\nfoo\n");
    run(&workbench, cx, "cursorDown");
    assert!(highlights(&workbench, cx).is_empty(), "no word on the empty line");
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    run(&workbench, cx, "cursorDown");
    assert!(highlights(&workbench, cx).is_empty());
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.editor_focus, cx));
    cx.run_until_parked();
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (2, 0..3)]);
}

/// wordHighlighter.ts `createWordHighlighterIfPossible`, end to end in the workbench: with
/// `editor.occurrencesHighlight: "off"` a cursor move highlights nothing, no provider is asked and the trigger
/// action does nothing; back at `singleFile` the word under the cursor is highlighted again.
#[gpui::test]
fn occurrences_highlight_off_highlights_nothing_in_the_workbench(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-off", "foo\nbar foo\nfoo\n");
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)]);
    // The same file in an inactive split group shows the occurrences too, and loses them with the active one.
    let beside = workbench.read_with(cx, |workbench, _| crate::host_sync::snapshot_id(workbench.editors.active().unwrap()));
    run(&workbench, cx, "workbench.action.splitEditorRight");
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown(cx), [3, 3], "both groups highlight the word");
    set_occurrences(&workbench, cx, "off");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    // The setting handler suppresses every editor at once, the inactive split among them: a host selection
    // there, before the render sweep, runs no textual scan and writes no highlights.
    let scans = crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get);
    let selection = json!([{ "selectionStartLineNumber": 2, "selectionStartColumn": 1, "positionLineNumber": 2, "positionColumn": 1 }]);
    workbench.update_in(cx, |workbench, window, cx| workbench.answer_host_request("MainThreadTextEditors", "$trySetSelections", &[json!(beside), selection], window, cx)).unwrap();
    assert_eq!(crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get), scans, "no occurrence scan on the host selection in the inactive split after turning off");
    assert_eq!(shown(cx), [0, 0], "the host selection writes no highlights while off");
    // This cursor move in the active editor, before the render sweep, runs no textual scan either.
    let scans = crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get);
    run(&workbench, cx, "cursorDown");
    assert_eq!(crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get), scans, "no occurrence scan on the cursor move after turning off");
    assert!(highlights(&workbench, cx).is_empty());
    assert_eq!(shown(cx), [0, 0], "the inactive group keeps no stale highlights");
    // Splitting while `off` scans nothing: the new editor starts suppressed until the setting is applied.
    let scans = crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get);
    run(&workbench, cx, "workbench.action.splitEditorRight");
    assert_eq!(crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get), scans, "no occurrence scan on split while off");
    assert_eq!(shown(cx), [0, 0, 0]);
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 0, "no provider is asked");
    run(&workbench, cx, "editor.action.wordHighlight.trigger");
    assert!(highlights(&workbench, cx).is_empty());
    set_occurrences(&workbench, cx, "singleFile");
    cx.run_until_parked();
    // The setting change alone queries again, before any cursor move: the textual highlights are taken while
    // the provider answer is pending, so the query itself is what separates the change from the move below.
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 1, "the setting change queries the providers before the cursor moves");
    run(&workbench, cx, "cursorTop");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)]);
}


/// After a cursor move while highlighting is off, the render that re-enables it queues a
/// background scan. The provider query follows the scan without another cursor move.
#[gpui::test]
fn re_enabling_highlights_scans_in_the_background(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-reenable-background", "foo\nbar foo\nfoo\n");
    set_occurrences(&workbench, cx, "off");
    run(&workbench, cx, "cursorDown");
    assert!(highlights(&workbench, cx).is_empty(), "nothing highlights while off");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    let scans = crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get);
    set_occurrences(&workbench, cx, "singleFile");
    workbench.update_in(cx, |workbench, window, cx| {
        // GPUI's test scheduler can run background work on this thread once we drain it.
        workbench.refresh_document_highlights(window, cx);
        assert_eq!(crate::editor::OCCURRENCE_SCANS.with(std::cell::Cell::get), scans, "the re-enable render scans nothing synchronously");
        assert_eq!(workbench.document_highlights.textual.len(), 1, "the render queues the uncached scan");
    });
    cx.run_until_parked();
    let pending: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(pending.len(), 1, "the landed scan lets the provider query start without a cursor move");
    for call in pending {
        let _ = call.reply.expect("a call").send(Ok(Value::Null));
    }
    cx.run_until_parked();
    assert_eq!(highlights(&workbench, cx), [(1, 0..3)], "the background scan's occurrences are restored");
}

/// Drive the same foreground snapshot and worker search as the async task, checking every turn.
fn scan_in_chunks(lines: &[String], word: &str) -> (usize, Vec<(usize, Range<usize>)>) {
    let mut scan = HighlightScan::new(word.to_string());
    let mut chunks = 0;
    loop {
        let before = (scan.occurrences.line, scan.byte);
        let last = scan.snapshot(lines);
        let partial = scan.ends.last().copied().unwrap_or_default() < scan.text.len();
        assert!(scan.ends.len() + usize::from(partial) <= SCAN_LINES);
        assert!(scan.text.len() <= SCAN_BYTES);
        chunks += 1;
        scan.search();
        if last || scan.occurrences.done() {
            return (chunks, scan.occurrences.found);
        }
        assert!((scan.occurrences.line, scan.byte) > before, "the next fragment must advance");
    }
}

/// Cut at every byte of a match and its neighbours, including inside a UTF-8 character.
/// A rejected literal still consumes its whole length, even when it overlaps another one.
#[test]
fn bounded_snapshots_preserve_long_line_matches_and_word_boundaries() {
    for (word, sample, starts) in [("über", "über über_x xüber über", vec![0, 18]), ("::", "x::: ::", vec![5]), ("🧭", "🧭 a🧭 🧭_ 🧭", vec![0, 8])] {
        for cut in 0..=sample.len() {
            let padding = " ".repeat(SCAN_BYTES - cut);
            let lines = vec![format!("{padding}{sample} {padding} {word}"), String::new(), word.to_string()];
            let (chunks, found) = scan_in_chunks(&lines, word);
            assert!(chunks >= 2);
            let len = word.chars().count();
            let mut expected: Vec<(usize, Range<usize>)> = starts.iter().map(|&start| (0, padding.len() + start..padding.len() + start + len)).collect();
            let column = padding.len() * 2 + sample.chars().count() + 2;
            expected.extend([(0, column..column + len), (2, 0..len)]);
            assert_eq!(found, expected, "cut at {cut} in {sample:?}");
        }
    }
}

/// TextModel.findMatches caps the entire query, including when the last accepted match
/// is in the middle of a line in the second snapshot. No third snapshot is needed.
#[test]
fn bounded_snapshots_stop_at_the_first_999_textual_highlights() {
    let mut lines = vec!["foo".to_string(); SCAN_LINES * 3];
    lines[SCAN_LINES] = "foo ".repeat(1000);
    let expected: Vec<_> = (0..SCAN_LINES).map(|line| (line, 0..3)).chain((0..999 - SCAN_LINES).map(|index| (SCAN_LINES, index * 4..index * 4 + 3))).collect();
    let (chunks, found) = scan_in_chunks(&lines, "foo");
    assert_eq!(chunks, 2);
    assert_eq!(found, expected);
    assert_eq!(crate::editor::word_occurrences(&lines, "foo"), expected);
}

/// Stop after the first foreground turn, before the worker hands its buffer back.
fn start_uncached_scan(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> usize {
    set_occurrences(workbench, cx, "off");
    run(workbench, cx, "cursorDown");
    let before = HIGHLIGHT_SNAPSHOTS.get();
    set_occurrences(workbench, cx, "singleFile");
    workbench.update_in(cx, |workbench, window, cx| workbench.refresh_document_highlights(window, cx));
    assert_eq!(HIGHLIGHT_SNAPSHOTS.get(), before, "render copies no text");
    while HIGHLIGHT_SNAPSHOTS.get() == before {
        assert!(cx.executor().tick(), "the first snapshot is queued");
    }
    assert_eq!(HIGHLIGHT_SNAPSHOTS.get(), before + 1, "one snapshot per foreground turn");
    assert!(highlights(workbench, cx).is_empty(), "a partial result is never published");
    HIGHLIGHT_SNAPSHOTS.get()
}

#[gpui::test]
fn turning_highlights_off_between_snapshots_cancels_the_remaining_scan(cx: &mut TestAppContext) {
    let text = format!("\nfoo\n{}foo", "\n".repeat(SCAN_LINES));
    let (workbench, cx, _receiver, _) = open(cx, "highlights-cancel-snapshot", &text);
    let first = start_uncached_scan(&workbench, cx);
    set_occurrences(&workbench, cx, "off");
    assert!(workbench.read_with(cx, |workbench, _| workbench.document_highlights.textual.is_empty()));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(HIGHLIGHT_SNAPSHOTS.get(), first, "a cancelled scan copies no more text");
    assert!(highlights(&workbench, cx).is_empty());

    set_occurrences(&workbench, cx, "singleFile");
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(HIGHLIGHT_SNAPSHOTS.get(), first + 2, "the new scan needs both snapshots");
    assert_eq!(highlights(&workbench, cx), [(1, 0..3), (SCAN_LINES + 2, 0..3)]);
}

#[gpui::test]
fn concurrent_highlight_scans_keep_only_their_own_live_split(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, _) = open(cx, "highlights-prune-splits", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, cx| {
        let active = workbench.editors.active().unwrap().model_id;
        let other = workbench.editors.other_groups[0].editors[0].model_id;
        for id in [active, other] {
            let editor = workbench.highlights_editor_mut(id).unwrap();
            editor.occurrences_highlight_off = true;
            editor.set_selections(vec![Selection::caret(Position::new(1, 0))]);
            editor.occurrences_highlight_off = false;
            workbench.refresh_highlights_in_background(id, cx);
        }
        for _ in 0..2 {
            workbench.prune_textual_scans();
            assert_eq!(workbench.document_highlights.textual.len(), 2);
        }
        // Both editors hold the same model. Closing one still cancels only its own task.
        workbench.editors.close(0);
        workbench.prune_textual_scans();
        let scans = &workbench.document_highlights.textual;
        assert!(!scans.contains_key(&active));
        assert!(scans.contains_key(&other));
    });
}

#[gpui::test]
fn an_edit_between_snapshots_cancels_a_scan_even_when_the_word_stays_the_same(cx: &mut TestAppContext) {
    let text = format!("\nfoo\n{}foo", "\n".repeat(SCAN_LINES));
    let (workbench, cx, _receiver, _) = open(cx, "highlights-edit-snapshot", &text);
    let first = start_uncached_scan(&workbench, cx);
    workbench.update(cx, |workbench, _| {
        let editor = workbench.editors.active_mut().unwrap();
        editor.type_text(" ").expect("the word moves one column to the right");
        assert_eq!(editor.highlight_word().as_deref(), Some("foo"));
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(HIGHLIGHT_SNAPSHOTS.get(), first, "the next snapshot would mix two versions");
    assert!(highlights(&workbench, cx).is_empty());
}

/// Turning `editor.occurrencesHighlight` off clears an inactive group showing another file too, not only the
/// active editor's model: the same-model share never reaches it. Turning it back on restores that group's
/// highlights at the setting change, before the group is activated or its cursor moves.
#[gpui::test]
fn occurrences_highlight_off_clears_an_inactive_group_showing_another_file(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-off-other-file", "foo\nbar foo\nfoo\n");
    let inactive = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().model_id);
    run(&workbench, cx, "workbench.action.splitEditorRight");
    std::fs::write(dir.join("b.txt"), "baz\nbaz\n").unwrap();
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(dir.join("b.txt"), true, window, cx));
    cx.run_until_parked();
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert!(shown(cx).contains(&3), "the inactive group still shows the first file's occurrences: {:?}", shown(cx));
    set_occurrences(&workbench, cx, "off");
    run(&workbench, cx, "cursorDown");
    assert!(shown(cx).iter().all(|count| *count == 0), "no group keeps highlights while off: {:?}", shown(cx));
    set_occurrences(&workbench, cx, "singleFile");
    cx.run_until_parked();
    // The inactive editor itself, not the pinned copy of its file hidden in the active group.
    let restored = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).find(|editor| editor.model_id == inactive).map(|editor| editor.highlights.len()));
    assert_eq!(restored, Some(3), "the inactive group highlights its word again at the setting change: {:?}", shown(cx));
}

/// The share cache must not keep a recipient's own highlights: an extension moving the cursor of the same file
/// in an inactive group to another word leaves that group drawing the active editor's occurrences again.
#[gpui::test]
fn a_host_selection_in_an_inactive_group_does_not_keep_its_own_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, _) = open(cx, "highlights-host-selection", "foo\nbar foo\nfoo\n");
    let beside = workbench.read_with(cx, |workbench, _| crate::host_sync::snapshot_id(workbench.editors.active().unwrap()));
    run(&workbench, cx, "workbench.action.splitEditorRight");
    let selection = json!([{ "selectionStartLineNumber": 2, "selectionStartColumn": 1, "positionLineNumber": 2, "positionColumn": 1 }]);
    workbench.update_in(cx, |workbench, window, cx| workbench.answer_host_request("MainThreadTextEditors", "$trySetSelections", &[json!(beside), selection], window, cx)).unwrap();
    cx.run_until_parked();
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.clone()).collect::<Vec<_>>());
    assert_eq!(shown, [[(0, 0..3), (1, 4..7), (2, 0..3)], [(0, 0..3), (1, 4..7), (2, 0..3)]], "both groups draw the active editor's occurrences");
}

/// The share cache must not keep a recipient's own highlights either: a selection in the same file's peek
/// editor computes its textual occurrences, and the next share puts the active editor's back.
#[gpui::test]
fn a_peek_selection_does_not_keep_its_own_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-peek-selection", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| {
        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("a.txt"), || unreachable!("the model is open")).editor;
        peek.occurrences_highlight_off = false;
        workbench.share_highlights_with_model_editors();
        let peek = workbench.editors.peek_editor(crate::editor::PeekOwner::References).unwrap();
        assert_eq!(peek.highlights, [(0, 0..3), (1, 4..7), (2, 0..3)], "the peek editor draws the active editor's occurrences");
        let peek = &mut workbench.editors.peek_editors.iter_mut().find(|peek| peek.owner == crate::editor::PeekOwner::References).unwrap().editor;
        peek.set_selections(vec![Selection { anchor: Position::new(1, 0), head: Position::new(1, 0) }]);
        peek.refresh_highlights();
        assert_eq!(peek.highlights, [(1, 0..3)], "the peek selection computes its own textual occurrences");
        workbench.share_highlights_with_model_editors();
        let peek = workbench.editors.peek_editor(crate::editor::PeekOwner::References).unwrap();
        assert_eq!(peek.highlights, [(0, 0..3), (1, 4..7), (2, 0..3)], "the share replaces them with the active editor's occurrences again");
    });
}

/// While a provider query runs, the active editor's taken highlights are a temporary empty state: the same
/// file's enabled split keeps its own textual fallback instead of being stripped by the share, and the
/// declined answer restores both.
#[gpui::test]
fn a_pending_provider_query_does_not_strip_the_split_fallback(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-pending-split", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [0, 3], "the split keeps its fallback while the query runs: {shown:?}");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [1, 1], "the declined answer restores the textual fallback in both: {shown:?}");
}

/// Switching the active model shares only with editors of that model: an inactive split of another file
/// keeps its own occurrences and never receives the new active file's positions.
#[gpui::test]
fn switching_the_active_model_does_not_share_into_another_file(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-switch-model", "foo\nbar foo\nfoo\n");
    let inactive = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().model_id);
    run(&workbench, cx, "workbench.action.splitEditorRight");
    std::fs::write(dir.join("b.txt"), "baz\nbaz\n").unwrap();
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(dir.join("b.txt"), true, window, cx));
    cx.run_until_parked();
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)], "the active file highlights its word");
    let kept = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).find(|editor| editor.model_id == inactive).map(|editor| editor.highlights.clone()));
    assert_eq!(kept, Some(vec![(0, 0..3), (1, 4..7), (2, 0..3)]), "the inactive split keeps its own file's occurrences");
}

/// The recipient guard itself: a same-model recipient in an inactive group whose id the lookup resolves to
/// an editor of another file in the active group (an id outliving its model, as a peek editor's does across
/// files) reaches the share write, and the other file's editor must not receive the active positions.
#[gpui::test]
fn a_stale_recipient_id_does_not_write_into_another_file(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-stale-id", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    std::fs::write(dir.join("b.txt"), "baz\nbaz\n").unwrap();
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(dir.join("b.txt"), true, window, cx));
    cx.run_until_parked();
    workbench.update(cx, |workbench, _| {
        let active = workbench.editors.active().unwrap();
        let model = active.model.clone();
        // The active group's other tab still shows the first file; its id becomes the stale one.
        let stale = workbench.editors.editors.iter().find(|editor| !std::rc::Rc::ptr_eq(&editor.model, &model)).unwrap().model_id;
        for editor in &mut workbench.editors.editors {
            if editor.model_id == stale {
                editor.highlights = vec![(2, 0..3)];
            }
        }
        // The inactive recipient shows the active model, so the share collects it, under the stale id.
        let recipient = workbench.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).next().unwrap();
        recipient.model = model;
        recipient.model_id = stale;
        recipient.highlights = vec![(1, 0..3)];
        workbench.document_highlights.shared = None;
        workbench.share_highlights_with_model_editors();
        let other = workbench.editors.editors.iter().find(|editor| editor.model_id == stale).unwrap();
        assert_eq!(other.highlights, [(2, 0..3)], "the other file's editor receives no positions through the stale id");
    });
}

/// Switching to a model no provider serves while a query is pending abandons that query: the inactive
/// split, which kept the previous cursor's published marks while the query ran, takes its own textual
/// occurrences again instead of keeping those marks for good.
#[gpui::test]
fn abandoning_a_pending_query_reconciles_the_inactive_split(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, dir) = open(cx, "highlights-abandon", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("plaintext")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    // Outside the published ranges: a move inside them would reuse the completed ranges and ask nothing.
    run(&workbench, cx, "cursorEnd");
    let pending: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(pending.len(), 1, "the move outside the ranges starts a new provider query");
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [0, 2], "the split keeps the published marks while the query runs: {shown:?}");
    open_markdown(&workbench, cx, &dir);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)], "the new file highlights its word");
    let split = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).next().map(|editor| editor.highlights.clone()));
    assert_eq!(split, Some(vec![(0, 0..3), (1, 4..7), (2, 0..3)]), "the split highlights its own word again, not the abandoned query's marks");
}


/// A settled provider result published into the inactive split is retired by a model switch too,
/// not only a pending query: completion clears the request handle, so the switch must track the
/// publication itself or the split keeps the previous active cursor's marks for good.
#[gpui::test]
fn switching_after_a_settled_answer_reconciles_the_inactive_split(cx: &mut TestAppContext) {
    for (name, reply, count) in [
        ("highlights-settled-switch", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), 2),
        ("highlights-empty-switch", json!([]), 0),
    ] {
        let (workbench, cx, receiver, dir) = open(cx, name, "foo\nbar foo\nfoo\n");
        run(&workbench, cx, "workbench.action.splitEditorRight");
        workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("plaintext")]));
        run(&workbench, cx, "cursorDown");
        answer(&receiver, "$provideDocumentHighlights", reply, cx);
        let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
        assert_eq!(shown, [count, count], "the settled answer is published into both groups: {shown:?}");
        open_markdown(&workbench, cx, &dir);
        assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)], "the new file highlights its word");
        let split = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).next().map(|editor| editor.highlights.clone()));
        assert_eq!(split, Some(vec![(0, 0..3), (1, 4..7), (2, 0..3)]), "the split highlights its own word again, not the settled answer's marks");
    }
}

/// Switching from a pending query to a file whose language block turns `editor.occurrencesHighlight`
/// `off` abandons that query too: the inactive split of the first file, still enabled, takes its own
/// textual occurrences again instead of keeping the published marks, and the `off` file shows nothing.
#[gpui::test]
fn switching_to_an_off_file_reconciles_the_abandoned_split(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, dir) = open(cx, "highlights-abandon-off", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, cx| {
        workbench.language_features.register(REGISTER, vec![json!(9), json!("plaintext")]);
        let value = json!("off");
        let before = workbench.model_creation_options();
        let change = workbench.settings.lock().unwrap().update_value("editor.occurrencesHighlight", Some(&value), config::service::Target::User, None, &["markdown".to_string()]).unwrap();
        workbench.configuration_changed(&change, before, cx);
    });
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    run(&workbench, cx, "cursorEnd");
    let pending: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(pending.len(), 1, "the move outside the ranges starts a new provider query");
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [0, 2], "the split keeps the published marks while the query runs: {shown:?}");
    open_markdown(&workbench, cx, &dir);
    assert!(workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().occurrences_highlight_off));
    assert!(highlights(&workbench, cx).is_empty(), "the off file highlights nothing");
    let split = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).next().map(|editor| editor.highlights.clone()));
    assert_eq!(split, Some(vec![(0, 0..3), (1, 4..7), (2, 0..3)]), "the split highlights its own word again, not the abandoned query's marks");
    drop(pending);
}

/// wordHighlighter.ts `onDidBlurEditorWidget` retires the query with the display: a provider reply that
/// arrives after the blur does not publish into the inactive same-model split, and the focus returning
/// highlights the word again.
#[gpui::test]
fn a_reply_after_the_blur_does_not_publish_into_the_split(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-blur-reply", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown(cx), [0, 3], "the split keeps its fallback while the query runs: {:?}", shown(cx));
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    assert_eq!(shown(cx), [0, 0], "the blur clears both groups and the delayed reply publishes nothing: {:?}", shown(cx));
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.editor_focus, cx));
    cx.run_until_parked();
    // The returning focus starts a fresh provider query at the unchanged cursor on the second line's `bar`;
    // declining it restores that word's one textual occurrence in both groups.
    answer_each(&receiver, vec![Value::Null], cx);
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.clone()).collect::<Vec<_>>());
    assert_eq!(shown, [[(1, 0..3)], [(1, 0..3)]], "the focus returning highlights the word in both groups");
}

/// Keep the request live until the callback so both answers exercise the editor gate,
/// independently of the earlier cancellation in the configuration listener.
#[gpui::test]
fn a_reply_after_turning_off_writes_no_marks(cx: &mut TestAppContext) {
    for (name, reply) in [
        ("highlights-off-provided", Some(vec![json!({ "range": range(1, 1, 4), "kind": 2 }), json!({ "range": range(3, 1, 4), "kind": 1 })])),
        ("highlights-off-declined", None),
    ] {
        let (workbench, cx, receiver, _) = open(cx, name, "foo\nbar foo\nfoo\n");
        run(&workbench, cx, "workbench.action.splitEditorRight");
        workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
        run(&workbench, cx, "cursorDown");
        let calls: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
        assert_eq!(calls.len(), 1);
        workbench.update(cx, |workbench, cx| {
            let editor = workbench.editors.active_mut().unwrap();
            assert!(editor.cached_word_query().is_some());
            editor.occurrences_highlight_off = true;
            editor.clear_highlights();
            let query = &workbench.document_highlights;
            assert!(query._request.is_some() && query.matches_query(editor));
            let model = query.model.clone().unwrap();
            workbench.document_highlights_answered(query.key, model, reply, cx);
            let query = &workbench.document_highlights;
            assert!(query.key.is_none() && query._request.is_none() && !query.has_query);
            assert!(matches!(query.provider_answer, ProviderAnswer::Unanswered));
            assert!(query.ranges.is_empty());
            assert!(workbench.editors.active().unwrap().highlights.is_empty());
        });
    }
}

/// A complete off/on cycle can reach the same cursor before a single render.
#[gpui::test]
fn disabling_and_reenabling_before_render_requeries_a_cached_word_in_both_splits(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-off-on-split", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer_each(&receiver, vec![json!([])], cx);
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.editors.active().unwrap().cached_word_query().unwrap(), &[(1, 0..3)]);
        workbench.editors.all_tabs().map(|editor| editor.highlights.clone()).collect::<Vec<_>>()
    });
    let empty: Vec<Vec<(usize, Range<usize>)>> = vec![Vec::new(), Vec::new()];
    assert_eq!(shown(cx), empty);
    for answer in [json!([]), Value::Null] {
        set_occurrences(&workbench, cx, "off");
        workbench.read_with(cx, |workbench, _| {
            let query = &workbench.document_highlights;
            assert!(query.key.is_none() && query._request.is_none() && !query.has_query);
            assert!(workbench.editors.all_tabs().all(|editor| editor.occurrences_highlight_off && editor.highlights.is_empty()));
        });
        set_occurrences(&workbench, cx, "singleFile");
        cx.run_until_parked();
        let declined = answer.is_null();
        answer_each(&receiver, vec![answer], cx);
        if declined {
            assert_eq!(shown(cx), [vec![(1, 0..3)], vec![(1, 0..3)]]);
        } else {
            assert_eq!(shown(cx), empty);
        }
    }
}

#[gpui::test]
fn a_disabled_provider_request_is_cancelled_immediately(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-off-waiting", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    let calls: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(calls.len(), 1);
    assert!(workbench.read_with(cx, |workbench, _| workbench.document_highlights._request.is_some()));
    set_occurrences(&workbench, cx, "off");
    workbench.read_with(cx, |workbench, _| {
        let query = &workbench.document_highlights;
        assert!(query.key.is_none() && query._request.is_none() && !query.has_query);
    });
    let _ = calls.into_iter().next().unwrap().reply.unwrap().send(Ok(json!([{ "range": range(1, 1, 4) }])));
    cx.run_until_parked();
    workbench.read_with(cx, |workbench, _| {
        assert!(workbench.editors.all_tabs().all(|editor| editor.highlights.is_empty()));
    });
}

/// Closing a quick input reports the focus return twice: the focus listener starts the provider query
/// and the delayed callback must not drop its key and ask the providers again for the same cursor.
#[gpui::test]
fn a_second_focus_return_keeps_the_pending_query(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-focus-return", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    let pending: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(pending.len(), 1, "the move starts a provider query");
    // The delayed focus-return callback, while that query is still pending.
    workbench.update(cx, |workbench, cx| {
        if workbench.occurrences_highlight_focus_returned()
            && let Some(editor) = workbench.editors.active_mut()
        {
            editor.refresh_highlights();
        }
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 0, "the same pending query is not asked again");
    for call in pending {
        let _ = call.reply.expect("a call").send(Ok(Value::Null));
    }
    cx.run_until_parked();
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [1, 1], "the pending answer still restores the textual fallback in both: {shown:?}");
}

/// Closing a quick input reports the focus return twice, and the first query can settle before the
/// delayed callback: a null answer within the delay restores the textual highlights, and the delayed
/// report must not drop the key and ask again, taking them away. After a blur the next focus return is
/// genuine and queries again.
#[gpui::test]
fn a_second_focus_return_after_a_null_answer_asks_nothing(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-focus-settled", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown(cx), [1, 1], "the null answer restores the textual fallback in both: {:?}", shown(cx));
    // The blur a quick input opening causes, then its close: the delayed callback is scheduled first
    // and captures the generation, the focus listener reports the return at once.
    workbench.update(cx, |workbench, _| {
        workbench.occurrences_highlight_blurred();
        workbench.editors.active_mut().unwrap().clear_highlights();
    });
    let generation = workbench.read_with(cx, |workbench, _| workbench.occurrences_highlight_return_generation());
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.occurrences_highlight_focus_returned(), "the focus return after a blur runs the query again");
        workbench.editors.active_mut().unwrap().refresh_highlights();
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 1, "the focus return asks the providers");
    // The null answer settles before the delayed callback, restoring the textual highlights.
    workbench.update(cx, |workbench, cx| {
        let key = workbench.document_highlights.key;
        let model = workbench.document_highlights.model.clone().expect("the query recorded its model");
        workbench.document_highlights_answered(key, model, None, cx);
    });
    cx.run_until_parked();
    assert_eq!(shown(cx), [1, 1], "the settled null answer restores the textual fallback: {:?}", shown(cx));
    // The delayed callback, and a repeated report of the same return, repeat nothing.
    workbench.update(cx, |workbench, cx| {
        assert!(!workbench.occurrences_highlight_delayed_focus_returned(generation), "the delayed callback repeats no settled query");
        assert!(!workbench.occurrences_highlight_focus_returned(), "the same return is not handled twice");
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 0, "the settled query is not asked again");
    assert_eq!(shown(cx), [1, 1], "the textual highlights stay: {:?}", shown(cx));
    // A later genuine focus return, after another blur, queries again.
    workbench.update(cx, |workbench, _| {
        workbench.occurrences_highlight_blurred();
        workbench.editors.active_mut().unwrap().clear_highlights();
    });
    workbench.update(cx, |workbench, cx| {
        assert!(workbench.occurrences_highlight_focus_returned(), "a genuine focus return after a blur is not deduplicated");
        workbench.editors.active_mut().unwrap().refresh_highlights();
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 1, "the genuine return asks the providers again");
}

/// The first close restores focus immediately. A second close hands focus straight to
/// another picker, so only its own 50 ms timer should restore the textual highlights.
#[gpui::test]
fn a_delayed_focus_return_without_a_provider_waits_for_its_own_timer(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, _) = open(cx, "highlights-focus-timers", "foo\nfoo\n");
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.editor_text_focus_returned(cx);
        window.focus(&workbench.editor_focus, cx);
    });
    cx.run_until_parked();
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)]);
    cx.executor().advance_clock(Duration::from_millis(25));
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| workbench.editor_text_focus_returned(cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(49));
    cx.run_until_parked();
    assert!(highlights(&workbench, cx).is_empty(), "the first return was already handled");
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)], "the delayed query survives the unfocused render");
}

#[gpui::test]
fn a_delayed_focus_return_skips_a_replaced_peek_model(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-focus-peek", "foo\n");
    open_markdown(&workbench, cx, &dir);
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    let generation = workbench.update(cx, |workbench, cx| {
        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("a.txt"), || unreachable!()).editor;
        peek.occurrences_highlight_off = false;
        let at = (peek.model_id, peek.text_model().version_id);
        workbench.editors.drawn = Some(at.0);
        workbench.editor_text_focus_returned(cx);
        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("b.md"), || unreachable!()).editor;
        peek.occurrences_highlight_off = false;
        assert_eq!((peek.model_id, peek.text_model().version_id), at);
        workbench.occurrences_highlight_return_generation()
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    workbench.update(cx, |workbench, _| {
        assert_eq!(workbench.occurrences_highlight_return_generation(), generation);
        assert!(workbench.editors.peek_editor(crate::editor::PeekOwner::References).unwrap().highlights.is_empty());
        workbench.editors.drawn = None;
    });
}

/// The delayed entry point itself (`editor_text_focus_returned`): it captures the return generation
/// when scheduled, the focus listener runs the query and its null answer settles inside the 50 ms
/// delay, and the timer then repeats nothing. An edit before the timer fires stops the delayed
/// query by the model and version guard.
#[gpui::test]
fn the_delayed_focus_return_entry_point_repeats_no_settled_query(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-focus-entry", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown(cx), [1, 1], "the null answer restores the textual fallback in both: {:?}", shown(cx));
    // The quick input opening blurs the editor; its close schedules the delayed callback first and
    // then restores the focus, whose listener runs the query at once.
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    assert_eq!(shown(cx), [0, 0], "the blur clears both groups: {:?}", shown(cx));
    workbench.update(cx, |workbench, cx| workbench.editor_text_focus_returned(cx));
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.editor_focus, cx));
    cx.run_until_parked();
    let pending: Vec<_> = receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").collect();
    assert_eq!(pending.len(), 1, "the focus listener asks the providers");
    // The null answer settles before the delayed callback, restoring the textual highlights.
    for call in pending {
        let _ = call.reply.expect("a call").send(Ok(Value::Null));
    }
    cx.run_until_parked();
    assert_eq!(shown(cx), [1, 1], "the settled null answer restores the textual fallback: {:?}", shown(cx));
    cx.executor().advance_clock(std::time::Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 0, "the delayed callback asks nothing again");
    assert_eq!(shown(cx), [1, 1], "the textual highlights stay: {:?}", shown(cx));
    // An edit by the picked command before the timer fires stops the delayed query.
    workbench.update_in(cx, |workbench, window, cx| window.focus(&workbench.explorer.focus, cx));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        workbench.editor_text_focus_returned(cx);
        workbench.editors.active_mut().unwrap().type_text("x");
    });
    cx.executor().advance_clock(std::time::Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 0, "the edit stops the delayed query");
}

/// A peek editor keeps its id across files: a provider reply for the first file, arriving after the
/// peek switched to another file with the same version and cursor and before the next render, writes
/// neither its ranges nor its textual fallback into the new file. The pending state stays for the
/// render to reconcile the abandoned model's editors with.
#[gpui::test]
fn a_reply_for_the_previous_peek_file_writes_nothing_into_the_new_one(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-peek-switch", "foo\nbar foo\nfoo\n");
    std::fs::write(dir.join("b.txt"), "baz\nbaz\n").unwrap();
    workbench.update_in(cx, |workbench, window, cx| workbench.open_file(dir.join("b.txt"), true, window, cx));
    cx.run_until_parked();
    workbench.update(cx, |workbench, cx| {
        // The query was asked for a.txt; the peek now shows b.txt under the same editor id, at the same
        // cursor, and b.txt highlights its own word.
        let previous = std::rc::Rc::downgrade(&workbench.editors.model("file", &dir.join("a.txt")).expect("a.txt is open").model);
        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("b.txt"), || unreachable!("the model is open")).editor;
        peek.occurrences_highlight_off = false;
        peek.set_selections(vec![Selection::caret(Position::new(1, 0))]);
        peek.refresh_highlights();
        assert_eq!(peek.highlights, [(0, 0..3), (1, 0..3)], "the peek highlights the new file's word");
        let key = Some((peek.model_id, peek.text_model().version_id, peek.selection().head));
        workbench.editors.drawn = Some(peek.model_id);
        workbench.document_highlights.key = key;
        workbench.document_highlights.model = Some(previous.clone());
        workbench.document_highlights._request = Some(cx.spawn(async move |_, _| {}));
        workbench.document_highlights_answered(key, previous.clone(), Some(vec![json!({ "range": range(1, 1, 4), "kind": 2 }), json!({ "range": range(3, 1, 4), "kind": 1 })]), cx);
        let peek = workbench.editors.peek_editor(crate::editor::PeekOwner::References).unwrap();
        assert_eq!(peek.highlights, [(0, 0..3), (1, 0..3)], "the previous file's ranges are not written into the new file");
        assert!(workbench.document_highlights.ranges.is_empty(), "no ranges of the previous file are stored");
        assert!(workbench.document_highlights._request.is_some(), "the pending state stays for the render to reconcile");
        // A declined answer writes no textual fallback of the previous file either.
        workbench.document_highlights_answered(key, previous, None, cx);
        let peek = workbench.editors.peek_editor(crate::editor::PeekOwner::References).unwrap();
        assert_eq!(peek.highlights, [(0, 0..3), (1, 0..3)], "the previous file's textual fallback is not written either");
        workbench.document_highlights._request = None;
        workbench.editors.drawn = None;
    });
}

/// A peek can change models between scheduling a scan and the render that retires the old
/// provider. Both files have the same word, version and cursor under the same editor id.
#[gpui::test]
fn a_new_peek_scan_can_publish_before_the_model_switch_renders(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-peek-scan", "baz\n");
    open_markdown(&workbench, cx, &dir);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.language_features.register(REGISTER, vec![json!(9), json!("plaintext")]);
        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("a.txt"), || unreachable!()).editor;
        peek.occurrences_highlight_off = false;
        peek.refresh_highlights();
        let previous = std::rc::Rc::downgrade(&peek.model);
        workbench.editors.drawn = Some(peek.model_id);
        workbench.run_document_highlights(window, cx);
        assert!(workbench.document_highlights._request.is_some());

        let peek = &mut workbench.editors.show_in_peek_editor(crate::editor::PeekOwner::References, "file", &dir.join("b.md"), || unreachable!()).editor;
        peek.occurrences_highlight_off = false;
        let (id, version, model) = (peek.model_id, peek.text_model().version_id, std::rc::Rc::downgrade(&peek.model));
        let key = Some((id, version, peek.selection().head));
        assert_eq!(workbench.document_highlights.key, key);
        workbench.refresh_highlights_in_background(id, cx);
        workbench.textual_highlights_scanned(id, previous, version, "baz".into(), vec![(0, 0..3)], cx);
        assert_eq!(workbench.document_highlights.textual.len(), 1, "the old scan cannot cancel its replacement");
        assert!(workbench.editors.active().unwrap().highlights.is_empty());
        workbench.textual_highlights_scanned(id, model, version, "baz".into(), vec![(0, 0..3), (1, 0..3)], cx);
        assert_eq!(workbench.editors.active().unwrap().highlights, [(0, 0..3), (1, 0..3)]);
        assert_eq!(workbench.document_highlights.key, key, "the render still needs the old query to reconcile its editors");
        assert!(workbench.document_highlights._request.is_some());
        workbench.refresh_document_highlights(window, cx);
        assert!(workbench.document_highlights._request.is_none());
        assert_eq!(workbench.editors.active().unwrap().highlights, [(0, 0..3), (1, 0..3)]);
        workbench.editors.drawn = None;
    });
}

/// The stored provider ranges belong to the model they were answered for: switching to another file
/// whose cursor lies inside those coordinates does not write them into the new file.
#[gpui::test]
fn switching_the_model_does_not_write_the_old_ranges_into_the_new_file(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, dir) = open(cx, "highlights-switch-ranges", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("plaintext")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (2, 0..3)]);
    open_markdown(&workbench, cx, &dir);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 0..3)], "the new file shows its own occurrences, not the old file's ranges");
}

/// A language change retires a completed result of the old language: both languages keep highlighting
/// enabled and the editor, version and cursor are unchanged, so the provider is asked again and its new
/// answer replaces the old ranges in the active editor and the same-model split alike.
#[gpui::test]
fn a_language_change_retires_the_completed_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-language", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    let shown = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.clone()).collect::<Vec<_>>());
    assert_eq!(shown(cx), [[(0, 0..3), (2, 0..3)], [(0, 0..3), (2, 0..3)]], "the old language's answer is shown in both groups");
    workbench.update(cx, |workbench, cx| {
        let (scheme, path) = {
            let document = workbench.editors.active().unwrap().document();
            (document.scheme.clone(), document.path.clone())
        };
        workbench.set_model_language(&scheme, &path, "markdown", cx);
    });
    cx.run_until_parked();
    // Exactly one new query: the language change asks the providers again at the unchanged cursor.
    answer_each(&receiver, vec![json!([{ "range": range(2, 5, 8), "kind": 1 }])], cx);
    assert_eq!(shown(cx), [[(1, 4..7)], [(1, 4..7)]], "the new language's answer replaces the old ranges in both groups");
}

/// wordHighlighter.ts with a provider: its occurrences replace the textual ones, Write drawn strong.
#[gpui::test]
fn a_document_highlight_provider_replaces_the_textual_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(3, 1, 4), "kind": 1 }]), cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (2, 0..3)]);
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.word_highlight_colors(0, &(0..3)).0, workbench.theme.color("editor.wordHighlightStrongBackground"));
        assert_eq!(workbench.word_highlight_colors(2, &(0..3)).0, workbench.theme.color("editor.wordHighlightBackground"));
        let ruler_lines = |workbench: &Workbench| workbench.word_highlight_ruler_lines(workbench.editors.active().unwrap()).map(|(lines, _)| lines);
        assert_eq!(ruler_lines(workbench), [vec![], vec![(2, 2)], vec![(0, 0)]]);
    });
    // An editor whose highlights left the provider's list (one dropped) finds each kind by its range.
    workbench.update(cx, |workbench, _| {
        workbench.editors.active_mut().unwrap().highlights.remove(0);
        assert_eq!(workbench.word_highlight_ruler_lines(workbench.editors.active().unwrap()).map(|(lines, _)| lines), [vec![], vec![(2, 2)], vec![]]);
    });
}

/// wordHighlighter.test.ts "keeps the first answer when merging is disabled" and "an empty answer still stops the
/// default provider search": the first array in score order wins, even empty.
#[gpui::test]
fn the_first_answer_wins_and_an_empty_one_stops_the_textual_fallback(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-first", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| {
        workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]);
        workbench.language_features.register(REGISTER, vec![json!(10), json!("plaintext")]);
    });
    run(&workbench, cx, "cursorDown");
    answer_each(&receiver, vec![json!([{ "range": range(3, 1, 4) }]), json!([{ "range": range(1, 1, 4) }])], cx);
    assert_eq!(highlights(&workbench, cx), [(2, 0..3)]);
    run(&workbench, cx, "cursorTop");
    answer_each(&receiver, vec![json!([]), json!([{ "range": range(1, 1, 4) }])], cx);
    assert!(highlights(&workbench, cx).is_empty());
}

/// "preserves textual fallback after a declined answer when merging is disabled": every provider answers null, so
/// the textual occurrences stay.
#[gpui::test]
fn declined_answers_keep_the_textual_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-declined", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    assert_eq!(highlights(&workbench, cx), [(1, 0..3)]);
}

/// "queries different priorities concurrently and deduplicates ranges in provider order" and "does not use textual
/// fallback when a matching provider returns null": with `editor.occurrencesHighlightFromAllProviders` the answers
/// merge, and no answer leaves no highlights.
#[gpui::test]
fn merging_asks_every_provider_and_drops_duplicate_ranges(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-merge", "foo\nbar foo\nfoo\nbaz");
    workbench.update(cx, |workbench, _| {
        let value = json!(true);
        workbench.settings.lock().unwrap().update_value("editor.occurrencesHighlightFromAllProviders", Some(&value), config::service::Target::User, None, &[]).unwrap();
        workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]);
        workbench.language_features.register(REGISTER, vec![json!(10), json!("plaintext")]);
    });
    run(&workbench, cx, "cursorDown");
    answer_each(&receiver, vec![json!([{ "range": range(1, 1, 4) }, { "range": range(2, 5, 8) }]), json!([{ "range": range(2, 5, 8) }, { "range": range(3, 1, 4) }])], cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)]);
    run(&workbench, cx, "cursorBottom");
    answer_each(&receiver, vec![Value::Null, Value::Null], cx);
    assert!(highlights(&workbench, cx).is_empty());
}

/// `_executeDocumentHighlights` without providers answers the textual occurrences, kind Text.
#[gpui::test]
fn execute_document_highlights_falls_back_to_the_textual_provider(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, dir) = open(cx, "highlights-execute", "foo\nbar foo\n");
    let uri = json!({ "scheme": "file", "path": dir.join("a.txt").to_string_lossy() });
    let outcome = workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("_executeDocumentHighlights", vec![uri, json!({ "lineNumber": 2, "column": 6 })], window, cx));
    cx.run_until_parked();
    let Outcome::Pending(mut result) = outcome else { panic!("the answer comes later") };
    let answer = result.try_recv().unwrap().unwrap().unwrap();
    assert_eq!(answer, json!([{ "range": range(1, 1, 4), "kind": 0 }, { "range": range(2, 5, 8), "kind": 0 }]));
}

fn cursor(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> (usize, usize) {
    workbench.read_with(cx, |workbench, _| {
        let head = workbench.editors.active().unwrap().selection().head;
        (head.line, head.column)
    })
}

/// wordHighlighter.ts `ctxHasWordHighlights` and `WordHighlightNavigationAction`: with the word under the cursor
/// highlighted, F7 moves to the start of the next highlight and Shift+F7 to the previous one, both wrapping; the screen
/// reader hears the line and the count. Without highlights the key is false and F7 does nothing.
#[gpui::test]
fn f7_and_shift_f7_go_through_the_word_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, _, dir) = open(cx, "highlights-navigation", "foo bar foo\n\nfoo\n");
    workbench.update_in(cx, |workbench, _, _| workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), dir.join("keybindings.json")));
    cx.run_until_parked();
    let has_highlights = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, _| workbench.key_context(window)["hasWordHighlights"].clone());
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (0, 8..11), (2, 0..3)]);
    assert_eq!(has_highlights(cx), true);
    cx.simulate_keystrokes("f7");
    cx.run_until_parked();
    assert_eq!(cursor(&workbench, cx), (0, 8));
    let alert = workbench.read_with(cx, |workbench, _| workbench.accessibility.alert.clone().map(|(message, _)| message));
    assert_eq!(alert.as_deref(), Some("foo bar foo, 2 of 3 for 'foo'"));
    cx.simulate_keystrokes("f7");
    cx.run_until_parked();
    assert_eq!(cursor(&workbench, cx), (2, 0));
    cx.simulate_keystrokes("f7");
    cx.run_until_parked();
    assert_eq!(cursor(&workbench, cx), (0, 0), "wraps to the first");
    cx.simulate_keystrokes("shift-f7");
    cx.run_until_parked();
    assert_eq!(cursor(&workbench, cx), (2, 0), "wraps to the last");
    run(&workbench, cx, "editor.action.wordHighlight.prev");
    assert_eq!(cursor(&workbench, cx), (0, 8));
    run(&workbench, cx, "cursorTop");
    run(&workbench, cx, "cursorDown");
    assert!(highlights(&workbench, cx).is_empty(), "no word on the empty line");
    assert_eq!(has_highlights(cx), false);
    run(&workbench, cx, "editor.action.wordHighlight.next");
    assert_eq!(cursor(&workbench, cx), (1, 0));
}

/// `editor.action.wordHighlight.trigger` forces a fresh word highlight query at the active cursor.
#[gpui::test]
fn word_highlight_trigger_command_refreshes_highlights(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-trigger", "foo\nbar foo\n");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "editor.action.wordHighlight.trigger");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(1, 1, 4), "kind": 2 }, { "range": range(2, 5, 8), "kind": 1 }]), cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7)]);

    // Trigger again inside an existing highlight. The provider's new answer must replace the old ranges.
    run(&workbench, cx, "editor.action.wordHighlight.trigger");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(2, 5, 8), "kind": 1 }]), cx);
    assert_eq!(highlights(&workbench, cx), [(1, 4..7)]);
}

/// wordHighlighter.ts `getOccurrencesAtPosition`: when the scan finishes first, only a declined
/// provider answer restores the cached occurrences. An explicit empty array suppresses them.
#[gpui::test]
fn a_scan_before_the_provider_answer_restores_only_a_declined_query(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-scan-before-answer", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    for (reply, expected) in [(Value::Null, vec![(1, 0..3)]), (json!([]), Vec::new())] {
        workbench.update_in(cx, |workbench, window, cx| {
            // Each split takes over with shared marks and no cached query for its own cursor.
            let group = workbench.editors.other_groups[0].id;
            let split = &mut workbench.editors.other_groups[0].editors[0];
            split.occurrences_highlight_off = true;
            split.set_selections(vec![Selection::caret(Position::new(1, 0))]);
            workbench.share_highlights_with_model_editors();
            workbench.activate_group(group);
            workbench.refresh_document_highlights(window, cx);
            assert_eq!(workbench.document_highlights.textual.len(), 1, "the split needs a scan");
            assert!(workbench.document_highlights._request.is_some());
        });
        // Drain the scan while the host still holds the provider reply.
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert!(workbench.document_highlights.textual.is_empty());
            assert!(workbench.document_highlights._request.is_some());
            let editor = workbench.editors.active().unwrap();
            assert!(editor.highlights.is_empty(), "the pending provider owns the display");
            assert_eq!(editor.cached_word_query().unwrap(), &[(1, 0..3)]);
        });
        answer_each(&receiver, vec![reply], cx);
        workbench.read_with(cx, |workbench, _| {
            for editor in workbench.editors.all_tabs() {
                assert_eq!(editor.highlights, expected);
            }
        });
    }
}

/// A decline before the textual scan completes settles the same query. Publishing the scan
/// must neither start another provider call nor leave the other split with the old word.
#[gpui::test]
fn a_decline_before_the_scan_keeps_the_query_and_shares_the_fallback(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-decline-before-scan", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]);
        let group = workbench.editors.other_groups[0].id;
        let split = &mut workbench.editors.other_groups[0].editors[0];
        split.occurrences_highlight_off = true;
        split.set_selections(vec![Selection::caret(Position::new(1, 0))]);
        workbench.share_highlights_with_model_editors();
        workbench.activate_group(group);
        workbench.refresh_document_highlights(window, cx);
        assert!(workbench.document_highlights._request.is_some());
        assert_eq!(workbench.document_highlights.textual.len(), 1);
        let key = workbench.document_highlights.key;
        let model = std::rc::Rc::downgrade(&workbench.editors.active().unwrap().model);
        workbench.document_highlights_answered(key, model, None, cx);
    });
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.refresh_document_highlights(window, cx);
        assert!(workbench.document_highlights.textual.is_empty());
        assert!(workbench.document_highlights._request.is_none());
        for editor in workbench.editors.all_tabs() {
            assert_eq!(editor.highlights, vec![(1, 0..3)]);
        }
    });
    assert_eq!(receiver.try_iter().filter(|message| message.method == "$provideDocumentHighlights").count(), 1);
}

/// An explicit empty provider answer owns the display: a background textual scan landing after it
/// fills the cache only and does not restore the textual occurrences or drop the query key.
#[gpui::test]
fn a_scan_landing_after_an_empty_answer_restores_nothing(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-empty-scan", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([]), cx);
    assert!(highlights(&workbench, cx).is_empty(), "the explicit empty answer shows nothing");
    workbench.update(cx, |workbench, cx| {
        let editor = workbench.editors.active().unwrap();
        let (id, version, model) = (editor.model_id, editor.text_model().version_id, std::rc::Rc::downgrade(&editor.model));
        let key = workbench.document_highlights.key;
        workbench.textual_highlights_scanned(id, model, version, "bar".to_string(), vec![(1, 0..3)], cx);
        assert!(workbench.editors.active().unwrap().highlights.is_empty(), "the late scan does not take ownership back");
        assert_eq!(workbench.document_highlights.key, key, "the settled query key stays");
    });
}

/// An explicit empty answer for one cursor cannot suppress a scan for a different cursor
/// in another editor of that model, even before the next render updates the query.
#[gpui::test]
fn a_split_scan_before_the_takeover_render_ignores_the_previous_empty_answer(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-split-scan", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer_each(&receiver, vec![json!([])], cx);
    workbench.update(cx, |workbench, cx| {
        workbench.activate_group(workbench.editors.other_groups[0].id);
        let editor = workbench.editors.active().unwrap();
        assert!(editor.highlights.is_empty());
        let (id, version, model) = (editor.model_id, editor.text_model().version_id, std::rc::Rc::downgrade(&editor.model));
        workbench.textual_highlights_scanned(id, model, version, "foo".into(), vec![(0, 0..3), (1, 4..7), (2, 0..3)], cx);
        assert_eq!(workbench.editors.active().unwrap().highlights, [(0, 0..3), (1, 4..7), (2, 0..3)]);
    });
    cx.run_until_parked();
    answer_each(&receiver, vec![Value::Null], cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)]);
}

#[gpui::test]
fn switching_enabled_modes_preserves_the_origin_of_an_empty_split_answer(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-enabled-switch", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer_each(&receiver, vec![json!([])], cx);
    set_occurrences(&workbench, cx, "multiFile");
    workbench.update(cx, |workbench, cx| {
        workbench.activate_group(workbench.editors.other_groups[0].id);
        cx.notify();
    });
    cx.run_until_parked();
    answer_each(&receiver, vec![Value::Null], cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)]);
}

#[gpui::test]
fn a_split_taking_over_without_a_provider_refreshes_its_own_word(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, _) = open(cx, "highlights-local-takeover", "foo\nbar foo\n\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    for line in [1, 2] {
        run(&workbench, cx, "cursorDown");
        assert_eq!(highlights(&workbench, cx), if line == 1 { vec![(1, 0..3)] } else { Vec::new() });
        for switch_to_foo in [true, false] {
            workbench.update(cx, |workbench, cx| {
                let group = workbench.editors.other_groups[0].id;
                workbench.activate_group(group);
                cx.notify();
            });
            cx.run_until_parked();
            if switch_to_foo {
                workbench.read_with(cx, |workbench, _| {
                    for editor in workbench.editors.all_tabs() {
                        assert_eq!(editor.highlights, [(0, 0..3), (1, 4..7), (3, 0..3)]);
                    }
                });
            }
        }
    }
}

/// A split taking over without a cursor move shows the previous active editor's published marks;
/// when every provider declines its query, its own textual occurrences come back, not the borrowed
/// marks.
#[gpui::test]
fn a_taking_over_split_restores_its_own_fallback(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, _) = open(cx, "highlights-takeover", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", json!([{ "range": range(2, 1, 4), "kind": 1 }]), cx);
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.clone()).collect::<Vec<_>>());
    assert_eq!(shown, [[(1, 0..3)], [(1, 0..3)]], "the published marks show in both groups: {shown:?}");
    // The other group takes over with its cursor still on `foo`, outside the published ranges.
    workbench.update(cx, |workbench, cx| {
        let group = workbench.editors.other_groups[0].id;
        workbench.activate_group(group);
        cx.notify();
    });
    cx.run_until_parked();
    answer_each(&receiver, vec![Value::Null], cx);
    assert_eq!(highlights(&workbench, cx), [(0, 0..3), (1, 4..7), (2, 0..3)], "the taking-over split highlights its own word");
}

/// A settings change keeps the publication record of a settled declined query: switching models
/// afterwards still reconciles the inactive split that shows the shared textual fallback.
#[gpui::test]
fn a_setting_change_keeps_the_publication_for_the_switch(cx: &mut TestAppContext) {
    let (workbench, cx, receiver, dir) = open(cx, "highlights-setting-publication", "foo\nbar foo\nfoo\n");
    run(&workbench, cx, "workbench.action.splitEditorRight");
    workbench.update(cx, |workbench, _| workbench.language_features.register(REGISTER, vec![json!(9), json!("*")]));
    run(&workbench, cx, "cursorDown");
    answer(&receiver, "$provideDocumentHighlights", Value::Null, cx);
    let shown = workbench.read_with(cx, |workbench, _| workbench.editors.all_tabs().map(|editor| editor.highlights.len()).collect::<Vec<_>>());
    assert_eq!(shown, [1, 1], "the declined answer shares the textual fallback: {shown:?}");
    workbench.update(cx, |workbench, cx| {
        let value = json!("multiFile");
        let before = workbench.model_creation_options();
        let change = workbench.settings.lock().unwrap().update_value("editor.occurrencesHighlight", Some(&value), config::service::Target::User, None, &[]).unwrap();
        workbench.configuration_changed(&change, before, cx);
    });
    cx.run_until_parked();
    open_markdown(&workbench, cx, &dir);
    let split = workbench.read_with(cx, |workbench, _| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).next().map(|editor| editor.highlights.clone()));
    assert_eq!(split, Some(vec![(0, 0..3), (1, 4..7), (2, 0..3)]), "the split highlights its own word again after the setting change and switch");
}

/// A textual scan landing after the editor blurred restores nothing, and the scan entries of a
/// closed editor are pruned instead of retaining their snapshot tasks.
#[gpui::test]
fn a_scan_after_the_blur_and_a_closed_editor_scan_are_dropped(cx: &mut TestAppContext) {
    let (workbench, cx, _receiver, _) = open(cx, "highlights-blur-scan", "foo\nbar foo\nfoo\n");
    workbench.update(cx, |workbench, cx| {
        // Move while highlighting is off so set_selections leaves the new word uncached.
        let editor = workbench.editors.active_mut().unwrap();
        editor.occurrences_highlight_off = true;
        editor.set_selections(vec![Selection::caret(Position::new(1, 0))]);
        editor.occurrences_highlight_off = false;
        let id = editor.model_id;
        workbench.refresh_highlights_in_background(id, cx);
        assert_eq!(workbench.document_highlights.textual.len(), 1, "the scan is scheduled");
        workbench.occurrences_highlight_blurred();
        workbench.editors.active_mut().unwrap().clear_highlights();
        assert!(workbench.document_highlights.textual.is_empty(), "the blur drops the running scan");
    });
    cx.run_until_parked();
    assert!(highlights(&workbench, cx).is_empty(), "the dropped scan restores nothing after the blur");
    workbench.update(cx, |workbench, cx| {
        let id = workbench.editors.active().unwrap().model_id;
        workbench.refresh_highlights_in_background(id, cx);
        assert_eq!(workbench.document_highlights.textual.len(), 1, "the scan is scheduled again");
        workbench.editors.close(0);
        workbench.prune_textual_scans();
        assert!(workbench.document_highlights.textual.is_empty(), "the closed editor's scan entry is pruned");
    });
}
