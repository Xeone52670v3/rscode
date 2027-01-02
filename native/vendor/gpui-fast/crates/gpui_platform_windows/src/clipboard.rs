use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui_util::collections::FxHashMap;
use itertools::Itertools;
use windows::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_BUSY, HANDLE, HGLOBAL},
    System::{
        DataExchange::{
            CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats,
            GetClipboardData, GetClipboardFormatNameW, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::{DragQueryFileW, HDROP},
};
use windows::core::{HRESULT, HSTRING, Owned};

use gpui::{
    ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Image, ImageFormat, hash,
};

const DRAGDROP_GET_FILES_COUNT: u32 = 0xFFFFFFFF;

static CLIPBOARD_HASH_FORMAT: LazyLock<u32> = LazyLock::new(|| {
    try_register_clipboard_format("GPUI internal text hash").unwrap_or(0)
});
static CLIPBOARD_METADATA_FORMAT: LazyLock<u32> = LazyLock::new(|| {
    try_register_clipboard_format("GPUI internal metadata").unwrap_or(0)
});
static CLIPBOARD_SVG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| try_register_clipboard_format("image/svg+xml").unwrap_or(0));
static CLIPBOARD_GIF_FORMAT: LazyLock<u32> =
    LazyLock::new(|| try_register_clipboard_format("GIF").unwrap_or(0));
static CLIPBOARD_PNG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| try_register_clipboard_format("PNG").unwrap_or(0));
static CLIPBOARD_JPG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| try_register_clipboard_format("JFIF").unwrap_or(0));

static IMAGE_FORMATS_MAP: LazyLock<FxHashMap<u32, ImageFormat>> = LazyLock::new(|| {
    let mut map = FxHashMap::default();
    for (format, kind) in [
        (*CLIPBOARD_PNG_FORMAT, ImageFormat::Png),
        (*CLIPBOARD_GIF_FORMAT, ImageFormat::Gif),
        (*CLIPBOARD_JPG_FORMAT, ImageFormat::Jpeg),
        (*CLIPBOARD_SVG_FORMAT, ImageFormat::Svg),
    ] {
        if format != 0 {
            map.insert(format, kind);
        }
    }
    map
});

fn try_register_clipboard_format(format: &str) -> Option<u32> {
    if format.is_empty() || format.contains('\0') {
        return None;
    }
    // SAFETY: the HSTRING keeps the NUL-terminated name alive for the call.
    let ret = unsafe { RegisterClipboardFormatW(&HSTRING::from(format)) };
    if ret == 0 {
        log::error!(
            "Failed to register clipboard format: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    log::debug!("Registered clipboard format {format} as {ret}");
    Some(ret)
}

fn get_clipboard_data(format: u32) -> Option<LockedGlobal> {
    let global = HGLOBAL(unsafe { GetClipboardData(format).ok() }?.0);
    LockedGlobal::lock(global)
}

pub(crate) fn write_to_clipboard(item: ClipboardItem) {
    let Some(_clip) = ClipboardGuard::open() else {
        return;
    };

    let result: Result<()> = (|| {
        unsafe { EmptyClipboard()? };
        for entry in item.entries() {
            match entry {
                ClipboardEntry::String(string) => write_string(string)?,
                ClipboardEntry::Image(image) => write_image(image)?,
                ClipboardEntry::ExternalPaths(_) => {}
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        log::error!("Failed to write to clipboard: {e}");
    }
}

/// Electron's `writeBuffer`: the bytes under the clipboard format registered for `format`, alone (the clipboard
/// emptied first) or beside what the app wrote last.
pub(crate) fn write_clipboard_format(format: &str, data: &[u8], beside_text: bool) {
    let Some(format_id) = try_register_clipboard_format(format) else {
        return;
    };
    let Some(_clip) = ClipboardGuard::open() else {
        return;
    };
    let result: Result<()> = (|| {
        if !beside_text {
            // SAFETY: clipboard is currently open via `ClipboardGuard`.
            unsafe { EmptyClipboard()? };
        }
        set_clipboard_bytes(data, format_id)
    })();
    if let Err(e) = result {
        log::error!("Failed to write {format} to clipboard: {e}");
    }
}

/// Electron's `readBuffer`: the bytes under the clipboard format registered for `format`.
pub(crate) fn read_clipboard_format(format: &str) -> Option<Vec<u8>> {
    let format = try_register_clipboard_format(format)?;
    let _clip = ClipboardGuard::open()?;
    get_clipboard_data(format).map(|locked| locked.as_bytes().to_vec())
}

pub(crate) fn read_from_clipboard() -> Option<ClipboardItem> {
    let _clip = ClipboardGuard::open()?;

    let mut entries = Vec::new();
    let mut have_text = false;
    let mut have_image = false;
    let mut have_files = false;

    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };

        if !have_text && format == CF_UNICODETEXT.0 as u32 {
            if let Some(entry) = read_string() {
                entries.push(entry);
                have_text = true;
            }
        } else if !have_image && is_image_format(format) {
            if let Some(entry) = read_image(format) {
                entries.push(entry);
                have_image = true;
            }
        } else if !have_files && format == CF_HDROP.0 as u32 {
            if let Some(entry) = read_files() {
                entries.push(entry);
                have_files = true;
            }
        }
    }

    if entries.is_empty() {
        log_unsupported_clipboard_formats();
        return None;
    }
    Some(ClipboardItem { entries })
}

pub(crate) fn with_file_names<F>(hdrop: HDROP, mut f: F)
where
    F: FnMut(String),
{
    let file_count = unsafe { DragQueryFileW(hdrop, DRAGDROP_GET_FILES_COUNT, None) };
    for file_index in 0..file_count {
        let filename_length = unsafe { DragQueryFileW(hdrop, file_index, None) } as usize;
        let mut buffer = vec![0u16; filename_length + 1];
        let ret = unsafe { DragQueryFileW(hdrop, file_index, Some(buffer.as_mut_slice())) };
        if ret == 0 {
            log::error!("unable to read file name of dragged file");
            continue;
        }
        match String::from_utf16(&buffer[0..filename_length]) {
            Ok(file_name) => f(file_name),
            Err(e) => log::error!("dragged file name is not UTF-16: {}", e),
        }
    }
}

fn set_clipboard_bytes<T>(data: &[T], format: u32) -> Result<()> {
    unsafe {
        let global = Owned::new(GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(data))?);
        let ptr = GlobalLock(*global);
        anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as _, data.len());
        GlobalUnlock(*global).ok();
        SetClipboardData(format, Some(HANDLE(global.0)))?;
        // SetClipboardData succeeded — the system now owns the memory.
        std::mem::forget(global);
    }
    Ok(())
}

fn get_clipboard_string(format: u32) -> Option<String> {
    let locked = get_clipboard_data(format)?;
    let bytes = locked.as_bytes();
    let words_len = bytes.len() / std::mem::size_of::<u16>();
    if words_len == 0 {
        return Some(String::new());
    }
    let slice = unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, words_len) };
    let actual_len = slice.iter().position(|&c| c == 0).unwrap_or(words_len);
    Some(String::from_utf16_lossy(&slice[..actual_len]))
}

