use super::{Alignment, Arrangement, CARD_MARGIN, Grid, LayoutMode, LayoutSettings, Part, PartSizes, Position, Sash, Surroundings};
use crate::split_view::SashState;

fn arrangement(side_bar: Position, panel: Position, alignment: Alignment) -> Arrangement {
    Arrangement { side_bar, panel, alignment }
}

/// The reference window at 1024x768: a 35px title bar, a 28px status bar and every part showing.
fn reference_grid(arrangement: Arrangement) -> Grid {
    Grid::new(1024., 705., PartSizes::defaults(1024., 768., arrangement.panel), arrangement, LayoutSettings::default(), |_| true)
}

fn bounds(grid: &Grid, part: Part) -> [f32; 4] {
    grid.part_bounds(part).unwrap()
}

/// The reference window's title bar above the middle section and status bar below it.
const REFERENCE_SURROUNDINGS: Surroundings = Surroundings { above: 35., below: 28., edge_snapping: false };

fn sash_state(grid: &Grid, sash: Sash) -> SashState {
    grid.sashes().into_iter().find(|(shown, _, _)| *shown == sash).unwrap().1
}

#[test]
fn the_default_grid_matches_the_reference_window() {
    let grid = reference_grid(Arrangement::default());
    assert_eq!(bounds(&grid, Part::ActivityBar), [0., 0., 48., 705.]);
    assert_eq!(bounds(&grid, Part::SideBar), [48., 0., 256., 705.]);
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 464., 449.]);
    assert_eq!(bounds(&grid, Part::Panel), [304., 449., 464., 256.]);
    assert_eq!(bounds(&grid, Part::AuxiliaryBar), [768., 0., 256., 705.]);
    let sashes = grid.sashes();
    assert_eq!(sashes[0], (Sash { branch: 0, index: 0, vertical: true }, SashState::Disabled, [48., 0., 4., 705.]));
    assert_eq!(sashes[1].2, [304., 0., 4., 705.]);
    assert_eq!(sashes[2].2, [768., 0., 4., 705.]);
    assert_eq!(sashes[3], (Sash { branch: 1, index: 0, vertical: false }, sashes[3].1, [306., 449., 462., 4.]));
}

#[test]
fn a_hidden_side_bar_gives_its_width_to_the_editor_and_comes_back_at_it() {
    let mut grid = reference_grid(Arrangement::default());
    grid.set_visible(Part::SideBar, false);
    assert_eq!(bounds(&grid, Part::Editor), [48., 0., 720., 449.]);
    assert_eq!(grid.size(Part::SideBar), 256.);
    grid.set_visible(Part::SideBar, true);
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 464., 449.]);
}

#[test]
fn a_hidden_panel_gives_its_height_to_the_editor() {
    let mut grid = Grid::new(1024., 705., PartSizes::defaults(1024., 768., Position::Bottom), Arrangement::default(), LayoutSettings::default(), |part| part != Part::Panel);
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 464., 705.]);
    grid.set_visible(Part::Panel, true);
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 464., 449.]);
}
#[test]
fn a_window_resize_goes_to_the_editor_first() {
    let mut grid = reference_grid(Arrangement::default());
    grid.layout(1124., 805., LayoutSettings::default());
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 564., 549.]);
    assert_eq!(bounds(&grid, Part::Panel)[3], 256.);
}

#[test]
fn dragging_the_side_bar_sash_below_half_its_minimum_hides_it() {
    let mut grid = reference_grid(Arrangement::default());
    grid.start_sash_drag(Sash { branch: 0, index: 1, vertical: true }, 304., false);
    grid.drag_sash(304. - 256. + 84., false);
    assert!(!grid.is_visible(Part::SideBar));
    grid.end_sash_drag();
    assert_eq!(grid.part_bounds(Part::SideBar), None);
}

/// gridview.ts `updateSplitviewEdgeSnappingEnablement`: the title bar sits above the middle section, so the sash of an
/// editor the panel snapped hidden stays at its minimum and drags the editor back.
#[test]
fn an_editor_snapped_under_the_title_bar_comes_back_from_its_sash() {
    let mut grid = reference_grid(Arrangement::default());
    grid.set_surroundings(REFERENCE_SURROUNDINGS);
    let sash = Sash { branch: 1, index: 0, vertical: false };
    grid.start_sash_drag(sash, 449., false);
    grid.drag_sash(20., false);
    grid.end_sash_drag();
    assert!(!grid.is_visible(Part::Editor));
    assert_eq!(sash_state(&grid, sash), SashState::AtMinimum);
    grid.start_sash_drag(sash, 0., false);
    grid.drag_sash(300., false);
    grid.end_sash_drag();
    assert!(grid.is_visible(Part::Editor));
}

