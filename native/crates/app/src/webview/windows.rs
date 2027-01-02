//! platform/webview on Windows: a WebView2 (webview2-com) in a child window of GPUI's HWND, loading upstream's host
//! page (src/vs/workbench/contrib/webview/browser/pre/index.html) as macos.rs does. A WebResourceRequested handler
//! answers what the service worker answers there (the host page files and `https://*.vscode-resource.vscode-cdn.net`
//! resources), every other request goes to the network; `chrome.webview.postMessage` stands in for the window
//! `message` event. WebView2 makes its controller asynchronously on GPUI's message loop: until it arrives, the child
//! window holds the frame and visibility the controller takes on.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Once, Weak, atomic::{AtomicBool, Ordering}};

use gpui::{Bounds, Pixels, Window};
use raw_window_handle::RawWindowHandle;
pub use std::rc::Rc as Retained;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL, CreateCoreWebView2EnvironmentWithOptions,
    GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2_22, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    ICoreWebView2ExecuteScriptCompletedHandler, ICoreWebView2Settings3, ICoreWebView2WebResourceRequestedEventArgs,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ, COREWEBVIEW2_PERMISSION_STATE_ALLOW, ICoreWebView2CallDevToolsProtocolMethodCompletedHandler, ICoreWebView2Deferral, ICoreWebView2PermissionRequestedEventArgs3,
};
use webview2_com::PermissionRequestedEventHandler;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CoreWebView2CustomSchemeRegistration, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    FocusChangedEventHandler, NavigationCompletedEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, RGN_DIFF, RGN_ERROR, RGN_OR, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetForegroundWindow, IsWindowVisible, WM_DESTROY};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_STYLE, GetParent, GetWindowLongW, IsChild, RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetParent, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WNDCLASSW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_VISIBLE,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, w};

use super::{BRIDGE_SCRIPT, HOST_SCHEME, MESSAGE_HANDLER, RESOURCE_AUTHORITY, Resources, Response, Webview, is_host_page, is_subdomain, reason, webview_url_parts};
use super::{ServePlan, allows_clipboard_read, read_host_file};

/// The native view of a webview, which `place` shows.
pub type View = Rc<Host>;

thread_local! {
    static SUPPORTED: OnceCell<bool> = const { OnceCell::new() };
    // A parent can destroy its children before GPUI releases the corresponding views. Never use a
    // recycled HWND to decide if an old callback is still live.
    static CHILDREN: RefCell<HashMap<isize, Closed>> = RefCell::default();
}

#[derive(Clone, Default)]
struct Closed(Arc<AtomicBool>);

impl Closed {
    fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn close(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

/// A read of the host page belongs to its child. A resource read also belongs to one set of roots
/// and one content frame. Only these cancellation markers cross threads, never WebView2 objects.
#[derive(Clone)]
pub(crate) struct ReadScope {
    closed: Closed,
    content: Option<Weak<()>>,
}

impl ReadScope {
    pub(crate) fn current(&self) -> bool {
        !self.closed.get() && self.content.as_ref().is_none_or(|generation| generation.strong_count() != 0)
    }

    fn response(&self, result: Option<Response>) -> Option<Response> {
        if self.closed.get() {
            return None;
        }
        Some(result.filter(|_| self.current()).unwrap_or_else(|| (401, Vec::new(), Vec::new())))
    }
}

/// Host-page readiness lasts for the child. A link belongs to the inner document and
/// its content options, even if the click did not give WebView2 the keyboard.
#[derive(Clone, Debug)]
pub(super) enum EventScope {
    Child,
    Content(Weak<()>),
    Input(u64),
}

/// WebView2 calls back on the thread that made it, GPUI's main thread, which unit tests do not run on; the runtime
/// ships with Windows 10 and 11 but can be missing on an older or stripped install.
pub fn supported() -> bool {
    SUPPORTED.with(|supported| *supported.get_or_init(|| std::thread::current().name() == Some("main") && runtime_installed()))
}

fn runtime_installed() -> bool {
    let mut version = PWSTR::null();
    // SAFETY: the loader writes a CoTaskMem string or nothing; `take_pwstr` frees it.
    let found = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) }.is_ok() && !version.is_null();
    if !version.is_null() {
        take_pwstr(version);
    }
    if !found {
        eprintln!("[webview] WebView2: no WebView2 runtime is installed, webviews stay empty");
    }
    found
}

/// The child window a WebView2 controller fills, and the controller once WebView2 made it.
#[derive(Default)]
pub struct Host {
    hwnd: HWND,
    /// GPUI TestWindow has no HWND. A test can still identify the window that received GotFocus.
    #[cfg(test)]
    pub(crate) test_window: Cell<Option<gpui::AnyWindowHandle>>,
    #[cfg(test)]
    test_keyboard: Option<Rc<Cell<bool>>>,
    /// The outer GPUI window, including when a notebook clip is the immediate parent.
    parent: Cell<HWND>,
    owner: Cell<Option<gpui::AnyWindowHandle>>,
    parent_moves: RefCell<Option<gpui::Subscription>>,
    pending_creation: RefCell<Option<(Rc<Resources>, String)>>,
    clip: RefCell<std::rc::Weak<ClipView>>,
    reads: RefCell<Arc<()>>,
    focus_request_generation: RefCell<Option<Box<dyn Fn() -> u64>>>,
    focused_at: Cell<Option<u64>>,
    input_generation: Cell<u64>,
    /// WebView2 gained focus since the last panel update, before the page's focus poll.
    got_focus: Rc<Cell<Option<u64>>>,
    /// Another panel in this window has since requested the keyboard.
    superseded_by: RefCell<Option<std::rc::Weak<Host>>>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    /// The frame last set, in the parent's physical pixels.
    frame: Cell<Option<RECT>>,
    menu_clip: MenuClip,
    /// Visibility requested by layout, independent of temporary menu clipping failures.
    placed: Cell<bool>,
    /// The webview was dropped: a controller arriving later is closed at once.
    closed: Closed,
}

impl Host {
    fn new(parent: HWND) -> Self {
        let closed = Closed::default();
        Self { hwnd: child_window(parent, &closed), parent: Cell::new(parent), closed, ..Self::default() }
    }

