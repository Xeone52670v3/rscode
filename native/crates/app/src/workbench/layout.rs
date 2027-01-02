//! The workbench grid of browser/layout.ts: `createGridDescriptor` and
//! `arrangeMiddleSectionNodes` build a tree of split views, orthogonal at each depth, with the parts at the leaves.
//! The side bar sits left or right, the panel at any edge of the editor with its alignment; moving a part builds the
//! tree again from the parts' sizes as `adjustPartPositions` and `setPanelPosition` move views.
//! Part views include the floating card margins (floatingPanels.css) when the modern UI uses its default density.

use crate::split_view::{Priority, SashState, SplitView, View};

/// `--modern-ui-floating-card-margin` and `--modern-ui-floating-card-outer-margin`.
pub const CARD_MARGIN: f32 = 4.;
/// sidebarPart.ts and auxiliaryBarPart.ts `minimumWidth`.
const SIDE_BAR_MINIMUM_WIDTH: f32 = 170.;
/// panelPart.ts `minimumWidth` and `minimumHeight`.
const PANEL_MINIMUM_WIDTH: f32 = 300.;
const PANEL_MINIMUM_HEIGHT: f32 = 77.;
/// editor.ts `DEFAULT_EDITOR_MIN_DIMENSIONS`.
const EDITOR_MINIMUM_WIDTH: f32 = 220.;
const EDITOR_MINIMUM_HEIGHT: f32 = 70.;

/// layout.ts `isFloatingPanelsEnabled` and `isModernUICompact`. Only the modern UI applies the density preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LayoutMode {
    Classic,
    Modern,
    Compact,
}

/// The settings that determine the grid's metrics. Activity Bar Size is independent of Layout Density.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LayoutSettings {
    pub mode: LayoutMode,
    pub activity_bar_compact: bool,
    pub shadows: bool,
    pub uppercase: bool,
    pub sash_size: f32,
}

impl Default for LayoutSettings {
    fn default() -> Self {
        Self { mode: LayoutMode::Modern, activity_bar_compact: false, shadows: true, uppercase: false, sash_size: 4. }
    }
}

impl LayoutSettings {
    /// activitybarPart.ts `baseWidth` and the lane inside the rail, excluding the margins outside it.
    pub fn activity_bar_width(self) -> f32 {
        if self.mode == LayoutMode::Classic {
            return if self.activity_bar_compact { 36. } else { 48. };
        }
        let base = if self.activity_bar_compact { 28. } else { 36. };
        base + if self.mode == LayoutMode::Compact { 4. } else { 8. }
    }

    /// `floatingHorizontalGutter`: a right rail with no side bar before it supplies its own leading gap.
    fn activity_bar_cell_width(self, side: Position, side_bar_visible: bool) -> f32 {
        let leading_gap = side == Position::Right && !side_bar_visible;
        self.activity_bar_width() + self.mode.margin() * if leading_gap { 2. } else { 1. }
    }

    /// contrib/sash/browser/sash.ts `onDidChangeSize`: the pointer target and its highlight have different limits.
    pub fn sash_size(self) -> f32 {
        self.sash_size.clamp(4., 20.)
    }

    pub fn sash_hover_size(self) -> f32 {
        self.sash_size.clamp(1., 8.)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    ActivityBar,
    SideBar,
    Editor,
    Panel,
    AuxiliaryBar,
}

/// layoutService.ts `Position`, stored by its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Left = 0,
    Right = 1,
    Bottom = 2,
    Top = 3,
}

impl Position {
    pub fn is_horizontal(self) -> bool {
        matches!(self, Position::Bottom | Position::Top)
    }

    /// `positionFromString`.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "left" => Position::Left,
            "right" => Position::Right,
            "bottom" => Position::Bottom,
            "top" => Position::Top,
            _ => return None,
        })
    }

    pub fn from_number(number: i64) -> Option<Self> {
        [Position::Left, Position::Right, Position::Bottom, Position::Top].get(usize::try_from(number).ok()?).copied()
    }

    /// `positionToString`.
    pub fn name(self) -> &'static str {
        match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Bottom => "bottom",
            Position::Top => "top",
        }
    }
}

