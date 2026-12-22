//! platform/webview on Linux: a WebKitGTK view in a GTK offscreen window, loading upstream's host page
//! (src/vs/workbench/contrib/webview/browser/pre/index.html) as macos.rs does. GPUI draws the view's pixels from a
//! dynamic texture and hands it the pointer and the keys over its box, on X11 and Wayland alike: a Wayland surface cannot
//! hold another client's (port/notes.md milestone 23, "Webviews"). A WebKitGTK custom URI scheme (`vscode-webview`)
//! serves the host page directly. WebKitGTK refuses a scheme handler on `https`, so a TLS proxy on loopback, set as
//! the view's https proxy, stands in for the service worker on `https://*.vscode-resource.vscode-cdn.net` with a
//! certificate the view's context trusts for resource hosts only, and tunnels every other host. A script message handler
//! stands in for the window `message` event, as on macOS. GTK runs on GPUI's main thread, iterated by `pump_gtk`.

use std::cell::{Cell, OnceCell, RefCell};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs::MetadataExt;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::OnceLock;
use std::time::Duration;

use async_openssl::SslStream;
use base64::Engine;
use futures::channel::oneshot;
use futures::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use gpui::{
    AnyWindowHandle, App, Bounds, ContentMask, DevicePixels, DispatchPhase, DynamicTexture, Hitbox, HitboxBehavior, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollEvent,
    Window, canvas, point, prelude::*, px, size,
};
use gtk::glib::translate::{FromGlibPtrFull, ToGlibPtr};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use openssl::pkey::PKey;
use openssl::ssl::{Ssl, SslContext, SslMethod};
use openssl::x509::X509;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
pub use std::rc::Rc as Retained;
use webkit2gtk::{
    NetworkProxyMode, NetworkProxySettings, SecurityManagerExt, SettingsExt, URISchemeRequestExt, URISchemeResponse, URISchemeResponseExt, UserContentInjectedFrames, UserContentManager, UserContentManagerExt, UserScript,
    UserScriptInjectionTime, WebContext, WebContextExt, WebInspectorExt, WebViewExt, WebsiteDataManagerExt,
};
use x11::xlib;

use super::{BRIDGE_SCRIPT, HOST_SCHEME, HTTP_LOOPBACK_ONLY_RULES, MESSAGE_HANDLER, PAGE_KEY, RESOURCE_AUTHORITY, Resources, Response, Webview, is_host_page, is_subdomain, reason};

/// The view of a webview, which `place` shows.
pub type View = Rc<Offscreen>;

mod clipboard;
mod pump;

thread_local! {
    static SUPPORTED: OnceCell<bool> = const { OnceCell::new() };
    /// Every live view, for `pump_gtk` to upload what GTK painted and to hand keys to the one with the keyboard.
    static VIEWS: RefCell<Vec<Weak<Offscreen>>> = const { RefCell::new(Vec::new()) };
    /// The straight-alpha rows `Offscreen::upload` hands GPUI. Every upload runs on this thread, one after another
    /// (`upload_painted`), so the views share one buffer, as large as the largest region, kept between uploads so a
    /// frame allocates nothing and freed with the last view.
    static PIXELS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// GTK lives on the thread that initialized it: GPUI's main thread, which unit tests do not run on.
pub fn supported() -> bool {
    SUPPORTED.with(|supported| *supported.get_or_init(|| std::thread::current().name() == Some("main") && init_gtk()))
}

/// `gtk::init` with the backends of `gdk_backends`, set before GTK opens a display.
fn init_gtk() -> bool {
    if !gtk::is_initialized() {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if let Some(backends) = gdk_backends(crate::guess_compositor(), &desktop) {
            gdk::set_allowed_backends(backends);
        }
    }
    gtk::init().is_ok()
}

/// The GDK backends to try, in order, for GPUI's `compositor` and `$XDG_CURRENT_DESKTOP`; `None` for GDK's own choice.
/// In GPUI's X11 session GDK is held to X11 (a Wayland desktop with `WAYLAND_DISPLAY` unset still offers GTK
/// `wayland-0`), so message boxes can be transient for GPUI's window (`gpui_x_window`). On GNOME's Wayland, X11
/// (Xwayland) comes first: Mutter cancels the selection of a client without the keyboard, and GTK then drops the
/// contents `clipboard::sync` gave it before WebKit pastes them (rscode#864). Other compositors keep GDK's choice:
/// wlroots refuses an X client the selection unless an X window has the focus, and GPUI's is a Wayland one. Phosh and
/// Budgie name GNOME too (`Phosh:GNOME`, `Budgie:GNOME`) but run on wlroots compositors.
fn gdk_backends(compositor: &str, desktop: &str) -> Option<&'static str> {
    let named = |name: &str| desktop.split(':').any(|entry| entry.eq_ignore_ascii_case(name));
    match compositor {
        "X11" => Some("x11"),
        "Wayland" if named("GNOME") && !named("Phosh") && !named("Budgie") => Some("x11,wayland"),
        _ => None,
    }
}

/// Runs GTK's pending events from GPUI's loop, which has no glib main context to share, then uploads what the views
/// painted; the view with the keyboard takes the keys of its window.
pub fn pump_gtk(cx: &mut App) {
    cx.intercept_keystrokes(|event, window, cx| {
        if PAGE_KEY.get() {
            return;
        }
        let Some(view) = keyboard_view(window) else { return };
        if view.deliver(&event.keystroke) {
            cx.stop_propagation();
        }
    })
    .detach();
    // GTK's events run as soon as one of GLib's poll fds is ready, a GLib timeout is due, or GPUI hands
    // GTK something (`pump::nudge_pump`); at least every 50 ms, and every 8 ms while there is no doorbell.
    cx.spawn(async move |cx| {
        let mut pump = pump::Pump::new(Duration::from_millis(8));
        loop {
            if SUPPORTED.with(|supported| supported.get() == Some(&true)) {
                let context = glib::MainContext::default();
                let mut dispatched = false;
                while context.iteration(false) {
                    dispatched = true;
                }
                cx.update(upload_painted);
                if clipboard::bridged() {
                    cx.update(clipboard::sync);
                }
                pump.ran(&context, dispatched);
            }
            pump.wait(cx.background_executor()).await;
        }
    })
    .detach();
}

/// Whether `keystroke`, which GPUI received in `window`, goes to the page of the webview with the keyboard there
/// (`pump_gtk`) rather than to the workbench's keybindings. The page hands every key back as `did-keydown` (index.html
/// `handleInnerKeydown`), which reaches the keybindings through `dispatch_page_keystroke`, as upstream's webviews do.
/// GPUI runs every keystroke interceptor whatever an earlier one did, so `pump_gtk`'s `stop_propagation` keeps the key
/// from GPUI's keymap but not from the workbench's keybindings, an interceptor too, which skip it here: dispatched on
/// the way in as well, a key ran its binding twice (Ctrl+V pasted twice, Ctrl+Z undid twice).
pub fn page_takes_keystroke(keystroke: &Keystroke, window: &Window) -> bool {
    if PAGE_KEY.get() {
        return false;
    }
    #[cfg(test)]
    if TEST_KEYBOARD_WINDOW.get() == Some(window.window_handle()) {
        return takes_key(keystroke, true);
    }
    keyboard_view(window).is_some_and(|view| takes_key(keystroke, view.web.window().is_some()))
}

/// The view with the keyboard in `window`, the one `pump_gtk` hands its keys to: `page_takes_keystroke` asks about the
/// same view, so the workbench skips exactly the keys that view takes.
fn keyboard_view(window: &Window) -> Option<Rc<Offscreen>> {
    live_views().into_iter().find(|view| {
        let state = view.state.borrow();
        state.keyboard && state.window == Some(window.window_handle())
    })
}

/// Whether the view with the keyboard takes `keystroke` from GPUI: `pump_gtk` stops the keys `Offscreen::send_key`
/// presses in the view, those GTK has a key value for, once the view has a GDK window (`realized`). Any other key (a
/// lone modifier, one GTK cannot name) stays with GPUI and the workbench's keybindings.
fn takes_key(keystroke: &Keystroke, realized: bool) -> bool {
    realized && gdk_keyval(keystroke).is_some()
}

#[cfg(test)]
thread_local! {
    /// The window whose keys a webview's page takes in tests, which have no GTK and so no view.
    static TEST_KEYBOARD_WINDOW: std::cell::Cell<Option<AnyWindowHandle>> = const { std::cell::Cell::new(None) };
}

/// Gives the keys of `window` to a webview's page in a test, as a view with the keyboard there would take them.
#[cfg(test)]
pub fn set_test_keyboard_window(window: Option<AnyWindowHandle>) {
    TEST_KEYBOARD_WINDOW.set(window);
}

fn live_views() -> Vec<Rc<Offscreen>> {
    VIEWS.with(|views| {
        let mut views = views.borrow_mut();
        views.retain(|view| view.strong_count() > 0);
        views.iter().filter_map(Weak::upgrade).collect()
    })
}

fn upload_painted(cx: &mut App) {
    for view in live_views() {
        let Some(handle) = view.state.borrow().window.filter(|_| view.state.borrow().damage.is_some()) else { continue };
        let _ = handle.update(cx, |_, window, cx| view.upload(window, cx));
    }
}

/// A WebKitGTK view in a GTK offscreen window, and the texture GPUI draws it from.
pub struct Offscreen {
    web: webkit2gtk::WebView,
    window: gtk::OffscreenWindow,
    state: RefCell<OffscreenState>,
    /// The keys typed since the last press until its page reports it (`PressOrder`).
    order: RefCell<press_order::PressOrder<Keystroke>>,
    /// Whether the currently committed top-level document is the host page.
    pub(super) committed: Rc<Cell<bool>>,
    /// Monotonically incremented whenever the view navigates or its host page replaces inner content.
    pub(super) document_generation: Rc<Cell<u64>>,
}

