//! platform/webview on macOS: a WKWebView added as a child of GPUI's NSView, loading upstream's host page
//! (src/vs/workbench/contrib/webview/browser/pre/index.html) the way webviewElement.ts loads it in an iframe.
//! Two seams differ from Electron: a WKURLSchemeHandler on `https` answers what the service worker answers there
//! (the host page files and `https://*.vscode-resource.vscode-cdn.net` resources, other https through NSURLSession),
//! and a WKScriptMessageHandler stands in for the window `message` event that hands the host the MessagePort.
//! A WKUIDelegate shows the open panel for an `<input type=file>`, which Chromium's FileSelectHelper shows in Electron.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::OnceLock;

use block2::RcBlock;
use gpui::{App, Bounds, FocusHandle, Focusable, NativeView, Pixels, Size, Window};
pub use objc2::rc::Retained;
use objc2::rc::Weak;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSOpenPanel, NSView, NSWindow};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSError, NSHTTPURLResponse, NSNumber, NSObjectNSKeyValueCoding, NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLResponse, NSURLSession, NSURLSessionConfiguration};
use objc2_web_kit::{WKContentRuleList, WKContentRuleListStore, WKContentWorld, WKFrameInfo, WKFullscreenState, WKNavigation, WKNavigationDelegate, WKOpenPanelParameters, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate, WKURLSchemeHandler, WKURLSchemeTask, WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::{BRIDGE_SCRIPT, HOST_SCHEME, HTTP_LOOPBACK_ONLY_RULES, MESSAGE_HANDLER, PageFocus, Resources, Response, Webview, WebviewEvent, is_host_page};

/// The dark `color-scheme` of the extension frames' text fields under a dark theme, so that WebKit keeps an opaque
/// `::selection` color as Chromium does instead of blending it for a white field (rscode#1273). WebKitGTK has no dark
/// selection path (RenderThemeAdwaita keeps `blendWithWhite`), so Linux does not take it.
const INPUT_COLOR_SCHEME_SCRIPT: &str = include_str!("input_color_scheme.js");

/// Posts to a separate handler when the page focuses itself without the keyboard (rscode#2099).
/// shortcut: page-initiated focus on Linux and Windows has not been checked against the reference.
const PAGE_FOCUS_SCRIPT: &str = include_str!("page_focus.js");
const PAGE_FOCUS_HANDLER: &str = "request-focus";

/// The native view of a webview, which `place` shows.
pub type View = Retained<WKWebView>;

pub(super) struct Native {
    view: View,
    /// The view as an element of GPUI's content (`Native::element`): GPUI frames, shows and hides it, gives it the
    /// keyboard while its focus handle is focused, and leaves the cursor to it while the pointer is over it.
    element: Option<NativeView>,
    /// The window the element shows in. An element only resolves in the window that made it, so the element is
    /// remade (`Native::reattach`) when the webview's editor body is drawn in another.
    window: Option<gpui::AnyWindowHandle>,
    /// WebKit's UI and navigation delegate properties are weak.
    ui: Retained<UIDelegate>,
    /// Only a panel drawn as a GPUI element can request focus on behalf of its page.
    page_focus: Option<Rc<PageFocus>>,
}

/// WebKit needs AppKit's main thread, which unit tests do not run on.
pub fn supported() -> bool {
    MainThreadMarker::new().is_some()
}

impl Webview {
    pub(crate) fn page_focus(&self) -> Option<&PageFocus> {
        self.native.page_focus.as_deref().filter(|_| self.native.element.is_some())
    }

    pub(crate) fn show_page(&mut self) {
        let Some(page) = self.page_focus() else { return };
        // A maximized group can leave other groups' tabs active while GPUI hides their elements. Invalidate any
        // request still in flight before the next paint shows such an element again.
        if page.queued.get().is_some() && self.native.view.isHiddenOrHasHiddenAncestor() {
            page.hide();
        }
        if let Some(generation) = page.show() {
            self.set_page_focus_generation(generation);
        }
    }

    /// Route to the window that actually owns the element. A move can leave it unattached for a frame.
    pub(crate) fn page_focus_window(&self, request: u64) -> Option<gpui::AnyWindowHandle> {
        let page = self.native.page_focus.as_ref()?;
        self.native.window.filter(|_| page.pending(request))
    }

    /// Resolve the handle only at dispatch, after the target window and the page have been checked again.
    pub(crate) fn page_focus_handle(&self, window: &Window, cx: &App) -> Option<FocusHandle> {
        if self.native.window != Some(Window::window_handle(window)) || !can_focus_page(&self.native.view) {
            return None;
        }
        self.focus_handle(cx).filter(|focus| focus.is_rendered(window))
    }
}

fn can_focus_page(view: &WKWebView) -> bool {
    !view.isHiddenOrHasHiddenAncestor() && view.window().is_some_and(|window| window.isKeyWindow())
}

impl Native {
    /// Invalidate the previous document before the new `content` message, including while waiting for webview-ready.
    pub(super) fn replace_page(&self) -> Option<u64> {
        self.page_focus.as_ref().map(|page| page.renew())
    }

    pub(super) fn new(window: &Window, resources: Rc<Resources>, url: String) -> Self {
        let (view, ui) = web_view(window, resources, url, None);
        view.setHidden(true);
        gpui_view(window).addSubview(&view);
        Native { view, ui, element: None, window: None, page_focus: None }
    }

    /// A webview GPUI draws as an element of the window's content, where elements painted after it cover it and the
    /// cursor is the page's while the pointer is over it. A child view of GPUI's view, as `new` makes, shows GPUI's
    /// arrow there: GPUI's cursor rect covers the whole window.
    pub(super) fn element(window: &mut Window, cx: &mut App, resources: Rc<Resources>, url: String) -> Self {
        let page_focus = Rc::new(PageFocus::new(window.focus_request_generation_reader()));
        let (view, ui) = web_view(window, resources, url, Some(Rc::downgrade(&page_focus)));
        let handle = Window::window_handle(window);
        // SAFETY: `view` is a live WKWebView, an NSView, made above and in no view hierarchy. GPUI retains it until the
        // last clone of the element drops; this file leaves its frame, hidden state and superview to GPUI then (`hide`,
        // `release_keyboard`, `Drop`).
        match unsafe { NativeView::new(NonNull::from(&*view).cast(), window, cx) } {
            Ok(element) => Native { view, ui, element: Some(element), window: Some(handle), page_focus: Some(page_focus) },
            Err(_) => {
                view.setHidden(true);
                gpui_view(window).addSubview(&view);
                Native { view, ui, element: None, window: None, page_focus: None }
            }
        }
    }

    /// The element that shows the view, for a webview made by `element`.
    pub(super) fn native_element(&self) -> Option<NativeView> {
        self.element.clone()
    }

    /// `webviewEditor.ts` `claimWebview` for an element: the editor group the webview's panel moved to lives in
    /// another window, and a GPUI element only resolves in the window that made it. The element is rebuilt for
    /// `window` around the same WKWebView, so the panel's body draws the webview in the window it moved to.
    pub(super) fn reattach(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let handle = Window::window_handle(window);
        if self.window.is_none() || (self.window == Some(handle) && self.element.is_some()) {
            return true;
        }
        self.ui.detach();
        // An old frame can still hold an element clone. Keep the window recorded until GPUI detaches
        // the view so hide, release_keyboard and Drop leave it alone while another frame owns it.
        if let Some(page) = &self.page_focus {
            page.hide();
        }
        self.element = None;
        // SAFETY: self retains the WKWebView and this call runs on the AppKit main thread.
        if unsafe { self.view.superview() }.is_some() {
            window.request_animation_frame();
            return false;
        }
        self.ui.attach(window);
        // SAFETY: self retains this WKWebView (an NSView) and it has no superview, checked above on
        // the main thread. GPUI controls its frame, visibility and superview until the last clone drops.
        match unsafe { NativeView::new(NonNull::from(&*self.view).cast(), window, cx) } {
            Ok(element) => {
                if let Some(page) = &self.page_focus {
                    page.set_focus_reader(window.focus_request_generation_reader());
                }
                self.element = Some(element);
                self.window = Some(handle);
            }
            Err(_) => {
                // As `element`'s fallback: the placed path shows the view.
                self.view.setHidden(true);
                gpui_view(window).addSubview(&self.view);
                self.window = None;
                self.page_focus = None;
            }
        }
        true
    }

    /// The focus handle that gives the view the keyboard, for a webview made by `element`.
    pub(super) fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.element.as_ref().map(|element| element.focus_handle(cx))
    }

    pub(super) fn view(&self) -> View {
        self.view.clone()
    }

    pub(super) fn cancel_open_panel(&self) {
        self.ui.ivars().panels.cancel();
    }

    pub(super) fn hide(&self) {
        self.cancel_open_panel();
        if let Some(page) = &self.page_focus {
            page.hide();
        }
        // GPUI hides an element's view in a frame that does not paint it.
        if self.window.is_some() || self.view.isHidden() {
            return;
        }
        self.release_keyboard();
        self.view.setHidden(true);
    }

    /// WebKit's own editing commands in the page, as Cmd+C runs them.
    pub(super) fn edit_command(&self, command: &str) {
        let nil = std::ptr::null::<objc2::runtime::AnyObject>();
        // SAFETY: WKWebView answers the NSResponder editing actions, whose sender may be nil; it does not answer `undo:`
        // and `redo:`, which its NSResponder `undoManager` (an NSUndoManager, or nil) runs.
        unsafe {
            match command {
                "cut" => msg_send![&*self.view, cut: nil],
                "copy" => msg_send![&*self.view, copy: nil],
                "paste" => msg_send![&*self.view, paste: nil],
                "selectAll" => msg_send![&*self.view, selectAll: nil],
                "undo" | "redo" => {
                    let Some(manager): Option<Retained<NSObject>> = msg_send![&*self.view, undoManager] else { return };
                    match command {
                        "undo" => msg_send![&*manager, undo],
                        _ => msg_send![&*manager, redo],
                    }
                }
                _ => {}
            }
        }
    }

    /// Makes the view the first responder, as a click into it does.
    pub(super) fn take_keyboard(&self) {
        if let Some(window) = self.view.window().filter(|window| !self.is_first_responder(window)) {
            window.makeFirstResponder(Some(&self.view));
        }
    }

    /// Gives the keyboard back to GPUI's view, the view's superview. An element's view has it while its focus handle
    /// is focused, so GPUI moves it.
    pub(super) fn release_keyboard(&self) {
        if self.window.is_some() {
            return;
        }
        // SAFETY: the view is alive; its superview is GPUI's view or none.
        let (Some(window), Some(mut parent)) = (self.view.window(), unsafe { self.view.superview() }) else { return };
        if let Some(clip) = parent.downcast_ref::<ClipView>() {
            // SAFETY: the clip view is alive; its superview is GPUI's view or none.
            let Some(gpui) = (unsafe { clip.superview() }) else { return };
            parent = gpui;
        }
        if self.is_first_responder(&window) {
            window.makeFirstResponder(Some(&parent));
        }
    }

    /// Whether the view or one of its subviews is the window's first responder.
    pub(super) fn has_keyboard(&self) -> bool {
        self.view.window().is_some_and(|window| self.is_first_responder(&window))
    }

    fn is_first_responder(&self, window: &NSWindow) -> bool {
        // WKWebView hands first responder to an internal subview while editing; any descendant counts.
        let Some(responder) = window.firstResponder() else { return false };
        let Ok(view) = responder.downcast::<NSView>() else { return false };
        view.isDescendantOf(&self.view)
    }

    /// The Web Inspector of the view; WebKit has no public call to open it.
    pub(super) fn open_inspector(&self) {
        // SAFETY: `_setDeveloperExtrasEnabled:`, `_inspector` and its `show` exist since macOS 10.14. Without developer
        // extras `show` neither connects nor opens a window, `isInspectable` alone serves remote inspection only.
        unsafe {
            let preferences = self.view.configuration().preferences();
            let _: () = msg_send![&*preferences, _setDeveloperExtrasEnabled: true];
            let inspector: *mut objc2::runtime::AnyObject = msg_send![&*self.view, _inspector];
            if let Some(inspector) = inspector.as_ref() {
                let _: () = msg_send![inspector, show];
            }
        }
    }

    pub(super) fn evaluate(&self, script: &str) {
        // SAFETY: main thread (the view is MainThreadOnly); no completion handler to keep alive.
        unsafe { self.view.evaluateJavaScript_completionHandler(&NSString::from_str(script), None) };
    }
}

