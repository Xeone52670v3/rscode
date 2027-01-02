//! wordHighlighter.ts with extension `DocumentHighlightProvider`s: where a provider serves the model, its occurrences
//! (Text, Read, Write) replace the textual word highlights the editor computes on an explicit cursor move. The
//! textual provider (textualHighlightProvider.ts) is the editor's own `refresh_highlights`, the last in score order.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Weak;

use futures::channel::oneshot;
use gpui::{AppContext, Context, Rgba, Task, Window};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;
use crate::editor::{OpenEditor, Position, Reveal, Selection, SharedModel, TextModel, VerticalReveal, WordOccurrences, char_column, utf16_column};
use crate::language_features::Candidate;
use crate::workbench::editor_options::{OCCURRENCES_HIGHLIGHT, OCCURRENCES_HIGHLIGHT_FROM_ALL_PROVIDERS};
use crate::workbench::model_events::Cursor;

const REGISTER: &str = "$registerDocumentHighlightProvider";
const TEXT: u64 = 0;
const WRITE: u64 = 2;

type Answer = Result<Result<Value, Value>, oneshot::Canceled>;

const SCAN_LINES: usize = 512;
const SCAN_BYTES: usize = 64 * 1024;

#[cfg(test)]
thread_local! {
    static HIGHLIGHT_SNAPSHOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One reusable transfer buffer per scan. Only the worker searches it. The next snapshot
/// starts at the first unconsumed byte, so even one very long line fits in bounded steps.
struct HighlightScan {
    occurrences: WordOccurrences<String>,
    byte: usize,
    text: String,
    ends: Vec<usize>,
}

impl HighlightScan {
    fn new(word: String) -> Self {
        // pattern_word_at_byte searches at most 1000 chars. Even with the overlap and
        // a four-byte neighbour, a fragment always advances on a long line.
        debug_assert!(word.len() + 4 <= SCAN_BYTES);
        Self { occurrences: WordOccurrences::new(word), byte: 0, text: String::new(), ends: Vec::new() }
    }

    /// Copies complete lines and possibly a prefix of one more. Returns true at EOF.
    fn snapshot(&mut self, lines: &[String]) -> bool {
        #[cfg(test)]
        HIGHLIGHT_SNAPSHOTS.set(HIGHLIGHT_SNAPSHOTS.get() + 1);
        self.text.clear();
        self.ends.clear();
        let lines = &lines[self.occurrences.line..];
        let mut byte = self.byte;
        for line in lines.iter().take(SCAN_LINES) {
            let rest = &line[byte..];
            let available = SCAN_BYTES - self.text.len();
            if rest.len() > available {
                self.text.push_str(&rest[..rest.floor_char_boundary(available)]);
                return false;
            }
            self.text.push_str(rest);
            self.ends.push(self.text.len());
            byte = 0;
        }
        self.ends.len() == lines.len()
    }

    fn search(&mut self) {
        let mut start = 0;
        for &end in &self.ends {
            self.occurrences.scan_line(&self.text[start..end], true);
            if self.occurrences.done() {
                return;
            }
            self.byte = 0;
            start = end;
        }
        if start < self.text.len() {
            self.byte += self.occurrences.scan_line(&self.text[start..], false);
        }
    }
}

#[derive(Default)]
pub(super) struct DocumentHighlights {
    /// The model `key` and `ranges` belong to, by identity: an editor id alone does not name it, a peek
    /// editor keeps its id across files, so a model switch under the same id, version and cursor is
    /// still a switch and the stored ranges are another file's positions. Weak, so a closed model
    /// is not retained by the query state.
    model: Option<Weak<RefCell<TextModel>>>,
    /// The query the providers were asked for: the editor, its version and the cursor.
    key: Option<(u32, u32, Position)>,
    /// The providers' occurrences of the model: line, char columns and `DocumentHighlightKind`.
    ranges: Vec<(usize, Range<usize>, u64)>,
    /// Whether the last refresh left a query running or highlights shown (`WordHighlighter.query`); a blur of the
    /// editor clears them (`editor_widget_blurred`).
    has_query: bool,
    /// `editor.occurrencesHighlight` is `off` for the editor named by model, path and language, cached: render
    /// reads it every frame and a settings-derived value is kept until the settings change
    /// (docs/performance.md rule 3), which `configuration_changed` signals by dropping it.
    off: Option<(u32, PathBuf, String, bool)>,
    /// What `share_highlights_with_model_editors` last shared: the active editor and its model version, the
    /// `off` flag, the highlights generation and the editors they went to, each with the generation the
    /// share left it at. Render runs it every frame; an unchanged share is skipped by comparing the
    /// generations, not every occurrence (docs/performance.md). A recipient that changed its own
    /// highlights since (a selection in the same file's peek editor) no longer matches and is shared again.
    shared: Option<(u32, u32, bool, u64, Vec<(u32, u64)>)>,
    /// The setting changed since the last render: every editor, inactive groups and other files among them,
    /// is checked against its own value once, so none keeps highlights the new value turns `off`.
    off_sweep: bool,
    /// The focus return already handled, by model identity and query key: closing a quick input reports
    /// it twice, once from the focus listener and once from the delayed callback, and the second report
    /// must not repeat the query even when the first one's answer already settled (a null answer restores
    /// the textual highlights the repeat would take away again). A blur clears it, so a later genuine
    /// focus return runs the query again; a model switch, a setting change and the trigger action clear
    /// it with the query state they retire.
    returned: Option<(Weak<RefCell<TextModel>>, (u32, u32, Position))>,
    /// How many focus returns were handled: the delayed callback of a quick input close captures it when
    /// scheduled and does nothing when the focus listener handled the return meanwhile, whatever the
    /// cursor did in between.
    return_generation: u64,
    /// The model whose occurrences the share last published into its other editors, by identity,
    /// independently of whether a provider query is still running: a settled result clears the
    /// request handle, so without this a switch to another model would skip the old recipients and
    /// an inactive split would keep the previous active cursor's marks for good. Cleared when the
    /// share suppresses the model or the old recipients are reconciled. A provider returning
    /// an empty list still replaces the other cursors' textual occurrences.
    published: Option<Weak<RefCell<TextModel>>>,
    /// Uncached textual scans running off the render path, by editor: re-enabling the setting, the
    /// inactive sweep, a language change and reconciling an abandoned model refresh editors whose
    /// word query may never have run (the file opened while `off`), and scanning each whole
    /// document synchronously in render would stall the UI on large files. A newer scan of the
    /// same editor replaces (and cancels) the older one.
    textual: HashMap<u32, PendingScan>,
    /// The answer for the stored key. A declined request uses the text scan, even if it is
    /// still running. A provided list owns the display even when empty.
    provider_answer: ProviderAnswer,
    _request: Option<Task<()>>,
}

struct PendingScan {
    model: Weak<RefCell<TextModel>>,
    task: Task<()>,
    seen: bool,
}

#[derive(Default, PartialEq, Eq)]
enum ProviderAnswer {
    #[default]
    Unanswered,
    Declined,
    Provided,
}

impl DocumentHighlights {
    /// Keep the model and its publication until the next share or model switch
    /// reconciles the splits. The focus return generation also outlives a query.
    fn retire_query(&mut self) {
        self.key = None;
        self.ranges.clear();
        self.provider_answer = ProviderAnswer::Unanswered;
        self._request = None;
        self.has_query = false;
    }

    /// A scan or a focus event can precede the render that notices a new model or active split.
    /// A peek editor keeps its id across models, and splits share a model but have separate cursors.
    fn matches_query(&self, editor: &OpenEditor) -> bool {
        self.key == Some((editor.model_id, editor.text_model().version_id, editor.selection().head))
            && self.model.as_ref().and_then(Weak::upgrade).is_some_and(|model| std::rc::Rc::ptr_eq(&model, &editor.model))
    }
}

impl Workbench {
    pub(super) fn register_document_highlight_commands(&mut self) {
        // `WordHighlightNavigationAction` (F7 and Shift+F7), whose precondition `hasWordHighlights` holds while the
        // editor shows highlights.
        for (id, next) in [("editor.action.wordHighlight.next", true), ("editor.action.wordHighlight.prev", false)] {
            self.commands.register(id, move |workbench, _, _, cx| {
                workbench.move_to_word_highlight(next, cx);
                Outcome::done()
            });
        }
        // `_executeDocumentHighlights` (registerModelAndPositionCommand): the occurrences at a position of a model.
        self.register_model_command("_executeDocumentHighlights", |workbench, args, cx| {
            let (Some(uri), Some(position)) = (args.first(), args.get(1)) else { return Outcome::error("Illegal argument") };
            let Ok((scheme, path)) = super::host_requests::uri_parts(uri) else { return Outcome::error("Illegal argument") };
            let Some(editor) = workbench.editors.model(scheme, &path) else {
                return Outcome::error("Illegal argument");
            };
            let request = workbench.occurrences_at_position(editor, position.clone());
            let textual = textual_highlights(editor, &workbench.languages, position);
            let (sender, receiver) = oneshot::channel();
            cx.spawn(async move |_, _| {
                let answer = match request {
                    Some(request) => request.await,
                    None => None,
                };
                let _ = sender.send(Ok(Value::Array(answer.unwrap_or(textual))));
            })
            .detach();
            Outcome::Pending(receiver)
        });
        // `TriggerWordHighlightAction` (wordHighlighter.ts): trigger a fresh word highlight query at the active cursor.
        self.commands.register("editor.action.wordHighlight.trigger", |workbench, _, _, cx| {
            // No highlighter to trigger when `editor.occurrencesHighlight` is `off`.
            if workbench.editors.active().is_some_and(|editor| workbench.editor_option(editor, &OCCURRENCES_HIGHLIGHT) == "off") {
                return Outcome::done();
            }
            workbench.document_highlights.key = None;
            workbench.document_highlights.ranges.clear();
            workbench.document_highlights.returned = None;
            workbench.document_highlights.has_query = true;
            if let Some(editor) = workbench.editors.active_mut() {
                editor.refresh_highlights();
            }
            cx.notify();
            Outcome::done()
        });
    }

    /// wordHighlighter.ts `moveNext` and `moveBack`: the cursor to the start of the highlight after (before) the one
    /// holding it, wrapping, revealed in the center when outside the viewport; the screen reader hears the line and
    /// which highlight of how many it is. JavaScript's `%` keeps `moveBack` from a cursor in no highlight at the last
    /// but one, as upstream.
    fn move_to_word_highlight(&mut self, next: bool, cx: &mut Context<Self>) {
        let viewport = self.editors.viewport;
        let Some(editor) = self.editors.active() else { return };
        // `Range.compareRangesUsingStarts`.
        let mut highlights = editor.highlights.clone();
        if highlights.is_empty() {
            return;
        }
        highlights.sort_by_key(|(line, columns)| (*line, columns.start, columns.end));
        let head = editor.selection().head;
        let index = highlights.iter().position(|(line, columns)| *line == head.line && columns.start <= head.column && head.column <= columns.end).map_or(-1, |index| index as isize);
        let count = highlights.len() as isize;
        let target = if next { (index + 1) % count } else { (index - 1 + count) % count };
        let (line, columns) = highlights[target.max(0) as usize].clone();
        let (start, end) = (Position::new(line, columns.start), Position::new(line, columns.end));
        let document = editor.document();
        let line_content = document.lines[line].clone();
        let word = document.word_at(&self.languages, line, columns.start).map(|word| line_content.chars().skip(word.start).take(word.len()).collect::<String>());
        drop(document);
        let editor = self.editors.active_mut().expect("checked above");
        editor.set_selections(vec![Selection { anchor: start, head: start }]);
        editor.reveal_range(start, end, VerticalReveal::CenterIfOutsideViewport, viewport);
        self.editor_cursor_changed(Cursor { moved: true, source: "api", reveal: Reveal::Nothing }, cx);
        self.editor_scrolled(cx);
        if let Some(word) = word {
            self.aria_alert(&format!("{line_content}, {} of {count} for '{word}'", target + 1));
        }
    }

    /// `getOccurrencesAtPosition` over the extension providers: `None` when none serves the model; the future gives
    /// `None` when every provider declined (null), which leaves the textual provider to answer. With
    /// `editor.occurrencesHighlightFromAllProviders` every provider is asked and the answers merged without
    /// duplicate ranges; else the first provider in score order whose answer is an array wins, even an empty one.
    fn occurrences_at_position(&self, editor: &OpenEditor, position: Value) -> Option<impl Future<Output = Option<Vec<Value>>> + use<>> {
        let uri = editor.document().uri();
        let candidate = Candidate { uri: &uri, language: &editor.document().language_id };
        let handles: Vec<u64> = self.language_features.ordered(REGISTER, &candidate).iter().map(|registration| registration.handle).collect();
        if handles.is_empty() {
            return None;
        }
        let merge = self.editor_option(editor, &OCCURRENCES_HIGHLIGHT_FROM_ALL_PROVIDERS);
        let calls: Vec<_> = handles.iter().map(|handle| self.host.call_cancellable("ExtHostLanguageFeatures", "$provideDocumentHighlights", vec![json!(handle), uri.clone(), position.clone()])).collect();
        Some(async move {
            match merge {
                true => Some(merge_highlights(futures::future::join_all(calls).await)),
                false => {
                    for call in calls {
                        if let Ok(Ok(Value::Array(highlights))) = call.await {
                            return Some(highlights);
                        }
                    }
                    None
                }
            }
        })
    }

    /// Run on every render after the editor's textual highlights: a new word query asks the providers; a cursor
    /// inside the shown occurrences keeps them (`_run`).
    pub(super) fn refresh_document_highlights(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.prune_textual_scans();
        if self.document_highlights.off_sweep {
            self.document_highlights.off_sweep = false;
            self.sweep_occurrences_highlight_off(cx);
        }
        // wordHighlighter.ts `createWordHighlighterIfPossible`: `editor.occurrencesHighlight: "off"` makes no
        // highlighter, so no provider is queried and the shared state is dropped; the textual scan has its
        // own gate in `refresh_highlights`, which editor paths reach without this refresh. Turning it back
        // on queries the word at the cursor again.
        if self.editors.active().is_some() {
            let off = self.occurrences_highlight_off();
            if off && self.abandoned_publication() {
                // A pending query or a settled publication of another model is abandoned by this switch,
                // and the share below only reaches the active model: reconcile the abandoned model's
                // editors before the request is cancelled, or its inactive split keeps the previous
                // cursor's published marks while this editor stays `off`. The same model's split is
                // left to the share, which clears it.
                let active = self.editors.active().expect("checked above").model.clone();
                if let Some(previous) = self.document_highlights.model.as_ref().and_then(Weak::upgrade)
                    && !std::rc::Rc::ptr_eq(&previous, &active)
                {
                    self.reconcile_abandoned_highlights(&previous, cx);
                }
            }
            let editor = self.editors.active_mut().expect("checked above");
            let was_off = std::mem::replace(&mut editor.occurrences_highlight_off, off);
            if off {
                editor.clear_highlights();
                self.document_highlights.retire_query();
                self.share_highlights_with_model_editors();
                return;
            }
            if was_off {
                // The word query may never have run (the file opened while `off`): an uncached scan
                // runs in the background, not in this render, and the provider query starts once it
                // lands (`textual_highlights_scanned` drops the stored key).
                let id = editor.model_id;
                self.refresh_highlights_in_background(id, cx);
            }
        }
        self.run_document_highlights(window, cx);
        self.share_highlights_with_model_editors();
        let shown = self.editors.active().is_some_and(|editor| !editor.highlights.is_empty());
        self.document_highlights.has_query = shown || self.document_highlights._request.is_some();
    }

    /// The cached `editor.occurrencesHighlight: "off"` of the active editor, read from the settings only when
    /// the cache holds another editor (model, path or language) or `configuration_changed` dropped it.
    fn occurrences_highlight_off(&mut self) -> bool {
        let editor = self.editors.active().expect("checked by the caller");
        let document = editor.document();
        if let Some((model_id, path, language, off)) = &self.document_highlights.off
            && *model_id == editor.model_id
            && path == &document.path
            && language == &document.language_id
        {
            return *off;
        }
        let off = self.editor_option(editor, &OCCURRENCES_HIGHLIGHT) == "off";
        let key = (editor.model_id, document.path.clone(), document.language_id.clone(), off);
        drop(document);
        self.document_highlights.off = Some(key);
        off
    }

    /// `onDidChangeConfiguration` for `editor.occurrencesHighlight`, in a language block too: the cached value
    /// is read again on the next render. Every editor whose own value is `off` is suppressed at once, inactive
    /// groups among them, so a host selection before that render does not run a textual scan the new value
    /// turns `off`. An editor the value turns back on keeps its flag until the render, whose `was_off`
    /// transition refreshes it and queries the providers again.
    pub(super) fn occurrences_highlight_setting_changed(&mut self) {
        self.document_highlights.off = None;
        self.document_highlights.off_sweep = true;
        self.document_highlights.returned = None;
        // The publication record stays: a settled declined query shared its textual fallback into
        // the other editors with the request handle and the provider ranges both empty, so dropping
        // the record here would skip their reconcile on the next model switch. Keep the
        // source and target generations too if the setting leaves this model enabled.
        let values: Vec<u32> = self
            .editors
            .code_editors()
            .chain(self.editors.other_groups.iter().flat_map(|group| &group.editors))
            .filter(|editor| self.editor_option(editor, &OCCURRENCES_HIGHLIGHT) == "off")
            .map(|editor| editor.model_id)
            .collect();
        for id in values {
            self.document_highlights.textual.remove(&id);
            let editor = match self.editors.code_editor_mut(id) {
                Some(editor) => Some(editor),
                None => self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == id),
            };
            if let Some(editor) = editor {
                // Both changes can arrive before the next render. A cached word must
                // ask again even if the previous provider answered with an empty list.
                // A language override for a different file leaves the live query alone.
                if self.document_highlights.model.as_ref().is_some_and(|model| model.as_ptr() == std::rc::Rc::as_ptr(&editor.model)) {
                    self.document_highlights.retire_query();
                    self.document_highlights.shared = None;
                }
                editor.occurrences_highlight_off = true;
                editor.clear_highlights();
            }
        }
    }

    /// wordHighlighter.ts `onDidBlurEditorWidget`: the display is cleared by the caller, and the query is
    /// retired with it. A delayed provider reply must not publish into the inactive same-model splits
    /// after the blur, which neither a model switch nor a takeover would prevent: the editor, its version
    /// and the cursor are unchanged, so the reply would still match and the next share would write it.
    pub(super) fn occurrences_highlight_blurred(&mut self) {
        // A textual scan still running for the blurred editor is dropped with the display: landing
        // after the blur it would restore the highlights the blur cleared, with no focus return.
        if let Some(active) = self.editors.active().map(|editor| editor.model_id) {
            self.document_highlights.textual.remove(&active);
        }
        self.document_highlights.retire_query();
        self.document_highlights.shared = None;
        self.document_highlights.returned = None;
    }

    /// How many focus returns were handled, captured by the delayed callback of a quick input close.
    pub(super) fn occurrences_highlight_return_generation(&self) -> u64 {
        self.document_highlights.return_generation
    }

    /// The delayed half of a quick input close (`editor_text_focus_returned`): when the focus listener
    /// already handled this return, the generation moved and there is nothing to repeat, even when the
    /// query it started settled meanwhile and the cursor moved. Otherwise this is the only report of the
    /// return and it runs as the listener's would.
    pub(super) fn occurrences_highlight_delayed_focus_returned(&mut self, generation: u64) -> bool {
        if generation != self.document_highlights.return_generation || !self.occurrences_highlight_focus_returned() {
            return false;
        }
        // The picked command can already have opened another picker. This query came from the
        // editor's brief focus return, so `_run` must keep it even without text focus now.
        self.document_highlights.has_query = true;
        true
    }

    /// wordHighlighter.ts `onDidFocusEditorText`: the query runs from the selection again. An unfocused render
    /// after the blur stored the query key before its focus guard returned, so the key is dropped here or the
    /// unchanged-key guard would suppress the replacement provider request and leave textual highlights only.
    /// The one query still pending for the unchanged editor, version and cursor is kept, as upstream checks
    /// `!this.workerRequest` before scheduling: closing a quick input reports the focus return twice, once
    /// from the focus listener, which starts the query, and once from the delayed callback, which must not
    /// drop its key and ask the providers again. The handled return is remembered by model and key, so the
    /// second report repeats nothing even when the first query already settled: a null answer within the
    /// delay restores the textual highlights, and repeating the query would take them away again. A query
    /// the blur retired is gone by then and the blur clears the remembered return, so the focus returning
    /// after a blur still runs it again. Returns whether the caller refreshes the textual highlights: not
    /// for a repeat, and not while that pending query runs, whose taken highlights are the temporary
    /// empty state.
    pub(super) fn occurrences_highlight_focus_returned(&mut self) -> bool {
        let Some(editor) = self.editors.active() else {
            self.document_highlights.key = None;
            return true;
        };
        let current = (editor.model_id, editor.text_model().version_id, editor.selection().head);
        let model = editor.model.clone();
        if self.document_highlights.returned.as_ref().is_some_and(|(returned, key)| *key == current && returned.upgrade().is_some_and(|returned| std::rc::Rc::ptr_eq(&returned, &model))) {
            return false;
        }
        self.document_highlights.returned = Some((std::rc::Rc::downgrade(&model), current));
        self.document_highlights.return_generation += 1;
        let pending = self.document_highlights._request.is_some() && self.document_highlights.matches_query(editor);
        if pending {
            return false;
        }
        self.document_highlights.key = None;
        true
    }

    /// `onDidChangeLanguage` for one model: a language block can turn the setting off or on (the sweep
    /// above), and a completed result of the old language is retired even when both languages keep
    /// highlighting enabled. The editor, its version and the cursor are unchanged, so without this the
    /// sweep neither clears the active list nor starts a new query, and the old ranges stay eligible for
    /// same-model splits. Each editor of the model reevaluates its cursor against the new language, and
    /// the active query runs again on the next render.
    pub(super) fn occurrences_highlight_language_changed(&mut self, scheme: &str, path: &Path, cx: &mut Context<Self>) {
        self.occurrences_highlight_setting_changed();
        let values: Vec<(u32, bool)> = self
            .editors
            .code_editors()
            .chain(self.editors.other_groups.iter().flat_map(|group| &group.editors))
            .filter(|editor| editor.document().is(scheme, path))
            .map(|editor| (editor.model_id, self.editor_option(editor, &OCCURRENCES_HIGHLIGHT) == "off"))
            .collect();
        let active = self.editors.active().filter(|editor| editor.document().is(scheme, path)).map(|editor| editor.model_id);
        if active.is_some() {
            self.document_highlights.key = None;
            self.document_highlights.ranges.clear();
            self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
            self.document_highlights._request = None;
        }
        for (id, off) in values {
            let editor = match self.editors.code_editor_mut(id) {
                Some(editor) => Some(editor),
                None => self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == id),
            };
            let refresh = match editor.filter(|editor| editor.document().is(scheme, path)) {
                Some(editor) => {
                    editor.occurrences_highlight_off = off;
                    if off {
                        editor.clear_highlights();
                    }
                    !off
                }
                None => false,
            };
            if refresh {
                // The new language's word pattern can make the cached query stale and the scan
                // uncached: it runs in the background, not on this event.
                self.refresh_highlights_in_background(id, cx);
            }
        }
    }

    /// After a settings change, each editor takes its own `editor.occurrencesHighlight` value, language
    /// overrides included: one the value turns `off` loses its highlights even in an inactive group showing
    /// another file, which the same-model share below never reaches, and whatever order blur events ran in.
    /// One the value turns back on refreshes at once: an inactive group can become active without a cursor
    /// move or a text focus event (`activate_group` alone does not focus), so nothing else would query it.
    /// Once per change, not per frame: the settings are read for every editor here and nowhere else.
    fn sweep_occurrences_highlight_off(&mut self, cx: &mut Context<Self>) {
        // The active editor is left to `refresh_document_highlights` below, which also refreshes it when the
        // setting turns back on.
        let active = self.editors.active().map(|editor| editor.model_id);
        let values: Vec<(u32, bool)> = self
            .editors
            .code_editors()
            .chain(self.editors.other_groups.iter().flat_map(|group| &group.editors))
            .filter(|editor| Some(editor.model_id) != active)
            .map(|editor| (editor.model_id, self.editor_option(editor, &OCCURRENCES_HIGHLIGHT) == "off"))
            .collect();
        for (id, off) in values {
            let editor = match self.editors.code_editor_mut(id) {
                Some(editor) => Some(editor),
                None => self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == id),
            };
            let refresh = match editor {
                Some(editor) => {
                    let was_off = std::mem::replace(&mut editor.occurrences_highlight_off, off);
                    if off {
                        editor.clear_highlights();
                    }
                    was_off && !off
                }
                None => false,
            };
            if refresh {
                // An inactive editor opened while `off` has no cached query: its whole-document
                // scan runs in the background, not in this render.
                self.refresh_highlights_in_background(id, cx);
            }
        }
    }

    /// A host edit of an editor (a selection above all) can change that editor's own highlights while it is a
    /// recipient of the share below, which the cache cannot see: the next render shares again.
    pub(super) fn invalidate_shared_highlights(&mut self) {
        self.document_highlights.shared = None;
    }

    /// Whether switching away from the recorded model abandons marks its other editors still show:
    /// a provider query still running, a settled result not yet shared, or a publication the share
    /// already wrote into them. The request handle alone does not say it, completion clears it.
    fn abandoned_publication(&self) -> bool {
        self.document_highlights._request.is_some() || !self.document_highlights.ranges.is_empty() || self.document_highlights.published.as_ref().is_some_and(|published| published.strong_count() > 0)
    }

    /// The editor `id` names for a highlights write: the active group's editors and the models
    /// first, then the inactive groups', as every write here looks it up.
    fn highlights_editor_mut(&mut self, id: u32) -> Option<&mut OpenEditor> {
        if self.editors.editor_by_id(id).is_some() {
            self.editors.code_editor_mut(id)
        } else {
            self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == id)
        }
    }

    /// Cache hits and the `off` gate settle at once. Each foreground turn copies at most one
    /// chunk, then waits for the worker to return its buffer before taking another. Dropping
    /// the task cancels the rest of the scan, including any pending publication.
    fn refresh_highlights_in_background(&mut self, id: u32, cx: &mut Context<Self>) {
        self.document_highlights.textual.remove(&id);
        let Some(editor) = self.highlights_editor_mut(id) else { return };
        let Some((version, word)) = editor.refresh_highlights_pending() else { return };
        let mut selection = editor.selection();
        let model = std::rc::Rc::downgrade(&editor.model);
        let entry_model = model.clone();
        let task = cx.spawn(async move |workbench, cx| {
            let mut scan = HighlightScan::new(word);
            loop {
                let Ok(Some(last)) = workbench.read_with(cx, |workbench, _| {
                    let editor = workbench.editors.editor_by_id(id).or_else(|| workbench.editors.other_groups.iter().flat_map(|group| &group.editors).find(|editor| editor.model_id == id))?;
                    if editor.occurrences_highlight_off || model.as_ptr() != std::rc::Rc::as_ptr(&editor.model) || editor.text_model().version_id != version {
                        return None;
                    }
                    // Finding a word far into a long line can walk its prefix. Repeat it only
                    // when the cursor moved, then validate the word again at publication.
                    if editor.selection() != selection {
                        if editor.highlight_word().as_deref() != Some(scan.occurrences.word.as_str()) {
                            return None;
                        }
                        selection = editor.selection();
                    }
                    let document = editor.document();
                    if document.too_large_for_tokenization {
                        return None;
                    }
                    Some(scan.snapshot(&document.lines))
                }) else { return };
                scan = cx
                    .background_spawn(async move {
                        scan.search();
                        scan
                    })
                    .await;
                if last || scan.occurrences.done() {
                    break;
                }
                super::editor_view::between_background_steps(cx).await;
            }
            let result = scan.occurrences;
            let _ = workbench.update(cx, |workbench, cx| workbench.textual_highlights_scanned(id, model, version, result.word, result.found, cx));
        });
        self.document_highlights.textual.insert(id, PendingScan { model: entry_model, task, seen: false });
    }

    /// Drops the textual scan entries of editors that closed (or whose id now names another
    /// model) and of scans that already landed: a closed editor's entry would otherwise retain
    /// its snapshot task for good, and a later editor reusing the id must not inherit it.
    fn prune_textual_scans(&mut self) {
        let scans = &mut self.document_highlights.textual;
        let mut remaining = scans.len();
        if remaining == 0 {
            return;
        }
        // This runs every frame while a scan is pending. Mark the matching entries
        // in place and stop as soon as every task has found its editor. Reusing an
        // editor id for a different model must still cancel the previous task.
        for editor in self.editors.code_editors().chain(self.editors.other_groups.iter().flat_map(|group| &group.editors)) {
            if let Some(scan) = scans.get_mut(&editor.model_id)
                && !scan.seen && scan.model.as_ptr() == std::rc::Rc::as_ptr(&editor.model)
            {
                scan.seen = true;
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        scans.retain(|_, scan| std::mem::take(&mut scan.seen) && !scan.task.is_ready());
    }

    fn textual_highlights_scanned(&mut self, id: u32, model: Weak<RefCell<TextModel>>, version: u32, word: String, found: Vec<(usize, Range<usize>)>, cx: &mut Context<Self>) {
        let queried = self.editors.active().is_some_and(|editor| editor.model_id == id && self.document_highlights.matches_query(editor));
        let provider_owns = queried && (self.document_highlights._request.is_some() || self.document_highlights.provider_answer == ProviderAnswer::Provided);
        let Some(editor) = self.highlights_editor_mut(id) else { return };
        if editor.text_model().version_id != version || editor.highlight_word().as_deref() != Some(&word) || !model.upgrade().is_some_and(|model| std::rc::Rc::ptr_eq(&model, &editor.model)) {
            return;
        }
        if provider_owns {
            // A pending request or a provided list (even an empty one) owns this query's display.
            editor.cache_word_query(version, word, found);
        } else {
            editor.apply_word_query(version, word, found);
        }
        // A stale callback must not remove the replacement scan for an editor that changed files.
        if self.document_highlights.textual.get(&id).is_some_and(|scan| scan.model.ptr_eq(&model)) {
            self.document_highlights.textual.remove(&id);
        }
        if provider_owns {
            return;
        }
        if queried && self.document_highlights.provider_answer == ProviderAnswer::Unanswered {
            // The render that scheduled the scan stored the query key and found no highlights to
            // query the providers with: drop it so the next render asks them, taking these textual
            // occurrences as the fallback a declined answer restores.
            self.document_highlights.key = None;
        }
        // Only the parts drawing this editor's model changed, not every part of the workbench.
        self.notify_editor_parts(Some(id), cx);
    }

    /// `renderDecorations`: every code editor of the queried model draws its occurrences, the quick diff peek's
    /// embedded editor of the file among them, and so does the same file's editor in an inactive group, which
    /// would otherwise keep stale highlights when the setting turns `off`.
    fn share_highlights_with_model_editors(&mut self) {
        let Some(active) = self.editors.active() else { return };
        // While a provider query runs the active editor's highlights are taken, a temporary empty state:
        // sharing it would strip an enabled split of its own textual fallback, which nothing restores if the
        // active editor switches away before the answer. The answer changes the generation and shares then.
        if self.document_highlights._request.is_some() && self.document_highlights.matches_query(active) {
            return;
        }
        let off = active.occurrences_highlight_off;
        let model = active.model.clone();
        let key = (active.model_id, active.text_model().version_id, off, active.highlights_generation);
        // The recipients, in the order they are written below: the active group's other editors of the model,
        // then the inactive groups' editors of it. Compared against the cache as an iterator, so an unchanged
        // frame allocates nothing and compares no occurrence.
        if let Some((model_id, version, shared_off, generation, targets)) = &self.document_highlights.shared
            && (*model_id, *version, *shared_off, *generation) == key
            && targets.iter().copied().eq(self.editors.code_editors().filter(|editor| editor.model_id != key.0 && std::rc::Rc::ptr_eq(&editor.model, &model)).map(|editor| (editor.model_id, editor.highlights_generation)).chain(self.editors.other_groups.iter().flat_map(|group| &group.editors).filter(|editor| std::rc::Rc::ptr_eq(&editor.model, &model)).map(|editor| (editor.model_id, editor.highlights_generation))))
        {
            return;
        }
        let targets: Vec<u32> = self.editors.code_editors().filter(|editor| editor.model_id != key.0 && std::rc::Rc::ptr_eq(&editor.model, &model)).map(|editor| editor.model_id).chain(self.editors.other_groups.iter().flat_map(|group| &group.editors).filter(|editor| std::rc::Rc::ptr_eq(&editor.model, &model)).map(|editor| editor.model_id)).collect();
        let highlights = self.editors.active().expect("checked above").highlights.clone();
        let mut shared = Vec::with_capacity(targets.len());
        for id in &targets {
            let editor = match self.editors.code_editor_mut(*id) {
                Some(editor) => Some(editor),
                None => self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == *id),
            };
            // The lookup is by id, and an id can outlive the model it was collected for (a peek editor keeps
            // its id across files): only an editor still showing the active model receives its positions,
            // never an editor of another file the active model switched away from or to. Its generation is
            // recorded either way, so the cache stays stable until that editor changes its own highlights.
            let generation = match editor {
                Some(editor) => {
                    if std::rc::Rc::ptr_eq(&editor.model, &model) {
                        editor.set_highlights(highlights.clone());
                        editor.occurrences_highlight_off = off;
                    }
                    editor.highlights_generation
                }
                None => 0,
            };
            shared.push((*id, generation));
        }
        if !targets.is_empty() {
            // The recipients now draw the active editor's occurrences (or nothing): switching to
            // another model must retire that publication, settled query or not.
            self.document_highlights.published = (!off).then(|| std::rc::Rc::downgrade(&model));
        }
        self.document_highlights.shared = Some((key.0, key.1, key.2, key.3, shared));
    }

    /// A query or publication abandoned by a model switch never answers into its recipients: the share
    /// below only reaches the new model's editors, so every editor of the old model takes its own
    /// textual occurrences again instead of keeping the previous cursor's published marks (the former
    /// active editor, whose highlights the query took, among them), whether the provider result had
    /// settled before the switch or was still running. An editor the share never reached has no
    /// marks to lose: its flag is still the suppressed start, and the refresh only clears the empty
    /// list. An uncached scan runs in the background, not in the render that switched models.
    fn reconcile_abandoned_highlights(&mut self, model: &SharedModel, cx: &mut Context<Self>) {
        if self.document_highlights.published.as_ref().is_some_and(|published| published.upgrade().is_some_and(|published| std::rc::Rc::ptr_eq(&published, model))) {
            self.document_highlights.published = None;
        }
        self.document_highlights.shared = None;
        let mut ids: Vec<u32> = Vec::new();
        for editor in self.editors.code_editors().chain(self.editors.other_groups.iter().flat_map(|group| &group.editors)) {
            if std::rc::Rc::ptr_eq(&editor.model, model) && !ids.contains(&editor.model_id) {
                ids.push(editor.model_id);
            }
        }
        for id in ids {
            let editor = match self.editors.code_editor_mut(id) {
                Some(editor) => Some(editor),
                None => self.editors.other_groups.iter_mut().flat_map(|group| &mut group.editors).find(|editor| editor.model_id == id),
            };
            // The lookup is by id, which can outlive the model it was collected for.
            if editor.is_some_and(|editor| std::rc::Rc::ptr_eq(&editor.model, model)) {
                self.refresh_highlights_in_background(id, cx);
            }
        }
    }

    fn run_document_highlights(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editors.active() else { return };
        let head = editor.selection().head;
        let key = Some((editor.model_id, editor.text_model().version_id, head));
        let model_changed = self.document_highlights.model.as_ref().is_some_and(|previous| previous.strong_count() == 0 || previous.as_ptr() != std::rc::Rc::as_ptr(&editor.model));
        let model = (self.document_highlights.model.is_none() || model_changed).then(|| std::rc::Rc::downgrade(&editor.model));
        if model_changed {
            // Another model is active: the stored ranges are the old file's positions and the pending
            // query is abandoned, both dropped before the inside check below could write the old
            // ranges into the new file at a cursor they happen to contain. The same model's ranges
            // stay reusable, a split of it taking over included. A settled publication is retired
            // with the pending query: its recipients take their own occurrences again, or an inactive
            // split keeps the previous active cursor's marks for good.
            let abandoned = self.abandoned_publication();
            let previous = self.document_highlights.model.take().expect("checked above");
            self.document_highlights.ranges.clear();
            self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
            self.document_highlights.key = None;
            self.document_highlights.returned = None;
            self.document_highlights._request = None;
            if abandoned && let Some(previous) = previous.upgrade() {
                self.reconcile_abandoned_highlights(&previous, cx);
            }
        }
        if let Some(model) = model {
            self.document_highlights.model = Some(model);
        }
        if self.document_highlights.key == key {
            return;
        }
        self.document_highlights.key = key;
        let focused = self.editor_focus.is_focused(window);
        // `_run` without text focus and without a query (the cursor moved from the Outline): nothing highlighted.
        if !focused && !self.document_highlights.has_query {
            self.editors.active_mut().expect("checked above").clear_highlights();
            self.document_highlights.ranges.clear();
            self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
            self.document_highlights._request = None;
            return;
        }
        let editor = self.editors.active().expect("checked above");
        // A split taking over may still show the other cursor's word or its empty answer.
        let id = editor.model_id;
        let takeover = !model_changed && self.document_highlights.shared.as_ref().is_some_and(|(source, version, off, _, targets)| {
            *source != id && !*off && *version == editor.text_model().version_id && targets.contains(&(id, editor.highlights_generation))
        });
        let no_word = if takeover { editor.highlight_word().is_none() } else { editor.highlights.is_empty() };
        if no_word {
            if takeover {
                self.editors.active_mut().expect("checked above").clear_highlights();
            }
            self.document_highlights.ranges.clear();
            self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
            self.document_highlights._request = None;
            return;
        }
        let inside = self.document_highlights.ranges.iter().any(|(line, columns, _)| *line == head.line && columns.start <= head.column && head.column <= columns.end);
        if inside {
            let ranges = self.document_highlights.ranges.iter().map(|(line, columns, _)| (*line, columns.clone())).collect();
            self.editors.active_mut().expect("checked above").set_highlights(ranges);
            return;
        }
        let position = json!({ "lineNumber": head.line + 1, "column": utf16_column(&editor.document().lines[head.line], head.column) + 1 });
        let Some(request) = self.occurrences_at_position(editor, position) else {
            // Retire only the provider query. Resetting the focus generation here would let an
            // earlier quick input's timer replay a return the focus listener already handled.
            self.document_highlights.key = None;
            self.document_highlights.ranges.clear();
            self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
            self.document_highlights._request = None;
            if takeover {
                self.refresh_highlights_in_background(id, cx);
            }
            return;
        };
        let editor = self.editors.active_mut().expect("checked above");
        // The model the query was asked for, by identity: the key alone does not name it, a peek editor
        // keeps its id across files, so the answer is checked against this model, not the stored one a
        // render may already have moved to the next file.
        let model = std::rc::Rc::downgrade(&editor.model);
        // A split can still display another cursor's marks. Start its own scan on a cache miss,
        // leaving the fallback in the cache until a provider actually declines.
        let needs_scan = editor.cached_word_query().is_none();
        editor.clear_highlights();
        if needs_scan {
            self.refresh_highlights_in_background(id, cx);
        }
        self.document_highlights.ranges.clear();
        self.document_highlights.provider_answer = ProviderAnswer::Unanswered;
        self.document_highlights._request = Some(cx.spawn(async move |workbench, cx| {
            let answer = request.await;
            let _ = workbench.update(cx, |workbench, cx| workbench.document_highlights_answered(key, model, answer, cx));
        }));
    }

    fn document_highlights_answered(&mut self, key: Option<(u32, u32, Position)>, model: Weak<RefCell<TextModel>>, highlights: Option<Vec<Value>>, cx: &mut Context<Self>) {
        // Check the captured query against both the stored request and the current editor. A
        // model switch can precede its render, which still needs the old state to reconcile splits.
        if self.document_highlights.key != key || !self.document_highlights.model.as_ref().is_some_and(|queried| queried.ptr_eq(&model)) {
            return;
        }
        let Some(editor) = self.editors.active_mut().filter(|editor| self.document_highlights.matches_query(editor)) else { return };
        if editor.occurrences_highlight_off {
            // `editor.occurrencesHighlight` turned `off` while the query ran: the setting handler already
            // suppressed every editor, and neither answer path writes marks the next render would only
            // clear again, which word highlight navigation could reach first. The query is retired, so
            // turning it back on asks again instead of reusing this answer's key.
            self.document_highlights.retire_query();
            return;
        }
        self.document_highlights._request = None;
        let Some(highlights) = highlights else {
            self.document_highlights.provider_answer = ProviderAnswer::Declined;
            // The scan may have filled the cache while the provider was pending. A scan still
            // running will publish its own result when it lands.
            let textual = editor.cached_word_query().unwrap_or_default().to_vec();
            editor.set_highlights(textual);
            return cx.notify();
        };
        self.document_highlights.provider_answer = ProviderAnswer::Provided;
        let document = editor.document();
        let lines = &document.lines;
        let mut ranges = Vec::new();
        for highlight in &highlights {
            let range = &highlight["range"];
            let number = |key: &str| range[key].as_u64().map(|value| value as usize - 1);
            let (Some(start_line), Some(start), Some(end_line), Some(end)) = (number("startLineNumber"), number("startColumn"), number("endLineNumber"), number("endColumn")) else { continue };
            let kind = highlight["kind"].as_u64().unwrap_or(1);
            for line in start_line..=end_line.min(lines.len() - 1) {
                let from = if line == start_line { char_column(&lines[line], start) } else { 0 };
                let to = if line == end_line { char_column(&lines[line], end) } else { lines[line].chars().count() };
                ranges.push((line, from..to, kind));
            }
        }
        drop(document);
        editor.set_highlights(ranges.iter().map(|(line, columns, _)| (*line, columns.clone())).collect());
        self.document_highlights.ranges = ranges;
        cx.notify();
    }

    /// The overview ruler lines of the word highlights by kind: Text, Read (and no kind), Write, with their colors.
    pub(super) fn word_highlight_ruler_lines(&self, editor: &OpenEditor) -> [(Vec<(usize, usize)>, Rgba); 3] {
        let mut lines = [Vec::new(), Vec::new(), Vec::new()];
        let ranges = &self.document_highlights.ranges;
        // The editor's highlights are usually the provider's ranges in their order: read the kinds off them.
        let same = editor.highlights.len() == ranges.len() && editor.highlights.iter().zip(ranges).all(|((line, columns), (other, range, _))| line == other && columns == range);
        if same {
            for (line, _, kind) in ranges {
                lines[(*kind).min(2) as usize].push((*line, *line));
            }
        } else {
            // A word on every line of a long file gives thousands of highlights: one map, not a scan per highlight.
            let mut kinds = HashMap::new();
            for (line, range, kind) in ranges {
                kinds.entry((*line, range)).or_insert(*kind);
            }
            for (line, columns) in &editor.highlights {
                let kind = kinds.get(&(*line, columns)).copied().unwrap_or(TEXT);
                lines[kind.min(2) as usize].push((*line, *line));
            }
        }
        let [text, read, write] = lines;
        [
            (text, self.color("editorOverviewRuler.wordHighlightTextForeground")),
            (read, self.color("editorOverviewRuler.wordHighlightForeground")),
            (write, self.color("editorOverviewRuler.wordHighlightStrongForeground")),
        ]
    }

    /// highlightDecorations.ts: `wordHighlightStrong` for Write, `wordHighlightText` for Text and the textual
    /// provider, `wordHighlight` for Read and no kind; background and border.
    pub(super) fn word_highlight_colors(&self, line: usize, columns: &Range<usize>) -> (Option<Rgba>, Option<Rgba>) {
        let (background, border) = match self.word_highlight_kind(line, columns) {
            TEXT => ("editor.wordHighlightTextBackground", "editor.wordHighlightTextBorder"),
            WRITE => ("editor.wordHighlightStrongBackground", "editor.wordHighlightStrongBorder"),
            _ => ("editor.wordHighlightBackground", "editor.wordHighlightBorder"),
        };
        (self.theme.color(background), self.theme.color(border))
    }

    fn word_highlight_kind(&self, line: usize, columns: &Range<usize>) -> u64 {
        self.document_highlights.ranges.iter().find(|(other, range, _)| *other == line && range == columns).map_or(TEXT, |(_, _, kind)| *kind)
    }
}