/// The status bar below the middle section: a hidden bottom panel shows again from its sash, which with no status bar
/// is the window's edge.
#[test]
fn a_hidden_bottom_panel_comes_back_from_its_sash_above_the_status_bar() {
    let mut grid = reference_grid(Arrangement::default());
    grid.set_visible(Part::Panel, false);
    let sash = Sash { branch: 1, index: 0, vertical: false };
    grid.set_surroundings(REFERENCE_SURROUNDINGS);
    assert_eq!(sash_state(&grid, sash), SashState::AtMaximum);
    // The upper half of the 4px sash receives presses. The full highlight fits above the status bar.
    let hit = grid.sashes().into_iter().find(|(shown, _, _)| *shown == sash).unwrap().2;
    assert_eq!(hit, [304., 703., 464., 2.]);
    assert_eq!(grid.sash_highlight_span(sash, SashState::AtMaximum, hit[3]), (-2., 4.));
    grid.set_surroundings(Surroundings { below: 0., ..REFERENCE_SURROUNDINGS });
    assert_eq!(sash_state(&grid, sash), SashState::Disabled);
}

/// With floatingPanels.css `.nopanel`, sash.ts `layout` centers the hit target on either edge.
/// Only the bottom reveal sash moves its `::before` up, leaving the full highlight inside the editor.
#[test]
fn modern_ui_hidden_panel_clips_large_sashes_and_moves_only_the_bottom_highlight() {
    for mode in [LayoutMode::Modern, LayoutMode::Compact] {
        for size in [12., 20.] {
            let settings = LayoutSettings { mode, sash_size: size, ..LayoutSettings::default() };
            for panel in [Position::Top, Position::Bottom] {
                let mut grid = reference_grid(arrangement(Position::Left, panel, Alignment::Center));
                grid.layout(1024., 705., settings);
                grid.set_surroundings(REFERENCE_SURROUNDINGS);
                grid.set_visible(Part::Panel, false);
                let (sash, state, hit) = grid.sashes()[3];
                let [x, _, width, height] = bounds(&grid, Part::Editor);
                let bottom = panel == Position::Bottom;
                let top = if bottom { height - size / 2. } else { 0. };
                assert_eq!(state, if bottom { SashState::AtMaximum } else { SashState::AtMinimum });
                assert_eq!(hit, [x, top, width, size / 2.], "{mode:?} {panel:?} {size}");
                let (inset, thickness) = grid.sash_highlight_span(sash, state, hit[3]);
                assert_eq!((hit[1] + inset, thickness), if bottom { (height - size / 2. - 4., 8.) } else { (0., 4.) });

                grid.set_visible(Part::Panel, true);
                grid.resize(Part::Panel, super::PANEL_MINIMUM_HEIGHT);
                let (sash, state, hit) = grid.sashes()[3];
                assert_eq!(state, if bottom { SashState::AtMaximum } else { SashState::AtMinimum });
                assert_eq!(hit[3], size);
                assert_eq!(grid.sash_highlight_span(sash, state, hit[3]), ((size - 8.) / 2., 8.));
            }
        }
    }
}

/// layout.ts `edgeSnapping`: a side bar snapped against the window's left edge, with the activity bar hidden, shows
/// again from its sash only while the window is full screen.
#[test]
fn a_side_bar_snapped_at_the_window_edge_comes_back_from_its_sash_only_in_full_screen() {
    let mut grid = reference_grid(Arrangement::default());
    grid.set_visible(Part::ActivityBar, false);
    grid.set_visible(Part::SideBar, false);
    let sash = Sash { branch: 0, index: 1, vertical: true };
    grid.set_surroundings(REFERENCE_SURROUNDINGS);
    assert_eq!(sash_state(&grid, sash), SashState::Disabled);
    grid.set_surroundings(Surroundings { edge_snapping: true, ..REFERENCE_SURROUNDINGS });
    assert_eq!(sash_state(&grid, sash), SashState::AtMinimum);
}

/// A branch whose views all hid has no room, here the editor's row in a hidden column: its sashes lay out at its start.
#[test]
fn the_sashes_of_a_branch_with_no_room_lay_out_at_its_start() {
    let mut grid = reference_grid(arrangement(Position::Left, Position::Bottom, Alignment::Justify));
    for part in [Part::SideBar, Part::Editor, Part::AuxiliaryBar, Part::Panel] {
        grid.set_visible(part, false);
    }
    let row = grid.sashes().into_iter().filter(|(sash, _, _)| sash.branch == 2).map(|(_, _, rect)| rect).collect::<Vec<_>>();
    assert_eq!(row, [[48., 0., CARD_MARGIN, 0.]; 2]);
}

