//! The side bar (sidebarPart.ts) and, with `workbench.activityBar.location` `top` or `bottom`, its compact
//! activity bar (`.header-or-footer` of paneCompositePart.ts).

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{AnyElement, Bounds, ClickEvent, Context, Div, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Rgba, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px};

use super::Workbench;
use super::activity::Badge;
use super::context_menu::ItemRun;
use super::hover::{HoverOptions, HoverPosition};
use super::layout::{Part, Position};
use super::panel::OVERFLOW_ITEM;
use super::search_view::SideBarView;
use super::view_containers::{ContainerIcon, IconSvg};
use crate::menus::MenuAction;

/// The horizontal strip's painted bounds and the vertical rail's top margin input from the grid.
#[derive(Default)]
pub(super) struct ActivityBarLayout {
    strip_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) top_exposed: bool,
}

/// The view containers of the activity bar: icon in the activity bar, icon in the compact bar, title, command, view.
/// Icons are registered icon ids, resolved through the product icon theme and their defaults.
pub(super) const VIEW_CONTAINERS: [(&str, &str, &str, &str, Option<SideBarView>); 5] = [
    ("explorer-view-icon", "explorer-view-icon", "Explorer", "workbench.view.explorer", Some(SideBarView::Explorer)),
    ("search-view-icon", "search", "Search", "workbench.view.search", Some(SideBarView::Search)),
    ("source-control-view-icon", "source-control-view-icon", "Source Control", "workbench.view.scm", Some(SideBarView::Scm)),
    ("run-view-icon", "run-view-icon", "Run and Debug", "workbench.view.debug", Some(SideBarView::Debug)),
    ("extensions-view-icon", "extensions-view-icon", "Extensions", "workbench.view.extensions", Some(SideBarView::Extensions)),
];

/// The action bar of the compact composite bar in the side bar's header or footer.
pub(super) const COMPACT_ACTIVITY_BAR: &str = "compact-activity";

impl Workbench {
    /// `workbench.activityBar.location` is `top` or `bottom`.
    pub(super) fn compact_activity_bar_location(&self) -> Option<bool> {
        match self.setting("workbench.activityBar.location").as_str() {
            Some("top") => Some(false),
            Some("bottom") => Some(true),
            _ => None,
        }
    }

    /// sidebarPart.ts and auxiliaryBarPart.ts `updateStyles`: the two side bars have opposite inside edges.
    /// An absent border (including the contrast fallback) does not take a pixel from the content.
    pub(super) fn classic_side_bar_border(&self) -> Option<Rgba> {
        self.theme.color("sideBar.border").or_else(|| self.theme.color("contrastBorder"))
    }

    pub(super) fn classic_side_bar_frame(&self, part: Part, frame: Div) -> Div {
        let left = (self.arrangement().side_bar == Position::Left) == (part == Part::SideBar);
        frame.bg(self.color("sideBar.background")).text_color(self.foreground_or("sideBar.foreground")).when_some(self.classic_side_bar_border(), |frame, color| {
            let frame = if left { frame.border_r_1() } else { frame.border_l_1() };
            frame.border_color(color)
        })
    }