// A `WKWebView` that keeps an unhandled Escape from leaving full screen. WebKit sends the key to the page first;
// when the page leaves Escape unhandled, AppKit forwards `cancelOperation:` up the responder chain, where NSWindow
// treats it as leaving full screen (rscode#921). Consuming the command here leaves the page's Escape handlers and the
// workbench's own Escape bindings alone while the window stays full screen. In element full screen, WebKit's own
// full-screen window controller leaves element full screen through this command, so it is forwarded there.
define_class!(
    #[unsafe(super(WKWebView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodeGpuiWebView"]
    #[ivars = Cell<Option<NSRect>>]
    struct EscapeConsumingWebView;

    impl EscapeConsumingWebView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            if let Some(hole) = self.ivars().get() {
                // SAFETY: AppKit is hit testing this live view in its superview's coordinates.
                let local = self.convertPoint_fromView(point, unsafe { self.superview() }.as_deref());
                if page_hole_contains(hole, self.bounds(), self.isFlipped(), local) {
                    return std::ptr::null_mut();
                }
            }
            // SAFETY: WKWebView implements hitTest: with a non-owning (+0) result, in these coordinates.
            unsafe { msg_send![super(self), hitTest: point] }
        }

        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, sender: Option<&AnyObject>) {
            // SAFETY: `fullscreenState` is a WKWebView getter, on the main thread (`thread_kind = MainThreadOnly`).
            let fullscreen = unsafe { self.fullscreenState() };
            forward_element_escape(fullscreen, || {
                // SAFETY: this view is main-thread-only. Start after the view to avoid calling this override
                // again. AppKit tries the single-object action only on a responder that implements it.
                unsafe {
                    if let Some(next) = self.nextResponder() {
                        next.tryToPerform_with(sel!(cancelOperation:), sender);
                    }
                }
            });
        }
    }
);

fn forward_element_escape(fullscreen: WKFullscreenState, forward: impl FnOnce()) {
    if fullscreen != WKFullscreenState::NotInFullscreen {
        forward();
    }
}

