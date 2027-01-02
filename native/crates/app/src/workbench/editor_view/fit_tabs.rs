//! Fit sizing cases from workbench/test/browser/parts/editor/multiEditorTabsControl.test.ts (#350299).
//! Render the real group title at the test's width, independent of the window's side bars and minimum group size.

use std::path::PathBuf;

use exthost::scan::scan_extension;
use gpui::{Entity, Modifiers, Render, TestAppContext, VisualTestContext};

use super::*;
use crate::{host_sync::HostSync, languages::Languages, theme::load_theme};

const SHORT: &str = "short.ts";
const NORMAL: &str = "a-normal-filename-with-details.ts";
const MEDIUM: &str = "a-somewhat-longer-medium-length-filename.ts";
const LONG: &str = "an-exceptionally-long-filename-with-more-details-with-more-details-with-more-details-with-more-details.ts";
const STYLES: [&str; 3] = ["legacy", "pill", "connected"];

struct Title(Entity<Workbench>);

impl Render for Title {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |wb, cx| {
            let group = div().relative().size_full().flex().flex_col().text_size(px(13.));
            let settings = wb.settings.lock().unwrap().configuration.context_keys();
            let tabs = wb.editor_tabs(&settings, false);
            wb.measure_group_height(group, &tabs).child(wb.tab_strip(&tabs, &OnceCell::new(), window, cx))
        })
    }
}

struct Tabs<'a> {
    dir: PathBuf,
    wb: Entity<Workbench>,
    cx: &'a mut VisualTestContext,
}

