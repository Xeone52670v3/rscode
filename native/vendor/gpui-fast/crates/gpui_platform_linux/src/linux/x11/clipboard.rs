/*
 * Copyright 2022 - 2025 Zed Industries, Inc.
 * License: Apache-2.0
 * See LICENSE-APACHE for complete license terms
 *
 * Adapted from the x11 submodule of the arboard project https://github.com/1Password/arboard
 *
 * SPDX-License-Identifier: Apache-2.0 OR MIT
 *
 * Copyright 2022 The Arboard contributors
 *
 * The project to which this file belongs is licensed under either of
 * the Apache 2.0 or the MIT license at the licensee's choice. The terms
 * and conditions of the chosen license apply to this file.
 */

// More info about using the clipboard on X11:
// https://tronche.com/gui/x/icccm/sec-2.html#s-2.6
// https://freedesktop.org/wiki/ClipboardManager/

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::hash_map::Entry,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    thread_local,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, NONE,
    connection::{Connection, RequestConnection},
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply, PropMode, Property,
            PropertyNotifyEvent, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
            SelectionRequestEvent, Time, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use gpui::{ClipboardItem, Image, ImageFormat, hash};
use gpui_util::collections::FxHashMap;
use strum::IntoEnumIterator;

type Result<T, E = Error> = std::result::Result<T, E>;

static CLIPBOARD: Mutex<Option<GlobalClipboard>> = parking_lot::const_mutex(None);

x11rb::atom_manager! {
    pub Atoms: AtomCookies {
        CLIPBOARD,
        PRIMARY,
        SECONDARY,

        CLIPBOARD_MANAGER,
        SAVE_TARGETS,
        TARGETS,
        ATOM,
        INCR,

        UTF8_STRING,
        UTF8_MIME_0: b"text/plain;charset=utf-8",
        UTF8_MIME_1: b"text/plain;charset=UTF-8",
        // Text in ISO Latin-1 encoding
        // See: https://tronche.com/gui/x/icccm/sec-2.html#s-2.6.2
        STRING,
        // Text in unknown encoding
        // See: https://tronche.com/gui/x/icccm/sec-2.html#s-2.6.2
        TEXT,
        TEXT_MIME_UNKNOWN: b"text/plain",

        // HTML: b"text/html",
        // URI_LIST: b"text/uri-list",

        PNG__MIME: ImageFormat::mime_type(ImageFormat::Png ).as_bytes(),
        JPEG_MIME: ImageFormat::mime_type(ImageFormat::Jpeg).as_bytes(),
        WEBP_MIME: ImageFormat::mime_type(ImageFormat::Webp).as_bytes(),
        GIF__MIME: ImageFormat::mime_type(ImageFormat::Gif ).as_bytes(),
        SVG__MIME: ImageFormat::mime_type(ImageFormat::Svg ).as_bytes(),
        BMP__MIME: ImageFormat::mime_type(ImageFormat::Bmp ).as_bytes(),
        TIFF_MIME: ImageFormat::mime_type(ImageFormat::Tiff).as_bytes(),
        ICO__MIME: ImageFormat::mime_type(ImageFormat::Ico ).as_bytes(),
        PNM__MIME: ImageFormat::mime_type(ImageFormat::Pnm ).as_bytes(),
        // This is just some random name for the property on our window, into which
        // the clipboard owner writes the data we requested.
        ARBOARD_CLIPBOARD,
    }
}

thread_local! {
    static ATOM_NAME_CACHE: RefCell<FxHashMap<Atom, &'static str>> = Default::default();
}

// Some clipboard items, like images, may take a very long time to produce a
// `SelectionNotify`. Multiple seconds long.
const LONG_TIMEOUT_DUR: Duration = Duration::from_millis(4000);
const SHORT_TIMEOUT_DUR: Duration = Duration::from_millis(10);
/// Includes reads queued on a worker and results retained by a waiting command.
#[cfg(target_os = "linux")]
const MAX_SELECTION_READS: usize = 4;

#[derive(Debug, PartialEq, Eq)]
enum ManagerHandoverState {
    Idle,
    InProgress,
    Finished,
}

struct GlobalClipboard {
    inner: Arc<Inner>,

    /// Join handle to the thread which serves selection requests.
    server_handle: JoinHandle<()>,
}

struct XContext {
    conn: RustConnection,
    win_id: u32,
}

struct Inner {
    /// The X display every clipboard connection uses.
    display: String,
    /// The context for the thread which serves clipboard read
    /// requests coming to us.
    server: XContext,
    atoms: Atoms,

    clipboard: Selection,
    primary: Selection,
    secondary: Selection,

    handover_state: Mutex<ManagerHandoverState>,
    handover_cv: Condvar,

    serve_stopped: AtomicBool,
}

impl XContext {
    fn new(display: &str) -> Result<Self> {
        // create a new connection to an X11 server
        let (conn, screen_num): (RustConnection, _) = RustConnection::connect(Some(display))
            .map_err(|_| {
                Error::unknown("X11 server connection timed out because it was unreachable")
            })?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or(Error::unknown("no screen found"))?;
        let win_id = conn.generate_id().map_err(into_unknown)?;

        let event_mask =
            // Just in case that some program reports SelectionNotify events
            // with XCB_EVENT_MASK_PROPERTY_CHANGE mask.
            EventMask::PROPERTY_CHANGE |
            // To receive DestroyNotify event and stop the message loop.
            EventMask::STRUCTURE_NOTIFY;
        // create the window
        conn.create_window(
            // copy as much as possible from the parent, because no other specific input is needed
            COPY_DEPTH_FROM_PARENT,
            win_id,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            COPY_FROM_PARENT,
            // don't subscribe to any special events because we are requesting everything we need ourselves
            &CreateWindowAux::new().event_mask(event_mask),
        )
        .map_err(into_unknown)?;
        conn.flush().map_err(into_unknown)?;

        Ok(Self { conn, win_id })
    }
}

#[derive(Default)]
struct Selection {
    generation: std::sync::atomic::AtomicUsize,
    #[cfg(target_os = "linux")]
    reads: futures::lock::Mutex<()>,
    #[cfg(target_os = "linux")]
    live_reads: std::sync::atomic::AtomicUsize,
    data: RwLock<Option<Vec<ClipboardData>>>,
    /// Mutex around nothing to use with the below condvar.
    mutex: Mutex<()>,
    /// A condvar that is notified when the contents of this clipboard are changed.
    ///
    /// This is associated with `Self::mutex`.
    data_changed: Condvar,
}

#[derive(Debug, Clone)]
struct ClipboardData {
    bytes: Vec<u8>,

    /// The atom representing the format in which the data is encoded.
    format: Atom,
}

fn fits_change_property8(bytes: usize, limit: usize) -> bool {
    // x11rb checks the bit count in u32 before serializing the 8-bit data.
    if bytes > (u32::MAX / 8) as usize {
        return false;
    }
    // ChangeProperty has a 24-byte header. BIG-REQUESTS adds a length word
    // when the padded request no longer fits the normal 16-bit word count.
    let size = 24 + bytes.next_multiple_of(4);
    let extra = if size > u16::MAX as usize * 4 { 4 } else { 0 };
    size + extra <= limit
}

