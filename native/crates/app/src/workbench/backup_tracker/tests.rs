use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use exthost::scan::scan_extension;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::json;

use super::*;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;

#[test]
fn etag_is_mtime_base_29_and_size_base_31() {
    assert_eq!(etag(1_700_000_000_000, 1234), format!("{}{}", radix(1_700_000_000_000, 29), "18p"));
    assert_eq!(radix(0, 31), "0");
    assert_eq!(radix(30, 31), "u");
}

fn scratch() -> PathBuf {
    static MADE: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("rscode-backup-tracker-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(dir.join("folder/.vscode")).unwrap();
    std::fs::write(dir.join("folder/a.txt"), "a").unwrap();
    dir
}

/// A window on `<dir>/folder` with `a.txt` open, `settings_json` as user settings and its backups in `<dir>/user`.
fn open<'a>(cx: &'a mut TestAppContext, dir: &Path, settings_json: &str) -> (gpui::Entity<Workbench>, &'a mut VisualTestContext) {
    open_with_editor_part(cx, dir, settings_json, None)
}

/// `open`, with the editor part restored from `editor_part` first, as main.rs restores workspace state before backups.
fn open_with_editor_part<'a>(cx: &'a mut TestAppContext, dir: &Path, settings_json: &str, editor_part: Option<String>) -> (gpui::Entity<Workbench>, &'a mut VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let folder = dir.join("folder");
    std::fs::create_dir_all(dir.join("user/User")).unwrap();
    std::fs::write(dir.join("user/User/settings.json"), settings_json).unwrap();
    let workspace = config::workspace::Workspace::folder(folder.clone());
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("user/User"), Some(workspace.clone()))));
    let user_data = dir.join("user");
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx);
        if let Some(editor_part) = editor_part {
            let storage = Arc::new(Mutex::new(storage::Storage::in_memory()));
            storage.lock().unwrap().set("memento/workbench.parts.editor", editor_part);
            workbench.restore_workspace_state(storage);
        }
        workbench.start_backups(&user_data, None, window, cx);
        workbench.open_file(folder.join("a.txt"), true, window, cx);
        workbench
    });
    cx.run_until_parked();
    (workbench, cx)
}

fn type_x(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) {
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("type", vec![json!({ "text": "x" })], window, cx));
    cx.run_until_parked();
}

fn backups_of(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) -> Vec<PathBuf> {
    workbench.read_with(cx, |workbench, _| backups::list(workbench.lifecycle.backups.home.as_ref().unwrap()))
}