fn is_image_format(format: u32) -> bool {
    IMAGE_FORMATS_MAP.contains_key(&format) || format == CF_DIB.0 as u32
}

fn write_string(item: &ClipboardString) -> Result<()> {
    // CF_UNICODETEXT is null-terminated, so replace embedded NUL characters with spaces.
    let text = item.text.replace('\0', " ").replace("\r\n", "\n");
    // Windows applications expect CRLF line endings in CF_UNICODETEXT.
    let wide: Vec<u16> = text
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(Some(0))
        .collect_vec();
    set_clipboard_bytes(&wide, CF_UNICODETEXT.0 as u32)?;

    if let Some(metadata) = item.metadata.as_ref()
        && *CLIPBOARD_HASH_FORMAT != 0
        && *CLIPBOARD_METADATA_FORMAT != 0
    {
        let hash_bytes = ClipboardString::text_hash(&text).to_ne_bytes();
        set_clipboard_bytes(&hash_bytes, *CLIPBOARD_HASH_FORMAT)?;

        let wide: Vec<u16> = metadata.encode_utf16().chain(Some(0)).collect_vec();
        set_clipboard_bytes(&wide, *CLIPBOARD_METADATA_FORMAT)?;
    }
    Ok(())
}

fn write_image(item: &Image) -> Result<()> {
    let native_format = match item.format {
        ImageFormat::Svg => Some(*CLIPBOARD_SVG_FORMAT),
        ImageFormat::Gif => Some(*CLIPBOARD_GIF_FORMAT),
        ImageFormat::Png => Some(*CLIPBOARD_PNG_FORMAT),
        ImageFormat::Jpeg => Some(*CLIPBOARD_JPG_FORMAT),
        _ => None,
    }
    .filter(|&format| format != 0);
    if let Some(format) = native_format {
        set_clipboard_bytes(item.bytes(), format)?;
    }

    // Also provide a PNG copy for broad compatibility.
    // SVG can't be rasterized by the image crate, so skip it.
    if item.format != ImageFormat::Svg
        && native_format != Some(*CLIPBOARD_PNG_FORMAT)
        && *CLIPBOARD_PNG_FORMAT != 0
    {
        if let Some(png_bytes) = convert_to_png(item.bytes(), item.format) {
            set_clipboard_bytes(&png_bytes, *CLIPBOARD_PNG_FORMAT)?;
        }
    }
    Ok(())
}

