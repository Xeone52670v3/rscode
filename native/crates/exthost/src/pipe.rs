//! Named pipes, the IPC handles ipc.net.ts uses on Windows (`createRandomIPCHandle`, `createStaticIPCHandle`): the
//! extension host connection and the single instance pipe. The handles are overlapped, so one thread reads while
//! another writes; synchronous I/O on one pipe handle is serialized by Windows.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE};

/// libuv's pipe buffer size (uv_pipe_bind on Windows).
const BUFFER_SIZE: u32 = 65536;

pub struct Listener {
    name: Vec<u16>,
    pending: OwnedHandle,
}

impl Listener {
    /// Fails when another process already listens on `name` (`FILE_FLAG_FIRST_PIPE_INSTANCE`), as Node's `listen` on a
    /// taken pipe fails with EADDRINUSE.
    pub fn bind(name: &Path) -> Result<Listener> {
        let name = wide(name);
        let pending = create_instance(&name, FILE_FLAG_FIRST_PIPE_INSTANCE)?;
        Ok(Listener { name, pending })
    }

    /// Waits for a client, then listens on a new instance for the next one.
    pub fn accept(&mut self, timeout: Option<Duration>) -> Result<Stream> {
        let handle = self.pending.as_raw_handle();
        // SAFETY: `handle` is the pending instance, open while `self` lives; `overlapped` stays valid until the operation ends (overlapped()).
        let connected = match overlapped(handle, wait_milliseconds(timeout), |overlapped| unsafe { ConnectNamedPipe(handle, overlapped) }) {
            Ok(_) => Ok(()),
            // A client that connected before the call, or connected and closed: the stream reads its data or EOF.
            Err(error) if [ERROR_PIPE_CONNECTED, ERROR_NO_DATA].map(|code| Some(code as i32)).contains(&error.raw_os_error()) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = connected {
            if error.kind() != ErrorKind::TimedOut {
                self.pending = create_instance(&self.name, 0)?;
            }
            return Err(error);
        }
        let next = match create_instance(&self.name, 0) {
            Ok(next) => next,
            Err(error) => {
                // SAFETY: `self.pending` is an open server pipe handle owned by `self`.
                unsafe { DisconnectNamedPipe(self.pending.as_raw_handle()) };
                return Err(error);
            }
        };
        Ok(Stream::new(std::mem::replace(&mut self.pending, next)))
    }
}

/// A pipe end with independent read and write timeouts in milliseconds, as on `UnixStream`.
pub struct Stream {
    handle: OwnedHandle,
    read_timeout: AtomicU32,
    write_timeout: AtomicU32,
}

impl Stream {
    /// `net.connect` to a pipe: waits while every instance is busy, fails when none listens.
    pub fn connect(name: &Path) -> Result<Stream> {
        Self::connect_timeout(name, Duration::from_secs(5))
    }