enum ReadSelNotifyResult {
    GotData(ClipboardData),
    IncrStarted,
    EventNotRecognized,
}

/// Bound the X server reply itself. Reject a truncated property instead of
/// interpreting a prefix as complete text or a complete list of file URIs.
#[derive(Default)]
struct SelectionTransfer {
    bounded: bool,
    incremental: bool,
    bytes: Vec<u8>,
}

impl SelectionTransfer {
    fn property(
        &self,
        reader: &XContext,
        window: u32,
        property: Atom,
        format: Atom,
    ) -> Result<GetPropertyReply> {
        let remaining = gpui::MAX_CLIPBOARD_SELECTION_BYTES.saturating_sub(self.bytes.len());
        let words = if self.bounded {
            remaining.div_ceil(4) as u32
        } else {
            u32::MAX / 4
        };
        let reply = reader
            .conn
            .get_property(true, window, property, format, 0, words)
            .map_err(into_unknown)?
            .reply()
            .map_err(into_unknown)?;
        if self.bounded && (reply.bytes_after != 0 || reply.value.len() > remaining) {
            return Err(Error::ConversionFailure);
        }
        Ok(reply)
    }
}

impl Inner {
    fn new(display: &str) -> Result<Self> {
        let server = XContext::new(display)?;
        let atoms = Atoms::new(&server.conn)
            .map_err(into_unknown)?
            .reply()
            .map_err(into_unknown)?;

        Ok(Self {
            display: display.to_owned(),
            server,
            atoms,
            clipboard: Selection::default(),
            primary: Selection::default(),
            secondary: Selection::default(),
            handover_state: Mutex::new(ManagerHandoverState::Idle),
            handover_cv: Condvar::new(),
            serve_stopped: AtomicBool::new(false),
        })
    }

    fn write(
        &self,
        data: Vec<ClipboardData>,
        selection: ClipboardKind,
        wait: WaitConfig,
    ) -> Result<()> {
        if self.serve_stopped.load(Ordering::Relaxed) {
            return Err(Error::unknown(
                "The clipboard handler thread seems to have stopped. Logging messages may reveal the cause. (See the `log` crate.)",
            ));
        }

        let server_win = self.server.win_id;

        // ICCCM version 2, section 2.6.1.3 states that we should re-assert ownership whenever data
        // changes.
        self.server
            .conn
            .set_selection_owner(server_win, self.atom_of(selection), Time::CURRENT_TIME)
            .map_err(|_| Error::ClipboardOccupied)?;

        self.server.conn.flush().map_err(into_unknown)?;

        // Just setting the data, and the `serve_requests` will take care of the rest.
        let selection = self.selection_of(selection);
        let mut data_guard = selection.data.write();
        selection.generation.fetch_add(1, Ordering::Release);
        *data_guard = Some(data);

        // Lock the mutex to both ensure that no wakers of `data_changed` can wake us between
        // dropping the `data_guard` and calling `wait[_for]` and that we don't we wake other
        // threads in that position.
        let mut guard = selection.mutex.lock();

        // Notify any existing waiting threads that we have changed the data in the selection.
        // It is important that the mutex is locked to prevent this notification getting lost.
        selection.data_changed.notify_all();

        match wait {
            WaitConfig::None => {}
            WaitConfig::Forever => {
                drop(data_guard);
                selection.data_changed.wait(&mut guard);
            }
            WaitConfig::Until(deadline) => {
                drop(data_guard);
                selection.data_changed.wait_until(&mut guard, deadline);
            }
        }

        Ok(())
    }

    /// `formats` must be a slice of atoms, where each atom represents a target format.
    /// The first format from `formats`, which the clipboard owner supports will be the
    /// format of the return value.
    fn read(
        &self,
        formats: &[Atom],
        selection: ClipboardKind,
        deadline: Option<Instant>,
    ) -> Result<ClipboardData> {
        check_deadline(deadline)?;
        // if we are the current owner, we can get the current clipboard ourselves
        if self.is_owner(selection)? {
            let data = self.selection_of(selection).data.read();
            if let Some(data_list) = &*data {
                for data in data_list {
                    for format in formats {
                        if *format == data.format {
                            if deadline.is_some() && data.bytes.len() > gpui::MAX_CLIPBOARD_SELECTION_BYTES {
                                return Err(Error::ConversionFailure);
                            }
                            return Ok(data.clone());
                        }
                    }
                }
            }
            return Err(Error::ContentNotAvailable);
        }
        let reader = XContext::new(&self.display)?;

        let highest_precedence_format =
            match self.read_single(&reader, selection, self.atoms.TARGETS, deadline) {
                Err(err) if deadline.is_some() && !matches!(err, Error::ContentNotAvailable) => return Err(err),
                Err(err) => {
                    log::trace!("Clipboard TARGETS query failed with {err:?}");
                    None
                }
                Ok(ClipboardData { bytes, format }) => {
                    if format == self.atoms.ATOM {
                        let available_formats = Self::parse_formats(&bytes);
                        formats
                            .iter()
                            .find(|format| available_formats.contains(format))
                    } else {
                        log::trace!(
                            "Unexpected clipboard TARGETS format {}",
                            self.atom_name(format)
                        );
                        None
                    }
                }
            };

        if let Some(&format) = highest_precedence_format {
            let data = self.read_single(&reader, selection, format, deadline)?;
            if !formats.contains(&data.format) {
                // This shouldn't happen since the format is from the TARGETS list.
                log::trace!(
                    "Conversion to {} responded with {} which is not supported",
                    self.atom_name(format),
                    self.atom_name(data.format),
                );
                return Err(Error::ConversionFailure);
            }
            return Ok(data);
        }

        log::trace!("Falling back on attempting to convert clipboard to each format.");
        for format in formats {
            match self.read_single(&reader, selection, *format, deadline) {
                Ok(data) => {
                    if formats.contains(&data.format) {
                        return Ok(data);
                    } else {
                        log::trace!(
                            "Conversion to {} responded with {} which is not supported",
                            self.atom_name(*format),
                            self.atom_name(data.format),
                        );
                        continue;
                    }
                }
                Err(Error::ContentNotAvailable) => {
                    continue;
                }
                Err(e) => {
                    log::trace!("Conversion to {} failed: {}", self.atom_name(*format), e);
                    return Err(e);
                }
            }
        }
        log::trace!("All conversions to supported formats failed.");
        Err(Error::ContentNotAvailable)
    }

    fn parse_formats(bytes: &[u8]) -> Vec<Atom> {
        bytes
            .chunks_exact(4)
            .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect()
    }