#[test]
fn the_panel_keeps_the_editor_column_at_least_its_minimum_width() {
    let mut grid = reference_grid(Arrangement::default());
    grid.start_sash_drag(Sash { branch: 0, index: 1, vertical: true }, 304., false);
    grid.drag_sash(2000., false);
    assert_eq!(bounds(&grid, Part::Editor)[2], 300.);
}

#[test]
fn a_right_side_bar_mirrors_the_row() {
    let grid = reference_grid(arrangement(Position::Right, Position::Bottom, Alignment::Center));
    assert_eq!(bounds(&grid, Part::AuxiliaryBar), [0., 0., 256., 705.]);
    assert_eq!(bounds(&grid, Part::Editor), [256., 0., 464., 449.]);
    assert_eq!(bounds(&grid, Part::SideBar), [720., 0., 256., 705.]);
    assert_eq!(bounds(&grid, Part::ActivityBar), [976., 0., 48., 705.]);
}

#[test]
fn a_right_rail_without_the_side_bar_takes_the_leading_gap() {
    let mut grid = reference_grid(arrangement(Position::Right, Position::Bottom, Alignment::Center));
    grid.set_visible(Part::SideBar, false);
    assert_eq!(bounds(&grid, Part::ActivityBar), [972., 0., 52., 705.]);
    grid.set_visible(Part::SideBar, true);
    assert_eq!(bounds(&grid, Part::ActivityBar), [976., 0., 48., 705.]);
}

#[test]
fn a_side_panel_sits_next_to_the_editor_at_a_quarter_of_the_width() {
    let wide = |panel| Grid::new(1400., 705., PartSizes::defaults(1400., 768., panel), arrangement(Position::Left, panel, Alignment::Center), LayoutSettings::default(), |_| true);
    let grid = wide(Position::Right);
    assert_eq!(bounds(&grid, Part::Editor), [348., 0., 402., 705.]);
    assert_eq!(bounds(&grid, Part::Panel), [750., 0., 350., 705.]);
    assert_eq!(bounds(&wide(Position::Left), Part::Panel), [348., 0., 350., 705.]);
}

#[test]
fn a_justified_panel_spans_under_both_side_bars() {
    let grid = reference_grid(arrangement(Position::Left, Position::Bottom, Alignment::Justify));
    assert_eq!(bounds(&grid, Part::SideBar), [48., 0., 256., 449.]);
    assert_eq!(bounds(&grid, Part::Editor), [304., 0., 464., 449.]);
    assert_eq!(bounds(&grid, Part::AuxiliaryBar), [768., 0., 256., 449.]);
    assert_eq!(bounds(&grid, Part::Panel), [48., 449., 976., 256.]);
    // The editor row's sashes follow the root's and the column's.
    assert_eq!(grid.sashes().iter().filter(|(sash, ..)| sash.branch == 2).count(), 2);
}

#[test]
fn left_and_right_alignment_span_the_panel_under_one_side_bar() {
    let grid = reference_grid(arrangement(Position::Left, Position::Top, Alignment::Left));
    assert_eq!(bounds(&grid, Part::Panel), [48., 0., 720., 256.]);
    assert_eq!(bounds(&grid, Part::SideBar), [48., 256., 256., 449.]);
    assert_eq!(bounds(&grid, Part::AuxiliaryBar), [768., 0., 256., 705.]);
    let grid = reference_grid(arrangement(Position::Left, Position::Bottom, Alignment::Right));
    assert_eq!(bounds(&grid, Part::Panel), [304., 449., 720., 256.]);
    assert_eq!(bounds(&grid, Part::SideBar), [48., 0., 256., 705.]);
}

#[test]
fn a_hidden_editor_maximizes_the_panel() {
    let mut grid = reference_grid(Arrangement::default());
    grid.set_visible(Part::Editor, false);
    assert_eq!(bounds(&grid, Part::Panel), [304., 0., 464., 705.]);
}

