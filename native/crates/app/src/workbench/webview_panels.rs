//! mainThreadWebviews.ts and mainThreadWebviewPanels.ts: an extension's webview panels as editors of the group,
//! each drawn by a native `Webview` over the editor's body.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use exthost::session::{URL_PROTOCOL, VSBUFFER_KEY};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{App, Bounds, Context, Div, FocusHandle, Keystroke, Modifiers, Pixels, Window, canvas, div, prelude::*};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Workbench;
use super::custom_editors::{CustomEditor, CustomEditors};
use super::media_preview::MediaPreview;
use super::opener::{ContributedOpeners, OpenOptions, Target};
use super::webview_views::WEBVIEW_VIEW_SCHEME;
use crate::commands::Outcome;
use crate::editor::{OpenEditor, TextDocument};
use crate::host_sync::WebviewTab;
use crate::theme::ThemeKind;
use crate::webview::{self, Webview, WebviewEvent};

/// `Schemas.webviewPanel`.
pub const WEBVIEW_PANEL_SCHEME: &str = "webview-panel";
/// editorService.ts `ACTIVE_GROUP` and `SIDE_GROUP`, as a `viewColumn` of the show options.
const ACTIVE_GROUP: i64 = -1;
pub(super) const SIDE_GROUP: i64 = -2;
/// webviewEditorInput.ts `WebviewInput.typeId`, the id of a webview editor in the editor state.
pub(super) const WEBVIEW_INPUT: &str = "workbench.editors.webviewInput";
/// mainThreadWebviewPanels.ts `WebviewViewTypeTransformer`: the editor's view type is the extension's with this prefix.
const VIEW_TYPE_PREFIX: &str = "mainThreadWebview-";

/// GPUI paints menus over its own views. WebView2 cuts their rectangles out of its child window.
const HIDE_PANEL_UNDER_MENU: bool = !webview::DRAWN_BY_GPUI && !cfg!(target_os = "windows");

/// A click can focus WebView2 a frame before the host page's 250 ms focus poll.
/// Only its own GPUI window can consume GotFocus or give the keyboard back.
fn sync_panel_keyboard(page: &Webview, window: &mut Window, cx: &mut gpui::App, gpui_focused: &mut bool, menu_open: bool) {
    #[cfg(target_os = "windows")]
    if !page.view().belongs_to(window) {
        return;
    }
    if page.take_native_focus(window) && *gpui_focused && !menu_open && page.has_keyboard() {
        window.blur(cx);
        *gpui_focused = window.focused(cx).is_some();
    }
    if *gpui_focused {
        page.release_keyboard();
    }
}

/// README and Welcome media render outside the main window's focus pass in an auxiliary
/// editor. Like a panel, the live child can give up its keyboard only to its own window.
#[cfg(windows)]
pub(super) fn sync_auxiliary_webview(page: &Webview, covered: bool, window: &mut Window, cx: &mut App) {
    if covered {
        if page.view().belongs_to(window) {
            page.hide();
        }
    } else {
        let mut focused = window.focused(cx).is_some();
        if focused {
            sync_panel_keyboard(page, window, cx, &mut focused, false);
        }
    }
}

/// A fresh document identity even when a disposed panel's handle is reused before the native view exists.
fn next_document_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(target_os = "windows")]
pub(crate) fn normalize_webview_menu_focus(native_focused: bool, window: &mut Window, cx: &mut Context<Workbench>) {
    if native_focused {
        window.blur(cx);
    }
}

#[derive(Default)]
pub struct WebviewPanels {
    pub(super) panels: Vec<WebviewPanel>,
    #[cfg(windows)]
    window_focus: Option<Rc<WindowFocus>>,
    #[cfg(all(test, windows))]
    pub(super) simulate_webview2: bool,
    pub(super) custom_editors: CustomEditors,
    events: Option<UnboundedSender<WebviewEvent>>,
    /// `$registerSerializer` view types.
    serializers: HashSet<String>,
    /// Generated keyboard profile of the focused Markdown Editor. Loaded only on its first key.
    markdown_keys: Option<HashSet<crate::keybindings::Chord>>,
    pub(super) insets: Vec<super::editor_insets::EditorInset>,
    /// The view states the host heard last.
    view_states: Value,
    /// The validated panel only while its menu action runs, including Cut, Copy, Paste and Copy Image.
    pub(super) context_menu_panel: Option<WebviewMenuOwner>,
    /// Only the extension callback that received a menu argument can forward it to a clipboard command.
    menu_callbacks: HashMap<String, PendingWebviewMenu>,
    /// Only the image viewer asked to copy may answer with clipboard bytes.
    pub(super) pending_image_copy: Option<String>,
}

/// The same focus and page checks apply after activation and after an extension callback.
pub(crate) struct PendingWebviewMenu {
    owner: WebviewMenuOwner,
    #[cfg(target_os = "windows")]
    generation: u64,
    #[cfg(windows)]
    native_generation: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct WebviewMenuOwner {
    pub(super) handle: String,
    window: gpui::AnyWindowHandle,
    start: u32,
    instance: Option<webview::WebviewInstance>,
    document_generation: u64,
    #[cfg(target_os = "linux")]
    keyboard_generation: u64,
    #[cfg(windows)]
    paste: Option<webview::MenuPaste>,
    edit_superseded: bool,
}

/// notificationsCenter.ts and notificationsToasts.ts focus the active editor group. The page that
/// gave up the keyboard can instead be a contributed view, or an editor in another split.
pub(super) struct NotificationWebview {
    group: u32,
    pub(super) editor: WebviewMenuOwner,
    #[cfg(any(target_os = "macos", test))]
    saved_selection: bool,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotificationSelection {
    Save,
    Restore,
}

impl WebviewMenuOwner {
    pub(crate) fn deferred(self, _window: &Window) -> PendingWebviewMenu {
        PendingWebviewMenu {
            #[cfg(windows)]
            native_generation: self.instance.as_ref().and_then(webview::WebviewInstance::input_generation),
            owner: self,
            #[cfg(target_os = "windows")]
            generation: _window.focus_request_generation(),
        }
    }

    fn matches_document(&self, panel: &WebviewPanel) -> bool {
        self.handle == panel.handle && self.document_generation == panel.document_generation && match &panel.webview {
            Some(webview) => self.owns(webview),
            None => self.instance.is_none(),
        }
    }

    fn owns(&self, webview: &Webview) -> bool {
        self.instance.as_ref().is_some_and(|instance| instance.matches(&webview.instance()))
    }
}

/// webviewEditorInput.ts `WebviewInput.resource`: `webview-panel/webview-<providerId>-<resourceId>`, the provider id
/// `undefined` when the panel was opened without one.
pub(super) fn webview_panel_path(provider_id: Option<&str>, resource_id: &str) -> PathBuf {
    PathBuf::from(format!("webview-panel/webview-{}-{resource_id}", provider_id.unwrap_or("undefined")))
}

#[cfg(any(target_os = "macos", windows, test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageFocusTarget {
    Editor(u32),
    View,
}

/// One explicit cross-window focus request, bound to the live page and its destination.
/// A pending host-page load must never queue an unconditional "focus" script.
#[cfg(windows)]
struct WindowFocus {
    workbench: gpui::WeakEntity<Workbench>,
    handle: String,
    target: PageFocusTarget,
    attached: std::cell::OnceCell<AttachedFocus>,
}

#[cfg(windows)]
struct AttachedFocus {
    page: webview::WebviewInstance,
    window: gpui::AnyWindowHandle,
    generation: u64,
    _activation: gpui::Subscription,
    _visibility: gpui::Subscription,
}

#[cfg(windows)]
impl WebviewPanels {
    pub(super) fn cancel_window_focus_for(&mut self, handle: &str) {
        if self.window_focus.as_ref().is_some_and(|request| request.handle == handle) {
            self.window_focus = None;
        }
    }
}

pub(super) struct WebviewPanel {
    pub(super) handle: String,
    /// The scheme and path of the editor's model: `webview-panel/webview-<providerId>-<resourceId>`
    /// (webviewEditorInput.ts), or a custom text editor's resource.
    pub(super) scheme: String,
    pub(super) path: PathBuf,
    /// The extension's view type; the editor id is `mainThreadWebview-<viewType>` (`WebviewViewTypeTransformer`).
    pub(super) view_type: String,
    pub(super) title: String,
    pub(super) extension_id: String,
    /// `webviewOriginStore.getOrigin`: one origin per view type and extension, so its storage persists.
    pub(super) origin: String,
    pub(super) html: String,
    /// `IWebviewContentOptions`.
    pub(super) content_options: Value,
    pub(super) retain_context_when_hidden: bool,
    /// `WebviewOptions.allowFullscreen`: the page's frame may go fullscreen (`allow=fullscreen`).
    pub(super) allow_fullscreen: bool,
    /// `do-update-state`: what `vscode.setState` stored, given back when a released webview loads again.
    pub(super) state: Value,
    /// `$setIconPath`: the light and the dark theme's icon file.
    icon: Option<(PathBuf, PathBuf)>,
    /// Created when the editor first shows; released while hidden unless `retainContextWhenHidden`.
    pub(super) webview: Option<Webview>,
    /// GPUI tests run without WebKit. Supply its page state and the element's focus handle.
    #[cfg(test)]
    test_element: Option<(webview::PageFocus, FocusHandle)>,
    #[cfg(test)]
    test_selections: std::cell::RefCell<Vec<NotificationSelection>>,
    document_generation: u64,
    /// overlayWebview.ts `_firstLoadPendingMessages`: the messages posted before the first webview was made.
    pub(super) first_load_messages: Option<Vec<Value>>,
    pub(super) custom: Option<CustomEditor>,
    /// A custom text editor's tab, by model id: each editor of the resource has a webview of its own
    /// (`supportsMultipleEditorsPerDocument`).
    pub(super) editor: Option<u32>,
    /// A built-in media preview's page, which talks to the workbench instead of an extension.
    pub(super) media: Option<MediaPreview>,
    /// `enableFindWidget` of the panel options, and the find widget's state (`webviewFindWidgetVisible`,
    /// `webviewFindWidgetFocused`).
    pub(super) find_enabled: bool,
    /// The files of an Images Preview (contrib/imageCarousel), whose page talks to the workbench.
    pub(super) carousel: Option<Vec<PathBuf>>,
    find_visible: bool,
    find_focused: bool,
    /// webviewElement.ts `_focused`: between the host page's `did-focus` and `did-blur`.
    pub(super) focused: bool,
    /// GTK releases the keyboard immediately but the page can still report its pre-notification focus.
    #[cfg(target_os = "linux")]
    released_to_notifications: Cell<bool>,
    /// Where the webview was placed last, in window coordinates.
    bounds: Rc<Cell<Bounds<Pixels>>>,
    #[cfg(test)]
    recorded: std::cell::OnceCell<Rc<webview::Placement>>,
    /// Hidden under a menu, quick input or the modal part: the body stops placing (and so showing) the webview.
    covered: bool,
    /// Restored from the editor state (`LazilyResolvedWebviewEditorInput`): `$deserializeWebviewPanel` waits for
    /// the editor to show and a serializer of its view type.
    revive: bool,
    /// A restored panel whose extension is not installed or enabled: its editor shows the error instead of a webview.
    unavailable: bool,
}

/// mainThreadWebviewPanels.ts `webviewPanel.extensionUnavailable`.
fn unavailable_webview_message(extension: &str) -> String {
    crate::nls::localize_args("vs/workbench/api/browser/mainThreadWebviewPanels#webviewPanel.extensionUnavailable", "This view can't be restored because the extension that created it ('{0}') is not installed or enabled.", &[extension])
}

impl Workbench {
    pub(crate) fn handle_webview_request(&mut self, method: &str, args: &[Value], window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Null);
        let handle = arg(0).as_str().unwrap_or_default().to_owned();
        match method {
            "$createWebviewPanel" => self.create_webview_panel(args, window, cx),
            "$registerSerializer" => {
                self.webview_panels.serializers.insert(handle);
                // A restored panel that shows revives on the next render (webviewWorkbenchService.ts `reviveFor`).
                cx.notify();
            }
            "$unregisterSerializer" => {
                self.webview_panels.serializers.remove(&handle);
            }
            "$disposeWebview" => {
                if let Some((group, index)) = self.webview_editor_group(&handle) {
                    self.with_group(group, |workbench| workbench.editors.close(index));
                    self.close_group_if_empty(group, cx);
                    self.editors_changed(cx);
                }
            }
            "$reveal" => self.reveal_webview_panel(&handle, &arg(1), window, cx),
            "$setTitle" => {
                if let Some(panel) = self.webview_panel_mut(&handle) {
                    panel.title = arg(1).as_str().unwrap_or_default().to_owned();
                    let title = panel.title.clone();
                    if let Some(webview) = &mut panel.webview {
                        webview.send("set-title", json!(title));
                    }
                    self.editors_changed(cx);
                }
            }
            "$setIconPath" => {
                if let Some(panel) = self.webview_panel_mut(&handle) {
                    let file = |uri: &Value| (uri["scheme"] == "file").then(|| PathBuf::from(crate::uri::json_fs_path(uri)));
                    let icon = arg(1);
                    panel.icon = file(&icon["light"]).zip(file(&icon["dark"]));
                    cx.notify();
                }
            }
            "$setHtml" => {
                if let Some(panel) = self.webview_panel_mut(&handle) {
                    panel.html = arg(1).as_str().unwrap_or_default().to_owned();
                    panel.update_content();
                }
            }
            "$setOptions" => {
                if let Some(panel) = self.webview_panel_mut(&handle) {
                    let options = arg(1);
                    // webviewElement.ts `contentOptions`: skip the reload when every content option is equal.
                    if options == panel.content_options {
                        return Outcome::done();
                    }
                    panel.content_options = options;
                    if let Some(webview) = &panel.webview {
                        webview.set_local_resource_roots(local_resource_roots(&panel.content_options));
                    }
                    panel.update_content();
                }
            }
            "$postMessage" => {
                let Some(panel) = self.webview_panel_mut(&handle) else { return Outcome::Ready(Ok(json!(false))) };
                // deserializeWebviewMessage runs in the host page's bridge, where the ArrayBuffers are made.
                let buffers: Vec<Value> = args.iter().skip(2).map(|buffer| buffer[VSBUFFER_KEY].clone()).collect();
                let message = json!({ "message": arg(1), "buffers": buffers });
                match (&mut panel.webview, &mut panel.first_load_messages) {
                    (Some(webview), _) => webview.send("message", message),
                    (None, Some(pending)) => pending.push(message),
                    (None, None) => return Outcome::Ready(Ok(json!(false))),
                }
                return Outcome::Ready(Ok(json!(true)));
            }
            _ => {}
        }
        Outcome::done()
    }

    /// `$createWebviewPanel`: the panel opens pinned in the group of its view column and, unless `preserveFocus`,
    /// takes the focus.
    fn create_webview_panel(&mut self, args: &[Value], window: &mut Window, cx: &mut Context<Self>) {
        // A short call from an extension reaches upstream as undefined per field, not a crash, so read tolerantly (#816).
        const NULL: Value = Value::Null;
        let at = |index: usize| args.get(index).unwrap_or(&NULL);
        let (extension, handle, view_type, init, show) = (at(0), at(1).as_str().unwrap_or_default(), at(2).as_str().unwrap_or_default(), at(3), at(4));
        // mainThreadWebviewPanels.ts opens the panel with `providedViewType: viewType`, the `providerId` of its resource:
        // an `editor/title` command gets that resource, and Claude Code opens another chat tab only when its path names
        // the view type (`claudeVSCodePanel`), refocusing the open one otherwise.
        let path = webview_panel_path(Some(view_type), handle);
        let document = TextDocument::from_text(WEBVIEW_PANEL_SCHEME, &path, "", "utf8".into(), None, &self.languages, &self.settings.lock().unwrap());
        let title = init["title"].as_str().unwrap_or_default().to_owned();
        let retain = init["panelOptions"]["retainContextWhenHidden"] == true;
        let mut panel = WebviewPanel::new(handle.to_owned(), WEBVIEW_PANEL_SCHEME.into(), path, view_type, title, extension, init["webviewOptions"].clone(), retain, None);
        panel.find_enabled = init["panelOptions"]["enableFindWidget"] == true;
        self.webview_panels.panels.push(panel);
        let column = &show["viewColumn"];
        let target = match self.webview_target_group(column) {
            Some(group) => group,
            None => {
                self.leave_locked_group(WEBVIEW_PANEL_SCHEME, &document.path);
                self.editors.id
            }
        };
        let preserve_focus = show["preserveFocus"] == true;
        self.open_in_group(target, preserve_focus, |workbench| workbench.editors.open(document, false));
        self.editors_changed(cx);
        if !preserve_focus {
            self.focus_webview_panel(handle, window, cx);
        }
    }

    /// webviewWorkbenchService.ts `revealWebview`: the panel shows in the group of the view column, moving there
    /// from its group (webviewPanel.contribution.ts `onEditorOpening`); without a column it shows where it is.
    pub(super) fn reveal_webview_panel(&mut self, handle: &str, show: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let Some((group, index)) = self.webview_editor_group(handle) else { return };
        let target = self.webview_target_group(&show["viewColumn"]).unwrap_or(group);
        let preserve_focus = show["preserveFocus"] == true;
        #[cfg(windows)]
        if preserve_focus {
            self.webview_panels.cancel_window_focus_for(handle);
        }
        self.open_in_group(target, preserve_focus, |workbench| {
            if target == group {
                workbench.editors.activate(index);
                return;
            }
            let editor = workbench.with_group(group, |workbench| workbench.editors.take_editor(index));
            workbench.insert_moved_editor(editor);
        });
        if target != group {
            self.close_group_if_empty(group, cx);
        }
        self.editors_changed(cx);
        if !preserve_focus {
            self.focus_webview_panel(handle, window, cx);
        }
    }

    /// Runs `open` in `group`, which becomes the active group unless `stay`: a preserveFocus open of a webview
    /// leaves the active group (webviewWorkbenchService.ts `EditorActivation.RESTORE`).
    fn open_in_group(&mut self, group: u32, stay: bool, open: impl FnOnce(&mut Self)) {
        match stay {
            true => self.with_group(group, open),
            false => {
                self.activate_group(group);
                open(self);
            }
        }
    }

    /// mainThreadWebviewPanels.ts `getTargetGroupFromShowOptions`, resolved to a group: none for the active group
    /// (no column, ACTIVE, or one empty group); SIDE is the group beside the active one, made when missing; a column
    /// past the last group adds one group after the last.
    pub(super) fn webview_target_group(&mut self, column: &Value) -> Option<u32> {
        let column = column.as_i64().filter(|column| *column != ACTIVE_GROUP)?;
        let groups = self.groups_in_grid_order();
        if groups.len() == 1 && self.editors.editors.is_empty() {
            return None;
        }
        let direction = self.side_by_side_direction();
        if column == SIDE_GROUP {
            // editorGroupFinder.ts: a locked side group gives way to a new one.
            let side = self.group_in_direction(direction).filter(|group| !self.editors.locked.contains(group));
            return Some(side.unwrap_or_else(|| self.add_group_beside(direction)));
        }
        let index = usize::try_from(column).ok()?;
        Some(match groups.get(index) {
            Some(&group) => group,
            None => self.with_group(*groups.last().expect("one group at least"), |workbench| workbench.add_group_beside(direction)),
        })
    }

    /// The editor is a webview panel's or a custom editor's, which draws a webview in place of the text.
    pub(super) fn shows_webview(&self, editor: &OpenEditor) -> bool {
        self.webview_panels.panels.iter().any(|panel| panel.shows(editor))
    }

    /// The body of a webview editor: an empty box the native view is placed over once laid out. `shown` is the
    /// shown editor's scheme, path and model id, taken before the call so the editor's borrow ends there.
    pub(super) fn webview_editor_body(&mut self, shown: &(String, PathBuf, u32), window: &mut Window, cx: &mut Context<Self>) -> Div {
        // webviewEditor.ts `claimWebview` for its own group only: a panel the modal part shows too is the modal's.
        let modal = self.modal_active_editor().filter(|_| self.editors.id != crate::editor::MODAL_GROUP);
        if modal.is_some_and(|modal| self.webview_panels.panels.iter().any(|panel| panel.covers(shown) && panel.shows(modal))) {
            return div().flex_1().min_h_0();
        }
        if !self.claim_webviews(shown, window, cx) {
            return div().flex_1().min_h_0();
        }
        self.webview_body(|panel| panel.covers(shown), self.color("editor.background"))
    }

    /// webviewEditor.ts `claimWebview` for the group that shows the tab. A move to another
    /// window must transfer its Windows child or rebuild the macOS element in that window.
    pub(super) fn claim_webviews(&mut self, shown: &(String, PathBuf, u32), window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut claimed = true;
        // An auxiliary editor renders here, outside the main window's update_webview_panels.
        #[cfg(target_os = "windows")]
        let auxiliary = self.auxiliary_part_of_window(window).is_some();
        #[cfg(target_os = "windows")]
        let mut focused = auxiliary && window.focused(cx).is_some();
        #[cfg(windows)]
        let mut retired = Vec::new();
        for panel in self.webview_panels.panels.iter_mut().filter(|panel| panel.covers(shown)) {
            let Some(webview) = panel.webview.as_mut() else { continue };
            // Closing the old GPUI window may have destroyed its child before the tab moved.
            #[cfg(windows)]
            if webview.view().is_closed() {
                retired.push(panel.handle.clone());
                continue;
            }
            claimed &= webview.reattach(window, cx);
            #[cfg(target_os = "windows")]
            if auxiliary {
                sync_panel_keyboard(webview, window, cx, &mut focused, self.context_menu.is_some());
            }
        }
        #[cfg(windows)]
        for handle in retired {
            self.create_webview(&handle, window, cx);
        }
        claimed
    }

    /// Windows destroys a window's children with it. An editor moved out of the last group can
    /// outlive that window without ever getting a destination paint, even before webview-ready.
    #[cfg(windows)]
    pub(super) fn transfer_closing_webviews(&mut self, closing: gpui::AnyWindowHandle, cx: &mut Context<Self>) {
        for index in 0..self.webview_panels.panels.len() {
            let panel = &self.webview_panels.panels[index];
            let Some(page) = &panel.webview else { continue };
            if page.view().window() != Some(closing) {
                continue;
            }
            // A retained inactive tab has no visible panel window yet.
            let destination = self.webview_panel_window(panel).or_else(|| {
                self.webview_editor_group(&panel.handle).and_then(|(group, _)| self.group_window(group))
            });
            if let Some(target) = destination.filter(|owner| *owner != closing) {
                let panel = &mut self.webview_panels.panels[index];
                let page = panel.webview.as_mut().expect("checked above");
                if !target.update(cx, |_, window, cx| page.reattach(window, cx)).unwrap_or(false)
                    && self.webview_panels.window_focus.as_ref().is_some_and(|request| request.handle == panel.handle)
                {
                    self.webview_panels.window_focus = None;
                }
            }
        }
    }