    fn read_single(
        &self,
        reader: &XContext,
        selection: ClipboardKind,
        target_format: Atom,
        deadline: Option<Instant>,
    ) -> Result<ClipboardData> {
        check_deadline(deadline)?;
        // Delete the property so that we can detect (using property notify)
        // when the selection owner receives our request.
        reader
            .conn
            .delete_property(reader.win_id, self.atoms.ARBOARD_CLIPBOARD)
            .map_err(into_unknown)?;

        // request to convert the clipboard selection to our data type(s)
        reader
            .conn
            .convert_selection(
                reader.win_id,
                self.atom_of(selection),
                target_format,
                self.atoms.ARBOARD_CLIPBOARD,
                Time::CURRENT_TIME,
            )
            .map_err(into_unknown)?;
        reader.conn.sync().map_err(into_unknown)?;

        log::trace!("Finished `convert_selection`");

        let mut transfer = SelectionTransfer {
            bounded: deadline.is_some(),
            ..Default::default()
        };

        let mut timeout_end = Instant::now() + LONG_TIMEOUT_DUR;

        // The INCR inactivity timeout resets on each chunk. It cannot extend the
        // deadline shared by TARGETS, text and the optional fallback format.
        while Instant::now() < timeout_end {
            check_deadline(deadline)?;
            let event = reader.conn.poll_for_event().map_err(into_unknown)?;
            let event = match event {
                Some(e) => e,
                None => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
            };
            match event {
                // The first response after requesting a selection.
                Event::SelectionNotify(event) => {
                    log::trace!("Read SelectionNotify");
                    let result = self.handle_read_selection_notify(
                        reader,
                        target_format,
                        &mut transfer,
                        event,
                    )?;
                    match result {
                        ReadSelNotifyResult::GotData(data) => return Ok(data),
                        ReadSelNotifyResult::IncrStarted => {
                            // This means we received an indication that an the
                            // data is going to be sent INCRementally. Let's
                            // reset our timeout.
                            timeout_end += SHORT_TIMEOUT_DUR;
                        }
                        ReadSelNotifyResult::EventNotRecognized => (),
                    }
                }
                // If the previous SelectionNotify event specified that the data
                // will be sent in INCR segments, each segment is transferred in
                // a PropertyNotify event.
                Event::PropertyNotify(event) => {
                    let result = self.handle_read_property_notify(
                        reader,
                        target_format,
                        &mut transfer,
                        &mut timeout_end,
                        event,
                    )?;
                    if result {
                        return Ok(ClipboardData {
                            bytes: transfer.bytes,
                            format: target_format,
                        });
                    }
                }
                _ => log::trace!(
                    "An unexpected event arrived while reading the clipboard: {:?}",
                    event
                ),
            }
        }
        if deadline.is_some() {
            return Err(Error::unknown("Timed out waiting for the X11 selection owner"));
        }
        log::info!("Time-out hit while reading the clipboard.");
        Err(Error::ContentNotAvailable)
    }

    fn atom_of(&self, selection: ClipboardKind) -> Atom {
        match selection {
            ClipboardKind::Clipboard => self.atoms.CLIPBOARD,
            ClipboardKind::Primary => self.atoms.PRIMARY,
            ClipboardKind::Secondary => self.atoms.SECONDARY,
        }
    }

    fn selection_of(&self, selection: ClipboardKind) -> &Selection {
        match selection {
            ClipboardKind::Clipboard => &self.clipboard,
            ClipboardKind::Primary => &self.primary,
            ClipboardKind::Secondary => &self.secondary,
        }
    }

    fn kind_of(&self, atom: Atom) -> Option<ClipboardKind> {
        match atom {
            a if a == self.atoms.CLIPBOARD => Some(ClipboardKind::Clipboard),
            a if a == self.atoms.PRIMARY => Some(ClipboardKind::Primary),
            a if a == self.atoms.SECONDARY => Some(ClipboardKind::Secondary),
            _ => None,
        }
    }

    fn selection_owner(&self, selection: ClipboardKind) -> Result<u32> {
        Ok(self
            .server
            .conn
            .get_selection_owner(self.atom_of(selection))
            .map_err(into_unknown)?
            .reply()
            .map_err(into_unknown)?
            .owner)
    }

    fn is_owner(&self, selection: ClipboardKind) -> Result<bool> {
        Ok(self.selection_owner(selection)? == self.server.win_id)
    }

    fn query_atom_name(&self, atom: x11rb::protocol::xproto::Atom) -> Result<String> {
        String::from_utf8(
            self.server
                .conn
                .get_atom_name(atom)
                .map_err(into_unknown)?
                .reply()
                .map_err(into_unknown)?
                .name,
        )
        .map_err(into_unknown)
    }

