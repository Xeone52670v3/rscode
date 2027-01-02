//! terminal.history.contribution.ts and terminalRunRecentQuickPick.ts: the command and directory history kept
//! across sessions, Run Recent Command... and Go to Recent Directory....

use std::path::PathBuf;

use ghostty_vt::Scroll;
use gpui::{Context, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::quick_pick_pin::{self, PIN_BUTTON, PINNED_BUTTON};
use super::terminal_view::TerminalInput;
use crate::commands::Outcome;
use crate::editor::TextDocument;
use crate::main_thread_quick_open::Owner;
use crate::quick_input::{Button, Entry, Event, Header, Item, Kind, QuickInput};
use crate::terminal::history::{self, ShellFileHistory, TerminalPersistedHistory};

const REMOVE_BUTTON: i64 = 0;
const OUTPUT_BUTTON: i64 = 1;
const OPEN_FILE_BUTTON: i64 = 4;
/// The handle of the `{shell} history` header, apart from the picks' handles.
const SHELL_FILE_HEADER: i64 = -1;
/// `TerminalStorageKeys.PinnedRecentCommandsPrefix`.
const PINNED_KEY_PREFIX: &str = "terminal.pinnedRecentCommands";
const FUZZY_BUTTON: i64 = 0;
/// `TerminalOutputProvider.scheme`.
const TERMINAL_OUTPUT_SCHEME: &str = "TERMINAL_OUTPUT";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RecentKind {
    Command,
    Cwd,
}

/// One pick of the Run Recent picker: the text it runs and where it came from.
#[derive(Clone, Debug)]
pub struct RecentPick {
    raw_label: String,
    /// The finished command of this session it shows, by index in the instance's `commands`.
    command: Option<usize>,
    previous_session: bool,
}

/// The two persisted histories, loaded on first use (`getCommandHistory`, `getDirectoryHistory`).
#[derive(Default)]
pub(super) struct TerminalHistories {
    commands: Option<TerminalPersistedHistory<Value>>,
    dirs: Option<TerminalPersistedHistory<Value>>,
    /// The display offset before the picker previewed a command (`markTracker.saveScrollState`).
    saved_scroll: Option<(u32, usize)>,
    /// The shell history file the picker's `{shell} history` header opens.
    shell_file: Option<PathBuf>,
    /// The open picker's id and the pinned copies hidden while its filter has text.
    pinned: Option<(i64, Vec<Entry>)>,
}

impl Workbench {
    pub(super) fn register_terminal_history_actions(&mut self) {
        self.commands.register("workbench.action.terminal.runRecentCommand", |workbench, _, window, cx| {
            workbench.run_recent(RecentKind::Command, false, String::new(), window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.terminal.goToRecentDirectory", |workbench, _, window, cx| {
            workbench.run_recent(RecentKind::Cwd, false, String::new(), window, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.terminal.clearPreviousSessionHistory", |workbench, _, _, _| {
            workbench.update_history(RecentKind::Command, |history| history.clear());
            Outcome::done()
        });
    }

    fn history(&mut self, kind: RecentKind) -> &mut TerminalPersistedHistory<Value> {
        let limit = self.setting("terminal.integrated.shellIntegration.history").as_u64().map_or(history::DEFAULT_HISTORY_LIMIT, |limit| limit as usize);
        let (entries_key, timestamp_key) = keys(kind);
        let storage = self.profile_storage.lock().unwrap();
        let stored = storage.get(entries_key).map(str::to_owned);
        let timestamp = storage.get(timestamp_key).and_then(|timestamp| timestamp.parse().ok()).unwrap_or(0);
        drop(storage);
        let slot = match kind {
            RecentKind::Command => &mut self.terminal_view.history.commands,
            RecentKind::Cwd => &mut self.terminal_view.history.dirs,
        };
        // Another window saved since this one loaded (`onDidChangeValue`): load again.
        if slot.as_ref().is_none_or(|history| history.is_stale(timestamp)) {
            *slot = Some(TerminalPersistedHistory::load(stored.as_deref(), timestamp, limit));
        }
        let history = slot.as_mut().expect("loaded above");
        history.set_limit(limit);
        history
    }

    /// history.ts `_saveState` saves the edited cache. Reloading after editing would
    /// mistake the new timestamp for another window's change and discard the edit.
    fn update_history(&mut self, kind: RecentKind, edit: impl FnOnce(&mut TerminalPersistedHistory<Value>)) {
        let history = self.history(kind);
        edit(history);
        let (json, timestamp) = (history.to_json(), history.timestamp());
        let (entries_key, timestamp_key) = keys(kind);
        let mut storage = self.profile_storage.lock().unwrap();
        storage.set(entries_key, json);
        storage.set(timestamp_key, timestamp.to_string());
    }

    /// `TerminalHistoryContribution`'s listeners: finished commands and new cwds join the histories.
    pub(super) fn record_terminal_history(&mut self, id: u32, events: &[crate::terminal::shell_integration::ShellEvent]) {
        use crate::terminal::shell_integration::ShellEvent;
        let shell_type = self.terminal_view.instance(id).and_then(|instance| instance.shell_type);
        for event in events {
            match event {
                ShellEvent::CommandFinished(command) if !command.command_line.trim().is_empty() => {
                    self.update_history(RecentKind::Command, |history| history.add(&command.command_line, json!({ "shellType": shell_type })));
                }
                ShellEvent::Cwd(cwd) => {
                    self.update_history(RecentKind::Cwd, |history| history.add(cwd, json!({})));
                }
                _ => {}
            }
        }
    }

    /// `showRunRecentQuickPick`.
    fn run_recent(&mut self, kind: RecentKind, fuzzy: bool, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.terminal_view.active_instance_id() else {
            self.open_terminal_view(window, cx);
            return;
        };
        let (entries, mut picks) = match kind {
            RecentKind::Command => self.recent_command_picks(id),
            RecentKind::Cwd => self.recent_cwd_picks(id),
        };
        if picks.is_empty() {
            return;
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some(match kind {
            RecentKind::Command => crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#selectRecentCommandMac"), "Select a command to run (hold Option-key to edit the command)").into_owned(),
            RecentKind::Cwd => crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#selectRecentDirectoryMac"), "Select a directory to go to (hold Option-key to edit the command)").into_owned(),
        });
        input.sort_by_label = false;
        input.match_on_label_contiguous = !fuzzy;
        input.buttons = vec![Button { handle: FUZZY_BUTTON, codicon: Some("search-fuzzy".into()), tooltip: Some(crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#fuzzySearch"), "Fuzzy search").into_owned()), toggle: Some(fuzzy), location: Some(3), ..Button::default() }];
        // quickPickPin.ts `showWithPinnedItems` keeps the same items and handles for
        // the life of this picker, even if the terminal clears or runs more commands.
        let (without, with_pinned) = quick_pick_pin::format_pinned(entries, &mut picks, &self.pinned_items(&self.pinned_key(id)));
        let pinned = with_pinned[..with_pinned.len() - without.len()].to_vec();
        input.set_items(if value.is_empty() { with_pinned } else { without });
        if !value.is_empty() {
            input.set_value(value);
        }
        let quick_input = self.quick_inputs.add(input, Owner::Terminal(TerminalInput::RunRecent { kind, picks, fuzzy, instance: id }));
        self.terminal_view.history.pinned = (!pinned.is_empty()).then_some((quick_input, pinned));
        self.show_quick_input(quick_input, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    fn pinned_key(&self, id: u32) -> String {
        let shell_type = self.terminal_view.instance(id).and_then(|instance| instance.shell_type).unwrap_or("undefined");
        format!("{PINNED_KEY_PREFIX}.{shell_type}")
    }

    fn recent_command_picks(&mut self, id: u32) -> (Vec<Entry>, Vec<RecentPick>) {
        let Some(instance) = self.terminal_view.instance(id) else { return (Vec::new(), Vec::new()) };
        let home = std::env::var("HOME").unwrap_or_default();
        let mut entries = Vec::new();
        let mut picks: Vec<RecentPick> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for (index, command) in instance.commands.iter().enumerate().rev() {
            // terminalRunRecentQuickPick.ts reads the command detection capability.
            // Erased records still have stable indices but only persisted history can offer them.
            if instance.command_start_row(command).is_none() {
                continue;
            }
            let label = command.command.trim().to_owned();
            if label.is_empty() || seen.contains(&label) {
                continue;
            }
            let mut description = collapse_tilde_path(command.cwd.as_deref(), &home);
            match command.exit_code {
                Some(-1) => description.push_str(" failed"),
                Some(code) if code != 0 => description.push_str(&format!(" exitCode: {code}")),
                _ => {}
            }
            let buttons = if command.output.is_empty() { Vec::new() } else { vec![button(OUTPUT_BUTTON, "output", &crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#viewCommandOutput"), "View Command Output"))] };
            entries.push(Entry::Item(Item { handle: picks.len() as i64, id: Some(command.timestamp.to_string()), label: format_label(&label), description: Some(description.trim().to_owned()).filter(|description| !description.is_empty()), buttons, ..Item::default() }));
            picks.push(RecentPick { raw_label: label.clone(), command: Some(index), previous_session: false });
            seen.push(label);
        }
        if !entries.is_empty() {
            entries.insert(0, Entry::Header(header(&crate::nls::localize_key(Some("vs/workbench/contrib/terminal/common/terminalStrings#currentSessionCategory"), "current session"), None, Vec::new())));
        }
        let shell_type = instance.shell_type;
        let mut previous_entries = Vec::new();
        for (label, info) in self.history(RecentKind::Command).entries().iter().rev() {
            if info["shellType"].as_str() != shell_type || seen.contains(label) {
                continue;
            }
            previous_entries.push((label.clone(), vec![button(REMOVE_BUTTON, "close", &crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#removeCommand"), "Remove from Command History"))], true));
            seen.push(label.clone());
        }
        push_section(&mut entries, &mut picks, Entry::Header(header(&crate::nls::localize_key(Some("vs/workbench/contrib/terminal/common/terminalStrings#previousSessionCategory"), "previous session"), None, Vec::new())), previous_entries);
        let file_history = shell_type.and_then(|shell_type| history::fetch_shell_file_history(shell_type, &PathBuf::from(&home), &|name| std::env::var(name).ok()).ok().flatten());
        self.terminal_view.history.shell_file = None;
        if let Some(ShellFileHistory { commands, source_label, source_resource }) = file_history {
            let mut file_entries = Vec::new();
            for label in commands.into_iter().rev() {
                if !seen.contains(&label) {
                    seen.push(label.clone());
                    file_entries.push((label, Vec::new(), false));
                }
            }
            if !file_entries.is_empty() {
                self.terminal_view.history.shell_file = Some(source_resource);
            }
            let open_file = button(OPEN_FILE_BUTTON, "go-to-file", &crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#openShellHistoryFile"), "Open File"));
            push_section(&mut entries, &mut picks, Entry::Header(Header { handle: SHELL_FILE_HEADER, ..header(&crate::nls::localize_args("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#shellFileHistoryCategory", "{0} history", &[shell_type.unwrap_or_default()]), Some(source_label), vec![open_file]) }), file_entries);
        }
        (entries, picks)
    }

    fn recent_cwd_picks(&self, id: u32) -> (Vec<Entry>, Vec<RecentPick>) {
        let Some(instance) = self.terminal_view.instance(id) else { return (Vec::new(), Vec::new()) };
        let mut entries = Vec::new();
        let mut picks = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        if !instance.cwds.is_empty() {
            entries.push(Entry::Separator(Some(crate::nls::localize_key(Some("vs/workbench/contrib/terminal/common/terminalStrings#currentSessionCategory"), "current session").into_owned())));
            for cwd in instance.cwds.iter().rev() {
                seen.push(cwd.clone());
                entries.push(Entry::Item(Item { handle: picks.len() as i64, label: cwd.clone(), ..Item::default() }));
                picks.push(RecentPick { raw_label: cwd.clone(), command: None, previous_session: false });
            }
        }
        let previous: Vec<String> = self.terminal_view.history.dirs.as_ref().map_or_else(Vec::new, |history| history.entries().iter().filter(|(_, info)| info.is_null() || info["remoteAuthority"].is_null()).map(|(label, _)| label.clone()).collect());
        let mut previous_entries = Vec::new();
        for label in previous.into_iter().rev() {
            if !seen.contains(&label) {
                seen.push(label.clone());
                previous_entries.push((label, vec![button(REMOVE_BUTTON, "close", &crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/history/browser/terminalRunRecentQuickPick#removeCommand"), "Remove from Command History"))], true));
            }
        }
        push_section(&mut entries, &mut picks, Entry::Separator(Some(crate::nls::localize_key(Some("vs/workbench/contrib/terminal/common/terminalStrings#previousSessionCategory"), "previous session").into_owned())), previous_entries);
        (entries, picks)
    }

    pub(super) fn run_recent_input_event(&mut self, quick_input: i64, event: Event, kind: RecentKind, picks: Vec<RecentPick>, fuzzy: bool, instance: u32, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Accept(_) => {
                let Some(handle) = self.quick_inputs.get(quick_input).and_then(|input| input.active_handles().first().copied()) else { return };
                let pick = &picks[handle as usize];
                let text = match kind {
                    RecentKind::Cwd => format!("cd {}", self.terminal_view.instance(instance).map_or(pick.raw_label.clone(), |terminal| terminal.prepare_path_for_shell(&pick.raw_label))),
                    RecentKind::Command => pick.raw_label.clone(),
                };
                // Option held: the command is typed, not run, and the terminal takes the focus.
                let edit = window.modifiers().alt;
                self.terminal_view.history.saved_scroll = None;
                self.hide_quick_input_by_id(quick_input, window, cx);
                if let Some(terminal) = self.terminal_view.instance_mut(instance) {
                    terminal.scroll(Scroll::Bottom);
                }
                self.run_terminal_command(instance, text, !edit, window, cx);
                self.open_panel_view(super::terminal_view::TERMINAL_VIEW_ID, cx);
                if edit {
                    window.focus(&self.terminal_view.focus, cx);
                }
            }
            Event::TriggerButton(FUZZY_BUTTON, checked) => {
                let value = self.quick_inputs.get(quick_input).map(|input| input.input_box.value.clone()).unwrap_or_default();
                self.hide_quick_input_by_id(quick_input, window, cx);
                self.run_recent(kind, checked == Some(true), value, window, cx);
            }
            // `onDidTriggerSeparatorButton`: the header's Open File.
            Event::TriggerItemButton(SHELL_FILE_HEADER, _, _) => {
                if let Some(file) = self.terminal_view.history.shell_file.clone() {
                    self.hide_quick_input_by_id(quick_input, window, cx);
                    self.open_file(file, true, window, cx);
                }
            }
            Event::TriggerItemButton(handle, index, _) => {
                let Some(input) = self.quick_inputs.get(quick_input) else { return };
                let value = input.input_box.value.clone();
                let item = input.items().iter().find_map(|entry| match entry {
                    Entry::Item(item) if item.handle == handle => Some(item.clone()),
                    _ => None,
                });
                let Some(item) = item else { return };
                match item.buttons.get(index as usize).map(|button| button.handle) {
                    Some(PIN_BUTTON | PINNED_BUTTON) => {
                        self.toggle_pinned_item(&self.pinned_key(instance), &item, item.buttons[index as usize].handle == PINNED_BUTTON);
                        self.hide_quick_input_by_id(quick_input, window, cx);
                        self.run_recent(kind, fuzzy, value, window, cx);
                    }
                    Some(REMOVE_BUTTON) if picks[handle as usize].previous_session => {
                        self.update_history(kind, |history| history.remove(&picks[handle as usize].raw_label));
                        self.hide_quick_input_by_id(quick_input, window, cx);
                        self.run_recent(kind, fuzzy, value, window, cx);
                    }
                    Some(OUTPUT_BUTTON) => self.open_command_output(instance, picks[handle as usize].command, window, cx),
                    _ => {}
                }
            }
            Event::ChangeActive(active) => self.preview_recent_command(instance, active.first().and_then(|handle| picks[*handle as usize].command), cx),
            // `showWithPinnedItems`: the pinned items show only while the filter is empty.
            Event::ChangeValue(value) => {
                let Some((id, pinned)) = &self.terminal_view.history.pinned else { return };
                if *id != quick_input {
                    return;
                }
                let Some(input) = self.quick_inputs.get_mut(quick_input) else { return };
                let items = input.items();
                if items.starts_with(pinned) == value.is_empty() {
                    return;
                }
                let entries = if value.is_empty() { pinned.iter().chain(items).cloned().collect() } else { items[pinned.len()..].to_vec() };
                input.set_items(entries);
                cx.notify();
            }
            Event::Hide => {
                if self.terminal_view.history.pinned.as_ref().is_some_and(|(id, _)| *id == quick_input) {
                    self.terminal_view.history.pinned = None;
                }
                self.restore_recent_scroll(cx);
                self.quick_inputs.remove(quick_input);
            }
            _ => {}
        }
    }

    /// The output button: the command's output in an editor (`TerminalOutputProvider`).
    fn open_command_output(&mut self, instance: u32, command: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(command) = command.and_then(|index| self.terminal_view.instance(instance)?.commands.get(index).cloned()) else { return };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64);
        let path = PathBuf::from(format!("{}... {}", command.command, crate::timeline::from_now_ago(command.timestamp as i64, now)));
        let document = TextDocument::from_text(TERMINAL_OUTPUT_SCHEME, &path, &command.output, "utf8".into(), None, &self.languages, &self.settings.lock().unwrap());
        self.leave_locked_group(TERMINAL_OUTPUT_SCHEME, &path);
        self.editors.open(document, false);
        self.editors_changed(cx);
        let _ = window;
    }

    /// `onDidChangeActive`: the command's prompt and command line scrolled into view, the scroll kept to restore.
    fn preview_recent_command(&mut self, instance: u32, command: Option<usize>, cx: &mut Context<Self>) {
        let Some(terminal) = self.terminal_view.instance_mut(instance) else { return };
        let Some(command) = command.and_then(|index| terminal.commands.get(index)) else {
            self.restore_recent_scroll(cx);
            return;
        };
        let Some(line) = terminal.command_start_row(command) else { return };
        let saved = &mut self.terminal_view.history.saved_scroll;
        let terminal = self.terminal_view.instances.iter_mut().find(|terminal| terminal.id == instance).expect("found above");
        saved.get_or_insert((instance, terminal.term.display_offset()));
        let history_size = terminal.term.history_size() as i64;
        let offset = (history_size - line).clamp(0, history_size);
        let delta = offset - terminal.term.display_offset() as i64;
        terminal.scroll(Scroll::Delta(delta as i32));
        cx.notify();
    }

    fn restore_recent_scroll(&mut self, cx: &mut Context<Self>) {
        let Some((instance, offset)) = self.terminal_view.history.saved_scroll.take() else { return };
        if let Some(terminal) = self.terminal_view.instance_mut(instance) {
            let delta = offset as i64 - terminal.term.display_offset() as i64;
            terminal.scroll(Scroll::Delta(delta as i32));
        }
        cx.notify();
    }
}

fn keys(kind: RecentKind) -> (&'static str, &'static str) {
    match kind {
        RecentKind::Command => (history::ENTRIES_KEY_COMMANDS, history::TIMESTAMP_KEY_COMMANDS),
        RecentKind::Cwd => (history::ENTRIES_KEY_DIRS, history::TIMESTAMP_KEY_DIRS),
    }
}

fn button(handle: i64, codicon: &str, tooltip: &str) -> Button {
    Button { handle, codicon: Some(codicon.into()), tooltip: Some(tooltip.into()), ..Button::default() }
}

/// A labelled section of picks, oldest last as `unshift` builds it upstream.
fn push_section(entries: &mut Vec<Entry>, picks: &mut Vec<RecentPick>, separator: Entry, section: Vec<(String, Vec<Button>, bool)>) {
    if section.is_empty() {
        return;
    }
    entries.push(separator);
    for (raw_label, buttons, previous_session) in section {
        entries.push(Entry::Item(Item { handle: picks.len() as i64, label: format_label(&raw_label), buttons, ..Item::default() }));
        picks.push(RecentPick { raw_label, command: None, previous_session });
    }
}

/// A separator with `buttons` set, which upstream uses to "force full sized separators".
fn header(label: &str, description: Option<&str>, buttons: Vec<Button>) -> Header {
    Header { handle: 0, label: label.into(), description: description.map(str::to_owned), buttons }
}

/// `formatLabel`: line breaks as ⏎, runs of three or more spaces as ⋯.
pub(super) fn format_label(label: &str) -> String {
    let label = label.replace("\r\n", "\u{23CE}").replace('\n', "\u{23CE}");
    regex::Regex::new(r"\s\s\s+").unwrap().replace_all(&label, "\u{22EF}").into_owned()
}

/// labels.ts `collapseTildePath` with `/`.
pub(super) fn collapse_tilde_path(path: Option<&str>, home: &str) -> String {
    let Some(path) = path else { return String::new() };
    if home.is_empty() {
        return path.to_owned();
    }
    let home = home.trim_end_matches('/');
    match path.strip_prefix(home) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// terminalInstance.ts `runCommand` interrupts pending input before executing a
    /// selection, even if the buffer lost the start of the wrapped input.
    #[gpui::test]
    fn run_recent_interrupts_the_shell_after_the_input_marker_is_erased(cx: &mut gpui::TestAppContext) {
        let (workbench, id, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
        for clear in [true, false] {
            let written = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let sink = written.clone();
            workbench.update_in(cx, |workbench, window, cx| {
                let instance = workbench.terminal_view.instance_mut(id).unwrap();
                instance.process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
                let (rows, cols) = (instance.term.screen_lines(), instance.term.columns());
                workbench.terminal_data(id, b"\x1b]633;A\x07$ \x1b]633;B\x07echo safe\r\n\x1b]633;E;echo safe\x07\x1b]633;C\x07\x1b]633;D;0\x07", window, cx);
                workbench.terminal_data(id, &b"\r\n".repeat(rows), window, cx);
                let mut input = b"\x1b]633;A\x07$ \x1b]633;B\x07".to_vec();
                input.extend(std::iter::repeat_n(b'x', rows * cols));
                if clear {
                    workbench.terminal_data(id, &input, window, cx);
                    assert!(!workbench.terminal_view.instance(id).unwrap().prompt_input.value().is_empty());
                    workbench.execute_command("workbench.action.terminal.clear", Vec::new(), window, cx);
                } else {
                    // The erase precedes the first sync of the new input.
                    input.extend_from_slice(b"\x1b[3J");
                    workbench.terminal_data(id, &input, window, cx);
                }
                assert!(workbench.terminal_view.instance(id).unwrap().prompt_input.has_pending_input());
                workbench.execute_command("workbench.action.terminal.runRecentCommand", Vec::new(), window, cx);
                workbench.execute_command("workbench.action.acceptSelectedQuickOpenItem", Vec::new(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(*written.borrow(), "\x03");
            cx.executor().advance_clock(std::time::Duration::from_millis(200));
            cx.run_until_parked();
            assert_eq!(*written.borrow(), "\x03echo safe\r");
        }
    }

    /// xtermTerminal.ts `clearBuffer` invalidates the session commands. An existing
    /// terminalRunRecentQuickPick.ts picker keeps its output actions until it closes.
    #[gpui::test]
    fn clearing_the_terminal_keeps_open_picks_and_moves_commands_to_persisted_history(cx: &mut gpui::TestAppContext) {
        fn rows(input: &QuickInput) -> Vec<(&str, i64, i64)> {
            input.items().iter().filter_map(|entry| match entry {
                Entry::Item(item) => Some((item.label.as_str(), item.handle, item.buttons[0].handle)),
                _ => None,
            }).collect()
        }

        let (workbench, id, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.terminal_data(id, b"\x1b]633;A\x07$ \x1b]633;B\x07first\r\n\x1b]633;E;first\x07\x1b]633;C\x07old output\x1b]633;D;0\x07", window, cx);
            let (entries, _) = workbench.recent_command_picks(id);
            let Entry::Item(first) = &entries[1] else { panic!("expected a session command") };
            workbench.toggle_pinned_item(&workbench.pinned_key(id), first, false);
            workbench.execute_command("workbench.action.terminal.runRecentCommand", Vec::new(), window, cx);
            let picker = workbench.quick_inputs.current().unwrap().id;
            let pinned = [("first", 1, PINNED_BUTTON), ("first", 0, PIN_BUTTON)];
            assert_eq!(rows(workbench.quick_inputs.get(picker).unwrap()), pinned);

            workbench.execute_command("workbench.action.terminal.clear", Vec::new(), window, cx);
            workbench.terminal_data(id, b"\r\n\x1b]633;A\x07$ \x1b]633;B\x07second\r\n\x1b]633;E;second\x07\x1b]633;C\x07new output\x1b]633;D;0\x07", window, cx);
            workbench.with_current_quick_input(window, cx, |input| input.set_value("fir".into()));
            assert_eq!(rows(workbench.quick_inputs.get(picker).unwrap()), [("first", 0, PIN_BUTTON)]);
            workbench.with_current_quick_input(window, cx, |input| input.set_value(String::new()));
            assert_eq!(rows(workbench.quick_inputs.get(picker).unwrap()), pinned);
            let Some(Owner::Terminal(TerminalInput::RunRecent { picks, .. })) = workbench.quick_inputs.owner(picker) else { panic!("expected Run Recent") };
            for pick in picks {
                let command = &workbench.terminal_view.instance(id).unwrap().commands[pick.command.unwrap()];
                assert_eq!(command.output, "old output");
                assert_eq!(command.prompt_line, None);
            }
            workbench.dispose_quick_input(picker, window, cx);
            assert!(workbench.terminal_view.history.pinned.is_none());

            workbench.terminal_view.history.commands = None;
            let (_, fresh) = workbench.recent_command_picks(id);
            let sources: Vec<_> = fresh.iter().map(|pick| (pick.raw_label.as_str(), pick.command, pick.previous_session)).collect();
            assert_eq!(sources, [("second", Some(1), false), ("first", None, true)]);

            workbench.execute_command("workbench.action.terminal.clearPreviousSessionHistory", Vec::new(), window, cx);
            workbench.terminal_data(id, b"\x1b[2J", window, cx);
            assert!(workbench.recent_command_picks(id).1.is_empty(), "erased records alone cannot populate a new picker");
        });
        cx.run_until_parked();
    }

    #[test]
    fn labels_show_line_breaks_and_long_space_runs() {
        assert_eq!(format_label("echo a\nb   c"), "echo a\u{23CE}b\u{22EF}c");
    }

    #[test]
    fn cwds_under_home_are_tilde_collapsed() {
        assert_eq!(collapse_tilde_path(Some("/Users/a/src"), "/Users/a"), "~/src");
        assert_eq!(collapse_tilde_path(Some("/Users/ab"), "/Users/a"), "/Users/ab");
        assert_eq!(collapse_tilde_path(None, "/Users/a"), "");
    }
}