/// A WKWebView loading `url`, with the scheme and message handlers that answer it, and its UI delegate, which the
/// caller keeps alive as long as the view.
fn web_view(window: &Window, resources: Rc<Resources>, url: String, page_focus: Option<std::rc::Weak<PageFocus>>) -> (View, Retained<UIDelegate>) {
    let mtm = MainThreadMarker::new().expect("webviews live on the main thread");
    allow_https_scheme_handler();
    // SAFETY: `mtm` proves the main thread, where WebKit objects are made.
    let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
    let handler = SchemeHandler::new(mtm, SchemeState { resources: resources.clone(), tasks: RefCell::default(), session: OnceLock::new() });
    // SAFETY: allow_https_scheme_handler ran, so WebKit takes a handler for https instead of raising; `HOST_SCHEME` is a
    // custom scheme WebKit does not claim. The configuration retains `handler`.
    unsafe {
        configuration.setURLSchemeHandler_forURLScheme(Some(ProtocolObject::from_ref(&*handler)), &NSString::from_str(HOST_SCHEME));
        configuration.setURLSchemeHandler_forURLScheme(Some(ProtocolObject::from_ref(&*handler)), &NSString::from_str("https"));
    }
    // SAFETY: WKProcessPoolPrivate.h, macOS 10.13+. `HOST_SCHEME` is the desktop webview origin; HTTP_LOOPBACK_ONLY_RULES
    // keep http to loopback.
    unsafe {
        let pool: *mut objc2::runtime::AnyObject = msg_send![&*configuration, processPool];
        let _: () = msg_send![pool, _registerURLSchemeAsSecure: &*NSString::from_str(HOST_SCHEME)];
        let _: () = msg_send![pool, _registerURLSchemeAsSecure: &*NSString::from_str("http")];
    }
    // A frame goes fullscreen only with its `allow=fullscreen` (`WebviewOptions.allowFullscreen`, index.html), as in
    // Electron, where element fullscreen is on; WebKit's default is off.
    // SAFETY: main thread; `preferences` is the configuration's, and the setter exists from macOS 12.3 (the app needs 13.0).
    unsafe { configuration.preferences().setElementFullscreenEnabled(true) };
    // SAFETY: a getter on the configuration made above, on the main thread.
    let content = unsafe { configuration.userContentController() };
    let origin = Rc::new(resources.host_url.clone());
    let bridge = MessageHandler::new(mtm, resources.clone(), None);
    // SAFETY: main thread; the controller retains the handlers and scripts. Each name is added once per configuration.
    unsafe {
        content.addScriptMessageHandler_name(ProtocolObject::from_ref(&*bridge), &NSString::from_str(MESSAGE_HANDLER));
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(WKUserScript::alloc(mtm), &NSString::from_str(BRIDGE_SCRIPT), WKUserScriptInjectionTime::AtDocumentStart, true);
        content.addUserScript(&script);
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(WKUserScript::alloc(mtm), &NSString::from_str(INPUT_COLOR_SCHEME_SCRIPT), WKUserScriptInjectionTime::AtDocumentStart, true);
        content.addUserScript(&script);
        if let Some(page_focus) = page_focus {
            let focus = MessageHandler::new(mtm, resources, Some(page_focus));
            content.addScriptMessageHandler_name(ProtocolObject::from_ref(&*focus), &NSString::from_str(PAGE_FOCUS_HANDLER));
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(WKUserScript::alloc(mtm), &NSString::from_str(PAGE_FOCUS_SCRIPT), WKUserScriptInjectionTime::AtDocumentStart, true);
            content.addUserScript(&script);
        }
    }
    let view = EscapeConsumingWebView::alloc(mtm).set_ivars(Cell::default());
    // SAFETY: `initWithFrame:configuration:` is WKWebView's designated initializer, on the main thread (`mtm`); the view copies `configuration`.
    let view: Retained<EscapeConsumingWebView> = unsafe { msg_send![super(view), initWithFrame: NSRect::ZERO, configuration: &*configuration] };
    let view: View = view.into_super();
    let no = objc2_foundation::NSNumber::new_bool(false);
    let no: &objc2::runtime::AnyObject = &no;
    // SAFETY: `drawsBackground` is a key WKWebView answers (private, macOS 10.12+) with an NSNumber; main thread.
    unsafe {
        // The page background shows until the host page paints, as the transparent iframe does upstream.
        view.setValue_forKey(Some(no), &NSString::from_str("drawsBackground"));
    }
    set_inspectable(&view);
    let ui = UIDelegate::new(&view, window, origin);
    // SAFETY: main thread. Native owns both weak delegates. This controller has no other handler of this name
    // in the isolated client world, and Drop removes the controller's strong reference.
    unsafe {
        view.setUIDelegate(Some(ProtocolObject::from_ref(&*ui)));
        view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*ui)));
        content.addScriptMessageHandler_contentWorld_name(ProtocolObject::from_ref(&*ui), &WKContentWorld::defaultClientWorld(mtm), &NSString::from_str(PANEL_CLOSED));
    }

    let url = objc2_foundation::NSURL::URLWithString(&NSString::from_str(&url)).expect("host page URL");
    let request = objc2_foundation::NSURLRequest::requestWithURL(&url);
    let loading = view.clone();
    let loaded = RcBlock::new(move |rules: *mut WKContentRuleList, error: *mut NSError| {
        // SAFETY: WebKit passes a rule list or an error.
        let rules = unsafe { rules.as_ref() }.unwrap_or_else(|| panic!("HTTP_LOOPBACK_ONLY_RULES: {:?}", unsafe { error.as_ref() }));
        // SAFETY: WebKit calls this on the main thread with `rules` non-null (checked above).
        unsafe {
            content.addContentRuleList(rules);
            loading.loadRequest(&request);
        }
    });
    // SAFETY: `mtm` proves the main thread.
    let store = unsafe { WKContentRuleListStore::defaultStore(mtm) }.expect("a default content rule list store");
    // SAFETY: the store copies the block; the strings are alive for the call.
    unsafe { store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(Some(&NSString::from_str("http-loopback-only")), Some(&NSString::from_str(HTTP_LOOPBACK_ONLY_RULES)), Some(&loaded)) };
    // The scheme and message handlers are retained by the configuration the view copied.
    (view, ui)
}

/// Lets Safari's Web Inspector attach to `view`. WKWebView has `setInspectable:` from macOS 13.3 (WKWebView.h), and the
/// app runs from 13.0, where the message raises an unrecognized selector exception that ends the app (rscode#351,
/// rscode#353); there the view stays inspectable through `open_inspector` only.
fn set_inspectable(view: &NSObject) {
    if !view.respondsToSelector(sel!(setInspectable:)) {
        return;
    }
    // SAFETY: the object answers `setInspectable:`, WKWebView's `- (void)setInspectable:(BOOL)`; a view is on the main
    // thread (`web_view` holds a MainThreadMarker).
    unsafe { msg_send![view, setInspectable: true] }
}

impl Drop for Native {
    fn drop(&mut self) {
        self.ui.detach();
        // SAFETY: the view is alive on the main thread. Both delegates are weak and each handler is removed
        // from the world where web_view registered it, even if a GPUI element still retains the view.
        unsafe {
            self.view.setUIDelegate(None);
            self.view.setNavigationDelegate(None);
            let content = self.view.configuration().userContentController();
            content.removeScriptMessageHandlerForName(&NSString::from_str(MESSAGE_HANDLER));
            content.removeScriptMessageHandlerForName_contentWorld(&NSString::from_str(PANEL_CLOSED), &WKContentWorld::defaultClientWorld(self.view.mtm()));
            content.removeScriptMessageHandlerForName(&NSString::from_str(PAGE_FOCUS_HANDLER));
        }
        // GPUI detaches an element's view as the element drops, after this.
        if self.window.is_none() {
            self.release_keyboard();
            self.view.removeFromSuperview();
        }
    }
}

/// Shows `view` over `bounds`, in GPUI window coordinates.
pub fn place(view: &NSView, window: &Window, bounds: Bounds<Pixels>, _cx: &mut App) {
    let parent = gpui_view(window);
    let (x, width, height) = (f64::from(f32::from(bounds.origin.x)), f64::from(f32::from(bounds.size.width)), f64::from(f32::from(bounds.size.height)));
    let top = f64::from(f32::from(bounds.origin.y));
    let y = if parent.isFlipped() { top } else { parent.bounds().size.height - top - height };
    let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
    if view.frame() != frame {
        view.setFrame(frame);
    }
    if view.isHidden() {
        view.setHidden(false);
    }
}

