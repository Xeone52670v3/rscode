//! terminal.quickFix.contribution.ts, quickFixAddon.ts and terminalQuickFixService.ts: after a command finishes,
//! the builtin fixes and those of extension providers (`contributes.terminalQuickFixes`, `$registerQuickFixProvider`)
//! show as a light bulb at the new prompt, in the command decoration's menu and in the action widget
//! (Cmd+. `workbench.action.terminal.showQuickFixes`).

use std::rc::Rc;

use futures::{SinkExt, StreamExt};
use gpui::{Context, Window};
use regex::Regex;
use serde_json::{Value, json};

use super::Workbench;
use super::action_widget::Anchor;
use super::terminal_view::grid;
use crate::action_list::{Item, ItemKind};
use crate::commands::Outcome;
use crate::terminal::quick_fix::{CommandLines, ExtensionLines, Fix, LineBatch, OutputMatch, OutputMatcher, QuickFix, dedup, exit_result_matches};

/// mainThreadTerminalService.ts `$registerQuickFixProvider` caps positive lengths at 40.
const MAX_EXTENSION_LINES: usize = 40;
/// extensions/npm/package.json. Expanding this bounded Unicode wildcard exceeds the regex
/// compiler's size limit. Match the prefix and count the tail in JavaScript UTF-16 units.
const NPM_AUDIT_PATTERN: &str = r"vulnerabilit(?:y|ies)([\s\S]{0,2000})";

#[derive(Default)]
pub(super) struct TerminalQuickFixes {
    /// `$registerQuickFixProvider`: provider id and its extension.
    providers: Vec<(String, String)>,
    /// The fixes of each instance's last command, keyed by terminal id.
    shown: std::collections::HashMap<u32, Shown>,
    /// Dropping the previous task cancels a stale output read or provider wait.
    pending: std::collections::HashMap<u32, gpui::Task<()>>,
    /// How many `_terminal.runQuickFix.<n>` commands the decoration menu has registered.
    menu_commands: usize,
}

impl TerminalQuickFixes {
    pub(super) fn clear(&mut self, id: u32) {
        self.pending.remove(&id);
        self.shown.remove(&id);
    }
}

pub(super) struct Shown {
    command: usize,
    pub fixes: Rc<Vec<QuickFix>>,
}

enum ProviderInput {
    Matched(Value, crate::host_sync::Activation),
    All(CommandLines),
}

/// A `contributes.terminalQuickFixes` entry (`ITerminalCommandSelector`).
struct Selector {
    id: String,
    command_line: Regex,
    output: OutputMatcher,
    audit_tail: bool,
    explain: bool,
}

impl Selector {
    fn matching(entry: &Value, command: &str, exit_code: Option<i32>) -> Option<Self> {
        if !exit_result_matches(entry["commandExitResult"] == "error", exit_code) {
            return None;
        }
        let command_line = Regex::new(entry["commandLineMatcher"].as_str()?).ok()?;
        if !command_line.is_match(command) {
            return None;
        }
        let output = &entry["outputMatcher"];
        let pattern = output["lineMatcher"].as_str()?;
        let audit_tail = pattern == NPM_AUDIT_PATTERN;
        let line_matcher = Regex::new(if audit_tail { "vulnerabilit(?:y|ies)" } else { pattern }).ok()?;
        Some(Self {
            id: entry["id"].as_str()?.to_owned(),
            command_line,
            output: OutputMatcher {
                line_matcher,
                anchor_bottom: output["anchor"] == "bottom",
                offset: output["offset"].as_i64().unwrap_or(0),
                length: (output["length"].as_u64().unwrap_or(1) as usize).min(MAX_EXTENSION_LINES),
            },
            audit_tail,
            explain: entry["kind"] == "explain",
        })
    }

    fn match_output(&self, lines: Vec<String>) -> Option<OutputMatch> {
        let text = lines.join("\n");
        if !self.audit_tail {
            return OutputMatch::from_captures(&self.output.line_matcher, &text, lines);
        }
        let prefix = self.output.line_matcher.find(&text)?;
        let tail = String::from_utf16_lossy(&text[prefix.end()..].encode_utf16().take(2000).collect::<Vec<_>>());
        let whole = format!("{}{tail}", prefix.as_str());
        Some(OutputMatch { groups: vec![Some(whole), Some(tail)], named: Vec::new(), lines })
    }

    fn match_result(&self, command: &str, lines: Vec<String>) -> Option<Value> {
        let output = self.match_output(lines)?;
        let command_match = self.command_line.captures(command)?;
        let mut result = json!({
            "commandLine": command,
            "commandLineMatch": command_match.iter().map(|group| group.map(|group| group.as_str())).collect::<Vec<_>>(),
            "outputMatch": { "regexMatch": output.groups },
        });
        result["outputMatch"]["outputLines"] = Value::Array(output.lines.into_iter().map(Value::String).collect());
        Some(result)
    }

    /// Read the live grid in short foreground turns. The bounded channel leaves
    /// accumulation, matching and construction of the provider payload off the UI.
    async fn match_all_lines(
        self,
        workbench: &gpui::WeakEntity<Workbench>,
        cx: &mut gpui::AsyncApp,
        id: u32,
        index: usize,
        command: String,
        mut reader: CommandLines,
    ) -> Option<(Self, Value)> {
        let (mut send, mut receive) = futures::channel::mpsc::channel::<LineBatch>(1);
        let matched = cx.background_executor().spawn(async move {
            let mut lines = Vec::new();
            while let Some(batch) = receive.next().await {
                batch.append_to(&mut lines)?;
            }
            let result = self.match_result(&command, lines)?;
            Some((self, result))
        });
        while !reader.done() {
            let batch = workbench.read_with(cx, |workbench, _| {
                let instance = workbench.terminal_quick_fix_target(id, index)?;
                reader.read_batch(instance)
            }).ok()??;
            if !batch.is_empty() {
                send.send(batch).await.ok()?;
            }
            if !reader.done() {
                super::terminal_view::yield_once().await;
            }
        }
        drop(send);
        matched.await
    }
}

