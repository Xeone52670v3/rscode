//! viewLineRenderer.ts `renderControlCharacters` with viewLines.css `.mtkcontrol`: a C0 control character (not
//! a tab) shows as its Control Pictures symbol, DEL as U+2421, a bidi format character as `[U+XXXX]`, white on dark
//! red. The text itself draws spaces there (`expand_tabs`), one column, or 8 for a bidi format character.

use std::ops::Range;

use gpui::{Div, ParentElement, Styled, div, px, rgb};

use crate::editor::injected_text::LineLayout;
use crate::editor::{char_columns, is_bidi_format_character};
#[cfg(test)]
use crate::editor::visible_column;

/// The boxes of the line's control characters. `shown` is the x the view can show of the line, in px from its start:
/// a box out of it is not built, as each of the thousands of NULs of a binary file's line has one.
pub(super) fn control_character_boxes(text: &str, layout: &LineLayout, tab_size: usize, char_width: f32, rendered_len: usize, shown: Range<f32>) -> Vec<Div> {
    let mut boxes = Vec::new();
    for (column, c) in text.chars().take(rendered_len).enumerate().filter(|(column, _)| !layout.is_hidden(*column)) {
        let picture = control_picture(c);
        if picture.is_none() && !is_bidi_format_character(c) {
            continue;
        }
        let left = layout.char_x(column) * char_width;
        let width = char_columns(c, 0, tab_size) as f32 * char_width;
        if left + width <= shown.start || left >= shown.end {
            continue;
        }
        // viewLineRenderer.ts `_renderLine`: a bidi format character is its code point, 8 columns wide.
        let label = picture.map_or_else(|| format!("[U+{:04X}]", c as u32), String::from);
        boxes.push(div().absolute().top_0().h_full().left(px(left)).w(px(width)).bg(rgb(0x960000)).text_color(rgb(0xffffff)).whitespace_nowrap().child(label));
    }
    boxes
}

/// The Control Pictures symbol of a C0 control character other than a tab, or of DEL.
pub fn control_picture(c: char) -> Option<char> {
    match c as u32 {
        9 => None,
        code @ 0..32 => char::from_u32(0x2400 + code),
        127 => Some('\u{2421}'),
        _ => None,
    }
}

#[test]
fn control_character_boxes_are_built_for_the_shown_x_only() {
    let text = "\0".repeat(10_000);
    let layout = LineLayout::new(&text, 4, []);
    assert_eq!(control_character_boxes(&text, &layout, 4, 8., 10_000, 0.0..800.).len(), 100);
    assert_eq!(control_character_boxes(&text, &layout, 4, 8., 10_000, 79_996.0..80_800.).len(), 1);
}

#[test]
fn bidi_format_characters_take_eight_columns() {
    assert_eq!(crate::editor::expand_tabs("a\u{202E}b", 4), "a        b");
    assert_eq!(visible_column("a\u{202E}b", 2, 4), 9);
    assert_eq!(crate::editor::logical_visible_column("a\u{202E}b", 2, 4), 2);
    assert_eq!(crate::editor::column_at_visible("a\u{202E}b", 9.2, 4), 2);
    assert_eq!(format!("[U+{:04X}]", '\u{61C}' as u32), "[U+061C]");
}