/// layoutService.test.ts `getFloatingPaneCompositeHorizontalMargins` and `getFloatingPaneCompositeVerticalMargins`
/// for the default density, here from the parts' places.
#[test]
fn card_margins_follow_the_floating_layout() {
    let margins = |grid: &Grid, part: Part| LayoutMode::Modern.card_margins(part, bounds(grid, part), &grid.bounds(), grid.arrangement(), grid.dimensions(), false);
    let grid = reference_grid(Arrangement::default());
    assert_eq!(margins(&grid, Part::ActivityBar), [CARD_MARGIN, 0., 0., CARD_MARGIN]);
    assert_eq!(margins(&grid, Part::SideBar), [0., 0., 0., CARD_MARGIN]);
    assert_eq!(margins(&grid, Part::Editor), [CARD_MARGIN, 0., 0., 0.]);
    assert_eq!(margins(&grid, Part::Panel), [CARD_MARGIN, CARD_MARGIN, 0., CARD_MARGIN]);
    assert_eq!(margins(&grid, Part::AuxiliaryBar), [CARD_MARGIN, 0., CARD_MARGIN, CARD_MARGIN]);
    let grid = reference_grid(arrangement(Position::Right, Position::Bottom, Alignment::Justify));
    assert_eq!(margins(&grid, Part::SideBar), [CARD_MARGIN, 0., 0., 0.]);
    assert_eq!(margins(&grid, Part::ActivityBar), [0., 0., CARD_MARGIN, CARD_MARGIN]);
    assert_eq!(margins(&grid, Part::Panel), [CARD_MARGIN, CARD_MARGIN, CARD_MARGIN, CARD_MARGIN]);
    let grid = reference_grid(arrangement(Position::Left, Position::Top, Alignment::Center));
    assert_eq!(margins(&grid, Part::Editor), [CARD_MARGIN, CARD_MARGIN, 0., CARD_MARGIN]);
    assert_eq!(margins(&grid, Part::Panel), [CARD_MARGIN, 0., 0., 0.]);
}

/// activitybarPart.ts with `window.density.layout: compact`: a 40px rail, and sashes centered on the seams.
#[test]
fn compact_density_narrows_the_rail_and_centers_the_sashes() {
    let compact = LayoutSettings { mode: LayoutMode::Compact, ..LayoutSettings::default() };
    let grid = Grid::new(1024., 707., PartSizes::defaults(1024., 768., Position::Bottom), Arrangement::default(), compact, |_| true);
    assert_eq!(bounds(&grid, Part::ActivityBar), [0., 0., 40., 707.]);
    let [x, ..] = bounds(&grid, Part::Editor);
    let sashes = grid.sashes();
    assert_eq!(sashes[1].2, [x - 2., 0., 4., 707.]);
    let [_, y, width, _] = bounds(&grid, Part::Panel);
    assert_eq!(sashes[3].2, [x, y - 2., width, 4.]);
    let mut grid = Grid::new(1024., 707., PartSizes::defaults(1024., 768., Position::Bottom), arrangement(Position::Right, Position::Bottom, Alignment::Center), compact, |part| part != Part::SideBar);
    assert_eq!(bounds(&grid, Part::ActivityBar)[2], 40., "compact density never adds the right rail's leading gap");
    grid.layout(1024., 707., LayoutSettings::default());
    assert_eq!(bounds(&grid, Part::ActivityBar)[2], 52.);
}

/// layoutService.test.ts: disabled floating panels reserve no margins, even at exposed window edges.
#[test]
fn classic_and_compact_modern_ui_leave_every_part_flush_in_all_panel_positions() {
    for side in [Position::Left, Position::Right] {
        for panel in [Position::Bottom, Position::Top, Position::Left, Position::Right] {
            for alignment in [Alignment::Center, Alignment::Left, Alignment::Right, Alignment::Justify] {
                let arrangement = arrangement(side, panel, alignment);
                let mut grid = Grid::new(1440., 800., PartSizes::defaults(1440., 857., panel), arrangement, LayoutSettings::default(), |_| true);
                for mode in [LayoutMode::Classic, LayoutMode::Compact] {
                    grid.layout(1440., 800., LayoutSettings { mode, ..LayoutSettings::default() });
                    for visible in [true, false] {
                        grid.set_visible(Part::Panel, visible);
                        let parts = grid.bounds();
                        for &(part, rect) in &parts {
                            assert_eq!(mode.card_margins(part, rect, &parts, arrangement, grid.dimensions(), true), [0.; 4], "{mode:?} {arrangement:?} {part:?}");
                        }
                        assert_eq!(grid.is_visible(Part::Panel), visible);
                    }
                }
            }
        }
    }
}

