use std::{
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::Pipe;
use strum::IntoEnumIterator;
use wayland_client::{Connection, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::platform::{PIPE_READ_TIMEOUT, read_fd_with_timeout};
use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat, hash};

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

/// Text mime types that we'll accept from other programs.
pub(crate) const ALLOWED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    self_mime: String,

    // Internal clipboard
    contents: Option<ClipboardItem>,
    /// Data under other MIME types, offered beside `contents`.
    formats: Vec<(String, Vec<u8>)>,
    primary_contents: Option<ClipboardItem>,
    /// What the app last put on the clipboard through its other connection (GTK's), and the MIME type that names it.
    mirror: Option<(String, ClipboardItem)>,
    mirrors: u64,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
    cached_primary_read: Option<ClipboardItem>,
    current_primary_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
}

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub(super) inner: T,
    mime_types: Vec<String>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub(super) fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
        }
    }

    pub(super) fn add_mime_type(&mut self, mime_type: String) {
        self.mime_types.push(mime_type)
    }

    fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }

    fn read_bytes(&self, connection: &Connection, mime_type: &str) -> Option<Vec<u8>> {
        let pipe = Pipe::new().unwrap();
        self.inner.receive_data(mime_type.to_string(), unsafe {
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        let fd = pipe.read;
        drop(pipe.write);

        connection.flush().unwrap();

        match read_fd_with_timeout(fd, PIPE_READ_TIMEOUT) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                log::error!("error reading clipboard pipe: {err:?}");
                None
            }
        }
    }

    fn read_text(&self, connection: &Connection) -> Option<ClipboardItem> {
        let mime_type = self.mime_types.iter().find(|&mime_type| {
            ALLOWED_TEXT_MIME_TYPES
                .iter()
                .any(|&allowed| allowed == mime_type)
        })?;
        let bytes = self.read_bytes(connection, mime_type)?;
        let text_content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(e) => {
                log::error!("Failed to convert clipboard content to UTF-8: {}", e);
                return None;
            }
        };

        // Normalize the text to unix line endings, otherwise
        // copying from eg: firefox inserts a lot of blank
        // lines, and that is super annoying.
        let result = text_content.replace("\r\n", "\n");
        Some(ClipboardItem::new_string(result))
    }

    fn read_image(&self, connection: &Connection) -> Option<ClipboardItem> {
        for format in ImageFormat::iter() {
            let mime_type = format.mime_type();
            if !self.has_mime_type(mime_type) {
                continue;
            }

            if let Some(bytes) = self.read_bytes(connection, mime_type) {
                let id = hash(&bytes);
                return Some(ClipboardItem {
                    entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
                });
            }
        }
        None
    }
}