impl Drop for Tabs<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl<'a> Tabs<'a> {
    fn new(name: &str, names: &[&str], cx: &'a mut TestAppContext) -> Self {
        let dir = std::env::temp_dir().join(format!("code-gpui-fit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("User")).unwrap();
        let root = PathBuf::from(env!("VSCODE_SRC"));
        let theme = load_theme(&[scan_extension(&root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
        let (title, cx) = cx.add_window_view(|window, cx| {
            let wb = cx.new(|cx| {
                let mut wb = Workbench::new(theme, root, None, Languages::new(&[]), std::sync::Arc::new(std::sync::Mutex::new(settings)), HostSync::new(std::sync::mpsc::channel().0), cx);
                wb.update_setting("workbench.editor.editorActionsLocation", json!("hidden"));
                for name in names {
                    let path = dir.join(name);
                    std::fs::write(&path, "text").unwrap();
                    wb.open_file(path, true, window, cx);
                }
                wb
            });
            cx.observe(&wb, |_, _, cx| cx.notify()).detach();
            Title(wb)
        });
        let wb = title.read_with(cx, |title, _| title.0.clone());
        Self { dir, wb, cx }
    }

    fn set(&mut self, settings: Value) {
        self.wb.update(self.cx, |wb, cx| {
            for (key, value) in settings.as_object().unwrap() {
                wb.update_setting(key, value.clone());
            }
            cx.notify();
        });
    }

    fn style(&mut self, style: &str) {
        self.set(json!({"workbench.experimental.modernUI": style != "legacy", "workbench.experimental.modernUIEditorTabStyle": if style == "connected" { "connected" } else { "pill" }}));
    }

    fn layout(&mut self, width: f32) {
        self.cx.simulate_resize(size(px(width), px(900.)));
        self.cx.run_until_parked();
    }

    fn tab(&mut self, index: usize) -> Bounds<Pixels> {
        self.cx.debug_bounds(["editor-tab-0", "editor-tab-1", "editor-tab-2", "editor-tab-3"][index]).unwrap()
    }

    fn close(&mut self, index: usize) -> Bounds<Pixels> {
        self.cx.debug_bounds(["tab-action-0", "tab-action-1", "tab-action-2", "tab-action-3"][index]).unwrap()
    }

    fn activate(&mut self, index: usize) {
        self.wb.update(self.cx, |wb, cx| {
            wb.editors.activate(index);
            wb.editors_changed(cx);
        });
        self.cx.run_until_parked();
    }
}

#[gpui::test]
fn modern_ui_switches_the_tab_style_and_keeps_the_chosen_height(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("tab-style", &["a", "b"], cx);
    for style in ["connected", "pill"] {
        tabs.style(style);
        for density in ["default", "compact"] {
            tabs.set(json!({"window.density.editorTabHeight": density}));
            for modern in [true, false, true] {
                tabs.set(json!({"workbench.experimental.modernUI": modern}));
                tabs.layout(600.);
                let strip = tabs.cx.debug_bounds("editor-tab-strip").unwrap();
                let [first, second] = [tabs.tab(0), tabs.tab(1)];
                let height = match (modern, density) {
                    (false, "compact") => 22.,
                    (false, _) => 35.,
                    (true, "compact") => 28.,
                    (true, _) => 32.,
                };
                assert_eq!((strip.size.height, first.size.height, second.size.height), (px(height), px(height), px(height)));
                assert_eq!(first.right(), second.left());
                assert_eq!(first.left() - strip.left(), px(if modern && style == "pill" { 2. } else { 0. }));
                assert_eq!(tabs.cx.debug_bounds("tab-pill-1").is_some(), modern && style == "pill");
                assert_eq!(tabs.cx.debug_bounds("tab-divider-1").is_some(), modern && style == "pill");
                if !modern {
                    assert_eq!(first.size.width, px(120.));
                    assert_eq!(tabs.close(1).center().y, second.center().y);
                }
            }
        }
    }
}

#[gpui::test]
fn modern_ui_remeasures_wrapped_fit_tabs_and_both_pinned_rows(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("wrapped-style", &["a", "b"], cx);
    tabs.set(json!({"workbench.editor.wrapTabs": true, "workbench.experimental.modernUIEditorTabStyle": "pill"}));
    for modern in [true, false, true] {
        tabs.set(json!({"workbench.experimental.modernUI": modern}));
        tabs.layout(205.);
        let [first, second] = [tabs.tab(0), tabs.tab(1)];
        assert_eq!(second.top() - first.top(), px(if modern { 0. } else { 35. }));
        if !modern {
            assert_eq!(first.right(), px(205.));
        }
    }
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.stick(0));
    tabs.set(json!({
        "workbench.editor.pinnedTabsOnSeparateRow": true, "workbench.editor.pinnedTabSizing": "compact",
        "window.density.editorTabHeight": "compact", "workbench.experimental.modernUI": false,
    }));
    tabs.layout(500.);
    let [first, second] = [tabs.tab(0), tabs.tab(1)];
    assert_eq!((first.left(), first.size.width, first.size.height), (px(0.), px(38.), px(22.)));
    assert_eq!((second.left(), second.top(), second.size.height), (px(0.), first.bottom(), px(22.)));
    assert_eq!(tabs.wb.read_with(tabs.cx, |wb, _| wb.tab_strip_height(wb.editors.id)), 44.);
    assert!(tabs.cx.debug_bounds("tab-action-0").is_none());
}

#[gpui::test]
fn modern_ui_off_paints_classic_tabs_through_their_edges(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("classic-edges", &["a", "b", "c"], cx);
    tabs.set(json!({
        "workbench.experimental.modernUI": false,
        "workbench.experimental.modernUIEditorTabStyle": "connected",
        "workbench.editor.tabSizing": "fixed", "workbench.editor.tabSizingFixedMinWidth": 120,
        "workbench.editor.tabSizingFixedMaxWidth": 120, "workbench.editor.pinnedTabSizing": "normal",
        "workbench.editor.highlightModifiedTabs": true,
    }));
    tabs.wb.update(tabs.cx, |wb, cx| {
        wb.theme.set_customizations(&json!({
            "editorGroupHeader.tabsBackground": "#202020", "editorGroupHeader.tabsBorder": "#303030",
            "tab.inactiveBackground": "#404040", "tab.activeBackground": "#505050", "tab.hoverBackground": "#606060",
            "tab.border": "#707070", "tab.lastPinnedBorder": "#808080", "tab.activeBorderTop": "#909090",
            "tab.activeBorder": "#a0a0a0", "tab.hoverBorder": "#b0b0b0", "tab.activeModifiedBorder": "#c0c0c0",
            "tab.inactiveModifiedBorder": "#d0d0d0", "modernEditorTab.activeBackground": "#ee0011",
        }), &Value::Null);
        wb.editors.stick(0);
        wb.editors.activate(1);
        wb.editors_changed(cx);
    });
    tabs.cx.simulate_scale_factor_change(1.);
    tabs.layout(600.);
    // Window::bounds_changed resets the pointer to TestWindow's (0, 0), inside the first tab.
    // Move it off the strip after resizing so the first frame sampled is the inactive fill.
    tabs.cx.simulate_mouse_move(point(px(10.), px(60.)), None, Modifiers::none());
    tabs.cx.run_until_parked();
    let pixel = |cx: &mut VisualTestContext, x: f32, y: f32, color| {
        let sample = point(px(x + 0.5), px(y + 0.5)).scale(1.);
        let paint = cx.read_rendered_frame(|scene, _| scene.quads.iter()
            .filter(|quad| quad.background.as_solid().is_some_and(|color| color.a > 0.) && quad.bounds.contains(&sample) && quad.content_mask.bounds.contains(&sample))
            .max_by_key(|quad| quad.order).and_then(|quad| quad.background.as_solid()));
        assert_eq!(paint, Some(rgb(color).into()), "at ({x}, {y})");
    };
    pixel(tabs.cx, 0., 0., 0x404040);
    pixel(tabs.cx, 119., 8., 0x808080);
    pixel(tabs.cx, 120., 0., 0x909090);
    pixel(tabs.cx, 120., 1., 0x505050);
    pixel(tabs.cx, 120., 34., 0xa0a0a0);
    pixel(tabs.cx, 239., 8., 0x707070);
    pixel(tabs.cx, 240., 34., 0x303030);
    pixel(tabs.cx, 360., 8., 0x202020);
    tabs.cx.read_rendered_frame(|scene, _| {
        let mut insets = scene.shadows.iter().filter(|shadow| shadow.inset.as_bool());
        let active = insets.next().expect("the active tab's shadow");
        assert_eq!(active.shape_corner_radii.bottom_left.0, 0.);
        assert!(insets.next().is_none(), "no connected shoulders");
    });
    tabs.set(json!({"workbench.shadows": false}));
    tabs.cx.run_until_parked();
    tabs.cx.read_rendered_frame(|scene, _| assert!(!scene.shadows.iter().any(|shadow| shadow.inset.as_bool())));
    for (x, y, expected) in [(0., 0., 0x606060), (240., 1., 0x606060), (120., 1., 0x505050)] {
        tabs.cx.simulate_mouse_move(point(px(x + 20.), px(12.)), None, Modifiers::none());
        tabs.cx.run_until_parked();
        pixel(tabs.cx, x, y, expected);
        pixel(tabs.cx, x, 34., 0xb0b0b0);
    }
    tabs.wb.update(tabs.cx, |wb, cx| {
        let change = wb.editors.active_mut().unwrap().type_text("x");
        wb.model_content_changed(change, Cursor { moved: true, source: "keyboard", reveal: Reveal::All }, cx);
    });
    tabs.cx.run_until_parked();
    pixel(tabs.cx, 120., 0., 0xc0c0c0);
    pixel(tabs.cx, 120., 1., 0xc0c0c0);
    pixel(tabs.cx, 120., 2., 0x505050);
    tabs.activate(2);
    pixel(tabs.cx, 120., 1., 0xd0d0d0);
}

#[gpui::test]
fn modern_ui_off_scrolls_add_tab_and_wraps_it_without_shortening_the_last_fit_tab(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("classic-add", &[SHORT, LONG], cx);
    tabs.set(json!({"workbench.experimental.modernUI": false, "workbench.editor.newTabButton": true}));
    tabs.layout(240.);
    assert_eq!(tabs.tab(1).size.width, px(240.), "a scrolling Add Tab reserves no part of the viewport");
    let end = tabs.tab(1).right();
    assert_eq!(tabs.cx.debug_bounds("add-tab").unwrap().left() - end, px(4.));
    tabs.set(json!({"workbench.editor.wrapTabs": true}));
    tabs.layout(240.);
    let last = tabs.tab(1);
    assert_eq!((last.size.width, last.top()), (px(240.), px(35.)));
    let button = tabs.cx.debug_bounds("add-tab").unwrap();
    assert_eq!(button.left(), px(4.));
    assert!(button.top() >= last.bottom());
    assert_eq!(tabs.cx.debug_bounds("editor-tab-strip").unwrap().size.height, px(105.));
    tabs.layout(430.);
    let last = tabs.tab(1);
    let button = tabs.cx.debug_bounds("add-tab").unwrap();
    assert_eq!(last.size.width, px(400.));
    assert_eq!(button.left() - last.right(), px(4.));
    assert!(button.bottom() <= last.bottom());
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.stick(0));
    tabs.set(json!({"workbench.editor.pinnedTabsOnSeparateRow": true, "workbench.editor.pinnedTabSizing": "compact"}));
    tabs.layout(240.);
    let pinned = tabs.cx.debug_bounds("pinned-add-tab").unwrap();
    assert_eq!(pinned.left() - tabs.tab(0).right(), px(4.));
    assert!(pinned.bottom() <= tabs.tab(0).bottom());
    assert!(tabs.cx.debug_bounds("add-tab").unwrap().top() >= tabs.tab(1).bottom());
}

#[gpui::test]
fn legacy_fit_tabs_use_the_smaller_of_120_and_available_width(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("minimum", &[SHORT, LONG], cx);
    tabs.style("legacy");
    for width in [300., 95., 300.] {
        tabs.layout(width);
        assert_eq!(tabs.tab(0).size.width, px(width.min(120.)));
        assert_eq!(tabs.tab(1).size.width, px(width));
    }
}

#[gpui::test]
fn wrapped_legacy_fit_tabs_grow_to_fill_their_row_beyond_the_unwrapped_cap(cx: &mut TestAppContext) {
    for names in [[SHORT, MEDIUM, LONG], [SHORT, LONG, MEDIUM]] {
        let mut tabs = Tabs::new("growth", &names, cx);
        tabs.style("legacy");
        tabs.set(json!({"workbench.editor.wrapTabs": true}));
        for _ in 0..2 {
            tabs.layout(700.);
            let [first, end, last] = [0, 1, 2].map(|i| tabs.tab(i));
            assert_eq!(end.top(), first.top());
            assert_eq!(end.left(), first.right());
            assert!(end.size.width > px(400.), "{end:?}");
            assert_eq!(end.right(), px(700.));
            assert!(last.top() >= end.bottom() && last.right() <= px(700.));
        }
    }
}

#[gpui::test]
fn fit_tabs_preserve_ordinary_and_preview_widths(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("ordinary", &[SHORT, NORMAL], cx);
    for preview in [false, true] {
        tabs.wb.update(tabs.cx, |wb, _| wb.editors.editors[1].preview = preview);
        for style in STYLES {
            tabs.style(style);
            for reserve in [false, true] {
                tabs.set(json!({"workbench.editor.tabActionReserveSpace": reserve}));
                tabs.layout(1200.);
                let widths = [tabs.tab(0).size.width, tabs.tab(1).size.width];
                assert!(widths[0] < widths[1] && widths[1] < px(400.));
                let label = tabs.cx.debug_bounds("tab-name-1").unwrap();
                assert!(label.size.width > px(150.) && label.right() <= tabs.close(1).left());
                tabs.layout(800.);
                assert_eq!([tabs.tab(0).size.width, tabs.tab(1).size.width], widths);
            }
        }
    }
}

#[gpui::test]
fn fit_preview_tabs_truncate_long_labels_without_losing_their_accessible_name(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("preview", &[SHORT, LONG], cx);
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.editors[1].preview = true);
    tabs.cx.simulate_accessibility_activation();
    for style in STYLES {
        tabs.style(style);
        tabs.layout(1200.);
        assert_eq!(tabs.tab(1).size.width, px(400.));
        let label = tabs.cx.debug_bounds("tab-name-1").unwrap();
        assert!(label.right() <= tabs.close(1).left());
        assert!(f32::from(label.size.width) < tabs.cx.update(|window, _| crate::workbench::hover::text_width(LONG, true, window)));
        let tree = tabs.cx.update(|window, _| window.debug_a11y_tree_json()).unwrap();
        assert!(tree.contains(LONG), "{style}: {tree}");
    }
}

#[gpui::test]
fn fit_tabs_preserve_compact_and_shrink_pinned_widths(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("pinned", &[LONG, SHORT], cx);
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.stick(0));
    for style in STYLES {
        tabs.style(style);
        for mode in ["compact", "shrink"] {
            tabs.set(json!({"workbench.editor.pinnedTabSizing": mode}));
            tabs.layout(1200.);
            let width = if mode == "shrink" { 80. } else if style == "legacy" { 38. } else { 28. };
            assert_eq!(tabs.tab(0).size.width, px(width));
            assert_eq!(tabs.tab(1).left(), tabs.tab(0).right());
        }
    }
}

#[gpui::test]
fn fit_tabs_keep_revealed_shoulders_and_close_between_sticky_tabs_and_add_tab(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("sticky", &[SHORT, LONG, &format!("second-{LONG}"), &format!("third-{LONG}")], cx);
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.stick(0));
    tabs.set(json!({"workbench.editor.pinnedTabSizing": "compact", "workbench.editor.newTabButton": true}));
    for style in ["pill", "connected"] {
        tabs.style(style);
        tabs.layout(360.);
        tabs.activate(3);
        tabs.layout(200.);
        let sticky = tabs.tab(0);
        let add = tabs.cx.debug_bounds("add-tab").unwrap();
        let (margin, shoulder) = if style == "pill" { (4., 0.) } else { (-5., 7.) };
        let end = add.left() - px(margin);
        for index in 1..4 {
            assert_eq!(tabs.tab(index).size.width, end - sticky.right() - px(2. * shoulder), "{style}");
        }
        assert!(tabs.close(3).right() <= add.left() && tabs.tab(3).right() <= add.left());
        tabs.activate(1);
        tabs.activate(2);
        assert!(tabs.tab(2).left() >= sticky.right() && tabs.tab(2).right() + px(shoulder) <= end);
        // The button leaves less than 120px beside the sticky slot. It must scroll too.
        tabs.layout(160.);
        assert!(tabs.tab(0).right() <= px(0.), "{style}: {:?}", tabs.tab(0));
        assert_eq!(tabs.tab(2).size.width, tabs.cx.debug_bounds("add-tab").unwrap().left() - px(margin + 2. * shoulder) - sticky.left());
    }
}

