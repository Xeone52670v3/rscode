//! The extension editor (extensionEditor.ts, media/extensionEditor.css): the header with icon, name, publisher,
//! install count, rating, description and actions; the Details, Features and Changelog tabs. Details and
//! Changelog render the extension's markdown in a webview with the upstream document styles; the Details tab
//! has the Installation, Marketplace, Categories and Resources side panel.

use crate::nls::localize_key;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use exthost::stores::GalleryExtension;
use gpui::{Bounds, ClickEvent, Context, DispatchPhase, Div, FontWeight, MouseButton, Pixels, ScrollDelta, ScrollEvent, ScrollHandle, Window, canvas, div, point, prelude::*, px};
use super::markdown_document::{Sanitizer, highlight_markdown_code, render_markdown_document};
use serde_json::{Value, json};

use super::Workbench;
use super::extension_features::{self, ColumnWidths, FeatureData};
use super::list_scroll::ListId;
use super::opener::{OpenOptions, Target};
use super::text_selection::TextSurface;
use super::webview_panels::GpuiFocus;
use crate::editor::TextDocument;
use crate::extensions_model::Extension;
use crate::webview::{self, Webview};

/// The scheme of an extension editor's model: `extension:<id>` (ExtensionsInput `resource`).
pub const EXTENSION_EDITOR_SCHEME: &str = "extension";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Details,
    Features,
    Changelog,
}

/// A loaded markdown document: `None` while loading, `Err` with the "No README available." text.
type Markdown = Option<Result<String, ()>>;

pub struct ExtensionEditor {
    pub id: String,
    pub path: PathBuf,
    /// The tab that created this page. Reopening the same extension gives the new page a different model id.
    source_model: u32,
    /// The gallery entry the editor was opened with, kept for an extension that is not installed.
    pub gallery: Option<GalleryExtension>,
    pub tab: Tab,
    readme: Markdown,
    changelog: Markdown,
    has_local_changelog: bool,
    /// The README or changelog claimed by the group that shows this page.
    webview: Option<MarkdownMount>,
    /// The selected feature of the Features tab.
    feature: usize,
    /// The feature table's row under the mouse (`tr:not(:first-child):hover`).
    pub(super) hovered_feature_row: Option<usize>,
    /// The box the selected feature's table fits to the width of (`table.parentElement`), as last drawn.
    feature_content: Rc<Cell<Bounds<Pixels>>>,
    /// The column widths of the feature table drawn last, by its feature's id: the manifest does not change.
    feature_columns: RefCell<Option<(&'static str, Vec<ColumnWidths>)>>,
    /// The page, which scrolls when its header takes more than half of it (`layoutPage`), and its header, as last drawn.
    page: ScrollHandle,
    /// The Details tab's side panel and the Features tab's body, which scroll on their own.
    details_scroll: ScrollHandle,
    feature_scroll: ScrollHandle,
    page_bounds: Rc<Cell<Bounds<Pixels>>>,
    header_bounds: Rc<Cell<Bounds<Pixels>>>,
}

struct MarkdownMount {
    group: u32,
    view: MarkdownView,
    /// extensionEditor.ts `isScrolledToStart` belongs to this particular webview.
    at_start: bool,
    gpui_focus: GpuiFocus,
}

/// Only the native boundary is replaced in a GPUI test window. Mounting, message routing and focus use the same path.
enum MarkdownView {
    Native(Webview),
    #[cfg(test)]
    Recorded(RecordedView),
}

#[cfg(test)]
struct RecordedView {
    id: String,
    keyboard: Cell<bool>,
    messages: Vec<(&'static str, Value)>,
    placement: Rc<webview::Placement>,
}

impl MarkdownView {
    fn native(&self) -> Option<&Webview> {
        match self {
            Self::Native(view) => Some(view),
            #[cfg(test)]
            Self::Recorded(_) => None,
        }
    }

    #[cfg(windows)]
    fn belongs_to(&self, window: &Window) -> bool {
        self.native().is_none_or(|page| page.view().belongs_to(window))
    }

    fn id(&self) -> &str {
        match self {
            Self::Native(view) => view.id(),
            #[cfg(test)]
            Self::Recorded(view) => &view.id,
        }
    }

    fn send(&mut self, channel: &'static str, data: Value) {
        match self {
            Self::Native(view) => view.send(channel, data),
            #[cfg(test)]
            Self::Recorded(view) => view.messages.push((channel, data)),
        }
    }

    fn did_become_ready(&mut self) {
        match self {
            Self::Native(view) => view.did_become_ready(),
            #[cfg(test)]
            Self::Recorded(_) => {}
        }
    }

    fn hide(&self) {
        match self {
            Self::Native(view) => view.hide(),
            #[cfg(test)]
            Self::Recorded(view) => view.keyboard.set(false),
        }
    }

    fn has_keyboard(&self) -> bool {
        match self {
            Self::Native(view) => view.has_keyboard(),
            #[cfg(test)]
            Self::Recorded(view) => view.keyboard.get(),
        }
    }

    fn release_keyboard(&self) {
        match self {
            Self::Native(view) => view.release_keyboard(),
            #[cfg(test)]
            Self::Recorded(view) => view.keyboard.set(false),
        }
    }
}

impl MarkdownMount {
    fn retained_for(&self, group: u32) -> bool {
        // The old parent may already have destroyed its child before the editor moved.
        #[cfg(windows)]
        if self.view.native().is_some_and(|page| page.view().is_closed()) {
            return false;
        }
        self.group == group
    }

    /// A native press can move the keyboard before the page reports `did-focus`. A later GPUI focus change
    /// takes it back even if the report arrives before the next render.
    fn sync_focus(&mut self, focused: &Option<gpui::FocusHandle>, window: &mut Window, cx: &mut gpui::App) -> bool {
        // Both callers check the live owner before consuming GotFocus. Different windows
        // can have the same focus request generation, including after refocusing a handle.
        let gpui_requested = match self.view.native() {
            Some(view) if cfg!(target_os = "windows") => !view.take_native_focus(window) && focused.is_some(),
            _ => self.gpui_focus.moved(focused),
        };
        if !self.view.has_keyboard() {
            return false;
        }
        if gpui_requested {
            self.view.release_keyboard();
            return false;
        }
        if focused.is_some() {
            window.blur(cx);
            self.gpui_focus.0 = None;
        }
        true
    }
}

const EXTENSION_PAGE: &str = "extension-page";

impl Workbench {
    /// `openExtension`: the extension's editor, reused when it is open; a click in the list opens it as preview.
    pub(super) fn open_extension_editor(&mut self, extension: Extension, preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        let id = extension.identifier().id;
        let path = match extension.gallery.as_ref().filter(|gallery| gallery.store_kind == exthost::stores::StoreKind::Static) {
            Some(gallery) => PathBuf::from(format!("{}@{}", id.to_lowercase(), gallery.store)),
            None => PathBuf::from(id.to_lowercase()),
        };
        // editorGroupFinder.ts `handleModalEditorPart`: an editor opened without preserveFocus closes the modal.
        if !preview {
            self.close_modal_editor(window, cx);
        }
        self.leave_locked_group(EXTENSION_EDITOR_SCHEME, &path);
        let has_local_changelog = has_local_changelog(extension.local.as_ref());
        if let Some(index) = self.editors.editors.iter().position(|editor| editor.document().is(EXTENSION_EDITOR_SCHEME, &path)) {
            self.editors.activate(index);
            if let Some(editor) = self.extension_editors.iter_mut().find(|editor| editor.path == path) {
                editor.has_local_changelog = has_local_changelog;
            }
        } else {
            let document = TextDocument::from_text(EXTENSION_EDITOR_SCHEME, &path, "", "utf8".into(), None, &self.languages, &self.settings.lock().unwrap());
            self.editors.open(document, preview);
            let source_model = self.editors.active_tab().expect("opened the extension tab").model_id;
            self.extension_editors.retain(|editor| editor.path != path);
            self.extension_editors.push(ExtensionEditor { id, path: path.clone(), source_model, gallery: extension.gallery, tab: Tab::Details, readme: None, changelog: None, has_local_changelog, webview: None, feature: 0, hovered_feature_row: None, feature_content: Rc::default(), feature_columns: RefCell::default(), page: ScrollHandle::new(), details_scroll: ScrollHandle::new(), feature_scroll: ScrollHandle::new(), page_bounds: Rc::default(), header_bounds: Rc::default() });
        }
        self.editors_changed(cx);
        self.load_extension_markdown(&path, Tab::Details, window, cx);
        cx.notify();
    }

    /// `extension.open` for an id not installed and not in a view: the gallery entry first.
    pub(super) fn open_gallery_extension_editor(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let stores = self.stores.clone();
        let fetch = cx.background_executor().spawn(async move {
            let info = exthost::stores::ExtensionInfo { id, uuid: None, version: None, pre_release: false };
            (stores.get_extensions(&[info], false), stores)
        });
        cx.spawn_in(window, async move |workbench, cx| {
            let (Ok(found), stores) = fetch.await else { return };
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                let Some(gallery) = found.into_iter().next() else { return };
                let Some(source) = stores.get(&gallery.store) else { return };
                if workbench.check_install_source(&gallery.id, source).is_err() {
                    return;
                }
                let local = workbench.local_extensions();
                let extension = Extension { local: None, gallery: Some(gallery.clone()), state: crate::extensions_model::ExtensionState::Uninstalled, enablement: crate::extension_enablement::EnablementState::EnabledGlobally, running: false, restart_required: false };
                let extension = local.into_iter().find(|local| local.identifier().id.eq_ignore_ascii_case(&gallery.id)).map(|local| Extension { gallery: Some(gallery), ..local }).unwrap_or(extension);
                workbench.open_extension_editor(extension, false, window, cx);
            });
        })
        .detach();
    }

    /// The editor's extension as the workbench now knows it.
    fn editor_extension(&self, editor: &ExtensionEditor) -> Option<Extension> {
        if let Some(gallery) = &editor.gallery {
            let local = self.local_extensions_where(|installed| installed.id.eq_ignore_ascii_case(&editor.id));
            return Some(self.gallery_extension(gallery, &local));
        }
        self.find_extension(&editor.id)
    }

    /// Selecting the header leaves GPUI logically blurred, so Windows needs the exact pane's WebView2 to return native keyboard focus.
    #[cfg(target_os = "windows")]
    pub(super) fn release_extension_selection_keyboard(&self, surface: TextSurface) {
        let TextSurface::Extension(group, model) = surface else { return };
        if group != self.editors.id && self.editors.group(group).is_none() { return; }
        let Some(pane) = self.editors.group_active_tab(group) else { return };
        if pane.model_id != model || pane.document().scheme != EXTENSION_EDITOR_SCHEME { return; }
        let webview = self.extension_editors.iter().find(|editor| editor.path == pane.document().path).and_then(|editor| editor.webview.as_ref());
        if let Some(mount) = webview.filter(|mount| mount.group == group) {
            mount.view.release_keyboard();
        }
    }

    /// Keep a page's cached markdown while any group still has its tab, including a tab behind another editor.
    pub(super) fn drop_closed_extension_editors(&mut self) {
        self.extension_editors.retain(|editor| self.editors.all_tabs().any(|tab| tab.document().is(EXTENSION_EDITOR_SCHEME, &editor.path)));
    }

    /// An editor whose extension was uninstalled keeps its gallery entry and loaded markdown.
    pub(super) fn refresh_extension_editors(&mut self) {
        self.drop_closed_extension_editors();
        self.refresh_extension_changelogs();
    }

    pub(super) fn refresh_extension_changelogs(&mut self) {
        let installed = &self.extensions_viewlet.installed;
        for editor in &mut self.extension_editors {
            let local = installed.iter().find(|local| local.id.eq_ignore_ascii_case(&editor.id));
            editor.has_local_changelog = has_local_changelog(local);
        }
    }

    /// The README or CHANGELOG: the installed copy's file, else the gallery asset (`ExtensionEditor.extensionReadme`).
    fn load_extension_markdown(&mut self, path: &Path, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.extension_editors.iter().find(|editor| editor.path == path) else { return };
        let loaded = match tab {
            Tab::Details => editor.readme.is_some(),
            Tab::Changelog => editor.changelog.is_some(),
            Tab::Features => true,
        };
        if loaded {
            return;
        }
        let Some(extension) = self.editor_extension(editor) else { return };
        let local = extension.local.as_ref().filter(|local| {
            extension.gallery.as_ref().is_none_or(|gallery| local.description[exthost::stores::STORE_KEY] == gallery.store)
        }).map(|local| local.location.clone());
        let zed = extension.local.as_ref().filter(|local| local.description[exthost::zed_manifest::MANIFEST_KEY].is_object()).map(|local| {
            let text = |key: &str| local.description[key].as_str().unwrap_or_default().to_owned();
            (local.description["repository"]["url"].as_str().map(str::to_owned), text("name"), text("description"))
        });
        let gallery = extension.gallery.clone();
        let name = if tab == Tab::Details { "readme" } else { "changelog" };
        let stores = self.stores.clone();
        let fetch = cx.background_executor().spawn(async move {
            if let Some(text) = local.as_deref().and_then(|folder| local_markdown(folder, name)) {
                return Ok(text);
            }
            if let (None, Some((repository, id, description)), "readme") = (&gallery, &zed, name) {
                return Ok(exthost::stores::zed::readme(repository.as_deref(), id, description, &crate::VERSION));
            }
            let gallery_extension = gallery.ok_or(())?;
            let text = if name == "readme" { stores.get_readme(&gallery_extension) } else { stores.get_changelog(&gallery_extension) };
            text.map_err(|_| ())
        });
        editor.receive_markdown(tab, fetch, window, cx);
    }