    /// The side bar with its optional horizontal activity bar, inside a card only when floating.
    pub(super) fn side_bar(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let compact = self.compact_activity_bar_location();
        let content = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(compact == Some(false), |content| content.child(self.compact_activity_bar(false, window, cx)))
            .child(self.side_bar_view(window, cx))
            .when(compact == Some(true), |content| content.child(self.compact_activity_bar(true, window, cx)));
        if !self.modern_ui() {
            return self.classic_side_bar_frame(Part::SideBar, content.min_w_0().overflow_hidden());
        }
        let activity_bar_visible = self.is_part_visible(Part::ActivityBar);
        let left = self.arrangement().side_bar == Position::Left;
        // floatingPanels.css (1.150.0): the part takes `surface.background`, its `.content` the side bar's color, so the
        // transparent 1px edge at the activity bar shows the surface (white in Light Modern).
        let part_background = self.theme.modern_side_bar_background().unwrap_or_else(|| self.color("surface.background"));
        let card = div().flex_1().min_w_0().overflow_hidden().flex().flex_col().bg(part_background);
        let card = if self.compact_density() {
            // floatingPanels.css: a right rail draws the seam it shares with the side bar.
            let edges = [false, !(activity_bar_visible && !left), true, self.part_at_left_edge(Part::SideBar)];
            card.border_1().border_color(gpui::transparent_black()).child(self.compact_card_strokes(self.theme.side_bar_card_border(), edges, true))
        } else {
            card.border_t_1()
                .border_b_1()
                .border_color(self.color(self.theme.side_bar_card_border()))
                // The seam with the activity bar is the bar's border; the side bar keeps a transparent 1px edge there.
                .when(activity_bar_visible && left, |card| card.border_r_1().pl(px(1.)).rounded_r(px(8.)))
                .when(activity_bar_visible && !left, |card| card.border_l_1().pr(px(1.)).rounded_l(px(8.)))
                .when(!activity_bar_visible, |card| card.border_l_1().border_r_1().rounded(px(8.)))
        };
        card.child(content.bg(self.color("sideBar.background")))
    }

    /// compositeBar.ts `updateCompositeSwitcher` includes the active container even when it is unpinned.
    pub(super) fn visible_activity_containers(&self, active: Option<&str>) -> Vec<(&'static str, &'static str)> {
        let unpinned = self.unpinned_containers(Part::SideBar);
        let mut containers = self.activity_bar_containers();
        containers.retain(|(id, _)| Some(*id) == active || !unpinned.iter().any(|other| other == id));
        containers
    }

    /// The side bar's header or footer uses the same icons and overflow layout as the secondary side bar.
    fn compact_activity_bar(&self, footer: bool, window: &Window, cx: &mut Context<Self>) -> Div {
        let hover = HoverOptions::composite_bar(if footer { HoverPosition::Above } else { HoverPosition::Below });
        let active_id = self.active_bar_composite(Part::SideBar);
        let containers = self.visible_activity_containers(active_id);
        let strip_width = self.activity_bar_layout.strip_bounds.get().size.width;
        let shown = self.fitting_icon_tabs(containers.iter().map(|(command, _)| *command), active_id, strip_width);
        let mut tabs: Vec<AnyElement> = shown
            .iter()
            .enumerate()
            .filter_map(|(index, &command)| {
                let &(_, title) = containers.iter().find(|(id, _)| *id == command)?;
                let view = self.compact_activity_view(command);
                let active = view == self.side_bar_view;
                let tab = self.horizontal_composite_item(Part::SideBar, command, active, index == 0, footer, window, cx);
                let tab = self.action_bar_item(COMPACT_ACTIVITY_BAR, command, tab, cx);
                Some(
                    self.activity_composite_item(tab, COMPACT_ACTIVITY_BAR, command, title, self.compact_activity_drag_icon(command), active, cx)
                        .child(self.composite_hover(title, command, hover))
                        .children(self.container_activity_badge(command, true))
                        .on_click(cx.listener(move |workbench, event: &ClickEvent, window, cx| match view {
                            SideBarView::Generated(id) => workbench.generated_activity_item_clicked(active, id, event, cx),
                            _ => workbench.activity_item_clicked(active, command, event, window, cx),
                        }))
                        .into_any_element(),
                )
            })
            .collect();
        let overflowing: Vec<_> = containers.into_iter().filter(|(command, _)| !shown.contains(command)).collect();
        if !overflowing.is_empty() {
            let more = self.composite_overflow_item(Part::SideBar, Some(footer), cx).debug_selector(|| "compact-activity-overflow".into());
            tabs.push(self.activity_overflow_action(COMPACT_ACTIVITY_BAR, more, overflowing, hover, cx).into_any_element());
        }
        let strip = self.horizontal_composite_strip(Part::SideBar, footer, tabs.is_empty(), self.activity_bar_layout.strip_bounds.clone())
            .on_mouse_down(MouseButton::Right, cx.listener(|workbench, event: &MouseDownEvent, window, cx| workbench.show_activity_bar_context_menu(event.position, window, cx)));
        let bar = self.action_bar(COMPACT_ACTIVITY_BAR, false, strip, cx).children(tabs);
        self.with_bar_end_drop(COMPACT_ACTIVITY_BAR, bar, Part::SideBar, cx)
    }

