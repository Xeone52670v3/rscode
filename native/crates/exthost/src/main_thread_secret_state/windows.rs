//! The secrets in Windows Credential Manager with keytar's layout: a generic credential whose target is
//! `<service>/<account>`, user name the account and blob the UTF-8 secret.

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(test))]
use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
use windows_sys::Win32::Security::Credentials::CRED_MAX_CREDENTIAL_BLOB_SIZE;
#[cfg(not(test))]
use windows_sys::Win32::Security::Credentials::{
    CRED_PERSIST_ENTERPRISE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW,
};

// Keep even the MainThreadSecretState end-to-end test off the user's Credential Manager.
#[cfg(test)]
pub(super) use tests::accounts;
#[cfg(test)]
use tests::{delete_raw, read_raw, write_raw};

const CHUNK_COMMENT_PREFIX: &str = "rscode-chunks:";
const MAX_READ_RETRIES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChunkHeader {
    count: usize,
    generation: u64,
}

fn parse_chunk_header(comment: &str) -> Option<ChunkHeader> {
    let rest = comment.strip_prefix(CHUNK_COMMENT_PREFIX)?;
    match rest.split_once(':') {
        Some((count, generation)) => Some(ChunkHeader { count: count.parse().ok()?, generation: generation.parse().ok()? }),
        None => Some(ChunkHeader { count: rest.parse().ok()?, generation: 0 }),
    }
}

fn chunk_target(service: &str, account: &str, generation: u64, index: usize) -> String {
    if generation == 0 {
        format!("rscode-chunk:{service}/{index}/{account}")
    } else {
        format!("rscode-chunk:{service}/{generation}/{index}/{account}")
    }
}

fn next_generation(previous: Option<u64>) -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let entropy = getrandom::u64().unwrap_or_else(|_| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |duration| duration.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32)
    });
    let mut generation = (entropy & 0xffff_ffff_0000_0000) | (seq & 0xffff_ffff);
    if generation == 0 || Some(generation) == previous {
        generation = generation.wrapping_add(1).max(1);
    }
    generation
}

pub fn get(service: &str, account: &str) -> Result<Option<String>> {
    get_with(service, account, read_raw)
}

