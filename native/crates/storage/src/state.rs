//! platform/state/node/stateService.ts: `FileStorage`, the `storage.json` of the user data folder that main
//! process services keep their state in (profiles and their associations, the telemetry machine id).
//! Saves are written at once, as `SaveStrategy.IMMEDIATE`; upstream's delayed strategy only batches them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};

type Items = Map<String, Value>;

/// Each service opens a short-lived FileStorage for just one edit. Keep only the keys awaiting
/// publication, including deletions, across those opens. One writer owns a path until it drains
/// or parks after a failure. The lock protects only the queue, never I/O or the retry delay.
#[derive(Default)]
struct Pending {
    changes: Arc<Items>,
    writing: bool,
}

static PENDING: Mutex<BTreeMap<PathBuf, Pending>> = Mutex::new(BTreeMap::new());
static IDLE: Condvar = Condvar::new();
const RETRIES: u8 = 5;

pub struct FileStorage {
    path: PathBuf,
    storage: Items,
    before_init: Items,
    initialized: bool,
    read_failed: bool,
    closed: bool,
}

impl FileStorage {
    pub fn new(path: &Path) -> FileStorage {
        FileStorage { path: path.to_owned(), storage: Items::new(), before_init: Items::new(), initialized: false, read_failed: false, closed: false }
    }

    /// The state service as main.ts creates it.
    pub fn open(path: &Path) -> FileStorage {
        let mut storage = FileStorage::new(path);
        storage.init();
        storage
    }

    /// As in stateService.ts, only a valid JSON object replaces items set before initialization.
    pub fn init(&mut self) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        // Publication can remove the overlay while the old file is open. If a pending batch
        // changed during the read, reload rather than combining two generations of its keys.
        let (disk, changes) = loop {
            let changes = pending_changes(&self.path);
            let disk = read_items(&self.path);
            if changes.as_ref().is_none_or(|before| pending_changes(&self.path).is_some_and(|after| Arc::ptr_eq(before, &after))) {
                break (disk, changes);
            }
        };
        self.read_failed = disk.is_err();
        let disk = disk.unwrap_or_else(|error| {
            eprintln!("[state] reading {}: {error}", self.path.display());
            None
        });
        if let Some(storage) = disk {
            self.storage = storage;
        } else {
            self.before_init = self.storage.clone();
        }
        if let Some(changes) = changes {
            self.before_init.retain(|key, _| !changes.contains_key(key));
            apply(&mut self.storage, &changes);
        }
    }

    /// Pending edits are still visible during a sharing violation, but absence of a key
    /// cannot be used to infer a default until the file was read or known to be missing.
    pub fn read_failed(&self) -> bool {
        self.read_failed
    }

    /// getItem returns None for a missing or null item.
    pub fn get_item(&self, key: &str) -> Option<&Value> {
        self.storage.get(key).filter(|value| !value.is_null())
    }

    pub fn set_item(&mut self, key: &str, data: Option<Value>) {
        self.set_items(vec![(key.to_owned(), data)]);
    }

    /// setItems removes explicit nulls even if a lock hid the key when we opened.
    pub fn set_items(&mut self, items: Vec<(String, Option<Value>)>) {
        let mut changes = std::mem::take(&mut self.before_init);
        for (key, data) in items {
            changes.insert(key, data.unwrap_or(Value::Null));
        }
        apply(&mut self.storage, &changes);
        if self.initialized && !self.closed {
            submit(&self.path, changes);
        }
    }

    pub fn remove_item(&mut self, key: &str) {
        self.set_item(key, None);
    }

    /// Retry an earlier failure. Later changes stay in memory only.
    pub fn close(&mut self) {
        if self.initialized && !self.closed {
            submit(&self.path, std::mem::take(&mut self.before_init));
        }
        self.closed = true;
    }
}

