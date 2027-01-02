//! Ported from workingCopyBackupService.test.ts (electron-browser).

use super::*;

fn file(path: &str) -> Uri {
    Uri::new("file", "", path, "", "").unwrap()
}

fn untitled(name: &str) -> Uri {
    Uri::new("untitled", "", name, "", "").unwrap()
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("rscode-backups-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    home
}

#[test]
fn hash_identifier_matches_the_upstream_hashes() {
    // "If these hashes change people will lose their backed up files".
    assert_eq!(hash_identifier(&untitled("Untitled-1"), ""), "-7f9c1a2e");
    assert_eq!(hash_identifier(&file("/foo"), ""), "20eb3560");
    assert_eq!(hash_identifier(&Uri::new("vscode-custom", "", "somePath", "", "").unwrap(), ""), "-44972d98");
}

#[test]
fn typed_hash_identifiers_match_the_upstream_hashes() {
    assert_eq!(hash_identifier(&untitled("Untitled-1"), "hashTest"), "-8ad5f4f");
    assert_eq!(hash_identifier(&file("/foo"), "hashTest"), "51e56bf");
    assert_eq!(hash_identifier(&Uri::new("vscode-custom", "", "somePath", "", "").unwrap(), "hashTest"), "502149c7");
    assert_eq!(hash_identifier(&Uri::new("vscode-fragment", "", "", "", "frag").unwrap(), "hashTest"), "6e82ca57");
}

#[test]
fn a_typed_backup_keeps_its_type_id_and_bytes() {
    let home = home("typed");
    let bytes = [b'{', 0xff, b'\n', b'}'];
    write(&home, &file("/a.ipynb"), "notebook/jupyter-notebook/jupyter-notebook", None, &bytes).unwrap();
    let backup = resolve(&backup_path(&home, &file("/a.ipynb"), "notebook/jupyter-notebook/jupyter-notebook")).unwrap();
    assert_eq!(backup, Backup { resource: file("/a.ipynb"), type_id: "notebook/jupyter-notebook/jupyter-notebook".into(), meta: None, content: bytes.to_vec() });
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn backup_paths_are_home_scheme_hash() {
    let home = Path::new("/backups/ws");
    assert_eq!(backup_path(home, &file("/foo"), ""), home.join("file/20eb3560"));
    assert_eq!(backup_path(home, &untitled("Untitled-1"), ""), home.join("untitled/-7f9c1a2e"));
}

#[test]
fn a_backup_holds_the_preamble_then_the_text() {
    let home = home("write");
    let resource = file("/foo");
    write(&home, &resource, "", None, b"").unwrap();
    assert_eq!(std::fs::read_to_string(backup_path(&home, &resource, "")).unwrap(), "file:///foo {\"typeId\":\"\"}\n");
    write(&home, &resource, "", Some(&json!({ "etag": "678", "orphaned": true })), b"test").unwrap();
    assert_eq!(std::fs::read_to_string(backup_path(&home, &resource, "")).unwrap(), "file:///foo {\"etag\":\"678\",\"orphaned\":true,\"typeId\":\"\"}\ntest");
    assert_eq!(list(&home), vec![backup_path(&home, &resource, "")]);
    discard(&home, &resource, "");
    assert!(list(&home).is_empty());
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn resolve_gives_the_text_and_the_meta_back() {
    let home = home("resolve");
    let contents = "Lorem ipsum dolor öäü sit amet \nadipiscing ßß elit\nconsectetur ";
    let meta = json!({ "mtime": 1, "size": 888, "etag": "x", "orphaned": false });
    write(&home, &file("/foo bar.txt"), "", Some(&meta), contents.as_bytes()).unwrap();
    let backup = resolve(&backup_path(&home, &file("/foo bar.txt"), "")).unwrap();
    assert_eq!(backup, Backup { resource: file("/foo bar.txt"), type_id: String::new(), meta: Some(meta), content: contents.into() });
    write(&home, &untitled("Untitled-1"), "", None, b"").unwrap();
    assert_eq!(resolve(&backup_path(&home, &untitled("Untitled-1"), "")).unwrap().meta, None);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn too_large_meta_is_left_out() {
    let home = home("large");
    let meta = json!({ "etag": "Large String".repeat(100 * 1024), "size": 888 });
    write(&home, &file("/foo"), "", Some(&meta), b"text").unwrap();
    let backup = resolve(&backup_path(&home, &file("/foo"), "")).unwrap();
    assert_eq!((backup.meta, backup.content.as_slice()), (None, b"text".as_slice()));
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn broken_meta_and_invalid_backups() {
    let home = home("broken");
    let path = backup_path(&home, &file("/foo"), "");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "file:///foo {broken\ntext").unwrap();
    assert_eq!(resolve(&path).unwrap(), Backup { resource: file("/foo"), type_id: String::new(), meta: None, content: "text".into() });
    std::fs::write(&path, "").unwrap();
    assert_eq!(resolve(&path), None, "empty file");
    std::fs::write(&path, "file:///foo").unwrap();
    assert_eq!(resolve(&path), None, "no preamble end");
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn empty_window_backups_are_the_registered_folders_with_backups() {
    let user_data = home("workspaces");
    register(&user_data, "emptyWindows", json!({ "backupFolder": "1" }));
    register(&user_data, "emptyWindows", json!({ "backupFolder": "2" }));
    register(&user_data, "emptyWindows", json!({ "backupFolder": "2" }));
    write(&user_data.join("Backups/2"), &untitled("Untitled-1"), "", None, b"x").unwrap();
    assert_eq!(empty_window_backups(&user_data), vec!["2".to_owned()]);
    let workspaces: Value = serde_json::from_slice(&std::fs::read(workspaces_file(&user_data)).unwrap()).unwrap();
    assert_eq!(workspaces["emptyWindows"], json!([{ "backupFolder": "1" }, { "backupFolder": "2" }]));
    std::fs::remove_dir_all(&user_data).unwrap();
}

#[cfg(windows)]
#[test]
fn a_locked_text_backup_retries_after_the_destination_is_released() {
    use std::os::windows::fs::OpenOptionsExt;

    let home = home("busy-text");
    let resource = untitled("Untitled-1");
    write(&home, &resource, "", None, b"before").unwrap();
    let path = backup_path(&home, &resource, "");
    // FILE_SHARE_READ | FILE_SHARE_WRITE allows reading but prevents a rename over this file.
    let mut lock = Some(std::fs::OpenOptions::new().read(true).share_mode(3).open(&path).unwrap());
    let mut delays = Vec::new();
    let written = write_with(&home, &resource, "", None, b"after", None, |delay| {
        delays.push(delay);
        drop(lock.take());
    }).unwrap();
    assert!(written);
    assert_eq!(delays, [std::time::Duration::from_millis(10)]);
    assert_eq!(resolve(&path).unwrap().content, b"after");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn rename_cancellable_releases_mutex_during_backoff_and_rechecks_cancellation() {
    let cancelled = Mutex::new(false);
    let mut attempts = 0u32;
    let mut sleeps = Vec::new();
    let published = rename_cancellable_with(
        Some(&cancelled),
        || {
            assert!(cancelled.try_lock().is_err(), "cancellation cannot race publication");
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(32))
        },
        |duration| {
            sleeps.push(duration);
            let mut flag = cancelled.try_lock().expect("cancellation mutex must be unlocked during backoff");
            *flag = true;
        },
        true,
    )
    .unwrap();
    assert!(!published, "cancellation during backoff must prevent publishing a stale backup");
    assert_eq!(attempts, 1, "rename must not be retried after cancellation");
    assert_eq!(sleeps, [std::time::Duration::from_millis(10)]);
}

#[test]
fn rename_cancellable_retries_until_success_when_not_cancelled() {
    let cancelled = Mutex::new(false);
    let mut attempts = 0u32;
    let mut sleeps = Vec::new();
    let published = rename_cancellable_with(
        Some(&cancelled),
        || {
            attempts += 1;
            if attempts < 3 { Err(std::io::Error::from_raw_os_error(5)) } else { Ok(()) }
        },
        |duration| {
            assert!(cancelled.try_lock().is_ok(), "cancellation mutex must be unlocked during backoff");
            sleeps.push(duration);
        },
        true,
    )
    .unwrap();
    assert!(published);
    assert_eq!(attempts, 3);
    assert_eq!(sleeps, [std::time::Duration::from_millis(10), std::time::Duration::from_millis(20)]);
}

#[test]
fn rename_cancellable_stops_at_the_retry_limit_and_propagates_other_errors() {
    for (windows, code, expected) in [(true, 33, 6), (true, 2, 1), (false, 32, 1)] {
        let mut attempts = 0;
        let error = rename_cancellable_with(None, || {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(code))
        }, |_| {}, windows).unwrap_err();
        assert_eq!(attempts, expected);
        assert_eq!(error.raw_os_error(), Some(code));
    }
}