impl Workbench {
    pub(super) fn register_terminal_quick_fix_actions(&mut self) {
        self.commands.register("workbench.action.terminal.showQuickFixes", |workbench, _, _, cx| {
            workbench.show_terminal_quick_fixes(None, cx);
            Outcome::done()
        });
    }

    pub(super) fn handle_quick_fix_provider_request(&mut self, method: &str, args: &[Value]) {
        let id = args.first().and_then(Value::as_str).unwrap_or_default().to_owned();
        match method {
            "$registerQuickFixProvider" => self.terminal_view.quick_fixes.providers.push((id, args.get(1).and_then(Value::as_str).unwrap_or_default().to_owned())),
            _ => self.terminal_view.quick_fixes.providers.retain(|(known, _)| *known != id),
        }
    }

    /// `_resolveQuickFixes` on `onCommandFinished`: a command with a command line clears the last fixes, then the
    /// builtin fixes and the providers' answers, if any, replace them.
    pub(super) fn terminal_command_finished_quick_fixes(&mut self, id: u32, cx: &mut Context<Self>) {
        self.terminal_view.quick_fixes.clear(id);
        let Some(instance) = self.terminal_view.instance(id) else { return };
        let Some(index) = instance.last_nonempty_command else { return };
        let command = &instance.commands[index];
        let builtin = instance.builtin_quick_fixes(command);
        let selectors = self.extensions.iter()
            .flat_map(|extension| extension.description["contributes"]["terminalQuickFixes"].as_array().into_iter().flatten())
            .filter_map(|entry| Selector::matching(entry, &command.command, command.exit_code));
        let mut requests = Vec::new();
        for selector in selectors {
            let Some(lines) = instance.begin_lines_for_command(command, &selector.output) else { continue };
            let input = match lines {
                ExtensionLines::Ready(lines) => {
                    let Some(result) = selector.match_result(&command.command, lines) else { continue };
                    let activation = self.host.activate_by_event(&format!("onTerminalQuickFixRequest:{}", selector.id));
                    ProviderInput::Matched(result, activation)
                }
                ExtensionLines::All(reader) => ProviderInput::All(reader),
            };
            requests.push((selector, input));
        }
        let command_line = command.command.clone();
        if builtin.is_empty() && requests.is_empty() {
            return;
        }
        let task = cx.spawn(async move |workbench, cx| {
            let mut fixes = builtin;
            for (selector, input) in requests {
                let (selector, match_result, activation) = match input {
                    ProviderInput::Matched(result, activation) => (selector, result, activation),
                    ProviderInput::All(reader) => {
                        let Some((selector, result)) = selector.match_all_lines(&workbench, cx, id, index, command_line.clone(), reader).await else { continue };
                        let Ok(Some(activation)) = workbench.update(cx, |workbench, _| {
                            workbench.terminal_quick_fix_target(id, index)?;
                            Some(workbench.host.activate_by_event(&format!("onTerminalQuickFixRequest:{}", selector.id)))
                        }) else { return };
                        (selector, result, activation)
                    }
                };
                let _ = activation.await;
                let Ok(Some((call, extension))) = workbench.update(cx, |workbench, _| {
                    workbench.terminal_quick_fix_target(id, index)?;
                    let (_, extension) = workbench.terminal_view.quick_fixes.providers.iter().find(|(provider, _)| *provider == selector.id)?.clone();
                    Some((workbench.host.call("ExtHostTerminalService", "$provideTerminalQuickFixes", vec![json!(selector.id), match_result]), extension))
                }) else {
                    continue;
                };
                let Ok(Ok(answer)) = call.await else { continue };
                let answers = match answer {
                    Value::Array(answers) => answers,
                    Value::Null => Vec::new(),
                    answer => vec![answer],
                };
                fixes.extend(answers.iter().filter_map(|answer| parse_extension_fix(&selector.id, &extension, selector.explain, answer)));
            }
            let fixes = dedup(fixes);
            if fixes.is_empty() {
                return;
            }
            let _ = workbench.update(cx, |workbench, cx| {
                if !workbench.terminal_view.instance_mut(id).is_some_and(|instance| instance.register_quick_fix_marker(index)) {
                    return;
                }
                workbench.terminal_view.quick_fixes.shown.insert(id, Shown { command: index, fixes: Rc::new(fixes) });
                cx.notify();
            });
        });
        self.terminal_view.quick_fixes.pending.insert(id, task);
    }

    /// An empty prompt leaves a pending answer eligible. A newer nonempty command
    /// or the loss of the finish marker invalidates pending and published fixes alike.
    fn terminal_quick_fix_target(&self, id: u32, index: usize) -> Option<&crate::terminal::TerminalInstance> {
        self.terminal_view.instance(id).filter(|instance| instance.quick_fix_command_is_live(index))
    }

    /// Both the command's finish and the decoration's cursor marker must survive.
    pub(super) fn live_terminal_quick_fixes(&self, id: u32) -> Option<(&Shown, i64)> {
        let shown = self.terminal_view.quick_fixes.shown.get(&id)?;
        let instance = self.terminal_quick_fix_target(id, shown.command)?;
        Some((shown, instance.quick_fix_marker_row()?))
    }

