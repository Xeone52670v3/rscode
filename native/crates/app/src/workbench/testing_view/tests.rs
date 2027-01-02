use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

use gpui::{TestAppContext, VisualTestContext, point};
use serde_json::{Value, json};

use super::{ROW_HEIGHT, VIEW_MODE_KEY, rows_in_view};
use crate::menus::MenuAction;
use crate::testing::{ExpandState, TestCollection, TestResult, parent_id};
use crate::workbench::Workbench;
use crate::workbench::keyboard::KEY_CONTEXT_BUILDS;
use crate::workbench::list_scroll::ListId;
use crate::workbench::testing_service::Controller;
use crate::workbench::tree_view::static_id;

fn add(id: &str, label: &str) -> Value {
    json!({ "op": 0, "item": { "expand": 0, "item": { "extId": id, "label": label, "tags": [], "uri": { "scheme": "file", "path": "/math.test.js" } } } })
}

fn workbench(cx: &mut TestAppContext) -> (gpui::Entity<Workbench>, &mut VisualTestContext, std::sync::mpsc::Receiver<crate::host_sync::HostMessage>) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let (sender, host) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx);
        workbench.testing.collection.apply(&[add("c", "c"), add("c\0math", "Math"), add("c\0math\0basic", "Basic"), add("c\0math\0basic\0add", "adds numbers"), add("c\0math\0basic\0sub", "subtracts"), add("c\0other", "Other")]);
        workbench
    });
    (workbench, cx, host)
}

fn checked(workbench: &Workbench) -> Vec<String> {
    let mut titles = Vec::new();
    for action in workbench.testing_more_menu_actions() {
        if let MenuAction::Command { title, checked: true, .. } = action {
            titles.push(title);
        }
    }
    titles
}

/// testExplorerActions.ts: View as List lists the root's leaves with their parents' labels (listProjection.ts), the
/// "..." checks the stored mode and sorting, and a file root below a single controller starts collapsed.
#[gpui::test]
fn view_as_list_shows_the_leaves_and_the_more_menu_checks_the_mode(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = workbench(cx);
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.explorer_children(None), ["c\0math", "c\0other"]);
        assert!(!workbench.test_row_expanded("c\0math"), "a file root starts collapsed");
        assert!(workbench.test_row_expanded("c"));
        assert_eq!(checked(workbench), ["View as Tree", "Sort by Location"]);
    });
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.execute_command("testing.viewAsList", Vec::new(), window, cx));
        drop(workbench.execute_command("testing.sortByDuration", Vec::new(), window, cx));
    });
    workbench.read_with(cx, |workbench, _| {
        assert_eq!(workbench.explorer_children(None), ["c\0math\0basic\0add", "c\0other", "c\0math\0basic\0sub"]);
        assert_eq!(workbench.test_ancestor_labels("c\0math\0basic\0add"), "Math \u{203a} Basic");
        assert_eq!(checked(workbench), ["View as List", "Sort by Duration"]);
    });
}

/// mainThreadTesting.ts `onResultsChanged`: Clear All Results keeps the running result, and the host disposes each
/// finished run with its coverage.
#[gpui::test]
fn clear_all_results_disposes_the_finished_runs_in_the_host(cx: &mut TestAppContext) {
    let (workbench, cx, host) = workbench(cx);
    workbench.update_in(cx, |workbench, window, cx| {
        let finished = |id: &str| {
            let mut result = TestResult::new(id.into(), json!({}));
            result.mark_complete(1);
            result
        };
        workbench.testing.results = vec![TestResult::new("running".into(), json!({})), finished("r1"), finished("r0")];
        drop(workbench.execute_command("testing.clearTestResults", Vec::new(), window, cx));
        assert_eq!(workbench.testing.results.iter().map(|result| result.id.as_str()).collect::<Vec<_>>(), ["running"]);
    });
    let disposed: Vec<_> = host.try_iter().filter(|message| message.method == "$disposeRun").map(|message| message.args).collect();
    assert_eq!(disposed, [vec![json!("r1")], vec![json!("r0")]]);
}

