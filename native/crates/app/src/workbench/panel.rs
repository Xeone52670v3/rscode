//! The panel and the secondary side bar (panelPart.ts, auxiliaryBarPart.ts, paneCompositePart.ts): a composite
//! title (the views' tabs, the active view's actions, maximize and close) over the active view.
//! Panel views register here with `register_panel_view`; a view container dragged onto the other part moves there
//! (viewDescriptorService.ts `moveViewContainerToLocation`, stored in `views.customizations`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AnyElement, AppContext, Bounds, Context, Div, DragMoveEvent, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Render, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled, TextRun, Window, div,
    prelude::FluentBuilder, px,
};
use serde_json::json;

use super::Workbench;
use super::activity::{BadgeContent, visible_badge};
use super::hover::{HoverContent, HoverOptions, HoverPosition};
use super::layout::{Alignment, Part, Position};
use super::view_locations::{is_generated_container, location_code};
use crate::commands::Outcome;
use crate::menus::MenuAction;

/// The "..." item of a composite bar.
pub(super) const OVERFLOW_ITEM: &str = "additionalComposites.action";
/// paneCompositePart.ts `ACTIVE_PANEL_SETTINGS_KEY` of the panel and of the secondary side bar, in workspace storage.
const ACTIVE_PANEL_KEY: &str = "workbench.panelpart.activepanelid";
const ACTIVE_AUXILIARY_BAR_KEY: &str = "workbench.auxiliarybar.activepanelid";
/// part.ts `PartLayout`: the title, header and footer all have the same height.
const TITLE_HEIGHT: f32 = 32.;
const CLASSIC_TITLE_HEIGHT: f32 = 35.;
/// connectedPaneTabs.css `.action-item.icon`: `spacing-size360`. In paneCompositePart.css the classic icon
/// has 3px item padding and 2px label padding on each side of its 16px glyph.
const ICON_TAB_WIDTH: f32 = 36.;
const CLASSIC_ICON_TAB_WIDTH: f32 = 26.;
/// views.css `.viewpane-filter-container` `max-width` in a panel title.
const FILTER_MAX_WIDTH: f32 = 200.;
const FILTER_MIN_WIDTH: f32 = 150.;
/// The "..." item as drawn: 6px padding each side of its 16px codicon.
const OVERFLOW_ITEM_WIDTH: f32 = 28.;
/// paneCompositePart.ts `MIN_COMPOSITE_BAR_WIDTH`.
pub(super) const MIN_COMPOSITE_BAR_WIDTH: f32 = 50.;

/// A view container in the panel: its tab title, its content and its title actions (`MenuId.ViewTitle`).
pub struct PanelView {
    pub id: &'static str,
    /// The container's single view, whose `<view id>.focus` command opens it (viewsService.ts `registerFocusViewAction`).
    pub view_id: &'static str,
    pub title: &'static str,
    /// `openPaneComposite(id, true)`: shows the view and focuses its content.
    pub open: fn(&mut Workbench, &mut Window, &mut Context<Workbench>),
    pub render: fn(&mut Workbench, &mut Window, &mut Context<Workbench>) -> AnyElement,
    pub actions: fn(&Workbench, &mut Window, &mut Context<Workbench>) -> AnyElement,
    /// A `hideIfEmpty` container shows its tab only while one of its views' `when` holds.
    pub visible: fn(&Workbench) -> bool,
    /// The activity count the view's tab shows (`IActivity.badge`).
    pub badge: fn(&Workbench) -> Option<NumberBadge>,
}

/// activity.ts `NumberBadge`: a count with the description its tab's hover appends.
pub struct NumberBadge {
    pub number: usize,
    pub description: String,
}

