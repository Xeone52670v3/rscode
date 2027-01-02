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
use std::time::{Duration, Instant};

use async_openssl::SslStream;
use base64::Engine;
use futures::channel::oneshot;
use futures::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use gpui::{
    AnyWindowHandle, App, Bounds, ContentMask, CursorStyle, DevicePixels, DispatchPhase, DynamicTexture, Hitbox, HitboxBehavior, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent, Pixels, ScrollDelta, ScrollEvent, TouchPhase,
    Window, canvas, point, prelude::*, px, size,
};
use gtk::glib::translate::{FromGlibPtrFull, ToGlibPtr};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use openssl::pkey::PKey;
use openssl::ssl::{Ssl, SslContext, SslMethod};
use openssl::x509::X509;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
pub use std::rc::Rc as Retained;
use webkit2gtk::{
    NetworkProxyMode, NetworkProxySettings, SecurityManagerExt, SettingsExt, URISchemeRequestExt, URISchemeResponse, URISchemeResponseExt, UserContentInjectedFrames, UserContentManager, UserContentManagerExt, UserScript,
    UserScriptInjectionTime, WebContext, WebContextExt, WebInspectorExt, WebViewExt, WebsiteDataManagerExt,
};
use x11::xlib;

use super::{BRIDGE_SCRIPT, HOST_SCHEME, HTTP_LOOPBACK_ONLY_RULES, MESSAGE_HANDLER, PAGE_KEY, RESOURCE_AUTHORITY, Resources, Response, Webview, css_color, is_host_page, is_subdomain, reason};
use crate::theme::Theme;

/// The view of a webview, which `place` shows.
pub type View = Rc<Offscreen>;

mod clipboard;
mod pump;