/// textualHighlightProvider.ts: the whole-word occurrences of the word at a 1-based UTF-16 position, kind Text.
fn textual_highlights(editor: &OpenEditor, languages: &crate::languages::Languages, position: &Value) -> Vec<Value> {
    let document = editor.document();
    let lines = &document.lines;
    let line = (position["lineNumber"].as_u64().unwrap_or(1) as usize).saturating_sub(1).min(lines.len() - 1);
    let column = char_column(&lines[line], (position["column"].as_u64().unwrap_or(1) as usize).saturating_sub(1));
    let Some(word) = document.word_at(languages, line, column) else { return Vec::new() };
    let word: String = lines[line].chars().skip(word.start).take(word.len()).collect();
    let mut highlights = Vec::new();
    for (line, columns) in crate::editor::word_occurrences(lines, &word) {
        let text = &lines[line];
        let range = json!({ "startLineNumber": line + 1, "startColumn": utf16_column(text, columns.start) + 1, "endLineNumber": line + 1, "endColumn": utf16_column(text, columns.end) + 1 });
        highlights.push(json!({ "range": range, "kind": TEXT }));
    }
    highlights
}

/// `coalesce` and `mergeHighlights`: the arrays answered, without a second highlight of the same range. Upstream
/// leaves the textual provider out of a merge when another provider matches, so no answer is no highlights.
fn merge_highlights(answers: Vec<Answer>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    for answer in answers {
        let Ok(Ok(Value::Array(highlights))) = answer else { continue };
        for highlight in highlights {
            if !merged.iter().any(|other| other["range"] == highlight["range"]) {
                merged.push(highlight);
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests;
