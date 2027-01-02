//! @vscode/policy-watcher on Windows: a policy is a value under `Software\Policies\Microsoft\<win32RegValueName>`,
//! `HKLM` before `HKCU` (group policy writes both), read as its definition type: a string, a DWORD or QWORD number, a
//! DWORD boolean. The port's registry value name is its `nameShort`, as code.iss names it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::Value;
use windows_registry::{CURRENT_USER, LOCAL_MACHINE};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects};

use super::Kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hive {
    LocalMachine,
    CurrentUser,
}

impl Hive {
    const ALL: [Hive; 2] = [Hive::LocalMachine, Hive::CurrentUser];

    fn root(self) -> HKEY {
        match self {
            Hive::LocalMachine => HKEY_LOCAL_MACHINE,
            Hive::CurrentUser => HKEY_CURRENT_USER,
        }
    }
}

#[derive(Default)]
struct PathWatcher {
    watching_hklm: bool,
    watching_hkcu: bool,
    listeners: Vec<Arc<dyn Fn() + Send + Sync>>,
}

impl PathWatcher {
    fn is_watching(&self, hive: Hive) -> bool {
        match hive {
            Hive::LocalMachine => self.watching_hklm,
            Hive::CurrentUser => self.watching_hkcu,
        }
    }

    fn set_watching(&mut self, hive: Hive, active: bool) {
        match hive {
            Hive::LocalMachine => self.watching_hklm = active,
            Hive::CurrentUser => self.watching_hkcu = active,
        }
    }
}

struct HiveGuard {
    key_name: String,
    hives: Vec<Hive>,
}

impl HiveGuard {
    fn hives(&self) -> &[Hive] {
        &self.hives
    }

    fn release(&mut self, hive: Hive) {
        if let Some(pos) = self.hives.iter().position(|&current| current == hive) {
            self.hives.swap_remove(pos);
            let mut watchers = WATCHERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = watchers.get_mut(&self.key_name) {
                entry.set_watching(hive, false);
            }
        }
    }
}

impl Drop for HiveGuard {
    fn drop(&mut self) {
        if self.hives.is_empty() {
            return;
        }
        let mut watchers = WATCHERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = watchers.get_mut(&self.key_name) {
            for &hive in &self.hives {
                entry.set_watching(hive, false);
            }
        }
    }
}

static WATCHERS: LazyLock<Mutex<HashMap<String, PathWatcher>>> = LazyLock::new(Mutex::default);

/// The key whose subtree `watch_policy_changes` watches under both roots: the product's key may not exist yet.
pub const WATCHED_PATH: &str = r"Software\Policies";

pub(super) fn read_policy(name: &str, kind: Kind) -> Option<Value> {
    let path = format!(r"{WATCHED_PATH}\Microsoft\{}", crate::product::name_short());
    for root in [LOCAL_MACHINE, CURRENT_USER] {
        let Ok(key) = root.open(&path) else { continue };
        let value = match kind {
            Kind::String => key.get_string(name).ok().map(Value::from),
            Kind::Number => key.get_u64(name).ok().map(Value::from),
            Kind::Boolean => key.get_u32(name).ok().map(|value| Value::from(value != 0)),
        };
        if value.is_some() {
            return value;
        }
    }
    None
}

/// `RegNotifyChangeKeyValue` on `path` in `HKLM` and `HKCU`, retrying any previously missing hive on subsequent
/// registrations without duplicating an active hive watch; every listener registered for `path` runs on change.
pub fn watch_policy_changes(path: &str, on_change: impl Fn() + Send + Sync + 'static) {
    let wide_path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    register_watcher(path, on_change, move |key_name, guard| watch_registry_path(&wide_path, &key_name, guard));
}

fn register_watcher(path: &str, on_change: impl Fn() + Send + Sync + 'static, run: impl FnOnce(String, &mut HiveGuard) + Send + 'static) {
    let key_name = path.to_ascii_lowercase();
    let missing_hives = {
        let mut watchers = WATCHERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = watchers.entry(key_name.clone()).or_default();
        entry.listeners.push(Arc::new(on_change));
        let mut missing = Vec::new();
        for hive in Hive::ALL {
            if !entry.is_watching(hive) {
                entry.set_watching(hive, true);
                missing.push(hive);
            }
        }
        missing
    };
    if missing_hives.is_empty() {
        return;
    }
    let thread_key = key_name.clone();
    let hives_for_thread = missing_hives.clone();
    let spawned = std::thread::Builder::new().name("policy-watcher".into()).spawn(move || {
        let mut guard = HiveGuard { key_name: thread_key.clone(), hives: hives_for_thread };
        run(thread_key, &mut guard);
    });
    if spawned.is_err() {
        let mut watchers = WATCHERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = watchers.get_mut(&key_name) {
            for hive in missing_hives {
                entry.set_watching(hive, false);
            }
        }
    }
}

