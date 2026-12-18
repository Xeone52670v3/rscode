use std::path::Path;

use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};

use super::*;
use crate::workbench::input_box_view::InputId;

fn workbench(cx: &mut TestAppContext, capabilities: Value) -> (Entity<Workbench>, std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, &mut VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx));
    workbench.update_in(cx, |workbench, window, cx| {
        let mut session = crate::debug::session::Session::new("a".into(), 7, json!({ "type": "node", "name": "A", "request": "launch" }), json!({}), None, json!({}));
        session.capabilities = capabilities;
        session.initialized = true;
        workbench.debug.sessions = vec![session];
        workbench.debug.focus.session = Some("a".into());
        workbench.debug_console.history.add("print(0)");
        workbench.open_debug_console(true, window, cx);
        window.focus(&workbench.debug_console.input_focus, cx);
    });
    cx.run_until_parked();
    (workbench, receiver, cx)
}

fn type_text(workbench: &Entity<Workbench>, cx: &mut VisualTestContext, text: &str) {
    for char in text.chars() {
        workbench.update_in(cx, |workbench, window, cx| _ = workbench.edit_input_box(InputId::DebugConsole, window, cx, |input| input.insert(None, &char.to_string())));
    }
    cx.run_until_parked();
}

/// Answers the last `completions` request with `targets`; the arguments it was sent with.
fn answer(workbench: &Entity<Workbench>, receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, cx: &mut VisualTestContext, targets: Value) -> Option<Value> {
    let request = receiver.try_iter().filter(|message| message.method == "$sendDAMessage").map(|message| message.args[1].clone()).filter(|request| request["command"] == "completions").last()?;
    workbench.update(cx, |workbench, _| workbench.debug.session_mut("a").unwrap().accept_response(&json!({ "type": "response", "request_seq": request["seq"], "success": true, "command": "completions", "body": { "targets": targets } })));
    cx.run_until_parked();
    Some(request["arguments"].clone())
}

fn labels(workbench: &Entity<Workbench>, cx: &mut VisualTestContext) -> Vec<String> {
    workbench.read_with(cx, |workbench, _| workbench.debug_console.suggest.as_ref().map(|suggest| suggest.items.iter().map(|item| item.label.clone()).collect()).unwrap_or_default())
}

/// repl.ts `provideCompletionItems`: typing asks the adapter at the caret; its targets come filtered by the typed
/// word, then the matching history; Tab inserts the focused one over its range.
#[gpui::test]
fn typing_asks_the_adapter_and_tab_inserts_the_focused_completion(cx: &mut TestAppContext) {
    let (workbench, receiver, cx) = workbench(cx, json!({ "supportsCompletionsRequest": true }));
    type_text(&workbench, cx, "pr");
    let arguments = answer(&workbench, &receiver, cx, json!([{ "label": "process", "type": "variable", "length": 2 }, { "label": "print", "type": "function", "detail": "f()", "length": 2 }, { "label": "zzz", "length": 2 }])).expect("a completions request");
    assert_eq!(arguments, json!({ "text": "pr", "column": 3, "line": 1 }));
    // Equal scores, then the labels: the history entry has a `sortText`, the targets none.
    assert_eq!(labels(&workbench, cx), ["print", "print(0)", "process"]);
    let keys = workbench.update_in(cx, |workbench, window, _| workbench.key_context(window));
    assert_eq!(keys["suggestWidgetVisible"], true);
    assert_eq!(keys["historyNavigationBackwardsEnabled"], false);
    assert_eq!(keys["acceptSuggestionOnEnter"], false, "debug.console.acceptSuggestionOnEnter is off");
    for _ in 0..2 {
        workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("selectNextSuggestion", vec![], window, cx));
    }
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("acceptSelectedSuggestion", vec![], window, cx));
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.debug_console.input.value, "process");
        assert!(workbench.debug_console.suggest.is_none());
    });
}

/// 1.148.0: an item's `start` and `length` give its range, reaching the cursor, and a `selectionStart` places the
/// caret inside the inserted text.
#[gpui::test]
fn an_items_start_and_length_give_the_range_it_replaces(cx: &mut TestAppContext) {
    let (workbench, receiver, cx) = workbench(cx, json!({ "supportsCompletionsRequest": true }));
    type_text(&workbench, cx, "obj.ba");
    answer(&workbench, &receiver, cx, json!([{ "label": "[\"bar!\"]", "start": 3, "length": 1 }, { "label": "baz", "text": "baz()", "selectionStart": 4 }]));
    assert_eq!(labels(&workbench, cx), ["[\"bar!\"]", "baz"]);
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("acceptSelectedSuggestion", vec![], window, cx));
    workbench.read_with(cx, |workbench, _| assert_eq!(workbench.debug_console.input.value, "obj[\"bar!\"]"));
    type_text(&workbench, cx, ".b");
    answer(&workbench, &receiver, cx, json!([{ "label": "baz", "text": "baz()", "length": 1, "selectionStart": 4 }]));
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("acceptSelectedSuggestion", vec![], window, cx));
    workbench.read_with(cx, |workbench, _| {
        let input = &workbench.debug_console.input;
        assert_eq!(input.value, "obj[\"bar!\"].baz()");
        assert_eq!(input.selection, (16, 16), "the caret between the parentheses");
    });
}

/// Without `supportsCompletionsRequest` the input has no provider: no request, no widget.
#[gpui::test]
fn a_session_without_completions_asks_nothing(cx: &mut TestAppContext) {
    let (workbench, receiver, cx) = workbench(cx, json!({}));
    type_text(&workbench, cx, "pr");
    assert!(answer(&workbench, &receiver, cx, json!([])).is_none());
    assert!(labels(&workbench, cx).is_empty());
}

/// repl.ts: the console input is a code editor with `SnippetController2` (`getSimpleCodeEditorWidgetOptions`), so
/// `editor.action.insertSnippet` writes into it at its caret, with its line variables and first placeholder selected.
#[gpui::test]
fn insert_snippet_writes_into_the_focused_console_input(cx: &mut TestAppContext) {
    let (workbench, _receiver, cx) = workbench(cx, json!({}));
    type_text(&workbench, cx, "x = ");
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("editor.action.insertSnippet", vec![json!({ "snippet": "print(${1:value}, $TM_LINE_NUMBER)" })], window, cx)));
    cx.run_until_parked();
    let (value, selected) = workbench.read_with(cx, |workbench, _| (workbench.debug_console.input.value.clone(), workbench.debug_console.input.selected_text()));
    assert_eq!((value.as_str(), selected.as_str()), ("x = print(value, 1)", "value"));
}