    fn atom_name(&self, atom: x11rb::protocol::xproto::Atom) -> &'static str {
        ATOM_NAME_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            match cache.entry(atom) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let s = self
                        .query_atom_name(atom)
                        .map(|s| Box::leak(s.into_boxed_str()) as &str)
                        .unwrap_or("FAILED-TO-GET-THE-ATOM-NAME");
                    entry.insert(s);
                    s
                }
            }
        })
    }

    fn handle_read_selection_notify(
        &self,
        reader: &XContext,
        target_format: u32,
        transfer: &mut SelectionTransfer,
        event: SelectionNotifyEvent,
    ) -> Result<ReadSelNotifyResult> {
        // The property being set to NONE means that the `convert_selection`
        // failed.

        // According to: https://tronche.com/gui/x/icccm/sec-2.html#s-2.4
        // the target must be set to the same as what we requested.
        if event.property == NONE || event.target != target_format {
            return Err(Error::ContentNotAvailable);
        }
        if self.kind_of(event.selection).is_none() {
            log::info!(
                "Received a SelectionNotify for a selection other than CLIPBOARD, PRIMARY or SECONDARY. This is unexpected."
            );
            return Ok(ReadSelNotifyResult::EventNotRecognized);
        }
        if transfer.incremental {
            log::warn!("Received a SelectionNotify while already expecting INCR segments.");
            return Ok(ReadSelNotifyResult::EventNotRecognized);
        }
        // Accept any property type. The property type will typically match the format type except
        // when it is `TARGETS` in which case it is `ATOM`. `ANY` is provided to handle the case
        // where the clipboard is not convertible to the requested format. In this case
        // `reply.type_` will have format information, but `bytes` will only be non-empty if `ANY`
        // is provided.
        let reply = transfer.property(reader, event.requestor, event.property, AtomEnum::ANY.into())?;

        // we found something
        if reply.type_ == self.atoms.INCR {
            log::trace!("Receiving INCR segments");
            transfer.incremental = true;
            if transfer.bounded {
                // ANY already deleted the INCR property. Its lower bound is an
                // untrusted hint, never a request to reserve that much memory.
                let hint = reply.value32().and_then(|mut values| values.next()).unwrap_or(0);
                if hint as usize > gpui::MAX_CLIPBOARD_SELECTION_BYTES {
                    return Err(Error::ConversionFailure);
                }
            } else {
                let reply = transfer.property(reader, event.requestor, event.property, self.atoms.INCR)?;
                if reply.value_len == 4 {
                    let min_data_len = reply.value32().and_then(|mut vals| vals.next()).unwrap_or(0);
                    transfer.bytes.reserve(min_data_len as usize);
                }
            }
            Ok(ReadSelNotifyResult::IncrStarted)
        } else {
            Ok(ReadSelNotifyResult::GotData(ClipboardData {
                bytes: reply.value,
                format: reply.type_,
            }))
        }
    }

    /// Returns Ok(true) when the last INCR segment has arrived.
    fn handle_read_property_notify(
        &self,
        reader: &XContext,
        target_format: u32,
        transfer: &mut SelectionTransfer,
        timeout_end: &mut Instant,
        event: PropertyNotifyEvent,
    ) -> Result<bool> {
        if event.atom != self.atoms.ARBOARD_CLIPBOARD || event.state != Property::NEW_VALUE {
            return Ok(false);
        }
        if !transfer.incremental {
            // This must mean the selection owner received our request, and is
            // now preparing the data
            return Ok(false);
        }
        let format = if target_format == self.atoms.TARGETS { self.atoms.ATOM } else { target_format };
        let reply = transfer.property(reader, event.window, event.atom, format)?;

        // log::trace!("Received segment. value_len {}", reply.value_len,);
        if reply.value_len == 0 {
            // This indicates that all the data has been sent.
            return Ok(true);
        }
        transfer.bytes.extend(reply.value);

        // Let's reset our timeout, since we received a valid chunk.
        *timeout_end = Instant::now() + SHORT_TIMEOUT_DUR;

        // Not yet complete
        Ok(false)
    }

    fn handle_selection_request(&self, event: SelectionRequestEvent) -> Result<()> {
        let selection = match self.kind_of(event.selection) {
            Some(kind) => kind,
            None => {
                log::warn!(
                    "Received a selection request to a selection other than the CLIPBOARD, PRIMARY or SECONDARY. This is unexpected."
                );
                return Ok(());
            }
        };

        let success;
        // we are asked for a list of supported conversion targets
        if event.target == self.atoms.TARGETS {
            log::trace!(
                "Handling TARGETS, dst property is {}",
                self.atom_name(event.property)
            );
            let mut targets = Vec::with_capacity(10);
            targets.push(self.atoms.TARGETS);
            targets.push(self.atoms.SAVE_TARGETS);
            let data = self.selection_of(selection).data.read();
            if let Some(data_list) = &*data {
                for data in data_list {
                    targets.push(data.format);
                    if data.format == self.atoms.UTF8_STRING {
                        // When we are storing a UTF8 string,
                        // add all equivalent formats to the supported targets
                        targets.push(self.atoms.UTF8_MIME_0);
                        targets.push(self.atoms.UTF8_MIME_1);
                    }
                }
            }
            self.server
                .conn
                .change_property32(
                    PropMode::REPLACE,
                    event.requestor,
                    event.property,
                    // TODO: change to `AtomEnum::ATOM`
                    self.atoms.ATOM,
                    &targets,
                )
                .map_err(into_unknown)?;
            self.server.conn.flush().map_err(into_unknown)?;
            success = true;
        } else {
            log::trace!("Handling request for (probably) the clipboard contents.");
            let data = self.selection_of(selection).data.read();
            if let Some(data_list) = &*data {
                // Refuse only this conversion with SelectionNotify(None) when the
                // request is too large. Keep serving subsequent copies.
                let conn = &self.server.conn;
                success = data_list
                    .iter()
                    .find(|d| d.format == event.target)
                    .is_some_and(|data| {
                        fits_change_property8(data.bytes.len(), conn.maximum_request_bytes())
                            && conn
                                .change_property8(
                                    PropMode::REPLACE,
                                    event.requestor,
                                    event.property,
                                    event.target,
                                    &data.bytes,
                                )
                                .inspect_err(|err| {
                                    log::warn!("Failed to write X11 selection: {err}")
                                })
                                .is_ok()
                    });
            } else {
                // This must mean that we lost ownership of the data
                // since the other side requested the selection.
                // Let's respond with the property set to none.
                success = false;
            }
        }
        // on failure we notify the requester of it
        let property = if success {
            event.property
        } else {
            AtomEnum::NONE.into()
        };
        // tell the requestor that we finished sending data
        self.server
            .conn
            .send_event(
                false,
                event.requestor,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: event.sequence,
                    time: event.time,
                    requestor: event.requestor,
                    selection: event.selection,
                    target: event.target,
                    property,
                },
            )
            .map_err(into_unknown)?;

        self.server.conn.flush().map_err(into_unknown)
    }

    fn ask_clipboard_manager_to_request_our_data(&self) -> Result<()> {
        if self.server.win_id == 0 {
            // This shouldn't really ever happen but let's just check.
            log::error!("The server's window id was 0. This is unexpected");
            return Ok(());
        }

        if !self.is_owner(ClipboardKind::Clipboard)? {
            // We are not owning the clipboard, nothing to do.
            return Ok(());
        }
        if self
            .selection_of(ClipboardKind::Clipboard)
            .data
            .read()
            .is_none()
        {
            // If we don't have any data, there's nothing to do.
            return Ok(());
        }

        // It's important that we lock the state before sending the request
        // because we don't want the request server thread to lock the state
        // after the request but before we can lock it here.
        let mut handover_state = self.handover_state.lock();

        log::trace!("Sending the data to the clipboard manager");
        self.server
            .conn
            .convert_selection(
                self.server.win_id,
                self.atoms.CLIPBOARD_MANAGER,
                self.atoms.SAVE_TARGETS,
                self.atoms.ARBOARD_CLIPBOARD,
                Time::CURRENT_TIME,
            )
            .map_err(into_unknown)?;
        self.server.conn.flush().map_err(into_unknown)?;

        *handover_state = ManagerHandoverState::InProgress;
        let max_handover_duration = Duration::from_millis(100);

        // Note that we are using a parking_lot condvar here, which doesn't wake up
        // spuriously
        let result = self
            .handover_cv
            .wait_for(&mut handover_state, max_handover_duration);

        if *handover_state == ManagerHandoverState::Finished {
            return Ok(());
        }
        if result.timed_out() {
            log::warn!(
                "Could not hand the clipboard contents over to the clipboard manager. The request timed out."
            );
            return Ok(());
        }

        Err(Error::unknown(
            "The handover was not finished and the condvar didn't time out, yet the condvar wait ended. This should be unreachable.",
        ))
    }
}