    pub(crate) fn window(&self) -> Option<gpui::AnyWindowHandle> {
        if self.closed.get() { None } else { self.owner.get() }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    #[cfg(test)]
    pub(crate) fn retire_test_child(&self) {
        assert!(self.hwnd.is_invalid());
        self.closed.close();
    }

    /// Register on the owning window's next frame. A tab can move even before the initial
    /// frame, so the current owner takes the pending creation exactly once.
    fn bind_window(self: &Rc<Self>, window: &Window) {
        let owner = window.window_handle();
        self.owner.set(Some(owner));
        self.parent_moves.take();
        self.focus_request_generation.replace(Some(Box::new(window.focus_request_generation_reader())));
        let child = Rc::downgrade(self);
        window.on_next_frame(move |window, cx| {
            let Some(host) = child.upgrade().filter(|host| host.window() == Some(owner)) else { return };
            if let Some(observer) = crate::workbench::webview_panels::observe_webview_parent(window, cx, move || {
                if let Some(host) = child.upgrade().filter(|host| host.window() == Some(owner)) {
                    host.notify_parent_moved();
                }
            }) {
                host.parent_moves.replace(Some(observer));
            }
            if let Some((resources, url)) = host.pending_creation.take() {
                create(host, resources, url, cx.foreground_executor().clone());
            }
        });
    }

    /// Move the top child of this view, keeping WebView2's own controller parent unchanged.
    /// The notebook clip moves as a unit with the host it contains.
    fn reattach(self: &Rc<Self>, outer: HWND, window: &Window) -> bool {
        if self.closed.get() {
            return false;
        }
        #[cfg(test)]
        if self.hwnd.is_invalid() {
            if self.owner.get().is_some() && self.test_window.get().is_none() && !self.belongs_to(window) {
                self.release_keyboard();
                self.placed.set(false);
                self.bind_window(window);
            }
            return self.belongs_to(window);
        }
        if self.owner.get() == Some(window.window_handle()) {
            return self.belongs_to(window);
        }
        let parent = gpui_hwnd(window);
        if !self.reparent(outer, parent) {
            return false;
        }
        self.bind_window(window);
        self.notify_parent_moved();
        !self.closed.get()
    }

    fn reparent(&self, outer: HWND, parent: HWND) -> bool {
        self.release_keyboard();
        self.set_visible(false);
        self.clear_menu_after_dismissal();
        self.superseded_by.take();
        self.frame.set(None);
        // SAFETY: only the live host or its current clip is moved, on their creating thread.
        if self.closed.get() || (outer != self.hwnd && self.parent_window() != Some(outer))
            || unsafe { SetParent(outer, Some(parent)) }.is_err() || self.closed.get()
        {
            return false;
        }
        self.parent.set(parent);
        self.focus_request_generation.take();
        self.parent_moves.take();
        self.owner.set(None);
        true
    }

    // A COM method can pump window messages. Release the RefCell borrow before calling one so
    // re-entrant destruction can take the controller and close it.
    fn live_controller(&self) -> Option<ICoreWebView2Controller> {
        if self.closed.get() { None } else { self.controller.borrow().clone() }
    }

    fn live_webview(&self) -> Option<ICoreWebView2> {
        if self.closed.get() { None } else { self.webview.borrow().clone() }
    }

    pub(super) fn read_scope(&self, resource: bool) -> ReadScope {
        ReadScope { closed: self.closed.clone(), content: resource.then(|| Arc::downgrade(&self.reads.borrow())) }
    }

    fn notify_parent_moved(&self) {
        if let Some(controller) = self.live_controller() {
            // SAFETY: the observer runs on this live controller's UI thread.
            let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
        }
    }

    fn has_keyboard(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        #[cfg(test)]
        if let Some(keyboard) = &self.test_keyboard {
            return keyboard.get();
        }
        // SAFETY: plain window queries on the child window's thread.
        unsafe {
            let focused = GetFocus();
            !focused.is_invalid() && (focused == self.hwnd || IsChild(self.hwnd, focused).as_bool())
        }
    }

    fn in_foreground(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        // SAFETY: plain window queries on the child window's thread.
        unsafe {
            let foreground = GetForegroundWindow();
            !foreground.is_invalid() && self.parent.get() == foreground && GetAncestor(self.hwnd, GA_ROOT) == foreground && IsWindowEnabled(foreground).as_bool()
                && IsWindowVisible(self.hwnd).as_bool() && IsWindowEnabled(self.hwnd).as_bool()
        }
    }

    fn focus_request(&self) -> Option<u64> {
        self.focus_request_generation.borrow().as_ref().map(|read| read())
    }

    /// GPUI can request focus before Win32 has taken it back from the child.
    fn owns_focus_request(&self) -> bool {
        !self.closed.get() && self.focus_request().is_some_and(|generation| self.focused_at.get() == Some(generation))
    }

    fn accepts_input(&self) -> bool {
        !self.menu_clip.blocked.get() && self.superseded_by.borrow().is_none() && self.owns_focus_request() && self.has_keyboard() && self.in_foreground()
    }

    fn invalidate_input(&self) {
        self.input_generation.set(self.input_generation.get().wrapping_add(1));
    }

    pub(crate) fn input_generation(&self) -> u64 {
        self.input_generation.get()
    }

    pub(super) fn event_scope(&self, channel: &str) -> Option<EventScope> {
        let scope = match channel {
            "did-focus" | "did-keydown" | "did-keyup" | "did-context-menu" => EventScope::Input(self.input_generation.get()),
            "did-click-link" => EventScope::Content(Arc::downgrade(&self.reads.borrow())),
            _ => EventScope::Child,
        };
        self.accepts_queued_event(&scope).then_some(scope)
    }

    pub(super) fn accepts_queued_event(&self, scope: &EventScope) -> bool {
        if self.closed.get() {
            return false;
        }
        let generation = match scope {
            EventScope::Child => return true,
            EventScope::Content(content) => return content.strong_count() != 0,
            EventScope::Input(generation) => *generation,
        };
        if generation != self.input_generation.get() {
            return false;
        }
        #[cfg(test)]
        if self.test_keyboard.is_some() {
            return self.has_keyboard() && self.owns_focus_request() && !self.menu_clip.blocked.get();
        }
        self.accepts_input()
    }

    fn move_to(&self, frame: RECT) -> bool {
        if self.closed.get() {
            return false;
        }
        let placed = place_frame(&self.frame, frame, || {
            move_window(self.hwnd, frame) && !self.closed.get()
                && self.live_controller().is_none_or(|controller| fit(&controller, frame)) && !self.closed.get()
        });
        if !placed {
            self.placement_failed();
        }
        placed
    }

    fn placement_failed(&self) {
        self.frame.set(None);
        self.set_visible(false);
        let clip = self.clip.borrow().upgrade();
        if let Some(clip) = clip {
            clip.hide();
        }
    }

    /// The child style is independent of whether an ancestor clip is currently shown.
    fn requested_visible(&self) -> bool {
        // SAFETY: the HWND is owned by this live host.
        unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) & WS_VISIBLE.0 as i32 != 0 }
    }

    /// Moving an editor between GPUI windows can leave its child HWND in the original window.
    pub(crate) fn belongs_to(&self, window: &Window) -> bool {
        if self.closed.get() {
            return false;
        }
        #[cfg(test)]
        if self.hwnd.is_invalid() {
            return self.test_window.get().or(self.owner.get()).is_none_or(|owner| owner == window.window_handle());
        }
        let parent = self.parent.get();
        // SAFETY: query this live child, including through a notebook clip.
        self.owner.get() == Some(window.window_handle()) && parent == gpui_hwnd(window) && unsafe { GetAncestor(self.hwnd, GA_ROOT) } == parent
    }

    /// A handoff may take focus from GPUI, never from another native child.
    pub(crate) fn can_receive_window_focus(&self, window: &Window) -> bool {
        if !self.placed.get() || self.menu_clip.blocked.get() || self.menu_clip.hidden.get() || !self.belongs_to(window) {
            return false;
        }
        #[cfg(test)]
        if self.test_keyboard.is_some() {
            return true;
        }
        // SAFETY: compare the calling thread's focused HWND with this live child's root.
        self.in_foreground() && (self.has_keyboard() || unsafe { GetFocus() } == self.parent.get())
    }

    fn parent_window(&self) -> Option<HWND> {
        if self.closed.get() {
            return None;
        }
        // SAFETY: the live child and GPUI windows are on this thread.
        unsafe { GetParent(self.hwnd) }.ok()
    }

    /// WebView2 floats above GPUI. Let GPUI draw only through the menu rectangles and receive
    /// outside clicks to dismiss the menu, leaving the rest of each panel visible.
    pub(crate) fn clip_menus(&self, window: &Window, menus: &[Bounds<Pixels>]) {
        #[cfg(test)]
        if self.hwnd.is_invalid() {
            return;
        }
        if menus.is_empty() && !self.menu_clip.blocked.get() && self.menu_clip.region.borrow().is_none() {
            return;
        }
        self.clip_menus_for_hwnd(gpui_hwnd(window), window.scale_factor(), menus);
    }

    fn clip_menus_for_hwnd(&self, parent: HWND, scale: f32, menus: &[Bounds<Pixels>]) {
        if self.closed.get() {
            return;
        }
        let Some(frame) = self.frame.get() else { return };
        let open = !menus.is_empty() && self.parent_window() == Some(parent);
        let holes = menus.iter().filter_map(|menu| menu_cutout(frame, physical_at_scale(scale, *menu)));
        let was_hidden = self.menu_clip.hidden.get();
        self.menu_clip.update(open, frame, holes, |enabled| {
            if self.closed.get() {
                return;
            }
            self.invalidate_input();
            // SAFETY: this live child belongs to the host on the window thread.
            let _ = unsafe { EnableWindow(self.hwnd, enabled) };
        }, |holes| self.apply_region(frame, holes));
        if was_hidden != self.menu_clip.hidden.get() {
            self.sync_visibility();
        }
    }

    fn clip_notification(&self, hole: Option<RECT>) -> bool {
        let Some(frame) = self.frame.get() else { return false };
        self.menu_clip.update_notification(hole, |holes| self.apply_region(frame, holes))
    }

    fn apply_region(&self, frame: RECT, holes: &[RECT]) -> bool {
        if holes.is_empty() {
            // SAFETY: remove the system-owned region from this live host's child.
            return unsafe { SetWindowRgn(self.hwnd, None, true) } != 0;
        }
        let full = RECT { left: 0, top: 0, right: frame.right - frame.left, bottom: frame.bottom - frame.top };
        set_region(self.hwnd, &[full], holes)
    }

    /// A menu command can request focus before the next paint. Retry a transient clear
    /// immediately rather than moving focus into a disabled child.
    /// `menu_return` marks the menu's own focus return, which belongs to the document that
    /// opened the menu. An explicit panel focus request belongs to the panel.
    pub(crate) fn clear_menu_for_focus(&self, window: &Window, menu_return: bool) -> bool {
        if !self.belongs_to(window) {
            return false;
        }
        // SAFETY: GetFocus queries this UI thread. The handle is only compared, never dereferenced.
        let previous = unsafe { GetFocus() };
        self.clip_menus(window, &[]);
        if self.menu_clip.blocked.get() {
            self.clip_menus(window, &[]);
        }
        let blocked = self.menu_clip.blocked.get();
        self.menu_clip.cancel_focus();
        self.menu_clip.pending_focus.set(blocked.then_some((previous, window.focus_request_generation())));
        self.menu_clip.menu_return.set(blocked && menu_return);
        !blocked
    }

    pub(crate) fn cancel_pending_focus_for(&self, target: &View) {
        if self.parent_window().is_some_and(|parent| Some(parent) == target.parent_window()) {
            self.menu_clip.cancel_focus();
            self.superseded_by.replace((self.hwnd != target.hwnd).then(|| Rc::downgrade(target)));
        }
    }

    // A sibling can lose and regain the same HWND before the next page poll. Cancel
    // its superseding request on the native transition, before a retry paint can steal focus.
    fn got_focus(&self, generation: u64) {
        self.invalidate_input();
        self.focused_at.set(Some(generation));
        self.got_focus.set(Some(generation));
        if let Some(target) = self.superseded_by.take().and_then(|host| host.upgrade())
            && !target.closed.get() && self.parent_window().is_some_and(|parent| Some(parent) == target.parent_window())
        {
            target.menu_clip.cancel_focus();
        }
    }

    /// A page report can arrive before render consumes GotFocus or after it blurred GPUI.
    /// Even a request for the already focused GPUI handle supersedes an earlier native click.
    pub(crate) fn accepts_report(&self, has_keyboard: bool, gpui_focused: bool, generation: u64) -> bool {
        !self.closed.get() && !self.menu_clip.blocked.get() && has_keyboard && self.superseded_by.borrow().is_none()
            && self.got_focus.get().map_or(!gpui_focused, |native| native == generation)
    }

    /// Clear the original child's clip even if the panel moved. An empty clip
    /// uses no coordinates from the dispatch window and never requests focus.
    pub(crate) fn clear_menu_after_dismissal(&self) {
        self.menu_clip.cancel_menu_return();
        if !self.menu_clip.blocked.get() && self.menu_clip.region.borrow().is_none() {
            return;
        }
        let Some(parent) = self.parent_window() else { return };
        self.clip_menus_for_hwnd(parent, 1., &[]);
        if self.menu_clip.blocked.get() {
            self.clip_menus_for_hwnd(parent, 1., &[]);
        }
    }

    /// A content refresh replaced the document in this host.
    pub(crate) fn document_replaced(&self) {
        self.menu_clip.cancel_menu_return();
    }

    pub(crate) fn restore_pending_focus(&self, window: &Window, cx: &gpui::App) {
        if self.menu_clip.pending_focus.get().is_none() {
            return;
        }
        // Another editor or native child may have taken focus during the retries.
        // SAFETY: GetFocus queries the calling thread only.
        let current = unsafe { GetFocus() };
        let eligible = !self.closed.get() && self.placed.get() && window.is_window_active()
            && window.focused(cx).is_none() && self.belongs_to(window) && self.menu_clip.focus_unchanged(current, gpui_hwnd(window), window.focus_request_generation());
        self.menu_clip.restore_focus(eligible, || self.move_focus());
    }

    pub(crate) fn retry_menu_clip(&self) -> bool {
        self.menu_clip.retry_next_frame()
    }

    pub(crate) fn schedule_menu_retry(&self) -> bool {
        self.menu_clip.schedule_retry()
    }

    pub(crate) fn take_menu_retry(&self) -> bool {
        !self.closed.get() && self.menu_clip.take_retry()
    }

    fn move_focus(&self) {
        if !self.menu_clip.blocked.get() && self.in_foreground() && let Some(controller) = self.live_controller() {
            // SAFETY: a live controller on its thread.
            let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }
    }

    fn lost_focus(&self) {
        self.invalidate_input();
        self.got_focus.set(None);
        self.focused_at.set(None);
    }

    fn release_keyboard(&self) {
        self.menu_clip.cancel_focus();
        self.lost_focus();
        #[cfg(test)]
        if let Some(keyboard) = &self.test_keyboard {
            keyboard.set(false);
            return;
        }
        if self.has_keyboard() && self.in_foreground() {
            // SAFETY: the root is the live foreground GPUI window owning this child.
            let _ = unsafe { SetFocus(Some(self.parent.get())) };
        }
    }

    fn set_visible(&self, visible: bool) {
        self.placed.set(visible);
        self.sync_visibility();
    }

    fn sync_visibility(&self) {
        let visible = self.placed.get() && !self.menu_clip.hidden.get();
        if self.closed.get() {
            return;
        }
        // SAFETY: as in `move_to`.
        unsafe {
            if self.requested_visible() == visible {
                return;
            }
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
        if let Some(controller) = self.live_controller() {
            // SAFETY: a controller of this host, on its thread.
            let _ = unsafe { controller.SetIsVisible(visible) };
        }
    }
}

