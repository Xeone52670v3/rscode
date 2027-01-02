//! The `gutterIconPath` and `gutterIconSize` of a decoration type: abstractCodeEditorService.ts
//! `getCSSTextForModelDecorationGlyphMarginClassName` writes them as `background:url(...) center center no-repeat;` and
//! `background-size:...;` of the line's element in the glyph margin.

use std::sync::Arc;

use base64::Engine;
use gpui::{Image, ImageFormat};
use serde_json::Value;

use super::decoration_types::{CssLength, css_tokens};

/// A CSS `background-size`; a length of `None` is `auto`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundSize {
    Contain,
    Cover,
    Lengths(Option<CssLength>, Option<CssLength>),
}

impl BackgroundSize {
    const AUTO: Self = BackgroundSize::Lengths(None, None);

    fn parse(css: &str) -> Self {
        let tokens = css_tokens(css);
        match tokens.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["contain"] => BackgroundSize::Contain,
            ["cover"] => BackgroundSize::Cover,
            [width] => BackgroundSize::Lengths(CssLength::parse(width), None),
            [width, height] => BackgroundSize::Lengths(CssLength::parse(width), CssLength::parse(height)),
            _ => Self::AUTO,
        }
    }
}

/// A decoded icon of a decoration type, for one theme kind.
#[derive(Clone, Debug, PartialEq)]
pub struct GutterIcon {
    pub image: Arc<Image>,
    pub size: BackgroundSize,
    /// From the type's `light` or `dark` object, whose rule is more specific than every type's unthemed one.
    pub themed: bool,
}

/// Where an icon's bytes are: in its `data:` URI, or a file to read.
#[derive(Debug, PartialEq)]
pub enum IconSource {
    Bytes(Vec<u8>),
    File(files::Resource),
}

/// The `gutterIconPath` of one rule (the type's options, or their `light` or `dark` object) with its size. A size
/// without a path is no rule.
pub fn icon_rule(options: &Value) -> Option<(IconSource, BackgroundSize)> {
    let uri = &options["gutterIconPath"];
    let part = |name: &str| uri[name].as_str().unwrap_or_default().to_string();
    let source = match uri["scheme"].as_str()? {
        "data" => IconSource::Bytes(data_uri_bytes(&part("path"), &part("query"))?),
        _ => IconSource::File(exthost::main_thread_files::resource(uri)),
    };
    Some((source, options["gutterIconSize"].as_str().map_or(BackgroundSize::AUTO, BackgroundSize::parse)))
}

/// The content of a `data:` URI whose path `URI.parse` decoded already: `image/svg+xml,<svg ...>`, or in base64.
fn data_uri_bytes(path: &str, query: &str) -> Option<Vec<u8>> {
    let (media_type, data) = path.split_once(',')?;
    if media_type.trim_end().to_ascii_lowercase().ends_with(";base64") {
        let data: String = data.chars().filter(|c| !c.is_whitespace() && *c != '=').collect();
        return base64::engine::general_purpose::STANDARD_NO_PAD.decode(data).ok();
    }
    Some(if query.is_empty() { data.to_string() } else { format!("{data}?{query}") }.into_bytes())
}

impl GutterIcon {
    /// `None` when the bytes are no image GPUI draws.
    pub fn new(bytes: Vec<u8>, size: BackgroundSize, themed: bool) -> Option<Self> {
        let format = image_format(&bytes)?;
        // CSS Images: `auto` contains an image without a size of its own, as an SVG with a `viewBox` alone is.
        let size = if size == BackgroundSize::AUTO && format == ImageFormat::Svg && !svg_has_size(&bytes) { BackgroundSize::Contain } else { size };
        Some(GutterIcon { image: Arc::new(Image::from_bytes(format, bytes)), size, themed })
    }
}

/// The image format by its magic bytes.
pub fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageFormat::Png),
        [0xFF, 0xD8, ..] => Some(ImageFormat::Jpeg),
        [b'G', b'I', b'F', ..] => Some(ImageFormat::Gif),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(ImageFormat::Webp),
        [b'B', b'M', ..] => Some(ImageFormat::Bmp),
        [0, 0, 1, 0, ..] => Some(ImageFormat::Ico),
        // A comment or a doctype of any length can come before the root element.
        _ if bytes.windows(4).any(|window| window == b"<svg") => Some(ImageFormat::Svg),
        _ => None,
    }
}