fn serve_requests(context: Arc<Inner>) -> Result<(), Box<dyn std::error::Error>> {
    fn handover_finished(clip: &Arc<Inner>, mut handover_state: MutexGuard<ManagerHandoverState>) {
        log::trace!("Finishing clipboard manager handover.");
        *handover_state = ManagerHandoverState::Finished;

        // Not sure if unlocking the mutex is necessary here but better safe than sorry.
        drop(handover_state);

        clip.handover_cv.notify_all();
    }

    log::trace!("Started serve requests thread.");

    let _guard = gpui_util::defer(|| {
        context.serve_stopped.store(true, Ordering::Relaxed);
    });

    let mut written = false;
    let mut notified = false;

    loop {
        match context.server.conn.wait_for_event().map_err(into_unknown)? {
            Event::DestroyNotify(_) => {
                // This window is being destroyed.
                log::trace!("Clipboard server window is being destroyed x_x");
                return Ok(());
            }
            Event::SelectionClear(event) => {
                // TODO: check if this works
                // Someone else has new content in the clipboard, so it is
                // notifying us that we should delete our data now.
                log::trace!("Somebody else owns the clipboard now");

                if let Some(selection) = context.kind_of(event.selection) {
                    let selection = context.selection_of(selection);
                    let mut data_guard = selection.data.write();
                    selection.generation.fetch_add(1, Ordering::Release);
                    *data_guard = None;

                    // It is important that this mutex is locked at the time of calling
                    // `notify_all` to prevent notifications getting lost in case the sleeping
                    // thread has unlocked its `data_guard` and is just about to sleep.
                    // It is also important that the RwLock is kept write-locked for the same
                    // reason.
                    let _guard = selection.mutex.lock();
                    selection.data_changed.notify_all();
                }
            }
            Event::SelectionRequest(event) => {
                log::trace!(
                    "SelectionRequest - selection is: {}, target is {}",
                    context.atom_name(event.selection),
                    context.atom_name(event.target),
                );
                // Someone is requesting the clipboard content from us.
                context
                    .handle_selection_request(event)
                    .map_err(into_unknown)?;

                // if we are in the progress of saving to the clipboard manager
                // make sure we save that we have finished writing
                let handover_state = context.handover_state.lock();
                if *handover_state == ManagerHandoverState::InProgress {
                    // Only set written, when the actual contents were written,
                    // not just a response to what TARGETS we have.
                    if event.target != context.atoms.TARGETS {
                        log::trace!("The contents were written to the clipboard manager.");
                        written = true;
                        // if we have written and notified, make sure to notify that we are done
                        if notified {
                            handover_finished(&context, handover_state);
                        }
                    }
                }
            }
            Event::SelectionNotify(event) => {
                // We've requested the clipboard content and this is the answer.
                // Considering that this thread is not responsible for reading
                // clipboard contents, this must come from the clipboard manager
                // signaling that the data was handed over successfully.
                if event.selection != context.atoms.CLIPBOARD_MANAGER {
                    log::error!(
                        "Received a `SelectionNotify` from a selection other than the CLIPBOARD_MANAGER. This is unexpected in this thread."
                    );
                    continue;
                }
                let handover_state = context.handover_state.lock();
                if *handover_state == ManagerHandoverState::InProgress {
                    // Note that some clipboard managers send a selection notify
                    // before even sending a request for the actual contents.
                    // (That's why we use the "notified" & "written" flags)
                    log::trace!(
                        "The clipboard manager indicated that it's done requesting the contents from us."
                    );
                    notified = true;

                    // One would think that we could also finish if the property
                    // here is set 0, because that indicates failure. However
                    // this is not the case; for example on KDE plasma 5.18, we
                    // immediately get a SelectionNotify with property set to 0,
                    // but following that, we also get a valid SelectionRequest
                    // from the clipboard manager.
                    if written {
                        handover_finished(&context, handover_state);
                    }
                }
            }
            _event => {
                // May be useful for debugging but nothing else really.
                //log::trace!("Received unwanted event: {:?}", event);
            }
        }
    }
}

fn check_deadline(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(Error::unknown("Timed out waiting for the X11 selection owner"));
    }
    Ok(())
}

pub(crate) struct Clipboard {
    inner: Arc<Inner>,
}

impl Clipboard {
    /// Returns the process's clipboard, connecting it to `display` if it doesn't exist yet.
    pub(crate) fn new(display: &str) -> Result<Self> {
        let mut global_cb = CLIPBOARD.lock();
        if let Some(global_cb) = &*global_cb {
            return Ok(Self {
                inner: Arc::clone(&global_cb.inner),
            });
        }
        // At this point we know that the clipboard does not exist.
        let ctx = Arc::new(Inner::new(display)?);
        let join_handle = std::thread::Builder::new()
            .name("Clipboard".to_owned())
            .spawn({
                let ctx = Arc::clone(&ctx);
                move || {
                    if let Err(error) = serve_requests(ctx) {
                        log::error!("Worker thread errored with: {}", error);
                    }
                }
            })
            .unwrap();
        *global_cb = Some(GlobalClipboard {
            inner: Arc::clone(&ctx),
            server_handle: join_handle,
        });
        Ok(Self { inner: ctx })
    }

    pub(crate) fn set_text(
        &self,
        message: Cow<'_, str>,
        selection: ClipboardKind,
        wait: WaitConfig,
    ) -> Result<()> {
        let data = vec![ClipboardData {
            bytes: message.into_owned().into_bytes(),
            format: self.inner.atoms.UTF8_STRING,
        }];
        self.inner.write(data, selection, wait)
    }

    /// Owns `selection` with `text` (when there is one) and each of `formats` under its MIME type.
    pub(crate) fn set_formats(
        &self,
        text: Option<String>,
        formats: Vec<(String, Vec<u8>)>,
        selection: ClipboardKind,
        wait: WaitConfig,
    ) -> Result<()> {
        let mut data = Vec::with_capacity(formats.len() + 1);
        if let Some(text) = text {
            data.push(ClipboardData {
                bytes: text.into_bytes(),
                format: self.inner.atoms.UTF8_STRING,
            });
        }
        for (format, bytes) in formats {
            data.push(ClipboardData {
                bytes,
                format: self.format_atom(&format)?,
            });
        }
        self.inner.write(data, selection, wait)
    }

    /// The data `selection` holds under the MIME type `format`.
    pub(crate) fn get_format(&self, format: &str, selection: ClipboardKind) -> Result<Vec<u8>> {
        let atom = self.format_atom(format)?;
        Ok(self.inner.read(&[atom], selection, None)?.bytes)
    }

    fn format_atom(&self, format: &str) -> Result<Atom> {
        let conn = &self.inner.server.conn;
        Ok(conn
            .intern_atom(false, format.as_bytes())
            .map_err(into_unknown)?
            .reply()
            .map_err(into_unknown)?
            .atom)
    }

    fn image_format_atom(&self, format: ImageFormat) -> Atom {
        match format {
            ImageFormat::Png => self.inner.atoms.PNG__MIME,
            ImageFormat::Jpeg => self.inner.atoms.JPEG_MIME,
            ImageFormat::Webp => self.inner.atoms.WEBP_MIME,
            ImageFormat::Gif => self.inner.atoms.GIF__MIME,
            ImageFormat::Svg => self.inner.atoms.SVG__MIME,
            ImageFormat::Bmp => self.inner.atoms.BMP__MIME,
            ImageFormat::Tiff => self.inner.atoms.TIFF_MIME,
            ImageFormat::Ico => self.inner.atoms.ICO__MIME,
            ImageFormat::Pnm => self.inner.atoms.PNM__MIME,
        }
    }