    /// compositeBarActions.ts `CompositeOverflowActivityActionViewItem.getActions`: a container's name with its
    /// `NumberBadge`, `"{0} ({1})"`.
    fn activity_overflow_label(&self, container: &'static str, title: &'static str) -> String {
        let count: u64 = if self.badges_enabled(container) {
            self.container_badges(container).into_iter().map(|badge| if let Badge::Number(number) = badge { number } else { 0 }).sum()
        } else {
            0
        };
        if count > 0 {
            crate::nls::localize_args("vs/workbench/browser/parts/compositeBarActions#numberBadge", "{0} ({1})", &[title, &count.to_string()])
        } else {
            title.to_owned()
        }
    }

    /// compositeBarActions.ts `CompositeOverflowActivityActionViewItem.showMenu`: both orientations resolve
    /// the commands, current badges and checked item only when opening Additional Views.
    pub(super) fn activity_overflow_action(&self, bar: &'static str, more: gpui::Stateful<Div>, hidden: Vec<(&'static str, &'static str)>, hover: HoverOptions, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let hidden = Rc::new(hidden);
        let show = move |workbench: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>| {
            let anchor = workbench.drawn_action_bar_item_bounds(bar, OVERFLOW_ITEM, cx);
            let active = workbench.active_bar_composite(Part::SideBar);
            let mut actions = Vec::with_capacity(hidden.len());
            let mut item_runs: HashMap<String, ItemRun> = HashMap::new();
            for &(command, title) in hidden.iter() {
                let label = workbench.activity_overflow_label(command, title);
                actions.push(MenuAction::Command { id: command.to_owned(), title: label, enabled: true, checked: Some(command) == active, alt: None });
                if let SideBarView::Generated(id) = workbench.compact_activity_view(command) {
                    item_runs.insert(command.to_owned(), Rc::new(move |workbench: &mut Workbench, _, cx: &mut Context<Workbench>| workbench.show_view_container(id, cx)));
                }
            }
            let context = workbench.key_context(window);
            workbench.show_context_menu_actions(actions, &context, anchor, Vec::new(), window, cx);
            if let Some(menu) = workbench.context_menu.as_mut() {
                menu.item_runs = item_runs;
            }
        };
        let line = self.panel.bar_end_insert.as_ref()
            .filter(|(key, item, _)| *key == bar && item == OVERFLOW_ITEM && cx.has_active_drag())
            .map(|(.., before)| self.bar_insert_line(bar, Part::SideBar, *before));
        self.action_bar_item(bar, OVERFLOW_ITEM, more, cx)
            .children(line)
            .child(self.action_hover("Additional Views", OVERFLOW_ITEM, hover))
            .on_mouse_down(MouseButton::Left, cx.listener({
                let show = show.clone();
                move |workbench, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    show(workbench, window, cx);
                }
            }))
            .on_click(cx.listener({
                let show = show.clone();
                move |workbench, event: &ClickEvent, window, cx| {
                    if event.is_keyboard() {
                        show(workbench, window, cx);
                    }
                }
            }))
            .on_a11y_action(gpui::accesskit::Action::Click, {
                let workbench = cx.entity().downgrade();
                move |_, window, cx| {
                    let _ = workbench.update(cx, |workbench, cx| show(workbench, window, cx));
                }
            })
    }

    /// `compact_activity_icon`'s glyph as a drag image.
    pub(super) fn compact_activity_drag_icon(&self, container: &'static str) -> IconSvg {
        if let Some((_, icon, ..)) = VIEW_CONTAINERS.into_iter().find(|(_, _, _, command, _)| *command == container) {
            return self.container_drag_icon(icon);
        }
        match self.compact_activity_view(container) {
            SideBarView::Testing => self.container_drag_icon("beaker"),
            SideBarView::Contributed(id) => match &self.tree_views.containers.iter().find(|contributed| contributed.id == id).expect("a contributed container").icon {
                ContainerIcon::Codicon(name) => self.container_drag_icon(name),
                icon => icon.file_svg().expect("a file icon"),
            },
            _ => self.container_drag_icon(self.container_codicon(container)),
        }
    }

    /// viewPane.ts `getIcon` of a panel container's or a generated container's first view.
    fn container_codicon(&self, container: &str) -> &'static str {
        match self.panel.views.iter().find(|view| view.id == container) {
            Some(view) => self.view_container_icon(view.view_id),
            None => self.generated_container_view(container).expect("a container with a view").icon,
        }
    }

    /// The side bar view an `activity_bar_containers` entry opens.
    pub(super) fn compact_activity_view(&self, container: &'static str) -> SideBarView {
        if let Some((.., view)) = VIEW_CONTAINERS.into_iter().find(|(_, _, _, command, _)| *command == container) {
            return view.expect("a built-in container opens a view");
        }
        match container {
            "workbench.view.testing" => SideBarView::Testing,
            id if self.tree_views.containers.iter().any(|contributed| contributed.id == id) => SideBarView::Contributed(id),
            id => SideBarView::Generated(id),
        }
    }

    /// An `activity_bar_containers` entry's 16px icon: the compact bar's codicon of a built-in container, else the
    /// icon its activity bar item shows; `hover` while its item is hovered.
    pub(super) fn compact_activity_icon(&self, container: &'static str, width: f32, color: Rgba, hover: Rgba) -> Div {
        let style = move |icon: gpui::Svg| icon.text_color(color).group_hover(super::ACTIVITY_ITEM_GROUP, move |icon| icon.text_color(hover));
        if let Some((_, icon, ..)) = VIEW_CONTAINERS.into_iter().find(|(_, _, _, command, _)| *command == container) {
            return self.styled_icon(icon, width, 16., style);
        }
        match self.compact_activity_view(container) {
            SideBarView::Testing => self.styled_icon("beaker", width, 16., style),
            SideBarView::Contributed(id) => match &self.tree_views.containers.iter().find(|contributed| contributed.id == id).expect("a contributed container").icon {
                ContainerIcon::Codicon(name) => self.styled_icon(name, width, 16., style),
                icon => {
                    let mask = icon.file_svg().expect("a file icon").mask();
                    div().debug_selector(move || format!("uri-icon-{id}")).size(px(width)).flex_none().flex().items_center().justify_center().child(style(mask.size(px(16.))))
                }
            },
            _ => self.styled_icon(self.container_codicon(container), width, 16., style),
        }
    }

    /// paneCompositeBar.ts `ViewContainerActivityAction.run`: a double click runs once, and the active view's icon
    /// hides the side bar unless `workbench.activityBar.iconClickBehavior` is `focus`.
    pub(super) fn activity_item_clicked(&mut self, active: bool, command: &'static str, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.click_count() > 1 {
            return;
        }
        let toggles = active && self.setting("workbench.activityBar.iconClickBehavior") != "focus";
        let command = if toggles { "workbench.action.closeSidebar" } else { command };
        self.execute_command(command, Vec::new(), window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// activityaction.css `.activitybar.left` and `.activitybar.right` anchor both 2px strips at the window edge.
    #[gpui::test]
    fn modern_ui_off_moves_the_active_and_focused_activity_strips_together(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "classic-activity-edges", "");
        for (location, compact) in [("left", false), ("right", false), ("right", true)] {
            let scale = workbench.update_in(cx, |workbench, window, cx| {
                workbench.update_setting("workbench.experimental.modernUI", json!(false));
                workbench.update_setting("workbench.sideBar.location", json!(location));
                workbench.update_setting("workbench.activityBar.compact", json!(compact));
                workbench.theme.set_customizations(&json!({"activityBar.activeBorder": "#38beac"}), &json!({}));
                window.focus(&workbench.action_bar_focus("activity", "workbench.view.search", cx), cx);
                cx.notify();
                window.scale_factor()
            });
            cx.update(|window, cx| drop(window.draw(cx)));
            for id in ["workbench.view.explorer", "workbench.view.search"] {
                let item = cx.debug_bounds(id).unwrap();
                let edge = |x| gpui::point(x, item.center().y).scale(scale);
                let strips = [edge(item.left() + px(1.)), edge(item.right() - px(1.))].map(|sample| {
                    cx.read_rendered_frame(|scene, _| scene.quads.iter().any(|quad| {
                        quad.bounds.contains(&sample) && quad.background.as_solid() == Some(gpui::rgb(0x38beac).into())
                            && quad.bounds.size.width.0 == 2. * scale && quad.bounds.size.height.0 == f32::from(item.size.height) * scale
                    }))
                });
                assert_eq!(strips, [location == "left", location == "right"], "{id} in the {location} activity bar");
            }
        }
    }

    /// activitybarPart.ts `layout`: five view containers need four gaps. The application menu
    /// and Manage keep their places when the rail is one pixel too short.
    #[gpui::test]
    fn modern_ui_vertical_activity_overflow_uses_the_rendered_item_size_and_gap(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "activity-fit", "");
        for (modern, density, compact, width, height, gap) in [
            (false, "default", false, 48., 48., 0.),
            (false, "compact", true, 36., 28., 0.),
            (true, "default", false, 36., 36., 8.),
            (true, "compact", false, 36., 36., 4.),
            (true, "default", true, 28., 28., 0.),
        ] {
            workbench.update(cx, |workbench, cx| {
                workbench.update_setting("workbench.experimental.modernUI", json!(modern));
                workbench.update_setting("window.density.layout", json!(density));
                workbench.update_setting("workbench.activityBar.compact", json!(compact));
                workbench.update_setting("window.menuBarVisibility", json!("compact"));
                cx.notify();
            });
            cx.run_until_parked();
            let first = cx.debug_bounds("workbench.view.explorer").unwrap();
            let menu_height = if modern { height } else { 35. };
            assert_eq!(workbench.read_with(cx, |workbench, _| workbench.activity_bar_menu_height()), menu_height);
            #[cfg(not(target_os = "macos"))]
            {
                let menu = cx.debug_bounds("activitybar-menubar").expect("the compact application menu");
                assert_eq!(menu.size.height, px(menu_height));
                assert_eq!(first.top() - menu.bottom(), px(gap));
            }
            let manage = workbench.read_with(cx, |workbench, _| workbench.manage_bounds.get());
            let viewport = cx.update(|window, _| window.viewport_size());
            let chrome = viewport.height - (manage.bottom() - first.top());
            let exact = chrome + px(6. * height + 4. * gap);
            cx.simulate_resize(gpui::size(viewport.width, exact));
            cx.run_until_parked();
            assert!(cx.debug_bounds("activity-overflow").is_none());
            assert!(cx.debug_bounds("workbench.view.extensions").is_some());
            cx.simulate_resize(gpui::size(viewport.width, exact - px(1.)));
            cx.run_until_parked();
            let more = cx.debug_bounds("activity-overflow").expect("reserve a full slot for Additional Views");
            let manage = workbench.read_with(cx, |workbench, _| workbench.manage_bounds.get());
            assert_eq!(more.size, gpui::size(px(width), px(height)));
            assert_eq!(manage.size, more.size);
            assert_eq!(manage.top() - more.bottom(), px(height + gap - 1.));
            assert!(manage.bottom() <= exact - px(1.));
            assert!(cx.debug_bounds("workbench.view.debug").is_none());
            assert!(cx.debug_bounds("workbench.view.extensions").is_none());
        }
    }

    /// compositeBar.ts `updateCompositeSwitcher` keeps the active item. The last drawn item takes
    /// keyboard focus and the tail drop line even while the last container is in Additional Views.
    #[gpui::test]
    fn modern_ui_off_vertical_activity_overflow_opens_a_view_and_takes_the_end_drop(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, _, dir) = crate::workbench::goto_symbol::tests::open(cx, "activity-menu", "");
        let search = "workbench.view.search";
        workbench.update(cx, |workbench, cx| {
            workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), dir.join("keybindings.json"));
            workbench.update_setting("workbench.experimental.modernUI", json!(false));
            workbench.update_setting("workbench.sideBar.location", json!("right"));
            workbench.place_bar_item(Part::SideBar, search, "workbench.view.extensions", false, cx);
            cx.notify();
        });
        cx.run_until_parked();
        let explorer = cx.debug_bounds("workbench.view.explorer").unwrap();
        let manage = workbench.read_with(cx, |workbench, _| workbench.manage_bounds.get());
        let viewport = cx.update(|window, _| window.viewport_size());
        cx.simulate_resize(gpui::size(viewport.width, viewport.height - (manage.bottom() - explorer.top()) + px(270.)));
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| assert!(workbench.focus_action_bar("activity", window, cx)));
        cx.simulate_keystrokes("end enter");
        cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            let menu = workbench.context_menu.as_ref().expect("Enter opens Additional Views");
            let ids: Vec<_> = menu.levels[0].actions.iter().filter_map(|action| match action {
                MenuAction::Command { id, .. } => Some(id.as_str()),
                _ => None,
            }).collect();
            assert_eq!(ids, ["workbench.view.extensions", search]);
            assert!(menu.keybindings.contains_key(search));
            workbench.run_context_menu_item(0, 1, false, window, cx);
            let mut pins = workbench.pinned_view_containers(Part::SideBar);
            pins.iter_mut().find(|item| item["id"] == search).unwrap()["pinned"] = json!(false);
            workbench.set_window_pinned_view_containers(Part::SideBar, Some(pins));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.side_bar_view), SideBarView::Search);
        let more = cx.debug_bounds("activity-overflow").unwrap();
        assert_eq!(cx.debug_bounds(search).unwrap().bottom(), more.top());
        let manage = workbench.read_with(cx, |workbench, _| workbench.manage_bounds.get());
        let gap = gpui::point(more.center().x, (more.bottom() + manage.top()) / 2.);
        let from = cx.debug_bounds("workbench.view.explorer").unwrap().center();
        cx.simulate_mouse_down(from, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(from + gpui::point(px(0.), px(10.)), MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(gap, MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(cx.debug_bounds("bar-insert-after").unwrap().bottom(), more.bottom());
        cx.simulate_mouse_up(gap, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.activity_bar_containers().last().unwrap().0), "workbench.view.explorer");
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.unpinned_containers(Part::SideBar)), [search]);
    }

    /// sidebarPart.ts and auxiliaryBarPart.ts both use the same header or footer position. The compact
    /// activity bar setting changes vertical icons only, including after a mode change.
    #[gpui::test]
    fn modern_ui_switches_both_horizontal_bars_and_preserves_their_location(cx: &mut gpui::TestAppContext) {
        use crate::workbench::problems_view::MARKERS_CONTAINER_ID;
        use crate::workbench::view_locations::EXPLORER_CONTAINER;
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "horizontal-side-bars", "");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.update_setting("workbench.activityBar.autoHide", json!(false));
            workbench.update_setting("workbench.activityBar.compact", json!(true));
            workbench.drop_composite(MARKERS_CONTAINER_ID, Part::AuxiliaryBar, None, window, cx);
            workbench.set_part_hidden(Part::AuxiliaryBar, false, cx);
            workbench.set_part_hidden(Part::Panel, true, cx);
        });
        for (modern, location, width, height) in [(true, "top", 36., 32.), (false, "top", 26., 35.), (false, "bottom", 26., 35.), (true, "bottom", 36., 32.)] {
            workbench.update(cx, |workbench, cx| {
                workbench.update_setting("workbench.experimental.modernUI", json!(modern));
                workbench.update_setting("workbench.activityBar.location", json!(location));
                cx.notify();
            });
            cx.update(|window, cx| drop(window.draw(cx)));
            cx.update(|window, cx| drop(window.draw(cx)));
            let primary = cx.debug_bounds(EXPLORER_CONTAINER).unwrap();
            let secondary = cx.debug_bounds(MARKERS_CONTAINER_ID).unwrap();
            let title = cx.debug_bounds("pane-composite-title").unwrap();
            assert_eq!(primary.size, gpui::size(px(width), px(height)));
            assert_eq!(secondary.size, primary.size);
            assert_eq!(title.size.height, px(height));
            assert_eq!(secondary.left() - title.left(), px(if modern { 0. } else { 4. }));
            assert!(cx.debug_bounds("workbench.action.closeAuxiliaryBar").is_none());
            workbench.read_with(cx, |workbench, _| {
                // Four icons just fit. One pixel less reserves the 30px overflow item and keeps the last,
                // active icon. A classic strip with a painted border has already lost that border's pixel.
                let ids = ["first", "second", "third", "last"];
                let border = if modern || workbench.classic_side_bar_border().is_none() { 1. } else { 0. };
                let exact = 4. * width + 8. + border;
                let fit = |strip| workbench.fitting_icon_tabs(ids.into_iter(), Some("last"), px(strip));
                assert_eq!(fit(exact), ids);
                assert_eq!(fit(exact - 1.), if modern { vec!["first", "second", "last"] } else { vec!["first", "last"] });
            });
            if location == "top" {
                assert_eq!(primary.bottom(), cx.debug_bounds("side-bar-title-label").unwrap().top());
                assert_eq!(secondary.bottom(), title.top());
            } else {
                assert_eq!(primary.top(), cx.debug_bounds("pane-header-timeline").unwrap().bottom());
                assert!(secondary.top() > title.bottom());
            }
        }
    }

    /// sidebarPart.ts and auxiliaryBarPart.ts `updateStyles` move the single border with the primary side bar.
    #[gpui::test]
    fn modern_ui_off_separates_both_side_bars_only_on_the_inside(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "classic-side-bar-edges", "");
        for location in ["left", "right"] {
            workbench.update(cx, |workbench, cx| {
                workbench.update_setting("workbench.experimental.modernUI", json!(false));
                workbench.update_setting("workbench.sideBar.location", json!(location));
                cx.notify();
            });
            cx.update(|window, cx| drop(window.draw(cx)));
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.theme.set_customizations(&json!({"sideBar.border": "#3e5637", "surface.border": "#990011"}), &json!({}));
                assert_eq!(workbench.classic_side_bar_border(), Some(gpui::rgb(0x3e5637)));
                let primary = workbench.side_bar(window, cx);
                let secondary = workbench.auxiliary_bar_part(window, cx);
                for (mut bar, left) in [(primary, location == "left"), (secondary, location == "right")] {
                    let widths = &bar.style().border_widths;
                    assert_eq!((widths.left, widths.right), ((!left).then(|| px(1.).into()), left.then(|| px(1.).into())));
                    assert_eq!((widths.top, widths.bottom), (None, None));
                    assert!(bar.style().corner_radii.top_left.is_none());
                }
            });
        }
    }
}