thread_local! {
    static SUPPORTED: OnceCell<bool> = const { OnceCell::new() };
    /// The single event pump, if it started waiting before the first webview or dialog requested GTK.
    static GTK_READY: Cell<Option<oneshot::Sender<bool>>> = const { Cell::new(None) };
    /// GPUI receives the physical events, so GTK may never see a touchpad of its own.
    static TOUCHPAD: Option<gdk::Device> = touchpad_source();
    /// Every live view, for `pump_gtk` to upload what GTK painted and to hand keys to the one with the keyboard.
    static VIEWS: RefCell<Vec<Weak<Offscreen>>> = const { RefCell::new(Vec::new()) };
    /// The style of the views' GTK popups for the workbench's theme (`set_popup_theme`), and the provider that holds it
    /// once GTK runs.
    static POPUP_STYLE: RefCell<(String, Option<gtk::CssProvider>)> = const { RefCell::new((String::new(), None)) };
    /// The straight-alpha rows `Offscreen::upload` hands GPUI. Every upload runs on this thread, one after another
    /// (`upload_painted`), so the views share one buffer, as large as the largest region, kept between uploads so a
    /// frame allocates nothing and freed with the last view.
    static PIXELS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// GTK lives on the thread that initialized it: GPUI's main thread, which unit tests do not run on.
pub fn supported() -> bool {
    init_gtk_once(|| std::thread::current().name() == Some("main") && init_gtk())
}

fn init_gtk_once(init: impl FnOnce() -> bool) -> bool {
    SUPPORTED.with(|supported| {
        *supported.get_or_init(|| {
            let ready = init();
            if let Some(pump) = GTK_READY.take() {
                let _ = pump.send(ready);
            }
            ready
        })
    })
}

/// Wait without polling or starting GTK. The first request can precede the pump's first poll.
async fn wait_for_gtk() -> bool {
    if let Some(ready) = SUPPORTED.with(|supported| supported.get().copied()) {
        return ready;
    }
    let (sender, receiver) = oneshot::channel();
    GTK_READY.set(Some(sender));
    receiver.await.unwrap_or(false)
}

/// `gtk::init` with the backends of `gdk_backends`, set before GTK opens a display.
fn init_gtk() -> bool {
    if !gtk::is_initialized() {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if let Some(backends) = gdk_backends(crate::guess_compositor(), &desktop) {
            gdk::set_allowed_backends(backends);
        }
    }
    if gtk::init().is_err() {
        return false;
    }
    if clipboard::bridged() {
        keep_selections_without_primary();
    }
    follow_popups_to_anchors();
    POPUP_STYLE.with(|style| {
        let (css, provider) = &mut *style.borrow_mut();
        let created = gtk::CssProvider::new();
        if let Some(screen) = gdk::Screen::default() {
            // Above the GTK theme's own rules (STYLE_PROVIDER_PRIORITY_THEME), whatever their specificity.
            gtk::StyleContext::add_provider_for_screen(&screen, &created, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        load_popup_style(&created, css);
        *provider = Some(created);
    });
    true
}

/// The style class of the views' GTK popups (`anchor_popup`), which `popup_css` styles.
const POPUP_CLASS: &str = "rscode-webview-popup";

/// Styles the views' GTK popups, WebKit's `title` tooltip and its `<select>` list, after `theme`, from the next popup
/// on. GTK draws them with its own theme, unrelated to the workbench's: Adwaita's tooltip is a black box with white
/// text in its light variant too (`tooltip.background { background-color: rgba(0, 0, 0, 0.8) }`, `tooltip * { color:
/// white }`), so on a light theme every webview tooltip was a black box, and the `<select>` list stayed white with
/// Adwaita's blue on a dark one. Called wherever the theme reaches the webviews (`restyle_webviews`); before GTK
/// runs, the style waits for `init_gtk`.
pub fn set_popup_theme(theme: &Theme) {
    let css = popup_css(theme);
    POPUP_STYLE.with(|style| {
        let (current, provider) = &mut *style.borrow_mut();
        if *current != css {
            if let Some(provider) = provider {
                load_popup_style(provider, &css);
            }
            *current = css;
        }
    });
}

fn load_popup_style(provider: &gtk::CssProvider, css: &str) {
    if let Err(error) = provider.load_from_data(css.as_bytes()) {
        eprintln!("[webview] GTK popup style: {error}");
    }
}

/// GTK CSS for the views' popups: the tooltip as the workbench's hover (workbench/hover.rs: `editorHoverWidget`
/// colors, a 1px border, 12px text, 8px from the sides) and the `<select>` list as upstream's select box list
/// (selectBox.ts `defaultSelectBoxStyles`: `dropdown.listBackground`, else `dropdown.background`, with
/// `dropdown.foreground`, the `dropdown.border` and the focused row in `quickInputList.focus*`). Rules apply only to
/// popups that carry `POPUP_CLASS`; a color the theme lacks leaves GTK's.
///
/// Both are square and cast no shadow, unlike the hover's 8px corners and shadow: their windows have no alpha. GTK
/// gives a popup the screen's RGBA visual only for client-side decorations, which on X11 need the window manager's
/// `_GTK_FRAME_EXTENTS` (gtkwindow.c `gtk_window_supports_client_shadow`); WSLg's Weston WM does not announce it, and
/// Xvfb has no window manager, so GtkTooltipWindow is 24-bit. What a rounded corner (or Adwaita's 5px one, or a
/// shadow) leaves outside the box is cleared to transparent black, which a 24-bit window shows as black: the black
/// corners of the 8px tooltip.
fn popup_css(theme: &Theme) -> String {
    let declaration = |property: &str, key: &str| theme.color(key).map(|color| format!(" {property}: {};", css_color(color))).unwrap_or_default();
    let list_background = theme.color("dropdown.listBackground").or_else(|| theme.color("dropdown.background")).map(|color| format!(" background-color: {};", css_color(color))).unwrap_or_default();
    let class = POPUP_CLASS;
    // GtkTooltipWindow's box keeps its 6px margins (gtktooltipwindow.ui): the label adds 2px to reach the hover's 8px.
    // The border is drawn over the background, as GPUI draws the hover's, so a translucent border reads the same.
    [
        format!("tooltip.{class}.background {{{}{} border-width: 1px; border-style: solid; border-radius: 0; background-clip: border-box; box-shadow: none; }}", declaration("background-color", "editorHoverWidget.background"), declaration("border-color", "editorHoverWidget.border")),
        format!("tooltip.{class} * {{{} background-color: transparent; text-shadow: none; padding: 0; font-size: 12px; }}", declaration("color", "editorHoverWidget.foreground")),
        format!("tooltip.{class} label {{ padding: 0 2px; }}"),
        // A window draws no CSS border of its own unless client-side decorated (gtkwindow.c `gtk_window_draw`): the
        // list's border is its GtkScrolledWindow's frame, which WebPopupMenuProxyGtk gives a shadow, so GTK draws it.
        format!("window.{class} {{{list_background} border-style: none; border-radius: 0; box-shadow: none; }}"),
        format!("window.{class} scrolledwindow {{{} border-width: 1px; border-style: solid; border-radius: 0; box-shadow: none; }}", declaration("border-color", "dropdown.border")),
        format!("window.{class} scrolledwindow * {{ border-style: none; }}"),
        format!("window.{class} treeview.view {{{list_background}{} }}", declaration("color", "dropdown.foreground")),
        format!("window.{class} treeview.view:selected, window.{class} treeview.view:selected:focus {{{}{} }}", declaration("background-color", "quickInputList.focusBackground"), declaration("color", "quickInputList.focusForeground")),
    ]
    .join("\n")
}

/// Keeps GTK's popups of the views (WebKit's `title` tooltip, its `<select>` list) transient for the view's anchor.
///
/// GTK makes such a popup transient for the view's toplevel, the offscreen window, and places it with
/// `gdk_window_move_to_rect` from that parent. GDK takes no parent of another backend (gdkwindow.c
/// `gdk_window_set_transient_for` returns when the two windows' impl classes differ: X11 and offscreen), so the popup
/// kept none, `gdk_window_move_to_rect` returned on its `window->transient_for` assertion, and the popup mapped at the
/// screen's top left. GTK sets the GDK parent when the popup is realized and when its GTK parent changes
/// (gtkwindow.c `gtk_window_realize`, `gtk_window_set_transient_for`, which notifies `transient-for` after); after
/// each, a popup transient for a view's offscreen window is made transient for its anchor instead, an X window at the
/// view's origin, so the popup's rectangle, in offscreen coordinates, is the same from it. Every window GTK realizes
/// goes through an emission hook of `realize` (run after GtkWindow's own handler, `realize` being RUN_FIRST), which
/// also follows its `transient-for` from then on (`notify` takes no emission hook: G_SIGNAL_NO_HOOKS). GtkMenu
/// (WebKit's context menu) needs none of this: it takes the embedder of an offscreen window itself (gtkmenu.c
/// `gtk_menu_position`).
fn follow_popups_to_anchors() {
    unsafe extern "C" fn realized(_hint: *mut glib::gobject_ffi::GSignalInvocationHint, _count: std::ffi::c_uint, values: *const glib::gobject_ffi::GValue, _data: glib::ffi::gpointer) -> glib::ffi::gboolean {
        // SAFETY: the first value of an emission is its instance, the GtkWidget being realized.
        let object: glib::Object = unsafe { glib::translate::from_glib_none(glib::gobject_ffi::g_value_get_object(values)) };
        if let Ok(popup) = object.downcast::<gtk::Window>() {
            anchor_popup(&popup);
            // SAFETY: a key of this function's own, read and written as `bool` only.
            let first = unsafe {
                let first = popup.data::<bool>("rscode-follows-anchor").is_none();
                popup.set_data("rscode-follows-anchor", true);
                first
            };
            if first {
                popup.connect_transient_for_notify(anchor_popup);
            }
        }
        glib::ffi::GTRUE
    }
    // SAFETY: a signal of a live type, and a hook that lives as long as the process.
    unsafe {
        let realize = glib::gobject_ffi::g_signal_lookup(c"realize".as_ptr(), gtk::ffi::gtk_widget_get_type());
        glib::gobject_ffi::g_signal_add_emission_hook(realize, 0, Some(realized), std::ptr::null_mut(), None);
    }
}

/// Gives `popup`, when a view's offscreen window is its parent, the class of the views' popups (`POPUP_CLASS`), and
/// takes it away from any other popup; makes its GDK window transient for the view's anchor, and unless it is a
/// tooltip, hands it the pointer GPUI may hold (`Anchor::release_gpui_pointer`).
fn anchor_popup(popup: &gtk::Window) {
    let view = popup.transient_for().and_then(|parent| live_views().into_iter().find(|view| view.window.upcast_ref::<gtk::Window>() == &parent));
    let Some(view) = view else {
        // GTK keeps one tooltip window per display for every widget (gtktooltip.c `gtk_tooltip_set_last_window` makes
        // it transient for the hovered widget's toplevel, or for none): after a view's tooltip, another window's (the
        // Web Inspector's) would keep the views' style.
        popup.style_context().remove_class(POPUP_CLASS);
        return;
    };
    // Styled after the workbench's theme (`set_popup_theme`), on X11 and Wayland alike; GTK reads the class before it
    // first draws the popup, set when its parent is (the tooltip window, shared by every widget) or when it is realized.
    popup.style_context().add_class(POPUP_CLASS);
    let Some(window) = popup.window() else { return };
    {
        let state = view.state.borrow();
        let Some(anchor) = &state.anchor else { return };
        window.set_transient_for(anchor.window.upcast_ref::<gdk::Window>());
        // A tooltip takes no grab; a list or a menu does, right after (`release_gpui_pointer`).
        if popup.type_hint() == gdk::WindowTypeHint::Tooltip {
            return;
        }
        anchor.release_gpui_pointer();
    }
    // GPUI never sees the release of the button that opened the popup, which the popup's grab takes: the press ends
    // here, or every later move anywhere in the window would reach the view as a drag, and the next release elsewhere
    // as this button's.
    view.state.borrow_mut().pressed = false;
}

/// Keeps a page's selection when the compositor refuses it the PRIMARY selection. WebKitGTK puts every selection a page
/// makes on PRIMARY and collapses it once GTK reports PRIMARY lost. On GDK's Wayland connection, which never has the
/// keyboard, Mutter and Muffin cancel each such claim, so a drag over text selected nothing (rscode#1332). Chromium keeps
/// a page's selection whoever owns PRIMARY, so GTK is never told of the loss.
fn keep_selections_without_primary() {
    unsafe extern "C" fn handle(event: *mut gdk::ffi::GdkEvent, _: glib::ffi::gpointer) {
        // SAFETY: GDK hands its handler a live event of its own; `selection` is the union member of a selection event.
        unsafe {
            if (*event).any.type_ == gdk::ffi::GDK_SELECTION_CLEAR && (*event).selection.selection == gdk::SELECTION_PRIMARY.to_glib_none().0 {
                return;
            }
            gtk::ffi::gtk_main_do_event(event);
        }
    }
    // SAFETY: GTK is initialized on this thread; the handler takes no data, and GDK calls it on this thread only.
    unsafe { gdk::ffi::gdk_event_handler_set(Some(handle), std::ptr::null_mut(), None) };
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
        if !wait_for_gtk().await {
            return;
        }
        let mut pump = pump::Pump::new(Duration::from_millis(8));
        loop {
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
        if !view.window.is_visible() {
            continue;
        }
        // A cursor change alone damages no pixels. Repaint just the view that registered the hitboxes.
        if let Some(cursor) = view.pending_cursor.take() {
            let mut state = view.state.borrow_mut();
            if std::mem::replace(&mut state.cursor, cursor) != cursor && let Some(id) = state.painted_in {
                cx.notify(id);
            }
        }
        let handle = {
            let state = view.state.borrow();
            state.window.filter(|_| state.can_upload())
        };
        if let Some(handle) = handle {
            let _ = handle.update(cx, |_, window, cx| view.upload(window, cx));
        }
        // A button report or its timeout can free a slide without any damage. Only `show` may send the
        // script, as the listeners and popup anchor must use its origin from then on.
        let state = view.state.borrow();
        if let Some(id) = state.painted_in
            && state.slide.as_ref().is_some_and(|slide| slide.ready(state.pressed))
        {
            cx.notify(id);
        }
    }
}

/// WebKit uses named GDK cursors, all of type GDK_CURSOR_IS_PIXMAP. Both GTK 3 backends cache
/// them by name on the display, so compare the objects only when WebKit changes the cursor.
fn web_cursor(target: &gdk::Window) -> CursorStyle {
    use CursorStyle::*;

    let Some(cursor) = target.cursor() else { return Arrow };
    let display = target.display();
    for (name, style) in [
        ("default", Arrow),
        ("text", IBeam),
        ("pointer", PointingHand),
        ("crosshair", Crosshair),
        ("grab", OpenHand),
        ("grabbing", ClosedHand),
        ("not-allowed", OperationNotAllowed),
        ("no-drop", OperationNotAllowed),
        ("ew-resize", ResizeLeftRight),
        ("ns-resize", ResizeUpDown),
        ("col-resize", ResizeColumn),
        ("row-resize", ResizeRow),
        ("w-resize", ResizeLeft),
        ("e-resize", ResizeRight),
        ("n-resize", ResizeUp),
        ("s-resize", ResizeDown),
        ("nwse-resize", ResizeUpLeftDownRight),
        ("nesw-resize", ResizeUpRightDownLeft),
        ("nw-resize", ResizeUpLeftDownRight),
        ("se-resize", ResizeUpLeftDownRight),
        ("ne-resize", ResizeUpRightDownLeft),
        ("sw-resize", ResizeUpRightDownLeft),
        ("vertical-text", IBeamCursorForVerticalLayout),
        ("alias", DragLink),
        ("copy", DragCopy),
        ("context-menu", ContextualMenu),
    ] {
        if gdk::Cursor::from_name(&display, name).as_ref() == Some(&cursor) {
            return style;
        }
    }
    Arrow
}

/// A WebKitGTK view in a GTK offscreen window, and the texture GPUI draws it from.
pub struct Offscreen {
    web: webkit2gtk::WebView,
    window: gtk::OffscreenWindow,
    state: RefCell<OffscreenState>,
    pending_cursor: Cell<Option<CursorStyle>>,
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
    /// The part of the view the texture holds, in device pixels from the view's origin.
    shown: Bounds<DevicePixels>,
    texture: Option<(DynamicTexture, gpui::Size<DevicePixels>)>,
    /// What GTK painted since the last upload, in device pixels from the view's origin.
    damage: Option<Bounds<DevicePixels>>,
    upload_failures: u8,
    retry_after_paint: bool,
    cursor: CursorStyle,
    keyboard: bool,
    /// Claims by other pages in this window, including while a GPUI menu has the keyboard.
    keyboard_generation: u64,
    /// The view was sent Control's press and not its release (`send_control`).
    control: bool,
    hovered: bool,
    pressed: bool,
    /// The scale of the touchpad pinch going on (`pinch`): it outlives a frame's listeners.
    pinch_scale: Option<f32>,
    /// The wheel delta of its last update, for the view the pinch is over.
    pinch_wheel: Option<f64>,
    /// The part of the page a `ClipView`'s view shows; `None` for a view that is always as large as its page.
    slide: Option<slide::Slide>,
    /// Where the view sits in GPUI's X window, for GTK's popups; `None` off X11.
    anchor: Option<Anchor>,
    /// The view's origin on the screen, in GDK pixels, for the root coordinates of its pointer events
    /// (`set_root_coords`), and the place it was read for (`read_root_origin`); `None` without an anchor.
    root_origin: Option<(RootPlace, (f64, f64))>,
}

/// Where a view sits for X: GPUI's window origin (it changes when the window moves), GPUI's X window and the anchor's
/// position in it.
type RootPlace = (gpui::Point<Pixels>, xlib::Window, (i32, i32));

/// The offscreen window's embedder: an unmapped 1x1 X window, a child of GPUI's X window at the view's origin.
///
/// GTK places every popup it opens from the view (the `title` tooltip, a `<select>` list, the context menu, a
/// `<datalist>`'s suggestions, the input method's candidates) from the root coordinates and the pointer of the view's
/// toplevel. An offscreen toplevel without an embedder has neither: its root coordinates are its own and its pointer is
/// (0, 0) (gdkoffscreenwindow.c `get_root_coords`, `get_device_state`), so those popups opened at the screen's top
/// left. Through the embedder both come from X. The embedder sits where the view's origin is, so offscreen and embedder
/// coordinates are the same (`to-embedder` and `from-embedder` are the identity): gtktooltip.c `gtk_tooltip_position`
/// reads the pointer from the effective toplevel, the embedder, and places the tooltip from the offscreen window, and
/// an embedder with its own origin would shift every tooltip by the view's offset in the window. GDK takes the anchor as
/// a toplevel (`foreign_new_for_display` parents a window it does not know, GPUI's, to the root window), so the effective
/// toplevel stops at it. Unmapped, it takes no input and draws nothing.
struct Anchor {
    /// GPUI's X window, its parent.
    parent: xlib::Window,
    /// GPUI's XCB connection, which holds the pointer while a button pressed in GPUI's window is down.
    gpui_connection: std::ptr::NonNull<std::ffi::c_void>,
    window: gdkx11::X11Window,
    /// Its position in GPUI's window, in X pixels.
    position: (i32, i32),
}

impl OffscreenState {
    /// Fresh damage, a remap or a resize resumes uploads, including any pixels the renderer refused.
    fn damaged(&mut self, painted: Bounds<DevicePixels>) {
        self.damage = Some(self.damage.map_or(painted, |damage| damage.union(&painted)));
        self.upload_failures = 0;
        self.retry_after_paint = false;
    }

    fn can_upload(&self) -> bool {
        self.damage.is_some() && !self.retry_after_paint && self.upload_failures <= Self::UPLOAD_RETRIES
    }

    /// A frame lets the renderer drain its staged uploads. Stop asking for frames and reading back the same
    /// surface if the failure persists, e.g. a texture larger than the GPU accepts.
    const UPLOAD_RETRIES: u8 = 2;

    fn retry_upload(&mut self, region: Bounds<DevicePixels>) -> bool {
        self.damage = Some(region);
        self.upload_failures += 1;
        self.retry_after_paint = self.upload_failures <= Self::UPLOAD_RETRIES;
        self.retry_after_paint
    }

    /// A sibling's claim supersedes a delayed menu edit even if this view already
    /// gave the keyboard to GPUI. Only the current owner needs a blur event.
    fn another_view_took_keyboard(&mut self, taker: &OffscreenState) -> bool {
        if self.window.is_none() || self.window != taker.window {
            return false;
        }
        self.keyboard_generation = self.keyboard_generation.wrapping_add(1);
        self.keyboard
    }

    fn can_resume_menu(&self, window: AnyWindowHandle, generation: u64) -> bool {
        self.window == Some(window) && self.keyboard_generation == generation
    }

    /// Follows a pinch update to its wheel delta: GPUI gives the change of the gesture's scale, which starts at 1.
    fn pinch(&mut self, phase: TouchPhase, delta: f32) {
        if phase == TouchPhase::Started {
            self.pinch_scale = None;
        }
        let scale = self.pinch_scale.unwrap_or(1.);
        self.pinch_wheel = self.size.and_then(|(_, height)| pinch_wheel_delta(scale, delta, height));
        if self.pinch_wheel.is_some() {
            self.pinch_scale = Some(scale + delta);
        }
    }
}

impl Drop for Offscreen {
    fn drop(&mut self) {
        if let Some((texture, _)) = self.state.get_mut().texture.take() {
            texture.remove();
        }
        if let Some(anchor) = self.state.get_mut().anchor.take() {
            self.set_embedder(None);
            anchor.destroy();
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

impl Anchor {
    /// A new anchor in `parent` at `position`; `None` if X refused it (GPUI's window was gone).
    fn new(display: &gdkx11::X11Display, parent: xlib::Window, gpui_connection: std::ptr::NonNull<std::ffi::c_void>, position: (i32, i32)) -> Option<Self> {
        // SAFETY: the display's own Xlib connection, a window id from GPUI's live X window; X errors are trapped, and the
        // trap's pop syncs before the new id is wrapped.
        unsafe {
            let xdisplay = gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0);
            display.error_trap_push();
            // Depth, visual and border from the parent (0, null): an InputOutput window, so GDK may make surfaces
            // similar to it (the offscreen window's surface is made similar to its embedder).
            let window = xlib::XCreateWindow(xdisplay, parent, position.0, position.1, 1, 1, 0, 0, xlib::InputOutput as u32, std::ptr::null_mut(), 0, std::ptr::null_mut());
            // GDK learns of its end, with GPUI's window, through DestroyNotify, and stops using it.
            xlib::XSelectInput(xdisplay, window, xlib::StructureNotifyMask);
            if display.error_trap_pop() != 0 || window == 0 {
                return None;
            }
            Some(Anchor { parent, gpui_connection, window: gdkx11::X11Window::foreign_new_for_display(display, window), position })
        }
    }

    fn move_to(&mut self, position: (i32, i32)) {
        if self.position == position {
            return;
        }
        self.position = position;
        let Ok(display) = self.window.upcast_ref::<gdk::Window>().display().downcast::<gdkx11::X11Display>() else { return };
        // SAFETY: the anchor's own X window on the display's connection; an error (the window is gone) is trapped.
        unsafe {
            display.error_trap_push();
            xlib::XMoveWindow(gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0), self.window.xid(), position.0, position.1);
            display.error_trap_pop_ignored();
        }
    }

    /// Ends GPUI's hold on the pointer, so a popup of the view can take it.
    ///
    /// A press in GPUI's window grabs the pointer for GPUI's X client until the button is released (X's implicit grab),
    /// and GTK's grab from its own connection fails meanwhile (AlreadyGrabbed). WebKit opens a `<select>` list while
    /// handling the press, and when `gdk_seat_grab` fails GDK hides the list it had just shown (WebPopupMenuProxyGtk.cpp
    /// `showPopupMenu`), so the list never opened. GPUI gives the pointer away the same way before the window manager
    /// moves its window (`send_moveresize`). GPUI then misses that button's release; it reads the held buttons of each
    /// move from X's state, so its next move carries none.
    fn release_gpui_pointer(&self) {
        // SAFETY: GPUI's own XCB connection, open as long as its X client, which is the process's; the wrapper made here
        // does not close it.
        let connection = unsafe { x11rb::xcb_ffi::XCBConnection::from_raw_xcb_connection(self.gpui_connection.as_ptr(), false) };
        let released = connection.map_err(|error| error.to_string()).and_then(|connection| {
            let cookie = x11rb::protocol::xproto::ConnectionExt::ungrab_pointer(&connection, x11rb::CURRENT_TIME).map_err(|error| error.to_string())?;
            cookie.check().map_err(|error| error.to_string())
        });
        if let Err(error) = released {
            eprintln!("[webview] X11 UngrabPointer for a webview popup: {error}");
        }
    }

    /// Destroys the X window; `gdk_window_destroy` would only unmap a foreign window and ask it to close.
    fn destroy(self) {
        let Ok(display) = self.window.upcast_ref::<gdk::Window>().display().downcast::<gdkx11::X11Display>() else { return };
        // SAFETY: as in `move_to`.
        unsafe {
            display.error_trap_push();
            xlib::XDestroyWindow(gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0), self.window.xid());
            display.error_trap_pop_ignored();
        }
    }
}

/// The anchor's position for a view whose frame starts at `origin` (GPUI pixels) in a window of `scale`: X pixels, rounded
/// as `show` rounds the shown part. The offscreen window's coordinates are GTK pixels, GPUI's times the zoom, and X's
/// are GTK's times GTK's scale, so from the anchor's origin they are the same: both are GPUI's times GPUI's scale.
fn anchor_position(origin: gpui::Point<Pixels>, scale: f32) -> (i32, i32) {
    let device = |pixels: Pixels| (f32::from(pixels) * scale).round() as i32;
    (device(origin.x), device(origin.y))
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
        let view = Rc::new(Offscreen { web, window, state: RefCell::new(OffscreenState { zoom: 1., ..Default::default() }), pending_cursor: Cell::default(), order: RefCell::default(), committed, document_generation });
        view.follow_press_reports();
        let weak = Rc::downgrade(&view);
        view.web.connect_load_changed(move |_, event| {
            if event == webkit2gtk::LoadEvent::Finished
                && let Some(view) = weak.upgrade()
                && let Some(slide) = view.state.borrow_mut().slide.as_mut()
            {
                slide.loaded();
            }
        });
        let weak = Rc::downgrade(&view);
        view.window.connect_damage_event(move |window, event| {
            let Some(view) = weak.upgrade() else { return false };
            let scale = window.scale_factor();
            let area = event.area();
            let painted = Bounds::new(point(DevicePixels(area.x() * scale), DevicePixels(area.y() * scale)), size(DevicePixels(area.width() * scale), DevicePixels(area.height() * scale)));
            view.state.borrow_mut().damaged(painted);
            false
        });
        view.window.show_all();
        // Upstream's webviewElement.ts iframe owns the cursor. Here GPUI owns the visible window.
        if let Some(target) = view.web.window() {
            let weak = Rc::downgrade(&view);
            target.connect_cursor_notify(move |target| {
                if let Some(view) = weak.upgrade() {
                    view.pending_cursor.set(Some(web_cursor(target)));
                }
            });
        }
        // The anchor sits at the view's origin, so offscreen and embedder coordinates are the same.
        if let Some(offscreen) = view.window.window() {
            for signal in ["to-embedder", "from-embedder"] {
                offscreen.connect_local(signal, false, |values| {
                    let (Ok(x), Ok(y)) = (values[1].get::<f64>(), values[2].get::<f64>()) else { return None };
                    // SAFETY: the signal's last two arguments are the `gdouble *` it reads the answer from.
                    unsafe {
                        *(glib::gobject_ffi::g_value_get_pointer(values[3].to_glib_none().0) as *mut f64) = x;
                        *(glib::gobject_ffi::g_value_get_pointer(values[4].to_glib_none().0) as *mut f64) = y;
                    }
                    None
                });
            }
        }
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
        // A hidden view can miss the release of a button and the start of the next pinch.
        {
            let mut state = self.state.borrow_mut();
            state.pressed = false;
            state.pinch_scale = None;
        }
        if self.window.is_visible() {
            self.window.hide();
            pump::nudge_pump();
        }
    }

    /// Lays the page out in `frame` and shows its part inside `clip`, all in GPUI window coordinates; the pointer reaches
    /// the view over `hit_rects` only, never over `hole`, which the view also leaves undrawn. The view is as large as
    /// the page, or with `slides` as the part of it a `Slide` holds.
    fn show(self: &Rc<Self>, window: &mut Window, page: Bounds<Pixels>, clip: Bounds<Pixels>, slides: bool, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, cx: &mut App) {
        // A view `hide` unmapped is mapped again: WebKit paints it anew, into `damage`.
        let remapped = !self.window.is_visible();
        if remapped {
            self.window.show();
            pump::nudge_pump();
        }
        let scale = window.scale_factor();
        let zoom = f64::from(scale) / f64::from(self.window.scale_factor());
        let gtk_size = |pixels: Pixels| ((f64::from(f32::from(pixels)) * zoom).round() as i32).max(1);
        // The part of the page the view paints, which `frame` is from here on, and the view's height with its mark.
        let (frame, view_height) = if slides {
            let mut state = self.state.borrow_mut();
            let slide = state.slide.get_or_insert_default();
            slide.follow(f32::from(clip.origin.y - page.origin.y), f32::from(clip.size.height), f32::from(page.size.height));
            let origin = page.origin + point(px(0.), px(slide.painted_top()));
            (Bounds::new(origin, size(page.size.width, px(slide.height))), px(slide.height + slide::MARK_HEIGHT))
        } else {
            (page, page.size.height)
        };
        self.send_slide();
        // Where the view's own (0, 0) lies for the events sent from here on, and for the popups they open.
        let told_top = self.state.borrow().slide.as_ref().filter(|_| slides).map_or(0., slide::Slide::told_top);
        let input_origin = page.origin + point(px(0.), px(told_top));
        // The offscreen surface must hold both samples even when the visible notebook is narrower.
        let width = if slides { frame.size.width.max(px(2. * slide::MARK_WIDTH)) } else { frame.size.width };
        let (width, height) = (gtk_size(width), gtk_size(view_height));
        let resized = resize_to(&mut self.state.borrow_mut().size, (width, height));
        if resized {
            pump::nudge_pump();
            self.web.set_size_request(width, height);
            self.window.resize(width, height);
        }
        let device = |pixels: Pixels| DevicePixels((f32::from(pixels) * scale).round() as i32);
        self.anchor(window, anchor_position(input_origin, scale));
        let visible = clip.intersect(&frame);
        // A sliding view's texture holds all of it, so scrolling inside it draws the same pixels elsewhere.
        let held = if slides { frame } else { visible };
        let shown = Bounds::new(point(device(held.origin.x - frame.origin.x), device(held.origin.y - frame.origin.y)), size(device(held.size.width), device(held.size.height)));
        let placed_with_keyboard = {
            let mut state = self.state.borrow_mut();
            let handle = Some(Window::window_handle(window));
            let moved = std::mem::replace(&mut state.window, handle) != handle;
            if state.zoom != zoom {
                state.zoom = zoom;
                self.web.set_zoom_level(zoom);
                pump::nudge_pump();
            }
            if remapped || resized || state.shown != shown {
                state.shown = shown;
                state.damaged(shown);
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
                let mut state = view.state.borrow_mut();
                state.painted_in = Some(window.current_view());
                if std::mem::take(&mut state.retry_after_paint) {
                    pump::nudge_pump();
                }
                for hitbox in &hitboxes {
                    window.set_cursor_style(state.cursor, hitbox);
                }
                drop(state);
                if let Some((texture, held)) = view.state.borrow().texture {
                    // A pending resize still draws the previous texture at its own size.
                    let shown = view.state.borrow().shown;
                    let logical = |pixels: DevicePixels| px(pixels.0 as f32 / scale);
                    let bounds = Bounds::new(frame.origin + point(logical(shown.origin.x), logical(shown.origin.y)), size(logical(held.width), logical(held.height)));
                    for piece in &painted {
                        window.with_content_mask(Some(ContentMask { bounds: *piece }), |window| {
                            let _ = window.paint_dynamic_texture(bounds, texture);
                        });
                    }
                }
                view.listen(window, input_origin, Rc::new(hitboxes));
            },
        )
        .w(clip.size.width)
        .h(clip.size.height)
        .into_any_element();
        // A deferred element is drawn laid out, as `gpui::deferred` lays out its child before deferring it.
        element.layout_as_root(clip.size.into(), window, cx);
        window.defer_draw(element, clip.origin, 1, None);
    }

    /// Keeps the view's anchor in its GPUI window at `position`, a new one when the view moved to another window.
    fn anchor(&self, window: &Window, position: (i32, i32)) {
        let Some(parent) = gpui_x_window(window) else { return };
        let mut state = self.state.borrow_mut();
        if let Some(anchor) = state.anchor.as_mut().filter(|anchor| anchor.parent == parent && !anchor.window.upcast_ref::<gdk::Window>().is_destroyed()) {
            anchor.move_to(position);
        } else {
            let display = gdk::Display::default().and_then(|display| display.downcast::<gdkx11::X11Display>().ok());
            let anchor = display.zip(gpui_x_connection(window)).and_then(|(display, connection)| Anchor::new(&display, parent, connection, position));
            // The new embedder goes in before the old one's X window goes away.
            self.set_embedder(anchor.as_ref());
            if let Some(old) = std::mem::replace(&mut state.anchor, anchor) {
                old.destroy();
            }
        }
        drop(state);
        self.read_root_origin((window.bounds().origin, parent, position));
    }

    /// Keeps the view's origin on the screen for a new `place`. Through the anchor GDK answers it with a round trip to X
    /// (`XTranslateCoordinates`), made here for a new window or window origin rather than for every pointer event
    /// (`set_root_coords`). A view that only moved in its window, as a notebook's does on every frame of a scroll, shifts
    /// the origin it has. A move of GPUI's window reaches the events from the next frame on.
    fn read_root_origin(&self, place: RootPlace) {
        let mut state = self.state.borrow_mut();
        if state.anchor.is_none() {
            state.root_origin = None;
        } else if let Some((read, (x, y))) = &mut state.root_origin
            && (read.0, read.1) == (place.0, place.1)
        {
            let scale = f64::from(self.window.scale_factor());
            *x += f64::from(place.2.0 - read.2.0) / scale;
            *y += f64::from(place.2.1 - read.2.1) / scale;
            *read = place;
        } else {
            let origin = self.web.window().map(|view| view.root_coords(0, 0));
            state.root_origin = origin.map(|(x, y)| (place, (f64::from(x), f64::from(y))));
        }
    }

    /// Makes `anchor` the offscreen window's embedder, or leaves it without one.
    fn set_embedder(&self, anchor: Option<&Anchor>) {
        let Some(offscreen) = self.window.window() else { return };
        let embedder = anchor.map(|anchor| anchor.window.upcast_ref::<gdk::Window>());
        // SAFETY: GDK takes a NULL embedder as none (gdkoffscreenwindow.c), and refs the one it keeps.
        unsafe { gdk::ffi::gdk_offscreen_window_set_embedder(offscreen.to_glib_none().0, embedder.to_glib_none().0) };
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
                view.sync_control(event.modifiers);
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
        // Chromium hands a page a touchpad pinch as Ctrl+wheel events (touchpad_pinch_event_queue.cc), which PDF.js
        // zooms by (`isPinchToZoom`); WebKitGTK would zoom the whole page instead.
        let (view, tracked) = (self.clone(), self.clone());
        on_pinch(
            window,
            hitboxes.clone(),
            move |event| tracked.state.borrow_mut().pinch(event.phase, event.delta),
            move |event| {
                let Some(y) = view.state.borrow_mut().pinch_wheel.take() else { return };
                view.sync_control(event.modifiers);
                view.send_scroll(event.position - origin, 0., y, None, gpui::Modifiers { control: true, ..event.modifiers });
            },
        );
        let (view, boxes) = (self.clone(), hitboxes);
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !over(&boxes, window) {
                return;
            }
            cx.stop_propagation();
            let (x, y) = gdk_scroll_delta(event.delta);
            // GPUI supplies momentum itself for touchscreen pans. Only a touchpad needs WebKit to start it.
            let touchpad = (event.source == gpui::ScrollSource::Pointer && event.delta.precise()).then_some(event.touch_phase);
            view.sync_control(event.modifiers);
            view.send_scroll(event.position - origin, x, y, touchpad, event.modifiers);
        });
    }

    /// Copies what GTK painted inside the shown part into the texture.
    fn upload(&self, window: &mut Window, cx: &mut App) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let Some(mut damage) = state.damage.take() else { return };
        let shown = state.shown;
        if shown.is_empty() {
            return;
        }
        let painted_in = state.painted_in;
        let redraw = |window: &mut Window, cx: &mut App| match painted_in {
            Some(view) => cx.notify(view),
            None => window.refresh(),
        };
        // The top of the part of the page GTK's pixels show.
        let mut part = None;
        let mut changed = false;
        if state.slide.is_some() {
            let Some(painted) = self.read_mark(state.zoom, state.size.map_or(0, |(_, height)| height)) else {
                // A failed read says nothing about the page. Keep the pixels pending without resending the script.
                if state.retry_upload(damage) {
                    redraw(window, cx);
                }
                return;
            };
            let slide = state.slide.as_mut().expect("checked above");
            let Some((top, all_new)) = slide.painted(painted) else { return };
            part = Some(top);
            // Another part than the texture's: all of it goes, and to another place.
            if all_new {
                damage = shown;
                changed = true;
            }
        }
        let rebuild = state.texture.is_none_or(|(_, size)| size != shown.size);
        let region = if rebuild { shown } else { damage.intersect(&shown) };
        if region.is_empty() {
            return;
        }
        let uploaded = PIXELS.with_borrow_mut(|pixels| {
            let stride = self.read(region, pixels)?;
            if rebuild {
                let texture = window.create_dynamic_texture(shown.size, pixels, stride).ok()?;
                if let Some((old, _)) = state.texture.replace((texture, shown.size)) {
                    window.remove_dynamic_texture(old);
                }
            } else {
                let (texture, _) = state.texture.expect("not rebuilt");
                let at = Bounds::new(point(region.origin.x - shown.origin.x, region.origin.y - shown.origin.y), region.size);
                window.update_dynamic_texture(texture, at, pixels, stride).ok()?;
            }
            Some(())
        });
        if uploaded.is_none() {
            if state.retry_upload(region) {
                redraw(window, cx);
            }
            return;
        }
        if let Some((slide, top)) = state.slide.as_mut().zip(part) {
            slide.uploaded(top);
        }
        if rebuild || changed {
            redraw(window, cx);
        }
    }

    /// Has the page show the part its `Slide` asks for, unless it was told already.
    fn send_slide(&self) {
        let script = {
            let mut state = self.state.borrow_mut();
            let pressed = state.pressed;
            state.slide.as_mut().and_then(|slide| slide.script(pressed))
        };
        if let Some(script) = script {
            self.web.evaluate_javascript(&script, None, None, None::<&gio::Cancellable>, |_| {});
            pump::nudge_pump();
        }
    }

    /// The colors of the two halves of a sliding view's mark, at the bottom left of what GTK painted.
    fn read_mark(&self, zoom: f64, height: i32) -> Option<[u32; 2]> {
        let scale = zoom * f64::from(self.window.scale_factor());
        let bottom = height * self.window.scale_factor();
        let device = |css: f32| (f64::from(css) * scale) as i32;
        let mut pixel = Vec::new();
        let mut sample = |half| {
            let at = Bounds::new(point(DevicePixels(device(slide::MARK_WIDTH * half)), DevicePixels(bottom - 1 - device(slide::MARK_HEIGHT * 0.5))), size(DevicePixels(1), DevicePixels(1)));
            self.read(at, &mut pixel)?;
            let &[blue, green, red, alpha] = pixel.as_slice() else { return None };
            Some(if alpha == 255 { u32::from_le_bytes([blue, green, red, 0]) } else { u32::MAX })
        };
        Some([sample(0.5)?, sample(1.5)?])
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

    pub(crate) fn keyboard_generation(&self) -> u64 {
        self.state.borrow().keyboard_generation
    }

    /// The menu's own release leaves the generation unchanged. An empty keyboard
    /// after a different page opened and dismissed a menu cannot revive this edit.
    pub(crate) fn can_resume_menu(&self, window: &Window, generation: u64) -> bool {
        self.state.borrow().can_resume_menu(window.window_handle(), generation) && self.window.is_visible()
            && keyboard_view(window).is_none_or(|view| std::ptr::eq(&*view, self))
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
            if !std::ptr::eq(&*view, self) && view.state.borrow_mut().another_view_took_keyboard(&self.state.borrow()) {
                view.release_keyboard();
            }
        }
    }

    fn release_keyboard(self: &Rc<Self>) {
        // Keys typed for the page before it gave the keyboard up are still its own.
        self.release_held_keys();
        if self.state.borrow().keyboard {
            self.send_control(false);
        }
        if std::mem::replace(&mut self.state.borrow_mut().keyboard, false) {
            self.send_focus(false);
        }
    }

    /// Presses or releases Control in the view with the keyboard, as the keyboard does upstream: Chromium hands a page
    /// Control's own `keydown` and `keyup`, which PDF.js watches to tell a Ctrl+wheel (a zoom step) from a pinch
    /// (`_isCtrlKeyDown`, rscode#1218). GPUI reports a lone modifier as a modifiers change, which reaches no element
    /// while the page has the keyboard (GPUI's focus is blurred), so the pointer events over the view, which carry the
    /// modifiers, bring Control's state with them, before the view gets them.
    fn sync_control(&self, modifiers: gpui::Modifiers) {
        if self.state.borrow().keyboard {
            self.send_control(modifiers.control);
        }
    }

    fn send_control(&self, down: bool) {
        if std::mem::replace(&mut self.state.borrow_mut().control, down) == down {
            return;
        }
        let Some(target) = self.web.window() else { return };
        let Some(keyval) = keyval_from_name("Control_L") else { return };
        let keymap = gdk::Keymap::for_display(&target.display());
        let keycode = keymap.and_then(|keymap| keymap.entries_for_keyval(keyval).first().map(|key| key.keycode())).unwrap_or(0);
        // GDK's state is the modifiers before the event: none for the press, Control for the release.
        let (kind, state) = if down { (gdk::ffi::GDK_KEY_PRESS, 0) } else { (gdk::ffi::GDK_KEY_RELEASE, gdk::ffi::GDK_CONTROL_MASK) };
        // SAFETY: a new key event, filled through its union member; it owns the window reference.
        unsafe {
            let event = gdk::ffi::gdk_event_new(kind);
            let key = &mut (*event).key;
            (key.window, key.send_event, key.keyval, key.hardware_keycode, key.state, key.is_modifier) = (target.to_glib_full(), 1, keyval, keycode as u16, state, 1);
            dispatch(event, true);
        }
    }

    fn send_pointer(&self, pointer: GdkPointer, position: gpui::Point<Pixels>) {
        let GdkPointer { kind, button, state } = pointer;
        let Some(target) = self.web.window() else { return };
        if matches!(kind, gdk::ffi::GDK_BUTTON_PRESS | gdk::ffi::GDK_BUTTON_RELEASE)
            && let Some(slide) = self.state.borrow_mut().slide.as_mut()
        {
            slide.button_sent(kind == gdk::ffi::GDK_BUTTON_PRESS, Instant::now());
        }
        let zoom = self.state.borrow().zoom;
        let (x, y) = (f64::from(f32::from(position.x)) * zoom, f64::from(f32::from(position.y)) * zoom);
        // SAFETY: a new event of `kind`, whose union member matches it; the event owns the window reference it is
        // given and frees it with the event.
        unsafe {
            let event = gdk::ffi::gdk_event_new(kind);
            match kind {
                gdk::ffi::GDK_MOTION_NOTIFY => {
                    let motion = &mut (*event).motion;
                    (motion.window, motion.send_event, motion.x, motion.y, motion.state) = (target.to_glib_full(), 1, x, y, state);
                }
                gdk::ffi::GDK_LEAVE_NOTIFY => {
                    let crossing = &mut (*event).crossing;
                    (crossing.window, crossing.send_event, crossing.x, crossing.y) = (target.to_glib_full(), 1, x, y);
                }
                _ => {
                    let press = &mut (*event).button;
                    (press.window, press.send_event, press.x, press.y, press.button, press.state) = (target.to_glib_full(), 1, x, y, button, state);
                }
            }
            dispatch(event, false);
        }
    }

    fn send_scroll(&self, position: gpui::Point<Pixels>, delta_x: f64, delta_y: f64, touchpad: Option<TouchPhase>, modifiers: gpui::Modifiers) {
        let Some(target) = self.web.window() else { return };
        let zoom = self.state.borrow().zoom;
        let (x, y) = (f64::from(f32::from(position.x)) * zoom, f64::from(f32::from(position.y)) * zoom);
        // SAFETY: a new scroll event owns the window reference. GDK takes its own reference to the source device.
        unsafe {
            let event = gdk::ffi::gdk_event_new(gdk::ffi::GDK_SCROLL);
            let scroll = &mut (*event).scroll;
            (scroll.window, scroll.send_event, scroll.x, scroll.y, scroll.state) = (target.to_glib_full(), 1, x, y, gdk_state(modifiers));
            (scroll.direction, scroll.delta_x, scroll.delta_y) = (gdk::ffi::GDK_SCROLL_SMOOTH, delta_x, delta_y);
            // WebKitGTK's webkitWebViewBaseScrollEvent needs both a precise source and the final
            // zero-delta stop to let WebCore compute the glide from the recent scroll events.
            if let Some(phase) = touchpad {
                scroll.is_stop = u32::from(phase == TouchPhase::Ended);
                TOUCHPAD.with(|source| {
                    if let Some(device) = source {
                        gdk::ffi::gdk_event_set_source_device(event, device.to_glib_none().0);
                    }
                });
            }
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
        content.connect_script_message_received(Some(press_order::PRESS_HANDLER), move |_, result| {
            let Some(view) = view.upgrade() else { return };
            let Some(event) = result.js_value().map(|value| value.to_string()) else { return };
            let down = match event.as_str() {
                "mousedown" => true,
                "mouseup" => false,
                _ => return,
            };
            if let Some(slide) = view.state.borrow_mut().slide.as_mut() {
                slide.button_reported(down);
            }
            if down {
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
        for kind in [gdk::ffi::GDK_KEY_PRESS, gdk::ffi::GDK_KEY_RELEASE] {
            // SAFETY: a new key event, filled through its union member; it owns the window reference.
            unsafe {
                let event = gdk::ffi::gdk_event_new(kind);
                let key = &mut (*event).key;
                (key.window, key.send_event, key.keyval, key.hardware_keycode, key.state) = (target.to_glib_full(), 1, keyval, keycode as u16, gdk_state(keystroke.modifiers));
                dispatch(event, true);
            }
        }
        true
    }
}

/// Gives a synthesized pointer event the root coordinates X gives a real one (`x_root`, WebKit's `globalPosition`, a
/// page's `screenX`): its window's origin on the screen plus its coordinates in that window. A view with an anchor
/// keeps that origin (`read_root_origin`): GDK would answer it through the anchor with a round trip to X per event.
/// Without one GDK answers it from the offscreen window alone.
///
/// # Safety
/// `event` is a live event, its window set.
unsafe fn set_root_coords(event: *mut gdk::ffi::GdkEvent) {
    // SAFETY: the caller's live event; each union member is written only for its own event types.
    unsafe {
        let (mut x, mut y) = (0., 0.);
        let window = (*event).any.window;
        if window.is_null() || gdk::ffi::gdk_event_get_coords(event, &mut x, &mut y) == glib::ffi::GFALSE {
            return;
        }
        let view = live_views().into_iter().find(|view| view.web.window().is_some_and(|view_window| view_window.as_ptr() == window));
        let (origin_x, origin_y) = match view.and_then(|view| view.state.borrow().root_origin) {
            Some((_, origin)) => origin,
            None => {
                let (mut origin_x, mut origin_y) = (0, 0);
                gdk::ffi::gdk_window_get_root_coords(window, 0, 0, &mut origin_x, &mut origin_y);
                (f64::from(origin_x), f64::from(origin_y))
            }
        };
        let root = (x + origin_x, y + origin_y);
        match (*event).any.type_ {
            gdk::ffi::GDK_MOTION_NOTIFY => ((*event).motion.x_root, (*event).motion.y_root) = root,
            gdk::ffi::GDK_BUTTON_PRESS | gdk::ffi::GDK_DOUBLE_BUTTON_PRESS | gdk::ffi::GDK_TRIPLE_BUTTON_PRESS | gdk::ffi::GDK_BUTTON_RELEASE => ((*event).button.x_root, (*event).button.y_root) = root,
            gdk::ffi::GDK_ENTER_NOTIFY | gdk::ffi::GDK_LEAVE_NOTIFY => ((*event).crossing.x_root, (*event).crossing.y_root) = root,
            gdk::ffi::GDK_SCROLL => ((*event).scroll.x_root, (*event).scroll.y_root) = root,
            _ => {}
        }
    }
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
        if !keyboard {
            set_root_coords(event);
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
    // GPUI names the keypad's operators by their keysym less `kp_` (platform.rs `keystroke_from_xkb`): their own key
    // values, which type the same character and give the page the keypad's `code` and `keyCode` (PDF.js zooms on
    // Ctrl and the keypad's +, rscode#1218).
    let keypad = match keystroke.key.as_str() {
        "add" => Some("KP_Add"),
        "subtract" => Some("KP_Subtract"),
        "multiply" => Some("KP_Multiply"),
        "divide" => Some("KP_Divide"),
        "decimal" => Some("KP_Decimal"),
        _ => None,
    };
    if let Some(name) = keypad {
        return keyval_from_name(name);
    }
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

/// Runs `track` for each pinch update in the window, wherever it is, and `pinch` for one over `hitboxes`, the view's,
/// which GPUI then sees no more. Tracking takes the capture phase, which another view that keeps the update does not end:
/// the gesture may come over this one later, and its scale goes on meanwhile.
fn on_pinch(window: &mut Window, hitboxes: Rc<Vec<Hitbox>>, track: impl Fn(&PinchEvent) + 'static, pinch: impl Fn(&PinchEvent) + 'static) {
    window.on_mouse_event(move |event: &PinchEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            track(event);
        } else if hitboxes.iter().any(|hitbox| hitbox.is_hovered(window)) {
            cx.stop_propagation();
            pinch(event);
        }
    });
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
#[cfg(test)]
mod control_tests;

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
    /// The view's context and the proxy's certificate, to trust the hosts of local resource roots set later.
    context: WebContext,
    certificate: gio::TlsCertificate,
}

impl Native {
    pub(super) fn new(_window: &Window, resources: Rc<Resources>, url: String) -> Self {
        let context = WebContext::new_ephemeral();
        let (certificate, tls) = proxy_certificate();
        let proxy = gio::SocketService::new();
        let address = gio::InetSocketAddress::new(&gio::InetAddress::new_loopback(gio::SocketFamily::Ipv4), 0);
        let address = proxy.add_address(&address, gio::SocketType::Stream, gio::SocketProtocol::Tcp, None::<&glib::Object>).expect("a loopback port");
        let port = address.downcast::<gio::InetSocketAddress>().expect("an inet address").port();
        let trusted = certificate.clone();
        let hosts = resource_hosts(&resources.roots.borrow());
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
            let (status, headers, body) = host_resources.serve_host(request.http_method().as_deref().unwrap_or_default(), request.uri().as_deref().unwrap_or_default());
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
        let token = random_token();
        let script = bridge_script(&resources.host_url, &token);
        content.add_script(&UserScript::new(&script, UserContentInjectedFrames::TopFrame, UserScriptInjectionTime::Start, &[], &[]));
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
        // The URL of the committed page: `uri()` names a requested page from the start of its load, while the old document
        // still runs, so only `Committed` says which document is the one posting.
        let committed = Rc::new(Cell::new(false));
        let document_generation = Rc::new(Cell::new(0u64));
        web.connect_load_changed({
            let resources = resources.clone();
            let committed = committed.clone();
            let document_generation = document_generation.clone();
            move |web, event| {
                if matches!(event, webkit2gtk::LoadEvent::Started | webkit2gtk::LoadEvent::Committed) {
                    document_generation.set(document_generation.get().wrapping_add(1));
                }
                if event == webkit2gtk::LoadEvent::Committed {
                    committed.set(web.uri().is_some_and(|uri| is_host_page(&resources.host_url, &uri)));
                }
            }
        });
        content.connect_script_message_received(Some(MESSAGE_HANDLER), {
            let committed = committed.clone();
            move |_, result| {
                // shortcut: WebKitGTK gives no sender frame. The token checks the bridge, but the committed URI
                // identifies only the top document. A live subframe rejection check is still needed.
                if !committed.get() {
                    return;
                }
                let Some(text) = result.js_value().map(|value| value.to_string()) else { return };
                if let Some(message) = bridge_message(&text, &token) {
                    resources.receive(message);
                }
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
        trust_then_load(&hosts, |host| context.allow_tls_certificate_for_host(&trusted, host), || load_with_http_rules(&web, &content, url));
        pump::nudge_pump();
        Native { view: Offscreen::new(web, committed, document_generation), content, proxy, context, certificate: trusted }
    }

    /// Trusts the hosts of `roots` before the page can load from them, as the constructor does for the first roots.
    pub(super) fn trust_resource_roots(&self, roots: &[files::Resource]) {
        for host in resource_hosts(roots) {
            self.context.allow_tls_certificate_for_host(&self.certificate, &host);
        }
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

/// WebKitGTK exposes the handler to subframes too. Keep the token in the top-frame script's closure and
/// install the bridge only on the assigned page, including its query as in `is_host_page`. The token is base64url.
fn bridge_script(host_url: &url::Url, token: &str) -> String {
    let page = serde_json::to_string(&host_url[..url::Position::AfterQuery]).expect("a string serializes");
    format!(
        r#"(() => {{
  if (location.href.split('#', 1)[0] !== {page}) return;
  const webviewBridgeToken = '{token}';
  {BRIDGE_SCRIPT}
}})();"#
    )
}

fn bridge_message<'a>(text: &'a str, token: &str) -> Option<&'a str> {
    let (prefix, message) = text.split_at_checked(token.len())?;
    constant_time_eq(prefix.as_bytes(), token.as_bytes()).then_some(message)
}

/// The hosts of a view's local resource roots, the only hosts it can load resources from: each is trusted before the
/// first load and again when the roots change, because the trust a `CONNECT` asks for can reach the network process
/// after the handshake (port/notes.md Webviews).
fn resource_hosts(roots: &[files::Resource]) -> Vec<String> {
    let mut hosts: Vec<String> = roots.iter().map(super::resource_host).collect();
    hosts.sort_unstable();
    hosts.dedup();
    hosts
}

/// Runs `trust` for each host, then `load`: the trust travels to the network process ahead of the first load.
fn trust_then_load(hosts: &[String], mut trust: impl FnMut(&str), load: impl FnOnce()) {
    for host in hosts {
        trust(host);
    }
    load();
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
mod slide;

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
    view.show(window, bounds, bounds, false, vec![bounds], None, cx);
}

/// The notebook's back layer webview (backLayerWebView.ts) lies behind the cells upstream; here GPUI draws it over its
/// layer inside the notebook list only, and presses reach the webview over its outputs and markdown previews only,
/// GPUI's cells everywhere else.
pub struct ClipView(Weak<Offscreen>);

impl ClipView {
    pub fn hide(&self) {
        // A covered notebook hides just its clip. Leave a page awaiting its first placement free to initialize.
        let Some(view) = self.0.upgrade() else { return };
        if view.state.borrow().window.is_some() && view.window.is_visible() {
            view.hide();
        }
    }

    pub fn remove(&self) {}

    pub fn new(_window: &Window, webview: &Webview) -> Retained<Self> {
        Rc::new(ClipView(Rc::downgrade(&webview.view())))
    }

    /// Shows the webview inside `bounds` (GPUI window coordinates), its frame at `webview_frame`, and hit rects and the
    /// hole relative to the clip's origin. Called from prepaint.
    pub fn place(&self, webview: &View, window: &mut Window, bounds: Bounds<Pixels>, webview_frame: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, cx: &mut App) {
        let absolute = |rect: Bounds<Pixels>| Bounds::new(bounds.origin + rect.origin, rect.size);
        webview.show(window, absolute(webview_frame), bounds, true, hit_rects.into_iter().map(absolute).collect(), hole.map(absolute), cx);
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

/// GPUI's XCB connection for `window`, on X11.
fn gpui_x_connection(window: &Window) -> Option<std::ptr::NonNull<std::ffi::c_void>> {
    match HasDisplayHandle::display_handle(window).ok()?.as_raw() {
        RawDisplayHandle::Xcb(handle) => handle.connection,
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
    let token = random_token();
    let header = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("rscode:{token}")));
    (token, header)
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is readable");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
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

/// The GDK smooth delta of the Ctrl+wheel Chromium sends for a pinch that changes the gesture's scale from `scale`
/// by `delta`: a wheel `deltaY` of `-100 * ln(ratio)` pixels (`touchpad_pinch_event_queue.cc`, the sign the DOM sees),
/// which PDF.js turns back into the ratio (`Math.exp(-deltaY / 100)`). `height` is the view's, in GTK pixels.
fn pinch_wheel_delta(scale: f32, delta: f32, height: i32) -> Option<f64> {
    // The page's `deltaY` per GDK smooth unit (WebKitGTK's `Scrollbar::pixelsPerLineStep`).
    let page_pixels_per_unit = f64::from(height).powf(2. / 3.).trunc();
    let ratio = f64::from(scale + delta) / f64::from(scale);
    (delta != 0. && ratio.is_finite() && ratio > 0.).then(|| -100. * ratio.ln() / page_pixels_per_unit)
}

/// As in GTK 3's gdkdevice-wayland.c `get_scroll_device`, give finger scrolling its own source.
/// Only its input source matters to WebKit. The seat pointer still delivers the event in `dispatch`.
fn touchpad_source() -> Option<gdk::Device> {
    let display = gdk::Display::default()?;
    let seat = display.default_seat()?;
    let pointer = seat.pointer()?;
    glib::Object::builder_with_type(ObjectExt::type_(&pointer))
        .property("name", "RSCode Touchpad")
        .property("type", gdk::DeviceType::Slave)
        .property("input-source", gdk::InputSource::Touchpad)
        .property("input-mode", gdk::InputMode::Screen)
        .property("display", display)
        .property("device-manager", pointer.device_manager())
        .property("seat", seat)
        .build()
        .downcast()
        .ok()
}

/// gpui_platform_linux's `SCROLL_LINES`: the lines GPUI's X11 and Wayland backends scroll per wheel notch.
const GPUI_LINES_PER_NOTCH: f64 = 3.;

/// The smooth delta GDK would have given the view for a GPUI wheel event: GDK counts notches down and right, one per
/// detent (XI2 valuator steps, Wayland `value120 / 120`), where GPUI counts three lines per notch. Sent as GPUI's
/// lines, a notch reached the page as three units, about 222 pixels of `deltaY` where WebKitGTK gives a page 74 to 81
/// for its own notch, and Ctrl+wheel zoomed PDF.js about nine times per notch (rscode#1218). A touchpad's pixels go as
/// before, 40 to a unit.
fn gdk_scroll_delta(delta: ScrollDelta) -> (f64, f64) {
    match delta {
        ScrollDelta::Lines(lines) | ScrollDelta::Pages(lines) => (-f64::from(lines.x) / GPUI_LINES_PER_NOTCH, -f64::from(lines.y) / GPUI_LINES_PER_NOTCH),
        ScrollDelta::Pixels(pixels) => (-f64::from(f32::from(pixels.x)) / 40., -f64::from(f32::from(pixels.y)) / 40.),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, SocketAddrV4};

    use gpui::{Modifiers, MouseButton};
    use gtk::gdk;

    use super::{GdkPointer, OffscreenState, Pointer, ProxyAuth, authorize_proxy_client, gdk_pointer, is_own_connection, proxy_credentials, read_image, resource_hosts, trust_then_load, unpremultiply_bgra};

    #[gpui::test]
    fn the_pump_sets_no_timer_before_gtk_starts_or_when_it_fails(cx: &mut gpui::TestAppContext) {
        cx.update(super::pump_gtk);
        cx.run_until_parked();
        assert!(!cx.dispatcher.advance_clock_to_next_timer(), "GTK has not been requested");

        assert!(!super::supported(), "test threads cannot start GTK");
        cx.run_until_parked();
        assert!(!cx.dispatcher.advance_clock_to_next_timer(), "GTK is unavailable");
    }

    #[test]
    fn the_pump_observes_gtk_starting_before_or_after_it_waits() {
        use futures::FutureExt;

        let mut waiting = std::pin::pin!(super::wait_for_gtk());
        assert_eq!(waiting.as_mut().now_or_never(), None);
        assert!(super::init_gtk_once(|| true));
        assert_eq!(waiting.now_or_never(), Some(true));
        assert_eq!(super::wait_for_gtk().now_or_never(), Some(true));
    }

    /// A pinch reaches the page as Chromium's Ctrl+wheel: zooming in by 10% is a `deltaY` of -100 * ln 1.1, whatever the
    /// view's height, which WebKitGTK scales a GDK unit by (44 pixels in a view 300 high, 106 in one 1100 high).
    #[test]
    fn a_pinch_is_a_wheel_delta_of_the_scale_s_log() {
        for (height, page_pixels_per_unit) in [(300, 44.), (1100, 106.)] {
            let page_delta = |scale: f32, delta: f32| super::pinch_wheel_delta(scale, delta, height).map(|delta| delta * page_pixels_per_unit);
            assert!((page_delta(1., 0.1).unwrap() - (-100. * 1.1_f64.ln())).abs() < 1e-4, "height {height}");
            assert!((page_delta(2., -1.).unwrap() - (100. * 2_f64.ln())).abs() < 1e-4, "halving the scale zooms out");
            assert_eq!(page_delta(1., 0.), None);
            assert_eq!(page_delta(1., -1.), None);
        }
    }

    /// The view keeps the scale between updates, so the page redrawing in between changes nothing: 1 to 2 and back
    /// cancels out, and the next pinch starts at 1 again.
    #[test]
    fn a_pinch_goes_on_from_the_scale_it_reached() {
        use gpui::TouchPhase;
        let mut state = OffscreenState { size: Some((800, 660)), ..OffscreenState::default() };
        let pinch = |state: &mut OffscreenState, phase, delta| {
            state.pinch(phase, delta);
            state.pinch_wheel.take()
        };
        // An update without its start, of a gesture older than the view, goes from 1 too.
        let zoom_in = pinch(&mut state, TouchPhase::Moved, 1.).unwrap();
        let zoom_out = pinch(&mut state, TouchPhase::Moved, -1.).unwrap();
        assert!(zoom_in < 0. && (zoom_in + zoom_out).abs() < 1e-9, "{zoom_in} {zoom_out}");
        pinch(&mut state, TouchPhase::Moved, 2.);
        assert_eq!(pinch(&mut state, TouchPhase::Started, 0.), None);
        assert_eq!(pinch(&mut state, TouchPhase::Moved, 1.), Some(zoom_in));
    }

    /// The keypad's operators press their own GDK keys, with or without Ctrl; other keys as before.
    #[test]
    fn keypad_operators_press_their_own_gdk_keys() {
        fn keyval(text: &'static str) -> Option<u32> {
            super::gdk_keyval(&gpui::Keystroke::parse(text).unwrap())
        }
        let name = |name: &str| super::keyval_from_name(name).unwrap();
        assert_eq!(keyval("ctrl-add"), Some(name("KP_Add")));
        assert_eq!(keyval("subtract"), Some(name("KP_Subtract")));
        assert_eq!(keyval("ctrl-="), Some(name("equal")));
        assert_eq!(keyval("ctrl--"), Some(name("minus")));
    }

    /// One GPUI wheel notch (three lines) is one GDK notch, which WebKitGTK scrolls about 76 pixels.
    #[test]
    fn a_wheel_notch_reaches_the_view_as_one_gdk_notch() {
        use gpui::{ScrollDelta, point, px};
        assert_eq!(super::gdk_scroll_delta(ScrollDelta::Lines(point(0., -3.))), (-0., 1.));
        assert_eq!(super::gdk_scroll_delta(ScrollDelta::Lines(point(3., 1.5))), (-1., -0.5));
        assert_eq!(super::gdk_scroll_delta(ScrollDelta::Pixels(point(px(0.), px(-80.)))), (-0., 2.));
    }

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

    fn root(scheme: &str, authority: &str, path: &str) -> files::Resource {
        files::Resource { scheme: scheme.into(), authority: authority.into(), path: path.into(), query: String::new() }
    }

    #[test]
    fn the_bridge_checks_the_assigned_page_and_tags_find_and_port_messages() {
        let url = url::Url::parse("vscode-webview://abc123/index.html?id=1").unwrap();
        let script = super::bridge_script(&url, "first");
        assert!(script.contains(r#"location.href.split('#', 1)[0] !== "vscode-webview://abc123/index.html?id=1""#));
        assert!(script.contains("const webviewBridgeToken = 'first'"));
        assert!(script.contains("send(webviewBridgeToken + text)"));
        assert!(script.contains("findHidden: () => post("));
        assert!(script.contains("findFocus: focused => post("));
        assert!(!super::super::FIND_SCRIPT.contains("messageHandlers"));
    }

    #[test]
    fn the_bridge_rejects_untagged_messages_and_another_views_token() {
        use super::bridge_message;

        let message = r#"{"channel":"find-focus","data":{"focused":true}}"#;
        let tagged = format!("first{message}");
        assert_eq!(bridge_message(&tagged, "first"), Some(message));
        assert_eq!(bridge_message(&tagged, "other"), None);
        assert_eq!(bridge_message(message, "first"), None);
        assert_eq!(bridge_message("{}", "first"), None);
        assert_eq!(bridge_message("aaaaé{}", "first"), None, "the prefix may end inside a UTF-8 character");
    }

    #[test]
    fn a_view_trusts_the_hosts_of_its_local_resource_roots() {
        let roots = [root("file", "", "/home/a/media"), root("file", "", "/home/a/out"), root("memfs", "my-host", "/")];
        assert_eq!(resource_hosts(&roots), ["file+.vscode-resource.vscode-cdn.net", "memfs+my-002dhost.vscode-resource.vscode-cdn.net"]);
        // A resource URL's host, as WebKit reads it from the page (`%2B` included), is one of them.
        let requested = url::Url::parse("https://file%2B.vscode-resource.vscode-cdn.net/home/a/media/pre.js").expect("a resource URL");
        assert!(resource_hosts(&roots).iter().any(|host| Some(host.as_str()) == requested.host_str()));
        assert!(resource_hosts(&[]).is_empty());
    }

    #[test]
    fn a_view_trusts_local_resources_before_its_first_load() {
        let hosts = resource_hosts(&[root("file", "", "/w"), root("memfs", "my-host", "/")]);
        let steps = RefCell::new(Vec::new());
        trust_then_load(&hosts, |host| steps.borrow_mut().push(format!("trust {host}")), || steps.borrow_mut().push("load".into()));
        assert_eq!(steps.into_inner(), ["trust file+.vscode-resource.vscode-cdn.net", "trust memfs+my-002dhost.vscode-resource.vscode-cdn.net", "load"]);
    }

    fn loopback(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, last), port)
    }

    /// GTK places a popup at the offscreen window's coordinates of the pointer, read from the anchor: a point of the view
    /// must be the same point from both, so the anchor sits at the view's origin in X pixels, scrolled out of the window
    /// (a notebook's back layer) included.
    #[test]
    fn a_point_of_the_view_is_the_same_point_from_its_anchor() {
        use gpui::{point, px};

        use super::anchor_position;

        for (scale, gtk_scale) in [(1., 1), (1.5, 1), (2., 2), (2., 1)] {
            let zoom = f64::from(scale) / f64::from(gtk_scale);
            for origin in [point(px(0.), px(0.)), point(px(300.), px(35.)), point(px(1201.5), px(-640.25))] {
                let (anchor_x, anchor_y) = anchor_position(origin, scale);
                for pointer in [point(px(10.), px(20.)), point(px(250.5), px(77.))] {
                    // The pointer as the offscreen window sees it (`send_pointer`): GTK pixels from the view's origin.
                    let offscreen = (f64::from(f32::from(pointer.x)) * zoom, f64::from(f32::from(pointer.y)) * zoom);
                    // The pointer as X reports it from the anchor, in GDK's pixels.
                    let x = |gpui: f32| (gpui * scale).round();
                    let from_anchor = ((f64::from(x(f32::from(origin.x + pointer.x))) - f64::from(anchor_x)) / f64::from(gtk_scale), (f64::from(x(f32::from(origin.y + pointer.y))) - f64::from(anchor_y)) / f64::from(gtk_scale));
                    assert!((offscreen.0 - from_anchor.0).abs() <= 1. && (offscreen.1 - from_anchor.1).abs() <= 1., "scale {scale}, origin {origin:?}, pointer {pointer:?}: {offscreen:?} != {from_anchor:?}");
                }
            }
        }
    }

    /// The views' GTK popups take the workbench theme's colors: a light theme's tooltip is its light hover, not
    /// Adwaita's black box, and the `<select>` list is the theme's select box list, on light and dark themes.
    #[test]
    fn the_popups_of_the_views_follow_the_workbench_theme() {
        use super::{css_color, popup_css};
        use crate::theme::load_theme;

        let themes = [exthost::scan::scan_extension(&std::path::Path::new(env!("VSCODE_SRC")).join("extensions/theme-defaults"), true).unwrap()];
        for (name, hover, list, focus) in [("Light Modern", "#f8f8f8", "#ffffff", "#005fb8"), ("Dark Modern", "#202020", "#1f1f1f", "#04395e")] {
            let theme = load_theme(&themes, name).unwrap();
            let css = popup_css(&theme);
            let rule = |selector: &str| css.lines().find(|line| line.starts_with(&format!("{selector} {{"))).unwrap_or_else(|| panic!("{name}: no rule for {selector} in\n{css}")).to_owned();
            let foreground = css_color(theme.color("editorHoverWidget.foreground").unwrap());
            let border = css_color(theme.color("editorHoverWidget.border").unwrap());
            assert!(rule("tooltip.rscode-webview-popup.background").contains(&format!("background-color: {hover}; border-color: {border};")), "{name}: {css}");
            assert!(rule("tooltip.rscode-webview-popup *").contains(&format!("color: {foreground};")), "{name}: {css}");
            assert!(rule("window.rscode-webview-popup treeview.view").contains(&format!("background-color: {list};")), "{name}: {css}");
            assert!(rule("window.rscode-webview-popup treeview.view:selected, window.rscode-webview-popup treeview.view:selected:focus").contains(&format!("background-color: {focus};")), "{name}: {css}");
        }
    }

    /// The popups' windows have no alpha on X11 without `_GTK_FRAME_EXTENTS` (WSLg's Weston WM, Xvfb), so what a
    /// rounded corner or a shadow leaves outside the box shows black: both windows are square, with no shadow, and no
    /// rule rounds anything.
    #[test]
    fn the_popups_of_the_views_are_square_without_shadow() {
        use super::popup_css;
        use crate::theme::load_theme;

        let themes = [exthost::scan::scan_extension(&std::path::Path::new(env!("VSCODE_SRC")).join("extensions/theme-defaults"), true).unwrap()];
        for name in ["Light Modern", "Dark Modern"] {
            let css = popup_css(&load_theme(&themes, name).unwrap());
            let rule = |selector: &str| css.lines().find(|line| line.starts_with(&format!("{selector} {{"))).unwrap_or_else(|| panic!("{name}: no rule for {selector} in\n{css}")).to_owned();
            for selector in ["tooltip.rscode-webview-popup.background", "window.rscode-webview-popup", "window.rscode-webview-popup scrolledwindow"] {
                assert!(rule(selector).contains(" border-radius: 0; ") && rule(selector).contains(" box-shadow: none; "), "{name}: {selector} in\n{css}");
            }
            assert!(css.lines().all(|line| !line.contains("border-radius") || line.contains("border-radius: 0;")), "{name}: a rounded rule in\n{css}");
        }
    }

    struct TestPage(super::View);

    impl gpui::Render for TestPage {
        fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
            use gpui::{Bounds, Styled, canvas, point, px, size};
            let view = self.0.clone();
            let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(100.)));
            canvas(move |_, window, cx| super::place(&view, window, bounds, cx), |_, _, _, _| {}).size_full()
        }
    }

    /// WebKit starts kinetic scrolling only when the last precise event is a stop.
    #[gpui::test]
    fn a_touchpad_scroll_reaches_webkit_with_its_source_and_stop(cx: &mut gpui::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};

        use gpui::{ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, px};
        use gtk::prelude::*;

        if !in_gtk_child("a_touchpad_scroll_reaches_webkit_with_its_source_and_stop") {
            return;
        }
        let view = super::Offscreen::new(webkit2gtk::WebView::new(), std::rc::Rc::new(std::cell::Cell::new(true)), std::rc::Rc::new(std::cell::Cell::new(0)));
        let events = Rc::new(RefCell::new(Vec::new()));
        let received = events.clone();
        view.web.connect_scroll_event(move |_, event| {
            let touchpad = event.source_device().is_some_and(|device| device.source() == gdk::InputSource::Touchpad);
            received.borrow_mut().push((touchpad, event.is_scroll_stop_event(), event.delta()));
            gtk::glib::Propagation::Stop
        });
        let (_, cx) = cx.add_window_view(|_, _| TestPage(view));
        cx.update(|window, cx| drop(window.draw(cx)));
        let position = point(px(50.), px(50.));
        cx.simulate_mouse_move(position, None, Modifiers::none());
        let pixels = ScrollDelta::Pixels(point(px(-4.), px(-20.)));
        let stop = ScrollDelta::Pixels(Default::default());
        for (delta, touch_phase, source) in [
            (pixels, TouchPhase::Moved, ScrollSource::Pointer),
            (stop, TouchPhase::Ended, ScrollSource::Pointer),
            (ScrollDelta::Lines(point(0., -3.)), TouchPhase::Moved, ScrollSource::Pointer),
            (stop, TouchPhase::Ended, ScrollSource::Touch),
        ] {
            cx.simulate_event(ScrollEvent { position, delta, touch_phase, source, modifiers: Modifiers::none() });
        }
        assert_eq!(*events.borrow(), [(true, false, (0.1, 0.5)), (true, true, (0., 0.)), (false, false, (0., 1.)), (false, false, (0., 0.))]);
    }

    #[gpui::test]
    fn refused_uploads_wait_for_paint_and_stop_until_fresh_damage_or_remap(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        use gpui::{Bounds, DevicePixels, DynamicTextureId, Size, point, size};

        if !in_gtk_child("refused_uploads_wait_for_paint_and_stop_until_fresh_damage_or_remap") {
            return;
        }
        // The texture backend is process-wide. Only this test runs in the GTK child.
        #[derive(Default)]
        struct Renderer {
            creates: AtomicUsize,
            updates: AtomicUsize,
        }
        impl gpui::DynamicTexturePlatform for Renderer {
            fn create_texture(&self, _: DynamicTextureId, _: Size<DevicePixels>, _: &[u8]) -> anyhow::Result<()> {
                anyhow::ensure!(self.creates.fetch_add(1, Relaxed) >= 3, "refused texture");
                Ok(())
            }
            fn update_texture(&self, _: DynamicTextureId, _: Bounds<DevicePixels>, _: &[u8]) -> anyhow::Result<()> {
                anyhow::ensure!(self.updates.fetch_add(1, Relaxed) > 0, "queue full");
                Ok(())
            }
            fn remove_texture(&self, _: DynamicTextureId) {}
        }
        let renderer = Arc::new(Renderer::default());
        gpui::set_dynamic_texture_platform(renderer.clone());
        let view = super::Offscreen::new(webkit2gtk::WebView::new(), std::rc::Rc::new(std::cell::Cell::new(true)), std::rc::Rc::new(std::cell::Cell::new(0)));
        let (_, cx) = cx.add_window_view(|_, _| TestPage(view.clone()));
        cx.update(|window, cx| drop(window.draw(cx)));
        let shown = view.state.borrow().shown;
        for _ in 0..6 {
            cx.cx.update(super::upload_painted);
        }
        assert_eq!(renderer.creates.load(Relaxed), 3, "two retries, then no more readbacks");
        assert_eq!(view.state.borrow().damage, Some(shown));
        view.state.borrow_mut().pressed = true;
        super::ClipView(std::rc::Rc::downgrade(&view)).hide();
        assert!(!view.state.borrow().pressed, "the release may go to the overlay");
        let patch = Bounds::new(point(DevicePixels(3), DevicePixels(4)), size(DevicePixels(2), DevicePixels(1)));
        view.state.borrow_mut().damaged(patch);
        assert!(view.state.borrow().can_upload());
        cx.cx.update(super::upload_painted);
        assert_eq!(renderer.creates.load(Relaxed), 3, "a hidden clip waits for remapping");
        cx.update(|window, _| window.refresh());
        cx.cx.update(super::upload_painted);
        let texture = view.state.borrow().texture.expect("remapping retries creation");
        view.state.borrow_mut().damaged(patch);
        cx.cx.update(|cx| {
            super::upload_painted(cx);
            super::upload_painted(cx);
            assert_eq!(renderer.updates.load(Relaxed), 1, "no retry before the frame");
        });
        assert_eq!(view.state.borrow().damage, Some(patch));
        assert_eq!(view.state.borrow().texture, Some(texture));
        cx.cx.update(super::upload_painted);
        assert_eq!(renderer.updates.load(Relaxed), 2);
        assert!(view.state.borrow().damage.is_none());
    }

    /// GTK lives on the one thread that initialized it, and a test of dialog/linux.rs initializes it in this binary too,
    /// so a GTK test runs alone in a child of the test binary, under X11. True in that child, with GTK initialized; false
    /// in the parent, which asserts the child's verdict, and without a display.
    fn in_gtk_child(test: &str) -> bool {
        use gtk::gdk;

        if std::env::var_os("DISPLAY").is_none() {
            return false;
        }
        if std::env::var_os("RSCODE_GTK_TEST").is_some() {
            gdk::set_allowed_backends("x11");
            gtk::init().unwrap();
            return true;
        }
        let path = format!("{}::{test}", module_path!().split_once("::").map_or(module_path!(), |(_, path)| path));
        let status = std::process::Command::new(std::env::current_exe().unwrap()).args([path.as_str(), "--exact", "--test-threads=1", "--nocapture"]).env("RSCODE_GTK_TEST", "1").status().unwrap();
        assert!(status.success(), "{path} under GTK: {status}");
        false
    }

    /// WebKit can change its cursor without changing a pixel. Only the webview's hitbox should get that cursor.
    #[gpui::test]
    fn a_webviews_cursor_follows_webkit_without_pixel_damage(cx: &mut gpui::TestAppContext) {
        use gpui::{Bounds, CursorStyle, InteractiveElement, IntoElement, ParentElement, Styled, canvas, deferred, div, point, px, size};
        use gtk::prelude::*;

        if !in_gtk_child("a_webviews_cursor_follows_webkit_without_pixel_damage") {
            return;
        }
        struct Page(super::View);
        impl gpui::Render for Page {
            fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let view = self.0.clone();
                let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(100.)));
                let page = canvas(move |_, window, cx| super::place(&view, window, bounds, cx), |_, _, _, _| {}).size_full();
                // A menu above the page, as in webview_panels.rs `over_webviews`.
                let menu = div().absolute().top_0().left_0().size(px(25.)).occlude().cursor(CursorStyle::Crosshair);
                div().size_full().child(page).child(deferred(menu).with_priority(2))
            }
        }
        let view = super::Offscreen::new(webkit2gtk::WebView::new(), std::rc::Rc::new(std::cell::Cell::new(true)), std::rc::Rc::new(std::cell::Cell::new(0)));
        let target = view.web.window().unwrap();
        let (_, cx) = cx.add_window_view(|_, _| Page(view.clone()));
        cx.update(|window, cx| drop(window.draw(cx)));
        cx.simulate_mouse_move(point(px(50.), px(50.)), None, Modifiers::none());
        let cursor = |cx: &gpui::VisualTestContext| cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone());
        for (name, expected) in [
            (Some("text"), "IBeam"),
            (None, "Arrow"),
            (Some("pointer"), "PointingHand"),
            (Some("nw-resize"), "ResizeUpLeftDownRight"),
            (Some("se-resize"), "ResizeUpLeftDownRight"),
            (Some("ne-resize"), "ResizeUpRightDownLeft"),
            (Some("sw-resize"), "ResizeUpRightDownLeft"),
        ] {
            let shape = name.map(|name| gdk::Cursor::from_name(&target.display(), name).unwrap());
            target.set_cursor(shape.as_ref());
            view.state.borrow_mut().damage = None;
            cx.cx.update(super::upload_painted);
            cx.run_until_parked();
            assert_eq!(cursor(cx), expected, "{name:?}");
        }
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        assert_eq!(cursor(cx), "Crosshair");
        cx.simulate_mouse_move(point(px(150.), px(50.)), None, Modifiers::none());
        assert!(cursor(cx).is_null());
    }

    /// rscode#1332: GTK hears nothing of a lost PRIMARY, for which WebKit collapses the page's selection, and still
    /// hears of a lost CLIPBOARD. The events go to a window of the test's own, which claims neither selection: a claim
    /// would replace what the developer has copied.
    #[test]
    fn a_lost_primary_selection_leaves_the_pages_selection() {
        use gtk::glib::translate::ToGlibPtr;
        use gtk::prelude::*;
        use gtk::{gdk, glib};

        if !in_gtk_child("a_lost_primary_selection_leaves_the_pages_selection") {
            return;
        }
        super::keep_selections_without_primary();
        // GTK's clipboard learns of a loss by this signal of its owner widget, and then runs WebKit's clear callback.
        let owner = gtk::Window::new(gtk::WindowType::Toplevel);
        let losses = std::rc::Rc::new(std::cell::Cell::new(0));
        let heard = losses.clone();
        owner.connect_selection_clear_event(move |_, _| {
            heard.set(heard.get() + 1);
            glib::Propagation::Stop
        });
        owner.realize();
        let window = owner.window().unwrap();
        let hears_loss = |selection: gdk::Atom| {
            let before = losses.get();
            // SAFETY: a new selection event, filled through its union member; it owns the window reference, and GDK
            // copies what it queues.
            unsafe {
                let event = gdk::ffi::gdk_event_new(gdk::ffi::GDK_SELECTION_CLEAR);
                (*event).selection.window = window.to_glib_full();
                (*event).selection.selection = selection.to_glib_none().0;
                gdk::ffi::gdk_event_put(event);
                gdk::ffi::gdk_event_free(event);
            }
            while glib::MainContext::default().iteration(false) {}
            losses.get() > before
        };
        assert!(!hears_loss(gdk::SELECTION_PRIMARY));
        assert!(hears_loss(gdk::SELECTION_CLIPBOARD));
    }

    /// A view on an anchor at `position` in an X window of its own, with GPUI's XCB connection played by `connection`.
    fn anchored_view(connection: &x11rb::xcb_ffi::XCBConnection, position: (i32, i32)) -> (std::rc::Rc<super::Offscreen>, x11::xlib::Window) {
        use gtk::gdk;
        use gtk::prelude::*;

        let view = super::Offscreen::new(webkit2gtk::WebView::new(), std::rc::Rc::new(std::cell::Cell::new(true)), std::rc::Rc::new(std::cell::Cell::new(0)));
        let parent_window = gtk::Window::new(gtk::WindowType::Toplevel);
        parent_window.realize();
        let parent = parent_window.window().unwrap().downcast::<gdkx11::X11Window>().unwrap().xid();
        let display = gdk::Display::default().unwrap().downcast::<gdkx11::X11Display>().unwrap();
        let anchor = super::Anchor::new(&display, parent, std::ptr::NonNull::new(connection.get_raw_xcb_connection()).unwrap(), position).unwrap();
        view.set_embedder(Some(&anchor));
        view.state.borrow_mut().anchor = Some(anchor);
        // The parent's GTK window stays alive with GTK's list of toplevels.
        (view, parent)
    }

    /// A `<select>` list a view opens on a press takes that press's release from GPUI (`release_gpui_pointer`), so the
    /// press ends there; and GTK's tooltip window, shared by every widget, loses the views' style when another window's
    /// widget, or none, shows it.
    #[test]
    fn a_views_popup_ends_its_press_and_other_tooltips_keep_gtks_style() {
        use gtk::gdk;
        use gtk::prelude::*;

        use super::{POPUP_CLASS, anchor_popup};

        if !in_gtk_child("a_views_popup_ends_its_press_and_other_tooltips_keep_gtks_style") {
            return;
        }
        let tooltip = gtk::Window::new(gtk::WindowType::Popup);
        tooltip.set_type_hint(gdk::WindowTypeHint::Tooltip);
        // After a view's tooltip, the same window shows the tooltip of another window's widget (the Web Inspector's)...
        let other = gtk::Window::new(gtk::WindowType::Toplevel);
        tooltip.style_context().add_class(POPUP_CLASS);
        tooltip.set_transient_for(Some(&other));
        anchor_popup(&tooltip);
        let styled_for_another_window = tooltip.style_context().has_class(POPUP_CLASS);
        // ...or of a widget outside any window.
        tooltip.style_context().add_class(POPUP_CLASS);
        tooltip.set_transient_for(None::<&gtk::Window>);
        anchor_popup(&tooltip);
        let styled_for_no_window = tooltip.style_context().has_class(POPUP_CLASS);

        let (connection, _) = x11rb::xcb_ffi::XCBConnection::connect(None).unwrap();
        let (view, _) = anchored_view(&connection, (0, 0));
        view.state.borrow_mut().pressed = true;
        let list = gtk::Window::new(gtk::WindowType::Popup);
        list.set_type_hint(gdk::WindowTypeHint::Combo);
        list.set_transient_for(Some(&view.window));
        list.realize();
        anchor_popup(&list);
        let still_pressed = view.state.borrow().pressed;

        assert!(list.style_context().has_class(POPUP_CLASS), "the view's list lost the views' style");
        assert_eq!((styled_for_another_window, styled_for_no_window, still_pressed), (false, false, false), "(tooltip of another window styled, tooltip of no window styled, view still pressed)");
    }

    /// The root coordinates of a view's pointer events come from its origin as read once for its place
    /// (`read_root_origin`), what GDK answers through the anchor, and the events themselves ask X nothing.
    #[test]
    fn a_views_pointer_events_ask_x_nothing_for_their_root_coordinates() {
        use gtk::gdk;
        use gtk::glib::translate::ToGlibPtr;
        use gtk::prelude::*;

        use super::set_root_coords;

        if !in_gtk_child("a_views_pointer_events_ask_x_nothing_for_their_root_coordinates") {
            return;
        }
        let (connection, _) = x11rb::xcb_ffi::XCBConnection::connect(None).unwrap();
        let (view, parent) = anchored_view(&connection, (37, 53));
        view.read_root_origin((gpui::point(gpui::px(0.), gpui::px(0.)), parent, (37, 53)));
        let target = view.web.window().unwrap();
        let (origin_x, origin_y) = target.root_coords(0, 0);
        let display = gdk::Display::default().unwrap().downcast::<gdkx11::X11Display>().unwrap();
        // SAFETY: GDK's own Xlib connection, read only; a new motion event, filled through its union member, which owns
        // the window reference it is given and is freed here.
        let (root, requests) = unsafe {
            let xdisplay = gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0);
            let event = gdk::ffi::gdk_event_new(gdk::ffi::GDK_MOTION_NOTIFY);
            let motion = &mut (*event).motion;
            (motion.window, motion.x, motion.y) = (target.to_glib_full(), 10., 20.);
            let before = x11::xlib::XNextRequest(xdisplay);
            set_root_coords(event);
            let requests = x11::xlib::XNextRequest(xdisplay) - before;
            let root = ((*event).motion.x_root, (*event).motion.y_root);
            gdk::ffi::gdk_event_free(event);
            (root, requests)
        };
        assert_eq!(root, (f64::from(origin_x) + 10., f64::from(origin_y) + 20.));
        assert_eq!(requests, 0, "X requests for one event's root coordinates");
    }

    /// A notebook's view moves in its window on every frame of a scroll: its root origin follows without a round trip to
    /// X, and is what GDK answers there. A move of the window is read from X.
    #[test]
    fn a_view_scrolled_in_its_window_asks_x_nothing_for_its_root_origin() {
        use gtk::gdk;
        use gtk::glib::translate::ToGlibPtr;
        use gtk::prelude::*;

        if !in_gtk_child("a_view_scrolled_in_its_window_asks_x_nothing_for_its_root_origin") {
            return;
        }
        let (connection, _) = x11rb::xcb_ffi::XCBConnection::connect(None).unwrap();
        let (view, parent) = anchored_view(&connection, (37, 53));
        let display = gdk::Display::default().unwrap().downcast::<gdkx11::X11Display>().unwrap();
        // SAFETY: GDK's own Xlib connection, read only.
        let next_request = || unsafe { x11::xlib::XNextRequest(gdkx11::ffi::gdk_x11_display_get_xdisplay(display.to_glib_none().0)) };
        let requests_at = |window_x: f32, position| {
            let before = next_request();
            view.read_root_origin((gpui::point(gpui::px(window_x), gpui::px(0.)), parent, position));
            next_request() - before
        };
        requests_at(0., (37, 53));
        for position in [(37, -640), (40, 12)] {
            view.state.borrow_mut().anchor.as_mut().unwrap().move_to(position);
            assert_eq!(requests_at(0., position), 0, "X requests for a view at {position:?}");
            let (x, y) = view.web.window().unwrap().root_coords(0, 0);
            assert_eq!(view.state.borrow().root_origin.unwrap().1, (f64::from(x), f64::from(y)), "a view at {position:?}");
        }
        assert!(requests_at(5., (40, 12)) > 0, "a moved window is read from X");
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
        assert!(script.contains("if (pasted && text !== null && focused === target) w.document.execCommand('insertText', false, text)"));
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

    /// rscode#864: a click in a second chat panel blurs only the keyboard owner in that window.
    #[gpui::test]
    fn a_view_taking_the_keyboard_takes_it_from_the_others_of_its_window(cx: &mut gpui::TestAppContext) {
        let [window, other]: [gpui::AnyWindowHandle; 2] = std::array::from_fn(|_| cx.add_window(|_, _| gpui::Empty).into());
        let view = |window, keyboard| OffscreenState { window, keyboard, ..OffscreenState::default() };
        let taker = view(Some(window), true);
        assert!(view(Some(window), true).another_view_took_keyboard(&taker));
        assert!(!view(Some(window), false).another_view_took_keyboard(&taker));
        assert!(!view(Some(other), true).another_view_took_keyboard(&taker));
        assert!(!view(None, true).another_view_took_keyboard(&view(None, true)), "views not placed yet share no window");
    }

    #[gpui::test]
    fn a_delayed_menu_edit_cannot_resume_after_another_page_took_and_released_the_keyboard(cx: &mut gpui::TestAppContext) {
        let other: gpui::AnyWindowHandle = cx.add_window(|_, _| gpui::Empty).into();
        cx.add_empty_window().update(|window, cx| {
            let here = window.window_handle();
            let page = |window| OffscreenState { window: Some(window), keyboard: true, ..Default::default() };
            // Linux pages have no GPUI focus handle to return to. A menu takes
            // the keyboard on render and leaves both focus owners empty on hide.
            let mut dismiss = |view: &mut OffscreenState| {
                assert!(window.focused(cx).is_none());
                let menu = cx.focus_handle();
                window.focus(&menu, cx);
                assert!(menu.is_focused(window));
                assert!(std::mem::take(&mut view.keyboard));
                window.blur(cx);
                assert!(window.focused(cx).is_none());
            };
            let mut first = page(here);
            let edit = first.keyboard_generation;
            dismiss(&mut first);
            assert!(first.can_resume_menu(here, edit), "the initiating menu released the keyboard");
            assert!(!first.another_view_took_keyboard(&page(other)));
            assert!(first.can_resume_menu(here, edit), "a different window has its own keyboard owner");

            let mut second = page(here);
            assert!(!first.another_view_took_keyboard(&second), "the first page already gave up the keyboard");
            dismiss(&mut second);
            assert!(!first.keyboard && !second.keyboard);
            assert!(!first.can_resume_menu(here, edit), "the delayed Cut or Paste must not reclaim the first page");

            first.keyboard = true;
            let fresh = first.keyboard_generation;
            dismiss(&mut first);
            assert!(first.can_resume_menu(here, fresh));
            assert!(!first.can_resume_menu(here, edit), "returning to the first page cannot revive the old edit");
        });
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
}
