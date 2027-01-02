use super::*;

#[test]
fn ctrl_space_toggles_details_while_a_suggestion_is_focused() {
    use crate::keybindings::{Resolution, Resolver, default_keybindings, parse_keybinding};
    let resolver = Resolver::new(default_keybindings(&[]), Vec::new());
    let mut context: std::collections::HashMap<String, Value> = ["terminalFocus", "terminalHasBeenCreated", "terminalIsOpen", "terminalProcessSupported"].iter().map(|key| (key.to_string(), json!(true))).collect();
    context.insert("config.terminal.integrated.suggest.enabled".into(), json!(true));
    let ctrl_space = parse_keybinding("ctrl+space")[0];
    let command = |context: &std::collections::HashMap<String, Value>| match resolver.resolve(context, &[], ctrl_space) {
        Resolution::KbFound { command, .. } => command,
        other => panic!("{other:?}"),
    };
    assert_eq!(command(&context), "workbench.action.terminal.triggerSuggest");
    context.insert("terminalSuggestWidgetVisible".into(), json!(true));
    context.insert("simpleSuggestWidgetHasFocusedSuggestion".into(), json!(true));
    assert_eq!(command(&context), "workbench.action.terminal.suggestToggleDetails");
}

fn prompt(value: &str, cursor: usize) -> PromptState {
    PromptState { value: value.into(), prefix: value.chars().take(cursor).collect(), cursor, ghost: None }
}

fn completion(label: &str, start: usize, end: usize) -> TerminalCompletion {
    TerminalCompletion { replacement_range: Some((start, end)), ..TerminalCompletion::new(label, "ext:test") }
}

#[gpui::test]
fn open_suggestions_use_the_new_line_height_on_the_first_frame(cx: &mut gpui::TestAppContext) {
    let (workbench, id, cx) = crate::workbench::terminal_view::tests::workbench_with_extension_terminal(cx);
    let font_size = workbench.update(cx, |workbench, cx| {
        let item = TerminalCompletionItem::new(completion("checkout", 0, 0), None);
        let suggest = &mut workbench.terminal_view.suggest;
        suggest.instance = Some(id);
        suggest.model = Some(TerminalCompletionModel::new(vec![item], LineContext::new("", 0)));
        workbench.show_terminal_suggestions(false, cx);
        cx.notify();
        workbench.terminal_view.metrics.as_ref().unwrap().font_size
    });
    cx.run_until_parked();

    for (height, expected) in [(2, 2.), (1, 1.5), (2, 2.), (0, 1.5)] {
        let mut user = config::model::ConfigurationModel::default();
        user.set_value("terminal.integrated.resizeDimensionsOverlay.enabled", json!(false));
        user.set_value("terminal.integrated.lineHeight", json!(height));
        // Draw exactly once: a later notification would mask a stale row height.
        cx.update(|window, cx| {
            workbench.read(cx).settings.lock().unwrap().configuration.compare_and_update_local_user(user);
            window.refresh();
            drop(window.draw(cx));
        });
        let row = cx.debug_bounds("terminal-suggest-row-0").expect("suggestions stay open");
        assert_eq!(row.size.height, px(expected * font_size), "lineHeight = {height}");
    }
}

#[test]
fn accepting_types_the_rest_of_the_word() {
    let sequence = accept_sequence(&completion("checkout", 4, 6), &prompt("git ch", 6), None, false);
    assert_eq!(sequence, "eckout");
}

#[test]
fn accepting_replaces_what_does_not_match_and_deletes_the_rest_of_the_word() {
    // `git cx|yz`: one backspace over `x`, two deletes over `yz`.
    let sequence = accept_sequence(&completion("checkout", 4, 6), &prompt("git cxyz", 6), None, false);
    assert_eq!(sequence, "\x7f\x1b[3~\x1b[3~heckout");
}

#[test]
fn accepting_escapes_spaces_in_folders() {
    let folder = TerminalCompletion { kind: Some(TerminalCompletionItemKind::Folder), ..completion("my dir/", 3, 5) };
    assert_eq!(accept_sequence(&folder, &prompt("cd my", 5), None, false), "\\ dir/");
}

#[test]
fn run_on_enter_follows_the_setting() {
    let item = completion("ls", 0, 2);
    assert_eq!(accept_sequence(&item, &prompt("ls", 2), Some("exactMatch"), false), "\r");
    assert_eq!(accept_sequence(&item, &prompt("l", 1), Some("exactMatch"), false), "s");
    assert_eq!(accept_sequence(&item, &prompt("l", 1), Some("always"), false), "s\r");
    assert_eq!(accept_sequence(&item, &prompt("l", 1), Some("never"), false), "s");
}

#[test]
fn a_trailing_space_follows_everything_but_folders() {
    assert_eq!(accept_sequence(&completion("ls", 0, 1), &prompt("l", 1), None, true), "s ");
    let folder = TerminalCompletion { kind: Some(TerminalCompletionItemKind::Folder), ..completion("src/", 0, 1) };
    assert_eq!(accept_sequence(&folder, &prompt("s", 1), None, true), "rc/");
}

#[test]
fn the_inline_suggestion_takes_the_ghost_text_and_a_matching_completion() {
    let state = PromptState { value: "git checkout".into(), prefix: "git ch".into(), cursor: 6, ghost: Some(6) };
    let mut completions = vec![TerminalCompletion { detail: Some("Switch branches".into()), ..completion("checkout", 4, 6) }];
    let item = inline_completion_item(&state, 0, &json!("alwaysOnTop"), None, &mut completions);
    assert!(!item.is_invalid);
    assert_eq!(item.completion.label, "checkout");
    assert_eq!(item.completion.replacement_range, Some((4, 6)));
    assert_eq!(item.completion.detail.as_deref(), Some("Switch branches"));
    assert_eq!(item.completion.kind, Some(TerminalCompletionItemKind::InlineSuggestionAlwaysOnTop));
    assert!(completions.is_empty());
    assert!(inline_completion_item(&prompt("git ch", 6), 0, &json!("alwaysOnTop"), None, &mut Vec::new()).is_invalid);
    assert!(inline_completion_item(&state, 0, &json!("off"), None, &mut Vec::new()).is_invalid);
}