impl Clipboard {
    pub(super) fn new(connection: Connection, loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            connection,
            loop_handle,
            self_mime: format!("pid/{}", std::process::id()),

            contents: None,
            formats: Vec::new(),
            primary_contents: None,
            mirror: None,
            mirrors: 0,

            cached_read: None,
            current_offer: None,
            cached_primary_read: None,
            current_primary_offer: None,
        }
    }

    /// Returns whether to offer text alongside the explicit formats. Some clients prefer
    /// even an empty text offer to an image.
    pub(super) fn set(
        &mut self,
        item: Option<ClipboardItem>,
        mut formats: Vec<(String, Vec<u8>)>,
    ) -> bool {
        let has_text = match item.as_ref().map(ClipboardItem::entries) {
            Some([ClipboardEntry::Image(image)]) => {
                formats.push((image.format.mime_type().to_owned(), image.bytes.clone()));
                false
            }
            Some(_) => true,
            None => false,
        };
        self.contents = item;
        self.formats = formats;
        has_text
    }

    /// `App::mirror_clipboard`: a type of its own for each item, so an offer is never read as another item.
    pub(super) fn mirror(&mut self, item: ClipboardItem) -> String {
        self.mirrors += 1;
        let mime = format!("mirror/{}-{}", std::process::id(), self.mirrors);
        self.mirror = Some((mime.clone(), item));
        mime
    }

    pub(super) fn contents(&self) -> Option<&ClipboardItem> {
        self.contents.as_ref()
    }

    pub(super) fn format_mime_types(&self) -> impl Iterator<Item = &str> {
        self.formats.iter().map(|(format, _)| format.as_str())
    }

    pub(super) fn set_primary(&mut self, item: ClipboardItem) {
        self.primary_contents = Some(item);
    }

    pub(super) fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.cached_read = None;
        self.current_offer = data_offer;
    }

    pub(super) fn set_primary_offer(
        &mut self,
        data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
    ) {
        self.cached_primary_read = None;
        self.current_primary_offer = data_offer;
    }

    pub(super) fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    pub(super) fn send(&self, mime_type: String, fd: OwnedFd) {
        if let Some((_, bytes)) = self.formats.iter().find(|(format, _)| *format == mime_type) {
            self.send_bytes(fd, bytes.clone());
        } else if let Some(text) = self.contents.as_ref().and_then(|contents| contents.text()) {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub(super) fn send_primary(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self
            .primary_contents
            .as_ref()
            .and_then(|contents| contents.text())
        {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub(super) fn read(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_offer.as_ref()?;
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.contents.clone();
        }

        // This thread would have to write what it waits for below. Cached, as the next mirror is there before its offer.
        if let Some((mime, item)) = &self.mirror
            && offer.has_mime_type(mime)
        {
            self.cached_read = Some(item.clone());
            return self.cached_read.clone();
        }

        let item = offer
            .read_text(&self.connection)
            .or_else(|| offer.read_image(&self.connection))?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn read_format(&self, format: &str) -> Option<Vec<u8>> {
        let offer = self.current_offer.as_ref()?;
        if offer.has_mime_type(&self.self_mime) {
            return self.formats.iter().find(|(own, _)| own == format).map(|(_, bytes)| bytes.clone());
        }
        if !offer.has_mime_type(format) {
            return None;
        }
        offer.read_bytes(&self.connection, format)
    }

    pub(super) fn read_primary(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_primary_offer.as_ref()?;
        if let Some(cached) = self.cached_primary_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.primary_contents.clone();
        }

        let item = offer
            .read_text(&self.connection)
            .or_else(|| offer.read_image(&self.connection))?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        let mut written = 0;
        self.loop_handle
            .insert_source(
                calloop::generic::Generic::new(
                    File::from(fd),
                    calloop::Interest::WRITE,
                    calloop::Mode::Level,
                ),
                move |_, file, _| {
                    let file = unsafe { file.get_mut() };
                    loop {
                        match file.write(&bytes[written..]) {
                            Ok(n) if written + n == bytes.len() => {
                                written += n;
                                break Ok(PostAction::Remove);
                            }
                            Ok(n) => written += n,
                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                break Ok(PostAction::Continue);
                            }
                            Err(_) => break Ok(PostAction::Remove),
                        }
                    }
                },
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use wayland_client::Proxy;

    use super::*;

    #[test]
    fn image_only_selection_offers_png_without_empty_text() {
        let (socket, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection, event_loop.handle());
        let image = Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]);
        assert!(!clipboard.set(Some(ClipboardItem::new_image(&image)), Vec::new()));
        assert_eq!(clipboard.formats, [("image/png".to_owned(), image.bytes)]);
        assert!(clipboard.set(Some(ClipboardItem::new_string("next".into())), Vec::new()));
        assert!(clipboard.formats.is_empty());
    }

    #[test]
    fn a_second_read_before_the_next_offer_gives_the_mirrored_item_again() {
        let (socket, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection.clone(), event_loop.handle());
        let copied = ClipboardItem::new_string("copied".into());
        let mut offer = DataOffer::new(WlDataOffer::inert(connection.backend().downgrade()));
        offer.add_mime_type(TEXT_MIME_TYPES[0].into());
        offer.add_mime_type(clipboard.mirror(copied.clone()));
        clipboard.set_offer(Some(offer));

        assert_eq!(clipboard.read(), Some(copied.clone()));
        clipboard.mirror(copied.clone());
        assert_eq!(clipboard.read(), Some(copied));
    }
}