#[gpui::test]
fn connected_tab_shoulders_keep_the_neighbor_hover_fill(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("shoulder-hover", &[SHORT, NORMAL], cx);
    tabs.style("connected");
    tabs.set(json!({"workbench.editor.tabSizing": "fixed", "workbench.editor.tabSizingFixedMinWidth": 120, "workbench.editor.tabSizingFixedMaxWidth": 120}));
    let border: gpui::Hsla = rgb(0xefcd85).into();
    tabs.wb.update(tabs.cx, |wb, cx| {
        wb.theme.set_customizations(&json!({"tab.hoverBackground": "#85574B", "tab.border": "#EFCD85"}), &Value::Null);
        cx.notify();
    });
    tabs.layout(600.);
    for (scale, active) in [(1., 1), (1., 0), (1.25, 1), (1.25, 0)] {
        tabs.cx.simulate_scale_factor_change(scale);
        tabs.activate(active);
        let direction = if active == 1 { -1. } else { 1. };
        let at = |distance: f32| point(px(120. + direction * distance), px(TAB_STRIP_HEIGHT - 5.));
        let background = |cx: &mut VisualTestContext, distance| {
            let sample = at(distance).scale(scale);
            cx.read_rendered_frame(|scene, _| scene.quads.iter()
                .filter(|quad| quad.background.as_solid().is_some_and(|color| color.a > 0.) && quad.bounds.contains(&sample) && quad.content_mask.bounds.contains(&sample))
                .max_by_key(|quad| quad.order).and_then(|quad| quad.background.as_solid()))
        };
        tabs.cx.simulate_mouse_move(point(px(0.), px(50.)), None, Modifiers::none());
        tabs.cx.run_until_parked();
        let rest = background(tabs.cx, 12.);
        tabs.cx.simulate_mouse_move(at(60.), None, Modifiers::none());
        tabs.cx.run_until_parked();
        let hovered = background(tabs.cx, 12.);
        assert_ne!(hovered, rest, "the neighbor must show its hover fill");
        assert_eq!(hovered, Some(rgb(0x85574b).into()));
        assert_eq!(background(tabs.cx, 4.), hovered, "active tab {active} masks the neighboring hover fill at scale {scale}");
        // At fractional scale the stroke must use the shadow's device-pixel envelope and bend.
        let bend = |corners: gpui::Corners<gpui::ScaledPixels>| if active == 1 { corners.bottom_right } else { corners.bottom_left };
        let join = |bounds: Bounds<gpui::ScaledPixels>| if active == 1 { bounds.bottom_right() } else { bounds.bottom_left() };
        tabs.cx.read_rendered_frame(|scene, _| {
            let shadow = scene.shadows.iter().find(|shadow| shadow.inset.as_bool() && shadow.bounds.contains(&at(4.).scale(scale))).expect("visible shoulder");
            let stroke = scene.quads.iter().find(|quad| quad.bounds == shadow.bounds && quad.border_color == border && bend(quad.corner_radii).0 > 0.).expect("matching shoulder stroke");
            assert_eq!(bend(stroke.corner_radii), bend(shadow.shape_corner_radii));
            assert_eq!(join(stroke.bounds), join(shadow.shape_bounds));
        });
    }
}