/// A pane composite part's tab strip, title actions and content as last painted.
#[derive(Default)]
struct CompositeBar {
    title_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The active view's title actions with their separator, empty without them.
    actions_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The part's global actions.
    global_actions_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The view and mode whose actions were measured. A new mode must wait for its own toolbar margins,
    /// even if the same view is still active and the toolbar just became narrower.
    actions_view: Cell<Option<(&'static str, bool)>>,
    overflow_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The active view's filter box in the title, empty without one.
    filter_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The width the tabs leave free beside a 200px filter box.
    filter_room: Cell<f32>,
    /// The shown tabs, what they were laid out for and the title actions' width then.
    tab_layout: RefCell<Option<(TabLayoutKey, f32, Vec<&'static str>)>>,
    /// The view's area under the title, the pane body size `FilterViewPane` places its filter by.
    content_bounds: Rc<Cell<Bounds<Pixels>>>,
}

#[derive(Default)]
pub(super) struct Panel {
    pub(super) views: Vec<PanelView>,
    active: Option<&'static str>,
    auxiliary_active: Option<&'static str>,
    panel_bar: CompositeBar,
    auxiliary_bar: CompositeBar,
    /// The part a dragged view container is over (`CompositeDragAndDropObserver` `onDragEnter`).
    pub(super) drop_target: Option<Part>,
    /// The bar item a drag has been over since the timer started (dnd.ts `DelayedDragHandler`).
    pub(super) delayed_drag_open: Option<(&'static str, gpui::Task<()>)>,
    /// The bar and item a drag can drop on, and whether before it: compositeBarActions.ts `updateFromDragging`.
    pub(super) bar_insert: Option<(&'static str, &'static str, bool)>,
    /// The same for the line at a bar's end: leaving an item does not clear it.
    pub(super) bar_end_insert: Option<(&'static str, String, bool)>,
}

/// A part title's action bars (actionbar.ts), one tab stop each: the composite bar's tabs and the global actions.
pub(super) const PANEL_TITLE_BARS: [&str; 2] = ["panel-composite-bar", "panel-global-actions"];
pub(super) const AUXILIARY_BAR_TITLE_BARS: [&str; 2] = ["auxiliarybar-composite-bar", "auxiliarybar-global-actions"];

fn title_bars(part: Part) -> [&'static str; 2] {
    if part == Part::AuxiliaryBar { AUXILIARY_BAR_TITLE_BARS } else { PANEL_TITLE_BARS }
}

/// A global title action: its codicon, tooltip, command and whether it is toggled.
type GlobalAction = (&'static str, &'static str, &'static str, bool);

/// Width, tab measurements (including badges), active view, filter and UI mode. A change to the mode
/// invalidates the layout even at the same width, as the toolbars and overflow item also change size.
#[derive(PartialEq)]
struct TabLayoutKey {
    title: Pixels,
    tabs: Vec<(&'static str, f32)>,
    active: Option<&'static str>,
    filter: bool,
    modern: bool,
}

/// paneCompositePart.css and modernUI/tabs.css. The widths used for fitting, painting and dragging a label
/// must agree, including the classic label's 2px padding inside its 10px item padding.
#[derive(Clone, Copy)]
struct LabelMetrics {
    font: f32,
    line_height: f32,
    padding: f32,
}

impl LabelMetrics {
    fn new(modern: bool) -> Self {
        if modern {
            Self { font: 13., line_height: 24., padding: 16. }
        } else {
            Self { font: 11., line_height: 27., padding: 12. }
        }
    }
}

/// A label measured once for both the overflow calculation and the visible tab.
struct MeasuredLabel {
    title: SharedString,
    text_width: f32,
    badge: Option<BadgeContent>,
    badge_text_width: f32,
    width: f32,
}

/// A composite bar item being dragged (`CompositeDragAndDropData` of type `composite`), drawn as the browser's drag
/// image of its element: an activity item's icon, a tab's label.
#[derive(Clone)]
pub(super) struct DraggedComposite {
    pub id: &'static str,
    image: CompositeImage,
    height: f32,
    foreground: Rgba,
}

#[derive(Clone)]
enum CompositeImage {
    Label { title: SharedString, metrics: LabelMetrics, background: Rgba },
    Icon { icon: super::view_containers::IconSvg, width: f32, size: f32 },
}

impl Render for DraggedComposite {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let image = div().h(px(self.height)).flex().items_center().opacity(0.8);
        match &self.image {
            CompositeImage::Icon { icon, width, size } => image.debug_selector(|| "dragged-composite-icon".into()).w(px(*width)).justify_center().child(icon.mask().size(px(*size)).text_color(self.foreground)),
            CompositeImage::Label { title, metrics, background } => image.px(px(metrics.padding)).text_size(px(metrics.font)).line_height(px(metrics.line_height)).text_color(self.foreground).bg(*background).child(title.clone()),
        }
    }
}

impl Workbench {
    pub(super) fn composite_title_height(&self) -> f32 {
        if self.modern_ui() { TITLE_HEIGHT } else { CLASSIC_TITLE_HEIGHT }
    }

    fn composite_icon_width(&self) -> f32 {
        if self.modern_ui() { ICON_TAB_WIDTH } else { CLASSIC_ICON_TAB_WIDTH }
    }

    /// activitybarPart.ts `baseWidth`, `actionHeight` and `ICON_SIZE`: only the vertical bar follows
    /// `workbench.activityBar.compact`. Horizontal icons always use the composite title's own metrics.
    pub(super) fn dragged_composite(&self, id: &'static str, label: impl Into<SharedString>, icon: Option<super::view_containers::IconSvg>, foreground: Rgba, background: Rgba, vertical: bool) -> DraggedComposite {
        let modern = self.modern_ui();
        let mut height = self.composite_title_height();
        let image = if let Some(icon) = icon {
            let (width, size) = if vertical {
                let compact = self.activity_bar_compact();
                height = if compact { 28. } else if modern { 36. } else { 48. };
                (if modern { height } else { self.activity_bar_width() }, if compact { 16. } else { 24. })
            } else {
                (self.composite_icon_width(), 16.)
            };
            CompositeImage::Icon { icon, width, size }
        } else {
            CompositeImage::Label { title: label.into(), metrics: LabelMetrics::new(modern), background }
        };
        DraggedComposite { id, image, height, foreground }
    }

    pub(super) fn register_panel_view(&mut self, view: PanelView) {
        let open = view.open;
        self.commands.register(format!("{}.focus", view.view_id), move |workbench, _, window, cx| {
            open(workbench, window, cx);
            Outcome::done()
        });
        self.panel.views.push(view);
        *self.movable_views_cache.borrow_mut() = None;
    }

    /// panelActions.ts and auxiliaryBarActions.ts.
    pub(super) fn register_panel_actions(&mut self) {
        self.commands.register("workbench.action.togglePanel", |workbench, _, window, cx| {
            match workbench.is_part_visible(Part::Panel) {
                true => workbench.hide_panel(cx),
                false => workbench.show_panel_focused(window, cx),
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.closePanel", |workbench, _, _, cx| {
            workbench.hide_panel(cx);
            Outcome::done()
        });
        for (command, source, destination) in [("workbench.action.movePanelToSecondarySideBar", Part::Panel, Part::AuxiliaryBar), ("workbench.action.moveSecondarySideBarToPanel", Part::AuxiliaryBar, Part::Panel)] {
            self.commands.register(command, move |workbench, _, _, cx| {
                workbench.move_views_between_panels(source, destination, cx);
                Outcome::done()
            });
        }
        // panelActions.ts: maximizing needs a centered panel or one on a side.
        self.commands.register("workbench.action.toggleMaximizedPanel", |workbench, _, _, cx| {
            let arrangement = workbench.arrangement();
            if arrangement.alignment != Alignment::Center && arrangement.panel.is_horizontal() {
                workbench.notify_warning(crate::nls::localize_key(Some("vs/workbench/browser/parts/panel/panelActions#panelMaxNotSupported"), "Maximizing the panel is only supported when it is center aligned.").into_owned());
                return Outcome::done();
            }
            if !workbench.is_part_visible(Part::Panel) {
                workbench.show_panel(cx);
                if !workbench.is_panel_maximized() {
                    workbench.toggle_maximized_panel(cx);
                }
            } else {
                workbench.toggle_maximized_panel(cx);
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.toggleAuxiliaryBar", |workbench, _, _, cx| {
            let visible = workbench.is_part_visible(Part::AuxiliaryBar);
            workbench.set_part_hidden(Part::AuxiliaryBar, visible, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.closeAuxiliaryBar", |workbench, _, _, cx| {
            workbench.set_part_hidden(Part::AuxiliaryBar, true, cx);
            Outcome::done()
        });
        // The preconditions of MaximizeAuxiliaryBar and RestoreAuxiliaryBar are the setter's early return.
        self.commands.register("workbench.action.maximizeAuxiliaryBar", |workbench, _, _, cx| {
            workbench.set_auxiliary_bar_maximized(true, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.restoreAuxiliaryBar", |workbench, _, _, cx| {
            workbench.set_auxiliary_bar_maximized(false, cx);
            Outcome::done()
        });
        self.commands.register("workbench.action.toggleMaximizedAuxiliaryBar", |workbench, _, _, cx| {
            let maximized = workbench.is_auxiliary_bar_maximized();
            workbench.set_auxiliary_bar_maximized(!maximized, cx);
            Outcome::done()
        });
    }

    /// `moveViewContainerToLocation` and `openViewContainer(id, true)` of a container moved to `part`. Only moved
    /// containers keep an entry (`saveViewCustomizations` skips the default location).
    pub(super) fn move_view_container(&mut self, id: &'static str, part: Part, window: &mut Window, cx: &mut Context<Self>) {
        let at_default = part == self.default_container_location(id) && !is_generated_container(id);
        let mut customizations = Rc::unwrap_or_clone(self.view_customizations());
        let locations = customizations["viewContainerLocations"].as_object_mut().expect("normalized");
        match at_default {
            true => drop(locations.remove(id)),
            false => drop(locations.insert(id.to_owned(), json!(location_code(part)))),
        }
        self.save_view_customizations(&customizations);
        self.leave_moved_side_bar_container();
        match self.panel.views.iter().find(|view| view.id == id).filter(|_| self.moved_panel_view(id).is_none()) {
            Some(view) => (view.open)(self, window, cx),
            None => {
                self.show_view_container(id, cx);
                self.focus_pane_composite(part, window, cx);
            }
        }
    }

    /// `openPaneComposite` where the container is: shows its part with the view and stores it as the last active one.
    /// A panel container's view moved to another container opens there (`viewsService.openView`).
    pub(super) fn open_panel_view(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if let Some(view) = self.moved_panel_view(id) {
            self.open_moved_view(view, cx);
            return;
        }
        self.show_view_container(id, cx);
    }

    /// A container's tab: its own view opens it, unless that view moved out and other views hold the container,
    /// which then shows as itself instead of following the moved view.
    pub(super) fn open_container_tab(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        match self.panel.views.iter().find(|view| view.id == id).filter(|_| self.moved_panel_view(id).is_none()) {
            Some(view) => (view.open)(self, window, cx),
            // `openPaneComposite(id, true)`: the kept container shows and its content takes the focus, as a
            // view's own open does, instead of leaving typing where it was.
            None => {
                self.show_view_container(id, cx);
                self.focus_pane_composite(self.container_location(id), window, cx);
            }
        }
    }

    /// The view of a built-in panel container when it is no longer in it.
    fn moved_panel_view(&self, container: &str) -> Option<&'static str> {
        let view = self.panel.views.iter().find(|view| view.id == container)?;
        let moved = self.views_in(container).iter().all(|in_container| in_container.id != view.view_id);
        moved.then_some(view.view_id)
    }

    /// `openViewContainer`: shows the container in its part, the side bar or a panel that keeps it as its last active one.
    pub(super) fn show_view_container(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let part = self.container_location(id);
        if part == Part::SideBar {
            self.side_bar_view = super::view_locations::side_bar_view_of(id);
            self.set_part_hidden(Part::SideBar, false, cx);
        } else {
            let key = match part {
                Part::AuxiliaryBar => {
                    self.panel.auxiliary_active = Some(id);
                    ACTIVE_AUXILIARY_BAR_KEY
                }
                _ => {
                    self.panel.active = Some(id);
                    ACTIVE_PANEL_KEY
                }
            };
            self.workspace_storage.lock().unwrap().set(key, id.to_string());
            if !self.is_part_visible(part) {
                self.set_part_hidden(part, false, cx);
            }
        }
        if id == super::extensions_view::VIEWLET_ID {
            self.ensure_extensions_views_when_ready(cx);
        }
        self.editors_changed(cx);
    }

    /// `setPanelHidden(false)`: opens the last active view, or the default one.
    fn show_panel(&mut self, cx: &mut Context<Self>) {
        self.set_part_hidden(Part::Panel, false, cx);
        if let Some(id) = self.active_container_in(Part::Panel) {
            self.show_view_container(id, cx);
        }
    }

    /// `isViewVisible`: the view's part shows and `id` is its active view.
    pub(super) fn panel_view_visible(&self, id: &str) -> bool {
        if let Some(view) = self.moved_panel_view(id) {
            return self.is_view_visible(view);
        }
        let part = self.container_location(id);
        self.is_part_visible(part) && self.active_container_in(part) == Some(id)
    }

    /// `viewsService.closeView`: the view's part hides when the view is its active one.
    pub(super) fn close_panel_view(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.panel_view_visible(id) {
            return;
        }
        let container = match self.moved_panel_view(id).and_then(|view| self.movable_view(view)) {
            Some(view) => self.view_container(&view),
            None => id,
        };
        match self.container_location(container) {
            Part::SideBar => self.set_part_hidden(Part::SideBar, true, cx),
            Part::AuxiliaryBar => self.set_part_hidden(Part::AuxiliaryBar, true, cx),
            _ => self.hide_panel(cx),
        }
    }

    /// `setPanelHidden(true)`: a maximized panel gives the editor back first, and the focus with it.
    pub(super) fn hide_panel(&mut self, cx: &mut Context<Self>) {
        self.set_part_hidden(Part::Panel, true, cx);
        self.editors_changed(cx);
    }

    /// `setPanelHidden(false)` opens the panel's view focused; with no view to open nothing takes the focus.
    fn show_panel_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_panel(cx);
        if self.active_container_in(Part::Panel).is_some() {
            self.focus_pane_composite(Part::Panel, window, cx);
        }
    }

    /// panelActions.ts `MoveViewsBetweenPanelsAction`: every container of `source` moves to `destination`, which shows,
    /// and opens `source`'s active one when `destination` had none.
    fn move_views_between_panels(&mut self, source: Part, destination: Part, cx: &mut Context<Self>) {
        let moving = self.part_containers(source);
        if moving.is_empty() {
            return;
        }
        let active = self.is_part_visible(source).then(|| self.active_container_in(source)).flatten();
        let destination_was_empty = self.part_containers(destination).is_empty();
        let mut customizations = Rc::unwrap_or_clone(self.view_customizations());
        let locations = customizations["viewContainerLocations"].as_object_mut().expect("normalized");
        for tab in moving {
            // Only moved containers keep an entry (`saveViewCustomizations` skips the default location).
            match destination == self.default_container_location(tab.id) && !is_generated_container(tab.id) {
                true => drop(locations.remove(tab.id)),
                false => drop(locations.insert(tab.id.to_owned(), json!(location_code(destination)))),
            }
        }
        self.save_view_customizations(&customizations);
        // paneCompositePart.ts: a part left without containers hides.
        self.set_part_hidden(source, true, cx);
        self.set_part_hidden(destination, false, cx);
        match active.filter(|_| destination_was_empty) {
            Some(id) => self.show_view_container(id, cx),
            None => self.editors_changed(cx),
        }
    }

    /// `getActivePaneComposite(ViewContainerLocation.Panel)`, while the panel shows.
    pub(super) fn active_panel_id(&self) -> Option<&'static str> {
        self.is_part_visible(Part::Panel).then(|| self.active_container_in(Part::Panel)).flatten()
    }

    /// The tabs of the part's composite bar: its pinned items and the active one (compositeBar.ts
    /// `updateCompositeSwitcher`).
    pub(super) fn part_tabs(&self, part: Part) -> Vec<CompositeTab> {
        self.tabs_with_active(part, self.active_container_in(part))
    }

    fn tabs_with_active(&self, part: Part, active: Option<&'static str>) -> Vec<CompositeTab> {
        let unpinned = self.unpinned_containers(part);
        self.part_composites(part).into_iter().filter(|tab| !unpinned.iter().any(|id| id == tab.id) || Some(tab.id) == active).collect()
    }

    fn panel_tab_visible(&self, tab: &CompositeTab) -> bool {
        let eligible = |view_id: &str| self.panel.views.iter().find(|view| view.view_id == view_id).is_none_or(|view| (view.visible)(self));
        // A kept container's tab is titled after its first held view, but a `hideIfEmpty` first view (empty
        // Test Results) must not hide the tab while another held view (Terminal) shows.
        eligible(tab.view) || self.views_in(tab.id).iter().any(|view| eligible(view.id))
    }

    /// The part's composite bar items, pinned or not (`visibleItems`): the built-in containers by registration order
    /// while any view is in them, then the generated ones.
    pub(super) fn part_composites(&self, part: Part) -> Vec<CompositeTab> {
        let tabs = self.part_containers(part).into_iter().filter(|tab| self.panel_tab_visible(tab)).collect();
        self.in_bar_order(part, tabs, |tab| tab.id)
    }

    /// The part's containers that hold a view, shown or not.
    fn part_containers(&self, part: Part) -> Vec<CompositeTab> {
        let mut tabs = Vec::new();
        for view in &self.panel.views {
            if self.container_location(view.id) != part {
                continue;
            }
            // A container stays while any view is in it: Terminal moved into Output, whose own view moved out,
            // still opens there instead of falling back to the first tab.
            let present = self.views_in(view.id);
            let Some(first) = present.first() else { continue };
            let own_view_present = present.iter().any(|in_container| in_container.id == view.view_id);
            let tab_view = if own_view_present { view.view_id } else { first.id };
            // viewContainerModel.ts `updateContainerInfo`: with its own view gone, the tab is titled after the
            // first view it holds, as upstream titles it after that view's containerTitle or name.
            let title = if own_view_present { super::activity_bar_menu::composite_label(view.id, view.title) } else { first.name };
            tabs.push(CompositeTab { id: view.id, title, view: tab_view });
        }
        // viewsExtensionPoint.ts: an extension's panel containers order after the built-in ones and `hideIfEmpty`.
        let when_context = self.view_when_context();
        for id in self.tree_views.containers.iter().map(|container| container.id).collect::<Vec<_>>() {
            if self.container_location(id) == part && let Some(view) = self.views_in(id).into_iter().find(|view| self.view_when_holds(view, &when_context)) {
                let title = self.tree_views.containers.iter().find(|container| container.id == id).expect("a contributed container").title.as_str();
                tabs.push(CompositeTab { id, title: super::tree_view::static_id(title), view: view.id });
            }
        }
        // The side bar's Extensions and Testing moved here.
        if self.container_location(super::extensions_view::VIEWLET_ID) == part {
            tabs.push(CompositeTab { id: super::extensions_view::VIEWLET_ID, title: super::activity_bar_menu::composite_label(super::extensions_view::VIEWLET_ID, "Extensions"), view: super::extensions_view::VIEW_IDS[0] });
        }
        if self.testing_container_shown() && self.container_location(super::view_locations::TESTING_CONTAINER) == part {
            tabs.push(CompositeTab { id: super::view_locations::TESTING_CONTAINER, title: super::activity_bar_menu::composite_label(super::view_locations::TESTING_CONTAINER, "Testing"), view: super::testing_view::TESTING_VIEW });
        }
        for id in self.generated_containers_in(part) {
            let view = self.generated_container_view(id).expect("a container with a view");
            tabs.push(CompositeTab { id, title: super::tree_view::static_id(&self.container_title(id)), view: view.id });
        }
        tabs
    }

    /// The extensions' `viewsContainers.panel` containers.
    pub(super) fn contributed_panel_containers(&self) -> Vec<&'static str> {
        self.tree_views.containers.iter().filter(|container| container.location == Part::Panel).map(|container| container.id).collect()
    }

    /// The part's last active view, else Terminal when no panel container was active yet or the first container with
    /// views when the last active one has none (`layout.ts` `setPanelHidden(false)`), and the first container in the
    /// secondary side bar.
    pub(super) fn active_container_in(&self, part: Part) -> Option<&'static str> {
        let (active, key) = match part {
            Part::AuxiliaryBar => (self.panel.auxiliary_active, ACTIVE_AUXILIARY_BAR_KEY),
            _ => (self.panel.active, ACTIVE_PANEL_KEY),
        };
        let stored = if active.is_none() { self.workspace_storage.lock().unwrap().get(key).map(str::to_owned) } else { None };
        let id = stored.as_deref().or(active);
        let containers = self.part_containers(part);
        let default = match part {
            Part::AuxiliaryBar => containers.first(),
            _ if id.is_none() => containers
                .iter()
                .find(|tab| Some(tab.id) == default_view_container(Part::Panel))
                .or_else(|| containers.iter().find(|tab| self.panel_tab_visible(tab))),
            _ => containers.iter().find(|tab| self.panel_tab_visible(tab)),
        };
        containers
            .iter()
            .find(|tab| Some(tab.id) == id && (part == Part::AuxiliaryBar || self.panel_tab_visible(tab)))
            .or(default)
            .map(|tab| tab.id)
    }

    /// panelpart.css: a left, right or top panel turns its split and maximize icons to face the editor.
    pub(super) fn panel_title_icon_turns(&self) -> f32 {
        match self.arrangement().panel {
            Position::Bottom => 0.,
            // A quarter turn back, as 0.75: gpui's `percentage` asserts 0 to 1 in a debug build.
            Position::Right => 0.75,
            Position::Left => 0.25,
            Position::Top => 0.5,
        }
    }

    /// The panel card: the views' tabs, maximize and close, and the active view.
    pub(super) fn panel_part(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (maximize_icon, maximize_title) = match self.is_panel_maximized() {
            true => ("screen-normal", "Restore Panel Size"),
            false => ("screen-full", "Maximize Panel Size"),
        };
        let arrangement = self.arrangement();
        // panelActions.ts `panelMaximizationSupportedWhen`.
        let maximizes = arrangement.alignment == Alignment::Center || !arrangement.panel.is_horizontal();
        let mut actions = vec![(maximize_icon, maximize_title, "workbench.action.toggleMaximizedPanel", false), ("close", "Hide Panel", "workbench.action.closePanel", false)];
        if !maximizes {
            actions.remove(0);
        }
        self.pane_composite_part(Part::Panel, actions, window, cx)
    }

    /// The secondary side bar card: `MenuId.AuxiliaryBarTitle`'s Toggle Maximized Secondary Side Bar (toggled: the
    /// other tooltip and the toolbar's `highlightToggledItems` background), then Hide Secondary Side Bar while
    /// `workbench.activityBar.location` is `default`.
    pub(super) fn auxiliary_bar_part(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let maximized = self.is_auxiliary_bar_maximized();
        let maximize_title = if maximized { "Restore Secondary Side Bar" } else { "Maximize Secondary Side Bar" };
        let mut actions = vec![("screen-full", maximize_title, "workbench.action.toggleMaximizedAuxiliaryBar", maximized)];
        if self.setting("workbench.activityBar.location") == "default" {
            actions.push(("close", "Hide Secondary Side Bar", "workbench.action.closeAuxiliaryBar", false));
        }
        self.pane_composite_part(Part::AuxiliaryBar, actions, window, cx)
    }

    /// paneCompositePart.ts: the tabs that fit and the "..." item, the active view's actions and the part's global
    /// actions over the active view, or the empty message. Dropping a dragged tab anywhere on the part moves its
    /// container here; over a part without an active view the title and the message take `editorGroup.dropBackground`.
    fn pane_composite_part(&mut self, part: Part, actions: Vec<GlobalAction>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let active = self.active_container_in(part);
        // Use the same containers for the title, overflow menu and visible items. Gathering them also reads
        // the pinned order and view locations, so it only needs to happen once per render.
        let mut entries = self.tabs_with_active(part, active);
        let icon_bar = self.icon_composite_bar(part);
        let hidden = self.composite_bar_auto_hidden(part, entries.len());
        let label = if hidden || icon_bar.is_some() {
            entries.iter().find(|tab| Some(tab.id) == active).map(|tab| self.view_header_text(tab.title, false))
        } else {
            None
        };
        if hidden {
            entries.clear();
        }
        let mut labels = Vec::new();
        let shown = if icon_bar.is_some() {
            self.fitting_icon_tabs(entries.iter().map(|tab| tab.id), active, self.composite_bar(part).title_bounds.get().size.width)
        } else {
            let modern = self.modern_ui();
            labels = entries.iter().map(|tab| self.measure_tab_label(tab, window)).collect();
            let tabs = entries.iter().zip(&labels).map(|(tab, label)| (tab.id, if modern { label.width } else { label.width.round() })).collect();
            self.tabs_that_fit(part, active, tabs)
        };
        self.composite_bar(part).actions_view.set(active.filter(|_| icon_bar.is_none() && !hidden).map(|id| (id, self.modern_ui())));
        let background = if part == Part::AuxiliaryBar { "sideBar.background" } else { "panel.background" };
        let tabs_bar = title_bars(part)[0];
        let mut tabs: Vec<AnyElement> = Vec::new();
        let mut overflowing = Vec::new();
        let mut overflow_keybindings = std::collections::HashMap::new();
        let mut previous_inactive = false;
        for (index, tab) in entries.iter().enumerate() {
            match shown.contains(&tab.id) {
                true => {
                    let checked = Some(tab.id) == active;
                    let divider = previous_inactive && !checked;
                    previous_inactive = !checked;
                    let tab_element = match icon_bar {
                        Some(footer) => self.icon_composite_tab(tab, checked, tabs.is_empty(), footer, window, cx),
                        None => self.panel_tab(tab, &labels[index], checked, tabs.is_empty(), divider, part, window, cx),
                    };
                    let item = self.action_bar_item(tabs_bar, tab.id, tab_element, cx);
                    let item = self.with_composite_menu(item, tabs_bar, tab.id, part, cx);
                    tabs.push(self.with_composite_drop(item, tabs_bar, tab.id, part, cx).into_any_element());
                }
                false => {
                    let id = format!("{}.focus", tab.view);
                    if let Some(keybinding) = self.composite_keybinding_command(tab.id) {
                        overflow_keybindings.insert(id.clone(), keybinding.to_owned());
                    }
                    overflowing.push(MenuAction::Command { id, title: panel_tab_label(tab, self), enabled: true, checked: Some(tab.id) == active, alt: None });
                }
            }
        }
        if !overflowing.is_empty() {
            let line = (self.panel.bar_end_insert.as_ref().is_some_and(|(bar, key, before)| *bar == tabs_bar && key == OVERFLOW_ITEM && !before) && cx.has_active_drag()).then(|| self.bar_insert_line(tabs_bar, part, false));
            tabs.push(self.action_bar_item(tabs_bar, OVERFLOW_ITEM, self.panel_overflow_action(part, icon_bar, overflowing, overflow_keybindings, cx), cx).children(line).into_any_element());
        }
        let drop_feedback = active.is_none() && self.panel.drop_target == Some(part) && cx.has_active_drag();
        let (content, view_actions) = match active {
            Some(container) => self.panel_container_content(container, window, cx),
            None => (self.empty_pane_message(drop_feedback).into_any_element(), None),
        };
        let content_bounds = self.composite_bar(part).content_bounds.clone();
        // part.css: the composite progress bar at the title's bottom 2px; a merged view's own bar sits there too.
        let when_context = self.view_when_context();
        let merged_view = active.and_then(|container| match self.views_in(container).iter().filter(|view| self.movable_view_shown(view, &when_context)).collect::<Vec<_>>()[..] {
            [view] => Some(view.id),
            _ => None,
        });
        let progress_bars = active.into_iter().chain(merged_view).filter_map(|scope| self.scoped_progress_bar(scope)).map(|bar| bar.top(px(-2.)));
        let view_actions = merged_view.or(active).zip(view_actions);
        let content = div().relative().flex_1().min_h_0().flex().flex_col()
            .when(part == Part::Panel && !self.modern_ui(), |content| {
                // panelPart.ts `layout` subtracts 1px only at the top and right, even when maximizing hides the
                // border. On the left the explicit content width still spans the full part, clipped at its edge.
                let editor = self.is_part_visible(Part::Editor);
                match self.arrangement().panel {
                    Position::Left if editor => content.mr(px(-1.)),
                    Position::Right if !editor => content.mr(px(1.)),
                    Position::Top if !editor => content.mb(px(1.)),
                    _ => content,
                }
            })
            .child(size_tracker(content_bounds)).child(content).children(progress_bars);
        let card = self.pane_composite_card(part, background)
            .on_drag_move(cx.listener(move |workbench, event: &DragMoveEvent<DraggedComposite>, _, cx| {
                workbench.track_part_drop_target(part, event.bounds.contains(&event.event.position), cx);
            }))
            .on_drag_move(cx.listener(move |workbench, event: &DragMoveEvent<super::view_panes::DraggedPane>, _, cx| {
                let over = event.bounds.contains(&event.event.position) && workbench.can_move_view(event.drag(cx).id);
                workbench.track_part_drop_target(part, over, cx);
            }))
            // paneCompositePart.ts `createEmptyPaneMessage` registers the whole part as a composite bar drop target.
            .on_drop(cx.listener(move |workbench, dragged: &DraggedComposite, window, cx| {
                workbench.panel.drop_target = None;
                workbench.drop_composite(dragged.id, part, None, window, cx);
            }))
            .on_drop(cx.listener(move |workbench, dragged: &super::view_panes::DraggedPane, _, cx| {
                workbench.panel.drop_target = None;
                workbench.drop_view_on_location(dragged.id, part, None, cx);
            }));
        if hidden {
            return card.child(self.icon_bar_title(part, label, view_actions, actions, drop_feedback, cx)).child(content);
        }
        let Some(footer) = icon_bar else {
            return card.child(self.pane_composite_title(part, tabs, view_actions, actions, drop_feedback, cx)).child(content);
        };
        let strip = self.with_bar_end_drop(title_bars(part)[0], self.icon_composite_strip(part, tabs, footer, cx), part, cx);
        let title = self.icon_bar_title(part, label, view_actions, actions, drop_feedback, cx);
        match footer {
            false => card.child(strip).child(title).child(content),
            true => card.child(title).child(content).child(strip),
        }
    }

    /// auxiliaryBarPart.ts `shouldShowCompositeBar`: with `workbench.activityBar.autoHide` the secondary side bar
    /// hides its composite bar while it has one container, at any activity bar location (1.148).
    fn composite_bar_auto_hidden(&self, part: Part, containers: usize) -> bool {
        part == Part::AuxiliaryBar && containers <= 1 && self.setting("workbench.activityBar.autoHide") == true
    }

    /// auxiliaryBarPart.ts `resolveConfiguration`: with the activity bar on top or at the bottom the secondary side bar
    /// cannot show labels; its composite bar is a header (`false`) or a footer (`true`) of icons.
    pub(super) fn icon_composite_bar(&self, part: Part) -> Option<bool> {
        if part != Part::AuxiliaryBar {
            return None;
        }
        self.compact_activity_bar_location()
    }

    /// paneCompositePart.css `.header-or-footer` and connectedPaneTabs.css: both side bars use the same
    /// horizontal strip with a line below the header or above the footer.
    pub(super) fn horizontal_composite_strip(&self, part: Part, footer: bool, empty: bool, bounds: Rc<Cell<Bounds<Pixels>>>) -> Div {
        let strip = div().relative().h(px(self.composite_title_height())).flex_none().flex().child(size_tracker(bounds));
        let (strip, border) = if self.modern_ui() {
            (strip.bg(self.tab_strip_background()), Some(self.connected_pane_tab_border(part)))
        } else {
            (strip.px(px(4.)).overflow_hidden().bg(self.color("activityBarTop.background")), self.theme.color("sideBarActivityBarTop.border").filter(|_| !empty))
        };
        strip.when_some(border, |strip, color| {
            let line = div().absolute().left_0().right_0().h(px(1.)).bg(color);
            strip.child(if footer { line.top_0() } else { line.bottom_0() })
        })
    }

    fn icon_composite_strip(&self, part: Part, tabs: Vec<AnyElement>, footer: bool, cx: &mut Context<Self>) -> Div {
        let strip = self.horizontal_composite_strip(part, footer, tabs.is_empty(), self.composite_bar(part).title_bounds.clone())
            .on_mouse_down(MouseButton::Right, cx.listener(move |workbench, event: &MouseDownEvent, window, cx| workbench.show_bar_context_menu(part, event.position, window, cx)));
        self.action_bar(title_bars(part)[0], false, strip, cx).children(tabs)
    }

    /// compositeBarActions.ts `CompositeBarActionViewItem` with `icon: true`: a 16px icon. The classic bar
    /// highlights the entire checked item and places the active indicator on the edge facing the title.
    pub(super) fn horizontal_composite_item(&self, part: Part, id: &'static str, active: bool, first: bool, footer: bool, window: &Window, cx: &gpui::App) -> Stateful<Div> {
        let modern = self.modern_ui();
        let width = self.composite_icon_width();
        let height = px(self.composite_title_height());
        let bar = if part == Part::SideBar { super::side_bar::COMPACT_ACTIVITY_BAR } else { title_bars(part)[0] };
        let focus = (!modern).then(|| self.action_bar_focus(bar, id, cx));
        let highlighted = active || focus.as_ref().is_some_and(|handle| handle.is_focused(window));
        let color = self.color(if highlighted { "activityBarTop.foreground" } else { "activityBarTop.inactiveForeground" });
        let hover_color = if highlighted { color } else if modern { self.foreground_or("modernTab.hoverForeground") } else { self.color("activityBarTop.foreground") };
        let hover_group = SharedString::from(super::ACTIVITY_ITEM_GROUP);
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .relative()
            .h(height)
            .w(px(width))
            .flex_none()
            .cursor_pointer()
            .group(hover_group.clone())
            .when(modern && active, |item| item.child(self.connected_pane_tab_fill(first, footer, part)))
            .when(modern && !active, |item| item.child(self.inactive_pane_tab_hover(&hover_group, true)))
            .when_some(focus, |item, focus| {
                item.when(active, |item| item.bg(self.color("activityBarTop.activeBackground")))
                    .child(self.classic_composite_indicator(focus, active, Some(footer)))
                    .when_some(self.theme.color("contrastActiveBorder"), |item, border| {
                        let outline = div().absolute().left_0().right_0().top(px(4.5)).bottom(px(4.5));
                        item.child(contrast_label_outline(outline, &hover_group, active, border))
                    })
            })
            .child(self.compact_activity_icon(id, width, color, hover_color).h(height))
    }

    fn icon_composite_tab(&self, tab: &CompositeTab, active: bool, first: bool, footer: bool, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = tab.id;
        let color = self.color(if active { "activityBarTop.foreground" } else { "activityBarTop.inactiveForeground" });
        let dragged = self.dragged_composite(id, tab.title, Some(self.compact_activity_drag_icon(id)), color, self.color("sideBar.background"), false);
        // A numbered tab such as Problems keeps its count when the secondary side bar switches to icons.
        // Reuse the badge already needed by the hover and the bar's known location.
        let badge = self.tab_badge(tab);
        let count = badge.as_ref().filter(|_| self.badges_enabled(id)).and_then(|badge| visible_badge(&[super::activity::Badge::Number(badge.number as u64)]));
        self.horizontal_composite_item(Part::AuxiliaryBar, id, active, first, footer, window, cx)
            .role(gpui::Role::Tab)
            .aria_label(tab.title)
            .aria_selected(active)
            .children(count.map(|content| self.activity_badge(content, true).debug_selector(move || format!("badge-{id}"))))
            .child(self.panel_tab_hover(tab, Part::AuxiliaryBar, footer, badge, window))
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .on_click(cx.listener(move |workbench, _, window, cx| workbench.open_container_tab(id, window, cx)))
    }

    /// compositePart.ts title area under a header composite bar: the active container's title label, as the side
    /// bar's, and the title actions.
    fn icon_bar_title(&self, part: Part, label: Option<String>, view_actions: Option<(&'static str, AnyElement)>, actions: Vec<GlobalAction>, drop_feedback: bool, cx: &mut Context<Self>) -> Div {
        let modern = self.modern_ui();
        let (view_actions, global_actions) = self.pane_composite_actions(part, false, view_actions, actions, cx);
        // auxiliaryBarPart.css caps a plain title label at 40% of the row. Its color is inherited from the part.
        let label = label.map(|label| div().min_w_0().truncate().line_height(px(self.composite_title_height()))
            .when(modern, |label| label.pl(px(8.)).text_size(px(12.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(self.foreground_or("sideBarTitle.foreground")))
            .when(!modern, |label| label.flex_none().max_w(gpui::relative(0.4)).pl(px(12.)).text_size(px(11.)))
            .child(label));
        div()
            .relative()
            .h(px(self.composite_title_height()))
            .flex_none()
            .flex()
            .items_center()
            .when(modern, |title| title.px(px(4.)).bg(self.color("sideBar.background")))
            .when(!modern, |title| self.classic_composite_title(part, title))
            .when(drop_feedback, |title| title.bg(self.color("editorGroup.dropBackground")))
            .debug_selector(|| "pane-composite-title".into())
            .children(label)
            .child(view_actions.ml_auto())
            .child(global_actions)
    }

    /// The container's content and title actions: a single view merged into it (its body, its actions in the
    /// composite title), several as panes with the container's "..." (`MenuId.ViewContainerTitle`).
    fn panel_container_content(&mut self, container: &'static str, window: &mut Window, cx: &mut Context<Self>) -> (AnyElement, Option<AnyElement>) {
        if container == super::extensions_view::VIEWLET_ID {
            let height = self.composite_bar(self.container_location(container)).content_bounds.get().size.height;
            self.layout_extensions_panes(f32::from(height), cx);
            return (self.extensions_view(window, cx).into_any_element(), Some(self.extensions_title_actions(cx).into_any_element()));
        }
        let when_context = self.view_when_context();
        let mut views: Vec<&'static str> = self.views_in(container).into_iter().filter(|view| self.movable_view_shown(view, &when_context)).map(|view| view.id).collect();
        // testing.contribution.ts: the Test Explorer comes first while `testing.providerCount > 0`.
        if container == super::view_locations::TESTING_CONTAINER && !self.testing.controllers.is_empty() {
            views.insert(0, super::testing_view::TESTING_VIEW);
        }
        if container == super::view_locations::TESTING_CONTAINER && self.selected_coverage().is_some() {
            let after_explorer = usize::from(views.first() == Some(&super::testing_view::TESTING_VIEW));
            views.insert(after_explorer, super::testing_coverage_view::TEST_COVERAGE_VIEW);
        }
        // viewPaneContainer.ts `orientation`: a top or bottom panel lays its panes side by side.
        let part = self.container_location(container);
        let horizontal = part == Part::Panel && self.arrangement().panel.is_horizontal();
        let panes_of = super::view_locations::pane_container(container);
        if let [view] = views[..] {
            let pane = self.movable_view_pane(view, window, cx);
            let body = div().id(view).relative().flex_1().min_h_0().flex().flex_col().child(pane.body);
            return (self.with_pane_drop(body, panes_of, view, horizontal, cx).into_any_element(), pane.actions);
        }
        let content = self.composite_bar(part).content_bounds.get().size;
        let size = f32::from(if horizontal { content.width } else { content.height });
        self.layout_panes(panes_of, size, views.iter().map(|&view| (view, self.view_collapsed_by_default(view))).collect(), horizontal, cx);
        let panes = views.into_iter().map(|view| self.movable_view_pane(view, window, cx)).collect();
        let ordered = self.ordered_panes(&self.panes(panes_of).view.as_ref().expect("laid out above").ids(), panes, window, cx);
        let more = self.has_view_toggle(panes_of.key()).then(|| self.action_bar_item(container, "more", self.view_container_more_actions(panes_of.key(), cx), cx).into_any_element());
        (self.pane_view_element(panes_of, ordered, window, cx).into_any_element(), more)
    }

    fn track_part_drop_target(&mut self, part: Part, over: bool, cx: &mut Context<Self>) {
        let target = if over { Some(part) } else { self.panel.drop_target.filter(|target| *target != part) };
        if self.panel.drop_target != target {
            self.panel.drop_target = target;
            cx.notify();
        }
    }

    fn composite_bar(&self, part: Part) -> &CompositeBar {
        match part {
            Part::AuxiliaryBar => &self.panel.auxiliary_bar,
            _ => &self.panel.panel_bar,
        }
    }

    fn pane_composite_card(&self, part: Part, background: &str) -> Div {
        let card = div().flex_1().min_w_0().flex().flex_col().overflow_hidden();
        if !self.modern_ui() {
            if part == Part::AuxiliaryBar {
                return self.classic_side_bar_frame(part, card);
            }
            // panelpart.css: the editor-facing edge, except with the main editor area hidden. A bottom panel's
            // top edge belongs to its title, leaving the full height of the content under that title.
            let panel = card.bg(self.color(background));
            if !self.is_part_visible(Part::Editor) {
                return panel;
            }
            let panel = match self.arrangement().panel {
                Position::Top => panel.border_b_1(),
                Position::Left => panel.border_r_1(),
                Position::Right => panel.border_l_1(),
                Position::Bottom => return panel,
            };
            return panel.border_color(self.classic_panel_border());
        }
        let card = card.border_1().bg(self.color(background));
        if !self.compact_density() {
            return card.rounded(px(8.)).border_color(self.color(if part == Part::Panel { "surface.border" } else { self.theme.side_bar_card_border() }));
        }
        let stroke = if part == Part::Panel { "modernPanel.border" } else { self.theme.side_bar_card_border() };
        card.border_color(gpui::transparent_black()).child(self.compact_card_strokes(stroke, [false, true, true, self.part_at_left_edge(part)], true))
    }

    fn classic_panel_border(&self) -> Rgba {
        self.theme.color("panel.border").unwrap_or_else(|| self.foreground_or("contrastBorder"))
    }

    /// part.css and compositePart.ts `updateStyles`: the title has 8px side padding and its own optional
    /// bottom border, independent of the part's separator. Only the secondary side bar has a title background.
    fn classic_composite_title(&self, part: Part, title: Div) -> Div {
        let title = title.px(px(8.)).overflow_hidden();
        let title = if part == Part::AuxiliaryBar {
            title.when_some(self.theme.color("sideBarTitle.background"), |title, color| title.bg(color))
        } else if self.arrangement().panel == Position::Bottom && self.is_part_visible(Part::Editor) {
            title.border_t_1().border_color(self.classic_panel_border())
        } else {
            title
        };
        let border = self.theme.color(if part == Part::Panel { "panelTitle.border" } else { "sideBarTitle.border" });
        title.when_some(border, |title, color| title.child(div().absolute().left_0().right_0().bottom_0().h(px(1.)).bg(color)))
    }

    /// `.composite.title`: the tab strip's background with its bottom line, tabs on the left, then the active view's
    /// title actions, a separator (actionbar.css `.separator`) and the global actions on the right: three tab stops.
    fn pane_composite_title(&self, part: Part, tabs: Vec<AnyElement>, view_actions: Option<(&'static str, AnyElement)>, actions: Vec<GlobalAction>, drop_feedback: bool, cx: &mut Context<Self>) -> Div {
        let tabs_bar = title_bars(part)[0];
        let modern = self.modern_ui();
        let bar = self.composite_bar(part);
        // auxiliaryBarPart.css: `.composite-bar-container` and `.title-actions` share the room beside the global
        // actions; the panel's hugs its tabs.
        let grows = part == Part::AuxiliaryBar;
        let (view_actions, global_actions) = self.pane_composite_actions(part, true, view_actions, actions, cx);
        let view_actions = if grows { div().flex().flex_1().justify_end().child(view_actions) } else { view_actions.ml_auto() };
        let tab_bar = self.action_bar(tabs_bar, false, div().h(px(self.composite_title_height())).flex().when(grows, |bar| bar.flex_1()).children(tabs), cx);
        div()
            .relative()
            .h(px(self.composite_title_height()))
            .flex_none()
            .flex()
            .when(modern, |title| {
                // connectedPaneTabs.css: the title inherits the part's 8px radius inside its 1px border.
                let bottom_line = div().absolute().bottom_0().left_0().right_0().h(px(1.)).bg(self.connected_pane_tab_border(part));
                title.pr(px(4.)).bg(self.tab_strip_background()).when(!self.compact_density(), |title| title.rounded_t(px(8.))).child(bottom_line)
            })
            .when(!modern, |title| self.classic_composite_title(part, title))
            .when(drop_feedback, |title| title.bg(self.color("editorGroup.dropBackground")))
            .debug_selector(|| "pane-composite-title".into())
            .on_mouse_down(MouseButton::Right, cx.listener(move |workbench, event: &MouseDownEvent, window, cx| workbench.show_bar_context_menu(part, event.position, window, cx)))
            .child(size_tracker(bar.title_bounds.clone()))
            .child(self.with_bar_end_drop(tabs_bar, tab_bar, part, cx))
            .child(view_actions)
            .child(global_actions)
    }

    /// The active view's title actions with a separator (actionbar.css `.separator`) after them, and the part's
    /// global actions: siblings in the title, as `.title-actions` and `.global-actions` are.
    fn pane_composite_actions(&self, part: Part, has_tabs: bool, view_actions: Option<(&'static str, AnyElement)>, actions: Vec<GlobalAction>, cx: &mut Context<Self>) -> (Div, Div) {
        let global_bar = title_bars(part)[1];
        let foreground = self.color("icon.foreground");
        let bar = self.composite_bar(part);
        let modern = self.modern_ui();
        // The actions keep their width: the tab layout measures them, so they must not shrink for tabs that overflow.
        // paneCompositePart.css `.no-global-actions`: the separator ends the view's actions only while the part has its own.
        let separator = !actions.is_empty();
        let view_actions = div().relative().flex_none().h(px(self.composite_title_height())).flex().items_center().gap(px(4.)).child(size_tracker(bar.actions_bounds.clone())).when_some(view_actions, |bar, (view, view_actions)| {
            bar.when(!modern, |bar| bar.pr(px(4.)))
                .child(self.action_bar(view, false, div().flex().items_center().child(view_actions), cx))
                .when(separator, |bar| bar.child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(self.color("disabledForeground"))))
        });
        // paneCompositePart.css: a title containing the composite bar keeps 4px after every global action,
        // including the last one. Count it in the measured width that decides which tabs fit.
        let items = actions.into_iter().map(|(icon, title, command, toggled)| {
            let turns = if !modern && command == "workbench.action.toggleMaximizedPanel" { self.panel_title_icon_turns() } else { 0. };
            let action = self.turned_icon(icon, 22., 16., foreground, turns)
                .id(command)
                .debug_selector(move || command.to_owned())
                .rounded(px(4.))
                .cursor_pointer()
                .when(toggled, |action| action.bg(self.theme.color("actionBar.toggledBackground").unwrap_or_else(|| self.color("inputOption.activeBackground"))))
                .when(!modern, |action| action.hover(|action| action.bg(self.color("toolbar.hoverBackground"))))
                .child(self.action_hover(title, command, HoverOptions::managed()))
                .on_click(cx.listener(move |workbench, _, window, cx| {
                    workbench.execute_command(command, Vec::new(), window, cx);
                }));
            self.action_bar_item(global_bar, command, action, cx)
        });
        let items = div().flex().items_center().when(modern || has_tabs, |bar| bar.gap(px(4.))).children(items);
        let global_actions = div().relative().flex_none().h_full().flex().items_center()
            .when(!modern && has_tabs && separator, |bar| bar.pr(px(4.)))
            .child(size_tracker(bar.global_actions_bounds.clone()))
            .child(self.action_bar(global_bar, false, items, cx));
        // compositepart.css places this padding outside the measured toolbar.
        let view_actions = if modern { view_actions } else { div().flex().flex_none().pl(px(8.)).child(view_actions) };
        (view_actions, global_actions)
    }

    /// Keep the fractional width Chromium paints. GPUI rounds a text element's width up, which made the
    /// Problems tab with its badge 2px wider. Only the classic overflow calculation uses integer `clientWidth`.
    fn measure_tab_label(&self, view: &CompositeTab, window: &Window) -> MeasuredLabel {
        let metrics = LabelMetrics::new(self.modern_ui());
        let title = self.view_header_text(view.title, true);
        let title_width = text_width(&title, metrics.font, window);
        let badge = self.tab_status_badge(view).or_else(|| self.painted_tab_badge(view).map(|badge| BadgeContent::Text(badge.number.to_string())));
        let mut badge_text_width = 0.;
        let extra = match &badge {
            Some(BadgeContent::Text(text)) => {
                badge_text_width = text_width(text, 10., window);
                2. + badge_width(badge_text_width)
            }
            Some(_) => 18.,
            None => 0.,
        };
        MeasuredLabel { title: title.into(), text_width: title_width, badge, badge_text_width, width: 2. * metrics.padding + title_width + extra }
    }

    /// panelPart.ts and auxiliaryBarPart.ts `getCompositeBarOptions` give the two bars different badge colors.
    fn panel_label_badge(&self, part: Part, label: &MeasuredLabel) -> Option<Div> {
        let content = label.badge.as_ref()?;
        let panel = part == Part::Panel && !self.modern_ui();
        let background = self.color(if panel { "panelTitleBadge.background" } else { "activityBarBadge.background" });
        let foreground = self.foreground_or(if panel { "panelTitleBadge.foreground" } else { "activityBarBadge.foreground" });
        let badge = div().ml(px(2.)).flex_none().h(px(16.)).flex().items_center().rounded(px(8.)).bg(background).text_color(foreground);
        // paneCompositePart.css: a 16px circle for a glyph, or 3px 5px padding around a number.
        let glyph = match content {
            BadgeContent::Progress => super::activity::progress_badge_icon(foreground),
            BadgeContent::Icon(icon) => self.badge_icon(icon, 10., foreground),
            BadgeContent::Text(text) => {
                let width = badge_width(label.badge_text_width);
                return Some(badge.w(px(width)).pl(px((width - label.badge_text_width) / 2.)).text_size(px(10.)).whitespace_nowrap().child(text.clone()));
            }
        };
        Some(badge.debug_selector(|| "panel-tab-status-badge".into()).w(px(16.)).justify_center().child(glyph))
    }

    /// The checked label connects to the content only in the modern strip. The classic bar uses a line
    /// under the label and the part's foreground on hover or keyboard focus (panelpart.css, auxiliaryBarPart.css).
    fn panel_tab(&self, view: &CompositeTab, label: &MeasuredLabel, active: bool, first: bool, divider: bool, part: Part, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let modern = self.modern_ui();
        let metrics = LabelMetrics::new(modern);
        let background = if part == Part::AuxiliaryBar { "sideBar.background" } else { "panel.background" };
        let foreground = if active { self.foreground_or("panelTitle.activeForeground") } else { self.foreground_or("panelTitle.inactiveForeground") };
        let id = view.id;
        let hover_group = SharedString::from(format!("panel-tab-{id}"));
        let dragged = self.dragged_composite(id, label.title.clone(), None, foreground, self.color(background), false);
        let line = if modern && divider { self.theme.tab_divider() } else { None };
        div()
            .id(id)
            .role(gpui::Role::Tab)
            .aria_label(view.title)
            .aria_selected(active)
            .relative()
            .h_full()
            .flex_none()
            .w(px(label.width))
            .pl(px(metrics.padding))
            .flex()
            .items_center()
            .cursor_pointer()
            .text_color(foreground)
            .when(modern && active, |tab| tab.child(self.connected_pane_tab_fill(first, false, part)))
            .when(modern && !active, |tab| tab.hover(|tab| tab.text_color(self.foreground_or("modernTab.hoverForeground"))).child(self.inactive_pane_tab_hover(&hover_group, false)).group(hover_group.clone()))
            .when(!modern, |tab| {
                let hover = self.foreground_or(if part == Part::Panel { "panelTitle.activeForeground" } else { "sideBarTitle.foreground" });
                let focus = self.action_bar_focus(title_bars(part)[0], id, cx);
                tab.hover(|tab| tab.text_color(hover))
                    .focus(|tab| tab.text_color(hover))
                    .child(self.classic_composite_indicator(focus, active, None))
                    .when_some(self.theme.color("contrastActiveBorder"), |tab, border| {
                        let outline = div().absolute().left(px(9.)).w(px(label.text_width + 6.)).top(px(1.)).bottom(px(1.));
                        tab.group(hover_group.clone()).child(contrast_label_outline(outline, &hover_group, active, border))
                    })
            })
            // connectedPaneTabs.css `.tab-divider`: 1x16px between two inactive tabs, transparent without `tab.divider`.
            .when_some(line, |tab, color| {
                tab.child(div().debug_selector(|| "panel-tab-divider".into()).absolute().left_0().top(px((TITLE_HEIGHT - 16.) / 2.)).w(px(1.)).h(px(16.)).bg(color))
            })
            .child(div().flex_none().w(px(label.text_width)).whitespace_nowrap().text_size(px(metrics.font)).line_height(px(metrics.line_height)).child(label.title.clone()))
            .children(self.panel_label_badge(part, label))
            .child(self.panel_tab_hover(view, part, false, self.tab_badge(view), window))
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .on_click(cx.listener(move |workbench, _, window, cx| workbench.open_container_tab(id, window, cx)))
    }

    /// paneCompositePart.css `.active-item-indicator`: the label line is 4px up plus a 2px bottom inset.
    /// An icon shifts 1px down and the footer puts the line at the top. Resolve keyboard focus at paint
    /// time like action_bar.rs so arrows move the 2px line without rebuilding the part.
    fn classic_composite_indicator(&self, focus: gpui::FocusHandle, active: bool, icon: Option<bool>) -> impl IntoElement {
        let edge = self.theme.color(if icon.is_some() { "activityBarTop.activeBorder" } else { "panelTitle.activeBorder" }).filter(|_| active);
        let focused_edge = self.theme.color("focusBorder");
        gpui::canvas(|_, _, _| (), move |bounds, _, window, _| {
            let focused = focus.is_focused(window);
            let Some(color) = (if focused { focused_edge } else { edge }) else { return };
            let height = px(if focused { 2. } else { 1. });
            let (inset, y) = match icon {
                None => (px(10.), bounds.bottom() - px(6.) - height),
                Some(false) => (px(2.), bounds.bottom() - px(1.) - height),
                Some(true) => (px(2.), bounds.top() + px(3.)),
            };
            let width = bounds.size.width - inset * 2.;
            if width > px(0.) {
                window.paint_quad(gpui::fill(Bounds::new(gpui::point(bounds.left() + inset, y), gpui::size(width, height)), color));
            }
        }).absolute().inset_0()
    }

    pub(super) fn connected_pane_tab_border(&self, part: Part) -> Rgba {
        self.theme.connected_pane_tab_border(part == Part::Panel).unwrap_or(gpui::transparent_black().into())
    }

    /// modernUI tabs.css: a hovered inactive tab's `.active-item-indicator`, 24px high and inset 2px at the sides, in
    /// modernTab.hoverBackground; a dashed contrastActiveBorder outline in high contrast. An icon tab's is 24px square
    /// and centered (connectedPaneTabs.css).
    pub(super) fn inactive_pane_tab_hover(&self, group: &SharedString, icon: bool) -> Div {
        let indicator = div().absolute().top(px((TITLE_HEIGHT - 24.) / 2.)).h(px(24.)).rounded(px(4.));
        let indicator = if icon { indicator.left(px((ICON_TAB_WIDTH - 24.) / 2.)).w(px(24.)) } else { indicator.left(px(2.)).right(px(2.)) };
        if self.theme.kind.is_high_contrast() {
            let border = self.color("contrastActiveBorder");
            return indicator.border_1().border_dashed().border_color(gpui::transparent_black()).group_hover(group.clone(), move |indicator| indicator.border_color(border));
        }
        let background = self.color("modernTab.hoverBackground");
        indicator.group_hover(group.clone(), move |indicator| indicator.bg(background))
    }

    /// connectedPaneTabs.css: the checked tab's `.active-item-indicator` from `top: -strokeWidth` with its
    /// `.tab-connected-edge` and the 7px shoulders curving into the strip's bottom line. The first tab meets the part's
    /// corner: no left edge or shoulder, its outer left corner square in compact density. A footer's tab opens upward
    /// (`.footer`, `scaleY(-1)`).
    pub(super) fn connected_pane_tab_fill(&self, first: bool, footer: bool, part: Part) -> Div {
        let surface = self.color(if part == Part::Panel { "panel.background" } else { "sideBar.background" });
        let border = self.connected_pane_tab_border(part);
        let radius = px(7.);
        let fill = div().absolute().left_0().right_0().bg(surface).border_r_1().border_color(border).when(!first, |fill| fill.border_l_1());
        let round_left = !(first && self.compact_density());
        let fill = match footer {
            false => fill.top(px(-1.)).bottom_0().border_t_1().rounded_tr(radius).when(round_left, |fill| fill.rounded_tl(radius)),
            true => fill.top_0().bottom(px(-1.)).border_b_1().rounded_br(radius).when(round_left, |fill| fill.rounded_bl(radius)),
        };
        let shoulder = |piece: Div| match footer {
            false => piece.absolute().bottom_0().size(radius).bg(surface),
            true => piece.absolute().top_0().size(radius).bg(surface),
        };
        let strip_corner = || match footer {
            false => div().size_full().bg(self.tab_strip_background()).border_b_1().border_color(border),
            true => div().size_full().bg(self.tab_strip_background()).border_t_1().border_color(border),
        };
        let left_corner = if footer { strip_corner().border_r_1().rounded_tr(radius) } else { strip_corner().border_r_1().rounded_br(radius) };
        let right_corner = if footer { strip_corner().border_l_1().rounded_tl(radius) } else { strip_corner().border_l_1().rounded_bl(radius) };
        div()
            .absolute()
            .inset_0()
            .child(fill.debug_selector(|| "active-composite-tab".into()))
            .when(!first, |tab| tab.child(shoulder(div().left(-radius)).child(left_corner)))
            .child(shoulder(div().right(-radius)).child(right_corner))
    }

    /// compositeBarActions.ts `computeTitle`: the name and the keybinding of the open command of the container's
    /// first view that has one (viewContainerModel.ts `keybindingId`), above a footer or bottom panel, else below.
    fn panel_tab_hover(&self, tab: &CompositeTab, part: Part, footer: bool, badge: Option<NumberBadge>, window: &Window) -> impl IntoElement {
        let above = footer || (part == Part::Panel && self.arrangement().panel == Position::Bottom && !self.is_panel_maximized());
        let position = if above { HoverPosition::Above } else { HoverPosition::Below };
        let command = match tab.view {
            super::problems_view::MARKERS_VIEW_ID => Some("workbench.actions.view.problems"),
            super::output_view::OUTPUT_VIEW_ID => Some("workbench.action.output.toggleOutput"),
            "workbench.panel.repl.view" => Some("workbench.debug.action.toggleRepl"),
            "terminal" => Some("workbench.action.terminal.toggleTerminal"),
            _ => None,
        };
        // compositeBarActions.ts `computeTitle`: the name with its keybinding, then " - " and the badge's description.
        let content = match (command, badge) {
            (Some(command), None) => HoverContent::Action { title: tab.title, command },
            (None, None) => HoverContent::Text(tab.title.to_string()),
            (command, Some(badge)) => {
                let title = command.map_or(tab.title.to_string(), |command| self.keybindings.resolver.append_keybinding(tab.title, command, &self.key_context(window)));
                HoverContent::Text(format!("{title} - {}", badge.description))
            }
        };
        self.hover_target(SharedString::from(format!("composite-tab-hover-{}", tab.id)), content, HoverOptions::composite_bar(position))
    }

    /// paneCompositePart.ts `layoutCompositeBar`: a header or footer has 8px padding and reserves a 1px
    /// side bar border even if the theme omits it. The measured classic strip already excludes a painted border.
    pub(super) fn fitting_icon_tabs(&self, ids: impl Iterator<Item = &'static str>, active: Option<&'static str>, strip_width: Pixels) -> Vec<&'static str> {
        if strip_width <= px(0.) {
            return ids.collect();
        }
        let width = self.composite_icon_width();
        let tabs: Vec<_> = ids.map(|id| (id, width)).collect();
        let remaining_border = if self.modern_ui() || self.classic_side_bar_border().is_none() { 1. } else { 0. };
        let limit = f32::from(strip_width) - 8. - remaining_border;
        fitting_tabs(&tabs, active, limit.max(MIN_COMPOSITE_BAR_WIDTH), 30.)
    }

    /// compositeBar.ts `updateCompositeSwitcher`: the tabs that fit before the title actions (the active one kept,
    /// room made for the overflow action), on the sizes painted last frame; every tab before the first paint. The tabs
    /// are laid out again when the title's width, the tabs or the active view change, and when the title actions grow
    /// (a started terminal's actions); not when they shrink, as the reference (View as Table drops Collapse All without
    /// bringing Terminal back).
    fn tabs_that_fit(&self, part: Part, active: Option<&'static str>, tabs: Vec<(&'static str, f32)>) -> Vec<&'static str> {
        let bar = self.composite_bar(part);
        let modern = self.modern_ui();
        // panelPart.ts `layout` adjusts the content width only for a right panel. The secondary side bar
        // reserves 1px for its border even in a theme that defines none.
        let mut title = if modern { bar.title_bounds.get().size.width } else { bar.content_bounds.get().size.width };
        if !modern && part == Part::AuxiliaryBar && self.classic_side_bar_border().is_none() {
            title -= px(1.);
        }
        if title <= px(0.) {
            return tabs.into_iter().map(|(id, _)| id).collect();
        }
        // paneCompositePart.ts `layoutCompositeBar`: 16px title padding, the toolbars and their 8px padding. The filter
        // box counts at its 200px resting width: the reference lays the tabs out on resize, not when the box grows on focus.
        let filter = f32::from(bar.filter_bounds.replace(Bounds::default()).size.width);
        let filter_basis = if filter > 0. { FILTER_MAX_WIDTH } else { 0. };
        let other_actions = f32::from(bar.actions_bounds.get().size.width + bar.global_actions_bounds.get().size.width) - filter;
        let key = TabLayoutKey { title, tabs, active, filter: filter > 0., modern };
        let cached = bar.tab_layout.borrow().as_ref().filter(|(cached, actions, _)| *cached == key && other_actions <= *actions + 0.5).map(|(_, _, shown)| shown.clone());
        // The first frames paint the actions before they are measured, and a newly active view's actions a frame later.
        let keep = cached.is_none() && other_actions > 0. && bar.actions_view.get() == active.map(|id| (id, modern));
        let shown = cached.unwrap_or_else(|| {
            let limit = f32::from(title) - 16. - (other_actions + filter_basis) - 8.;
            fitting_tabs(&key.tabs, active, limit.max(MIN_COMPOSITE_BAR_WIDTH), overflow_action_size(part))
        });
        let tabs_width: f32 = key.tabs.iter().filter(|(id, _)| shown.contains(id)).map(|(_, width)| width).sum();
        bar.filter_room.set(filter_room(f32::from(title), tabs_width, shown.len() < key.tabs.len(), other_actions, modern));
        if keep {
            *bar.tab_layout.borrow_mut() = Some((key, other_actions, shown.clone()));
        }
        shown
    }

    /// viewPane.ts `FilterViewPane.shouldShowFilterInHeader`: the filter leaves the title for the top of the view
    /// when the view is narrower than 600px and taller than 100px; before the first paint it is in the title.
    pub(super) fn view_filter_in_header(&self, container: &str) -> bool {
        let size = self.filter_view_size(container);
        !(size.width < px(600.) && size.height > px(100.))
    }

    /// viewFilter.ts `layout`: below 400px of view width the filter is `.small` and hides its badge.
    pub(super) fn view_filter_small(&self, container: &str) -> bool {
        let width = self.filter_view_size(container).width;
        width > px(0.) && width < px(400.)
    }

    /// The size of the panel container's view: the part's content, or its pane's share of it when the view lies
    /// among other views of a panel container.
    fn filter_view_size(&self, container: &str) -> gpui::Size<Pixels> {
        let mut size = self.composite_bar(self.container_location(container)).content_bounds.get().size;
        let Some(view) = self.panel.views.iter().find(|view| view.id == container).map(|view| view.view_id) else { return size };
        let Some(holder) = self.movable_view(view).map(|movable| self.view_container(&movable)) else { return size };
        let when_context = self.view_when_context();
        if self.views_in(holder).iter().filter(|view| self.movable_view_shown(view, &when_context)).count() < 2 {
            return size;
        }
        let Some(panes) = self.generated_panes.get(holder).and_then(|panes| panes.view.as_ref()) else { return size };
        let Some(index) = panes.ids().iter().position(|id| *id == view) else { return size };
        let pane = panes.sizes()[index];
        // paneview.ts `Pane.layout` subtracts the header from the height in either orientation.
        if panes.is_horizontal() {
            size.width = px(pane);
        } else {
            size.height = px(pane);
        }
        size.height -= px(panes.header_size());
        size
    }

    /// views.css `.viewpane-filter-container` in a panel title: 200px, and while focused up to 400px of the room the
    /// tabs leave.
    pub(super) fn panel_filter_width(&self, container: &str, focused: bool) -> f32 {
        match focused {
            true => self.composite_bar(self.container_location(container)).filter_room.get().clamp(FILTER_MIN_WIDTH, 400.),
            false => FILTER_MAX_WIDTH,
        }
    }

    /// Measures a view's filter box in the title for the tab layout.
    pub(super) fn panel_filter_tracker(&self, container: &str) -> impl IntoElement {
        super::output_view::bounds_tracker(self.composite_bar(self.container_location(container)).filter_bounds.clone())
    }

    /// paneCompositePart.css `.action-label.codicon-more` is a 20px label in a 26px item. The modern strip
    /// gives it a 24px hover target in a 28px item (modernUI/activityBar.css).
    pub(super) fn composite_overflow_item(&self, part: Part, icon_bar: Option<bool>, cx: &gpui::App) -> Stateful<Div> {
        let modern = self.modern_ui();
        let hover_group = SharedString::from("composite-overflow");
        let item = div()
            .id(OVERFLOW_ITEM)
            .role(gpui::Role::Button)
            .aria_label(crate::nls::localize_key(Some("vs/workbench/browser/parts/compositeBarActions#additionalViews"), "Additional Views").into_owned())
            .relative()
            .h(px(self.composite_title_height()))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .group(hover_group.clone());
        if modern {
            return item.w(px(OVERFLOW_ITEM_WIDTH))
                .child(self.inactive_pane_tab_hover(&hover_group, false))
                .child(self.icon("ellipsis", 24., 16., self.color("icon.foreground")));
        }
        let bar = if part == Part::SideBar { super::side_bar::COMPACT_ACTIVITY_BAR } else { title_bars(part)[0] };
        let focus = self.action_bar_focus(bar, OVERFLOW_ITEM, cx);
        let foreground = self.foreground_or(if part == Part::Panel { "foreground" } else { "sideBar.foreground" });
        let hover = self.color("toolbar.hoverBackground");
        item.w(px(CLASSIC_ICON_TAB_WIDTH))
            .child(self.icon("ellipsis", 20., 16., foreground).rounded(px(4.)).group_hover(hover_group, move |label| label.bg(hover)))
            .child(self.classic_composite_indicator(focus, false, Some(icon_bar.unwrap_or(false))))
    }

    /// compositeBarActions.ts `CompositeOverflowActivityActionViewItem`: the "..." item listing the tabs that do not fit.
    fn panel_overflow_action(&self, part: Part, icon_bar: Option<bool>, actions: Vec<MenuAction>, keybinding_commands: std::collections::HashMap<String, String>, cx: &mut Context<Self>) -> Stateful<Div> {
        let bounds = self.composite_bar(part).overflow_bounds.clone();
        self.composite_overflow_item(part, icon_bar, cx)
            .child(self.action_hover("Additional Views", OVERFLOW_ITEM, HoverOptions::instant()))
            .child(super::output_view::bounds_tracker(bounds.clone()))
            .on_mouse_down(MouseButton::Left, cx.listener({
                let (actions, keybinding_commands, bounds) = (actions.clone(), keybinding_commands.clone(), bounds.clone());
                move |workbench, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let context = workbench.key_context(window);
                    workbench.show_context_menu_with_keybindings(actions.clone(), &keybinding_commands, &context, bounds.get(), Vec::new(), window, cx);
                }
            }))
            // Enter and Space on the focused item: gpui's keyboard click.
            .on_click(cx.listener(move |workbench, event: &gpui::ClickEvent, window, cx| {
                if event.is_keyboard() {
                    let context = workbench.key_context(window);
                    workbench.show_context_menu_with_keybindings(actions.clone(), &keybinding_commands, &context, bounds.get(), Vec::new(), window, cx);
                }
            }))
    }

    /// paneCompositePart.ts `.empty-pane-message-area`, in `editorGroup.dropBackground` while a tab is dragged over the part.
    fn empty_pane_message(&self, drop_feedback: bool) -> Div {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .text_color(self.foreground_or("foreground"))
            .when(drop_feedback, |message| message.bg(self.color("editorGroup.dropBackground")))
            .child(crate::nls::localize_key(Some("vs/workbench/browser/parts/paneCompositePart#pane.emptyMessage"), "Drag a view here to display.").into_owned())
    }
}

/// A container's tab: its id, title and the view whose name and badge it shows.
pub(super) struct CompositeTab {
    pub id: &'static str,
    pub title: &'static str,
    pub view: &'static str,
}

impl Workbench {
    /// The activity count of the tab's view (`IActivity.badge`).
    fn tab_badge(&self, tab: &CompositeTab) -> Option<NumberBadge> {
        if let Some(view) = self.panel.views.iter().find(|view| view.view_id == tab.view) {
            return (view.badge)(self).filter(|badge| badge.number > 0);
        }
        // The side bar's Extensions and Testing moved here keep their number badges.
        match tab.id {
            super::extensions_view::VIEWLET_ID => self.extensions_badge().map(|(number, description)| NumberBadge { number, description }),
            super::view_locations::TESTING_CONTAINER => match self.testing_badge() {
                Some(super::activity::Badge::Number(number)) => Some(NumberBadge { number: number as usize, description: self.testing_badge_description(number) }),
                _ => None,
            },
            _ => None,
        }
    }

    /// compositeBarActions.ts `getVisibleBadges`: the container's progress badge, else its first icon badge, over its
    /// number badges.
    fn tab_status_badge(&self, tab: &CompositeTab) -> Option<BadgeContent> {
        let mut badges = self.container_badges(tab.id);
        if tab.id == super::view_locations::TESTING_CONTAINER {
            badges.extend(self.testing_badge());
        }
        visible_badge(&badges).filter(|content| !matches!(content, BadgeContent::Text(_)) && self.badges_enabled(tab.id))
    }

    /// compositeBarActions.ts `updateActivity`: the badge shows while the container's badges are enabled.
    fn painted_tab_badge(&self, tab: &CompositeTab) -> Option<NumberBadge> {
        self.tab_badge(tab).filter(|_| self.badges_enabled(tab.id))
    }
}

/// compositeBarActions.ts `getActions`: a tab's name with its number badge, "{0} ({1})".
fn panel_tab_label(view: &CompositeTab, workbench: &Workbench) -> String {
    match workbench.tab_badge(view) {
        Some(badge) => crate::nls::localize_args("vs/workbench/browser/parts/compositeBarActions#numberBadge", "{0} ({1})", &[view.title, &badge.number.to_string()]),
        None => view.title.to_string(),
    }
}

/// paneCompositePart.css: an active label gets a solid high contrast outline, an inactive hovered one a
/// dashed outline. The separate active indicator below or above it continues to show keyboard focus.
fn contrast_label_outline(outline: Div, group: &SharedString, active: bool, border: Rgba) -> Div {
    let outline = outline.border_1();
    if active {
        outline.border_color(border)
    } else {
        outline.border_dashed().border_color(gpui::transparent_black()).group_hover(group.clone(), move |outline| outline.border_color(border))
    }
}

/// `.badge-content`: `min-width: 16px` around the text and its 5px side padding.
fn badge_width(text_width: f32) -> f32 {
    (text_width + 10.).max(16.)
}

/// panelPart.ts and auxiliaryBarPart.ts `overflowActionSize` with the composite bar in the title.
fn overflow_action_size(part: Part) -> f32 {
    match part {
        Part::AuxiliaryBar => 40.,
        _ => 44.,
    }
}

pub(super) fn text_width(text: &str, size: f32, window: &Window) -> f32 {
    let run = TextRun { len: text.len(), font: window.text_style().font(), color: gpui::black(), background_color: None, underline: None, strikethrough: None };
    f32::from(window.text_system().shape_line(text.to_string().into(), px(size), &[run], None).width)
}

/// compositeBar.ts `updateCompositeSwitcher` on `(id, width)` tabs in order.
pub(super) fn fitting_tabs(tabs: &[(&'static str, f32)], active: Option<&'static str>, limit: f32, overflow_action_size: f32) -> Vec<&'static str> {
    let width = |id: &str| tabs.iter().find(|(tab, _)| *tab == id).map_or(0., |(_, width)| *width);
    let mut size = 0.;
    let mut shown = Vec::new();
    for (id, width) in tabs {
        if size + width > limit {
            break;
        }
        size += width;
        shown.push(*id);
    }
    if let Some(active) = active.filter(|active| tabs.iter().any(|(id, _)| id == active) && !shown.contains(active)) {
        size += width(active);
        shown.push(active);
    }
    while size > limit && !shown.is_empty() {
        let removed = if shown.len() > 1 { shown.remove(shown.len() - 2) } else { shown.pop().unwrap() };
        size -= width(removed);
    }
    if tabs.len() > shown.len() {
        size += overflow_action_size;
    }
    while size > limit && !shown.is_empty() {
        let removed = if shown.len() > 1 && shown.last().copied() == active { shown.remove(shown.len() - 2) } else { shown.pop().unwrap() };
        size -= width(removed);
    }
    shown
}

/// Records the painted bounds and draws again when the size changed, so a layout reading them catches up at once.
pub(super) fn size_tracker(bounds: Rc<Cell<Bounds<Pixels>>>) -> impl IntoElement {
    gpui::canvas(
        move |painted, window, cx| {
            if bounds.get().size != painted.size {
                super::part_view::redraw_after_frame(window, cx);
            }
            bounds.set(painted);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

/// The room of a focused filter box (`.grow`) after the shown tabs, the actual "..." item, the actions
/// and the title and toolbar padding (part.css, compositepart.css and modernUI/padding.css).
fn filter_room(title: f32, tabs: f32, overflow: bool, other_actions: f32, modern: bool) -> f32 {
    let overflow_width = if !overflow { 0. } else if modern { OVERFLOW_ITEM_WIDTH } else { CLASSIC_ICON_TAB_WIDTH };
    let padding = if modern { 8. } else { 24. };
    title - tabs - overflow_width - other_actions - padding
}

/// viewDescriptorService.ts `getDefaultViewContainer`: the container registered `isDefault` in the part, the Explorer
/// (explorerViewlet.ts) and Terminal (terminal.contribution.ts); the secondary side bar's, Chat, is not ported.
pub(super) fn default_view_container(part: Part) -> Option<&'static str> {
    match part {
        Part::SideBar => Some(super::view_locations::EXPLORER_CONTAINER),
        Part::Panel => Some(super::terminal_view::TERMINAL_VIEW_ID),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focused_filter_takes_the_room_the_tabs_leave() {
        // The reference at 1024x768: a 710px title, Problems, Output and Debug Console, the "..." item, the filter's
        // 4px margin, two actions, the separator and the global actions (port/results/workbench/problems.md).
        assert_eq!(filter_room(710., 306., true, 113., true), 255.);
        assert_eq!(filter_room(710., 306., true, 113., false), 241.);
    }

    const TABS: [(&str, f32); 4] = [("problems", 100.), ("output", 80.), ("debug", 120.), ("terminal", 90.)];

    #[test]
    fn every_tab_shows_when_they_fit() {
        assert_eq!(fitting_tabs(&TABS, Some("problems"), 390., 44.), ["problems", "output", "debug", "terminal"]);
    }

    #[test]
    fn the_tail_overflows_with_room_for_the_overflow_action() {
        // 300 fits three tabs, the overflow action's 44px pushes the third out.
        assert_eq!(fitting_tabs(&TABS, Some("problems"), 300., 44.), ["problems", "output"]);
    }

    #[test]
    fn the_active_tab_stays_and_the_one_before_it_goes() {
        assert_eq!(fitting_tabs(&TABS, Some("terminal"), 300., 44.), ["problems", "terminal"]);
    }

    /// extensionsViewlet.ts and testingExplorerView.ts badge their container wherever it is: moved to the panel, the
    /// Extensions and Testing tabs show the counts the activity bar items showed.
    #[gpui::test]
    fn moved_extensions_and_testing_tabs_keep_their_badges(cx: &mut gpui::TestAppContext) {
        use crate::testing::{ResultState, TestResult};
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "panel-moved-badges", "");
        workbench.update_in(cx, |workbench, window, cx| {
            let location = std::path::PathBuf::from("/pub.a");
            workbench.extensions_viewlet.installed = vec![exthost::scan::ScannedExtension { id: "pub.a".into(), location, description: json!({ "name": "a", "isBuiltin": false }).into() }];
            let mut result = TestResult::new("r1".into(), json!({}));
            result.add_task(&json!({ "id": "t", "name": "task", "ctrlId": "c" }));
            for id in ["a", "b"] {
                result.add_chain(&[json!({ "extId": id, "label": id })]);
                result.update_state(id, "t", ResultState::Failed, None);
            }
            result.mark_complete(1);
            workbench.testing.results.insert(0, result);
            workbench.testing.controllers.insert("port".into(), crate::workbench::testing_service::Controller { label: "Port".into(), capabilities: 0 });
            workbench.move_view_container(crate::workbench::extensions_view::VIEWLET_ID, Part::Panel, window, cx);
            workbench.move_view_container(crate::workbench::view_locations::TESTING_CONTAINER, Part::Panel, window, cx);
        });
        cx.run_until_parked();
        let labels = workbench.read_with(cx, |workbench, _| workbench.part_tabs(Part::Panel).iter().map(|tab| panel_tab_label(tab, workbench)).collect::<Vec<_>>());
        assert!(labels.contains(&"Extensions (1)".to_owned()) && labels.contains(&"Testing (2)".to_owned()), "{labels:?}");
        let descriptions = workbench.read_with(cx, |workbench, _| workbench.part_tabs(Part::Panel).iter().filter_map(|tab| workbench.tab_badge(tab)).map(|badge| badge.description).collect::<Vec<_>>());
        assert!(descriptions.contains(&"2 failed tests".to_owned()), "{descriptions:?}");
    }

    /// connectedPaneTabs.css `.title:first-child { border-top-left-radius: inherit }`: the title rounds its top corners
    /// at the part's 8px; square, it filled the card's corners outside the border (port/results/appearance/corners.md panel-tl).
    #[gpui::test]
    fn the_title_inherits_the_cards_radius(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "panel-title-corners", "");
        workbench.update(cx, |workbench, cx| {
            for part in [Part::Panel, Part::AuxiliaryBar] {
                let mut title = workbench.pane_composite_title(part, Vec::new(), None, Vec::new(), false, cx);
                let radii = &title.style().corner_radii;
                assert_eq!((radii.top_left, radii.top_right), (Some(px(8.).into()), Some(px(8.).into())));
            }
        });
    }

    /// paneCompositePart.css uses a 1px active line and a 2px focus line in place of the connected fill.
    /// Switching the mode at the same window size must remeasure the title and its label.
    #[gpui::test]
    fn modern_ui_off_replaces_connected_panel_tabs_with_underlined_labels(cx: &mut gpui::TestAppContext) {
        use crate::workbench::problems_view::MARKERS_CONTAINER_ID;
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "classic-panel-tabs", "");
        workbench.update(cx, |workbench, cx| workbench.open_panel_view(MARKERS_CONTAINER_ID, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("active-composite-tab").is_some());
        workbench.update(cx, |workbench, cx| {
            workbench.update_setting("workbench.experimental.modernUI", json!(false));
            cx.notify();
        });
        cx.update(|window, cx| drop(window.draw(cx)));
        cx.update(|window, cx| drop(window.draw(cx)));
        let title = cx.debug_bounds("pane-composite-title").unwrap();
        assert_eq!(title.size.height, px(35.));
        assert!(cx.debug_bounds("active-composite-tab").is_none());
        let scale = workbench.update_in(cx, |workbench, window, _| {
            let tabs = workbench.part_tabs(Part::Panel);
            let problems = tabs.iter().find(|tab| tab.id == MARKERS_CONTAINER_ID).unwrap();
            let label = workbench.measure_tab_label(problems, window);
            assert_eq!(label.title, SharedString::from(problems.title.to_uppercase()));
            assert_eq!(label.width, label.text_width + 24.);
            window.scale_factor()
        });
        for (focused, color, height) in [(false, "panelTitle.activeBorder", 1.), (true, "focusBorder", 2.)] {
            if focused {
                workbench.update_in(cx, |workbench, window, cx| {
                    window.focus(&workbench.action_bar_focus(PANEL_TITLE_BARS[0], MARKERS_CONTAINER_ID, cx), cx);
                    cx.notify();
                });
                cx.update(|window, cx| drop(window.draw(cx)));
            }
            let (item, color) = workbench.read_with(cx, |workbench, cx| {
                (workbench.drawn_action_bar_item_bounds(PANEL_TITLE_BARS[0], MARKERS_CONTAINER_ID, cx), workbench.theme.color(color).unwrap())
            });
            let sample = gpui::point(item.center().x, item.bottom() - px(6. + height / 2.)).scale(scale);
            let width = f32::from(item.size.width - px(20.)) * scale;
            let drawn = cx.read_rendered_frame(|scene, _| scene.quads.iter().any(|quad| {
                quad.bounds.contains(&sample) && quad.background.as_solid() == Some(color.into())
                    && (quad.bounds.size.width.0 - width).abs() < 1.
                    && quad.bounds.size.height.0 == height * scale
            }));
            assert!(drawn, "expected a {height}px line inside {item:?}");
        }
    }

    /// panelpart.css draws one separator with the editor, on the title for a bottom panel, and none when
    /// maximized. Each part keeps square corners even with a theme that defines the modern surface colors.
    #[gpui::test]
    fn modern_ui_off_moves_the_panel_separator_with_the_editor(cx: &mut gpui::TestAppContext) {
        let (workbench, cx, ..) = crate::workbench::goto_symbol::tests::open(cx, "classic-panel-edges", "");
        workbench.update(cx, |workbench, cx| {
            workbench.update_setting("workbench.experimental.modernUI", json!(false));
            cx.notify();
        });
        cx.update(|window, cx| drop(window.draw(cx)));
        workbench.update(cx, |workbench, cx| {
            workbench.theme.set_customizations(&json!({"panel.border": "#b33f55", "surface.border": "#112233"}), &json!({}));
            assert_eq!(workbench.classic_panel_border(), gpui::rgb(0xb33f55));
            for position in [Position::Bottom, Position::Top, Position::Left, Position::Right] {
                workbench.set_panel_position(position, cx);
                for maximized in [false, true] {
                    if maximized {
                        workbench.toggle_maximized_panel(cx);
                    }
                    let mut panel = workbench.pane_composite_card(Part::Panel, "panel.background");
                    let mut title = workbench.pane_composite_title(Part::Panel, Vec::new(), None, Vec::new(), false, cx);
                    let edge = |when| (!maximized && position == when).then(|| gpui::AbsoluteLength::from(px(1.)));
                    let widths = &panel.style().border_widths;
                    assert_eq!((widths.top, widths.right, widths.bottom, widths.left), (None, edge(Position::Left), edge(Position::Top), edge(Position::Right)));
                    assert_eq!(title.style().border_widths.top, edge(Position::Bottom));
                    assert!(panel.style().corner_radii.top_left.is_none());
                    assert!(title.style().corner_radii.top_left.is_none());
                }
                workbench.toggle_maximized_panel(cx);
            }
        });
    }
}