    fn switch_extension_tab(&mut self, path: &Path, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.text_selection.retain_extension_selection(None);
        if let Some(editor) = self.extension_editors.iter_mut().find(|editor| editor.path == path) {
            editor.tab = tab;
            editor.webview = None;
        }
        self.load_extension_markdown(path, tab, window, cx);
        cx.notify();
    }

    /// The modal editor group (Settings UI, Profiles, Workspace Trust, etc.) draws over the editor grid, so an
    /// extension editor's native webview must hide while the modal is open too.
    fn extension_editor_webview_covered(&self) -> bool {
        self.webview_covered() || self.modal_group_open()
    }

    /// editorPanes.ts `doSetActiveEditorPane`: each visible group keeps its active pane, including unfocused groups.
    /// A shared extension page has one owner. Prefer the active copy when it is visible.
    fn visible_extension_groups(&self) -> Vec<(u32, usize)> {
        use super::{editor_groups::MAIN_PART, layout::Part};
        let active = self.editors.id;
        let mut groups = if !self.is_part_visible(Part::Editor) {
            Vec::new()
        } else if let Some(grid) = self.editor_groups.part_grid(MAIN_PART).filter(|grid| grid.is_maximized()) {
            grid.bounds().into_iter().map(|(group, _)| group).collect()
        } else {
            self.part_groups(MAIN_PART)
        };
        // An auxiliary window contributes its active page without displacing the main window's other pages.
        if self.part_of_group(active).is_some_and(|part| part != MAIN_PART) {
            groups.push(active);
        }
        if let Some(index) = groups.iter().position(|group| *group == active) {
            groups.swap(0, index);
        }
        let mut visible = Vec::new();
        for group in groups {
            let Some(tab) = self.editors.group_active_tab(group) else { continue };
            let doc = tab.document();
            if doc.scheme == EXTENSION_EDITOR_SCHEME
                && let Some(index) = self.extension_editors.iter().position(|editor| editor.path == doc.path)
                && !visible.iter().any(|(_, owner)| *owner == index)
            {
                visible.push((group, index));
            }
        }
        visible
    }

    pub(super) fn extension_page_handle(&self, group: u32) -> ScrollHandle {
        self.group_extension_editor(group).map(|editor| editor.page.clone()).unwrap_or_default()
    }

    pub(super) fn extension_body_handle(&self, group: u32) -> ScrollHandle {
        match self.group_extension_editor(group) {
            Some(editor) if editor.tab == Tab::Features => editor.feature_scroll.clone(),
            Some(editor) => editor.details_scroll.clone(),
            None => ScrollHandle::new(),
        }
    }

    fn group_extension_editor(&self, group: u32) -> Option<&ExtensionEditor> {
        // A wheel may arrive from the last frame of a group that has since closed.
        if group != self.editors.id && self.editors.group(group).is_none() {
            return None;
        }
        let doc = self.editors.group_active_tab(group)?.document();
        self.extension_editors.iter().find(|editor| doc.is(EXTENSION_EDITOR_SCHEME, &editor.path))
    }

    /// A press back in GPUI can refocus the same handle before the README reports `did-focus`. Release the
    /// keyboard on that press. A later native press can then acquire it even if no frame ran in between.
    pub(super) fn extension_editor_gpui_press(&self, window: &Window, cx: &gpui::App) {
        if !self.extension_editors.is_empty() && window.focused(cx).is_some() {
            for mount in self.extension_editors.iter().filter_map(|editor| editor.webview.as_ref()) {
                #[cfg(windows)]
                if !mount.view.belongs_to(window) {
                    continue;
                }
                if mount.view.has_keyboard() {
                    mount.view.release_keyboard();
                }
            }
        }
    }

    /// Keep a view for each visible markdown pane. A temporary overlay hides the native child without disposing it.
    pub(super) fn update_extension_editor_webviews(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.extension_editors.is_empty() {
            return;
        }
        let supported = webview::supported();
        if !supported && !cfg!(test) {
            return;
        }
        let visible = self.visible_extension_groups();
        let covered = self.extension_editor_webview_covered();
        let mut focused = window.focused(cx);
        let mut create = Vec::new();
        for (index, editor) in self.extension_editors.iter_mut().enumerate() {
            let Some(&(group, _)) = visible.iter().find(|(_, owner)| *owner == index) else {
                editor.webview = None;
                continue;
            };
            if let Some(mount) = editor.webview.as_mut().filter(|mount| mount.retained_for(group)) {
                #[cfg(windows)]
                if !mount.view.belongs_to(window) {
                    continue;
                }
                if covered {
                    mount.view.hide();
                } else if focused.is_none() {
                    mount.gpui_focus.0 = None;
                } else if mount.sync_focus(&focused, window, cx) {
                    focused = window.focused(cx);
                }
            } else {
                editor.webview = None;
                if editor.markdown().is_some() {
                    create.push((group, index));
                }
            }
        }
        if create.is_empty() {
            return;
        }
        let tokens_css = self.tokens_css();
        let theme_styles = self.webview_styles();
        let events = supported.then(|| self.webview_events(window, cx));
        let pre = webview::pre_dir(&self.app_root);
        for (group, index) in create {
            let editor = &mut self.extension_editors[index];
            let Some(content) = editor.markdown_content(&self.extensions_viewlet.installed, &self.languages, &self.theme, &tokens_css) else { continue };
            static NEXT_VIEW: AtomicU64 = AtomicU64::new(0);
            // The origin is stable, but a queued event from an earlier mount must never reach its replacement.
            let id = format!("extension-editor-{}", NEXT_VIEW.fetch_add(1, Ordering::Relaxed));
            let mut view = match &events {
                Some(events) => MarkdownView::Native(Webview::new(window, &id, &webview_origin(&editor.id), "", pre.clone(), Vec::new(), events.clone())),
                #[cfg(test)]
                None => MarkdownView::Recorded(RecordedView { id, keyboard: Cell::default(), messages: Vec::new(), placement: webview::Placement::recorded(&self.notifications.overlay) }),
                #[cfg(not(test))]
                None => return,
            };
            view.send("styles", theme_styles.clone());
            view.send("content", content);
            editor.webview = Some(MarkdownMount { group, view, at_start: true, gpui_focus: GpuiFocus(focused.clone()) });
        }
    }

    /// extensionEditor.ts `onDidColorThemeChange`: refresh every mounted page, including covered or unfocused ones.
    /// Syntax highlighting uses the token colors embedded in the document as well as the host's theme variables.
    pub(super) fn refresh_extension_markdown(&mut self) {
        if !self.extension_editors.iter().any(|editor| editor.webview.is_some()) {
            return;
        }
        let tokens_css = self.tokens_css();
        let theme_styles = self.webview_styles();
        for editor in self.extension_editors.iter_mut().filter(|editor| editor.webview.is_some()) {
            let Some(content) = editor.markdown_content(&self.extensions_viewlet.installed, &self.languages, &self.theme, &tokens_css) else { continue };
            if let Some(mount) = &mut editor.webview {
                mount.view.send("styles", theme_styles.clone());
                mount.view.send("content", content);
            }
        }
    }

    /// A message belongs to the mount that sent it. A tab or group can already be hidden before the next render.
    pub(super) fn handle_extension_editor_event(&mut self, event: webview::WebviewEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((index, mount)) = self.extension_editors.iter_mut().enumerate().find_map(|(index, editor)| {
            let mount = editor.webview.as_mut()?;
            (mount.view.id() == event.id).then_some((index, mount))
        }) else { return };
        #[cfg(windows)]
        if !mount.view.belongs_to(window) || event.page_source.as_ref().is_some_and(|source| {
            !mount.view.native().is_some_and(|page| source.matches(&page.instance()))
        }) {
            return;
        }
        let channel = event.channel.as_str();
        let data = &event.data;
        if channel == "webview-ready" {
            return mount.view.did_become_ready();
        }
        let group = mount.group;
        if self.extension_editor_webview_covered() || !self.visible_extension_groups().contains(&(group, index)) {
            return;
        }
        let editor = &mut self.extension_editors[index];
        let mount = editor.webview.as_mut().expect("found by id");
        match channel {
            "did-click-link" => {
                let extension_id = editor.id.clone();
                self.open_extension_readme_link(&extension_id, data["uri"].as_str().unwrap_or_default(), window, cx);
            }
            "did-scroll" => mount.at_start = data["scrollYPercentage"].as_f64().is_some_and(|progress| progress <= 0.),
            // extensionEditor.ts `onDidWheel`: only a wheel up from the start of the README scrolls its page.
            "did-scroll-wheel" if mount.at_start => {
                let delta = |key: &str| -data[key].as_f64().unwrap_or_default() as f32;
                let (x, y) = (delta("deltaX"), delta("deltaY"));
                if y > 0. && y.abs() >= x.abs() {
                    let delta = if data["deltaMode"] == 1 { ScrollDelta::Lines(point(x, y)) } else { ScrollDelta::Pixels(point(px(x), px(y))) };
                    self.list_wheel(ListId::ExtensionPage(group), &ScrollEvent { delta, ..ScrollEvent::default() }, window, cx);
                }
            }
            "did-focus" | "did-keydown" => {
                let has_keyboard = mount.sync_focus(&window.focused(cx), window, cx);
                if has_keyboard && self.editors.id != group {
                    self.activate_group(group);
                    self.editors_changed(cx);
                }
                if channel == "did-keydown" {
                    // Linux can return a held key after release_keyboard has already handed focus back.
                    super::webview_panels::page_keydown_from(data, false, event.page_source, window, cx);
                }
            }
            _ => {}
        }
    }

    /// extensionEditor.ts `onDidClickLink`: web and mail links open; a built-in extension's readme may also run
    /// Show Release Notes.
    fn open_extension_readme_link(&mut self, extension_id: &str, link: &str, window: &mut Window, cx: &mut Context<Self>) {
        let builtin = is_builtin(&self.extensions_viewlet.installed, extension_id);
        let (scheme, rest) = link.split_once(':').unwrap_or_default();
        let command = rest.split_once('?').map_or(rest, |(command, _)| command);
        let options = match scheme {
            "http" | "https" | "mailto" => OpenOptions::default(),
            "command" if builtin && command == "update.showCurrentReleaseNotes" => OpenOptions { allow_commands: true, ..OpenOptions::default() },
            _ => return,
        };
        drop(self.open_link(Target::Text(link.into()), options, window, cx));
    }

    /// `ExtensionsInput.getName`: "Extension: <display name>".
    pub(super) fn extension_editor_name(&self, path: &Path) -> String {
        let editor = self.extension_editors.iter().find(|editor| editor.path == path);
        let name = editor.and_then(|editor| self.editor_extension(editor)).map(|extension| extension.display_name().to_owned());
        crate::nls::localize_args("vs/workbench/contrib/extensions/common/extensionsInput#extensionsInputName", "Extension: {0}", &[&name.unwrap_or_else(|| path.to_string_lossy().into_owned())])
    }