    /// WaitNamedPipe does not reserve the available instance. A competing client can take it
    /// before CreateFile runs, so all retries share one time budget. Zero tries once.
    pub fn connect_timeout(name: &Path, timeout: Duration) -> Result<Stream> {
        let started = Instant::now();
        let name = wide(name);
        loop {
            // SECURITY_IDENTIFICATION: the server learns who connects but cannot act as this process.
            let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
            // SAFETY: `name` is NUL-terminated UTF-16, alive for the call; the security and template arguments may be null.
            let handle = unsafe { CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, flags, null_mut()) };
            if handle != INVALID_HANDLE_VALUE {
                // SAFETY: a valid handle (checked above) that nothing else owns.
                return Ok(Stream::new(unsafe { OwnedHandle::from_raw_handle(handle) }));
            }
            let error = Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
                return Err(error);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            // Zero requests the server's default timeout. Even a sub-ms remainder must use a finite wait.
            let wait = wait_milliseconds(Some(remaining));
            // SAFETY: `name` is NUL-terminated UTF-16, alive for the call.
            if unsafe { WaitNamedPipeW(name.as_ptr(), wait) } == 0 {
                let error = Error::last_os_error();
                return Err(if error.raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32) { ErrorKind::TimedOut.into() } else { error });
            }
            if started.elapsed() >= timeout {
                return Err(ErrorKind::TimedOut.into());
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn pair() -> Result<(Stream, Stream)> {
        let name = random_ipc_handle();
        let mut listener = Listener::bind(Path::new(&name))?;
        let client = Stream::connect(Path::new(&name))?;
        Ok((listener.accept(None)?, client))
    }

    fn new(handle: OwnedHandle) -> Stream {
        Self { handle, read_timeout: AtomicU32::new(INFINITE), write_timeout: AtomicU32::new(INFINITE) }
    }

    pub fn try_clone(&self) -> Result<Stream> {
        Ok(Self {
            handle: self.handle.try_clone()?,
            read_timeout: AtomicU32::new(self.read_timeout.load(Ordering::Relaxed)),
            write_timeout: AtomicU32::new(self.write_timeout.load(Ordering::Relaxed)),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.read_timeout.store(wait_milliseconds(timeout).max(1), Ordering::Relaxed);
        Ok(())
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.write_timeout.store(wait_milliseconds(timeout).max(1), Ordering::Relaxed);
        Ok(())
    }

    /// The process that listens on the pipe this client connected to.
    pub fn server_process_id(&self) -> Result<u32> {
        let mut pid = 0;
        // SAFETY: the handle is open while `self` lives; `pid` is a local the call fills.
        if unsafe { GetNamedPipeServerProcessId(self.handle.as_raw_handle(), &mut pid) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(pid)
    }
}

/// ipc.net.ts `createRandomIPCHandle` on Windows.
pub fn random_ipc_handle() -> String {
    format!(r"\\.\pipe\vscode-ipc-{}-sock", crate::main_thread_storage::generate_uuid())
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let handle = self.handle.as_raw_handle();
        let length = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let timeout = self.read_timeout.load(Ordering::Relaxed);
        // SAFETY: `buf` is writable for `length` bytes and outlives the operation: overlapped() returns only once it ended.
        match overlapped(handle, timeout, |overlapped| unsafe { ReadFile(handle, buf.as_mut_ptr(), length, null_mut(), overlapped) }) {
            Ok(read) => Ok(read as usize),
            Err(error) if matches!(error.raw_os_error().map(|code| code as u32), Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)) => Ok(0),
            Err(error) => Err(error),
        }
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let handle = self.handle.as_raw_handle();
        let length = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let timeout = self.write_timeout.load(Ordering::Relaxed);
        // SAFETY: `buf` is readable for `length` bytes and outlives the operation: overlapped() returns only once it ended.
        overlapped(handle, timeout, |overlapped| unsafe { WriteFile(handle, buf.as_ptr(), length, null_mut(), overlapped) }).map(|written| written as usize)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        (&*self).read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

fn wide(name: &Path) -> Vec<u16> {
    name.as_os_str().encode_wide().chain([0]).collect()
}

/// One pipe instance as libuv's server creates them (`uv_pipe_bind`, `pipe_alloc_accept`): duplex, byte mode, local
/// clients only.
fn create_instance(name: &[u16], flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<OwnedHandle> {
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `name` is NUL-terminated UTF-16, alive for the call; null security attributes are allowed.
    let handle = unsafe { CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | flags, mode, PIPE_UNLIMITED_INSTANCES, BUFFER_SIZE, BUFFER_SIZE, 0, null()) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    // SAFETY: a valid handle (checked above) that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// A zero timeout polls the pipe. A finite wait must never use the INFINITE sentinel.
fn wait_milliseconds(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        Some(timeout) if timeout.is_zero() => 0,
        Some(timeout) => timeout.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32,
    }
}

/// Starts one overlapped operation and drains it before releasing its buffers, including on timeout.
fn overlapped(handle: HANDLE, milliseconds: u32, start: impl FnOnce(*mut OVERLAPPED) -> i32) -> Result<u32> {
    // SAFETY: null arguments make an unnamed manual-reset event.
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return Err(Error::last_os_error());
    }
    // SAFETY: a non-null event handle (checked above) that nothing else owns.
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    // SAFETY: OVERLAPPED is integers and pointers, valid when zeroed.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event.as_raw_handle();
    // Windows can mutate this structure until completion. Keep using the same raw pointer throughout.
    let operation = &raw mut overlapped;
    if start(operation) == 0 {
        let error = Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
    }
    let mut transferred = 0;
    // SAFETY: `overlapped` is the structure the operation started with; `transferred` is a local.
    if unsafe { GetOverlappedResultEx(handle, operation, &mut transferred, milliseconds, 0) } != 0 {
        return Ok(transferred);
    }
    let error = Error::last_os_error();
    let code = error.raw_os_error();
    // SAFETY: the pipe, manual-reset event, OVERLAPPED and buffer all remain live until the blocking
    // wait completes. Even if cancellation loses a race, the operation must finish before we return.
    let finished = unsafe {
        CancelIoEx(handle, operation);
        GetOverlappedResult(handle, operation, &mut transferred, 1)
    };
    if finished != 0 {
        return Ok(transferred);
    }
    if code == Some(WAIT_TIMEOUT as i32) || code == Some(ERROR_IO_INCOMPLETE as i32) {
        return Err(Error::new(ErrorKind::TimedOut, "the pipe operation timed out"));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_timeout_waits_indefinitely() {
        assert_eq!(wait_milliseconds(None), INFINITE);
        assert_eq!(wait_milliseconds(Some(Duration::ZERO)), 0);
        assert_eq!(wait_milliseconds(Some(Duration::from_nanos(1))), 1);
        assert_eq!(wait_milliseconds(Some(Duration::from_millis(u64::from(INFINITE)))), INFINITE - 1);
        assert_eq!(wait_milliseconds(Some(Duration::MAX)), INFINITE - 1);
    }

    #[test]
    fn try_clone_preserves_read_timeout_and_sub_ms_timeout_cancels_cleanly() {
        let (server, mut client) = Stream::pair().unwrap();
        server.set_read_timeout(Some(Duration::from_nanos(1))).unwrap();
        let cloned = server.try_clone().unwrap();
        assert_eq!(cloned.read_timeout.load(Ordering::Relaxed), 1);
        let mut buf = [0u8; 16];
        let err = (&cloned).read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        // A pending read left behind by the timeout could consume the next bytes.
        cloned.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(server.read_timeout.load(Ordering::Relaxed), 1);
        client.write_all(b"hello").unwrap();
        (&cloned).read_exact(&mut buf[..5]).unwrap();
        assert_eq!(&buf[..5], b"hello");
        drop(client);
        assert_eq!((&cloned).read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn a_stalled_pipe_write_times_out_on_the_clone_without_changing_reads() {
        let (server, client) = Stream::pair().unwrap();
        assert_eq!(server.write_timeout.load(Ordering::Relaxed), INFINITE);
        server.set_write_timeout(Some(Duration::from_millis(40))).unwrap();
        let mut writer = server.try_clone().unwrap();
        assert_eq!(writer.read_timeout.load(Ordering::Relaxed), INFINITE);
        server.set_write_timeout(None).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            let bytes = vec![1u8; BUFFER_SIZE as usize * 16];
            send.send(writer.write_all(&bytes).map_err(|error| error.kind())).unwrap();
        });
        // Dropping the peer releases even a broken implementation so a failed assertion cannot hang CI.
        let result = receive.recv_timeout(Duration::from_secs(8));
        drop(client);
        task.join().unwrap();
        assert_eq!(result.unwrap(), Err(ErrorKind::TimedOut));
        assert_eq!(server.write_timeout.load(Ordering::Relaxed), INFINITE);
    }

    #[test]
    fn connecting_to_an_occupied_pipe_obeys_one_deadline_and_can_retry() {
        let name = random_ipc_handle();
        let name = Path::new(&name);
        let mut listener = Listener::bind(name).unwrap();
        let first = Stream::connect_timeout(name, Duration::ZERO).unwrap();
        // Keep the only instance occupied until both bounded attempts have returned.
        for timeout in [Duration::ZERO, Duration::from_millis(40)] {
            let start = Instant::now();
            let error = Stream::connect_timeout(name, timeout).err().expect("pipe is occupied");
            assert_eq!(error.kind(), ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
        let _server = listener.accept(None).unwrap();
        let _second = Stream::connect_timeout(name, Duration::from_secs(1)).unwrap();
        drop(first);
    }
}