fn convert_to_png(bytes: &[u8], format: ImageFormat) -> Option<Vec<u8>> {
    let img_format = gpui_to_image_format(format)?;
    let image = image::load_from_memory_with_format(bytes, img_format)
        .map_err(|e| log::warn!("Failed to decode image for PNG conversion: {e}"))
        .ok()?;
    let mut buf = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| log::warn!("Failed to encode PNG: {e}"))
        .ok()?;
    Some(buf)
}

fn read_string() -> Option<ClipboardEntry> {
    // Normalize to LF so that apps the same line endings on every platform.
    let text = get_clipboard_string(CF_UNICODETEXT.0 as u32)?.replace("\r\n", "\n");
    let metadata = read_clipboard_metadata(&text);
    Some(ClipboardEntry::String(ClipboardString { text, metadata }))
}

fn read_clipboard_metadata(text: &str) -> Option<String> {
    if *CLIPBOARD_HASH_FORMAT == 0 || *CLIPBOARD_METADATA_FORMAT == 0 {
        return None;
    }
    let locked = get_clipboard_data(*CLIPBOARD_HASH_FORMAT)?;
    let hash_bytes: [u8; 8] = locked.as_bytes().get(..8)?.try_into().ok()?;
    let hash = u64::from_ne_bytes(hash_bytes);
    if hash != ClipboardString::text_hash(text) {
        return None;
    }
    get_clipboard_string(*CLIPBOARD_METADATA_FORMAT)
}

fn read_image(format: u32) -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(format)?;
    let (bytes, image_format) = if format == CF_DIB.0 as u32 {
        (convert_dib_to_bmp(locked.as_bytes())?, ImageFormat::Bmp)
    } else {
        let image_format = *IMAGE_FORMATS_MAP.get(&format)?;
        (locked.as_bytes().to_vec(), image_format)
    };
    let id = hash(&bytes);
    Some(ClipboardEntry::Image(Image {
        format: image_format,
        bytes,
        id,
    }))
}

fn read_files() -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(CF_HDROP.0 as u32)?;
    let hdrop = HDROP(locked.ptr as *mut _);
    let mut filenames = Vec::new();
    with_file_names(hdrop, |name| filenames.push(std::path::PathBuf::from(name)));
    Some(ClipboardEntry::ExternalPaths(ExternalPaths(
        filenames.into(),
    )))
}

/// DIB is BMP without the 14-byte BITMAPFILEHEADER. Prepend one.
fn convert_dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }

    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    let color_table_size = if bit_count <= 8 {
        let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
        (if colors_used == 0 {
            1u32 << bit_count
        } else {
            colors_used
        }) * 4
    } else if compression == 3 {
        12 // BI_BITFIELDS
    } else {
        0
    };

    let pixel_offset = 14 + header_size + color_table_size;
    let file_size = 14 + dib.len() as u32;

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]); // reserved
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn decode_clipboard_format_name(buffer: &[u16], len: i32) -> String {
    let len = usize::try_from(len).unwrap_or(0).min(buffer.len());
    let actual_len = buffer[..len]
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(len);
    String::from_utf16_lossy(&buffer[..actual_len])
}

fn log_unsupported_clipboard_formats() {
    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };
        let mut buffer = [0u16; 64];
        // SAFETY: `buffer` is a valid mutable UTF-16 slice of 64 elements.
        let len = unsafe { GetClipboardFormatNameW(format, &mut buffer) };
        let format_name = decode_clipboard_format_name(&buffer, len);
        log::warn!(
            "Try to paste with unsupported clipboard format: {}, {}.",
            format,
            format_name
        );
    }
}

fn gpui_to_image_format(value: ImageFormat) -> Option<image::ImageFormat> {
    match value {
        ImageFormat::Png => Some(image::ImageFormat::Png),
        ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        ImageFormat::Webp => Some(image::ImageFormat::WebP),
        ImageFormat::Gif => Some(image::ImageFormat::Gif),
        ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        ImageFormat::Tiff => Some(image::ImageFormat::Tiff),
        other => {
            log::warn!("No image crate equivalent for format: {other:?}");
            None
        }
    }
}

const CLIPBOARD_RETRY_BUDGET: Duration = Duration::from_millis(8);

fn clipboard_busy(code: HRESULT) -> bool {
    code == HRESULT::from_win32(ERROR_ACCESS_DENIED.0) || code == HRESULT::from_win32(ERROR_BUSY.0)
}

