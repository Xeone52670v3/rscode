//! The working copy backup tracker (workingCopyBackupTracker.ts, browser and electron-browser): dirty text files and
//! untitled editors are backed up a second after each change, the backup goes once they are saved or reverted, a
//! shutdown backs them all up for hot exit (`files.hotExit`), and the backups of the last session open as dirty
//! editors in the background.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::channel::oneshot;
use futures::future::{FutureExt, Shared};
use gpui::{App, Context, Task, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::auto_save::AutoSaveMode;
use super::custom_documents::CUSTOM_EDITOR_SCHEME;
use super::lifecycle::ShutdownReason;
use super::notebooks::NotebookInput;
use crate::backups;
use crate::editor::{OpenEditor, TextDocument, TextModel};
use crate::notebook::NotebookModel;
use crate::uri::Uri;

/// `BACKUP_SCHEDULE_DELAYS[AutoSaveMode.OFF]`.
const BACKUP_DELAY: Duration = Duration::from_millis(1000);

type TextKey = (String, PathBuf);
type BackedUpText = (Weak<RefCell<TextModel>>, u32);
type DocumentKey = (String, String);
type BackupOperation = Shared<oneshot::Receiver<()>>;

pub(super) struct CustomBackups {
    generation: u64,
    versions: HashMap<DocumentKey, DocumentVersion>,
}

pub(super) struct DocumentWrite {
    pub cancelled: Arc<Mutex<bool>>,
    pub stop_serializer: oneshot::Receiver<()>,
    pub done: oneshot::Sender<()>,
}

#[derive(Default)]
pub struct BackupTracker {
    /// `environmentService.backupPath`: `Backups/<workspace id>`; none while developing an extension.
    pub(super) home: Option<PathBuf>,
    /// A failed folder migration invalidates even a custom editor reply queued for the next update.
    generation: u64,
    /// A reopened model can have the same path and alternative version as its predecessor.
    backed_up: HashMap<TextKey, BackedUpText>,
    /// A final batch takes one text snapshot at a time. Join the whole batch before moving its folder.
    flushing: Option<BackupOperation>,
    /// The pending backup of each model and the version it is for.
    pending: HashMap<TextKey, (u32, Task<()>)>,
    writing: HashMap<TextKey, BackupWrite<Weak<RefCell<TextModel>>>>,
    /// `suspendBackupOperations` while the shutdown handles modified working copies.
    suspensions: usize,
    custom: DocumentBackups,
    notebooks: DocumentBackups,
}

struct TextBackup {
    cancelled: Option<Arc<Mutex<bool>>>,
    home: PathBuf,
    resource: Uri,
    content: String,
    version: u32,
    orphaned: bool,
    resolved_stat: Option<(SystemTime, u64)>,
}

struct BackupWrite<T> {
    snapshot: T,
    cancellation: Option<Arc<Mutex<bool>>>,
    stop_serializer: Option<oneshot::Sender<()>>,
    operation: BackupOperation,
}

impl<T> BackupWrite<T> {
    fn cancel(&mut self) {
        if let Some(cancelled) = self.cancellation.take() {
            *cancelled.lock().unwrap() = true;
        }
        if let Some(stop) = self.stop_serializer.take() {
            let _ = stop.send(());
        }
    }
}

impl TextBackup {
    fn write(&self, path: &Path) -> bool {
        let meta = if self.resource.scheme == "file" { file_meta(path, self.orphaned, self.resolved_stat) } else { None };
        match backups::write_cancellable(&self.home, &self.resource, "", meta.as_ref(), self.content.as_bytes(), self.cancelled.as_deref()) {
            Ok(written) => written,
            Err(error) => {
                eprintln!("[backup tracker] backing up {}: {error}", path.display());
                false
            }
        }
    }
}

/// The backups of one kind of document backed up through the extension host, by its resource as JSON and view type.
#[derive(Default)]
struct DocumentBackups {
    /// The version each backed up document had.
    backed_up: HashMap<DocumentKey, DocumentVersion>,
    pending: HashMap<DocumentKey, (DocumentVersion, Task<()>)>,
    /// One write per key, held until publication and version bookkeeping are both done.
    writing: HashMap<DocumentKey, BackupWrite<DocumentVersion>>,
}

#[derive(Clone, Copy, PartialEq)]
enum DocumentVersion {
    Custom(u64),
    Notebook { instance: u64, snapshot_version: u64 },
}

fn notebook_version(model: &NotebookModel) -> DocumentVersion {
    DocumentVersion::Notebook { instance: model.instance_id, snapshot_version: model.snapshot_version_id }
}

#[derive(Clone, Copy)]
enum DocumentKind {
    Custom,
    Notebook,
}

impl DocumentBackups {
    fn start(&mut self, key: DocumentKey, snapshot: DocumentVersion) -> Option<DocumentWrite> {
        let std::collections::hash_map::Entry::Vacant(entry) = self.writing.entry(key) else { return None };
        let cancellation = Arc::new(Mutex::new(false));
        let (stop, stopped) = oneshot::channel();
        let (done, operation) = oneshot::channel();
        entry.insert(BackupWrite { snapshot, cancellation: Some(cancellation.clone()), stop_serializer: Some(stop), operation: operation.shared() });
        Some(DocumentWrite { cancelled: cancellation, stop_serializer: stopped, done })
    }

    /// Keep a cancelled write registered until its disk work has finished.
    fn cancel(&mut self, key: &DocumentKey) -> bool {
        let pending = self.pending.remove(key).is_some();
        let previous = self.backed_up.remove(key).is_some();
        if let Some(write) = self.writing.get_mut(key).filter(|write| write.cancellation.is_some()) {
            write.cancel();
            return true;
        }
        pending || previous
    }
}

impl BackupTracker {
    fn documents(&mut self, kind: DocumentKind) -> &mut DocumentBackups {
        match kind {
            DocumentKind::Custom => &mut self.custom,
            DocumentKind::Notebook => &mut self.notebooks,
        }
    }

    /// Shutdown and a folder move can both wait for a custom editor's backup.
    pub(super) fn custom_operations(&self) -> Vec<BackupOperation> {
        self.custom.writing.values().map(|write| write.operation.clone()).collect()
    }

    /// Forget coverage without deleting recoverable files in either folder. Resuming the tracker
    /// schedules every still-dirty working copy, even when it has not changed since the move.
    pub(super) fn invalidate_backup_versions(&mut self) {
        self.generation += 1;
        self.backed_up.clear();
        self.notebooks.backed_up.clear();
        self.custom.backed_up.clear();
    }

    /// Only pending writes block a move. The tracker may still hold a completed shutdown batch.
    pub(super) fn operations_before_move(&self) -> Vec<BackupOperation> {
        let mut operations = self.text_operations();
        operations.extend(self.custom.writing.values().map(|write| write.operation.clone()));
        operations.retain(|operation| operation.clone().now_or_never().is_none());
        operations
    }

    /// Shutdown and moving the backup folder both join the file writes, including notebooks that
    /// may still be waiting for a serializer or retrying their final rename.
    pub(super) fn text_operations(&self) -> Vec<BackupOperation> {
        let text = self.writing.values().map(|write| write.operation.clone());
        text.chain(self.notebooks.writing.values().map(|write| write.operation.clone())).chain(self.flushing.iter().cloned()).collect()
    }

    fn covers_text(&self, key: &TextKey, model: &OpenEditor) -> bool {
        self.backed_up.get(key).is_some_and(|(source, version)| {
            source.as_ptr() == Rc::as_ptr(&model.model) && *version == model.alternative_version_id()
        })
    }

    pub(super) fn start_notebook_write(&mut self, model: &NotebookModel) -> Option<DocumentWrite> {
        self.notebooks.start(document_key(&model.uri, &model.view_type), notebook_version(model))
    }

    pub(super) fn start_custom_write(&mut self, uri: &Value, view_type: &str, version: u64) -> Option<DocumentWrite> {
        self.custom.start(document_key(uri, view_type), DocumentVersion::Custom(version))
    }

    /// Save, revert and release can be followed by another edit before the next frame.
    pub(super) fn cancel_notebook_write(&mut self, uri: &Value, view_type: &str) -> bool {
        self.notebooks.cancel(&document_key(uri, view_type))
    }

    /// An edit can also land before the save completes. Only cancel a write covered by that save.
    pub(super) fn save_covers_notebook_write(&self, model: &NotebookModel, saved_version: u64) -> bool {
        self.notebooks.writing.get(&document_key(&model.uri, &model.view_type)).is_some_and(|write| {
            write.cancellation.is_some() && matches!(write.snapshot, DocumentVersion::Notebook { instance, snapshot_version } if instance == model.instance_id && snapshot_version <= saved_version)
        })
    }
}

/// What the window's backup folder is: its workspace, its folder, or an empty window's folder.
pub(super) enum BackupWorkspace<'a> {
    Workspace { id: &'a str, config: &'a Path },
    Folder { id: &'a str, folder: &'a Uri },
    /// An empty window takes its restored backup folder, else the first empty window backup of the last session,
    /// else a new folder.
    Empty(Option<String>),
}

