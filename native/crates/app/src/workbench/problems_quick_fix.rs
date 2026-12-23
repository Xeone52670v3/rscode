//! markersViewActions.ts `QuickFixAction` with markersTreeViewer.ts `MarkersViewModel` and `MarkerViewModel`: a marker
//! row hovered for 300 ms, or selected, asks once for the quick fixes of its range and keeps them while its markers
//! stand; with fixes, the row shows the light bulb in place of the severity icon, and a click lists their titles.
//! Running one opens the marker's file and applies the fix.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{AnyWindowHandle, Bounds, Context, Pixels, Point, Task, Window};
use serde_json::json;

use super::Workbench;
use super::code_actions::CodeActionSet;
use super::problems_view::Row;
use crate::commands::Outcome;
use crate::markers::Marker;
use crate::menus::MenuAction;

/// `MarkersViewModel.hoverDelayer`.
const HOVER_DELAY: Duration = Duration::from_millis(300);
/// Maximum time a Problems context menu waits for in-flight quick fixes before falling back to Copy actions.
pub(super) const DEFERRED_MENU_TIMEOUT: Duration = Duration::from_millis(250);

/// A Problems context menu deferred until its marker's in-flight quick-fix request completes, so the menu opens once
/// with the full action list instead of shifting items under an already displayed menu.
pub(super) struct DeferredProblemsMenu {
    pub(super) token: usize,
    pub(super) menus_shown: usize,
    pub(super) row: Row,
    pub(super) marker: Arc<Marker>,
    pub(super) copy_markers: Vec<Arc<Marker>>,
    pub(super) position: Point<Pixels>,
    pub(super) window: AnyWindowHandle,
}

#[derive(Default)]
pub(super) struct ProblemsQuickFixes {
    /// `markersViewStates`: the markers asked for their fixes, by identity, as upstream keys them by `Marker.id`.
    markers: Vec<MarkerFixes>,
    /// `hoveredMarker` and its `hoverDelayer`.
    hovered: Option<Arc<Marker>>,
    hover: Option<Task<()>>,
    /// The marker whose fixes the menu lists.
    menu: Option<Arc<Marker>>,
    /// A Problems context menu waiting for its marker's quick-fix request to settle before opening.
    pub(super) deferred_menu: Option<DeferredProblemsMenu>,
    pub(super) deferred_menu_timer: Option<Task<()>>,
    pub(super) deferred_menu_token: usize,
    /// The `problems.quickFix.<index>` commands registered so far.
    commands: usize,
}

/// `MarkerViewModel`: `request` is its `codeActionsPromise`, asked once; `set` holds the fixes it found, if any.
struct MarkerFixes {
    marker: Arc<Marker>,
    request: Option<Task<()>>,
    settled: bool,
    set: Option<Rc<CodeActionSet>>,
}

impl Workbench {
    /// `onMarkerMouseHover`: the marker the pointer is over gets its fixes after the delay, which a newer hover restarts.
    pub(super) fn problems_marker_hovered(&mut self, marker: &Arc<Marker>, cx: &mut Context<Self>) {
        self.problems_quick_fixes.hovered = Some(marker.clone());
        self.problems_quick_fixes.hover = Some(cx.spawn(async move |workbench, cx| {
            cx.background_executor().timer(HOVER_DELAY).await;
            let _ = workbench.update(cx, |workbench, cx| {
                if let Some(hovered) = workbench.problems_quick_fixes.hovered.clone() {
                    workbench.show_problems_light_bulb(&hovered, cx);
                }
            });
        }));
    }

    /// `onMarkerMouseLeave`.
    pub(super) fn problems_marker_left(&mut self, marker: &Arc<Marker>) {
        if self.problems_quick_fixes.hovered.as_ref().is_some_and(|hovered| Arc::ptr_eq(hovered, marker)) {
            self.problems_quick_fixes.hovered = None;
        }
    }

