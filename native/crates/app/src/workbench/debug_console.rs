//! The Debug Console (repl.ts, replViewer.ts): the REPL elements of the focused session's output and evaluations,
//! and the input that evaluates an expression in the focused frame.

use std::cell::{Cell, RefCell, RefMut};
use std::collections::HashSet;
use std::rc::Rc;

use gpui::{Bounds, ClickEvent, Context, Div, FocusHandle, MouseButton, MouseDownEvent, Pixels, ScrollHandle, SharedString, StyledText, Task, Window, canvas, div, point, prelude::*, px};
use serde_json::{Value, json};

use super::Workbench;
use super::debug_commands::REPL_VIEW_ID;
use super::debug_console_find::{FIND_PADDING, repl_find_keeps, repl_output_label};
use super::input_box_view::{InputId, InputLook, InputView};
use crate::commands::Outcome;
use crate::debug::ansi::{AnsiColor, MAX_LINE_RENDER_LENGTH, truncate_long_lines};
use crate::debug::session::{ReplElement, Severity, Variable};
use super::panel::PanelView;
use super::text_selection::TextSurface;
use super::view_filter::ViewFilter;
use crate::history::HistoryNavigator;
use crate::input_box::InputBox;

mod repl_suggest;

/// debug.ts `DEBUG_PANEL_ID`, the panel container of the Debug Console view.
pub const DEBUG_PANEL_ID: &str = "workbench.panel.repl";

/// repl.ts workspace storage keys.
const HISTORY_STORAGE_KEY: &str = "debug.repl.history";
const FILTER_HISTORY_STORAGE_KEY: &str = "debug.repl.filterHistory";
const FILTER_VALUE_STORAGE_KEY: &str = "debug.repl.filterValue";

/// The console's texts in the window's `TextSelection` (repl.css `user-select: text`).
const REPL_TEXTS: TextSurface = TextSurface::Console;

const FONT_SIZE: f32 = 12.;
/// 1.4 times the font size, rounded.
const LINE_HEIGHT: f32 = 17.;
/// Menlo's advance at `FONT_SIZE`, for estimated heights.
const CHAR_WIDTH: f32 = 7.224;
/// The tree's padding on its left and right.
const TREE_PADDING: f32 = 10.;

pub struct DebugConsole {
    pub focus: FocusHandle,
    pub input_focus: FocusHandle,
    pub input: InputBox,
    pub input_view: InputView,
    /// The evaluated inputs, newest last, stored in the workspace for the next window.
    history: HistoryNavigator,
    pub filter: InputBox,
    pub filter_view: InputView,
    pub filter_focus: FocusHandle,
    filter_history: HistoryNavigator,
    /// The `ReplFilter` query, applied 300 ms after the filter input changes.
    filter_query: String,
    filtering: Option<Task<()>>,
    filter_menu_bounds: Rc<Cell<Bounds<Pixels>>>,
    session_menu_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The `workbench.action.debug.selectRepl.<index>` commands registered so far.
    select_commands: usize,
    /// The tree's input while it is not the focused session's console: an inactive session picked, or the ended one.
    pub(super) selected_session: Option<String>,
    /// repl.ts `sessionsToIgnore`: inactive sessions whose console was cleared.
    ignored_sessions: HashSet<String>,
    pub(super) find: super::debug_hover::TreeFind,
    /// The tree's scroll state, kept here so new output can follow the bottom (repl.ts `revealLastElement`).
    scroll: ScrollHandle,
    /// What the tree showed at the last draw: a change in what it shows reveals the last element only while the
    /// tree still sits at that draw's bottom, as repl.ts's content-height listener does.
    drawn: Rc<RefCell<Option<DrawnRepl>>>,
    /// repl.ts `acceptReplInput` reveals the accepted evaluation at once; the next draw consumes this, so a
    /// result or later output arriving before that draw cannot hide it.
    reveal_last: Cell<bool>,
    rows: Rc<RefCell<ReplRows>>,
    /// The length of `debug.repl` at which `limit_repl` counts a console's elements again.
    limit_at: usize,
    /// The evaluations so far, whose number is the next one's id.
    evaluations: usize,
    /// The input's suggest widget, and the `completions` request that will fill it.
    suggest: Option<repl_suggest::ReplSuggest>,
    suggest_request: Option<Task<()>>,
}

/// What the tree showed at the last draw, to tell new output from a redraw of the same rows.
#[derive(PartialEq)]
struct DrawnRepl {
    session: Option<String>,
    filter: String,
    /// The shown elements and the last one's shape.
    elements: usize,
    tail: ReplShape,
    /// The scroll height the last layout measured, for a height change no element change explains (a resize, find).
    max_offset: f32,
}

/// What changes when an element does: a repeat's count and text length, an evaluation's result.
type ReplShape = (u8, usize, usize);

/// What the tree knows of the elements of `debug.repl` without building their rows, by their index there.
#[derive(Default)]
struct ReplRows {
    /// What it holds for: `debug.repl_removals`, the width of the rows and the filter query.
    key: (usize, f32, String),
    rows: Vec<ReplRow>,
}

struct ReplRow {
    shape: ReplShape,
    passes_filter: bool,
    /// As last laid out, else estimated.
    height: f32,
}

impl DebugConsole {
    pub fn new(cx: &mut gpui::App) -> Self {
        DebugConsole {
            focus: cx.focus_handle(),
            input_focus: cx.focus_handle(),
            input: InputBox::default(),
            input_view: InputView::default(),
            history: HistoryNavigator::new(Vec::new(), 100),
            filter: InputBox::default(),
            filter_view: InputView::default(),
            filter_focus: cx.focus_handle(),
            filter_history: HistoryNavigator::new(Vec::new(), 100),
            filter_query: String::new(),
            filtering: None,
            filter_menu_bounds: Rc::default(),
            session_menu_bounds: Rc::default(),
            select_commands: 0,
            selected_session: None,
            ignored_sessions: HashSet::new(),
            find: super::debug_hover::TreeFind::new(cx),
            scroll: ScrollHandle::new(),
            drawn: Rc::new(RefCell::new(None)),
            reveal_last: Cell::new(false),
            rows: Rc::default(),
            limit_at: 0,
            evaluations: 0,
            suggest: None,
            suggest_request: None,
        }
    }
}

impl Workbench {
    /// debug.contribution.ts registers the Debug Console container in the panel at order 2, after Output.
    pub(super) fn register_debug_console_panel_view(&mut self) {
        self.register_panel_view(PanelView {
            id: DEBUG_PANEL_ID,
            view_id: REPL_VIEW_ID,
            title: super::tree_view::static_id(&crate::nls::localize_key(Some("vs/workbench/contrib/debug/browser/debug.contribution#debugPanel"), "Debug Console")),
            open: |workbench, window, cx| workbench.open_debug_console(true, window, cx),
            render: |workbench, window, cx| workbench.debug_console_body(window, cx).into_any_element(),
            actions: |workbench, window, cx| {
                let find = workbench.search_action("search", "repl.action.find", true, cx);
                let clear = workbench.search_action("clear-all", "workbench.debug.panel.action.clearReplAction", true, cx);
                div()
                    .flex()
                    .items_center()
                    .when(workbench.view_filter_in_header(REPL_VIEW_ID), |actions| actions.child(workbench.debug_console_filter_box(window, cx)))
                    .child(workbench.action_bar_item(REPL_VIEW_ID, "find", find, cx).debug_selector(|| "repl-title-find".into()))
                    .when(workbench.repl_sessions().len() > 1, |actions| actions.child(workbench.action_bar_item(REPL_VIEW_ID, "session", workbench.repl_session_select(cx), cx)))
                    .child(workbench.action_bar_item(REPL_VIEW_ID, "clear", clear, cx).debug_selector(|| "repl-title-clear".into()))
                    .into_any_element()
            },
            visible: |_| true,
            badge: |_| None,
        });
    }

    /// The Repl view's constructor: the input history, the filter text and its history from workspace storage.
    pub(super) fn restore_debug_console_state(&mut self) {
        let storage = self.workspace_storage.lock().unwrap();
        let input_history = storage.get(HISTORY_STORAGE_KEY).and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_default();
        let filter_text = storage.get(FILTER_VALUE_STORAGE_KEY).unwrap_or_default().to_owned();
        let history = storage.get(FILTER_HISTORY_STORAGE_KEY).and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_default();
        drop(storage);
        let console = &mut self.debug_console;
        console.history = HistoryNavigator::new(input_history, 100);
        console.filter = InputBox::default();
        console.filter.set_value(filter_text.clone());
        console.filter_query = filter_text;
        console.filter_history = HistoryNavigator::new(history, 100);
    }