/// The folder startup will use. A workspace switch must secure it before registering the workspace.
pub(super) fn backup_folder(user_data: &Path, id: &str) -> PathBuf {
    user_data.join("Backups").join(id)
}

/// `registerWorkspaceBackup`, `registerFolderBackup` and `registerEmptyWindowBackup`: the backup folder of the
/// window, registered in `Backups/workspaces.json`.
pub(super) fn backup_home(user_data: &Path, workspace: BackupWorkspace) -> PathBuf {
    let (key, entry, folder) = match workspace {
        BackupWorkspace::Workspace { id, config } => ("rootURIWorkspaces", json!({ "workspace": { "id": id, "configURIPath": file_uri(config) } }), id.to_owned()),
        // backupMainService.ts `storeWorkspacesMetadata`: `folderUri.toString()`, any scheme.
        BackupWorkspace::Folder { id, folder } => ("folders", json!({ "folderUri": folder.to_string(false) }), id.to_owned()),
        BackupWorkspace::Empty(restored) => {
            let folder = restored.unwrap_or_else(|| empty_window_backup_folder(user_data, None, &[]));
            ("emptyWindows", json!({ "backupFolder": folder }), folder)
        }
    };
    backups::register(user_data, key, entry);
    backup_folder(user_data, &folder)
}

