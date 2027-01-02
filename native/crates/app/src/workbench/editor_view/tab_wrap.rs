//! Wrapped tabs (`workbench.editor.wrapTabs`, multiEditorTabsControl.ts `doLayoutTabsWrapping`): with the setting on
//! and the tabs wider than their bar, they wrap over rows when every tab fits a row and the rows fit the group. The rows
//! above the last show their tabs as the pinned tabs' own bar does (`connected-tab-upper-row`), the last row keeps the
//! connected tabs and the editor actions at its end.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::{Context, Div, Window, canvas, div, prelude::*, px};

use super::super::Workbench;
use super::super::add_tab::AddTabPlace;
use super::super::editor_groups::TabBar;
use super::{EditorTabs, TabRow, TabSizing, TabStyle};
use super::tab_scroll::{FIT_TAB_MAX_WIDTH, TabWidth};
use crate::contextkey::KeyContext;
use crate::workbench::part_view::redraw_after_frame;

#[cfg(test)]
mod tests;

/// connectedEditorTabs.css: the wrapped strip's 2px padding at the top and the start, and the 1px under the last row.
const CONNECTED_PADDING: f32 = 2.;
/// tabs.css: a tab's 8px before its label, the inset of a `+` alone on its row.
const TAB_LABEL_PADDING: f32 = 8.;
/// multiEditorTabsControl.ts `TAB_WIDTH.shrink`: the last wrapped tab is cut to no less.
const SHRINK_TAB_WIDTH: f32 = 80.;
/// `--modern-ui-tab-terminal-gutter`: the shoulder radius beside connected tabs, 4px beside pills.
const CONNECTED_GUTTER: f32 = super::tab_scroll::CONNECTED_TAB_RADIUS;
const PILL_GUTTER: f32 = 4.;

/// Exact row ends cannot measure their own intrinsic width. Discard their old bases when the tab metrics change.
#[derive(Clone, Copy, PartialEq)]
struct TabMetrics {
    style: TabStyle,
    height: f32,
    sizing: TabSizing,
    sticky_width: Option<f32>,
    icons: bool,
    index: bool,
    badges: bool,
}

impl EditorTabs {
    fn metrics(&self) -> TabMetrics {
        TabMetrics {
            style: self.style, height: self.height, sizing: self.sizing, sticky_width: self.sticky_width,
            icons: self.show_icons, index: self.show_index, badges: self.decoration_badges,
        }
    }

    fn wrapped_strip_height(&self, rows: usize) -> f32 {
        let padding = if self.connected() { CONNECTED_PADDING + 1. } else { 0. };
        rows as f32 * self.wrapped_row_height() + padding
    }

    /// Leading strip padding and the terminal gutter before the editor actions (tabs.css).
    fn wrapped_insets(&self) -> (f32, f32) {
        match self.style {
            TabStyle::Classic => (0., 0.),
            TabStyle::Pill => (0., PILL_GUTTER),
            TabStyle::Connected => (CONNECTED_PADDING, CONNECTED_GUTTER),
        }
    }
}

/// The widths one group's tab bar measured in the last frame, read to lay out the next.
#[derive(Clone, Default)]
pub(in crate::workbench) struct TabWrap {
    /// Each tab's width by model id, as laid out.
    widths: Rc<RefCell<HashMap<u32, f32>>>,
    strip_width: Rc<Cell<f32>>,
    pub(super) toolbar_width: Rc<Cell<f32>>,
    /// The add tab button's width with its margins; 0 without the button.
    pub(in crate::workbench) add_tab_width: Rc<Cell<f32>>,
    /// The height of the group: wrapped rows taller than it do not wrap.
    group_height: Rc<Cell<f32>>,
    metrics: Option<TabMetrics>,
    wrapped_height: Option<f32>,
}

/// `doLayoutTabsWrapping` over the tabs' widths: rows filled in order, the last tab keeping `trailing` (its gutter, the
/// add tab button and the editor actions) beside it. `None` when a tab does not fit a row (`tabsFitWrapped`).
pub(super) fn wrap_rows(widths: &[f32], available: f32, trailing: f32) -> Option<Vec<Range<usize>>> {
    let mut rows = Vec::new();
    let (mut start, mut used) = (0, 0.);
    for (index, width) in widths.iter().enumerate() {
        let needed = if index + 1 == widths.len() { width + trailing } else { *width };
        // Allow for rounding at zoom levels (#116385).
        if needed - available > 1. {
            return None;
        }
        if index > start && used + needed - available > 1. {
            rows.push(start..index);
            (start, used) = (index, 0.);
        }
        used += width;
    }
    rows.push(start..widths.len());
    Some(rows)
}