    /// The box the webview of the first matching panel shows in: its element where GPUI draws the view as one, else
    /// the native view placed over the box. `background` is the color of the part the box is in, which upstream's
    /// transparent iframe shows through: an element's view is composited beneath GPUI, so the window's background,
    /// given that color, shows through the page instead.
    pub(super) fn webview_body(&self, matches: impl Fn(&WebviewPanel) -> bool, background: gpui::Rgba) -> Div {
        let panel = self.webview_panels.panels.iter().find(|panel| matches(panel));
        let webview = panel.filter(|panel| !panel.covered).and_then(|panel| panel.webview.as_ref());
        let element = webview.and_then(Webview::element);
        let view = webview.filter(|_| element.is_none()).map(|view| view.placement(&self.notifications.overlay, None));
        #[cfg(test)]
        let view = view.or_else(|| panel.filter(|panel| !panel.covered && panel.webview.is_none()).map(|panel| {
            panel.recorded.get_or_init(|| webview::Placement::recorded(&self.notifications.overlay)).clone()
        }));
        #[cfg(target_os = "windows")]
        let cutouts = self.context_menu.as_ref().map(|menu| menu.cutouts.clone());
        let placed = panel.map(|panel| panel.bounds.clone());
        #[cfg(windows)]
        let focus = self.webview_panels.window_focus.as_ref().and_then(|request| {
            let attached = request.attached.get()?;
            let page = webview?;
            (page.is_ready() && attached.page.matches(&page.instance())).then(|| Rc::downgrade(request))
        });
        let shown = element.clone();
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                canvas(
                    move |bounds, window, cx| {
                        if let Some(view) = &view {
                            #[cfg(windows)]
                            if view.page().is_some_and(|page| !page.belongs_to(window)) {
                                return None;
                            }
                            view.place(window, bounds, cx);
                        }
                        if let Some(shown) = &shown {
                            shown.set_background(background, cx);
                        }
                        if let Some(placed) = &placed {
                            placed.set(bounds);
                        }
                        view
                    },
                    #[cfg(target_os = "windows")]
                    move |_, view, window, cx| {
                        if let Some(view) = view.as_ref().and_then(|placement| placement.page()) {
                            let menus = cutouts.as_ref().map(|bounds| bounds.borrow());
                            view.clip_menus(window, menus.as_deref().map_or(&[][..], |menu| menu.for_window(window.window_handle().window_id())));
                            drop(menus);
                            view.restore_pending_focus(window, cx);
                            if let Some(request) = focus && window.is_window_active() && window.is_visible() {
                                window.defer(cx, move |window, cx| {
                                    if let Some(request) = request.upgrade() {
                                        let _ = request.workbench.update(cx, |workbench, cx| workbench.finish_window_focus(window, cx));
                                    }
                                });
                            }
                            if view.retry_menu_clip() {
                                super::part_view::redraw_after_frame(window, cx);
                            } else if view.schedule_menu_retry() {
                                let target = window.current_view();
                                let host = Rc::downgrade(view);
                                let timer = cx.background_executor().timer(std::time::Duration::from_millis(150));
                                cx.spawn(async move |cx| {
                                    timer.await;
                                    if host.upgrade().is_some_and(|host| host.take_menu_retry()) {
                                        cx.update(|cx| cx.notify(target));
                                    }
                                }).detach();
                            }
                        }
                    },
                    #[cfg(not(target_os = "windows"))]
                    |_, _, _, _| {},
                )
                .size_full(),
            )
            // WebKit can hand an unhandled key directly to GPUI instead of forwarding did-keydown.
            .children(element.map(|element| div().key_context("Webview").absolute().top_0().left_0().size_full().child(element)))
    }

    /// Native views draw over GPUI's layer: a quick input, menu or dialog on top of a webview would be hidden.
    /// Windows panels clip around menus in webview_body. Other native surfaces keep the
    /// shortcut: the webview hides under these overlays, where Electron draws them over its iframe. Where GPUI draws the
    /// views (`webview::DRAWN_BY_GPUI`) the overlays draw over them instead (`over_webviews`), so the webview stays: hiding
    /// it there blanked its area, white in a light theme, for as long as a context menu showed.
    pub(super) fn webview_covered(&self) -> bool {
        self.keybindings_editor.open || self.webview_covered_by_overlay(true)
    }

    fn webview_covered_by_overlay(&self, include_menu: bool) -> bool {
        !webview::DRAWN_BY_GPUI && (self.quick_inputs.current().is_some() || !self.dialogs.is_empty() || (include_menu && self.context_menu.is_some()))
    }

    /// Keep a webview for each visible panel, including the active tab of an unfocused group. Hide or release
    /// the others and return the keyboard when GPUI focuses one of its own elements.
    pub(super) fn update_webview_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_webview_views(cx);
        self.sync_media_fullscreen();
        let visible_views = self.visible_webview_views();
        let visible_editors = self.visible_editor_documents();
        // An editor window's menu uses that window's coordinates. WebView2 clips only in the owning window.
        let covered = self.webview_covered_by_overlay(self.auxiliary_windows.active().is_some() && HIDE_PANEL_UNDER_MENU);
        // shortcut: an overlay without a cutout hides the native webviews it overlaps.
        let boxes: Vec<_> = match self.auxiliary_windows.active() {
            None if !webview::DRAWN_BY_GPUI => {
                let mut boxes = if HIDE_PANEL_UNDER_MENU { self.context_menu_bounds(window) } else { Vec::new() };
                boxes.extend(self.drawn_hover_bounds());
                boxes
            }
            _ => Vec::new(),
        };
        // The boxes and the modal part cover the main window only. Track indices for this pass so a
        // main-window redraw cannot hide an auxiliary panel or clear its keyboard during a menu callback.
        let modal = self.modal_active_editor().map(|editor| (editor.document().scheme.clone(), editor.document().path.clone(), editor.model_id));
        let main_overlay = !boxes.is_empty() || self.keybindings_editor.open || modal.is_some();
        let elsewhere: HashSet<usize> = if main_overlay && self.auxiliary_windows.part_ids().next().is_some() {
            self.webview_panels.panels.iter().enumerate().filter_map(|(i, panel)| self.webview_in_editor_window(panel).then_some(i)).collect()
        } else {
            HashSet::new()
        };
        // The webview whose menu this is hides under it even where the menu is not over it: the right click's `did-focus`
        // comes late and is ignored, so a press in it reaches the menu's block, which closes the menu.
        let its_menu = self.context_menu.as_ref().and_then(|menu| menu.webview_panel.as_ref()).filter(|_| HIDE_PANEL_UNDER_MENU);
        let mut gpui_focused = window.focused(cx).is_some();
        let mut created = Vec::new();
        let mut revived = Vec::new();
        #[cfg(all(test, windows))]
        let simulated = self.webview_panels.simulate_webview2;
        #[cfg(not(all(test, windows)))]
        let simulated = false;
        for (index, panel) in self.webview_panels.panels.iter_mut().enumerate() {
            let shown = match panel.scheme == WEBVIEW_VIEW_SCHEME {
                true => visible_views.contains(&panel.path),
                false => visible_editors.iter().any(|visible| panel.covers(visible)),
            };
            // Contributed panes draw directly in the main window, without an editor's claim_webviews.
            let owner = !cfg!(windows) || panel.scheme != WEBVIEW_VIEW_SCHEME || self.auxiliary_windows.main_window == Some(window.window_handle());
            if owner && shown && panel.webview.is_none() && !panel.unavailable && (simulated || webview::supported()) {
                created.push(panel.handle.clone());
            }
            if shown && panel.revive {
                revived.push(panel.handle.clone());
            }
            // GPUI draws what it paints later over an element's view (macOS): only a native view placed over GPUI hides.
            let under_main = main_overlay && !elsewhere.contains(&index) && (self.keybindings_editor.open
                || modal.as_ref().is_some_and(|modal| !panel.covers(modal)) || boxes.iter().any(|over| over.intersects(&panel.bounds.get())));
            panel.covered = !panel.has_element() && (covered || under_main || its_menu.is_some_and(|owner| owner.handle == panel.handle));
            #[cfg(windows)]
            if (!shown || panel.covered) && self.webview_panels.window_focus.as_ref().is_some_and(|request| request.handle == panel.handle) {
                self.webview_panels.window_focus = None;
            }
            match (&mut panel.webview, shown) {
                (Some(webview), true) if panel.covered => webview.hide(),
                (Some(webview), true) => {
                    #[cfg(target_os = "macos")]
                    webview.show_page();
                    sync_panel_keyboard(webview, window, cx, &mut gpui_focused, self.context_menu.is_some());
                }
                (Some(webview), false) if panel.retain_context_when_hidden => webview.hide(),
                (Some(_), false) => panel.webview = None,
                _ => {}
            }
        }
        for handle in created {
            self.create_webview(&handle, window, cx);
        }
        for handle in revived {
            self.revive_webview_panel(&handle, cx);
        }
        self.update_editor_insets(window, cx);
    }

    /// mainThreadWebviewPanels.ts revivers of a restored panel that shows: without a serializer of its view type the
    /// extension activates (`onWebviewPanel:<viewType>`); with one, the host fills the panel in `$deserializeWebviewPanel`.
    fn revive_webview_panel(&mut self, handle: &str, cx: &mut Context<Self>) {
        let Some((group, _)) = self.webview_editor_group(handle) else { return };
        let position = self.groups_in_grid_order().iter().position(|id| *id == group);
        let index = self.webview_panels.panels.iter().position(|panel| panel.handle == handle).expect("a shown panel");
        let active = self.editors.active().is_some_and(|editor| self.webview_panels.panels[index].shows(editor));
        // mainThreadWebviewPanels.ts (1.151.0, #352573): once the installed extensions are registered, a restored
        // panel whose view type has no reviver and whose extension does not run fails instead of waiting forever.
        if let Some(extension) = self.unavailable_webview_extension(&self.webview_panels.panels[index]) {
            let message = unavailable_webview_message(&extension);
            let panel = &mut self.webview_panels.panels[index];
            panel.revive = false;
            panel.unavailable = true;
            panel.webview = None;
            let (group, tab) = self.webview_editor_group(handle).expect("a shown panel");
            self.with_group(group, |workbench| workbench.editors.editors[tab].document_mut().open_error = Some(crate::editor::OpenError::Info(message)));
            return;
        }
        let panel = &mut self.webview_panels.panels[index];
        if !self.webview_panels.serializers.contains(&panel.view_type) {
            let event = format!("onWebviewPanel:{}", panel.view_type);
            drop(self.host.activate_by_event(&event));
            return;
        }
        panel.revive = false;
        let state = panel.state.as_str().and_then(|state| serde_json::from_str(state).ok()).unwrap_or(Value::Null);
        let init = json!({
            "title": panel.title,
            "state": state,
            "panelOptions": { "enableFindWidget": panel.find_enabled, "retainContextWhenHidden": panel.retain_context_when_hidden },
            "webviewOptions": panel.content_options,
            "active": active,
        });
        let args = vec![json!(handle), json!(panel.view_type), init, json!(position)];
        let answer = self.host.call("ExtHostWebviewPanels", "$deserializeWebviewPanel", args);
        Self::watch_webview_resolution(handle.to_owned(), panel.view_type.clone(), answer, cx);
    }

    /// mainThreadWebviewPanels.ts and mainThreadWebviewViews.ts both replace a failed view with the error page.
    pub(super) fn watch_webview_resolution(handle: String, view_type: String, answer: futures::channel::oneshot::Receiver<Result<Value, Value>>, cx: &mut Context<Self>) {
        cx.spawn(async move |workbench, cx| {
            if let Ok(Err(_)) = answer.await {
                let _ = workbench.update(cx, |workbench, _| workbench.show_resolve_failure(&handle, &view_type));
            }
        }).detach();
    }

    /// mainThreadWebviews.ts `getWebviewResolvedFailedContent`.
    pub(super) fn show_resolve_failure(&mut self, handle: &str, view_type: &str) {
        let Some(panel) = self.webview_panel_mut(handle) else { return };
        let message = crate::nls::localize_args("vs/workbench/api/browser/mainThreadWebviews#errorMessage", "An error occurred while loading view: {0}", &[view_type]);
        let escaped = message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;");
        panel.html = format!(
            "<!DOCTYPE html>\n\t\t<html>\n\t\t\t<head>\n\t\t\t\t<meta http-equiv=\"Content-type\" content=\"text/html;charset=UTF-8\">\n\t\t\t\t<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none';\">\n\t\t\t</head>\n\t\t\t<body>{escaped}</body>\n\t\t</html>"
        );
        panel.update_content();
    }

    /// mainThreadWebviewPanels.ts `getUnavailableExtension`: the extension of a restored panel without a reviver of
    /// its view type, once the installed extensions are registered and it is not one of them.
    fn unavailable_webview_extension(&self, panel: &WebviewPanel) -> Option<String> {
        if !panel.revive || panel.extension_id.is_empty() || self.webview_panels.serializers.contains(&panel.view_type) || !self.host.installed_extensions_registered {
            return None;
        }
        (!self.extensions.iter().any(|extension| extension.id.eq_ignore_ascii_case(&panel.extension_id))).then(|| panel.extension_id.clone())
    }

    /// The error's Try Again (`group.openEditor(input)`): the restored panel resolves again, its error gone.
    pub(super) fn retry_webview_restore(&mut self, scheme: &str, path: &std::path::Path, cx: &mut Context<Self>) {
        let Some(panel) = self.webview_panels.panels.iter_mut().find(|panel| panel.unavailable && panel.scheme == scheme && panel.path == path) else { return };
        panel.unavailable = false;
        panel.revive = true;
        if let Some(editor) = self.editors.active_mut() {
            editor.document_mut().open_error = None;
        }
        cx.notify();
    }

    /// webviewEditorInputSerializer.ts `toJson` of a panel `shouldPersist` keeps: one restored, or one whose view type
    /// has a serializer.
    pub(super) fn serialized_webview_editor(&self, editor: &OpenEditor) -> Option<Value> {
        let panel = self.webview_panels.panels.iter().find(|panel| panel.scheme == WEBVIEW_PANEL_SCHEME && panel.is_extensions() && panel.custom.is_none() && panel.shows(editor))?;
        // A panel whose extension is unavailable stays: the resolver that fails it claims it (`canResolve`).
        if !panel.revive && !panel.unavailable && !self.webview_panels.serializers.contains(&panel.view_type) {
            return None;
        }
        let mut options = panel.content_options.clone();
        options["enableFindWidget"] = json!(panel.find_enabled);
        options["retainContextWhenHidden"] = json!(panel.retain_context_when_hidden);
        let icon = panel.icon.as_ref().map(|(light, dark)| json!({ "light": exthost::scan::file_uri(light), "dark": exthost::scan::file_uri(dark) }));
        Some(json!({
            "origin": panel.origin,
            "viewType": format!("{VIEW_TYPE_PREFIX}{}", panel.view_type),
            "providedId": panel.view_type,
            "title": panel.title,
            "options": options,
            "extensionId": panel.extension_id,
            "state": panel.state,
            "iconPath": icon,
        }))
    }

    /// webviewEditorInputSerializer.ts `deserialize` and `openRevivedWebview`: the panel's editor, filled in once it shows.
    pub(super) fn restore_webview_editor(&mut self, value: &Value) -> Option<TextDocument> {
        let view_type = value["viewType"].as_str()?.strip_prefix(VIEW_TYPE_PREFIX)?;
        let handle = crate::debug::generate_uuid();
        // webviewEditorInputSerializer.ts revives the panel with its stored `providedId`.
        let path = webview_panel_path(value["providedId"].as_str(), &handle);
        let document = TextDocument::from_text(WEBVIEW_PANEL_SCHEME, &path, "", "utf8".into(), None, &self.languages, &self.settings.lock().unwrap());
        let options = &value["options"];
        let title = value["title"].as_str().unwrap_or_default().to_owned();
        let extension = json!({ "id": value["extensionId"] });
        let mut panel = WebviewPanel::new(handle, WEBVIEW_PANEL_SCHEME.into(), path, view_type, title, &extension, options.clone(), options["retainContextWhenHidden"] == true, None);
        panel.find_enabled = options["enableFindWidget"] == true;
        panel.state = value["state"].clone();
        let file = |uri: &Value| (uri["scheme"] == "file").then(|| PathBuf::from(crate::uri::json_fs_path(uri)));
        panel.icon = file(&value["iconPath"]["light"]).zip(file(&value["iconPath"]["dark"]));
        panel.revive = true;
        self.webview_panels.panels.push(panel);
        Some(document)
    }

    /// The scheme, path and model id of each group's active editor, the modal group's included while it is open.
    fn visible_editor_documents(&self) -> Vec<(String, PathBuf, u32)> {
        self.groups_including_modal().filter_map(|group| self.editors.group_active_tab(group))
            .map(|editor| (editor.document().scheme.clone(), editor.document().path.clone(), editor.model_id)).collect()
    }

    /// webviewEditor.ts `setEditorVisible(false)` and `clearInput`: a panel's webview without `retainContextWhenHidden` is released
    /// as its editor hides, not at the next frame, so a reveal right after loads it again.
    fn release_hidden_webview_panels(&mut self) {
        let visible_editors = self.visible_editor_documents();
        for panel in &mut self.webview_panels.panels {
            let shown = visible_editors.iter().any(|visible| panel.covers(visible));
            if panel.scheme == WEBVIEW_VIEW_SCHEME || shown {
                continue;
            }
            if !panel.retain_context_when_hidden {
                panel.webview = None;
            }
            // A hide and reveal can both precede the next frame. Invalidate the retained page's request now.
            #[cfg(any(target_os = "macos", test))]
            if let Some(page) = panel.page_focus() {
                page.hide();
            }
        }
    }

    fn create_webview(&mut self, handle: &str, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(all(test, windows))]
        if self.webview_panels.simulate_webview2 {
            let events = self.webview_events(window, cx);
            let page = Webview::for_event_test(handle, window, events);
            page.release_keyboard();
            self.webview_panel_mut(handle).unwrap().webview = Some(page);
            return;
        }
        if !webview::supported() {
            return;
        }
        let events = self.webview_events(window, cx);
        let pre = webview::pre_dir(&self.app_root);
        let styles = self.webview_styles();
        let panel = self.webview_panel_mut(handle).expect("a shown panel");
        let mut webview = Webview::new_element(window, cx, &panel.handle, &panel.origin, &panel.extension_id, pre, local_resource_roots(&panel.content_options), events);
        webview.send("styles", styles);
        panel.webview = Some(webview);
        panel.update_content();
        let webview = panel.webview.as_mut().expect("just made");
        for message in panel.first_load_messages.take().unwrap_or_default() {
            webview.send("message", message);
        }
    }

    /// The channel the webviews' host pages post on, read on the window's executor.
    pub(super) fn webview_events(&mut self, window: &mut Window, cx: &mut Context<Self>) -> UnboundedSender<WebviewEvent> {
        if let Some(events) = &self.webview_panels.events {
            return events.clone();
        }
        let (sender, mut receiver) = unbounded::<WebviewEvent>();
        cx.spawn_in(window, async move |workbench, cx| {
            while let Some(event) = receiver.next().await {
                // The workbench draws into every editor window. update_in can select the
                // last one drawn, even for a click in a different window's webview.
                let target = if matches!(event.channel.as_str(), "did-focus" | "did-context-menu" | "find-focus" | "find-hidden") {
                    workbench.read_with(cx, |workbench, _| {
                        let panel = workbench.webview_panels.panels.iter().find(|panel| panel.handle == event.id)?;
                        workbench.webview_panel_window(panel)
                    }).ok().flatten()
                } else {
                    None
                };
                #[cfg(windows)]
                let target = target.or_else(|| event.page_source.as_ref().and_then(webview::WebviewInstance::window));
                if let Some(target) = target {
                    let _ = target.update(cx, |_, window, cx| {
                        let _ = workbench.update(cx, |workbench, cx| workbench.handle_webview_event(event, window, cx));
                    });
                    continue;
                }
                if workbench.update_in(cx, |workbench, window, cx| workbench.handle_webview_event(event, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        self.webview_panels.events = Some(sender.clone());
        sender
    }

    /// webviewElement.ts `on(...)` handlers, with mainThreadWebviews.ts forwarding to the extension host.
    pub(super) fn handle_webview_event(&mut self, event: WebviewEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Check before the non-panel key path. An old controller may still hold Resources,
        // or a new page under the same handle may still be waiting for its own ready message.
        #[cfg(windows)]
        if let Some(source) = &event.page_source {
            if !source.current_for(window) {
                return;
            }
            if !event.id.starts_with("extension-editor-") && !event.id.starts_with(super::editor_insets::INSET_ID_PREFIX)
                && !event.id.starts_with(super::notebook_editor::WEBVIEW_ID_PREFIX)
            {
                let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.handle == event.id) else { return };
                if !panel.webview.as_ref().is_some_and(|page| source.matches(&page.instance()))
                    || (event.channel == "did-keydown" && (panel.covered || self.context_menu.is_some() || self.webview_panel_window(panel) != Some(window.window_handle())))
                {
                    return;
                }
            }
        }
        if let Some(read) = event.read {
            #[cfg(windows)]
            if read.scope.as_ref().is_some_and(|scope| !scope.current()) {
                return;
            }
            let bytes = self.host.read_file(read.resource);
            return cx.spawn(async move |_, _| (read.respond)(bytes.await.ok().and_then(Result::ok))).detach();
        }
        // A README must validate its mount and select the owning group before dispatching a returned key.
        if event.id.starts_with("extension-editor-") {
            return self.handle_extension_editor_event(event, window, cx);
        }
        // A panel's view may be an element (macOS), which GPUI already gave its keys; the other webviews never are.
        if event.channel == "did-keydown" && self.webview_panel_mut(&event.id).is_none() {
            return page_keydown_from(&event.data, false, event.page_source, window, cx);
        }
        if event.id.starts_with(super::editor_insets::INSET_ID_PREFIX) {
            return self.handle_editor_inset_event(event);
        }
        if let Some(tab) = event.id.strip_prefix(super::notebook_editor::WEBVIEW_ID_PREFIX) {
            return self.handle_notebook_webview_event(tab.parse().unwrap_or_default(), &event.channel, &event.data, window, cx);
        }
        if matches!(event.channel.as_str(), "did-focus" | "did-context-menu") {
            let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.handle == event.id) else { return };
            match (&event.page_source, &panel.webview) {
                (Some(source), Some(page)) if source.matches(&page.instance()) && self.webview_panel_window(panel) == Some(window.window_handle()) => {}
                #[cfg(test)]
                (None, None) => {} // GPUI tests without a native view.
                _ => return,
            }
            // Both reports can beat the first render after GotFocus. Neither may blur an
            // editor that was focused again in the meantime, even with the same handle.
            #[cfg(target_os = "windows")]
            if let Some(page) = &panel.webview {
                let view = page.view();
                if !view.belongs_to(window) || (event.channel == "did-focus" && self.context_menu.is_some()) {
                    return;
                }
                let gpui_focused = window.focused(cx).is_some();
                let has_keyboard = page.has_keyboard();
                if !view.accepts_report(has_keyboard, gpui_focused, window.focus_request_generation()) {
                    if has_keyboard && gpui_focused {
                        page.release_keyboard();
                    }
                    return;
                }
                if event.channel == "did-focus" {
                    self.cancel_pending_panel_focus(&view);
                }
            }
            // A GTK report can arrive even after the list closed and focused another editor. A fresh
            // native press has already blurred GPUI and taken the keyboard for this page.
            #[cfg(target_os = "linux")]
            if event.channel == "did-focus" && panel.released_to_notifications.get() && !panel.owns_keyboard(window, cx) {
                return;
            }
            if event.channel == "did-focus" && self.notifications.focus.is_focused(window) && !panel.owns_keyboard(window, cx) {
                return;
            }
            #[cfg(windows)]
            if event.channel == "did-focus" {
                self.webview_panels.window_focus = None;
            }
        }
        let its_menu_open = self.context_menu.as_ref().and_then(|menu| menu.webview_panel.as_ref()).is_some_and(|owner| owner.handle == event.id);
        let Some(panel) = self.webview_panel_mut(&event.id) else { return };
        let data = event.data;
        match event.channel.as_str() {
            "webview-ready" => {
                if let Some(webview) = &mut panel.webview {
                    webview.did_become_ready();
                }
                #[cfg(windows)]
                if let Some(request) = self.webview_panels.window_focus.as_ref().filter(|request| request.handle == event.id) {
                    self.notify_window_focus(request.target, cx);
                }
            }
            "onmessage" if panel.carousel.is_some() => {
                let message = data["message"].as_str().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
                self.handle_carousel_message(&event.id, &message, cx);
            }
            "onmessage" if panel.is_release_notes() => {
                let message = data["message"].as_str().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
                self.handle_release_notes_message(&message);
            }
            "onmessage" if panel.media.is_some() => {
                let message: Value = data["message"].as_str().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
                if message["type"] == "copy-image" {
                    self.finish_image_copy(&event.id, data, cx);
                } else {
                    self.handle_media_preview_message(&event.id, &message, window, cx);
                }
            }
            "onmessage" => {
                // serializeWebviewMessage ran in the host page's bridge: JSON text, the ArrayBuffers as base64.
                self.host.send("ExtHostWebviews", "$onMessage", vec![json!(event.id), data["message"].clone(), data["buffers"].clone()]);
            }
            "do-update-state" => {
                panel.state = data.clone();
                if panel.scheme == WEBVIEW_VIEW_SCHEME {
                    let view_id = panel.view_type.clone();
                    self.save_webview_view_state(&view_id, &data);
                }
            }
            "no-csp-found" => {
                let extension_id = panel.extension_id.clone();
                self.host.send("ExtHostWebviews", "$onMissingCsp", vec![json!(event.id), json!(extension_id)]);
            }
            "did-click-link" => {
                let enable_command_uris = panel.content_options["enableCommandUris"].clone();
                self.open_webview_link(data["uri"].as_str().unwrap_or_default(), &enable_command_uris, window, cx);
            }
            "did-blur" => {
                #[cfg(target_os = "linux")]
                panel.released_to_notifications.set(false);
                panel.focused = false;
            }
            "did-focus" => {
                #[cfg(target_os = "linux")]
                panel.released_to_notifications.set(false);
                panel.focused = true;
                if panel.media.is_some() {
                    self.media_preview_focused(&event.id, cx);
                }
                let panel = self.webview_panel_mut(&event.id).expect("found above");
                // The right click that opened this webview's menu focused the page; the host page polls its focus
                // every 250ms (pre/index.html `trackFocus`), so this comes after the menu took the focus, which it keeps.
                if its_menu_open {
                    return;
                }
                // An element's view has the keyboard while its focus handle is focused, which the press into it or
                // `focus_webview_panel` moved there; blurring GPUI would take the keyboard back.
                if panel.has_element() {
                    return;
                }
                // The webview has the keyboard; GPUI's elements lose the focus, as the iframe's focus blurs them.
                if let Some(webview) = &panel.webview {
                    webview.take_keyboard();
                }
                window.blur(cx);
            }
            // Only the element's dedicated WKScriptMessageHandler can queue a page focus request.
            #[cfg(target_os = "macos")]
            "request-focus" => {
                let Some(request) = data.as_u64() else { return };
                let Some(target) = panel.webview.as_ref().and_then(|webview| webview.page_focus_window(request)) else { return };
                if target == window.window_handle() {
                    self.focus_webview_element(&event.id, request, window, cx);
                } else {
                    // The event task runs in one window for the whole workbench. Do not retain the old focus handle
                    // while waiting for an editor window, whose page, attachment or foreground overlay can change.
                    let workbench = cx.weak_entity();
                    cx.defer(move |cx| {
                        let _ = target.update(cx, |_, window, cx| {
                            let _ = workbench.update(cx, |workbench, cx| workbench.focus_webview_element(&event.id, request, window, cx));
                        });
                    });
                }
            }
            "did-keydown" => {
                let element = panel.has_element();
                if element && panel.view_type == "vscode.markdown.editor" && self.context_keys.get("markdownEditorFocus") == Some(&Value::Bool(true))
                    && let Some(key) = keystroke(&data)
                {
                    let keys = self.webview_panels.markdown_keys.get_or_insert_with(|| {
                        let extension = self.extensions.iter().find(|extension| extension.id.eq_ignore_ascii_case("vscode.markdown-language-features"));
                        extension.map(|extension| markdown_forwarded_keys(&extension.description)).unwrap_or_default()
                    });
                    if keys.contains(&crate::keybindings::Chord::from_keystroke(&key)) {
                        window.defer(cx, move |window, cx| webview::dispatch_page_keystroke(window, key, cx));
                        return;
                    }
                }
                page_keydown_from(&data, element, event.page_source, window, cx);
            }
            "find-focus" | "find-hidden" if panel.find_enabled && panel.find_visible => {
                let hidden = event.channel == "find-hidden";
                panel.find_focused = false;
                if hidden {
                    panel.find_visible = false;
                } else if data["focused"] != true {
                    return;
                }
                // A late hide still clears the widget state. Only the active editor that took the keyboard
                // in show_find may move focus, even if a hidden panel retained its webview.
                if panel.covered || !window.is_window_active() || self.context_menu.is_some() {
                    return;
                }
                let Some(panel) = self.active_webview_panel_mut().filter(|panel| panel.handle == event.id) else { return };
                let Some(webview) = panel.webview.as_mut().filter(|webview| webview.has_keyboard()) else { return };
                if let Some(focus) = webview.focus_handle(cx) {
                    window.focus(&focus, cx);
                } else if !hidden {
                    window.blur(cx);
                }
                if hidden {
                    // `WebviewFindWidget.hide` gives the focus back to the content frame.
                    webview.focus();
                } else {
                    panel.find_focused = true;
                }
            }
            "did-context-menu" => {
                // The Windows host page captures this in the originating iframe's listener.
                // Older host pages and WebKit omit it. Reject a stale press before replacing any menu.
                if let Some(generation) = data.get("documentGeneration")
                    && generation.as_str().and_then(|value| value.parse::<u64>().ok()) != Some(panel.document_generation)
                {
                    return;
                }
                let document_generation = panel.document_generation;
                #[cfg(target_os = "linux")]
                let keyboard_generation = panel.webview.as_ref().map_or(0, |page| page.view().keyboard_generation());
                #[cfg(target_os = "macos")]
                let element_focus = panel.webview.as_ref().and_then(|page| page.focus_handle(cx));
                // webviewElement.ts: the menu at the press, with the `data-vscode-context` keys and the webview id.
                let (view_type, origin) = (panel.view_type.clone(), panel.bounds.get().origin);
                let mut context = self.key_context(window);
                let mut arg = data["context"].as_object().cloned().unwrap_or_default();
                context.extend(arg.iter().map(|(key, value)| (key.clone(), value.clone())));
                context.insert("webviewId".into(), json!(view_type));
                arg.insert("webview".into(), json!(view_type));
                let press = gpui::point(gpui::px(data["clientX"].as_f64().unwrap_or_default() as f32), gpui::px(data["clientY"].as_f64().unwrap_or_default() as f32));
                let anchor = Bounds::new(origin + press, gpui::Size::default());
                let actions = crate::menus::menu_actions(&self.menus, crate::menus::MenuId::WebviewContext, &context);
                if actions.is_empty() {
                    return;
                }
                // Close the old menu before saving a new selection, even on the same page.
                self.dismiss_replaced_webview_menu(window);
                // A webview menu can replace WebKit's saved range or move focus to another page.
                // Never replay the old range if the menu returns to the list.
                #[cfg(any(target_os = "macos", test))]
                if let Some(state) = &mut self.notifications.webview_to_return
                    && state.editor.window == window.window_handle()
                {
                    state.saved_selection = false;
                }
                let mut owner = WebviewMenuOwner {
                    handle: event.id,
                    window: window.window_handle(),
                    start: self.extension_host_starts,
                    instance: None,
                    document_generation,
                    #[cfg(target_os = "linux")]
                    keyboard_generation,
                    #[cfg(windows)]
                    paste: None,
                    edit_superseded: false,
                };
                if let Some(panel) = self.webview_panel_mut(&owner.handle) && let Some(webview) = panel.webview.as_mut() {
                    owner.instance = Some(webview.instance());
                    // The native right-click can beat the next did-focus poll. The GPUI
                    // handle then predates the click and must not be saved for dismissal.
                    #[cfg(target_os = "windows")]
                    {
                        owner.paste = webview.menu_paste();
                        normalize_webview_menu_focus(webview.has_keyboard(), window, cx);
                    }
                    webview.send("set-context-menu-visible", json!({ "visible": true }));
                    // Before the menu takes the keyboard, which clears the selection on WebKit.
                    // shortcut: WebKit selected the word under the right click by now, so the menu's Paste replaces it.
                    webview.save_selection();
                }
                self.show_context_menu_actions(actions, &context, anchor, vec![Value::Object(arg)], window, cx);
                if let Some(menu) = &mut self.context_menu {
                    #[cfg(target_os = "windows")]
                    {
                        menu.webview_to_return = Some(owner.clone());
                    }
                    #[cfg(target_os = "macos")]
                    if element_focus.is_some() && menu.focus_to_return == element_focus {
                        menu.webview_to_return = Some(owner.clone());
                    }
                    menu.webview_panel = Some(owner);
                }
            }
            "fatal-error" => eprintln!("[webview] {}: {}", event.id, data["message"].as_str().unwrap_or_default()),
            _ => {}
        }
    }

    /// mainThreadWebviews.ts `onDidClickLink`: `isSupportedLink`, then the opener service as a workspace link.
    pub(super) fn open_webview_link(&mut self, link: &str, enable_command_uris: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let (scheme, rest) = link.split_once(':').unwrap_or_default();
        let command = rest.split_once('?').map_or(rest, |(command, _)| command);
        let allow_commands = enable_command_uris == true || enable_command_uris.as_array().is_some_and(|ids| ids.iter().any(|id| id == command));
        let supported = match scheme {
            "http" | "https" | "mailto" | URL_PROTOCOL => true,
            "command" => allow_commands,
            _ => false,
        };
        if supported {
            let options = OpenOptions { allow_commands, from_workspace: true, contributed_openers: ContributedOpeners::Any, ..OpenOptions::default() };
            drop(self.open_link(Target::Text(link.into()), options, window, cx));
        }
    }

    /// Only the latest focus request in a window may survive a failed native menu clear.
    #[cfg(target_os = "windows")]
    fn prepare_panel_focus(&self, webview: &Webview, window: &Window, menu_return: bool) -> bool {
        let target = webview.view();
        if !target.belongs_to(window) {
            return false;
        }
        self.cancel_pending_panel_focus(&target);
        target.clear_menu_for_focus(window, menu_return)
    }

    #[cfg(target_os = "windows")]
    fn cancel_pending_panel_focus(&self, target: &webview::View) {
        for panel in &self.webview_panels.panels {
            if let Some(page) = &panel.webview {
                page.view().cancel_pending_focus_for(target);
            }
        }
    }

    /// Resolve the visible editor group or pane in the active window. As in webviewElement.ts `_doFocus`, a later
    /// overlay keeps its focus. GPUI paints overlays over macOS elements even when `covered` is false.
    #[cfg(any(target_os = "macos", windows, test))]
    fn page_may_take_focus(&self, panel: &WebviewPanel, window: &Window) -> Option<PageFocusTarget> {
        let auxiliary = self.auxiliary_part_of_window(window);
        if !window.is_window_active()
            || !window.is_visible()
            || auxiliary != self.auxiliary_windows.active()
            || self.context_menu.is_some()
            || self.quick_inputs.current().is_some()
            || !self.dialogs.is_empty()
            || self.keybindings_editor_focused(window)
            || self.action_widget_visible()
            || self.accessibility.view.focus.is_focused(window)
            || self.accessibility.view.toolbar_focus.is_focused(window)
            || self.notifications.focus.is_focused(window)
            || panel.covered
            || self.drawn_hover_bounds().is_some_and(|bounds| bounds.intersects(&panel.bounds.get()))
        {
            return None;
        }
        if auxiliary.is_none() {
            if self.auxiliary_windows.main_window != Some(window.window_handle()) {
                return None;
            }
            if self.modal_group_open() {
                return self.modal_active_editor().filter(|editor| panel.shows(editor)).map(|_| PageFocusTarget::Editor(crate::editor::MODAL_GROUP));
            }
        }
        if panel.scheme == WEBVIEW_VIEW_SCHEME {
            return (auxiliary.is_none() && self.webview_pane_visible(panel)).then_some(PageFocusTarget::View);
        }
        if auxiliary.is_none() && !self.is_part_visible(super::layout::Part::Editor) {
            return None;
        }
        let part = auxiliary.unwrap_or(super::editor_groups::MAIN_PART);
        let shows = |group: &u32| self.editors.group_active_tab(*group).is_some_and(|editor| panel.shows(editor));
        match self.editor_groups.part_grid(part) {
            // Like editor_groups_part, skip groups hidden by a maximized group.
            Some(grid) => grid.bounds().into_iter().map(|(group, _)| group).find(shows),
            None => self.part_active_group(part).filter(shows),
        }
        .map(PageFocusTarget::Editor)
    }

    #[cfg(any(target_os = "macos", windows, test))]
    fn webview_pane_visible(&self, panel: &WebviewPanel) -> bool {
        self.tree_views.views.iter().any(|view| view.webview && view.id == panel.view_type && self.tree_view_body_visible(view.id))
    }

    /// Maximizing and restoring can both precede the next paint. The hidden groups still have active tabs,
    /// so neither editors_changed nor the native view's hidden state can retire these requests in time.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn cancel_editor_webview_focus(&mut self, part: u32, keep_group: Option<u32>) {
        #[cfg(windows)]
        if let Some(PageFocusTarget::Editor(group)) = self.webview_panels.window_focus.as_ref().map(|request| request.target)
            && keep_group != Some(group) && self.part_of_group(group) == Some(part)
        {
            self.webview_panels.window_focus = None;
        }
        #[cfg(any(target_os = "macos", test))]
        if self.webview_panels.panels.is_empty() {
            return;
        }
        #[cfg(any(target_os = "macos", test))]
        for group in self.part_groups(part) {
            if keep_group == Some(group) {
                continue;
            }
            let Some(editor) = self.editors.group_active_tab(group) else { continue };
            for panel in &self.webview_panels.panels {
                if let Some(page) = panel.page_focus() && panel.shows(editor) {
                    page.cancel();
                }
            }
        }
    }

    /// The side bar can hide and reopen before update_webview_views runs. Retire the page's pending request on
    /// the first transition and give the retained document a fresh generation on the second.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn sync_webview_pane_focus(&mut self) {
        #[cfg(windows)]
        if let Some(request) = &self.webview_panels.window_focus && request.target == PageFocusTarget::View
            && !self.webview_panels.panels.iter().any(|panel| panel.handle == request.handle && self.webview_pane_visible(panel))
        {
            self.webview_panels.window_focus = None;
        }
        #[cfg(any(target_os = "macos", test))]
        for index in 0..self.webview_panels.panels.len() {
            let panel = &self.webview_panels.panels[index];
            if panel.scheme != WEBVIEW_VIEW_SCHEME {
                continue;
            }
            let Some(page) = panel.page_focus() else { continue };
            if !self.webview_pane_visible(panel) {
                page.hide();
                continue;
            }
            let Some(generation) = page.show() else { continue };
            if let Some(webview) = &mut self.webview_panels.panels[index].webview {
                webview.set_page_focus_generation(generation);
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn focus_webview_element(&mut self, handle: &str, request: u64, window: &mut Window, cx: &mut Context<Self>) {
        // Consume even a blocked request so a later call after the overlay closes can queue a new one.
        let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.handle == handle) else { return };
        let Some(focus) = panel.take_page_focus_handle(request, window, cx) else { return };
        let Some(target) = self.page_may_take_focus(panel, window) else { return };
        // As on a press in swapped_group_body, the editor group owns subsequent commands such as Close Editor.
        // A webview view in a side bar or the panel leaves the active editor alone.
        if let PageFocusTarget::Editor(group) = target
            && group != self.editors.id
        {
            self.activate_group(group);
            self.editors_changed(cx);
        }
        window.focus(&focus, cx);
    }

    /// Capture the native keyboard owner before take_editor changes the visible group.
    #[cfg(windows)]
    pub(super) fn moving_webview(&self, window: &Window, cx: &App) -> Option<webview::WebviewInstance> {
        let panel = self.notification_keyboard_owner(window, cx)?;
        if self.page_may_take_focus(panel, window) != Some(PageFocusTarget::Editor(self.editors.id)) {
            return None;
        }
        panel.webview.as_ref().map(Webview::instance)
    }

    #[cfg(windows)]
    pub(super) fn focus_moved_webview(&mut self, group: u32, page: webview::WebviewInstance, cx: &mut Context<Self>) {
        let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.webview.as_ref().is_some_and(|view| page.matches(&view.instance()))) else { return };
        self.defer_window_focus(panel.handle.clone(), PageFocusTarget::Editor(group), cx);
    }

    #[cfg(windows)]
    pub(super) fn focus_main_webview_view(&mut self, handle: String, cx: &mut Context<Self>) {
        self.defer_window_focus(handle, PageFocusTarget::View, cx);
    }

    #[cfg(windows)]
    fn focus_destination(&self, target: PageFocusTarget) -> Option<gpui::AnyWindowHandle> {
        match target {
            PageFocusTarget::View => self.auxiliary_windows.main_window,
            PageFocusTarget::Editor(group) => self.group_window(group),
        }
    }

    /// A newly created window receives its initial GPUI focus in open_auxiliary_window. For an
    /// existing window, record its generation now, before any deferred focus change can intervene.
    #[cfg(windows)]
    fn defer_window_focus(&mut self, handle: String, target: PageFocusTarget, cx: &mut Context<Self>) {
        self.webview_panels.window_focus = None;
        let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.handle == handle) else { return };
        let page = panel.webview.as_ref().map(Webview::instance);
        let expected = if let Some(owner) = self.focus_destination(target) {
            let Ok(generation) = owner.update(cx, |_, window, _| window.focus_request_generation()) else { return };
            Some((owner, generation))
        } else {
            None
        };
        // All callbacks hold weak references. A replacement cancels even an already queued paint.
        let request = Rc::new(WindowFocus { workbench: cx.weak_entity(), handle, target, attached: Default::default() });
        let pending = Rc::downgrade(&request);
        self.webview_panels.window_focus = Some(request);
        cx.defer(move |cx| {
            let Some(workbench) = pending.upgrade().and_then(|request| request.workbench.upgrade()) else { return };
            let Some(request) = workbench.update(cx, |workbench, _| workbench.webview_panels.window_focus.take()) else { return };
            let Some(owner) = workbench.read(cx).focus_destination(target) else { return };
            let _ = owner.update(cx, |_, window, cx| {
                // A new GPUI window is initially hidden until WindowsWindow::show_initially runs.
                if expected.is_some_and(|start| start != (owner, window.focus_request_generation()) || !window.is_visible()) {
                    return;
                }
                workbench.update(cx, |workbench, cx| {
                    if target == PageFocusTarget::View {
                        workbench.update_webview_panels(window, cx);
                    }
                    let Some(panel) = workbench.webview_panels.panels.iter().find(|panel| panel.handle == request.handle) else { return };
                    if workbench.webview_panel_window(panel) != Some(owner) || panel.covered
                        || matches!(target, PageFocusTarget::Editor(group) if group != workbench.editors.id)
                    {
                        return;
                    }
                    let Some(live) = workbench.webview_panel_mut(&request.handle).and_then(|panel| panel.webview.as_mut()) else { return };
                    if page.is_some_and(|page| !page.matches(&live.instance())) || !live.reattach(window, cx) {
                        return;
                    }
                    let page = live.instance();
                    workbench.request_window_focus(request, page, window, cx);
                });
            });
        });
    }

    #[cfg(windows)]
    fn notify_window_focus(&self, target: PageFocusTarget, cx: &mut Context<Self>) {
        if let PageFocusTarget::Editor(group) = target && let Some(view) = self.editor_view_for_group(group) {
            App::notify(cx, view);
        } else {
            cx.notify();
        }
    }

    #[cfg(windows)]
    fn request_window_focus(&mut self, request: Rc<WindowFocus>, page: webview::WebviewInstance, window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.is_some() || !self.dialogs.is_empty() || self.quick_inputs.current().is_some()
            || self.notifications.focus.is_focused(window) || self.modal_group_open()
        {
            return;
        }
        let owner = window.window_handle();
        request.attached.get_or_init(|| AttachedFocus {
            page,
            window: owner,
            generation: window.focus_request_generation(),
            _activation: cx.observe_window_activation(window, |workbench, window, cx| {
                if window.is_window_active() {
                    cx.notify();
                } else {
                    workbench.webview_panels.window_focus = None;
                }
            }),
            _visibility: cx.observe_window_visibility(window, |workbench, _, window, cx| {
                if window.is_visible() {
                    cx.notify();
                } else {
                    workbench.webview_panels.window_focus = None;
                }
            }),
        });
        if !window.is_window_active() {
            window.activate_window();
            // Windows queues SetForegroundWindow on this executor. A denied activation must not
            // leave a request waiting for an unrelated future visit to the window.
            let pending = Rc::downgrade(&request);
            cx.spawn(async move |workbench, cx| {
                let _ = workbench.update(cx, |workbench, cx| {
                    if pending.upgrade().is_some() && cx.active_window() != Some(owner) {
                        workbench.webview_panels.window_focus = None;
                    }
                });
            }).detach();
        }
        self.notify_window_focus(request.target, cx);
        self.webview_panels.window_focus = Some(request);
    }

    /// After the first ready paint, consume the request even when placement or a focus check fails.
    #[cfg(windows)]
    fn finish_window_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(request) = self.webview_panels.window_focus.take() else { return };
        let Some(attached) = request.attached.get() else { return };
        if attached.window != window.window_handle() || attached.generation != window.focus_request_generation()
            || !attached.page.current_for(window) || self.modal_group_open()
            || matches!(request.target, PageFocusTarget::Editor(group) if group != self.editors.id)
        {
            return;
        }
        let Some(index) = self.webview_panels.panels.iter().position(|panel| panel.handle == request.handle) else { return };
        let panel = &self.webview_panels.panels[index];
        if self.page_may_take_focus(panel, window) != Some(request.target) || panel.bounds.get().is_empty() {
            return;
        }
        let Some(page) = &panel.webview else { return };
        if attached.page.matches(&page.instance()) && page.view().can_receive_window_focus(window) {
            self.cancel_pending_panel_focus(&page.view());
            self.webview_panels.panels[index].focus_page(window, cx);
        }
    }

    /// Focuses the panel's webview, or does once it is created on the next render.
    pub(super) fn focus_webview_panel(&mut self, handle: &str, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            self.webview_panels.window_focus = None;
        }
        self.update_webview_panels(window, cx);
        // A menubar command can focus a panel before the first paint after dismissal.
        #[cfg(target_os = "windows")]
        if self.context_menu.is_none() && let Some(webview) = self.webview_panels.panels.iter().find(|panel| panel.handle == handle).and_then(|panel| panel.webview.as_ref())
            && !self.prepare_panel_focus(webview, window, false) {
            if webview.view().belongs_to(window) {
                window.blur(cx);
                cx.notify();
            }
            return;
        }
        match self.webview_panel_mut(handle) {
            Some(panel) => panel.focus_page(window, cx),
            None => window.blur(cx),
        }
    }

    /// The host page's focus poll can be a quarter second behind a native click.
    fn notification_keyboard_owner(&self, window: &Window, cx: &App) -> Option<&WebviewPanel> {
        self.webview_panels.panels.iter().find(|panel| {
            !panel.covered && panel.owns_keyboard(window, cx) && self.webview_panel_window(panel) == Some(window.window_handle())
        })
    }

    /// Only an explicit move into the notification list borrows the keyboard. Remember the active
    /// editor even when the list was opened from a different panel or a GPUI control.
    pub(super) fn borrow_notification_webview(&self, window: &Window, cx: &App) -> Option<NotificationWebview> {
        let keyboard = self.notification_keyboard_owner(window, cx);
        let editor = self.editors.active_tab().and_then(|active| {
            let shows = |panel: &&WebviewPanel| panel.scheme != WEBVIEW_VIEW_SCHEME && panel.shows(active);
            // Both sides of a custom diff can show the same tab. Prefer the side that had focus.
            if let Some(panel) = keyboard.filter(shows) {
                return Some(panel);
            }
            let panel = self.active_media_panel().or_else(|| self.webview_panels.panels.iter().find(shows))?;
            // A native keyboard claim rejected above (e.g. stale GotFocus) must not be revived
            // just because that page is also the active tab.
            (panel.has_page() && !panel.covered && self.webview_panel_window(panel) == Some(window.window_handle())
                && !panel.webview.as_ref().is_some_and(Webview::has_keyboard)).then_some(panel)
        });
        let state = editor.map(|editor| NotificationWebview {
            group: self.editors.id,
            editor: WebviewMenuOwner {
                handle: editor.handle.clone(),
                window: window.window_handle(),
                start: self.extension_host_starts,
                instance: editor.webview.as_ref().map(Webview::instance),
                document_generation: editor.document_generation,
                #[cfg(target_os = "linux")]
                keyboard_generation: editor.webview.as_ref().map_or(0, |page| page.view().keyboard_generation()),
                #[cfg(windows)]
                paste: None,
                edit_superseded: false,
            },
            #[cfg(any(target_os = "macos", test))]
            saved_selection: self.context_menu.is_none() && keyboard.is_some_and(|owner| owner.handle == editor.handle)
                && editor.notification_selection(NotificationSelection::Save, window, cx),
        });
        #[cfg(target_os = "linux")]
        if let Some(panel) = keyboard {
            panel.released_to_notifications.set(true);
        }
        if let Some(page) = keyboard.and_then(|panel| panel.webview.as_ref()) {
            // Give up the native keyboard now. A queued did-focus can arrive before the next render.
            page.release_keyboard();
        }
        state
    }

    pub(super) fn restore_notification_webview(&mut self, previous: Option<NotificationWebview>, window: &mut Window, cx: &mut App) -> bool {
        if self.context_menu.is_some() || self.quick_inputs.current().is_some() || !self.dialogs.is_empty() || self.keybindings_editor.open {
            return false;
        }
        // A click can give another page the keyboard before its did-focus has blurred the GPUI list.
        if self.notification_keyboard_owner(window, cx).is_some() {
            window.blur(cx);
            return true;
        }
        let Some(state) = previous else { return false };
        let owner = state.editor;
        let Some((panel, true)) = self.webview_menu_target(&owner, window) else { return false };
        if self.editors.id != state.group || !self.editors.active_tab().is_some_and(|editor| panel.shows(editor)) || panel.covered || !panel.has_page() {
            return false;
        }
        #[cfg(target_os = "macos")]
        if let Some(page) = &panel.webview && panel.has_element() && page.page_focus_handle(window, cx).is_none() {
            return false;
        }
        // A later click in another GTK page wins even when that page has since let go of the keyboard.
        #[cfg(target_os = "linux")]
        if let Some(page) = &panel.webview && !page.view().can_resume_menu(window, owner.keyboard_generation) {
            return false;
        }
        #[cfg(target_os = "windows")]
        if let Some(page) = &panel.webview && !self.prepare_panel_focus(page, window, true) {
            // A failed native clear left the host disabled. Its bounded retries own this document's return.
            window.blur(cx);
            return true;
        }
        let panel = self.webview_panel_mut(&owner.handle).expect("validated page");
        panel.focus_page(window, cx);
        #[cfg(any(target_os = "macos", test))]
        if state.saved_selection {
            panel.notification_selection(NotificationSelection::Restore, window, cx);
        }
        true
    }

    /// Run from `editors_changed`: panels whose editor closed are disposed, tabs get titles, and the host hears
    /// where each panel shows (`updateWebviewViewStates`).
    pub(super) fn sync_webview_panels(&mut self) {
        let editors = &self.editors;
        let (open, closed): (Vec<WebviewPanel>, Vec<WebviewPanel>) =
            std::mem::take(&mut self.webview_panels.panels).into_iter().partition(|panel| panel.scheme == WEBVIEW_VIEW_SCHEME || editors.all_tabs().any(|editor| panel.shows(editor)));
        self.webview_panels.panels = open;
        self.release_hidden_webview_panels();
        #[cfg(windows)]
        if let Some(request) = &self.webview_panels.window_focus {
            let active = match request.target {
                PageFocusTarget::View => true,
                PageFocusTarget::Editor(group) => group == self.editors.id && self.editors.active_tab().is_some_and(|editor| {
                    self.webview_panels.panels.iter().any(|panel| panel.handle == request.handle && panel.shows(editor))
                }),
            };
            if !active || self.modal_group_open() {
                self.webview_panels.window_focus = None;
            }
        }
        let closed: Vec<WebviewPanel> = closed.into_iter().filter(|panel| panel.is_extensions()).collect();
        for panel in &closed {
            self.host.send("ExtHostWebviewPanels", "$onDidDisposeWebviewPanel", vec![json!(panel.handle)]);
        }
        // The custom document's last editor closed: its model reference is released.
        self.release_custom_documents(closed);
        self.host.webview_tabs = self
            .webview_panels
            .panels
            .iter()
            // A diff's webviews show in the diff editor's tab, which tells the host its own input.
            .filter(|panel| panel.scheme != WEBVIEW_VIEW_SCHEME && panel.custom.as_ref().is_none_or(|custom| custom.diff.is_none()))
            .map(|panel| {
                let tab = match &panel.custom {
                    Some(custom) => WebviewTab {
                        label: panel.title.clone(),
                        view_type: panel.view_type.clone(),
                        custom_resource: Some(custom.resource.clone()),
                        custom_text: panel.scheme != WEBVIEW_PANEL_SCHEME,
                    },
                    // Images Preview is no webview input upstream (TabInputKind.UnknownInput); the release notes'
                    // view type has no extension prefix.
                    None if panel.carousel.is_some() || panel.is_release_notes() => WebviewTab { label: panel.title.clone(), view_type: panel.view_type.clone(), custom_resource: None, custom_text: false },
                    None => WebviewTab { label: panel.title.clone(), view_type: format!("mainThreadWebview-{}", panel.view_type), custom_resource: None, custom_text: false },
                };
                (panel.path.clone(), tab)
            })
            .collect();
        // The editor becomes active once its custom editor resolved (editorGroupView.ts awaits `setInput`): the
        // host hears the view states after the resolve, which syncs again. A custom diff tab shown before its webviews
        // were sent to resolve waits too.
        let unresolved = |tab: &OpenEditor| !self.webview_panels.panels.iter().any(|panel| panel.shows(tab) && panel.custom.as_ref().is_some_and(|custom| custom.resolved));
        let custom_diff_opening = self.editors.active_tab().is_some_and(|tab| self.editors.diffs.get(&tab.model_id).is_some_and(|diff| diff.custom.is_some()) && unresolved(tab));
        if !self.webview_panels.custom_editors.opening.is_empty() || custom_diff_opening {
            return;
        }
        let states = Value::Object(self.webview_panel_view_states());
        if states.as_object().is_some_and(serde_json::Map::is_empty) || states == self.webview_panels.view_states {
            return;
        }
        self.webview_panels.view_states = states.clone();
        self.host.send("ExtHostWebviewPanels", "$onDidChangeWebviewPanelViewStates", vec![states]);
    }

    /// Each editor panel's state: visible as its group's active editor, active as the active editor, and its
    /// group's index in grid order (`editorGroupToColumn`, which the host turns into a ViewColumn).
    fn webview_panel_view_states(&self) -> serde_json::Map<String, Value> {
        let active_group = self.editors.id;
        let mut states = serde_json::Map::new();
        for (column, group) in self.groups_including_modal().enumerate() {
            let (editors, active_index) = self.editors.group_tabs(group);
            for (index, editor) in editors.iter().enumerate() {
                let visible = active_index == Some(index);
                for panel in self.webview_panels.panels.iter().filter(|panel| panel.scheme != WEBVIEW_VIEW_SCHEME && panel.is_extensions() && panel.shows(editor)) {
                    states.insert(panel.handle.clone(), json!({ "visible": visible, "active": visible && group == active_group && !panel.is_diff_side(), "position": column }));
                }
            }
        }
        states
    }

    /// webviewCommands.ts (find in the active webview editor) and the Developer commands of webview.contribution.ts.
    pub(super) fn register_webview_actions(&mut self) {
        self.commands.register("editor.action.webvieweditor.showFind", |workbench, _, _, _| {
            let styles = workbench.webview_styles();
            let icon = |name: &str| std::fs::read_to_string(crate::codicons::svg_path(&workbench.app_root, name)).unwrap_or_default();
            let icons = [icon("arrow-up"), icon("arrow-down"), icon("close")];
            if let Some(panel) = workbench.active_webview_panel_mut().filter(|panel| panel.find_enabled) {
                panel.find_visible = true;
                if let Some(webview) = &panel.webview {
                    webview.show_find(&styles, icons);
                }
            }
            Outcome::done()
        });
        self.commands.register("editor.action.webvieweditor.hideFind", |workbench, _, _, _| {
            if let Some(webview) = workbench.active_webview_panel_mut().and_then(|panel| panel.webview.as_ref()) {
                webview.hide_find();
            }
            Outcome::done()
        });
        for (command, previous) in [("editor.action.webvieweditor.findNext", false), ("editor.action.webvieweditor.findPrevious", true)] {
            self.commands.register(command, move |workbench, _, _, _| {
                if let Some(webview) = workbench.active_webview_panel_mut().and_then(|panel| panel.webview.as_ref()) {
                    webview.find(previous);
                }
                Outcome::done()
            });
        }
        self.commands.register("workbench.action.webview.openDeveloperTools", |workbench, _, _, _| {
            for webview in workbench.webview_panels.panels.iter().filter_map(|panel| panel.webview.as_ref()) {
                webview.open_inspector();
            }
            Outcome::done()
        });
        self.commands.register("workbench.action.webview.reloadWebviewAction", |workbench, _, _, _| {
            for panel in &mut workbench.webview_panels.panels {
                panel.update_content();
            }
            Outcome::done()
        });
    }

    /// The panel of the active editor when it is a webview editor (`WebviewEditor`), not a built-in media preview.
    fn active_webview_panel_mut(&mut self) -> Option<&mut WebviewPanel> {
        let active = self.editors.active()?;
        let index = self.webview_panels.panels.iter().position(|panel| panel.is_extensions() && panel.shows(active))?;
        Some(&mut self.webview_panels.panels[index])
    }

    /// The context keys of the active webview editor: its editor id and its find widget's state.
    pub(super) fn webview_editor_context(&self, context: &mut crate::contextkey::KeyContext) {
        let Some(active) = self.editors.active() else { return };
        let Some(panel) = self.webview_panels.panels.iter().find(|panel| panel.is_extensions() && panel.shows(active)) else { return };
        context.insert("activeEditor".into(), json!("WebviewEditor"));
        // webviewWorkbenchService.ts `getWebviewId` and customEditors.ts `getActiveCustomEditorId`, per group.
        context.insert("activeWebviewPanelId".into(), json!(panel.view_type));
        if panel.custom.is_some() {
            context.insert("activeCustomEditorId".into(), json!(panel.view_type));
        }
        if panel.focused {
            context.insert("editorAreaFocus".into(), json!(true));
        }
        context.insert("webviewFindWidgetEnabled".into(), json!(panel.find_enabled));
        context.insert("webviewFindWidgetVisible".into(), json!(panel.find_visible));
        context.insert("webviewFindWidgetFocused".into(), json!(panel.find_focused));
    }

    /// Sends the theme to every webview, as `WebviewThemeDataProvider.onThemeDataChanged` does.
    pub(super) fn restyle_webviews(&mut self) {
        webview::set_popup_theme(&self.theme);
        let styles = self.webview_styles();
        for webview in self.webview_panels.panels.iter_mut().filter_map(|panel| panel.webview.as_mut()) {
            webview.send("styles", styles.clone());
        }
        for webview in self.webview_panels.insets.iter_mut().filter_map(|inset| inset.webview.as_mut()) {
            webview.send("styles", styles.clone());
        }
    }

    /// The title of a webview editor's tab, `WebviewInput.getName`.
    pub(super) fn webview_title(&self, path: &Path) -> Option<String> {
        self.webview_panel(path).map(|panel| panel.title.clone())
    }

    pub(super) fn webview_styles(&self) -> Value {
        let label = self.color_themes.iter().find(|entry| entry.settings_id == self.theme.settings_id).map_or(self.theme.settings_id.clone(), |entry| entry.label.clone());
        webview::theme_data(&self.theme, &label, &self.setting("editor"), self.setting("accessibility.underlineLinks") == true, self.is_motion_reduced())
    }

    /// webviewIconManager.ts: the dark icon for dark and high contrast themes, the light one otherwise.
    pub(super) fn webview_icon(&self, path: &Path) -> Option<&Path> {
        let (light, dark) = self.webview_panel(path)?.icon.as_ref()?;
        Some(match self.theme.kind {
            ThemeKind::Dark | ThemeKind::HighContrastDark => dark,
            ThemeKind::Light | ThemeKind::HighContrastLight => light,
        })
    }

    /// The file a custom editor or media preview panel shows.
    pub(super) fn webview_resource(&self, path: &Path) -> Option<PathBuf> {
        self.custom_editor_resource(path).filter(|(scheme, _)| scheme == "file").map(|(_, path)| path)
    }

    /// A custom editor's resource when a file system provider serves its scheme (breadcrumbsControl.ts
    /// `fileService.hasProvider`), as `vscode-debug-memory` for View Binary Data's hex editor.
    pub(super) fn custom_editor_resource(&self, path: &Path) -> Option<(String, PathBuf)> {
        let resource = &self.webview_panel(path)?.custom.as_ref()?.resource;
        let scheme = resource["scheme"].as_str()?;
        let has_provider = self.has_file_system_provider(scheme) || scheme == exthost::main_thread_files::DEBUG_MEMORY_SCHEME;
        has_provider.then(|| {
            // uri.ts uriToFsPath turns file URI drive letters and UNC authorities into disk paths.
            let path = if scheme == "file" { PathBuf::from(crate::uri::json_fs_path(resource)) } else { PathBuf::from(resource["path"].as_str().unwrap_or_default()) };
            (scheme.to_owned(), path)
        })
    }

    pub(super) fn webview_panel(&self, path: &Path) -> Option<&WebviewPanel> {
        self.webview_panels.panels.iter().find(|panel| panel.path == path)
    }

    /// The menu bar needs a focus destination without giving its other commands a webview argument.
    #[cfg(windows)]
    pub(super) fn focused_webview_paste(&mut self, window: &Window) -> Option<(Option<WebviewMenuOwner>, super::context_menu::ItemRun)> {
        for panel in &self.webview_panels.panels {
            let Some(page) = &panel.webview else { continue };
            let Some(paste) = page.menu_paste() else { continue };
            let owner = WebviewMenuOwner {
                handle: panel.handle.clone(), window: window.window_handle(), start: self.extension_host_starts,
                instance: Some(page.instance()), document_generation: panel.document_generation, paste: None, edit_superseded: false,
            };
            if !matches!(self.webview_menu_target(&owner, window), Some((_, true))) {
                return None;
            }
            return Some((Some(owner.clone()), Rc::new(move |workbench, window, cx| {
                if workbench.focused_menu_panel(&owner.clone().deferred(window), window, cx).is_some() {
                    paste.run();
                }
            })));
        }
        let insets = self.webview_panels.insets.iter().filter_map(|inset| inset.webview.as_ref());
        let paste = insets.chain(self.notebook_views.webviews_mut().map(|view| &*view))
            .filter(|page| page.view().belongs_to(window)).find_map(Webview::menu_paste)?;
        Some((None, Rc::new(move |_, window, _| paste.after_clip_placement(window))))
    }

    /// webview.contribution.ts `overrideCommandForWebview`: Cut, Copy, Paste, Undo, Redo and Select All run in the page
    /// of the webview whose context menu ran them, else of the webview that has the keyboard.
    /// index.html `handleInnerKeydown` prevents these keys except Select All and forwards them as `did-keydown`.
    /// On Windows the host page leaves paste shortcuts to WebView2.
    /// shortcut: a custom menu's item (`action-menu-item`) with the focus does not count as the active webview editor's.
    pub(super) fn run_in_webview(&mut self, command: &str, args: &[Value]) -> bool {
        // mediaPreviewActions.ts `registerImageViewerCopyCommand`: a focused viewer copies the image, not a selection.
        if command == "copy" && args.is_empty()
            && let Some(panel) = self.active_media_panel()
            && panel.webview.as_ref().is_some_and(Webview::has_keyboard)
            && self.request_image_copy(panel.handle.clone())
        {
            return true;
        }
        if args.first().is_some_and(|arg| arg.get("webview").is_some()) {
            // Even an expired webview menu command must not fall through to the editor or another page.
            let Some(owner) = &self.webview_panels.context_menu_panel else { return true };
            if owner.edit_superseded {
                return true;
            }
            if let Some(panel) = self.webview_panels.panels.iter_mut().find(|panel| owner.matches_document(panel))
                && let Some(webview) = panel.webview.as_mut()
            {
                // Preserve command activation and overrides. Only the directly selected built-in
                // Paste may submit a native key, after the menu has restored the child's keyboard.
                #[cfg(windows)]
                if command == "paste" && let Some(paste) = &owner.paste {
                    paste.run();
                    return true;
                }
                webview.edit_from_menu(command);
            }
            return true;
        }
        let panels = self.webview_panels.panels.iter_mut().filter_map(|panel| panel.webview.as_mut());
        let insets = self.webview_panels.insets.iter_mut().filter_map(|inset| inset.webview.as_mut());
        let webview = panels.chain(insets).chain(self.notebook_views.webviews_mut()).find(|webview| webview.has_keyboard());
        let Some(webview) = webview else { return false };
        webview.edit_command(command);
        true
    }

    /// The clip belongs to the host, but only the original document may take the keyboard back.
    #[cfg(target_os = "windows")]
    pub(super) fn finish_webview_menu(&self, owner: &WebviewMenuOwner, window: &Window, return_focus: bool) {
        let Some((panel, current)) = self.webview_menu_target(owner, window) else { return };
        let Some(webview) = panel.webview.as_ref().filter(|webview| owner.owns(webview)) else { return };
        if !return_focus || !current || panel.covered {
            webview.view().clear_menu_after_dismissal();
        } else if self.prepare_panel_focus(webview, window, true) {
            webview.take_keyboard();
        }
    }

    /// Keep the host for clip cleanup even when its document can no longer receive a command or focus.
    pub(super) fn webview_menu_target(&self, owner: &WebviewMenuOwner, window: &Window) -> Option<(&WebviewPanel, bool)> {
        let panel = self.webview_panels.panels.iter().find(|panel| panel.handle == owner.handle)?;
        // A retained page can move to another editor window without a reload. A
        // replacement extension host can also register the very same command id.
        let current = owner.window == window.window_handle() && self.is_current_host(owner.start)
            && owner.matches_document(panel) && self.webview_panel_window(panel) == Some(owner.window);
        #[cfg(target_os = "windows")]
        let current = current && panel.webview.as_ref().is_none_or(|page| page.view().belongs_to(window));
        Some((panel, current))
    }

    /// A delayed edit must not take focus from a newer GPUI request, another native child,
    /// or an overlay that has not yet hidden the page. Other handlers keep their menu context.
    pub(crate) fn resume_webview_menu(&self, mut pending: PendingWebviewMenu, window: &Window, cx: &App) -> WebviewMenuOwner {
        pending.owner.edit_superseded = self.focused_menu_panel(&pending, window, cx).is_none();
        pending.owner
    }

    fn focused_menu_panel(&self, pending: &PendingWebviewMenu, window: &Window, cx: &App) -> Option<&WebviewPanel> {
        if pending.owner.edit_superseded || !window.is_window_active()
            || self.context_menu.is_some() || self.quick_inputs.current().is_some() || !self.dialogs.is_empty()
            || (self.keybindings_editor.open && self.auxiliary_windows.main_window == Some(pending.owner.window))
        {
            return None;
        }
        let (panel, true) = self.webview_menu_target(&pending.owner, window)? else { return None };
        let page = panel.webview.as_ref()?;
        if panel.covered || window.focused(cx) != page.focus_handle(cx) {
            return None;
        }
        #[cfg(target_os = "windows")]
        let focused = pending.generation == window.focus_request_generation()
            && pending.native_generation == Some(page.view().input_generation()) && page.has_keyboard();
        #[cfg(target_os = "linux")]
        let focused = page.view().can_resume_menu(window, pending.owner.keyboard_generation);
        #[cfg(target_os = "macos")]
        let focused = page.has_keyboard();
        focused.then_some(panel)
    }

    /// extHostCommands.ts associates the key with the extension's argument in a WeakMap.
    /// A copy of the JSON, even for the same view type, cannot identify the original page.
    pub(crate) fn begin_webview_menu_callback(&mut self, window: &Window) -> Option<String> {
        let owner = self.webview_panels.context_menu_panel.as_ref()?.clone();
        // A contributed command can forward the menu argument, never the native paste gesture.
        #[cfg(windows)]
        let owner = WebviewMenuOwner { paste: None, ..owner };
        let key = crate::debug::generate_uuid();
        self.webview_panels.menu_callbacks.insert(key.clone(), owner.deferred(window));
        Some(key)
    }

    pub(crate) fn end_webview_menu_callback(&mut self, key: &str) {
        self.webview_panels.menu_callbacks.remove(key);
    }

    pub(super) fn clear_webview_menu_callbacks(&mut self) {
        self.webview_panels.menu_callbacks.clear();
    }

    pub(super) fn webview_menu_callback_window(&self, key: &str) -> Option<gpui::AnyWindowHandle> {
        self.webview_panels.menu_callbacks.get(key).map(|callback| callback.owner.window)
    }

    /// webview.contribution.ts `overrideCommandForWebview` acts on the focused page. Never
    /// substitute a newly focused page, the editor, or another document with the same handle.
    pub(crate) fn forward_webview_menu_edit(&mut self, key: &str, id: &str, args: Vec<Value>, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        let Some(callback) = self.webview_panels.menu_callbacks.get(key) else { return Outcome::done() };
        let Some(panel) = self.focused_menu_panel(callback, window, cx) else { return Outcome::done() };
        if args.first().and_then(|arg| arg["webview"].as_str()) != Some(panel.view_type.as_str()) {
            return Outcome::done();
        }
        self.execute_command_with_menu_owner(id, args, Some(callback.owner.clone()), window, cx)
    }

    /// The handler can run after extension activation. Recheck the page immediately before calling
    /// it and hide the caller's target from nested commands, even when a handler returns Pending.
    pub(crate) fn with_webview_menu_target<R>(&mut self, owner: Option<WebviewMenuOwner>, window: &mut Window, run: impl FnOnce(&mut Self, &mut Window) -> R) -> Option<R> {
        if owner.is_none() && self.webview_panels.context_menu_panel.is_none() {
            return Some(run(self, window));
        }
        if let Some(owner) = &owner
            && !matches!(self.webview_menu_target(owner, window), Some((_, true)))
        {
            return None;
        }
        let previous = std::mem::replace(&mut self.webview_panels.context_menu_panel, owner);
        let result = run(self, window);
        self.webview_panels.context_menu_panel = previous;
        Some(result)
    }

    /// A retained page can disappear before render. Each window has its own grid, whose
    /// `bounds` omit the groups hidden when another group is maximized (editorPart.ts).
    fn webview_panel_window(&self, panel: &WebviewPanel) -> Option<gpui::AnyWindowHandle> {
        use super::{editor_groups::MAIN_PART, layout::Part};
        // An editor modal belongs to the main window. An auxiliary editor
        // still receives focus and context-menu reports in its own grid.
        let modal = self.modal_active_editor();
        if modal.is_some_and(|editor| panel.shows(editor)) {
            return self.auxiliary_windows.main_window;
        }
        if panel.scheme == WEBVIEW_VIEW_SCHEME {
            return self.auxiliary_windows.main_window.filter(|_| modal.is_none()
                && self.tree_views.views.iter().any(|view| view.webview && view.id == panel.view_type && self.tree_view_body_visible(view.id)));
        }
        let shows = |group| self.editors.group_active_tab(group).is_some_and(|editor| panel.shows(editor));
        let main = (modal.is_none() && self.is_part_visible(Part::Editor)).then_some(MAIN_PART);
        main.into_iter().chain(self.auxiliary_windows.part_ids()).find_map(|part| {
            let group = match self.editor_groups.part_grid(part) {
                Some(grid) => grid.bounds().into_iter().find_map(|(group, _)| shows(group).then_some(group)),
                None => self.part_active_group(part).filter(|group| shows(*group)),
            }?;
            self.group_window(group)
        })
    }

    /// Replacing the menu skips hide_context_menu. Notify the old page once, without moving focus.
    pub(super) fn dismiss_replaced_webview_menu(&mut self, window: &Window) {
        if let Some(owner) = self.context_menu.as_mut().and_then(|menu| menu.webview_panel.take()) {
            self.webview_context_menu_hidden(&owner, window);
            // A replacement in another window will never paint the old menu's child.
            #[cfg(target_os = "windows")]
            if !matches!(self.webview_menu_target(&owner, window), Some((_, true))) {
                self.finish_webview_menu(&owner, window, false);
            }
        }
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn cancel_webview_page_focus(&mut self) {
        // A menu with no focus to restore can dismiss with just a blur, leaving the focus request counter
        // unchanged. A page that asked while the menu was open must ask again after it closes.
        #[cfg(windows)]
        {
            self.webview_panels.window_focus = None;
        }
        #[cfg(any(target_os = "macos", test))]
        for page in self.webview_panels.panels.iter().filter_map(WebviewPanel::page_focus) {
            page.cancel();
        }
    }

    /// `onDidHideContextMenu`: the page drops its `vscode-context-menu-visible` class, and gets back the selection the
    /// menu's keyboard took (`Webview::restore_selection`) before the menu's command runs.
    pub(super) fn webview_context_menu_hidden(&mut self, owner: &WebviewMenuOwner, window: &Window) {
        let Some((_, current)) = self.webview_menu_target(owner, window) else { return };
        let Some(panel) = self.webview_panel_mut(&owner.handle) else { return };
        if let Some(webview) = panel.webview.as_mut().filter(|webview| owner.owns(webview)) {
            webview.send("set-context-menu-visible", json!({ "visible": false }));
            if current {
                webview.restore_selection();
            }
        }
    }

    pub(super) fn webview_panel_mut(&mut self, handle: &str) -> Option<&mut WebviewPanel> {
        self.webview_panels.panels.iter_mut().find(|panel| panel.handle == handle)
    }

    /// The panel's editor is in an editor window, not in the main one (as the modal group and a webview view are).
    fn webview_in_editor_window(&self, panel: &WebviewPanel) -> bool {
        self.webview_panel_window(panel).is_some_and(|window| Some(window) != self.auxiliary_windows.main_window)
    }

    /// The group and index of the editor that shows the panel, including the modal group.
    pub(super) fn webview_editor_group(&self, handle: &str) -> Option<(u32, usize)> {
        let panel = self.webview_panels.panels.iter().find(|panel| panel.handle == handle)?;
        self.groups_including_modal().find_map(|group| self.editors.group_tabs(group).0.iter().position(|editor| panel.shows(editor)).map(|index| (group, index)))
    }

    /// The tab the command names in this group, possibly inactive. A move keeps its id, while another tab
    /// sharing the panel (an expanded video, for example) has its own.
    pub(super) fn webview_editor_tab(&self, path: &Path) -> Option<u32> {
        let mut tabs = self.editors.editors.iter().filter(|editor| editor.document().is(WEBVIEW_PANEL_SCHEME, path));
        let tab = tabs.next()?.model_id;
        tabs.next().is_none().then_some(tab)
    }
}