fn notify_listeners(key_name: &str) {
    // A listener can register another watcher. Release the registry lock before calling it.
    let listeners = {
        let watchers = WATCHERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = watchers.get(key_name) else { return };
        entry.listeners.clone()
    };
    for listener in listeners {
        listener();
    }
}

fn watch_registry_path(path: &[u16], key_name: &str, guard: &mut HiveGuard) {
    let mut watched: Vec<(Hive, HKEY, HANDLE)> = Vec::new();
    let arm = |key: HKEY, event: HANDLE| -> bool {
        // SAFETY: the key and the event are valid open handles created for this watcher thread.
        unsafe { RegNotifyChangeKeyValue(key, 1, REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET, event, 1) == 0 }
    };
    for hive in guard.hives().to_vec() {
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and `key` a local the call fills; any handle is closed if setup fails
        // or when the thread exits.
        let opened = unsafe { RegOpenKeyExW(hive.root(), path.as_ptr(), 0, KEY_NOTIFY, &mut key) == 0 };
        if !opened {
            guard.release(hive);
            continue;
        }
        // SAFETY: null arguments create an unnamed auto-reset event owned by this watcher thread.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            // SAFETY: `key` was opened above and is not used after closing.
            unsafe { RegCloseKey(key) };
            guard.release(hive);
            continue;
        }
        if arm(key, event) {
            watched.push((hive, key, event));
        } else {
            // SAFETY: handles created above, closed once because arming failed.
            unsafe {
                CloseHandle(event);
                RegCloseKey(key);
            }
            guard.release(hive);
        }
    }
    while !watched.is_empty() {
        let events: Vec<HANDLE> = watched.iter().map(|(_, _, event)| *event).collect();
        // SAFETY: `events` holds the open event handles, alive for the call.
        let signaled = unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, INFINITE) } as usize;
        let Some(&(_, key, event)) = watched.get(signaled) else { break };
        if !arm(key, event) {
            let (hive, key, event) = watched.remove(signaled);
            // SAFETY: handles created above, closed once because re-arming failed.
            unsafe {
                CloseHandle(event);
                RegCloseKey(key);
            }
            guard.release(hive);
        }
        notify_listeners(key_name);
    }
    for (_, key, event) in watched {
        // SAFETY: handles owned by this watcher thread, closed once on exit.
        unsafe {
            CloseHandle(event);
            RegCloseKey(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user policy under the product's key reads as its definition type; a missing one reads as none.
    #[test]
    fn user_policies_read_as_their_definition_type() {
        let path = format!(r"{WATCHED_PATH}\Microsoft\{}", crate::product::name_short());
        let key = CURRENT_USER.create(&path).unwrap();
        key.set_string("PortTestString", "managed").unwrap();
        key.set_u32("PortTestFlag", 1).unwrap();
        let read = (read_policy("PortTestString", Kind::String), read_policy("PortTestFlag", Kind::Boolean), read_policy("PortTestFlag", Kind::Number), read_policy("PortTestMissing", Kind::String));
        key.remove_value("PortTestString").unwrap();
        key.remove_value("PortTestFlag").unwrap();
        assert_eq!(read, (Some(Value::from("managed")), Some(Value::from(true)), Some(Value::from(1)), None));
    }

    #[test]
    fn failed_watcher_setup_clears_running_and_restarts_without_dropping_listeners() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let path = format!(r"Software\RSCodePolicyRestartTest-{}", std::process::id());
        let key_name = path.to_ascii_lowercase();
        let first_fired = Arc::new(AtomicUsize::new(0));
        let second_fired = Arc::new(AtomicUsize::new(0));
        let worker_starts = Arc::new(AtomicUsize::new(0));

        let (exit_tx, exit_rx) = mpsc::channel();
        let first = first_fired.clone();
        let starts = worker_starts.clone();
        register_watcher(
            &path,
            move || {
                first.fetch_add(1, Ordering::SeqCst);
            },
            move |_, _| {
                starts.fetch_add(1, Ordering::SeqCst);
                let _ = exit_tx.send(());
            },
        );
        exit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while WATCHERS.lock().unwrap().get(&key_name).is_some_and(|entry| entry.watching_hklm || entry.watching_hkcu) {
            assert!(Instant::now() < deadline, "policy watcher did not clear hive state");
            std::thread::sleep(Duration::from_millis(5));
        }

        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let second = second_fired.clone();
        let starts = worker_starts.clone();
        register_watcher(
            &path.to_uppercase(),
            move || {
                second.fetch_add(1, Ordering::SeqCst);
            },
            move |key, _| {
                starts.fetch_add(1, Ordering::SeqCst);
                notify_listeners(&key);
                let _ = ready_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            },
        );
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first_fired.load(Ordering::SeqCst), 1);
        assert_eq!(second_fired.load(Ordering::SeqCst), 1);

        let starts = worker_starts.clone();
        register_watcher(&path, || {}, move |_, _| {
            starts.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(worker_starts.load(Ordering::SeqCst), 2);
        let _ = release_tx.send(());

        let missing = format!(r"Software\RSCodePolicyMissingPath-{}", std::process::id());
        register_watcher(&missing, || {}, |_, guard| {
            // Both opens failed. Simulate the missing hives without consulting the machine's registry.
            for hive in Hive::ALL {
                guard.release(hive);
            }
        });
        let missing_key = missing.to_ascii_lowercase();
        let deadline = Instant::now() + Duration::from_secs(5);
        while WATCHERS.lock().unwrap().get(&missing_key).is_some_and(|entry| entry.watching_hklm || entry.watching_hkcu) {
            assert!(Instant::now() < deadline, "missing-path watcher did not clear hive state");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn partial_hive_setup_retries_missing_hive_without_duplicating_active_hive() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let path = format!(r"Software\RSCodePolicyPartialHiveTest-{}", std::process::id());
        let key_name = path.to_ascii_lowercase();
        let first_fired = Arc::new(AtomicUsize::new(0));
        let second_fired = Arc::new(AtomicUsize::new(0));
        let worker_starts = Arc::new(AtomicUsize::new(0));

        let (hklm_ready_tx, hklm_ready_rx) = mpsc::channel();
        let (hklm_release_tx, hklm_release_rx) = mpsc::channel();
        let first = first_fired.clone();
        let starts = worker_starts.clone();
        register_watcher(
            &path,
            move || {
                first.fetch_add(1, Ordering::SeqCst);
            },
            move |_, guard| {
                starts.fetch_add(1, Ordering::SeqCst);
                assert_eq!(guard.hives(), &[Hive::LocalMachine, Hive::CurrentUser]);
                guard.release(Hive::CurrentUser);
                let _ = hklm_ready_tx.send(());
                let _ = hklm_release_rx.recv_timeout(Duration::from_secs(5));
            },
        );
        hklm_ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let watchers = WATCHERS.lock().unwrap();
            let entry = watchers.get(&key_name).unwrap();
            assert!(entry.watching_hklm);
            assert!(!entry.watching_hkcu);
        }

        let (hkcu_ready_tx, hkcu_ready_rx) = mpsc::channel();
        let (hkcu_release_tx, hkcu_release_rx) = mpsc::channel();
        let second = second_fired.clone();
        let starts = worker_starts.clone();
        register_watcher(
            &path,
            move || {
                second.fetch_add(1, Ordering::SeqCst);
            },
            move |key, guard| {
                starts.fetch_add(1, Ordering::SeqCst);
                assert_eq!(guard.hives(), &[Hive::CurrentUser]);
                notify_listeners(&key);
                let _ = hkcu_ready_tx.send(());
                let _ = hkcu_release_rx.recv_timeout(Duration::from_secs(5));
            },
        );
        hkcu_ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first_fired.load(Ordering::SeqCst), 1);
        assert_eq!(second_fired.load(Ordering::SeqCst), 1);

        let starts = worker_starts.clone();
        register_watcher(&path, || {}, move |_, _| {
            starts.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(worker_starts.load(Ordering::SeqCst), 2);

        let _ = hklm_release_tx.send(());
        let _ = hkcu_release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while WATCHERS.lock().unwrap().get(&key_name).is_some_and(|entry| entry.watching_hklm || entry.watching_hkcu) {
            assert!(Instant::now() < deadline, "partial-hive watchers did not clear hive state");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
