//! base/parts/storage/node/storage.ts: `SQLiteStorageDatabase` with the `Storage` cache in front of it, the
//! `state.vscdb` files of the global and workspace storage scopes. As in base/parts/storage/common/storage.ts, the
//! changes of 100 ms go to disk in one transaction, so a crash loses at most the last 100 ms; closing a storage, a
//! durable write and `flush_all` do not wait. A fresh opener handles corruption under an exclusive file lock.

#![forbid(unsafe_code)]

#[cfg(not(test))]
#[macro_use(eprintln)]
extern crate stdio;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, ffi, params};

pub mod profiles;
pub mod state;

/// Matches upstream `SQLiteStorageDatabase.BUSY_OPEN_TIMEOUT` (2000 ms).
const OPEN_BUSY_TIMEOUT: Duration = Duration::from_millis(2000);

/// storage.ts `DEFAULT_FLUSH_DELAY`, counted from the first change; upstream starts it again with each change.
const FLUSH_DELAY: Duration = Duration::from_millis(100);

/// The databases of the storages that are open in this process.
static OPEN: Mutex<Vec<Weak<Database>>> = Mutex::new(Vec::new());

pub struct Storage {
    items: BTreeMap<String, String>,
    database: Arc<Database>,
    /// SQLite busy timeout used only when opening or flushing pending writes on close (never on interactive calls).
    open_busy_timeout: Duration,
    /// The file could not be opened or created and the data lives in memory until close.
    in_memory_fallback: bool,
    /// `in_memory_fallback` was caused by `SQLITE_BUSY`/`SQLITE_LOCKED` on open, so pending writes can replay on close.
    opened_busy: bool,
}

/// What a storage shares with its flush thread. A commit holds `disk` only, so `set` and `delete`, which take
/// `pending` only, never wait for one. `disk` is locked before `pending`.
#[derive(Default)]
struct Database {
    /// The database file; `None` for a storage that lives in memory by request.
    path: Option<PathBuf>,
    disk: Mutex<Disk>,
    pending: Mutex<Pending>,
}

#[derive(Default)]
struct Disk {
    /// Closed immediately on corruption, before releasing the shared file lock.
    connection: Option<Connection>,
    /// Declared after `connection` so field drop order keeps the shared lock through SQLite close.
    lease: Option<fs::File>,
    /// The corrupt connection has retired. Only the local cache remains accessible.
    erroneous: bool,
}

#[derive(Default)]
struct Pending {
    /// The changes the file does not have yet: the plain ones since the last flush, and those the database refused
    /// (including those made during a busy-open fallback).
    writes: BTreeMap<String, PendingWrite>,
    flush_scheduled: bool,
}

/// What the database held before a change was queued.
#[derive(Clone)]
enum Baseline {
    /// A change that carries no baseline: a plain `set`/`delete` (no conflict result to hand back, so an
    /// acknowledged workspace-trust or extension-state change is never dropped) or a handle that opened while the
    /// database was locked and never read the row: its queued changes replay unconditionally.
    Unread,
    /// The committed row read before the write: a replay applies the change only while the row still holds it, so
    /// a queued write never overwrites a row another handle changed since.
    Committed(Option<String>),
    /// The read before the write failed (a durable record write): whether another handle changed the row since is
    /// unknown, so the automatic replay drops the change and takes the committed row for the cache. Repeating the
    /// refused `set_durable`/`delete_durable` explicitly attempts the database operation again.
    Unknown,
}

/// A change the file does not have yet: the value the storage wants the row to hold and what the row held before the
/// write was attempted (`Baseline`).
#[derive(Clone)]
struct PendingWrite {
    value: Option<String>,
    baseline: Baseline,
}

impl Storage {
    /// Opens or creates the database at `path`. A corrupt file is replaced by its `.backup`, else by an empty
    /// database; a locked or unwritable path falls back to memory without touching the file on disk.
    pub fn open(path: &Path) -> Storage {
        Self::open_with_busy_timeout(path, OPEN_BUSY_TIMEOUT)
    }

    fn open_with_busy_timeout(path: &Path, open_busy_timeout: Duration) -> Storage {
        flush_file(path);
        let mut storage = Self::in_memory();
        storage.database = Arc::new(Database { path: Some(path.to_owned()), ..Database::default() });
        storage.open_busy_timeout = open_busy_timeout;
        match connect(path, open_busy_timeout) {
            Ok((connection, items, lease)) => {
                *storage.database.disk.lock().unwrap() = Disk { connection: Some(connection), lease: Some(lease), erroneous: false };
                storage.items = items;
            }
            Err(error) => {
                eprintln!("[storage {}] open(): {error}", path.display());
                storage.in_memory_fallback = true;
                storage.opened_busy = error.downcast_ref::<rusqlite::Error>().is_some_and(is_busy_error)
                    || error.downcast_ref::<std::io::Error>().is_some_and(|err| err.kind() == std::io::ErrorKind::WouldBlock);
            }
        }
        OPEN.lock().unwrap().push(Arc::downgrade(&storage.database));
        storage
    }

    pub fn in_memory() -> Storage {
        Storage { items: BTreeMap::new(), database: Arc::default(), open_busy_timeout: Duration::ZERO, in_memory_fallback: false, opened_busy: false }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.items.get(key).map(String::as_str)
    }