/// Mask both drawing and input on the outermost native view. The WKWebView stays in the responder chain.
pub(super) fn clip_overlay(view: &View, clip: Option<&ClipView>, size: Size<Pixels>, hole: Option<Bounds<Pixels>>) {
    if let Some(clip) = clip {
        clip.ivars().overlay.set(hole);
        set_mask(clip, size, [clip.ivars().find.get().map(|(hole, _)| hole), hole]);
    } else if let Some(page) = view.downcast_ref::<EscapeConsumingWebView>() {
        page.ivars().set(hole.map(ns_rect));
        set_mask(page, size, [None, hole]);
    }
}

fn inside(rect: NSRect, point: NSPoint) -> bool {
    point.x >= rect.origin.x && point.y >= rect.origin.y && point.x < rect.origin.x + rect.size.width && point.y < rect.origin.y + rect.size.height
}

/// GPUI measures the hole from the top left. AppKit's local view coordinates start at the bounds
/// origin, and on an unflipped view run from bottom to top.
fn page_hole_contains(hole: NSRect, bounds: NSRect, flipped: bool, local: NSPoint) -> bool {
    let y = local.y - bounds.origin.y;
    inside(hole, NSPoint::new(local.x - bounds.origin.x, if flipped { y } else { bounds.size.height - y }))
}

/// The notebook's back layer webview (backLayerWebView.ts) lies behind the cells upstream; here it floats over GPUI's
/// layer, so a clip view holds it: it shows the webview inside the notebook list only, and presses reach the
/// webview over its outputs and markdown previews only, GPUI's cells everywhere else.
pub struct ClipState {
    panels: Rc<OpenPanels>,
    hit_rects: RefCell<Vec<NSRect>>,
    find: Cell<Option<(Bounds<Pixels>, Size<Pixels>)>>,
    overlay: Cell<Option<Bounds<Pixels>>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodeGpuiWebviewClip"]
    #[ivars = ClipState]
    pub struct ClipView;

    impl ClipView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(hitTest:))]
        // The view `hitTest:` returns is not owned (+0), so it passes through as a pointer.
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            // SAFETY: the clip view is GPUI's view's subview while it is hit tested.
            let local = self.convertPoint_fromView(point, unsafe { self.superview() }.as_deref());
            if !self.ivars().hit_rects.borrow().iter().any(|rect| inside(*rect, local))
                || self.ivars().find.get().is_some_and(|(hole, _)| inside(ns_rect(hole), local))
                || self.ivars().overlay.get().is_some_and(|hole| inside(ns_rect(hole), local))
            {
                return std::ptr::null_mut();
            }
            // SAFETY: NSView implements hitTest:, and `point` is in the superview's coordinates, as it takes it.
            unsafe { msg_send![super(self), hitTest: point] }
        }
    }
);

impl ClipView {
    pub fn hide(&self) {
        self.ivars().panels.cancel();
        self.setHidden(true);
    }

    pub fn remove(&self) {
        self.ivars().panels.cancel();
        self.removeFromSuperview();
    }

    /// A hidden clip view over `window` holding `webview`.
    pub fn new(window: &Window, webview: &Webview) -> Retained<Self> {
        let mtm = MainThreadMarker::new().expect("webviews live on the main thread");
        let panels = webview.native.ui.ivars().panels.clone();
        let this = Self::alloc(mtm).set_ivars(ClipState { panels, hit_rects: RefCell::default(), find: Cell::default(), overlay: Cell::default() });
        // SAFETY: initWithFrame: is NSView's designated initializer, on the object allocated above with its ivars set.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setClipsToBounds(true);
        this.setHidden(true);
        webview.native.view.removeFromSuperview();
        this.addSubview(&webview.native.view);
        webview.native.view.setHidden(false);
        gpui_view(window).addSubview(&this);
        this
    }

    /// Shows the clip over `bounds` in GPUI window coordinates, its webview at `webview` (relative to the clip's
    /// origin, as `hit_rects` are).
    pub fn place(&self, webview: &WKWebView, window: &Window, bounds: Bounds<Pixels>, webview_frame: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, cx: &mut App) {
        place(self, window, bounds, cx);
        let frame = ns_rect(webview_frame);
        if webview.frame() != frame {
            webview.setFrame(frame);
        }
        *self.ivars().hit_rects.borrow_mut() = hit_rects.into_iter().map(ns_rect).collect();
        let next = hole.map(|hole| (hole, bounds.size));
        if self.ivars().find.replace(next) != next {
            set_mask(self, bounds.size, [hole, self.ivars().overlay.get()]);
        }
    }
}

fn set_mask(view: &NSView, size: Size<Pixels>, holes: [Option<Bounds<Pixels>>; 2]) {
    view.setWantsLayer(true);
    // SAFETY: CALayer and NSColor messages on the main thread. The view is layer-backed after setWantsLayer.
    unsafe {
        let layer: *mut AnyObject = msg_send![view, layer];
        let Some(layer) = layer.as_ref() else { return };
        if holes.iter().all(Option::is_none) {
            let _: () = msg_send![layer, setMask: std::ptr::null_mut::<AnyObject>()];
            return;
        }
        let flipped: Bool = msg_send![layer, isGeometryFlipped];
        let class = AnyClass::get(c"CALayer").expect("QuartzCore is loaded with AppKit");
        let mask: Retained<NSObject> = msg_send![class, layer];
        let frame = ns_rect(Bounds::new(Default::default(), size));
        let _: () = msg_send![&*mask, setFrame: frame];
        let black: *mut AnyObject = msg_send![AnyClass::get(c"NSColor").expect("AppKit"), blackColor];
        let color: CGColorRef = msg_send![black, CGColor];
        for part in super::mask_parts(size, holes).into_iter().map(ns_rect) {
            let part = match flipped.as_bool() {
                true => part,
                false => NSRect::new(NSPoint::new(part.origin.x, frame.size.height - part.origin.y - part.size.height), part.size),
            };
            let sublayer: Retained<NSObject> = msg_send![class, layer];
            let _: () = msg_send![&*sublayer, setFrame: part];
            let _: () = msg_send![&*sublayer, setBackgroundColor: color];
            let _: () = msg_send![&*mask, addSublayer: &*sublayer];
        }
        let _: () = msg_send![layer, setMask: &*mask];
    }
}

/// A `CGColorRef`, encoded as CALayer's `backgroundColor` expects.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct CGColorRef(*const std::ffi::c_void);

// SAFETY: a pointer to the opaque `CGColor` struct, as `^{CGColor=}`.
unsafe impl objc2::Encode for CGColorRef {
    const ENCODING: objc2::Encoding = objc2::Encoding::Pointer(&objc2::Encoding::Struct("CGColor", &[]));
}

fn ns_rect(bounds: Bounds<Pixels>) -> NSRect {
    let value = |pixels: Pixels| f64::from(f32::from(pixels));
    NSRect::new(NSPoint::new(value(bounds.origin.x), value(bounds.origin.y)), NSSize::new(value(bounds.size.width), value(bounds.size.height)))
}

