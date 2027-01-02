use std::collections::HashMap;

use serde_json::json;

use super::*;
use crate::scm_history::COLOR_REGISTRY;

fn item(id: &str, parents: &[&str]) -> HistoryItem {
    HistoryItem { id: id.into(), parent_ids: parents.iter().map(|parent| parent.to_string()).collect(), ..HistoryItem::default() }
}

fn merge_graph(items: &[HistoryItem]) -> Vec<HistoryItemViewModel> {
    to_history_item_view_models(items, &HashMap::new(), None, None, None, false, false, None)
}

/// M merges A and B, which both come from C.
fn merge_items() -> Vec<HistoryItem> {
    vec![item("M", &["A", "B"]), item("A", &["C"]), item("B", &["C"]), item("C", &[])]
}

#[test]
fn merge_commit_branches_out_and_joins_back() {
    use Segment::*;
    let [fg1, fg2, ..] = COLOR_REGISTRY;
    let view_models = merge_graph(&merge_items());

    let merge = &view_models[0];
    assert_eq!(
        graph_paths(merge),
        [
            GraphPath { color: fg2, width: 1., segments: vec![Move(11., 11.), Arc { radius: 11., sweep: true, x: 22., y: 22. }, Move(11., 11.), Line(11., 11.)] },
            GraphPath { color: fg1, width: 1., segments: vec![Move(11., 11.), Line(11., 22.)] },
        ]
    );
    assert_eq!(graph_discs(merge), [(7., None), (5., Some(fg1)), (4., None), (2., Some(fg1))]);

    let join = &view_models[3];
    assert_eq!(
        graph_paths(join),
        [
            GraphPath { color: fg2, width: 1., segments: vec![Move(22., 0.), Arc { radius: 11., sweep: true, x: 11., y: 11. }, Line(11., 11.)] },
            GraphPath { color: fg1, width: 1., segments: vec![Move(11., 0.), Line(11., 11.)] },
        ]
    );
    assert_eq!(graph_discs(join), [(6., None), (4., Some(fg1))]);
}

#[test]
fn history_options_ask_for_the_ref_revisions_after_the_loaded_items() {
    let current = HistoryItemRef { id: "refs/heads/main".into(), revision: Some("abc".into()), ..HistoryItemRef::default() };
    let remote = HistoryItemRef { id: "refs/remotes/origin/main".into(), ..HistoryItemRef::default() };
    let options = history_options(&[current, remote], 50, 100);
    assert_eq!(options, json!({ "historyItemRefs": ["abc", "refs/remotes/origin/main"], "limit": 50, "skip": 100 }));
}

#[test]
fn load_more_follows_a_page_that_ends_before_the_root() {
    let items = merge_items();
    assert!(has_more(&merge_graph(&items[..3])));
    assert!(!has_more(&merge_graph(&items)));
    assert!(!has_more(&[]));
}

#[test]
fn changes_of_an_item_compare_it_with_its_first_parent() {
    let view_models = merge_graph(&merge_items());
    let refs = CurrentRefs::default();
    assert_eq!(changes_request(&view_models[0], &refs, None), Some(("M".into(), Some("A".into()))));
    assert_eq!(changes_request(&view_models[3], &refs, None), Some(("C".into(), None)));
}

fn reference(id: &str, category: Option<&str>) -> HistoryItemRef {
    HistoryItemRef { id: id.into(), name: id.rsplit('/').next().unwrap().into(), category: category.map(str::to_string), ..HistoryItemRef::default() }
}

// scmHistoryViewPane.ts `_resolveHistoryItemFilter`.
#[test]
fn a_refs_filter_keeps_the_refs_still_there_and_falls_back_to_auto() {
    let current = [Some(reference("refs/heads/main", None)), None, None];
    let filter = RefsFilter::Refs(vec!["refs/heads/a".into(), "refs/heads/gone".into()]);
    let answer = vec![reference("refs/heads/a", None), reference("refs/heads/b", None)];
    let (filter, refs) = resolve_refs_filter(&filter, answer, &current);
    assert_eq!(filter, RefsFilter::Refs(vec!["refs/heads/a".into()]));
    assert_eq!(refs.len(), 1);
    let (filter, refs) = resolve_refs_filter(&RefsFilter::Refs(vec!["refs/heads/gone".into()]), vec![reference("refs/heads/a", None)], &current);
    assert_eq!((filter, refs[0].id.as_str()), (RefsFilter::Auto, "refs/heads/main"));
    let (filter, refs) = resolve_refs_filter(&RefsFilter::All, vec![reference("refs/heads/a", None), reference("refs/tags/v1", None)], &current);
    assert_eq!((filter, refs.len()), (RefsFilter::All, 2));
}