#[derive(Default)]
struct OffscreenState {
    /// The GPUI window the view was last placed in.
    window: Option<AnyWindowHandle>,
    /// The GPUI view whose paint paints the texture, which draws again for a new texture.
    painted_in: Option<gpui::EntityId>,
    /// GPUI's scale over GTK's: GTK pixels per GPUI pixel, the page's zoom.
    zoom: f64,
    /// The size `show` last gave the view, in GTK pixels (`resize_to`).
    size: Option<(i32, i32)>,
    /// The part of the view GPUI shows, in device pixels from the view's origin, and the texture holding it.
    shown: Bounds<DevicePixels>,
    texture: Option<(DynamicTexture, gpui::Size<DevicePixels>)>,
    /// What GTK painted since the last upload, in device pixels from the view's origin.
    damage: Option<Bounds<DevicePixels>>,
    keyboard: bool,
    hovered: bool,
    pressed: bool,
}

impl OffscreenState {
    /// Whether this view gives up the keyboard when `taker` gets it: a window has one focused element, as upstream's
    /// document has one focused iframe. A view not placed yet has no window to share.
    fn loses_keyboard_to(&self, taker: &OffscreenState) -> bool {
        self.keyboard && self.window.is_some() && self.window == taker.window
    }
}

impl Drop for Offscreen {
    fn drop(&mut self) {
        if let Some((texture, _)) = self.state.get_mut().texture.take() {
            texture.remove();
        }
        // With the last view gone nothing uploads until a webview opens again, so the shared rows go too. The
        // `try_` forms keep a view dropped while the thread's locals are torn down from panicking.
        let last = VIEWS.try_with(|views| views.try_borrow().is_ok_and(|views| views.iter().all(|view| view.strong_count() == 0))).unwrap_or(false);
        if last {
            let _ = PIXELS.try_with(|pixels| {
                if let Ok(mut pixels) = pixels.try_borrow_mut() {
                    *pixels = Vec::new();
                }
            });
        }
    }
}

/// Whether a view `show` last gave the size in `given` takes `size` as a new one, which `given` then holds. Weighed
/// against the size given rather than the one GTK reports: on a Wayland compositor without server-side decorations
/// (Weston, for one) GTK decorates the offscreen window on the client, and `gtk_window_get_size` leaves the decorations'
/// margins out (751x879 for 803x931). Every GPUI frame then resized the view to the size it already had, and GTK's
/// relayout damaged the whole page: a full upload and one more GPUI frame for each frame GPUI drew, idle included.
fn resize_to(given: &mut Option<(i32, i32)>, size: (i32, i32)) -> bool {
    given.replace(size) != Some(size)
}

impl Offscreen {
    fn new(web: webkit2gtk::WebView, committed: Rc<Cell<bool>>, document_generation: Rc<Cell<u64>>) -> Rc<Self> {
        let window = gtk::OffscreenWindow::new();
        // An alpha visual and no theme background let the editor show through the transparent page, as through
        // upstream's transparent iframe; without them GTK paints Adwaita's light gray behind the page.
        if let Some(visual) = WidgetExt::screen(&window).and_then(|screen| screen.rgba_visual()) {
            window.set_visual(Some(&visual));
        }
        window.set_app_paintable(true);
        window.add(&web);
        let view = Rc::new(Offscreen { web, window, state: RefCell::new(OffscreenState { zoom: 1., ..Default::default() }), order: RefCell::default(), committed, document_generation });
        view.follow_press_reports();
        let weak = Rc::downgrade(&view);
        view.window.connect_damage_event(move |window, event| {
            let Some(view) = weak.upgrade() else { return false };
            let scale = window.scale_factor();
            let area = event.area();
            let painted = Bounds::new(point(DevicePixels(area.x() * scale), DevicePixels(area.y() * scale)), size(DevicePixels(area.width() * scale), DevicePixels(area.height() * scale)));
            let mut state = view.state.borrow_mut();
            state.damage = Some(state.damage.map_or(painted, |damage| damage.union(&painted)));
            false
        });
        view.window.show_all();
        VIEWS.with(|views| views.borrow_mut().push(Rc::downgrade(&view)));
        view
    }

    /// macos.rs `hide` (`setHidden:`), as a hidden webview's iframe stops rendering upstream: the offscreen window is
    /// unmapped, so WebKit takes the page as not visible (WebKitWebViewBase's unmap drops `ActivityState::IsVisible`)
    /// and stops its animation frames and painting until `show` maps it again. A view left mapped kept painting while
    /// its panel was hidden: a spinner in a background tab woke GTK, the upload and GPUI's frames at the display's rate.
    /// The view gives the keyboard back first, as a hidden view always did.
    fn hide(self: &Rc<Self>) {
        self.release_keyboard();
        if self.window.is_visible() {
            self.window.hide();
            pump::nudge_pump();
        }
    }

    /// Sizes the view to `frame` and shows its part inside `clip`, all in GPUI window coordinates; the pointer reaches
    /// the view over `hit_rects` only, never over `hole`, which the view also leaves undrawn.
    fn show(self: &Rc<Self>, window: &mut Window, frame: Bounds<Pixels>, clip: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, cx: &mut App) {
        // A view `hide` unmapped is mapped again: WebKit paints it anew, into `damage`.
        if !self.window.is_visible() {
            self.window.show();
            pump::nudge_pump();
        }
        let scale = window.scale_factor();
        let zoom = f64::from(scale) / f64::from(self.window.scale_factor());
        let gtk_size = |pixels: Pixels| ((f64::from(f32::from(pixels)) * zoom).round() as i32).max(1);
        let (width, height) = (gtk_size(frame.size.width), gtk_size(frame.size.height));
        if resize_to(&mut self.state.borrow_mut().size, (width, height)) {
            pump::nudge_pump();
            self.web.set_size_request(width, height);
            self.window.resize(width, height);
        }
        let device = |pixels: Pixels| DevicePixels((f32::from(pixels) * scale).round() as i32);
        let visible = clip.intersect(&frame);
        let shown = Bounds::new(point(device(visible.origin.x - frame.origin.x), device(visible.origin.y - frame.origin.y)), size(device(visible.size.width), device(visible.size.height)));
        let placed_with_keyboard = {
            let mut state = self.state.borrow_mut();
            let handle = Some(Window::window_handle(window));
            let moved = std::mem::replace(&mut state.window, handle) != handle;
            if state.zoom != zoom {
                state.zoom = zoom;
                self.web.set_zoom_level(zoom);
                pump::nudge_pump();
            }
            if state.shown != shown {
                state.shown = shown;
                state.damage = Some(shown);
            }
            moved && state.keyboard
        };
        // It took the keyboard before it was placed in this window (the first placement, or a move from another window), so
        // a view here may still have it.
        if placed_with_keyboard {
            self.release_other_views();
        }
        let pieces = |rects: &[Bounds<Pixels>]| -> Vec<Bounds<Pixels>> { rects.iter().map(|rect| rect.intersect(&visible)).filter(|rect| !rect.is_empty()).flat_map(|rect| subtract(rect, hole)).collect() };
        let (painted, hit) = (pieces(&[visible]), pieces(&hit_rects));
        let view = self.clone();
        let mut element = canvas(
            move |_, window, _| hit.iter().map(|rect| window.insert_hitbox(*rect, HitboxBehavior::BlockMouse)).collect::<Vec<Hitbox>>(),
            move |_, hitboxes, window, _| {
                view.state.borrow_mut().painted_in = Some(window.current_view());
                if let Some((texture, _)) = view.state.borrow().texture {
                    let shown = view.state.borrow().shown;
                    let logical = |pixels: DevicePixels| px(pixels.0 as f32 / scale);
                    let bounds = Bounds::new(frame.origin + point(logical(shown.origin.x), logical(shown.origin.y)), size(logical(shown.size.width), logical(shown.size.height)));
                    for piece in &painted {
                        window.with_content_mask(Some(ContentMask { bounds: *piece }), |window| {
                            let _ = window.paint_dynamic_texture(bounds, texture);
                        });
                    }
                }
                view.listen(window, frame.origin, Rc::new(hitboxes));
            },
        )
        .w(clip.size.width)
        .h(clip.size.height)
        .into_any_element();
        // A deferred element is drawn laid out, as `gpui::deferred` lays out its child before deferring it.
        element.layout_as_root(clip.size.into(), window, cx);
        window.defer_draw(element, clip.origin, 1, None);
    }