    pub fn items(&self) -> impl Iterator<Item = (&str, &String)> {
        self.items.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// The items whose keys start with `prefix`, in key order, without walking the others.
    pub fn items_with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (&'a str, &'a String)> {
        self.items.range::<str, _>((std::ops::Bound::Included(prefix), std::ops::Bound::Unbounded)).take_while(move |(key, _)| key.starts_with(prefix)).map(|(key, value)| (key.as_str(), value))
    }

    pub fn set(&mut self, key: &str, value: String) {
        // An equal cached value is no write, except over a queued one: repeating a set the database refused tries it again.
        if self.items.get(key) == Some(&value) && !self.is_queued(key) {
            return;
        }
        self.queue_plain(key, Some(&value));
        self.items.insert(key.to_owned(), value);
    }

    pub fn delete(&mut self, key: &str) {
        let previous = self.items.remove(key);
        // A queued delete that failed is tried again even though the item is already out of the cache.
        if previous.is_none() && !self.opened_busy && !self.is_queued(key) {
            return;
        }
        self.queue_plain(key, None);
    }

    /// Queues a change for the next flush, or for the close when the file could not be opened. It carries no baseline:
    /// a plain setter has no conflict result to hand back, so a refused change replays unconditionally.
    fn queue_plain(&self, key: &str, value: Option<&str>) {
        if self.database.path.is_none() || (self.in_memory_fallback && !self.opened_busy) {
            return;
        }
        self.queue(key, value.map(str::to_owned), Baseline::Unread);
        if !self.in_memory_fallback {
            self.database.schedule_flush(&mut self.database.pending.lock().unwrap());
        }
    }

    fn is_queued(&self, key: &str) -> bool {
        self.database.pending.lock().unwrap().writes.contains_key(key)
    }

    /// `set`, answering whether the storage file holds the value: a storage with no database (in-memory), an
    /// in-memory fallback, and a write that failed and is only queued all count as not saved. A durable set always
    /// writes the row: an equal cached value can be stale next to another handle that changed the file.
    pub fn set_durable(&mut self, key: &str, value: String) -> bool {
        self.write_durable(key, Some(value))
    }

    /// `delete`, answering whether the storage file dropped the item (`false` without a database, on an in-memory
    /// fallback or a queued failed delete). A durable delete always runs the delete, so a key missing from this
    /// handle's cache but written by another handle is dropped too.
    pub fn delete_durable(&mut self, key: &str) -> bool {
        self.write_durable(key, None)
    }

    /// `delete_durable` only while the file still holds `expected`: a row another handle replaced since — a
    /// successor's record — is left alone. Answers whether the file no longer holds `expected`; `false` only when
    /// the delete could not run (a locked or unavailable database), so the caller retries.
    pub fn delete_durable_while(&mut self, key: &str, expected: &str) -> bool {
        self.database.flush(Duration::ZERO);
        let database = self.database.clone();
        let mut disk = database.disk.lock().unwrap();
        let Some(connection) = disk.connection.as_ref() else { return false };
        let result = connection.execute("DELETE FROM ItemTable WHERE key = ?1 AND value = ?2", params![key, expected]);
        match database.check(&mut disk, result, "updateItems()") {
            Some(_) => {
                database.pending.lock().unwrap().writes.remove(key);
                if self.items.get(key).map(String::as_str) == Some(expected) {
                    self.items.remove(key);
                }
                self.replay_refused_durable_writes(&mut disk);
                true
            }
            None => false,
        }
    }

    /// One database write for the durable setters, after the plain changes made before it and never skipped for a cache
    /// hit: updates the cache, queues a write the file refused (replayed on a later successful durable write or close),
    /// and answers whether the file holds the result.
    fn write_durable(&mut self, key: &str, value: Option<String>) -> bool {
        self.database.flush(Duration::ZERO);
        match &value {
            Some(value) => {
                self.items.insert(key.to_owned(), value.clone());
            }
            None => {
                self.items.remove(key);
            }
        }
        if self.in_memory_fallback {
            if self.opened_busy {
                self.queue(key, value, Baseline::Unread);
            }
            return false;
        }
        let database = self.database.clone();
        let mut disk = database.disk.lock().unwrap();
        let Some(connection) = disk.connection.as_ref() else { return false };
        let baseline = baseline_of(connection, key);
        let result = match &value {
            Some(value) => write_item(connection, key, value),
            None => delete_item(connection, key),
        };
        if let Err(error) = result {
            self.queue(key, value, baseline);
            database.check::<()>(&mut disk, Err(error), "updateItems()");
        } else {
            database.pending.lock().unwrap().writes.remove(key);
            self.replay_refused_durable_writes(&mut disk);
        }
        disk.connection.is_some() && !self.is_queued(key)
    }

    /// Queues a change the database refused. A durable change queued behind a live connection remembers the
    /// committed row it replaced (`baseline_of`, `stored_item` before the write, never this handle's cache): the
    /// replay applies it only while the database still holds that baseline, so a queued write cannot overwrite a row
    /// another handle changed since. A change with no baseline (`Baseline::Unread`: a plain `set`/`delete`, or a
    /// handle that opened while the database was locked) replays unconditionally, while a failed read of a durable
    /// write (`Baseline::Unknown`) drops the change on replay and takes the committed row. A key that already has a
    /// queued change takes the newest request's baseline, so a durable change replayed after another handle committed
    /// against it is not skipped. When that read failed it keeps an older committed baseline, never `Unread`: a durable
    /// change must not replay unconditionally.
    fn queue(&self, key: &str, value: Option<String>, baseline: Baseline) {
        let mut pending = self.database.pending.lock().unwrap();
        let baseline = match (baseline, pending.writes.get(key)) {
            (Baseline::Unknown, Some(PendingWrite { baseline: Baseline::Committed(row), .. })) => Baseline::Committed(row.clone()),
            (baseline, _) => baseline,
        };
        pending.writes.insert(key.to_owned(), PendingWrite { value, baseline });
    }

    /// The item the storage file holds, read back from the database after the plain changes made before: the committed
    /// value, never this handle's cache or a change it queued and the database refused (`Pending::writes`). A pending
    /// write is no committed value and a pending delete is no committed absence, so the row reads as the database holds
    /// it (and the cache keeps the pending change). `Err` when the database could not be read or the on-disk storage is
    /// unavailable (its open fell back to memory, or a corrupt read retired the connection): a failed read is not an
    /// absent item; the cache stays as it was, so the caller can retry instead of trusting a value the file may no
    /// longer hold. A storage that lives in memory by request has no file and holds no durable item: `Ok(None)`.
    pub fn get_durable(&mut self, key: &str) -> Result<Option<String>, ()> {
        if self.database.path.is_none() {
            return Ok(None);
        }
        self.database.flush(Duration::ZERO);
        let mut disk = self.database.disk.lock().unwrap();
        let Some(connection) = disk.connection.as_ref() else { return Err(()) };
        let result = stored_item(connection, key);
        let stored = match self.database.check(&mut disk, result, "getDurable()") {
            Some(stored) => stored,
            None => return Err(()),
        };
        if !self.is_queued(key) {
            match &stored {
                Some(value) => {
                    self.items.insert(key.to_owned(), value.clone());
                }
                None => {
                    self.items.remove(key);
                }
            }
        }
        Ok(stored)
    }

    /// The database file; `None` for a storage in memory.
    pub fn path(&self) -> Option<&Path> {
        self.database.path.as_deref()
    }

    /// Takes a value that another window's `Storage` of the same file set (storage.ts `onDidChangeValue` of another
    /// window), in place of a change of its own to the key, and writes it to the file as well.
    pub fn take_written(&mut self, key: &str, value: String) {
        // A flush under way may still put this storage's older value in the file; the next one replaces it.
        self.queue_plain(key, Some(&value));
        self.items.insert(key.to_owned(), value);
    }

    /// Rereads the cache from the file, which another process may have written.
    pub fn refresh(&mut self) {
        let Some(path) = self.path() else { return };
        flush_file(path);
        // Held through the merge: a flush in between would take a change out of the queue that the read did not see.
        let mut disk = self.database.disk.lock().unwrap();
        let Some(connection) = disk.connection.as_ref() else { return };
        let result = read_items(connection);
        let Some(mut items) = self.database.check(&mut disk, result, "getItems()") else { return };
        for (key, queued) in &self.database.pending.lock().unwrap().writes {
            match &queued.value {
                Some(value) => {
                    items.insert(key.clone(), value.clone());
                }
                None => {
                    items.remove(key);
                }
            }
        }
        self.items = items;
    }

    /// `checkIntegrity(full)`: SQLite's verdict, `ok` for a healthy file.
    pub fn check_integrity(&mut self, full: bool) -> String {
        let mut disk = self.database.disk.lock().unwrap();
        if disk.erroneous {
            return "error".into();
        }
        let Some(connection) = disk.connection.as_ref() else { return "ok".into() };
        let sql = if full { "PRAGMA integrity_check" } else { "PRAGMA quick_check" };
        let result = connection.query_row(sql, [], |row| row.get::<_, String>(0));
        self.database.check(&mut disk, result, "checkIntegrity()").unwrap_or_else(|| "error".into())
    }

    /// Replays the refused durable changes a matching baseline still allows, once a durable write reached the database.
    fn replay_refused_durable_writes(&mut self, disk: &mut Disk) {
        let refused: BTreeMap<String, PendingWrite> = self
            .database
            .pending
            .lock()
            .unwrap()
            .writes
            .iter()
            .filter(|(_, queued)| !matches!(queued.baseline, Baseline::Unread))
            .map(|(key, queued)| (key.clone(), queued.clone()))
            .collect();
        if refused.is_empty() {
            return;
        }
        let Some(connection) = disk.connection.as_mut() else { return };
        let result = replay_writes(connection, &refused);
        if let Some(conflicts) = self.database.check(disk, result, "updateItems()") {
            // A queued change skipped because another handle changed the row is not in the file: the cache takes
            // the committed value, so a read or an equal-value fast path cannot answer with the discarded change.
            for (key, stored) in conflicts {
                match stored {
                    Some(value) => {
                        self.items.insert(key, value);
                    }
                    None => {
                        self.items.remove(&key);
                    }
                }
            }
            self.database.pending.lock().unwrap().writes.retain(|key, _| !refused.contains_key(key));
        }
    }

    /// `getItems()` read from the database, not the cache.
    #[cfg(test)]
    fn stored_items(&mut self) -> BTreeMap<String, String> {
        self.database.flush(Duration::ZERO);
        let mut disk = self.database.disk.lock().unwrap();
        let Some(result) = disk.connection.as_ref().map(read_items) else { return BTreeMap::new() };
        self.database.check(&mut disk, result, "getItems()").unwrap_or_default()
    }

    /// The outstanding changes go to the file before a backup of it is published.
    fn replay_on_close(&self, path: &Path, disk: &mut Disk) -> Result<(), Box<dyn Error>> {
        let pending = std::mem::take(&mut self.database.pending.lock().unwrap().writes);
        if pending.is_empty() {
            return Ok(());
        }
        if self.opened_busy {
            let lease = shared_lease(path)?;
            let (connection, _) = do_connect(path, self.open_busy_timeout)?;
            *disk = Disk { connection: Some(connection), lease: Some(lease), erroneous: false };
        }
        let Some(connection) = disk.connection.as_mut() else { return Ok(()) };
        connection.busy_timeout(self.open_busy_timeout)?;
        replay_writes(connection, &pending)?;
        Ok(())
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        let Some(path) = self.path() else { return };
        // Held until the file has the last changes, so a storage opened meanwhile reads them.
        let mut disk = self.database.disk.lock().unwrap();
        let replayed = self.replay_on_close(path, &mut disk);
        let closed = std::mem::take(&mut *disk);
        drop(disk);
        if let Err(error) = replayed.and_then(|()| closed.connection.as_ref().map_or(Ok(()), |connection| backup(connection, path))) {
            eprintln!("[storage {}] close(): {error}", path.display());
        }
    }
}

impl Database {
    /// storage.ts `doFlush`: the first change since the last flush schedules the next one. It has a thread of its own,
    /// since a commit waits for the disk; the thread holds no storage open.
    fn schedule_flush(self: &Arc<Self>, pending: &mut Pending) {
        if pending.flush_scheduled {
            return;
        }
        let database = Arc::downgrade(self);
        let flush = move || {
            std::thread::sleep(FLUSH_DELAY);
            let Some(database) = database.upgrade() else { return };
            database.pending.lock().unwrap().flush_scheduled = false;
            database.flush(Duration::ZERO);
        };
        // Without a thread the next change tries again, and the close writes what is queued.
        pending.flush_scheduled = std::thread::Builder::new().name("storage-flush".into()).spawn(flush).is_ok();
    }