/// Like Chromium's ScopedClipboard::Acquire, give a competing owner time to finish. Only
/// contention starts the clock. A late wakeup still gets one try but no further wait.
fn open_clipboard_with_retry<T, E>(
    mut try_open: impl FnMut() -> std::result::Result<T, E>,
    busy: impl Fn(&E) -> bool,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> std::result::Result<T, E> {
    for delay in [1, 2, 5] {
        match try_open() {
            Err(error) if busy(&error) => {
                let left = CLIPBOARD_RETRY_BUDGET.saturating_sub(elapsed());
                if left.is_zero() {
                    return Err(error);
                }
                pause(Duration::from_millis(delay).min(left));
            }
            result => return result,
        }
    }
    try_open()
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Option<Self> {
        let mut started = None;
        match open_clipboard_with_retry(
            || {
                // SAFETY: OpenClipboard(None) opens the clipboard for the current task without an owner HWND.
                unsafe { OpenClipboard(None) }.map(|()| Self)
            },
            |error| clipboard_busy(error.code()),
            || started.get_or_insert_with(Instant::now).elapsed(),
            std::thread::sleep,
        ) {
            Ok(guard) => Some(guard),
            Err(e) => {
                log::error!("Failed to open clipboard: {e}");
                None
            }
        }
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        if let Err(e) = unsafe { CloseClipboard() } {
            log::error!("Failed to close clipboard: {e}");
        }
    }
}

struct LockedGlobal {
    global: HGLOBAL,
    ptr: *const u8,
    size: usize,
}

impl LockedGlobal {
    fn lock(global: HGLOBAL) -> Option<Self> {
        let size = unsafe { GlobalSize(global) };
        let ptr = unsafe { GlobalLock(global) };
        if ptr.is_null() {
            return None;
        }
        Some(Self {
            global,
            ptr: ptr as *const u8,
            size,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }
}

impl Drop for LockedGlobal {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.global).ok() };
    }
}

#[cfg(test)]
pub(crate) fn read_raw_clipboard_text() -> Option<String> {
    let _clip = ClipboardGuard::open()?;
    get_clipboard_string(CF_UNICODETEXT.0 as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_register_clipboard_format_empty_returns_none() {
        assert_eq!(try_register_clipboard_format(""), None);
        assert_eq!(try_register_clipboard_format("PNG\0other"), None);
    }

    #[test]
    fn decode_clipboard_format_name_truncates_at_returned_len_and_nul() {
        let mut buffer = [0u16; 16];
        for (slot, unit) in buffer.iter_mut().zip("HTML Format\0extra".encode_utf16()) {
            *slot = unit;
        }
        assert_eq!(decode_clipboard_format_name(&buffer, 4), "HTML");
        assert_eq!(decode_clipboard_format_name(&buffer, 16), "HTML Format");
        assert_eq!(decode_clipboard_format_name(&buffer, 0), "");
        assert_eq!(decode_clipboard_format_name(&buffer, -1), "");
    }

    #[test]
    fn clipboard_open_retries_until_a_short_lock_is_released() {
        let elapsed = std::cell::Cell::new(Duration::ZERO);
        let mut waits = Vec::new();
        let result = open_clipboard_with_retry(
            || if elapsed.get() < Duration::from_millis(3) { Err("busy") } else { Ok(42) },
            |_| true,
            || elapsed.get(),
            |delay| {
                waits.push(delay.as_millis());
                elapsed.set(elapsed.get() + delay);
            },
        );
        assert_eq!(result, Ok(42));
        assert_eq!(waits, [1, 2]);
    }

    #[test]
    fn clipboard_open_stops_on_other_errors_or_an_expired_budget() {
        assert!(clipboard_busy(HRESULT::from_win32(ERROR_ACCESS_DENIED.0)));
        assert!(clipboard_busy(HRESULT::from_win32(ERROR_BUSY.0)));
        let invalid = HRESULT::from_win32(windows::Win32::Foundation::ERROR_INVALID_HANDLE.0);
        let result: Result<(), _> = open_clipboard_with_retry(
            || Err(invalid),
            |code| clipboard_busy(*code),
            || panic!("a permanent error must not start the clock"),
            |_| panic!("a permanent error must not wait"),
        );
        assert_eq!(result, Err(invalid));
        let result = open_clipboard_with_retry(
            || Ok::<_, HRESULT>(7),
            |_| panic!("uncontended"),
            || panic!("uncontended"),
            |_| panic!("uncontended"),
        );
        assert_eq!(result, Ok(7));
        for (extra, expected) in [(0, vec![1, 2, 5]), (2, vec![1, 2, 1]), (16, vec![1])] {
            let elapsed = std::cell::Cell::new(Duration::ZERO);
            let mut tries = 0;
            let mut waits = Vec::new();
            let result: Result<(), _> = open_clipboard_with_retry(
                || {
                    tries += 1;
                    Err("locked")
                },
                |_| true,
                || elapsed.get(),
                |delay| {
                    waits.push(delay.as_millis());
                    elapsed.set(elapsed.get() + delay + Duration::from_millis(extra));
                },
            );
            assert_eq!(result, Err("locked"));
            assert_eq!(waits, expected);
            assert_eq!(tries, waits.len() + 1);
        }
    }
}