    /// Hands GTK the pointer over the view's hitboxes, and while a button is held, everywhere.
    fn listen(self: &Rc<Self>, window: &mut Window, origin: gpui::Point<Pixels>, hitboxes: Rc<Vec<Hitbox>>) {
        let over = |hitboxes: &[Hitbox], window: &Window| hitboxes.iter().any(|hitbox| hitbox.is_hovered(window));
        let (view, boxes) = (self.clone(), hitboxes.clone());
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let hovered = over(&boxes, window);
            let (was_hovered, pressed) = {
                let mut state = view.state.borrow_mut();
                (std::mem::replace(&mut state.hovered, hovered), state.pressed)
            };
            if hovered || pressed {
                // Only a press the view received makes a drag: a button pressed outside it and dragged over it is a hover, as
                // X's implicit grab keeps such a move from the view.
                view.send_pointer(gdk_pointer(Pointer::Move { held: event.pressed_button.filter(|_| pressed) }, event.modifiers), event.position - origin);
            } else if was_hovered {
                view.send_pointer(gdk_pointer(Pointer::Leave, event.modifiers), event.position - origin);
            }
        });
        let view = self.clone();
        on_press(window, hitboxes.clone(), move |event, _, _| {
            view.take_keyboard();
            view.state.borrow_mut().pressed = true;
            view.send_pointer(gdk_pointer(Pointer::Down { button: event.button }, event.modifiers), event.position - origin);
        });
        let view = self.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
            if phase != DispatchPhase::Bubble || !std::mem::take(&mut view.state.borrow_mut().pressed) {
                return;
            }
            view.send_pointer(gdk_pointer(Pointer::Up { button: event.button }, event.modifiers), event.position - origin);
        });
        let (view, boxes) = (self.clone(), hitboxes);
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !over(&boxes, window) {
                return;
            }
            cx.stop_propagation();
            // GDK's smooth deltas count lines down and right; WebKitGTK scrolls 40 pixels per line.
            let (x, y) = match event.delta {
                ScrollDelta::Lines(lines) | ScrollDelta::Pages(lines) => (-f64::from(lines.x), -f64::from(lines.y)),
                ScrollDelta::Pixels(pixels) => (-f64::from(f32::from(pixels.x)) / 40., -f64::from(f32::from(pixels.y)) / 40.),
            };
            view.send_scroll(event.position - origin, x, y, event.modifiers);
        });
    }

    /// Copies what GTK painted inside the shown part into the texture.
    fn upload(&self, window: &mut Window, cx: &mut App) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let Some(damage) = state.damage.take() else { return };
        let shown = state.shown;
        if shown.is_empty() {
            return;
        }
        let rebuild = state.texture.is_none_or(|(_, size)| size != shown.size);
        let region = if rebuild { shown } else { damage.intersect(&shown) };
        if region.is_empty() {
            return;
        }
        PIXELS.with_borrow_mut(|pixels| {
            let Some(stride) = self.read(region, pixels) else { return };
            if rebuild {
                if let Some((texture, _)) = state.texture.take() {
                    window.remove_dynamic_texture(texture);
                }
                state.texture = window.create_dynamic_texture(shown.size, pixels, stride).ok().map(|texture| (texture, shown.size));
                // The view painting the texture paints the new one; the rest of the window is as it was.
                match state.painted_in {
                    Some(view) => cx.notify(view),
                    None => window.refresh(),
                }
                return;
            }
            let (texture, _) = state.texture.expect("not rebuilt");
            let at = Bounds::new(point(region.origin.x - shown.origin.x, region.origin.y - shown.origin.y), region.size);
            if window.update_dynamic_texture(texture, at, pixels, stride).is_err() {
                // The renderer still holds earlier uploads; this region goes again after the next frame.
                state.damage = Some(region);
            }
        });
    }

    /// The view's pixels in `region` (device pixels) as straight-alpha BGRA rows into `out`, and their stride. GTK
    /// paints an offscreen window into an image surface in device pixels, whose rows are copied straight out of it;
    /// any other surface is painted into one first.
    fn read(&self, region: Bounds<DevicePixels>, out: &mut Vec<u8>) -> Option<u32> {
        let surface = self.window.surface()?;
        if let Some(stride) = read_image(&surface, region, out) {
            return Some(stride);
        }
        let mut image = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, region.size.width.0, region.size.height.0).ok()?;
        {
            let context = gtk::cairo::Context::new(&image).ok()?;
            context.translate(-f64::from(region.origin.x.0), -f64::from(region.origin.y.0));
            let scale = f64::from(self.window.scale_factor());
            context.scale(scale, scale);
            context.set_source_surface(&surface, 0., 0.).ok()?;
            context.set_operator(gtk::cairo::Operator::Source);
            context.paint().ok()?;
        }
        image.flush();
        let stride = image.stride() as u32;
        out.clear();
        out.extend_from_slice(&image.data().ok()?);
        unpremultiply_bgra(out);
        Some(stride)
    }

    fn take_keyboard(&self) {
        if std::mem::replace(&mut self.state.borrow_mut().keyboard, true) {
            return;
        }
        self.release_other_views();
        self.send_focus(true);
        self.web.grab_focus();
    }

    /// Takes the keyboard from the window's other views: `keyboard_view` hands the keys to the first view that has it.
    fn release_other_views(&self) {
        for view in live_views() {
            if !std::ptr::eq(&*view, self) && view.state.borrow().loses_keyboard_to(&self.state.borrow()) {
                view.release_keyboard();
            }
        }
    }

    fn release_keyboard(self: &Rc<Self>) {
        // Keys typed for the page before it gave the keyboard up are still its own.
        self.release_held_keys();
        if std::mem::replace(&mut self.state.borrow_mut().keyboard, false) {
            self.send_focus(false);
        }
    }

    fn send_pointer(&self, pointer: GdkPointer, position: gpui::Point<Pixels>) {
        let GdkPointer { kind, button, state } = pointer;
        let Some(target) = self.web.window() else { return };
        let zoom = self.state.borrow().zoom;
        let (x, y) = (f64::from(f32::from(position.x)) * zoom, f64::from(f32::from(position.y)) * zoom);
        let time = event_time();
        // SAFETY: a new event of `kind`, whose union member matches it; the event owns the window reference it is
        // given and frees it with the event.
        unsafe {
            let event = gdk::ffi::gdk_event_new(kind);
            match kind {
                gdk::ffi::GDK_MOTION_NOTIFY => {
                    let motion = &mut (*event).motion;
                    (motion.window, motion.send_event, motion.time, motion.x, motion.y, motion.x_root, motion.y_root, motion.state) = (target.to_glib_full(), 1, time, x, y, x, y, state);
                }
                gdk::ffi::GDK_LEAVE_NOTIFY => {
                    let crossing = &mut (*event).crossing;
                    (crossing.window, crossing.send_event, crossing.time, crossing.x, crossing.y, crossing.x_root, crossing.y_root) = (target.to_glib_full(), 1, time, x, y, x, y);
                }
                _ => {
                    let press = &mut (*event).button;
                    (press.window, press.send_event, press.time, press.x, press.y, press.x_root, press.y_root, press.button, press.state) = (target.to_glib_full(), 1, time, x, y, x, y, button, state);
                }
            }
            dispatch(event, false);
        }
    }

    fn send_scroll(&self, position: gpui::Point<Pixels>, delta_x: f64, delta_y: f64, modifiers: gpui::Modifiers) {
        let Some(target) = self.web.window() else { return };
        let zoom = self.state.borrow().zoom;
        let (x, y) = (f64::from(f32::from(position.x)) * zoom, f64::from(f32::from(position.y)) * zoom);
        let time = event_time();
        // SAFETY: a new scroll event, filled through its union member; it owns the window reference.
        unsafe {
            let event = gdk::ffi::gdk_event_new(gdk::ffi::GDK_SCROLL);
            let scroll = &mut (*event).scroll;
            (scroll.window, scroll.send_event, scroll.time, scroll.x, scroll.y, scroll.x_root, scroll.y_root, scroll.state) = (target.to_glib_full(), 1, time, x, y, x, y, gdk_state(modifiers));
            (scroll.direction, scroll.delta_x, scroll.delta_y) = (gdk::ffi::GDK_SCROLL_SMOOTH, delta_x, delta_y);
            dispatch(event, false);
        }
    }

    /// Focus and key events go to the view's own window: sent to the offscreen toplevel, GTK asks X for the pointer
    /// of a window X does not have (a BadWindow that GDK's error handler exits on).
    fn send_focus(&self, focused: bool) {
        let Some(target) = self.web.window() else { return };
        // SAFETY: a new focus change event, filled through its union member; it owns the window reference.
        unsafe {
            let event = gdk::ffi::gdk_event_new(gdk::ffi::GDK_FOCUS_CHANGE);
            let focus = &mut (*event).focus_change;
            (focus.window, focus.send_event, focus.in_) = (target.to_glib_full(), 1, i16::from(focused));
            dispatch(event, true);
        }
    }

    fn paste(self: &Rc<Self>) {
        if clipboard::bridged() {
            clipboard::paste(self);
        } else {
            self.paste_from_gtk();
        }
    }

    /// Pastes the clipboard's image into the page when it holds one, else runs WebKit's Paste editing command.
    /// WebKitGTK before 2.54.1 hands a DOM paste event no clipboard image (`paste_events_lack_images`), so the image goes
    /// in by script: a PNG file, with the clipboard's text beside it, in a paste event dispatched at the focused element
    /// of the content frame (`paste_image_script`).
    fn paste_from_gtk(self: &Rc<Self>) {
        if !paste_events_lack_images() {
            self.web.execute_editing_command("Paste");
            return;
        }
        let clipboard = gtk::Clipboard::get(&gdk::Atom::intern("CLIPBOARD"));
        let view = Rc::downgrade(self);
        clipboard.request_contents(&gdk::Atom::intern("TARGETS"), move |clipboard, targets| {
            let Some(this) = view.upgrade() else { return };
            if !targets.targets_include_image(false) {
                this.web.execute_editing_command("Paste");
                return;
            }
            let text = targets.targets_include_text();
            // The PNG bytes as the owner offers them (screenshot tools do): decoding them into a pixbuf and encoding
            // them again would hold GPUI's main thread for a large image; another format goes through a pixbuf.
            clipboard.request_contents(&gdk::Atom::intern("image/png"), move |clipboard, selection| {
                let png = selection.data();
                if !png.is_empty() {
                    return paste_image(clipboard, view, png, text);
                }
                clipboard.request_image(move |clipboard, image| match image.and_then(|image| image.save_to_bufferv("png", &[]).ok()) {
                    Some(png) => paste_image(clipboard, view, png, text),
                    None => {
                        if let Some(this) = view.upgrade() {
                            this.web.execute_editing_command("Paste");
                        }
                    }
                });
            });
        });
    }

    /// Holds the keys typed after a press until the page reports it (`PressOrder`): a press reaches WebKit through the
    /// view's `button-press-event`, and the page reports it to the script message handler `PRESS_SCRIPT` posts to.
    fn follow_press_reports(self: &Rc<Self>) {
        let view = Rc::downgrade(self);
        self.web.connect_button_press_event(move |_, event| {
            // A double or a triple press follows a press of its own: the page sees no other `mousedown` for it.
            if event.event_type() == gdk::EventType::ButtonPress
                && let Some(view) = view.upgrade()
            {
                view.press_sent();
            }
            glib::Propagation::Proceed
        });
        let Some(content) = self.web.user_content_manager() else { return };
        let view = Rc::downgrade(self);
        content.connect_script_message_received(Some(press_order::PRESS_HANDLER), move |_, _| {
            if let Some(view) = view.upgrade() {
                let keys = view.order.borrow_mut().reported();
                view.send_keys(keys);
            }
        });
    }

    /// A press went to WebKit: the keys typed after it wait for the page's report (`PressOrder`).
    fn press_sent(self: &Rc<Self>) {
        let press = self.order.borrow_mut().press();
        let view = Rc::downgrade(self);
        glib::timeout_add_local_once(press_order::PRESS_REPORT_TIMEOUT, move || {
            let Some(view) = view.upgrade() else { return };
            let keys = view.order.borrow_mut().timed_out(press);
            view.send_keys(keys);
        });
    }

    /// Sends the keys held behind a press, in order.
    fn release_held_keys(self: &Rc<Self>) {
        let keys = self.order.borrow_mut().release();
        self.send_keys(keys);
    }

    /// Takes `keystroke` on `send_key`'s terms and sends it to the page now, or after the pending press's report
    /// (`PressOrder`); false for a key the view does not take.
    fn deliver(self: &Rc<Self>, keystroke: &Keystroke) -> bool {
        if !takes_key(keystroke, self.web.window().is_some()) {
            return false;
        }
        let now = self.order.borrow_mut().key(keystroke.clone());
        self.send_keys(now);
        true
    }

    fn send_keys(self: &Rc<Self>, keystrokes: impl IntoIterator<Item = Keystroke>) {
        for keystroke in keystrokes {
            self.send_key(&keystroke);
        }
    }

    /// Presses and releases `keystroke` in the view; false for a key GTK has no key value for, or while the view has no
    /// GDK window. A paste key is not pressed while paste events lack images: it pastes (`paste`), as forwarded, Ctrl+V
    /// pasted only through the workbench, the host page preventing its default and sending it back as `did-keydown`
    /// (rscode#402). It is taken on the same terms as any other key, so the keys `pump_gtk` stops stay those GTK can name
    /// in a realized view.
    fn send_key(self: &Rc<Self>, keystroke: &Keystroke) -> bool {
        let Some(keyval) = gdk_keyval(keystroke) else { return false };
        let Some(target) = self.web.window() else { return false };
        if is_paste_key(keystroke) && (clipboard::bridged() || paste_events_lack_images()) {
            self.paste();
            return true;
        }
        let keymap = gdk::Keymap::for_display(&target.display());
        let keycode = keymap.and_then(|keymap| keymap.entries_for_keyval(keyval).first().map(|key| key.keycode())).unwrap_or(0);
        let time = event_time();
        for kind in [gdk::ffi::GDK_KEY_PRESS, gdk::ffi::GDK_KEY_RELEASE] {
            // SAFETY: a new key event, filled through its union member; it owns the window reference.
            unsafe {
                let event = gdk::ffi::gdk_event_new(kind);
                let key = &mut (*event).key;
                (key.window, key.send_event, key.time, key.keyval, key.hardware_keycode, key.state) = (target.to_glib_full(), 1, time, keyval, keycode as u16, gdk_state(keystroke.modifiers));
                dispatch(event, true);
            }
        }
        true
    }
}