    /// `FilterWidget.onDidChangeFilterText` after its 300 ms delay: the query applies and `saveState` stores it.
    pub(super) fn edit_debug_console_filter(&mut self, edit: impl FnOnce(&mut InputBox), window: &mut Window, cx: &mut Context<Self>) {
        let before = self.debug_console.filter.value.clone();
        edit(&mut self.debug_console.filter);
        cx.notify();
        if self.debug_console.filter.value == before {
            return;
        }
        self.debug_console.filtering = Some(cx.spawn_in(window, async move |workbench, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
            let _ = workbench.update(cx, |workbench, cx| {
                let console = &mut workbench.debug_console;
                console.filter_query = console.filter.value.clone();
                console.filter_history.add_to_history(&console.filter_query, false);
                let mut storage = workbench.workspace_storage.lock().unwrap();
                match console.filter_query.is_empty() {
                    true => storage.delete(FILTER_VALUE_STORAGE_KEY),
                    false => storage.set(FILTER_VALUE_STORAGE_KEY, console.filter_query.clone()),
                }
                match console.filter_history.elements().is_empty() {
                    true => storage.delete(FILTER_HISTORY_STORAGE_KEY),
                    false => storage.set(FILTER_HISTORY_STORAGE_KEY, json!(console.filter_history.elements()).to_string()),
                }
                drop(storage);
                cx.notify();
            });
        }));
    }

    /// `history.showPrevious` and `history.showNext` in the filter box.
    pub(super) fn show_debug_console_filter_history_value(&mut self, previous: bool, window: &mut Window, cx: &mut Context<Self>) {
        let console = &mut self.debug_console;
        let value = match previous {
            true => console.filter_history.show_previous_value(&console.filter.value),
            false => Some(console.filter_history.show_next_value(&console.filter.value)),
        };
        if let Some(value) = value {
            self.edit_debug_console_filter(|input| input.set_value(value), window, cx);
        }
    }

    fn debug_console_filter_box(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let shown = self.shown_repl_elements();
        let filtered = {
            let known = self.repl_rows();
            shown.iter().filter(|(index, _)| known.rows[*index].passes_filter).count()
        };
        let total = shown.len();
        let console = &self.debug_console;
        self.view_filter_box(
            ViewFilter {
                container: REPL_VIEW_ID,
                input: InputId::DebugConsoleFilter,
                focused: console.filter_focus.is_focused(window),
                placeholder: &crate::nls::localize_key(Some("vs/workbench/contrib/debug/browser/repl#workbench.debug.filter.placeholder"), "Filter (e.g. text, !exclude, \\escape)"),
                more_filters_checked: false,
                badge: (total != filtered && total != 0).then(|| crate::nls::localize_args("vs/workbench/contrib/debug/browser/repl#showing filtered repl lines", "Showing {0} of {1}", &[&filtered.to_string(), &total.to_string()])),
                menu_bounds: console.filter_menu_bounds.clone(),
                show_menu: None,
            },
            cx,
        )
    }

    /// repl.ts `selectSession`: the picked or ended session, the focused one, else the first not cleared.
    pub(super) fn shown_repl_session(&self) -> Option<String> {
        let ignored = &self.debug_console.ignored_sessions;
        if let Some(selected) = self.debug_console.selected_session.as_ref().filter(|id| !ignored.contains(*id)) {
            return Some(self.repl_owner(selected));
        }
        if let Some(focused) = &self.debug.focus.session {
            return Some(self.repl_owner(focused));
        }
        let first = self.debug.sessions_including_inactive().into_iter().find(|session| !ignored.contains(&session.id));
        first.map(|session| self.repl_owner(&session.id)).or_else(|| self.debug.repl.last().map(|element| self.repl_owner(repl_element_session(element))))
    }

    /// `mapFocusedSessionToSelected`: a session that merges its console with its parent's writes to the parent's.
    fn repl_owner(&self, session_id: &str) -> String {
        let mut owner = session_id;
        while let Some(session) = self.debug.sessions_including_inactive().into_iter().find(|session| session.id == owner) {
            match &session.parent {
                Some(parent) if session.options["repl"] == "mergeWithParent" => owner = parent,
                _ => break,
            }
        }
        owner.to_owned()
    }

    /// The indices in `debug.repl` of the elements of `owner`'s console: its own and those of the sessions merged with it.
    fn repl_indices(&self, owner: &str) -> Vec<usize> {
        let sessions = self.debug.sessions_including_inactive();
        let merged: Vec<&str> = sessions.iter().map(|session| session.id.as_str()).filter(|id| self.repl_owner(id) == owner).collect();
        let in_console = |element: &ReplElement| {
            let session = repl_element_session(element);
            session == owner || merged.contains(&session)
        };
        self.debug.repl.iter().enumerate().filter(|(_, element)| in_console(element)).map(|(index, _)| index).collect()
    }

    /// The shown console's elements with their index in `debug.repl`: its newest `debug.console.maximumLines`.
    fn shown_repl_elements(&self) -> Vec<(usize, &ReplElement)> {
        let Some(shown) = self.shown_repl_session() else { return Vec::new() };
        let indices = self.repl_indices(&shown);
        let older = indices.len().saturating_sub(self.repl_maximum());
        indices[older..].iter().map(|&index| (index, &self.debug.repl[index])).collect()
    }

    fn repl_maximum(&self) -> usize {
        self.setting("debug.console.maximumLines").as_f64().map_or(10_000, |lines| lines as usize)
    }

    /// replModel.ts `addReplElement`: a console drops the elements past its newest `debug.console.maximumLines`. They
    /// stop showing at once (`shown_repl_elements`) and leave the memory here, a quarter of that number at a time: finding
    /// and removing them reads every element.
    pub(super) fn limit_repl(&mut self, session_id: &str) {
        // An open row menu holds its element's index.
        if self.debug.repl.len() < self.debug_console.limit_at || self.context_menu.is_some() {
            return;
        }
        let maximum = self.repl_maximum();
        let mut removed = self.repl_indices(&self.repl_owner(session_id));
        removed.truncate(removed.len().saturating_sub(maximum));
        if !removed.is_empty() {
            let is_removed = |index: usize| removed.binary_search(&index).is_ok();
            let mut index = 0;
            self.debug.repl.retain(|_| {
                index += 1;
                !is_removed(index - 1)
            });
            let mut index = 0;
            self.debug_console.rows.borrow_mut().rows.retain(|_| {
                index += 1;
                !is_removed(index - 1)
            });
            self.text_selection.reindex(REPL_TEXTS, |(text, offset)| {
                let element = text / 2;
                let moved = element - removed.partition_point(|index| *index < element);
                if is_removed(element) { (moved * 2, 0) } else { (moved * 2 + text % 2, offset) }
            });
        }
        self.debug_console.limit_at = self.debug.repl.len() + maximum / 4;
    }

    /// Brings what is known of the rows up to `debug.repl`: an element is read again only once it changed.
    fn repl_rows(&self) -> RefMut<'_, ReplRows> {
        let console = &self.debug_console;
        let width = f32::from(console.scroll.bounds().size.width) - 2. * TREE_PADDING;
        let mut known = console.rows.borrow_mut();
        if (known.key.0, known.key.1, known.key.2.as_str()) != (self.debug.repl_removals, width, console.filter_query.as_str()) {
            *known = ReplRows { key: (self.debug.repl_removals, width, console.filter_query.clone()), rows: Vec::new() };
        }
        let filter = parse_repl_filter(&console.filter_query);
        for (index, element) in self.debug.repl.iter().enumerate() {
            let shape = repl_shape(element);
            if known.rows.get(index).is_some_and(|row| row.shape == shape) {
                continue;
            }
            let row = ReplRow { shape, passes_filter: passes_repl_filter(&filter, element), height: estimated_height(element, width) };
            match known.rows.get_mut(index) {
                Some(changed) => *changed = row,
                None => known.rows.push(row),
            }
        }
        known
    }

    /// `SelectReplActionViewItem.getSessions`: the sessions with a console of their own.
    fn repl_sessions(&self) -> Vec<&crate::debug::session::Session> {
        let separate = |session: &&crate::debug::session::Session| session.parent.is_none() || session.options["repl"] != "mergeWithParent";
        self.debug.sessions_including_inactive().into_iter().filter(separate).filter(|session| !self.debug_console.ignored_sessions.contains(&session.id)).collect()
    }

    /// `FocusSessionActionViewItem`: the selected console's session, child sessions indented.
    fn repl_session_select(&self, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let shown = self.shown_repl_session();
        let label = self.repl_sessions().into_iter().find(|session| Some(&session.id) == shown.as_ref()).map(|session| session.name.clone()).unwrap_or_default();
        let bounds = self.debug_console.session_menu_bounds.clone();
        let foreground = self.foreground_or("dropdown.foreground");
        div()
            .id("repl-session-select")
            .relative()
            // actionbar.css `.select-container`: `flex: 1` up to 170px. shortcut: fixed 170px, where the reference
            // shrinks to 60px in a panel too narrow for its actions; flex it if a narrow panel matters.
            .w(px(170.))
            .overflow_hidden()
            .h(px(24.))
            .flex()
            .items_center()
            .pl(px(8.))
            .pr(px(23.))
            .border_1()
            .rounded(px(4.))
            .cursor_pointer()
            .text_size(px(11.))
            .whitespace_nowrap()
            .bg(self.color("dropdown.background"))
            .border_color(self.color("dropdown.border"))
            .text_color(foreground)
            .child(label)
            .child(self.icon("chevron-down", 16., 16., foreground).absolute().right(px(4.)))
            .child(super::output_view::bounds_tracker(bounds.clone()))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener({
                let bounds = bounds.clone();
                move |workbench, _: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    workbench.show_repl_session_menu(bounds.get(), window, cx);
                }
            }))
            .on_click(cx.listener(move |workbench, event: &ClickEvent, window, cx| {
                if event.is_keyboard() {
                    workbench.show_repl_session_menu(bounds.get(), window, cx);
                }
            }))
    }

    /// The select box's options, each running `workbench.action.debug.selectRepl` for its session.
    fn show_repl_session_menu(&mut self, anchor: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.repl_sessions().len();
        while self.debug_console.select_commands < count {
            let index = self.debug_console.select_commands;
            self.commands.register(format!("workbench.action.debug.selectRepl.{index}"), move |workbench, _, window, cx| {
                let Some(session) = workbench.repl_sessions().get(index).map(|session| session.id.clone()) else { return Outcome::done() };
                workbench.select_repl(&session, window, cx);
                Outcome::done()
            });
            self.debug_console.select_commands += 1;
        }
        let shown = self.shown_repl_session();
        let mut actions = Vec::new();
        for (index, session) in self.repl_sessions().into_iter().enumerate() {
            let title = match session.parent {
                Some(_) => format!("\u{a0}\u{a0}{}", session.name),
                None => session.name.clone(),
            };
            actions.push(crate::menus::MenuAction::Command { id: format!("workbench.action.debug.selectRepl.{index}"), title, enabled: true, checked: Some(&session.id) == shown.as_ref(), alt: None });
        }
        let context = self.key_context(window);
        self.show_context_menu_actions(actions, &context, anchor, Vec::new(), window, cx);
    }

    /// repl.ts `selectRepl`: focus the session, or its stopped or first child (`resolveChildSession`).
    pub(super) fn select_repl(&mut self, session_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.debug.session(session_id).is_none() {
            self.debug_console.selected_session = Some(session_id.to_owned());
            cx.notify();
            return;
        }
        self.debug_console.selected_session = None;
        let target = self.resolve_child_session(session_id);
        let focus = self.debug.focus_target(Some(&target), None);
        self.set_debug_focus(focus, super::debug_service::Reveal::No, window, cx);
    }

    /// debugUtils.ts `resolveChildSession`: the session's stopped child, else its first child, else the session.
    pub(super) fn resolve_child_session(&self, session_id: &str) -> String {
        let children: Vec<_> = self.debug.sessions.iter().filter(|session| session.parent.as_deref() == Some(session_id)).collect();
        let child = children.iter().find(|session| session.state(None) == crate::debug::session::State::Stopped).or(children.first());
        child.map_or(session_id.to_owned(), |session| session.id.clone())
    }

    /// repl.ts `clearRepl`: empties the shown console; a cleared inactive session leaves the picker.
    pub(super) fn clear_repl(&mut self) {
        let Some(shown) = self.shown_repl_session() else { return };
        let repl = std::mem::take(&mut self.debug.repl);
        let kept = repl.into_iter().filter(|element| self.repl_owner(repl_element_session(element)) != shown).collect();
        self.debug.repl = kept;
        self.debug.repl_removals += 1;
        if self.debug.inactive_sessions.iter().any(|session| session.id == shown) {
            self.debug_console.ignored_sessions.insert(shown);
            self.debug_console.selected_session = None;
        }
    }

    /// replModel.ts `removeReplExpressions`: empties the session's console, the parent's when it merges with it.
    pub(super) fn remove_repl_expressions(&mut self, session_id: &str) {
        let owner = self.repl_owner(session_id);
        let repl = std::mem::take(&mut self.debug.repl);
        self.debug.repl = repl.into_iter().filter(|element| self.repl_owner(repl_element_session(element)) != owner).collect();
        self.debug.repl_removals += 1;
    }

    pub(super) fn debug_console_visible(&self) -> bool {
        self.panel_view_visible(DEBUG_PANEL_ID)
    }

    /// `viewsService.openView(REPL_VIEW_ID, focus)`.
    pub(crate) fn open_debug_console(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open_panel_view(DEBUG_PANEL_ID, cx);
        if focus {
            window.focus(&self.debug_console.input_focus, cx);
        }
    }

    pub(crate) fn close_debug_console(&mut self, cx: &mut Context<Self>) {
        self.close_panel_view(DEBUG_PANEL_ID, cx);
    }

    pub(super) fn register_debug_console_commands(&mut self) {
        // debugViewlet.ts, in the Run and Debug container's Views submenu.
        self.commands.register("debug.toggleReplIgnoreFocus", |workbench, _, window, cx| {
            match workbench.panel_view_visible(DEBUG_PANEL_ID) {
                true => workbench.close_panel_view(DEBUG_PANEL_ID, cx),
                false => workbench.open_debug_console(false, window, cx),
            }
            Outcome::done()
        });
        self.commands.register("repl.action.filter", |workbench, _, window, cx| {
            window.focus(&workbench.debug_console.filter_focus, cx);
            Outcome::done()
        });
        self.commands.register("repl.action.find", |workbench, _, window, cx| {
            workbench.open_repl_find(window, cx);
            Outcome::done()
        });
        for id in ["repl.action.copyAll", "workbench.debug.action.copyAll"] {
            self.commands.register(id, |workbench, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(workbench.repl_visible_content()));
                Outcome::done()
            });
        }
        self.commands.register("debug.replCopy", |workbench, args, window, cx| {
            workbench.copy_repl_row(args, window, cx);
            Outcome::done()
        });
        self.commands.register("debug.replPaste", |workbench, _, window, cx| {
            let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()).filter(|text| !text.is_empty()) else { return Outcome::done() };
            let value = format!("{}{pasted}", workbench.debug_console.input.value);
            workbench.edit_debug_console_input(|input| input.set_value(value), cx);
            window.focus(&workbench.debug_console.input_focus, cx);
            Outcome::done()
        });
        // repl.ts `debug.collapseRepl`: the port's console rows do not expand, so only `view.focus()` is left.
        self.commands.register("debug.collapseRepl", |workbench, _, window, cx| {
            window.focus(&workbench.debug_console.input_focus, cx);
            Outcome::done()
        });
        self.commands.register("repl.action.acceptInput", |workbench, _, window, cx| {
            workbench.hide_repl_suggest();
            let expression = std::mem::take(&mut workbench.debug_console.input).value;
            if expression.trim().is_empty() {
                return Outcome::done();
            }
            workbench.debug_console.history.add(&expression);
            // Upstream stores in `saveState`; the port stores at once, as the app can exit without a shutdown phase.
            let history = json!(workbench.debug_console.history.elements()).to_string();
            workbench.workspace_storage.lock().unwrap().set(HISTORY_STORAGE_KEY, history);
            workbench.evaluate_in_repl(expression, window, cx);
            Outcome::done()
        });
    }

    /// repl.ts `navigateHistory`, through `history.showPrevious` and `history.showNext`.
    pub(super) fn walk_repl_history(&mut self, back: bool, cx: &mut Context<Self>) {
        let console = &mut self.debug_console;
        let value = match back {
            true => console.history.previous().or_else(|| console.history.first()),
            false => console.history.next(),
        };
        let value = value.unwrap_or_default();
        console.input = InputBox::default();
        console.input.set_value(value);
        self.hide_repl_suggest();
        cx.notify();
    }

    /// `debugService.addReplExpression`: the input as an element, then the `repl` evaluation's result below it.
    pub(crate) fn evaluate_in_repl(&mut self, expression: String, window: &mut Window, cx: &mut Context<Self>) {
        let session_id = self.debug.focus.session.clone().unwrap_or_default();
        let id = self.debug_console.evaluations;
        self.debug_console.evaluations += 1;
        self.debug.repl.push(ReplElement::Evaluation { id, session_id: session_id.clone(), input: expression.clone(), result: None });
        self.limit_repl(&session_id);
        self.debug_console.reveal_last.set(true);
        cx.notify();
        if self.debug.session(&session_id).is_none() {
            return;
        }
        let reply = self.dap_request(&session_id, "evaluate", json!({ "expression": expression, "frameId": self.debug.focus.frame, "context": "repl" }));
        cx.spawn_in(window, async move |this, cx| {
            let mut result = match reply.await {
                Ok(Ok(body)) => Variable::from_dap(&body),
                Ok(Err(error)) => Variable { value: error["message"].as_str().unwrap_or_default().to_owned(), error: true, ..Variable::default() },
                Err(_) => return,
            };
            // debugModel.ts `evaluateExpression` without `keepLazyVars`.
            if result.is_lazy() {
                super::debug_service::evaluate_lazy(&this, cx, &session_id, &mut result).await;
            }
            let _ = this.update_in(cx, |workbench, window, cx| {
                // Its console can have dropped it since.
                let slot = workbench.debug.repl.iter_mut().rev().find_map(|element| match element {
                    ReplElement::Evaluation { id: evaluation, result, .. } if *evaluation == id => Some(result),
                    _ => None,
                });
                if let Some(slot) = slot {
                    *slot = Some(result);
                }
                // repl.ts: evaluating may have side effects, so the variables and watches are fetched again.
                workbench.refresh_focus(window, cx);
            });
        })
        .detach();
    }

    pub(super) fn edit_debug_console_input(&mut self, edit: impl FnOnce(&mut InputBox), cx: &mut Context<Self>) {
        let before = self.debug_console.input.len();
        edit(&mut self.debug_console.input);
        let input = &self.debug_console.input;
        let typed = (input.len() == before + 1).then(|| input.value.chars().nth(input.selection.1.wrapping_sub(1))).flatten();
        self.update_repl_suggest(typed, cx);
        cx.notify();
    }

    /// repl.ts `revealLastElement` and its content-height listener: new output keeps the last element in view
    /// while the tree sits at its bottom (within 2px, for rounding), and pauses while the user reads earlier
    /// output. A session or filter change and an accepted evaluation reveal it either way, as upstream does. Returns
    /// whether this draw lays the tree out at its bottom.
    fn follow_repl_bottom(&self, shown: &Option<String>, elements: &[&ReplElement], cx: &mut Context<Self>) -> bool {
        let console = &self.debug_console;
        let tail = elements.last().map_or((0, 0, 0), |element| repl_shape(element));
        let max_offset = f32::from(console.scroll.max_offset().y);
        let offset = f32::from(console.scroll.offset().y);
        let at_bottom = max_offset + offset <= 2.;
        let reveal = console.reveal_last.take();
        // Compare before storing, so an unchanged frame clones neither string (docs/performance.md rule 5).
        let mut drawn = console.drawn.borrow_mut();
        let Some(previous) = drawn.as_mut() else {
            *drawn = Some(DrawnRepl { session: shown.clone(), filter: console.filter_query.clone(), elements: elements.len(), tail, max_offset });
            console.scroll.scroll_to_bottom();
            return true;
        };
        let switched = previous.session != *shown || previous.filter != console.filter_query;
        let changed = switched || previous.elements != elements.len() || previous.tail != tail;
        // At the bottom the last draw measured: scrolling up moves the offset off it at once, while a height
        // change leaves the offset on it until this draw reveals the new bottom.
        let at_previous_bottom = previous.max_offset + offset <= 2.;
        let height_changed = previous.max_offset != max_offset;
        if switched {
            previous.session = shown.clone();
            previous.filter = console.filter_query.clone();
        }
        previous.elements = elements.len();
        previous.tail = tail;
        previous.max_offset = max_offset;
        drop(drawn);
        if reveal || (changed && (switched || at_bottom || at_previous_bottom)) {
            console.scroll.scroll_to_bottom();
            true
        } else if height_changed && at_previous_bottom && !at_bottom {
            // The height moved without an element change (a resize, the find padding): layoutBodyContent
            // reveals the last element when it was visible. The next draw applies it.
            console.scroll.scroll_to_bottom();
            cx.notify();
            true
        } else {
            at_bottom
        }
    }

    /// listView.ts `render` and `_rerender`: the `rows`, indices in `debug.repl`, with only those in view built. A row
    /// laid out higher or lower than was known moves the rows past it away from the top of the view, or from the end
    /// while the tree is `at_bottom`.
    fn repl_tree_rows(&self, rows: &[usize], at_bottom: bool, padding_top: f32, window: &Window, cx: &mut Context<Self>) -> Div {
        let scroll = &self.debug_console.scroll;
        let mut total = 0.;
        let mut tops = Vec::with_capacity(rows.len());
        for &index in rows {
            tops.push(total);
            total += self.debug_console.rows.borrow().rows[index].height;
        }
        let scroll_top = match total > f32::from(scroll.bounds().size.height) {
            true if at_bottom => total,
            true => -f32::from(scroll.offset().y) - padding_top,
            false => 0.,
        };
        // The window's height bounds the list's. The rows 110px over the view are laid out before they scroll into it, and
        // the last page is built for a scroll position that layout will clamp.
        let height = f32::from(window.viewport_size().height);
        let start = (scroll_top - 110.).min(total - height);
        let first = tops.partition_point(|top| *top <= start).saturating_sub(1);
        let end = tops.partition_point(|top| *top < scroll_top + height);
        let fixed = tops.partition_point(|top| *top < scroll_top).min(end);
        let fixed_top = tops.get(fixed).copied().unwrap_or(total);
        let above = self.repl_row_box(&rows[first..fixed], true, cx).bottom(px(total - fixed_top));
        let below = self.repl_row_box(&rows[fixed..end], false, cx).top(px(fixed_top));
        div().relative().h(px(total)).child(above).child(below)
    }

    /// The rows one under the other, noting their heights once laid out. Those `above` the fixed place take the scroll
    /// position along, so the next draw shows the same rows.
    fn repl_row_box(&self, rows: &[usize], above: bool, cx: &mut Context<Self>) -> Div {
        let (known, scroll, indices) = (self.debug_console.rows.clone(), self.debug_console.scroll.clone(), rows.to_vec());
        div()
            .absolute()
            .left_0()
            .right_0()
            .children(rows.iter().map(|&index| self.repl_element(index, &self.debug.repl[index], cx).debug_selector(move || format!("repl-element-{index}"))))
            .on_children_prepainted(move |bounds, window, cx| {
                let (mut grown, mut changed) = (0., false);
                for (&index, bounds) in indices.iter().zip(&bounds) {
                    let row = &mut known.borrow_mut().rows[index];
                    let difference = f32::from(bounds.size.height) - row.height;
                    // Heights change by whole lines; less is layout rounding to device pixels.
                    if difference.abs() > LINE_HEIGHT / 2. {
                        row.height += difference;
                        grown += difference;
                        changed = true;
                    }
                }
                if !changed {
                    return;
                }
                if above {
                    let scroll = scroll.clone();
                    cx.defer(move |_| scroll.set_offset(scroll.offset() - point(px(0.), px(grown))));
                }
                super::part_view::redraw_after_frame(window, cx);
            })
    }

    /// The console's body under the tab strip: the elements, then the input (repl.css).
    pub(super) fn debug_console_body(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let padding_top = 4. + if self.debug_console.find.open { FIND_PADDING } else { 0. };
        self.text_selection.begin(REPL_TEXTS);
        let find = self.repl_find_query();
        let mut shown_elements = Vec::new();
        let mut rows = Vec::new();
        {
            let known = self.repl_rows();
            for (index, element) in self.shown_repl_elements().into_iter().filter(|(index, _)| known.rows[*index].passes_filter) {
                shown_elements.push(element);
                if repl_find_keeps(find.as_ref(), element) {
                    rows.push(index);
                }
            }
        }
        let at_bottom = self.follow_repl_bottom(&self.shown_repl_session(), &shown_elements, cx);
        let rows = self.repl_tree_rows(&rows, at_bottom, padding_top, window, cx);
        let rows = div().id("repl-tree").debug_selector(|| "repl-tree".into()).px(px(TREE_PADDING)).pt(px(padding_top)).pb(px(4.)).child(rows);
        let list = self
            .text_selection_root(REPL_TEXTS, self.scrollable("repl-tree", Some(&self.debug_console.scroll), rows, cx).size_full(), cx)
            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, window, cx| window.focus(&workbench.debug_console.focus, cx)))
            // repl.ts `tree.onMouseClick`: the input takes the focus unless the click selected text or find is open.
            .on_mouse_up(MouseButton::Left, cx.listener(|workbench, _, window, cx| {
                if workbench.text_selection.is_collapsed() && !workbench.debug_console.find.open {
                    window.focus(&workbench.debug_console.input_focus, cx);
                }
            }));
        // A height change is only measured in layout, after follow_repl_bottom ran: this canvas prepaints
        // after the list, so it can reveal the new bottom in the same frame's redraw.
        let (scroll, drawn) = (self.debug_console.scroll.clone(), self.debug_console.drawn.clone());
        let height_hook = canvas(
            move |_, window, cx| {
                let max_offset = f32::from(scroll.max_offset().y);
                let offset = f32::from(scroll.offset().y);
                let mut drawn = drawn.borrow_mut();
                let reveal = drawn.as_ref().is_some_and(|previous| previous.max_offset != max_offset && previous.max_offset + offset <= 2. && max_offset + offset > 2.);
                // Record the measured maximum once the reveal condition has used the old one, so a later
                // small scroll up is not read as still sitting on the previous bottom.
                if let Some(previous) = drawn.as_mut() {
                    previous.max_offset = max_offset;
                }
                drop(drawn);
                if reveal {
                    scroll.scroll_to_bottom();
                    super::part_view::redraw_after_frame(window, cx);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let tree = div().relative().flex_1().min_h_0().child(list).child(height_hook).children(self.repl_find_widget(&shown_elements, window, cx));
        let focused = self.debug_console.input_focus.is_focused(window);
        let prompt_color = self.color("debugConsoleInputIcon.foreground");
        let input_height = LINE_HEIGHT + 8.;
        let input = div()
            .relative()
            .flex_none()
            .h(px(input_height))
            .flex()
            .items_center()
            .border_t_1()
            .border_color(self.color("panel.border"))
            .on_mouse_down(MouseButton::Left, cx.listener(|workbench, _, window, cx| window.focus(&workbench.debug_console.input_focus, cx)))
            .child(self.icon("chevron-right", 20., 16., prompt_color))
            .child(div().flex_1().h(px(LINE_HEIGHT)).flex().child(self.input_text(InputId::DebugConsole, InputLook { password: false, placeholder: None, focused }, cx)))
            // The chevron is 20px wide.
            .children(self.repl_suggest_widget(20., input_height, window, cx));
        let console = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.debug_console.focus)
            .font_family("Menlo")
            .text_size(px(FONT_SIZE))
            .line_height(px(LINE_HEIGHT))
            .child(tree)
            .child(input);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .children((!self.view_filter_in_header(REPL_VIEW_ID)).then(|| self.debug_console_filter_box(window, cx)))
            .child(console)
    }

    /// debugANSIHandling.ts `handleANSIOutput` with repl.css's `code-*` rules; the theme's ANSI colors keep a
    /// contrast ratio of 4 against the panel, as its theming participant does.
    fn ansi_output(&self, value: &str) -> (String, Vec<(std::ops::Range<usize>, gpui::HighlightStyle)>) {
        let palette = crate::terminal::colors::TerminalColors::new(&self.theme).palette;
        let background = self.color("panel.background");
        let resolve = |color: AnsiColor| -> gpui::Hsla {
            match color {
                AnsiColor::Rgb(r, g, b) => gpui::Rgba { r: r as f32 / 255., g: g as f32 / 255., b: b as f32 / 255., a: 1. }.into(),
                AnsiColor::Theme(index) => crate::terminal::colors::ensure_contrast_ratio(background, palette[index], 4.).unwrap_or(palette[index]).into(),
            }
        };
        let mut text = String::new();
        let mut highlights = Vec::new();
        for (run, style) in crate::debug::ansi::parse(value, Some(MAX_LINE_RENDER_LENGTH)) {
            let start = text.len();
            text.push_str(&run);
            let highlight = gpui::HighlightStyle {
                color: style.foreground.map(resolve),
                background_color: style.background.map(resolve),
                font_weight: style.bold.then_some(gpui::FontWeight::BOLD),
                font_style: style.italic.then_some(gpui::FontStyle::Italic),
                underline: style.underline.then(|| gpui::UnderlineStyle { thickness: px(1.), color: style.underline_color.map(resolve), wavy: false }),
                strikethrough: style.strike_through.then(|| gpui::StrikethroughStyle { thickness: px(1.), color: None }),
                fade_out: if style.hidden { Some(1.) } else { style.dim.then_some(0.6) },
            };
            if highlight != gpui::HighlightStyle::default() {
                highlights.push((start..text.len(), highlight));
            }
        }
        (text, highlights)
    }

    /// The element's row; an evaluation is two, its input over its result. An element has two texts at most, so the first
    /// one's index in the selection is twice its own.
    fn repl_element(&self, index: usize, element: &ReplElement, cx: &mut Context<Self>) -> Div {
        let first_text = index * 2;
        let severity_color = |severity: Severity| match severity {
            Severity::Warning => self.color("debugConsole.warningForeground"),
            Severity::Error => self.color("debugConsole.errorForeground"),
            Severity::Info => self.color("debugConsole.infoForeground"),
            Severity::Ignore => self.foreground_or("foreground"),
        };
        match element {
            ReplElement::Output { value, severity, source, count, .. } => {
                let (text, highlights) = self.ansi_output(value.strip_suffix('\n').unwrap_or(value));
                let mut row = self.repl_menu_row(index, false, cx).flex().items_start().min_h(px(LINE_HEIGHT));
                if *count > 1 {
                    row = row.child(div().flex_none().mr(px(6.)).px(px(4.)).rounded(px(8.)).bg(self.color("badge.background")).text_color(self.color("badge.foreground")).child(count.to_string()));
                }
                let text = SharedString::from(text);
                let styled = StyledText::new(text.clone()).with_highlights(highlights);
                let selection = self.selectable_text_at(REPL_TEXTS, first_text, styled.layout(), text, "\n");
                row = row.child(div().relative().flex_1().min_w_0().text_color(severity_color(*severity)).whitespace_normal().child(selection).child(styled));
                if let Some((path, line)) = source {
                    let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                    let (path, line) = (std::path::PathBuf::from(path), *line as usize);
                    row = row.child(
                        div()
                            .id(("repl-source", index))
                            .flex_none()
                            .ml(px(8.))
                            .text_color(self.color("debugConsole.sourceForeground"))
                            .cursor_pointer()
                            .hover(|source| source.underline())
                            .child(format!("{name}:{line}"))
                            .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                                // replOutputElementRenderer's `e.stopPropagation()`: the input does not take the focus back.
                                cx.stop_propagation();
                                workbench.open_file(path.clone(), true, window, cx);
                                workbench.select_range(&path, crate::anything_quick_access::TextRange { start_line_number: line, start_column: 1, end_line_number: line, end_column: 1 }, cx);
                            })),
                    );
                }
                row
            }
            ReplElement::Variable { variable, severity, .. } => {
                let mut label = self.expression_label_in(variable, &self.repl_find_name_highlights(variable), None, Some((REPL_TEXTS, first_text)));
                if variable.name.is_empty() {
                    label = label.text_color(severity_color(*severity));
                }
                self.repl_menu_row(index, false, cx).flex().min_h(px(LINE_HEIGHT)).child(self.icon(if variable.has_children() { "chevron-right" } else { "blank" }, 16., 16., self.foreground_or("icon.foreground"))).child(label)
            }
            ReplElement::Evaluation { input, result, .. } => {
                let icon = self.foreground_or("icon.foreground");
                let input = truncate_long_lines(input, MAX_LINE_RENDER_LENGTH);
                let styled = self.repl_input_label(&input);
                let selection = self.selectable_text_at(REPL_TEXTS, first_text, styled.layout(), input.into_owned().into(), "\n");
                let input_row = self.repl_menu_row(index, false, cx).flex().items_center().min_h(px(LINE_HEIGHT)).child(self.icon("arrow-small-right", 16., 16., icon)).child(div().relative().child(selection).child(styled));
                let mut rows = div().flex().flex_col().child(input_row);
                if let Some(result) = result {
                    let shown = Variable { name: String::new(), ..result.clone() };
                    rows = rows.child(self.repl_menu_row(index, true, cx).flex().items_center().min_h(px(LINE_HEIGHT)).child(self.icon("chevron-left", 16., 16., icon)).child(self.expression_label_in(&shown, &[], None, Some((REPL_TEXTS, first_text + 1)))));
                }
                rows
            }
        }
    }

    /// A tree row whose context menu is `MenuId.DebugConsoleContext`, its commands given the element's index and whether
    /// the row is an evaluation's result, as `getActionsContext` gives them the element.
    fn repl_menu_row(&self, index: usize, result: bool, cx: &mut Context<Self>) -> Div {
        div().on_mouse_down(MouseButton::Right, cx.listener(move |workbench, event: &MouseDownEvent, window, cx| {
            let context = workbench.key_context(window);
            workbench.show_context_menu(crate::menus::MenuId::DebugConsoleContext, &context, Bounds::new(event.position, Default::default()), vec![json!(index), json!(result)], window, cx);
        }))
    }

    /// The row's `IReplElement.toString()`, and for an evaluation's result the expression it evaluated.
    fn repl_row_text(&self, index: usize, result: bool) -> Option<(String, Option<&str>)> {
        match self.debug.repl.get(index)? {
            ReplElement::Output { value, count, .. } => Some((repl_output_text(value, *count), None)),
            ReplElement::Variable { variable, .. } => Some((variable_text(variable), None)),
            ReplElement::Evaluation { input, result: Some(evaluated), .. } if result => Some((evaluated.value.clone(), Some(input))),
            ReplElement::Evaluation { input, .. } => Some((input.clone(), None)),
        }
    }

    /// The shown console's elements that its filter and its find widget let through, with their index in `debug.repl`.
    fn listed_repl_elements(&self) -> Vec<(usize, &ReplElement)> {
        let (filter, find) = (parse_repl_filter(&self.debug_console.filter_query), self.repl_find_query());
        let mut elements = self.shown_repl_elements();
        elements.retain(|(_, element)| passes_repl_filter(&filter, element) && repl_find_keeps(find.as_ref(), element));
        elements
    }

    /// The listed elements' text from one (text index, byte offset) to another, as `TextSelection::to_text` gives it of
    /// the rows drawn.
    pub(super) fn repl_text_between(&self, start: (usize, usize), end: (usize, usize)) -> String {
        let mut selected = String::new();
        for (index, element) in self.listed_repl_elements() {
            if index < start.0 / 2 || index > end.0 / 2 {
                continue;
            }
            for (text_index, (text, separator)) in (index * 2..).zip(repl_element_texts(element)) {
                if text_index < start.0 || text_index > end.0 {
                    continue;
                }
                let from = if text_index == start.0 { start.1 } else { 0 };
                let to = if text_index == end.0 { end.1 } else { text.len() };
                if text_index > start.0 {
                    selected.push_str(separator);
                }
                let Some(text) = text.get(from..to) else { return String::new() };
                selected.push_str(text);
            }
        }
        selected
    }

    /// repl.ts `getVisibleContent`: the shown elements' text, each trimmed at its end, one per line.
    fn repl_visible_content(&self) -> String {
        let mut content = String::new();
        let mut push = |text: &str| {
            content.push_str(text.trim_end());
            content.push('\n');
        };
        for (_, element) in self.listed_repl_elements() {
            match element {
                ReplElement::Output { value, count, .. } => push(&repl_output_text(value, *count)),
                ReplElement::Variable { variable, .. } => push(&variable_text(variable)),
                ReplElement::Evaluation { input, result, .. } => {
                    push(input);
                    if let Some(result) = result {
                        push(&result.value);
                    }
                }
            }
        }
        content
    }

    /// repl.ts `debug.replCopy`: the selected text, else the row's; an evaluation's result is evaluated again with
    /// the `clipboard` context when the adapter `supportsClipboardContext` (`tryEvaluateAndCopy`).
    fn copy_repl_row(&mut self, args: Vec<Value>, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(selected));
            return;
        }
        let (Some(index), result) = (args.first().and_then(Value::as_u64), args.get(1) == Some(&json!(true))) else { return };
        let Some((text, expression)) = self.repl_row_text(index as usize, result) else { return };
        let text = strip_ansi(&text);
        let expression = expression.map(str::to_owned);
        let session_id = self.debug.focus.session.clone();
        let supported = session_id.as_deref().and_then(|id| self.debug.session(id)).is_some_and(|session| session.capabilities["supportsClipboardContext"] == true);
        let (Some(expression), Some(session_id), Some(frame), true) = (expression, session_id, self.debug.focus.frame, supported) else {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            return;
        };
        let reply = self.dap_request(&session_id, "evaluate", json!({ "expression": expression, "frameId": frame, "context": "clipboard" }));
        cx.spawn_in(window, async move |_, cx| {
            let copied = match reply.await {
                Ok(Ok(body)) => body["result"].as_str().map_or(text, str::to_owned),
                _ => text,
            };
            cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied))).ok();
        })
        .detach();
    }
}