/// layoutService.ts `PanelAlignment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alignment {
    Left,
    Right,
    Center,
    Justify,
}

impl Alignment {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "left" => Alignment::Left,
            "right" => Alignment::Right,
            "center" => Alignment::Center,
            "justify" => Alignment::Justify,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Alignment::Left => "left",
            Alignment::Right => "right",
            Alignment::Center => "center",
            Alignment::Justify => "justify",
        }
    }
}

/// Where the movable parts sit: the side bar's side, the panel's edge and, for a top or bottom panel, its alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrangement {
    pub side_bar: Position,
    pub panel: Position,
    pub alignment: Alignment,
}

impl Default for Arrangement {
    fn default() -> Self {
        Arrangement { side_bar: Position::Left, panel: Position::Bottom, alignment: Alignment::Center }
    }
}

impl Arrangement {
    /// layoutService.ts `getFloatingSidebarSiblingToEditorStatus`: whether the side bar and the secondary side bar
    /// share the editor's row above or below a top or bottom panel, rather than spanning the full height.
    pub fn next_to_editor(self) -> (bool, bool) {
        let left = self.side_bar == Position::Left;
        let side_bar = !(self.alignment == Alignment::Center || (left && self.alignment == Alignment::Right) || (!left && self.alignment == Alignment::Left));
        let auxiliary_bar = !(self.alignment == Alignment::Center || (!left && self.alignment == Alignment::Right) || (left && self.alignment == Alignment::Left));
        (side_bar, auxiliary_bar)
    }
}

/// A sash of the grid: the branch it belongs to, in depth-first order, and the view it follows there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sash {
    pub branch: usize,
    pub index: usize,
    /// Between two views side by side: it moves along x.
    pub vertical: bool,
}

/// `LayoutStateModel`'s part sizes (`InitializationStateKey`s). The panel's is its height at the top or bottom and its
/// width on the left or right.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartSizes {
    pub side_bar: f32,
    pub panel: f32,
    pub auxiliary_bar: f32,
}

impl PartSizes {
    /// `LayoutStateModel.load`: the side bars take a quarter of the window up to 300, the panel a third of its height
    /// at the top or bottom and a quarter of its width on a side.
    pub fn defaults(window_width: f32, window_height: f32, panel: Position) -> Self {
        let panel = if panel.is_horizontal() { window_height / 3. } else { window_width / 4. };
        PartSizes { side_bar: (window_width / 4.).min(300.), panel, auxiliary_bar: (window_width / 4.).min(300.) }
    }
}

enum Node {
    Leaf(Part),
    Branch(Branch),
}

struct Branch {
    split: SplitView,
    children: Vec<Node>,
}

/// What the workbench grid has around its middle section (layout.ts `createGridDescriptor`): the title bar and banner
/// above, the status bar below, and `edgeSnapping`, on while the main window is full screen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Surroundings {
    pub above: f32,
    pub below: f32,
    pub edge_snapping: bool,
}

pub struct Grid {
    root: Branch,
    arrangement: Arrangement,
    width: f32,
    height: f32,
    surroundings: Surroundings,
    dragged: Option<usize>,
    settings: LayoutSettings,
}