/// Monotonic millisecond timestamp for synthetic GDK events on `GdkWaylandDisplay`, never 0 (`GDK_CURRENT_TIME`):
/// WebKitGTK's `ClickCounter` measures double- and triple-click intervals from `event->time`, so a constant 0 makes
/// clicks seconds apart count as a double or triple click and breaks drag-selection near a previous click. On X11
/// returns 0 so synthetic events do not disagree with the X server clock.
fn event_time() -> u32 {
    if !clipboard::bridged() {
        return 0;
    }
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    event_time_ms(START.get_or_init(std::time::Instant::now).elapsed())
}

fn event_time_ms(elapsed: Duration) -> u32 {
    (elapsed.as_millis() as u32).max(1)
}

/// Hands `event` to GTK, with the seat's keyboard or pointer as its device (a headless compositor has no seat), then
/// frees it.
///
/// # Safety
/// `event` is a new event this call takes.
unsafe fn dispatch(event: *mut gdk::ffi::GdkEvent, keyboard: bool) {
    let seat = gdk::Display::default().and_then(|display| display.default_seat());
    let device = seat.and_then(|seat| if keyboard { seat.keyboard() } else { seat.pointer() });
    // SAFETY: `event` is the caller's new event; GTK copies what it keeps of it.
    unsafe {
        if let Some(device) = device {
            gdk::ffi::gdk_event_set_device(event, device.to_glib_none().0);
        }
        gtk::ffi::gtk_main_do_event(event);
        gdk::ffi::gdk_event_free(event);
    }
    pump::nudge_pump();
}

fn gdk_button(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Navigate(gpui::NavigationDirection::Back) => 8,
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => 9,
    }
}

/// A GPUI pointer event over a view, as `listen` hands it to GTK.
#[derive(Clone, Copy)]
enum Pointer {
    Move { held: Option<MouseButton> },
    Leave,
    Down { button: MouseButton },
    Up { button: MouseButton },
}

/// The synthetic GDK event that hands WebKitGTK one pointer event: its type, its `button` field (presses and releases)
/// and its `state`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GdkPointer {
    kind: gdk::ffi::GdkEventType,
    button: u32,
    state: u32,
}

/// WebKitGTK reads the pressed buttons of a move from its state (WebEventFactory.cpp `pressedMouseButtons`), so a move
/// with a button held carries that button's mask, or a drag is a hover and selects nothing; a release's state, as X
/// reports it, still holds the button being released. A press is always a plain GDK_BUTTON_PRESS: WebKitGTK counts
/// double and triple clicks itself (WebKitWebViewBase.cpp `ClickCounter`), and a GDK_2BUTTON_PRESS handed over outside
/// GDK's queue would be counted again on top of the press before it.
fn gdk_pointer(pointer: Pointer, modifiers: gpui::Modifiers) -> GdkPointer {
    let modifiers = gdk_state(modifiers);
    let (kind, button, held) = match pointer {
        Pointer::Move { held } => (gdk::ffi::GDK_MOTION_NOTIFY, 0, held.map_or(0, |button| gdk_button_mask(gdk_button(button)))),
        Pointer::Leave => (gdk::ffi::GDK_LEAVE_NOTIFY, 0, 0),
        Pointer::Down { button } => (gdk::ffi::GDK_BUTTON_PRESS, gdk_button(button), 0),
        Pointer::Up { button } => (gdk::ffi::GDK_BUTTON_RELEASE, gdk_button(button), gdk_button_mask(gdk_button(button))),
    };
    GdkPointer { kind, button, state: modifiers | held }
}

/// GDK's state mask for a held `button` (1 to 5; the navigation buttons have none).
fn gdk_button_mask(button: u32) -> u32 {
    match button {
        1..=5 => gdk::ffi::GDK_BUTTON1_MASK << (button - 1),
        _ => 0,
    }
}

fn gdk_state(modifiers: gpui::Modifiers) -> u32 {
    let mut state = 0;
    for (held, mask) in [(modifiers.shift, gdk::ffi::GDK_SHIFT_MASK), (modifiers.control, gdk::ffi::GDK_CONTROL_MASK), (modifiers.alt, gdk::ffi::GDK_MOD1_MASK), (modifiers.platform, gdk::ffi::GDK_SUPER_MASK)] {
        if held {
            state |= mask;
        }
    }
    state
}

/// The GDK key value of `keystroke`: the character it types unless a command modifier is held, else its key's.
fn gdk_keyval(keystroke: &Keystroke) -> Option<u32> {
    let modifiers = keystroke.modifiers;
    let command = modifiers.control || modifiers.alt || modifiers.platform;
    let mut chars = keystroke.key_char.as_deref().filter(|_| !command).unwrap_or(&keystroke.key).chars();
    if let (Some(char), None) = (chars.next(), chars.next()) {
        let char = if modifiers.shift { char.to_ascii_uppercase() } else { char };
        // SAFETY: a pure lookup.
        return Some(unsafe { gdk::ffi::gdk_unicode_to_keyval(char as u32) });
    }
    let named = match keystroke.key.as_str() {
        "enter" => "Return",
        "backspace" => "BackSpace",
        "tab" => "Tab",
        "escape" => "Escape",
        "delete" => "Delete",
        "insert" => "Insert",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "home" => "Home",
        "end" => "End",
        "pageup" => "Page_Up",
        "pagedown" => "Page_Down",
        "space" => "space",
        key if key.starts_with('f') && key[1..].parse::<u8>().is_ok() => return keyval_from_name(&key.to_uppercase()),
        _ => return None,
    };
    keyval_from_name(named)
}