/// A failed controller resize can follow a successful HWND move. Neither the old nor
/// the requested bounds are then safe to reuse without a fresh placement.
fn place_frame(cache: &Cell<Option<RECT>>, frame: RECT, apply: impl FnOnce() -> bool) -> bool {
    if cache.get() == Some(frame) {
        return true;
    }
    cache.set(None);
    let placed = apply();
    if placed {
        cache.set(Some(frame));
    }
    placed
}

fn move_window(hwnd: HWND, frame: RECT) -> bool {
    // SAFETY: the caller checked that the child is live on this window thread.
    unsafe { SetWindowPos(hwnd, None, frame.left, frame.top, frame.right - frame.left, frame.bottom - frame.top, SWP_NOACTIVATE | SWP_NOZORDER) }.is_ok()
}

/// The controller over all of its host, whose origin `frame` is.
fn fit(controller: &ICoreWebView2Controller, frame: RECT) -> bool {
    // SAFETY: a live controller on its thread.
    unsafe {
        if controller.SetBounds(RECT { left: 0, top: 0, right: frame.right - frame.left, bottom: frame.bottom - frame.top }).is_err() {
            return false;
        }
        let _ = controller.NotifyParentWindowPositionChanged();
        true
    }
}

pub(super) struct Native {
    host: Rc<Host>,
}

impl Native {
    pub(super) fn new(window: &Window, resources: Rc<Resources>, url: String) -> Self {
        let host = Rc::new(Host::new(gpui_hwnd(window)));
        let _ = resources.child.set(Rc::downgrade(&host));
        host.pending_creation.replace(Some((resources, url)));
        host.bind_window(window);
        Self { host }
    }

    #[cfg(test)]
    pub(super) fn for_focus_test(got_focus: Rc<Cell<Option<u64>>>, keyboard: Rc<Cell<bool>>) -> Self {
        Self { host: Rc::new(Host { got_focus, test_keyboard: Some(keyboard), ..Host::default() }) }
    }

    pub(super) fn reattach(&self, window: &Window) -> bool {
        self.host.reattach(self.host.hwnd, window)
    }

    pub(super) fn take_native_focus(&self, window: &Window) -> bool {
        !self.host.closed.get() && self.host.got_focus.take() == Some(window.focus_request_generation()) && self.host.superseded_by.borrow().is_none()
    }

    pub(super) fn menu_blocks_input(&self) -> bool {
        self.host.menu_clip.blocked.get()
    }

    pub(super) fn cancel_resource_reads(&self) {
        self.host.invalidate_input();
        self.host.reads.replace(Arc::new(()));
    }

    pub(super) fn view(&self) -> View {
        self.host.clone()
    }

    pub(super) fn hide(&self) {
        self.release_keyboard();
        self.host.set_visible(false);
    }

    /// Gives the WebView2 the keyboard, as a click into it does.
    pub(super) fn take_keyboard(&self) {
        if self.host.closed.get() || self.menu_blocks_input() {
            return;
        }
        #[cfg(test)]
        if let Some(keyboard) = &self.host.test_keyboard {
            if !keyboard.replace(true) && let Some(generation) = self.host.focus_request() {
                self.host.got_focus(generation);
            }
            return;
        }
        if self.has_keyboard() {
            return;
        }
        self.host.move_focus();
    }

    /// Gives the keyboard back to GPUI's window.
    pub(super) fn release_keyboard(&self) {
        self.host.release_keyboard();
    }

    /// Whether the host window or a window inside it, WebView2's, has the keyboard.
    pub(super) fn has_keyboard(&self) -> bool {
        self.host.has_keyboard()
    }

    /// WebView2's DevTools window.
    pub(super) fn open_inspector(&self) {
        if let Some(webview) = self.host.live_webview() {
            // SAFETY: a live webview on its thread.
            let _ = unsafe { webview.OpenDevToolsWindow() };
        }
    }

    /// Runs `script` in the host page; before WebView2 made the webview there is no page to run it in, as on macOS
    /// before the host page loaded.
    pub(super) fn evaluate(&self, script: &str) {
        if let Some(webview) = self.host.live_webview() {
            // SAFETY: a live webview on its thread.
            let _ = unsafe { webview.ExecuteScript(&HSTRING::from(script), None::<&ICoreWebView2ExecuteScriptCompletedHandler>) };
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        self.release_keyboard();
        let destroy = self.host.closed.close();
        self.host.parent_moves.take();
        self.host.pending_creation.take();
        #[cfg(test)]
        if self.host.test_keyboard.is_some() {
            return;
        }
        self.host.webview.take();
        if let Some(controller) = self.host.controller.take() {
            // SAFETY: the controller is this webview's; Close releases its handlers and browser process share.
            let _ = unsafe { controller.Close() };
        }
        if destroy {
            destroy_child(self.host.hwnd, &self.host.closed);
        }
    }
}

/// The menu and its activation callback share a single use. The original controller,
/// document and window must all survive until the selected Paste command runs.
#[derive(Clone)]
pub(crate) struct MenuPaste(Rc<Cell<Option<PasteTarget>>>);

struct PasteTarget {
    resources: std::rc::Weak<Resources>,
    window: gpui::AnyWindowHandle,
    scope: ReadScope,
}

impl Webview {
    pub(crate) fn is_ready(&self) -> bool {
        self.pending.is_none()
    }

    #[cfg(test)]
    pub(crate) fn for_event_test(id: &str, window: &Window, events: futures::channel::mpsc::UnboundedSender<super::WebviewEvent>) -> Self {
        let mut page = Self::for_focus_test(id, Rc::default(), Rc::new(Cell::new(true)));
        Rc::get_mut(&mut page.resources).unwrap().events = events;
        page.pending = Some(Vec::new());
        page.native.host.bind_window(window);
        page.native.host.got_focus(window.focus_request_generation());
        page
    }

    #[cfg(test)]
    pub(crate) fn receive_for_test(&self, text: &str) {
        self.resources.receive(text);
    }

    pub(crate) fn menu_paste(&self) -> Option<MenuPaste> {
        let host = &self.native.host;
        if !host.accepts_input() {
            return None;
        }
        let target = PasteTarget { resources: Rc::downgrade(&self.resources), window: host.window()?, scope: host.read_scope(true) };
        Some(MenuPaste(Rc::new(Cell::new(Some(target)))))
    }
}

impl MenuPaste {
    /// A panel's menu has already restored focus or deliberately declined to do so.
    pub(crate) fn run(&self) {
        if let Some(target) = self.0.take() {
            target.dispatch(None);
        }
    }

    /// The custom menu bar hides notebook and inset clips. Let a menu-free frame place
    /// the child before requesting its keyboard. A newer GPUI focus request wins.
    pub(crate) fn after_clip_placement(&self, window: &Window) {
        let Some(target) = self.0.take() else { return };
        if !target.scope.current() || !window.is_window_active() || window.window_handle() != target.window {
            return;
        }
        let focus = window.focus_request_generation();
        window.on_next_frame(move |window, cx| {
            if !target.scope.current() || !window.is_window_active() || focus != window.focus_request_generation() || window.focused(cx).is_some() {
                return;
            }
            window.on_next_frame(move |window, cx| {
                if window.is_window_active() && focus == window.focus_request_generation() && window.focused(cx).is_none() {
                    target.dispatch(Some(focus));
                }
            });
        });
    }
}

impl PasteTarget {
    fn dispatch(self, restore_after_clip: Option<u64>) {
        let Some(resources) = self.resources.upgrade() else { return };
        let Some(host) = resources.child.get().and_then(std::rc::Weak::upgrade) else { return };
        if self.scope.current() && host.window() == Some(self.window) {
            let _ = host.paste(&resources.host_url, restore_after_clip, &self.scope);
        }
    }
}

impl Host {
    /// WebView2 rejects document.execCommand('paste'). Dispatch the selected menu action to Blink,
    /// including image paste, only while this exact document owns the foreground keyboard.
    fn paste(&self, page: &url::Url, restore_after_clip: Option<u64>, scope: &ReadScope) -> windows::core::Result<()> {
        let Some(webview) = self.live_webview() else { return Ok(()) };
        // SAFETY: this menu's live controller, its webview and its parent are on this UI thread.
        // A null CDP completion handler is valid for fire-and-forget key events.
        unsafe {
            if !self.in_foreground() || self.menu_clip.blocked.get() || self.superseded_by.borrow().is_some() {
                return Ok(());
            }
            if let Some(focus) = restore_after_clip && !self.has_keyboard() {
                if GetFocus() != self.parent.get() || self.focus_request() != Some(focus) {
                    return Ok(());
                }
                self.move_focus();
            }
            if !self.accepts_input() {
                return Ok(());
            }
            let mut source = PWSTR::null();
            webview.Source(&mut source)?;
            if !is_host_page(page, &take_pwstr(source)) || !scope.current() || !self.accepts_input()
                || restore_after_clip.is_some_and(|generation| self.focus_request() != Some(generation))
            {
                return Ok(());
            }
            let down = r#"{"type":"rawKeyDown","modifiers":2,"windowsVirtualKeyCode":86,"key":"v","code":"KeyV","commands":["paste"]}"#;
            let up = r#"{"type":"keyUp","modifiers":2,"windowsVirtualKeyCode":86,"key":"v","code":"KeyV"}"#;
            let method = HSTRING::from("Input.dispatchKeyEvent");
            webview.CallDevToolsProtocolMethod(&method, &HSTRING::from(down), None::<&ICoreWebView2CallDevToolsProtocolMethodCompletedHandler>)?;
            if scope.current() {
                webview.CallDevToolsProtocolMethod(&method, &HSTRING::from(up), None::<&ICoreWebView2CallDevToolsProtocolMethodCompletedHandler>)?;
            }
        }
        Ok(())
    }
}

/// Makes the environment, then the controller in `host`, then loads `url` once the bridge script is in place.
fn create(host: Rc<Host>, resources: Rc<Resources>, url: String, executor: gpui::ForegroundExecutor) {
    let folder = data_folder();
    let created = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, environment| {
        result.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))?;
        let environment = environment.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        if host.closed.get() {
            return Ok(());
        }
        let hwnd = host.hwnd;
        let controller_environment = environment.clone();
        let made = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
            result.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))?;
            let controller = controller.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let cleanup = controller.clone();
            attach(&host, &controller_environment, controller, resources, url, executor).inspect_err(|error| {
                // SAFETY: a failed setup must release even the handlers registered before the error.
                let _ = unsafe { cleanup.Close() };
                eprintln!("[webview] WebView2: {error}");
            })
        }));
        // SAFETY: the host window is alive: `closed` is not set.
        unsafe { environment.CreateCoreWebView2Controller(hwnd, &made) }.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
    }));
    let options: ICoreWebView2EnvironmentOptions = environment_options().into();
    // SAFETY: the completion handler runs on this thread from GPUI's message loop.
    if let Err(error) = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, Some(&options), &created) } {
        eprintln!("[webview] WebView2: {error}");
    }
}

/// All views sharing the profile register the same scheme. Each request handler checks its own authority.
fn environment_options() -> CoreWebView2EnvironmentOptions {
    let scheme = CoreWebView2CustomSchemeRegistration::new(HOST_SCHEME.to_string());
    // SAFETY: `scheme` is owned exclusively here before it is handed to `options`.
    unsafe {
        scheme.set_treat_as_secure(true);
        scheme.set_has_authority_component(true);
        scheme.set_allowed_origins(vec!["*".to_string()]);
    }
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: `options` is owned exclusively here before it is handed to WebView2.
    unsafe {
        options.set_scheme_registrations(vec![Some(scheme.into())]);
    }
    options
}