    /// The body of an extension editor (extensionEditor.css `.extension-editor`).
    pub(super) fn extension_editor_body(&self, path: &Path, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let surface = TextSurface::Extension(self.editors.id, self.editors.pane_editor().expect("extension editor is drawn in a pane").model_id);
        let finish_selection = self.text_selection.begin_extension(surface);
        let Some((editor, extension)) = self.extension_editors.iter().find(|editor| editor.path == path)
            .and_then(|editor| self.editor_extension(editor).map(|extension| (editor, extension)))
        else {
            finish_selection();
            return div().flex_1();
        };
        let header = self.extension_editor_header(surface, &extension, cx).relative().child(super::panel::size_tracker(editor.header_bounds.clone()));
        let manifest = extension.local.as_ref().map(|local| local.description.clone());
        let has_changelog = editor.has_local_changelog || extension.gallery.as_ref().is_some_and(|gallery| gallery.changelog.is_some());
        let mut tabs = vec![(Tab::Details, localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#details"), "Details"))];
        if manifest.is_some() || extension.gallery.as_ref().is_some_and(|gallery| gallery.manifest.is_some()) {
            tabs.push((Tab::Features, localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#features"), "Features")));
        }
        if has_changelog {
            tabs.push((Tab::Changelog, localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#changelog"), "Changelog")));
        }
        let webview = editor.webview.as_ref().filter(|mount| mount.group == self.editors.id).map(|mount| &mount.view);
        #[cfg(windows)]
        if let Some(page) = webview.and_then(MarkdownView::native)
            && self.auxiliary_part_of_window(window).is_some()
        {
            super::webview_panels::sync_auxiliary_webview(page, self.extension_editor_webview_covered(), window, cx);
        }
        let content = match editor.tab {
            Tab::Details => self.extension_details(surface, editor, webview, &extension, cx),
            Tab::Changelog => self.extension_markdown_area(surface, webview, &editor.changelog, &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#noChangelog"), "No Changelog available.")),
            Tab::Features => self.extension_features(editor, &extension, manifest.as_deref(), window, cx),
        };
        // extensionEditor.ts `layoutPage`: past half of the page, the header scrolls away and the tabs fill the page.
        let page_height = editor.page_bounds.get().size.height;
        let scrolls = editor.header_bounds.get().size.height > page_height / 2.;
        let body = div()
            .debug_selector(|| "extension-editor-body".into())
            .min_h_0()
            .flex()
            .flex_col()
            .map(|body| if scrolls { body.flex_none().h(page_height) } else { body.flex_1() })
            .child(self.extension_navbar(path, editor.tab, &tabs, cx))
            .child(div().flex_1().min_h_0().flex().child(content));
        let page = div().id(EXTENSION_PAGE).flex_1().min_h_0().flex().flex_col().overflow_hidden().track_scroll(&editor.page).mx(px(16.)).child(header).child(body);
        let list = ListId::ExtensionPage(self.editors.id);
        let root = div()
            .debug_selector(|| "extension-editor-page".into())
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .child(self.extension_page_wheel(list, cx))
            .child(super::panel::size_tracker(editor.page_bounds.clone()))
            .child(page)
            .child(self.list_scroll_layer(list, cx));
        finish_selection();
        self.text_selection_root(surface, root, cx)
    }

    fn extension_selectable(&self, surface: TextSurface, element: Div, text: impl Into<gpui::SharedString>, separator: &'static str) -> Div {
        let text = text.into();
        let styled = gpui::StyledText::new(text.clone());
        element.relative().cursor_text().child(self.selectable_text(surface, styled.layout(), text, separator)).child(styled)
    }

    /// extensionEditor.ts `scrollsPageDown`: scrolling down scrolls the header out of view before what is under the
    /// pointer. Painted before the tabs, so its capture-phase wheel runs before theirs.
    fn extension_page_wheel(&self, list: ListId, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workbench = cx.entity();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
            move |_, hitbox, window, _| {
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !hitbox.should_handle_scroll(window) || event.modifiers.control || event.modifiers.shift {
                        return;
                    }
                    workbench.update(cx, |workbench, cx| {
                        if scrolls_down(event) && workbench.list_takes_wheel(list, event) {
                            cx.stop_propagation();
                            workbench.list_wheel(list, event, window, cx);
                        }
                    });
                });
            },
        )
        .absolute()
        .size_full()
    }

    fn extension_editor_header(&self, surface: TextSurface, extension: &Extension, cx: &mut Context<Self>) -> Div {
        let description_color = self.foreground_or("foreground");
        let mut title = div().flex().items_center().child(self.extension_selectable(surface, div().text_size(px(26.)).line_height(px(30.)).font_weight(FontWeight::SEMIBOLD).whitespace_nowrap(), extension.display_name().to_owned(), "\n"));
        let mut subtitle = div().pt(px(6.)).line_height(px(20.)).flex().flex_wrap().items_center();
        let entry = |content: Div, last: bool| {
            content.when(!last, |content| content.border_r_1().border_color(gpui::rgba(0x808080b3)).mr(px(14.)).pr(px(14.)))
        };
        let install_count = extension.install_count().filter(|count| *count > 0.);
        let rating = extension.rating().filter(|_| extension.gallery.is_some());
        subtitle = subtitle.child(entry(self.extension_selectable(surface, div(), extension.publisher_display_name().to_owned(), "\n"), install_count.is_none() && rating.is_none()));
        if let Some(count) = install_count {
            subtitle = subtitle.child(entry(div().flex().items_center().child(self.icon("cloud-download", 16., 16., description_color)).child(div().ml(px(6.)).child(group_thousands(count as u64))), rating.is_none()));
        }
        if let Some(rating) = rating {
            let rating = (rating * 2.).round() / 2.;
            let star = self.color("extensionIcon.starForeground");
            let mut stars = div().flex().items_center();
            for index in 1..=5 {
                let icon = match () {
                    _ if rating >= index as f64 => "star-full",
                    _ if rating >= index as f64 - 0.5 => "star-half",
                    _ => "star-empty",
                };
                stars = stars.child(self.icon(icon, 16., 16., star).when(icon == "star-empty", |star| star.opacity(0.75)));
            }
            if let Some(count) = extension.rating_count().filter(|count| *count > 0.) {
                stars = stars.child(div().pl(px(1.)).child(format!(" ({count})")));
            }
            subtitle = subtitle.child(stars);
        }
        let mut actions = div().mt(px(10.)).flex().flex_wrap().items_center();
        for button in self.extension_buttons(extension, true) {
            actions = actions.child(self.extension_button(button, 22., cx).mr(px(6.)));
        }
        // `ToggleAutoUpdateForExtensionAction.update`: not for built-ins, nor for a disabled one while auto update is on.
        if !extension.is_builtin() && !(self.auto_update_on() && !extension.enablement.is_enabled()) {
            let checked = self.is_auto_update_enabled_for(extension);
            let id = extension.identifier().id;
            let checkbox = div().id("extension-auto-update");
            #[cfg(test)]
            let checkbox = checkbox.debug_selector(|| "extension-auto-update".into());
            actions = actions.child(
                checkbox
                    .cursor_pointer()
                    .mr(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .size(px(18.))
                            .rounded(px(3.))
                            .border_1()
                            .border_color(self.color("checkbox.border"))
                            .bg(self.color("checkbox.background"))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(checked, |checkbox| checkbox.child(self.icon("check", 16., 16., self.foreground_or("checkbox.foreground")))),
                    )
                    .child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionsActions#enableAutoUpdateLabel"), "Auto Update").into_owned())
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                        drop(workbench.execute_command("workbench.extensions.action.toggleAutoUpdateForExtension", vec![json!(id)], window, cx));
                    })),
            );
        }
        // `ExtensionEditorManageExtensionAction` shows for every state.
        {
            let id = extension.identifier().id;
            let source = extension.store().map(str::to_owned);
            actions = actions.child(self.icon("gear", 22., 16., self.foreground_or("icon.foreground")).id("extension-editor-manage").rounded(px(4.)).cursor_pointer().on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workbench, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let selected = workbench.extension_editors.iter().find(|editor| editor.id == id && editor.gallery.as_ref().map(|g| g.store.as_str()) == source.as_deref());
                    let Some(extension) = selected.and_then(|editor| workbench.editor_extension(editor)).or_else(|| workbench.find_extension(&id)) else { return };
                    workbench.show_manage_extension_menu(extension, true, event.position, window, cx);
                }),
            ));
        }
        if extension.is_builtin() {
            title = title.child(div().ml(px(10.)).text_size(px(10.)).italic().child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#builtin"), "Built-in").into_owned()));
        }
        // extensionEditor.ts `VersionWidget`: a `code.version` "pre-release" only for an installed pre-release.
        if extension.pre_release() {
            title = title.child(div().ml(px(10.)).whitespace_nowrap().font_family("Menlo").text_size(px(13.)).child("pre-release"));
        }
        div()
            .flex_none()
            .flex()
            .pt(px(20.))
            .pb(px(12.))
            .pl(px(20.))
            .overflow_hidden()
            .text_size(px(14.))
            .child(self.extension_icon(extension, 128.))
            .child(div().pl(px(12.)).overflow_hidden().child(title).child(subtitle).child(self.extension_selectable(surface, div().mt(px(10.)).debug_selector(|| "extension-description".into()), extension.description().to_owned(), "\n")).when_some(not_available(extension), |header, line| header.child(div().mt(px(4.)).child(line))).child(actions))
    }

    /// The navbar: 36px, the tabs in panel title colors, the checked one underlined.
    fn extension_navbar(&self, path: &Path, active: Tab, tabs: &[(Tab, std::borrow::Cow<'static, str>)], cx: &mut Context<Self>) -> Div {
        let mut navbar = div().h(px(37.)).flex_none().flex().pl(px(20.)).border_b_1().border_color(self.color("panelSection.border"));
        for (tab, label) in tabs {
            let tab = *tab;
            let checked = tab == active;
            let path = path.to_owned();
            let foreground = if checked { self.foreground_or("panelTitle.activeForeground") } else { self.foreground_or("panelTitle.inactiveForeground") };
            let hover = self.foreground_or("panelTitle.activeForeground");
            navbar = navbar.child(
                div()
                    .id(tab as usize)
                    .when(tab == Tab::Changelog, |tab| tab.debug_selector(|| "extension-changelog-tab".into()))
                    .cursor_pointer()
                    .h_full()
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .text_color(foreground)
                    .hover(move |tab| tab.text_color(hover))
                    .when(checked, |tab| tab.border_b_1().border_color(self.color("panelTitle.activeBorder")))
                    .child(label.to_uppercase())
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| workbench.switch_extension_tab(&path, tab, window, cx))),
            );
        }
        navbar
    }

    /// Details: the README (75% at most, centered) and the 25% side panel.
    fn extension_details(&self, surface: TextSurface, editor: &ExtensionEditor, webview: Option<&MarkdownView>, extension: &Extension, cx: &mut Context<Self>) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .child(div().flex_1().min_w_0().max_w(gpui::relative(0.75)).mx_auto().h_full().flex().child(self.extension_markdown_area(surface, webview, &editor.readme, &localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#noReadme"), "No README available."))))
            .child(div().w(gpui::relative(0.25)).min_w(px(175.)).h_full().child(self.additional_details(surface, extension, &editor.details_scroll, cx)))
    }

    /// A markdown tab: the webview placed over an empty box, or the no-content text.
    fn extension_markdown_area(&self, surface: TextSurface, webview: Option<&MarkdownView>, markdown: &Markdown, no_content: &str) -> Div {
        if let Some(Err(())) = markdown {
            return div().flex_1().child(self.extension_selectable(surface, div().ml(px(20.)).mt(px(13.)).debug_selector(|| "extension-markdown-fallback".into()), no_content.to_owned(), "\n"));
        }
        // `place` unhides the view: a covered one stays hidden.
        let shown = webview.filter(|_| !self.extension_editor_webview_covered());
        let area = div().flex_1().min_h_0().h_full().when_some(shown, |area, view| area.debug_selector(|| view.id().to_owned()));
        let view = shown.map(|view| match view {
            MarkdownView::Native(view) => view.placement(&self.notifications.overlay, None),
            #[cfg(test)]
            MarkdownView::Recorded(view) => view.placement.clone(),
        });
        area.child(
            canvas(
                move |bounds, window, cx| {
                    if let Some(view) = &view {
                        // `createWebviewAnchor`: over the part the page shows, which a scrolled page cuts at its bottom.
                        view.place(window, bounds.intersect(&window.content_mask().bounds), cx);
                    }
                },
                |_, _, _, _| {},
            )
            .size_full(),
        )
    }

    /// `AdditionalDetailsWidget`: Installation, Marketplace, Categories and Resources.
    fn additional_details(&self, surface: TextSurface, extension: &Extension, scroll: &ScrollHandle, cx: &mut Context<Self>) -> Div {
        let mut sections: Vec<Div> = Vec::new();
        let rows = |title: &str, entries: Vec<(std::borrow::Cow<'static, str>, String, bool)>| {
            let mut info = div().flex().flex_col();
            for (index, (name, value, code)) in entries.into_iter().enumerate() {
                let name = self.extension_selectable(surface, div().w(gpui::relative(0.4)).overflow_hidden().debug_selector(|| format!("extension-label-{index}")), name.into_owned(), "\n");
                let value = self.extension_selectable(surface, div().when(code, |value| value.font_family("Menlo")).debug_selector(|| format!("extension-info-{index}")), value, "\t");
                info = info.child(
                    div().text_size(px(11.7)).flex().gap(px(6.)).px(px(4.)).py(px(2.)).when(index % 2 == 0, |row| row.bg(gpui::rgba(0x8282820a))).child(name).child(div().flex_1().min_w_0().child(value)),
                );
            }
            div().child(div().text_size(px(15.6)).pb(px(12.)).child(title.to_owned())).child(info)
        };
        if let Some(local) = &extension.local {
            let mut entries = vec![(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#id"), "Identifier"), local.id.clone(), true)];
            if !extension.is_builtin() {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Version"), "Version"), extension.version().to_owned(), true));
            }
            if let Some(installed) = extension.installed_timestamp() {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#last updated"), "Last Updated"), from_now(installed as f64), false));
            }
            let source = local.description["__metadata"]["source"].as_str().unwrap_or_default();
            if !extension.is_builtin() && source != "gallery" {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#source"), "Source"), if source == "vsix" { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#vsix"), "VSIX").into() } else { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#other"), "Local").into() }, false));
            }
            if let Some(size) = local.description["__metadata"]["size"].as_u64() {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#size"), "Size"), format_size(size), false));
            }
            if let Some(authors) = authors(extension) {
                entries.push((crate::nls::localize_args("rscode/workbench/extensions#authors", "Authors", &[]).into(), authors, false));
            }
            match self.stores.installed_store(local) {
                exthost::stores::InstalledStore::None => {}
                exthost::stores::InstalledStore::Enabled(store) => entries.push((crate::nls::localize_args("rscode/workbench/extensions#store", "Store", &[]).into(), store.name.clone(), false)),
                exthost::stores::InstalledStore::Disabled(store) => entries.push((crate::nls::localize_args("rscode/workbench/extensions#store", "Store", &[]).into(), crate::nls::localize_args("rscode/workbench/extensions#storeDisabled", "{0} (disabled)", &[&store.name]), false)),
                exthost::stores::InstalledStore::Removed(_) => entries.push((crate::nls::localize_args("rscode/workbench/extensions#store", "Store", &[]).into(), crate::nls::localize_args("rscode/workbench/extensions#storeRemoved", "removed", &[]), false)),
            }
            sections.push(rows(&localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Install Info"), "Installation"), entries));
        }
        if let Some(gallery) = &extension.gallery {
            let mut entries = Vec::new();
            if extension.local.is_none() {
                if let Some(authors) = authors(extension) {
                    entries.push((crate::nls::localize_args("rscode/workbench/extensions#authors", "Authors", &[]).into(), authors, false));
                }
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#id"), "Identifier"), gallery.id.clone(), true));
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Version"), "Version"), gallery.version.clone(), true));
                if let Some(store) = self.stores.get(&gallery.store) {
                    entries.push((crate::nls::localize_args("rscode/workbench/extensions#store", "Store", &[]).into(), store.name.clone(), false));
                }
            }
            if let Some(published) = super::extensions_view::iso_millis(&gallery.release_date) {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#published"), "Published"), from_now(published), false));
            }
            if let Some(updated) = super::extensions_view::iso_millis(&gallery.last_updated) {
                entries.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#last released"), "Last Released"), from_now(updated), false));
            }
            sections.push(rows(&localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Marketplace Info"), "Marketplace"), entries));
        }
        let categories = extension.categories();
        if !categories.is_empty() {
            let mut list = div().flex().flex_wrap();
            for category in categories {
                list = list.child(div().border_1().border_color(gpui::rgba(0x88888873)).px(px(4.)).py(px(2.)).rounded(px(2.)).text_size(px(11.7)).mr(px(6.)).mb(px(3.)).child(category));
            }
            sections.push(div().child(div().text_size(px(15.6)).pb(px(12.)).child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#categories"), "Categories").into_owned())).child(list));
        }
        let resources = extension.gallery.as_ref().map(gallery_resources).unwrap_or_default();
        if !resources.is_empty() {
            let link = self.color("textLink.foreground");
            let mut list = div().flex().flex_col();
            for (label, icon, uri) in resources {
                list = list.child(
                    div()
                        .id(gpui::SharedString::from(format!("resource-{label}")))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .px(px(4.))
                        .py(px(2.))
                        .child(self.icon(icon, 16., 16., self.foreground_or("foreground")))
                        .child(div().pl(px(4.)).text_color(link).overflow_hidden().whitespace_nowrap().text_ellipsis().child(label.into_owned()))
                        .on_click(move |_, _, cx| cx.open_url(&uri)),
                );
            }
            sections.push(div().child(div().text_size(px(15.6)).pb(px(12.)).child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#resources"), "Resources").into_owned())).child(list));
        }
        let count = sections.len();
        let mut content = div().id("additional-details").p(px(12.)).flex().flex_col();
        for (index, section) in sections.into_iter().enumerate() {
            content = content.child(section.when(index > 0, |section| section.pt(px(16.))).pb(px(16.)).when(index + 1 < count, |section| section.border_b_1().border_color(gpui::rgba(0x80808038))));
        }
        // extensionEditor.ts `renderAdditionalDetails`: a DomScrollableElement with the default options.
        div().h_full().flex().flex_col().child(self.scroll_box("additional-details", ListId::ExtensionBody(self.editors.id), Some(scroll), content, cx).flex_1())
    }

    /// Features (extensionFeaturesTab.ts): the contributed features on the left, the selected one's table or markdown on the right.
    fn extension_features(&self, editor: &ExtensionEditor, extension: &Extension, manifest: Option<&Value>, window: &Window, cx: &mut Context<Self>) -> Div {
        let Some(manifest) = manifest else { return div().flex_1().child(div().ml(px(20.)).mt(px(13.)).child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionFeaturesTab#noFeatures"), "No features contributed.").into_owned())) };
        let mut features = extension_features::features(manifest, extension.running);
        if features.is_empty() {
            return div().flex_1().child(div().ml(px(20.)).mt(px(13.)).child(localize_key(Some("vs/workbench/contrib/extensions/browser/extensionFeaturesTab#noFeatures"), "No features contributed.").into_owned()));
        }
        let selected = editor.feature.min(features.len() - 1);
        let list_width = extension_features::features_list_width(features.iter().map(|(_, label)| label.as_ref()), window);
        let mut list = div().w(px(list_width)).flex_none().flex().flex_col().pt(px(8.));
        for (index, (_, label)) in features.iter().enumerate() {
            let path = editor.path.clone();
            list = list.child(
                div()
                    .id(("feature", index))
                    .cursor_pointer()
                    .debug_selector(move || format!("feature-row-{index}"))
                    .h(px(22.))
                    .px(px(20.))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .when(index == selected, |row| row.bg(self.color("list.inactiveSelectionBackground")))
                    .hover(|row| row.bg(self.color("list.hoverBackground")))
                    .child(div().debug_selector(move || format!("feature-label-{index}")).flex_none().whitespace_nowrap().child(label.to_string()))
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, _, cx| {
                        if let Some(editor) = workbench.extension_editors.iter_mut().find(|editor| editor.path == path) {
                            editor.feature = index;
                            editor.hovered_feature_row = None;
                        }
                        cx.notify();
                    })),
            );
        }
        let (id, label) = features.swap_remove(selected);
        let content = match id {
            "runtimeStatus" => {
                let id = &extension.identifier().id;
                let messages = extension_features::extension_messages(id, &self.settings.lock().unwrap().registry);
                let markdown = extension_features::runtime_status_markdown(crate::perf::activation(id), &crate::perf::runtime_errors(id), &messages);
                self.feature_markdown("runtime-status", &markdown, cx)
            }
            _ => match extension_features::feature_data(manifest, id) {
                FeatureData::Table { headers, rows } => {
                    let mut columns = editor.feature_columns.borrow_mut();
                    if columns.as_ref().is_none_or(|(feature, _)| *feature != id) {
                        *columns = Some((id, extension_features::feature_column_widths(&headers, &rows, window)));
                    }
                    let width = f32::from(editor.feature_content.get().size.width);
                    let widths = extension_features::table_column_widths(&columns.as_ref().expect("measured above").1, width);
                    self.feature_table(&editor.path, editor.hovered_feature_row, &headers, &rows, &widths, cx)
                }
                FeatureData::Markdown(markdown) => self.feature_markdown("feature-markdown", &markdown, cx),
            },
        };
        let content = div().relative().debug_selector(|| "feature-content".into()).child(super::panel::size_tracker(editor.feature_content.clone())).child(content);
        let detail = div().id("feature-detail").p(px(12.)).flex().flex_col().child(div().text_size(px(15.6)).pb(px(12.)).child(label.into_owned())).child(content);
        // extensionFeaturesTab.ts `ExtensionFeatureView`: the body in a DomScrollableElement with the default options.
        let detail = self.scroll_box("feature-detail", ListId::ExtensionBody(self.editors.id), Some(&editor.feature_scroll), detail, cx).flex_1();
        div().flex_1().min_w_0().flex().child(list).child(detail)
    }
}

impl ExtensionEditor {
    /// extensionEditor.ts `openMarkdown` discards a result when its input was disposed while loading.
    /// A late result for another tab can fill its cache without replacing the visible markdown.
    fn receive_markdown(&self, tab: Tab, fetch: gpui::Task<Result<String, ()>>, window: &mut Window, cx: &mut Context<Workbench>) {
        let source_model = self.source_model;
        cx.spawn_in(window, async move |workbench, cx| {
            let text = fetch.await;
            let _ = workbench.update(cx, |workbench, cx| {
                let Some(editor) = workbench.extension_editors.iter_mut().find(|editor| editor.source_model == source_model) else { return };
                let cache = match tab {
                    Tab::Details => &mut editor.readme,
                    Tab::Changelog => &mut editor.changelog,
                    Tab::Features => return,
                };
                // A tab can be selected again while its first load is still pending. Keep the first success.
                if cache.as_ref().is_some_and(Result::is_ok) {
                    return;
                }
                *cache = Some(text);
                if editor.tab == tab {
                    editor.webview = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn markdown(&self) -> Option<&str> {
        match self.tab {
            Tab::Details => &self.readme,
            Tab::Changelog => &self.changelog,
            Tab::Features => return None,
        }.as_ref()?.as_deref().ok()
    }

    fn markdown_content(&self, installed: &[exthost::scan::ScannedExtension], languages: &crate::languages::Languages, theme: &crate::theme::Theme, tokens_css: &str) -> Option<Value> {
        let text = self.markdown()?;
        let sanitizer = if is_builtin(installed, &self.id) { &BUILTIN_README_SANITIZER } else { &README_SANITIZER };
        let body = render_markdown_document(text, sanitizer, |code, lang| highlight_markdown_code(languages, theme, code, lang));
        // allowScripts: WebKit runs no listener in a frame sandboxed without scripts, so the host page's link clicks
        // (pre/index.html `handleInnerClick`) never fire; the CSP's `script-src 'none'` still blocks the readme's own.
        Some(json!({ "contents": render_body(tokens_css, &body), "title": if self.tab == Tab::Details { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Readme title"), "Readme") } else { localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Changelog title"), "Changelog") }, "options": { "allowMultipleAPIAcquire": false, "allowScripts": true, "allowForms": false }, "state": Value::Null, "cspSource": "'self' https://*.vscode-cdn.net", "confirmBeforeClose": "keyboardOnly" }))
    }
}

/// extensionEditor.ts `renderMarkdown`: links to the web and mail only, and command links in a built-in extension's.
const README_SANITIZER: Sanitizer = Sanitizer { link_protocols: Some(&["http", "https", "mailto"]), media_protocols: &["http", "https"], allow_relative_media: false };
const BUILTIN_README_SANITIZER: Sanitizer = Sanitizer { link_protocols: Some(&["http", "https", "mailto", "command"]), ..README_SANITIZER };

/// extensionEditor.ts `isVertical` and a positive `deltaY`: GPUI's deltas point the other way.
fn scrolls_down(event: &ScrollEvent) -> bool {
    let (x, y) = match event.delta {
        ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => (delta.x, delta.y),
    };
    y < 0. && y.abs() >= x.abs()
}

/// `extension.type === ExtensionType.System`.
fn is_builtin(installed: &[exthost::scan::ScannedExtension], id: &str) -> bool {
    installed.iter().any(|extension| extension.id.eq_ignore_ascii_case(id) && extension.description["isBuiltin"] == true)
}


/// The extension's README or CHANGELOG file, matched case-insensitively as the scanner does (`readme.md`, `README`).
fn local_markdown_path(folder: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(folder).ok()?;
    entries.flatten().map(|entry| entry.path()).find(|path| path.file_stem().is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(name)) && path.is_file())
}

fn has_local_changelog(local: Option<&exthost::scan::ScannedExtension>) -> bool {
    local.is_some_and(|local| local_markdown_path(&local.location, "changelog").is_some())
}

fn local_markdown(folder: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(local_markdown_path(folder, name)?).ok()
}

/// extensionEditor.ts `renderBody`: the document styles and the token colors under a CSP without scripts.
fn render_body(tokens_css: &str, body: &str) -> String {
    // Embed markdownDocumentRenderer.ts as the release notes editor does. A mount runs during render.
    static STYLES: LazyLock<&str> = LazyLock::new(|| {
        let source = include_str!(concat!(env!("VSCODE_SRC"), "/src/vs/workbench/contrib/markdown/browser/markdownDocumentRenderer.ts"));
        let (styles, _) = source.split_once("DEFAULT_MARKDOWN_STYLES = `").and_then(|(_, rest)| rest.split_once('`')).expect("upstream DEFAULT_MARKDOWN_STYLES");
        styles
    });
    static NONCE: LazyLock<String> = LazyLock::new(|| format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos())));
    let styles = *STYLES;
    let nonce = &*NONCE;
    format!(
        r#"<!DOCTYPE html>
<html>
	<head>
		<meta http-equiv="Content-type" content="text/html;charset=UTF-8">
		<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src https: data:; media-src https:; script-src 'none'; style-src 'nonce-{nonce}';">
		<style nonce="{nonce}">
			{styles}
			body {{
				padding-bottom: 75px;
			}}
			{tokens_css}
		</style>
	</head>
	<body>
		{body}
	</body>
</html>"#
    )
}

/// A stable webview origin per extension editor.
fn webview_origin(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("extension-editor/{}", id.to_lowercase()).as_bytes());
    let hex: String = digest.iter().take(16).map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// `installCount.toLocaleString()` in en-US: 9,442,581.
fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `ByteSize.formatSize`.
fn format_size(size: u64) -> String {
    const KB: f64 = 1024.;
    let size = size as f64;
    match () {
        _ if size < KB => crate::nls::localize_args("vs/platform/files/common/files#sizeB", "{0}B", &[&size.to_string()]),
        _ if size < KB * KB => crate::nls::localize_args("vs/platform/files/common/files#sizeKB", "{0}KB", &[&format!("{:.2}", size / KB)]),
        _ if size < KB * KB * KB => crate::nls::localize_args("vs/platform/files/common/files#sizeMB", "{0}MB", &[&format!("{:.2}", size / KB / KB)]),
        _ if size < KB * KB * KB * KB => crate::nls::localize_args("vs/platform/files/common/files#sizeGB", "{0}GB", &[&format!("{:.2}", size / KB / KB / KB)]),
        _ => crate::nls::localize_args("vs/platform/files/common/files#sizeTB", "{0}TB", &[&format!("{:.2}", size / KB / KB / KB / KB)]),
    }
}

/// date.ts `fromNow(date, true, true, true)`.
pub fn from_now(date_millis: f64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |elapsed| elapsed.as_millis() as f64);
    from_now_at(date_millis, now)
}

fn from_now_at(date_millis: f64, now: f64) -> String {
    let seconds = ((now - date_millis) / 1000.).round();
    // A date in the future reads "in 5 days", without "ago".
    let future = seconds < -30.;
    let seconds = seconds.abs();
    let (minute, hour, day) = (60., 3600., 86400.);
    let (week, month, year) = (day * 7., day * 30., day * 365.);
    let (value, unit) = match () {
        _ if seconds < minute => (seconds, "second"),
        _ if seconds < hour => ((seconds / minute).round(), "minute"),
        _ if seconds < day => ((seconds / hour).round(), "hour"),
        _ if seconds < week => ((seconds / day).round(), "day"),
        _ if seconds < month => ((seconds / week).round(), "week"),
        _ if seconds < year => ((seconds / month).round(), "month"),
        _ => ((seconds / year).round(), "year"),
    };
    let number = value.to_string();
    let relative = match (unit, value == 1., future) {
        ("second", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.seconds.singular.fullWord", "{0} second", &[&number]),
        ("second", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.seconds.singular.ago.fullWord", "{0} second ago", &[&number]),
        ("second", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.seconds.plural.fullWord", "{0} seconds", &[&number]),
        ("second", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.seconds.plural.ago.fullWord", "{0} seconds ago", &[&number]),
        ("minute", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.minutes.singular.fullWord", "{0} minute", &[&number]),
        ("minute", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.minutes.singular.ago.fullWord", "{0} minute ago", &[&number]),
        ("minute", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.minutes.plural.fullWord", "{0} minutes", &[&number]),
        ("minute", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.minutes.plural.ago.fullWord", "{0} minutes ago", &[&number]),
        ("hour", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.hours.singular.fullWord", "{0} hour", &[&number]),
        ("hour", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.hours.singular.ago.fullWord", "{0} hour ago", &[&number]),
        ("hour", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.hours.plural.fullWord", "{0} hours", &[&number]),
        ("hour", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.hours.plural.ago.fullWord", "{0} hours ago", &[&number]),
        ("day", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.days.singular", "{0} day", &[&number]),
        ("day", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.days.singular.ago", "{0} day ago", &[&number]),
        ("day", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.days.plural", "{0} days", &[&number]),
        ("day", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.days.plural.ago", "{0} days ago", &[&number]),
        ("week", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.weeks.singular.fullWord", "{0} week", &[&number]),
        ("week", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.weeks.singular.ago.fullWord", "{0} week ago", &[&number]),
        ("week", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.weeks.plural.fullWord", "{0} weeks", &[&number]),
        ("week", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.weeks.plural.ago.fullWord", "{0} weeks ago", &[&number]),
        ("month", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.months.singular.fullWord", "{0} month", &[&number]),
        ("month", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.months.singular.ago.fullWord", "{0} month ago", &[&number]),
        ("month", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.months.plural.fullWord", "{0} months", &[&number]),
        ("month", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.months.plural.ago.fullWord", "{0} months ago", &[&number]),
        ("year", true, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.years.singular.fullWord", "{0} year", &[&number]),
        ("year", true, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.years.singular.ago.fullWord", "{0} year ago", &[&number]),
        ("year", false, true) => crate::nls::localize_args("vs/base/common/date#date.fromNow.years.plural.fullWord", "{0} years", &[&number]),
        ("year", false, false) => crate::nls::localize_args("vs/base/common/date#date.fromNow.years.plural.ago.fullWord", "{0} years ago", &[&number]),
        _ => unreachable!(),
    };
    if future { crate::nls::localize_args("vs/base/common/date#date.fromNow.in", "in {0}", &[&relative]) } else { relative }
}

/// The Resources section of a gallery extension; Marketplace only when its store has a page for it.
fn gallery_resources(gallery: &exthost::stores::GalleryExtension) -> Vec<(std::borrow::Cow<'static, str>, &'static str, String)> {
    let mut resources = Vec::new();
    if let Some(repository) = &gallery.repository {
        resources.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#repository"), "Repository"), "repo", repository.clone()));
    }
    if let Some(license) = &gallery.license {
        resources.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#license"), "License"), "link-external", license.uri.clone()));
    }
    if !gallery.detail_link.is_empty() {
        resources.push((localize_key(Some("vs/workbench/contrib/extensions/browser/extensionEditor#Marketplace"), "Marketplace"), "link-external", gallery.detail_link.clone()));
    }
    resources
}

/// A Zed extension's authors, without their email addresses.
fn authors(extension: &Extension) -> Option<String> {
    let authors: Vec<&str> = match (&extension.gallery, &extension.local) {
        (Some(gallery), _) => gallery.authors.iter().map(String::as_str).collect(),
        (None, Some(local)) => local.description[exthost::zed_manifest::MANIFEST_KEY]["authors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect(),
        (None, None) => Vec::new(),
    };
    let names: Vec<&str> = authors.into_iter().map(exthost::stores::zed::author_name).filter(|name| !name.is_empty()).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// The parts of a Zed extension the port leaves out (port/notes.md "Zed extension bridge").
fn not_available(extension: &Extension) -> Option<String> {
    let parts = match (&extension.gallery, &extension.local) {
        (Some(gallery), _) => exthost::zed_manifest::left_out_parts(&gallery.provides),
        (None, Some(local)) => exthost::zed_manifest::left_out_parts(&exthost::zed_manifest::provides(&local.description[exthost::zed_manifest::MANIFEST_KEY])),
        (None, None) => Vec::new(),
    };
    (!parts.is_empty()).then(|| crate::nls::localize_args("rscode/workbench/extensions#notAvailable", "Not available in RSCode: {0}", &[&parts.join(", ")]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions_model::ExtensionState;
    use crate::workbench::editor_groups::{MAIN_PART, tests::{run, workbench_with}};

    fn recorded(workbench: &Workbench, index: usize) -> &RecordedView {
        let mount = workbench.extension_editors[index].webview.as_ref().expect("a mounted markdown pane");
        let MarkdownView::Recorded(view) = &mount.view else { panic!("native webview in a test window") };
        view
    }

    fn event(id: &str, channel: &str, data: Value) -> webview::WebviewEvent {
        webview::WebviewEvent { page_source: None, id: id.into(), channel: channel.into(), data, read: None }
    }

    fn two_extension_pages<'a>(name: &str, cx: &'a mut gpui::TestAppContext) -> (PathBuf, gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
        let (dir, workbench, cx) = workbench_with(name, &[], cx);
        cx.simulate_resize(gpui::size(px(1500.), px(800.)));
        for name in ["first", "second"] {
            let location = dir.join(name);
            std::fs::create_dir(&location).unwrap();
            std::fs::write(location.join("README.md"), format!("# {name} readme")).unwrap();
            std::fs::write(location.join("CHANGELOG.md"), format!("# {name} changelog")).unwrap();
            workbench.update_in(cx, |workbench, window, cx| {
                let id = format!("fixture.{name}");
                let description = json!({ "publisher": "fixture", "name": name, "version": "1.0.0", "isBuiltin": true });
                workbench.extensions_viewlet.installed.push(exthost::scan::ScannedExtension { id: id.clone(), location, description: description.into() });
                let extension = workbench.find_extension(&id).unwrap();
                workbench.open_extension_editor(extension, false, window, cx);
            });
            cx.run_until_parked();
            if name == "first" {
                run(&workbench, "workbench.action.newGroupRight", cx);
            }
        }
        (dir, workbench, cx)
    }

    fn mounted_ids(workbench: &Workbench) -> [String; 2] {
        let groups = workbench.part_groups(MAIN_PART);
        [0, 1].map(|index| {
            let mount = workbench.extension_editors[index].webview.as_ref().expect("each visible pane mounts its markdown");
            assert_eq!(mount.group, groups[index]);
            recorded(workbench, index).id.clone()
        })
    }

    #[gpui::test]
    fn notifications_clip_only_the_visible_readme_webview_under_the_toast(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("notifications-readme", cx);
        let ids = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        workbench.update(cx, |workbench, cx| {
            workbench.notify_warning("Extension message");
            cx.notify();
        });
        cx.run_until_parked();
        let toast = cx.debug_bounds("notification-toasts").unwrap();
        let anchor = cx.all_debug_bounds().into_iter().find(|(id, _)| id == &ids[1]).unwrap().1;
        workbench.read_with(cx, |workbench, _| {
            let frame = anchor.intersect(&workbench.extension_editors[1].page_bounds.get());
            assert!(toast.intersects(&frame));
            assert_eq!(recorded(workbench, 0).placement.applied_hole(), None);
            assert_eq!(recorded(workbench, 1).placement.applied_hole(), Some(toast.intersect(&frame) - frame.origin));
        });
        run(&workbench, "notifications.hideToasts", cx);
        workbench.read_with(cx, |workbench, _| {
            assert_eq!(mounted_ids(workbench), ids);
            assert_eq!(recorded(workbench, 1).placement.applied_hole(), None);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// editorPanes.ts `doInstantiateEditorPane`: each group's active extension keeps its own webview.
    #[gpui::test]
    fn different_extension_details_stay_visible_in_both_groups(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("visible-extension-details", cx);
        let ids = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        assert_ne!(ids[0], ids[1]);
        let anchors = cx.all_debug_bounds();
        let [left, right] = ids.each_ref().map(|id| anchors.iter().find(|(selector, _)| selector == id).expect("the pane places its view").1);
        assert!(left.size.width > px(0.) && left.right() <= right.left() && right.size.width > px(0.));
        workbench.update(cx, |workbench, _| workbench.refresh_extension_editors());
        run(&workbench, "workbench.action.focusFirstEditorGroup", cx);
        assert_eq!(workbench.read_with(cx, |workbench, _| mounted_ids(workbench)), ids);
        run(&workbench, "workbench.action.focusSecondEditorGroup", cx);
        run(&workbench, "workbench.action.toggleMaximizeEditorGroup", cx);
        workbench.read_with(cx, |workbench, _| {
            assert!(workbench.extension_editors[0].webview.is_none());
            assert_eq!(recorded(workbench, 1).id, ids[1]);
        });
        run(&workbench, "workbench.action.toggleMaximizeEditorGroup", cx);
        let restored = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        assert_ne!(restored[0], ids[0]);
        assert_eq!(restored[1], ids[1]);
        run(&workbench, "workbench.action.toggleMaximizedPanel", cx);
        assert!(workbench.read_with(cx, |workbench, _| workbench.extension_editors.iter().all(|editor| editor.webview.is_none())));
        run(&workbench, "workbench.action.toggleMaximizedPanel", cx);
        run(&workbench, "workbench.action.focusSecondEditorGroup", cx);
        let [first, _] = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        run(&workbench, "workbench.action.closeActiveEditor", cx);
        assert_eq!(workbench.read_with(cx, |workbench, _| workbench.extension_editors.len()), 1);
        run(&workbench, "workbench.action.newEmptyEditorWindow", cx);
        assert_eq!(cx.windows().len(), 2);
        workbench.read_with(cx, |workbench, _| {
            assert_ne!(workbench.part_of_group(workbench.editor_group_id()), Some(MAIN_PART));
            assert_eq!(recorded(workbench, 0).id, first, "auxiliary focus leaves the main README mounted");
            assert_eq!(workbench.extension_editors.iter().filter(|editor| editor.webview.is_some()).count(), 1);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// extensionEditor.ts `openMarkdown` can finish after the user closed and reopened the same extension.
    #[gpui::test]
    fn late_markdown_from_a_closed_extension_cannot_replace_the_reopened_page(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("extension-late-markdown", cx);
        let replies = workbench.update_in(cx, |workbench, window, cx| {
            let editor = &mut workbench.extension_editors[1];
            editor.readme = None;
            editor.webview = None;
            [Tab::Details, Tab::Changelog].map(|tab| {
                let (reply, result) = futures::channel::oneshot::channel();
                let fetch = cx.background_executor().spawn(async move { result.await.unwrap() });
                editor.receive_markdown(tab, fetch, window, cx);
                reply
            })
        });
        run(&workbench, "workbench.action.closeActiveEditor", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let extension = workbench.find_extension("fixture.second").unwrap();
            workbench.open_extension_editor(extension, false, window, cx);
        });
        cx.run_until_parked();
        let reopened = workbench.read_with(cx, |workbench, _| recorded(workbench, 1).id.clone());
        for reply in replies {
            reply.send(Ok("old page".into())).unwrap();
        }
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            let editor = &workbench.extension_editors[1];
            assert_eq!(recorded(workbench, 1).id, reopened, "the current README stays mounted");
            assert_eq!(editor.markdown(), Some("# second readme"));
            assert!(editor.changelog.is_none(), "a late result cannot populate a new page's empty cache");
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// extensionEditor.ts `openMarkdown`: a theme change sends styles and re-renders token colors in the same views.
    #[gpui::test]
    fn a_theme_change_refreshes_an_unfocused_readme_and_the_changelog(cx: &mut gpui::TestAppContext) {
        use crate::workbench::themes::SettingTarget;
        let (dir, workbench, cx) = two_extension_pages("extension-theme", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let defaults = exthost::scan::scan_extension(&workbench.app_root.join("extensions/theme-defaults"), true).unwrap();
            workbench.color_themes = crate::theme::color_themes(&[defaults]).unwrap();
            workbench.switch_extension_tab(Path::new("fixture.second"), Tab::Changelog, window, cx);
        });
        cx.run_until_parked();
        let ids = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        for (step, theme) in ["Dark Modern", "Light Modern", "Default High Contrast", "Default High Contrast Light"].into_iter().enumerate() {
            workbench.update(cx, |workbench, cx| workbench.set_color_theme(theme, SettingTarget::Preview, cx));
            cx.run_until_parked();
            workbench.read_with(cx, |workbench, _| {
                assert_eq!(mounted_ids(workbench), ids);
                assert_eq!(workbench.editors.id, workbench.part_groups(MAIN_PART)[1]);
                let css = workbench.tokens_css();
                for (index, text) in ["first readme", "second changelog"].into_iter().enumerate() {
                    let messages = &recorded(workbench, index).messages;
                    assert_eq!(messages.len(), 2 * (step + 1));
                    let [(styles, data), (content, document)] = &messages[step * 2..] else { panic!("missing theme update") };
                    assert_eq!((*styles, *content), ("styles", "content"));
                    assert_eq!(data["themeId"], theme);
                    let html = document["contents"].as_str().unwrap();
                    assert!(html.contains(text) && html.contains(&css), "the markdown and current token colors reach the correct pane");
                    if step == 1 {
                        assert_ne!(messages[1].1["contents"], document["contents"], "light mode replaced the dark token colors");
                    }
                }
            });
        }
        // A tab behind another editor keeps the source, releases its view and mounts in the latest theme.
        run(&workbench, "workbench.action.files.newUntitledFile", cx);
        workbench.update(cx, |workbench, cx| {
            assert!(workbench.extension_editors[1].webview.is_none());
            assert!(workbench.extension_editors[1].markdown().is_some());
            workbench.set_color_theme("Light Modern", SettingTarget::Preview, cx);
        });
        cx.run_until_parked();
        run(&workbench, "workbench.action.closeActiveEditor", cx);
        workbench.read_with(cx, |workbench, _| {
            let current = mounted_ids(workbench);
            assert_eq!(current[0], ids[0]);
            assert_ne!(current[1], ids[1]);
            let messages = &recorded(workbench, 1).messages;
            assert_eq!(messages[0].1["themeId"], "Light Modern");
            let html = messages[1].1["contents"].as_str().unwrap();
            assert!(html.contains("second changelog") && html.contains(&workbench.tokens_css()));
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_readme_key_activates_only_the_pane_with_the_keyboard_and_runs_once(cx: &mut gpui::TestAppContext) {
        use crate::keybindings::{Item, parse_keybinding};
        let (dir, workbench, cx) = two_extension_pages("extension-keys", cx);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let groups = workbench.update(cx, |workbench, _| {
            let calls = calls.clone();
            workbench.commands.register("returnedKey", move |workbench, _, _, _| {
                calls.borrow_mut().push(workbench.editors.id);
                crate::commands::Outcome::done()
            });
            workbench.set_user_keybindings(vec![Item::new(parse_keybinding("ctrl+p"), "returnedKey", None, None, false)]);
            workbench.part_groups(MAIN_PART)
        });
        let [first, second] = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        let key = |id: &str| event(id, "did-keydown", json!({ "key": "p", "code": "KeyP", "keyCode": 80, "ctrlKey": true }));
        workbench.update_in(cx, |workbench, window, cx| {
            // Linux can return a key after the view released the keyboard. Dispatch it without taking the group back.
            workbench.handle_webview_event(event(&first, "did-focus", Value::Null), window, cx);
            workbench.handle_webview_event(key(&first), window, cx);
            assert_eq!(workbench.editors.id, groups[1]);
        });
        cx.run_until_parked();
        assert_eq!(*calls.borrow(), [groups[1]]);
        workbench.update_in(cx, |workbench, window, cx| {
            // The first key can overtake did-focus. The keybinding must already see the first group.
            recorded(workbench, 0).keyboard.set(true);
            workbench.handle_webview_event(key(&first), window, cx);
            assert_eq!(workbench.editors.id, groups[0]);
            assert!(window.focused(cx).is_none());
            workbench.handle_webview_event(event(&second, "did-focus", Value::Null), window, cx);
            assert_eq!(workbench.editors.id, groups[0], "the other view cannot take focus");
        });
        cx.run_until_parked();
        assert_eq!(*calls.borrow(), [groups[1], groups[0]]);
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.switch_extension_tab(Path::new("fixture.first"), Tab::Features, window, cx);
            workbench.handle_webview_event(key(&first), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(*calls.borrow(), [groups[1], groups[0]], "a key queued by a disposed view is ignored");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_native_press_keeps_the_keyboard_until_gpui_takes_focus_back(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("extension-focus", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let groups = workbench.part_groups(MAIN_PART);
            let [first, second] = mounted_ids(workbench);
            window.focus(&workbench.editor_focus, cx);
            workbench.update_extension_editor_webviews(window, cx);
            recorded(workbench, 0).keyboard.set(true);
            workbench.update_extension_editor_webviews(window, cx);
            assert!(recorded(workbench, 0).keyboard.get(), "a render before did-focus must not release the keyboard");
            assert!(window.focused(cx).is_none());
            workbench.handle_webview_event(event(&first, "did-focus", Value::Null), window, cx);
            assert_eq!(workbench.editors.id, groups[0]);
            window.focus(&workbench.editor_focus, cx);
            // The page can report focus before GPUI draws the focused element again.
            workbench.handle_webview_event(event(&first, "did-focus", Value::Null), window, cx);
            assert!(!recorded(workbench, 0).keyboard.get());
            assert!(workbench.editor_focus.is_focused(window));
            workbench.update_extension_editor_webviews(window, cx);
            recorded(workbench, 1).keyboard.set(true);
            workbench.extension_editor_gpui_press(window, cx);
            workbench.handle_webview_event(event(&second, "did-focus", Value::Null), window, cx);
            assert!(!recorded(workbench, 1).keyboard.get(), "another press on the same GPUI handle takes the keyboard back");
            assert!(workbench.editor_focus.is_focused(window));
            assert_eq!(workbench.editors.id, groups[0]);
            // A new native press before the next render must not inherit the earlier GPUI press.
            recorded(workbench, 1).keyboard.set(true);
            workbench.handle_webview_event(event(&second, "did-focus", Value::Null), window, cx);
            assert_eq!(workbench.editors.id, groups[1]);
            assert!(window.focused(cx).is_none());
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// WebView2 reports GotFocus before the host page polls for `did-focus`. Either a render or the event
    /// handler can be first to observe who took the keyboard last.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn webview2_readme_respects_the_latest_native_or_gpui_focus_request(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("extension-webview2-focus", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            let groups = workbench.part_groups(MAIN_PART);
            let [first, _] = mounted_ids(workbench);
            let got_focus = Rc::new(Cell::new(None));
            let keyboard = Rc::new(Cell::new(false));
            let view = Webview::for_focus_test(&first, got_focus.clone(), keyboard.clone());
            let recorded = std::mem::replace(&mut workbench.extension_editors[0].webview.as_mut().unwrap().view, MarkdownView::Native(view));
            for render_first in [false, true] {
                workbench.focus_group(groups[1], window, cx);
                workbench.update_extension_editor_webviews(window, cx);
                assert!(workbench.editor_focus.is_focused(window));

                // GPUI moves to Explorer, then the user clicks the README before GPUI draws Explorer's focus.
                window.focus(&workbench.explorer.focus, cx);
                keyboard.set(true);
                got_focus.set(Some(window.focus_request_generation()));
                if render_first {
                    workbench.update_extension_editor_webviews(window, cx);
                    assert!(keyboard.get() && window.focused(cx).is_none());
                }
                workbench.handle_webview_event(event(&first, "did-focus", Value::Null), window, cx);
                assert!(keyboard.get() && window.focused(cx).is_none());
                assert_eq!(got_focus.get(), None);
                assert_eq!(workbench.editors.id, groups[0]);

                workbench.focus_group(groups[1], window, cx);
                workbench.update_extension_editor_webviews(window, cx);
                assert!(workbench.editor_focus.is_focused(window) && !keyboard.get());
                // Another native press, then a programmatic request for the already focused GPUI handle.
                keyboard.set(true);
                got_focus.set(Some(window.focus_request_generation()));
                window.focus(&workbench.editor_focus, cx);
                if render_first {
                    workbench.update_extension_editor_webviews(window, cx);
                    assert!(workbench.editor_focus.is_focused(window) && !keyboard.get());
                }
                workbench.handle_webview_event(event(&first, "did-focus", Value::Null), window, cx);
                assert!(workbench.editor_focus.is_focused(window) && !keyboard.get());
                assert_eq!(got_focus.get(), None);
                assert_eq!(workbench.editors.id, groups[1]);
            }
            workbench.extension_editors[0].webview.as_mut().unwrap().view = recorded;
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two pages that share a scroll position measure it in turn, and windows of different sizes then never stop drawing.
    #[gpui::test]
    fn each_visible_page_scrolls_its_own_body(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("extension-body-scroll", cx);
        for tab in [Tab::Details, Tab::Features] {
            workbench.update(cx, |workbench, cx| {
                for editor in &mut workbench.extension_editors {
                    editor.tab = tab;
                }
                for extension in &mut workbench.extensions_viewlet.installed {
                    std::sync::Arc::make_mut(&mut extension.description)["activationEvents"] = json!(["onLanguage:rust"]);
                }
                cx.notify();
            });
            cx.run_until_parked();
            workbench.read_with(cx, |workbench, _| {
                let groups = workbench.part_groups(MAIN_PART);
                let bodies = [0, 1].map(|index| workbench.list_scroller(ListId::ExtensionBody(groups[index])).bounds());
                assert!(bodies[0].size.width > px(0.) && bodies[0].right() <= bodies[1].left(), "{tab:?}: {bodies:?}");
            });
        }
        run(&workbench, "workbench.action.moveEditorToNewWindow", cx);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[gpui::test]
    fn a_main_redraw_cannot_consume_or_release_an_auxiliary_readme_click(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = two_extension_pages("extension-auxiliary-focus", cx);
        let main = cx.update(|window, _| window.window_handle());
        run(&workbench, "workbench.action.moveEditorToNewWindow", cx);
        let auxiliary = workbench.read_with(cx, |workbench, _| workbench.group_window(workbench.editor_group_id()).unwrap());
        assert_ne!(main, auxiliary);
        // Keep both windows in one event turn so no intervening auxiliary paint consumes GotFocus.
        auxiliary.update(cx, |_, window, cx| {
            main.update(cx, |_, main_window, cx| {
                workbench.update(cx, |workbench, cx| {
                    workbench.update_extension_editor_webviews(main_window, cx);
                    let mount = workbench.extension_editors[1].webview.as_mut().unwrap();
                    let id = mount.view.id().to_owned();
                    let got_focus = Rc::new(Cell::new(None));
                    let keyboard = Rc::new(Cell::new(false));
                    let page = Webview::for_focus_test(&id, got_focus.clone(), keyboard.clone());
                    page.view().test_window.set(Some(auxiliary));
                    mount.view = MarkdownView::Native(page);
                    for same_generation in [true, false] {
                        main_window.focus(&workbench.editor_focus, cx);
                        window.focus(&workbench.editor_focus, cx);
                        let common = main_window.focus_request_generation().max(window.focus_request_generation());
                        for _ in window.focus_request_generation()..common {
                            window.focus(&workbench.editor_focus, cx);
                        }
                        for _ in main_window.focus_request_generation()..common {
                            main_window.focus(&workbench.editor_focus, cx);
                        }
                        if !same_generation {
                            main_window.focus(&workbench.editor_focus, cx);
                        }
                        let generation = window.focus_request_generation();
                        assert_eq!(main_window.focus_request_generation() == generation, same_generation);
                        got_focus.set(Some(generation));
                        keyboard.set(true);
                        workbench.update_extension_editor_webviews(main_window, cx);
                        assert_eq!(got_focus.get(), Some(generation));
                        assert!(keyboard.get() && workbench.editor_focus.is_focused(main_window));
                        workbench.handle_webview_event(event(&id, "did-focus", Value::Null), window, cx);
                        assert!(got_focus.get().is_none() && window.focused(cx).is_none());
                        workbench.update_extension_editor_webviews(main_window, cx);
                        workbench.extension_editor_gpui_press(main_window, cx);
                        assert!(keyboard.get() && workbench.editor_focus.is_focused(main_window));
                        window.focus(&workbench.editor_focus, cx);
                        let page = workbench.extension_editors[1].webview.as_ref().unwrap().view.native().unwrap();
                        super::super::webview_panels::sync_auxiliary_webview(page, false, window, cx);
                        assert!(!keyboard.get(), "the owning window can still reclaim focus");
                    }
                });
            }).unwrap();
        }).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[gpui::test]
    fn replacing_a_readme_cancels_its_deferred_key_without_another_focus_request(cx: &mut gpui::TestAppContext) {
        use crate::keybindings::{Item, parse_keybinding};
        let (dir, workbench, cx) = two_extension_pages("extension-deferred-key", cx);
        let calls = Rc::new(Cell::new(0));
        let (events, mut queue) = futures::channel::mpsc::unbounded();
        let key = r#"{"channel":"did-keydown","data":{"key":"p","code":"KeyP","keyCode":80,"ctrlKey":true}}"#;
        workbench.update_in(cx, |workbench, window, cx| {
            let calls = calls.clone();
            workbench.commands.register("returnedKey", move |_, _, _, _| {
                calls.set(calls.get() + 1);
                crate::commands::Outcome::done()
            });
            workbench.set_user_keybindings(vec![Item::new(parse_keybinding("ctrl+p"), "returnedKey", None, None, false)]);
            window.focus(&workbench.editor_focus, cx);
            let generation = window.focus_request_generation();
            let page = Webview::for_event_test("extension-editor-old", window, events.clone());
            page.receive_for_test(key);
            workbench.extension_editors[1].webview.as_mut().unwrap().view = MarkdownView::Native(page);
            workbench.handle_webview_event(queue.try_recv().unwrap(), window, cx);
            assert!(window.focused(cx).is_none(), "the mount accepted the key before replacement");
            let replacement = Webview::for_event_test("extension-editor-new", window, events);
            workbench.extension_editors[1].webview.as_mut().unwrap().view = MarkdownView::Native(replacement);
            assert_eq!(window.focus_request_generation(), generation);
        });
        cx.run_until_parked();
        assert_eq!(calls.get(), 0, "the old key was already dequeued when its page closed");
        workbench.update_in(cx, |workbench, window, cx| {
            let page = workbench.extension_editors[1].webview.as_ref().unwrap().view.native().unwrap();
            page.receive_for_test(key);
            workbench.handle_webview_event(queue.try_recv().unwrap(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.get(), 1, "only the current README's key reaches the binding");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two narrow extension pages with headers taller than half the viewport (extensionEditor.ts `layoutPage`).
    fn scrollable_extension_pages<'a>(name: &str, cx: &'a mut gpui::TestAppContext) -> (PathBuf, gpui::Entity<Workbench>, &'a mut gpui::VisualTestContext) {
        let (dir, workbench, cx) = two_extension_pages(name, cx);
        cx.simulate_resize(gpui::size(px(800.), px(600.)));
        workbench.update(cx, |workbench, cx| {
            for extension in &mut workbench.extensions_viewlet.installed {
                std::sync::Arc::make_mut(&mut extension.description)["description"] = json!("Describes at length what the extension does and how it does it. ".repeat(10));
            }
            workbench.set_part_hidden(super::super::layout::Part::SideBar, true, cx);
            cx.notify();
        });
        cx.run_until_parked();
        (dir, workbench, cx)
    }

    /// extensionEditor.test.ts `scrollsPageDown` and `onDidWheel` apply to the page under the pointer.
    #[gpui::test]
    fn an_unfocused_extension_page_scrolls_only_its_own_header(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = scrollable_extension_pages("extension-wheel", cx);
        let (active, first, page) = workbench.read_with(cx, |workbench, _| {
            (workbench.part_groups(MAIN_PART)[1], recorded(workbench, 0).id.clone(), workbench.extension_editors[0].page_bounds.get())
        });
        let position = page.origin + point(px(40.), px(40.));
        cx.simulate_event(ScrollEvent { position, delta: ScrollDelta::Pixels(point(px(0.), px(-10000.))), ..ScrollEvent::default() });
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            assert_eq!(workbench.editors.id, active);
            assert!(workbench.extension_editors[0].page.offset().y < px(0.));
            assert_eq!(workbench.extension_editors[1].page.offset().y, px(0.));
            workbench.handle_webview_event(event(&first, "did-scroll-wheel", json!({ "deltaMode": 0, "deltaY": -10000 })), window, cx);
            assert_eq!(workbench.extension_editors[0].page.offset().y, px(0.));
            assert_eq!(workbench.editors.id, active);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn a_hidden_or_replaced_readme_cannot_click_scroll_or_focus(cx: &mut gpui::TestAppContext) {
        let (dir, workbench, cx) = scrollable_extension_pages("extension-hidden", cx);
        let clicks = Rc::new(Cell::new(0));
        let [first, _] = workbench.read_with(cx, |workbench, _| mounted_ids(workbench));
        let click = || event(&first, "did-click-link", json!({ "uri": "command:update.showCurrentReleaseNotes" }));
        let scroll = || event(&first, "did-scroll", json!({ "scrollYPercentage": 0.5 }));
        let wheel = || event(&first, "did-scroll-wheel", json!({ "deltaMode": 0, "deltaY": -1000 }));
        workbench.update_in(cx, |workbench, window, cx| {
            let clicks = clicks.clone();
            workbench.commands.register("update.showCurrentReleaseNotes", move |_, _, _, _| {
                clicks.set(clicks.get() + 1);
                crate::commands::Outcome::done()
            });
            // A wheel over an unfocused README scrolls only its own header and does not change the active group.
            let active = workbench.editors.id;
            for editor in &workbench.extension_editors {
                editor.page.set_offset(point(px(0.), px(-40.)));
            }
            workbench.handle_webview_event(wheel(), window, cx);
            assert_eq!(workbench.extension_editors[0].page.offset().y, px(0.));
            assert_eq!(workbench.extension_editors[1].page.offset().y, px(-40.));
            assert_eq!(workbench.editors.id, active);
            workbench.handle_webview_event(click(), window, cx);
            workbench.handle_webview_event(scroll(), window, cx);
            assert!(!workbench.extension_editors[0].webview.as_ref().unwrap().at_start);
        });
        cx.run_until_parked();
        assert_eq!(clicks.get(), 1);
        let ignored = |workbench: &mut Workbench, window: &mut Window, cx: &mut Context<Workbench>| {
            let active = workbench.editors.id;
            workbench.extension_editors[0].page.set_offset(point(px(0.), px(-40.)));
            workbench.extension_editors[0].webview.as_mut().unwrap().at_start = true;
            recorded(workbench, 0).keyboard.set(true);
            for message in [click(), wheel(), scroll(), event(&first, "did-focus", Value::Null)] {
                workbench.handle_webview_event(message, window, cx);
            }
            assert_eq!(workbench.editors.id, active);
            assert_eq!(workbench.extension_editors[0].page.offset().y, px(-40.));
            assert!(workbench.extension_editors[0].webview.as_ref().unwrap().at_start);
            recorded(workbench, 0).keyboard.set(false);
        };
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.skip_dialogs = false;
            workbench.open_settings_editor(None, None, window, cx);
            assert!(workbench.modal_group_open());
            ignored(workbench, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(clicks.get(), 1);
        workbench.update_in(cx, |workbench, window, cx| workbench.close_modal_group(window, cx));
        cx.run_until_parked();
        run(&workbench, "workbench.action.focusSecondEditorGroup", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            // The group is already hidden but the old view is still mounted until the next render.
            drop(workbench.execute_command("workbench.action.toggleMaximizeEditorGroup", vec![], window, cx));
            ignored(workbench, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(clicks.get(), 1);
        run(&workbench, "workbench.action.toggleMaximizeEditorGroup", cx);
        workbench.update_in(cx, |workbench, window, cx| {
            assert_ne!(recorded(workbench, 0).id, first);
            ignored(workbench, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(clicks.get(), 1, "messages queued by the previous mount cannot reach its replacement");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_marketplace_resource_needs_a_store_page() {
        let gallery = exthost::stores::GalleryExtension { repository: Some("https://github.com/pub/ext".into()), detail_link: "https://open-vsx.org/extension/pub/ext".into(), ..Default::default() };
        let labels = |gallery: &exthost::stores::GalleryExtension| gallery_resources(gallery).into_iter().map(|(label, _, _)| label).collect::<Vec<_>>();
        assert_eq!(labels(&gallery), ["Repository", "Marketplace"]);
        assert_eq!(labels(&exthost::stores::GalleryExtension { detail_link: String::new(), ..gallery }), ["Repository"]);
    }

    #[test]
    fn formats_counts_sizes_and_dates() {
        assert_eq!(group_thousands(9442581), "9,442,581");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(2048), "2.00KB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 * 1024), "3.00TB");
        let day = 86_400_000.;
        let now = 1_000_000_000_000.;
        assert_eq!(from_now_at(now - 5. * day, now), "5 days ago");
        assert_eq!(from_now_at(now - 1. * day, now), "1 day ago");
        assert_eq!(from_now_at(now - 7. * 365. * day, now), "7 years ago");
        assert_eq!(from_now_at(now - 10_000., now), "10 seconds ago");
    }

    #[test]
    fn a_builtin_readme_keeps_its_command_links() {
        let readme = "[notes](command:update.showCurrentReleaseNotes)";
        let rendered = |sanitizer| render_markdown_document(readme, sanitizer, |code, _| code.to_owned());
        assert!(rendered(&BUILTIN_README_SANITIZER).contains("href=\"command:update.showCurrentReleaseNotes\""));
        assert!(!rendered(&README_SANITIZER).contains("href=\"command:"));
    }

    #[gpui::test]
    fn a_builtin_readme_link_runs_only_show_release_notes(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let click = |workbench: &gpui::Entity<Workbench>, builtin: bool, cx: &mut gpui::VisualTestContext| {
            let markdown = exthost::scan::scan_extension(&app_root.join("extensions/markdown-language-features"), builtin).unwrap();
            workbench.update_in(cx, |workbench, window, cx| {
                workbench.extensions_viewlet.installed = vec![markdown];
                let extension = workbench.find_extension("vscode.markdown-language-features").unwrap();
                workbench.open_extension_editor(extension, false, window, cx);
            });
            cx.run_until_parked();
            workbench.update_in(cx, |workbench, window, cx| {
                let id = recorded(workbench, 0).id.clone();
                for link in ["command:update.showCurrentReleaseNotes", "command:workbench.action.togglePanel"] {
                    workbench.handle_webview_event(event(&id, "did-click-link", json!({ "uri": link })), window, cx);
                }
            });
            cx.run_until_parked();
        };
        workbench.update(cx, |workbench, _| {
            for command in ["update.showCurrentReleaseNotes", "workbench.action.togglePanel"] {
                let ran = ran.clone();
                workbench.commands.register(command, move |_, _, _, _| {
                    ran.borrow_mut().push(command);
                    crate::commands::Outcome::done()
                });
            }
        });
        click(&workbench, false, cx);
        assert!(ran.borrow().is_empty(), "an installed extension's readme runs no command");
        click(&workbench, true, cx);
        assert_eq!(*ran.borrow(), ["update.showCurrentReleaseNotes"]);
    }

    #[gpui::test]
    fn auto_update_can_be_unchecked_before_installing_a_marketplace_extension(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.simulate_resize(gpui::size(px(900.), px(600.)));

        let gallery = exthost::stores::GalleryExtension { id: "Pub.Ext".into(), name: "ext".into(), display_name: "Extension".into(), publisher: "Pub".into(), ..Default::default() };
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.update_setting("extensions.autoUpdate", json!(true));
            assert!(workbench.find_extension(&gallery.id).is_none(), "the extension is absent from installed and Marketplace results");
            let extension = workbench.gallery_extension(&gallery, &[]);
            assert_eq!(extension.state, ExtensionState::Uninstalled);
            workbench.open_extension_editor(extension, false, window, cx);
        });
        cx.run_until_parked();

        let checkbox = cx.debug_bounds("extension-auto-update").expect("the editor shows Auto Update before installation");
        let auto_update_enabled = |cx: &mut gpui::VisualTestContext| {
            workbench.read_with(cx, |workbench, _| workbench.is_auto_update_enabled_for(&workbench.find_extension(&gallery.id).unwrap()))
        };
        assert!(auto_update_enabled(cx));
        cx.simulate_click(checkbox.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert!(!auto_update_enabled(cx));
        workbench.read_with(cx, |workbench, _| {
            let storage = workbench.profile_storage.lock().unwrap();
            assert_eq!(storage.get("extensions.autoUpdate"), Some(r#"["-pub.ext"]"#));
        });
    }

    #[gpui::test]
    fn extension_editor_webview_is_covered_while_modal_settings_is_open(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let installed = exthost::scan::ScannedExtension {
            id: "test.ext".into(),
            location: app_root.join("extensions/theme-defaults"),
            description: json!({ "name": "ext", "publisher": "test", "version": "1.0.0" }).into(),
        };
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.extensions_viewlet.installed = vec![installed];
            let extension = workbench.find_extension("test.ext").unwrap();
            workbench.open_extension_editor(extension, false, window, cx);
        });
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert!(!workbench.modal_group_open());
            assert!(!workbench.extension_editor_webview_covered());
        });
        let grid = workbench.read_with(cx, |workbench, _| workbench.editors.id);
        workbench.update_in(cx, |workbench, window, cx| workbench.open_settings_editor(None, None, window, cx));
        cx.run_until_parked();
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.with_group(grid, |workbench| {
                assert!(workbench.modal_group_open());
                assert_eq!(workbench.editors.active().unwrap().document().scheme, EXTENSION_EDITOR_SCHEME);
                workbench.update_extension_editor_webviews(window, cx);
                assert!(workbench.extension_editor_webview_covered());
            });
        });
        workbench.update_in(cx, |workbench, window, cx| workbench.close_modal_group(window, cx));
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert!(!workbench.modal_group_open());
            assert!(!workbench.extension_editor_webview_covered());
        });
    }

    /// The Settings feature of Markdown Language Features in an editor 900px wide, the side bar hidden; with its count of features.
    fn show_markdown_settings_feature(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext, usize) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.simulate_resize(gpui::size(px(900.), px(600.)));
        let markdown = exthost::scan::scan_extension(&app_root.join("extensions/markdown-language-features"), true).unwrap();
        let features = extension_features::features(&markdown.description, false);
        let settings = features.iter().position(|(id, _)| *id == "configuration").expect("the extension has settings");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.extensions_viewlet.installed = vec![markdown];
            let extension = workbench.find_extension("vscode.markdown-language-features").unwrap();
            workbench.open_extension_editor(extension, false, window, cx);
            let path = workbench.extension_editors[0].path.clone();
            workbench.switch_extension_tab(&path, Tab::Features, window, cx);
            workbench.extension_editors[0].feature = settings;
            workbench.set_part_hidden(super::super::layout::Part::SideBar, true, cx);
        });
        cx.run_until_parked();
        (workbench, cx, features.len())
    }

    /// extensionEditor.test.ts "wraps the long words of the tables of the Features tab when they would hide columns"
    /// (#351603): in a narrow editor, the Settings table of Markdown Language Features keeps every column in view.
    #[gpui::test]
    fn the_features_tab_fits_its_table_to_a_narrow_editor(cx: &mut gpui::TestAppContext) {
        let (_workbench, cx, _) = show_markdown_settings_feature(cx);
        let content = cx.debug_bounds("feature-content").expect("the Features tab draws the feature");
        for (column, selector) in ["feature-header-0", "feature-header-1", "feature-header-2"].into_iter().enumerate() {
            let header = cx.debug_bounds(selector).expect("the table draws its header");
            assert!(header.right() <= content.right(), "column {column} ends at {:?}, past the feature at {:?}", header.right(), content.right());
        }
    }

    /// extensionEditor.test.ts "shows the whole labels of the list of features of the Features tab next to the feature
    /// that it shows" (#351760): every row is as wide as `.features-list-measure` measures its label, 44px of padding with it.
    #[gpui::test]
    fn the_features_list_shows_its_whole_labels(cx: &mut gpui::TestAppContext) {
        let (_workbench, cx, count) = show_markdown_settings_feature(cx);
        for index in 0..count {
            let row = cx.debug_bounds(format!("feature-row-{index}").leak()).expect("the list draws every feature");
            let label = cx.debug_bounds(format!("feature-label-{index}").leak()).expect("the row draws its label");
            assert!(row.size.width >= label.size.width + px(44.), "feature {index}'s row is {:?} wide for a label {:?} wide", row.size.width, label.size.width);
        }
    }

    /// An extension with a long description in an editor `width` wide and 600px high, the side bar hidden.
    fn show_long_description(cx: &mut gpui::TestAppContext, width: f32) -> (gpui::Entity<Workbench>, &mut gpui::VisualTestContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        cx.simulate_resize(gpui::size(px(width), px(600.)));
        let mut markdown = exthost::scan::scan_extension(&app_root.join("extensions/markdown-language-features"), true).unwrap();
        std::sync::Arc::make_mut(&mut markdown.description)["description"] = json!("Describes at length what the extension does and how it does it. ".repeat(10));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.extensions_viewlet.installed = vec![markdown];
            let extension = workbench.find_extension("vscode.markdown-language-features").unwrap();
            workbench.open_extension_editor(extension, false, window, cx);
            workbench.set_part_hidden(super::super::layout::Part::SideBar, true, cx);
        });
        cx.run_until_parked();
        (workbench, cx)
    }

    #[gpui::test]
    fn finishing_the_readme_preserves_an_unchanged_header_selection(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = show_long_description(cx, 1024.);
        let start = cx.debug_bounds("extension-description").unwrap().origin + point(px(0.5), px(2.));
        let end = start + point(px(85.), px(0.));
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
        let selected = workbench.read_with(cx, |workbench, _| workbench.text_selection.to_text());
        assert!(!selected.is_empty());
        workbench.update_in(cx, |workbench, window, cx| {
            let editor = &mut workbench.extension_editors[0];
            let path = editor.path.clone();
            editor.readme = None;
            workbench.load_extension_markdown(&path, Tab::Details, window, cx);
        });
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert!(matches!(workbench.extension_editors[0].readme.as_ref(), Some(Ok(_))));
            assert_eq!(workbench.text_selection.to_text(), selected);
        });
    }

    #[gpui::test]
    fn extension_details_copy_the_selected_text(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = show_long_description(cx, 1800.);
        workbench.update_in(cx, |workbench, _, cx| {
            let manifest = std::sync::Arc::make_mut(&mut workbench.extensions_viewlet.installed[0].description);
            manifest["description"] = json!("A synthetic description.");
            manifest["installedTimestamp"] = json!(1700000000000u64);
            workbench.extension_editors[0].readme = Some(Err(()));
            workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), Path::new(env!("VSCODE_SRC")).join("no-user-keybindings.json"));
            cx.notify();
        });
        cx.run_until_parked();
        for (selector, expected) in [("extension-description", "A synthetic description."), ("extension-info-0", "vscode.markdown-language-features"), ("extension-markdown-fallback", "No README available."), ("extension-label-1", "Last Updated")] {
            if selector == "extension-label-1" {
                cx.simulate_resize(gpui::size(px(620.), px(600.)));
                cx.run_until_parked();
            }
            let bounds = cx.debug_bounds(selector).expect("the text is visible");
            let start = bounds.origin + point(px(0.5), px(2.));
            let end = bounds.bottom_right() - point(px(1.), px(2.));
            let none = gpui::Modifiers::none();
            cx.simulate_mouse_down(start, MouseButton::Left, none);
            cx.simulate_mouse_move(end, MouseButton::Left, none);
            cx.simulate_mouse_up(end, MouseButton::Left, none);
            cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" });
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(expected), "{selector}");
        }
        workbench.update_in(cx, |workbench, window, cx| {
            let path = workbench.extension_editors[0].path.clone();
            workbench.switch_extension_tab(&path, Tab::Features, window, cx);
            assert!(workbench.text_selection.to_text().is_empty());
        });

        cx.simulate_resize(gpui::size(px(1800.), px(600.)));
        cx.run_until_parked();
        let part_renders = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| drop(window.draw(cx)));
            workbench.read_with(cx, |workbench, cx| {
                use super::super::{layout::Part, part_view::CachedPart};
                [CachedPart::Grid(Part::Editor), CachedPart::StatusBar].map(|part| workbench.part_view_entity(part).unwrap().read(cx).renders)
            })
        };
        let description = cx.debug_bounds("extension-description").unwrap();
        let start = description.origin + point(px(0.5), px(2.));
        let end = description.bottom_right() - point(px(1.), px(2.));
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.run_until_parked();
        let before = part_renders(cx);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.run_until_parked();
        let after = part_renders(cx);
        assert!(after[0] > before[0], "the selected text redraws");
        assert_eq!(after[1], before[1], "drag leaves the status bar cached");
        cx.simulate_mouse_up(end, MouseButton::Left, none);

        let selected = |cx: &mut gpui::VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.text_selection.to_text());
        assert_eq!(selected(cx), "A synthetic description.");
        workbench.update_in(cx, |workbench, _, cx| {
            workbench.extensions_viewlet.builtins = workbench.extensions_viewlet.installed.clone();
            workbench.refresh_extensions_views(cx);
        });
        cx.run_until_parked();
        assert_eq!(selected(cx), "A synthetic description.", "unchanged metadata preserves the selection");
        workbench.update_in(cx, |workbench, _, cx| {
            std::sync::Arc::make_mut(&mut workbench.extensions_viewlet.builtins[0].description)["description"] = json!("A replacement description.");
            workbench.refresh_extensions_views(cx);
        });
        cx.run_until_parked();
        assert!(selected(cx).is_empty(), "rescan must not copy stale offsets from the replacement description");
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
        assert!(!selected(cx).is_empty());
        workbench.update_in(cx, |workbench, _, cx| {
            let id = "vscode.markdown-language-features".to_owned();
            workbench.extensions_viewlet.gallery.insert(id.clone(), GalleryExtension { id, store: "disabled-fixture".into(), description: "Gallery description.".into(), ..GalleryExtension::default() });
            workbench.refresh_extensions_views(cx);
        });
        cx.run_until_parked();
        assert!(selected(cx).is_empty(), "the gallery description replaces the old selectable text");
        let description = cx.debug_bounds("extension-description").unwrap();
        let start = description.origin + point(px(0.5), px(2.));
        let end = description.bottom_right() - point(px(1.), px(2.));
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
        assert_eq!(selected(cx), "Gallery description.");
        workbench.update_in(cx, |workbench, _, cx| workbench.stores_changed(cx));
        cx.run_until_parked();
        assert!(selected(cx).is_empty(), "removed gallery text must not select its local replacement");
        let description = cx.debug_bounds("extension-description").unwrap();
        let start = description.origin + point(px(0.5), px(2.));
        let end = description.bottom_right() - point(px(1.), px(2.));
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
        assert_eq!(selected(cx), "A replacement description.");
        let model = workbench.update_in(cx, |workbench, _, cx| {
            let model = workbench.editors.pane_editor().unwrap().model_id;
            workbench.extensions_viewlet.builtins.clear();
            workbench.refresh_extensions_views(cx);
            model
        });
        cx.run_until_parked();
        workbench.read_with(cx, |workbench, _| {
            assert_eq!(workbench.editors.pane_editor().map(|pane| pane.model_id), Some(model));
            assert!(workbench.find_extension("vscode.markdown-language-features").is_none());
            assert!(workbench.text_selection.to_text().is_empty(), "a still-open tab cannot copy a removed extension");
        });
    }

    /// A wheel near the bottom right of the page: over the side panel of the Details tab, or the header that hides it.
    fn wheel_over_page(cx: &mut gpui::VisualTestContext, x: f32, y: f32) {
        let page = cx.debug_bounds("extension-editor-page").expect("the editor draws its page");
        let position = point(page.right() - px(40.), page.bottom() - px(40.));
        cx.simulate_event(ScrollEvent { position, delta: ScrollDelta::Pixels(point(px(x), px(y))), ..ScrollEvent::default() });
        cx.run_until_parked();
    }

    /// extensionEditor.test.ts "scrolls when its header takes more than half of it, such as when narrow editors wrap the
    /// description, and scrolling down, even over the content of a tab, scrolls the header out of view first to show the
    /// tabs in the whole editor, while leaving horizontal scrolling to the content".
    #[gpui::test]
    fn the_page_scrolls_its_header_away_when_it_takes_more_than_half_of_it(cx: &mut gpui::TestAppContext) {
        let mut shown = Vec::new();
        for width in [400., 1400.] {
            let (workbench, cx) = show_long_description(cx, width);
            let wheel = |cx: &mut gpui::VisualTestContext, x: f32, y: f32| {
                wheel_over_page(cx, x, y);
                workbench.read_with(cx, |workbench, _| workbench.extension_editors[0].page.offset().y)
            };
            // Like a horizontal swipe on a trackpad, which moves slightly down too.
            let leaves_horizontal_scrolling = wheel(cx, -10000., -1.) == px(0.);
            let scrolls = wheel(cx, 0., -10000.) < px(0.);
            let page = cx.debug_bounds("extension-editor-page").unwrap();
            let tabs = cx.debug_bounds("extension-editor-body").unwrap();
            shown.push((width, leaves_horizontal_scrolling, scrolls, tabs.top() == page.top() && tabs.size.height == page.size.height));
        }
        assert_eq!(shown, [(400., true, true, true), (1400., true, false, false)]);
    }

    /// The same test, over the content of a tab that can scroll: the Settings table of the Features tab, once the page
    /// scrolled it into view.
    #[gpui::test]
    fn scrolling_down_over_a_tab_scrolls_the_header_away_first(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = show_long_description(cx, 400.);
        workbench.update_in(cx, |workbench, window, cx| {
            let path = workbench.extension_editors[0].path.clone();
            workbench.switch_extension_tab(&path, Tab::Features, window, cx);
            let manifest = &workbench.extensions_viewlet.installed[0].description;
            workbench.extension_editors[0].feature = extension_features::features(manifest, false).iter().position(|(id, _)| *id == "configuration").unwrap();
        });
        cx.run_until_parked();
        let header = workbench.read_with(cx, |workbench, _| workbench.extension_editors[0].header_bounds.get().size.height);
        wheel_over_page(cx, 0., -(f32::from(header) - 40.) * 40. / 50.);
        let detail = cx.debug_bounds("feature-content").expect("the page shows the feature");
        assert!(detail.top() < cx.debug_bounds("extension-editor-page").unwrap().bottom() - px(60.), "the feature is under the pointer");
        wheel_over_page(cx, 0., -40.);
        let (page, feature) = workbench.read_with(cx, |workbench, _| (workbench.extension_editors[0].page.offset().y, workbench.scrollable_handle("feature-detail").offset().y));
        assert_eq!((page, feature), (-header, px(0.)), "the page scrolls before the feature's table");
    }

    /// extensionEditor.test.ts "leaves scrolling down over the webview of a README to the README, rather than also
    /// scrolling its header out of view": only a wheel up from the start of the README scrolls the page.
    #[gpui::test]
    fn a_wheel_over_the_readme_scrolls_the_page_only_up_from_its_start(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = show_long_description(cx, 400.);
        let id = workbench.read_with(cx, |workbench, _| recorded(workbench, 0).id.clone());
        let readme_wheel = |cx: &mut gpui::VisualTestContext, channel: &str, data: Value| {
            workbench.update_in(cx, |workbench, window, cx| workbench.handle_webview_event(event(&id, channel, data), window, cx));
            cx.run_until_parked();
            workbench.read_with(cx, |workbench, _| workbench.extension_editors[0].page.offset().y)
        };
        let down = readme_wheel(cx, "did-scroll-wheel", json!({ "deltaMode": 0, "deltaX": 0, "deltaY": 10000 }));
        wheel_over_page(cx, 0., -10000.);
        readme_wheel(cx, "did-scroll", json!({ "scrollYPercentage": 0.5 }));
        let up_inside = readme_wheel(cx, "did-scroll-wheel", json!({ "deltaMode": 0, "deltaX": 0, "deltaY": -10000 }));
        readme_wheel(cx, "did-scroll", json!({ "scrollYPercentage": 0 }));
        let up_from_start = readme_wheel(cx, "did-scroll-wheel", json!({ "deltaMode": 0, "deltaX": 0, "deltaY": -10000 }));
        assert_eq!(down, px(0.), "a wheel down over the README leaves the page");
        assert!(up_inside < px(0.), "a wheel up inside the README leaves the page");
        assert_eq!(up_from_start, px(0.), "a wheel up from the README's start scrolls the page up");
    }
    /// A Zed extension's page names its authors without their email and the parts the port leaves out, from the store's
    /// row or, once installed, from its `extension.toml`.
    #[test]
    fn a_zed_page_names_its_authors_and_the_parts_left_out() {
        let gallery = GalleryExtension { authors: vec!["Jane Doe <jane@example.com>".into(), "Max".into()], provides: vec!["grammars".into(), "slash-commands".into(), "context-servers".into()], ..GalleryExtension::default() };
        let row = Extension { local: None, gallery: Some(gallery), state: crate::extensions_model::ExtensionState::Uninstalled, enablement: crate::extension_enablement::EnablementState::EnabledGlobally, running: false, restart_required: false };
        assert_eq!(authors(&row).as_deref(), Some("Jane Doe, Max"));
        assert_eq!(not_available(&row).as_deref(), Some("Not available in RSCode: Context Servers, Slash Commands"));
        let manifest = json!({ "authors": ["Jane Doe <jane@example.com>"], "grammars": { "toml": {} } });
        let description = json!({ "name": "toml", "publisher": "zed", "version": "1.0.0", "zedManifest": manifest });
        let local = exthost::scan::ScannedExtension { id: "zed.toml".into(), location: PathBuf::new(), description: description.into() };
        let installed = Extension { local: Some(local), gallery: None, state: crate::extensions_model::ExtensionState::Installed, ..row };
        assert_eq!(authors(&installed).as_deref(), Some("Jane Doe"));
        assert_eq!(not_available(&installed), None);
    }

}