/// multiEditorTabsControl.ts `layoutAddTabWithLastTab`: a classic tab keeps its width. Move the last tab
/// with the button if they fit together, otherwise put the button alone beside the editor toolbar.
fn classic_rows(widths: &[f32], available: f32, button: f32, toolbar: f32) -> Option<Vec<Range<usize>>> {
    let trailing = button + toolbar;
    if button == 0. || widths.last()? + trailing <= available + 1. {
        return wrap_rows(widths, available, trailing);
    }
    if trailing > available + 1. {
        return None;
    }
    let mut rows = wrap_rows(widths, available, 0.)?;
    rows.push(widths.len()..widths.len());
    Some(rows)
}

/// `wrap_rows` with the `+` (`add_tab` wide with its gutter, 0 without it) and the editor actions after the last tab,
/// over the tabs cut to fit (tabs.css `.wrapping .tab.sizing-fit`): a tab at most a row wide, the last one at most what
/// its row leaves beside the trailing controls, never under 80px. Where the last tab and the `+` do not fit a row
/// (`layoutAddTabWithLastTab`), the `+` wraps alone onto an empty last row (`controls-only-row`). Returns the rows
/// and each tab's width.
pub(super) fn wrap_rows_with_add_tab(widths: &[f32], available: f32, gutter: f32, add_tab: f32, toolbar: f32) -> Option<(Vec<Range<usize>>, Vec<f32>)> {
    let cut = |reserve: f32| {
        let mut cut: Vec<f32> = widths.iter().map(|width| width.min(available)).collect();
        if let Some(last) = cut.last_mut() {
            *last = last.min(SHRINK_TAB_WIDTH.max(available - reserve));
        }
        cut
    };
    let following = cut(gutter + add_tab + toolbar);
    if let Some(rows) = wrap_rows(&following, available, gutter + add_tab + toolbar) {
        return Some((rows, following));
    }
    if add_tab == 0. || add_tab + toolbar - available > 1. {
        return None;
    }
    let alone = cut(add_tab + toolbar);
    let mut rows = wrap_rows(&alone, available, gutter + toolbar)?;
    rows.push(widths.len()..widths.len());
    Some((rows, alone))
}

impl Workbench {
    /// editorDropTarget.ts `getDropAreaOffsetHeight`: use the same height as the title rendered for this group.
    pub(in crate::workbench) fn tab_strip_height(&self, group: u32) -> f32 {
        self.editor_groups.tab_wraps.borrow().get(&group).and_then(|wrap| wrap.wrapped_height)
            .unwrap_or_else(|| self.editor_groups.tab_scrolls.borrow().get(&(group, false)).map_or(0., |scroll| scroll.strip_height))
    }

    pub(super) fn clear_tab_strip_height(&self) {
        self.editor_groups.tab_wraps.borrow_mut().remove(&self.editors.id);
        if let Some(scroll) = self.editor_groups.tab_scrolls.borrow_mut().get_mut(&(self.editors.id, false)) {
            scroll.strip_height = 0.;
        }
    }

    #[cfg(test)]
    pub(in crate::workbench) fn wrapped_title_height(&self, group: u32) -> Option<f32> {
        self.editor_groups.tab_wraps.borrow().get(&group)?.wrapped_height
    }

    pub(in crate::workbench) fn tab_wrap(&self, group: u32) -> TabWrap {
        self.editor_groups.tab_wraps.borrow_mut().entry(group).or_default().clone()
    }

    /// A cut or stretched row-end tab has an exact width, so it cannot measure a changed label in place.
    pub(in crate::workbench) fn invalidate_wrapped_tab_widths(&self) {
        for wrap in self.editor_groups.tab_wraps.borrow().values() {
            wrap.widths.borrow_mut().clear();
        }
    }

    #[cfg(test)]
    pub(super) fn tab_wrap_rows(&self) -> Option<(Vec<Range<usize>>, Vec<TabWidth>)> {
        let settings = self.settings.lock().unwrap().configuration.context_keys();
        self.layout_tab_rows(&self.editor_tabs(&settings, false))
    }