    /// `showMenu`: the action widget with a Quick Fix header and each fix, at the light bulb or (from the keyboard)
    /// at the cursor.
    pub(super) fn show_terminal_quick_fixes(&mut self, at: Option<gpui::Point<f32>>, cx: &mut Context<Self>) {
        let Some(id) = self.terminal_view.active_instance_id() else { return };
        let Some((shown, line)) = self.live_terminal_quick_fixes(id) else { return };
        let anchor = at.or_else(|| self.terminal_light_bulb_point(id, line)).unwrap_or_default();
        let mut items = vec![Item { label: Some(crate::nls::localize_key(Some("vs/workbench/contrib/terminalContrib/quickFix/browser/quickFixAddon#codeAction.widget.id.quickfix"), "Quick Fix").into_owned()), ..Item::new(ItemKind::Header) }];
        let mut looks = vec![super::code_actions::RowLook { icon: "", color: None, keybinding: None }];
        for (index, fix) in shown.fixes.iter().enumerate() {
            items.push(Item::action(index, fix.label()));
            looks.push(super::code_actions::RowLook { icon: fix.icon(), color: None, keybinding: None });
        }
        self.show_terminal_quick_fix_widget(items, looks, Anchor::Point(anchor), id, shown.command, cx);
    }

    /// The light bulb's window point: the left of the pane at the line's row.
    fn terminal_light_bulb_point(&self, id: u32, line: i64) -> Option<gpui::Point<f32>> {
        let (instance, pane, metrics) = (self.terminal_view.instance(id)?, self.terminal_view.pane_bounds.get(&id)?, self.terminal_view.metrics.as_ref()?);
        let row = line - instance.viewport_y();
        Some(gpui::point(f32::from(pane.origin.x), f32::from(grid::grid_origin(*pane, instance).y) + (row + 1) as f32 * f32::from(metrics.cell_height)))
    }

    /// An accepted fix: a command line goes to the terminal, a URI opens, a port is freed, a command runs.
    pub(super) fn run_terminal_quick_fix(&mut self, id: u32, command: usize, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((shown, _)) = self.live_terminal_quick_fixes(id).filter(|(shown, _)| shown.command == command) else { return };
        let Some(fix) = shown.fixes.get(index).cloned() else { return };
        match &fix.fix {
            Fix::Command { command, execute } => self.run_terminal_command(id, command.clone(), *execute, window, cx),
            Fix::Open(uri) => {
                let outcome = self.execute_command("vscode.open", vec![json!(uri)], window, cx);
                super::quick_access::show_failure(fix.label(), outcome, window, cx);
            }
            Fix::FreePort(port) => self.free_port(id, command, port, window, cx),
            Fix::VscodeCommand { id: command, .. } => drop(self.execute_command(command, Vec::new(), window, cx)),
        }
    }

    /// terminalInstance.ts `freePortKillProcess` and ptyService.ts: the first process `lsof` lists listening on the
    /// port is killed, then the command line is typed again without running it.
    fn free_port(&mut self, id: u32, command: usize, port: &str, window: &mut Window, cx: &mut Context<Self>) {
        let port = port.to_owned();
        let killed = cx.background_executor().spawn(async move {
            #[cfg(unix)]
            let listing = std::process::Command::new("lsof").args(["-nP", "-iTCP", "-sTCP:LISTEN"]).output().ok()?;
            #[cfg(windows)]
            let listing = {
                let mut command = std::process::Command::new("netstat");
                exthost::detach_console(&mut command);
                command.arg("-ano").output().ok()?
            };
            let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
            let line = listing.lines().find(|line| line.contains(&port) && !line.trim().is_empty())?;
            let pid = capture_pid(line)?;
            // SAFETY: kill(2) with a pid and SIGTERM has no memory effects.
            #[cfg(unix)]
            unsafe {
                libc::kill(pid, libc::SIGTERM)
            };
            #[cfg(windows)]
            let _ = crate::ps::kill(pid as u32);
            Some(())
        });
        cx.spawn_in(window, async move |workbench, cx| {
            killed.await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                let Some(instance) = workbench.terminal_quick_fix_target(id, command) else { return };
                if instance.quick_fix_marker_row().is_none() {
                    return;
                }
                workbench.run_terminal_command(id, instance.commands[command].command.clone(), false, window, cx);
            });
        })
        .detach();
    }

    /// `registerMenuItems`: the decoration menu of the command with fixes lists them first, each through a
    /// `_terminal.runQuickFix.<n>` command taking the instance and command index the menu passes.
    pub(super) fn terminal_quick_fix_menu_actions(&mut self, id: u32, command: usize) -> Vec<crate::menus::MenuAction> {
        let Some((shown, _)) = self.live_terminal_quick_fixes(id).filter(|(shown, _)| shown.command == command) else { return Vec::new() };
        let fixes = shown.fixes.clone();
        while self.terminal_view.quick_fixes.menu_commands < fixes.len() {
            let fix_index = self.terminal_view.quick_fixes.menu_commands;
            self.commands.register(format!("_terminal.runQuickFix.{fix_index}"), move |workbench, args, window, cx| {
                let Some(id) = args.first().and_then(Value::as_u64).map(|id| id as u32) else { return Outcome::done() };
                let Some(command) = args.get(1).and_then(Value::as_u64) else { return Outcome::done() };
                workbench.run_terminal_quick_fix(id, command as usize, fix_index, window, cx);
                Outcome::done()
            });
            self.terminal_view.quick_fixes.menu_commands += 1;
        }
        fixes.iter().enumerate().map(|(index, fix)| crate::menus::MenuAction::Command { id: format!("_terminal.runQuickFix.{index}"), title: fix.label(), enabled: true, checked: false, alt: None }).collect()
    }
}