/// Register with the window that created the child. README and Welcome media, notebooks and insets
/// also create native views, and editor windows can move independently of the main window.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn observe_webview_parent(window: &mut Window, cx: &mut App, moved: impl Fn() + 'static) -> Option<gpui::Subscription> {
    let owner = super::auxiliary_windows::window_workbench(window, cx)?;
    Some(owner.update(cx, |_, cx| cx.observe_window_bounds(window, move |_, _, _| moved())))
}

impl WebviewPanel {
    #[cfg(test)]
    pub(super) fn placed_bounds(&self) -> (Bounds<Pixels>, Option<Bounds<Pixels>>) {
        assert!(!self.covered && !self.bounds.get().is_empty(), "expected a visible panel");
        (self.bounds.get(), self.recorded.get().expect("a placed test webview").applied_hole())
    }

    fn has_page(&self) -> bool {
        #[cfg(test)]
        if self.recorded.get().is_some() || self.test_element.is_some() {
            return true;
        }
        self.webview.is_some()
    }

    fn owns_keyboard(&self, window: &Window, cx: &App) -> bool {
        #[cfg(test)]
        if let Some((_, focus)) = &self.test_element {
            return focus.is_focused(window);
        }
        let Some(webview) = &self.webview else {
            // GPUI tests deliver the page's focus events without a platform WebView.
            return self.has_page() && self.focused && window.focused(cx).is_none();
        };
        #[cfg(target_os = "windows")]
        {
            let view = webview.view();
            view.belongs_to(window) && view.accepts_report(webview.has_keyboard(), window.focused(cx).is_some(), window.focus_request_generation())
        }
        #[cfg(not(target_os = "windows"))]
        match webview.focus_handle(cx) {
            Some(handle) => handle.is_focused(window),
            // A Linux press blurs GPUI synchronously. An AppKit subview can win before its poll.
            None => webview.has_keyboard() && (cfg!(target_os = "macos") || window.focused(cx).is_none()),
        }
    }