    /// `MarkerViewModel.showLightBulb`: asks for the marker's fixes unless it did; without a model of the marker's file
    /// it waits for one (`getModel(waitForModel)`).
    pub(super) fn show_problems_light_bulb(&mut self, marker: &Arc<Marker>, cx: &mut Context<Self>) {
        let fixes = &mut self.problems_quick_fixes.markers;
        if !fixes.iter().any(|fixes| Arc::ptr_eq(&fixes.marker, marker)) {
            fixes.push(MarkerFixes { marker: marker.clone(), request: None, settled: false, set: None });
        }
        self.request_problems_quick_fixes(marker, cx);
    }

    /// A marker waiting for its model gets its fixes once its model opens.
    pub(super) fn problems_quick_fix_model_opened(&mut self, cx: &mut Context<Self>) {
        let waiting: Vec<Arc<Marker>> = self.problems_quick_fixes.markers.iter().filter(|fixes| fixes.request.is_none()).map(|fixes| fixes.marker.clone()).collect();
        for marker in waiting {
            self.request_problems_quick_fixes(&marker, cx);
        }
    }

    /// markersView.ts `onDidChangeModel`: the markers of a changed resource are new ones, without fixes.
    pub(super) fn problems_quick_fix_markers_changed(&mut self, resources: &[String]) {
        let fixes = &mut self.problems_quick_fixes;
        let (dropped, kept): (Vec<MarkerFixes>, Vec<MarkerFixes>) = std::mem::take(&mut fixes.markers).into_iter().partition(|fixes| resources.contains(&fixes.marker.resource));
        fixes.markers = kept;
        if fixes.hovered.as_ref().is_some_and(|hovered| resources.contains(&hovered.resource)) {
            fixes.hovered = None;
        }
        if fixes.deferred_menu.as_ref().is_some_and(|deferred| resources.contains(&deferred.marker.resource)) {
            fixes.deferred_menu = None;
            fixes.deferred_menu_timer = None;
        }
        for set in dropped.into_iter().filter_map(|fixes| fixes.set) {
            self.release_code_action_set(set);
        }
    }

    fn request_problems_quick_fixes(&mut self, marker: &Arc<Marker>, cx: &mut Context<Self>) {
        let Some(index) = self.problems_quick_fixes.markers.iter().position(|fixes| Arc::ptr_eq(&fixes.marker, marker) && fixes.request.is_none()) else { return };
        let Some(editor) = self.editors.all_editors().find(|editor| editor.document().uri_string() == marker.resource) else { return };
        let request = self.request_marker_quick_fixes(editor, marker);
        let marker = marker.clone();
        self.problems_quick_fixes.markers[index].request = Some(cx.spawn(async move |workbench, cx| {
            let set = request.await;
            let deferred = workbench
                .update(cx, |workbench, cx| {
                    let fixes = workbench.problems_quick_fixes.markers.iter_mut().find(|fixes| Arc::ptr_eq(&fixes.marker, &marker));
                    match fixes {
                        Some(fixes) => {
                            fixes.settled = true;
                            if !set.valid.is_empty() {
                                fixes.set = Some(Rc::new(set));
                            } else {
                                workbench.release_code_action_set(Rc::new(set));
                            }
                        }
                        None => workbench.release_code_action_set(Rc::new(set)),
                    }
                    let deferred = workbench.problems_quick_fixes.deferred_menu.take_if(|deferred| Arc::ptr_eq(&deferred.marker, &marker));
                    if deferred.is_some() {
                        workbench.problems_quick_fixes.deferred_menu_timer = None;
                    }
                    cx.notify();
                    deferred
                })
                .ok()
                .flatten();
            if let Some(deferred) = deferred {
                let _ = deferred.window.update(cx, |_, window, cx| {
                    let _ = workbench.update(cx, |workbench, cx| {
                        if workbench.should_open_deferred_problems_menu(&deferred) {
                            workbench.open_problems_context_menu(&deferred.row, Some(&deferred.marker), deferred.copy_markers, None, deferred.position, window, cx);
                        }
                    });
                });
            }
        }));
    }