/// Ctrl+V and Shift+Insert, the keys WebKitGTK pastes on.
fn is_paste_key(keystroke: &Keystroke) -> bool {
    (keystroke.modifiers == gpui::Modifiers::control() && keystroke.key == "v") || (keystroke.modifiers == gpui::Modifiers::shift() && keystroke.key == "insert")
}

/// Pastes `png`, and the clipboard's text when it offers some (`text`), into the page of `view` (`paste_image_script`).
fn paste_image(clipboard: &gtk::Clipboard, view: std::rc::Weak<Offscreen>, png: Vec<u8>, text: bool) {
    let run = move |text: Option<&str>| {
        if let Some(this) = view.upgrade() {
            this.web.evaluate_javascript(&paste_image_script(&png, text), None, None, None::<&gio::Cancellable>, |_| {});
        }
    };
    if text {
        clipboard.request_text(move |_, text| run(text));
    } else {
        run(None);
    }
}

/// Whether the running WebKitGTK hands a DOM paste event no clipboard image (`lacks_image_paste`).
fn paste_events_lack_images() -> bool {
    // SAFETY: pure version queries.
    let version = unsafe { (webkit2gtk::ffi::webkit_get_major_version(), webkit2gtk::ffi::webkit_get_minor_version(), webkit2gtk::ffi::webkit_get_micro_version()) };
    lacks_image_paste(version)
}

/// WebKitGTK exposes the clipboard's files and images to a DOM paste event on Cocoa only until WebKit 321801@main
/// (4b76c46), which reached WebKitGTK in 2.54.1 (a177813af8c8), not 2.54.0: before it a paste event in a WebKitGTK
/// page never carries a clipboard image.
fn lacks_image_paste(version: (u32, u32, u32)) -> bool {
    version < (2, 54, 1)
}

/// The script, run in the host page, that pastes `png` as a file: a paste event, made in the realm of the content frame
/// (`active-frame`, upstream's pre/index.html), dispatched at the element with the focus there, as a paste of an image
/// copied in a browser would be.
/// A browser's paste event carries the clipboard's image and text together and, unless the page cancels it, inserts the
/// text; a script-made event has no default action, so the script inserts the text itself when the page left it (a
/// LibreOffice Calc cell offers an image beside its text: a plain input still gets the text).
fn paste_image_script(png: &[u8], text: Option<&str>) -> String {
    clipboard::paste_script(Some(("image/png", png)), text, None)
}

/// `gdk_keyval_from_name`, `None` for GDK_KEY_VoidSymbol.
fn keyval_from_name(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: a pure lookup of a NUL-terminated name.
    let keyval = unsafe { gdk::ffi::gdk_keyval_from_name(name.as_ptr()) };
    (keyval != 0xff_ffff).then_some(keyval)
}

/// Runs `press` for a press over `hitboxes`, the view's, which GPUI then sees no more. No GPUI element keeps the focus
/// after it, as a mousedown in upstream's iframe moves the DOM focus into it before anything else runs; webviewElement.ts
/// only records that focus later, from the host page's `did-focus`. With a GPUI element still focused, the workbench's
/// next render took the keyboard back (`update_webview_panels`) and the view had it again only once `did-focus` came,
/// which the host page polls every 250 ms (index.html `trackFocus`): the caret showed late, never when the poll missed
/// the short focus, and keys typed meanwhile went to the GPUI element.
fn on_press(window: &mut Window, hitboxes: Rc<Vec<Hitbox>>, press: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static) {
    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
        if phase != DispatchPhase::Bubble || !hitboxes.iter().any(|hitbox| hitbox.is_hovered(window)) {
            return;
        }
        window.blur(cx);
        cx.stop_propagation();
        press(event, window, cx);
    });
}

#[cfg(test)]
mod press_tests;

/// `region` (device pixels) of `surface` as straight-alpha BGRA rows into `out`, and their stride, when `surface` is an
/// ARGB32 image surface holding all of `region`: its rows are copied straight out, without the paint, the surface and
/// the copy a cairo readback costs per upload. Else none, for `Offscreen::read` to paint it.
fn read_image(surface: &gtk::cairo::Surface, region: Bounds<DevicePixels>, out: &mut Vec<u8>) -> Option<u32> {
    let image = gtk::cairo::ImageSurface::try_from(surface.clone()).ok()?;
    if image.format() != gtk::cairo::Format::ARgb32 {
        return None;
    }
    let [x, y, width, height] = [region.origin.x.0, region.origin.y.0, region.size.width.0, region.size.height.0].map(|value| usize::try_from(value).ok());
    let (x, y, width, height) = (x?, y?, width?, height?);
    if width == 0 || height == 0 || x + width > usize::try_from(image.width()).ok()? || y + height > usize::try_from(image.height()).ok()? {
        return None;
    }
    let stride = usize::try_from(image.stride()).ok()?;
    let row = width * 4;
    out.clear();
    out.reserve(row * height);
    image
        .with_data(|data| {
            for line in data.chunks_exact(stride).skip(y).take(height) {
                out.extend_from_slice(&line[x * 4..x * 4 + row]);
            }
        })
        .ok()?;
    unpremultiply_bgra(out);
    u32::try_from(row).ok()
}

/// Cairo's ARGB32 is BGRA in memory, premultiplied; GPUI's sprites take straight alpha. A lookup per channel instead
/// of a division: `UNPREMULTIPLY[a][c]` is `c * 255 / a`, at most 255.
fn unpremultiply_bgra(bytes: &mut [u8]) {
    static UNPREMULTIPLY: OnceLock<Box<[[u8; 256]; 256]>> = OnceLock::new();
    let table = UNPREMULTIPLY.get_or_init(|| {
        let mut table = Box::new([[0u8; 256]; 256]);
        for (alpha, row) in table.iter_mut().enumerate().skip(1) {
            for (channel, straight) in row.iter_mut().enumerate() {
                *straight = (channel * 255 / alpha).min(255) as u8;
            }
        }
        table
    });
    for pixel in bytes.chunks_exact_mut(4) {
        let alpha = pixel[3];
        if alpha != 0 && alpha != 255 {
            let row = &table[usize::from(alpha)];
            for channel in &mut pixel[..3] {
                *channel = row[usize::from(*channel)];
            }
        }
    }
}

/// `rect` without `hole`: up to four rects around it.
fn subtract(rect: Bounds<Pixels>, hole: Option<Bounds<Pixels>>) -> Vec<Bounds<Pixels>> {
    let Some(hole) = hole.map(|hole| hole.intersect(&rect)).filter(|hole| !hole.is_empty()) else { return vec![rect] };
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let pieces = [
        Bounds::from_corners(point(left, top), point(right, hole.top())),
        Bounds::from_corners(point(left, hole.bottom()), point(right, bottom)),
        Bounds::from_corners(point(left, hole.top()), point(hole.left(), hole.bottom())),
        Bounds::from_corners(point(hole.right(), hole.top()), point(right, hole.bottom())),
    ];
    pieces.into_iter().filter(|piece| !piece.is_empty()).collect()
}

pub(super) struct Native {
    view: View,
    content: UserContentManager,
    proxy: gio::SocketService,
}

impl Native {
    pub(super) fn new(_window: &Window, resources: Rc<Resources>, url: String) -> Self {
        let context = WebContext::new_ephemeral();
        let (certificate, tls) = proxy_certificate();
        let proxy = gio::SocketService::new();
        let address = gio::InetSocketAddress::new(&gio::InetAddress::new_loopback(gio::SocketFamily::Ipv4), 0);
        let address = proxy.add_address(&address, gio::SocketType::Stream, gio::SocketProtocol::Tcp, None::<&glib::Object>).expect("a loopback port");
        let port = address.downcast::<gio::InetSocketAddress>().expect("an inet address").port();
        let (proxy_token, proxy_auth) = proxy_credentials();
        let state = Rc::new(ProxyState { resources: resources.clone(), context: context.clone(), certificate, tls, port, proxy_auth });
        proxy.connect_incoming(move |_, connection, _| {
            glib::MainContext::default().spawn_local(serve(connection.clone(), state.clone()));
            false
        });
        proxy.start();
        let mut settings = NetworkProxySettings::new(None, &[]);
        settings.add_proxy_for_scheme("https", &format!("http://rscode:{proxy_token}@127.0.0.1:{port}"));
        context.website_data_manager().expect("a context has a data manager").set_network_proxy_settings(NetworkProxyMode::Custom, Some(&mut settings));
        let host_resources = resources.clone();
        context.register_uri_scheme(HOST_SCHEME, move |request| {
            let path = request.path().map(|path| crate::uri::percent_decode(path.as_str())).unwrap_or_default();
            let (status, headers, body) = host_resources.read_host_file(&path);
            let length = body.len() as i64;
            let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(body));
            let response = URISchemeResponse::new(&stream, length);
            response.set_status(u32::from(status), Some(reason(status)));
            if let Some((_, content_type)) = headers.iter().find(|(key, _)| key.eq_ignore_ascii_case("content-type")) {
                response.set_content_type(content_type);
            }
            request.finish_with_response(&response);
        });
        let security = context.security_manager().expect("a context has a security manager");
        security.register_uri_scheme_as_secure(HOST_SCHEME);
        security.register_uri_scheme_as_cors_enabled(HOST_SCHEME);
        // HTTP_LOOPBACK_ONLY_RULES keep http to loopback.
        security.register_uri_scheme_as_secure("http");