#[gpui::test]
fn connected_fit_tabs_reveal_clickable_close_without_add_tab(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("click", &[SHORT, LONG, &format!("second-{LONG}"), &format!("third-{LONG}")], cx);
    for width in [285., 200., 600., 285.5] {
        tabs.layout(width);
        for index in [1, 2, 3, 2, 1] {
            tabs.activate(index);
            let close = tabs.close(index);
            assert!(close.left() >= px(0.) && close.right() <= px(width), "{width}: {close:?}");
        }
    }
    // The start of the next tab peeks out beyond the active tab. Clicking it reveals its Close button.
    let next = tabs.tab(2);
    tabs.cx.simulate_click(point(next.left() + px(2.), next.center().y), Modifiers::none());
    tabs.cx.run_until_parked();
    tabs.wb.read_with(tabs.cx, |wb, _| assert_eq!(wb.editors.active_index(), Some(2)));
    let close = tabs.close(2);
    assert!(close.right() <= px(285.5));
    tabs.cx.simulate_click(close.center(), Modifiers::none());
    tabs.cx.run_until_parked();
    tabs.wb.read_with(tabs.cx, |wb, _| assert_eq!(wb.editors.editors.len(), 3));
}

#[gpui::test]
fn shrink_tabs_continue_to_use_available_space_for_exceptionally_long_labels(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("shrink", &[SHORT, LONG], cx);
    tabs.set(json!({"workbench.editor.tabSizing": "shrink"}));
    for style in STYLES {
        tabs.style(style);
        tabs.layout(1600.);
        assert!(tabs.tab(1).size.width > px(400.));
        tabs.layout(240.);
        assert!(tabs.tab(1).right() <= px(240.), "{style}: {:?}", tabs.tab(1));
    }
}