// `_getGraphColorMap`: the current refs keep their colors, the filter's other refs take their item's.
#[test]
fn graph_color_map_colors_only_the_current_refs() {
    let current = HistoryItemRef { color: Some(HISTORY_ITEM_REF_COLOR), ..reference("refs/heads/main", None) };
    let refs = [Some(current.clone()), None, None];
    let colors = graph_color_map(&refs, &[current, reference("refs/heads/a", None)]);
    assert_eq!(colors.get("refs/heads/main"), Some(&Some(HISTORY_ITEM_REF_COLOR)));
    assert_eq!(colors.get("refs/heads/a"), Some(&None));
    let detached = graph_color_map(&[None, None, None], &[reference("refs/heads/a", None)]);
    assert_eq!(detached.get("refs/heads/a"), Some(&None));
}

// `SCMHistoryItemRefsActionViewItem.updateLabel`.
#[test]
fn the_picker_label_names_the_filter() {
    let current = [Some(reference("refs/heads/main", None)), Some(reference("refs/remotes/origin/main", None)), None];
    assert_eq!(refs_filter_label(&RefsFilter::Auto, &[], &current), ("Auto".into(), "main, main".into()));
    assert_eq!(refs_filter_label(&RefsFilter::All, &[], &current).0, "All");
    let one = [reference("refs/heads/a", None)];
    assert_eq!(refs_filter_label(&RefsFilter::Refs(vec!["refs/heads/a".into()]), &one, &current), ("a".into(), "a".into()));
    let two = [reference("refs/heads/a", None), reference("refs/heads/b", None)];
    assert_eq!(refs_filter_label(&RefsFilter::Refs(vec!["refs/heads/a".into(), "refs/heads/b".into()]), &two, &current), ("2 Items".into(), "a, b".into()));
}

// `HistoryItemRefPicker`: All and Auto exclude each other and the refs.
#[test]
fn all_and_auto_are_exclusive_in_the_ref_picker() {
    use super::ref_picker::{accepted_filter, exclusive_selection};
    let id = |handle: i64| ["all", "auto", "refs/heads/a", "refs/heads/b"][handle as usize].to_string();
    assert_eq!(exclusive_selection(&[1], &[1, 2], id), vec![2]);
    assert_eq!(exclusive_selection(&[2], &[0, 2], id), vec![0]);
    assert_eq!(exclusive_selection(&[2, 3], &[1, 2, 3], id), vec![1]);
    assert_eq!(exclusive_selection(&[2, 3], &[2], id), vec![2]);
    let refs = [reference("refs/heads/a", None), reference("refs/heads/b", None)];
    assert_eq!(accepted_filter(&[2, 3], &refs), Some(RefsFilter::Refs(vec!["refs/heads/a".into(), "refs/heads/b".into()])));
    assert_eq!(accepted_filter(&[1], &refs), Some(RefsFilter::Auto));
    assert_eq!(accepted_filter(&[], &refs), None);
}

// `_createQuickPickItems`: All, Auto, then the refs by category; a list filter's refs move up and are selected.
#[test]
fn the_ref_picker_groups_refs_by_category() {
    use super::ref_picker::ref_picker_items;
    use crate::quick_input::Entry;
    let refs = || vec![reference("refs/tags/v1", Some("tags")), reference("refs/heads/a", Some("branches")), reference("refs/heads/b", Some("branches"))];
    let labels = |entries: &[Entry]| -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                Entry::Item(item) => item.label.clone(),
                Entry::Separator(label) => format!("--{}", label.clone().unwrap_or_default()),
                Entry::Header(header) => header.label.clone(),
            })
            .collect()
    };
    let (entries, _, selected) = ref_picker_items(refs(), &RefsFilter::Auto);
    assert_eq!(labels(&entries), ["All", "Auto", "--branches", "a", "b", "--tags", "v1"]);
    assert_eq!(selected, [1]);
    let (entries, ordered, selected) = ref_picker_items(refs(), &RefsFilter::Refs(vec!["refs/tags/v1".into()]));
    assert_eq!(labels(&entries), ["All", "Auto", "--", "v1", "--branches", "a", "b"]);
    assert_eq!(ordered[selected[0] as usize - 2].id, "refs/tags/v1");
}

struct HistoryRow(gpui::Entity<Workbench>, HistoryItemViewModel);

impl gpui::Render for HistoryRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |workbench, cx| workbench.scm_history_item_row(1, 0, &self.1, false, window.is_a11y_active(), cx))
    }
}