    pub(crate) fn set_image(
        &self,
        image: Image,
        selection: ClipboardKind,
        wait: WaitConfig,
    ) -> Result<()> {
        let format = self.image_format_atom(image.format);
        let data = vec![ClipboardData {
            bytes: image.bytes,
            format,
        }];
        self.inner.write(data, selection, wait)
    }

    fn text_formats(&self) -> [Atom; 6] {
        [
            self.inner.atoms.UTF8_STRING,
            self.inner.atoms.UTF8_MIME_0,
            self.inner.atoms.UTF8_MIME_1,
            self.inner.atoms.STRING,
            self.inner.atoms.TEXT,
            self.inner.atoms.TEXT_MIME_UNKNOWN,
        ]
    }

    fn decode_text(&self, result: ClipboardData) -> Result<String> {
        let text = if result.format == self.inner.atoms.STRING {
            // ISO Latin-1
            // See: https://stackoverflow.com/questions/28169745/what-are-the-options-to-convert-iso-8859-1-latin-1-to-a-string-utf-8
            result.bytes.into_iter().map(|c| c as char).collect()
        } else {
            String::from_utf8(result.bytes).map_err(|_| Error::ConversionFailure)?
        };
        Ok(text)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn generation(&self, selection: ClipboardKind) -> usize {
        self.inner.selection_of(selection).generation.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn reserve_read(self: Arc<Self>, selection: ClipboardKind) -> Option<impl Send + 'static> {
        self.inner.selection_of(selection).live_reads
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_SELECTION_READS).then_some(count + 1)
            })
            .ok()?;
        Some(gpui_util::defer(move || {
            self.inner.selection_of(selection).live_reads.fetch_sub(1, Ordering::Release);
        }))
    }

    /// SelectionClear only tells us when we lose ownership. Check the actual
    /// server owner as well as local writes, always on a background worker.
    #[cfg(target_os = "linux")]
    pub(super) fn is_current(&self, selection: ClipboardKind, generation: usize, owner: u32) -> bool {
        self.inner.selection_owner(selection).is_ok_and(|current| current == owner)
            && self.generation(selection) == generation
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn get_text_or_format(
        &self,
        selection: ClipboardKind,
        fallback: Option<&str>,
        generation: usize,
        deadline: Instant,
    ) -> Result<(gpui::ClipboardSelection, u32)> {
        use gpui::ClipboardSelection;

        // Snapshot the owner before waiting for a preceding transfer.
        check_deadline(Some(deadline))?;
        let owner = self.inner.selection_owner(selection)?;
        // Only one worker per selection may block on an unresponsive X11 owner.
        let _read = self.inner.selection_of(selection).reads.lock().await;
        let deadline = Some(deadline);
        check_deadline(deadline)?;
        if !self.is_current(selection, generation, owner) {
            return Err(Error::ContentNotAvailable);
        }
        if owner == NONE {
            return Ok((ClipboardSelection::Text(String::new()), owner));
        }
        let text = match self.inner.read(&self.text_formats(), selection, deadline) {
            Ok(data) => match self.decode_text(data) {
                Ok(text) => text,
                Err(Error::ConversionFailure) if fallback.is_some() => {
                    // A broken text target need not invalidate the same owner's file list.
                    log::trace!("Invalid clipboard text, trying the file list");
                    String::new()
                }
                Err(err) => return Err(err),
            },
            Err(Error::ContentNotAvailable) => String::new(),
            Err(err) => return Err(err),
        };
        // STRING is Latin-1 and can expand when converted to UTF-8.
        if text.len() > gpui::MAX_CLIPBOARD_SELECTION_BYTES {
            return Err(Error::ConversionFailure);
        }
        let content = if text.is_empty() && let Some(format) = fallback {
            check_deadline(deadline)?;
            if !self.is_current(selection, generation, owner) {
                return Err(Error::ContentNotAvailable);
            }
            let atom = self.format_atom(format)?;
            match self.inner.read(&[atom], selection, deadline) {
                Ok(data) => ClipboardSelection::Fallback(data.bytes),
                Err(Error::ContentNotAvailable) => ClipboardSelection::Text(text),
                Err(err) => return Err(err),
            }
        } else {
            ClipboardSelection::Text(text)
        };
        check_deadline(deadline)?;
        if !self.is_current(selection, generation, owner) {
            return Err(Error::ContentNotAvailable);
        }
        check_deadline(deadline)?;
        Ok((content, owner))
    }

    pub(crate) fn get_any(&self, selection: ClipboardKind) -> Result<ClipboardItem> {
        let image_entries = ImageFormat::iter()
            .map(|format| (self.image_format_atom(format), format))
            .collect::<Vec<_>>();

        let text_format_atoms = self.text_formats();

        // image formats first, as they are more specific, and read will return the first
        // format that the contents can be converted to
        let mut format_atoms = Vec::with_capacity(image_entries.len() + text_format_atoms.len());
        format_atoms.extend(image_entries.iter().map(|(atom, _)| *atom));
        format_atoms.extend_from_slice(&text_format_atoms);

        let result = self.inner.read(&format_atoms, selection, None)?;

        log::trace!(
            "read clipboard as format {:?}",
            self.inner.atom_name(result.format)
        );

        for (format_atom, image_format) in image_entries {
            if result.format == format_atom {
                let bytes = result.bytes;
                let id = hash(&bytes);
                return Ok(ClipboardItem::new_image(&Image {
                    id,
                    format: image_format,
                    bytes,
                }));
            }
        }

        self.decode_text(result).map(ClipboardItem::new_string)
    }

    pub(crate) fn is_owner(&self, selection: ClipboardKind) -> bool {
        self.inner.is_owner(selection).unwrap_or(false)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // There are always at least 3 owners:
        // the global, the server thread, and one `Clipboard::inner`
        const MIN_OWNERS: usize = 3;

        // We start with locking the global guard to prevent race
        // conditions below.
        let mut global_cb = CLIPBOARD.lock();
        if Arc::strong_count(&self.inner) == MIN_OWNERS {
            // If the are the only owners of the clipboard are ourselves and
            // the global object, then we should destroy the global object,
            // and send the data to the clipboard manager.
            //
            // The handover waits for the clipboard manager, so it runs on its own thread rather
            // than blocking this one, which can be the UI thread switching display modes. A
            // clipboard created meanwhile is independent of this one.
            let Some(global_cb) = global_cb.take() else {
                return;
            };
            let inner = Arc::clone(&self.inner);
            match std::thread::Builder::new()
                .name("Clipboard handover".to_owned())
                .spawn(move || shut_down(inner, global_cb))
            {
                Ok(handover) => HANDOVERS.lock().push(handover),
                Err(error) => {
                    log::error!(
                        "Failed to hand the clipboard over to the clipboard manager: {error}"
                    )
                }
            }
        }
    }
}

/// Threads handing a dropped clipboard's data to the clipboard manager.
static HANDOVERS: Mutex<Vec<JoinHandle<()>>> = parking_lot::const_mutex(Vec::new());