#[gpui::test]
fn wrapped_shrink_tabs_keep_close_clear_of_editor_actions(cx: &mut TestAppContext) {
    for add in [false, true] {
        let mut tabs = Tabs::new("shrink-actions", &[SHORT, MEDIUM, LONG], cx);
        tabs.set(json!({
            "workbench.editor.wrapTabs": true,
            "workbench.editor.tabSizing": "shrink",
            "workbench.editor.editorActionsLocation": "default",
            "workbench.editor.newTabButton": add,
        }));
        // End in classic mode for the Close hit test.
        for style in ["connected", "pill", "legacy"] {
            tabs.style(style);
            tabs.layout(240.);
            let [first, second, last] = [0, 1, 2].map(|i| tabs.tab(i));
            let toolbar = tabs.cx.debug_bounds("editor-tab-toolbar").unwrap();
            assert_eq!(first.top(), second.top());
            assert!(second.right() > toolbar.left(), "the first row can use the toolbar's column");
            assert!(last.top() >= second.bottom() && last.right() <= toolbar.left(), "{style}, add {add}: {last:?}, {toolbar:?}");
            assert!(tabs.close(2).right() <= last.right());
            let button = tabs.cx.debug_bounds("add-tab");
            assert_eq!(button.is_some(), add);
            if let Some(button) = button {
                assert!(last.right() <= button.left() && button.right() <= toolbar.left());
            }
        }
        let close = tabs.close(2);
        tabs.cx.simulate_click(close.center(), Modifiers::none());
        tabs.cx.run_until_parked();
        tabs.wb.read_with(tabs.cx, |wb, _| {
            assert_eq!(wb.editors.editors.len(), 2);
            assert!(wb.editors.editors.iter().all(|editor| editor.document().name() != LONG));
        });
    }
}