/// WebView2's profile, beside the app's other per-machine data: `%LOCALAPPDATA%\<nameShort>\WebView2`. Without
/// LOCALAPPDATA the empty folder is WebView2's own default, beside the executable.
fn data_folder() -> HSTRING {
    match std::env::var_os("LOCALAPPDATA") {
        Some(local) => HSTRING::from(PathBuf::from(local).join(crate::product::name_short()).join("WebView2").as_os_str()),
        None => HSTRING::new(),
    }
}

fn attach(host: &Rc<Host>, environment: &ICoreWebView2Environment, controller: ICoreWebView2Controller, resources: Rc<Resources>, url: String, executor: gpui::ForegroundExecutor) -> windows::core::Result<()> {
    // SAFETY: WebView2 calls on GPUI's main thread, the thread of every object here.
    unsafe {
        if host.closed.get() {
            return controller.Close();
        }
        // The page background shows until the host page paints, as the transparent iframe does upstream.
        controller.cast::<ICoreWebView2Controller2>()?.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 })?;
        let webview = controller.CoreWebView2()?;
        let settings = webview.Settings()?;
        settings.SetIsStatusBarEnabled(false)?;
        // Chromium's own keys (Ctrl+F, Ctrl+P, F5) stay off, as in Electron's webview; editing keys still work.
        settings.cast::<ICoreWebView2Settings3>()?.SetAreBrowserAcceleratorKeysEnabled(false)?;

        // A filter's `*` matches any text, `/` included: the handler checks the scheme and host itself.
        for filter in [format!("{HOST_SCHEME}://*/*"), format!("https://*.{RESOURCE_AUTHORITY}/*")] {
            // The resources load in the host page's content iframe, which only source kinds (ICoreWebView2_22) reach.
            match webview.cast::<ICoreWebView2_22>() {
                Ok(webview) => webview.AddWebResourceRequestedFilterWithRequestSourceKinds(&HSTRING::from(filter), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL)?,
                Err(_) => webview.AddWebResourceRequestedFilter(&HSTRING::from(filter), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
            }
        }
        let mut token = 0;
        // Record the generation in the current parent and supersede any older sibling request.
        let focused = Rc::downgrade(host);
        controller.add_GotFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                if let Some(host) = focused.upgrade().filter(|host| host.has_keyboard() && host.in_foreground())
                    && let Some(generation) = host.focus_request()
                {
                    host.got_focus(generation);
                }
                Ok(())
            })),
            &mut token,
        )?;
        let blurred = Rc::downgrade(host);
        controller.add_LostFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                if let Some(host) = blurred.upgrade().filter(|host| !host.closed.get()) {
                    host.lost_focus();
                }
                Ok(())
            })),
            &mut token,
        )?;
        let requested_environment = environment.clone();
        let requested_resources = resources.clone();
        let requested_host = Rc::downgrade(host);
        webview.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let Some(host) = requested_host.upgrade().filter(|host| !host.closed.get()) else {
                    return respond(&requested_environment, &args, (401, Vec::new(), Vec::new()));
                };
                answer(&requested_environment, &requested_resources, &host, &executor, args).inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
            })),
            &mut token,
        )?;
        let permission_host = Rc::downgrade(host);
        let page = resources.host_url.clone();
        webview.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(move |sender, args| {
                let (Some(sender), Some(args), Some(host)) = (sender, args, permission_host.upgrade()) else { return Ok(()) };
                let mut kind = Default::default();
                args.PermissionKind(&mut kind)?;
                if kind != COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ || host.closed.get() {
                    return Ok(());
                }
                // app.ts permits a webview clipboard read. If this runtime cannot scope the decision
                // to one request, keep the ordinary WebView2 policy.
                let Ok(scope) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() else { return Ok(()) };
                scope.SetSavesInProfile(false)?;
                let mut initiated = windows::core::BOOL::default();
                args.IsUserInitiated(&mut initiated)?;
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let requester = take_pwstr(uri);
                let mut source = PWSTR::null();
                sender.Source(&mut source)?;
                if allows_clipboard_read(&page, &take_pwstr(source), &requester, initiated.as_bool(), host.accepts_input()) {
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        let message_host = Rc::downgrade(host);
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                let (Some(sender), Some(args), Some(host)) = (sender, args, message_host.upgrade()) else { return Ok(()) };
                if host.closed.get() {
                    return Ok(());
                }
                let mut source = PWSTR::null();
                args.Source(&mut source)?;
                // This is the top-level WebMessageReceived event. Check which page sent it.
                if !is_host_page(&resources.host_url, &take_pwstr(source)) {
                    return Ok(());
                }
                let mut current = PWSTR::null();
                sender.Source(&mut current)?;
                if !is_host_page(&resources.host_url, &take_pwstr(current)) {
                    return Ok(());
                }
                let mut text = PWSTR::null();
                if args.TryGetWebMessageAsString(&mut text).is_err() {
                    return Ok(());
                }
                resources.receive(&take_pwstr(text));
                Ok(())
            })),
            &mut token,
        )?;

        // `window.open` gets no window, as WKWebView and WebKitGTK give none without a delegate; links go through the
        // host page's `did-click-link`.
        webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| match args {
                Some(args) => args.SetHandled(true),
                None => Ok(()),
            })),
            &mut token,
        )?;

        // A host page that fails to load posts nothing, so the workbench would wait on it without a word.
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut success = windows::core::BOOL::default();
                args.IsSuccess(&mut success)?;
                if !success.as_bool() {
                    let mut status = Default::default();
                    args.WebErrorStatus(&mut status)?;
                    eprintln!("[webview] WebView2: navigation failed, COREWEBVIEW2_WEB_ERROR_STATUS {}", status.0);
                }
                Ok(())
            })),
            &mut token,
        )?;

        // A crashed or killed browser or renderer process posts nothing either.
        webview.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = Default::default();
                args.ProcessFailedKind(&mut kind)?;
                eprintln!("[webview] WebView2: process failed, COREWEBVIEW2_PROCESS_FAILED_KIND {}", kind.0);
                Ok(())
            })),
            &mut token,
        )?;

        let loading = webview.clone();
        let closed = host.closed.clone();
        let added = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _| {
            if closed.get() {
                return Ok(());
            }
            result?;
            loading.Navigate(&HSTRING::from(url)).inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
        }));
        webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(bridge_script()), &added)?;

        if let Some(frame) = host.frame.get() && !host.closed.get() && !fit(&controller, frame) {
            host.placement_failed();
        }
        if host.closed.get() {
            return controller.Close();
        }
        controller.SetIsVisible(host.requested_visible())?;
        if host.closed.get() {
            return controller.Close();
        }
        *host.webview.borrow_mut() = Some(webview);
        *host.controller.borrow_mut() = Some(controller);
    }
    Ok(())
}

/// BRIDGE_SCRIPT posts through WebKit's message handler. WebView2 runs document-created scripts in
/// every frame, so install the shim and the bridge only in the top frame.
fn bridge_script() -> String {
    format!("if (window === window.top) {{ window.webkit = {{ messageHandlers: {{ {MESSAGE_HANDLER}: {{ postMessage: message => window.chrome.webview.postMessage(message) }} }} }}; {BRIDGE_SCRIPT} }}")
}

/// A deferral holds a request until the worker or extension file service answers.
fn answer(environment: &ICoreWebView2Environment, resources: &Resources, child: &Host, executor: &gpui::ForegroundExecutor, args: ICoreWebView2WebResourceRequestedEventArgs) -> windows::core::Result<()> {
    // SAFETY: the event's objects on WebView2's thread.
    unsafe {
        let request = args.Request()?;
        let mut uri = PWSTR::null();
        request.Uri(&mut uri)?;
        let uri = take_pwstr(uri);
        if uri.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(HOST_SCHEME)) {
            let mut method = PWSTR::null();
            request.Method(&mut method)?;
            let file = match resources.host_file(&take_pwstr(method), &uri) {
                Ok(file) => file,
                Err(status) => return respond(environment, &args, (status, Vec::new(), Vec::new())),
            };
            let scope = child.read_scope(false);
            let reply = defer_response(environment, args, scope.clone())?;
            read_off_thread(executor, scope, move |_| read_host_file(&file), reply);
            return Ok(());
        }
        let Some((host, path, query)) = webview_url_parts(&uri) else { return Ok(()) };
        // Another host the filter's `*` matched gets no response and goes to the network.
        if !is_subdomain(&host, RESOURCE_AUTHORITY) {
            return Ok(());
        }
        let mut range = PWSTR::null();
        let range = request.Headers()?.GetHeader(w!("Range"), &mut range).ok().map(|()| take_pwstr(range));
        let scope = child.read_scope(true);
        let reply = defer_response(environment, args, scope.clone())?;
        if let ServePlan::File { file, respond } = resources.plan_serve("https", &host, &path, &query, range, reply) {
            read_off_thread(executor, scope, move |scope| file.read(|| scope.current()), respond);
        }
        Ok(())
    }
}

/// Only the file operation and its result cross threads. GPUI wakes its own foreground queue, so no
/// private window message, retry loop or per-request thread is needed.
fn read_off_thread(executor: &gpui::ForegroundExecutor, scope: ReadScope, read: impl FnOnce(&ReadScope) -> Response + Send + 'static, reply: impl FnOnce(Response) + 'static) {
    let task = executor.background_executor().spawn(async move {
        if scope.current() { read(&scope) } else { (401, Vec::new(), Vec::new()) }
    });
    executor.spawn(async move { reply(task.await) }).detach();
}

/// Always complete the deferral on the controller's thread, even when a provider drops its reply.
/// A root or content change while the file was being read must not deliver the old bytes.
struct DeferredResponse {
    environment: ICoreWebView2Environment,
    args: ICoreWebView2WebResourceRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
    scope: ReadScope,
    response: Option<Response>,
}

fn defer_response(environment: &ICoreWebView2Environment, args: ICoreWebView2WebResourceRequestedEventArgs, scope: ReadScope) -> windows::core::Result<impl FnOnce(Response) + use<>> {
    // SAFETY: this is called during WebResourceRequested, on its UI thread.
    let deferral = unsafe { args.GetDeferral()? };
    let mut pending = DeferredResponse { environment: environment.clone(), args, deferral, scope, response: None };
    Ok(move |response| {
        pending.response = Some(response);
        drop(pending);
    })
}

impl Drop for DeferredResponse {
    fn drop(&mut self) {
        if let Some(result) = self.scope.response(self.response.take()) {
            let _ = respond(&self.environment, &self.args, result).inspect_err(|error| eprintln!("[webview] WebView2: {error}"));
        }
        // SAFETY: only the foreground callback owns the deferral and this is its sole completion.
        let _ = unsafe { self.deferral.Complete() };
    }
}