#[gpui::test]
fn a_subject_draws_its_icons(cx: &mut gpui::TestAppContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let view_model = merge_graph(&[HistoryItem { subject: "$(github) Merge pull request".into(), ..item("M", &[]) }]).remove(0);
    let (_, cx) = cx.add_window_view(|_, cx| {
        let workbench = cx.new(|cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        HistoryRow(workbench, view_model)
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("codicon-github").is_some());
}

/// scmHistoryViewPane.test.ts "sorts history item changes by path in list mode" (#349929).
#[test]
fn sorts_history_item_changes_by_path_in_list_mode() {
    let paths = ["Hausgeist.UnitTests/Tests.cs", "Hausgeist/Program.cs", "Zeta.md", "alpha.md", "docs/readme.md"];
    let mut changes: Vec<Value> = paths.iter().map(|path| json!({ "uri": { "path": format!("/repo/{path}") } })).collect();
    sort_history_item_changes(&mut changes);
    let sorted: Vec<&str> = changes.iter().map(|change| &change["uri"]["path"].as_str().unwrap()["/repo/".len()..]).collect();
    assert_eq!(sorted, ["alpha.md", "Zeta.md", "docs/readme.md", "Hausgeist/Program.cs", "Hausgeist.UnitTests/Tests.cs"]);
}

/// scmHistoryViewPane.test.ts "sorts folders first, then by name in tree mode".
#[test]
fn sorts_folders_first_then_by_name_in_tree_mode() {
    let root = Path::new("/repo");
    let paths = ["Hausgeist.UnitTests/Tests.cs", "Hausgeist/Program.cs", "Zeta.md", "alpha.md", "docs/readme.md"].map(|path| root.join(path));
    let (rows, _) = history_tree_rows(root, &paths);
    let names: Vec<_> = rows.iter().filter_map(|row| match row {
        TreeRow::Folder { label, depth: 0, .. } => Some(format!("{label}/")),
        TreeRow::Resource { index, depth: 0 } => Some(paths[*index].file_name().unwrap().to_string_lossy().into_owned()),
        _ => None,
    }).collect();
    assert_eq!(names, ["docs/", "Hausgeist/", "Hausgeist.UnitTests/", "alpha.md", "Zeta.md"]);
}

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
    cx.run_until_parked();
}

fn history_graph(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, PathBuf, &mut gpui::VisualTestContext) {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("rscode-{}-{}", crate::test_name(), std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let seti = exthost::scan::scan_extension(&app_root.join("extensions/theme-seti"), true).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let user = dir.join("User");
    std::fs::create_dir(&user).unwrap();
    std::fs::write(user.join("settings.json"), r#"{"scm.compactFolders":false}"#).unwrap();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user, None)));
    let (sender, receiver) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx));
    cx.simulate_resize(size(px(1024.), px(768.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.file_icons = Some(crate::file_icons::FileIconTheme::load(&[seti], "vs-seti").unwrap());
        let input = json!({ "scheme": "vscode-scm", "path": "git/scm0/input" });
        drop(workbench.handle_scm_request("$registerSourceControl", &[json!(0), Value::Null, json!("git"), json!("Git"), json!({ "scheme": "file", "path": "/repo" }), Value::Null, input], window, cx));
        drop(workbench.handle_scm_request("$updateSourceControl", &[json!(0), json!({ "hasHistoryProvider": true })], window, cx));
        drop(workbench.handle_scm_request("$onDidChangeHistoryProviderCurrentHistoryItemRefs", &[json!(0), json!({ "id": "refs/heads/main", "name": "main", "revision": "c0" }), Value::Null, Value::Null], window, cx));
        drop(workbench.execute_command("workbench.view.scm", Vec::new(), window, cx));
        drop(workbench.execute_command("workbench.scm.action.graph.setListViewMode", Vec::new(), window, cx));
    });
    draw(cx);
    // Leave enough rows after the current commit to distinguish centered reveal from bottom alignment.
    let mut page = vec![json!({ "id": "ahead", "parentIds": ["c0"], "subject": "Ahead" }), json!({ "id": "c0", "parentIds": ["c1"], "subject": "Commit", "message": "$(git-commit) Commit\nBody", "author": "Alice" })];
    page.extend((1..=24).map(|i| json!({ "id": format!("c{i}"), "parentIds": [], "subject": "Older" })));
    receiver.try_iter().find(|message| message.method == "$provideHistoryItems").unwrap().reply.unwrap().send(Ok(json!(page))).unwrap();
    draw(cx);
    (workbench, receiver, dir, cx)
}

/// scmHistoryViewPane.ts `SCMHistoryTreeDataSource.getChildren`: changing the mode of an expanded item does not reload it.
#[gpui::test]
fn expanded_history_changes_switch_between_list_and_tree(cx: &mut gpui::TestAppContext) {
    let (workbench, receiver, dir, cx) = history_graph(cx);
    workbench.update(cx, |workbench, cx| workbench.toggle_scm_history_item(0, 1, cx));
    let old = receiver.try_iter().find(|message| message.method == "$provideHistoryItemChanges").unwrap().reply.unwrap();
    workbench.update(cx, |workbench, cx| {
        workbench.toggle_scm_history_item(0, 1, cx);
        workbench.toggle_scm_history_item(0, 1, cx);
    });
    let current = receiver.try_iter().find(|message| message.method == "$provideHistoryItemChanges").unwrap().reply.unwrap();
    old.send(Ok(json!([]))).unwrap();
    draw(cx);
    assert!(workbench.read_with(cx, |workbench, _| workbench.scm_graph.changes.get("c0").is_some_and(|(_, changes)| changes.is_none())));
    // resourceTree.ts uses the URI path. A revision query must not add folders or alter the file label.
    let mut changes = ["docs/readme.md", "src/deep/a.rs", "src/deep/b.rs"].map(|path| json!({ "uri": { "scheme": "file", "path": format!("/repo/{path}") } }));
    changes[1]["uri"] = json!({ "scheme": "memfs", "path": "/repo/src/deep/a.rs", "query": "ref=refs/heads/main", "fragment": "selection" });
    current.send(Ok(json!(changes))).unwrap();
    draw(cx);
    let state = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| (workbench.scm_graph_view_mode(), workbench.scm_graph.changes.get("c0").and_then(|(_, changes)| changes.as_ref()).map(|changes| changes.len())));
    assert_eq!(state(cx), ("list", Some(3)));
    assert!(workbench.read_with(cx, |workbench, _| {
        let changes = workbench.scm_graph.changes["c0"].1.as_ref().unwrap();
        changes.tree.is_none() && !changes.preparing_tree
    }), "list mode does not build a tree");
    assert!(cx.debug_bounds("scm-graph-list").is_some());
    assert!(workbench.read_with(cx, |workbench, _| workbench.scm_graph.scroll.bounds_for_item(3).is_some()));
    assert!(cx.debug_bounds("scm-history-folder-c0-src").is_none());

    let mode = |command: &str, cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(command, Vec::new(), window, cx)));
        draw(cx);
    };
    mode("workbench.scm.action.graph.setTreeViewMode", cx);
    assert_eq!(state(cx), ("tree", Some(3)));
    let src = cx.debug_bounds("scm-history-folder-c0-src").expect("tree mode draws the src folder");
    assert!(cx.debug_bounds("scm-history-folder-c0-docs").is_some());
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_some());
    let click = |position, cx: &mut gpui::VisualTestContext| {
        cx.simulate_click(position, gpui::Modifiers::none());
        draw(cx);
    };
    click(src.center(), cx);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_none());
    assert!(cx.debug_bounds("scm-history-change-c0-0").is_some());
    workbench.update(cx, |workbench, cx| {
        let mut settings = workbench.settings.lock().unwrap();
        settings.update_value_derived("workbench.tree.expandMode", Some(&json!("doubleClick"))).unwrap();
        settings.update_value_derived("scm.compactFolders", Some(&json!(true))).unwrap();
        cx.notify();
    });
    cx.simulate_accessibility_activation();
    draw(cx);
    let (folder, twistie) = if cfg!(windows) {
        (r"scm-history-folder-c0-src\deep", r"scm-history-folder-twistie-c0-src\deep")
    } else {
        ("scm-history-folder-c0-src/deep", "scm-history-folder-twistie-c0-src/deep")
    };
    let src = cx.debug_bounds(folder).expect("compacted collapsed folder");
    let folder_is_expanded = |cx: &mut gpui::VisualTestContext, expanded: bool| {
        let tree: Value = serde_json::from_str(&cx.update(|window, _| window.debug_a11y_tree_json()).unwrap()).unwrap();
        let nodes = tree["nodes"].as_object().unwrap();
        assert!(nodes.values().any(|node| node["aria"]["role"] == "Tree" && node["aria"]["label"] == "Source Control History"));
        let item = |label: &str| nodes.values().map(|node| &node["aria"]).find(|aria| aria["role"] == "TreeItem" && aria["label"] == label).unwrap();
        assert_eq!(item("Commit\nBody, Alice")["level"], 1);
        assert_eq!(item("src/deep")["level"], 2);
        assert_eq!(item("src/deep")["expanded"], expanded);
        if expanded {
            assert_eq!(item("a.rs")["level"], 3);
        }
    };
    folder_is_expanded(cx, false);
    click(src.center(), cx);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_none());
    click(cx.debug_bounds(twistie).unwrap().center(), cx);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_some());
    folder_is_expanded(cx, true);
    cx.simulate_event(gpui::MouseDownEvent { position: src.center(), modifiers: gpui::Modifiers::none(), button: MouseButton::Left, click_count: 2, first_mouse: false });
    cx.simulate_event(gpui::MouseUpEvent { position: src.center(), modifiers: gpui::Modifiers::none(), button: MouseButton::Left, click_count: 2 });
    draw(cx);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_none());
    workbench.update(cx, |workbench, cx| workbench.toggle_scm_history_item(0, 1, cx));
    draw(cx);
    assert!(cx.debug_bounds(folder).is_none());
    workbench.update(cx, |workbench, cx| workbench.toggle_scm_history_item(0, 1, cx));
    receiver.try_iter().find(|message| message.method == "$provideHistoryItemChanges").unwrap().reply.unwrap().send(Ok(json!(changes))).unwrap();
    draw(cx);
    folder_is_expanded(cx, false);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_none());
    mode("workbench.scm.action.graph.setListViewMode", cx);
    assert!(cx.debug_bounds("scm-history-folder-c0-src").is_none());
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_some());
    mode("workbench.scm.action.graph.setTreeViewMode", cx);
    folder_is_expanded(cx, true);
    assert!(cx.debug_bounds("scm-history-change-c0-1").is_some());
    assert!(cx.debug_bounds("scm-folder-separator").is_some());
    let icon = cx.debug_bounds("scm-history-change-icon-c0-0").unwrap();
    assert_eq!(icon.origin.x, cx.debug_bounds(twistie).unwrap().origin.x + px(8.), "Seti file icon indents one level from the folder twistie");
    mode("workbench.scm.action.graph.setListViewMode", cx);
    assert!(!receiver.try_iter().any(|message| message.method == "$provideHistoryItemChanges"));

    // Every path adds one compact folder row in tree mode, but none in list mode.
    const N: usize = 60;
    workbench.update(cx, |workbench, cx| workbench.toggle_scm_history_item(0, 0, cx));
    let changes: Vec<_> = (0..N).map(|i| json!({ "uri": { "scheme": "file", "path": format!("/repo/branch{i}/sub/file.rs") } })).collect();
    receiver.try_iter().find(|message| message.method == "$provideHistoryItemChanges").unwrap().reply.unwrap().send(Ok(json!(changes))).unwrap();
    draw(cx);
    let scroll = workbench.read_with(cx, |workbench, _| workbench.scm_graph.scroll.clone());
    let viewport = f32::from(scroll.bounds().size.height);
    let old_max = f32::from(scroll.max_offset().y);
    let scroll_top = || -f32::from(scroll.offset().y);
    let reveal = |cx: &mut gpui::VisualTestContext, mode: &str| {
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.execute_command(mode, Vec::new(), window, cx));
            drop(workbench.execute_command("workbench.scm.action.graph.revealCurrentHistoryItem", Vec::new(), window, cx));
        });
        draw(cx);
        draw(cx);
    };
    reveal(cx, "workbench.scm.action.graph.setTreeViewMode");
    let expected = (2. * N as f32 + 1.5) * ROW_HEIGHT - viewport / 2.;
    assert!(expected > old_max && (scroll_top() - expected).abs() <= 2., "tree-mode logical reveal: {}", scroll_top());
    reveal(cx, "workbench.scm.action.graph.setListViewMode");
    let expected = (N as f32 + 1.5) * ROW_HEIGHT - viewport / 2.;
    assert!((scroll_top() - expected).abs() <= 2., "list-mode logical reveal: {}", scroll_top());
    assert!(workbench.read_with(cx, |workbench, _| workbench.scm_graph.selected.as_deref() == Some("c0")));

    // The current row fits at the old viewport's lower edge, but a hidden resize makes that offset insufficient.
    use crate::workbench::view_panes::PaneContainer;
    let row_bottom = (N + 2) as f32 * ROW_HEIGHT;
    scroll.set_offset(point(px(0.), px(-(row_bottom - viewport))));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.set_pane_expanded(PaneContainer::Scm, 1, false, cx);
        drop(workbench.execute_command("workbench.scm.action.graph.revealCurrentHistoryItem", Vec::new(), window, cx));
    });
    cx.simulate_resize(size(px(1024.), px(480.)));
    draw(cx);
    assert!(workbench.read_with(cx, |workbench, _| workbench.scm_graph.reveal_selected.get()));
    workbench.update(cx, |workbench, cx| workbench.expand_pane(PaneContainer::Scm, SCM_HISTORY_VIEW, cx));
    draw(cx);
    draw(cx);
    let smaller = f32::from(scroll.bounds().size.height);
    assert!(smaller > 0. && smaller < viewport && (scroll_top() - (row_bottom - (ROW_HEIGHT + smaller) / 2.)).abs() <= 2.);
    assert!(!workbench.read_with(cx, |workbench, _| workbench.scm_graph.reveal_selected.get()));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn scrolling_the_graph_supersedes_a_reveal_waiting_for_changes(cx: &mut gpui::TestAppContext) {
    let (workbench, receiver, dir, cx) = history_graph(cx);
    cx.simulate_resize(size(px(1024.), px(480.)));
    draw(cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.update_setting("workbench.list.smoothScrolling", json!(true));
        let wheel = gpui::ScrollEvent { delta: gpui::ScrollDelta::Lines(point(0., -3.)), ..Default::default() };
        workbench.list_wheel(crate::workbench::list_scroll::ListId::Scrollable("scm-graph-list"), &wheel, window, cx);
        workbench.toggle_scm_history_item(0, 0, cx);
        drop(workbench.execute_command("workbench.scm.action.graph.revealCurrentHistoryItem", Vec::new(), window, cx));
    });
    let changes = receiver.try_iter().find(|call| call.method == "$provideHistoryItemChanges").unwrap().reply.unwrap();
    draw(cx);
    cx.executor().advance_clock(std::time::Duration::from_millis(32));
    cx.run_until_parked();
    let scroll = workbench.update(cx, |workbench, cx| {
        assert!(workbench.scm_graph.reveal_selected.get());
        workbench.set_list_scroll(crate::workbench::list_scroll::ListId::Scrollable("scm-graph-list"), point(0., 80.), cx);
        assert!(!workbench.scm_graph.reveal_selected.get());
        workbench.scm_graph.scroll.clone()
    });
    assert_eq!(scroll.offset().y, px(-80.));
    changes.send(Ok(json!([]))).unwrap();
    draw(cx);
    draw(cx);
    assert_eq!(scroll.offset().y, px(-80.));
    std::fs::remove_dir_all(dir).unwrap();
}