#[gpui::test]
fn wrapped_legacy_fit_tabs_preserve_pinned_row_end_widths(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("pinned-wrap", &["pinned-a.ts", "pinned-b.ts", "pinned-c.ts", SHORT], cx);
    tabs.style("legacy");
    tabs.wb.update(tabs.cx, |wb, _| {
        for index in 0..3 {
            wb.editors.stick(index);
        }
    });
    for (mode, width, slot) in [("compact", 110., 38.), ("shrink", 230., 80.)] {
        tabs.set(json!({"workbench.editor.pinnedTabSizing": mode, "workbench.editor.pinnedTabsOnSeparateRow": true, "workbench.editor.wrapTabs": true}));
        tabs.layout(width);
        assert_eq!(tabs.tab(1).size.width, px(slot));
        assert_eq!(tabs.tab(1).left(), px(slot));
        assert!(tabs.tab(2).top() >= tabs.tab(1).bottom());
        assert!(tabs.tab(3).top() >= tabs.tab(2).bottom());
    }
}

#[gpui::test]
fn wrapped_legacy_fit_tabs_reserve_editor_actions_across_repeated_layouts(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("actions", &[SHORT, LONG], cx);
    tabs.style("legacy");
    tabs.set(json!({"workbench.editor.wrapTabs": true, "workbench.editor.editorActionsLocation": "default"}));
    for width in [300., 160., 480., 160., 300.] {
        for inactive in [false, true, false] {
            // A group with the focus has Split Editor as well as More Actions.
            tabs.wb.update(tabs.cx, |wb, cx| {
                wb.editor_groups.drawing_inactive = inactive;
                cx.notify();
            });
            tabs.layout(width);
            let toolbar = tabs.cx.debug_bounds("editor-tab-toolbar").unwrap();
            let last = tabs.tab(1);
            assert!(last.top() >= tabs.tab(0).bottom() && last.right() <= toolbar.left(), "{width}: {last:?}, {toolbar:?}");
            assert_eq!(last.size.width, toolbar.left().min(px(400.)));
            assert_eq!(toolbar.right(), px(width));
            assert!(tabs.close(1).right() <= last.right());
        }
    }
    let close = tabs.close(1);
    tabs.cx.simulate_click(close.center(), Modifiers::none());
    tabs.cx.run_until_parked();
    tabs.wb.read_with(tabs.cx, |wb, _| assert_eq!(wb.editors.editors.len(), 1));
}

