use std::path::Path;
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use exthost::session::ForwardedRequest;
use gpui::{EntityInputHandler, TestAppContext};
use serde_json::json;

use crate::commands::Outcome;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;
use crate::workbench::goto_symbol::tests::open;

// textMateTokenizationFeature.contribution.ts `_workbench.colorizeTextMateTokens`, as vscode-colorize-perf-tests calls it.
#[gpui::test]
fn colorize_text_mate_tokens_times_a_file_and_fails_without_a_tokenizer(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let extensions = exthost::scan::scan_builtin_extensions(&app_root.join("extensions")).unwrap();
    let theme = load_theme(&extensions, "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-colorize-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.ts"), "let a = 1;\nfunction f() {}\n").unwrap();
    std::fs::write(dir.join("a.txt"), "text").unwrap();
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("User"), None)));
    let (sender, _messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&extensions), settings, HostSync::new(sender), cx));
    let mut colorize = |file: &str| {
        let uri = json!({ "scheme": "file", "path": dir.join(file) });
        match workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("_workbench.colorizeTextMateTokens", vec![uri], window, cx)) {
            Outcome::Ready(result) => result,
            Outcome::Pending(_) => panic!("answers at once"),
        }
    };
    assert!(colorize("a.ts").unwrap()["tokenizeTime"].as_f64().unwrap() >= 0.);
    assert_eq!(colorize("a.txt").unwrap_err()["message"], "Cannot resolve tokenizer for language plaintext");
    let missing = colorize("missing.ts").unwrap_err();
    assert!(missing["message"].as_str().unwrap().starts_with("Cannot resolve text model for resource file:///"), "{missing}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// rscode#370, coreCommands.ts `registerOverwritableCommand`: with an extension's `type` on top, as VSCodeVim's, typed
/// text goes to the extension alone, and its `default:type` runs the editor's own typing, not the extension's again.
#[gpui::test]
fn an_extension_that_overrides_type_types_through_default_type(cx: &mut TestAppContext) {
    let (workbench, cx, host, _) = open(cx, "default-type", "");
    let request = |method: &str, args: serde_json::Value, cx: &mut gpui::VisualTestContext| {
        let request = ForwardedRequest { req: 1, proxy: "MainThreadCommands", method: method.into(), args: args.as_array().unwrap().clone() };
        let outcome = workbench.update_in(cx, |workbench, window, cx| workbench.handle_host_request(request, window, cx));
        cx.run_until_parked();
        outcome
    };
    let lines = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().lines.clone());
    let forwarded = || host.try_iter().filter(|message| message.method == "$executeContributedCommand").map(|message| message.args).collect::<Vec<_>>();

    drop(request("$registerCommand", json!(["type"]), cx));
    workbench.update_in(cx, |workbench, window, cx| workbench.replace_text_in_range(None, "h", window, cx));
    cx.run_until_parked();
    assert_eq!(forwarded(), [vec![json!("type"), json!({ "text": "h" })]]);
    assert_eq!(lines(cx), [""], "the extension decides what the key does");

    drop(request("$executeCommand", json!(["default:type", [{ "text": "h" }], false]), cx));
    assert_eq!(lines(cx), ["h"]);
    assert!(forwarded().is_empty(), "the extension's `type` does not run again");
}

/// sidebarActions.ts `FocusSideBarAction` (ctrl+0): a hidden primary side bar is shown, preserving the active Search view.
#[gpui::test]
fn focus_side_bar_shows_the_hidden_side_bar(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let extensions = exthost::scan::scan_builtin_extensions(&app_root.join("extensions")).unwrap();
    let theme = load_theme(&extensions, "Dark Modern").unwrap();
    let (sender, _messages) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, Languages::new(&extensions), crate::default_settings(), HostSync::new(sender), cx));
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("workbench.view.search", Vec::new(), window, cx));
        window.focus(&workbench.editor_focus, cx);
    });
    workbench.update(cx, |workbench, cx| workbench.set_part_hidden(crate::workbench::layout::Part::SideBar, true, cx));
    assert!(!workbench.read_with(cx, |workbench, _| workbench.is_part_visible(crate::workbench::layout::Part::SideBar)));
    drop(workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("workbench.action.focusSideBar", Vec::new(), window, cx)));
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| workbench.is_part_visible(crate::workbench::layout::Part::SideBar)));
    assert!(workbench.update_in(cx, |workbench, window, _| workbench.search.input(crate::workbench::search_view::SearchField::Query).focus.is_focused(window)));
}