fn get_with(service: &str, account: &str, mut read: impl FnMut(&str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>>) -> Result<Option<String>> {
    let primary = format!("{service}/{account}");
    let mut current = read(&primary)?;
    for attempt in 0..=MAX_READ_RETRIES {
        let Some((chunks, bytes)) = current else {
            return Ok(None);
        };
        let Some(header) = chunks else {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        };
        let mut combined = Vec::new();
        let mut missing = None;
        for index in 0..header.count {
            match read(&chunk_target(service, account, header.generation, index))? {
                Some((_, part)) => combined.extend_from_slice(&part),
                None => {
                    missing = Some(index);
                    break;
                }
            }
        }
        let Some(missing_index) = missing else {
            return Ok(Some(String::from_utf8_lossy(&combined).into_owned()));
        };
        let refreshed = read(&primary)?;
        let header_unchanged = refreshed.as_ref().is_some_and(|(next, _)| *next == Some(header));
        if header_unchanged || attempt == MAX_READ_RETRIES {
            return Err(Error::new(ErrorKind::InvalidData, format!("missing secret chunk {missing_index} of {}", header.count)));
        }
        current = refreshed;
    }
    unreachable!("loop always returns on or before MAX_READ_RETRIES")
}

fn mutation_lock_path() -> Result<PathBuf> {
    #[cfg(test)]
    return Ok(std::env::temp_dir().join(format!("rscode-secrets-{}", std::process::id())).join("secrets.lock"));
    #[cfg(not(test))]
    {
        let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or_else(|| Error::new(ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
        Ok(PathBuf::from(local_app_data).join(crate::product_name()).join("secrets.lock"))
    }
}

/// Held by `set` and `delete`. A file, because a `Local\` mutex does not reach the user's other logon sessions, which
/// share the credentials.
fn lock_mutations() -> Result<File> {
    let path = mutation_lock_path()?;
    std::fs::create_dir_all(path.parent().expect("the lock file is in a folder"))?;
    let file = File::options().create(true).truncate(false).write(true).open(path)?;
    file.lock()?;
    Ok(file)
}

/// Stores secrets up to `CRED_MAX_CREDENTIAL_BLOB_SIZE` (2560 bytes) directly, and chunks larger secrets across
/// generation-scoped auxiliary credentials outside `<service>/*` so `accounts` stays unchanged and partial write
/// failures never corrupt the previous value.
pub fn set(service: &str, account: &str, value: &str) -> Result<()> {
    set_locked_with(service, account, value, read_raw, write_raw, delete_raw)
}

fn set_locked_with(
    service: &str,
    account: &str,
    value: &str,
    read: impl FnMut(&str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>>,
    write: impl FnMut(&str, &str, Option<&str>, &[u8]) -> Result<()>,
    delete: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    let _lock = lock_mutations()?;
    set_with(service, account, value, read, write, delete)
}

fn set_with(
    service: &str,
    account: &str,
    value: &str,
    mut read: impl FnMut(&str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>>,
    mut write: impl FnMut(&str, &str, Option<&str>, &[u8]) -> Result<()>,
    mut delete: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    let primary = format!("{service}/{account}");
    let previous = read(&primary)?.and_then(|(chunks, _)| chunks);
    let bytes = value.as_bytes();
    let max = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;
    if bytes.len() <= max {
        write(&primary, account, None, bytes)?;
        if let Some(prev) = previous {
            for index in 0..prev.count {
                let _ = delete(&chunk_target(service, account, prev.generation, index));
            }
        }
        return Ok(());
    }
    let next_gen = next_generation(previous.map(|prev| prev.generation));
    let parts = bytes.chunks(max);
    let count = parts.len();
    for (index, part) in parts.enumerate() {
        if let Err(error) = write(&chunk_target(service, account, next_gen, index), account, None, part) {
            for written in 0..index {
                let _ = delete(&chunk_target(service, account, next_gen, written));
            }
            return Err(error);
        }
    }
    let comment = format!("{CHUNK_COMMENT_PREFIX}{count}:{next_gen}");
    if let Err(error) = write(&primary, account, Some(&comment), &[]) {
        for index in 0..count {
            let _ = delete(&chunk_target(service, account, next_gen, index));
        }
        return Err(error);
    }
    if let Some(prev) = previous {
        for index in 0..prev.count {
            let _ = delete(&chunk_target(service, account, prev.generation, index));
        }
    }
    Ok(())
}

/// Whether a secret was there to delete.
pub fn delete(service: &str, account: &str) -> Result<bool> {
    delete_locked_with(service, account, read_raw, delete_raw)
}

fn delete_locked_with(
    service: &str,
    account: &str,
    mut read: impl FnMut(&str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>>,
    mut delete: impl FnMut(&str) -> Result<bool>,
) -> Result<bool> {
    let _lock = lock_mutations()?;
    let primary = format!("{service}/{account}");
    let Some((chunks, _)) = read(&primary)? else {
        return Ok(false);
    };
    // Unpublish under the same lock as set. A reader that captured the old
    // header can retry the primary if one of its chunks has disappeared.
    let removed = delete(&primary)?;
    let mut cleanup_failed = false;
    if let Some(header) = chunks {
        for index in 0..header.count {
            // Continue after a failed cleanup. One more attempt also reclaims a
            // chunk whose first delete failed transiently.
            let name = chunk_target(service, account, header.generation, index);
            if delete(&name).is_err() && delete(&name).is_err() {
                cleanup_failed = true;
            }
        }
    }
    if cleanup_failed {
        // The logical delete committed. Returning an error would suppress the
        // change event and a retry could no longer report the deletion.
        eprintln!("[secrets] could not remove all retired credential chunks");
    }
    Ok(removed)
}

/// keytar's `findCredentials`: the user name of every credential whose target starts with `<service>/` (keytar's
/// filter `<service>*` also matches services that start with this one).
#[cfg(not(test))]
pub fn accounts(service: &str) -> Result<Vec<String>> {
    let filter = wide(&format!("{service}/*"));
    let mut count = 0;
    let mut credentials = std::ptr::null_mut::<*mut CREDENTIALW>();
    // SAFETY: `filter` is NUL-terminated UTF-16; `count` and `credentials` are locals the call fills.
    if unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut credentials) } == 0 {
        return not_found_as(Vec::new());
    }
    let mut accounts = Vec::new();
    if !credentials.is_null() && count > 0 {
        // SAFETY: CredEnumerateW succeeded with non-null `credentials`, an array of `count` valid pointers, alive until CredFree below.
        for credential in unsafe { std::slice::from_raw_parts(credentials, count as usize) } {
            if credential.is_null() {
                continue;
            }
            // SAFETY: each non-null pointer of the array is a valid CREDENTIALW.
            let user_name = unsafe { (**credential).UserName };
            if !user_name.is_null() {
                // SAFETY: a non-null `UserName` is a NUL-terminated UTF-16 string.
                accounts.push(unsafe { from_wide(user_name) });
            }
        }
    }
    if !credentials.is_null() {
        // SAFETY: allocated by CredEnumerateW and not used after this.
        unsafe { CredFree(credentials.cast()) };
    }
    Ok(accounts)
}

#[cfg(not(test))]
fn read_raw(target: &str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>> {
    let target = wide(target);
    let mut credential = std::ptr::null_mut::<CREDENTIALW>();
    // SAFETY: `target` is NUL-terminated UTF-16; `credential` is a local the call fills.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        return not_found_as(None);
    }
    // SAFETY: CredReadW succeeded, so `credential` points at a CREDENTIALW whose fields are valid until CredFree.
    let result = unsafe {
        let record = &*credential;
        let chunks = if record.Comment.is_null() { None } else { parse_chunk_header(&from_wide(record.Comment)) };
        (chunks, blob_bytes(record))
    };
    // SAFETY: allocated by CredReadW and not used after this.
    unsafe { CredFree(credential.cast()) };
    Ok(Some(result))
}

#[cfg(not(test))]
fn write_raw(target: &str, user_name: &str, comment: Option<&str>, bytes: &[u8]) -> Result<()> {
    let mut target = wide(target);
    let mut user_name = wide(user_name);
    let mut comment = comment.map(wide);
    let credential = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        Comment: comment.as_mut().map_or(std::ptr::null_mut(), |comment| comment.as_mut_ptr()),
        LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
        CredentialBlobSize: bytes.len() as u32,
        CredentialBlob: if bytes.is_empty() { std::ptr::null_mut() } else { bytes.as_ptr().cast_mut() },
        Persist: CRED_PERSIST_ENTERPRISE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: std::ptr::null_mut(),
        UserName: user_name.as_mut_ptr(),
    };
    // SAFETY: the strings and the blob `credential` points at are alive for the call, which only reads them.
    match unsafe { CredWriteW(&credential, 0) } {
        0 => Err(Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(not(test))]
fn delete_raw(target: &str) -> Result<bool> {
    let target = wide(target);
    // SAFETY: `target` is NUL-terminated UTF-16, alive for the call.
    match unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } {
        0 => not_found_as(false),
        _ => Ok(true),
    }
}

#[cfg(not(test))]
fn not_found_as<T>(value: T) -> Result<T> {
    let error = Error::last_os_error();
    match error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
        true => Ok(value),
        false => Err(error),
    }
}

#[cfg(not(test))]
unsafe fn blob_bytes(credential: &CREDENTIALW) -> Vec<u8> {
    if credential.CredentialBlobSize == 0 || credential.CredentialBlob.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller passes a CREDENTIALW the system filled: `CredentialBlob` holds `CredentialBlobSize` bytes.
    unsafe { std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize) }.to_vec()
}

#[cfg(not(test))]
unsafe fn from_wide(text: *const u16) -> String {
    // SAFETY: the caller passes a NUL-terminated string, read up to its NUL.
    let length = (0..).take_while(|&index| unsafe { *text.add(index) } != 0).count();
    // SAFETY: `length` units before the NUL were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

#[cfg(not(test))]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Barrier, Mutex};

    use super::*;

    type MockStore = Arc<Mutex<HashMap<String, (Option<ChunkHeader>, Vec<u8>)>>>;

    thread_local! {
        static STORE: MockStore = MockStore::default();
    }

    pub(crate) fn accounts(service: &str) -> Result<Vec<String>> {
        let prefix = format!("{service}/");
        STORE.with(|store| Ok(store.lock().unwrap().keys().filter_map(|target| target.strip_prefix(&prefix).map(str::to_owned)).collect()))
    }

    pub(super) fn read_raw(target: &str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>> {
        STORE.with(|store| mock_read(store, target))
    }

    pub(super) fn write_raw(target: &str, user_name: &str, comment: Option<&str>, bytes: &[u8]) -> Result<()> {
        STORE.with(|store| mock_write(store, target, user_name, comment, bytes))
    }

    pub(super) fn delete_raw(target: &str) -> Result<bool> {
        STORE.with(|store| mock_delete(store, target))
    }

    fn mock_read(store: &MockStore, target: &str) -> Result<Option<(Option<ChunkHeader>, Vec<u8>)>> {
        Ok(store.lock().unwrap().get(target).cloned())
    }

    fn mock_write(store: &MockStore, target: &str, _user_name: &str, comment: Option<&str>, bytes: &[u8]) -> Result<()> {
        assert!(bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize);
        let header = comment.and_then(parse_chunk_header);
        store.lock().unwrap().insert(target.to_owned(), (header, bytes.to_vec()));
        Ok(())
    }

    fn mock_delete(store: &MockStore, target: &str) -> Result<bool> {
        Ok(store.lock().unwrap().remove(target).is_some())
    }

    #[test]
    fn secrets_over_credential_manager_limit_chunk_and_clean_up() {
        let service = format!("RSCode Chunk Test {}", std::process::id());
        let account = r#"{"extensionId":"pub.ext","key":"big"}"#;
        let primary = format!("{service}/{account}");
        let _ = delete(&service, account);
        let large = "é🔐secret-".repeat(700);
        assert!(large.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize * 2);

        set(&service, account, &large).unwrap();
        let gen1 = read_raw(&primary).unwrap().unwrap().0.unwrap().generation;
        assert_eq!(get(&service, account).unwrap().as_deref(), Some(large.as_str()));
        assert_eq!(accounts(&service).unwrap(), vec![account.to_owned()]);

        let large_v2 = "Ω🚀updated-".repeat(700);
        set(&service, account, &large_v2).unwrap();
        let gen2 = read_raw(&primary).unwrap().unwrap().0.unwrap().generation;
        assert_ne!(gen1, gen2);
        assert_eq!(get(&service, account).unwrap().as_deref(), Some(large_v2.as_str()));
        assert!(read_raw(&chunk_target(&service, account, gen1, 0)).unwrap().is_none());

        set(&service, account, "small").unwrap();
        assert_eq!(get(&service, account).unwrap().as_deref(), Some("small"));
        assert!(read_raw(&chunk_target(&service, account, gen2, 0)).unwrap().is_none());

        set(&service, account, &large).unwrap();
        let gen3 = read_raw(&primary).unwrap().unwrap().0.unwrap().generation;
        assert!(delete(&service, account).unwrap());
        assert_eq!(get(&service, account).unwrap(), None);
        assert!(read_raw(&chunk_target(&service, account, gen3, 0)).unwrap().is_none());
    }

    #[test]
    fn failed_chunk_or_header_write_keeps_the_previous_generation() {
        let service = "RSCodeWriteFailure";
        let account = "token";
        let original = "A".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let replacement = "B".repeat(original.len());
        set(service, account, &original).unwrap();
        for failed_write in [1, 2] {
            let mut index = 0;
            let result = set_locked_with(service, account, &replacement, read_raw, |target, user, comment, bytes| {
                if index == failed_write {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                index += 1;
                write_raw(target, user, comment, bytes)
            }, delete_raw);
            assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
            assert_eq!(get(service, account).unwrap().as_deref(), Some(original.as_str()));
            STORE.with(|store| assert_eq!(store.lock().unwrap().len(), 3, "the failed replacement left orphan chunks"));
        }
    }

    #[test]
    fn two_concurrent_chunked_writers_use_distinct_generations_and_never_mix_chunks() {
        let store: MockStore = Arc::new(Mutex::new(HashMap::new()));
        let service = "RSCodeTwoWriters";
        let account = "token";
        let value_a = "A".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let value_b = "B".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let start_barrier = Arc::new(Barrier::new(2));
        let mid_barrier = Arc::new(Barrier::new(2));

        let store_a = store.clone();
        let val_a = value_a.clone();
        let sb_a = start_barrier.clone();
        let mb_a = mid_barrier.clone();
        let writer_a = std::thread::spawn(move || {
            let mut read_primary = false;
            let mut wrote_chunk0 = false;
            set_with(
                service,
                account,
                &val_a,
                |target| {
                    let res = mock_read(&store_a, target);
                    if !read_primary {
                        read_primary = true;
                        sb_a.wait();
                    }
                    res
                },
                |target, user, comment, bytes| {
                    let res = mock_write(&store_a, target, user, comment, bytes);
                    if !wrote_chunk0 && comment.is_none() {
                        wrote_chunk0 = true;
                        mb_a.wait();
                    }
                    res
                },
                |target| mock_delete(&store_a, target),
            )
            .unwrap();
        });

        let store_b = store.clone();
        let val_b = value_b.clone();
        let sb_b = start_barrier.clone();
        let mb_b = mid_barrier.clone();
        let writer_b = std::thread::spawn(move || {
            let mut read_primary = false;
            set_with(
                service,
                account,
                &val_b,
                |target| {
                    let res = mock_read(&store_b, target);
                    if !read_primary {
                        read_primary = true;
                        sb_b.wait();
                    }
                    res
                },
                |target, user, comment, bytes| mock_write(&store_b, target, user, comment, bytes),
                |target| mock_delete(&store_b, target),
            )
            .unwrap();
            mb_b.wait();
        });

        writer_a.join().unwrap();
        writer_b.join().unwrap();

        let stored = get_with(service, account, |target| mock_read(&store, target)).unwrap();
        assert!(stored.as_deref() == Some(value_a.as_str()) || stored.as_deref() == Some(value_b.as_str()), "stored secret must match one complete writer, never a mixed chunk combination");
    }

    #[test]
    fn get_retries_when_concurrent_replacement_removes_captured_generation_and_fails_on_real_corruption() {
        let store: MockStore = Arc::new(Mutex::new(HashMap::new()));
        let service = "RSCodeReadRetry";
        let account = "token";
        let value_v1 = "1".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 10);
        let value_v2 = "2".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 10);

        set_with(service, account, &value_v1, |t| mock_read(&store, t), |t, u, c, b| mock_write(&store, t, u, c, b), |t| mock_delete(&store, t)).unwrap();

        let mut replaced = false;
        let read_value = get_with(service, account, |target| {
            let result = mock_read(&store, target)?;
            if !replaced && target == format!("{service}/{account}") {
                replaced = true;
                set_with(service, account, &value_v2, |t| mock_read(&store, t), |t, u, c, b| mock_write(&store, t, u, c, b), |t| mock_delete(&store, t)).unwrap();
            }
            Ok(result)
        })
        .unwrap();
        assert_eq!(read_value.as_deref(), Some(value_v2.as_str()));

        let header = mock_read(&store, &format!("{service}/{account}")).unwrap().unwrap().0.unwrap();
        mock_delete(&store, &chunk_target(service, account, header.generation, 1)).unwrap();
        let error = get_with(service, account, |target| mock_read(&store, target)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn chunk_cleanup_failure_leaves_no_published_header_and_allows_a_new_value() {
        let store: MockStore = Arc::default();
        let service = "RSCodeDeleteFailure";
        let account = "token";
        let primary = format!("{service}/{account}");
        let save = |value: &str| set_locked_with(service, account, value,
            |t| mock_read(&store, t), |t, u, c, b| mock_write(&store, t, u, c, b), |t| mock_delete(&store, t));
        let original = "A".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize * 2 + 1);
        save(&original).unwrap();
        let header = mock_read(&store, &primary).unwrap().unwrap().0.unwrap();
        let second = chunk_target(service, account, header.generation, 1);
        let fail_at = |blocked: &str| {
            delete_locked_with(service, account, |t| mock_read(&store, t), |target| {
                if target == blocked {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                mock_delete(&store, target)
            })
        };

        assert_eq!(fail_at(&primary).unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(get_with(service, account, |t| mock_read(&store, t)).unwrap().as_deref(), Some(original.as_str()));
        assert!(fail_at(&second).unwrap(), "report the logical deletion once");
        assert!(!fail_at(&second).unwrap());
        assert!(get_with(service, account, |t| mock_read(&store, t)).unwrap().is_none());
        assert_eq!(store.lock().unwrap().len(), 1, "cleanup continued past the failed chunk");
        assert!(mock_read(&store, &second).unwrap().is_some());
        save("replacement").unwrap();
        assert_eq!(get_with(service, account, |t| mock_read(&store, t)).unwrap().as_deref(), Some("replacement"));
    }

    #[test]
    fn concurrent_chunked_writes_then_delete_leave_no_orphan_chunks() {
        let store: MockStore = Arc::new(Mutex::new(HashMap::new()));
        let service = format!("RSCodeConcurrentDelete-{}", std::process::id());
        let account = "token";
        let value_a = "A".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let value_b = "B".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let start = Arc::new(Barrier::new(2));

        let spawn_writer = |value: String| {
            let store = store.clone();
            let service = service.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                set_locked_with(
                    &service,
                    account,
                    &value,
                    |target| mock_read(&store, target),
                    |target, user, comment, bytes| {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        mock_write(&store, target, user, comment, bytes)
                    },
                    |target| mock_delete(&store, target),
                )
                .unwrap();
            })
        };

        let writer_a = spawn_writer(value_a.clone());
        let writer_b = spawn_writer(value_b.clone());
        writer_a.join().unwrap();
        writer_b.join().unwrap();

        let stored = get_with(&service, account, |target| mock_read(&store, target)).unwrap();
        assert!(stored.as_deref() == Some(value_a.as_str()) || stored.as_deref() == Some(value_b.as_str()));
        assert_eq!(store.lock().unwrap().len(), 3, "superseded writer left orphan chunks before delete");

        assert!(delete_locked_with(&service, account, |target| mock_read(&store, target), |target| mock_delete(&store, target)).unwrap());
        assert!(store.lock().unwrap().is_empty(), "orphan chunks remained after delete: {:?}", store.lock().unwrap().keys().collect::<Vec<_>>());
    }

    #[test]
    fn another_handle_cannot_take_the_mutation_lock_while_it_is_held() {
        let held = lock_mutations().unwrap();
        let other = File::options().write(true).open(mutation_lock_path().unwrap()).unwrap();
        assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(held);
        other.lock().unwrap();
    }

    #[test]
    fn case_variant_concurrent_chunked_writes_share_the_lock_and_leave_no_orphan_chunks() {
        let store: MockStore = Arc::new(Mutex::new(HashMap::new()));
        let service = format!("RSCodeCaseVariantDelete-{}", std::process::id());

        let value_a = "A".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let value_b = "B".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1);
        let start = Arc::new(Barrier::new(2));

        let read_ci = |store: &MockStore, target: &str| mock_read(store, &target.to_lowercase());
        let write_ci = |store: &MockStore, target: &str, user: &str, comment: Option<&str>, bytes: &[u8]| {
            mock_write(store, &target.to_lowercase(), user, comment, bytes)
        };
        let delete_ci = |store: &MockStore, target: &str| mock_delete(store, &target.to_lowercase());

        let spawn_writer = |account: &'static str, value: String| {
            let store = store.clone();
            let service = service.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                set_locked_with(
                    &service,
                    account,
                    &value,
                    |target| read_ci(&store, target),
                    |target, user, comment, bytes| {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        write_ci(&store, target, user, comment, bytes)
                    },
                    |target| delete_ci(&store, target),
                )
                .unwrap();
            })
        };

        let writer_a = spawn_writer("Token", value_a.clone());
        let writer_b = spawn_writer("token", value_b.clone());
        writer_a.join().unwrap();
        writer_b.join().unwrap();

        let stored = get_with(&service, "token", |target| read_ci(&store, target)).unwrap();
        assert!(stored.as_deref() == Some(value_a.as_str()) || stored.as_deref() == Some(value_b.as_str()));
        assert_eq!(store.lock().unwrap().len(), 3, "superseded case-variant writer left orphan chunks before delete");

        assert!(delete_locked_with(&service, "token", |target| read_ci(&store, target), |target| delete_ci(&store, target)).unwrap());
        assert!(store.lock().unwrap().is_empty(), "orphan chunks remained after delete: {:?}", store.lock().unwrap().keys().collect::<Vec<_>>());
    }
}