fn gpui_view(window: &Window) -> Retained<NSView> {
    let handle = HasWindowHandle::window_handle(window).expect("an open window has a handle");
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else { unreachable!("GPUI on macOS has AppKit handles") };
    // SAFETY: GPUI's AppKit handle points at its NSView, alive while the window is.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    view.retain()
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodeGpuiWebviewMessageHandler"]
    #[ivars = MessageState]
    struct MessageHandler;

    // SAFETY: the superclass is NSObject, which implements NSObjectProtocol.
    unsafe impl NSObjectProtocol for MessageHandler {}

    // SAFETY: the method below has the selector and signature WKScriptMessageHandler declares.
    unsafe impl WKScriptMessageHandler for MessageHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: WebKit passes a valid message; `frameInfo` and its `request` are retained objects it keeps alive.
            let (main_frame, url) = unsafe {
                let frame = message.frameInfo();
                (frame.isMainFrame(), frame.request().URL())
            };
            if !main_frame || !url.and_then(|url| url.absoluteString()).is_some_and(|url| is_host_page(&self.ivars().resources.host_url, &url.to_string())) {
                return;
            }
            // SAFETY: WebKit passes a valid message; `body` returns a retained object.
            let body = unsafe { message.body() };
            let Ok(text) = body.downcast::<NSString>() else { return };
            let state = self.ivars();
            if let Some(page) = &state.page_focus {
                let Some(page) = page.upgrade() else { return };
                let Ok(generation) = text.to_string().parse::<u64>() else { return };
                // SAFETY: WebKit supplies a live message on the main thread. The sending WKWebView may have gone away.
                let view = unsafe { message.webView() };
                if view.as_deref().is_some_and(can_focus_page) && let Some(request) = page.queue(generation) {
                    let event = WebviewEvent { page_source: Some(super::WebviewInstance(Rc::downgrade(&state.resources))), id: state.resources.id.clone(), channel: PAGE_FOCUS_HANDLER.into(), data: request.into(), read: None };
                    let _ = state.resources.events.unbounded_send(event);
                }
                return;
            }
            state.resources.receive(&text.to_string());
        }
    }
);

struct MessageState {
    resources: Rc<Resources>,
    page_focus: Option<std::rc::Weak<PageFocus>>,
}

impl MessageHandler {
    fn new(mtm: MainThreadMarker, resources: Rc<Resources>, page_focus: Option<std::rc::Weak<PageFocus>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MessageState { resources, page_focus });
        // SAFETY: `init` of NSObject on the object allocated above, whose ivars are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// A WKFrameInfo is a snapshot. Even the URL can be identical after pre/index.html replaces the extension
/// iframe. Mark the initiating document in WebKit's isolated client world, where page scripts cannot copy the
/// mark. A detached frame fails evaluation. Only a generation number, never a filename, crosses this boundary.
const PANEL_CLOSED: &str = "rscodeFileInputClosed";
const CHECK_PANEL_DOCUMENT: &str = include_str!("file_input.js");

/// A nested about:srcdoc or about:blank can inherit the extension's origin. WebKit supplies that origin
/// separately from the request URL, with port zero when the custom scheme has no explicit port.
fn is_panel_origin(expected: &url::Url, scheme: &str, host: &str, port: isize) -> bool {
    scheme == HOST_SCHEME && !host.is_empty() && expected.host_str() == Some(host) && port == expected.port().unwrap_or_default() as isize
}

type PanelUrls = Retained<NSArray<NSURL>>;

struct UIState {
    view: Weak<WKWebView>,
    window: RefCell<Option<Weak<NSWindow>>>,
    origin: Rc<url::Url>,
    panels: Rc<OpenPanels>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodeGpuiWebviewUIDelegate"]
    #[ivars = UIState]
    struct UIDelegate;

    // SAFETY: the superclass is NSObject, which implements NSObjectProtocol.
    unsafe impl NSObjectProtocol for UIDelegate {}

    // SAFETY: the method below has the selector and signature WKUIDelegate declares.
    unsafe impl WKUIDelegate for UIDelegate {
        /// An `<input type=file>` in the page: the open panel, as a sheet on the view's window. Without this method WebKit
        /// on macOS acts as if the user cancelled (WKUIDelegate.h), so the input did nothing (rscode#1446). The input's
        /// `accept` types are not in WKOpenPanelParameters' public API, so every file may be picked, as in Safari.
        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn run_open_panel(&self, web_view: &WKWebView, parameters: &WKOpenPanelParameters, frame: &WKFrameInfo, completion_handler: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>) {
            if !self.owner(frame).is_some_and(|(view, _)| std::ptr::eq(&*view, web_view)) {
                return answer_open_panel(completion_handler, None);
            }
            let Some(generation) = self.ivars().panels.begin(completion_handler) else { return };
            // SAFETY: WebKit passes valid parameters on the main thread; both getters return a BOOL.
            let (folders, multiple) = unsafe { (parameters.allowsDirectories(), parameters.allowsMultipleSelection()) };
            let source = frame.retain();
            self.check_document(frame, generation, true, move |ui, window| {
                let panels = &ui.ivars().panels;
                let delegate = Weak::new(ui);
                let reply = panels.sheet_reply(generation, move |urls| {
                    let Some(ui) = delegate.load() else { return };
                    ui.check_document(&source, generation, false, move |ui, _| ui.ivars().panels.finish(generation, urls));
                });
                let sheet = crate::file_dialog::show_webview_open_panel(&window, open_panel_dialog(folders, multiple), reply);
                panels.set_sheet(generation, sheet);
            });
        }
    }

    // SAFETY: these methods have the selectors and signatures declared by WKNavigationDelegate.
    unsafe impl WKNavigationDelegate for UIDelegate {
        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        fn navigating(&self, _view: &WKWebView, _navigation: Option<&WKNavigation>) {
            self.ivars().panels.cancel();
        }

        #[unsafe(method(webView:didCommitNavigation:))]
        fn navigated(&self, _view: &WKWebView, _navigation: Option<&WKNavigation>) {
            // The outgoing page could have opened a panel during the provisional navigation.
            self.ivars().panels.cancel();
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn terminated(&self, _view: &WKWebView) {
            self.ivars().panels.cancel();
        }
    }

    // SAFETY: the selector and signature are WKScriptMessageHandler's. Only the client world has this handler.
    unsafe impl WKScriptMessageHandler for UIDelegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn document_hidden(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: WebKit passes a live message on the main thread. Check the type before reading its body.
            let Ok(body) = (unsafe { message.body() }).downcast::<NSString>() else { return };
            if let Ok(generation) = body.to_string().parse() {
                self.ivars().panels.cancel_if_current(generation);
            }
        }
    }
);

/// The open panel of a file input: a directory input (`webkitdirectory`) picks folders only, as Chromium's
/// SELECT_UPLOAD_FOLDER does, any other input files only.
fn open_panel_dialog(folders: bool, multiple: bool) -> crate::file_dialog::FileDialog {
    crate::file_dialog::FileDialog { files: !folders, folders, multiple, ..Default::default() }
}

/// Hands WebKit the picked URLs, or nil for a cancel; `urls` outlives the call.
fn answer_open_panel(completion: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>, urls: Option<PanelUrls>) {
    let pointer = urls.as_ref().map_or(std::ptr::null_mut(), |urls| Retained::as_ptr(urls).cast_mut());
    completion.call((pointer,));
}

impl UIDelegate {
    fn new(view: &WKWebView, window: &Window, origin: Rc<url::Url>) -> Retained<Self> {
        let this = Self::alloc(view.mtm()).set_ivars(UIState { view: Weak::new(view), window: RefCell::default(), origin, panels: Rc::default() });
        // SAFETY: NSObject's init on the allocated delegate with its ivars set.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.attach(window);
        this
    }

    fn attach(&self, window: &Window) {
        self.ivars().window.replace(crate::dialog::app_kit_window(window).map(Weak::from));
    }

    fn detach(&self) {
        self.ivars().window.take();
        self.ivars().panels.cancel();
    }