    /// storage.ts `flushPending`: the plain changes so far in one transaction. Refused, they go back to the queue under
    /// the changes made since. Another connection's lock is tried again after the delay, another error with the next
    /// change or the close.
    fn flush(self: &Arc<Self>, busy_timeout: Duration) {
        let mut disk = self.disk.lock().unwrap();
        let Some(connection) = disk.connection.as_mut() else { return };
        let batch: BTreeMap<String, PendingWrite> = self.pending.lock().unwrap().writes.extract_if(.., |_, queued| matches!(queued.baseline, Baseline::Unread)).collect();
        if batch.is_empty() {
            return;
        }
        let _ = connection.busy_timeout(busy_timeout);
        let result = replay_writes(connection, &batch);
        let _ = connection.busy_timeout(Duration::ZERO);
        let Err(error) = result else { return };
        let locked = is_busy_error(&error);
        if !locked {
            self.check::<()>(&mut disk, Err(error), "updateItems()");
        }
        let mut pending = self.pending.lock().unwrap();
        for (key, change) in batch {
            pending.writes.entry(key).or_insert(change);
        }
        if locked {
            self.schedule_flush(&mut pending);
        }
    }

    /// Retire the connection before allowing a new opener to replace its database.
    fn check<T>(&self, disk: &mut Disk, result: rusqlite::Result<T>, operation: &str) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("[storage {}] {operation}: {error}", self.path.as_deref().unwrap_or(Path::new(":memory:")).display());
                if is_corrupt_error(&error) {
                    disk.erroneous = true;
                    disk.connection.take();
                    disk.lease.take();
                }
                None
            }
        }
    }
}

/// `Storage.close` for the end of the process, which drops no `Storage`: every change goes to its file now.
pub fn flush_all() {
    for database in open_databases() {
        database.flush(OPEN_BUSY_TIMEOUT);
    }
    state::flush_all();
}

/// The changes this process made to the file go to it now, so that a storage which reads it next has those of the others.
fn flush_file(path: &Path) {
    for database in open_databases().iter().filter(|database| database.path.as_deref() == Some(path)) {
        database.flush(Duration::ZERO);
    }
}

fn open_databases() -> Vec<Arc<Database>> {
    let mut open = OPEN.lock().unwrap();
    open.retain(|database| database.strong_count() > 0);
    open.iter().filter_map(Weak::upgrade).collect()
}

/// One item of a database another app owns (an import): opened read-only, so neither the file nor its journal
/// changes; `None` when the file or the key is missing or the database is locked.
pub fn read_item(path: &Path, key: &str) -> Option<String> {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    connection.query_row("SELECT value FROM ItemTable WHERE key = ?1", params![key], |row| row.get_ref(0).map(text)).ok()
}

fn lock_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
}

fn shared_lease(path: &Path) -> std::io::Result<fs::File> {
    let lease = lock_file(&path.with_added_extension("lock"))?;
    lease.try_lock_shared().map_err(std::io::Error::from)?;
    Ok(lease)
}

type OpenDatabase = (Connection, BTreeMap<String, String>, fs::File);