#[gpui::test]
fn wrapped_legacy_fit_tabs_reflow_on_resize_and_release_row_end_bases(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("reflow", &[SHORT, MEDIUM, LONG, &format!("second-{LONG}")], cx);
    tabs.style("legacy");
    tabs.set(json!({"workbench.editor.wrapTabs": true}));
    for (width, expected) in [(700., [0, 0, 1, 2]), (1000., [0, 0, 0, 1]), (700., [0, 0, 1, 2])] {
        tabs.layout(width);
        assert_eq!([0, 1, 2, 3].map(|i| tabs.tab(i).top()), expected.map(|row| px(row as f32 * 35.)));
    }
    for sizing in ["shrink", "fixed"] {
        tabs.set(json!({"workbench.editor.tabSizing": sizing}));
        tabs.layout(700.);
        assert!(tabs.tab(1).size.width < px(400.));
    }
}

/// sessions/contrib/editor/test/browser/editorTabsLayout.test.ts, using the editor group's title.
#[gpui::test]
fn oversized_fit_tabs_wrap_instead_of_scrolling_in_every_style(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("oversized", &[SHORT, LONG, "MMMMMMMMMMMMMMMMMMMM.ts"], cx);
    tabs.set(json!({"workbench.editor.editorActionsLocation": "default"}));
    for style in STYLES {
        tabs.style(style);
        tabs.set(json!({"workbench.editor.wrapTabs": false}));
        tabs.layout(2000.);
        let toolbar = tabs.cx.debug_bounds("editor-tab-toolbar").unwrap();
        let width = f32::from(tabs.tab(2).size.width + toolbar.size.width / 2.).ceil();
        tabs.set(json!({"workbench.editor.wrapTabs": true}));
        for width in [width, 380., width] {
            tabs.layout(width);
            let wide = tabs.tab(1);
            let last = tabs.tab(2);
            assert!(wide.right() <= px(width) && wide.top() >= tabs.tab(0).bottom(), "{style}: {wide:?}");
            assert!(last.top() >= wide.bottom() && last.right() <= tabs.cx.debug_bounds("editor-tab-toolbar").unwrap().left());
        }
    }
}