/// The response to a WebResourceRequested event. WebView2 never finishes a navigation whose response has an empty
/// reason phrase, so it gets the status's standard one.
fn respond(environment: &ICoreWebView2Environment, args: &ICoreWebView2WebResourceRequestedEventArgs, (status, headers, body): Response) -> windows::core::Result<()> {
    // One header per `\n`, as WebView2's samples and wry join them.
    let headers: String = headers.iter().map(|(key, value)| format!("{key}: {value}\n")).collect();
    // SAFETY: the event's objects on WebView2's thread; the stream copies `body`.
    unsafe {
        let stream = SHCreateMemStream(Some(&body));
        let response = environment.CreateWebResourceResponse(stream.as_ref(), status.into(), &HSTRING::from(reason(status)), &HSTRING::from(headers))?;
        args.SetResponse(&response)
    }
}

/// Shows `view` over `bounds`, in GPUI window coordinates.
pub fn place(view: &View, window: &Window, bounds: Bounds<Pixels>, _cx: &mut gpui::App) {
    #[cfg(test)]
    if view.hwnd.is_invalid() {
        view.placed.set(view.belongs_to(window) && !bounds.is_empty());
        return;
    }
    if view.reattach(view.hwnd, window) && view.move_to(physical(window, bounds)) {
        view.set_visible(true);
    }
}

pub(super) type PhysicalRect = RECT;

/// As for menus, round the absolute child and list independently before converting to child coordinates.
pub(super) fn notification_cutout(scale: f32, frame: Bounds<Pixels>, list: Bounds<Pixels>) -> Option<PhysicalRect> {
    // physical_at_scale gives a placed HWND at least one pixel even when there is no visible content.
    if frame.is_empty() || list.is_empty() {
        return None;
    }
    menu_cutout(physical_at_scale(scale, frame), physical_at_scale(scale, list))
}

/// Leave the WebView2 controller visible and focused. A window region excludes both painting and input.
/// For a clipped page the parent HWND owns the input region, including the notebook find widget.
pub(super) fn clip_overlay(view: &View, clip: Option<&ClipView>, hole: Option<PhysicalRect>) -> bool {
    if view.closed.get() || view.hwnd.is_invalid() {
        return true;
    }
    if let Some(clip) = clip {
        clip.update_region(hole)
    } else {
        view.clip_notification(hole)
    }
}

/// Each writer contributes holes to the same window region. A passive notification never disables
/// the child or changes menu focus. Only successful writes become the other writer's starting point.
fn with_notification(holes: &[RECT], notice: Option<RECT>, apply: impl FnOnce(&[RECT]) -> bool) -> bool {
    let Some(notice) = notice else { return apply(holes) };
    match holes {
        [] => apply(&[notice]),
        [one] => apply(&[*one, notice]),
        _ => {
            let mut combined = Vec::with_capacity(holes.len() + 1);
            combined.extend_from_slice(holes);
            combined.push(notice);
            apply(&combined)
        }
    }
}

type ClipShape = (Vec<RECT>, Option<RECT>);

#[derive(Default)]
struct ClipRegion {
    /// Hit rectangles and notebook find widget accepted by Windows, and the most recent request.
    shape: Option<ClipShape>,
    pending: Option<ClipShape>,
    notification: Option<RECT>,
}

impl ClipRegion {
    fn request(&mut self, shape: ClipShape) {
        self.pending = (self.shape.as_ref() != Some(&shape)).then_some(shape);
    }

    fn update(&mut self, notice: Option<RECT>, apply: impl FnOnce(&[RECT], &[RECT]) -> bool) -> bool {
        let Some((rects, find)) = self.pending.as_ref().or(self.shape.as_ref()) else { return false };
        if self.pending.is_none() && self.notification == notice {
            return true;
        }
        if !with_notification(find.as_slice(), notice, |holes| apply(rects, holes)) {
            return false;
        }
        if let Some(shape) = self.pending.take() {
            self.shape = Some(shape);
        }
        self.notification = notice;
        true
    }
}

/// The notebook's back layer webview (backLayerWebView.ts) lies behind the cells upstream; here it floats over GPUI's
/// layer, so a clip window holds it: it shows the webview inside the notebook list only, and over its outputs and
/// markdown previews only, where presses reach it; GPUI's cells show and take presses everywhere else. One window
/// region does both, where Linux has an input shape beside the drawn one.
pub struct ClipView {
    hwnd: HWND,
    host: Rc<Host>,
    frame: Cell<Option<RECT>>,
    visible: Cell<bool>,
    removed: Closed,
    shown: Cell<bool>,
    region: RefCell<ClipRegion>,
}

impl ClipView {
    pub(super) fn belongs_to(&self, window: &Window) -> bool {
        !self.removed.get() && self.host.belongs_to(window)
    }

    pub fn hide(&self) {
        self.visible.set(false);
        self.show_clip(false);
    }

    /// Keep a failed region hidden even while the layout still asks to show the clip.
    fn show_clip(&self, show: bool) {
        if self.removed.get() || self.shown.replace(show) == show {
            return;
        }
        if !show {
            self.host.invalidate_input();
        }
        // SAFETY: the live clip HWND belongs to this view on the window thread.
        let _ = unsafe { ShowWindow(self.hwnd, if show { SW_SHOWNA } else { SW_HIDE }) };
    }

    pub fn remove(&self) {
        if !self.removed.close() {
            return;
        }
        self.visible.set(false);
        self.host.clip.take();
        self.host.set_visible(false);
        if !self.host.closed.get() {
            // SAFETY: reparent the live host before destroying the clip so it survives until its own drop.
            let _ = unsafe { SetParent(self.host.hwnd, Some(self.host.parent.get())) };
            self.host.frame.set(None);
        }
        destroy_child(self.hwnd, &self.removed);
    }

    /// A hidden clip window over `window` holding `webview`.
    pub fn new(window: &Window, webview: &Webview) -> Retained<Self> {
        let parent = gpui_hwnd(window);
        let removed = Closed::default();
        let hwnd = child_window(parent, &removed);
        let host = &webview.native.host;
        // SAFETY: both windows are alive and of this thread after the closed check.
        if !host.closed.get() && unsafe { SetParent(host.hwnd, Some(hwnd)) }.is_ok() {
            host.frame.set(None);
            host.set_visible(true);
        } else if removed.close() {
            destroy_child(hwnd, &removed);
        }
        let clip = Rc::new(ClipView { hwnd, host: host.clone(), frame: Cell::default(), visible: Cell::default(), removed, shown: Cell::default(), region: RefCell::default() });
        host.clip.replace(Rc::downgrade(&clip));
        clip
    }

    pub(crate) fn reattach(&self, window: &Window) -> bool {
        if self.removed.get() || self.host.closed.get() {
            return false;
        }
        if self.host.window() != Some(window.window_handle()) {
            self.hide();
            self.frame.set(None);
            return self.host.reattach(self.hwnd, window);
        }
        true
    }

    /// Shows the clip over `bounds` in GPUI window coordinates, its webview at `webview` (relative to the clip's
    /// origin, as `hit_rects` are).
    pub fn place(&self, webview: &View, window: &Window, bounds: Bounds<Pixels>, webview_frame: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, _cx: &mut gpui::App) {
        if !Rc::ptr_eq(&self.host, webview) || !self.reattach(window) {
            return;
        }
        let frame = physical(window, bounds);
        if !place_frame(&self.frame, frame, || move_window(self.hwnd, frame) && !self.removed.get())
            || !webview.move_to(physical(window, webview_frame)) || self.removed.get() || webview.closed.get()
        {
            self.hide();
            return;
        }
        let rects: Vec<RECT> = hit_rects.into_iter().filter(|rect| !rect.is_empty()).map(|rect| physical(window, rect)).collect();
        let hole = hole.filter(|rect| !rect.is_empty()).map(|hole| physical(window, hole));
        // Apply the hit rectangles, the find widget and the notification in one native region.
        self.region.borrow_mut().request((rects, hole));
        self.visible.set(true);
        if !self.pending_region() {
            self.show_clip(true);
        }
        if self.removed.get() || webview.closed.get() {
            return;
        }
        webview.set_visible(true);
    }

    pub(super) fn pending_region(&self) -> bool {
        !self.removed.get() && self.region.borrow().pending.is_some()
    }

    fn update_region(&self, notice: Option<RECT>) -> bool {
        if self.removed.get() || self.host.closed.get() {
            return true;
        }
        let pending = self.pending_region();
        let accepted = self.region.borrow_mut().update(notice, |rects, holes| set_region(self.hwnd, rects, holes));
        if pending && self.visible.get() {
            self.show_clip(accepted);
        }
        accepted
    }
}

/// Input follows the menu even when Windows rejects a region change. Cache only the region
/// Windows accepted so a later paint can retry, including after dismissal.
#[derive(Default)]
struct MenuClip {
    blocked: Cell<bool>,
    hidden: Cell<bool>,
    failures: Cell<u8>,
    failed_clear: Cell<bool>,
    /// The native keyboard owner and GPUI request generation when the clear failed.
    pending_focus: Cell<Option<(HWND, u64)>>,
    /// The pending focus is the menu's return rather than an explicit panel focus request.
    menu_return: Cell<bool>,
    delayed_retry: Cell<bool>,
    region: RefCell<Option<(RECT, Vec<RECT>)>>,
    notification: Cell<Option<RECT>>,
}

impl MenuClip {
    fn focus_unchanged(&self, current: HWND, parent: HWND, generation: u64) -> bool {
        self.pending_focus.get().is_some_and(|(previous, requested)| generation == requested && (current == parent || current == previous))
    }

    fn cancel_focus(&self) {
        self.pending_focus.set(None);
        self.menu_return.set(false);
    }

    // A stale dismissal or a replacement loses only the menu's own focus return.
    fn cancel_menu_return(&self) {
        if self.menu_return.get() {
            self.cancel_focus();
        }
    }

    fn restore_focus(&self, eligible: bool, move_focus: impl FnOnce()) {
        if self.take_pending_focus(eligible) {
            move_focus();
        }
    }

    fn take_pending_focus(&self, eligible: bool) -> bool {
        if !eligible {
            self.cancel_focus();
        }
        let restore = !self.blocked.get() && self.pending_focus.take().is_some();
        if restore {
            self.menu_return.set(false);
        }
        restore
    }

    /// At most one timer is outstanding. Release its slot before the next paint so
    /// another failure can schedule a fresh retry without a tight redraw loop.
    fn schedule_retry(&self) -> bool {
        self.failures.get() > 3 && !self.delayed_retry.replace(true)
    }

    fn take_retry(&self) -> bool {
        self.delayed_retry.take() && self.hidden.get()
    }

    // Limit immediate redraws while Windows refuses the region.
    fn retry_next_frame(&self) -> bool {
        matches!(self.failures.get(), 1..=3)
    }

    fn update_notification(&self, notice: Option<RECT>, apply: impl FnOnce(&[RECT]) -> bool) -> bool {
        let region = self.region.borrow();
        let menus = region.as_ref().map_or(&[][..], |(_, holes)| holes.as_slice());
        if !with_notification(menus, notice, apply) {
            return false;
        }
        self.notification.set(notice);
        true
    }