        let content = UserContentManager::new();
        content.register_script_message_handler(MESSAGE_HANDLER);
        content.add_script(&UserScript::new(BRIDGE_SCRIPT, UserContentInjectedFrames::TopFrame, UserScriptInjectionTime::Start, &[], &[]));
        content.register_script_message_handler_in_world(press_order::PRESS_HANDLER, press_order::PRESS_WORLD);
        content.add_script(&UserScript::for_world(press_order::PRESS_SCRIPT, UserContentInjectedFrames::AllFrames, UserScriptInjectionTime::Start, press_order::PRESS_WORLD, &[], &[]));
        let bridge_clipboard = clipboard::bridged();
        if bridge_clipboard {
            content.register_script_message_handler_in_world(clipboard::CLIPBOARD_HANDLER, clipboard::CLIPBOARD_WORLD);
            content.add_script(&UserScript::for_world(
                clipboard::CLIPBOARD_ISOLATED_SCRIPT,
                UserContentInjectedFrames::AllFrames,
                UserScriptInjectionTime::Start,
                clipboard::CLIPBOARD_WORLD,
                &[],
                &[],
            ));
            content.add_script(&UserScript::new(clipboard::CLIPBOARD_PAGE_SCRIPT, UserContentInjectedFrames::AllFrames, UserScriptInjectionTime::Start, &[], &[]));
        }

        let web = webkit2gtk::WebView::builder().web_context(&context).user_content_manager(&content).build();
        // The host of the committed page: `uri()` names a requested page from the start of its load, while the old document
        // still runs, so only `Committed` says which document is the one posting.
        let origin = url::Url::parse(&url).expect("host page URL");
        let committed = Rc::new(Cell::new(false));
        let document_generation = Rc::new(Cell::new(0u64));
        web.connect_load_changed({
            let committed = committed.clone();
            let document_generation = document_generation.clone();
            move |web, event| {
                if matches!(event, webkit2gtk::LoadEvent::Started | webkit2gtk::LoadEvent::Committed) {
                    document_generation.set(document_generation.get().wrapping_add(1));
                }
                if event == webkit2gtk::LoadEvent::Committed {
                    committed.set(web.uri().is_some_and(|uri| is_host_page(&origin, &uri)));
                }
            }
        });
        content.connect_script_message_received(Some(MESSAGE_HANDLER), {
            let committed = committed.clone();
            move |_, result| {
                // Only the host page talks to the workbench, not a site the top frame navigated to, as windows.rs checks the source.
                // shortcut: WebKitGTK 2.x gives no sender frame, so a cross-origin subframe of the host page is not told apart; check the frame once the API has it.
                if !committed.get() {
                    return;
                }
                let Some(text) = result.js_value().map(|value| value.to_string()) else { return };
                resources.receive(&text);
            }
        });
        if bridge_clipboard {
            let committed = committed.clone();
            content.connect_script_message_received(Some(clipboard::CLIPBOARD_HANDLER), move |_, result| {
                if !committed.get() {
                    return;
                }
                let Some(text) = result.js_value().map(|value| value.to_string()) else { return };
                clipboard::record_copy(text);
            });
        }
        // The page background shows until the host page paints, as the transparent iframe does upstream.
        web.set_background_color(&gdk::RGBA::new(0., 0., 0., 0.));
        load_with_http_rules(&web, &content, url);
        pump::nudge_pump();
        Native { view: Offscreen::new(web, committed, document_generation), content, proxy }
    }

    pub(super) fn view(&self) -> View {
        self.view.clone()
    }

    pub(super) fn hide(&self) {
        self.view.hide();
    }

    /// WebKitGTK's editing commands in the page, as Ctrl+C runs them, for the reason macos.rs gives; a paste takes the
    /// clipboard's image when it holds one (`Offscreen::paste`).
    /// On Wayland, mirror GPUI's clipboard into GTK before pasting.
    pub(super) fn edit_command(&self, command: &str) {
        let command = match command {
            "cut" => "Cut",
            "copy" => "Copy",
            "paste" => return self.view.paste(),
            "selectAll" => "SelectAll",
            "undo" => "Undo",
            "redo" => "Redo",
            _ => return,
        };
        self.view.web.execute_editing_command(command);
        pump::nudge_pump();
    }

    /// Gives the view the keyboard, as a click into it does.
    pub(super) fn take_keyboard(&self) {
        self.view.take_keyboard();
    }

    /// Gives the keyboard back to GPUI.
    pub(super) fn release_keyboard(&self) {
        self.view.release_keyboard();
    }

    pub(super) fn has_keyboard(&self) -> bool {
        self.view.state.borrow().keyboard
    }

    /// The Web Inspector of the view.
    pub(super) fn open_inspector(&self) {
        if let Some(settings) = WebViewExt::settings(&self.view.web) {
            settings.set_enable_developer_extras(true);
        }
        if let Some(inspector) = self.view.web.inspector() {
            inspector.show();
        }
    }

    pub(super) fn evaluate(&self, script: &str) {
        self.view.web.evaluate_javascript(script, None, None, None::<&gio::Cancellable>, |_| {});
        pump::nudge_pump();
    }

    /// Invalidates queued Wayland pastes when the host page replaces the webview's inner content.
    pub(super) fn invalidate_pending_paste(&self) {
        self.view.document_generation.set(self.view.document_generation.get().wrapping_add(1));
        clipboard::cancel_pastes(&self.view);
    }
}

/// Loads `url` in `view` once HTTP_LOOPBACK_ONLY_RULES are a filter of `content`; webkit2gtk-rs binds no filter store.
fn load_with_http_rules(view: &webkit2gtk::WebView, content: &UserContentManager, url: String) {
    unsafe extern "C" fn saved(store: *mut glib::gobject_ffi::GObject, result: *mut gio::ffi::GAsyncResult, data: glib::ffi::gpointer) {
        // SAFETY: `data` is the box made below, `store` the filter store it saved to.
        let (view, content, url) = *unsafe { Box::from_raw(data as *mut (webkit2gtk::WebView, UserContentManager, String)) };
        let mut error = std::ptr::null_mut();
        // SAFETY: `store` and `result` are what GIO passed this callback; `error` is a local the call fills.
        let filter = unsafe { webkit2gtk::ffi::webkit_user_content_filter_store_save_finish(store.cast(), result, &mut error) };
        // SAFETY: a null filter means the call set `error`, owned by us.
        assert!(!filter.is_null(), "HTTP_LOOPBACK_ONLY_RULES: {}", unsafe { glib::Error::from_glib_full(error) });
        // SAFETY: `filter` is non-null (asserted above); the manager takes its own reference, so ours is dropped here.
        unsafe {
            webkit2gtk::ffi::webkit_user_content_manager_add_filter(content.to_glib_none().0, filter);
            webkit2gtk::ffi::webkit_user_content_filter_unref(filter);
        }
        view.load_uri(&url);
    }
    let path = glib::user_cache_dir().join("rscode").join("webview-content-filters");
    let rules = glib::Bytes::from_static(HTTP_LOOPBACK_ONLY_RULES.as_bytes());
    let data = Box::into_raw(Box::new((view.clone(), content.clone(), url)));
    // SAFETY: webkit_user_content_filter_store_save (WebKitGTK 2.24+) holds the store until `saved` runs.
    unsafe {
        let store = webkit2gtk::ffi::webkit_user_content_filter_store_new(path.to_glib_none().0);
        webkit2gtk::ffi::webkit_user_content_filter_store_save(store, c"http-loopback-only".as_ptr(), rules.to_glib_none().0, std::ptr::null_mut(), Some(saved), data.cast());
        glib::gobject_ffi::g_object_unref(store.cast());
    }
}

mod press_order;

impl Drop for Native {
    fn drop(&mut self) {
        self.content.unregister_script_message_handler(MESSAGE_HANDLER);
        self.content.unregister_script_message_handler_in_world(press_order::PRESS_HANDLER, press_order::PRESS_WORLD);
        self.release_keyboard();
        self.proxy.stop();
        self.proxy.close();
        // SAFETY: the view and its offscreen window are this webview's; nothing else holds the GTK widgets.
        unsafe {
            self.view.web.destroy();
            self.view.window.destroy();
        }
    }
}

/// Shows `view` over `bounds`, in GPUI window coordinates. Called from prepaint.
pub fn place(view: &View, window: &mut Window, bounds: Bounds<Pixels>, cx: &mut App) {
    view.show(window, bounds, bounds, vec![bounds], None, cx);
}

/// The notebook's back layer webview (backLayerWebView.ts) lies behind the cells upstream; here GPUI draws it over its
/// layer inside the notebook list only, and presses reach the webview over its outputs and markdown previews only,
/// GPUI's cells everywhere else.
pub struct ClipView;

impl ClipView {
    pub fn hide(&self) {}

    pub fn remove(&self) {}

    pub fn new(_window: &Window, _webview: &Webview) -> Retained<Self> {
        Rc::new(ClipView)
    }

    /// Shows the webview inside `bounds` (GPUI window coordinates), its frame at `webview_frame`, and hit rects and the
    /// hole relative to the clip's origin. Called from prepaint.
    pub fn place(&self, webview: &View, window: &mut Window, bounds: Bounds<Pixels>, webview_frame: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, cx: &mut App) {
        let absolute = |rect: Bounds<Pixels>| Bounds::new(bounds.origin + rect.origin, rect.size);
        webview.show(window, absolute(webview_frame), bounds, hit_rects.into_iter().map(absolute).collect(), hole.map(absolute), cx);
    }
}

/// GPUI's X window, which a GTK message box is transient for; `None` unless GPUI and GTK both run on X11.
pub fn gpui_x_window(window: &Window) -> Option<xlib::Window> {
    if !supported() || !gdk::Display::default().is_some_and(|display| display.is::<gdkx11::X11Display>()) {
        return None;
    }
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xcb(handle) => Some(handle.window.get().into()),
        RawWindowHandle::Xlib(handle) => Some(handle.window),
        _ => None,
    }
}