/// windowsMainService.ts `openInBrowserWindow`: the backup folder of an empty window, known before the window loads
/// so that its workspace storage is the one of that folder (workspace.ts `toWorkspaceIdentifier`): the restored
/// window's own, else the first empty window backup of the last session that no open window holds (`in_use`), else
/// a new folder (`createEmptyWorkspaceIdentifier`), so that two windows never share a folder or its storage.
pub(crate) fn empty_window_backup_folder(user_data: &Path, restored: Option<&Path>, in_use: &[String]) -> String {
    if let Some(name) = restored.and_then(Path::file_name) {
        return name.to_string_lossy().into_owned();
    }
    // `createEmptyWorkspaceIdentifier`: `Date.now()` plus up to a second at random.
    let new_id = || {
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis());
        (millis + u128::from(rand_below_1000())).to_string()
    };
    backups::empty_window_backups(user_data).into_iter().find(|folder| !in_use.contains(folder)).unwrap_or_else(new_id)
}

/// The backup folders the open windows hold (`lifecycle.backups.home`), which `empty_window_backup_folder` skips.
pub(crate) fn backup_folders_in_use(cx: &App) -> Vec<String> {
    let windows = cx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>());
    windows.filter_map(|handle| Some(handle.read(cx).ok()?.lifecycle.backups.home.as_ref()?.file_name()?.to_string_lossy().into_owned())).collect()
}

fn rand_below_1000() -> u32 {
    std::collections::hash_map::RandomState::new().hash_one(std::process::id()) as u32 % 1000
}

fn file_uri(path: &Path) -> String {
    Uri::file(&path.to_string_lossy()).to_string(false)
}

impl Workbench {
    /// Starts tracking with the window's backup folder in `user_data` (none while developing an extension, as
    /// `doOpenInBrowserWindow` registers none) and opens the backups the last session left in it.
    pub fn start_backups(&mut self, user_data: &Path, restored_folder: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.extension_development {
            return;
        }
        let id = self.workspace().map(exthost::session::workspace_id);
        let backup_workspace = match (self.workspace(), &id) {
            (Some(workspace), Some(id)) => match &workspace.file {
                Some(config) => BackupWorkspace::Workspace { id, config },
                None => BackupWorkspace::Folder { id, folder: workspace.folders[0].uri() },
            },
            _ => BackupWorkspace::Empty(restored_folder.and_then(|folder| folder.file_name().map(|name| name.to_string_lossy().into_owned()))),
        };
        self.lifecycle.backups.home = Some(backup_home(user_data, backup_workspace));
        self.restore_backups(window, cx);
    }