    fn owner(&self, frame: &WKFrameInfo) -> Option<(View, Retained<NSWindow>)> {
        let state = self.ivars();
        let view = state.view.load()?;
        let window = state.window.borrow().as_ref()?.load()?;
        if !std::ptr::eq(&*view.window()?, &*window) || view.isHiddenOrHasHiddenAncestor() || !window.isVisible() || window.isMiniaturized() {
            return None;
        }
        // SAFETY: WebKit's main thread holds the view and frame. The security origin and its strings
        // are retained. A missing request URL, page URL or weak owning view fails the check.
        let (sender, page, scheme, host, port) = unsafe {
            frame.request().URL()?;
            let origin = frame.securityOrigin();
            (frame.webView()?, view.URL()?.absoluteString()?, origin.protocol(), origin.host(), origin.port())
        };
        if !std::ptr::eq(&*sender, &*view) || !is_host_page(&state.origin, &page.to_string()) {
            return None;
        }
        is_panel_origin(&state.origin, &scheme.to_string(), &host.to_string(), port).then_some((view, window))
    }

    /// Validate before showing the sheet and again before handing a selection to WebKit. Neither callback
    /// keeps the delegate, window or view alive, and every asynchronous step checks the same generation.
    fn check_document(&self, frame: &WKFrameInfo, generation: u64, opening: bool, valid: impl FnOnce(&Self, Retained<NSWindow>) + 'static) {
        let Some((view, _)) = self.owner(frame) else { return self.ivars().panels.cancel_if_current(generation) };
        let script = NSString::from_str(&format!("({CHECK_PANEL_DOCUMENT})('{generation}', {opening}, '{PANEL_CLOSED}')"));
        let delegate = Weak::new(self);
        let source = frame.retain();
        let owner = move || {
            let ui = delegate.load()?;
            let (_, window) = ui.owner(&source)?;
            Some((ui, window))
        };
        let checked = self.ivars().panels.document_reply(generation, owner, move |(ui, window)| valid(&ui, window));
        // SAFETY: the frame belongs to this view, checked above. WebKit copies the block, runs it on the main
        // thread and reports an error if the frame has gone away before evaluation.
        unsafe { view.evaluateJavaScript_inFrame_inContentWorld_completionHandler(&script, Some(frame), &WKContentWorld::defaultClientWorld(self.mtm()), Some(&checked)) };
    }
}

#[derive(Default)]
struct OpenPanels {
    generation: Cell<u64>,
    pending: RefCell<Option<OpenPanel>>,
}

struct OpenPanel {
    generation: u64,
    completion: RcBlock<dyn Fn(*mut NSArray<NSURL>)>,
    sheet: Option<Retained<NSOpenPanel>>,
}

impl OpenPanels {
    fn begin(&self, completion: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>) -> Option<u64> {
        if self.pending.borrow().is_some() {
            answer_open_panel(completion, None);
            return None;
        }
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.pending.replace(Some(OpenPanel { generation, completion: completion.copy(), sheet: None }));
        Some(generation)
    }

    fn current(&self, generation: u64) -> bool {
        self.pending.borrow().as_ref().is_some_and(|panel| panel.generation == generation)
    }

    fn cancel_if_current(&self, generation: u64) {
        if self.current(generation) {
            self.cancel();
        }
    }

    fn set_sheet(&self, generation: u64, sheet: Option<Retained<NSOpenPanel>>) {
        if let Some(panel) = self.pending.borrow_mut().as_mut().filter(|panel| panel.generation == generation) {
            panel.sheet = sheet;
            return;
        }
        // Showing a sheet can synchronously hide or detach its owner before AppKit returns the panel.
        if let Some(sheet) = sheet {
            cancel_sheet(&sheet);
        }
    }

    fn document_reply<T: 'static>(self: &Rc<Self>, generation: u64, owner: impl FnOnce() -> Option<T> + 'static, valid: impl FnOnce(T) + 'static) -> RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> {
        let panels = Rc::downgrade(self);
        let check = Cell::new(Some((owner, valid)));
        RcBlock::new(move |result: *mut AnyObject, error: *mut NSError| {
            let Some((owner, valid)) = check.take() else { return };
            let Some(panels) = panels.upgrade().filter(|panels| panels.current(generation)) else { return };
            // SAFETY: WebKit owns the nullable result for this call. Accept only the script's true NSNumber.
            let same = error.is_null() && unsafe { result.as_ref() }.and_then(|value| value.downcast_ref::<NSNumber>()).is_some_and(NSNumber::boolValue);
            match same.then(owner).flatten() {
                Some(owner) => valid(owner),
                None => panels.cancel_if_current(generation),
            }
        })
    }

    /// The callback handed to AppKit. Its sheet may return after cancellation and even after another request.
    fn sheet_reply<F: FnOnce(PanelUrls) + 'static>(self: &Rc<Self>, generation: u64, recheck: F) -> impl FnOnce(Option<PanelUrls>) + use<F> {
        let panels = Rc::downgrade(self);
        move |urls| {
            let Some(panels) = panels.upgrade().filter(|panels| panels.current(generation)) else { return };
            panels.set_sheet(generation, None);
            match urls {
                Some(urls) => recheck(urls),
                None => panels.cancel_if_current(generation),
            }
        }
    }

    fn finish(&self, generation: u64, urls: PanelUrls) {
        if self.current(generation) && let Some(panel) = self.pending.take() {
            answer_open_panel(&panel.completion, Some(urls));
        }
    }

    fn cancel(&self) {
        // Take first: either AppKit or WebKit can call back synchronously.
        let Some(panel) = self.pending.take() else { return };
        if let Some(sheet) = panel.sheet {
            cancel_sheet(&sheet);
        }
        answer_open_panel(&panel.completion, None);
    }
}

fn cancel_sheet(sheet: &NSOpenPanel) {
    // SAFETY: the caller holds the request's NSOpenPanel on the main thread. cancel: accepts nil.
    unsafe { sheet.cancel(None) };
}

impl Drop for OpenPanels {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct SchemeState {
    resources: Rc<Resources>,
    /// Loads in flight; a task WebKit stopped is dropped here and must get no more callbacks.
    tasks: RefCell<HashMap<usize, Retained<ProtocolObject<dyn WKURLSchemeTask>>>>,
    session: OnceLock<Retained<NSURLSession>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodeGpuiWebviewSchemeHandler"]
    #[ivars = SchemeState]
    struct SchemeHandler;

    // SAFETY: the superclass is NSObject, which implements NSObjectProtocol.
    unsafe impl NSObjectProtocol for SchemeHandler {}

    // SAFETY: the methods below have the selectors and signatures WKURLSchemeHandler declares.
    unsafe impl WKURLSchemeHandler for SchemeHandler {
        #[unsafe(method(webView:startURLSchemeTask:))]
        fn start_task(&self, _web_view: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            self.start(task);
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        fn stop_task(&self, _web_view: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            self.ivars().tasks.borrow_mut().remove(&(task as *const _ as usize));
        }
    }
);

impl SchemeHandler {
    fn new(mtm: MainThreadMarker, state: SchemeState) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(state);
        // SAFETY: `init` of NSObject on the object allocated above, whose ivars are set.
        unsafe { msg_send![super(this), init] }
    }