impl Grid {
    /// `createGridDescriptor` for a middle section of `width` by `height`; `visible` says which parts show.
    pub(super) fn new(width: f32, height: f32, sizes: PartSizes, arrangement: Arrangement, settings: LayoutSettings, visible: impl Fn(Part) -> bool) -> Self {
        let rail = settings.activity_bar_cell_width(arrangement.side_bar, visible(Part::SideBar));
        let leaf = |part: Part, size: f32, horizontal: bool| {
            let (minimum, maximum) = part_limits(part, horizontal);
            let view = View::new(size, minimum, maximum).visible(visible(part));
            let view = match part {
                Part::SideBar | Part::AuxiliaryBar => view.snap().priority(Priority::Low),
                Part::Panel => view.snap(),
                // editorPart.ts: the editor snaps only with the panel centered, at high priority.
                Part::Editor if arrangement.alignment == Alignment::Center => view.snap().priority(Priority::High),
                Part::Editor => view.priority(Priority::High),
                Part::ActivityBar => view,
            };
            (Node::Leaf(part), view)
        };
        let shown = |part: Part, size: f32| if visible(part) { size } else { 0. };
        let left = arrangement.side_bar == Position::Left;
        let mut row = Vec::new();
        if !arrangement.panel.is_horizontal() {
            let editor_width = width - shown(Part::ActivityBar, rail) - shown(Part::SideBar, sizes.side_bar) - shown(Part::Panel, sizes.panel) - shown(Part::AuxiliaryBar, sizes.auxiliary_bar);
            row.push(leaf(Part::Editor, editor_width, true));
            let panel = leaf(Part::Panel, sizes.panel, true);
            if arrangement.panel == Position::Right { row.push(panel) } else { row.insert(0, panel) }
            let (outer, inner) = (leaf(Part::ActivityBar, rail, true), leaf(Part::SideBar, sizes.side_bar, true));
            let auxiliary_bar = leaf(Part::AuxiliaryBar, sizes.auxiliary_bar, true);
            if left {
                row.push(auxiliary_bar);
                row.insert(0, inner);
                row.insert(0, outer);
            } else {
                row.insert(0, auxiliary_bar);
                row.push(inner);
                row.push(outer);
            }
        } else {
            let (side_bar_next, auxiliary_bar_next) = arrangement.next_to_editor();
            let section_width = width - shown(Part::ActivityBar, rail) - if side_bar_next { 0. } else { shown(Part::SideBar, sizes.side_bar) } - if auxiliary_bar_next { 0. } else { shown(Part::AuxiliaryBar, sizes.auxiliary_bar) };
            let editor_height = height - shown(Part::Panel, sizes.panel);
            // `arrangeEditorNodes`: the editor alone, or a row with the side bars that sit next to it.
            let editor = if !side_bar_next && !auxiliary_bar_next {
                leaf(Part::Editor, editor_height, false)
            } else {
                let editor_width = section_width - if side_bar_next { shown(Part::SideBar, sizes.side_bar) } else { 0. } - if auxiliary_bar_next { shown(Part::AuxiliaryBar, sizes.auxiliary_bar) } else { 0. };
                let mut nodes = vec![leaf(Part::Editor, editor_width, true)];
                if side_bar_next {
                    let side_bar = leaf(Part::SideBar, sizes.side_bar, true);
                    if left { nodes.insert(0, side_bar) } else { nodes.push(side_bar) }
                }
                if auxiliary_bar_next {
                    let auxiliary_bar = leaf(Part::AuxiliaryBar, sizes.auxiliary_bar, true);
                    if left { nodes.push(auxiliary_bar) } else { nodes.insert(0, auxiliary_bar) }
                }
                branch(editor_height, section_width, nodes)
            };
            let panel = leaf(Part::Panel, sizes.panel, false);
            let column = if arrangement.panel == Position::Bottom { vec![editor, panel] } else { vec![panel, editor] };
            row.push(branch(section_width, height, column));
            if !side_bar_next {
                let side_bar = leaf(Part::SideBar, sizes.side_bar, true);
                if left { row.insert(0, side_bar) } else { row.push(side_bar) }
            }
            if !auxiliary_bar_next {
                let auxiliary_bar = leaf(Part::AuxiliaryBar, sizes.auxiliary_bar, true);
                if left { row.push(auxiliary_bar) } else { row.insert(0, auxiliary_bar) }
            }
            let activity_bar = leaf(Part::ActivityBar, rail, true);
            if left { row.insert(0, activity_bar) } else { row.push(activity_bar) }
        }
        let (children, views) = row.into_iter().unzip();
        let root = Branch { split: SplitView::with_priorities(width, views), children };
        let mut grid = Grid { root, arrangement, width, height, surroundings: Surroundings::default(), dragged: None, settings };
        grid.refresh();
        grid
    }