/// debugModel.ts `Variable.toString`: `name: value`, the value alone without a name.
fn variable_text(variable: &Variable) -> String {
    match variable.name.is_empty() {
        true => variable.value.clone(),
        false => format!("{}: {}", variable.name, variable.value),
    }
}

/// replModel.ts `SimpleReplElement.toString`: the value once per time it was output in a row.
fn repl_output_text(value: &str, count: u32) -> String {
    let mut text = value.to_owned();
    for _ in 1..count {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(value);
    }
    text
}

pub(super) fn repl_element_session(element: &ReplElement) -> &str {
    match element {
        ReplElement::Output { session_id, .. } | ReplElement::Variable { session_id, .. } | ReplElement::Evaluation { session_id, .. } => session_id,
    }
}

fn repl_shape(element: &ReplElement) -> ReplShape {
    match element {
        ReplElement::Output { value, count, .. } => (1, *count as usize, value.len()),
        ReplElement::Variable { variable, .. } => (2, variable.value.len(), 0),
        ReplElement::Evaluation { result, .. } => (3, result.as_ref().map_or(0, |result| result.value.len() + 1), 0),
    }
}

/// replViewer.ts `ReplDelegate.estimateHeight`, for the characters that fit `width` where upstream takes 70 a line.
fn estimated_height(element: &ReplElement, width: f32) -> f32 {
    // Before the first layout there is no width.
    let line_length = if width > 0. { (width / CHAR_WIDTH).floor().max(1.) } else { f32::INFINITY };
    let wrapped_lines = |text: &str| -> f32 {
        let text = strip_ansi(text.strip_suffix('\n').unwrap_or(text));
        text.split('\n').map(|line| (line.chars().count().min(MAX_LINE_RENDER_LENGTH) as f32 / line_length).ceil().max(1.)).sum()
    };
    let lines = match element {
        ReplElement::Output { value, .. } => wrapped_lines(value),
        ReplElement::Variable { .. } => 1.,
        ReplElement::Evaluation { input, result: None, .. } => wrapped_lines(input),
        ReplElement::Evaluation { input, result: Some(_), .. } => wrapped_lines(input) + 1.,
    };
    lines * LINE_HEIGHT
}