/// Whether the root element has a `width` or `height` that is no percentage.
fn svg_has_size(svg: &[u8]) -> bool {
    let svg = String::from_utf8_lossy(svg);
    let Some(tag) = svg.find("<svg").map(|start| &svg[start..]) else { return false };
    let tag = &tag[..tag.find('>').unwrap_or(tag.len())];
    ["width", "height"].iter().any(|name| {
        tag.match_indices(name).any(|(at, _)| {
            let value = tag[at + name.len()..].trim_start().strip_prefix('=').map(str::trim_start);
            let value = value.and_then(|value| value.split(['"', '\'']).nth(1));
            tag[..at].ends_with(char::is_whitespace) && value.is_some_and(|value| !value.trim_end().ends_with('%'))
        })
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn data_icon(path: &str) -> Value {
        json!({ "gutterIconPath": { "$mid": 1, "scheme": "data", "path": path } })
    }

    /// `Uri.parse('data:image/svg+xml,' + encodeURIComponent(svg))` as the Bookmarks extension makes it, and base64.
    #[test]
    fn a_data_uri_icon_is_read_from_its_path() {
        let bytes = |path: &str| icon_rule(&data_icon(path)).map(|(source, _)| source);
        assert_eq!(bytes("image/svg+xml,<svg fill=\"#f00\"/>"), Some(IconSource::Bytes(b"<svg fill=\"#f00\"/>".to_vec())));
        assert_eq!(bytes("image/svg+xml;base64,PHN2Zy8+"), Some(IconSource::Bytes(b"<svg/>".to_vec())));
        assert_eq!(bytes("image/svg+xml;charset=utf-8;base64,PHN2Zz4="), Some(IconSource::Bytes(b"<svg>".to_vec())));
        assert_eq!(bytes("no comma"), None);
        assert!(GutterIcon::new(b"plain text".to_vec(), BackgroundSize::AUTO, false).is_none());
    }

    #[test]
    fn a_file_icon_keeps_its_resource_and_size() {
        let options = json!({ "gutterIconPath": { "$mid": 1, "scheme": "file", "path": "/x/dot.svg" }, "gutterIconSize": "80% auto" });
        assert_eq!(icon_rule(&options), Some((IconSource::File(files::Resource::file("/x/dot.svg")), BackgroundSize::Lengths(Some(CssLength::Percent(80.)), None))));
        assert_eq!(icon_rule(&json!({ "gutterIconSize": "contain" })), None);
        assert_eq!(["contain", "cover", "auto", "8px 9px"].map(BackgroundSize::parse), [
            BackgroundSize::Contain,
            BackgroundSize::Cover,
            BackgroundSize::AUTO,
            BackgroundSize::Lengths(Some(CssLength::Px(8.)), Some(CssLength::Px(9.))),
        ]);
    }

    /// Chromium's CSS background draws each of these, however late an SVG's root element comes.
    #[test]
    fn the_format_is_told_by_the_content() {
        let commented = format!("<!--{}--><svg/>", "x".repeat(520));
        assert_eq!(image_format(commented.as_bytes()), Some(ImageFormat::Svg));
        assert_eq!(image_format(b"BM\x3a\0\0\0"), Some(ImageFormat::Bmp));
        assert_eq!(image_format(&[0, 0, 1, 0, 1, 0]), Some(ImageFormat::Ico));
        assert_eq!(image_format(&[0, 0, 2, 0, 1, 0]), None, "a cursor");
        assert_eq!(image_format("x".repeat(600).as_bytes()), None);
        assert_eq!(image_format(b""), None);
    }

    /// Chromium draws `background-size: auto` at the image's own size, and fits an SVG that has none into the box.
    #[test]
    fn an_svg_without_a_size_fits_the_margin() {
        let size = |svg: &str| GutterIcon::new(svg.as_bytes().to_vec(), BackgroundSize::AUTO, false).unwrap().size;
        assert_eq!(size("<?xml version=\"1.0\" ?><svg height=\"16px\" viewBox=\"0 0 16 16\" width=\"16px\">"), BackgroundSize::AUTO);
        assert_eq!(size("<svg viewBox='0 0 512 512' stroke-width='2'>"), BackgroundSize::Contain);
        assert_eq!(size("<svg width='100%' height='100%'>"), BackgroundSize::Contain);
    }
}