    /// `restoreBackups`: each backup without an open editor opens pinned in the background, its model holding the
    /// backed up text; an editor the editor part restored takes its backup's text (the model resolves from it).
    fn restore_backups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(home) = self.lifecycle.backups.home.clone() else { return };
        let active = self.editors.active_index().map(|index| self.editors.editors[index].model_id);
        let mut restored = false;
        for path in backups::list(&home) {
            let Some(backup) = backups::resolve(&path) else { continue };
            if let Some(view_type) = crate::notebook::view_type_of_working_copy(&backup.type_id) {
                self.restore_notebook_backup(backup.resource.to_json(), view_type.to_owned(), window, cx);
                continue;
            }
            if crate::notebook::repl_notebook_type_of_working_copy(&backup.type_id).is_some() {
                self.restore_window_backup(NotebookInput::Repl { resource: backup.resource.to_json(), label: None }, window, cx);
                continue;
            }
            if backup.type_id == crate::notebook::working_copy_type_id(super::interactive::VIEW_TYPE) {
                let input = super::interactive::input_uri(&backup.resource.path);
                self.restore_window_backup(NotebookInput::Interactive { resource: backup.resource.to_json(), input, name: None }, window, cx);
                continue;
            }
            if !backup.type_id.is_empty() {
                continue;
            }
            if backup.resource.scheme == CUSTOM_EDITOR_SCHEME {
                if let Some(meta) = &backup.meta {
                    self.restore_custom_document(meta);
                    restored = true;
                }
                continue;
            }
            let scheme = backup.resource.scheme.clone();
            let Ok((_, model_path)) = super::host_requests::uri_parts(&backup.resource.to_json()) else { continue };
            match self.editors.model(&scheme, &model_path) {
                Some(model) if model.is_dirty() => continue,
                Some(_) => {}
                None => {
                    let document = match scheme.as_str() {
                        scheme if crate::editor::on_disk(scheme) => match self.read_document(scheme, &model_path) {
                            Ok(document) => document,
                            // textFileEditorModel.ts `doResolveFromBackup`: the backup alone resolves the model of a file that is gone.
                            Err(_) => TextDocument::from_text(scheme, &model_path, "", "utf8".into(), None, &self.languages, &self.settings.lock().unwrap()),
                        },
                        "untitled" => TextDocument::untitled(&model_path, "", None, &self.languages, &self.settings.lock().unwrap()),
                        _ => continue,
                    };
                    self.editors.open(document, false);
                }
            }
            self.update_model(&scheme, &model_path, &String::from_utf8_lossy(&backup.content), false, cx);
            // `resolveFromBackup`: the model keeps the stat its backup was taken from, not today's file, so a save over a
            // file changed on disk since then fails with `FILE_MODIFIED_SINCE`.
            if let Some(stat) = backup.meta.as_ref().and_then(meta_stat) {
                self.text_files.stats.insert((scheme.clone(), model_path.clone()), stat);
            }
            if scheme == "file" && backup.meta.as_ref().is_some_and(|meta| meta["orphaned"] == true) {
                self.text_files.orphaned.insert(model_path.clone());
            }
            let model = self.editors.model(&scheme, &model_path).expect("just opened");
            self.lifecycle.backups.backed_up.insert((scheme, model_path), (Rc::downgrade(&model.model), model.alternative_version_id()));
            restored = true;
        }
        if !restored {
            return;
        }
        // `inactive: true`: the editor that was active stays so.
        if let Some(index) = active.and_then(|id| self.editors.editors.iter().position(|editor| editor.model_id == id)) {
            self.editors.activate(index);
        }
        self.editors_changed(cx);
        self.resolve_custom_editors(cx);
    }

    /// Runs from every frame: a changed dirty model schedules its backup, a model no longer dirty (saved, reverted,
    /// closed) loses it.
    pub(super) fn backup_models_changed(&mut self, cx: &mut Context<Self>) {
        if self.lifecycle.backups.home.is_none() {
            return;
        }
        if self.lifecycle.backups.suspensions != 0 {
            self.stop_obsolete_serializers();
            return;
        }
        let mut dirty = Vec::new();
        for model in self.editors.all_editors().filter(|model| tracked(model) && model.is_dirty()) {
            let document = model.document();
            let key = (document.scheme.clone(), document.path.clone());
            let covered = self.lifecycle.backups.covers_text(&key, model);
            dirty.push((key, model.alternative_version_id(), covered));
        }
        let tracker = &mut self.lifecycle.backups;
        let writing = tracker.writing.iter().filter_map(|(key, write)| (write.cancellation.is_some() && !tracker.backed_up.contains_key(key)).then_some(key));
        let gone: Vec<_> = tracker.backed_up.keys().chain(tracker.pending.keys()).chain(writing).filter(|key| !dirty.iter().any(|(dirty, _, _)| dirty == *key)).cloned().collect();
        for key in gone {
            self.discard_backup(&key);
        }
        for (key, version, covered) in dirty {
            let tracker = &self.lifecycle.backups;
            if covered || tracker.writing.contains_key(&key) || tracker.pending.get(&key).is_some_and(|(pending, _)| *pending == version) {
                continue;
            }
            let scheduled = key.clone();
            let task = cx.spawn(async move |workbench, cx| {
                cx.background_executor().timer(BACKUP_DELAY).await;
                let Ok(Some((snapshot, operation))) = workbench.update(cx, |workbench, _| workbench.start_text_backup(&scheduled)) else { return };
                write_text_backup(&workbench, cx, scheduled, snapshot, operation).await;
            });
            self.lifecycle.backups.pending.insert(key, (version, task));
        }
        self.backup_documents_changed(DocumentKind::Custom, cx);
        self.backup_documents_changed(DocumentKind::Notebook, cx);
    }

    /// The same for custom documents and notebooks: a dirty one backs up a second after its last change, a clean
    /// or closed one loses its backup.
    fn backup_documents_changed(&mut self, kind: DocumentKind, cx: &mut Context<Self>) {
        let dirty = self.dirty_documents(kind);
        let documents = self.lifecycle.backups.documents(kind);
        let writing = documents.writing.iter().filter_map(|(key, write)| (write.cancellation.is_some() && !documents.backed_up.contains_key(key)).then_some(key));
        let gone: Vec<_> = documents.backed_up.keys().chain(documents.pending.keys()).chain(writing).filter(|key| !dirty.iter().any(|(dirty, _)| dirty == *key)).cloned().collect();
        for key in gone {
            if let Ok(resource) = serde_json::from_str::<Value>(&key.0) {
                match kind {
                    DocumentKind::Custom => {
                        self.lifecycle.backups.custom.cancel(&key);
                        self.discard_custom_document_backup(&resource, &key.1);
                    }
                    DocumentKind::Notebook => self.discard_notebook_backup(&resource, &key.1),
                }
            }
        }
        for (key, version) in dirty {
            let documents = self.lifecycle.backups.documents(kind);
            if documents.backed_up.get(&key) == Some(&version) || documents.writing.contains_key(&key) || documents.pending.get(&key).is_some_and(|(pending, _)| *pending == version) {
                continue;
            }
            let scheduled = key.clone();
            let task = cx.spawn(async move |workbench, cx| {
                cx.background_executor().timer(BACKUP_DELAY).await;
                let _ = workbench.update(cx, |workbench, cx| {
                    // Both writers record the snapshot before waking shutdown or a folder move.
                    if let Some((_, running)) = workbench.lifecycle.backups.documents(kind).pending.remove(&scheduled) {
                        running.detach();
                    }
                    drop(workbench.backup_document(kind, &scheduled, cx));
                });
            });
            self.lifecycle.backups.documents(kind).pending.insert(key, (version, task));
        }
    }

    pub(super) fn finish_notebook_write(&mut self, uri: &Value, view_type: &str, written: bool, cx: &mut Context<Self>) -> bool {
        let current = self.host.notebooks.model(&crate::notebook::uri_string(uri))
            .filter(|model| model.view_type == view_type && model.needs_backup())
            .map(notebook_version);
        self.finish_document_write(DocumentKind::Notebook, uri, view_type, current, written, cx)
    }

    pub(super) fn finish_custom_write(&mut self, uri: &Value, view_type: &str, written: bool, cx: &mut Context<Self>) -> bool {
        let current = self.custom_document_index(uri, view_type)
            .map(|index| &self.webview_panels.custom_editors.documents[index])
            .filter(|model| model.is_dirty())
            .map(|model| DocumentVersion::Custom(model.version));
        self.finish_document_write(DocumentKind::Custom, uri, view_type, current, written, cx)
    }

    fn finish_document_write(&mut self, kind: DocumentKind, uri: &Value, view_type: &str, current: Option<DocumentVersion>, written: bool, cx: &mut Context<Self>) -> bool {
        let key = document_key(uri, view_type);
        let documents = self.lifecycle.backups.documents(kind);
        let write = documents.writing.remove(&key).expect("a document backup was started");
        let version = write.snapshot;
        let cancelled = write.cancellation.is_none();
        if current.is_none() {
            let previous = documents.backed_up.remove(&key).is_some();
            if !cancelled && (written || previous) {
                match kind {
                    DocumentKind::Notebook => self.discard_notebook_backup(uri, view_type),
                    DocumentKind::Custom => self.discard_custom_document_backup(uri, view_type),
                }
            }
            return false;
        }
        let current_write = !cancelled && current == Some(version);
        if written && current_write {
            documents.backed_up.insert(key, version);
        } else if written {
            // An older version on disk must not satisfy a later hot exit.
            documents.backed_up.remove(&key);
        }
        if !current_write {
            cx.notify();
        }
        written && current_write
    }

    /// The dirty documents of `kind`, by key, with their versions.
    fn dirty_documents(&self, kind: DocumentKind) -> Vec<(DocumentKey, DocumentVersion)> {
        match kind {
            DocumentKind::Custom => self.webview_panels.custom_editors.documents.iter().filter(|document| document.is_dirty()).map(|document| (document_key(&document.resource, &document.view_type), DocumentVersion::Custom(document.version))).collect(),
            DocumentKind::Notebook => self.host.notebooks.models.iter().filter(|model| model.needs_backup()).map(|model| (document_key(&model.uri, &model.view_type), notebook_version(model))).collect(),
        }
    }

    /// The backup of the document at `key`: answers the version it is for, None when it failed or is gone.
    fn backup_document(&mut self, kind: DocumentKind, key: &DocumentKey, cx: &mut Context<Self>) -> oneshot::Receiver<Option<u64>> {
        let found = match kind {
            DocumentKind::Custom => self.webview_panels.custom_editors.documents.iter().position(|document| document_key(&document.resource, &document.view_type) == *key).map(|index| self.backup_custom_document(index, cx)),
            DocumentKind::Notebook => serde_json::from_str::<Value>(&key.0).ok().map(|uri| self.backup_notebook(&crate::notebook::uri_string(&uri), cx)),
        };
        found.unwrap_or_else(|| {
            let (sender, receiver) = oneshot::channel();
            let _ = sender.send(None);
            receiver
        })
    }

    /// Record the custom editor snapshots covered by this shutdown attempt.
    pub(super) fn backup_documents_before_shutdown(&mut self, cx: &mut Context<Self>) -> impl Future<Output = CustomBackups> + use<> {
        let mut covered = CustomBackups { generation: self.lifecycle.backups.generation, versions: HashMap::new() };
        let mut backups = Vec::new();
        for kind in [DocumentKind::Custom, DocumentKind::Notebook] {
            self.lifecycle.backups.documents(kind).pending.clear();
            if self.lifecycle.backups.home.is_none() {
                continue;
            }
            for (key, version) in self.dirty_documents(kind) {
                if matches!(kind, DocumentKind::Custom) {
                    covered.versions.insert(key.clone(), version);
                }
                if self.lifecycle.backups.documents(kind).backed_up.get(&key) != Some(&version) {
                    backups.push(self.backup_document(kind, &key, cx));
                }
            }
        }
        async move {
            futures::future::join_all(backups).await;
            covered
        }
    }

    /// A new edit, including one in a different document, can land while scheduling is suspended.
    pub(super) fn document_backups_current(&self, custom: &CustomBackups) -> bool {
        let backups = &self.lifecycle.backups;
        backups.home.is_none() || (
            self.dirty_documents(DocumentKind::Notebook).iter().all(|(key, version)| backups.notebooks.backed_up.get(key) == Some(version))
            && self.dirty_documents(DocumentKind::Custom).iter().all(|(key, version)| custom.generation == backups.generation && custom.versions.get(key) == Some(version) && backups.custom.backed_up.get(key) == Some(version))
        )
    }

    fn text_backup_snapshot(&self, key: &TextKey, model: &OpenEditor, home: &Path) -> TextBackup {
        let document = model.document();
        TextBackup {
            cancelled: None,
            home: home.to_owned(),
            resource: model_uri(model),
            content: document.lines.join(document.eol),
            version: model.alternative_version_id(),
            orphaned: self.text_files.orphaned.contains(&document.path),
            // `lastResolvedFileStat`: capture it with the text so the writer cannot pick up a newer stat.
            resolved_stat: self.text_files.stats.get(key).copied(),
        }
    }

    fn start_text_backup(&mut self, key: &TextKey) -> Option<(TextBackup, oneshot::Sender<()>)> {
        let (_, running) = self.lifecycle.backups.pending.remove(key)?;
        let write = self.begin_text_write(key)?;
        running.detach();
        Some(write)
    }

    fn begin_text_write(&mut self, key: &TextKey) -> Option<(TextBackup, oneshot::Sender<()>)> {
        let home = self.lifecycle.backups.home.as_deref()?;
        let model = self.editors.model(&key.0, &key.1).filter(|model| model.is_dirty())?;
        if self.lifecycle.backups.writing.contains_key(key) || self.lifecycle.backups.covers_text(key, model) {
            return None;
        }
        let mut snapshot = self.text_backup_snapshot(key, model, home);
        snapshot.cancelled = Some(Arc::default());
        let (done, operation) = oneshot::channel();
        let write = BackupWrite { snapshot: Rc::downgrade(&model.model), cancellation: snapshot.cancelled.clone(), stop_serializer: None, operation: operation.shared() };
        let tracker = &mut self.lifecycle.backups;
        tracker.writing.insert(key.clone(), write);
        Some((snapshot, done))
    }

    fn finish_text_backup(&mut self, key: TextKey, version: u32, written: bool, cx: &mut Context<Self>) {
        let write = self.lifecycle.backups.writing.remove(&key).expect("a text backup was started");
        let current = self.editors.model(&key.0, &key.1).filter(|model| model.is_dirty()).map(|model| {
            let same_model = write.snapshot.upgrade().is_some_and(|snapshot| Rc::ptr_eq(&snapshot, &model.model));
            (same_model, model.alternative_version_id())
        });
        let cancelled = write.cancellation.is_none();
        if !cancelled && current.is_none_or(|(same_model, _)| !same_model) {
            self.discard_backup(&key);
        } else if !cancelled && written {
            self.lifecycle.backups.backed_up.insert(key, (write.snapshot, version));
        }
        if current.is_some_and(|current| cancelled || current != (true, version)) {
            cx.notify();
        }
    }

    fn discard_backup(&mut self, key: &TextKey) {
        let tracker = &mut self.lifecycle.backups;
        tracker.pending.remove(key);
        tracker.backed_up.remove(key);
        if let Some(write) = tracker.writing.get_mut(key) {
            write.cancel();
        }
        if let (Some(home), Ok(resource)) = (&tracker.home, Uri::new(&key.0, "", &key.1.to_string_lossy(), "", "")) {
            backups::discard(home, &resource, "");
        }
    }

    /// `shouldBackupBeforeShutdown`: whether hot exit backs up the modified editors instead of asking. Quit, reload
    /// and (with `onExitAndWindowClose` in a folder) closing or loading another workspace back up, and so does closing
    /// the last window on Windows and Linux, where the app quits right after. On macOS a closed window does not quit
    /// the app.
    pub(super) fn backs_up_on_shutdown(&self, reason: ShutdownReason, cx: &App) -> bool {
        let hot_exit = self.setting("files.hotExit");
        if hot_exit == "off" {
            return false;
        }
        if self.extension_development {
            return true;
        }
        let in_workspace = self.workspace().is_some();
        match reason {
            ShutdownReason::Quit | ShutdownReason::Reload => true,
            ShutdownReason::Close if in_workspace && hot_exit == "onExitAndWindowClose" => true,
            ShutdownReason::Close => cfg!(not(target_os = "macos")) && cx.windows().into_iter().filter(|handle| handle.downcast::<Workbench>().is_some()).count() <= 1,
            ShutdownReason::Load => in_workspace && hot_exit == "onExitAndWindowClose",
        }
    }

    /// As in workingCopyBackupTracker.ts, join the final writes before deciding whether to veto.
    /// Keep a single text copy in flight even when there are many large unsaved editors.
    pub(super) fn backup_before_shutdown(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let tracker = &mut self.lifecycle.backups;
        tracker.pending.clear();
        if tracker.home.is_none() {
            return Task::ready(());
        }
        let mut keys = std::collections::HashSet::new();
        for model in self.editors.all_editors().filter(|model| tracked(model) && model.is_dirty()) {
            let document = model.document();
            let key = (document.scheme.clone(), document.path.clone());
            if !tracker.covers_text(&key, model) {
                keys.insert(key);
            }
        }
        if keys.is_empty() {
            return Task::ready(());
        }
        let (done, flushing) = oneshot::channel();
        let previous = tracker.flushing.replace(flushing.shared());
        cx.spawn(async move |workbench, cx| {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            for key in keys {
                let Ok(Some((snapshot, operation))) = workbench.update(cx, |w, _| w.begin_text_write(&key)) else { continue };
                write_text_backup(&workbench, cx, key, snapshot, operation).await;
            }
            drop(done);
        })
    }

    /// During a flush a document can be saved, edited, or reopened under the same URI.
    pub(super) fn text_backups_current(&mut self) -> bool {
        if self.lifecycle.backups.home.is_none() {
            return true;
        }
        let mut stale = Vec::new();
        for (key, (source, _)) in &self.lifecycle.backups.backed_up {
            let current = self.editors.model(&key.0, &key.1);
            if current.is_none_or(|model| !model.is_dirty() || source.as_ptr() != Rc::as_ptr(&model.model)) {
                stale.push(key.clone());
            }
        }
        for key in stale {
            self.discard_backup(&key);
        }
        self.editors.all_editors().filter(|model| tracked(model) && model.is_dirty()).all(|model| {
            let document = model.document();
            self.lifecycle.backups.covers_text(&(document.scheme.clone(), document.path.clone()), model)
        })
    }

    /// workingCopyBackupTracker.ts `getUnattendedRestartBlocker`: a modified working copy that a shutdown would ask
    /// about, save, or lose.
    pub(super) fn working_copy_restart_blocker(&self) -> Option<&'static str> {
        let models: Vec<&OpenEditor> = self.editors.all_editors().filter(|model| tracked(model) && model.is_dirty()).collect();
        let custom = self.dirty_documents(DocumentKind::Custom);
        let notebooks = self.dirty_documents(DocumentKind::Notebook);
        if models.is_empty() && custom.is_empty() && notebooks.is_empty() {
            return None;
        }
        if self.setting("files.hotExit") == "off" {
            return Some("workingCopy.hotExitDisabled");
        }
        let backups = &self.lifecycle.backups;
        for model in models {
            let document = model.document();
            if document.scheme != "untitled" && !matches!(self.auto_save_mode(Some(model), None), AutoSaveMode::Off(_)) {
                return Some("workingCopy.autoSavePending");
            }
            if !backups.covers_text(&(document.scheme.clone(), document.path.clone()), model) {
                return Some("workingCopy.backupPending");
            }
        }
        let documents = custom.into_iter().map(|document| (&backups.custom, document)).chain(notebooks.into_iter().map(|document| (&backups.notebooks, document)));
        for (backed_up, (key, version)) in documents {
            // shortcut: custom documents and notebooks read the window's auto save mode, not their resource's; upgrade with per-resource auto save for them.
            if !matches!(self.auto_save_mode(None, None), AutoSaveMode::Off(_)) {
                return Some("workingCopy.autoSavePending");
            }
            if backed_up.backed_up.get(&key) != Some(&version) {
                return Some("workingCopy.backupPending");
            }
        }
        None
    }

    /// `onBeforeShutdownWithoutModified` and `noVeto`: with nothing modified the window's backups all go.
    pub(super) fn discard_all_backups(&mut self) {
        let tracker = &mut self.lifecycle.backups;
        tracker.pending.clear();
        tracker.backed_up.clear();
        for write in tracker.writing.values_mut() {
            write.cancel();
        }
        tracker.custom = DocumentBackups::default();
        tracker.notebooks.pending.clear();
        tracker.notebooks.backed_up.clear();
        for write in tracker.notebooks.writing.values_mut() {
            write.cancel();
        }
        if let Some(home) = &tracker.home {
            for backup in backups::list(home) {
                let _ = std::fs::remove_file(backup);
            }
        }
    }

    /// A shutdown or folder move must not wait for a serializer whose output can no longer
    /// cover the live document. Keep the last disk backup and join any I/O already started.
    pub(super) fn stop_obsolete_serializers(&mut self) {
        for write in self.lifecycle.backups.custom.writing.values_mut() {
            if write.stop_serializer.is_some() && !self.webview_panels.custom_editors.documents.iter().any(|document| {
                document.is_dirty() && DocumentVersion::Custom(document.version) == write.snapshot
            }) && let Some(stop) = write.stop_serializer.take() {
                let _ = stop.send(());
            }
        }
        for (key, write) in &mut self.lifecycle.backups.notebooks.writing {
            if write.stop_serializer.is_some() && !self.host.notebooks.models.iter().any(|model| {
                model.needs_backup() && notebook_version(model) == write.snapshot && document_key(&model.uri, &model.view_type) == *key
            }) && let Some(stop) = write.stop_serializer.take() {
                let _ = stop.send(());
            }
        }
    }

    /// `suspendBackupOperations` and its `resume`.
    pub(super) fn suspend_backups(&mut self, suspended: bool, cx: &mut Context<Self>) {
        if suspended {
            self.stop_obsolete_serializers();
            self.lifecycle.backups.suspensions += 1;
            self.lifecycle.backups.pending.clear();
            self.lifecycle.backups.custom.pending.clear();
            self.lifecycle.backups.notebooks.pending.clear();
        } else {
            self.lifecycle.backups.suspensions -= 1;
            if self.lifecycle.backups.suspensions == 0 {
                cx.notify();
            }
        }
    }
}