/// The texts `repl_element` draws, each with what a copy puts before it.
fn repl_element_texts(element: &ReplElement) -> Vec<(String, &'static str)> {
    let value = |variable: &Variable| truncate_long_lines(&variable.value, MAX_LINE_RENDER_LENGTH).into_owned();
    match element {
        ReplElement::Output { value, .. } => {
            let runs = crate::debug::ansi::parse(value.strip_suffix('\n').unwrap_or(value), Some(MAX_LINE_RENDER_LENGTH));
            vec![(runs.into_iter().map(|(run, _)| run).collect(), "\n")]
        }
        ReplElement::Variable { variable, .. } if variable.name.is_empty() => vec![(value(variable), "\n")],
        ReplElement::Variable { variable, .. } if variable.value.is_empty() => vec![(variable.name.clone(), "\n")],
        ReplElement::Variable { variable, .. } => vec![(format!("{} =", variable.name), "\n"), (value(variable), "")],
        ReplElement::Evaluation { input, result, .. } => {
            let input = truncate_long_lines(input, MAX_LINE_RENDER_LENGTH).into_owned();
            std::iter::once(input).chain(result.iter().map(value)).map(|text| (text, "\n")).collect()
        }
    }
}

/// replFilter.ts `ReplFilter.filter`: inputs, results and variables always show; an output shows unless an
/// `!exclude` term matches it, and, when include terms exist, only if one of them matches.
fn passes_repl_filter(filter: &[(bool, String)], element: &ReplElement) -> bool {
    let ReplElement::Output { value, source, count, .. } = element else { return true };
    if filter.is_empty() {
        return true;
    }
    let text = repl_output_label(value, source.as_ref().map(|(path, _)| path.as_str()), *count);
    let mut include_present = false;
    let mut include_matched = false;
    for (exclude, query) in filter {
        let matched = crate::filters::matches_fuzzy(query, &text).is_some();
        if *exclude && matched {
            return false;
        }
        if !exclude {
            include_present = true;
            include_matched |= matched;
        }
    }
    !include_present || include_matched
}