    fn update(&self, open: bool, frame: RECT, holes: impl Iterator<Item = RECT>, enable: impl FnOnce(bool), apply: impl FnOnce(&[RECT]) -> bool) {
        if open {
            self.cancel_focus();
        }
        let next = open.then(|| (frame, holes.collect::<Vec<_>>())).filter(|(_, holes)| !holes.is_empty());
        let changed = *self.region.borrow() != next;
        let failed = changed && !with_notification(next.as_ref().map_or(&[], |(_, holes)| holes.as_slice()), self.notification.get(), apply);
        // A failed clear still leaves a native hole. Do not expose it or accept input through it.
        self.hidden.set(failed);
        let clearing = failed && next.is_none();
        if self.failed_clear.replace(clearing) != clearing || !failed {
            self.failures.set(0);
        }
        self.failures.set(if failed { self.failures.get().saturating_add(1) } else { 0 });
        let blocked = open || failed;
        if self.blocked.replace(blocked) != blocked {
            enable(!blocked);
        }
        if changed && !failed {
            self.region.replace(next);
        }
    }
}

fn menu_cutout(frame: RECT, menu: RECT) -> Option<RECT> {
    let left = frame.left.max(menu.left) - frame.left;
    let top = frame.top.max(menu.top) - frame.top;
    let right = frame.right.min(menu.right) - frame.left;
    let bottom = frame.bottom.min(menu.bottom) - frame.top;
    (left < right && top < bottom).then_some(RECT { left, top, right, bottom })
}

fn set_region(hwnd: HWND, rects: &[RECT], holes: &[RECT]) -> bool {
    // SAFETY: GDI regions this function owns until SetWindowRgn takes the combined one.
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        if region.is_invalid() {
            return false;
        }
        let combine = |rect: &RECT, mode| {
            let part = CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom);
            if part.is_invalid() {
                return false;
            }
            let result = CombineRgn(Some(region), Some(region), Some(part), mode);
            let _ = DeleteObject(part.into());
            result != RGN_ERROR
        };
        if rects.iter().all(|rect| combine(rect, RGN_OR)) && holes.iter().all(|hole| combine(hole, RGN_DIFF)) && SetWindowRgn(hwnd, Some(region), true) != 0 {
            return true;
        }
        let _ = DeleteObject(region.into());
        false
    }
}

impl Drop for ClipView {
    fn drop(&mut self) {
        self.remove();
    }
}

/// `bounds` in GPUI's logical pixels as the physical pixels Win32 places child windows in.
fn physical(window: &Window, bounds: Bounds<Pixels>) -> RECT {
    physical_at_scale(window.scale_factor(), bounds)
}

fn physical_at_scale(scale: f32, bounds: Bounds<Pixels>) -> RECT {
    let value = |pixels: Pixels| (f32::from(pixels) * scale).round() as i32;
    let (left, top) = (value(bounds.origin.x), value(bounds.origin.y));
    RECT { left, top, right: left + value(bounds.size.width).max(1), bottom: top + value(bounds.size.height).max(1) }
}

/// A hidden child window of `parent`.
fn child_window(parent: HWND, closed: &Closed) -> HWND {
    static REGISTER: Once = Once::new();
    let class = w!("RSCodeWebviewHost");
    // SAFETY: this module's window class with DefWindowProcW; GPUI's window is alive.
    unsafe {
        let instance = GetModuleHandleW(None).expect("the executable's module").into();
        REGISTER.call_once(|| {
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: class, ..Default::default() });
        });
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE::default(), class, PCWSTR::null(), WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS, 0, 0, 0, 0, Some(parent), None, Some(instance), None).expect("a child window");
        CHILDREN.with_borrow_mut(|children| children.insert(hwnd.0 as isize, closed.clone()));
        hwnd
    }
}

