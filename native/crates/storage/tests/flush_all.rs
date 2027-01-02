use std::time::Duration;

use storage::{Storage, flush_all, read_item};

/// The process ends without dropping its storages. In a process of its own: `flush_all` reaches every open storage.
#[test]
fn the_end_of_the_process_writes_what_is_pending_and_waits_for_a_lock() {
    let dir = std::env::temp_dir().join(format!("code-gpui-storage-{}-flush-all", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let paths = [dir.join("profile.db"), dir.join("workspace.db")];
    let mut storages = paths.each_ref().map(|path| Storage::open(path));

    let blocker = rusqlite::Connection::open(&paths[0]).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        blocker.execute_batch("COMMIT").unwrap();
    });
    for storage in &mut storages {
        storage.set("pub.ext", "state".into());
    }
    flush_all();
    for path in &paths {
        assert_eq!(read_item(path, "pub.ext").as_deref(), Some("state"));
    }
    release.join().unwrap();
    drop(storages);
    std::fs::remove_dir_all(dir).unwrap();
}