    /// The light bulb of `marker`'s row, `None` without fixes. `QuickFixAction.autoFixable` only adds a class no CSS
    /// rule styles, and markers.css colors `codicon-light-bulb`, not the `codicon-lightbulb` the action has, so the
    /// icon is always the plain one in the row's color.
    pub(super) fn problems_quick_fix_icon(&self, marker: &Marker) -> Option<&'static str> {
        self.problems_quick_fixes.markers.iter().find(|fixes| std::ptr::eq(fixes.marker.as_ref(), marker) && fixes.set.is_some()).map(|_| "lightbulb")
    }

    /// Builds `marker`'s quick fix menu items, registering their `problems.quickFix.<i>` commands and recording `marker`
    /// as the active menu target. Shared by `show_problems_quick_fixes` and `show_problems_context_menu`.
    pub(super) fn problems_quick_fix_actions(&mut self, marker: &Arc<Marker>) -> Vec<MenuAction> {
        let Some(set) = self.problems_quick_fix_set(marker) else { return Vec::new() };
        while self.problems_quick_fixes.commands < set.valid.len() {
            let index = self.problems_quick_fixes.commands;
            self.commands.register(format!("problems.quickFix.{index}"), move |workbench, _, window, cx| {
                workbench.run_problems_quick_fix(index, window, cx);
                Outcome::done()
            });
            self.problems_quick_fixes.commands += 1;
        }
        self.problems_quick_fixes.menu = Some(marker.clone());
        set.valid.iter().enumerate().map(|(index, item)| MenuAction::Command { id: format!("problems.quickFix.{index}"), title: item.action["title"].as_str().unwrap_or_default().to_owned(), enabled: true, checked: false, alt: None }).collect()
    }

    /// `QuickFixActionViewItem.showQuickFixes`: `marker`'s fixes' titles in a context menu 10px right of and 4px below
    /// the light bulb's top left corner.
    pub(super) fn show_problems_quick_fixes(&mut self, marker: &Arc<Marker>, anchor: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let actions = self.problems_quick_fix_actions(marker);
        if actions.is_empty() {
            return;
        }
        let anchor = Bounds { origin: gpui::point(anchor.origin.x + gpui::px(10.), anchor.origin.y + anchor.size.height + gpui::px(4.)), size: gpui::Size::default() };
        let context = self.key_context(window);
        self.show_context_menu_actions(actions, &context, anchor, Vec::new(), window, cx);
    }

    /// `toActions`' run: open the file at the marker, then apply the fix.
    fn run_problems_quick_fix(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(marker) = self.problems_quick_fixes.menu.clone() else { return };
        let Some(set) = self.problems_quick_fix_set(&marker) else { return };
        let Some(item) = set.valid.get(index).cloned() else { return };
        let target = json!({ "resource": crate::debug::uri_from_string(&marker.resource), "startLineNumber": marker.start_line, "startColumn": marker.start_column });
        self.open_marker_related(&target, window, cx);
        self.apply_code_action(item, set, false, false, window.window_handle(), cx).detach();
    }

    /// Whether `marker` has an in-flight quick-fix request that has not settled yet.
    pub(super) fn problems_quick_fix_pending(&self, marker: &Arc<Marker>) -> bool {
        self.problems_quick_fixes.markers.iter().any(|fixes| Arc::ptr_eq(&fixes.marker, marker) && fixes.request.is_some() && !fixes.settled)
    }

    /// Whether a deferred Problems context menu is still valid (no menu is open and no other menu opened since).
    pub(super) fn should_open_deferred_problems_menu(&self, deferred: &DeferredProblemsMenu) -> bool {
        self.context_menu.is_none() && self.context_menus_shown == deferred.menus_shown && self.problems_quick_fixes.deferred_menu_token == deferred.token
    }

    fn problems_quick_fix_set(&self, marker: &Arc<Marker>) -> Option<Rc<CodeActionSet>> {
        self.problems_quick_fixes.markers.iter().find(|fixes| Arc::ptr_eq(&fixes.marker, marker)).and_then(|fixes| fixes.set.clone())
    }
}