    /// Lay out from the intrinsic widths, never from a previous row's expanded or cut last tab.
    /// The pinned bar of MultiRowEditorControl wraps independently, without a toolbar reserve.
    pub(super) fn layout_tab_rows(&self, tabs: &EditorTabs) -> Option<(Vec<Range<usize>>, Vec<TabWidth>)> {
        let wrap = tabs.wrap.as_ref()?;
        if wrap.metrics != Some(tabs.metrics()) {
            wrap.widths.borrow_mut().clear();
        }
        if self.editors.editors.is_empty() {
            return None;
        }
        let legacy = tabs.classic();
        let connected = tabs.connected();
        let (padding, gutter) = tabs.wrapped_insets();
        let available = wrap.strip_width.get() - padding;
        if available <= 0. {
            return None;
        }
        let add_tab = match wrap.add_tab_width.get() {
            0. => 0.,
            width => width + gutter,
        };
        let split = tabs.split;
        let toolbar = wrap.toolbar_width.get();
        let count = self.editors.editors.len();
        let sizing = tabs.tab_width(available - toolbar - add_tab, count - split, FIT_TAB_MAX_WIDTH);
        let fit = matches!(sizing, TabWidth::Fit { .. });
        let measured = wrap.widths.borrow();
        let widths: Vec<f32> = self.editors.editors.iter().enumerate().map(|(index, editor)| {
            tabs.sticky_tab_width(index).or_else(|| match sizing {
                TabWidth::Fit { .. } => measured.get(&editor.model_id).copied(),
                TabWidth::Shrink => Some(SHRINK_TAB_WIDTH),
                TabWidth::Exact(width) => Some(width),
            })
        }).collect::<Option<_>>()?;
        let (mut rows, mut fitted) = if legacy {
            // multieditortabscontrol.css .wrapping:not(.has-add-tab) .last-tab: even the 120px minimum yields
            // to the toolbar. With the button, the toolbar margin belongs to the button instead.
            let mut fitted: Vec<_> = widths.iter().enumerate().map(|(index, width)| {
                if fit && tabs.sticky_tab_width(index).is_none() { width.min(available) } else { *width }
            }).collect();
            let last = fitted.len() - 1;
            if fit && add_tab == 0. && tabs.sticky_tab_width(last).is_none() {
                fitted[last] = fitted[last].min((available - toolbar).max(0.));
            }
            (classic_rows(&fitted[split..], available, add_tab, toolbar)?, fitted)
        } else {
            let (rows, mut fitted) = wrap_rows_with_add_tab(&widths[split..], available, gutter, add_tab, toolbar)?;
            fitted.splice(0..0, widths[..split].iter().map(|w| w.min(available)));
            (rows, fitted)
        };
        if split > 0 {
            // Both controls get the Add Tab menu. The upper connected bar has pill gutters and the button
            // does not overlap a shoulder (connectedEditorTabs.css `.connected-tab-upper-bar`).
            let button = if add_tab == 0. { 0. } else { AddTabPlace::UpperBar { gap: 0. }.width(connected) };
            let pinned = &mut fitted[..split];
            let mut pinned = if legacy || button == 0. || pinned.iter().sum::<f32>() + button <= available + 1. {
                classic_rows(pinned, available, button, 0.)?
            } else {
                let (rows, sizes) = wrap_rows_with_add_tab(pinned, available, PILL_GUTTER, button + PILL_GUTTER, 0.)?;
                pinned.copy_from_slice(&sizes);
                rows
            };
            pinned.extend(rows.into_iter().map(|row| row.start + split..row.end + split));
            rows = pinned;
        }
        let overflows = rows.len() > 1 + usize::from(split > 0) || widths != fitted;
        if !overflows || tabs.wrapped_strip_height(rows.len()) > wrap.group_height.get() {
            return None;
        }
        // multiEditorTabsControl.ts legacyFitWidths and .sizing-fit.last-in-row:not(:last-child).
        // Break rows at the capped bases first. Only the last ordinary Fit tab grows into the spare space.
        if legacy && fit {
            for (at, row) in rows.iter().enumerate() {
                let Some(end) = row.clone().last() else { continue };
                let bar_end = row.end == widths.len() || row.end == split;
                if tabs.sticky_tab_width(end).is_some() || (bar_end && add_tab == 0.) {
                    continue;
                }
                let followed = bar_end && !rows.get(at + 1).is_some_and(Range::is_empty);
                let trailing = if !followed { 0. } else if row.end == split { add_tab } else { add_tab + toolbar };
                fitted[end] = (available - trailing - fitted[row.start..end].iter().sum::<f32>()).max(0.);
            }
        }
        let slots = widths.into_iter().zip(fitted).map(|(base, width)| if base == width { sizing } else { TabWidth::Exact(width) }).collect();
        Some((rows, slots))
    }