/// activitybarPart.ts `baseWidth`, `floatingHorizontalGutter` and `needsFloatingLeadingGap`.
#[test]
fn modern_ui_and_the_activity_bar_size_are_independent_when_the_rail_moves_or_hides() {
    let arrangement = arrangement(Position::Right, Position::Bottom, Alignment::Center);
    let mut grid = reference_grid(arrangement);
    for (mode, compact, rail, alone) in [
        (LayoutMode::Classic, false, 48., 48.),
        (LayoutMode::Classic, true, 36., 36.),
        (LayoutMode::Modern, true, 40., 44.),
        (LayoutMode::Compact, true, 32., 32.),
        (LayoutMode::Compact, false, 40., 40.),
        (LayoutMode::Modern, false, 48., 52.),
    ] {
        grid.set_visible(Part::ActivityBar, false);
        grid.layout(1024., 705., LayoutSettings { mode, activity_bar_compact: compact, ..LayoutSettings::default() });
        grid.set_visible(Part::ActivityBar, true);
        assert_eq!(bounds(&grid, Part::ActivityBar), [1024. - rail, 0., rail, 705.]);
        grid.set_visible(Part::SideBar, false);
        assert_eq!(bounds(&grid, Part::ActivityBar), [1024. - alone, 0., alone, 705.]);
        grid.set_visible(Part::SideBar, true);
        assert_eq!(grid.size(Part::SideBar), 256.);
        assert_eq!(grid.size(Part::Panel), 256.);
    }
}

/// sash.ts `layout`: the hit target straddles the boundary. Only a gap shifts its center.
#[test]
fn classic_sashes_center_on_each_split_and_follow_modern_ui_changes_at_the_same_window_size() {
    let mut grid = reference_grid(Arrangement::default());
    grid.layout(1024., 705., LayoutSettings { mode: LayoutMode::Classic, ..LayoutSettings::default() });
    let sashes = grid.sashes();
    assert_eq!(sashes[1].2, [302., 0., 4., 705.]);
    assert_eq!(sashes[2].2, [766., 0., 4., 705.]);
    assert_eq!(sashes[3].2, [304., 447., 464., 4.]);
    grid.layout(1024., 705., LayoutSettings { mode: LayoutMode::Classic, sash_size: 12., ..LayoutSettings::default() });
    assert_eq!(grid.sashes()[1].2, [298., 0., 12., 705.]);
    assert_eq!(grid.sashes()[3].2, [304., 443., 464., 12.]);
    grid.layout(1024., 705., LayoutSettings::default());
    assert_eq!(grid.sashes()[1].2, [304., 0., 4., 705.]);
    assert_eq!(grid.sashes()[3].2, [306., 449., 462., 4.]);
}

/// A classic reveal sash ends at the title or status bar. It takes half its configured size from the editor.
#[test]
fn modern_ui_off_clips_reveal_sashes_at_both_ends_of_the_editor() {
    let settings = LayoutSettings { mode: LayoutMode::Classic, sash_size: 12., ..LayoutSettings::default() };
    for (panel, y) in [(Position::Top, 0.), (Position::Bottom, 705.)] {
        let mut grid = reference_grid(arrangement(Position::Left, panel, Alignment::Center));
        grid.layout(1024., 711., settings);
        grid.set_surroundings(Surroundings { below: 22., ..REFERENCE_SURROUNDINGS });
        grid.set_visible(Part::Panel, false);
        let (sash, state, rect) = grid.sashes()[3];
        assert_ne!(state, SashState::Disabled);
        assert_eq!(rect, [304., y, 464., 6.]);
        assert_eq!(grid.sash_highlight_span(sash, state, rect[3]), if panel == Position::Bottom { (2., 4.) } else { (0., 4.) });
        assert!(!grid.shows_sash_grip(sash));
        grid.set_visible(Part::Panel, true);
        assert_eq!(grid.size(Part::Panel), 256.);
        assert_eq!(grid.sashes()[3].2[3], 12.);
    }
}

#[test]
fn modern_ui_grips_mark_the_gap_beside_a_standalone_rail_but_leave_collapsed_edges_clear() {
    let mut grid = reference_grid(Arrangement::default());
    let primary = grid.sashes()[1].0;
    let panel = grid.sashes()[3].0;
    assert!(grid.shows_sash_grip(panel));
    grid.set_visible(Part::Panel, false);
    assert!(!grid.shows_sash_grip(panel));
    grid.set_visible(Part::SideBar, false);
    assert!(grid.shows_sash_grip(primary));
    grid.set_visible(Part::ActivityBar, false);
    assert!(!grid.shows_sash_grip(primary));
    grid.set_visible(Part::ActivityBar, true);
    grid.layout(1024., 707., LayoutSettings { mode: LayoutMode::Compact, ..LayoutSettings::default() });
    assert!(!grid.shows_sash_grip(primary));
}