async fn write_text_backup(workbench: &gpui::WeakEntity<Workbench>, cx: &mut gpui::AsyncApp, key: TextKey, snapshot: TextBackup, operation: oneshot::Sender<()>) {
    let path = key.1.clone();
    let version = snapshot.version;
    let written = cx.background_executor().spawn(async move { snapshot.write(&path) }).await;
    let _ = workbench.update(cx, |workbench, cx| workbench.finish_text_backup(key, version, written, cx));
    drop(operation);
}

fn document_key(resource: &Value, view_type: &str) -> DocumentKey {
    (resource.to_string(), view_type.to_owned())
}

/// The text working copies the port backs up: text files and untitled editors.
fn tracked(model: &OpenEditor) -> bool {
    matches!(model.document().scheme.as_str(), "file" | "untitled")
}

fn model_uri(model: &OpenEditor) -> Uri {
    let document = model.document();
    Uri::new(&document.scheme, "", &document.path.to_string_lossy(), "", "").expect("file and untitled paths make URIs")
}

/// textFileEditorModel.ts `backup` meta: the file's `mtime`, `ctime`, `size`, `etag` and whether it is orphaned.
/// `resolved` is the model's last resolved stat (`lastResolvedFileStat`); without one, the file's stat today.
pub(super) fn file_meta(path: &Path, orphaned: bool, resolved: Option<(SystemTime, u64)>) -> Option<Value> {
    let metadata = std::fs::metadata(path).ok();
    let (modified, size) = resolved.or_else(|| {
        let metadata = metadata.as_ref()?;
        Some((metadata.modified().ok()?, metadata.len()))
    })?;
    let millis = |time: SystemTime| time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64);
    let mtime = millis(modified);
    let ctime = metadata.and_then(|metadata| metadata.created().ok()).map_or(0, millis);
    Some(json!({ "mtime": mtime, "ctime": ctime, "size": size, "etag": etag(mtime, size), "orphaned": orphaned }))
}

/// The `(mtime, size)` a backup's meta recorded, as the stat a model keeps.
fn meta_stat(meta: &Value) -> Option<(SystemTime, u64)> {
    Some((UNIX_EPOCH.checked_add(Duration::from_millis(meta["mtime"].as_u64()?))?, meta["size"].as_u64()?))
}

/// files.ts `etag`: `mtime.toString(29) + size.toString(31)`.
fn etag(mtime: u64, size: u64) -> String {
    radix(mtime, 29) + &radix(size, 31)
}

fn radix(mut value: u64, base: u64) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut text = Vec::new();
    loop {
        text.push(digits[(value % base) as usize]);
        value /= base;
        if value == 0 {
            break;
        }
    }
    text.reverse();
    String::from_utf8(text).expect("ASCII digits")
}

#[cfg(test)]
mod tests;