    pub fn dimensions(&self) -> [f32; 2] {
        [self.width, self.height]
    }

    pub fn arrangement(&self) -> Arrangement {
        self.arrangement
    }

    /// The parts around the middle section and full screen: a view snapped against the window's edge shows again from
    /// its sash only with `edgeSnapping`.
    pub fn set_surroundings(&mut self, surroundings: Surroundings) {
        if self.surroundings != surroundings {
            self.surroundings = surroundings;
            self.update_edge_snapping();
        }
    }

    /// `ModernUIContribution.layout` and `ActivitybarPart` can change constraints without resizing the window.
    pub(super) fn layout(&mut self, width: f32, height: f32, settings: LayoutSettings) {
        if (width, height, settings) == (self.width, self.height, self.settings) {
            return;
        }
        (self.width, self.height, self.settings) = (width, height, settings);
        self.refresh();
    }

    pub fn is_visible(&self, part: Part) -> bool {
        let (branch, index) = self.root.find(part).expect("every part is in the grid");
        branch.split.is_view_visible(index)
    }

    /// `setViewVisible` on the part's view; a branch shows while one of its children does.
    pub fn set_visible(&mut self, part: Part, visible: bool) {
        if self.is_visible(part) == visible {
            return;
        }
        let (branch, index) = self.root.find_mut(part).expect("every part is in the grid");
        branch.split.set_view_visible(index, visible);
        self.refresh();
    }

    /// The part's size across its sash, or the size it comes back at while hidden (`getViewCachedVisibleSize`).
    pub fn size(&self, part: Part) -> f32 {
        let (branch, index) = self.root.find(part).expect("every part is in the grid");
        branch.split.visible_size(index)
    }

    /// `resizeView` along the part's sash.
    pub fn resize(&mut self, part: Part, size: f32) {
        let (branch, index) = self.root.find_mut(part).expect("every part is in the grid");
        branch.split.resize_view(index, size);
        self.refresh();
    }

    /// The visible parts with their bounds (x, y, width, height) within the middle section.
    pub fn bounds(&self) -> Vec<(Part, [f32; 4])> {
        let mut bounds = Vec::new();
        self.root.bounds(true, [0., 0., self.width, self.height], &mut bounds);
        bounds
    }

    pub fn part_bounds(&self, part: Part) -> Option<[f32; 4]> {
        self.bounds().into_iter().find(|(shown, _)| *shown == part).map(|(_, bounds)| bounds)
    }

    /// The sashes with their states and hit bounds within the middle section. Classic and compact sashes are
    /// centered on the split. Floating cards shift the center into their gap. A hidden panel has no gap.
    pub fn sashes(&self) -> Vec<(Sash, SashState, [f32; 4])> {
        let mut sashes = Vec::new();
        self.root.sashes(true, [0., 0., self.width, self.height], self.settings, self.is_visible(Part::Panel), &mut 0, &mut sashes);
        sashes
    }

    /// sash.css `::before` along the resize axis, as (offset from the hit target, thickness).
    pub(super) fn sash_highlight_span(&self, sash: Sash, state: SashState, extent: f32) -> (f32, f32) {
        let size = self.settings.sash_size();
        let hover = self.settings.sash_hover_size();
        // floatingPanels.css .nopanel .horizontal.maximum moves only the highlight up by half the sash size.
        // Its center is at the start of the clipped hit target, also in compact density.
        if !sash.vertical && state == SashState::AtMaximum && self.settings.mode != LayoutMode::Classic && !self.is_visible(Part::Panel) {
            return (-hover / 2., hover);
        }
        let inset = (size - hover) / 2.;
        let thickness = hover.min((extent - inset).max(0.));
        let offset = if state == SashState::AtMinimum && extent < size { 0. } else { inset };
        (offset, thickness)
    }