fn destroy_child(hwnd: HWND, closed: &Closed) {
    if CHILDREN.with_borrow(|children| children.get(&(hwnd.0 as isize)).is_some_and(|child| Arc::ptr_eq(&child.0, &closed.0))) {
        // SAFETY: the registration still belongs to this child. WM_DESTROY retires it synchronously.
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_DESTROY && let Some(closed) = CHILDREN.with_borrow_mut(|children| children.remove(&(hwnd.0 as isize))) {
        closed.close();
    }
    // SAFETY: the arguments Windows passed this window procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn gpui_hwnd(window: &Window) -> HWND {
    let handle = raw_window_handle::HasWindowHandle::window_handle(window).expect("an open window has a handle");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { unreachable!("GPUI on Windows has Win32 handles") };
    HWND(handle.hwnd.get() as *mut std::ffi::c_void)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};
    use windows::Win32::Graphics::Gdi::{COMPLEXREGION, GetWindowRgn, HRGN, PtInRegion};
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;

    // GPUI's TestWindow has no HWND. Supply a hidden parent and use the real host child without a controller.
    struct Fixture {
        parent: HWND,
        region: HRGN,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: this thread owns the parent (which destroys its children) and the region used for queries.
            unsafe {
                let _ = DestroyWindow(self.parent);
                let _ = DeleteObject(self.region.into());
            }
        }
    }
    fn fixture() -> Fixture {
        // SAFETY: STATIC is a system class. The fixture owns both handles on this thread until after the host drops.
        let fixture = unsafe {
            let parent = CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 400, 300, None, None, None, None).expect("hidden parent");
            Fixture { parent, region: CreateRectRgn(0, 0, 0, 0) }
        };
        assert!(!fixture.region.is_invalid());
        fixture
    }

    #[gpui::test]
    fn notifications_round_the_child_and_list_separately_at_fractional_scale(cx: &mut gpui::TestAppContext) {
        use crate::webview::{Overlay, Placement};

        let fixture = fixture();
        let host = Rc::new(Host::new(fixture.parent));
        let cx = cx.add_empty_window();
        cx.simulate_scale_factor_change(1.25);
        cx.run_until_parked();
        let overlay = Rc::new(Overlay::default());
        let page = Placement::recorded(&overlay);
        // The same 2px logical offset yields 5 - 3 = 2, then 3 - 0 = 3 physical pixels.
        for (origin, edge) in [(2., 2), (0., 3)] {
            let frame = Bounds::new(point(px(origin), px(origin)), size(px(80.), px(80.)));
            let list = Bounds::new(point(px(origin + 2.), px(origin + 2.)), size(px(8.), px(12.)));
            let hole = cx.update(|window, cx| {
                overlay.set(window, Some(list), cx);
                page.place(window, frame, cx);
                page.applied.get().unwrap().1.physical
            });
            assert_eq!(hole, RECT { left: edge, top: edge, right: edge + 10, bottom: edge + 15 });
            host.move_to(physical_at_scale(1.25, frame));
            assert!(clip_overlay(&host, None, Some(hole)));
            // SAFETY: the fixture owns the live child and the region receiving the copy on this thread.
            unsafe {
                assert_eq!(GetWindowRgn(host.hwnd, fixture.region), COMPLEXREGION);
                assert!(PtInRegion(fixture.region, edge - 1, edge).as_bool());
                assert!(!PtInRegion(fixture.region, edge, edge).as_bool());
                assert!(!PtInRegion(fixture.region, edge + 9, edge + 14).as_bool());
                assert!(PtInRegion(fixture.region, edge + 10, edge).as_bool());
            }
        }
    }

    #[test]
    fn menu_and_notification_share_one_child_region_in_either_dismissal_order() {
        let fixture = fixture();
        let host = Host::new(fixture.parent);
        host.move_to(RECT { left: 40, top: 20, right: 240, bottom: 220 });
        let notice = RECT { left: 100, top: 120, right: 150, bottom: 180 };
        let menu = Bounds::new(point(px(30.), px(30.)), size(px(30.), px(30.)));
        // SAFETY: the fixture owns the child and the region receiving the copy on this thread.
        let check = |menu_open: bool, toast_visible: bool| unsafe {
            assert_eq!(IsWindowEnabled(host.hwnd).as_bool(), !menu_open);
            let region = GetWindowRgn(host.hwnd, fixture.region);
            if menu_open || toast_visible {
                assert_eq!(region, COMPLEXREGION);
                assert!(PtInRegion(fixture.region, 0, 0).as_bool());
                assert_eq!(PtInRegion(fixture.region, 20, 40).as_bool(), !menu_open);
                assert_eq!(PtInRegion(fixture.region, 100, 120).as_bool(), !toast_visible);
            } else {
                assert_eq!(region, RGN_ERROR, "the native region was removed");
            }
        };
        assert!(host.clip_notification(Some(notice)));
        check(false, true);
        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        check(true, true);
        host.clear_menu_after_dismissal();
        check(false, true);
        assert!(host.clip_notification(None));
        check(false, false);

        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        assert!(host.clip_notification(Some(notice)));
        check(true, true);
        assert!(host.clip_notification(None));
        check(true, false);
        host.clear_menu_after_dismissal();
        check(false, false);
    }

    #[test]
    fn rejected_notification_changes_preserve_the_region_used_by_the_next_menu() {
        let clip = MenuClip::default();
        let frame = RECT { right: 300, bottom: 200, ..RECT::default() };
        let menu = RECT { left: 10, top: 10, right: 100, bottom: 100 };
        let notice = RECT { left: 50, top: 60, right: 180, bottom: 190 };
        assert!(!clip.update_notification(Some(notice), |_| false));
        assert_eq!(clip.notification.get(), None);
        assert!(clip.update_notification(Some(notice), |_| true));
        assert!(!clip.update_notification(None, |holes| {
            assert!(holes.is_empty());
            false
        }));
        clip.update(true, frame, [menu].into_iter(), |_| {}, |holes| holes == [menu, notice]);
        assert!(!clip.hidden.get() && clip.blocked.get());
        assert!(!clip.update_notification(None, |holes| {
            assert_eq!(holes, [menu]);
            false
        }));
        clip.update(false, frame, std::iter::empty(), |_| {}, |holes| holes == [notice]);
        assert!(!clip.blocked.get() && !clip.hidden.get());
        assert!(clip.update_notification(None, |holes| holes.is_empty()));
        assert_eq!(clip.notification.get(), None);
    }

    #[test]
    fn rejected_notebook_regions_keep_the_accepted_shape_and_retry_with_find_and_notification() {
        let mut region = ClipRegion::default();
        let output = RECT { right: 300, bottom: 200, ..RECT::default() };
        let moved = RECT { top: 15, ..output };
        let find = RECT { left: 10, top: 10, right: 100, bottom: 100 };
        let notice = RECT { left: 50, top: 60, right: 180, bottom: 190 };
        region.request((vec![output], None));
        assert!(!region.update(None, |_, _| false));
        assert!(region.shape.is_none());
        assert!(region.update(None, |rects, holes| rects == [output] && holes.is_empty()));
        region.request((vec![moved], Some(find)));
        assert!(!region.update(Some(notice), |_, _| false));
        assert_eq!(region.shape, Some((vec![output], None)));
        assert_eq!(region.notification, None);
        assert!(region.update(Some(notice), |rects, holes| rects == [moved] && holes == [find, notice]));
        assert_eq!(region.shape, Some((vec![moved], Some(find))));
        assert!(region.pending.is_none());
        assert!(!region.update(None, |_, _| false));
        assert_eq!(region.notification, Some(notice));
        assert!(region.update(None, |rects, holes| rects == [moved] && holes == [find]));
        assert_eq!(region.notification, None);
    }

    #[test]
    fn a_failed_move_or_controller_resize_forgets_the_cached_placement() {
        let old = RECT { right: 100, bottom: 80, ..RECT::default() };
        let next = RECT { right: 200, ..old };
        let frame = Cell::new(Some(old));
        assert!(place_frame(&frame, old, || panic!("already placed")));
        assert!(!place_frame(&frame, next, || false));
        assert!(frame.get().is_none());
        assert!(place_frame(&frame, next, || true));
        assert_eq!(frame.get(), Some(next));
        assert!(!place_frame(&frame, old, || false));
        assert!(frame.get().is_none(), "even the previous bounds require a retry");
    }

    #[test]
    fn a_panel_keeps_its_child_but_drops_the_old_windows_clip_and_focus() {
        let original = fixture();
        let new = fixture();
        let host = Host::new(original.parent);
        let frame = RECT { right: 200, bottom: 100, ..RECT::default() };
        assert!(host.move_to(frame));
        host.set_visible(true);
        host.got_focus(12);
        host.clip_menus_for_hwnd(original.parent, 1., &[Bounds::new(point(px(10.), px(10.)), size(px(40.), px(40.)))]);
        assert!(host.menu_clip.blocked.get());
        assert!(host.reparent(host.hwnd, new.parent));
        assert_eq!(host.parent_window(), Some(new.parent));
        assert_eq!(host.parent.get(), new.parent);
        assert!(host.frame.get().is_none() && !host.requested_visible());
        assert!(host.focused_at.get().is_none() && host.got_focus.get().is_none());
        assert!(!host.menu_clip.blocked.get() && host.menu_clip.region.borrow().is_none());
        drop(original);
        assert!(host.move_to(frame));
        drop(new);
        assert!(host.closed.get() && !host.move_to(frame));
    }

    #[test]
    fn a_moved_notebook_hides_on_failed_placement_and_returns_to_its_new_parent() {
        let original = fixture();
        let new = fixture();
        let host = Rc::new(Host::new(original.parent));
        let removed = Closed::default();
        let hwnd = child_window(original.parent, &removed);
        // SAFETY: the fixture owns both live children on this thread, as in ClipView::new.
        unsafe { SetParent(host.hwnd, Some(hwnd)) }.unwrap();
        let clip = Rc::new(ClipView {
            hwnd, host: host.clone(), frame: Cell::default(), visible: Cell::new(true), removed, shown: Cell::default(), region: RefCell::default(),
        });
        host.clip.replace(Rc::downgrade(&clip));
        let frame = RECT { right: 200, bottom: 100, ..RECT::default() };
        assert!(host.move_to(frame));
        host.set_visible(true);
        let find = RECT { left: 10, top: 10, right: 40, bottom: 40 };
        let toast = RECT { left: 80, top: 20, right: 110, bottom: 60 };
        clip.region.borrow_mut().request((vec![frame], Some(find)));
        assert!(clip.update_region(Some(toast)) && clip.shown.get());
        // SAFETY: this live clip and the scratch region belong to the fixture on the test thread.
        unsafe {
            assert_eq!(GetWindowRgn(hwnd, original.region), COMPLEXREGION);
            assert!(!PtInRegion(original.region, 20, 20).as_bool());
            assert!(!PtInRegion(original.region, 95, 40).as_bool());
            assert!(PtInRegion(original.region, 74, 40).as_bool());
        }
        let generation = host.input_generation();
        host.placement_failed();
        assert_ne!(generation, host.input_generation());
        assert!(!clip.shown.get());
        assert!(host.frame.get().is_none() && !host.requested_visible() && !clip.visible.get());
        assert!(host.reparent(clip.hwnd, new.parent));
        drop(original);
        assert_eq!(host.parent_window(), Some(clip.hwnd));
        assert!(!clip.removed.get());
        assert!(host.move_to(frame));
        host.set_visible(true);
        clip.visible.set(true);
        clip.region.borrow_mut().request((vec![RECT { top: 8, ..frame }], Some(find)));
        assert!(clip.update_region(None) && clip.shown.get());
        // SAFETY: both windows and the scratch region now belong to the new fixture.
        unsafe {
            assert_eq!(GetWindowRgn(hwnd, new.region), COMPLEXREGION);
            assert!(!PtInRegion(new.region, 20, 20).as_bool());
            assert!(PtInRegion(new.region, 95, 40).as_bool());
            assert!(!PtInRegion(new.region, 15, 5).as_bool());
        }
        clip.remove();
        assert_eq!(host.parent_window(), Some(new.parent));
        drop(new);
        assert!(host.closed.get());
    }

    #[test]
    fn menu_clips_and_disables_only_the_child_hwnd_until_dismissed() {
        let fixture = fixture();
        let host = Host::new(fixture.parent);
        host.move_to(RECT { left: 40, top: 20, right: 240, bottom: 220 });
        // At 2x scale this covers (20, 40)..(80, 100) in the child's physical pixels.
        let menu = Bounds::new(point(px(30.), px(30.)), size(px(30.), px(30.)));
        // SAFETY: the live child and query region belong to this thread. GetWindowRgn copies into that region.
        let region = || unsafe { GetWindowRgn(host.hwnd, fixture.region) };
        // SAFETY: this host's child lives until the fixture destroys its parent on this thread.
        let enabled = || unsafe { IsWindowEnabled(host.hwnd).as_bool() };
        assert!(enabled());
        assert_eq!(region(), RGN_ERROR, "the child starts without a custom region");

        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        assert!(!enabled());
        assert_eq!(region(), COMPLEXREGION);
        // SAFETY: the fixture owns the parent and the queried region throughout these checks.
        unsafe {
            assert!(IsWindowEnabled(fixture.parent).as_bool());
            assert!(PtInRegion(fixture.region, 19, 40).as_bool());
            assert!(!PtInRegion(fixture.region, 20, 40).as_bool());
            assert!(!PtInRegion(fixture.region, 79, 99).as_bool());
            assert!(PtInRegion(fixture.region, 80, 100).as_bool());
        }

        // Dismissal can arrive from a different GPUI window after a tab move.
        host.menu_clip.pending_focus.set(Some((fixture.parent, 1)));
        host.menu_clip.menu_return.set(true);
        host.clear_menu_after_dismissal();
        assert!(host.menu_clip.pending_focus.get().is_none());
        assert!(enabled());
        assert_eq!(region(), RGN_ERROR, "dismissal removes the custom region");
    }

    #[test]
    fn a_menu_outside_the_host_window_cannot_block_input_or_cut_a_hole() {
        let clip = MenuClip::default();
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        clip.update(false, frame, [frame].into_iter(), |_| panic!("unexpected input change"), |_| panic!("unexpected region change"));
    }

    #[test]
    fn a_sibling_focused_before_the_request_does_not_cancel_it() {
        let clip = MenuClip::default();
        let sibling = HWND(std::ptr::without_provenance_mut(1));
        let parent = HWND(std::ptr::without_provenance_mut(2));
        let other = HWND(std::ptr::without_provenance_mut(3));
        clip.pending_focus.set(Some((sibling, 4)));
        assert!(clip.focus_unchanged(sibling, parent, 4));
        assert!(clip.focus_unchanged(parent, parent, 4));
        assert!(!clip.focus_unchanged(other, parent, 4));
        assert!(!clip.focus_unchanged(sibling, parent, 5), "a newer GPUI request wins even before Win32 focus moves");
        assert!(!clip.focus_unchanged(parent, parent, 5));
    }

    #[test]
    fn a_delayed_sibling_focus_report_cannot_cancel_a_newer_request() {
        let fixture = fixture();
        let target = Rc::new(Host::new(fixture.parent));
        let b = Host::new(fixture.parent);
        let a = &target.menu_clip;
        for new_click in [false, true] {
            let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
            a.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
            b.cancel_pending_focus_for(&target);
            for _ in 0..2 {
                a.update(false, frame, std::iter::empty(), |_| {}, |_| false);
            }
            let sibling = b.hwnd;
            a.pending_focus.set(a.blocked.get().then_some((sibling, 4)));
            assert!(!b.accepts_report(true, false, 4), "an earlier poll cannot cancel the request");
            if new_click {
                b.got_focus(4);
                assert!(b.accepts_report(true, true, 4));
                // Recovery can run before the next did-focus message.
                assert!(a.pending_focus.get().is_none());
            }
            a.update(false, frame, std::iter::empty(), |_| {}, |_| true);
            assert_eq!(a.take_pending_focus(a.focus_unchanged(sibling, HWND::default(), 4)), !new_click);
        }
    }

    #[test]
    fn a_native_click_keeps_the_keyboard_until_the_focus_poll() {
        let host = Host::default();
        host.got_focus(7);
        assert!(host.accepts_report(true, true, 7));
        assert!(!host.accepts_report(false, true, 7), "another native child has the keyboard");
        assert!(!host.accepts_report(true, true, 8), "a later GPUI request wins");
        assert!(!host.accepts_report(true, false, 8), "blurring GPUI cannot revive an earlier request");
        assert_eq!(host.got_focus.take(), Some(7));
        assert!(host.accepts_report(true, false, 7), "render already consumed GotFocus and blurred GPUI");
        assert!(!host.accepts_report(true, true, 8));
        assert!(!host.accepts_report(false, false, 7));
    }

    #[test]
    fn a_content_refresh_drops_the_menu_return_but_keeps_an_explicit_panel_focus() {
        let host = Host::default();
        let clip = &host.menu_clip;
        clip.blocked.set(true);
        // The menu's return: the refreshed document must not receive it after recovery.
        clip.pending_focus.set(Some((HWND::default(), 1)));
        clip.menu_return.set(true);
        host.document_replaced();
        clip.blocked.set(false);
        clip.restore_focus(true, || panic!("the old document's menu return reached the replacement"));

        // An explicit request to focus the panel survives.
        clip.blocked.set(true);
        clip.pending_focus.set(Some((HWND::default(), 1)));
        host.document_replaced();
        clip.blocked.set(false);
        let restored = Cell::new(false);
        clip.restore_focus(true, || restored.set(true));
        assert!(restored.get(), "the explicit panel focus is restored after recovery");
    }

    #[test]
    fn a_recovered_host_returns_focus_once_unless_focus_moved() {
        for eligible in [true, false] {
            let clip = MenuClip::default();
            let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
            clip.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
            for _ in 0..2 {
                clip.update(false, frame, std::iter::empty(), |_| {}, |_| false);
            }
            clip.pending_focus.set(clip.blocked.get().then_some((HWND::default(), 1)));
            assert!(!clip.take_pending_focus(eligible));
            clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |_| true);
            assert!(!MenuClip::default().take_pending_focus(true));
            assert_eq!(clip.take_pending_focus(true), eligible);
            assert!(!clip.take_pending_focus(true));
        }
    }

    #[test]
    fn a_failed_menu_clear_prevents_paste_from_focusing_or_editing_the_child() {
        let keyboard = Rc::new(Cell::new(false));
        let mut page = Webview::for_focus_test("h1", Default::default(), keyboard.clone());
        // Capture posted scripts without a controller.
        page.pending = Some(Vec::new());
        let host = page.view();
        let clip = &host.menu_clip;
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        clip.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
        for _ in 0..2 {
            clip.update(false, frame, std::iter::empty(), |_| {}, |_| false);
        }
        clip.pending_focus.set(clip.blocked.get().then_some((HWND::default(), 1)));
        clip.menu_return.set(clip.blocked.get());
        assert!(clip.hidden.get() && clip.blocked.get());
        page.edit_from_menu("paste");
        assert!(!keyboard.get() && page.pending.as_ref().unwrap().is_empty());
        assert!(clip.pending_focus.get().is_some() && clip.menu_return.get(), "the edit leaves focus recovery alone");

        clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |_| true);
        assert!(clip.take_pending_focus(true));
        assert!(page.pending.as_ref().unwrap().is_empty(), "recovery must not replay the rejected edit");
        page.edit_from_menu("paste");
        assert!(keyboard.get());
        assert_eq!(page.pending.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn failed_menu_region_changes_hide_the_panel_until_recovery() {
        let clip = MenuClip::default();
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        let hole = RECT { right: 50, ..frame };
        let unchanged = |_| panic!("unexpected change to input");
        clip.update(true, frame, [hole].into_iter(), |enabled| assert!(!enabled), |_| false);
        assert!(clip.hidden.get());
        clip.update(true, frame, [hole].into_iter(), unchanged, |holes| holes == [hole]);
        assert!(!clip.hidden.get());
        assert!(clip.region.borrow().is_some());
        clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        assert!(clip.hidden.get());
        clip.update(true, frame, [hole].into_iter(), unchanged, |_| panic!("already installed"));
        assert!(!clip.hidden.get());
        clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        assert!(clip.retry_next_frame());
        for _ in 0..4 {
            clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        }
        assert!(!clip.retry_next_frame());
        assert!(clip.schedule_retry());
        assert!(!clip.schedule_retry());
        assert!(clip.take_retry());
        clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
        assert!(clip.hidden.get() && clip.blocked.get() && clip.retry_next_frame());
        assert!(clip.region.borrow().is_some());
        for _ in 0..4 {
            clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
        }
        assert!(!clip.retry_next_frame());
        assert!(clip.schedule_retry());
        assert!(!clip.schedule_retry());
        for _ in 0..3 {
            assert!(clip.take_retry());
            assert!(!clip.take_retry());
            clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
            assert!(clip.schedule_retry());
            assert!(!clip.schedule_retry());
        }
        clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |holes| holes.is_empty());
        assert!(!clip.take_retry());
        assert!(!clip.schedule_retry());
        assert!(!clip.delayed_retry.get());
        assert!(!clip.hidden.get() && !clip.blocked.get() && !clip.retry_next_frame());
        assert!(clip.region.borrow().is_none());
    }

    #[test]
    fn menu_only_cuts_the_overlapping_part_of_each_panel() {
        let menu = RECT { left: 140, top: 90, right: 350, bottom: 160 };
        let panel = RECT { left: 300, top: 60, right: 800, bottom: 900 };
        assert_eq!(menu_cutout(panel, menu), Some(RECT { left: 0, top: 30, right: 50, bottom: 100 }));
        assert_eq!(menu_cutout(RECT { left: 350, ..panel }, menu), None);
        let submenu = RECT { left: 350, top: 125, right: 820, bottom: 950 };
        assert_eq!(menu_cutout(panel, submenu), Some(RECT { left: 50, top: 65, right: 500, bottom: 840 }));
        assert_eq!(menu_cutout(RECT { bottom: 125, ..panel }, submenu), None);
    }

    #[test]
    fn webview_scheme_has_secure_per_authority_origins() {
        let options = environment_options();
        let mut name = PWSTR::null();
        let mut secure = windows::core::BOOL::default();
        let mut authority = windows::core::BOOL::default();
        // SAFETY: the options and registration are local to this thread. The out pointers live through
        // each call and take_pwstr frees the string allocated by SchemeName.
        unsafe {
            let registrations = options.scheme_registrations();
            let [Some(scheme)] = registrations.as_slice() else { panic!("expected one webview scheme") };
            scheme.SchemeName(&mut name).unwrap();
            assert_eq!(take_pwstr(name), "vscode-webview");
            scheme.TreatAsSecure(&mut secure).unwrap();
            scheme.HasAuthorityComponent(&mut authority).unwrap();
        }
        assert!(secure.as_bool() && authority.as_bool());
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    fn test_view() -> Webview {
        Webview::for_focus_test("view", Rc::default(), Rc::default())
    }

    #[gpui::test]
    fn moving_a_page_switches_its_focus_reader_and_rejects_the_original_windows_key(cx: &mut gpui::TestAppContext) {
        let original = cx.add_empty_window().update(|window, _| window.window_handle());
        let current = cx.add_empty_window().update(|window, _| window.window_handle());
        let (events, mut queue) = futures::channel::mpsc::unbounded();
        let page = original.update(cx, |_, window, _| Webview::for_event_test("view", window, events)).unwrap();
        let host = page.view();
        page.receive_for_test(r#"{"channel":"did-keydown"}"#);
        page.receive_for_test(r#"{"channel":"webview-ready"}"#);
        let key = queue.try_recv().unwrap().page_source.unwrap();
        let ready = queue.try_recv().unwrap().page_source.unwrap();
        assert_eq!(key.window(), Some(original));
        current.update(cx, |_, window, _| {
            host.lost_focus();
            host.bind_window(window);
            host.got_focus(window.focus_request_generation());
            assert!(!key.current_for(window), "the previous window's key cannot follow a move");
            assert_eq!(ready.window(), Some(current));
            assert!(ready.current_for(window), "the same controller still needs its host-page handshake");
        }).unwrap();
        original.update(cx, |_, window, cx| {
            assert!(!ready.current_for(window));
            window.focus(&cx.focus_handle(), cx);
            assert!(host.owns_focus_request(), "focus in the original window is independent");
        }).unwrap();
        current.update(cx, |_, window, cx| {
            window.focus(&cx.focus_handle(), cx);
            assert!(!host.owns_focus_request());
        }).unwrap();
    }

    #[test]
    fn replacing_content_or_roots_discards_resource_bytes_but_keeps_host_loads() {
        let mut view = test_view();
        let host = view.view();
        let host_load = host.read_scope(false);
        let file = host.read_scope(true);
        let bytes = || Some((200, Vec::new(), b"old content".to_vec()));
        view.set_local_resource_roots(Vec::new());
        assert_eq!(file.response(bytes()), bytes(), "identical roots keep the pending request");
        view.set_local_resource_roots(super::super::file_roots(&[PathBuf::from(r"C:\media")]));
        assert_eq!(file.response(bytes()), Some((401, Vec::new(), Vec::new())));
        let new_file = host.read_scope(true);
        view.send("content", serde_json::Value::Null);
        assert_eq!(new_file.response(bytes()), Some((401, Vec::new(), Vec::new())));
        assert_eq!(host_load.response(bytes()), bytes());
        assert_eq!(host.read_scope(true).response(None), Some((401, Vec::new(), Vec::new())), "a dropped provider fails closed");
        drop(view);
        assert!(host_load.response(bytes()).is_none());
        assert!(new_file.response(bytes()).is_none());
    }

    #[gpui::test]
    fn a_cancelled_read_skips_disk_work_and_another_child_still_replies_once(cx: &mut gpui::TestAppContext) {
        let cancelled = test_view();
        let live = test_view();
        let old_scope = cancelled.view().read_scope(true);
        drop(cancelled);
        let statuses = Rc::new(RefCell::new(Vec::new()));
        let sink = statuses.clone();
        read_off_thread(cx.foreground_executor(), old_scope, |_| panic!("the child is gone"), move |reply| sink.borrow_mut().push(reply.0));
        let sink = statuses.clone();
        read_off_thread(cx.foreground_executor(), live.view().read_scope(true), |_| (206, Vec::new(), Vec::new()), move |reply| sink.borrow_mut().push(reply.0));
        cx.run_until_parked();
        statuses.borrow_mut().sort_unstable();
        assert_eq!(*statuses.borrow(), [206, 401]);
    }

    #[test]
    fn a_queued_provider_read_expires_before_dispatch_when_its_root_is_revoked() {
        use futures::{FutureExt, StreamExt};

        let mut view = test_view();
        let (events, mut receiver) = futures::channel::mpsc::unbounded();
        Rc::get_mut(&mut view.resources).unwrap().events = events;
        let host = format!("memfs+.{RESOURCE_AUTHORITY}");
        let root = super::super::resource_uri(&host, "/media", "").unwrap();
        view.set_local_resource_roots(vec![root]);
        let plan = view.resources.plan_serve("https", &host, "/media/a.png", "", None, |_| panic!("unexpected reply"));
        assert!(matches!(plan, ServePlan::Handled));
        let event = receiver.next().now_or_never().flatten().expect("a queued provider request");
        let read = event.read.unwrap();
        let scope = read.scope.as_ref().unwrap();
        assert!(scope.current());
        view.set_local_resource_roots(Vec::new());
        assert!(!scope.current());
    }

    #[test]
    fn a_new_gpui_focus_request_invalidates_late_native_input() {
        let request = Rc::new(Cell::new(7));
        let reader = request.clone();
        let host = Host { focus_request_generation: RefCell::new(Some(Box::new(move || reader.get()))), focused_at: Cell::new(Some(7)), ..Default::default() };
        assert!(host.owns_focus_request());
        request.set(8);
        assert!(!host.owns_focus_request());
        for channel in ["did-focus", "did-keydown", "did-context-menu"] {
            assert!(host.event_scope(channel).is_none());
        }
        assert!(host.event_scope("webview-ready").is_some());
        assert!(host.event_scope("onmessage").is_some());
        assert!(host.event_scope("did-click-link").is_some());
        host.closed.close();
        assert!(host.event_scope("onmessage").is_none());
        assert!(test_view().menu_paste().is_none());
    }

    #[test]
    fn destroying_a_parent_retires_nested_children_before_their_views_drop() {
        use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;

        // SAFETY: STATIC is a system class. The hidden parent and its children belong to this thread.
        let parent = unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 100, 100, None, None, None, None) }.unwrap();
        let clip = Closed::default();
        let clip_hwnd = child_window(parent, &clip);
        let closed = Closed::default();
        let host = Host { hwnd: child_window(clip_hwnd, &closed), closed, ..Default::default() };
        let pending = host.read_scope(true);
        assert!(pending.current());
        // SAFETY: this test owns the live parent on its creating thread.
        unsafe { DestroyWindow(parent) }.unwrap();
        assert!(clip.get() && host.closed.get());
        assert!(!pending.current());
        assert!(host.event_scope("did-focus").is_none());
        assert!(!clip.close(), "a second removal is a no-op");
        assert!(!host.closed.close());
        CHILDREN.with_borrow(|children| {
            assert!(!children.contains_key(&(clip_hwnd.0 as isize)));
            assert!(!children.contains_key(&(host.hwnd.0 as isize)));
        });
    }
}