/// mainThreadTerminalService.ts `parseQuickFix` and `getQuickFixesForCommand`: a `uri` opens, an `id` is a
/// command, anything else is a terminal command.
fn parse_extension_fix(id: &str, extension: &str, explain: bool, answer: &Value) -> Option<QuickFix> {
    let fix = if let Some(uri) = answer.get("uri") {
        Fix::Open(crate::uri::Uri::from_json(uri).ok()?.to_string(false))
    } else if let Some(command) = answer.get("id").and_then(Value::as_str) {
        Fix::VscodeCommand { id: command.to_owned(), title: answer["title"].as_str().unwrap_or(command).to_owned() }
    } else {
        Fix::Command { command: answer["terminalCommand"].as_str()?.to_owned(), execute: answer["shouldExecute"].as_bool().unwrap_or(true) }
    };
    Some(QuickFix { id: id.to_owned(), source: extension.to_owned(), explain, fix })
}

/// ptyService.ts `capturePid`, `/\s+(\d+)(?:\s+|$)/`: the first field of digits after a blank. Never the command
/// name that starts an `lsof` line, and never a signed number: `kill` takes 0 and -1 as "every process".
fn capture_pid(line: &str) -> Option<i32> {
    let after_blank = |index: usize| index > 0 || line.starts_with(char::is_whitespace);
    let (_, digits) = line.split_whitespace().enumerate().find(|(index, field)| after_blank(*index) && field.bytes().all(|byte| byte.is_ascii_digit()))?;
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pid_of_a_listing_is_its_first_field_of_digits_after_a_blank() {
        assert_eq!(capture_pid("node      4242 user    23u  IPv4 0x1      0t0  TCP *:3000 (LISTEN)"), Some(4242));
        assert_eq!(capture_pid("  TCP    0.0.0.0:3000    0.0.0.0:0    LISTENING    4242"), Some(4242));
        assert_eq!(capture_pid("-1        4242 user    23u  IPv4 0x1      0t0  TCP *:3000 (LISTEN)"), Some(4242), "a process named -1");
        assert_eq!(capture_pid("0         4242 user    23u  IPv4 0x1      0t0  TCP *:3000 (LISTEN)"), Some(4242), "a process named 0");
        assert_eq!(capture_pid("node *:3000"), None);
    }

    #[test]
    fn extension_answers_become_fixes_by_their_shape() {
        let fix = |answer: Value| parse_extension_fix("ms-vscode.npm-command", "vscode.npm", false, &answer).map(|fix| fix.label());
        assert_eq!(fix(json!({ "terminalCommand": "npm run build" })).as_deref(), Some("Run: npm run build"));
        assert_eq!(fix(json!({ "id": "workbench.action.reloadWindow", "title": "Reload" })).as_deref(), Some("Reload"));
        assert_eq!(fix(json!({ "uri": { "scheme": "https", "authority": "x.y", "path": "/z" } })).as_deref(), Some("Open: https://x.y/z"));
    }

    #[gpui::test]
    fn git_similar_marks_the_new_prompt_at_resolution_and_cannot_run_after_clear(cx: &mut gpui::TestAppContext) {
        let (workbench, id, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
        let written = Rc::new(std::cell::RefCell::new(String::new()));
        let sink = written.clone();
        workbench.update_in(cx, |workbench, window, cx| {
            let instance = workbench.terminal_view.instance_mut(id).unwrap();
            instance.process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
            let rows = instance.term.screen_lines();
            workbench.terminal_data(id, &b"\r\n".repeat(rows), window, cx);
            // The next prompt starts a row below D, in the same PTY read.
            let data = concat!(
                "\x1b]633;A\x07$ \x1b]633;B\x07git sttaus -s\r\n\x1b]633;E;git sttaus -s\x07\x1b]633;C\x07",
                "The most similar commands are\r\n\tstatus\r\n\tstash\r\n\x1b]633;D;1\x07",
                "\r\n\x1b]633;A\x07$ \x1b]633;B\x07",
            );
            workbench.terminal_data(id, data.as_bytes(), window, cx);
        });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            let (shown, line) = workbench.live_terminal_quick_fixes(id).expect("Git Similar");
            assert_eq!(shown.fixes.iter().map(QuickFix::label).collect::<Vec<_>>(), ["Run: git status -s", "Run: git stash -s"]);
            let instance = workbench.terminal_view.instance(id).unwrap();
            let history = instance.term.history_size() as i64;
            assert!(history > 0);
            assert_eq!(line, history + i64::from(instance.term.cursor().point.line.0));
            assert_eq!(instance.command_row(instance.commands[shown.command].end_line), Some(line - 1));
            workbench.terminal_data(id, b"\x1b[A", window, cx);
            assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().1, line, "moving the cursor leaves the registered marker in place");
            workbench.terminal_data(id, b"\x1b[3J", window, cx);
            assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().1, line - history);
            workbench.terminal_data(id, b"\x1b[?1049h", window, cx);
            assert!(workbench.live_terminal_quick_fixes(id).is_none());
            assert!(workbench.terminal_quick_fix_menu_actions(id, 0).is_empty());
            workbench.execute_command("_terminal.runQuickFix.0", vec![json!(id), json!(0)], window, cx);
            workbench.terminal_data(id, b"\x1b[?1049l", window, cx);
            assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().1, line - history);
            assert_eq!(workbench.terminal_quick_fix_menu_actions(id, 0).len(), 2);
            workbench.show_terminal_quick_fixes(None, cx);
            assert!(workbench.action_widget_visible());

            workbench.execute_command("workbench.action.terminal.clear", Vec::new(), window, cx);
            assert!(workbench.live_terminal_quick_fixes(id).is_none());
            assert!(workbench.terminal_quick_fix_menu_actions(id, 0).is_empty());
            workbench.execute_command("acceptSelectedCodeAction", Vec::new(), window, cx);
            workbench.execute_command("_terminal.runQuickFix.0", vec![json!(id), json!(0)], window, cx);
            workbench.show_terminal_quick_fixes(None, cx);
            assert!(!workbench.action_widget_visible());
        });
        cx.executor().advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        assert!(written.borrow().is_empty());
    }

    #[gpui::test]
    fn a_finish_past_the_resized_buffer_cannot_publish_or_run_a_quick_fix(cx: &mut gpui::TestAppContext) {
        let (workbench, _, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
        let written = Rc::new(std::cell::RefCell::new(String::new()));
        for resize_before_publish in [true, false] {
            let sink = written.clone();
            let id = workbench.update(cx, |workbench, cx| {
                // A detached grid keeps its test dimensions when the workbench paints.
                let id = workbench.terminal_view.create_detached(80, 10, ghostty_vt::Config { scrolling_history: 100, ..Default::default() });
                let colors = crate::terminal::colors::TerminalColors::new(&workbench.theme);
                let instance = workbench.terminal_view.instance_mut(id).unwrap();
                instance.process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
                instance.process(&b"\r\n".repeat(135), &colors);
                instance.process(b"\x1b]633;A\x07$ \x1b]633;B\x07git sttaus\r\n\x1b]633;E;git sttaus\x07\x1b]633;C\x07The most similar command is\r\n\tstatus\r\n\x1b]633;D;1\x07", &colors);
                workbench.terminal_command_finished_quick_fixes(id, cx);
                assert!(workbench.terminal_view.quick_fixes.pending.contains_key(&id));
                if resize_before_publish {
                    assert!(workbench.terminal_view.instance_mut(id).unwrap().resize(80, 5));
                }
                id
            });
            cx.run_until_parked();
            workbench.update_in(cx, |workbench, window, cx| {
                if resize_before_publish {
                    assert!(!workbench.terminal_view.quick_fixes.shown.contains_key(&id));
                } else {
                    assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().1, 109);
                    assert_eq!(workbench.terminal_quick_fix_menu_actions(id, 0).len(), 1);
                    assert!(workbench.terminal_view.instance_mut(id).unwrap().resize(80, 5));
                }
                assert!(workbench.live_terminal_quick_fixes(id).is_none());
                assert!(workbench.terminal_quick_fix_menu_actions(id, 0).is_empty());
                workbench.run_terminal_quick_fix(id, 0, 0, window, cx);
            });
        }
        cx.executor().advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        assert!(written.borrow().is_empty());
    }

    /// A failed `git push` without upstream: the fix shows in the widget (Cmd+.) and accepting it runs the command.
    #[gpui::test]
    fn a_finished_command_offers_its_fixes_in_the_action_widget(cx: &mut gpui::TestAppContext) {
        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let written = Rc::new(std::cell::RefCell::new(String::new()));
        let sink = written.clone();
        workbench.update_in(cx, |workbench, window, cx| {
            let launch = crate::terminal::ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
            let id = workbench.add_terminal(launch, None, window, cx);
            workbench.terminal_view.instance_mut(id).unwrap().process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
            let output = "fatal: The current branch feat has no upstream branch.\r\n\r\n    git push --set-upstream origin feat\r\n\r\n";
            let data = format!("\x1b]633;A\x07$ \x1b]633;B\x07git push\r\n\x1b]633;E;git push\x07\x1b]633;C\x07{output}\x1b]633;D;128\x07\x1b]633;A\x07$ \x1b]633;B\x07");
            workbench.terminal_data(id, data.as_bytes(), window, cx);
        });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.terminal.showQuickFixes", Vec::new(), window, cx)));
        let labels = workbench.read_with(cx, |workbench, _| workbench.action_widget_labels());
        assert_eq!(labels, ["Quick Fix", "Run: git push --set-upstream origin feat"]);
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("acceptSelectedCodeAction", Vec::new(), window, cx)));
        cx.executor().advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(*written.borrow(), "git push --set-upstream origin feat\r");
        assert!(!workbench.read_with(cx, |workbench, _| workbench.action_widget_visible()));
    }

    #[test]
    fn npm_audit_captures_at_most_2000_utf16_units_after_the_first_match() {
        let entry = json!({ "id": "ms-vscode.npm-audit", "commandLineMatcher": "npm", "commandExitResult": "success", "outputMatcher": { "lineMatcher": NPM_AUDIT_PATTERN } });
        let selector = Selector::matching(&entry, "npm install", Some(0)).unwrap();
        assert!(selector.match_output(vec!["all clear".into()]).is_none());
        for prefix in ["vulnerability", "vulnerabilities"] {
            let tail = format!("\n{}!", "🙂".repeat(999));
            let result = selector.match_output(vec![format!("3 {prefix}{tail}outside")]).unwrap();
            assert_eq!(result.groups, [Some(format!("{prefix}{tail}")), Some(tail)]);
        }
    }

    #[gpui::test]
    fn zero_length_top_provider_reads_past_forty_lines_only_for_the_live_command(cx: &mut gpui::TestAppContext) {
        let (workbench, id, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
        let (sender, messages) = std::sync::mpsc::channel();
        let lines: Vec<_> = (0..93).map(|i| i.to_string()).collect();
        let data = format!("\x1b]633;A\x07$ \x1b]633;B\x07check\r\n\x1b]633;E;check\x07\x1b]633;C\x07skip\r\n{}\r\n\x1b]633;D;0\x07", lines.join("\r\n"));
        let event = json!("onTerminalQuickFixRequest:test.output");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.host = crate::host_sync::HostSync::new(sender);
            let entry = json!({
                "id": "test.output", "commandLineMatcher": "^check$", "commandExitResult": "success",
                "outputMatcher": { "anchor": "top", "offset": 1, "length": 0, "lineMatcher": r"(?s)^0\n.*\n(92)$" },
            });
            workbench.extensions.push(exthost::scan::ScannedExtension {
                id: "test.provider".into(),
                location: Default::default(),
                description: std::sync::Arc::new(json!({ "contributes": { "terminalQuickFixes": [entry] } })),
            });
            workbench.handle_quick_fix_provider_request("$registerQuickFixProvider", &[json!("test.output"), json!("test.provider")]);
            workbench.terminal_data(id, data.as_bytes(), window, cx);
            workbench.terminal_data(id, b"\x1b[2J", window, cx);
        });
        cx.run_until_parked();
        assert!(!messages.try_iter().any(|message| message.method == "$activateByEvent" && message.args.first() == Some(&event)));

        workbench.update_in(cx, |workbench, window, cx| {
            workbench.terminal_data(id, data.as_bytes(), window, cx);
            assert!(!messages.try_iter().any(|message| message.method == "$activateByEvent" && message.args.first() == Some(&event)));
        });
        cx.run_until_parked();
        let activation = messages.try_iter().find(|message| message.method == "$activateByEvent" && message.args.first() == Some(&event)).expect("matched across batches");
        activation.reply.unwrap().send(Ok(json!(true))).unwrap();
        cx.run_until_parked();
        let provide = messages.try_iter().find(|message| message.method == "$provideTerminalQuickFixes").expect("provider request");
        assert_eq!(provide.args[1]["outputMatch"]["outputLines"], json!(lines));
        assert_eq!(provide.args[1]["outputMatch"]["regexMatch"][1], "92");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.terminal_data(id, b"\r\n$ ", window, cx);
        });
        provide.reply.unwrap().send(Ok(json!([{ "terminalCommand": "repair" }]))).unwrap();
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            let (shown, line) = workbench.live_terminal_quick_fixes(id).unwrap();
            assert_eq!(shown.fixes[0].label(), "Run: repair");
            let instance = workbench.terminal_view.instance(id).unwrap();
            assert_eq!(instance.command_row(instance.commands[shown.command].end_line), Some(line - 1), "the prompt arrived while the provider was pending");
            workbench.terminal_data(id, data.as_bytes(), window, cx);
            workbench.terminal_data(id, b"\x1b]633;A\x07$ \x1b]633;B\x07other\r\n\x1b]633;E;other\x07\x1b]633;C\x07\x1b]633;D;0\x07", window, cx);
            assert!(!workbench.terminal_view.quick_fixes.pending.contains_key(&id));
            workbench.terminal_data(id, data.as_bytes(), window, cx);
            assert_eq!(workbench.terminal_view.quick_fixes.pending.len(), 1);

            let instance = workbench.terminal_view.instance(id).unwrap();
            let previous = instance.last_nonempty_command.unwrap();
            let count = instance.commands.len();
            let launch = crate::terminal::ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
            workbench.reuse_terminal(id, launch, "", window, cx);
            assert!(workbench.terminal_view.quick_fixes.pending.is_empty());
            let instance = workbench.terminal_view.instance_mut(id).unwrap();
            assert_eq!(instance.commands.len(), count);
            assert!(!instance.register_quick_fix_marker(previous));

            workbench.terminal_data(id, data.as_bytes(), window, cx);
            assert_eq!(workbench.terminal_view.quick_fixes.pending.len(), 1);
            workbench.dispose_terminal(id, 1, window, cx);
            assert!(workbench.terminal_view.quick_fixes.pending.is_empty());
        });
        cx.run_until_parked();
        assert!(!messages.try_iter().any(|message| message.method == "$provideTerminalQuickFixes"));
    }

    /// extensions/npm/src/test/npmAuditQuickFix.test.ts (#352910): `ms-vscode.npm-audit` from the built-in npm
    /// extension activates on a succeeding npm command with vulnerability warnings, sends the captured output to
    /// `$provideTerminalQuickFixes`, offers the returned audit commands in the widget and runs the chosen fix.
    #[gpui::test]
    fn npm_audit_quick_fix_provider_answers_vulnerability_warnings(cx: &mut gpui::TestAppContext) {
        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let npm = exthost::scan::scan_extension(&app_root.join("extensions/npm"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (sender, messages) = std::sync::mpsc::channel();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx));
        let written = Rc::new(std::cell::RefCell::new(String::new()));
        let sink = written.clone();
        let id = workbench.update_in(cx, |workbench, window, cx| {
            workbench.extensions.push(npm);
            let launch = crate::terminal::ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
            let id = workbench.add_terminal(launch, None, window, cx);
            workbench.terminal_view.instance_mut(id).unwrap().process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
            id
        });
        cx.run_until_parked();
        let _ = messages.try_iter().count();
        workbench.update_in(cx, |workbench, window, cx| {
            // Non-npm command and failing npm command must not activate `ms-vscode.npm-audit`.
            let non_npm = "\x1b]633;A\x07$ \x1b]633;B\x07echo ok\r\n\x1b]633;E;echo ok\x07\x1b]633;C\x073 vulnerabilities\r\n\x1b]633;D;0\x07\x1b]633;A\x07$ \x1b]633;B\x07";
            workbench.terminal_data(id, non_npm.as_bytes(), window, cx);
            let failing_npm = "\x1b]633;A\x07$ \x1b]633;B\x07npm audit\r\n\x1b]633;E;npm audit\x07\x1b]633;C\x071 high severity vulnerability\r\n  npm audit fix --force\r\n\x1b]633;D;1\x07\x1b]633;A\x07$ \x1b]633;B\x07";
            workbench.terminal_data(id, failing_npm.as_bytes(), window, cx);
        });
        cx.run_until_parked();
        assert!(!messages.try_iter().any(|message| message.method == "$activateByEvent" && message.args.first() == Some(&json!("onTerminalQuickFixRequest:ms-vscode.npm-audit"))));

        // An empty Enter in the same read as D must not hide npm's finish.
        const EMPTY_ENTER: &str = "\r\n\x1b]633;E;\x07\x1b]633;C\x07\x1b]633;D;0\x07\x1b]633;A\x07$ \x1b]633;B\x07";
        let install = workbench.update_in(cx, |workbench, window, cx| {
            let output = "added 120 packages, and audited 121 packages in 3s\r\n\r\n3 vulnerabilities (1 moderate, 2 high)\r\n\r\nTo address all issues, run:\r\n  npm audit fix\r\n\r\nRun `npm audit` for details.\r\n";
            let data = format!("\x1b]633;A\x07$ \x1b]633;B\x07npm install\r\n\x1b]633;E;npm install\x07\x1b]633;C\x07{output}\x1b]633;D;0\x07\x1b]633;A\x07$ \x1b]633;B\x07{EMPTY_ENTER}");
            workbench.terminal_data(id, data.as_bytes(), window, cx);
            let commands = &workbench.terminal_view.instance(id).unwrap().commands;
            assert!(commands.last().unwrap().command.is_empty());
            assert_eq!(commands[commands.len() - 2].command, "npm install");
            commands.len() - 2
        });
        let activation = messages.try_iter().find(|message| message.method == "$activateByEvent" && message.args == [json!("onTerminalQuickFixRequest:ms-vscode.npm-audit"), json!(0)]).expect("activates ms-vscode.npm-audit");
        workbench.update_in(cx, |workbench, window, cx| {
            let reg = exthost::session::ForwardedRequest { req: 1, proxy: "MainThreadTerminalService", method: "$registerQuickFixProvider".into(), args: vec![json!("ms-vscode.npm-audit"), json!("vscode.npm")] };
            drop(workbench.handle_terminal_request(reg, window, cx));
        });
        let _ = activation.reply.expect("activation call").send(Ok(json!(true)));
        cx.run_until_parked();

        let provide = messages.try_iter().find(|message| message.method == "$provideTerminalQuickFixes").expect("queries $provideTerminalQuickFixes");
        assert_eq!(provide.args[0], json!("ms-vscode.npm-audit"));
        assert_eq!(provide.args[1]["commandLine"], json!("npm install"));
        let captured = provide.args[1]["outputMatch"]["regexMatch"][1].as_str().expect("captured vulnerability block");
        assert!(captured.contains("npm audit fix") && captured.contains("npm audit"), "captured: {captured:?}");
        // A second empty Enter arrives while the provider is still answering.
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.terminal_data(id, EMPTY_ENTER.as_bytes(), window, cx);
            let commands = &workbench.terminal_view.instance(id).unwrap().commands;
            assert_eq!(commands.len(), install + 3);
            assert!(commands.last().unwrap().command.is_empty());
        });
        let _ = provide.reply.expect("provide call").send(Ok(json!([{ "terminalCommand": "npm audit fix" }, { "terminalCommand": "npm audit" }])));
        cx.run_until_parked();

        assert!(!messages.try_iter().any(|message| message.method == "$provideTerminalQuickFixes"), "empty prompts must not request the same fixes again");
        workbench.update_in(cx, |workbench, window, cx| {
            assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().0.command, install);
            workbench.terminal_data(id, EMPTY_ENTER.as_bytes(), window, cx);
            assert_eq!(workbench.live_terminal_quick_fixes(id).unwrap().0.command, install);
            workbench.execute_command("workbench.action.terminal.showQuickFixes", Vec::new(), window, cx);
        });
        let labels = workbench.read_with(cx, |workbench, _| workbench.action_widget_labels());
        assert_eq!(labels, ["Quick Fix", "Run: npm audit fix", "Run: npm audit"]);
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("acceptSelectedCodeAction", Vec::new(), window, cx)));
        cx.executor().advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(*written.borrow(), "npm audit fix\r");

        // A subsequent real command or the loss of D still invalidates a late reply.
        for invalidate in ["\x1b]633;A\x07$ \x1b]633;B\x07echo ok\r\n\x1b]633;E;echo ok\x07\x1b]633;C\x07ok\r\n\x1b]633;D;0\x07", "\x1b[2J"] {
            workbench.update_in(cx, |workbench, window, cx| {
                let data = b"\x1b]633;A\x07$ \x1b]633;B\x07npm install\r\n\x1b]633;E;npm install\x07\x1b]633;C\x071 vulnerability\r\n\x1b]633;D;0\x07";
                workbench.terminal_data(id, data, window, cx);
            });
            cx.run_until_parked();
            let late = messages.try_iter().find(|message| message.method == "$provideTerminalQuickFixes").expect("provider request");
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.terminal_data(id, invalidate.as_bytes(), window, cx);
            });
            let _ = late.reply.expect("provide call").send(Ok(json!([{ "terminalCommand": "npm audit fix" }])));
            cx.run_until_parked();
            assert!(workbench.read_with(cx, |workbench, _| !workbench.terminal_view.quick_fixes.shown.contains_key(&id)));
        }
    }

    /// End-to-end extension integration (#352910): starts the real Bun extension host with the 1.151.0 `vscode.npm`
    /// extension, runs `npm install` on a temporary fixture with a known vulnerability, matches `ms-vscode.npm-audit`
    /// on the terminal buffer, activates `onTerminalQuickFixRequest:ms-vscode.npm-audit`, calls
    /// `$provideTerminalQuickFixes` and parses the returned fixes.
    #[test]
    #[ignore = "starts Bun extension host and runs npm install: cargo gc test -p app -- --ignored live_npm_extension_offers_audit_quick_fixes"]
    fn live_npm_extension_offers_audit_quick_fixes_for_vulnerable_fixture() {
        use exthost::rpc::{Arg, Reply};
        use exthost::scan::scan_extension;
        use exthost::session::{Session, SessionPaths, init_data, workspace_data};
        use exthost::{ExtensionHost, HostOptions, Runtime};
        use std::time::{Duration, Instant};

        let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
        let extensions_dir = std::env::var_os("VSCODE_GPUI_EXTENSIONS").map(std::path::PathBuf::from).unwrap_or_else(|| app_root.join("extensions"));
        let npm_ext = scan_extension(&extensions_dir.join("npm"), true).expect("scan built-in npm extension");
        let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let colors = crate::terminal::colors::TerminalColors::new(&crate::theme::load_theme(&[themes], "Dark Modern").unwrap());

        let folder = std::env::temp_dir().join(format!("rscode-npm-audit-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("package.json"), r#"{"name":"audit-fixture","version":"1.0.0","dependencies":{"lodash":"4.17.15"}}"#).unwrap();
        let npm_run = std::process::Command::new("npm").args(["install", "--ignore-scripts", "--no-fund"]).current_dir(&folder).output().expect("npm install runs");
        assert!(npm_run.status.success(), "npm install failed: {}", String::from_utf8_lossy(&npm_run.stderr));
        let mut combined = String::from_utf8_lossy(&npm_run.stdout).into_owned();
        combined.push_str(&String::from_utf8_lossy(&npm_run.stderr));

        // Feed the real npm install output into a terminal with OSC 633 shell integration.
        let launch = crate::terminal::ShellLaunchConfig { extension_pty: true, cwd: folder.clone(), ..Default::default() };
        let (mut instance, _) = crate::terminal::TerminalInstance::new(1, launch, 120, 40, ghostty_vt::Config::default());
        let crlf = combined.replace('\n', "\r\n");
        let stream = format!("\x1b]633;A\x07$ \x1b]633;B\x07npm install\r\n\x1b]633;E;npm install\x07\x1b]633;C\x07{crlf}\x1b]633;D;0\x07");
        instance.process(stream.as_bytes(), &colors);
        let command = instance.commands.last().expect("finished command");

        // Match using the real `ms-vscode.npm-audit` entry from `extensions/npm/package.json`.
        let entry = npm_ext.description["contributes"]["terminalQuickFixes"]
            .as_array()
            .expect("terminalQuickFixes")
            .iter()
            .find(|entry| entry["id"] == "ms-vscode.npm-audit")
            .expect("ms-vscode.npm-audit contribution");
        let selector = Selector::matching(entry, &command.command, command.exit_code).expect("npm install matches");
        let lines = instance.lines_for_command(command, &selector.output).expect("lines for command");
        let command_match = selector.command_line.captures(&command.command).expect("commandLineMatcher matches");
        let output_match = selector.match_output(lines).expect("outputMatcher matches");
        let match_result = json!({
            "commandLine": command.command,
            "commandLineMatch": command_match.iter().map(|group| group.map(|group| group.as_str())).collect::<Vec<_>>(),
            "outputMatch": { "regexMatch": output_match.groups, "outputLines": output_match.lines },
        });

        // Start the real Bun extension host with the built-in npm extension and invoke `$provideTerminalQuickFixes`.
        let extensions = vec![npm_ext];
        let user_data = folder.join(".user-data");
        let workspace = config::workspace::Workspace::folder(folder.clone());
        let paths = SessionPaths { app_root: &app_root, user_data: &user_data, workspace: Some(&workspace) };
        let init = init_data(&paths, &extensions, "1.151.0");
        let entry_js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../out-exthost/bootstrap-exthost.js");
        let host = ExtensionHost::start(HostOptions { runtime: Runtime::Bun, entry: &entry_js, extra_env: vec![], extra_args: vec![], inbox: Default::default() }, &init).unwrap();
        let mut session = Session::new(host);
        session.start(&extensions, Some(workspace_data(&init, &workspace))).unwrap();
        session.call("ExtHostExtensionService", "$activateByEvent", vec![Arg::Json(json!("onTerminalQuickFixRequest:ms-vscode.npm-audit")), Arg::Json(json!(0))], Duration::from_secs(30)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !session.log.host_calls.contains_key("MainThreadTerminalService.$registerQuickFixProvider") && Instant::now() < deadline {
            session.pump(Duration::from_millis(50)).unwrap();
        }
        assert!(session.log.host_calls.contains_key("MainThreadTerminalService.$registerQuickFixProvider"), "npm did not register quick fix provider: {:?}", session.log.activation_errors);
        let reply = session.call("ExtHostTerminalService", "$provideTerminalQuickFixes", vec![Arg::Json(json!("ms-vscode.npm-audit")), Arg::Json(match_result)], Duration::from_secs(15)).unwrap();
        let Reply::Json(Value::Array(answers)) = reply else { panic!("expected quick fix array, got {reply:?}") };
        let labels: Vec<String> = answers.iter().filter_map(|answer| parse_extension_fix("ms-vscode.npm-audit", "vscode.npm", false, answer)).map(|fix| fix.label()).collect();
        assert_eq!(labels, vec!["Run: npm audit fix --force", "Run: npm audit"]);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