/// The proxy's certificate, for the view's context to trust, and the TLS context serving it, made once per process.
/// OpenSSL serves it: GnuTLS, glib-networking's backend, refuses a resource host's SNI (`file+.vscode-resource...`).
fn proxy_certificate() -> (gio::TlsCertificate, SslContext) {
    static PEM: OnceLock<(String, String)> = OnceLock::new();
    let (certificate, key) = PEM.get_or_init(|| {
        let names = vec![format!("*.{RESOURCE_AUTHORITY}")];
        let certified = rcgen::generate_simple_self_signed(names).expect("a self-signed certificate");
        (certified.cert.pem(), certified.signing_key.serialize_pem())
    });
    let trusted = gio::TlsCertificate::from_pem(certificate).expect("rcgen's PEM");
    let mut tls = SslContext::builder(SslMethod::tls_server()).expect("an OpenSSL context");
    tls.set_certificate(&X509::from_pem(certificate.as_bytes()).expect("rcgen's PEM")).expect("the certificate");
    tls.set_private_key(&PKey::private_key_from_pem(key.as_bytes()).expect("rcgen's PEM")).expect("the key");
    (trusted, tls.build())
}

struct ProxyState {
    resources: Rc<Resources>,
    context: WebContext,
    certificate: gio::TlsCertificate,
    tls: SslContext,
    port: u16,
    proxy_auth: String,
}

/// Per-proxy random token and its expected `Proxy-Authorization` header value, used when a transparent local proxy
/// (e.g. corporate AV) rewrites the loopback client socket UID so `/proc/net/tcp` no longer matches ours.
fn proxy_credentials() -> (String, String) {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is readable");
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let header = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("rscode:{token}")));
    (token, header)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug, PartialEq, Eq)]
enum ProxyAuth {
    Allowed,
    Challenge,
    Denied,
}

fn authorize_proxy_client(own_connection: bool, provided: Option<&str>, expected: &str) -> ProxyAuth {
    if own_connection {
        return ProxyAuth::Allowed;
    }
    match provided {
        Some(value) if constant_time_eq(value.as_bytes(), expected.as_bytes()) => ProxyAuth::Allowed,
        None => ProxyAuth::Challenge,
        Some(_) => ProxyAuth::Denied,
    }
}