/// Waits for dropped clipboards to finish handing their data to the clipboard manager.
///
/// Called before the process exits, which would otherwise lose data still being handed over.
pub(crate) fn wait_for_clipboard_handovers() {
    let handovers = std::mem::take(&mut *HANDOVERS.lock());
    for handover in handovers {
        if handover.join().is_err() {
            log::error!("The clipboard handover thread panicked.");
        }
    }
}

/// Hands the clipboard's data to the clipboard manager, then stops serving it.
fn shut_down(inner: Arc<Inner>, global_cb: GlobalClipboard) {
    if let Err(e) = inner.ask_clipboard_manager_to_request_our_data() {
        log::error!(
            "Could not hand the clipboard data over to the clipboard manager: {}",
            e
        );
    }
    if let Err(e) = inner.server.conn.destroy_window(inner.server.win_id) {
        log::error!("Failed to destroy the clipboard window. Error: {}", e);
        return;
    }
    if let Err(e) = inner.server.conn.flush() {
        log::error!("Failed to flush the clipboard window. Error: {}", e);
        return;
    }
    if let Err(e) = global_cb.server_handle.join() {
        // Let's try extracting the error message
        let message;
        if let Some(msg) = e.downcast_ref::<&'static str>() {
            message = Some((*msg).to_string());
        } else if let Some(msg) = e.downcast_ref::<String>() {
            message = Some(msg.clone());
        } else {
            message = None;
        }
        if let Some(message) = message {
            log::error!(
                "The clipboard server thread panicked. Panic message: '{}'",
                message,
            );
        } else {
            log::error!("The clipboard server thread panicked.");
        }
    }
}

fn into_unknown<E: std::fmt::Display>(error: E) -> Error {
    Error::Unknown {
        description: error.to_string(),
    }
}

/// Clipboard selection
///
/// Linux has a concept of clipboard "selections" which tend to be used in different contexts. This
/// enum provides a way to get/set to a specific clipboard
///
/// See <https://specifications.freedesktop.org/clipboards-spec/clipboards-0.1.txt> for a better
/// description of the different clipboards.
#[derive(Copy, Clone, Debug)]
pub(crate) enum ClipboardKind {
    /// Typically used selection for explicit cut/copy/paste actions (ie. windows/macos like
    /// clipboard behavior)
    Clipboard,

    /// Typically used for mouse selections and/or currently selected text. Accessible via middle
    /// mouse click.
    Primary,

    /// The secondary clipboard is rarely used but theoretically available on X11.
    Secondary,
}

/// Configuration on how long to wait for a new X11 copy event is emitted.
#[derive(Default)]
pub(crate) enum WaitConfig {
    /// Waits until the given [`Instant`] has reached.
    #[allow(
        unused,
        reason = "Right now we don't wait for clipboard contents to sync on app close, but we may in the future"
    )]
    Until(Instant),

    /// Waits forever until a new event is reached.
    #[allow(
        unused,
        reason = "Right now we don't wait for clipboard contents to sync on app close, but we may in the future"
    )]
    Forever,

    /// It shouldn't wait.
    #[default]
    None,
}

#[non_exhaustive]
pub(crate) enum Error {
    /// The clipboard contents were not available in the requested format.
    /// This could either be due to the clipboard being empty or the clipboard contents having
    /// an incompatible format to the requested one (eg when calling `get_image` on text)
    ContentNotAvailable,

    /// The native clipboard is not accessible due to being held by an other party.
    ///
    /// This "other party" could be a different process or it could be within
    /// the same program. So for example you may get this error when trying
    /// to interact with the clipboard from multiple threads at once.
    ///
    /// Note that it's OK to have multiple `Clipboard` instances. The underlying
    /// implementation will make sure that the native clipboard is only
    /// opened for transferring data and then closed as soon as possible.
    ClipboardOccupied,

    /// The image or the text that was about the be transferred to/from the clipboard could not be
    /// converted to the appropriate format.
    ConversionFailure,

    /// Any error that doesn't fit the other error types.
    ///
    /// The `description` field is only meant to help the developer and should not be relied on as a
    /// means to identify an error case during runtime.
    Unknown { description: String },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
			Error::ContentNotAvailable => f.write_str("The clipboard contents were not available in the requested format or the clipboard is empty."),
			Error::ClipboardOccupied => f.write_str("The native clipboard is not accessible due to being held by an other party."),
			Error::ConversionFailure => f.write_str("The image or the text that was about the be transferred to/from the clipboard could not be converted to the appropriate format."),
			Error::Unknown { description } => f.write_fmt(format_args!("Unknown error while interacting with the clipboard: {description}")),
		}
    }
}

impl std::error::Error for Error {}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use Error::*;
        macro_rules! kind_to_str {
			($( $e: pat ),*) => {
				match self {
					$(
						$e => stringify!($e),
					)*
				}
			}
		}
        let name = kind_to_str!(
            ContentNotAvailable,
            ClipboardOccupied,
            ConversionFailure,
            Unknown { .. }
        );
        f.write_fmt(format_args!("{name} - \"{self}\""))
    }
}