#[gpui::test]
fn fit_tabs_cap_exceptionally_long_labels_while_preserving_normal_widths_and_scrolling(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("cap", &[SHORT, NORMAL, LONG], cx);
    tabs.wb.update(tabs.cx, |wb, _| wb.editors.editors[1].preview = true);
    for style in STYLES {
        tabs.style(style);
        tabs.layout(1200.);
        let [short, normal, long] = [0, 1, 2].map(|i| tabs.tab(i));
        assert!(short.size.width < normal.size.width && normal.size.width < long.size.width);
        assert_eq!(long.size.width, px(400.));
        let close = tabs.close(2);
        assert!(close.left() >= long.left() && close.right() <= long.right());
        tabs.layout(240.);
        assert!(tabs.tab(2).size.width <= px(240.) && tabs.tab(0).left() < px(0.));
        assert!(tabs.close(2).right() <= px(240.));
    }
}

#[gpui::test]
fn fit_tabs_reapply_the_viewport_limit_when_the_rows_are_too_tall(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("height", &[LONG, SHORT], cx);
    tabs.set(json!({"workbench.editor.wrapTabs": true}));
    tabs.layout(240.);
    assert!(tabs.tab(1).top() >= tabs.tab(0).bottom());
    tabs.cx.simulate_resize(size(px(240.), px(TAB_STRIP_HEIGHT)));
    tabs.cx.run_until_parked();
    assert_eq!(tabs.tab(1).top(), tabs.tab(0).top());
    assert_eq!(tabs.tab(0).size.width, px(240. - 2. * tab_scroll::CONNECTED_TAB_RADIUS));
    tabs.layout(300.);
    assert!(tabs.tab(1).top() >= tabs.tab(0).bottom());
    assert_eq!(tabs.tab(0).right(), px(300.));
}

/// After a label change, compute wrapping from the new labels even if the old ones filled their rows.
#[gpui::test]
fn wrapped_fit_tabs_remeasure_shorter_labels(cx: &mut TestAppContext) {
    let mut tabs = Tabs::new("wrapped-label-format", &["a.ts", "b.ts"], cx);
    for format in ["long", "default"] {
        let settings = json!({
            "workbench.editor.editorActionsLocation": "hidden",
            "workbench.editor.wrapTabs": true,
            "workbench.editor.labelFormat": format,
        });
        std::fs::write(tabs.dir.join("User/settings.json"), settings.to_string()).unwrap();
        tabs.wb.update(tabs.cx, |wb, cx| wb.reload_changed_settings_files(cx));
        tabs.layout(260.);
        let [first, second] = [0, 1].map(|i| tabs.tab(i));
        assert_eq!(tabs.cx.debug_bounds("tab-description-0").is_some(), format == "long");
        assert_eq!(first.top() == second.top(), format == "default", "{format}: {first:?} {second:?}");
    }
}