    /// Measure only an intrinsic Fit slot. A row-end adjustment must not change its base width.
    // shortcut: a cut tab's name changing keeps its old uncut width, upgrade when the label is measured on its own.
    pub(super) fn measured_tab(&self, tabs: &EditorTabs, index: usize, row: TabRow, sizing: TabWidth, window: &Window, cx: &mut Context<Self>) -> Div {
        let Some(wrap) = tabs.wrap.as_ref().filter(|_| matches!(sizing, TabWidth::Fit { .. }) && tabs.sticky_tab_width(index).is_none()) else {
            return self.tab(tabs, index, row, sizing, window, cx);
        };
        let widths = wrap.widths.clone();
        let id = self.editors.editors[index].model_id;
        // A group too short for all rows falls back to scrolling. Preserve the intrinsic measurement
        // while applying its narrower viewport cap, so a taller group can wrap again.
        let sizing = match sizing {
            TabWidth::Fit { max, .. } if max < FIT_TAB_MAX_WIDTH => {
                if widths.borrow().contains_key(&id) {
                    return self.tab(tabs, index, row, sizing, window, cx);
                }
                TabWidth::fit(FIT_TAB_MAX_WIDTH, tabs.classic())
            }
            _ => sizing,
        };
        let tab = self.tab(tabs, index, row, sizing, window, cx);
        let measure = move |bounds: gpui::Bounds<gpui::Pixels>, window: &mut Window, cx: &mut gpui::App| {
            let width = f32::from(bounds.size.width);
            if widths.borrow_mut().insert(id, width) != Some(width) {
                redraw_after_frame(window, cx);
            }
        };
        div().relative().h_full().flex_none().child(tab).child(canvas(measure, |_, _, _, _| {}).absolute().size_full())
    }

    /// Remember the title height for drops immediately. Only wrapping measures widths for the next layout.
    pub(super) fn measure_tab_strip(&self, tabs: &EditorTabs, strip: Div, actions: Option<Div>, height: f32, wrapped: bool) -> (Div, Option<Div>) {
        let group = self.editors.id;
        if !wrapped && let Some(scroll) = self.editor_groups.tab_scrolls.borrow_mut().get_mut(&(group, false)) {
            scroll.strip_height = height;
        }
        let Some(wrap) = tabs.wrap.clone() else {
            self.editor_groups.tab_wraps.borrow_mut().remove(&group);
            return (strip, actions);
        };
        if let Some(layout) = self.editor_groups.tab_wraps.borrow_mut().get_mut(&group) {
            layout.wrapped_height = wrapped.then_some(height);
            layout.metrics = Some(tabs.metrics());
        }
        // The button writes its outer width during prepaint. If hidden it leaves zero.
        let previous_button = wrap.add_tab_width.replace(0.);
        let strip = strip.child(canvas(move |bounds, window, cx| {
            let width = f32::from(bounds.size.width);
            if wrap.strip_width.replace(width) != width || wrap.add_tab_width.get() != previous_button {
                redraw_after_frame(window, cx);
            }
        }, |_, _, _, _| {}).absolute().size_full());
        let actions = actions.map(|actions| actions.child(canvas(move |bounds, window, cx| {
            let width = f32::from(bounds.size.width);
            if wrap.toolbar_width.replace(width) != width {
                redraw_after_frame(window, cx);
            }
        }, |_, _, _, _| {}).absolute().size_full()));
        (strip, actions)
    }

    /// The group's height, measured on its editor part.
    pub(super) fn measure_group_height(&self, part: Div, tabs: &EditorTabs) -> Div {
        let Some(wrap) = &tabs.wrap else { return part };
        let height = wrap.group_height.clone();
        part.child(canvas(move |bounds, window, cx| {
            let value = f32::from(bounds.size.height);
            if height.replace(value) != value {
                redraw_after_frame(window, cx);
            }
        }, |_, _, _, _| {}).absolute().size_full())
    }