impl Error {
    pub(crate) fn unknown<M: Into<String>>(message: M) -> Self {
        Error::Unknown {
            description: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_size_includes_padding_and_big_requests_length() {
        let normal = u16::MAX as usize * 4;
        assert!(fits_change_property8(normal - 24, normal));
        assert!(!fits_change_property8(normal - 23, normal + 4));
        assert!(fits_change_property8(normal - 23, normal + 8));
        assert!(!fits_change_property8(1 << 29, usize::MAX));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "owns the selection on an isolated X server (xvfb-run)"]
    fn terminal_paste_distinguishes_empty_fallback_and_stale_selections() {
        use gpui::ClipboardSelection;

        let clipboard = Arc::new(Clipboard::new(&std::env::var("DISPLAY").unwrap()).unwrap());
        let selection = ClipboardKind::Primary;
        let permits: Vec<_> = (0..MAX_SELECTION_READS)
            .map(|_| clipboard.clone().reserve_read(selection).unwrap())
            .collect();
        assert!(clipboard.clone().reserve_read(selection).is_none());
        drop(permits);
        assert!(clipboard.clone().reserve_read(selection).is_some());
        let format = "code/file-list";
        let read = |generation, deadline| {
            futures::executor::block_on(clipboard.get_text_or_format(
                selection,
                Some(format),
                generation,
                deadline,
            ))
        };
        let deadline = Instant::now() + gpui::CLIPBOARD_SELECTION_TIMEOUT;
        clipboard
            .set_text("".into(), selection, WaitConfig::None)
            .unwrap();
        let first = clipboard.generation(selection);
        assert!(matches!(read(first, deadline), Ok((ClipboardSelection::Text(s), _)) if s.is_empty()));
        clipboard
            .set_formats(
                Some(String::new()),
                vec![(format.into(), b"file:///tmp/a".to_vec())],
                selection,
                WaitConfig::None,
            )
            .unwrap();
        let second = clipboard.generation(selection);
        assert!(read(first, deadline).is_err());
        assert!(read(second, Instant::now()).is_err());
        assert!(matches!(read(second, deadline), Ok((ClipboardSelection::Fallback(data), _)) if data.as_slice() == b"file:///tmp/a"));
        let malformed = ClipboardData { bytes: vec![0xff], format: clipboard.inner.atoms.UTF8_STRING };
        let file = ClipboardData { bytes: b"file:///tmp/b".to_vec(), format: clipboard.format_atom(format).unwrap() };
        clipboard.inner.write(vec![malformed, file], selection, WaitConfig::None).unwrap();
        let third = clipboard.generation(selection);
        assert!(matches!(read(third, deadline), Ok((ClipboardSelection::Fallback(data), _)) if data.as_slice() == b"file:///tmp/b"));
        assert!(matches!(futures::executor::block_on(clipboard.get_text_or_format(selection, None, third, deadline)), Err(Error::ConversionFailure)));
        clipboard
            .set_text("a".repeat(gpui::MAX_CLIPBOARD_SELECTION_BYTES + 1).into(), selection, WaitConfig::None)
            .unwrap();
        assert!(read(clipboard.generation(selection), deadline).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "owns SECONDARY on an isolated X server (xvfb-run)"]
    fn terminal_paste_rejects_external_owner_changes_before_fallback_and_delivery() {
        let display = std::env::var("DISPLAY").unwrap();
        let clipboard = Clipboard::new(&display).unwrap();
        let selection = ClipboardKind::Secondary;
        let generation = clipboard.generation(selection);
        let (first, next) = (Inner::new(&display).unwrap(), Inner::new(&display).unwrap());
        let format = "code/file-list";
        let replace_owner = || {
            let file = ClipboardData { bytes: b"file:///tmp/other".to_vec(), format: clipboard.format_atom(format).unwrap() };
            next.write(vec![file], selection, WaitConfig::None).unwrap();
            next.server.conn.sync().unwrap();
        };
        for empty in [false, true] {
            let bytes = if empty { Vec::new() } else { b"B".to_vec() };
            let text = ClipboardData { bytes, format: first.atoms.UTF8_STRING };
            first.write(vec![text], selection, WaitConfig::None).unwrap();
            first.server.conn.sync().unwrap();
            let deadline = Instant::now() + gpui::CLIPBOARD_SELECTION_TIMEOUT;
            let result = std::thread::scope(|scope| {
                let read = scope.spawn(|| futures::executor::block_on(
                    clipboard.get_text_or_format(selection, Some(format), generation, deadline),
                ));
                while !read.is_finished() {
                    if let Some(Event::SelectionRequest(request)) = first.server.conn.poll_for_event().unwrap() {
                        if empty && request.target == first.atoms.UTF8_STRING {
                            // Switch before returning empty text. The next owner's
                            // file list must never be requested as its fallback.
                            replace_owner();
                        }
                        first.handle_selection_request(request).unwrap();
                    }
                    assert!(!matches!(next.server.conn.poll_for_event().unwrap(), Some(Event::SelectionRequest(_))));
                    std::thread::sleep(Duration::from_millis(1));
                }
                read.join().unwrap()
            });
            if empty {
                assert!(matches!(result, Err(Error::ContentNotAvailable)));
            } else {
                let (data, owner) = result.unwrap();
                assert!(matches!(data, gpui::ClipboardSelection::Text(text) if text == "B"));
                assert!(clipboard.is_current(selection, generation, owner));
                replace_owner();
                assert!(!clipboard.is_current(selection, generation, owner));
            }
        }
    }

    #[test]
    #[ignore = "uses properties on an isolated X server (xvfb-run)"]
    fn terminal_paste_limits_each_incremental_property_to_the_remaining_bytes() {
        let reader = XContext::new(&std::env::var("DISPLAY").unwrap()).unwrap();
        let atom: Atom = AtomEnum::STRING.into();
        let mut transfer = SelectionTransfer {
            bounded: true,
            incremental: true,
            bytes: vec![0; gpui::MAX_CLIPBOARD_SELECTION_BYTES - 4],
        };
        let write = |bytes: &[u8]| {
            reader.conn.change_property8(PropMode::REPLACE, reader.win_id, atom, atom, bytes).unwrap();
        };
        write(b"12345");
        assert!(transfer.property(&reader, reader.win_id, atom, atom).is_err());
        transfer.bytes.push(0);
        write(b"1234");
        assert!(transfer.property(&reader, reader.win_id, atom, atom).is_err());
        write(b"123");
        assert_eq!(transfer.property(&reader, reader.win_id, atom, atom).unwrap().value, b"123");
    }

    #[test]
    #[ignore = "owns the clipboard on an isolated X server (xvfb-run)"]
    fn refusing_an_oversized_image_keeps_the_clipboard_alive() {
        let display = std::env::var("DISPLAY").unwrap();
        let clipboard = Clipboard::new(&display).unwrap();
        // Another connection exercises SelectionRequest instead of reading the owner's cache.
        let reader = XContext::new(&display).unwrap();
        let selection = ClipboardKind::Clipboard;
        let atoms = &clipboard.inner.atoms;
        let read = |target| clipboard.inner.read_single(&reader, selection, target, None);
        let write = |bytes| {
            let image = Image::from_bytes(ImageFormat::Png, bytes);
            clipboard
                .set_image(image, selection, WaitConfig::None)
                .unwrap();
        };

        write(vec![1, 2, 3]);
        let targets = Inner::parse_formats(&read(atoms.TARGETS).unwrap().bytes);
        assert!(targets.contains(&atoms.PNG__MIME));
        assert!(!targets.contains(&atoms.UTF8_STRING));
        assert_eq!(read(atoms.PNG__MIME).unwrap().bytes, [1, 2, 3]);

        let limit = clipboard.inner.server.conn.maximum_request_bytes();
        // With BIG-REQUESTS the extra length word alone puts this over the limit.
        let size = if limit > u16::MAX as usize * 4 + 4 {
            limit - 24
        } else {
            limit
        };
        write(vec![0; size]);
        // read_single maps both a refusal and a timeout to ContentNotAvailable.
        reader
            .conn
            .convert_selection(
                reader.win_id,
                atoms.CLIPBOARD,
                atoms.PNG__MIME,
                atoms.ARBOARD_CLIPBOARD,
                Time::CURRENT_TIME,
            )
            .unwrap();
        reader.conn.flush().unwrap();
        let deadline = Instant::now() + LONG_TIMEOUT_DUR;
        loop {
            if let Some(Event::SelectionNotify(reply)) = reader.conn.poll_for_event().unwrap() {
                assert_eq!(reply.target, atoms.PNG__MIME);
                assert_eq!(reply.property, NONE);
                break;
            }
            assert!(Instant::now() < deadline, "missing SelectionNotify");
            std::thread::sleep(Duration::from_millis(1));
        }
        clipboard
            .set_text("next".into(), selection, WaitConfig::None)
            .unwrap();
        assert_eq!(read(atoms.UTF8_STRING).unwrap().bytes, b"next");
    }
}