    fn start(&self, task: &ProtocolObject<dyn WKURLSchemeTask>) {
        // SAFETY: WebKit passes a valid task, on the main thread.
        let request = unsafe { task.request() };
        let Some(url) = request.URL() else { return respond(task, (404, Vec::new(), Vec::new())) };
        let scheme = url.scheme().map(|scheme| scheme.to_string().to_ascii_lowercase()).unwrap_or_default();
        // Only HTTPS may fall through to NSURLSession. NSURL's path accessor decodes escapes.
        if scheme != "https" {
            let Some(uri) = url.absoluteString() else { return respond(task, (404, Vec::new(), Vec::new())) };
            let method = request.HTTPMethod().map(|method| method.to_string()).unwrap_or_default();
            return respond(task, self.ivars().resources.serve_host(&method, &uri.to_string()));
        }
        let host = url.host().map(|host| host.to_string().to_ascii_lowercase()).unwrap_or_default();
        let path = url.path().map(|path| path.to_string()).unwrap_or_default();
        let query = url.query().map(|query| crate::uri::percent_decode(&query.to_string())).unwrap_or_default();
        let range = request.valueForHTTPHeaderField(&NSString::from_str("Range")).map(|range| range.to_string());
        let state = self.ivars();
        let key = task as *const _ as usize;
        state.tasks.borrow_mut().insert(key, task.retain());
        let this = self.retain();
        let answer = move |response: Response| {
            let Some(task) = this.ivars().tasks.borrow_mut().remove(&key) else { return };
            respond(&task, response);
        };
        if !state.resources.serve(&scheme, &host, &path, &query, range, answer) {
            self.fetch(task, key);
        }
    }

    /// Requests to the network, which the service worker leaves to the browser upstream.
    fn fetch(&self, task: &ProtocolObject<dyn WKURLSchemeTask>, key: usize) {
        let state = self.ivars();
        // SAFETY: main thread; the session retains the configuration and the main queue.
        let session = state.session.get_or_init(|| unsafe {
            NSURLSession::sessionWithConfiguration_delegate_delegateQueue(&NSURLSessionConfiguration::defaultSessionConfiguration(), None, Some(&NSOperationQueue::mainQueue()))
        });
        let this = self.retain();
        let completion = RcBlock::new(move |data: *mut NSData, response: *mut NSURLResponse, error: *mut NSError| {
            let Some(task) = this.ivars().tasks.borrow_mut().remove(&key) else { return };
            // SAFETY: NSURLSession passes valid objects or null, on the main queue it was given.
            unsafe {
                match (response.as_ref(), error.as_ref()) {
                    (Some(response), None) => {
                        task.didReceiveResponse(response);
                        if let Some(data) = data.as_ref() {
                            task.didReceiveData(data);
                        }
                        task.didFinish();
                    }
                    (_, Some(error)) => task.didFailWithError(error),
                    (None, None) => respond(&task, (502, Vec::new(), Vec::new())),
                }
            }
        });
        // SAFETY: `task` is still in `tasks`, so WebKit has not stopped it.
        let request = unsafe { task.request() };
        // SAFETY: the session copies `completion`; `request` is alive for the call.
        let data_task = unsafe { session.dataTaskWithRequest_completionHandler(&request, &completion) };
        data_task.resume();
    }
}

fn respond(task: &ProtocolObject<dyn WKURLSchemeTask>, (status, headers, body): Response) {
    // SAFETY: the caller holds a task WebKit has not stopped.
    let request = unsafe { task.request() };
    let url = request.URL().expect("a scheme task has a URL");
    let length = body.len().to_string();
    let keys: Vec<Retained<NSString>> = headers.iter().map(|(key, _)| NSString::from_str(key)).chain([NSString::from_str("Content-Length")]).collect();
    let values: Vec<Retained<NSString>> = headers.iter().map(|(_, value)| NSString::from_str(value)).chain([NSString::from_str(&length)]).collect();
    let fields = NSDictionary::from_slices(&keys.iter().map(|key| &**key).collect::<Vec<_>>(), &values.iter().map(|value| &**value).collect::<Vec<_>>());
    let response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(NSHTTPURLResponse::alloc(), &url, status as isize, Some(&NSString::from_str("HTTP/1.1")), Some(&fields)).expect("an HTTP response");
    // SAFETY: response, data, finish in the order WKURLSchemeTask requires, on a task WebKit has not stopped (it raises on a stopped one).
    unsafe {
        task.didReceiveResponse(&response);
        task.didReceiveData(&NSData::from_vec(body));
        task.didFinish();
    }
}

static ORIGINAL_HANDLES_URL_SCHEME: OnceLock<Imp> = OnceLock::new();

/// `-[WKWebViewConfiguration setURLSchemeHandler:forURLScheme:]` refuses schemes `+[WKWebView handlesURLScheme:]`
/// claims; answering NO for https lets the handler stand in for the service worker on `https://*.vscode-cdn.net`.
fn allow_https_scheme_handler() {
    ORIGINAL_HANDLES_URL_SCHEME.get_or_init(|| {
        let method = WKWebView::class().class_method(sel!(handlesURLScheme:)).expect("+[WKWebView handlesURLScheme:]");
        let replacement: extern "C-unwind" fn(&AnyClass, Sel, &NSString) -> Bool = handles_url_scheme;
        // SAFETY: the replacement has the method's signature, `+ (BOOL)handlesURLScheme:(NSString *)`.
        unsafe { method.set_implementation(std::mem::transmute::<extern "C-unwind" fn(&AnyClass, Sel, &NSString) -> Bool, Imp>(replacement)) }
    });
}

extern "C-unwind" fn handles_url_scheme(class: &AnyClass, selector: Sel, scheme: &NSString) -> Bool {
    if scheme.to_string() == "https" {
        return Bool::NO;
    }
    let original = *ORIGINAL_HANDLES_URL_SCHEME.get().expect("swizzled");
    // SAFETY: the original implementation of the same method.
    let original: extern "C-unwind" fn(&AnyClass, Sel, &NSString) -> Bool = unsafe { std::mem::transmute(original) };
    original(class, selector, scheme)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use block2::RcBlock;
    use objc2::runtime::NSObject;
    use objc2::{ClassType, sel};
    use objc2_foundation::{NSArray, NSNumber, NSOperatingSystemVersion, NSProcessInfo, NSString, NSURL};
    use objc2_web_kit::{WKFullscreenState, WKWebView};

    use super::{EscapeConsumingWebView, OpenPanels, Retained, UIDelegate, answer_open_panel, forward_element_escape, is_panel_origin, open_panel_dialog, set_inspectable};

    #[test]
    fn only_element_full_screen_forwards_escape_past_the_web_view() {
        forward_element_escape(WKFullscreenState::NotInFullscreen, || panic!("Escape would leave window full screen"));
        for state in [WKFullscreenState::EnteringFullscreen, WKFullscreenState::InFullscreen, WKFullscreenState::ExitingFullscreen] {
            let mut forwarded = false;
            forward_element_escape(state, || forwarded = true);
            assert!(forwarded);
        }
    }

    /// WKWebView on macOS 13.0 to 13.2 has no `setInspectable:`, as a plain NSObject has none: the message would raise
    /// and abort the test (rscode#351, rscode#353).
    #[test]
    fn set_inspectable_skips_a_view_without_the_selector() {
        set_inspectable(&NSObject::new());
    }

    /// The check keeps remote inspection on from macOS 13.3, where WKWebView has the selector.
    #[test]
    fn web_view_has_set_inspectable_from_macos_13_3() {
        let from_13_3 = NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion { majorVersion: 13, minorVersion: 3, patchVersion: 0 });
        assert_eq!(WKWebView::class().instance_method(sel!(setInspectable:)).is_some(), from_13_3);
    }

    /// The view subclass overrides `cancelOperation:` itself; without that override an unhandled Escape reaches
    /// NSWindow and leaves full screen (rscode#921).
    #[test]
    fn web_view_consumes_cancel_operation() {
        // class_copyMethodList only lists methods defined directly on the subclass.
        assert!(EscapeConsumingWebView::class().instance_methods().iter().any(|method| method.name() == sel!(cancelOperation:)));
    }