fn read_items(path: &Path) -> io::Result<Option<Items>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(serde_json::from_str(&contents).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn apply(items: &mut Items, changes: &Items) -> bool {
    let mut changed = false;
    for (key, value) in changes {
        if value.is_null() {
            changed |= items.shift_remove(key).is_some();
        } else if items.get(key) != Some(value) {
            items.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    changed
}

fn pending_changes(path: &Path) -> Option<Arc<Items>> {
    PENDING.lock().unwrap().get(path).map(|pending| pending.changes.clone())
}

fn submit(path: &Path, changes: Items) {
    {
        let mut files = PENDING.lock().unwrap();
        if changes.is_empty() && !files.contains_key(path) {
            return;
        }
        let pending = files.entry(path.to_owned()).or_default();
        if !changes.is_empty() {
            Arc::make_mut(&mut pending.changes).extend(changes);
        }
        if pending.writing {
            return;
        }
        pending.writing = true;
    }
    if try_save(path, 0) {
        let file = path.to_owned();
        if let Err(error) = std::thread::Builder::new().name("state-flush".into()).spawn(move || retry(&file, std::thread::sleep)) {
            PENDING.lock().unwrap().get_mut(path).unwrap().writing = false;
            IDLE.notify_all();
            eprintln!("[state] scheduling a retry for {}: {error}", path.display());
        }
    }
}

/// pfs.ts rename uses incremental backoff. Only a worker waits between attempts.
fn retry(path: &Path, mut pause: impl FnMut(Duration)) {
    for attempt in 1..=RETRIES {
        pause(Duration::from_millis(u64::from(attempt) * 10));
        if !try_save(path, attempt) {
            return;
        }
    }
}

/// Return true only if this writer must retry after a delay. A fresh read on every attempt
/// preserves unrelated keys, including those unavailable during a sharing violation.
fn try_save(path: &Path, attempt: u8) -> bool {
    loop {
        let changes = pending_changes(path).expect("the writer owns its queue");
        let result = save_atomic(path, &changes);
        if let Err(error) = &result
            && retry_rename(error, attempt, cfg!(windows)) && !path.is_dir()
        {
            return true;
        }
        let mut files = PENDING.lock().unwrap();
        if !Arc::ptr_eq(&files[path].changes, &changes) {
            continue; // An edit arrived during I/O. It wins even for A → B → A.
        }
        if let Err(error) = result {
            files.get_mut(path).unwrap().writing = false;
            drop(files);
            eprintln!("[state] writing {}: {error}", path.display());
        } else {
            files.remove(path);
        }
        IDLE.notify_all();
        return false;
    }
}

/// Process shutdown waits for any timed retry, then gives parked changes one final attempt.
pub fn flush_all() {
    let paths = PENDING.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    for path in paths {
        flush_file(&path);
    }
}

fn flush_file(path: &Path) {
    let mut files = IDLE.wait_while(PENDING.lock().unwrap(), |files| files.get(path).is_some_and(|pending| pending.writing)).unwrap();
    if let Some(pending) = files.get_mut(path) {
        pending.writing = true;
        drop(files);
        try_save(path, RETRIES);
    }
}

/// Atomic writeFile with a private .vsctmp file per attempt. A failed attempt drops its own file.
fn save_atomic(path: &Path, changes: &Items) -> io::Result<()> {
    let mut items = read_items(path)?.unwrap_or_default();
    if !apply(&mut items, changes) {
        return Ok(());
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::Builder::new().suffix(".vsctmp").tempfile_in(parent)?;
    file.write_all(to_json_4(&items).as_bytes())?;
    file.into_temp_path().persist(path).map_err(|error| error.error)
}

/// ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
fn retry_rename(error: &io::Error, retries: u8, windows: bool) -> bool {
    windows && retries < RETRIES && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// `JSON.stringify(value, null, 4)`.
fn to_json_4(value: &Map<String, Value>) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    serde::Serialize::serialize(value, &mut serializer).expect("a JSON map serializes");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod save_tests {
    use super::*;

    #[test]
    fn failed_save_cleans_up_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("storage.json");
        fs::create_dir_all(&target).unwrap();
        let mut storage = FileStorage::open(&target);
        storage.set_item("k", Some(serde_json::json!("v")));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        fs::remove_dir(&target).unwrap();
        storage.close();
        assert_eq!(FileStorage::open(&target).get_item("k"), Some(&serde_json::json!("v")));
    }

    #[test]
    fn dropped_writers_keep_pending_profiles_and_deletions_until_quit() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        // A directory keeps every read and publish from succeeding, including on Unix.
        fs::create_dir(&path).unwrap();
        let mut stale = FileStorage::open(&path);
        FileStorage::open(&path).set_items(vec![
            ("profileAssociations".into(), Some(json!({"workspaces":{"file:///a":"one"}}))),
            ("userDataProfiles".into(), Some(json!([{"name":"one"}]))),
        ]);
        let mut next = FileStorage::open(&path);
        assert_eq!(next.get_item("userDataProfiles"), Some(&json!([{"name":"one"}])));
        next.set_item("machine", Some(json!("new")));
        stale.remove_item("restart");
        drop((next, stale));
        fs::remove_dir(&path).unwrap();
        fs::write(&path, br#"{"machine":"old","restart":true,"other":17}"#).unwrap();

        flush_file(&path);
        let saved = read_items(&path).unwrap().unwrap();
        assert_eq!(saved["other"], 17);
        assert_eq!(saved["machine"], "new");
        assert!(!saved.contains_key("restart"));
        assert_eq!(saved["userDataProfiles"], json!([{"name":"one"}]));
        assert_eq!(saved["profileAssociations"]["workspaces"]["file:///a"], "one");
        assert!(pending_changes(&path).is_none());
    }

    #[test]
    fn an_older_storage_wrapper_cannot_replay_unchanged_unrelated_keys() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        fs::write(&path, br#"{"mode":"a","unrelated":0}"#).unwrap();
        let mut old = FileStorage::open(&path);
        FileStorage::open(&path).set_items(vec![
            ("mode".into(), Some(json!("b"))),
            ("unrelated".into(), Some(json!(1))),
        ]);
        old.set_item("mode", Some(json!("a")));
        old.close();
        assert_eq!(read_items(&path).unwrap().unwrap(), serde_json::from_str::<Items>(r#"{"mode":"a","unrelated":1}"#).unwrap());
    }

    #[cfg(windows)]
    fn locked(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        // Allow reads and writes but refuse the delete access needed by MoveFileExW.
        fs::File::options().read(true).share_mode(3).open(path).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_profile_lock_released_during_backoff_publishes_the_latest_pending_edits() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        fs::write(&path, br#"{"other":17,"mode":"a","restart":true}"#).unwrap();
        let mut stale = FileStorage::open(&path);
        let mut lock = Some(locked(&path));
        let changes = serde_json::from_str::<Items>(r#"{"userDataProfiles":[{"name":"one"}],"profileAssociations":{"windows":{}},"mode":"b"}"#).unwrap();
        PENDING.lock().unwrap().insert(path.clone(), Pending { changes: Arc::new(changes), writing: true });
        assert!(try_save(&path, 0), "the destination refused atomic replacement");
        let mut delays = Vec::new();
        retry(&path, |delay| {
            delays.push(delay.as_millis());
            if delays.len() == 1 {
                let mut other = FileStorage::open(&path);
                assert_eq!(other.get_item("mode"), Some(&json!("b")));
                other.remove_item("restart");
                stale.set_item("mode", Some(json!("a")));
            } else {
                drop(lock.take());
            }
        });
        assert_eq!(delays, [10, 20]);
        let saved = read_items(&path).unwrap().unwrap();
        assert_eq!(saved["other"], 17);
        assert_eq!(saved["mode"], "a");
        assert_eq!(saved["userDataProfiles"][0]["name"], "one");
        assert_eq!(saved["profileAssociations"], json!({"windows":{}}));
        assert!(!saved.contains_key("restart"));
        assert!(pending_changes(&path).is_none());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_profile_is_flushed_after_the_editing_service_has_gone() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        fs::write(&path, br#"{"other":17}"#).unwrap();
        let lock = locked(&path);
        FileStorage::open(&path).set_item("userDataProfiles", Some(json!([{"name":"pending"}])));
        assert_eq!(FileStorage::open(&path).get_item("userDataProfiles"), Some(&json!([{"name":"pending"}])));
        assert!(!read_items(&path).unwrap().unwrap().contains_key("userDataProfiles"));
        drop(lock);
        flush_file(&path);
        assert_eq!(read_items(&path).unwrap().unwrap()["userDataProfiles"][0]["name"], "pending");
        assert!(pending_changes(&path).is_none());
    }

    #[test]
    fn only_transient_windows_locks_retry_with_a_bound() {
        for code in [5, 32, 33] {
            let error = io::Error::from_raw_os_error(code);
            assert!(retry_rename(&error, 4, true));
            assert!(!retry_rename(&error, 5, true));
            assert!(!retry_rename(&error, 0, false));
        }
        assert!(!retry_rename(&io::Error::from_raw_os_error(2), 0, true));
    }
}