    /// sashHandles.css: a collapsed primary side bar still has a gap while the activity bar stands alone.
    pub(super) fn shows_sash_grip(&self, sash: Sash) -> bool {
        if self.settings.mode != LayoutMode::Modern {
            return false;
        }
        if !sash.vertical {
            return self.is_visible(Part::Panel);
        }
        if self.is_visible(Part::ActivityBar) || self.is_visible(Part::SideBar) {
            return true;
        }
        let branch = self.root.nth_branch_ref(sash.branch, &mut 0).expect("a sash of the grid");
        let index = if self.arrangement.side_bar == Position::Left { sash.index } else { sash.index + 1 };
        !matches!(branch.children.get(index), Some(Node::Leaf(Part::SideBar)))
    }

    pub fn start_sash_drag(&mut self, sash: Sash, position: f32, alt: bool) {
        self.dragged = Some(sash.branch);
        self.root.nth_branch(sash.branch, &mut 0).expect("the sash's branch").split.start_sash_drag(sash.index, position, alt);
    }

    pub fn drag_sash(&mut self, position: f32, alt: bool) -> bool {
        let Some(id) = self.dragged else { return false };
        let branch = self.root.nth_branch(id, &mut 0).expect("the dragged branch");
        if !branch.split.drag_sash(position, alt) {
            return false;
        }
        // The dragged split keeps its size; its children and the limits a snapped view changes follow.
        branch.layout_children();
        self.root.update_limits(true);
        self.update_edge_snapping();
        true
    }

    pub fn end_sash_drag(&mut self) {
        if let Some(id) = self.dragged.take() {
            self.root.nth_branch(id, &mut 0).expect("the dragged branch").split.end_sash_drag();
            self.refresh();
        }
    }

    pub fn dragged_sash(&self) -> Option<Sash> {
        let id = self.dragged?;
        let mut counter = 0;
        let branch = self.root.nth_branch_ref(id, &mut counter)?;
        let vertical = self.root.is_horizontal_branch(id, true, &mut 0)?;
        branch.split.dragged_sash().map(|index| Sash { branch: id, index, vertical })
    }

    fn refresh(&mut self) {
        self.root.update_limits(true);
        let rail = self.settings.activity_bar_cell_width(self.arrangement.side_bar, self.is_visible(Part::SideBar));
        let (branch, index) = self.root.find_mut(Part::ActivityBar).expect("every part is in the grid");
        branch.split.set_limits(index, rail, rail);
        if branch.split.is_view_visible(index) && branch.split.visible_size(index) != rail {
            branch.split.resize_view(index, rail);
        }
        self.root.layout(self.width, self.height);
        self.update_edge_snapping();
    }

    /// gridview.ts `updateSplitviewEdgeSnappingEnablement` on every branch after a layout.
    fn update_edge_snapping(&mut self) {
        let (size, surroundings) = ([self.width, self.height], self.surroundings);
        self.root.update_edge_snapping(true, [0., 0., self.width, self.height], size, surroundings);
    }
}

fn branch(size: f32, orthogonal: f32, nodes: Vec<(Node, View)>) -> (Node, View) {
    let (children, views): (Vec<Node>, Vec<View>) = nodes.into_iter().unzip();
    let visible = views.iter().any(|view| view.visible);
    let priority = if views.iter().any(|view| view.priority == Priority::High) {
        Priority::High
    } else if views.iter().any(|view| view.priority == Priority::Low) {
        Priority::Low
    } else {
        Priority::Normal
    };
    let view = View::new(size, 0., f32::INFINITY).priority(priority).visible(visible);
    (Node::Branch(Branch { split: SplitView::with_priorities(orthogonal, views), children }), view)
}