    /// WKWebView clears a contenteditable selection on blur. Save before moving GPUI focus and
    /// restore only after this same view has actually become the first responder again.
    #[cfg(any(target_os = "macos", test))]
    fn notification_selection(&self, action: NotificationSelection, window: &Window, cx: &App) -> bool {
        if !self.owns_keyboard(window, cx) {
            return false;
        }
        #[cfg(test)]
        if self.test_element.is_some() {
            self.test_selections.borrow_mut().push(action);
            return true;
        }
        #[cfg(target_os = "macos")]
        if let Some(page) = self.webview.as_ref().filter(|page| page.has_keyboard()) {
            match action {
                NotificationSelection::Save => page.save_selection(),
                NotificationSelection::Restore => page.restore_selection(),
            }
            return true;
        }
        false
    }

    fn focus_page(&mut self, window: &mut Window, cx: &mut App) {
        #[cfg(test)]
        if let Some((_, focus)) = &self.test_element {
            window.focus(focus, cx);
            return;
        }
        // An element's view takes the keyboard with its own focus handle; another takes it from a blurred GPUI.
        match self.webview.as_ref().and_then(|webview| webview.focus_handle(cx)) {
            Some(focus) => window.focus(&focus, cx),
            None => window.blur(cx),
        }
        if let Some(webview) = &mut self.webview {
            webview.focus();
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn page_focus(&self) -> Option<&webview::PageFocus> {
        #[cfg(test)]
        if let Some((page, _)) = &self.test_element {
            return Some(page);
        }
        #[cfg(target_os = "macos")]
        return self.webview.as_ref()?.page_focus();
        #[cfg(not(target_os = "macos"))]
        None
    }

    #[cfg(any(target_os = "macos", test))]
    fn take_page_focus_handle(&self, request: u64, window: &Window, cx: &App) -> Option<FocusHandle> {
        if !self.page_focus()?.take(request, window.focus_request_generation()) {
            return None;
        }
        #[cfg(test)]
        if let Some((_, focus)) = &self.test_element {
            return Some(focus.clone());
        }
        #[cfg(target_os = "macos")]
        return self.webview.as_ref()?.page_focus_handle(window, cx);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cx;
            None
        }
    }

    /// The webview is an element of GPUI's content (macOS), not a native view over it.
    fn has_element(&self) -> bool {
        #[cfg(test)]
        if self.test_element.is_some() {
            return true;
        }
        self.webview.as_ref().is_some_and(|webview| webview.element().is_some())
    }

    pub(super) fn new(handle: String, scheme: String, path: PathBuf, view_type: &str, title: String, extension: &Value, content_options: Value, retain_context_when_hidden: bool, custom: Option<CustomEditor>) -> Self {
        let extension_id = extension["id"]["value"].as_str().or(extension["id"].as_str()).unwrap_or_default().to_owned();
        WebviewPanel {
            handle,
            scheme,
            path,
            view_type: view_type.to_owned(),
            title,
            origin: webview_origin(view_type, &extension_id),
            extension_id,
            html: String::new(),
            content_options,
            retain_context_when_hidden,
            allow_fullscreen: false,
            state: Value::Null,
            icon: None,
            webview: None,
            #[cfg(test)]
            test_element: None,
            #[cfg(test)]
            test_selections: Default::default(),
            document_generation: next_document_generation(),
            first_load_messages: Some(Vec::new()),
            custom,
            editor: None,
            media: None,
            find_enabled: false,
            carousel: None,
            find_visible: false,
            find_focused: false,
            focused: false,
            #[cfg(target_os = "linux")]
            released_to_notifications: Cell::new(false),
            bounds: Rc::default(),
            #[cfg(test)]
            recorded: std::cell::OnceCell::new(),
            covered: false,
            revive: false,
            unavailable: false,
        }
    }

    /// A panel an extension made, not a built-in page (media preview, Images Preview).
    fn is_extensions(&self) -> bool {
        self.media.is_none() && self.carousel.is_none()
    }

    /// One side of a side by side custom editor diff: the diff, not this webview, is the active editor.
    pub(super) fn is_diff_side(&self) -> bool {
        self.diff_part().is_some_and(|part| part.side != super::custom_editors::DiffSide::Inline)
    }

    /// The part of a diff the webview shows.
    pub(super) fn diff_part(&self) -> Option<&super::custom_editors::DiffPart> {
        self.custom.as_ref()?.diff.as_ref()
    }

    pub(super) fn shows(&self, editor: &OpenEditor) -> bool {
        self.covers(&(editor.document().scheme.clone(), editor.document().path.clone(), editor.model_id))
    }

    /// Whether the panel shows over the tab of this scheme, path and model id.
    fn covers(&self, (scheme, path, model_id): &(String, PathBuf, u32)) -> bool {
        let tab = self.custom.as_ref().and_then(|custom| custom.diff.as_ref()).map(|part| part.tab);
        self.scheme == *scheme && self.path == *path && self.editor.or(tab).is_none_or(|editor| editor == *model_id)
    }

    /// webviewElement.ts `doUpdateContent`.
    pub(super) fn update_content(&mut self) {
        // A content message replaces the inner document without replacing the native host.
        self.document_generation = next_document_generation();
        #[cfg(target_os = "linux")]
        self.released_to_notifications.set(false);
        let Some(webview) = &mut self.webview else { return };
        // A pending menu focus return belongs to the old document. An explicit panel focus survives.
        #[cfg(target_os = "windows")]
        webview.view().document_replaced();
        let allow_scripts = self.content_options["enableScripts"] == true;
        let allow_forms = self.content_options["enableForms"].as_bool().unwrap_or(allow_scripts);
        webview.send(
            "content",
            json!({
                "contents": self.html,
                "documentGeneration": self.document_generation.to_string(),
                "title": self.title,
                "options": { "allowMultipleAPIAcquire": false, "allowScripts": allow_scripts, "allowForms": allow_forms, "allowFullscreen": self.allow_fullscreen },
                "state": self.state,
                "cspSource": "'self' https://*.vscode-cdn.net",
                "confirmBeforeClose": "keyboardOnly",
            }),
        );
    }
}

/// `localResourceRoots`; the extension host already put in the defaults.
pub(super) fn local_resource_roots(options: &Value) -> Vec<files::Resource> {
    options["localResourceRoots"].as_array().into_iter().flatten().map(exthost::main_thread_files::resource).collect()
}

/// A UUID-shaped origin that stays the same for a view type of an extension, as the stored one upstream does.
fn webview_origin(view_type: &str, extension_id: &str) -> String {
    let digest = Sha256::digest(format!("{extension_id}/{view_type}").as_bytes());
    let hex: String = digest.iter().take(16).map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// markdown-editor-src/editor.ts gives EditorController vscodeHostKeyboardProfile.
/// The controller prevents these keys in the frame but leaves dispatch to the
/// workbench. WebKit consumes each prevented key, so only did-keydown can run it.
/// Use the extension's generated defaults even if a user rebound the command.
fn markdown_forwarded_keys(manifest: &Value) -> HashSet<crate::keybindings::Chord> {
    let context = std::collections::HashMap::from([
        ("activeCustomEditorId".to_string(), json!("vscode.markdown.editor")),
        ("markdownEditorFocus".to_string(), json!(true)),
    ]);
    let mut keys = HashSet::new();
    for rule in manifest["contributes"]["keybindings"].as_array().into_iter().flatten() {
        if rule["$generated"] == true
            && let Some(key) = rule["key"].as_str()
            && let Some(when) = rule["when"].as_str().and_then(crate::contextkey::Expr::deserialize)
            && when.evaluate(&context)
        {
            keys.extend(crate::keybindings::parse_keybinding(key));
        }
    }
    keys
}

/// index.html `handleInnerKeydown` with `onElectron` (`host_page_url` asks for it): the keys whose default it prevents,
/// undo and redo, print, find, save, copy, cut and paste. WebKit keeps a key whose default was prevented, so an element's
/// view leaves GPUI only the others.
fn prevented_by_host_page(data: &Value) -> bool {
    let meta = data["ctrlKey"] == true || data["metaKey"] == true;
    let key_code = data["keyCode"].as_u64().unwrap_or_default();
    // keyCode of Z, Y, P, F, S, C, V, X; 45 is Insert, Shift+Insert pastes.
    (meta && [90, 89, 80, 70, 83, 67, 86, 88].contains(&key_code)) || (data["shiftKey"] == true && key_code == 45)
}

#[cfg(all(test, windows))]
pub(super) fn page_keydown(data: &Value, element: bool, window: &mut Window, cx: &mut App) {
    page_keydown_from(data, element, None, window, cx);
}

/// webviewElement.ts `handleKeyEvent` hands a key returned by a live page (`did-keydown`) to the keybindings.
/// On Linux the view takes its keys from GPUI (`webview::page_takes_keystroke`), so this is the only way a key
/// reaches a binding. An `element`'s view leaves GPUI each key its page did not prevent, and GPUI dispatches that
/// from the element: dispatching it here too would run its binding twice (Cmd+W would close two editors).
pub(super) fn page_keydown_from(data: &Value, element: bool, _source: Option<webview::WebviewInstance>, window: &mut Window, cx: &mut App) {
    // Deferred: the keystroke interceptors update the workbench, which the webview's event handler is updating.
    if let Some(keystroke) = keystroke(data).filter(|_| !element || prevented_by_host_page(data)) {
        #[cfg(windows)]
        let focus = window.focus_request_generation();
        window.defer(cx, move |window, cx| {
            #[cfg(windows)]
            if window.focus_request_generation() != focus || _source.is_some_and(|source| !source.current_for(window)) {
                return;
            }
            webview::dispatch_page_keystroke(window, keystroke, cx);
        });
    }
}

/// The last GPUI focus observed by a webview. A native click gives the view the keyboard while GPUI can still
/// report the old focus handle. The page's `did-focus` may follow up to 250 ms later (docs/webviews.md, Traps).
/// Only a change of focus on the GPUI side should take the keyboard back during that interval.
#[derive(Default)]
pub(super) struct GpuiFocus(pub(super) Option<FocusHandle>);

impl GpuiFocus {
    /// Whether GPUI focused another of its elements since the last call: the webview gives the keyboard back.
    pub(super) fn moved(&mut self, focused: &Option<FocusHandle>) -> bool {
        let moved = focused.is_some() && *focused != self.0;
        self.0.clone_from(focused);
        moved
    }
}

/// A `did-keydown` from the host page as the keystroke GPUI would have seen: index.html forwards the keys its
/// frame does not handle, which upstream go to the workbench's keybinding service.
pub(super) fn keystroke(data: &Value) -> Option<Keystroke> {
    let code = data["code"].as_str().unwrap_or_default();
    let key = data["key"].as_str()?;
    let key = if let Some(letter) = code.strip_prefix("Key") {
        // `code` names the key of a US layout. `keyCode` follows the layout, also a Cyrillic one, whose `key` is no
        // Latin letter. So does a key that types punctuation, as AZERTY's `,` on `KeyM`: with Shift its `key` is `?`,
        // but it stays the comma key.
        match data["keyCode"].as_u64().unwrap_or_default() {
            key_code @ 65..=90 => char::from(key_code as u8).to_ascii_lowercase().to_string(),
            186 => ";".into(),
            187 => "=".into(),
            188 => ",".into(),
            189 => "-".into(),
            190 => ".".into(),
            191 => "/".into(),
            192 => "`".into(),
            219 => "[".into(),
            220 => "\\".into(),
            221 => "]".into(),
            222 => "'".into(),
            _ => letter.to_ascii_lowercase(),
        }
    } else if let Some(digit) = code.strip_prefix("Digit") {
        digit.to_owned()
    } else if key != "Delete"
        && let Some(operator @ ("Add" | "Subtract" | "Multiply" | "Divide" | "Decimal")) = code.strip_prefix("Numpad")
    {
        operator.to_ascii_lowercase()
    } else {
        match key {
            "ArrowUp" => "up".into(),
            "ArrowDown" => "down".into(),
            "ArrowLeft" => "left".into(),
            "ArrowRight" => "right".into(),
            "PageUp" => "pageup".into(),
            "PageDown" => "pagedown".into(),
            " " => "space".into(),
            "Meta" | "Shift" | "Control" | "Alt" => return None,
            key if key.chars().count() == 1 => key.to_lowercase(),
            key => key.to_ascii_lowercase(),
        }
    };
    let modifiers = Modifiers { control: data["ctrlKey"] == true, alt: data["altKey"] == true, shift: data["shiftKey"] == true, platform: data["metaKey"] == true, function: false };
    Some(Keystroke { modifiers, key, key_char: None })
}

/// An overlay (quick input, notifications, accessible view, menu, dialog, action widget, an auxiliary window's hover)
/// over the webviews: where GPUI draws them, deferred above their
/// priority-1 draws (`webview::DRAWN_BY_GPUI`), as the hover is; elsewhere as it is, the native views hiding under it
/// (`Workbench::webview_covered`).
pub(super) fn over_webviews(overlay: impl IntoElement) -> gpui::AnyElement {
    match webview::DRAWN_BY_GPUI {
        true => gpui::deferred(overlay).with_priority(2).into_any_element(),
        false => overlay.into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rscode#1615: a webview keeps the keyboard while the focus of before the click stands, and gives it back when an
    /// element is focused after `did-focus` blurred GPUI, the same element included.
    #[gpui::test]
    fn a_webview_gives_the_keyboard_back_only_when_the_focus_moves(cx: &mut gpui::TestAppContext) {
        let [search, editor] = cx.update(|cx| [cx.focus_handle(), cx.focus_handle()].map(Some));
        let mut focus = GpuiFocus(search.clone());
        assert!(!focus.moved(&search), "a render between the click and `did-focus`");
        assert!(!focus.moved(&None), "`did-focus` blurred GPUI");
        assert!(!focus.moved(&None));
        assert!(focus.moved(&search), "a click back into the input");
        assert!(!focus.moved(&search));
        assert!(focus.moved(&editor));
    }

    #[gpui::test]
    fn content_refresh_invalidates_a_menu_focus_return(cx: &mut gpui::TestAppContext) {
        let mut panel = WebviewPanel::new("panel".into(), WEBVIEW_PANEL_SCHEME.into(), PathBuf::new(), "test", String::new(), &Value::Null, Value::Null, false, None);
        let owner = WebviewMenuOwner {
            handle: panel.handle.clone(),
            window: cx.add_empty_window().update(|window, _| window.window_handle()),
            start: 0,
            document_generation: panel.document_generation,
            #[cfg(target_os = "linux")]
            keyboard_generation: 0,
            #[cfg(windows)]
            paste: None,
            instance: None,
            edit_superseded: false,
        };
        assert!(owner.matches_document(&panel));
        panel.update_content();
        assert!(!owner.matches_document(&panel));
    }

    #[test]
    fn maps_forwarded_key_events_to_keystrokes() {
        let event = |key: &str, code: &str, meta: bool, shift: bool| json!({ "key": key, "code": code, "metaKey": meta, "shiftKey": shift });
        let parsed = |data: Value| keystroke(&data).map(|keystroke| keystroke.unparse(crate::host_os()));
        #[cfg(target_os = "macos")]
        assert_eq!(parsed(event("P", "KeyP", true, true)), Some("cmd-shift-p".into()));
        #[cfg(target_os = "linux")]
        assert_eq!(parsed(event("P", "KeyP", true, true)), Some("super-shift-p".into()));
        assert_eq!(parsed(event("!", "Digit1", false, true)), Some("shift-1".into()));
        assert_eq!(parsed(event("F1", "F1", false, false)), Some("f1".into()));
        assert_eq!(parsed(event("ArrowUp", "ArrowUp", false, false)), Some("up".into()));
        assert_eq!(parsed(event("Escape", "Escape", false, false)), Some("escape".into()));
        assert_eq!(parsed(event("Shift", "ShiftLeft", false, true)), None);
    }

    /// rscode#1775: keyboardEvent.ts reads `keyCode`, which follows the keyboard layout, not `code`.
    #[test]
    fn letter_keys_follow_the_keyboard_layout() {
        let parsed = |key: &str, code: &str, key_code: u32| keystroke(&json!({ "key": key, "code": code, "keyCode": key_code, "ctrlKey": true })).unwrap().key;
        // AZERTY
        assert_eq!(parsed("a", "KeyQ", 65), "a");
        assert_eq!(parsed("q", "KeyA", 81), "q");
        assert_eq!(parsed("z", "KeyW", 90), "z");
        assert_eq!(parsed(",", "KeyM", 188), ",");
        assert_eq!(parsed("?", "KeyM", 188), ",", "with Shift");
        assert_eq!(parsed("m", "Semicolon", 77), "m");
        // Dvorak
        assert_eq!(parsed("'", "KeyQ", 222), "'");
        assert_eq!(parsed(">", "KeyE", 190), ".", "with Shift");
        // Russian
        assert_eq!(parsed("ф", "KeyA", 65), "a");
        assert_eq!(parsed("ф", "KeyA", 0), "a");
        // An input method's key.
        assert_eq!(parsed("Process", "KeyA", 229), "a");
    }

    /// GPUI on Linux names the keypad's operators so, which `Chord::from_keystroke` reads as `numpad_add` and the like.
    #[test]
    fn maps_the_keypad_s_operators_to_their_own_keys() {
        let chord = |key: &str, code: &str| crate::keybindings::Chord::from_keystroke(&keystroke(&json!({ "key": key, "code": code, "ctrlKey": true })).unwrap());
        for (key, code, binding) in [
            ("+", "NumpadAdd", "ctrl+numpad_add"),
            ("-", "NumpadSubtract", "ctrl+numpad_subtract"),
            ("*", "NumpadMultiply", "ctrl+numpad_multiply"),
            ("/", "NumpadDivide", "ctrl+numpad_divide"),
            (".", "NumpadDecimal", "ctrl+numpad_decimal"),
            ("Delete", "NumpadDecimal", "ctrl+delete"),
            ("-", "Minus", "ctrl+-"),
        ] {
            assert_eq!(vec![chord(key, code)], crate::keybindings::parse_keybinding(binding), "{code}");
        }
    }

    #[test]
    fn markdown_editor_prevents_the_generated_host_keys_and_leaves_other_shortcuts_alone() {
        let path = Path::new(env!("VSCODE_SRC")).join("extensions/markdown-language-features/package.json");
        let manifest = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let keys = markdown_forwarded_keys(&manifest);
        let mac = cfg!(target_os = "macos");
        let contains = |key: &str, code: &str, modifier: bool| {
            let press = keystroke(&json!({"key": key, "code": code, "ctrlKey": modifier && !mac, "metaKey": modifier && mac})).unwrap();
            keys.contains(&crate::keybindings::Chord::from_keystroke(&press))
        };
        assert!(contains("b", "KeyB", true));
        assert!(contains("i", "KeyI", true));
        assert!(contains("Enter", "Enter", false));
        assert!(contains("ArrowLeft", "ArrowLeft", false));
        assert!(!contains("b", "KeyB", false));
        assert!(!contains("w", "KeyW", true));
        assert!(!contains("F2", "F2", false));
    }

    #[test]
    fn host_page_prevents_only_its_editing_keys() {
        let key = |code: u64, ctrl: bool, meta: bool, shift: bool| prevented_by_host_page(&json!({ "keyCode": code, "ctrlKey": ctrl, "metaKey": meta, "shiftKey": shift }));
        for code in [90, 89, 80, 70, 83, 67, 86, 88] {
            assert!(key(code, false, true, false) && key(code, true, false, false), "keyCode {code}");
            assert!(!key(code, false, false, false), "keyCode {code} without a modifier");
        }
        assert!(key(45, false, false, true));
        assert!(!key(45, false, false, false));
        // Cmd+B, Cmd+W and F1 go back through WebKit, which GPUI dispatches from the element.
        assert!(!key(66, false, true, false) && !key(87, false, true, false) && !key(112, false, false, false));
    }

    #[gpui::test]
    fn panels_open_in_their_view_column_and_move_on_reveal(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let dir = std::env::temp_dir().join(format!("code-gpui-webview-columns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "# a").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let file = json!({ "scheme": "file", "path": dir.join("a.md").to_string_lossy() });
        workbench.update_in(cx, |workbench, window, cx| workbench.api_open_editor(&[file], window, cx)).unwrap();
        let request = |method: &str, args: Vec<Value>, cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request(method, &args, window, cx)));
        let states = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| (workbench.groups_in_grid_order().len(), Value::Object(workbench.webview_panel_view_states())));
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });

        // Beside with preserveFocus adds a group and leaves the source's group active.
        request("$createWebviewPanel", vec![json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true })], cx);
        assert_eq!(states(cx), (2, json!({ "h1": { "visible": true, "active": false, "position": 1 } })));

        // A message posted before the first webview is made waits for it.
        let posted = workbench.update_in(cx, |workbench, window, cx| workbench.handle_webview_request("$postMessage", &[json!("h1"), json!("{}")], window, cx));
        assert!(matches!(posted, Outcome::Ready(Ok(Value::Bool(true)))));
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].first_load_messages.as_ref().map(Vec::len)), Some(1));

        // A reveal in column One moves the panel there; its emptied group closes.
        request("$reveal", vec![json!("h1"), json!({ "viewColumn": 0, "preserveFocus": true })], cx);
        assert_eq!(states(cx), (1, json!({ "h1": { "visible": true, "active": true, "position": 0 } })));
        let mut context = crate::contextkey::KeyContext::default();
        workbench.read_with(cx, |workbench, _| workbench.webview_editor_context(&mut context));
        assert_eq!(context.get("activeWebviewPanelId"), Some(&json!("preview")));
        // editorPart.ts `EditorAreaFocusContext`: the page of a webview editor holds the focus (the PDF preview's find keys).
        assert_eq!(context.get("editorAreaFocus"), None);
        workbench.update(cx, |workbench, _| workbench.webview_panels.panels[0].focused = true);
        workbench.read_with(cx, |workbench, _| workbench.webview_editor_context(&mut context));
        assert_eq!(context.get("editorAreaFocus"), Some(&json!(true)));

        request("$disposeWebview", vec![json!("h1")], cx);
        assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels.is_empty()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn late_webview_find_messages_leave_focus_with_the_active_editor(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            let init = json!({ "title": "Preview", "panelOptions": { "retainContextWhenHidden": true }, "webviewOptions": {} });
            workbench.create_webview_panel(&[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": 0 })], window, cx);
            let focus = |focused: bool| WebviewEvent { page_source: None, id: "h1".into(), channel: "find-focus".into(), data: json!({ "focused": focused }), read: None };
            let hide = || WebviewEvent { page_source: None, id: "h1".into(), channel: "find-hidden".into(), data: Value::Null, read: None };
            window.focus(&workbench.editor_focus, cx);
            #[cfg(target_os = "windows")]
            let keyboard = Rc::new(Cell::new(true));
            #[cfg(target_os = "windows")]
            {
                workbench.webview_panels.panels[0].webview = Some(Webview::for_focus_test("h1", Rc::default(), keyboard.clone()));
            }
            for (enabled, visible) in [(false, false), (false, true), (true, false)] {
                let panel = &mut workbench.webview_panels.panels[0];
                (panel.find_enabled, panel.find_visible) = (enabled, visible);
                workbench.handle_webview_event(focus(true), window, cx);
                assert!(!workbench.webview_panels.panels[0].find_focused);
                workbench.handle_webview_event(hide(), window, cx);
                assert_eq!(workbench.webview_panels.panels[0].find_visible, visible);
                assert!(workbench.editor_focus.is_focused(window));
            }

            let panel = &mut workbench.webview_panels.panels[0];
            (panel.find_enabled, panel.find_visible, panel.find_focused) = (true, true, true);
            workbench.handle_webview_event(focus(false), window, cx);
            assert!(!workbench.webview_panels.panels[0].find_focused);
            assert!(workbench.webview_panels.panels[0].find_visible);
            workbench.webview_panels.panels[0].covered = true;
            workbench.handle_webview_event(focus(true), window, cx);
            assert!(workbench.editor_focus.is_focused(window));
            workbench.webview_panels.panels[0].covered = false;
            #[cfg(target_os = "windows")]
            {
                keyboard.set(false);
                workbench.handle_webview_event(focus(true), window, cx);
                assert!(workbench.editor_focus.is_focused(window));
                keyboard.set(true);
                workbench.handle_webview_event(focus(true), window, cx);
                assert!(workbench.webview_panels.panels[0].find_focused);
                assert!(window.focused(cx).is_none());
            }

            workbench.open_untitled(None, window, cx);
            assert!(workbench.editor_focus.is_focused(window));
            workbench.handle_webview_event(focus(true), window, cx);
            assert!(!workbench.webview_panels.panels[0].find_focused);
            workbench.handle_webview_event(hide(), window, cx);
            assert!(!workbench.webview_panels.panels[0].find_visible);
            workbench.handle_webview_event(hide(), window, cx);
            workbench.handle_webview_event(focus(true), window, cx);
            assert!(workbench.editor_focus.is_focused(window));
        });
    }

    /// A custom dialog covers the webviews: their native views would draw over its modal block (rscode#135). Where GPUI
    /// draws the views, the dialog draws over them instead and they stay (`over_webviews`).
    #[gpui::test]
    fn a_custom_dialog_covers_the_webviews(cx: &mut gpui::TestAppContext) {
        use super::super::dialog_view::{CustomDialog, DialogButton};
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
        let covered = |cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.update_webview_panels(window, cx);
                workbench.webview_panels.panels[0].covered
            })
        };
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": 0 })], window, cx)));
        assert!(!covered(cx));

        let dialog = CustomDialog { icon: "warning", message: "Trust?".into(), detail: None, details: Vec::new(), inputs: Vec::new(), checkbox: None, checkbox_checked: false, buttons: vec![DialogButton { label: "OK".into(), detail: None }], cancel: Some(0) };
        let _answer = workbench.update(cx, |workbench, cx| workbench.show_custom_dialog(dialog, cx));
        assert_eq!(covered(cx), !webview::DRAWN_BY_GPUI);

        workbench.update(cx, |workbench, cx| workbench.close_custom_dialog(0, cx));
        assert!(!covered(cx));
    }

    /// A status bar entry's tooltip that opens over a webview view showed behind its native view: the webview hides
    /// while the hover covers it, and stays for a hover elsewhere. Where GPUI draws the views, the hover draws over them.
    #[gpui::test]
    fn a_hover_over_a_webview_covers_it(cx: &mut gpui::TestAppContext) {
        use super::super::hover::{HoverContent, HoverOptions};
        use gpui::{Bounds, point, px, size};
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
        let covered = |cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.update_webview_panels(window, cx);
                workbench.webview_panels.panels[0].covered
            })
        };
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": 0 })], window, cx)));
        // The side bar takes the window's left, beside the editor's webview.
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.toggleSidebarVisibility", Vec::new(), window, cx)));
        cx.run_until_parked();
        assert!(!covered(cx));
        let placed = workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].bounds.get());
        assert!(placed.origin.x > px(200.), "the webview leaves room on its left: {placed:?}");

        // The hover of an entry at `entry`, drawn above it.
        let hover_at = |entry: Bounds<gpui::Pixels>, cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| workbench.show_managed_hover(format!("status-entry-hover-{:?}", entry.origin.x), HoverContent::Text("5h 0% · wk 14%".into()), HoverOptions::status_bar(), entry, window, cx));
            cx.run_until_parked();
            covered(cx)
        };
        // An entry under the webview: its tooltip opens over it.
        assert_eq!(hover_at(Bounds::new(point(placed.center().x, placed.bottom()), size(px(80.), px(22.))), cx), !webview::DRAWN_BY_GPUI);
        // An entry left of the webview: the webview stays.
        assert!(!hover_at(Bounds::new(point(px(0.), placed.bottom()), size(px(20.), px(22.))), cx));

        workbench.update(cx, |workbench, cx| workbench.dismiss_hover(cx));
        workbench.update(cx, |workbench, _| assert!(!workbench.hovers.is_shown()));
        assert!(!covered(cx));
    }

    /// The Help menu beside a webview editor blanked it. A menu leaves unrelated views alone.
    /// WebView2 clips the overlapping area and GPUI draws the menu over its own views.
    #[gpui::test]
    fn a_menu_covers_only_the_webviews_under_it(cx: &mut gpui::TestAppContext) {
        use crate::menus::MenuAction;
        use gpui::{point, px, size};
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
        let covered = |cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.update_webview_panels(window, cx);
                workbench.webview_panels.panels[0].covered
            })
        };
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": 0 })], window, cx)));
        // The side bar takes the window's left, beside the editor's webview.
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.toggleSidebarVisibility", Vec::new(), window, cx)));
        cx.run_until_parked();
        assert!(!covered(cx));
        let placed = workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].bounds.get());

        let command = || MenuAction::Command { id: "port.item".into(), title: "Item".into(), enabled: true, checked: false, alt: None };
        let menu_at = |position: gpui::Point<Pixels>, cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.hide_context_menu(window, cx);
                workbench.show_context_menu_actions(vec![command()], &Default::default(), Bounds::new(position, size(px(0.), px(0.))), Vec::new(), window, cx);
            });
            cx.run_until_parked();
            let menu = workbench.update_in(cx, |workbench, window, _| workbench.context_menu_bounds(window)[0]);
            (menu, covered(cx))
        };
        let (menu, hidden) = menu_at(point(px(0.), placed.center().y), cx);
        assert!(menu.right() < placed.left(), "the menu {menu:?} is left of the webview {placed:?}");
        assert!(!hidden, "a menu beside the webview leaves it");
        // Opened with Alt held, the same menu shows its wider alt title and reaches over the webview.
        let alt_menu = vec![MenuAction::Command { id: "port.item".into(), title: "Item".into(), enabled: true, checked: false, alt: Some(("port.alt".into(), "A long alternative title ".repeat(6))) }];
        for (modifiers, over) in [(Modifiers::none(), false), (Modifiers::alt(), true)] {
            cx.simulate_modifiers_change(modifiers);
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.hide_context_menu(window, cx);
                workbench.show_context_menu_actions(alt_menu.clone(), &Default::default(), Bounds::new(point(px(0.), placed.center().y), size(px(0.), px(0.))), Vec::new(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(covered(cx), over && cfg!(target_os = "macos"), "alt {over}");
        }
        cx.simulate_modifiers_change(Modifiers::none());
        let (_, hidden) = menu_at(point(px(0.), placed.center().y), cx);
        assert!(!hidden);
        // A submenu that reaches over the webview follows the same rule.
        workbench.update(cx, |workbench, _| {
            let submenu = super::super::context_menu::MenuLevel { actions: vec![command()], origin: placed.origin, width: 162., focused: None, parent: Some(0), scroll: Default::default() };
            workbench.context_menu.as_mut().expect("the menu is open").levels.push(submenu);
        });
        assert_eq!(covered(cx), cfg!(target_os = "macos"));

        // A submenu can extend past the bottom after a resize. Its covering box follows
        // the clamped panel, including when it is tall enough to scroll.
        workbench.update_in(cx, |workbench, window, _| {
            let viewport = window.viewport_size();
            let level = &mut workbench.context_menu.as_mut().unwrap().levels[1];
            level.origin.y = viewport.height + px(100.);
            level.actions = vec![command(); 256];
            let clipped = workbench.context_menu_bounds(window)[1];
            assert_eq!(clipped.origin.y, px(0.));
            assert_eq!(clipped.size.height, viewport.height);
        });
        assert_eq!(menu_at(placed.center(), cx).1, cfg!(target_os = "macos"));
        workbench.update_in(cx, |workbench, window, cx| workbench.hide_context_menu(window, cx));
        assert!(!covered(cx));

        // A webview in an editor window has that window's coordinates: the main window's menu is not over it.
        let main = cx.update(|window, _| window.window_handle());
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.moveEditorToNewWindow", Vec::new(), window, cx)));
        cx.run_until_parked();
        // `update_in` picks the window the workbench last drew in, so this names the main one.
        let hidden = main.update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                workbench.window_activated(None, cx);
                assert!(workbench.webview_in_editor_window(workbench.webview_panels.panels.iter().find(|panel| panel.handle == "h1").unwrap()));
                workbench.webview_panels.panels[0].bounds.set(placed);
                workbench.show_context_menu_actions(vec![command()], &Default::default(), Bounds::new(placed.center(), size(px(0.), px(0.))), Vec::new(), window, cx);
                assert!(workbench.context_menu_bounds(window)[0].intersects(&placed));
                workbench.update_webview_panels(window, cx);
                workbench.webview_panels.panels[0].covered
            })
        });
        assert!(!hidden.unwrap());
    }

    /// webviewEditorInput.ts `resource` is `webview-panel/webview-<providerId>-<resourceId>`, the provider id the view
    /// type `$createWebviewPanel` was given (mainThreadWebviewPanels.ts `providedViewType`) and the one a revived panel
    /// stored: Claude Code's `editor/title` Open action opens a second chat tab only when that resource names its view type.
    #[gpui::test]
    fn a_webview_panel_resource_names_its_view_type(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Claude Code", "panelOptions": {}, "webviewOptions": {} });
        for handle in ["h1", "h2"] {
            workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!(handle), json!("claudeVSCodePanel"), init.clone(), json!({ "viewColumn": 0 })], window, cx)));
        }
        let paths = workbench.read_with(cx, |workbench, _| workbench.editors.editors.iter().map(|editor| (editor.document().scheme.clone(), editor.document().path.to_string_lossy().into_owned())).collect::<Vec<_>>());
        let expected = ["h1", "h2"].map(|handle| (WEBVIEW_PANEL_SCHEME.to_owned(), format!("webview-panel/webview-claudeVSCodePanel-{handle}")));
        assert_eq!(paths, expected);

        let restored = workbench.update(cx, |workbench, _| {
            let stored = json!({ "viewType": format!("{VIEW_TYPE_PREFIX}claudeVSCodePanel"), "providedId": "claudeVSCodePanel", "title": "Claude Code", "options": {}, "extensionId": "ext" });
            workbench.restore_webview_editor(&stored).unwrap().path.to_string_lossy().into_owned()
        });
        assert!(restored.starts_with("webview-panel/webview-claudeVSCodePanel-"), "{restored}");
    }

    /// customEditors.ts claims Undo and Redo for a custom editor only: a plain webview panel leaves them to its webview
    /// (`overrideCommandForWebview`), as Claude Code's chat input needs.
    #[gpui::test]
    fn undo_in_a_webview_panel_is_left_to_its_webview(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Chat", "panelOptions": {}, "webviewOptions": {} });
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("chat"), init, json!({ "viewColumn": 0 })], window, cx)));
        for id in ["undo", "redo"] {
            let claimed = workbench.update_in(cx, |workbench, window, cx| workbench.custom_text_editor_undo(id, |_| None, window, cx).is_some());
            assert!(!claimed, "{id}");
        }
    }

    fn add_menu_panel(workbench: &mut Workbench, handle: &str, window: &mut Window, cx: &mut Context<Workbench>) {
        let init = json!({ "title": "Preview", "panelOptions": { "retainContextWhenHidden": true }, "webviewOptions": {} });
        let show = json!({ "viewColumn": 1, "preserveFocus": true });
        drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!(handle), json!("preview"), init, show], window, cx));
    }

    fn menu_window(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
        menu_window_with_host(cx, crate::host_sync::HostSync::new(std::sync::mpsc::channel().0))
    }

    fn menu_window_with_host(cx: &mut gpui::TestAppContext, host: crate::host_sync::HostSync) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
        use crate::menus::{Entry, MenuId, MenuItem};
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), host, cx));
        workbench.update_in(cx, |workbench, window, cx| {
            window.activate_window();
            workbench.open_untitled(None, window, cx);
            add_menu_panel(workbench, "h2", window, cx);
            add_menu_panel(workbench, "h1", window, cx);
            window.focus(&workbench.editor_focus, cx);
            let entry = Entry::Command { id: "port.item".into(), precondition: None, toggled: None, alt: None };
            let when = crate::contextkey::Expr::deserialize("webviewId == 'preview' && portItem");
            workbench.menus.push(MenuItem { menu: MenuId::WebviewContext, entry, title: "Port Item".into(), group: "navigation".into(), order: 0., when });
        });
        cx.run_until_parked();
        (workbench, cx)
    }

    fn page_report(panel: &WebviewPanel, channel: &str) -> WebviewEvent {
        let data = match channel {
            "did-context-menu" => json!({ "documentGeneration": panel.document_generation.to_string(), "context": {} }),
            _ => Value::Null,
        };
        WebviewEvent { page_source: panel.webview.as_ref().map(Webview::instance), id: panel.handle.clone(), channel: channel.into(), data, read: None }
    }

    fn show_panel_menu(workbench: &mut Workbench, context: Value, window: &mut Window, cx: &mut Context<Workbench>) {
        let mut event = page_report(workbench.webview_panel_mut("h1").unwrap(), "did-context-menu");
        event.data["context"] = context;
        workbench.handle_webview_event(event, window, cx);
        let menu = workbench.context_menu.as_mut().expect("the visible panel opens a menu");
        assert_eq!(menu.webview_panel.as_ref().unwrap().handle, "h1");
        menu.primary_action_storage_key = Some("test.webviewMenu".into());
        menu.remember_primary_action = true;
    }

    #[cfg(target_os = "windows")]
    fn install_focused_menu_page(workbench: &mut Workbench, window: &Window) -> Rc<Cell<bool>> {
        let keyboard = Rc::new(Cell::new(true));
        let got_focus = Rc::new(Cell::new(Some(window.focus_request_generation())));
        workbench.webview_panel_mut("h1").unwrap().webview = Some(Webview::for_focus_test("h1", got_focus, keyboard.clone()));
        keyboard
    }

    /// commandService.ts waits for onCommand even when the clipboard command is already registered.
    #[gpui::test]
    fn webview_menu_activation_keeps_only_the_invocation_for_the_current_document(cx: &mut gpui::TestAppContext) {
        const PASTE: &str = "editor.action.clipboardPasteAction";
        let pending_paste = || {
            let (sender, host) = std::sync::mpsc::channel();
            let mut sync = crate::host_sync::HostSync::new(sender);
            sync.installed_extensions_registered = true;
            sync.activation_events.insert(format!("onCommand:{PASTE}"));
            (sync, host)
        };
        let activate = |host: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>| {
            let event = format!("onCommand:{PASTE}");
            let mut replies = host.try_iter().filter(|message| message.method == "$activateByEvent" && message.args[0].as_str() == Some(event.as_str()));
            replies.next().expect("Paste awaits activation").reply.unwrap().send(Ok(Value::Null)).unwrap();
            assert!(replies.next().is_none());
        };

        // Keep the panel visible and its document intact. Paste requires the page to
        // still own the keyboard when activation completes, even before the next render.
        #[cfg(target_os = "windows")]
        for change in ["none", "editor", "editor then blur", "quick input", "native focus lost", "native focus restored", "inactive window"] {
            let (sync, host) = pending_paste();
            let (workbench, cx) = menu_window_with_host(cx, sync);
            let pastes = |workbench: &mut Workbench| {
                let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
                page.queued_scripts_for_test().iter().filter(|script| script.contains(r#""execCommand", "paste""#)).count()
            };
            let (owner, keyboard) = workbench.update_in(cx, |workbench, window, cx| {
                let keyboard = install_focused_menu_page(workbench, window);
                assert_eq!(pastes(workbench), 0);
                show_panel_menu(workbench, json!({}), window, cx);
                let owner = workbench.context_menu.as_ref().unwrap().webview_panel.clone().unwrap();
                workbench.update_webview_panels(window, cx);
                assert!(!keyboard.get());
                workbench.run_context_menu_item(0, 2, false, window, cx);
                assert!(keyboard.get() && window.focused(cx).is_none());
                assert_eq!(pastes(workbench), 0, "Paste is still waiting for activation");
                let generation = window.focus_request_generation();
                match change {
                    "editor" | "editor then blur" => {
                        assert_ne!(workbench.editors.id, workbench.webview_editor_group("h1").unwrap().0);
                        window.focus(&workbench.editor_focus, cx);
                        assert_ne!(generation, window.focus_request_generation());
                        if change == "editor then blur" {
                            window.blur(cx);
                        }
                        assert!(keyboard.get(), "the native child still has the keyboard before render");
                    }
                    "quick input" => {
                        use crate::main_thread_quick_open::Owner;
                        use crate::quick_input::{Kind, QuickInput};
                        let id = workbench.quick_inputs.add(QuickInput::new(0, Kind::QuickPick), Owner::Session(1));
                        workbench.show_quick_input(id, window, cx);
                    }
                    "native focus lost" => {
                        workbench.webview_panel_mut("h1").unwrap().webview.as_ref().unwrap().hide();
                        assert!(!keyboard.get() && generation == window.focus_request_generation());
                    }
                    "native focus restored" => {
                        let page = workbench.webview_panel_mut("h1").unwrap().webview.as_ref().unwrap();
                        page.release_keyboard();
                        page.take_keyboard();
                        assert!(keyboard.get() && generation == window.focus_request_generation());
                    }
                    _ => {}
                }
                (owner, keyboard)
            });
            if change == "inactive window" {
                cx.deactivate_window();
            }
            let reads = cx.clipboard_read_count();
            activate(&host);
            cx.run_until_parked();
            assert_eq!(cx.clipboard_read_count(), reads, "{change} must not fall through to a GPUI input");
            workbench.update_in(cx, |workbench, window, _| {
                assert!(workbench.webview_menu_target(&owner, window).unwrap().1);
                assert_eq!(pastes(workbench), usize::from(change == "none"), "{change}");
                assert!(workbench.webview_panels.context_menu_panel.is_none());
                match change {
                    "editor" => assert!(workbench.editor_focus.is_focused(window)),
                    "quick input" => assert!(workbench.quick_inputs.focus.is_focused(window)),
                    "native focus lost" => assert!(!keyboard.get()),
                    "inactive window" => assert!(!window.is_window_active()),
                    _ => assert!(keyboard.get()),
                }
            });
        }

        // An extension can override Paste. It keeps its command context independently of focus.
        let (sync, host) = pending_paste();
        let (workbench, cx) = menu_window_with_host(cx, sync);
        let runs = Rc::new(std::cell::RefCell::new(Vec::new()));
        let executed = runs.clone();
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.commands.register("port.probe", |workbench, _, _, _| {
                assert!(workbench.webview_panels.context_menu_panel.is_none(), "an unrelated command has no menu target");
                Outcome::done()
            });
            workbench.commands.register(PASTE, move |workbench, args, window, cx| {
                assert_eq!(workbench.webview_panels.context_menu_panel.as_ref().unwrap().handle, "h1");
                drop(workbench.execute_command("port.probe", Vec::new(), window, cx));
                assert_eq!(workbench.webview_panels.context_menu_panel.as_ref().unwrap().handle, "h1");
                executed.borrow_mut().push(args[0]["request"].clone());
                Outcome::done()
            });
            // Both clicks wait on the same activation. Only the later document survives it.
            for request in ["replaced", "current"] {
                drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!(request)], window, cx));
                show_panel_menu(workbench, json!({ "request": request }), window, cx);
                workbench.run_context_menu_item(0, 2, false, window, cx);
                assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
            }
            window.focus(&workbench.editor_focus, cx);
            drop(workbench.execute_command("port.probe", Vec::new(), window, cx));
        });
        cx.run_until_parked();
        assert!(runs.borrow().is_empty());
        activate(&host);
        cx.run_until_parked();
        assert_eq!(*runs.borrow(), [json!("current")]);
        workbench.update_in(cx, |workbench, window, cx| {
            assert!(workbench.webview_panels.context_menu_panel.is_none());
            show_panel_menu(workbench, json!({ "request": "synchronous" }), window, cx);
            workbench.run_context_menu_item(0, 2, false, window, cx);
            assert_eq!(*runs.borrow(), [json!("current"), json!("synchronous")]);
            assert!(workbench.webview_panels.context_menu_panel.is_none());
        });
    }

    fn register_menu_callback(workbench: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>) -> UnboundedSender<crate::main_thread::HostEvent> {
        let (events, receiver) = unbounded();
        super::super::extension_host_restart::serve_host_requests(workbench.extension_host_starts, receiver, std::sync::mpsc::channel().0.into(), window, cx);
        workbench.answer_host_request("MainThreadCommands", "$registerCommand", &[json!("port.item")], window, cx).unwrap();
        events
    }

    #[gpui::test]
    fn a_menu_reply_expires_before_the_next_queued_host_request(cx: &mut gpui::TestAppContext) {
        use crate::main_thread::HostEvent;
        use exthost::session::ForwardedRequest;

        let (sender, host) = std::sync::mpsc::channel();
        let (workbench, cx) = menu_window_with_host(cx, crate::host_sync::HostSync::new(sender));
        let events = workbench.update_in(cx, register_menu_callback);
        let probed = Rc::new(Cell::new(false));
        let seen = probed.clone();
        workbench.update(cx, |workbench, _| {
            workbench.commands.register("port.probe", move |workbench, _, _, _| {
                assert!(workbench.webview_panels.menu_callbacks.is_empty(), "the previous reply must expire the key in this queue");
                seen.set(true);
                Outcome::done()
            });
        });
        for cancel in [false, true] {
            workbench.update_in(cx, |workbench, window, cx| {
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert_eq!(workbench.webview_panels.menu_callbacks.len(), 1);
            });
            let call = host.try_iter().find(|call| call.method == "$executeContributedCommand").unwrap();
            if cancel {
                drop(call);
            } else {
                let key = call.args[0]["webviewMenu"].as_str().unwrap().to_owned();
                let reply = HostEvent::CommandReply { reply: call.reply.unwrap(), result: Ok(Value::Null), webview_menu: Some(key) };
                let probe = ForwardedRequest { req: 2, proxy: "MainThreadCommands", method: "$executeCommand".into(), args: vec![json!("port.probe"), json!([]), json!(false)] };
                assert!(events.unbounded_send(reply).is_ok());
                assert!(events.unbounded_send(HostEvent::Request(probe)).is_ok());
            }
            cx.run_until_parked();
            assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.menu_callbacks.is_empty()));
        }
        assert!(probed.get());
    }

    /// mainThreadCommands.ts: a contributed webview/context handler calls
    /// vscode.commands.executeCommand('editor.action.clipboardCopyAction', context).
    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn a_contributed_webview_menu_forwards_copy_only_to_its_original_page(cx: &mut gpui::TestAppContext) {
        use crate::main_thread::HostEvent;
        let (sender, host) = std::sync::mpsc::channel();
        let (workbench, cx) = menu_window_with_host(cx, crate::host_sync::HostSync::new(sender));
        let events = workbench.update_in(cx, register_menu_callback);
        let copies = |workbench: &mut Workbench| {
            let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
            page.queued_scripts_for_test().iter().filter(|script| script.contains(r#""execCommand", "copy""#)).count()
        };
        for change in ["none", "html", "native page", "editor", "inactive callback"] {
            let (mut call, key) = workbench.update_in(cx, |workbench, window, cx| {
                window.focus(&workbench.editor_focus, cx);
                let keyboard = install_focused_menu_page(workbench, window);
                assert_eq!(copies(workbench), 0);
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                workbench.update_webview_panels(window, cx);
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert!(keyboard.get() && workbench.webview_panels.context_menu_panel.is_none());
                let call = host.try_iter().find(|call| call.method == "$executeContributedCommand").unwrap();
                assert_eq!(call.args[0]["id"], "port.item");
                assert_eq!(call.args[1], json!({ "portItem": true, "preventDefaultContextMenuItems": true, "webview": "preview" }));
                let key = call.args[0]["webviewMenu"].as_str().unwrap().to_owned();
                let mut args = vec![json!("editor.action.clipboardCopyAction"), json!([call.args[1]]), json!(true)];
                // Identical public JSON alone must never pick a pending invocation.
                workbench.answer_host_request("MainThreadCommands", "$executeCommand", &args, window, cx).unwrap();
                // A mutated argument cannot turn into an untagged clipboard operation.
                for (context, token) in [(json!({}), ""), (json!({}), key.as_str()), (json!({ "webview": "other" }), key.as_str())] {
                    let invalid = [args[0].clone(), json!([context]), json!(true), json!(token)];
                    workbench.answer_host_request("MainThreadCommands", "$executeCommand", &invalid, window, cx).unwrap();
                }
                assert_eq!(copies(workbench), 0);
                args.push(json!(key));
                match change {
                    "html" => drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!("<p>Replacement</p>")], window, cx)),
                    "native page" => {
                        install_focused_menu_page(workbench, window);
                        assert_eq!(copies(workbench), 0);
                    }
                    "editor" => window.focus(&workbench.editor_focus, cx),
                    _ => {}
                }
                if change != "inactive callback" {
                    workbench.answer_host_request("MainThreadCommands", "$executeCommand", &args, window, cx).unwrap();
                }
                assert_eq!(copies(workbench), usize::from(change == "none"), "{change}");
                assert!(workbench.webview_panels.context_menu_panel.is_none());
                (call, key)
            });
            let reply = HostEvent::CommandReply { reply: call.reply.take().unwrap(), result: Ok(Value::Null), webview_menu: Some(key.clone()) };
            assert!(events.unbounded_send(reply).is_ok());
            cx.run_until_parked();
            workbench.update_in(cx, |workbench, window, cx| {
                assert!(workbench.webview_panels.menu_callbacks.is_empty());
                let args = [json!("editor.action.clipboardCopyAction"), json!([call.args[1]]), json!(true), json!(key)];
                workbench.answer_host_request("MainThreadCommands", "$executeCommand", &args, window, cx).unwrap();
                let retained = [args[0].clone(), json!([{}]), json!(true), json!("")];
                workbench.answer_host_request("MainThreadCommands", "$executeCommand", &retained, window, cx).unwrap();
                assert_eq!(copies(workbench), usize::from(change == "none"), "the completed callback has expired");
            });
        }
    }

    #[gpui::test]
    fn webview_menu_dispatch_requires_the_original_document(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let runs = Rc::new(std::cell::RefCell::new(Vec::new()));
        workbench.update_in(cx, |workbench, window, cx| {
            for id in ["editor.action.clipboardPasteAction", "port.item"] {
                let runs = runs.clone();
                workbench.commands.register(id, move |workbench, args, _, _| {
                    assert!(workbench.context_menu.is_none());
                    assert_eq!(workbench.webview_panels.context_menu_panel.as_ref().unwrap().handle, "h1");
                    runs.borrow_mut().push((id, args));
                    Outcome::done()
                });
            }
            show_panel_menu(workbench, json!({}), window, cx);
            drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!("<p>Replacement</p>")], window, cx));
            // End selects Paste. The old keyboard action cannot reach the replacement or the editor.
            for key in ["end", "enter"] {
                assert!(workbench.context_menu_key(&Keystroke::parse(key).unwrap(), window, cx));
            }
            assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
            assert!(workbench.editor_focus.is_focused(window));
            let contributed = json!({ "portItem": true, "preventDefaultContextMenuItems": true });
            show_panel_menu(workbench, contributed.clone(), window, cx);
            drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!("<p>Another frame</p>")], window, cx));
            // A pointer or accessibility press takes the same path before saving the selected action.
            workbench.run_context_menu_item(0, 0, false, window, cx);
            assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
            assert!(runs.borrow().is_empty());
            assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());

            show_panel_menu(workbench, contributed, window, cx);
            workbench.webview_panel_mut("h1").unwrap().covered = true;
            workbench.run_context_menu_item(0, 0, false, window, cx);
            assert_eq!(*runs.borrow(), [("port.item", vec![json!({ "portItem": true, "preventDefaultContextMenuItems": true, "webview": "preview" })])]);
            assert_eq!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu"), Some("port.item"));
            assert!(workbench.webview_panels.context_menu_panel.is_none(), "dismissal does not leave a clipboard target");
            show_panel_menu(workbench, json!({}), window, cx);
            workbench.run_context_menu_item(0, 2, false, window, cx);
            assert_eq!(runs.borrow()[1], ("editor.action.clipboardPasteAction", vec![json!({ "webview": "preview" })]));
            assert!(workbench.webview_panels.context_menu_panel.is_none());
            assert!(workbench.run_in_webview("paste", &[json!({ "webview": "preview" })]), "an expired menu argument cannot fall through to the editor");
        });
    }

    #[gpui::test]
    fn webview_menu_dispatch_rejects_a_hidden_disposed_or_reused_panel(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.commands.register("port.item", |_, _, _, _| panic!("the original menu target is no longer visible"));
            for change in ["hidden", "disposed", "reused"] {
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                let owner = workbench.context_menu.as_ref().unwrap().webview_panel.clone().unwrap();
                if change == "hidden" {
                    workbench.reveal_webview_panel("h2", &json!({ "preserveFocus": true }), window, cx);
                    let (panel, current) = workbench.webview_menu_target(&owner, window).unwrap();
                    assert!(panel.retain_context_when_hidden && !panel.covered && owner.matches_document(panel));
                    assert!(!current, "a retained background tab cannot take the menu's keyboard back");
                } else {
                    drop(workbench.handle_webview_request("$disposeWebview", &[json!("h1")], window, cx));
                    assert!(workbench.webview_panel_mut("h1").is_none());
                    if change == "reused" {
                        add_menu_panel(workbench, "h1", window, cx);
                        assert!(!workbench.webview_menu_target(&owner, window).unwrap().1);
                    }
                }
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
                assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());
                match change {
                    "hidden" => workbench.reveal_webview_panel("h1", &json!({ "preserveFocus": true }), window, cx),
                    "disposed" => add_menu_panel(workbench, "h1", window, cx),
                    _ => {}
                }
            }
        });
    }

    #[gpui::test]
    fn a_layout_change_can_hide_a_webview_menu_target_before_the_next_render(cx: &mut gpui::TestAppContext) {
        use super::super::{editor_groups::MAIN_PART, layout::Part};
        for change in ["maximized sibling", "hidden editor part", "modal editor"] {
            let (workbench, cx) = menu_window(cx);
            workbench.update_in(cx, |workbench, window, cx| {
                let (group, _) = workbench.webview_editor_group("h1").unwrap();
                assert_ne!(workbench.editors.id, group, "the text editor is active beside the panel");
                workbench.commands.register("port.item", |_, _, _, _| panic!("the panel is no longer visible"));
                #[cfg(target_os = "windows")]
                let keyboard = install_focused_menu_page(workbench, window);
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                workbench.update_webview_panels(window, cx);
                let owner = workbench.context_menu.as_ref().unwrap().webview_panel.clone().unwrap();
                assert!(workbench.webview_menu_target(&owner, window).unwrap().1);
                match change {
                    "maximized sibling" => {
                        drop(workbench.execute_command("workbench.action.toggleMaximizeEditorGroup", Vec::new(), window, cx));
                        assert!(workbench.editor_groups.part_grid(MAIN_PART).unwrap().is_maximized());
                    }
                    "hidden editor part" => workbench.set_part_hidden(Part::Editor, true, cx),
                    "modal editor" => {
                        workbench.open_keybindings_editor(None, window, cx);
                        assert!(workbench.modal_group_open());
                    }
                    _ => unreachable!(),
                }
                let (panel, visible) = workbench.webview_menu_target(&owner, window).unwrap();
                assert!(owner.matches_document(panel) && panel.shows(workbench.editors.group_active_tab(group).unwrap()));
                assert!(!visible, "{change} hid the group's active tab");
                assert!(workbench.context_menu.is_some());
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
                assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());
                #[cfg(target_os = "windows")]
                assert!(!keyboard.get(), "{change} must not return focus to the hidden page");
            });
        }
    }

    #[gpui::test]
    fn the_active_modal_webview_can_run_its_menu(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let (group, index) = workbench.webview_editor_group("h1").unwrap();
            let editor = workbench.with_group(group, |workbench| workbench.editors.take_editor(index));
            workbench.enter_modal_group(window, cx);
            workbench.insert_moved_editor(editor);
            workbench.editors_changed(cx);
            assert!(workbench.modal_group_open());
            show_panel_menu(workbench, json!({}), window, cx);
            workbench.run_context_menu_item(0, 2, false, window, cx);
            assert_eq!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu"), Some("editor.action.clipboardPasteAction"));
        });
    }

    fn add_auxiliary_menu_window(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> (gpui::AnyWindowHandle, gpui::AnyWindowHandle, u32) {
        let main = workbench.update_in(cx, |workbench, window, cx| {
            workbench.open_empty_editor_window(window, cx);
            window.window_handle()
        });
        cx.run_until_parked();
        let (auxiliary, group) = workbench.read_with(cx, |workbench, _| {
            let part = workbench.auxiliary_windows.part_ids().next().unwrap();
            let group = workbench.part_active_group(part).unwrap();
            (workbench.group_window(group).unwrap(), group)
        });
        main.update(cx, |_, window, cx| {
            window.activate_window();
            workbench.update(cx, |workbench, cx| workbench.window_activated(None, cx));
        }).unwrap();
        cx.run_until_parked();
        (main, auxiliary, group)
    }

    #[gpui::test]
    fn a_main_webview_report_uses_its_window_after_an_auxiliary_draw(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let (main, auxiliary, _) = add_auxiliary_menu_window(&workbench, cx);
        let (events, reports) = main.update(cx, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            workbench.update(cx, |workbench, cx| {
                let events = workbench.webview_events(window, cx);
                window.focus(&workbench.editor_focus, cx);
                #[cfg(target_os = "windows")]
                install_focused_menu_page(workbench, window);
                let panel = workbench.webview_panel_mut("h1").unwrap();
                (events, ["did-focus", "did-context-menu"].map(|channel| page_report(panel, channel)))
            })
        }).unwrap();
        let previous = auxiliary.update(cx, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.focused(cx)
        }).unwrap();
        assert_eq!(workbench.update_in(cx, |_, window, _| window.window_handle()), auxiliary);
        for report in reports {
            events.unbounded_send(report).unwrap();
        }
        cx.run_until_parked();
        let focus = workbench.read_with(cx, |workbench, _| {
            assert!(workbench.webview_panels.panels.iter().any(|panel| panel.handle == "h1" && panel.focused));
            let menu = workbench.context_menu.as_ref().expect("the main page opened its context menu");
            assert_eq!(menu.webview_panel.as_ref().unwrap().handle, "h1");
            menu.focus.clone()
        });
        main.update(cx, |_, window, _| assert!(focus.is_focused(window))).unwrap();
        auxiliary.update(cx, |_, window, cx| assert_eq!(window.focused(cx), previous)).unwrap();
    }

    #[gpui::test]
    fn a_retained_webview_menu_requires_its_opening_and_dispatch_windows_to_match(cx: &mut gpui::TestAppContext) {
        for move_panel in [true, false] {
            let (workbench, cx) = menu_window(cx);
            let (main, auxiliary, target) = add_auxiliary_menu_window(&workbench, cx);
            let owner = main.update(cx, |_, window, cx| {
                workbench.update(cx, |workbench, cx| {
                    for id in ["port.item", "editor.action.clipboardPasteAction"] {
                        workbench.commands.register(id, |_, _, _, _| panic!("the menu belongs to another window"));
                    }
                    #[cfg(target_os = "windows")]
                    install_focused_menu_page(workbench, window);
                    let context = if move_panel { json!({}) } else { json!({ "portItem": true, "preventDefaultContextMenuItems": true }) };
                    show_panel_menu(workbench, context, window, cx);
                    workbench.update_webview_panels(window, cx);
                    let owner = workbench.context_menu.as_ref().unwrap().webview_panel.clone().unwrap();
                    assert_eq!(owner.window, main);
                    assert!(workbench.webview_menu_target(&owner, window).unwrap().1);
                    if move_panel {
                        // Transfer the existing tab without focusing it or closing the menu.
                        let (group, index) = workbench.webview_editor_group("h1").unwrap();
                        let editor = workbench.with_group(group, |workbench| workbench.editors.take_editor(index));
                        workbench.with_group(target, |workbench| workbench.insert_moved_editor(editor));
                        workbench.editors_changed(cx);
                    }
                    owner
                })
            }).unwrap();
            let dispatch = if move_panel { main } else { auxiliary };
            dispatch.update(cx, |_, window, cx| {
                workbench.update(cx, |workbench, cx| {
                    let (panel, current) = workbench.webview_menu_target(&owner, window).unwrap();
                    assert!(owner.matches_document(panel) && panel.retain_context_when_hidden);
                    assert_eq!(workbench.webview_panel_window(panel), Some(if move_panel { auxiliary } else { main }));
                    assert!(!current && workbench.context_menu.is_some());
                    workbench.run_context_menu_item(0, if move_panel { 2 } else { 0 }, false, window, cx);
                    assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
                    assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());
                    #[cfg(target_os = "windows")]
                    assert!(!workbench.webview_panel_mut("h1").unwrap().webview.as_ref().unwrap().has_keyboard());
                });
            }).unwrap();
        }
    }

    #[gpui::test]
    fn an_open_webview_menu_cannot_invoke_a_replacement_host(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let context = json!({ "portItem": true, "preventDefaultContextMenuItems": true });
            workbench.answer_host_request("MainThreadCommands", "$registerCommand", &[json!("port.item")], window, cx).unwrap();
            #[cfg(target_os = "windows")]
            let keyboard = install_focused_menu_page(workbench, window);
            show_panel_menu(workbench, context.clone(), window, cx);
            workbench.update_webview_panels(window, cx);
            let owner = workbench.context_menu.as_ref().unwrap().webview_panel.clone().unwrap();
            assert!(workbench.webview_menu_target(&owner, window).unwrap().1);
            workbench.stop_extension_host(cx);
            assert!(!workbench.webview_menu_target(&owner, window).unwrap().1);
            let (sender, replacement) = std::sync::mpsc::channel();
            workbench.host = crate::host_sync::HostSync::new(sender);
            assert_ne!(workbench.extension_host_started(cx), owner.start);
            workbench.answer_host_request("MainThreadCommands", "$registerCommand", &[json!("port.item")], window, cx).unwrap();
            let (panel, current) = workbench.webview_menu_target(&owner, window).unwrap();
            assert!(owner.matches_document(panel) && !current && workbench.context_menu.is_some());
            workbench.run_context_menu_item(0, 0, false, window, cx);
            assert!(workbench.context_menu.is_none() && workbench.webview_panels.menu_callbacks.is_empty());
            assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());
            assert!(!replacement.try_iter().any(|message| message.method == "$executeContributedCommand"));
            #[cfg(target_os = "windows")]
            {
                assert!(!keyboard.get());
                install_focused_menu_page(workbench, window);
            }
            show_panel_menu(workbench, context, window, cx);
            workbench.run_context_menu_item(0, 0, false, window, cx);
            let call = replacement.try_iter().find(|message| message.method == "$executeContributedCommand").unwrap();
            assert_eq!(call.args[0]["id"], "port.item");
        });
    }

    fn move_panel_to_its_own_window(workbench: &gpui::Entity<Workbench>, cx: &mut gpui::VisualTestContext) -> (gpui::AnyWindowHandle, gpui::AnyWindowHandle) {
        let main = workbench.update_in(cx, |workbench, window, cx| {
            let (group, _) = workbench.webview_editor_group("h1").unwrap();
            workbench.activate_group(group);
            drop(workbench.execute_command("workbench.action.moveEditorToNewWindow", Vec::new(), window, cx));
            window.window_handle()
        });
        cx.run_until_parked();
        let auxiliary = workbench.read_with(cx, |workbench, _| {
            let (group, _) = workbench.webview_editor_group("h1").unwrap();
            assert!(workbench.webview_in_editor_window(workbench.webview_panels.panels.iter().find(|panel| panel.handle == "h1").unwrap()));
            workbench.group_window(group).unwrap()
        });
        assert_ne!(main, auxiliary);
        (main, auxiliary)
    }

    #[cfg(windows)]
    fn install_moving_panel(workbench: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>, ready: bool) -> webview::WebviewInstance {
        let (group, _) = workbench.webview_editor_group("h1").unwrap();
        workbench.activate_group(group);
        window.blur(cx);
        let events = workbench.webview_events(window, cx);
        let mut page = Webview::for_event_test("h1", window, events);
        if ready {
            page.did_become_ready();
        } else {
            page.send("message", json!({ "message": "pending before the move" }));
        }
        let instance = page.instance();
        workbench.webview_panel_mut("h1").unwrap().webview = Some(page);
        assert!(workbench.moving_webview(window, cx).is_some());
        instance
    }

    #[cfg(windows)]
    fn paint_panel(owner: gpui::AnyWindowHandle, cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        owner.update(cx, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        }).unwrap();
        cx.run_until_parked();
    }

    #[cfg(windows)]
    #[gpui::test]
    fn a_focused_webview_keeps_the_keyboard_across_both_window_moves(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let (source, page) = workbench.update_in(cx, |workbench, window, cx| {
            workbench.watch_window_focus(window, cx);
            let page = install_moving_panel(workbench, window, cx, true);
            (workbench.editors.id, page)
        });
        let (main, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
        paint_panel(auxiliary, cx);
        auxiliary.update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                assert_eq!(page.window(), Some(auxiliary));
                assert!(window.focused(cx).is_none());
                assert!(workbench.moving_webview(window, cx).is_some_and(|owner| owner.matches(&page)));
                workbench.move_active_editor_to(source, window, cx);
            });
        }).unwrap();
        paint_panel(main, cx);
        assert!(!cx.windows().contains(&auxiliary));
        main.update(cx, |_, window, cx| {
            let workbench = workbench.read(cx);
            assert_eq!(page.window(), Some(main));
            assert!(window.focused(cx).is_none());
            assert!(workbench.moving_webview(window, cx).is_some_and(|owner| owner.matches(&page)));
            assert!(workbench.webview_panels.window_focus.is_none());
        }).unwrap();
    }

    #[cfg(windows)]
    #[gpui::test]
    fn an_existing_editor_window_can_decline_a_webview_handoff_before_attachment(cx: &mut gpui::TestAppContext) {
        for preserve in [true, false] {
            let (workbench, cx) = menu_window(cx);
            let (main, auxiliary, group) = add_auxiliary_menu_window(&workbench, cx);
            let page = main.update(cx, |_, window, cx| {
                workbench.update(cx, |workbench, cx| {
                    let page = install_moving_panel(workbench, window, cx, true);
                    workbench.move_active_editor_to(group, window, cx);
                    assert!(workbench.webview_panels.window_focus.is_some());
                    if preserve {
                        workbench.reveal_webview_panel("h1", &json!({ "preserveFocus": true }), window, cx);
                    } else {
                        // The same editor handle was already focused. Only the generation changed.
                        auxiliary.update(cx, |_, window, cx| window.focus(&workbench.editor_focus, cx)).unwrap();
                    }
                    page
                })
            }).unwrap();
            auxiliary.update(cx, |_, window, _| window.activate_window()).unwrap();
            paint_panel(auxiliary, cx);
            auxiliary.update(cx, |_, window, cx| {
                let workbench = workbench.read(cx);
                assert_eq!(page.window(), Some(auxiliary));
                assert!(workbench.editor_focus.is_focused(window));
                assert!(workbench.notification_keyboard_owner(window, cx).is_none());
                assert!(workbench.webview_panels.window_focus.is_none());
            }).unwrap();
        }
    }

    #[cfg(windows)]
    #[gpui::test]
    fn moving_the_last_unready_webview_preserves_messages_and_respects_newer_focus(cx: &mut gpui::TestAppContext) {
        return_unready_webview(cx, false);
    }

    #[cfg(windows)]
    #[gpui::test]
    fn hiding_the_destination_cancels_a_webview_handoff_before_ready(cx: &mut gpui::TestAppContext) {
        return_unready_webview(cx, true);
    }

    #[cfg(windows)]
    fn return_unready_webview(cx: &mut gpui::TestAppContext, hide: bool) {
        let (workbench, cx) = menu_window(cx);
        let source = workbench.update_in(cx, |workbench, window, cx| {
            workbench.watch_window_focus(window, cx);
            workbench.webview_editor_group("h1").unwrap().0
        });
        let (main, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
        auxiliary.update(cx, |_, window, _| window.activate_window()).unwrap();
        cx.run_until_parked();
        let page = auxiliary.update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                let page = install_moving_panel(workbench, window, cx, false);
                let at_close = page.clone();
                cx.on_window_closed(move |_, closed| {
                    if closed == auxiliary.window_id() {
                        assert_eq!(at_close.window(), Some(main), "the child must leave before the source HWND dies");
                    }
                }).detach();
                workbench.move_active_editor_to(source, window, cx);
                page
            })
        }).unwrap();
        cx.run_until_parked();
        assert!(!cx.windows().contains(&auxiliary));
        assert_eq!(page.window(), Some(main), "transfer before the destination paints");
        assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.window_focus.is_some()));
        if hide {
            cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
            cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
            cx.run_until_parked();
            assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.window_focus.is_none()));
        }
        main.update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                if !hide {
                    window.focus(&workbench.editor_focus, cx);
                }
                let live = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
                assert!(page.matches(&live.instance()));
                let queue = live.queued_scripts_for_test();
                assert_eq!(queue.len(), 1);
                assert!(queue[0].contains("pending before the move"));
                live.receive_for_test(r#"{"channel":"webview-ready"}"#);
            });
        }).unwrap();
        paint_panel(main, cx);
        main.update(cx, |_, window, cx| {
            let workbench = workbench.read(cx);
            if !hide {
                assert!(workbench.editor_focus.is_focused(window));
            }
            let live = workbench.webview_panels.panels.iter().find(|panel| panel.handle == "h1").unwrap().webview.as_ref().unwrap();
            assert!(live.is_ready());
            assert!(!live.has_keyboard());
            assert!(workbench.webview_panels.window_focus.is_none());
        }).unwrap();
    }

    #[gpui::test]
    fn a_modal_in_the_main_window_does_not_cover_an_auxiliary_panel_menu(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let (main, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
        main.update(cx, |_, window, cx| {
            window.activate_window();
            workbench.update(cx, |workbench, cx| {
                workbench.window_activated(None, cx);
                workbench.open_keybindings_editor(None, window, cx);
                assert!(workbench.modal_group_open());
                workbench.update_webview_panels(window, cx);
                let panel = workbench.webview_panels.panels.iter().find(|panel| panel.handle == "h1").unwrap();
                assert_eq!(workbench.webview_panel_window(panel), Some(auxiliary));
                assert!(!panel.covered);
            });
        }).unwrap();
        auxiliary.update(cx, |_, window, cx| {
            window.activate_window();
            workbench.update(cx, |workbench, cx| {
                assert!(workbench.modal_group_open());
                show_panel_menu(workbench, json!({}), window, cx);
                let owner = workbench.context_menu.as_ref().unwrap().webview_panel.as_ref().unwrap();
                assert_eq!(owner.window, auxiliary);
                assert!(workbench.webview_menu_target(owner, window).unwrap().1);
            });
        }).unwrap();
    }

    /// webview.contribution.ts `overrideCommandForWebview` uses the focused page in the invoking window.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn an_auxiliary_panel_receives_forwarded_copy_with_or_without_a_main_modal(cx: &mut gpui::TestAppContext) {
        for modal in [false, true] {
            let (sender, host) = std::sync::mpsc::channel();
            let (workbench, cx) = menu_window_with_host(cx, crate::host_sync::HostSync::new(sender));
            let _events = workbench.update_in(cx, register_menu_callback);
            let (main, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
            main.update(cx, |_, window, cx| {
                window.activate_window();
                workbench.update(cx, |workbench, cx| {
                    workbench.window_activated(None, cx);
                    if modal {
                        workbench.open_keybindings_editor(None, window, cx);
                    }
                    assert_eq!(workbench.keybindings_editor.open, modal);
                    workbench.update_webview_panels(window, cx);
                });
            }).unwrap();
            auxiliary.update(cx, |_, window, _| window.activate_window()).unwrap();
            cx.run_until_parked();
            auxiliary.update(cx, |_, window, cx| {
                workbench.update(cx, |workbench, cx| {
                    assert_eq!(workbench.modal_group_open(), modal);
                    window.focus(&workbench.editor_focus, cx);
                    let keyboard = install_focused_menu_page(workbench, window);
                    let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
                    assert!(page.queued_scripts_for_test().is_empty());
                    page.view().test_window.set(Some(auxiliary));
                    show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                    workbench.update_webview_panels(window, cx);
                    assert!(!workbench.webview_panel_mut("h1").unwrap().covered, "main-window modal = {modal}");
                    assert!(workbench.context_menu.as_ref().unwrap().focus.is_focused(window));
                    assert!(!keyboard.get(), "the context menu owns the keyboard while it is open");
                    workbench.run_context_menu_item(0, 0, false, window, cx);
                    assert!(keyboard.get(), "dismissal must restore the auxiliary page, main-window modal = {modal}");
                    assert!(window.focused(cx).is_none());
                    let call = host.try_iter().find(|call| call.method == "$executeContributedCommand").unwrap();
                    let key = call.args[0]["webviewMenu"].as_str().unwrap();
                    let args = [json!("editor.action.clipboardCopyAction"), json!([call.args[1]]), json!(true), json!(key)];
                    workbench.answer_host_request("MainThreadCommands", "$executeCommand", &args, window, cx).unwrap();
                    let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
                    let copies = page.queued_scripts_for_test().iter().filter(|script| script.contains(r#""execCommand", "copy""#)).count();
                    assert_eq!(copies, 1, "main-window modal = {modal}");
                    workbench.end_webview_menu_callback(key);
                });
            }).unwrap();
        }
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn a_main_redraw_cannot_consume_an_auxiliary_webview_click(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let (main, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
        let keyboard = Rc::new(Cell::new(false));
        let got_focus = Rc::new(Cell::new(None));
        for refocus in [false, true] {
            // Run one event turn. Between separate top-level updates GPUI can legitimately
            // redraw the auxiliary window, which consumes its own GotFocus in claim_webviews.
            auxiliary.update(cx, |_, window, cx| {
                let report = workbench.update(cx, |workbench, cx| {
                    window.focus(&workbench.editor_focus, cx);
                    let panel = workbench.webview_panel_mut("h1").unwrap();
                    let page = Webview::for_focus_test("h1", got_focus.clone(), keyboard.clone());
                    page.view().test_window.set(Some(auxiliary));
                    assert!(page.view().belongs_to(window));
                    panel.webview = Some(page);
                    keyboard.set(true);
                    got_focus.set(Some(window.focus_request_generation()));
                    page_report(panel, "did-focus")
                });
                let generation = window.focus_request_generation();
                main.update(cx, |_, main_window, cx| {
                    workbench.update(cx, |workbench, cx| {
                        main_window.focus(&workbench.editor_focus, cx);
                        workbench.update_webview_panels(main_window, cx);
                        let panel = workbench.webview_panel_mut("h1").unwrap();
                        assert!(!panel.covered);
                        assert!(!panel.webview.as_ref().unwrap().view().belongs_to(main_window));
                        assert!(workbench.editor_focus.is_focused(main_window));
                        assert!(keyboard.get());
                        assert_eq!(got_focus.get(), Some(generation));
                    });
                }).unwrap();
                workbench.update(cx, |workbench, cx| {
                    if refocus {
                        window.focus(&workbench.editor_focus, cx);
                    }
                    workbench.handle_webview_event(report, window, cx);
                    assert_eq!(keyboard.get(), !refocus);
                    assert_eq!(workbench.editor_focus.is_focused(window), refocus);
                });
            }).unwrap();
        }
    }

    #[gpui::test]
    fn a_webview_menu_in_an_auxiliary_window_uses_its_own_grid(cx: &mut gpui::TestAppContext) {
        use super::super::layout::Part;
        let (workbench, cx) = menu_window(cx);
        let (_, auxiliary) = move_panel_to_its_own_window(&workbench, cx);
        auxiliary.update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                let (group, _) = workbench.webview_editor_group("h1").unwrap();
                workbench.activate_group(group);
                let other = workbench.add_group_beside(workbench.side_by_side_direction());
                workbench.activate_group(other);
                show_panel_menu(workbench, json!({}), window, cx);
                workbench.set_part_hidden(Part::Editor, true, cx);
                workbench.run_context_menu_item(0, 2, false, window, cx);
                assert_eq!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu"), Some("editor.action.clipboardPasteAction"));

                workbench.commands.register("port.item", |_, _, _, _| panic!("hidden in the auxiliary grid"));
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                drop(workbench.execute_command("workbench.action.toggleMaximizeEditorGroup", Vec::new(), window, cx));
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert!(workbench.context_menu.is_none());
                assert_eq!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu"), Some("editor.action.clipboardPasteAction"));
            });
        }).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_webview_element_gets_focus_back_only_while_its_tab_is_shown(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            // TestWindow has no WKWebView. Give its stand-in the element's focus destination.
            let element = cx.focus_handle();
            for hidden in [false, true] {
                window.focus(&element, cx);
                show_panel_menu(workbench, json!({}), window, cx);
                let menu = workbench.context_menu.as_mut().unwrap();
                menu.webview_to_return.clone_from(&menu.webview_panel);
                if hidden {
                    workbench.reveal_webview_panel("h2", &json!({ "preserveFocus": true }), window, cx);
                }
                workbench.hide_context_menu(window, cx);
                assert_eq!(element.is_focused(window), !hidden);
            }
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_refocusing_the_same_editor_supersedes_a_native_click(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let got_focus = Rc::new(Cell::new(None));
            let keyboard = Rc::new(Cell::new(false));
            workbench.webview_panel_mut("h1").unwrap().webview = Some(Webview::for_focus_test("h1", got_focus.clone(), keyboard.clone()));
            let generation = window.focus_request_generation_reader();
            for report in [Some("did-focus"), Some("did-context-menu"), None] {
                window.focus(&workbench.editor_focus, cx);
                keyboard.set(true);
                got_focus.set(Some(generation()));
                let queued = report.map(|channel| page_report(workbench.webview_panel_mut("h1").unwrap(), channel));
                window.focus(&workbench.editor_focus, cx);
                assert_ne!(got_focus.get(), Some(generation()), "the handle stayed focused but GPUI requested it again");
                if let Some(event) = queued {
                    workbench.handle_webview_event(event, window, cx);
                }
                assert!(workbench.editor_focus.is_focused(window), "{report:?} must not blur the editor");
                assert!(workbench.context_menu.is_none() && !workbench.webview_panel_mut("h1").unwrap().focused);
                workbench.update_webview_panels(window, cx);
                assert!(workbench.editor_focus.is_focused(window) && !keyboard.get());
                assert_eq!(got_focus.get(), None);
            }
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_reports_require_the_current_host_and_keyboard_before_and_after_render(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let keyboard = Rc::new(Cell::new(false));
        workbench.update_in(cx, |workbench, window, cx| {
            let panel = workbench.webview_panel_mut("h1").unwrap();
            panel.webview = Some(Webview::for_focus_test("h1", Default::default(), Default::default()));
            let old = ["did-focus", "did-context-menu"].map(|channel| page_report(panel, channel));
            let got_focus = Rc::new(Cell::new(Some(window.focus_request_generation())));
            panel.webview = Some(Webview::for_focus_test("h1", got_focus.clone(), keyboard.clone()));
            let current = ["did-focus", "did-context-menu"].map(|channel| page_report(panel, channel));
            for (owns_keyboard, events) in [(true, old), (false, current)] {
                keyboard.set(owns_keyboard);
                for event in events {
                    workbench.handle_webview_event(event, window, cx);
                    assert!(workbench.context_menu.is_none() && !workbench.webview_panel_mut("h1").unwrap().focused);
                    assert!(workbench.editor_focus.is_focused(window));
                }
            }
            keyboard.set(true);
            let event = page_report(workbench.webview_panel_mut("h1").unwrap(), "did-focus");
            workbench.update_webview_panels(window, cx);
            assert!(window.focused(cx).is_none() && got_focus.get().is_none());
            workbench.handle_webview_event(event, window, cx);
            assert!(workbench.webview_panel_mut("h1").unwrap().focused);
            show_panel_menu(workbench, json!({}), window, cx);
            assert!(workbench.context_menu.as_ref().unwrap().focus_to_return.is_none());
        });
        cx.update(|window, cx| drop(window.draw(cx)));
        workbench.update_in(cx, |workbench, window, cx| {
            assert!(!keyboard.get(), "the menu takes the keyboard until dismissal");
            workbench.hide_context_menu(window, cx);
            assert!(keyboard.get() && window.focused(cx).is_none(), "dismissal restores the original native owner");
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn a_recreated_page_rejects_a_paste_callback_from_the_previous_menu(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let callbacks = Rc::new(std::cell::RefCell::new(Vec::new()));
        workbench.update_in(cx, |workbench, window, cx| {
            let invoked = callbacks.clone();
            workbench.commands.register("port.item", move |workbench, _, window, _| {
                invoked.borrow_mut().push(workbench.begin_webview_menu_callback(window).unwrap());
                Outcome::done()
            });
            for _ in 0..2 {
                window.focus(&workbench.editor_focus, cx);
                let keyboard = install_focused_menu_page(workbench, window);
                assert!(workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap().queued_scripts_for_test().is_empty());
                show_panel_menu(workbench, json!({ "portItem": true, "preventDefaultContextMenuItems": true }), window, cx);
                workbench.update_webview_panels(window, cx);
                workbench.run_context_menu_item(0, 0, false, window, cx);
                assert!(keyboard.get() && workbench.context_menu.is_none());
            }
            let keys = callbacks.borrow();
            assert_eq!(keys.len(), 2);
            for (index, key) in keys.iter().enumerate() {
                let args = vec![json!({ "webview": "preview" })];
                drop(workbench.forward_webview_menu_edit(key, "editor.action.clipboardPasteAction", args, window, cx));
                let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
                let pastes = page.queued_scripts_for_test().iter().filter(|script| script.contains(r#""execCommand", "paste""#)).count();
                assert_eq!(pastes, index, "only the second callback belongs to this page");
                workbench.end_webview_menu_callback(key);
            }
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_menu_cannot_dispatch_or_return_focus_to_a_stale_page(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.commands.register("editor.action.clipboardPasteAction", |_, _, _, _| panic!("stale Paste was dispatched"));
            for change in ["refreshed", "replaced", "released", "hidden"] {
                window.focus(&workbench.editor_focus, cx);
                let keyboard = Rc::new(Cell::new(true));
                let got_focus = Rc::new(Cell::new(Some(window.focus_request_generation())));
                workbench.webview_panel_mut("h1").unwrap().webview = Some(Webview::for_focus_test("h1", got_focus, keyboard.clone()));
                show_panel_menu(workbench, json!({}), window, cx);
                assert!(workbench.context_menu.as_ref().unwrap().focus_to_return.is_none(), "a current right click precedes the focus poll");
                workbench.update_webview_panels(window, cx);
                assert!(!keyboard.get());
                let panel = workbench.webview_panel_mut("h1").unwrap();
                match change {
                    "refreshed" => panel.update_content(),
                    "replaced" => panel.webview = Some(Webview::for_focus_test("h1", Default::default(), keyboard.clone())),
                    "released" => panel.webview = None,
                    "hidden" => workbench.reveal_webview_panel("h2", &json!({ "preserveFocus": true }), window, cx),
                    _ => unreachable!(),
                }
                workbench.run_context_menu_item(0, 2, false, window, cx);
                assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
                assert!(!keyboard.get(), "{change} page must not receive the keyboard");
                assert!(workbench.workspace_storage.lock().unwrap().get("test.webviewMenu").is_none());
            }
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_keeps_keyboard_through_render_before_did_focus(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let got_focus = Rc::new(Cell::new(None));
        let keyboard = Rc::new(Cell::new(false));
        workbench.update_in(cx, |workbench, window, cx| {
            let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
            drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": 0, "preserveFocus": true })], window, cx));
            window.focus(&workbench.editor_focus, cx);
            assert!(workbench.editor_focus.is_focused(window));
            workbench.webview_panel_mut("h1").unwrap().webview = Some(Webview::for_focus_test("h1", got_focus.clone(), keyboard.clone()));
            keyboard.set(true);
            got_focus.set(Some(window.focus_request_generation()));
            cx.notify();
        });
        cx.update(|window, cx| {
            drop(window.draw(cx));
            assert!(window.focused(cx).is_none());
            assert!(keyboard.get(), "the render must not release WebView2's keyboard");
            assert_eq!(got_focus.get(), None);
        });

        workbench.update_in(cx, |workbench, window, cx| {
            window.focus(&workbench.editor_focus, cx);
            cx.notify();
        });
        cx.update(|window, cx| {
            drop(window.draw(cx));
            assert!(workbench.read(cx).editor_focus.is_focused(window));
            assert!(!keyboard.get(), "refocusing the editor releases WebView2's keyboard");
        });
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_pending_got_focus_yields_to_newer_editor_focus(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let got_focus = Rc::new(Cell::new(None));
        let keyboard = Rc::new(Cell::new(false));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.open_untitled(None, window, cx);
            let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
            drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!("h1"), json!("preview"), init, json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true })], window, cx));
            workbench.webview_panel_mut("h1").unwrap().webview = Some(Webview::for_focus_test("h1", got_focus.clone(), keyboard.clone()));
            window.blur(cx);
            let focus_request_generation = window.focus_request_generation_reader();
            keyboard.set(true);
            got_focus.set(Some(focus_request_generation()));
            window.focus(&workbench.editor_focus, cx);
            assert!(workbench.editor_focus.is_focused(window));
            assert!(keyboard.get(), "the programmatic focus request leaves Win32 focus in WebView2 until render");
            cx.notify();
        });
        cx.update(|window, cx| {
            drop(window.draw(cx));
            let workbench = workbench.read(cx);
            let panel = workbench.webview_panels.panels.iter().find(|panel| panel.handle == "h1").unwrap();
            assert!(panel.webview.is_some() && !panel.covered, "the webview remains visible beside the text editor");
            assert!(workbench.editor_focus.is_focused(window));
            assert!(!keyboard.get(), "the render releases WebView2's keyboard");
            assert_eq!(got_focus.get(), None);
        });
    }

    /// webviewElement.ts `did-context-menu`: `MenuId.WebviewContext` in the press's `data-vscode-context` keys and
    /// `webviewId`, its commands given that context and `webview`; Cut, Copy and Paste unless
    /// `preventDefaultContextMenuItems` (webview.contribution.ts).
    #[gpui::test]
    fn a_webview_right_click_shows_the_webview_context_menu(cx: &mut gpui::TestAppContext) {
        use crate::menus::{Entry, MenuAction, MenuId, MenuItem};
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": {} });
        workbench.update_in(cx, |workbench, window, cx| {
            for handle in ["h2", "h1"] {
                drop(workbench.handle_webview_request("$createWebviewPanel", &[json!({ "id": "ext" }), json!(handle), json!("preview"), init.clone(), json!({ "viewColumn": 0 })], window, cx));
            }
            let entry = Entry::Command { id: "port.item".into(), precondition: None, toggled: None, alt: None };
            let when = crate::contextkey::Expr::deserialize("webviewId == 'preview' && portItem");
            workbench.menus.push(MenuItem { menu: MenuId::WebviewContext, entry, title: "Port Item".into(), group: "navigation".into(), order: 0., when });
        });
        workbench.update_in(cx, |workbench, window, cx| {
            // The old iframe posted this event before $setHtml replaced its document on the same host.
            let generation = workbench.webview_panel_mut("h1").unwrap().document_generation;
            let data = json!({ "documentGeneration": generation.to_string(), "context": {} });
            let queued = WebviewEvent { page_source: None, id: "h1".into(), channel: "did-context-menu".into(), data, read: None };
            drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!("<p>Replacement</p>")], window, cx));
            workbench.handle_webview_event(queued, window, cx);
            assert!(workbench.context_menu.is_none() && workbench.webview_panels.context_menu_panel.is_none());
        });
        let right_click = |context: Value, cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                let generation = workbench.webview_panel_mut("h1").unwrap().document_generation;
                let data = json!({ "clientX": 10, "clientY": 20, "context": context, "documentGeneration": generation.to_string() });
                workbench.handle_webview_event(WebviewEvent { page_source: None, id: "h1".into(), channel: "did-context-menu".into(), data, read: None }, window, cx);
                #[cfg(target_os = "windows")]
                {
                    workbench.update_webview_panels(window, cx);
                    assert!(!workbench.webview_panel_mut("h1").unwrap().covered);
                }
                let menu = workbench.context_menu.as_ref().expect("the webview context menu shows");
                let titles: Vec<String> = menu.levels[0].actions.iter().filter_map(|action| match action { MenuAction::Command { title, .. } => Some(title.clone()), _ => None }).collect();
                (titles, menu.args.clone())
            })
        };
        #[cfg(target_os = "windows")]
        workbench.update_in(cx, |workbench, window, cx| {
            window.focus(&workbench.editor_focus, cx);
            normalize_webview_menu_focus(true, window, cx);
        });
        assert_eq!(right_click(json!({}), cx).0, ["Cut", "Copy", "Paste"]);
        #[cfg(target_os = "windows")]
        workbench.update_in(cx, |workbench, window, _| {
            // Dismissal returns the keyboard only to the document that opened the menu.
            let menu = workbench.context_menu.as_ref().unwrap();
            let owner = menu.webview_panel.clone().or_else(|| menu.webview_to_return.clone()).unwrap();
            assert!(workbench.webview_menu_target(&owner, window).unwrap().1, "an ordinary dismissal keeps its focus return");
            workbench.webview_panel_mut("h1").unwrap().update_content();
            let (panel, current) = workbench.webview_menu_target(&owner, window).expect("a refresh still needs host cleanup");
            assert_eq!(panel.handle, "h1");
            assert!(!current, "the replacement document must not take focus");
        });
        #[cfg(target_os = "windows")]
        workbench.update_in(cx, |workbench, window, cx| {
            let menu = workbench.context_menu.as_ref().unwrap();
            assert!(menu.focus_to_return.is_none());
            let actions = menu.levels[0].actions.clone();
            let context = workbench.key_context(window);
            workbench.show_context_menu_actions(actions, &context, Bounds::default(), vec![], window, cx);
            let replacement = workbench.context_menu.as_ref().unwrap();
            assert!(replacement.focus_to_return.is_none());
            assert!(replacement.webview_panel.is_none());
            assert_eq!(replacement.webview_to_return.as_ref().unwrap().handle, "h1");
            workbench.hide_context_menu(window, cx);
            assert!(window.focused(cx).is_none());
        });
        let (titles, args) = right_click(json!({ "portItem": true, "preventDefaultContextMenuItems": true }), cx);
        assert_eq!(titles, ["Port Item"]);
        assert_eq!(args, [json!({ "portItem": true, "preventDefaultContextMenuItems": true, "webview": "preview" })]);
        workbench.update_in(cx, |workbench, window, cx| {
            // A second panel with no applicable actions cannot steal the first menu's focus or command target.
            let data = json!({ "context": { "preventDefaultContextMenuItems": true } });
            workbench.handle_webview_event(WebviewEvent { page_source: None, id: "h2".into(), channel: "did-context-menu".into(), data, read: None }, window, cx);
            assert_eq!(workbench.context_menu.as_ref().unwrap().webview_panel.as_ref().unwrap().handle, "h1");
            assert!(workbench.webview_panels.context_menu_panel.is_none(), "only a running action has a command target");
            workbench.handle_webview_event(WebviewEvent { page_source: None, id: "h1".into(), channel: "did-focus".into(), data: Value::Null, read: None }, window, cx);
            assert!(workbench.context_menu.is_some() && window.focused(cx).is_some(), "the right click's late did-focus leaves the focus in the menu");
            // Its own menu must receive a press even beside the webview. WebView2 disables
            // the child window for input while other native views hide under the menu.
            workbench.context_menu.as_mut().unwrap().levels[0].origin = gpui::point(gpui::px(-1000.), gpui::px(0.));
            workbench.update_webview_panels(window, cx);
            assert_eq!(workbench.webview_panel_mut("h1").unwrap().covered, cfg!(target_os = "macos"));
            #[cfg(target_os = "windows")]
            {
                assert!(workbench.context_menu_key(&gpui::Keystroke::parse("escape").unwrap(), window, cx));
                workbench.update_webview_panels(window, cx);
                assert!(workbench.context_menu.is_none() && !workbench.webview_panel_mut("h1").unwrap().covered);
            }
        });
        #[cfg(target_os = "windows")]
        {
            right_click(json!({}), cx);
            workbench.update_in(cx, |workbench, window, cx| {
                assert!(workbench.menubar_mnemonic_key(&Keystroke::parse("alt-f").unwrap(), window, cx));
                let menu = workbench.context_menu.as_ref().unwrap();
                assert!(menu.menubar && menu.webview_panel.is_none());
                workbench.hide_context_menu(window, cx);
            });
        }
        // Another menu later: a press in the webview it leaves visible takes the focus from it, which closes it.
        workbench.update_in(cx, |workbench, window, cx| {
            window.activate_window();
            workbench.hide_context_menu(window, cx);
            workbench.show_context_menu(MenuId::WebviewContext, &Default::default(), Bounds::default(), Vec::new(), window, cx);
        });
        cx.run_until_parked();
        assert!(workbench.read_with(cx, |workbench, _| workbench.context_menu.is_some() && workbench.webview_panels.context_menu_panel.is_none()));
        workbench.update_in(cx, |workbench, window, cx| workbench.handle_webview_event(WebviewEvent { page_source: None, id: "h1".into(), channel: "did-focus".into(), data: Value::Null, read: None }, window, cx));
        cx.run_until_parked();
        assert!(workbench.read_with(cx, |workbench, _| workbench.context_menu.is_none()), "the menu closes");
    }

    #[gpui::test]
    fn parent_moves_reach_each_native_view_without_a_panel_registration(cx: &mut gpui::TestAppContext) {
        let (_workbench, cx) = page_focus_window(cx);
        let register = |cx: &mut gpui::VisualTestContext| {
            let count = Rc::new(Cell::new(0));
            let moved = count.clone();
            let subscription = cx.update(|window, cx| observe_webview_parent(window, cx, move || moved.set(moved.get() + 1)).unwrap());
            (count, subscription)
        };
        let (readme, readme_registration) = register(cx);
        let (welcome, _welcome_registration) = register(cx);
        // GPUI calls bounds_changed for both on_moved and on_resize.
        cx.update(|window, cx| window.bounds_changed(cx));
        assert_eq!((readme.get(), welcome.get()), (1, 1));
        drop(readme_registration);
        cx.update(|window, cx| window.bounds_changed(cx));
        assert_eq!((readme.get(), welcome.get()), (1, 2));
    }

    fn page_focus_window(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.update(|window, cx| {
            window.activate_window();
            drop(window.draw(cx));
        });
        cx.run_until_parked();
        (workbench, cx)
    }

    fn add_chat_panel(workbench: &mut Workbench, handle: &str, window: &mut Window, cx: &mut Context<Workbench>) {
        let init = json!({ "title": "Chat", "panelOptions": { "retainContextWhenHidden": true }, "webviewOptions": {} });
        workbench.create_webview_panel(&[json!({ "id": "ext" }), json!(handle), json!("chat"), init, json!({ "preserveFocus": true })], window, cx);
    }

    fn add_chat_view(workbench: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>) {
        let view = json!({ "type": "webview", "id": "test.chat", "name": "Chat" });
        let extension = exthost::scan::ScannedExtension { id: "test.views".into(), location: "/ext".into(), description: json!({ "contributes": { "views": { "scm": [view] } } }).into() };
        workbench.set_tree_views(std::slice::from_ref(&extension), cx);
        workbench.extensions = vec![extension];
        workbench.layout_container_panes(600., cx);
        drop(workbench.handle_webview_views_request("$registerWebviewViewProvider", &[json!({ "id": "test.views" }), json!("test.chat"), json!({ "retainContextWhenHidden": true })], window, cx));
        workbench.open_webview_view("test.chat", true, window, cx);
        workbench.update_webview_views(cx);
    }

    fn may_take(workbench: &Workbench, handle: &str, window: &Window) -> bool {
        let panel = workbench.webview_panels.panels.iter().find(|panel| panel.handle == handle).unwrap();
        workbench.page_may_take_focus(panel, window).is_some()
    }

    fn queue_page_focus(workbench: &mut Workbench, handle: &str, window: &Window, cx: &mut Context<Workbench>) -> (u64, FocusHandle) {
        let panel = workbench.webview_panel_mut(handle).unwrap();
        let (page, focus) = panel.test_element.get_or_insert_with(|| (webview::PageFocus::new(window.focus_request_generation_reader()), cx.focus_handle()));
        (page.queue_for_test(), focus.clone())
    }

    #[gpui::test]
    fn notifications_return_from_a_contributed_view_to_the_active_editor_group(cx: &mut gpui::TestAppContext) {
        for target in ["empty", "text", "webview"] {
            let (workbench, cx) = page_focus_window(cx);
            workbench.update(cx, |workbench, cx| {
                workbench.notify_warning("Message");
                cx.notify();
            });
            cx.run_until_parked();
            workbench.update_in(cx, |workbench, window, cx| {
                if target == "text" {
                    workbench.open_untitled(None, window, cx);
                }
                let expected = if target == "webview" {
                    add_chat_panel(workbench, "editor", window, cx);
                    queue_page_focus(workbench, "editor", window, cx).1
                } else {
                    workbench.editor_focus.clone()
                };
                let group = workbench.editors.id;
                add_chat_view(workbench, window, cx);
                let view = "webview-view-1";
                assert_eq!(workbench.webview_panel_mut(view).unwrap().scheme, WEBVIEW_VIEW_SCHEME);
                for (show, hide) in [("notifications.focusToasts", "notifications.hideToasts"), ("notifications.showList", "notifications.hideList")] {
                    let (request, focus) = queue_page_focus(workbench, view, window, cx);
                    workbench.focus_webview_element(view, request, window, cx);
                    assert!(focus.is_focused(window));
                    drop(workbench.execute_command(show, Vec::new(), window, cx));
                    assert!(workbench.notifications.focus.is_focused(window));
                    assert!(!focus.is_focused(window));
                    let state = workbench.notifications.webview_to_return.as_ref();
                    assert_eq!(state.map(|state| state.editor.handle.as_str()), (target == "webview").then_some("editor"));
                    drop(workbench.execute_command(hide, Vec::new(), window, cx));
                    assert!(expected.is_focused(window), "{hide} with {target} active");
                    assert!(!focus.is_focused(window));
                    assert_eq!(workbench.editors.id, group);
                    #[cfg(target_os = "linux")]
                    {
                        let event = page_report(workbench.webview_panel_mut(view).unwrap(), "did-focus");
                        workbench.handle_webview_event(event, window, cx);
                        assert!(!workbench.webview_panel_mut(view).unwrap().focused, "late report after {hide}");
                        assert!(expected.is_focused(window));
                    }
                }
                assert!(workbench.webview_panels.panels.iter().all(|panel| panel.test_selections.borrow().is_empty()));
            });
        }
    }

    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn notifications_release_the_webview2_sidebar_and_focus_the_active_editor(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "editor", window, cx);
            add_chat_view(workbench, window, cx);
            let view = "webview-view-1";
            let sidebar = Rc::new(Cell::new(true));
            let editor = Rc::new(Cell::new(false));
            let click = Rc::new(Cell::new(Some(window.focus_request_generation())));
            workbench.webview_panel_mut(view).unwrap().webview = Some(Webview::for_focus_test(view, click, sidebar.clone()));
            workbench.webview_panel_mut("editor").unwrap().webview = Some(Webview::for_focus_test("editor", Rc::new(Cell::new(None)), editor.clone()));
            drop(workbench.execute_command("notifications.showList", Vec::new(), window, cx));
            assert!(workbench.notifications.focus.is_focused(window));
            assert!(!sidebar.get() && !editor.get());
            drop(workbench.execute_command("notifications.hideList", Vec::new(), window, cx));
            assert!(!sidebar.get() && editor.get());
        });
    }

    #[gpui::test]
    fn notifications_distinguish_the_focused_page_from_the_active_split(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            add_chat_panel(workbench, "other", window, cx);
            workbench.reveal_webview_panel("chat", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            let (chat, _) = workbench.webview_editor_group("chat").unwrap();
            let (other, _) = workbench.webview_editor_group("other").unwrap();
            assert_ne!(chat, other);
            let (_, active_focus) = queue_page_focus(workbench, "other", window, cx);
            let (_, chat_focus) = queue_page_focus(workbench, "chat", window, cx);
            let input = cx.focus_handle();
            window.focus(&input, cx);
            drop(workbench.execute_command("notifications.showList", Vec::new(), window, cx));
            drop(workbench.execute_command("notifications.hideList", Vec::new(), window, cx));
            assert!(active_focus.is_focused(window), "the list was opened from a GPUI input");

            // The native child already has the keyboard but the other group is still active.
            window.focus(&chat_focus, cx);
            assert_eq!(workbench.editors.id, other);
            drop(workbench.execute_command("notifications.showList", Vec::new(), window, cx));
            drop(workbench.execute_command("notifications.hideList", Vec::new(), window, cx));
            assert!(active_focus.is_focused(window));
            assert_eq!(workbench.editors.id, other);
            assert!(workbench.webview_panels.panels.iter().all(|panel| panel.test_selections.borrow().is_empty()));

            // Once the page takes focus through the workbench, that split is the active group.
            let (request, _) = queue_page_focus(workbench, "chat", window, cx);
            workbench.focus_webview_element("chat", request, window, cx);
            assert!(chat_focus.is_focused(window));
            assert_eq!(workbench.editors.id, chat);
            drop(workbench.execute_command("notifications.showList", Vec::new(), window, cx));
            drop(workbench.execute_command("notifications.hideList", Vec::new(), window, cx));
            assert!(chat_focus.is_focused(window));
            assert_eq!(*workbench.webview_panel_mut("chat").unwrap().test_selections.borrow(), [NotificationSelection::Save, NotificationSelection::Restore]);
        });
    }

    #[gpui::test]
    fn notifications_preserve_the_webkit_selection_only_for_the_same_focused_document(cx: &mut gpui::TestAppContext) {
        use super::NotificationSelection::{Restore, Save};
        for change in ["none", "toasts to center", "other input", "document", "moved", "inactive window", "webview menu"] {
            let (workbench, cx) = menu_window(cx);
            if change == "toasts to center" {
                workbench.update(cx, |workbench, cx| {
                    workbench.notify_warning("Message");
                    cx.notify();
                });
                cx.run_until_parked();
            }
            let focus = workbench.update_in(cx, |workbench, window, cx| {
                let (request, focus) = queue_page_focus(workbench, "h1", window, cx);
                workbench.focus_webview_element("h1", request, window, cx);
                assert!(focus.is_focused(window));
                if change == "toasts to center" {
                    drop(workbench.execute_command("notifications.focusToasts", Vec::new(), window, cx));
                    assert!(workbench.notifications.focus.is_focused(window));
                }
                drop(workbench.execute_command("notifications.showList", Vec::new(), window, cx));
                assert!(workbench.notifications.focus.is_focused(window));
                assert_eq!(*workbench.webview_panel_mut("h1").unwrap().test_selections.borrow(), [Save]);
                focus
            });
            if change == "inactive window" {
                cx.deactivate_window();
            }
            workbench.update_in(cx, |workbench, window, cx| {
                let other = cx.focus_handle();
                match change {
                    "other input" => window.focus(&other, cx),
                    "document" => workbench.webview_panel_mut("h1").unwrap().update_content(),
                    "moved" => {
                        // Same document, same window and still active, but in a different split.
                        let before = workbench.editors.id;
                        workbench.reveal_webview_panel("h1", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
                        let (after, _) = workbench.webview_editor_group("h1").unwrap();
                        assert_ne!(before, after);
                        workbench.activate_group(after);
                        assert!(workbench.notifications.focus.is_focused(window));
                    }
                    "webview menu" => {
                        show_panel_menu(workbench, json!({ "portItem": true }), window, cx);
                        workbench.hide_context_menu(window, cx);
                        assert!(workbench.notifications.focus.is_focused(window));
                    }
                    _ => {}
                }
                drop(workbench.execute_command("notifications.hideList", Vec::new(), window, cx));
                let restores = matches!(change, "none" | "toasts to center");
                assert_eq!(other.is_focused(window), change == "other input");
                assert_eq!(focus.is_focused(window), restores || change == "webview menu");
                assert_eq!(window.is_window_active(), change != "inactive window");
                let expected = if restores { &[Save, Restore][..] } else { &[Save][..] };
                assert_eq!(workbench.webview_panel_mut("h1").unwrap().test_selections.borrow().as_slice(), expected, "{change}");
            });
        }
    }

    #[gpui::test]
    fn maximizing_a_group_cancels_only_hidden_webview_requests_before_paint(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            add_chat_panel(workbench, "other", window, cx);
            workbench.reveal_webview_panel("chat", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            let other = workbench.editors.id;
            let (chat, _) = workbench.webview_editor_group("chat").unwrap();
            assert_ne!(other, chat);
            window.focus(&workbench.editor_focus, cx);
            let generation = window.focus_request_generation();
            let (stale, _) = queue_page_focus(workbench, "chat", window, cx);
            let (kept, other_focus) = queue_page_focus(workbench, "other", window, cx);
            let toggle = "workbench.action.toggleMaximizeEditorGroup";
            drop(workbench.execute_command(toggle, Vec::new(), window, cx));
            let grid = workbench.editor_groups.part_grid(workbench.editor_groups.part).unwrap();
            assert!(grid.groups().contains(&chat), "the hidden group still owns its active tab");
            assert_eq!(grid.bounds().into_iter().map(|(id, _)| id).collect::<Vec<_>>(), [other]);
            assert!(!may_take(workbench, "chat", window));
            drop(workbench.execute_command(toggle, Vec::new(), window, cx));
            assert!(may_take(workbench, "chat", window));
            assert_eq!(window.focus_request_generation(), generation);

            workbench.focus_webview_element("chat", stale, window, cx);
            assert!(workbench.editor_focus.is_focused(window));
            assert_eq!(workbench.editors.id, other);
            workbench.focus_webview_element("other", kept, window, cx);
            assert!(other_focus.is_focused(window), "the maximized group's page remained visible");
            let (fresh, focus) = queue_page_focus(workbench, "chat", window, cx);
            workbench.focus_webview_element("chat", fresh, window, cx);
            assert!(focus.is_focused(window));
            assert_eq!(workbench.editors.id, chat);
        });
    }

    #[gpui::test]
    fn maximizing_a_panel_or_side_bar_cancels_webview_focus_in_the_editor_area(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            for toggle in ["workbench.action.toggleMaximizedPanel", "workbench.action.toggleMaximizedAuxiliaryBar"] {
                window.focus(&workbench.editor_focus, cx);
                let generation = window.focus_request_generation();
                let (stale, _) = queue_page_focus(workbench, "chat", window, cx);
                drop(workbench.execute_command(toggle, Vec::new(), window, cx));
                assert!(!may_take(workbench, "chat", window), "{toggle} hides the editor");
                drop(workbench.execute_command(toggle, Vec::new(), window, cx));
                assert!(may_take(workbench, "chat", window), "{toggle} restored the editor");
                assert_eq!(window.focus_request_generation(), generation);
                let (fresh, focus) = queue_page_focus(workbench, "chat", window, cx);
                workbench.focus_webview_element("chat", stale, window, cx);
                assert!(workbench.editor_focus.is_focused(window));
                workbench.focus_webview_element("chat", fresh, window, cx);
                assert!(focus.is_focused(window));
            }
        });
    }

    #[gpui::test]
    fn a_webview_request_yields_to_later_focus_in_another_split(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            add_chat_panel(workbench, "other", window, cx);
            workbench.reveal_webview_panel("chat", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            let other = workbench.editors.id;
            let (chat, _) = workbench.webview_editor_group("chat").unwrap();
            assert_ne!(other, chat);
            assert!(may_take(workbench, "chat", window));
            window.focus(&workbench.editor_focus, cx);
            let (pending, _) = queue_page_focus(workbench, "chat", window, cx);
            window.focus(&workbench.editor_focus, cx);
            workbench.focus_webview_element("chat", pending, window, cx);
            assert!(workbench.editor_focus.is_focused(window), "refocusing the same handle wins");
            assert_eq!(workbench.editors.id, other);

            let (older, _) = queue_page_focus(workbench, "chat", window, cx);
            let next = cx.focus_handle();
            window.focus(&next, cx);
            let (newest, focus) = queue_page_focus(workbench, "chat", window, cx);
            assert_ne!(older, newest, "a later request from the same document gets its own event");
            workbench.focus_webview_element("chat", older, window, cx);
            assert!(next.is_focused(window));
            assert_eq!(workbench.editors.id, other);
            workbench.focus_webview_element("chat", newest, window, cx);
            assert!(focus.is_focused(window), "the earlier event left the new request pending");
            assert_eq!(workbench.editors.id, chat);
        });
    }

    #[gpui::test]
    fn a_webview_request_expires_when_another_panel_closes_its_menu(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            add_chat_panel(workbench, "other", window, cx);
            workbench.reveal_webview_panel("chat", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            let other = workbench.editors.id;
            let menu = || WebviewEvent { page_source: None, id: "other".into(), channel: "did-context-menu".into(), data: json!({ "clientX": 10, "clientY": 20, "context": {} }), read: None };
            window.focus(&workbench.editor_focus, cx);
            let (before, _) = queue_page_focus(workbench, "chat", window, cx);
            workbench.handle_webview_event(menu(), window, cx);
            assert!(workbench.context_menu.is_some());
            workbench.hide_context_menu(window, cx);
            assert!(may_take(workbench, "chat", window), "the menu closed before dispatch");
            workbench.focus_webview_element("chat", before, window, cx);
            assert!(workbench.editor_focus.is_focused(window));
            assert_eq!(workbench.editors.id, other);

            window.blur(cx);
            workbench.handle_webview_event(menu(), window, cx);
            assert!(workbench.context_menu.is_some());
            let (during, _) = queue_page_focus(workbench, "chat", window, cx);
            let generation = window.focus_request_generation();
            workbench.hide_context_menu(window, cx);
            assert_eq!(window.focus_request_generation(), generation, "no prior focus to restore");
            let (after, focus) = queue_page_focus(workbench, "chat", window, cx);
            assert_ne!(during, after);
            workbench.focus_webview_element("chat", during, window, cx);
            assert!(window.focused(cx).is_none());
            assert_eq!(workbench.editors.id, other);
            workbench.focus_webview_element("chat", after, window, cx);
            assert!(focus.is_focused(window), "the page can ask again after dismissal");
        });
    }

    #[gpui::test]
    fn a_plain_context_menu_also_cancels_webview_focus_when_it_only_blurs(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            window.blur(cx);
            workbench.show_context_menu(crate::menus::MenuId::EditorTabsBarContext, &Default::default(), Bounds::default(), Vec::new(), window, cx);
            let menu = workbench.context_menu.as_ref().unwrap();
            assert!(menu.webview_panel.is_none() && menu.focus_to_return.is_none());
            let (during, _) = queue_page_focus(workbench, "chat", window, cx);
            let generation = window.focus_request_generation();
            workbench.hide_context_menu(window, cx);
            assert_eq!(window.focus_request_generation(), generation);
            assert!(may_take(workbench, "chat", window));
            workbench.focus_webview_element("chat", during, window, cx);
            assert!(window.focused(cx).is_none(), "dismissal cancels requests even without a webview owner");
            let (after, focus) = queue_page_focus(workbench, "chat", window, cx);
            workbench.focus_webview_element("chat", after, window, cx);
            assert!(focus.is_focused(window));
        });
    }

    /// As on a click in an inactive split, page focus makes that group's tab the target of Close Editor.
    #[gpui::test]
    fn a_webview_page_taking_focus_activates_its_split_for_close_editor(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "chat", window, cx);
            add_chat_panel(workbench, "other", window, cx);
            workbench.reveal_webview_panel("chat", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            let (other, _) = workbench.webview_editor_group("other").unwrap();
            let (chat, _) = workbench.webview_editor_group("chat").unwrap();
            assert_ne!(other, chat);
            assert_eq!(workbench.editors.id, other);
            window.focus(&workbench.editor_focus, cx);

            let (request, focus) = queue_page_focus(workbench, "chat", window, cx);
            workbench.focus_webview_element("chat", request, window, cx);
            assert!(focus.is_focused(window));
            assert_eq!(workbench.editors.id, chat);
            assert_eq!(workbench.webview_panels.view_states["chat"]["active"], true);

            workbench.handle_webview_event(WebviewEvent { page_source: None, id: "chat".into(), channel: "did-focus".into(), data: Value::Null, read: None }, window, cx);
            assert!(focus.is_focused(window), "the host page's later focus report leaves the element focused");
            drop(workbench.execute_command("workbench.action.closeActiveEditor", Vec::new(), window, cx));
            assert!(workbench.webview_editor_group("chat").is_none());
            assert_eq!(workbench.webview_editor_group("other"), Some((other, 0)));
        });
    }

    /// rscode#2099: the page in a visible split may ask for the keyboard. An intervening overlay keeps its focus
    /// even before a render, when neither placement flag has changed.
    #[gpui::test]
    fn a_page_takes_the_focus_only_while_it_shows(cx: &mut gpui::TestAppContext) {
        use super::super::dialog_view::{CustomDialog, DialogButton};
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let both = |workbench: &Workbench, window: &Window| ["h1", "h2"].map(|handle| may_take(workbench, handle, window));
            add_chat_panel(workbench, "h1", window, cx);
            add_chat_panel(workbench, "h2", window, cx);
            assert_eq!(both(workbench, window), [false, true], "h2's tab covers h1's");
            workbench.reveal_webview_panel("h1", &json!({ "viewColumn": SIDE_GROUP, "preserveFocus": true }), window, cx);
            assert_eq!(both(workbench, window), [true, true], "beside the active editor");
            drop(workbench.execute_command("workbench.action.toggleMaximizeEditorGroup", Vec::new(), window, cx));
            assert_eq!(both(workbench, window), [false, true], "the maximized group hides the split");
            drop(workbench.execute_command("workbench.action.toggleMaximizeEditorGroup", Vec::new(), window, cx));

            let data = json!({ "clientX": 10, "clientY": 20, "context": {} });
            workbench.handle_webview_event(WebviewEvent { page_source: None, id: "h2".into(), channel: "did-context-menu".into(), data, read: None }, window, cx);
            assert_eq!(both(workbench, window), [false, false], "neither the menu's own page nor the other one takes focus");
            workbench.hide_context_menu(window, cx);
            assert_eq!(both(workbench, window), [true, true]);

            let (pending, _) = queue_page_focus(workbench, "h1", window, cx);
            let before = workbench.editors.id;
            let input = crate::quick_input::QuickInput::new(0, crate::quick_input::Kind::QuickPick);
            let id = workbench.quick_inputs.add(input, crate::main_thread_quick_open::Owner::Session(1));
            workbench.show_quick_input(id, window, cx);
            assert_eq!(both(workbench, window), [false, false], "Quick Input keeps the keyboard");
            let picker = window.focused(cx).unwrap();
            workbench.focus_webview_element("h1", pending, window, cx);
            assert!(picker.is_focused(window));
            assert_eq!(workbench.editors.id, before, "a blocked request leaves the active split alone");
            workbench.hide_quick_input_by_id(id, window, cx);

            let dialog = CustomDialog { icon: "warning", message: "Trust?".into(), detail: None, details: Vec::new(), inputs: Vec::new(), checkbox: None, checkbox_checked: false, buttons: vec![DialogButton { label: "OK".into(), detail: None }], cancel: Some(0) };
            let _answer = workbench.show_custom_dialog(dialog, cx);
            assert_eq!(both(workbench, window), [false, false], "the dialog keeps the keyboard");
            workbench.close_custom_dialog(0, cx);
            assert_eq!(both(workbench, window), [true, true]);

            workbench.enter_modal_group(window, cx);
            add_chat_panel(workbench, "modal", window, cx);
            assert_eq!(both(workbench, window), [false, false], "a modal editor covers the grid");
            assert!(may_take(workbench, "modal", window));
        });
    }

    #[gpui::test]
    fn a_webview_page_can_only_take_focus_in_its_active_window(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "main", window, cx);
            add_chat_panel(workbench, "chat", window, cx);
        });
        cx.simulate_visibility_change(gpui::WindowVisibility::Hidden);
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, _| assert!(!may_take(workbench, "chat", window), "the window is occluded"));
        cx.simulate_visibility_change(gpui::WindowVisibility::Visible);
        cx.deactivate_window();
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, _| assert!(!may_take(workbench, "chat", window)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (main, source) = workbench.update_in(cx, |workbench, window, cx| {
            assert!(may_take(workbench, "chat", window));
            let (source, index) = workbench.webview_editor_group("chat").unwrap();
            assert_eq!(workbench.editors.id, source);
            assert_eq!(workbench.editors.active_index(), Some(index));
            drop(workbench.execute_command("workbench.action.moveEditorToNewWindow", vec![json!({ "groupId": source, "editorIndex": index })], window, cx));
            (window.window_handle(), source)
        });
        cx.run_until_parked();
        let windows = cx.windows();
        assert_eq!(windows.len(), 2);
        let target = windows.into_iter().find(|handle| *handle != main).unwrap();
        target.update(cx, |_, window, _| window.activate_window()).unwrap();
        cx.run_until_parked();
        // update_in follows the last window to draw the shared workbench. Address both windows explicitly.
        main.update(cx, |_, window, cx| {
            let workbench = workbench.read(cx);
            assert!(!window.is_window_active());
            assert_eq!(workbench.group_window(source), Some(main));
            assert_eq!(workbench.webview_editor_group("main"), Some((source, 0)));
            assert!(!may_take(workbench, "chat", window), "the event reader's window");
            assert!(!may_take(workbench, "main", window), "the visible page in an inactive window");
        }).unwrap();
        target.update(cx, |_, window, cx| {
            let workbench = workbench.read(cx);
            assert!(window.is_window_active());
            let part = workbench.auxiliary_part_of_window(window).unwrap();
            assert_eq!(workbench.auxiliary_windows.active(), Some(part));
            let group = workbench.editors.id;
            assert_ne!(group, source);
            assert_eq!(workbench.part_of_group(group), Some(part));
            assert_eq!(workbench.group_window(group), Some(target));
            assert_eq!(workbench.webview_editor_group("chat"), Some((group, 0)));
            assert!(may_take(workbench, "chat", window), "the element's window");
            assert!(!may_take(workbench, "main", window), "a different window's page");
        }).unwrap();
    }

    /// The chat view can take focus from the editor on a mention, but loses that right as soon as its pane hides,
    /// even before update_webview_views has notified the extension host.
    #[gpui::test]
    fn a_webview_page_in_the_side_bar_follows_its_pane_visibility(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = page_focus_window(cx);
        workbench.update_in(cx, |workbench, window, cx| {
            add_chat_panel(workbench, "other", window, cx);
            add_chat_panel(workbench, "editor", window, cx);
            workbench.reveal_webview_panel("editor", &json!({ "viewColumn": SIDE_GROUP }), window, cx);
            add_chat_view(workbench, window, cx);
            window.focus(&workbench.editor_focus, cx);
            let group = workbench.editors.id;
            assert_ne!(workbench.webview_editor_group("other").unwrap().0, group);
            let handle = "webview-view-1";
            let (stale, _) = queue_page_focus(workbench, handle, window, cx);
            assert!(may_take(workbench, handle, window));
            drop(workbench.execute_command("workbench.action.toggleSidebarVisibility", Vec::new(), window, cx));
            assert!(!may_take(workbench, handle, window));
            drop(workbench.execute_command("workbench.action.toggleSidebarVisibility", Vec::new(), window, cx));
            assert!(may_take(workbench, handle, window), "the pane is back before the next render");

            let (fresh, focus) = queue_page_focus(workbench, handle, window, cx);
            assert_ne!(fresh, stale);
            workbench.focus_webview_element(handle, stale, window, cx);
            assert!(workbench.editor_focus.is_focused(window), "hiding the pane canceled the old request");
            workbench.focus_webview_element(handle, fresh, window, cx);
            assert!(focus.is_focused(window));
            assert_eq!(workbench.editors.id, group, "a view leaves the active editor group alone");
        });
    }

    #[gpui::test]
    fn webview_resource_reads_answer_with_the_file_service_bytes(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let dir = std::env::temp_dir().join(format!("code-gpui-webview-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.css"), "body {}").unwrap();
        // With no extension host the file service's reads run on the disk.
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let read = |name: &str, cx: &mut gpui::VisualTestContext| {
            let answer = std::rc::Rc::new(std::cell::RefCell::new(None));
            let respond = Box::new({
                let answer = answer.clone();
                move |bytes: Option<Vec<u8>>| *answer.borrow_mut() = Some(bytes)
            });
            let read = crate::webview::ResourceRead {
                resource: files::Resource::file(dir.join(name).to_string_lossy()), respond,
                #[cfg(windows)]
                scope: None,
            };
            let events = workbench.update_in(cx, |workbench, window, cx| workbench.webview_events(window, cx));
            events.unbounded_send(WebviewEvent { page_source: None, id: "h1".into(), channel: "load-resource".into(), data: Value::Null, read: Some(read) }).unwrap();
            cx.run_until_parked();
            answer.take()
        };
        assert_eq!(read("a.css", cx), Some(Some(b"body {}".to_vec())));
        assert_eq!(read("missing.css", cx), Some(None), "a failed read answers, so the load gets its 404");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn panels_with_a_serializer_are_restored_from_the_editor_state(cx: &mut gpui::TestAppContext) {
        const EDITOR_PART_KEY: &str = "memento/workbench.parts.editor";
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (sender, host) = std::sync::mpsc::channel();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx));
        let request = |method: &str, args: Vec<Value>, cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request(method, &args, window, cx)));
        let sent = |method: &str| host.try_iter().filter(|message| message.method == method).map(|message| message.args).collect::<Vec<_>>();
        let init = json!({ "title": "Preview", "panelOptions": { "enableFindWidget": true }, "webviewOptions": { "enableScripts": true } });
        request("$createWebviewPanel", vec![json!({ "id": "ext" }), json!("h1"), json!("preview"), init.clone(), json!({})], cx);
        workbench.update(cx, |workbench, _| workbench.webview_panels.panels[0].state = json!("{\"page\":2}"));

        // Without a serializer the panel is not kept.
        let saved = workbench.update(cx, |workbench, _| {
            workbench.save_editor_part_state();
            workbench.workspace_storage.lock().unwrap().get(EDITOR_PART_KEY).unwrap().to_owned()
        });
        request("$disposeWebview", vec![json!("h1")], cx);
        workbench.update(cx, |workbench, _| {
            workbench.workspace_storage.lock().unwrap().set(EDITOR_PART_KEY, saved);
            workbench.restore_editor_part_state();
        });
        assert!(workbench.read_with(cx, |workbench, _| workbench.editors.editors.is_empty()));

        request("$createWebviewPanel", vec![json!({ "id": "ext" }), json!("h2"), json!("preview"), init, json!({})], cx);
        workbench.update(cx, |workbench, _| workbench.webview_panels.panels[0].state = json!("{\"page\":2}"));
        request("$registerSerializer", vec![json!("preview")], cx);
        // The state a window closing with the panel leaves, read by the next window on that workspace.
        let saved = workbench.update(cx, |workbench, _| {
            workbench.save_editor_part_state();
            workbench.workspace_storage.lock().unwrap().get(EDITOR_PART_KEY).unwrap().to_owned()
        });
        request("$disposeWebview", vec![json!("h2")], cx);
        request("$unregisterSerializer", vec![json!("preview")], cx);
        workbench.update(cx, |workbench, _| workbench.workspace_storage.lock().unwrap().set(EDITOR_PART_KEY, saved));
        drop(sent(""));

        // The restored editor shows: its extension activates, and once the serializer registers the host fills it in.
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.restore_editor_part_state();
            workbench.update_webview_panels(window, cx);
        });
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.webview_title(&workbench.editors.active().unwrap().document().path)), Some("Preview".into()));
        assert!(sent("$activateByEvent").iter().any(|args| args[0] == "onWebviewPanel:preview"));
        request("$registerSerializer", vec![json!("preview")], cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.update_webview_panels(window, cx));
        let mut requests = host.try_iter().filter(|message| message.method == "$deserializeWebviewPanel");
        let request = requests.next().unwrap();
        assert!(requests.next().is_none());
        let handle = workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].handle.clone());
        assert_eq!(request.args, vec![json!(handle), json!("preview"), json!({ "title": "Preview", "state": { "page": 2 }, "panelOptions": { "enableFindWidget": true, "retainContextWhenHidden": false }, "webviewOptions": { "enableScripts": true, "enableFindWidget": true, "retainContextWhenHidden": false }, "active": true }), json!(0)]);
        let _pack = crate::nls::test_pack::set(json!({ "vs/workbench/api/browser/mainThreadWebviews": { "errorMessage": "Fehler beim Laden von {0}" } }));
        request.reply.unwrap().send(Err(json!({ "message": "failed" }))).unwrap();
        cx.run_until_parked();
        assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].html.contains("<body>Fehler beim Laden von preview</body>")));
    }

    /// mainThreadWebviewPanels.test.ts "fails restoring a webview whose extension is not available instead of waiting
    /// forever (#352554)": once the installed extensions are registered a restored panel of an extension that does not
    /// run shows the error with the info icon; a live panel is not claimed, and Try Again once the extension runs
    /// revives it.
    #[gpui::test]
    fn a_restored_panel_whose_extension_is_unavailable_shows_an_error(cx: &mut gpui::TestAppContext) {
        const EDITOR_PART_KEY: &str = "memento/workbench.parts.editor";
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let (sender, host) = std::sync::mpsc::channel();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(sender), cx));
        let request = |method: &str, args: Vec<Value>, cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| drop(workbench.handle_webview_request(method, &args, window, cx)));
        let activations = || host.try_iter().filter(|message| message.method == "$activateByEvent" && message.args[0] == "onWebviewPanel:preview").count();
        let init = json!({ "title": "Preview", "panelOptions": {}, "webviewOptions": { "enableScripts": true } });
        request("$registerSerializer", vec![json!("preview")], cx);
        request("$createWebviewPanel", vec![json!({ "id": "pub.gone" }), json!("h1"), json!("preview"), init.clone(), json!({})], cx);
        let saved = workbench.update(cx, |workbench, _| {
            workbench.save_editor_part_state();
            workbench.workspace_storage.lock().unwrap().get(EDITOR_PART_KEY).unwrap().to_owned()
        });
        request("$disposeWebview", vec![json!("h1")], cx);
        request("$unregisterSerializer", vec![json!("preview")], cx);
        let error = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().open_error.clone());
        let restore = |registered: bool, cx: &mut gpui::VisualTestContext| {
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.host.installed_extensions_registered = registered;
                workbench.workspace_storage.lock().unwrap().set(EDITOR_PART_KEY, saved.clone());
                workbench.restore_editor_part_state();
                workbench.update_webview_panels(window, cx);
            })
        };

        // Before the installed extensions are registered the panel waits for its extension.
        activations();
        restore(false, cx);
        assert_eq!((error(cx), activations()), (None, 1));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.host.installed_extensions_registered = true;
            workbench.update_webview_panels(window, cx);
        });
        let message = "This view can't be restored because the extension that created it ('pub.gone') is not installed or enabled.";
        assert_eq!((error(cx), activations()), (Some(crate::editor::OpenError::Info(message.into())), 0));
        assert!(workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels[0].webview.is_none()));
        let kept = workbench.update(cx, |workbench, _| workbench.serialized_webview_editor(workbench.editors.active().unwrap()).is_some());
        assert!(kept, "the failed panel stays in the editor state");

        // A live panel of an extension that does not run is not claimed.
        request("$createWebviewPanel", vec![json!({ "id": "pub.other" }), json!("h2"), json!("live"), init, json!({})], cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.update_webview_panels(window, cx));
        assert_eq!(error(cx), None);
        request("$disposeWebview", vec![json!("h2")], cx);

        // Once the extension runs, Try Again revives the panel.
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.extensions = vec![exthost::scan::ScannedExtension { id: "Pub.Gone".into(), location: "/ext".into(), description: json!({}).into() }];
            workbench.run_placeholder_action("Try Again", window, cx);
            workbench.update_webview_panels(window, cx);
        });
        let waiting = workbench.read_with(cx, |workbench, _| workbench.webview_panels.panels.iter().any(|panel| panel.revive && !panel.unavailable));
        assert_eq!((error(cx), waiting), (None, true), "Try Again resolves the panel again: it waits for its serializer");
    }

    #[test]
    fn reads_resource_roots_and_stable_origins() {
        let options = json!({ "localResourceRoots": [{ "scheme": "file", "path": "/a" }, { "scheme": "vscode-vfs", "authority": "github", "path": "/b" }] });
        let roots = local_resource_roots(&options);
        assert_eq!(roots.iter().map(|root| (root.scheme.as_str(), root.authority.as_str(), root.path.as_str())).collect::<Vec<_>>(), [("file", "", "/a"), ("vscode-vfs", "github", "/b")]);
        assert_eq!(webview_origin("t", "e"), webview_origin("t", "e"));
        assert_ne!(webview_origin("t", "e"), webview_origin("u", "e"));
        assert_eq!(webview_origin("t", "e").len(), 36);
    }

    #[cfg(windows)]
    #[gpui::test]
    fn a_queued_webview_link_keeps_its_document_and_command_permissions(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = menu_window(cx);
        let calls = Rc::new(std::cell::RefCell::new(Vec::new()));
        workbench.update_in(cx, |workbench, window, cx| {
            for id in ["port.oldOptions", "port.oldContent", "port.current"] {
                let calls = calls.clone();
                workbench.commands.register(id, move |_, _, _, _| {
                    calls.borrow_mut().push(id);
                    Outcome::done()
                });
            }
            let link = |id: &str| json!({ "channel": "did-click-link", "data": { "uri": format!("command:{id}") } }).to_string();
            let (events, mut queue) = futures::channel::mpsc::unbounded();
            let page = Webview::for_event_test("h1", window, events);
            page.release_keyboard();
            page.receive_for_test(r#"{"channel":"webview-ready"}"#);
            page.receive_for_test(&link("port.oldOptions"));
            workbench.webview_panel_mut("h1").unwrap().webview = Some(page);
            // Same child and same resource roots. A click must not acquire a later command grant.
            let options = [json!("h1"), json!({ "enableCommandUris": true })];
            drop(workbench.handle_webview_request("$setOptions", &options, window, cx));
            let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
            assert_eq!(page.queued_scripts_for_test().len(), 1);
            workbench.handle_webview_event(queue.try_recv().unwrap(), window, cx);
            let page = workbench.webview_panel_mut("h1").unwrap().webview.as_mut().unwrap();
            assert!(page.queued_scripts_for_test().is_empty(), "the host page's ready message survives a content change");
            page.receive_for_test(&link("port.oldContent"));
            drop(workbench.handle_webview_request("$setHtml", &[json!("h1"), json!("new page")], window, cx));
            let page = workbench.webview_panel_mut("h1").unwrap().webview.as_ref().unwrap();
            assert!(!page.has_keyboard());
            page.receive_for_test(&link("port.current"));
            // Equal options keep the document. An intervening focus change alone also leaves its link valid.
            page.take_keyboard();
            page.release_keyboard();
            drop(workbench.handle_webview_request("$setOptions", &options, window, cx));
            for _ in 0..3 {
                workbench.handle_webview_event(queue.try_recv().unwrap(), window, cx);
            }
        });
        cx.run_until_parked();
        assert_eq!(*calls.borrow(), ["port.current"]);
    }

    // mainThreadWebviews.ts `onDidClickLink` opens with `fromWorkspace`: an allowed command link of an untrusted
    // workspace asks for trust before it runs.
    #[gpui::test]
    fn a_webview_command_link_asks_for_workspace_trust(cx: &mut gpui::TestAppContext) {
        use std::sync::{Arc, Mutex};

        use crate::workspace_trust::{Startup, WorkspaceTrust};

        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| {
            let mut workbench = Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx);
            let mut storage = storage::Storage::in_memory();
            let startup = Startup { enabled: true, workspace: None, empty_window_trusted: false, workspace_storage: &mut storage, user_data: std::path::Path::new("") };
            workbench.workspace_trust = WorkspaceTrust::new(Arc::new(Mutex::new(storage::Storage::in_memory())), startup);
            workbench
        });
        workbench.update_in(cx, |workbench, window, cx| workbench.open_webview_link("command:workbench.action.togglePanel", &json!(true), window, cx));
        cx.run_until_parked();
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.dialogs.len()), 1, "the trust request shows");
        workbench.update(cx, |workbench, cx| workbench.close_custom_dialog(2, cx));
        cx.run_until_parked();
        assert!(!workbench.read_with(cx, |workbench, _| workbench.workspace_trust.is_trusted()));
    }
}