/// `revealCurrentHistoryItem` must use the final row count above HEAD, even when the host replies after a draw.
#[gpui::test]
fn graph_reveal_waits_only_for_expanded_changes_above_head(cx: &mut gpui::TestAppContext) {
    let (workbench, receiver, dir, cx) = history_graph(cx);
    let scroll = workbench.read_with(cx, |workbench, _| workbench.scm_graph.scroll.clone());
    let pending = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.scm_graph.reveal_selected.get());
    let reply = |id: &str| {
        let call = receiver.try_iter().find(|message| message.method == "$provideHistoryItemChanges").unwrap();
        assert_eq!(call.args[1], id);
        call.reply.unwrap()
    };
    const COUNT: usize = 40;
    let files: Vec<_> = (0..COUNT).map(|i| json!({ "uri": { "scheme": "file", "path": format!("/repo/src/{i}.rs") } })).collect();
    for (mode, rows) in [("workbench.scm.action.graph.setListViewMode", COUNT), ("workbench.scm.action.graph.setTreeViewMode", COUNT + 1)] {
        workbench.update_in(cx, |workbench, window, cx| {
            drop(workbench.execute_command(mode, Vec::new(), window, cx));
            workbench.toggle_scm_history_item(0, 0, cx);
            workbench.toggle_scm_history_item(0, 2, cx);
            drop(workbench.execute_command("workbench.scm.action.graph.revealCurrentHistoryItem", Vec::new(), window, cx));
        });
        let above = reply("ahead");
        let below = reply("c1");
        draw(cx);
        assert!(pending(cx), "{mode} consumed the reveal before the changes arrived");

        above.send(Ok(json!(files))).unwrap();
        draw(cx);
        draw(cx);
        assert!(!pending(cx), "{mode} waited for changes below HEAD");
        let expected = (rows as f32 + 1.5) * ROW_HEIGHT - f32::from(scroll.bounds().size.height) / 2.;
        let actual = -f32::from(scroll.offset().y);
        assert!((actual - expected).abs() <= 2., "{mode} expected {expected}, got {actual}");

        below.send(Ok(json!([]))).unwrap();
        draw(cx);
        workbench.update(cx, |workbench, cx| {
            workbench.toggle_scm_history_item(0, 0, cx);
            workbench.toggle_scm_history_item(0, 2, cx);
        });
        draw(cx);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scm_graph_localizes_filter_hover_and_change_title_without_translating_refs_or_git_markdown() {
    let _pack = crate::nls::test_pack::set(json!({
        "vs/workbench/contrib/scm/browser/scmHistoryViewPane": {
            "all": "Wszystkie", "allHistoryItemRefs": "Wszystkie odwołania", "auto": "Automatycznie",
            "items": "Elementy: {0}", "incomingChanges": "Zmiany przychodzące",
            "scmGraphViewOutdated": "Kliknij {0}, aby odświeżyć wykres."
        }
    }));
    let refs = [reference("refs/heads/All", None), reference("refs/heads/Auto", None)];
    let current = CurrentRefs::default();
    assert_eq!(refs_filter_label(&RefsFilter::All, &[], &current), ("Wszystkie".into(), "Wszystkie odwołania".into()));
    assert_eq!(refs_filter_label(&RefsFilter::Auto, &[], &current).0, "Automatycznie");
    let filter = RefsFilter::Refs(refs.iter().map(|reference| reference.id.clone()).collect());
    assert_eq!(refs_filter_label(&filter, &refs, &current), ("Elementy: 2".into(), "All, Auto".into()));
    let (entries, _, _) = ref_picker::ref_picker_items(refs.to_vec(), &filter);
    let crate::quick_input::Entry::Item(all) = &entries[0] else { panic!() };
    assert_eq!((all.label.as_str(), all.description.as_deref()), ("Wszystkie", Some("Wszystkie odwołania")));
    assert_eq!(outdated_hover(), HoverContent::Markdown(json!({ "value": "Kliknij $(refresh), aby odświeżyć wykres.", "supportThemeIcons": true })));
    let tooltip = json!([{ "value": "$(account) **All**" }, { "value": "Zmieniono plik Auto" }]);
    let commit = HistoryItem { message: "All".into(), tooltip: Some(tooltip.clone()), ..item("a", &[]) };
    assert_eq!(history_item_hover(&commit), HoverContent::Markdown(tooltip));
    let path = json!({ "path": "/repo/All" });
    assert_eq!(change_title(&item(SCM_INCOMING_HISTORY_ITEM_ID, &["abc"]), &path, &path), "All (abc) ↔ All (Zmiany przychodzące)");
}

/// scmHistory.ts `toHistoryItemHoverContent` with `includeReferences` (scmHistoryViewPane.ts): before the last section,
/// the commands, a label per reference, in the reference's color on `historyItemHoverLabelForeground`, else on the
/// default label colors, with its icon and name; a lone tooltip or a commit without references stays as it comes.
#[test]
fn a_history_item_hover_shows_the_references_before_the_commands() {
    let reference = |name: &str, icon: &str, color: Option<ColorId>| HistoryItemRef { id: format!("refs/{name}"), name: name.into(), color, icon: Some(json!({ "id": icon })), ..HistoryItemRef::default() };
    let tooltip = json!([{ "value": "$(account) **Ana**" }, { "value": "[abc1234](command:git.viewCommit)", "isTrusted": { "enabledCommands": ["git.viewCommit"] } }]);
    let references = vec![reference("main", "target", Some(HISTORY_ITEM_REF_COLOR)), reference("origin/main", "cloud", Some(HISTORY_ITEM_REMOTE_REF_COLOR)), reference("v0.21.0", "tag", None)];
    let commit = HistoryItem { tooltip: Some(tooltip.clone()), references, ..item("a", &[]) };
    let HoverContent::Markdown(Value::Array(sections)) = history_item_hover(&commit) else { panic!("not markdown sections") };
    let label = |name: &str, icon: &str, foreground: &str, background: &str| {
        format!("<span title=\"{name}\" style=\"color:var(--vscode-scmGraph-{foreground});background-color:var(--vscode-scmGraph-{background});border-radius:10px;\">&nbsp;$({icon})&nbsp;{name}&nbsp;&nbsp;</span>")
    };
    let value = [
        label("main", "target", "historyItemHoverLabelForeground", "historyItemRefColor"),
        label("origin/main", "cloud", "historyItemHoverLabelForeground", "historyItemRemoteRefColor"),
        label("v0.21.0", "tag", "historyItemHoverDefaultLabelForeground", "historyItemHoverDefaultLabelBackground"),
    ]
    .concat()
        + "\n\n---\n\n";
    assert_eq!(sections, [tooltip[0].clone(), json!({ "value": value, "supportHtml": true, "supportThemeIcons": true, "class": "history-item-hover-references" }), tooltip[1].clone()]);

    // The name is encoded in the title (`$` too) and escaped as text (`MarkdownString.appendText`).
    let odd = HistoryItem { references: vec![reference("a\"<b>_$(x)", "git-branch", None)], ..commit.clone() };
    let HoverContent::Markdown(sections) = history_item_hover(&odd) else { panic!("not markdown") };
    let value = sections[1]["value"].as_str().unwrap();
    assert!(value.starts_with("<span title=\"a&quot;&lt;b&gt;_&#36;(x)\" "), "{value}");
    assert!(value.contains("&nbsp;$(git-branch)&nbsp;a\"<b\\>\\_$\\(x\\)&nbsp;&nbsp;</span>"), "{value}");

    assert_eq!(history_item_hover(&HistoryItem { references: Vec::new(), ..commit.clone() }), HoverContent::Markdown(tooltip));
    let single = json!({ "value": "Fix the cursor" });
    assert_eq!(history_item_hover(&HistoryItem { tooltip: Some(single.clone()), ..commit }), HoverContent::Markdown(single));
}

/// scmHistoryViewPane.ts `HistoryItemLoadMoreRenderer` with `scm.graph.pageOnScroll` on (default) vs off:
/// scrolling the load-more row into view automatically requests the next page without clicking, stops once an empty
/// page arrives, and stays manual when `scm.graph.pageOnScroll` is false.
#[gpui::test]
fn scm_graph_auto_loads_more_commits_on_scroll_and_respects_page_on_scroll_setting(cx: &mut gpui::TestAppContext) {
    use std::path::Path;

    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-scm-graph-scroll-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), settings, crate::host_sync::HostSync::new(sender), cx));

    let page_commits = |start: usize, count: usize| -> Value {
        Value::Array(
            (start..start + count)
                .map(|i| json!({ "id": format!("c{i}"), "parentIds": [format!("c{}", i + 1)], "subject": format!("Commit {i}"), "message": format!("Commit {i}") }))
                .collect(),
        )
    };
    let take_history_calls = || -> Vec<crate::host_sync::HostMessage> {
        receiver.try_iter().filter(|message| message.method == "$provideHistoryItems").collect()
    };

    workbench.update_in(cx, |workbench, window, cx| {
        let input = json!({ "scheme": "vscode-scm", "path": "git/scm0/input" });
        drop(workbench.handle_scm_request("$registerSourceControl", &[json!(0), Value::Null, json!("git"), json!("Git"), json!({ "scheme": "file", "path": "/w/repo" }), Value::Null, input], window, cx));
        drop(workbench.handle_scm_request("$updateSourceControl", &[json!(0), json!({ "hasHistoryProvider": true })], window, cx));
        drop(workbench.handle_scm_request("$onDidChangeHistoryProviderCurrentHistoryItemRefs", &[json!(0), json!({ "id": "refs/heads/main", "name": "main", "revision": "c0" }), Value::Null, Value::Null], window, cx));
        drop(workbench.execute_command("workbench.view.scm", Vec::new(), window, cx));
    });
    draw(cx);

    // Answer the initial page with 60 commits so the load-more row sits below the viewport.
    let mut initial = take_history_calls();
    assert_eq!(initial.len(), 1, "initial graph load requests page 1");
    assert_eq!(initial[0].args[1]["skip"], json!(0));
    initial.remove(0).reply.unwrap().send(Ok(page_commits(0, 60))).unwrap();
    draw(cx);
    assert!(take_history_calls().is_empty(), "offscreen load-more row does not auto-load before scrolling");

    // Scroll to the bottom of the graph list: the load-more row enters view and automatically requests page 2.
    workbench.update(cx, |workbench, cx| {
        workbench.set_list_scroll(crate::workbench::list_scroll::ListId::Scrollable("scm-graph-list"), gpui::point(0., 1e6), cx);
    });
    draw(cx);
    let mut second = take_history_calls();
    assert_eq!(second.len(), 1, "scrolling to the bottom automatically loads the next page");
    assert_eq!(second[0].args[1]["skip"], json!(60));

    // Answer with an empty page: graph marks itself exhausted and stops requesting.
    second.remove(0).reply.unwrap().send(Ok(json!([]))).unwrap();
    draw(cx);
    assert!(take_history_calls().is_empty(), "an empty page stops auto-loading");
    assert!(cx.debug_bounds("scm-graph-load-more").is_none(), "exhausted graph hides load-more row");

    // With `scm.graph.pageOnScroll: false`, scrolling to the bottom does not auto-load; clicking does.
    workbench.update_in(cx, |workbench, _window, cx| {
        workbench.settings.lock().unwrap().update_value_derived("scm.graph.pageOnScroll", Some(&json!(false))).unwrap();
        workbench.refresh_scm_graph(cx);
    });
    draw(cx);
    let mut manual_first = take_history_calls();
    assert_eq!(manual_first.len(), 1);
    manual_first.remove(0).reply.unwrap().send(Ok(page_commits(0, 60))).unwrap();
    draw(cx);
    workbench.update(cx, |workbench, cx| {
        workbench.set_list_scroll(crate::workbench::list_scroll::ListId::Scrollable("scm-graph-list"), gpui::point(0., 1e6), cx);
    });
    draw(cx);
    assert!(take_history_calls().is_empty(), "pageOnScroll=false does not auto-load on scroll");
    let button = cx.debug_bounds("scm-graph-load-more").expect("manual Load More... row is visible");
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    draw(cx);
    let manual_second = take_history_calls();
    assert_eq!(manual_second.len(), 1, "clicking Load More... loads the next page when pageOnScroll is false");
    let _ = std::fs::remove_dir_all(dir);
}