/// `test_rows` against the walk it replaced, which asked every test for its children, over random trees with random
/// rows expanded, collapsed and filtered out, in each view mode.
#[gpui::test]
fn the_rows_are_the_expanded_tests_the_filter_leaves(cx: &mut TestAppContext) {
    fn walk(workbench: &Workbench, id: &str, depth: usize, visible: Option<&HashSet<String>>, rows: &mut Vec<(String, usize)>) {
        if visible.is_some_and(|visible| !visible.contains(id)) {
            return;
        }
        let item = &workbench.testing.collection.items[id];
        let children = workbench.explorer_children(Some(id));
        let expandable = match workbench.testing_list_mode() {
            true => parent_id(id).is_none(),
            false => item.expand != ExpandState::NotExpandable || !children.is_empty(),
        };
        rows.push((id.to_owned(), depth));
        if expandable && workbench.test_row_expanded(id) {
            for child in &children {
                walk(workbench, child, depth + 1, visible, rows);
            }
        }
    }

    let (workbench, cx, _host) = workbench(cx);
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |end: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % end
    };
    let mut deepest = 0;
    for round in 0..200 {
        let mut ids: Vec<String> = (0..1 + random(2)).map(|root| format!("c{root}")).collect();
        for index in 0..40 {
            let parent = ids[random(ids.len() as u64) as usize].clone();
            ids.push(format!("{parent}\0{index}"));
        }
        let mut diff: Vec<Value> = ids.iter().map(|id| add(id, id)).collect();
        for op in &mut diff {
            op["item"]["expand"] = json!(random(4));
        }
        let expanded: HashSet<String> = ids.iter().filter(|_| random(4) > 0).cloned().collect();
        let collapsed: HashSet<String> = ids.iter().filter(|_| random(8) == 0).cloned().collect();
        let excluded: Vec<String> = ids.iter().filter(|_| random(10) == 0).cloned().collect();
        let list_mode = random(3) == 0;
        workbench.update(cx, |workbench, _| {
            workbench.testing.collection = TestCollection::default();
            workbench.testing.collection.apply(&diff);
            workbench.testing.excluded = excluded;
            workbench.testing_view.expanded = expanded;
            workbench.testing_view.collapsed = collapsed;
            workbench.workspace_storage.lock().unwrap().set(VIEW_MODE_KEY, if list_mode { "list" } else { "true" }.to_owned());
        });
        workbench.read_with(cx, |workbench, _| {
            let visible = workbench.testing_filtered_tests().map(|(visible, _)| visible);
            let (mut rows, mut walked) = (Vec::new(), Vec::new());
            workbench.test_rows(None, 0, visible.as_ref(), &mut rows);
            for id in workbench.explorer_children(None) {
                walk(workbench, &id, 0, visible.as_ref(), &mut walked);
            }
            deepest = rows.iter().map(|(_, depth)| *depth).fold(deepest, usize::max);
            assert_eq!(rows, walked, "round {round}");
        });
    }
    assert!(deepest > 2, "the deepest row had depth {deepest}");
}

/// listView.ts renders only the rows in view: each one that shows is in its place at the top, in the middle and at the
/// end, the rest are not built, and all of them share one context.
#[gpui::test]
fn the_explorer_draws_only_the_rows_in_view(cx: &mut TestAppContext) {
    const TREE: ListId = ListId::Scrollable("testing-tree");
    let (workbench, cx, _host) = workbench(cx);
    let ids: Vec<String> = (0..600).map(|index| format!("c\0file\0{index:03}")).collect();
    workbench.update_in(cx, |workbench, window, cx| {
        let mut diff = vec![add("c", "c"), add("c\0file", "file")];
        diff.extend(ids.iter().map(|id| add(id, id)));
        workbench.testing.collection = TestCollection::default();
        workbench.testing.collection.apply(&diff);
        workbench.testing.controllers.insert("c".into(), Controller { label: "c".into(), capabilities: 0 });
        workbench.testing_view.expanded.insert("c\0file".into());
        drop(workbench.execute_command("workbench.view.testing", Vec::new(), window, cx));
    });
    let draw = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| drop(window.draw(cx)));
    };
    let mut selectors = vec!["test:c\0file"];
    selectors.extend(ids.iter().map(|id| static_id(&format!("test:{id}"))));
    draw(cx);
    for scroll_top in [0., 5005., 1e6] {
        workbench.update(cx, |workbench, cx| workbench.set_list_scroll(TREE, point(0., scroll_top), cx));
        draw(cx);
        let (list, scrolled) = workbench.read_with(cx, |workbench, _| (workbench.list_scroller(TREE).bounds(), workbench.list_scroller(TREE).position().y));
        let height = f32::from(list.size.height);
        assert!(height > 3. * ROW_HEIGHT);
        let mut drawn = 0;
        for (index, &selector) in selectors.iter().enumerate() {
            let top = ROW_HEIGHT * index as f32 - scrolled;
            let row = cx.debug_bounds(selector);
            drawn += usize::from(row.is_some());
            if top + ROW_HEIGHT > 0. && top < height {
                let row = row.unwrap_or_else(|| panic!("row {index} shows at scroll top {scrolled}"));
                assert_eq!((f32::from(row.top() - list.top()), f32::from(row.size.height)), (top, ROW_HEIGHT), "row {index} at scroll top {scrolled}");
            }
        }
        assert!(drawn < 100, "{drawn} rows built at scroll top {scrolled}");
    }

    let builds = |cx: &mut VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| {
            KEY_CONTEXT_BUILDS.with(|builds| builds.set(0));
            drop(workbench.testing_view_pane(window, cx));
            KEY_CONTEXT_BUILDS.with(Cell::get)
        })
    };
    let with_many_rows = builds(cx);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("testing.collapseAll", Vec::new(), window, cx)));
    assert!(cx.debug_bounds("test:c\0file").is_some(), "the row left after a collapse is drawn");
    assert_eq!(builds(cx), with_many_rows, "one row takes as many contexts as a full view");
}

/// The first frame after a collapse far down the tree still has the old scroll offset: the rows left are built in it,
/// not an empty view.
#[test]
fn a_view_past_the_last_row_builds_the_last_rows() {
    assert_eq!(rows_in_view(-110.0..440.0, 600), 0..20);
    assert_eq!(rows_in_view(4895.0..5445.0, 600), 223..248);
    assert_eq!(rows_in_view(12650.0..13200.0, 600), 575..600);
    assert_eq!(rows_in_view(12650.0..13200.0, 40), 15..40);
    assert_eq!(rows_in_view(12650.0..13200.0, 1), 0..1);
}