/// `ReplFilter.filterQuery`: comma separated terms outside globs, `!` excludes, a leading `\\` escapes either.
fn parse_repl_filter(query: &str) -> Vec<(bool, String)> {
    let mut terms = Vec::new();
    for term in files::glob::split_glob_aware(query.trim(), ',') {
        let term = term.trim();
        if let Some(escaped) = term.strip_prefix('\\') {
            terms.push((false, escaped.to_owned()));
        } else if let Some(excluded) = term.strip_prefix('!') {
            terms.push((true, excluded.to_owned()));
        } else if !term.is_empty() {
            terms.push((false, term.to_owned()));
        }
    }
    terms
}

/// The text without its escape sequences, for views that draw no ANSI styles.
pub(super) fn strip_ansi(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        result.push(c);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::TestAppContext;
    use serde_json::Value;

    use super::*;

    #[gpui::test]
    fn output_draws_its_sgr_styles_with_the_themes_ansi_colors(cx: &mut TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        // replViewer.test.ts: a huge line renders its first 10,000 characters and an ellipsis; one cut at an escape
        // sequence keeps the sequence whole.
        let huge = workbench.read_with(cx, |workbench, _| workbench.ansi_output(&"A".repeat(100_000)).0);
        assert_eq!(huge.chars().count(), 10_001);
        let cut = workbench.read_with(cx, |workbench, _| workbench.ansi_output(&format!("{}\u{1b}[31m{}\nhello", "a".repeat(9_998), "b".repeat(10))).0);
        assert!(cut.ends_with("aaabb\u{2026}\nhello"), "{}", &cut[9_990..]);
        let (text, highlights) = workbench.read_with(cx, |workbench, _| workbench.ansi_output("ok \u{1b}[1;31mfailed\u{1b}[0m done"));
        assert_eq!(text, "ok failed done");
        assert_eq!(highlights.len(), 1);
        let (range, style) = &highlights[0];
        assert_eq!(&text[range.clone()], "failed");
        assert_eq!(style.font_weight, Some(gpui::FontWeight::BOLD));
        let red = workbench.read_with(cx, |workbench, _| crate::terminal::colors::TerminalColors::new(&workbench.theme).palette[1]);
        let red = workbench.read_with(cx, |workbench, _| crate::terminal::colors::ensure_contrast_ratio(workbench.color("panel.background"), red, 4.).unwrap_or(red));
        assert_eq!(style.color, Some(red.into()));
    }

    fn workbench(cx: &mut TestAppContext) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx))
    }

    fn output(session_id: &str, value: &str) -> ReplElement {
        ReplElement::Output { session_id: session_id.into(), value: value.into(), severity: Severity::Info, source: None, count: 1 }
    }

    fn session(id: &str, parent: Option<&str>, repl: &str) -> crate::debug::session::Session {
        let mut session = crate::debug::session::Session::new(id.into(), 1, json!({ "type": "node", "name": id }), json!({}), None, json!({ "repl": repl }));
        session.parent = parent.map(str::to_owned);
        session
    }

    #[gpui::test]
    fn the_filter_keeps_include_matches_drops_exclude_matches_and_always_shows_evaluations(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update(cx, |workbench, _| {
            workbench.debug.repl = vec![output("s", "server started"), output("s", "request failed"), output("s", "!literal bang"), ReplElement::Evaluation { id: 0, session_id: "s".into(), input: "1+1".into(), result: None }];
            let shown = |workbench: &mut Workbench, query: &str| {
                workbench.debug_console.filter_query = query.into();
                workbench.repl_rows().rows.iter().map(|row| row.passes_filter).collect::<Vec<_>>()
            };
            assert_eq!(shown(workbench, ""), [true, true, true, true]);
            assert_eq!(shown(workbench, "server"), [true, false, false, true]);
            assert_eq!(shown(workbench, "STARTED, failed"), [true, true, false, true]);
            assert_eq!(shown(workbench, "!failed"), [true, false, true, true]);
            assert_eq!(shown(workbench, "\\!literal"), [false, false, true, true]);
        });
    }

    #[gpui::test]
    fn the_find_widget_filters_the_console_and_says_when_nothing_matches(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = vec![output("s", "server started"), output("s", "request failed"), ReplElement::Evaluation { id: 0, session_id: "s".into(), input: "failures".into(), result: None }];
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
            drop(workbench.execute_command("repl.action.find", Vec::new(), window, cx));
            assert!(workbench.debug_console.find.focus.is_focused(window));
            workbench.edit_repl_find_input(|input| input.set_value("fail".into()), cx);
            let keeps = |workbench: &Workbench| workbench.debug.repl.iter().map(|element| repl_find_keeps(workbench.repl_find_query().as_ref(), element)).collect::<Vec<_>>();
            assert_eq!(keeps(workbench), [true, true, true], "highlight mode keeps every element");
            workbench.toggle_repl_find(true, cx);
            assert_eq!(keeps(workbench), [false, true, true]);
            let variable = Variable { name: "failed".into(), value: "fail".into(), ..Default::default() };
            assert_eq!(workbench.repl_find_name_highlights(&variable), [0..4], "only the name's match, not the value's");
            let message = |workbench: &Workbench| workbench.repl_find_message(&workbench.debug.repl.iter().collect::<Vec<_>>());
            assert_eq!(message(workbench), None);
            workbench.edit_repl_find_input(|input| input.set_value("zzz".into()), cx);
            assert_eq!(message(workbench).as_deref(), Some("No results found."));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("tree-find-input").is_some());
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.close_repl_find(window, cx);
            assert_eq!(workbench.debug.repl.iter().filter(|element| repl_find_keeps(workbench.repl_find_query().as_ref(), element)).count(), 3);
            assert!(workbench.debug_console.focus.is_focused(window));
            drop(workbench.execute_command("repl.action.find", Vec::new(), window, cx));
            assert_eq!(workbench.debug_console.find.input.value, "zzz", "a reopened widget starts with the last pattern");
        });
    }

    #[gpui::test]
    fn the_filter_text_and_history_persist_in_workspace_storage(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.edit_debug_console_filter(|input| input.set_value("server".into()), window, cx));
        cx.executor().advance_clock(std::time::Duration::from_millis(300));
        cx.run_until_parked();
        workbench.update(cx, |workbench, _| {
            assert_eq!(workbench.debug_console.filter_query, "server");
            let storage = workbench.workspace_storage.lock().unwrap();
            assert_eq!(storage.get(FILTER_VALUE_STORAGE_KEY), Some("server"));
            assert_eq!(storage.get(FILTER_HISTORY_STORAGE_KEY), Some(r#"["server"]"#));
        });
        workbench.update(cx, |workbench, _| {
            workbench.debug_console.filter_query.clear();
            workbench.restore_debug_console_state();
            assert_eq!(workbench.debug_console.filter.value, "server");
            assert_eq!(workbench.debug_console.filter_query, "server");
        });
    }

    #[gpui::test]
    fn the_input_history_is_stored_in_the_workspace_and_walked_after_a_restore(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            for expression in ["a", "b", "a"] {
                workbench.debug_console.input.set_value(expression.into());
                drop(workbench.execute_command("repl.action.acceptInput", Vec::new(), window, cx));
            }
            assert_eq!(workbench.workspace_storage.lock().unwrap().get(HISTORY_STORAGE_KEY), Some(r#"["b","a"]"#));
            workbench.debug_console.history = HistoryNavigator::new(Vec::new(), 100);
            workbench.restore_debug_console_state();
            let mut walked = Vec::new();
            for back in [true, true, true, false, false] {
                workbench.walk_repl_history(back, cx);
                walked.push(workbench.debug_console.input.value.clone());
            }
            assert_eq!(walked, ["a", "b", "b", "a", ""]);
        });
    }

    #[gpui::test]
    fn the_console_shows_the_focused_sessions_elements_with_merged_children_and_the_picker_focuses_another(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update(cx, |workbench, _| {
            workbench.debug.sessions = vec![session("a", None, "separate"), session("a-child", Some("a"), "mergeWithParent"), session("b", None, "separate")];
            workbench.debug.repl = vec![output("a", "from a"), output("a-child", "from a's child"), output("b", "from b")];
            workbench.debug.focus.session = Some("a-child".into());
            let shown: Vec<_> = workbench.shown_repl_elements().into_iter().map(|(_, element)| element.clone()).collect();
            assert_eq!(shown.len(), 2);
            assert!(matches!(&shown[1], ReplElement::Output { value, .. } if value == "from a's child"));
            let names: Vec<_> = workbench.repl_sessions().iter().map(|session| session.id.clone()).collect();
            assert_eq!(names, ["a", "b"]);
        });
        workbench.update_in(cx, |workbench, window, cx| workbench.select_repl("b", window, cx));
        workbench.update(cx, |workbench, _| {
            assert_eq!(workbench.debug.focus.session.as_deref(), Some("b"));
            assert!(matches!(workbench.shown_repl_elements()[..], [(_, ReplElement::Output { value, .. })] if value == "from b"));
        });
    }

    #[gpui::test]
    fn an_ended_session_stays_in_the_picker_until_cleared_or_started_again(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        let started = |id: &str, handle: u32| crate::debug::session::Session::new(id.into(), handle, json!({ "type": "node", "name": id.to_uppercase() }), json!({}), None, json!({}));
        let ids = |sessions: Vec<&crate::debug::session::Session>| sessions.iter().map(|session| session.id.clone()).collect::<Vec<_>>();
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.sessions = vec![started("a", 1), started("b", 2), started("c", 3)];
            workbench.debug.repl = vec![output("a", "from a"), output("b", "from b"), output("c", "from c")];
            workbench.debug.focus.session = Some("a".into());
            workbench.session_ended("a", window, cx);
            assert_eq!(ids(workbench.repl_sessions()), ["a", "b", "c"]);
            workbench.select_repl("a", window, cx);
            assert!(matches!(workbench.shown_repl_elements()[..], [(_, ReplElement::Output { value, .. })] if value == "from a"));
            drop(workbench.execute_command("workbench.debug.panel.action.clearReplAction", Vec::new(), window, cx));
            assert_eq!(ids(workbench.repl_sessions()), ["b", "c"]);
            assert_eq!(workbench.debug.repl.len(), 2);
            workbench.session_ended("b", window, cx);
            workbench.debug.add_session(started("b", 4));
            assert_eq!(ids(workbench.repl_sessions()), ["c", "b"]);
            assert!(matches!(workbench.debug.repl[..], [ReplElement::Output { ref value, .. }] if value == "from c"));
        });
    }

    fn workbench_with_host(cx: &mut TestAppContext) -> (gpui::Entity<Workbench>, std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, &mut gpui::VisualTestContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx));
        (workbench, receiver, cx)
    }

    fn running(capabilities: Value) -> crate::debug::session::Session {
        let mut session = crate::debug::session::Session::new("a".into(), 7, json!({ "type": "node", "name": "A", "request": "launch" }), json!({}), None, json!({}));
        session.capabilities = capabilities;
        session.initialized = true;
        session
    }

    /// The `$sendDAMessage` requests and `$startDASession` session DTOs sent so far.
    fn adapter_traffic(receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>) -> (Vec<Value>, Vec<(Value, Value)>) {
        let (mut requests, mut starts) = (Vec::new(), Vec::new());
        for message in receiver.try_iter() {
            match message.method {
                "$sendDAMessage" => requests.push(message.args[1].clone()),
                "$startDASession" => starts.push((message.args[0].clone(), message.args[1].clone())),
                _ => {}
            }
        }
        (requests, starts)
    }

    #[gpui::test]
    fn an_adapter_restart_relaunches_the_same_session_and_keeps_its_console(cx: &mut TestAppContext) {
        let (workbench, receiver, cx) = workbench_with_host(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.sessions = vec![running(json!({}))];
            workbench.debug.repl = vec![output("a", "before the restart")];
            workbench.debug.focus.session = Some("a".into());
            drop(workbench.restart_session("a".into(), Some(json!({ "port": 9229 })), window, cx));
        });
        cx.run_until_parked();
        cx.executor().advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        cx.executor().advance_clock(std::time::Duration::from_millis(300));
        cx.run_until_parked();
        let (requests, starts) = adapter_traffic(&receiver);
        assert_eq!(requests[0]["command"], "disconnect");
        assert_eq!(requests[0]["arguments"], json!({ "restart": true, "terminateDebuggee": false }));
        let [(handle, dto)] = &starts[..] else { panic!("one relaunch, got {starts:?}") };
        assert_ne!(handle, &json!(7));
        assert_eq!(dto["id"], "a");
        assert_eq!(dto["configuration"]["__restart"], json!({ "port": 9229 }));
        workbench.update(cx, |workbench, _| {
            assert_eq!(workbench.debug.sessions.iter().map(|session| session.id.as_str()).collect::<Vec<_>>(), ["a"]);
            assert!(matches!(workbench.debug.repl[..], [ReplElement::Output { ref value, .. }] if value == "before the restart"));
        });
    }

    #[gpui::test]
    fn the_restart_command_clears_the_console_and_sends_restart_when_the_adapter_supports_it(cx: &mut TestAppContext) {
        let (workbench, receiver, cx) = workbench_with_host(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.sessions = vec![running(json!({ "supportsRestartRequest": true }))];
            workbench.debug.repl = vec![output("a", "before the restart")];
            workbench.debug.focus.session = Some("a".into());
            drop(workbench.execute_command("workbench.action.debug.restart", Vec::new(), window, cx));
        });
        cx.run_until_parked();
        let (requests, starts) = adapter_traffic(&receiver);
        assert_eq!(requests.iter().map(|request| request["command"].clone()).collect::<Vec<_>>(), [json!("restart")]);
        assert_eq!(requests[0]["arguments"]["arguments"]["name"], "A");
        assert!(starts.is_empty());
        workbench.update(cx, |workbench, _| assert!(workbench.debug.repl.is_empty()));
    }

    /// repl.css `user-select: text`: a drag across the rows selects their text and Copy copies it; a click without a
    /// drag gives the input the focus (repl.ts `tree.onMouseClick`).
    #[gpui::test]
    fn a_drag_selects_the_consoles_text_and_copy_copies_it(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = vec![output("s", "first line\n"), ReplElement::Evaluation { id: 0, session_id: "s".into(), input: "1 + 1".into(), result: Some(Variable { value: "2".into(), ..Default::default() }) }];
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("repl-element-0").expect("drawn");
        let evaluation = cx.debug_bounds("repl-element-1").expect("drawn");
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(first.origin + gpui::point(px(1.), px(8.)), gpui::MouseButton::Left, none);
        cx.simulate_mouse_move(evaluation.bottom_right() - gpui::point(px(1.), px(4.)), gpui::MouseButton::Left, none);
        cx.simulate_mouse_up(evaluation.bottom_right() - gpui::point(px(1.), px(4.)), gpui::MouseButton::Left, none);
        workbench.update_in(cx, |workbench, window, _| {
            assert_eq!(workbench.text_selection.to_text(), "first line\n1 + 1\n2");
            assert!(workbench.debug_console.focus.is_focused(window), "a selection keeps the focus off the input");
        });
        // The test workbench loads no keybindings: Cmd+C runs this command.
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("editor.action.clipboardCopyAction", Vec::new(), window, cx)));
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("first line\n1 + 1\n2"));
        cx.simulate_click(first.origin + gpui::point(px(30.), px(8.)), none);
        workbench.update_in(cx, |workbench, window, _| {
            assert_eq!(workbench.text_selection.to_text(), "");
            assert!(workbench.debug_console.input_focus.is_focused(window));
        });
    }

    /// repl.ts's `MenuId.DebugConsoleContext` actions: Copy copies the row without its escape sequences when nothing
    /// is selected, Copy All the shown rows (`getVisibleContent`).
    #[gpui::test]
    fn the_context_menu_copies_the_row_or_every_shown_row(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let repeated = ReplElement::Output { session_id: "s".into(), value: "again".into(), severity: Severity::Info, source: None, count: 2 };
            workbench.debug.repl = vec![output("s", "\u{1b}[31mred\u{1b}[0m  \n"), output("other", "hidden"), repeated];
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("repl-element-0").expect("drawn");
        cx.simulate_mouse_down(first.center(), gpui::MouseButton::Right, gpui::Modifiers::none());
        let (titles, args) = workbench.read_with(cx, |workbench, _| {
            let menu = workbench.context_menu.as_ref().expect("a context menu shows");
            let title = |action: &crate::menus::MenuAction| match action {
                crate::menus::MenuAction::Command { title, enabled: true, .. } => title.clone(),
                crate::menus::MenuAction::Command { title, .. } => format!("({title})"),
                _ => "---".into(),
            };
            (menu.levels[0].actions.iter().map(title).collect::<Vec<_>>(), menu.args.clone())
        });
        assert_eq!(titles, ["Copy", "Copy All", "(Paste)", "---", "Collapse All", "Clear Console", "Debug Console: Focus Find"]);
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("debug.replCopy", args, window, cx)));
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("red  \n"));
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.debug.action.copyAll", Vec::new(), window, cx)));
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("\u{1b}[31mred\u{1b}[0m\nagain\nagain\n"));
    }

    /// repl.ts `tryEvaluateAndCopy`: Copy on an evaluation's result evaluates its expression again with the
    /// `clipboard` context when the adapter supports it.
    #[gpui::test]
    fn copy_on_a_result_evaluates_it_for_the_clipboard(cx: &mut TestAppContext) {
        let (workbench, receiver, cx) = workbench_with_host(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.sessions = vec![running(json!({ "supportsClipboardContext": true }))];
            workbench.debug.focus = super::super::debug_service::DebugFocus { session: Some("a".into()), thread: Some(1), frame: Some(3) };
            workbench.debug.repl = vec![ReplElement::Evaluation { id: 0, session_id: "a".into(), input: "user".into(), result: Some(Variable { value: "{…}".into(), ..Default::default() }) }];
            drop(workbench.execute_command("debug.replCopy", vec![json!(0), json!(true)], window, cx));
        });
        cx.run_until_parked();
        let (requests, _) = adapter_traffic(&receiver);
        let evaluate = requests.iter().find(|request| request["command"] == "evaluate").expect("an evaluate request");
        assert_eq!(evaluate["arguments"], json!({ "expression": "user", "frameId": 3, "context": "clipboard" }));
    }

    /// repl.css `.word-wrap .monaco-tl-contents`: a long output wraps, and the row below starts under its last line,
    /// also once the rows overflow the panel (a flex item shrinks to its `min-height` there).
    #[gpui::test]
    fn a_wrapped_output_pushes_the_next_row_down(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        let long = "Another exception was thrown: Assertion failed: file:///Volumes/Dados/Dev/flutter_bin/flutter/packages/flutter/lib/src/widgets/framework.dart:5940:12\n";
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = [long, "next\n"].repeat(20).into_iter().map(|value| output("s", value)).collect();
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        // The console opens on its last rows.
        let long = cx.debug_bounds("repl-element-38").expect("drawn");
        let next = cx.debug_bounds("repl-element-39").expect("drawn");
        assert!(long.size.height >= px(17.) * 2., "the long output wraps: {long:?}");
        assert!(next.top() >= long.bottom(), "{next:?} under {long:?}");
    }

    /// repl.ts `revealLastElement`: output appended at the bottom stays in view, output appended while the user
    /// reads earlier lines does not move the tree, and scrolling back to the bottom resumes following.
    #[gpui::test]
    fn new_output_follows_the_bottom_until_the_user_scrolls_up(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = (0..60).map(|index| output("s", &format!("line {index}"))).collect();
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        let scroll = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| (f32::from(workbench.debug_console.scroll.offset().y), f32::from(workbench.debug_console.scroll.max_offset().y)));
        let (offset, max) = scroll(cx);
        assert!(max > 0. && offset == -max, "the console opens on its last output: offset {offset}, max {max}");
        // Reading earlier output: new lines leave the tree where it is, even when they arrive before the
        // draw that would see the scroll up.
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), px(0.)));
            workbench.debug.repl.push(output("s", "while reading"));
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, _) = scroll(cx);
        assert_eq!(offset, 0., "output appended while scrolled up does not move the tree");
        // Back at the bottom, the next output is followed again.
        workbench.update(cx, |workbench, cx| {
            let max = workbench.debug_console.scroll.max_offset().y;
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), -max));
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            workbench.debug.repl.push(output("s", "followed"));
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "output appended at the bottom stays in view");
        let last = cx.debug_bounds("repl-element-61").expect("drawn");
        assert!(last.bottom() <= px(768.), "the last output is in the window: {last:?}");
        // A continuation chunk grows the last element without adding one; its new rows are followed.
        workbench.update(cx, |workbench, cx| {
            if let Some(ReplElement::Output { value, .. }) = workbench.debug.repl.last_mut() {
                value.push_str(&"\ncontinued".repeat(10));
            }
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "a continuation chunk at the bottom stays in view");
        // Scrolling up by less than the height the followed output added pauses following instead of
        // snapping back to the bottom on the next draw.
        workbench.update(cx, |workbench, cx| {
            let max = workbench.debug_console.scroll.max_offset().y;
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), -max + px(10.)));
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max + 10., "a small scroll up after followed output does not snap back");
        workbench.update(cx, |workbench, cx| {
            let max = workbench.debug_console.scroll.max_offset().y;
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), -max));
            cx.notify();
        });
        cx.run_until_parked();
        // A height change without an element change reveals the bottom only from the bottom.
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.find.open = true;
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "the find padding does not push the last output out of view");
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.find.open = false;
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, _) = scroll(cx);
        assert_eq!(offset, 0., "a height change while scrolled up does not move the tree");
        // A session or filter change reveals the last element even while scrolled up.
        workbench.update(cx, |workbench, cx| {
            workbench.debug.repl.extend((0..60).map(|index| output("t", &format!("other {index}"))));
            workbench.debug_console.selected_session = Some("t".into());
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "switching the session reveals its last output");
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.filter_query = "other".into();
            cx.notify();
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "changing the filter reveals the last output");
        // An accepted evaluation is revealed even when its result and later output land before the draw.
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.selected_session = Some("s".into());
            workbench.debug.focus.session = Some("s".into());
            workbench.debug_console.filter_query.clear();
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(gpui::point(px(0.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.evaluate_in_repl("1+1".into(), window, cx);
            if let Some(ReplElement::Evaluation { result, .. }) = workbench.debug.repl.last_mut() {
                *result = Some(Variable { value: "2".into(), ..Variable::default() });
            }
            workbench.debug.repl.push(output("s", "after the evaluation"));
        });
        cx.run_until_parked();
        let (offset, max) = scroll(cx);
        assert_eq!(offset, -max, "an accepted evaluation is revealed with its fast result");
    }

    fn scroll_console(workbench: &gpui::Entity<Workbench>, top: f32, cx: &mut gpui::VisualTestContext) {
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.scroll.set_offset(point(px(0.), px(-top)));
            cx.notify();
        });
        cx.run_until_parked();
    }

    fn row(index: usize, cx: &mut gpui::VisualTestContext) -> Option<Bounds<Pixels>> {
        cx.debug_bounds(super::super::tree_view::static_id(&format!("repl-element-{index}")))
    }

    fn set_maximum_lines(workbench: &Workbench, lines: usize) {
        let user = std::env::temp_dir().join(format!("{}-{}", crate::test_name(), std::process::id()));
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("settings.json"), json!({ "debug.console.maximumLines": lines }).to_string()).unwrap();
        *workbench.settings.lock().unwrap() = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user.clone(), None);
        std::fs::remove_dir_all(user).unwrap();
        assert_eq!(workbench.repl_maximum(), lines);
    }

    /// xorshift64.
    fn next_random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed as usize
    }

    /// listView.ts `render`: only the rows in view are built, each where it is with all of them built. A tree that loses
    /// rows to the find widget while scrolled down shows the rows left.
    #[gpui::test]
    fn the_console_builds_only_the_rows_in_view(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = (0..2000).map(|index| output("s", &format!("line {index}"))).collect();
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        let (tree, max) = workbench.read_with(cx, |workbench, _| (workbench.debug_console.scroll.bounds(), f32::from(workbench.debug_console.scroll.max_offset().y)));
        assert_eq!(max, 2000. * LINE_HEIGHT + 8. - f32::from(tree.size.height), "the rows out of view keep their height");
        assert!(row(1999, cx).is_some_and(|last| last.bottom() <= tree.bottom()), "the console opens on its last row");
        assert!(row(1900, cx).is_none() && row(0, cx).is_none(), "a row out of view is not built");
        scroll_console(&workbench, 17_000., cx);
        assert_eq!(row(1000, cx).expect("in view").top(), tree.top() + px(4.));
        assert!(row(900, cx).is_none() && row(1999, cx).is_none());
        cx.update(|window, cx| {
            workbench.update(cx, |workbench, cx| {
                workbench.debug_console.find.open = true;
                workbench.debug_console.find.filter_mode = Some(true);
                workbench.edit_repl_find_input(|input| input.set_value("line 199".into()), cx);
            });
            // The first frame already has the 29 fuzzy matches, though they fill more than the view and end above where
            // it was scrolled.
            drop(window.draw(cx));
            assert_eq!(workbench.read(cx).text_selection.drawn_texts(REPL_TEXTS), 29);
        });
        workbench.update(cx, |workbench, cx| {
            workbench.debug_console.find.fuzzy = Some(false);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(row(199, cx).expect("the first match").top(), tree.top() + px(34.));
        assert!(row(1999, cx).is_some() && row(1000, cx).is_none());
    }

    /// listView.ts `_rerender` keeps the row at the top of the view in place: scrolling through output whose wrapped
    /// lines were never laid out moves the rows by the scroll alone, without a gap or an overlap between them.
    #[gpui::test]
    fn scrolling_through_wrapped_output_moves_the_rows_by_the_scroll_alone(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        let mut seed = 20;
        // Long words end their lines early, so the estimated heights are too low.
        let mut line = || (0..next_random(&mut seed) % 12).map(|_| "w".repeat(next_random(&mut seed) % 70 + 1)).collect::<Vec<_>>().join(" ");
        let elements: Vec<_> = (0..200).map(|_| output("s", &line())).collect();
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = elements;
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        let tree = workbench.read_with(cx, |workbench, _| workbench.debug_console.scroll.bounds());
        let in_view = |cx: &mut gpui::VisualTestContext| {
            let rows: Vec<_> = (0..200).filter_map(|index| Some((index, row(index, cx)?))).filter(|(_, row)| row.bottom() > tree.top() && row.top() < tree.bottom()).collect();
            for pair in rows.windows(2) {
                assert_eq!((pair[1].0, pair[1].1.top()), (pair[0].0 + 1, pair[0].1.bottom()), "the rows follow each other");
            }
            rows
        };
        let top = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| -f32::from(workbench.debug_console.scroll.offset().y));
        let mut before = in_view(cx);
        assert_eq!(before.last().expect("rows in view").1.bottom() + px(4.), tree.bottom(), "the console opens on its last row");
        let mut wrapped = 0;
        while top(cx) > 40. {
            scroll_console(&workbench, top(cx) - 40., cx);
            let after = in_view(cx);
            assert!(after[0].1.top() <= tree.top() + px(4.) && after.last().unwrap().1.bottom() >= tree.bottom() - px(44.), "the rows fill the view");
            for (index, row) in &after {
                wrapped += usize::from(row.size.height > px(LINE_HEIGHT));
                if let Some((_, earlier)) = before.iter().find(|(earlier, _)| earlier == index) {
                    assert_eq!(row.top(), earlier.top() + px(40.), "row {index} moved by the scroll");
                }
            }
            before = after;
        }
        assert!(wrapped > 100, "the output wraps");
        scroll_console(&workbench, 0., cx);
        assert_eq!((in_view(cx)[0].0, in_view(cx)[0].1.top()), (0, tree.top() + px(4.)));
    }

    /// A selection keeps its rows when they scroll out of view, and copies as it does with all of them drawn.
    #[gpui::test]
    fn a_selection_copies_the_rows_out_of_view(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        cx.simulate_resize(gpui::size(px(1024.), px(768.)));
        let result = |name: &str, value: &str| Variable { name: name.into(), value: value.into(), ..Default::default() };
        let mut elements = vec![
            output("s", "a \u{1b}[31mred\u{1b}[0m line\n"),
            ReplElement::Variable { session_id: "s".into(), variable: result("obj", "{…}"), severity: Severity::Info },
            ReplElement::Variable { session_id: "s".into(), variable: result("", "bare"), severity: Severity::Info },
            ReplElement::Evaluation { id: 0, session_id: "s".into(), input: "1 + 1".into(), result: Some(result("", "2")) },
        ];
        elements.extend((4..400).map(|index| output("s", &format!("line {index}\n"))));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = elements;
            workbench.debug_console.selected_session = Some("s".into());
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        scroll_console(&workbench, 0., cx);
        let none = gpui::Modifiers::none();
        let from = row(0, cx).expect("in view").origin + point(px(1.), px(8.));
        let to = row(4, cx).expect("in view").bottom_right() - point(px(1.), px(4.));
        cx.simulate_mouse_down(from, MouseButton::Left, none);
        cx.simulate_mouse_move(to, MouseButton::Left, none);
        cx.simulate_mouse_up(to, MouseButton::Left, none);
        let head = "a red line\nobj ={…}\nbare\n1 + 1\n2";
        let drawn = workbench.read_with(cx, |workbench, _| (workbench.text_selection.to_text(), workbench.selected_text()));
        assert_eq!(drawn, (format!("{head}\nline 4"), format!("{head}\nline 4")));

        scroll_console(&workbench, 1e6, cx);
        assert!(row(0, cx).is_none(), "the selection's start is out of view");
        let end = row(399, cx).expect("in view").bottom_right() - point(px(1.), px(4.));
        cx.simulate_mouse_down(end, MouseButton::Left, gpui::Modifiers::shift());
        let all = (4..400).fold(head.to_owned(), |text, index| format!("{text}\nline {index}"));
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.selected_text()), all);
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("editor.action.clipboardCopyAction", Vec::new(), window, cx)));
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(all));
    }

    /// replModel.ts `addReplElement`, against a model that drops the oldest element at each one added: every console shows
    /// its newest `debug.console.maximumLines`, and what it dropped leaves the memory.
    #[gpui::test]
    fn a_console_shows_its_newest_maximum_lines(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update(cx, |workbench, cx| {
            set_maximum_lines(workbench, 8);
            workbench.debug.sessions = vec![session("a", None, "separate"), session("a-child", Some("a"), "mergeWithParent"), session("b", None, "separate")];
            let mut model = std::collections::HashMap::from([("a", Vec::new()), ("b", Vec::new())]);
            let mut seed = 7;
            for step in 0..600 {
                // Long runs of one session, so that a console overflows while the other one is quiet.
                let sessions = if step / 50 % 2 == 0 { ["a", "a-child", "a"] } else { ["b", "b", "a-child"] };
                let session = sessions[next_random(&mut seed) % 3];
                let line = format!("{step}\n");
                workbench.append_to_repl(session, &line, Severity::Info, None, cx);
                let lines = model.get_mut(if session == "b" { "b" } else { "a" }).unwrap();
                lines.push(line);
                if lines.len() > 8 {
                    lines.remove(0);
                }
                for (console, lines) in &model {
                    workbench.debug_console.selected_session = Some((*console).to_owned());
                    let shown: Vec<_> = workbench.shown_repl_elements().into_iter().map(|(_, element)| repl_element_texts(element)[0].0.clone() + "\n").collect();
                    assert_eq!(&shown, lines, "console {console} at step {step}");
                }
                assert!(workbench.debug.repl.len() <= 24, "{} elements in memory", workbench.debug.repl.len());
            }
        });
    }

    /// The elements a console drops shift the others' indices: a selection stays on its texts, a pending evaluation
    /// takes its own result, also after Clear Console.
    #[gpui::test]
    fn dropped_elements_leave_the_selection_and_pending_results_in_place(cx: &mut TestAppContext) {
        use super::super::variable_menu::tests::{respond, sent_request, stopped_session};
        let (workbench, cx, host) = stopped_session(cx, json!({}));
        let evaluate = |expression: &str, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            host.try_iter().for_each(drop);
            workbench.update_in(cx, |workbench, window, cx| workbench.evaluate_in_repl(expression.into(), window, cx));
            cx.run_until_parked();
            sent_request(&host, "evaluate")
        };
        let results = |cx: &mut gpui::VisualTestContext| {
            workbench.read_with(cx, |workbench, _| {
                let result = |element: &ReplElement| match element {
                    ReplElement::Evaluation { input, result, .. } => Some((input.clone(), result.as_ref().map(|result| result.value.clone()))),
                    _ => None,
                };
                workbench.debug.repl.iter().filter_map(result).collect::<Vec<_>>()
            })
        };
        let append = |lines: std::ops::Range<usize>, cx: &mut gpui::VisualTestContext| {
            workbench.update(cx, |workbench, cx| lines.for_each(|line| workbench.append_to_repl("s", &format!("line {line}\n"), Severity::Info, None, cx)));
        };
        workbench.update(cx, |workbench, _| set_maximum_lines(workbench, 8));
        append(0..7, cx);
        let first = evaluate("first", cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.open_debug_console(false, window, cx));
        cx.run_until_parked();
        let last = row(6, cx).expect("in view");
        cx.simulate_click(last.origin + point(px(1.), px(8.)), gpui::Modifiers::none());
        cx.simulate_mouse_down(last.bottom_right() - point(px(1.), px(4.)), MouseButton::Left, gpui::Modifiers::shift());
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.selected_text()), "line 6");
        append(7..12, cx);
        assert!(workbench.read_with(cx, |workbench, _| workbench.debug.repl.len()) < 13, "the console dropped elements");
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.selected_text()), "line 6");
        respond(&workbench, cx, &first, true, json!({ "result": "1", "variablesReference": 0 }));
        assert_eq!(results(cx), [("first".to_owned(), Some("1".to_owned()))]);

        let cleared = evaluate("cleared", cx);
        workbench.update(cx, |workbench, _| workbench.clear_repl());
        let last = evaluate("last", cx);
        respond(&workbench, cx, &cleared, true, json!({ "result": "2", "variablesReference": 0 }));
        assert_eq!(results(cx), [("last".to_owned(), None)], "a cleared evaluation's result goes nowhere");
        respond(&workbench, cx, &last, true, json!({ "result": "3", "variablesReference": 0 }));
        assert_eq!(results(cx), [("last".to_owned(), Some("3".to_owned()))]);
    }

    /// What the console knows of its elements is by index: output after Clear Console is filtered by its own text.
    #[gpui::test]
    fn output_after_a_clear_is_filtered_anew(cx: &mut TestAppContext) {
        let (workbench, cx) = workbench(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.debug.repl = vec![output("s", "one a\n"), output("s", "two b\n")];
            workbench.debug_console.selected_session = Some("s".into());
            workbench.debug_console.filter_query = "one".into();
            workbench.open_debug_console(true, window, cx);
        });
        cx.run_until_parked();
        assert!(row(0, cx).is_some() && row(1, cx).is_none());
        workbench.update(cx, |workbench, cx| {
            workbench.clear_repl();
            for line in ["two c\n", "one d\n"] {
                workbench.append_to_repl("s", line, Severity::Info, None, cx);
            }
        });
        cx.run_until_parked();
        assert!(row(0, cx).is_none() && row(1, cx).is_some());
    }
}