fn connect(path: &Path, timeout: Duration) -> Result<OpenDatabase, Box<dyn Error>> {
    let lease = shared_lease(path)?;
    match do_connect(path, timeout) {
        Ok((connection, items)) => return Ok((connection, items, lease)),
        Err(error) if is_corrupt_error(&error) => (),
        Err(error) => return Err(error.into()),
    }

    // Only replace the path with every participating SQLite connection closed. Recheck
    // under the exclusive lock because another opener may already have restored it.
    lease.unlock()?;
    match lease.try_lock() {
        Ok(()) => {
            match do_connect(path, timeout) {
                Err(error) if is_corrupt_error(&error) => recover_from_backup(path, timeout)?,
                result => drop(result?),
            }
            lease.unlock()?;
        }
        Err(fs::TryLockError::WouldBlock) => (),
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    lease.try_lock_shared().map_err(std::io::Error::from)?;
    let (connection, items) = do_connect(path, timeout)?;
    Ok((connection, items, lease))
}

fn recover_from_backup(path: &Path, timeout: Duration) -> Result<(), Box<dyn Error>> {
    // SQLite sidecars belong to the damaged database. Never attach them to a replacement.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        if Path::new(&sidecar).try_exists()? {
            return Err("database still has SQLite sidecars".into());
        }
    }

    let parent = path.parent().unwrap_or(Path::new("."));
    let mut replacement = tempfile::NamedTempFile::new_in(parent)?;
    match fs::copy(backup_path(path), replacement.path()) {
        Ok(_) => match do_connect(replacement.path(), timeout) {
            Ok(connected) => drop(connected),
            Err(error) if is_corrupt_error(&error) => replacement = tempfile::NamedTempFile::new_in(parent)?,
            Err(error) => return Err(error.into()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    replacement.persist(path)?;
    Ok(())
}

/// Opens the file, creates the table, reads all items to verify the table pages are intact, then clears
/// `busy_timeout` so interactive main-thread statements never block the UI thread.
fn do_connect(path: &Path, open_busy_timeout: Duration) -> rusqlite::Result<(Connection, BTreeMap<String, String>)> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(open_busy_timeout)?;
    connection.execute_batch("PRAGMA user_version = 1;CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);")?;
    let items = read_items(&connection)?;
    connection.busy_timeout(Duration::ZERO)?;
    Ok((connection, items))
}

fn write_item(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<usize> {
    let sql = "INSERT INTO ItemTable VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value WHERE value != excluded.value";
    connection.execute(sql, params![key, value])
}

fn delete_item(connection: &Connection, key: &str) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM ItemTable WHERE key = ?1", params![key])
}

/// Replays the queued changes a matching baseline still allows and answers the rows it skipped with the value the
/// file holds for them, so the caller can reconcile its cache with the committed state. A change whose baseline
/// read failed (`Baseline::Unknown`) is skipped too: what it would overwrite is unknown.
fn replay_writes(connection: &mut Connection, pending: &BTreeMap<String, PendingWrite>) -> rusqlite::Result<Vec<(String, Option<String>)>> {
    let transaction = connection.transaction()?;
    let mut conflicts = Vec::new();
    for (key, queued) in pending {
        match &queued.baseline {
            Baseline::Unread => {}
            Baseline::Committed(baseline) => {
                let stored = stored_item(&transaction, key)?;
                if stored != *baseline {
                    // Another handle changed the row since this change was queued: the queued change is stale.
                    conflicts.push((key.clone(), stored));
                    continue;
                }
            }
            Baseline::Unknown => {
                conflicts.push((key.clone(), stored_item(&transaction, key)?));
                continue;
            }
        }
        match &queued.value {
            Some(value) => {
                write_item(&transaction, key, value)?;
            }
            None => {
                delete_item(&transaction, key)?;
            }
        }
    }
    transaction.commit()?;
    Ok(conflicts)
}

fn is_busy_error(error: &rusqlite::Error) -> bool {
    matches!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

fn is_corrupt_error(error: &rusqlite::Error) -> bool {
    matches!(error.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
        || matches!(error.sqlite_error().map(|err| err.extended_code.get()), Some(ffi::SQLITE_IOERR_SHORT_READ))
}

fn read_items(connection: &Connection) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut statement = connection.prepare("SELECT * FROM ItemTable")?;
    let rows = statement.query_map([], |row| Ok((text(row.get_ref(0)?), text(row.get_ref(1)?))))?;
    rows.collect()
}

/// One item as the database file holds it, `None` while the key is absent.
fn stored_item(connection: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    connection.query_row("SELECT value FROM ItemTable WHERE key = ?1", params![key], |row| row.get_ref(0).map(text)).optional()
}

/// The baseline a refused write is queued with: the committed row `stored_item` reads, or `Baseline::Unknown` when
/// that read fails — the replay then drops the change instead of overwriting a row another handle may have changed.
fn baseline_of(connection: &Connection, key: &str) -> Baseline {
    match stored_item(connection, key) {
        Ok(stored) => Baseline::Committed(stored),
        Err(_) => Baseline::Unknown,
    }
}

/// Upstream writes strings, which SQLite stores as TEXT; a BLOB written by another tool is read as UTF-8.
fn text(value: ValueRef) -> String {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Null => String::new(),
    }
}

/// Publish a consistent SQLite snapshot, including committed WAL pages, only after it succeeds.
fn backup(connection: &Connection, path: &Path) -> Result<(), Box<dyn Error>> {
    // Serialize snapshot creation and publication so an older snapshot cannot publish last.
    let publisher = lock_file(&path.with_added_extension("backup.lock"))?;
    match publisher.try_lock() {
        Ok(()) => (),
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    connection.backup(rusqlite::MAIN_DB, temporary.path(), rusqlite::backup::NO_PROGRESS)?;
    // A snapshot of a WAL database can inherit WAL mode. Make the published file readable without sidecars.
    {
        let snapshot = Connection::open(temporary.path())?;
        snapshot.execute_batch("PRAGMA journal_mode=DELETE")?;
        let verdict: String = snapshot.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if verdict != "ok" {
            return Err(verdict.into());
        }
    }
    temporary.persist(backup_path(path))?;
    Ok(())
}

fn backup_path(path: &Path) -> PathBuf {
    let mut backup = path.as_os_str().to_owned();
    backup.push(".backup");
    PathBuf::from(backup)
}

/// The SQLiteStorageDatabase and Storage cases of base/parts/storage/test/node/storage.integrationTest.ts.
/// Left out: event and concurrency cases and `optimize`.
#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("code-gpui-storage-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_items() -> Vec<(String, String)> {
        vec![("foo".into(), "bar".into()), ("some/foo/path".into(), "some/bar/path".into()), (r#"{"foo":"bar"}"#.into(), r#"{"bar":"foo"}"#.into())]
    }

    /// No flush thread runs for it, so the test says when `flush` does.
    fn flushed_by_hand(storage: Storage) -> Storage {
        storage.database.pending.lock().unwrap().flush_scheduled = true;
        storage
    }

    fn flush(storage: &Storage) {
        storage.database.flush(Duration::ZERO);
    }

    fn queued(storage: &Storage) -> Vec<String> {
        storage.database.pending.lock().unwrap().writes.keys().cloned().collect()
    }

    fn erroneous(storage: &Storage) -> bool {
        storage.database.disk.lock().unwrap().erroneous
    }

    fn insert(storage: &mut Storage, items: &[(String, String)]) {
        for (key, value) in items {
            storage.set(key, value.clone());
        }
    }

    /// `testDBBasics`, checked against the file rather than the cache.
    fn db_basics(path: &Path) -> bool {
        let mut storage = Storage::open(path);
        let opened_erroneous = erroneous(&storage) || storage.in_memory_fallback;
        assert_eq!(storage.stored_items().len(), 0);
        let items = sample_items();
        insert(&mut storage, &items);
        let stored = storage.stored_items();
        assert_eq!(stored.len(), 3);
        assert_eq!(stored["foo"], "bar");
        assert_eq!(stored["some/foo/path"], "some/bar/path");
        assert_eq!(stored[r#"{"foo":"bar"}"#], r#"{"bar":"foo"}"#);

        storage.delete("foo");
        let stored = storage.stored_items();
        assert_eq!(stored.len(), 2);
        assert!(!stored.contains_key("foo"));

        insert(&mut storage, &items);
        storage.set("foo", "otherbar".into());
        assert_eq!(storage.stored_items()["foo"], "otherbar");

        for key in ["foo", "bar", "some/foo/path", r#"{"foo":"bar"}"#] {
            storage.delete(key);
        }
        assert_eq!(storage.stored_items().len(), 0);
        assert!(!erroneous(&storage));
        opened_erroneous
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sqlite_supports_clientdata() {
        assert!(
            rusqlite::version_number() >= 3_044_000,
            "SQLite {} lacks sqlite3_set_clientdata",
            rusqlite::version()
        );
    }

    #[test]
    fn basics() {
        let dir = test_dir("basics");
        assert!(!db_basics(&dir.join("storage.db")));
        assert!(!db_basics(&dir.join("storage.db")), "open multiple times");
    }

    #[test]
    fn corrupt_db_falls_back_to_empty_db() {
        let dir = test_dir("corrupt");
        let path = dir.join("broken.db");
        fs::write(&path, "This is a broken DB").unwrap();
        let mut storage = Storage::open(&path);
        assert!(!storage.in_memory_fallback);
        assert_eq!(storage.stored_items().len(), 0);
        drop(storage);
        db_basics(&path);
    }

    #[test]
    fn corrupt_db_restores_from_previous_backup() {
        let dir = test_dir("backup");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        fs::write(&path, "This is now a broken DB").unwrap();
        let mut storage = Storage::open(&path);
        let stored = storage.stored_items();
        assert_eq!(stored.len(), 3);
        assert_eq!(stored["some/foo/path"], "some/bar/path");
        assert!(!erroneous(&storage));
    }

    #[test]
    fn corrupt_db_falls_back_to_empty_db_if_backup_is_corrupt() {
        let dir = test_dir("backup-corrupt");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        fs::write(&path, "This is now a broken DB").unwrap();
        fs::write(backup_path(&path), "This is now also a broken DB").unwrap();
        assert_eq!(Storage::open(&path).stored_items().len(), 0);
        db_basics(&path);
    }

    #[test]
    fn corrupt_close_defers_to_backup_on_reopen() {
        let path = test_dir("runtime-corrupt").join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut storage = Storage::open(&path);
        fs::write(&path, "broken database").unwrap();
        assert_ne!(storage.check_integrity(true), "ok");
        drop(storage);
        assert_eq!(fs::read(&path).unwrap(), b"broken database");
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());
        assert_eq!(Storage::open(&path).stored_items(), expected_sample_map());
    }

    #[test]
    fn values_survive_reopen_and_pass_integrity_checks() {
        let dir = test_dir("reopen");
        let path = dir.join("storage.db");
        let mut storage = Storage::open(&path);
        storage.set("workbench.panel.height", "419".into());
        storage.set(&"very.long.key.".repeat(40), "is long".into());
        assert_eq!(storage.check_integrity(true), "ok");
        assert_eq!(storage.check_integrity(false), "ok");
        drop(storage);
        let storage = Storage::open(&path);
        assert_eq!(storage.get("workbench.panel.height"), Some("419"));
        assert_eq!(storage.get(&"very.long.key.".repeat(40)), Some("is long"));
    }

    #[test]
    fn very_large_item_value() {
        let dir = test_dir("large");
        let mut storage = Storage::open(&dir.join("storage.db"));
        let large: String = (0..3_600_000u32).map(|index| char::from(b'a' + (index % 26) as u8)).collect();
        storage.set("super.large.string", large.clone());
        storage.set("colorthemedata", "{}".into());
        assert_eq!(storage.stored_items()["super.large.string"], large);
        storage.delete("super.large.string");
        let stored = storage.stored_items();
        assert!(!stored.contains_key("super.large.string"));
        assert_eq!(stored["colorthemedata"], "{}");
    }

    #[test]
    fn lots_of_insert_and_delete() {
        let dir = test_dir("many");
        let mut storage = Storage::open(&dir.join("storage.db"));
        for index in 0..400 {
            storage.set(&format!("key{index}"), format!("value{index}"));
        }
        assert_eq!(storage.stored_items().len(), 400);
        for index in 0..400 {
            storage.delete(&format!("key{index}"));
        }
        assert_eq!(storage.stored_items().len(), 0);
    }

    #[test]
    fn invalid_path_falls_back_to_memory() {
        let dir = test_dir("invalid");
        let mut storage = Storage::open(&dir.join("nonexist/storage.db"));
        assert!(storage.in_memory_fallback);
        storage.set("foo", "bar".into());
        assert_eq!(storage.get("foo"), Some("bar"));
    }

    fn read_file_items(path: &Path) -> BTreeMap<String, String> {
        let connection = Connection::open(path).unwrap();
        read_items(&connection).unwrap()
    }

    fn expected_sample_map() -> BTreeMap<String, String> {
        sample_items().into_iter().collect()
    }

    fn hold_exclusive_lock(path: &Path, hold: Duration, insert_row: Option<(&'static str, &'static str)>) -> std::thread::JoinHandle<()> {
        let path = path.to_owned();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(hold);
            if let Some((key, value)) = insert_row {
                connection.execute("INSERT INTO ItemTable VALUES (?1, ?2)", params![key, value]).unwrap();
            }
            connection.execute_batch("COMMIT").unwrap();
        });
        locked_rx.recv().unwrap();
        handle
    }

    #[test]
    fn busy_refresh_preserves_cache_live_db_and_backup() {
        let dir = test_dir("busy-refresh");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());

        let mut storage = Storage::open_with_busy_timeout(&path, Duration::from_millis(20));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();

        storage.refresh();
        assert!(!erroneous(&storage));
        assert_eq!(storage.get("foo"), Some("bar"));
        assert_eq!(storage.get("some/foo/path"), Some("some/bar/path"));
        assert_eq!(storage.get(r#"{"foo":"bar"}"#), Some(r#"{"bar":"foo"}"#));

        drop(storage);
        blocker.execute_batch("ROLLBACK").unwrap();
        drop(blocker);

        assert_eq!(read_file_items(&path), expected_sample_map());
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());
    }

    /// A change the plain `set`/`delete` queued while another connection's exclusive lock refused both the row read
    /// and the write replays unconditionally once the lock clears, as before the durable record existed: a refused
    /// read never drops a caller's acknowledged change (workspace trust mementos, extension state).
    #[test]
    fn busy_set_and_delete_replay_on_drop_preserving_concurrent_writes() {
        let dir = test_dir("busy-write-replay");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());

        let mut storage = flushed_by_hand(Storage::open_with_busy_timeout(&path, Duration::from_millis(50)));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        blocker.execute("INSERT INTO ItemTable VALUES (?1, ?2)", params!["concurrent", "kept"]).unwrap();

        storage.set("blocked", "value".into());
        storage.delete("foo");
        flush(&storage);
        assert!(!erroneous(&storage));
        assert_eq!(queued(&storage).len(), 2);

        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        drop(storage);

        let mut expected = expected_sample_map();
        expected.insert("concurrent".into(), "kept".into());
        expected.insert("blocked".into(), "value".into());
        expected.remove("foo");
        assert_eq!(read_file_items(&path), expected, "the plain changes replay once the lock clears");
        assert_eq!(read_file_items(&backup_path(&path)), expected);
    }

    /// A plain `set` or `delete` whose write the database refused (the row still readable) replays unconditionally
    /// once the lock clears: its caller got no conflict result, so a row another handle changed meanwhile does not
    /// drop the acknowledged workspace-trust or extension-state change (merge-base behavior).
    #[test]
    fn refused_plain_writes_replay_unconditionally_over_a_row_another_handle_changed() {
        let dir = test_dir("plain-baseline-concurrent");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut first = flushed_by_hand(Storage::open(&path));
        let mut second = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        first.set("key", "queued".into());
        first.delete("foo");
        flush(&first);
        assert_eq!(queued(&first).len(), 2, "the row still reads but the write is refused");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(second.set_durable("key", "other".into()), "another handle changes the queued row");
        assert!(second.set_durable("foo", "granted".into()), "and the deleted row");
        flush(&first);
        assert_eq!(read_item(&path, "key").as_deref(), Some("queued"), "the plain set replays over the other handle's row");
        assert_eq!(read_item(&path, "foo"), None, "the plain delete replays too");
        assert_eq!(first.get("key"), Some("queued"));
        assert_eq!(first.get("foo"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_write_held_through_drop_does_not_wipe_live_db_or_backup() {
        let dir = test_dir("busy-write-drop");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());

        let mut storage = Storage::open_with_busy_timeout(&path, Duration::from_millis(20));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();

        storage.set("blocked", "value".into());
        storage.delete("foo");
        assert!(!erroneous(&storage));

        drop(storage);
        blocker.execute_batch("ROLLBACK").unwrap();
        drop(blocker);

        assert_eq!(read_file_items(&path), expected_sample_map());
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());
    }

    #[test]
    fn busy_open_does_not_unlink_live_db_and_replays_writes_on_drop() {
        let dir = test_dir("busy-open");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());

        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        blocker.execute("INSERT INTO ItemTable VALUES (?1, ?2)", params!["during_lock", "kept"]).unwrap();

        let mut storage = Storage::open_with_busy_timeout(&path, Duration::from_millis(20));
        assert!(storage.in_memory_fallback);
        assert!(storage.opened_busy);
        assert!(!erroneous(&storage));
        storage.set("fallback", "in-memory".into());
        storage.delete("foo");
        assert_eq!(storage.get("fallback"), Some("in-memory"));

        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        drop(storage);

        let mut expected_live = expected_sample_map();
        expected_live.remove("foo");
        expected_live.insert("during_lock".into(), "kept".into());
        expected_live.insert("fallback".into(), "in-memory".into());
        assert_eq!(read_file_items(&path), expected_live);
        assert_eq!(read_file_items(&backup_path(&path)), expected_live);
    }

    #[test]
    fn recovery_lock_allows_busy_open_and_replays_queued_write() {
        let dir = test_dir("contended-recovery-lock");
        let path = dir.join("state.vscdb");
        let lease = lock_file(&path.with_added_extension("lock")).unwrap();
        lease.lock().unwrap();
        let (opened, ready) = std::sync::mpsc::channel();
        let (release, closing) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let path = &path;
            scope.spawn(move || {
                let mut storage = Storage::open(path);
                storage.set("pending", "value".into());
                opened.send(()).unwrap();
                closing.recv().unwrap();
                drop(storage);
            });
            let result = ready.recv_timeout(Duration::from_secs(2));
            drop(lease);
            release.send(()).unwrap();
            result.unwrap();
        });
        assert_eq!(read_item(&path, "pending").as_deref(), Some("value"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backup_lock_allows_close_and_preserves_last_snapshot() {
        let dir = test_dir("contended-backup-lock");
        let path = dir.join("state.vscdb");
        Storage::open(&path).set("value", "previous".into());
        let mut storage = Storage::open(&path);
        storage.set("value", "current".into());
        let publisher = lock_file(&path.with_added_extension("backup.lock")).unwrap();
        publisher.lock().unwrap();
        let (closed, finished) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                drop(storage);
                closed.send(()).unwrap();
            });
            let result = finished.recv_timeout(Duration::from_secs(2));
            drop(publisher);
            result.unwrap();
        });
        assert_eq!(read_item(&path, "value").as_deref(), Some("current"));
        assert_eq!(read_item(&backup_path(&path), "value").as_deref(), Some("previous"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backup_includes_committed_rows_in_another_connections_wal() {
        let path = test_dir("wal-backup").join("storage.db");
        let storage = Storage::open(&path);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        write_item(&writer, "committed", "present").unwrap();
        drop(storage);
        assert_eq!(read_item(&backup_path(&path), "committed").as_deref(), Some("present"));
    }

    #[test]
    fn stale_corrupt_handle_preserves_recovered_rows_on_close() {
        let path = test_dir("stale-corrupt-close").join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut stale = Storage::open(&path);
        fs::write(&path, "broken database").unwrap();
        assert_ne!(stale.check_integrity(true), "ok");
        assert!(erroneous(&stale));

        let mut recovered = Storage::open(&path);
        assert_eq!(recovered.get("foo"), Some("bar"));
        recovered.set("new", "committed".into());
        drop(recovered);
        let mut expected = expected_sample_map();
        expected.insert("new".into(), "committed".into());
        assert_eq!(read_file_items(&path), expected);
        assert_eq!(read_file_items(&backup_path(&path)), expected);
        drop(stale);
        assert_eq!(read_file_items(&path), expected);
        assert_eq!(read_file_items(&backup_path(&path)), expected);
    }

    #[test]
    fn recovery_waits_for_other_disk_handles_to_retire() {
        let path = test_dir("recovery-shared-lock").join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut live = Storage::open(&path);
        fs::write(&path, "broken database").unwrap();
        let fallback = Storage::open(&path);
        assert!(fallback.in_memory_fallback);
        assert_eq!(fs::read(&path).unwrap(), b"broken database");
        assert_ne!(live.check_integrity(true), "ok");
        let recovered = Storage::open(&path);
        assert_eq!(recovered.items, expected_sample_map());
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());
    }

    #[test]
    fn readonly_write_failure_preserves_other_windows_rows() {
        let path = test_dir("readonly-write").join("storage.db");
        let mut storage = Storage::open(&path);
        let writer = Connection::open(&path).unwrap();
        write_item(&writer, "concurrent", "present").unwrap();
        storage.database.disk.lock().unwrap().connection.as_ref().unwrap().execute_batch("PRAGMA query_only=ON").unwrap();
        storage.set("failed", "local".into());
        drop(storage);
        assert_eq!(read_item(&path, "concurrent").as_deref(), Some("present"));
    }

    #[test]
    fn corrupt_item_table_page_recovers_from_backup_on_open() {
        let dir = test_dir("corrupt-table-page");
        let path = dir.join("storage.db");
        {
            let mut storage = Storage::open(&path);
            for i in 0..80 {
                storage.set(&format!("key-{i:03}"), "v".repeat(200));
            }
        }
        let expected = read_file_items(&backup_path(&path));
        assert_eq!(expected.len(), 80);

        // Corrupt the last data page while keeping the SQLite header and schema (page 1) valid.
        let mut bytes = fs::read(&path).unwrap();
        assert!(bytes.len() >= 8192, "expected multi-page database, got {} bytes", bytes.len());
        let last_page_start = bytes.len() - 4096;
        for byte in &mut bytes[last_page_start..] {
            *byte = 0xFF;
        }
        fs::write(&path, bytes).unwrap();

        // Confirm schema pragma still succeeds while SELECT fails with corruption.
        let probe = Connection::open(&path).unwrap();
        probe.execute_batch("PRAGMA user_version = 1; CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);").unwrap();
        assert!(is_corrupt_error(&read_items(&probe).unwrap_err()));
        drop(probe);

        let storage = Storage::open(&path);
        assert!(!storage.in_memory_fallback);
        assert!(!erroneous(&storage));
        assert_eq!(storage.items, expected);
        assert_eq!(read_file_items(&backup_path(&path)), expected);
        drop(storage);
        assert_eq!(read_file_items(&path), expected);
    }

    #[test]
    fn brief_lock_succeeds_on_open_and_interactive_calls_do_not_block() {
        let dir = test_dir("brief-lock");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());

        let handle = hold_exclusive_lock(&path, Duration::from_millis(25), Some(("from_open_lock", "1")));
        let mut storage = flushed_by_hand(Storage::open_with_busy_timeout(&path, Duration::from_millis(1000)));
        handle.join().unwrap();
        assert!(!storage.in_memory_fallback);
        assert!(!erroneous(&storage));
        assert_eq!(storage.get("foo"), Some("bar"));
        assert_eq!(storage.get("from_open_lock"), Some("1"));

        // Interactive set/refresh and a flush must return promptly instead of blocking for open_busy_timeout (1000 ms).
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let started = std::time::Instant::now();
        storage.refresh();
        storage.set("queued", "val".into());
        flush(&storage);
        assert!(started.elapsed() < Duration::from_millis(200), "interactive call blocked for {:?}", started.elapsed());
        blocker.execute_batch("ROLLBACK").unwrap();
        drop(blocker);

        // The next flush writes what the lock refused too.
        storage.set("flush_trigger", "ok".into());
        flush(&storage);
        assert!(queued(&storage).is_empty());
        assert_eq!(read_file_items(&path).get("queued").map(String::as_str), Some("val"), "a plain set queued during the lock replays on the next flush");
        assert_eq!(read_file_items(&path).get("flush_trigger").map(String::as_str), Some("ok"));
        drop(storage);
        assert_eq!(read_item(&backup_path(&path), "queued").as_deref(), Some("val"));
    }

    #[test]
    fn runtime_corruption_on_refresh_retires_the_connection() {
        let dir = test_dir("runtime-corrupt-refresh");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());

        let mut storage = Storage::open(&path);
        fs::write(&path, "This is now a broken DB").unwrap();
        storage.refresh();
        assert!(erroneous(&storage));
        assert_eq!(storage.get("foo"), Some("bar"));

        storage.set("retired", "local".into());
        assert_eq!(storage.get("retired"), Some("local"));
        drop(storage);

        assert_eq!(fs::read(&path).unwrap(), b"This is now a broken DB");
        assert_eq!(read_file_items(&backup_path(&path)), expected_sample_map());
    }

    /// `set_durable` / `delete_durable`: a storage in memory reports its items as not saved; the database file
    /// reports them as saved (and the file holds them).
    #[test]
    fn durable_writes_report_whether_the_file_holds_them() {
        let mut memory = Storage::in_memory();
        assert!(!memory.set_durable("key", "value".into()), "in memory, nothing is durable");
        assert_eq!(memory.get_durable("key"), Ok(None), "the cached value of an unacknowledged write is no durable item");
        assert!(!memory.delete_durable("key"));
        let dir = test_dir("durable");
        let mut storage = Storage::open(&dir.join("storage.db"));
        assert!(storage.set_durable("key", "value".into()));
        assert_eq!(storage.get_durable("key"), Ok(Some("value".to_string())));
        assert_eq!(storage.stored_items().get("key").map(String::as_str), Some("value"));
        assert!(storage.delete_durable("key"));
        assert_eq!(storage.get_durable("key"), Ok(None));
        assert_eq!(storage.stored_items().get("key"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The durable setters never trust this handle's cache: another handle can change the file after the cache
    /// loaded, so a durable set writes even when the cache already holds the value and a durable delete drops a key
    /// this handle never saw.
    #[test]
    fn durable_writes_and_deletes_ignore_a_matching_but_stale_cache() {
        let dir = test_dir("durable-stale-cache");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        assert!(first.set_durable("key", "8".into()));
        let mut second = Storage::open(&path);
        assert_eq!(second.get("key"), Some("8"), "the second handle's cache holds 8");
        assert!(first.set_durable("key", "10".into()));
        assert!(second.set_durable("key", "8".into()), "the durable set writes although its cache already holds 8");
        assert_eq!(read_item(&path, "key").as_deref(), Some("8"), "the file holds the durable set, not the other handle's 10");

        let mut writer = Storage::open(&path);
        assert!(writer.set_durable("added", "1".into()));
        assert!(second.delete_durable("added"), "the durable delete runs although the cache has no key");
        assert_eq!(read_item(&path, "added"), None, "the other handle's row is dropped");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The durable read goes to the database: a record another window cleared cannot come back from this window's
    /// stale cache, and a read the database lock refused is an error, not a stale answer — once the lock is gone the
    /// empty database reads as absent.
    #[test]
    fn get_durable_reads_the_database_past_a_stale_cache() {
        let dir = test_dir("durable-stale");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        assert!(first.set_durable("key", "8".into()));
        let mut second = Storage::open_with_busy_timeout(&path, Duration::from_millis(50));
        assert_eq!(second.get_durable("key"), Ok(Some("8".to_string())), "the second opener sees the record");
        assert!(first.delete_durable("key"));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert_eq!(second.get_durable("key"), Err(()), "a locked read fails instead of trusting the stale cache");
        assert_eq!(second.get("key"), Some("8"), "the failed read leaves the cache as it was");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert_eq!(second.get_durable("key"), Ok(None), "the released lock reads the empty database as absent, not the stale cache");
        let _ = fs::remove_dir_all(&dir);
    }

    /// An on-disk storage that is unavailable (its open fell back to memory) is not an empty one: a durable read
    /// fails instead of answering "absent", while a storage that lives in memory by request holds no record at all.
    #[test]
    fn get_durable_reports_an_unavailable_database_as_an_error() {
        let dir = test_dir("durable-unavailable");
        let mut fallback = Storage::open(&dir.join("nonexist/storage.db"));
        assert!(fallback.in_memory_fallback);
        assert_eq!(fallback.get_durable("key"), Err(()), "an unavailable file is not an absent record");
        assert_eq!(Storage::in_memory().get_durable("key"), Ok(None), "a storage in memory by request holds no record");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A durable write or delete the database lock refused stays in the cache and the pending queue; repeating the
    /// durable call retries the queued operation (the cache already holds the value) once the lock is gone. While
    /// the lock is held the durable read fails; once it clears the read reports the committed row — the queued
    /// change never reached the file — until the retry applies it.
    #[test]
    fn durable_retries_queued_writes_after_the_lock_clears() {
        let dir = test_dir("durable-retry");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut storage = Storage::open_with_busy_timeout(&path, Duration::from_millis(50));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();

        assert!(!storage.set_durable("blocked", "value".into()), "the lock refuses the write");
        assert_eq!(storage.get("blocked"), Some("value"), "the cache holds what the file does not");
        assert_eq!(storage.get_durable("blocked"), Err(()), "a queued write is no durable item and the locked read fails");
        assert!(!storage.delete_durable("foo"));
        assert_eq!(storage.get_durable("foo"), Err(()), "a queued delete is no durable drop and the locked read fails");
        assert_eq!(queued(&storage).len(), 2);

        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert_eq!(storage.get_durable("blocked"), Ok(None), "the queued write never reached the file");
        assert_eq!(storage.get_durable("foo"), Ok(Some("bar".to_string())), "the queued delete never reached the file");
        assert!(storage.set_durable("blocked", "value".into()), "the retry flushes the queued write");
        assert!(queued(&storage).is_empty());
        assert!(storage.delete_durable("foo"), "the retry flushes the queued delete");
        assert_eq!(storage.get_durable("blocked"), Ok(Some("value".to_string())));
        assert_eq!(storage.get_durable("foo"), Ok(None));
        assert_eq!(read_item(&path, "blocked").as_deref(), Some("value"));
        assert_eq!(read_item(&path, "foo"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// While another connection's write lock refuses the write (the file still readable), a refused delete still
    /// reads as the committed row and a refused write as the committed absence: a queued change is a pending local
    /// state, not the database's answer.
    #[test]
    fn get_durable_reports_the_committed_row_not_a_queued_change() {
        let dir = test_dir("durable-queued-read");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        let mut storage = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!storage.delete_durable("foo"), "the lock refuses the delete");
        assert_eq!(storage.get("foo"), None, "the cache took the delete");
        assert_eq!(storage.get_durable("foo"), Ok(Some("bar".to_string())), "the file still holds the row");
        assert!(!storage.set_durable("fresh", "value".into()), "the lock refuses the write");
        assert_eq!(storage.get_durable("fresh"), Ok(None), "the file holds no such row yet");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(storage.set_durable("flush", "ok".into()), "the write flushes the queue");
        assert_eq!(storage.get_durable("foo"), Ok(None), "the queued delete applied");
        assert_eq!(storage.get_durable("fresh"), Ok(Some("value".to_string())), "the queued write applied");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A queued write replays only while the database still holds the value it replaced: a row another handle
    /// changed since is not overwritten by the stale queued value, and the durable setter's answer stays true for
    /// the key it wrote.
    #[test]
    fn a_stale_queued_write_does_not_overwrite_a_row_another_handle_changed() {
        let dir = test_dir("durable-stale-replay");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        let mut second = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!first.set_durable("key", "8".into()), "the lock refuses the write and queues it");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(second.set_durable("key", "10".into()), "the other handle writes the row");
        assert!(first.set_durable("other", "x".into()), "the next durable write flushes the queue");
        assert_eq!(read_item(&path, "key").as_deref(), Some("10"), "the stale queued 8 is dropped, not replayed over 10");
        assert_eq!(first.get("key"), Some("10"), "the cache takes the committed row the skipped queued write never replaced");
        assert_eq!(read_item(&path, "other").as_deref(), Some("x"));
        assert_eq!(first.get_durable("key"), Ok(Some("10".to_string())), "the durable read sees the row the other handle wrote");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The baseline a refused change is queued with is the committed row read before the write, not this handle's
    /// stale cache: A caches 8, B commits 10, and A's write of 12 is refused — once the lock clears, replay sees the
    /// committed 10 it was queued against and persists 12.
    #[test]
    fn a_refused_write_replays_against_the_committed_row_not_a_stale_cache() {
        let dir = test_dir("refused-committed-baseline");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        assert!(first.set_durable("key", "8".into()));
        let mut second = Storage::open(&path);
        assert!(second.set_durable("key", "10".into()));
        assert_eq!(first.get("key"), Some("8"), "the first handle's cache still holds 8");
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!first.set_durable("key", "12".into()), "the lock refuses the write and queues it");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(first.set_durable("other", "x".into()), "the next durable write flushes the queue");
        assert_eq!(read_item(&path, "key").as_deref(), Some("12"), "the queued 12 replays over the row it was queued against");
        assert_eq!(first.get("key"), Some("12"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A refused write whose committed-row read also failed (another connection's exclusive lock) is not replayed
    /// unconditionally: what it would overwrite is unknown, so the replay drops it and the cache takes the row
    /// another handle committed meanwhile.
    #[test]
    fn a_refused_write_whose_baseline_read_failed_is_dropped_not_replayed() {
        let dir = test_dir("refused-unknown-baseline");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        assert!(first.set_durable("key", "8".into()));
        let mut second = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(!first.set_durable("key", "12".into()), "the exclusive lock refuses the read and the write");
        assert_eq!(first.get("key"), Some("12"), "the cache holds what the file does not");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(second.set_durable("key", "10".into()), "the other handle commits a newer row");
        assert!(first.set_durable("other", "x".into()), "the next durable write flushes the queue");
        assert_eq!(read_item(&path, "key").as_deref(), Some("10"), "the change queued without a baseline does not overwrite the newer row");
        assert_eq!(first.get("key"), Some("10"), "the cache takes the committed row the dropped change never replaced");
        assert_eq!(read_item(&path, "other").as_deref(), Some("x"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A durable change refused behind a queued plain one does not take over its unconditional replay.
    #[test]
    fn a_refused_durable_write_behind_a_plain_one_is_dropped_when_the_row_moved() {
        let dir = test_dir("refused-durable-behind-plain");
        let path = dir.join("storage.db");
        let mut first = flushed_by_hand(Storage::open(&path));
        let mut second = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        first.set("key", "1".into());
        assert!(!first.set_durable("key", "2".into()));
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(second.set_durable("key", "10".into()));
        assert!(first.set_durable("other", "x".into()), "the next durable write flushes the queue");
        assert_eq!(read_item(&path, "key").as_deref(), Some("10"));
        assert_eq!(first.get("key"), Some("10"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A key that already has a queued change takes the newest refused write's committed baseline: after the first
    /// refusal was queued, another handle commits 10; the queued 8 is replaced by a 12 queued against 10, and the
    /// replay persists 12 instead of skipping it against the first refusal's baseline.
    #[test]
    fn a_refused_write_keeps_the_newest_committed_baseline_when_the_key_is_already_queued() {
        let dir = test_dir("refused-newest-baseline");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        let mut second = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!first.set_durable("key", "8".into()), "the lock refuses the write and queues it");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(second.set_durable("key", "10".into()), "the other handle commits the row");
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!first.set_durable("key", "12".into()), "the lock refuses the newer write too");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        assert!(first.set_durable("other", "x".into()), "the next durable write flushes the queue");
        assert_eq!(read_item(&path, "key").as_deref(), Some("12"), "the newest request replays against the row it was queued against");
        assert_eq!(first.get("key"), Some("12"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn query_only(storage: &Storage, on: bool) {
        storage.database.disk.lock().unwrap().connection.as_ref().unwrap().pragma_update(None, "query_only", on).unwrap();
    }

    /// The flush thread runs in real time.
    fn wait_for_item(path: &Path, key: &str, expected: Option<&str>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while read_item(path, key).as_deref() != expected {
            assert!(std::time::Instant::now() < deadline, "{key} never became {expected:?} in the file");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A refusal that is no lock is not tried again on its own: repeating the `set` or the `delete` flushes it, although
    /// the cache already holds the result.
    #[test]
    fn repeating_a_refused_set_or_delete_flushes_it() {
        let dir = test_dir("explicit-retry");
        let path = dir.join("storage.db");
        insert(&mut Storage::open(&path), &sample_items());
        for (key, value) in [("blocked", Some("value")), ("foo", None)] {
            let mut storage = flushed_by_hand(Storage::open(&path));
            let change = |storage: &mut Storage| match value {
                Some(value) => storage.set(key, value.into()),
                None => storage.delete(key),
            };
            query_only(&storage, true);
            change(&mut storage);
            flush(&storage);
            assert_eq!(queued(&storage), [key], "the refused change stays queued");
            query_only(&storage, false);
            storage.database.pending.lock().unwrap().flush_scheduled = false;
            change(&mut storage);
            wait_for_item(&path, key, value);
            assert_eq!(storage.get(key), value);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// 'conflicting updates' and 'explicit flush': the last value of each key, in one transaction. A crash before it
    /// loses the changes since the last flush and nothing else.
    #[test]
    fn a_flush_is_one_transaction_with_the_last_value_of_each_key() {
        let path = test_dir("one-transaction").join("storage.db");
        let mut storage = flushed_by_hand(Storage::open(&path));
        // The file change counter of the SQLite header, one higher after each write transaction.
        let transactions = || u32::from_be_bytes(fs::read(&path).unwrap()[24..28].try_into().unwrap());
        let before = transactions();
        for value in ["bar1", "bar2", "bar3"] {
            storage.set("foo", value.into());
        }
        storage.set("bar", "foo".into());
        storage.delete("bar");
        storage.set("baz", "1".into());
        assert_eq!((storage.get("foo"), storage.get("bar"), storage.get("baz")), (Some("bar3"), None, Some("1")));
        assert_eq!(read_file_items(&path), BTreeMap::new());
        flush(&storage);
        flush(&storage);
        assert_eq!(read_file_items(&path), BTreeMap::from([("baz".into(), "1".into()), ("foo".into(), "bar3".into())]));
        assert_eq!(transactions(), before + 1);
    }

    #[test]
    fn a_change_reaches_the_file_without_another_call() {
        let path = test_dir("flush-thread").join("storage.db");
        let mut storage = Storage::open(&path);
        storage.set("foo", "1".into());
        wait_for_item(&path, "foo", Some("1"));
        storage.set("foo", "2".into());
        wait_for_item(&path, "foo", Some("2"));
        storage.delete("foo");
        wait_for_item(&path, "foo", None);
    }

    /// 'close flushes data'.
    #[test]
    fn a_dropped_storage_writes_what_is_pending() {
        let path = test_dir("close-flushes").join("storage.db");
        let mut storage = flushed_by_hand(Storage::open(&path));
        storage.set("foo", "bar".into());
        storage.set("bar", "foo".into());
        drop(storage);
        let mut storage = flushed_by_hand(Storage::open(&path));
        assert_eq!((storage.get("foo"), storage.get("bar")), (Some("bar"), Some("foo")));
        storage.delete("foo");
        storage.delete("bar");
        drop(storage);
        assert_eq!(read_file_items(&path), BTreeMap::new());
        assert_eq!(read_file_items(&backup_path(&path)), BTreeMap::new());
    }

    #[test]
    fn a_set_does_not_wait_for_a_commit() {
        let path = test_dir("set-during-commit").join("storage.db");
        let mut storage = flushed_by_hand(Storage::open(&path));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        storage.set("foo", "1".into());
        let database = storage.database.clone();
        let commit = std::thread::spawn(move || database.flush(Duration::from_secs(60)));
        while !queued(&storage).is_empty() {
            std::thread::yield_now();
        }
        storage.set("foo", "2".into());
        assert!(!commit.is_finished());
        blocker.execute_batch("COMMIT").unwrap();
        commit.join().unwrap();
        assert_eq!(read_item(&path, "foo").as_deref(), Some("1"));
        flush(&storage);
        assert_eq!(read_item(&path, "foo").as_deref(), Some("2"));
    }

    /// Another process's lock refuses the flush: the changes stay queued under the ones made meanwhile, and go to the
    /// file on their own once the lock clears.
    #[test]
    fn a_flush_another_connection_refuses_is_tried_again() {
        let path = test_dir("flush-retry").join("storage.db");
        let mut storage = Storage::open(&path);
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        storage.set("kept", "1".into());
        storage.set("changed", "old".into());
        let database = storage.database.clone();
        let refused = std::thread::spawn(move || database.flush(Duration::from_millis(300)));
        while !queued(&storage).is_empty() {
            std::thread::yield_now();
        }
        storage.set("changed", "new".into());
        refused.join().unwrap();
        assert_eq!(read_file_items(&path), BTreeMap::new());
        blocker.execute_batch("COMMIT").unwrap();
        wait_for_item(&path, "kept", Some("1"));
        wait_for_item(&path, "changed", Some("new"));
    }

    /// Another window's newer value arrives while a flush of this storage's older one is under way: the file ends with
    /// the newer one, whether the lock refuses that flush or lets it commit last.
    #[test]
    fn a_value_taken_during_a_flush_outlasts_the_flushed_one() {
        let dir = test_dir("taken-during-flush");
        let ends = [true, false].map(|refused| {
            let path = dir.join(format!("refused-{refused}.db"));
            let mut storage = flushed_by_hand(Storage::open(&path));
            let other = Connection::open(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            write_item(&other, "key", "new").unwrap();
            storage.set("key", "old".into());
            let database = storage.database.clone();
            let busy_timeout = if refused { Duration::from_millis(300) } else { Duration::from_secs(60) };
            let flushing = std::thread::spawn(move || database.flush(busy_timeout));
            while !queued(&storage).is_empty() {
                std::thread::yield_now();
            }
            storage.take_written("key", "new".into());
            if refused {
                flushing.join().unwrap();
                other.execute_batch("COMMIT").unwrap();
            } else {
                other.execute_batch("COMMIT").unwrap();
                flushing.join().unwrap();
            }
            flush(&storage);
            read_item(&path, "key")
        });
        assert_eq!(ends, [Some("new".to_string()), Some("new".to_string())], "[refused, committed last]");
        fs::remove_dir_all(dir).unwrap();
    }

    /// Two windows of one profile: each reads what the other has pending, and writes only the keys it changed.
    #[test]
    fn two_storages_of_one_file_have_each_others_pending_changes() {
        let path = test_dir("two-storages").join("storage.db");
        let mut first = flushed_by_hand(Storage::open(&path));
        first.set("first", "1".into());
        first.set("shared", "1".into());
        let mut second = flushed_by_hand(Storage::open(&path));
        assert_eq!((second.get("first"), second.get("shared")), (Some("1"), Some("1")), "an open reads them");
        second.set("second", "2".into());
        second.set("shared", "2".into());
        first.refresh();
        assert_eq!((first.get("second"), first.get("shared")), (Some("2"), Some("2")), "a refresh reads them");
        first.delete("first");
        drop(second);
        drop(first);
        assert_eq!(read_file_items(&path), BTreeMap::from([("second".into(), "2".into()), ("shared".into(), "2".into())]));
    }

    /// The durable calls answer from the file, which has the plain changes made before them by then.
    #[test]
    fn a_durable_call_comes_after_the_plain_changes_before_it() {
        let path = test_dir("durable-order").join("storage.db");
        let mut storage = flushed_by_hand(Storage::open(&path));
        storage.set("state", "1".into());
        assert_eq!(storage.get_durable("state"), Ok(Some("1".to_string())));
        storage.set("other", "x".into());
        storage.set("state", "2".into());
        assert!(storage.set_durable("state", "3".into()));
        assert_eq!(read_file_items(&path), BTreeMap::from([("other".into(), "x".into()), ("state".into(), "3".into())]));
        storage.set("state", "4".into());
        assert!(storage.delete_durable("state"));
        storage.set("other", "y".into());
        assert!(storage.delete_durable_while("other", "y"));
        flush(&storage);
        assert_eq!(read_file_items(&path), BTreeMap::new(), "no plain change lands after the delete that followed it");
    }

    /// The cache and the file end as they do with a commit for each change, wherever the flushes fall.
    #[test]
    fn random_changes_end_as_with_a_commit_for_each() {
        let dir = test_dir("random");
        for seed in 1..=8u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = |bound: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % bound
            };
            let path = dir.join(format!("batched-{seed}.db"));
            let (each, _) = do_connect(&dir.join(format!("each-{seed}.db")), Duration::ZERO).unwrap();
            let mut storage = flushed_by_hand(Storage::open(&path));
            for step in 0..150 {
                let key = format!("key{}", random(6));
                let value = random(4).to_string();
                match random(10) {
                    0..=3 => {
                        write_item(&each, &key, &value).unwrap();
                        storage.set(&key, value);
                    }
                    4 | 5 => {
                        delete_item(&each, &key).unwrap();
                        storage.delete(&key);
                    }
                    6 => {
                        write_item(&each, &key, &value).unwrap();
                        assert!(storage.set_durable(&key, value));
                    }
                    7 => flush(&storage),
                    8 => storage.refresh(),
                    _ => storage = flushed_by_hand(Storage::open(&path)),
                }
                assert_eq!(storage.items, read_items(&each).unwrap(), "seed {seed}, step {step}");
            }
            drop(storage);
            assert_eq!(read_file_items(&path), read_items(&each).unwrap(), "seed {seed}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// `delete_durable_while` drops the row this handle read and leaves a successor's substitute record alone.
    #[test]
    fn delete_durable_while_leaves_a_successor_record_alone() {
        let dir = test_dir("durable-delete-while");
        let path = dir.join("storage.db");
        let mut first = Storage::open(&path);
        assert!(first.set_durable("glass.kwinBlurOriginal", "8:4".into()));
        assert!(first.delete_durable_while("glass.kwinBlurOriginal", "8:4"), "the row this handle read is gone");
        assert_eq!(first.get_durable("glass.kwinBlurOriginal"), Ok(None));
        assert!(first.set_durable("glass.kwinBlurOriginal", "8:4".into()));
        let mut second = Storage::open(&path);
        assert!(second.set_durable("glass.kwinBlurOriginal", "10:5".into()), "a successor replaces the record");
        assert!(first.delete_durable_while("glass.kwinBlurOriginal", "8:4"), "the record the first worker read is gone");
        assert_eq!(first.get_durable("glass.kwinBlurOriginal"), Ok(Some("10:5".to_string())), "the successor's record stays");
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!first.delete_durable_while("glass.kwinBlurOriginal", "10:5"), "a lock refuses the delete");
        blocker.execute_batch("COMMIT").unwrap();
        drop(blocker);
        let _ = fs::remove_dir_all(&dir);
    }
}