    /// The wrapped strip: the rows above the last as the pinned tabs' bar, then the last row with the add tab button and
    /// the editor actions at its end (`.wrapping .editor-toolbars`, absolute at the bottom).
    pub(super) fn wrapped_tab_strip(&self, tabs: &EditorTabs, (rows, slots): (Vec<Range<usize>>, Vec<TabWidth>), actions: Option<Div>, context: &OnceCell<KeyContext>, window: &Window, cx: &mut Context<Self>) -> Div {
        let connected = tabs.connected();
        let last = rows.len() - 1;
        let height = tabs.wrapped_strip_height(rows.len());
        let wrap = tabs.wrap.as_ref().expect("wrapping is enabled");
        let (padding, gutter) = tabs.wrapped_insets();
        // multieditortabscontrol.css `--last-tab-margin-right`: shrink slots still flex after row breaking.
        // Add Tab participates in flex layout, but the absolute toolbar needs its space reserved.
        let shrink_margin = if tabs.sizing == TabSizing::Shrink && actions.is_some() && !rows[last].is_empty() {
            wrap.toolbar_width.get() + gutter
        } else {
            0.
        };
        // `updateWrappedAddTabAlignment`: a `+` alone lines up with the label of the row above's first tab, as far as
        // the room before the editor actions allows.
        let add_tab_place = if rows[last].is_empty() && !tabs.classic() {
            let room = wrap.strip_width.get() - padding - wrap.toolbar_width.get() - wrap.add_tab_width.get();
            AddTabPlace::OwnRow { inset: room.clamp(0., TAB_LABEL_PADDING) }
        } else {
            AddTabPlace::AfterLastTab { gap: gutter }
        };
        let group = self.editors.id;
        // A controls-only row at split..split still belongs to the pinned bar. Each control registers
        // one drop target spanning all of its rows, including the space after the last tab.
        let render_bar = |element: Div, ranges: &[Range<usize>], bar: TabBar, cx: &mut Context<Self>| {
            let pinned = bar == TabBar::Pinned;
            let end = if pinned { tabs.split } else { tabs.count };
            let element = self.tab_bar_drop(element, group, bar, cx)
                .on_drop(cx.listener(move |workbench, paths: &gpui::ExternalPaths, window, cx| workbench.drop_external_paths_on_tabs(paths.paths().to_vec(), group, end, window, cx)));
            element.children(ranges.iter().enumerate().map(|(at, range)| {
                let (first, end) = (range.start, range.end);
                let bar_end = at + 1 == ranges.len();
                let last = bar_end && !pinned;
                let row = |index: usize| match last {
                    true => TabRow::Main { first: index == first, clip: Default::default(), after_sticky: false, wrapped: true },
                    false => TabRow::Upper { wrapped: true, first: index == first, last: index + 1 == end },
                };
                // The last row reaches 1px further, through the strip's bottom line, where its shoulders end.
                let row_height = tabs.wrapped_row_height() + if last && connected { 1. } else { 0. };
                div()
                    .flex_none()
                    .h(px(row_height))
                    .flex()
                    .when(last && shrink_margin > 0., |row| row.pr(px(shrink_margin)))
                    .when(pinned && bar_end && tabs.classic(), |row| row.relative().children(tabs.bottom_line()))
                    .children(range.clone().map(|index| self.measured_tab(tabs, index, row(index), slots[index], window, cx)))
                    .when(bar_end, |row| {
                        let place = if pinned {
                            let gap = if !tabs.classic() && at > 0 && !range.is_empty() { PILL_GUTTER } else { 0. };
                            AddTabPlace::UpperBar { gap }
                        } else {
                            add_tab_place
                        };
                        row.children(self.add_tab_button(connected, place, bar, context, window, cx))
                    })
            }))
        };
        let strip = div()
            .debug_selector(|| "editor-tab-strip".into())
            .relative()
            .flex_none()
            .h(px(height))
            .cursor_pointer()
            .flex()
            .flex_col()
            .bg(tabs.background)
            .when(connected, |strip| strip.pt(px(CONNECTED_PADDING)).pl(px(CONNECTED_PADDING)))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |workbench, event: &gpui::MouseDownEvent, window, cx| workbench.show_tabs_bar_context_menu(group, event.position, window, cx)))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(move |workbench, event: &gpui::MouseUpEvent, window, cx| workbench.double_click_tabs_container(group, event, window, cx)))
            .children(tabs.bottom_line());
        let strip = if tabs.split == 0 {
            render_bar(strip, &rows, TabBar::All, cx)
        } else {
            let (pinned, ordinary) = rows.split_at(rows.partition_point(|range| range.end <= tabs.split));
            let bar = || div().flex_none().flex().flex_col();
            strip.child(render_bar(bar(), pinned, TabBar::Pinned, cx)).child(render_bar(bar(), ordinary, TabBar::Unpinned, cx))
        };
        // connectedEditorTabs.css `.wrapping > .editor-toolbars`: one wrapped row high, 1px above the strip's bottom.
        // actionViewItems.ts stops an action's double click, so it does not reach the tabs container.
        let actions = actions.map(|actions| {
            actions
                .absolute()
                .right_0()
                .bottom(px(if connected { 1. } else { 0. }))
                .h(px(tabs.wrapped_row_height()))
                .on_mouse_up(gpui::MouseButton::Left, |event: &gpui::MouseUpEvent, _, cx| {
                    if event.click_count == 2 {
                        cx.stop_propagation();
                    }
                })
        });
        let (strip, actions) = self.measure_tab_strip(tabs, strip, actions, height, true);
        self.clip_to_part_corners(strip.children(actions))
    }
}