#[gpui::test(iterations = 3)]
fn workspace_backup_move_failure_flushes_unchanged_text_on_immediate_quit(cx: &mut TestAppContext) {
    let dir = scratch();
    let user = dir.join("user");
    let old = user.join("Backups");
    let new = old.join("next");
    let (workbench, cx) = open(cx, &dir, "{}");
    // Renaming a directory into its own child fails on every platform, without relying on a Windows lock.
    workbench.update(cx, |w, _| w.lifecycle.backups.home = Some(old));
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    let original = backups_of(&workbench, cx).pop().unwrap();
    workbench.update(cx, |w, cx| {
        assert!(w.text_backups_current());
        w.suspend_backups(true, cx);
        w.move_workspace_backups(&user, "next", &dir.join("next.code-workspace")).unwrap();
        assert_eq!(w.lifecycle.backups.home.as_ref(), Some(&new));
        assert!(!w.text_backups_current());
        w.suspend_backups(false, cx);
    });
    assert!(new.is_dir(), "the replacement home is available before the switch completes");
    assert!(backups::list(&new).is_empty());
    assert!(request_quit(&workbench, cx).get(), "quit flushes the file before the debounce fires");
    assert_eq!(backups::resolve(&backups::list(&new)[0]).unwrap().content, b"xa");
    assert_eq!(backups::resolve(&original).unwrap().content, b"xa", "the failed move kept the old backup");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn workspace_backup_move_missing_source_reschedules_and_preserves_the_destination(cx: &mut TestAppContext) {
    let dir = scratch();
    let user = dir.join("user");
    let new = user.join("Backups/next");
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    type_x(&workbench, cx);
    workbench.update(cx, |w, cx| {
        let uri = Uri::file(&dir.join("folder/a.tnb").to_string_lossy()).to_json();
        w.add_notebook(uri, NOTEBOOK, &notebook_data("draft"), true, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    answer(next_message(&receiver, "$notebookToData"), json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    assert_eq!(backups_of(&workbench, cx).len(), 2);
    let resource = Uri::file(&dir.join("folder/a.txt").to_string_lossy());
    backups::write(&new, &resource, "", None, b"other workspace").unwrap();
    workbench.update(cx, |w, cx| {
        assert!(w.text_backups_current());
        w.suspend_backups(true, cx);
        std::fs::rename(w.lifecycle.backups.home.as_ref().unwrap(), dir.join("disconnected")).unwrap();
        w.move_workspace_backups(&user, "next", &dir.join("next.code-workspace")).unwrap();
        w.suspend_backups(false, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    answer(next_message(&receiver, "$notebookToData"), json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    let saved: Vec<_> = backups::list(&new).iter().filter_map(|path| backups::resolve(path)).collect();
    assert_eq!(saved.len(), 2, "both working copies were backed up without another edit");
    assert!(saved.iter().any(|backup| backup.content == b"xa"));
    assert!(saved.iter().any(|backup| backup.content == b"BACKUP"));
    let recovered = backups::empty_window_backups(&user);
    assert_eq!(recovered.len(), 1);
    let recovered = user.join("Backups").join(&recovered[0]);
    assert_eq!(backups::resolve(&backups::list(&recovered)[0]).unwrap().content, b"other workspace");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn workspace_backup_move_does_not_clean_a_destination_that_could_not_be_set_aside(cx: &mut TestAppContext) {
    let dir = scratch();
    let user = dir.join("user");
    let (workbench, cx) = open(cx, &dir, "{}");
    // Make the destination the parent of its recovery folder, so parking it must fail.
    let destination = user.join("Backups");
    let resource = Uri::file(&dir.join("folder/a.txt").to_string_lossy());
    backups::write(&destination, &resource, "", None, b"other workspace").unwrap();
    workbench.update(cx, |w, cx| {
        let old = w.lifecycle.backups.home.clone();
        w.suspend_backups(true, cx);
        assert!(w.move_workspace_backups(&user, "", &dir.join("next.code-workspace")).is_err());
        assert_eq!(w.lifecycle.backups.home, old);
        w.discard_all_backups();
        w.suspend_backups(false, cx);
    });
    assert_eq!(backups::resolve(&backups::list(&destination)[0]).unwrap().content, b"other workspace");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn workspace_backup_move_keeps_versions_on_success_and_same_home(cx: &mut TestAppContext) {
    let dir = scratch();
    let user = dir.join("user");
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    workbench.update(cx, |w, cx| {
        w.suspend_backups(true, cx);
        for _ in 0..2 {
            w.move_workspace_backups(&user, "next", &dir.join("next.code-workspace")).unwrap();
            assert!(w.text_backups_current());
        }
        w.suspend_backups(false, cx);
    });
    assert!(backups::empty_window_backups(&user).is_empty());
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"xa");
    std::fs::remove_dir_all(dir).unwrap();
}

/// workingCopyBackupTracker.test.ts 'Track backups (file)': a change backs up after the delay, a save discards it.
#[gpui::test]
fn a_dirty_file_is_backed_up_after_a_second_and_saving_discards_it(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    assert!(backups_of(&workbench, cx).is_empty());
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    let backups = backups_of(&workbench, cx);
    assert_eq!(backups.len(), 1);
    assert_eq!(backups::resolve(&backups[0]).unwrap().content, b"xa");
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.save", vec![], window, cx));
    cx.run_until_parked();
    assert!(backups_of(&workbench, cx).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn hot_exit_joins_the_final_text_write_and_rechecks_edits_after_the_snapshot(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    let key = ("file".to_owned(), dir.join("folder/a.txt"));
    let (snapshot, operation) = workbench.update(cx, |w, cx| {
        w.suspend_backups(true, cx);
        w.begin_text_write(&key).unwrap()
    });
    type_x(&workbench, cx);
    // Complete the older write after another edit. Its successful rename cannot cover the new edit.
    assert!(snapshot.write(&key.1));
    let batch = workbench.update(cx, |w, cx| {
        w.finish_text_backup(key, snapshot.version, true, cx);
        drop(operation);
        assert!(!w.text_backups_current());
        let task = w.backup_before_shutdown(cx);
        let mut operations = w.lifecycle.backups.text_operations();
        assert_eq!(operations.len(), 1);
        assert!(operations.pop().unwrap().now_or_never().is_none());
        assert_eq!(backups::resolve(&backups::list(&snapshot.home)[0]).unwrap().content, b"xa");
        task
    });
    cx.run_until_parked();
    assert!(batch.now_or_never().is_some());
    assert!(workbench.update(cx, |w, _| w.text_backups_current()));
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"xxa");
    workbench.update(cx, |w, cx| w.suspend_backups(false, cx));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn a_clean_file_saved_during_another_shutdown_write_does_not_restore_stale_text(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    assert_eq!(backups_of(&workbench, cx).len(), 1);
    workbench.update_in(cx, |w, window, cx| {
        w.suspend_backups(true, cx);
        drop(w.execute_command("workbench.action.files.save", vec![], window, cx));
    });
    cx.run_until_parked();
    workbench.update(cx, |w, cx| {
        assert!(w.text_backups_current());
        w.suspend_backups(false, cx);
    });
    assert!(backups_of(&workbench, cx).is_empty());
    assert_eq!(std::fs::read(dir.join("folder/a.txt")).unwrap(), b"xa");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn saving_a_file_during_a_backup_discards_the_in_flight_write(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    let key = ("file".to_owned(), dir.join("folder").join("a.txt"));
    // Pause after the snapshot is taken so saving can finish before the writer publishes it.
    let (snapshot, operation) = workbench.update(cx, |workbench, _| workbench.start_text_backup(&key).unwrap());
    backups::write(&snapshot.home, &snapshot.resource, "", None, b"previous").unwrap();
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.save", vec![], window, cx));
    cx.run_until_parked();
    assert!(backups_of(&workbench, cx).is_empty(), "saving removes the previous backup immediately");
    let written = snapshot.write(&key.1);
    assert!(backups_of(&workbench, cx).is_empty(), "a cancelled snapshot must never become restorable");
    assert!(!written);
    workbench.update(cx, |workbench, cx| workbench.finish_text_backup(key, snapshot.version, written, cx));
    drop(operation);
    assert!(backups_of(&workbench, cx).is_empty());
    assert_eq!(std::fs::read(dir.join("folder/a.txt")).unwrap(), b"xa");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn saving_after_backup_publication_discards_it_before_completion(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    let key = ("file".to_owned(), dir.join("folder").join("a.txt"));
    let (snapshot, operation) = workbench.update(cx, |workbench, _| workbench.start_text_backup(&key).unwrap());
    assert!(snapshot.write(&key.1));
    let backup = backups::resolve(&backups_of(&workbench, cx)[0]).unwrap();
    assert_eq!(backup.meta.unwrap()["size"], 1);
    workbench.update_in(cx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.save", vec![], window, cx));
    cx.run_until_parked();
    assert!(backups_of(&workbench, cx).is_empty());
    workbench.update(cx, |workbench, cx| workbench.finish_text_backup(key, snapshot.version, true, cx));
    drop(operation);
    assert!(backups_of(&workbench, cx).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// workingCopyBackupTracker.test.ts 'onWillShutdown - no veto and backups saved' then 'Restore backups': a quit
/// with hot exit backs up without asking, and the next window on the folder opens the editor dirty again.
#[gpui::test]
fn quit_backs_up_and_the_next_window_restores(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, vcx) = open(cx, &dir, "{}");
    type_x(&workbench, vcx);
    let shut_down = Rc::new(Cell::new(false));
    let done = shut_down.clone();
    workbench.update_in(vcx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, move |_, _, _| done.set(true)));
    vcx.run_until_parked();
    assert!(shut_down.get(), "no veto");
    assert_eq!(backups_of(&workbench, vcx).len(), 1);
    assert_eq!(std::fs::read_to_string(dir.join("folder/a.txt")).unwrap(), "a", "nothing saved");

    let (restored, vcx) = open(cx, &dir, "{}");
    let path = dir.join("folder/a.txt");
    let (dirty, text) = restored.read_with(vcx, |workbench, _| {
        let model = workbench.editors.model("file", &path).unwrap();
        (model.is_dirty(), model.document().lines.join("\n"))
    });
    assert!(dirty);
    assert_eq!(text, "xa");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// textFileEditorModel.ts `resolveFromBackup`: the restored model keeps the stat of the file its backup was taken from,
/// so saving over a file changed on disk since then (a `git pull` between quit and restart) fails instead of overwriting it.
#[gpui::test]
fn a_restored_backup_does_not_save_over_a_file_changed_since(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, vcx) = open(cx, &dir, "{}");
    type_x(&workbench, vcx);
    workbench.update_in(vcx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, |_, _, _| {}));
    vcx.run_until_parked();
    let path = dir.join("folder/a.txt");
    std::fs::write(&path, "pulled").unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(10);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();

    let (restored, vcx) = open(cx, &dir, "{}");
    restored.update_in(vcx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.save", vec![], window, cx));
    vcx.run_until_parked();
    restored.read_with(vcx, |workbench, _| {
        let model = workbench.editors.model("file", &path).unwrap();
        assert!(model.is_dirty());
        assert_eq!(model.document().lines.join("\n"), "xa");
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "pulled", "the change on disk is kept");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// backupMainService.ts `registerFolderBackup`: a folder window backs up in the folder's own backup home, listed under
/// `folders` in workspaces.json.
#[gpui::test]
fn a_folder_window_backs_up_in_the_folders_backup_home(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    let folder = dir.join("folder");
    let id = exthost::session::workspace_id(&config::workspace::Workspace::folder(folder.clone()));
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    assert_eq!(backups::list(&dir.join("user/Backups").join(id)).len(), 1);
    let workspaces: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("user/Backups/workspaces.json")).unwrap()).unwrap();
    assert_eq!(workspaces["folders"], json!([{ "folderUri": file_uri(&folder) }]));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// textFileEditorModel.ts `doResolveFromBackup`: the backup of a file that is gone still opens, dirty with the
/// backed up text, and orphaned when its meta says so.
#[gpui::test]
fn a_backup_of_a_deleted_file_restores_as_an_orphaned_model(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, vcx) = open(cx, &dir, "{}");
    let home = workbench.read_with(vcx, |workbench, _| workbench.lifecycle.backups.home.clone().unwrap());
    let gone = dir.join("folder/gone.txt");
    let resource = crate::uri::Uri::file(&gone.to_string_lossy());
    let stat = (UNIX_EPOCH + Duration::from_secs(1), 4);
    let meta = file_meta(&gone, true, Some(stat)).unwrap();
    assert_eq!(meta_stat(&meta), Some(stat));
    backups::write(&home, &resource, "", Some(&meta), b"kept").unwrap();

    let (restored, vcx) = open(cx, &dir, "{}");
    let state = restored.read_with(vcx, |workbench, _| {
        let model = workbench.editors.model("file", &gone).unwrap();
        (model.is_dirty(), model.document().lines.join("\n"), workbench.text_files.orphaned.contains(&gone))
    });
    assert_eq!(state, (true, "kept".to_owned(), true));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// untitledTextEditorHandler.ts: with hot exit the editor part keeps an untitled editor in its place, and the
/// restored window shows it there with its backed up text instead of opening it again at the end.
#[gpui::test]
fn an_untitled_editor_comes_back_in_its_tab(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, vcx) = open(cx, &dir, "{}");
    workbench.update_in(vcx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.closeAllEditors", vec![], window, cx));
    workbench.update_in(vcx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.files.newUntitledFile", vec![], window, cx));
    vcx.run_until_parked();
    type_x(&workbench, vcx);
    workbench.update_in(vcx, |workbench, window, cx| workbench.open_file(dir.join("folder/a.txt"), false, window, cx));
    vcx.run_until_parked();
    workbench.update_in(vcx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, |_, _, _| {}));
    vcx.run_until_parked();
    let editor_part = workbench.read_with(vcx, |workbench, _| workbench.workspace_storage.lock().unwrap().get("memento/workbench.parts.editor").map(str::to_owned).unwrap());

    let (restored, vcx) = open_with_editor_part(cx, &dir, "{}", Some(editor_part));
    let tabs = restored.read_with(vcx, |workbench, _| {
        let group = workbench.editor_group_id();
        workbench.editors.group_tabs(group).0.iter().map(|editor| (editor.document().name(), editor.is_dirty(), editor.document().lines.join("\n"))).collect::<Vec<_>>()
    });
    assert_eq!(tabs, vec![("Untitled-1".to_string(), true, "x".to_string()), ("a.txt".to_string(), false, "a".to_string())]);
    assert_eq!(restored.read_with(vcx, |workbench, _| workbench.dirty_working_copy_count()), 1, "the explorer's badge");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `files.hotExit: off` asks instead; without dialogs that is Don't Save, which reverts and leaves no backup.
#[gpui::test]
fn hot_exit_off_asks(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, r#"{ "files.hotExit": "off" }"#);
    workbench.update(cx, |workbench, _| workbench.skip_dialogs = true);
    type_x(&workbench, cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, |_, _, _| {}));
    cx.run_until_parked();
    assert!(backups_of(&workbench, cx).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// electron-browser workingCopyBackupTracker.ts `shouldBackupBeforeShutdown`: on Windows and Linux the app quits right
/// after its last window closes, so closing it backs up without asking; on macOS the app stays and the close asks,
/// which is Don't Save without dialogs.
#[gpui::test]
fn closing_the_last_window_backs_up_on_windows_and_linux(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    workbench.update(cx, |workbench, _| workbench.skip_dialogs = true);
    type_x(&workbench, cx);
    let closed = Rc::new(Cell::new(false));
    let done = closed.clone();
    workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Close, window, cx, move |_, _, _| done.set(true)));
    cx.run_until_parked();
    assert!(closed.get(), "no veto");
    let backed_up = backups_of(&workbench, cx).len() == 1;
    assert_eq!(backed_up, cfg!(not(target_os = "macos")), "the last window backs up everywhere but on macOS");
    assert_eq!(std::fs::read_to_string(dir.join("folder/a.txt")).unwrap(), "a", "nothing saved");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The same close with another window open does not quit the app, so it asks on every OS.
#[gpui::test]
fn closing_a_window_while_another_stays_open_asks(cx: &mut TestAppContext) {
    let other = scratch();
    open(cx, &other, "{}");
    let dir = scratch();
    let (workbench, cx) = open(cx, &dir, "{}");
    workbench.update(cx, |workbench, _| workbench.skip_dialogs = true);
    type_x(&workbench, cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Close, window, cx, |_, _, _| {}));
    cx.run_until_parked();
    assert!(backups_of(&workbench, cx).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&other).unwrap();
}

const NOTEBOOK: &str = "test-notebook";

/// A window on `<dir>/folder` with a `test-notebook` type for `*.tnb` and its serializer, `a.txt` open; its host
/// messages arrive on the receiver.
fn open_with_notebooks<'a>(cx: &'a mut TestAppContext, dir: &Path) -> (gpui::Entity<Workbench>, std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, &'a mut VisualTestContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let folder = dir.join("folder");
    std::fs::create_dir_all(dir.join("user/User")).unwrap();
    let workspace = config::workspace::Workspace::folder(folder.clone());
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("user/User"), Some(workspace.clone()))));
    let user_data = dir.join("user");
    let (sender, receiver) = std::sync::mpsc::channel();
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), Some(workspace), Languages::new(&[]), settings, HostSync::new(sender), cx);
        let description = json!({ "contributes": { "notebooks": [{ "type": NOTEBOOK, "displayName": "Test", "selector": [{ "filenamePattern": "*.tnb" }] }] } });
        workbench.extensions = vec![exthost::scan::ScannedExtension { id: "port.test".into(), location: "/ext".into(), description: description.into() }];
        workbench.host.notebooks.serializers.push(crate::notebook::Serializer { handle: 1, view_type: NOTEBOOK.into(), options: json!({}), registration: Value::Null });
        // A REPL editor's notebook type (ReplEditorInput).
        workbench.host.notebooks.serializers.push(crate::notebook::Serializer { handle: 2, view_type: "jupyter-notebook".into(), options: json!({}), registration: json!({}) });
        // The interactive window's notebook type (extHostInteractive.ts registers its serializer).
        workbench.host.notebooks.serializers.push(crate::notebook::Serializer { handle: 3, view_type: "interactive".into(), options: json!({}), registration: json!({}) });
        workbench.start_backups(&user_data, None, window, cx);
        workbench.open_file(folder.join("a.txt"), true, window, cx);
        workbench
    });
    cx.run_until_parked();
    (workbench, receiver, cx)
}

/// The next host message to `method`, the ones before it dropped.
fn next_message(receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>, method: &str) -> crate::host_sync::HostMessage {
    loop {
        let message = receiver.try_recv().unwrap_or_else(|_| panic!("no {method}"));
        if message.method == method {
            return message;
        }
    }
}

fn answer(message: crate::host_sync::HostMessage, value: Value, cx: &mut VisualTestContext) {
    let _ = message.reply.expect("a call").send(Ok(value));
    cx.run_until_parked();
}

#[gpui::test]
fn the_host_moves_and_closes_a_notebook_tab_by_its_id(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = crate::uri::Uri::file(&path.to_string_lossy());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    workbench.update_in(cx, |w, window, cx| drop(w.open_notebook(uri.to_json(), NOTEBOOK.into(), json!({}), window, cx)));
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    assert!(workbench.read_with(cx, |w, _| w.active_notebook_editor().is_some()));
    crate::workbench::actions::check_published_tab_commands(&workbench, cx);
    std::fs::remove_dir_all(dir).unwrap();
}

fn notebook_data(source: &str) -> Value {
    json!({ "metadata": {}, "cells": [{ "cellKind": 2, "language": "python", "source": source, "outputs": [], "metadata": {} }] })
}

/// A file saved as a notebook: its tab stays until the serializer answers, and the notebook then takes its place.
#[gpui::test]
fn a_notebook_replaces_the_saved_tab_once_it_is_resolved(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    for name in ["a.tnb", "b.txt", "c.txt"] {
        std::fs::write(dir.join("folder").join(name), "saved").unwrap();
    }
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let names = |cx: &mut VisualTestContext| workbench.read_with(cx, |w, _| w.editors.editors.iter().map(|tab| tab.document().name()).collect::<Vec<_>>());
    workbench.update_in(cx, |w, window, cx| {
        for name in ["b.txt", "c.txt"] {
            w.open_file(dir.join("folder").join(name), true, window, cx);
        }
        w.editors.activate(0);
        let tab = w.editors.active_tab().unwrap().model_id;
        w.replace_tab_with_file(tab, &path, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(names(cx), ["a.txt", "b.txt", "c.txt"]);
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    assert_eq!(names(cx), ["a.txt", "b.txt", "c.txt"]);
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    assert_eq!(names(cx), ["a.tnb", "b.txt", "c.txt"]);
    workbench.read_with(cx, |w, _| assert_eq!(w.editors.active_index(), Some(0)));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn a_notebook_replaces_the_saved_tab_that_moved_while_it_resolved(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    workbench.update_in(cx, |w, window, cx| {
        let tab = w.editors.active_tab().unwrap().model_id;
        w.replace_tab_with_file(tab, &path, window, cx);
    });
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    let serializer = next_message(&receiver, "$dataToNotebook");
    crate::workbench::editor_groups::tests::move_active_editor_to_another_group(&workbench, cx);
    answer(serializer, notebook_data("x"), cx);
    workbench.read_with(cx, |w, _| {
        let schemes = |group| w.editors.group_tabs(group).0.iter().map(|tab| tab.document().scheme.clone()).collect::<Vec<_>>();
        assert_eq!(w.groups_in_grid_order().into_iter().map(schemes).collect::<Vec<_>>(), [["untitled"], [crate::notebook::NOTEBOOK_EDITOR_SCHEME]]);
    });
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn a_resolving_notebook_keeps_its_source_after_focus_and_column_change(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let (source, other) = workbench.update_in(cx, |w, window, cx| {
        let source = w.editors.id;
        let tab = w.editors.active_tab().unwrap().model_id;
        let other = w.add_group_beside(crate::editor_grid::Direction::Right);
        w.focus_group(source, window, cx);
        let uri = crate::editor::uri_value("file", &path);
        drop(w.open_with_resolver_in_group(&uri, Some(NOTEBOOK), json!({ "pinned": true }), Some((source, tab)), window, cx));
        (source, other)
    });
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    workbench.update_in(cx, |w, window, cx| {
        w.add_group_beside(crate::editor_grid::Direction::Left);
        w.focus_group(other, window, cx);
    });
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    workbench.read_with(cx, |w, _| {
        let shown = |group| w.editors.group_tabs(group).0.iter().any(|tab| tab.document().scheme == crate::notebook::NOTEBOOK_EDITOR_SCHEME);
        assert!(shown(source));
        assert!(!shown(other));
        assert_eq!(w.editors.id, other);
    });
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn closing_the_notebooks_source_does_not_publish_it_or_detach_the_existing_view(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let resource = crate::editor::uri_value("file", &path);
    let key = crate::notebook::uri_string(&resource);
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let source = workbench.update_in(cx, |w, window, cx| {
        let origin = (w.editors.id, w.editors.active_tab().unwrap().model_id);
        let args = [json!({"id": "port.old-notebook-view"}), json!("port.old-notebook-view"), json!({}), json!({})];
        drop(w.handle_custom_editors_request("$registerTextEditorProvider", &args, window, cx));
        drop(w.open_custom_editor("port.old-notebook-view".into(), resource.clone(), None, json!({"position": 0, "pinned": true}), window, cx));
        origin
    });
    cx.run_until_parked();
    answer(next_message(&receiver, "$resolveCustomEditor"), Value::Null, cx);
    let outcome = workbench.update_in(cx, |w, window, cx| {
        assert!(w.webview_panels.panels.iter().any(|panel| panel.view_type == "port.old-notebook-view"));
        w.open_with_resolver_in_group(&resource, Some(NOTEBOOK), json!({"pinned": true}), Some(source), window, cx)
    });
    let crate::commands::Outcome::Pending(mut reply) = outcome else { panic!("pending notebook open") };
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    workbench.update_in(cx, |w, _, cx| {
        let origin = w.editors.editors.iter().position(|editor| editor.model_id == source.1).unwrap();
        w.editors.close(origin);
        w.editors_changed(cx);
    });
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    let Some(Err(error)) = reply.try_recv().unwrap() else { panic!("closed origin must refuse the change") };
    assert_eq!(error["message"], "The source editor was closed");
    workbench.read_with(cx, |w, _| {
        assert!(w.host.notebooks.model(&key).is_none() && !w.host.notebooks.held.contains(&key));
        assert!(w.webview_panels.panels.iter().any(|panel| panel.view_type == "port.old-notebook-view"));
    });
    assert!(!receiver.try_iter().any(|message| message.method == "$acceptDocumentAndEditorsDelta"));
    std::fs::remove_dir_all(dir).unwrap();
}

fn open_dirty_notebook(
    workbench: &gpui::Entity<Workbench>,
    receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>,
    uri: &Uri,
    cx: &mut VisualTestContext,
) {
    workbench.update_in(cx, |w, window, cx| drop(w.open_notebook(uri.to_json(), NOTEBOOK.into(), json!({}), window, cx)));
    cx.run_until_parked();
    answer(next_message(receiver, "resolveTextContent"), json!("saved"), cx);
    answer(next_message(receiver, "$dataToNotebook"), notebook_data("x"), cx);
    workbench.update_in(cx, |w, window, cx| window.focus(&w.editor_focus, cx));
    type_x(workbench, cx);
}

/// Stop the serializer at the first snapshot so another edit, revert or quit can race its reply.
fn pending_notebook_backup(
    workbench: &gpui::Entity<Workbench>,
    receiver: &std::sync::mpsc::Receiver<crate::host_sync::HostMessage>,
    uri: &Uri,
    cx: &mut VisualTestContext,
) -> crate::host_sync::HostMessage {
    open_dirty_notebook(workbench, receiver, uri, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    let first = next_message(receiver, "$notebookToData");
    assert_eq!(first.args[1]["$withBuffers"]["cells"][0]["source"], "xx");
    assert_eq!(workbench.read_with(cx, |w, _| w.lifecycle.backups.text_operations().len()), 1, "moving the backup folder must wait too");
    first
}

fn request_quit(workbench: &gpui::Entity<Workbench>, cx: &mut VisualTestContext) -> Rc<Cell<bool>> {
    let shut_down = Rc::new(Cell::new(false));
    let done = shut_down.clone();
    workbench.update_in(cx, |w, window, cx| {
        w.skip_dialogs = true;
        w.shutdown(ShutdownReason::Quit, window, cx, move |_, _, _| done.set(true));
    });
    cx.run_until_parked();
    shut_down
}

/// NativeWorkingCopyBackupTracker.onFinalBeforeShutdown includes modified scratchpads.
/// Hold the only serializer reply while the previously clean text file gets its first edit.
#[gpui::test(iterations = 3)]
fn quit_backs_up_a_text_edit_made_during_the_only_scratchpad_backup(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let uri = Uri::new("untitled", "", "/Interactive-3.interactive", "", "").unwrap().to_json();
    workbench.update(cx, |w, cx| {
        w.host.notebooks.held.push(crate::notebook::uri_string(&uri));
        w.add_notebook(uri, "interactive", &notebook_data("scratch"), true, cx);
        assert!(w.host.notebooks.models.iter().all(|model| !model.dirty));
    });
    let quit = request_quit(&workbench, cx);
    let snapshot = next_message(&receiver, "$notebookToData");
    assert!(!quit.get());
    type_x(&workbench, cx);
    answer(snapshot, json!({ "$vsbuffer": "TkVX" }), cx);
    assert!(quit.get());
    let backups = backups_of(&workbench, cx);
    assert_eq!(backups.len(), 2);
    let contents: Vec<_> = backups.iter().map(|path| backups::resolve(path).unwrap().content).collect();
    assert!(contents.iter().any(|bytes| bytes == b"NEW"));
    assert!(contents.iter().any(|bytes| bytes == b"xa"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn quit_rechecks_custom_documents_after_a_notebook_serializer_replies(cx: &mut TestAppContext) {
    let dir = scratch();
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let uri = Uri::file(&dir.join("folder/a.tnb").to_string_lossy()).to_json();
    workbench.update(cx, |w, cx| w.add_notebook(uri, NOTEBOOK, &notebook_data("held"), true, cx));
    let quit = request_quit(&workbench, cx);
    let snapshot = next_message(&receiver, "$notebookToData");
    workbench.update(cx, |w, cx| {
        let custom = Uri::file(&dir.join("folder/b.custom").to_string_lossy()).to_json();
        w.custom_document_created(custom, "test.custom".into(), true, true, cx);
    });
    answer(snapshot, json!({ "$vsbuffer": "TkVX" }), cx);
    assert!(!quit.get(), "the custom document now needs its own backup");
    std::fs::remove_dir_all(dir).unwrap();
}

fn use_transient_outputs(w: &mut Workbench) {
    let serializer = w.host.notebooks.serializers.iter_mut().find(|serializer| serializer.view_type == NOTEBOOK).unwrap();
    serializer.options = json!({ "transientOutputs": true });
}

fn notebook_output_edit() -> Value {
    json!({ "editType": 2, "index": 0, "outputs": [{ "outputId": "result", "items": [{ "mime": "text/plain", "valueBytes": [65] }] }] })
}

#[gpui::test(iterations = 3)]
fn quit_accepts_a_notebook_backup_when_only_transient_outputs_changed(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let key = crate::notebook::uri_string(&uri.to_json());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    workbench.update(cx, |w, _| use_transient_outputs(w));
    open_dirty_notebook(&workbench, &receiver, &uri, cx);
    let quit = request_quit(&workbench, cx);
    let backup = next_message(&receiver, "$notebookToData");
    assert!(!quit.get());
    workbench.update(cx, |w, cx| {
        let version = w.host.notebooks.model(&key).unwrap().version_id;
        w.apply_notebook_edits(&key, &[notebook_output_edit()], cx).unwrap();
        let model = w.host.notebooks.model(&key).unwrap();
        assert_eq!(model.version_id, version + 1);
        assert_eq!(model.cells[0].outputs.len(), 1);
    });
    answer(backup, json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    assert!(quit.get(), "the serializer already covered every persistent change");
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"BACKUP");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn notebook_save_clears_dirty_after_transient_output_during_serialization(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let key = crate::notebook::uri_string(&uri.to_json());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    workbench.update(cx, |w, _| use_transient_outputs(w));
    let backup = pending_notebook_backup(&workbench, &receiver, &uri, cx);
    let mut saved = workbench.update(cx, |w, cx| w.save_notebook(&key, cx));
    cx.run_until_parked();
    let save = next_message(&receiver, "$notebookToData");
    workbench.update(cx, |w, cx| w.apply_notebook_edits(&key, &[notebook_output_edit()], cx).unwrap());
    answer(save, json!({ "$vsbuffer": "U0FWRUQ=" }), cx);
    receiver.try_iter().find_map(|message| message.files).expect("save writes the notebook").run(&mut files::disk::Disk);
    cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(true));
    assert!(backup.reply.as_ref().unwrap().is_canceled());
    assert!(!workbench.read_with(cx, |w, _| w.host.notebooks.model(&key).unwrap().dirty));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn notebook_save_as_replaces_the_draft_after_transient_output_during_the_dialog(cx: &mut TestAppContext) {
    save_as_with_output_during_the_dialog(cx, true);
}

#[gpui::test(iterations = 3)]
fn notebook_save_as_preserves_the_draft_after_persistent_output_during_the_dialog(cx: &mut TestAppContext) {
    save_as_with_output_during_the_dialog(cx, false);
}

fn save_as_with_output_during_the_dialog(cx: &mut TestAppContext, transient: bool) {
    let dir = scratch();
    let target = dir.join("folder/saved.tnb");
    let uri = Uri::new("untitled", "", "/Untitled-1.tnb", "", "").unwrap().to_json();
    let key = crate::notebook::uri_string(&uri);
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let mut saved = workbench.update_in(cx, |w, window, cx| {
        if transient {
            use_transient_outputs(w);
        }
        w.add_notebook(uri, NOTEBOOK, &notebook_data("draft"), true, cx);
        w.show_notebook(&key, &json!({ "pinned": true }), window, cx).unwrap();
        w.save_notebook_as(&key, cx)
    });
    cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), None);
    workbench.update(cx, |w, cx| w.apply_notebook_edits(&key, &[notebook_output_edit()], cx).unwrap());
    cx.simulate_new_path_selection(|_| Some(target.clone()));
    cx.run_until_parked();
    let snapshot = next_message(&receiver, "$notebookToData");
    assert_eq!(snapshot.args[1]["$withBuffers"]["cells"][0]["outputs"], json!([]));
    answer(snapshot, json!({ "$vsbuffer": "U0FWRUQ=" }), cx);
    receiver.try_iter().find_map(|message| message.files).expect("write the chosen target").run(&mut files::disk::Disk);
    cx.run_until_parked();
    let completed = saved.try_recv().unwrap().expect("Save As finished");
    assert_eq!(std::fs::read(&target).unwrap(), b"SAVED");
    if transient {
        assert!(completed);
        answer(next_message(&receiver, "resolveTextContent"), json!("SAVED"), cx);
        answer(next_message(&receiver, "$dataToNotebook"), notebook_data("draft"), cx);
        let target_key = crate::notebook::uri_string(&exthost::scan::file_uri(&target));
        workbench.read_with(cx, |w, _| {
            assert!(w.host.notebooks.model(&key).is_none());
            assert_eq!(w.active_notebook_editor().unwrap().notebook, target_key);
        });
    } else {
        workbench.read_with(cx, |w, _| {
            let draft = w.host.notebooks.model(&key).unwrap();
            assert!(draft.dirty);
            assert_eq!(draft.cells[0].outputs[0].id, "result");
            assert_eq!(w.active_notebook_editor().unwrap().notebook, key);
        });
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_vetoes_a_notebook_edited_while_serializing_its_shutdown_backup(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    open_dirty_notebook(&workbench, &receiver, &uri, cx);
    // Quit before the debounce fires. This snapshot belongs to the final shutdown participant.
    let quit = request_quit(&workbench, cx);
    let first = next_message(&receiver, "$notebookToData");
    assert_eq!(first.args[1]["$withBuffers"]["cells"][0]["source"], "xx");
    type_x(&workbench, cx);
    answer(first, json!({ "$vsbuffer": "T0xE" }), cx);
    assert!(!quit.get());
    workbench.read_with(cx, |w, _| {
        assert_eq!(w.lifecycle.backups.suspensions, 0);
        assert!(w.lifecycle.backups.notebooks.backed_up.is_empty());
    });

    let retry = request_quit(&workbench, cx);
    let current = next_message(&receiver, "$notebookToData");
    assert_eq!(current.args[1]["$withBuffers"]["cells"][0]["source"], "xxx");
    answer(current, json!({ "$vsbuffer": "TkVX" }), cx);
    assert!(retry.get());
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"NEW");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_rechecks_notebooks_that_became_dirty_during_another_shutdown_backup(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let other = Uri::file(&dir.join("folder/b.tnb").to_string_lossy());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    open_dirty_notebook(&workbench, &receiver, &uri, cx);
    let quit = request_quit(&workbench, cx);
    let first = next_message(&receiver, "$notebookToData");
    workbench.update(cx, |w, cx| w.add_notebook(other.to_json(), NOTEBOOK, &notebook_data("second"), true, cx));
    answer(first, json!({ "$vsbuffer": "T05F" }), cx);
    assert!(!quit.get(), "the first snapshot is current but the new notebook has none");
    let retry = request_quit(&workbench, cx);
    let second = next_message(&receiver, "$notebookToData");
    assert_eq!(second.args[1]["$withBuffers"]["cells"][0]["source"], "second");
    answer(second, json!({ "$vsbuffer": "VFdP" }), cx);
    assert!(retry.get());
    assert_eq!(backups_of(&workbench, cx).len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_rechecks_a_reopened_notebook_but_does_not_wait_for_a_released_one(cx: &mut TestAppContext) {
    let dir = scratch();
    let uri = Uri::new("untitled", "", "/Interactive-2.interactive", "", "").unwrap();
    let key = crate::notebook::uri_string(&uri.to_json());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    type_x(&workbench, cx); // A dirty text file triggers hot exit alongside the modified scratchpad.
    workbench.update(cx, |w, cx| {
        w.host.notebooks.held.push(key.clone());
        w.add_notebook(uri.to_json(), "interactive", &notebook_data("old"), true, cx);
    });
    let quit = request_quit(&workbench, cx);
    let old = next_message(&receiver, "$notebookToData");
    workbench.update(cx, |w, cx| {
        let version = notebook_version(w.host.notebooks.model(&key).unwrap());
        w.host.notebooks.held.clear();
        w.send_notebook_changes();
        assert!(w.host.notebooks.model(&key).is_none());
        w.host.notebooks.held.push(key.clone());
        w.add_notebook(uri.to_json(), "interactive", &notebook_data("new"), true, cx);
        assert!(version != notebook_version(w.host.notebooks.model(&key).unwrap()));
    });
    cx.run_until_parked();
    assert!(old.reply.as_ref().unwrap().is_canceled());
    assert!(!quit.get(), "the replacement also starts at version zero");
    let retry = request_quit(&workbench, cx);
    let new = next_message(&receiver, "$notebookToData");
    assert_eq!(new.args[1]["$withBuffers"]["cells"][0]["source"], "new");
    workbench.update(cx, |w, _| {
        w.host.notebooks.held.clear();
        w.send_notebook_changes();
    });
    cx.run_until_parked();
    assert!(new.reply.as_ref().unwrap().is_canceled());
    assert!(retry.get(), "the closed notebook no longer needs a backup");
    assert_eq!(backups_of(&workbench, cx).len(), 1, "only the text file remains");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_does_not_wait_for_a_discarded_notebook_serializer_after_save_and_edit(cx: &mut TestAppContext) {
    save_and_edit_with_a_pending_backup(cx, false);
}

#[gpui::test(iterations = 3)]
fn quit_does_not_wait_for_a_saved_notebook_snapshot_when_edited_during_save(cx: &mut TestAppContext) {
    save_and_edit_with_a_pending_backup(cx, true);
}

fn save_and_edit_with_a_pending_backup(cx: &mut TestAppContext, edit_before_save_reply: bool) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let key = crate::notebook::uri_string(&uri.to_json());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let old = pending_notebook_backup(&workbench, &receiver, &uri, cx);
    assert!(old.cancellable);
    // Keep frame-based cleanup suspended across the save and the next edit.
    let mut saved = workbench.update(cx, |w, cx| {
        w.suspend_backups(true, cx);
        w.save_notebook(&key, cx)
    });
    cx.run_until_parked();
    answer(next_message(&receiver, "$notebookToData"), json!({ "$vsbuffer": "U0FWRUQ=" }), cx);
    let write = receiver.try_iter().find_map(|message| message.files).expect("save writes the notebook");
    if edit_before_save_reply {
        type_x(&workbench, cx);
    }
    write.run(&mut files::disk::Disk);
    cx.run_until_parked();
    assert_eq!(saved.try_recv().unwrap(), Some(true));
    assert!(old.reply.as_ref().unwrap().is_canceled());
    if !edit_before_save_reply {
        type_x(&workbench, cx);
    }
    workbench.update(cx, |w, cx| w.suspend_backups(false, cx));

    let quit = request_quit(&workbench, cx);
    let current = next_message(&receiver, "$notebookToData");
    assert_eq!(current.args[1]["$withBuffers"]["cells"][0]["source"], "xxx");
    answer(current, json!({ "$vsbuffer": "TkVX" }), cx);
    assert!(quit.get());
    answer(old, json!({ "$vsbuffer": "T0xE" }), cx);
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"NEW");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn notebook_backups_serialize_edits_and_revert_cancels_the_in_flight_snapshot(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let key = crate::notebook::uri_string(&uri.to_json());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let first = pending_notebook_backup(&workbench, &receiver, &uri, cx);
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    assert!(!receiver.try_iter().any(|message| message.method == "$notebookToData"), "the first snapshot is still being serialized");
    answer(first, json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    let previous = backups_of(&workbench, cx);
    assert_eq!(previous.len(), 1);
    assert_eq!(backups::resolve(&previous[0]).unwrap().content, b"BACKUP");

    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    let second = next_message(&receiver, "$notebookToData");
    assert_eq!(second.args[1]["$withBuffers"]["cells"][0]["source"], "xxx");
    workbench.update(cx, |w, cx| w.revert_notebook(&key, cx));
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    assert!(backups_of(&workbench, cx).is_empty(), "revert discards the previous backup immediately");
    assert!(second.reply.as_ref().unwrap().is_canceled());
    workbench.update_in(cx, |w, window, cx| window.focus(&w.editor_focus, cx));
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    let third = next_message(&receiver, "$notebookToData");
    assert_eq!(third.args[1]["$withBuffers"]["cells"][0]["source"], "xx");
    answer(second, json!({ "$vsbuffer": "TEFURQ==" }), cx);
    assert!(backups_of(&workbench, cx).is_empty(), "a late serializer must not restore a reverted backup");
    answer(third, json!({ "$vsbuffer": "TkVX" }), cx);
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"NEW");
    assert!(workbench.read_with(cx, |w, _| w.lifecycle.backups.text_operations().is_empty()));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_skips_a_superseded_serializer_but_still_backs_up_the_live_notebook(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let first = pending_notebook_backup(&workbench, &receiver, &uri, cx);
    type_x(&workbench, cx);
    let quit = request_quit(&workbench, cx);
    assert!(!quit.get());
    assert!(first.reply.as_ref().unwrap().is_canceled());
    let current = next_message(&receiver, "$notebookToData");
    assert_eq!(current.args[1]["$withBuffers"]["cells"][0]["source"], "xxx");
    answer(current, json!({ "$vsbuffer": "TkVX" }), cx);
    assert!(quit.get());
    answer(first, json!({ "$vsbuffer": "T0xE" }), cx);
    assert_eq!(backups::resolve(&backups_of(&workbench, cx)[0]).unwrap().content, b"NEW");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test(iterations = 3)]
fn quit_joins_the_notebook_write_before_checking_its_version(cx: &mut TestAppContext) {
    let dir = scratch();
    let path = dir.join("folder/a.tnb");
    std::fs::write(&path, "saved").unwrap();
    let uri = Uri::file(&path.to_string_lossy());
    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let home = workbench.read_with(cx, |w, _| w.lifecycle.backups.home.clone().unwrap());
    let first = pending_notebook_backup(&workbench, &receiver, &uri, cx);
    let shut_down = request_quit(&workbench, cx);
    assert!(!shut_down.get());
    answer(first, json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    assert!(!receiver.try_iter().any(|message| message.method == "$notebookToData"), "the completed version needs no second serialization");
    assert!(shut_down.get());
    let files = backups::list(&home);
    assert_eq!(files.len(), 1);
    assert_eq!(backups::resolve(&files[0]).unwrap().content, b"BACKUP");
    std::fs::remove_dir_all(dir).unwrap();
}

/// notebookEditorModel.ts with workingCopyBackupTracker.ts: a dirty notebook backs up the serializer's bytes as a
/// `notebook/<type>/<type>` working copy, a quit keeps it, the next window opens the notebook in the background
/// from it (`$dataToNotebook` of the backed up bytes) and dirty, and a revert drops the backup.
#[gpui::test]
fn a_dirty_notebook_backs_up_through_its_serializer_and_opens_from_its_backup(cx: &mut TestAppContext) {
    let dir = scratch();
    std::fs::write(dir.join("folder/a.tnb"), "saved").unwrap();
    let uri = crate::uri::Uri::file(&dir.join("folder/a.tnb").to_string_lossy());
    let key = crate::notebook::uri_string(&uri.to_json());
    let home;
    {
        let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
        home = workbench.read_with(cx, |workbench, _| workbench.lifecycle.backups.home.clone().unwrap());
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.open_notebook(uri.to_json(), NOTEBOOK.into(), json!({}), window, cx)));
        cx.run_until_parked();
        answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
        answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
        workbench.update_in(cx, |workbench, window, cx| {
            window.focus(&workbench.editor_focus, cx);
            _ = workbench.execute_command("type", vec![json!({ "text": "1" })], window, cx);
        });
        cx.run_until_parked();
        assert!(workbench.read_with(cx, |workbench, _| workbench.host.notebooks.model(&key).unwrap().dirty));
        cx.executor().advance_clock(BACKUP_DELAY);
        cx.run_until_parked();
        let to_data = next_message(&receiver, "$notebookToData");
        assert_eq!(to_data.args[1]["$withBuffers"]["cells"][0]["source"], "1x");
        answer(to_data, json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
        let backups = backups::list(&home);
        assert_eq!(backups.len(), 1);
        let backup = backups::resolve(&backups[0]).unwrap();
        assert_eq!((backup.resource, backup.type_id.as_str(), backup.content.as_slice()), (uri.clone(), "notebook/test-notebook/test-notebook", b"BACKUP".as_slice()));
        assert_eq!(backup.meta.unwrap()["size"], 5, "the file's stat");

        let shut_down = Rc::new(Cell::new(false));
        let done = shut_down.clone();
        workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, move |_, _, _| done.set(true)));
        cx.run_until_parked();
        let pending: Vec<&str> = receiver.try_iter().map(|message| message.method).collect();
        assert!(shut_down.get(), "no veto {pending:?}");
        assert_eq!(backups::list(&home).len(), 1, "a dirty notebook alone keeps the backups");
    }

    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let from_backup = next_message(&receiver, "$dataToNotebook");
    assert_eq!(from_backup.args[1], json!({ "$vsbuffer": "QkFDS1VQ" }));
    answer(from_backup, notebook_data("1x"), cx);
    let (dirty, active) = workbench.read_with(cx, |workbench, _| (workbench.host.notebooks.model(&key).unwrap().dirty, workbench.editors.active_tab().unwrap().document().name()));
    assert!(dirty);
    assert_eq!(active, "a.txt", "the notebook opens in the background");

    workbench.update(cx, |workbench, cx| workbench.revert_notebook(&key, cx));
    cx.run_until_parked();
    answer(next_message(&receiver, "resolveTextContent"), json!("saved"), cx);
    answer(next_message(&receiver, "$dataToNotebook"), notebook_data("x"), cx);
    assert!(backups::list(&home).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// repl.contribution.ts `ReplWindowWorkingCopyEditorHandler`: a `notebook/jupyter-notebook/repl` backup opens a REPL
/// editor on its notebook, resolved from it, and the REPL's notebook backs up under that type id again.
#[gpui::test]
fn a_repl_backup_opens_a_repl_editor(cx: &mut TestAppContext) {
    let dir = scratch();
    let uri = crate::uri::Uri::new("untitled", "", "Untitled-1.ipynb", "", "").unwrap();
    let key = crate::notebook::uri_string(&uri.to_json());
    let home = {
        let (workbench, _, cx) = open_with_notebooks(cx, &dir);
        workbench.read_with(cx, |workbench, _| workbench.lifecycle.backups.home.clone().unwrap())
    };
    backups::write(&home, &uri, "notebook/jupyter-notebook/repl", None, b"REPL").unwrap();

    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let from_backup = next_message(&receiver, "$dataToNotebook");
    assert_eq!(from_backup.args[1], json!({ "$vsbuffer": "UkVQTA==" }));
    answer(from_backup, notebook_data("print(1)"), cx);
    let (repl, tabs) = workbench.read_with(cx, |workbench, _| {
        let repl = workbench.host.notebooks.interactives.iter().any(|interactive| interactive.repl && interactive.notebook == key);
        (repl, workbench.editors.editors.len())
    });
    assert!(repl, "a REPL editor shows the notebook");
    assert_eq!(tabs, 2, "next to a.txt");

    // The restored notebook is an untitled REPL scratchpad: not dirty, but modified, so it backs up again.
    assert!(workbench.read_with(cx, |workbench, _| !workbench.host.notebooks.model(&key).unwrap().dirty));
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    answer(next_message(&receiver, "$notebookToData"), json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    let backups: Vec<(String, Vec<u8>)> = backups::list(&home).iter().filter_map(|path| backups::resolve(path)).map(|backup| (backup.type_id, backup.content)).collect();
    assert_eq!(backups, [("notebook/jupyter-notebook/repl".to_owned(), b"BACKUP".to_vec())]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// interactive.contribution.ts `InteractiveWindowWorkingCopyEditorHandler`: a `notebook/interactive/interactive`
/// backup opens an interactive window on its notebook, resolved from it, with the input of its number
/// (`createEditor`), and the window's scratchpad notebook, modified but not dirty, backs up again.
#[gpui::test]
fn an_interactive_window_backup_opens_an_interactive_window(cx: &mut TestAppContext) {
    let dir = scratch();
    let uri = crate::uri::Uri::new("untitled", "", "/Interactive-2.interactive", "", "").unwrap();
    let key = crate::notebook::uri_string(&uri.to_json());
    let home = {
        let (workbench, _, cx) = open_with_notebooks(cx, &dir);
        workbench.read_with(cx, |workbench, _| workbench.lifecycle.backups.home.clone().unwrap())
    };
    backups::write(&home, &uri, "notebook/interactive/interactive", None, b"IW").unwrap();

    let (workbench, receiver, cx) = open_with_notebooks(cx, &dir);
    let from_backup = next_message(&receiver, "$dataToNotebook");
    assert_eq!(from_backup.args[1], json!({ "$vsbuffer": "SVc=" }));
    answer(from_backup, notebook_data("print(1)"), cx);
    let (input, dirty, tabs) = workbench.read_with(cx, |workbench, _| {
        let input = workbench.host.notebooks.interactives.iter().find(|interactive| !interactive.repl && interactive.notebook == key).map(|interactive| interactive.input.clone());
        (input, workbench.host.notebooks.model(&key).unwrap().dirty, workbench.editors.editors.len())
    });
    assert_eq!(input, Some(json!({ "$mid": 1, "scheme": "vscode-interactive-input", "path": "/InteractiveInput-2" })));
    assert_eq!((dirty, tabs), (false, 2), "a scratchpad, next to a.txt");

    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    answer(next_message(&receiver, "$notebookToData"), json!({ "$vsbuffer": "QkFDS1VQ" }), cx);
    let backups: Vec<(String, Vec<u8>)> = backups::list(&home).iter().filter_map(|path| backups::resolve(path)).map(|backup| (backup.type_id, backup.content)).collect();
    assert_eq!(backups, [("notebook/interactive/interactive".to_owned(), b"BACKUP".to_vec())]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A dirty file whose only editor is in a group other than the active one keeps its backup.
#[gpui::test]
fn a_dirty_file_in_another_group_keeps_its_backup(cx: &mut TestAppContext) {
    let dir = scratch();
    std::fs::write(dir.join("folder/b.txt"), "b").unwrap();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    cx.executor().advance_clock(BACKUP_DELAY);
    cx.run_until_parked();
    assert_eq!(backups_of(&workbench, cx).len(), 1);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.open_file(dir.join("folder/b.txt"), true, window, cx);
        _ = workbench.execute_command("workbench.action.moveEditorToNextGroup", vec![], window, cx);
    });
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| workbench.editors.has_several_groups()));
    assert_eq!(backups_of(&workbench, cx).len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A quit backs up a dirty file whose only editor is in a group other than the active one.
#[gpui::test]
fn quit_backs_up_a_dirty_file_in_another_group(cx: &mut TestAppContext) {
    let dir = scratch();
    std::fs::write(dir.join("folder/b.txt"), "b").unwrap();
    let (workbench, cx) = open(cx, &dir, "{}");
    type_x(&workbench, cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.open_file(dir.join("folder/b.txt"), true, window, cx);
        _ = workbench.execute_command("workbench.action.moveEditorToNextGroup", vec![], window, cx);
    });
    cx.run_until_parked();
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.working_copy_restart_blocker()), Some("workingCopy.backupPending"));
    workbench.update_in(cx, |workbench, window, cx| workbench.shutdown(ShutdownReason::Quit, window, cx, |_, _, _| {}));
    cx.run_until_parked();
    assert_eq!(backups_of(&workbench, cx).len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// backupMainService.ts `registerFolderBackup` and `storeWorkspacesMetadata`: a folder is registered by its URI
/// (`folderUri.toString()`), so a folder of another scheme at the same path is its own entry, and a `file` folder's
/// entry keeps the bytes `URI.file` of its path gave it.
#[gpui::test]
fn a_folder_registers_its_backups_by_its_uri(cx: &mut TestAppContext) {
    let dir = scratch();
    open(cx, &dir, "{}");
    let vfs = crate::vfs(&dir.join("folder"));
    let workspace = config::workspace::Workspace::open_uri(vfs.clone());
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), dir.join("user/User"), Some(workspace.clone()))));
    let user_data = dir.join("user");
    let (workbench, vcx) = cx.add_window_view(|window, cx| {
        let mut workbench = Workbench::new(theme, app_root, Some(workspace), Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx);
        workbench.start_backups(&user_data, None, window, cx);
        workbench
    });
    vcx.run_until_parked();
    let local = json!(file_uri(&dir.join("folder")));
    let expected = format!(r#"{{"rootURIWorkspaces":[],"folders":[{{"folderUri":{local}}},{{"folderUri":{}}}],"emptyWindows":[]}}"#, json!(vfs.to_string(false)));
    assert_eq!(std::fs::read_to_string(backups::workspaces_file(&user_data)).unwrap(), expected);
    let home = workbench.read_with(vcx, |workbench, _| workbench.lifecycle.backups.home.clone()).unwrap();
    assert_eq!(home, user_data.join("Backups").join(exthost::session::workspace_id(&config::workspace::Workspace::open_uri(vfs))));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// rscode#240: windowsMainService.ts `openInBrowserWindow` picks an empty window's backup folder before the window
/// loads, so its workspace storage is opened for it: a restored window's own, else the first empty window backup the
/// last session left, else a new one; `start_backups` then registers that same folder.
#[gpui::test]
fn an_empty_window_backs_up_in_the_folder_its_storage_was_opened_for(cx: &mut TestAppContext) {
    let dir = scratch();
    let user_data = dir.join("user");
    assert_eq!(empty_window_backup_folder(&user_data, Some(&user_data.join("Backups/1791315756173")), &[]), "1791315756173");
    let new = empty_window_backup_folder(&user_data, None, &[]);
    assert!(new.parse::<u128>().is_ok(), "`Date.now()` plus up to a second: {new}");
    std::fs::create_dir_all(user_data.join("Backups/1700000000000/file")).unwrap();
    std::fs::write(user_data.join("Backups/1700000000000/file/a"), "file:///a {}\nx").unwrap();
    backups::register(&user_data, "emptyWindows", json!({ "backupFolder": "1700000000000" }));
    assert_eq!(empty_window_backup_folder(&user_data, None, &[]), "1700000000000", "the last session's empty window backup");

    let theme = load_theme(&[scan_extension(&Path::new(env!("VSCODE_SRC")).join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), user_data.join("User"), None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, Path::new(env!("VSCODE_SRC")).to_path_buf(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    let folder = empty_window_backup_folder(&user_data, Some(&user_data.join("Backups/1791315756173")), &[]);
    workbench.update_in(cx, |workbench, window, cx| workbench.start_backups(&user_data, Some(user_data.join("Backups").join(&folder)), window, cx));
    workbench.read_with(cx, |workbench, _| assert_eq!(workbench.lifecycle.backups.home, Some(user_data.join("Backups/1791315756173"))));
    let workspaces: Value = serde_json::from_str(&std::fs::read_to_string(user_data.join("Backups/workspaces.json")).unwrap()).unwrap();
    assert_eq!(workspaces["emptyWindows"], json!([{ "backupFolder": "1700000000000" }, { "backupFolder": "1791315756173" }]));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// rscode#240: File > New Window beside an open empty window does not take that window's backup folder, and with it
/// its workspace storage: windowsMainService.ts `openInBrowserWindow` gives it a new `createEmptyWorkspaceIdentifier`.
#[gpui::test]
fn a_new_empty_window_does_not_take_an_open_windows_backup_folder(cx: &mut TestAppContext) {
    let dir = scratch();
    let user_data = dir.join("user");
    std::fs::create_dir_all(user_data.join("Backups/1700000000000/untitled")).unwrap();
    std::fs::write(user_data.join("Backups/1700000000000/untitled/a"), "untitled:Untitled-1\nx").unwrap();
    backups::register(&user_data, "emptyWindows", json!({ "backupFolder": "1700000000000" }));
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), user_data.join("User"), None)));
    let open_empty_window = |cx: &mut TestAppContext| {
        let folder = cx.update(|cx| empty_window_backup_folder(&user_data, None, &backup_folders_in_use(cx)));
        let theme = load_theme(&[scan_extension(&Path::new(env!("VSCODE_SRC")).join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let settings = settings.clone();
        let window = cx.add_window(|_, cx| Workbench::new(theme, Path::new(env!("VSCODE_SRC")).to_path_buf(), None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
        window.update(cx, |workbench, window, cx| workbench.start_backups(&user_data, Some(user_data.join("Backups").join(&folder)), window, cx)).unwrap();
        folder
    };
    let first = open_empty_window(cx);
    assert_eq!(first, "1700000000000", "the first window takes the last session's empty window backup");
    let second = open_empty_window(cx);
    assert_ne!(second, first, "the second window gets a folder of its own");
    assert!(second.parse::<u128>().is_ok(), "`Date.now()` plus up to a second: {second}");
    let mut in_use = cx.update(|cx| backup_folders_in_use(cx));
    in_use.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(in_use, expected);
    std::fs::remove_dir_all(&dir).unwrap();
}