    #[test]
    fn notification_hit_testing_uses_the_same_top_left_hole_on_both_appkit_axes() {
        use super::{ClipView, NSPoint, NSRect, NSSize, page_hole_contains};

        for class in [EscapeConsumingWebView::class(), ClipView::class()] {
            assert!(class.instance_methods().iter().any(|method| method.name() == sel!(hitTest:)));
        }
        let bounds = NSRect::new(NSPoint::new(4., 7.), NSSize::new(500., 400.));
        let hole = NSRect::new(NSPoint::new(100., 20.), NSSize::new(300., 50.));
        for flipped in [true, false] {
            let hit = |x, y| {
                let local = NSPoint::new(x + 4., 7. + if flipped { y } else { 400. - y });
                page_hole_contains(hole, bounds, flipped, local)
            };
            assert!(hit(100., 20.) && hit(399.5, 69.5));
            assert!(!hit(99.5, 20.) && !hit(100., 19.5));
            assert!(!hit(400., 20.) && !hit(100., 70.));
            assert!(!hit(100., 380.), "the vertically mirrored point must still reach the page");
        }
    }

    /// `<input type=file webkitdirectory>` picks folders only and a plain input files only, as Chromium's
    /// select_file_dialog_mac does; `multiple` passes through.
    #[test]
    fn a_directory_input_picks_folders_only() {
        for multiple in [false, true] {
            let folder = open_panel_dialog(true, multiple);
            assert_eq!((folder.files, folder.folders, folder.multiple), (false, true, multiple));
            let files = open_panel_dialog(false, multiple);
            assert_eq!((files.files, files.folders, files.multiple), (true, false, multiple));
        }
    }

    /// Without `runOpenPanelWithParameters` WebKit on macOS acts as if the user cancelled, so a file input does
    /// nothing (rscode#1446).
    #[test]
    fn the_ui_delegate_answers_a_file_input() {
        assert!(UIDelegate::class().instance_method(sel!(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:)).is_some());
    }

    #[test]
    fn a_file_input_must_have_the_assigned_security_origin() {
        let expected = url::Url::parse("vscode-webview://extension/index.html").unwrap();
        assert!(is_panel_origin(&expected, "vscode-webview", "extension", 0));
        assert!(!is_panel_origin(&expected, "vscode-webview", "other", 0));
        assert!(!is_panel_origin(&expected, "https", "extension", 0));
        assert!(!is_panel_origin(&expected, "vscode-webview", "extension", 8443));
        assert!(!is_panel_origin(&expected, "", "", 0));
    }

    fn picked_files() -> Retained<NSArray<NSURL>> {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str("/picked.txt"), false);
        NSArray::from_retained_slice(&[url])
    }

    type Answers = Rc<RefCell<Vec<Option<Vec<String>>>>>;

    fn record_answers(answers: &Answers) -> RcBlock<dyn Fn(*mut NSArray<NSURL>)> {
        let record = answers.clone();
        RcBlock::new(move |urls: *mut NSArray<NSURL>| {
            // SAFETY: answer_open_panel passes null or an NSArray it keeps alive for the call.
            let urls = unsafe { urls.as_ref() };
            record.borrow_mut().push(urls.map(|urls| urls.iter().filter_map(|url| url.path()).map(|path| path.to_string()).collect()));
        })
    }

    /// The picked file reaches WebKit's completion handler, and a cancel completes it with nil.
    #[test]
    fn picked_files_reach_the_page_and_a_cancel_hands_back_nil() {
        let answers = Rc::default();
        let completion = record_answers(&answers);
        answer_open_panel(&completion, Some(picked_files()));
        answer_open_panel(&completion, None);
        assert_eq!(*answers.borrow(), vec![Some(vec!["/picked.txt".to_owned()]), None]);
    }

    /// Drive the same delayed callback given to show_webview_open_panel, with a real copied WebKit block.
    #[test]
    fn hiding_a_view_cancels_before_the_sheet_replies() {
        let panels = Rc::<OpenPanels>::default();
        let answers = Rc::default();
        let id = panels.begin(&record_answers(&answers)).unwrap();
        let reply = panels.sheet_reply(id, |_| panic!("a hidden view must not receive the selection"));
        panels.cancel();
        assert_eq!(*answers.borrow(), vec![None]);
        reply(Some(picked_files()));
        panels.cancel();
        assert_eq!(*answers.borrow(), vec![None]);
    }

    #[test]
    fn replacing_the_document_isolates_the_next_file_input_from_late_replies() {
        let panels = Rc::<OpenPanels>::default();
        let old = Rc::default();
        let first = panels.begin(&record_answers(&old)).unwrap();
        let late = panels.sheet_reply(first, |_| panic!("the old frame has gone"));
        panels.cancel_if_current(first);
        assert_eq!(*old.borrow(), vec![None]);

        let new = Rc::default();
        let second = panels.begin(&record_answers(&new)).unwrap();
        let owner = panels.clone();
        let reply = panels.sheet_reply(second, move |urls| owner.finish(second, urls));
        panels.cancel_if_current(first);
        late(Some(picked_files()));
        assert!(new.borrow().is_empty());
        reply(Some(picked_files()));
        assert_eq!(*new.borrow(), vec![Some(vec!["/picked.txt".to_owned()])]);
        assert_eq!(*old.borrow(), vec![None]);
    }

    #[test]
    fn cancelling_a_sheet_or_dropping_its_owner_answers_nil_once() {
        let answers = Rc::default();
        let panels = Rc::<OpenPanels>::default();
        let id = panels.begin(&record_answers(&answers)).unwrap();
        let reply = panels.sheet_reply(id, |_| panic!("no selection to recheck"));
        reply(None);
        assert_eq!(*answers.borrow(), vec![None]);
        panels.finish(id, picked_files());
        let next = panels.begin(&record_answers(&answers)).unwrap();
        let late = panels.sheet_reply(next, |_| panic!("the view has dropped"));
        drop(panels);
        late(Some(picked_files()));
        assert_eq!(*answers.borrow(), vec![None, None]);
    }

    #[test]
    fn moving_windows_while_the_document_check_is_pending_discards_the_picks() {
        let panels = Rc::<OpenPanels>::default();
        let answers = Rc::default();
        let id = panels.begin(&record_answers(&answers)).unwrap();
        let pending = Rc::new(RefCell::new(None));
        let check = pending.clone();
        let owner = panels.clone();
        let reply = panels.sheet_reply(id, move |urls| {
            let current = owner.clone();
            *check.borrow_mut() = Some(owner.document_reply(id, || Some(()), move |()| current.finish(id, urls)));
        });
        reply(Some(picked_files()));
        assert!(answers.borrow().is_empty());
        panels.cancel();
        let same = NSNumber::new_bool(true);
        pending.take().unwrap().call((Retained::as_ptr(&same).cast_mut().cast(), std::ptr::null_mut()));
        assert_eq!(*answers.borrow(), vec![None]);
    }

    #[test]
    fn only_a_current_document_with_a_live_owner_gets_the_selection() {
        for (same_document, attached) in [(false, true), (true, false), (true, true)] {
            let panels = Rc::<OpenPanels>::default();
            let answers = Rc::default();
            let id = panels.begin(&record_answers(&answers)).unwrap();
            let duplicate = Rc::default();
            assert!(panels.begin(&record_answers(&duplicate)).is_none());
            assert_eq!(*duplicate.borrow(), vec![None]);

            let owner = panels.clone();
            let reply = panels.document_reply(id, move || attached.then_some(()), move |()| owner.finish(id, picked_files()));
            let same = NSNumber::new_bool(same_document);
            let args = (Retained::as_ptr(&same).cast_mut().cast(), std::ptr::null_mut());
            reply.call(args);
            reply.call(args);
            assert_eq!(*answers.borrow(), vec![(same_document && attached).then(|| vec!["/picked.txt".to_owned()])]);
        }
    }
}