/// One proxy connection: `CONNECT host:port`, then resources over TLS, or a tunnel to another host.
async fn serve(connection: gio::SocketConnection, state: Rc<ProxyState>) {
    let client = connection.remote_address().ok().and_then(|address| address.downcast::<gio::InetSocketAddress>().ok()).map(SocketAddr::from);
    let uid = std::fs::metadata("/proc/self").map(|metadata| metadata.uid());
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap_or_default();
    let own_connection = match (client, uid) {
        (Some(SocketAddr::V4(client)), Ok(uid)) => is_own_connection(&table, client, state.port, uid),
        _ => false,
    };
    let Ok(stream) = connection.clone().into_async_read_write() else { return };
    let mut stream = BufReader::new(stream);
    let Some(head) = read_head(&mut stream).await else { return };
    let output = connection.output_stream();
    // Any local user can reach a loopback port; accept our own UID directly, or fall back to Proxy-Authorization
    // when a transparent loopback proxy (e.g. corporate AV) owns the client socket under another UID.
    match authorize_proxy_client(own_connection, head.proxy_authorization.as_deref(), &state.proxy_auth) {
        ProxyAuth::Allowed => {}
        ProxyAuth::Challenge => {
            let _ = output
                .write_all_future(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"rscode\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    glib::Priority::DEFAULT,
                )
                .await;
            return;
        }
        ProxyAuth::Denied => return,
    }
    let Some(target) = head.line.strip_prefix("CONNECT ").and_then(|rest| rest.split(' ').next()).map(str::to_string) else { return };
    let host = target.rsplit_once(':').map_or(target.as_str(), |(host, _)| host).to_ascii_lowercase();
    if !is_subdomain(&host, RESOURCE_AUTHORITY) {
        let Ok(upstream) = gio::SocketClient::new().connect_to_host_future(&target, 443).await else {
            let _ = output.write_all_future(b"HTTP/1.1 502 Bad Gateway\r\n\r\n", glib::Priority::DEFAULT).await;
            return;
        };
        if output.write_all_future(b"HTTP/1.1 200 Connection Established\r\n\r\n", glib::Priority::DEFAULT).await.is_err() {
            return;
        }
        let flags = gio::OutputStreamSpliceFlags::CLOSE_SOURCE | gio::OutputStreamSpliceFlags::CLOSE_TARGET;
        let up = upstream.output_stream().splice_future(&connection.input_stream(), flags, glib::Priority::DEFAULT);
        let down = output.splice_future(&upstream.input_stream(), flags, glib::Priority::DEFAULT);
        futures::future::select(up, down).await;
        return;
    }
    // On every CONNECT, never once per host: WebKit sends the trust to the network process it has now and a network
    // process it launches again (after one exits) starts without it, so a host trusted once stays trusted only if every
    // tunnel to it asks again. Asked once per host, every load after a relaunch failed with "Unacceptable TLS certificate".
    state.context.allow_tls_certificate_for_host(&state.certificate, &host);
    if output.write_all_future(b"HTTP/1.1 200 Connection Established\r\n\r\n", glib::Priority::DEFAULT).await.is_err() {
        return;
    }
    let Ok(ssl) = Ssl::new(&state.tls) else { return };
    let Ok(mut tls) = SslStream::new(ssl, stream.into_inner()) else { return };
    if Pin::new(&mut tls).accept().await.is_err() {
        return;
    }
    let mut tls = BufReader::new(tls);
    while let Some(head) = read_head(&mut tls).await {
        let (status, headers, body) = answer(&state, &host, &head).await;
        let mut response = format!("HTTP/1.1 {status} {}\r\nContent-Length: {}\r\n", reason(status), body.len());
        for (key, value) in headers {
            response.push_str(&format!("{key}: {value}\r\n"));
        }
        response.push_str("\r\n");
        let mut bytes = response.into_bytes();
        bytes.extend(body);
        if tls.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

struct Head {
    line: String,
    range: Option<String>,
    proxy_authorization: Option<String>,
}

const MAX_LINE_BYTES: usize = 8192;

/// A request line and its headers, of which `Range` and `Proxy-Authorization` are kept; `None` once the connection closed or exceeded bounds.
async fn read_head(reader: &mut (impl AsyncBufRead + Unpin)) -> Option<Head> {
    let line = read_line(reader).await?;
    let mut range = None;
    let mut proxy_authorization = None;
    for _ in 0..64 {
        let header = read_line(reader).await?;
        if header.is_empty() {
            return Some(Head { line, range, proxy_authorization });
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("proxy-authorization") {
                proxy_authorization = Some(value.trim().to_string());
            }
        }
    }
    None
}

/// A line without its line break; `None` once the connection closed or exceeded `MAX_LINE_BYTES`.
async fn read_line(reader: &mut (impl AsyncBufRead + Unpin)) -> Option<String> {
    let mut line = String::new();
    match reader.take((MAX_LINE_BYTES + 1) as u64).read_line(&mut line).await {
        Ok(0) | Err(_) => None,
        Ok(n) if n > MAX_LINE_BYTES => None,
        Ok(_) => Some(line.trim_end().to_string()),
    }
}

/// `Resources::serve` for a GET on a host the proxy terminates.
async fn answer(state: &ProxyState, host: &str, head: &Head) -> Response {
    let mut parts = head.line.split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else { return (405, Vec::new(), Vec::new()) };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (sender, receiver) = oneshot::channel();
    state.resources.serve("https", host, &crate::uri::percent_decode(path), &crate::uri::percent_decode(query), head.range.clone(), move |response| {
        let _ = sender.send(response);
    });
    // The workbench dropped the read without an answer.
    receiver.await.unwrap_or((404, Vec::new(), Vec::new()))
}

/// Whether /proc/net/tcp shows the connection from `client` to the proxy on 127.0.0.1:`proxy_port` owned by `uid`.
/// The whole addresses count: a client on 127.0.0.2 can take the proxy's port.
fn is_own_connection(table: &str, client: SocketAddrV4, proxy_port: u16, uid: u32) -> bool {
    // The kernel prints each IPv4 address as the u32 it holds in network order.
    let address = |ip: Ipv4Addr, port: u16| format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip.octets()));
    let (local, remote) = (address(*client.ip(), client.port()), address(Ipv4Addr::LOCALHOST, proxy_port));
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() > 7 && fields[1] == local && fields[2] == remote && fields[7] == uid.to_string()
    })
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use gpui::{Modifiers, MouseButton};
    use gtk::gdk;

    use super::{GdkPointer, OffscreenState, Pointer, ProxyAuth, authorize_proxy_client, gdk_pointer, is_own_connection, proxy_credentials, read_image, unpremultiply_bgra};

    #[test]
    fn unpremultiply_matches_the_division_for_every_alpha_and_channel() {
        for alpha in 0..=255u32 {
            let mut bytes: Vec<u8> = (0..=255u8).flat_map(|channel| [channel, channel, channel, alpha as u8]).collect();
            unpremultiply_bgra(&mut bytes);
            for (channel, pixel) in bytes.chunks_exact(4).enumerate() {
                let expected = if alpha == 0 || alpha == 255 { channel as u32 } else { (channel as u32 * 255 / alpha).min(255) };
                assert_eq!(pixel, [expected as u8, expected as u8, expected as u8, alpha as u8], "alpha {alpha}, channel {channel}");
            }
        }
    }

    #[test]
    fn read_image_copies_the_region_rows_as_straight_alpha() {
        use gpui::{Bounds, DevicePixels, point, size};
        let mut image = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 5, 4).unwrap();
        let stride = image.stride() as usize;
        {
            let mut data = image.data().unwrap();
            for y in 0..4 {
                for x in 0..5 {
                    let at = y * stride + x * 4;
                    data[at..at + 4].copy_from_slice(&[(10 * y + x) as u8, 1, 2, if x == 3 { 128 } else { 255 }]);
                }
            }
        }
        let region = Bounds::new(point(DevicePixels(2), DevicePixels(1)), size(DevicePixels(2), DevicePixels(2)));
        let mut out = vec![9; 3];
        assert_eq!(read_image(&image, region, &mut out), Some(8));
        assert_eq!(out, [12, 1, 2, 255, 25, 1, 3, 128, 22, 1, 2, 255, 45, 1, 3, 128]);
        let outside = Bounds::new(point(DevicePixels(4), DevicePixels(3)), size(DevicePixels(2), DevicePixels(1)));
        assert_eq!(read_image(&image, outside, &mut out), None);
    }

    fn loopback(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, last), port)
    }

    #[test]
    fn proxy_answers_only_connections_of_its_user() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:D431 0100007F:A2F0 01 00000000:00000000 00:00000000 00000000  1000        0 123 1\n   1: 0100007F:D432 0100007F:A2F0 01 00000000:00000000 00:00000000 00000000  1001        0 124 1\n";
        assert!(is_own_connection(table, loopback(1, 0xD431), 0xA2F0, 1000));
        assert!(!is_own_connection(table, loopback(1, 0xD432), 0xA2F0, 1000));
        assert!(!is_own_connection(table, loopback(1, 0xD431), 0xA2F1, 1000));
    }

    fn keystroke(modifiers: gpui::Modifiers, key: &str) -> gpui::Keystroke {
        gpui::Keystroke { modifiers, key: key.into(), key_char: None }
    }

    #[test]
    fn image_paste_into_paste_events_starts_at_webkitgtk_2_54_1() {
        assert!(super::lacks_image_paste((2, 52, 6)));
        assert!(super::lacks_image_paste((2, 54, 0)));
        assert!(!super::lacks_image_paste((2, 54, 1)));
        assert!(!super::lacks_image_paste((2, 56, 0)));
    }

    /// rscode#864: only GNOME's Wayland session puts GDK on Xwayland; other compositors keep GDK's own choice.
    #[test]
    fn gdk_prefers_xwayland_on_gnome_only() {
        assert_eq!(super::gdk_backends("X11", "KDE"), Some("x11"));
        assert_eq!(super::gdk_backends("Wayland", "GNOME"), Some("x11,wayland"));
        assert_eq!(super::gdk_backends("Wayland", "ubuntu:GNOME"), Some("x11,wayland"));
        for desktop in ["KDE", "sway", "Phosh:GNOME", "Budgie:GNOME", ""] {
            assert_eq!(super::gdk_backends("Wayland", desktop), None);
        }
        assert_eq!(super::gdk_backends("headless", "GNOME"), None);
    }

    /// rscode#402: a paste key never goes back to WebKit as a key, which pastes only through the keymap.
    #[test]
    fn paste_keys_run_the_paste_command_while_paste_events_lack_images() {
        assert!(super::is_paste_key(&keystroke(gpui::Modifiers::control(), "v")));
        assert!(super::is_paste_key(&keystroke(gpui::Modifiers::shift(), "insert")));
        assert!(!super::is_paste_key(&keystroke(gpui::Modifiers::none(), "v")));
        assert!(!super::is_paste_key(&keystroke(gpui::Modifiers::control(), "c")));
        // `Offscreen::send_key` pastes only for a key GTK names, as it presses any other: a view takes a paste key on the
        // same terms as the rest.
        assert!(super::gdk_keyval(&keystroke(gpui::Modifiers::control(), "v")).is_some());
        assert!(super::gdk_keyval(&keystroke(gpui::Modifiers::shift(), "insert")).is_some());
    }

    /// A clipboard image beside text (a LibreOffice Calc cell) pastes both, as a browser's paste event carries them,
    /// and the page that leaves the event still gets the text: a script-made event inserts nothing by itself.
    #[test]
    fn an_image_paste_carries_the_clipboard_text_and_inserts_it_when_the_page_leaves_it() {
        let script = super::paste_image_script(b"png", Some("a\"b"));
        assert!(script.contains(r#"const text = "a\"b";"#), "{script}");
        assert!(script.contains("data.setData('text/plain', text)"));
        assert!(script.contains("if (pasted && text !== null) w.document.execCommand('insertText', false, text)"));
        assert!(super::paste_image_script(b"png", None).contains("const text = null;"));
    }

    /// Another user binds 127.0.0.2 on the proxy's port: the proxy's accepted socket, ours, then shows the same ports
    /// reversed.
    #[test]
    fn proxy_refuses_a_client_on_its_own_port_from_another_loopback_address() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0200007F:A2F0 0100007F:A2F0 01 00000000:00000000 00:00000000 00000000  1001        0 123 1\n   1: 0100007F:A2F0 0200007F:A2F0 01 00000000:00000000 00:00000000 00000000  1000        0 124 1\n";
        assert!(!is_own_connection(table, loopback(2, 0xA2F0), 0xA2F0, 1000));
        assert!(is_own_connection(table, loopback(2, 0xA2F0), 0xA2F0, 1001));
    }

    #[test]
    fn proxy_auth_falls_back_to_token_when_uid_does_not_match() {
        let (_token, expected) = proxy_credentials();
        assert_eq!(authorize_proxy_client(true, None, &expected), ProxyAuth::Allowed);
        assert_eq!(authorize_proxy_client(false, None, &expected), ProxyAuth::Challenge);
        assert_eq!(authorize_proxy_client(false, Some("Basic wrong"), &expected), ProxyAuth::Denied);
        assert_eq!(authorize_proxy_client(false, Some(&expected), &expected), ProxyAuth::Allowed);
    }

    /// rscode#864: two chat panels, a click into the second one: the first gives up the keyboard, and a view of another
    /// window or one without the keyboard is left alone.
    #[gpui::test]
    fn a_view_taking_the_keyboard_takes_it_from_the_others_of_its_window(cx: &mut gpui::TestAppContext) {
        let [window, other]: [gpui::AnyWindowHandle; 2] = std::array::from_fn(|_| cx.add_window(|_, _| gpui::Empty).into());
        let view = |window, keyboard| OffscreenState { window, keyboard, ..OffscreenState::default() };
        let taker = view(Some(window), true);
        assert!(view(Some(window), true).loses_keyboard_to(&taker));
        assert!(!view(Some(window), false).loses_keyboard_to(&taker));
        assert!(!view(Some(other), true).loses_keyboard_to(&taker));
        assert!(!view(None, true).loses_keyboard_to(&view(None, true)), "views not placed yet share no window");
    }

    /// A drag selects text only if WebKitGTK sees the button held: each move with it down carries its mask (rscode#401).
    #[test]
    fn a_move_with_a_button_held_carries_its_mask() {
        let shift = Modifiers { shift: true, ..Modifiers::default() };
        assert_eq!(gdk_pointer(Pointer::Move { held: Some(MouseButton::Left) }, Modifiers::default()), GdkPointer { kind: gdk::ffi::GDK_MOTION_NOTIFY, button: 0, state: gdk::ffi::GDK_BUTTON1_MASK });
        assert_eq!(gdk_pointer(Pointer::Move { held: Some(MouseButton::Right) }, shift), GdkPointer { kind: gdk::ffi::GDK_MOTION_NOTIFY, button: 0, state: gdk::ffi::GDK_BUTTON3_MASK | gdk::ffi::GDK_SHIFT_MASK });
        assert_eq!(gdk_pointer(Pointer::Move { held: None }, shift), GdkPointer { kind: gdk::ffi::GDK_MOTION_NOTIFY, button: 0, state: gdk::ffi::GDK_SHIFT_MASK });
    }

    /// As X reports a release: its state still holds the button being released.
    #[test]
    fn a_release_holds_the_released_button_in_its_state() {
        assert_eq!(gdk_pointer(Pointer::Up { button: MouseButton::Left }, Modifiers::default()), GdkPointer { kind: gdk::ffi::GDK_BUTTON_RELEASE, button: 1, state: gdk::ffi::GDK_BUTTON1_MASK });
        assert_eq!(gdk_pointer(Pointer::Up { button: MouseButton::Navigate(gpui::NavigationDirection::Back) }, Modifiers::default()), GdkPointer { kind: gdk::ffi::GDK_BUTTON_RELEASE, button: 8, state: 0 });
    }

    /// GTK's report of the view's size plays no part: under client-side decorations it never matched the size given.
    #[test]
    fn a_view_is_resized_only_when_the_size_it_is_given_changes() {
        let mut given = None;
        assert!(super::resize_to(&mut given, (803, 931)), "the first size");
        assert!(!super::resize_to(&mut given, (803, 931)), "the same size again");
        assert!(super::resize_to(&mut given, (803, 900)));
        assert_eq!(given, Some((803, 900)));
    }

    #[test]
    fn synthetic_event_time_is_monotonic_and_never_zero() {
        assert_eq!(super::event_time_ms(std::time::Duration::ZERO), 1);
        assert_eq!(super::event_time_ms(std::time::Duration::from_millis(500)), 500);
        assert!(super::event_time_ms(std::time::Duration::from_millis(1200)) > super::event_time_ms(std::time::Duration::from_millis(500)));
    }
}