/// A part's minimum and maximum width (`horizontal`) or height.
fn part_limits(part: Part, horizontal: bool) -> (f32, f32) {
    match (part, horizontal) {
        // The rail is always in the root. Grid::refresh sets its fixed width before laying out the split.
        (Part::ActivityBar, true) => (0., f32::INFINITY),
        (Part::SideBar | Part::AuxiliaryBar, true) => (SIDE_BAR_MINIMUM_WIDTH, f32::INFINITY),
        (Part::Panel, true) => (PANEL_MINIMUM_WIDTH, f32::INFINITY),
        (Part::Panel, false) => (PANEL_MINIMUM_HEIGHT, f32::INFINITY),
        (Part::Editor, true) => (EDITOR_MINIMUM_WIDTH, f32::INFINITY),
        (Part::Editor, false) => (EDITOR_MINIMUM_HEIGHT, f32::INFINITY),
        (_, false) => (0., f32::INFINITY),
    }
}

impl Branch {
    fn find(&self, part: Part) -> Option<(&Branch, usize)> {
        for (index, child) in self.children.iter().enumerate() {
            match child {
                Node::Leaf(leaf) if *leaf == part => return Some((self, index)),
                Node::Leaf(_) => {}
                Node::Branch(branch) => {
                    if let Some(found) = branch.find(part) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    fn find_mut(&mut self, part: Part) -> Option<(&mut Branch, usize)> {
        let index = self.children.iter().position(|child| matches!(child, Node::Leaf(leaf) if *leaf == part));
        if let Some(index) = index {
            return Some((self, index));
        }
        self.children.iter_mut().find_map(|child| match child {
            Node::Branch(branch) => branch.find_mut(part),
            Node::Leaf(_) => None,
        })
    }

    /// The branch `id` in depth-first order, this one first.
    fn nth_branch(&mut self, id: usize, counter: &mut usize) -> Option<&mut Branch> {
        if *counter == id {
            return Some(self);
        }
        *counter += 1;
        self.children.iter_mut().find_map(|child| match child {
            Node::Branch(branch) => branch.nth_branch(id, counter),
            Node::Leaf(_) => None,
        })
    }

    fn nth_branch_ref(&self, id: usize, counter: &mut usize) -> Option<&Branch> {
        if *counter == id {
            return Some(self);
        }
        *counter += 1;
        self.children.iter().find_map(|child| match child {
            Node::Branch(branch) => branch.nth_branch_ref(id, counter),
            Node::Leaf(_) => None,
        })
    }

    fn is_horizontal_branch(&self, id: usize, horizontal: bool, counter: &mut usize) -> Option<bool> {
        if *counter == id {
            return Some(horizontal);
        }
        *counter += 1;
        self.children.iter().find_map(|child| match child {
            Node::Branch(branch) => branch.is_horizontal_branch(id, !horizontal, counter),
            Node::Leaf(_) => None,
        })
    }

    /// gridview.ts BranchNode limits: a child branch is as wide as its widest visible child needs across this split
    /// and hidden when none of its children shows. Returns this branch's minimum and maximum across its parent.
    fn update_limits(&mut self, horizontal: bool) -> (f32, f32) {
        for (index, child) in self.children.iter_mut().enumerate() {
            if let Node::Branch(branch) = child {
                let (minimum, maximum) = branch.update_limits(!horizontal);
                self.split.set_limits(index, minimum, maximum);
                let visible = (0..branch.children.len()).any(|child| branch.split.is_view_visible(child));
                if self.split.is_view_visible(index) != visible {
                    self.split.set_view_visible(index, visible);
                }
            }
        }
        // Across the parent's direction: the largest minimum and smallest maximum of the visible children.
        let mut minimum: f32 = 0.;
        let mut maximum = f32::INFINITY;
        for (index, child) in self.children.iter().enumerate() {
            if !self.split.is_view_visible(index) {
                continue;
            }
            let (child_minimum, child_maximum) = match child {
                Node::Leaf(part) => part_limits(*part, !horizontal),
                Node::Branch(branch) => branch.limits_along(!horizontal),
            };
            minimum = minimum.max(child_minimum);
            maximum = maximum.min(child_maximum);
        }
        (minimum, maximum.max(minimum))
    }

    /// A branch's limits along its own direction (`horizontal` is that direction): the sums of its visible children.
    fn limits_along(&self, horizontal: bool) -> (f32, f32) {
        let mut minimum = 0.;
        let mut maximum = 0.;
        for (index, child) in self.children.iter().enumerate() {
            if !self.split.is_view_visible(index) {
                continue;
            }
            let (child_minimum, child_maximum) = match child {
                Node::Leaf(part) => part_limits(*part, horizontal),
                Node::Branch(branch) => branch.limits_across(horizontal),
            };
            minimum += child_minimum;
            maximum += child_maximum;
        }
        (minimum, maximum)
    }

    /// A branch's limits across its own direction (`horizontal` is the other one).
    fn limits_across(&self, horizontal: bool) -> (f32, f32) {
        let mut minimum: f32 = 0.;
        let mut maximum = f32::INFINITY;
        for (index, child) in self.children.iter().enumerate() {
            if !self.split.is_view_visible(index) {
                continue;
            }
            let (child_minimum, child_maximum) = match child {
                Node::Leaf(part) => part_limits(*part, horizontal),
                Node::Branch(branch) => branch.limits_along(horizontal),
            };
            minimum = minimum.max(child_minimum);
            maximum = maximum.min(child_maximum);
        }
        (minimum, maximum.max(minimum))
    }

    /// Lays this branch out over `size` along its direction and its children across `orthogonal`.
    fn layout(&mut self, size: f32, orthogonal: f32) {
        self.split.layout(size);
        let sizes = self.split.sizes();
        for (child, child_size) in self.children.iter_mut().zip(sizes) {
            if let Node::Branch(branch) = child {
                branch.layout(orthogonal, child_size);
            }
        }
    }

    /// gridview.ts `updateSplitviewEdgeSnappingEnablement` for this branch at `rect` and the branches in it: a view
    /// snapped at the branch's start or end shows again from its sash unless that end is the workbench's edge. Along
    /// the height the title bar and banner sit above the middle section and the status bar below it. Sizes may be
    /// fractional, so an end within half a pixel of the edge is at it.
    fn update_edge_snapping(&mut self, horizontal: bool, [x, y, width, height]: [f32; 4], grid: [f32; 2], around: Surroundings) {
        let (offset, size, total) = match horizontal {
            true => (x, width, grid[0]),
            false => (around.above + y, height, around.above + grid[1] + around.below),
        };
        self.split.set_snapping_enabled(around.edge_snapping || offset > 0.5, around.edge_snapping || offset + size < total - 0.5);
        let mut offset = 0.;
        for (child, size) in self.children.iter_mut().zip(self.split.sizes()) {
            let rect = if horizontal { [x + offset, y, size, height] } else { [x, y + offset, width, size] };
            offset += size;
            if let Node::Branch(branch) = child {
                branch.update_edge_snapping(!horizontal, rect, grid, around);
            }
        }
    }

    /// Lays the children out again after a sash in this branch moved.
    fn layout_children(&mut self) {
        let sizes = self.split.sizes();
        for (child, child_size) in self.children.iter_mut().zip(sizes) {
            if let Node::Branch(branch) = child {
                let size = branch.split.size();
                branch.layout(size, child_size);
            }
        }
    }

    fn bounds(&self, horizontal: bool, [x, y, width, height]: [f32; 4], out: &mut Vec<(Part, [f32; 4])>) {
        let mut offset = 0.;
        for (index, (child, size)) in self.children.iter().zip(self.split.sizes()).enumerate() {
            let rect = if horizontal { [x + offset, y, size, height] } else { [x, y + offset, width, size] };
            offset += size;
            if !self.split.is_view_visible(index) {
                continue;
            }
            match child {
                Node::Leaf(part) => out.push((*part, rect)),
                Node::Branch(branch) => branch.bounds(!horizontal, rect, out),
            }
        }
    }

    fn sashes(&self, horizontal: bool, [x, y, width, height]: [f32; 4], settings: LayoutSettings, panel_visible: bool, counter: &mut usize, out: &mut Vec<(Sash, SashState, [f32; 4])>) {
        let id = *counter;
        *counter += 1;
        let sizes = self.split.sizes();
        let mut offset = 0.;
        let size = settings.sash_size();
        // floatingPanels.css applies translateY and the horizontal sash's endpoint insets only without .nopanel.
        // A horizontal split lays out vertical sashes, whose translateX is independent of panel visibility.
        let shift = if horizontal || panel_visible { settings.mode.margin() / 2. } else { 0. };
        let along = if horizontal { width } else { height };
        for (index, state) in self.split.sash_states().into_iter().enumerate() {
            offset += sizes[index];
            // sash.ts `layout` centers the unshifted hit target on the split. Clip its outer half at a hidden panel.
            let start = offset + shift - size / 2.;
            let (start, extent) = if shift > 0. {
                (start.min(along - size).max(0.), size)
            } else {
                let end = (start + size).min(along);
                (start.max(0.), (end - start.max(0.)).max(0.))
            };
            let rect = if horizontal {
                [x + start, y, extent, height]
            } else {
                [x + shift, y + start, (width - shift).max(0.), extent]
            };
            out.push((Sash { branch: id, index, vertical: horizontal }, state, rect));
        }
        let mut offset = 0.;
        for (child, size) in self.children.iter().zip(sizes) {
            let rect = if horizontal { [x + offset, y, size, height] } else { [x, y + offset, width, size] };
            offset += size;
            if let Node::Branch(branch) = child {
                branch.sashes(!horizontal, rect, settings, panel_visible, counter, out);
            }
        }
    }
}

impl LayoutMode {
    pub fn margin(self) -> f32 {
        if self == Self::Modern { CARD_MARGIN } else { 0. }
    }

    /// The floating card margins of a part at `rect` (left, top, right, bottom), floatingPanels.css and layoutService.ts
    /// `getFloatingPaneCompositeHorizontalMargins`, `getFloatingPaneCompositeVerticalMargins` and
    /// `getFloatingEditorVerticalMargins`. Each card keeps the gap on its leading edge, the outermost cards the outer
    /// gutter on the window's sides and bottom. The side bar meets the activity bar flush.
    /// `top_exposed` is `isFloatingTopEdgeExposed`: no title bar and no banner above the grid.
    pub fn card_margins(self, part: Part, rect: [f32; 4], parts: &[(Part, [f32; 4])], arrangement: Arrangement, [width, height]: [f32; 2], top_exposed: bool) -> [f32; 4] {
        if self != Self::Modern {
            return [0.; 4];
        }
        let [x, y, w, h] = rect;
        let activity_bar = parts.iter().find(|(shown, _)| *shown == Part::ActivityBar).map(|(_, rect)| rect);
        let side_bar_visible = parts.iter().any(|(shown, _)| *shown == Part::SideBar);
        let left_rail = arrangement.side_bar == Position::Left;
        let right_edge = x + w >= width - 0.5;
        let left = match part {
            _ if x <= 0.5 => CARD_MARGIN,
            Part::SideBar if left_rail && activity_bar.is_some() => 0.,
            // activitybarPart.ts `needsFloatingLeadingGap`: a right rail after the side bar meets it flush.
            Part::ActivityBar if side_bar_visible => 0.,
            _ => CARD_MARGIN,
        };
        // A top or bottom panel reaching under the side bar to a right rail keeps a gap before it.
        let meets_right_rail = !left_rail && part != Part::SideBar && side_bar_visible && activity_bar.is_some_and(|rail| (rail[0] - (x + w)).abs() < 0.5);
        let right = if right_edge || meets_right_rail { CARD_MARGIN } else { 0. };
        let top = if y > 0.5 || top_exposed { CARD_MARGIN } else { 0. };
        let bottom = if y + h >= height - 0.5 { CARD_MARGIN } else { 0. };
        [left, top, right, bottom]
    }
}

#[cfg(test)]
mod tests;
