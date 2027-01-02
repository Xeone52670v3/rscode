//! launchMainService.ts and main.ts `claimInstance`: the first instance listens on a Unix socket scoped to the user data directory
//! (on Windows the pipe `\\.\pipe\<hash>-<version>-main-sock`); a later start with the same user data hands its
//! arguments and working directory to it and exits.

use std::io::{self, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

#[cfg(windows)]
use exthost::pipe::{Listener, Stream};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use gpui::App;
use serde_json::{Value, json};

/// What a second instance sends: its command line, working directory and whether a terminal's `code` started it
/// (`isLaunchedFromCli` of its `userEnv`), or a `--status` request answered with the
/// main process diagnostics (main.ts asks the `diagnostics` channel of the same socket).
pub enum Launch {
    Open { args: Vec<String>, cwd: PathBuf, launched_from_cli: bool },
    Status(futures::channel::oneshot::Sender<crate::diagnostics::MainDiagnostics>),
}

/// environmentMainService.ts `mainIPCHandle`: ipc.net.ts `createStaticIPCHandle(userDataPath, 'main', version)`.
pub fn socket_path(user_data: &Path) -> PathBuf {
    if cfg!(windows) {
        return windows_pipe_name(user_data, &crate::VERSION);
    }
    let runtime = if cfg!(target_os = "linux") && std::env::var_os("VSCODE_PORTABLE").is_none_or(|value| value.is_empty()) {
        std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from)
    } else {
        None
    };
    unix_socket_path(user_data, &crate::VERSION, runtime.as_deref())
}

fn unix_socket_path(user_data: &Path, version: &str, runtime: Option<&Path>) -> PathBuf {
    let name = unix_socket_name(version);
    match runtime {
        Some(dir) => dir.join(format!("vscode-{}-{name}", socket_scope(user_data))),
        None => user_data.join(name),
    }
}

/// `createStaticIPCHandle` off Windows: `${version.substr(0, 4)}-main.sock`, so a long version never lengthens the path.
fn unix_socket_name(version: &str) -> String {
    let short: String = version.chars().take(4).collect();
    match version.split_once('-') {
        Some((_, quality)) => format!("{short}-{quality}-main.sock"),
        None => format!("{short}-main.sock"),
    }
}

/// ipc.net.ts `validateIPCHandleLength`: the longest socket path `sockaddr_un` holds (103 bytes on macOS, 107 on Linux).
fn handle_too_long(socket: &Path) -> bool {
    let limit = if cfg!(target_os = "macos") { 103 } else { 107 };
    !cfg!(windows) && socket.as_os_str().len() > limit
}

/// The first eight hex digits of `bytes`'s SHA-256, as in ipc.net.ts.
fn sha256_prefix(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    digest[..4].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The first eight hex digits of the user data path's SHA-256, as in ipc.net.ts.
fn socket_scope(user_data: &Path) -> String {
    sha256_prefix(user_data.as_os_str().as_encoded_bytes())
}

fn normalize_windows_user_data(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('/', "\\");
    while text.ends_with('\\') && text.len() > 1 && !(text.len() == 3 && text.as_bytes()[1] == b':') {
        text.pop();
    }
    text
}

fn windows_pipe_name(user_data: &Path, version: &str) -> PathBuf {
    let scope = sha256_prefix(normalize_windows_user_data(user_data).as_bytes());
    PathBuf::from(format!(r"\\.\pipe\{scope}-{version}-main-sock"))
}

const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const SHUTDOWN_TIMEOUT: Duration = IPC_IO_TIMEOUT.saturating_add(Duration::from_secs(1));
const IPC_READ_SLICE: Duration = Duration::from_millis(200);
const IPC_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const IPC_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ACTIVE_CLIENTS: usize = 16;
const MAX_PENDING_STATUS_CLIENTS: usize = 16;

struct ActiveListener {
    socket: PathBuf,
    stop: mpsc::Sender<StopRequest>,
}

struct StopRequest {
    // A rendezvous: the accepting thread retains ownership if the caller times out during the drain.
    drained: mpsc::SyncSender<Listener>,
    resume: mpsc::Receiver<Listener>,
}

static ACTIVE_LISTENER: Mutex<Option<ActiveListener>> = Mutex::new(None);

/// Release the instance handle before relaunch. On Windows even a single client worker left writing a reply
/// keeps the old pipe name in use. On timeout the same listener resumes serving the original UI.
pub fn shutdown() -> io::Result<Option<PathBuf>> {
    shutdown_with_timeout(SHUTDOWN_TIMEOUT)
}

pub(crate) fn shutdown_with_timeout(timeout: Duration) -> io::Result<Option<PathBuf>> {
    let mut registration = ACTIVE_LISTENER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(active) = registration.as_ref() else { return Ok(None) };
    let deadline = Instant::now() + timeout;
    let (drained, handoff) = mpsc::sync_channel(0);
    let (resume, decision) = mpsc::channel();
    active.stop.send(StopRequest { drained, resume: decision }).map_err(|_| ErrorKind::BrokenPipe)?;
    // A full queue already wakes accept. Spend at most one slice of the shutdown budget on the wake.
    let _ = connect_until(&active.socket, deadline.min(Instant::now() + IPC_READ_SLICE));
    let listener = handoff.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(ErrorKind::TimedOut, "the running instance could not release its launch listener"),
        mpsc::RecvTimeoutError::Disconnected => ErrorKind::BrokenPipe.into(),
    })?;
    // We now own the live listener. Unlink before closing it: otherwise a launch could see ECONNREFUSED,
    // bind a replacement while workers drain, then lose its socket when we unlink the old pathname.
    #[cfg(unix)]
    if let Err(error) = std::fs::remove_file(&active.socket)
        && error.kind() != ErrorKind::NotFound
    {
        let _ = resume.send(listener);
        return Err(error);
    }
    drop(listener);
    drop(resume);
    Ok(registration.take().map(|active| active.socket))
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(remaining) }
}

#[cfg(windows)]
fn connect_until(socket: &Path, deadline: Instant) -> io::Result<Stream> {
    Stream::connect_timeout(socket, remaining(deadline)?)
}

/// UnixStream::connect creates the descriptor internally, too late to bound a wait on a full accept queue.
#[cfg(unix)]
fn connect_until(socket: &Path, deadline: Instant) -> io::Result<Stream> {
    use std::os::fd::FromRawFd;

    // SAFETY: sockaddr_un consists entirely of integers and a character array, all valid when zeroed.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let path = socket.as_os_str().as_encoded_bytes();
    if path.is_empty() || path.contains(&0) || path.len() >= address.sun_path.len() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid launch socket path"));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (out, byte) in address.sun_path.iter_mut().zip(path) {
        *out = *byte as libc::c_char;
    }
    let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as _;
    }
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: socket takes integer constants and returns a fresh descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful socket call above gave us sole ownership of this stream descriptor.
    let stream = unsafe { Stream::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: the stream keeps fd open and F_SETFD takes integer descriptor flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        stream.set_nonblocking(true)?;
    }
    // Linux waits for space in a Unix listener's queue using SO_SNDTIMEO. On macOS use a nonblocking
    // connect and wait for completion only if the kernel reports an operation in progress.
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    // SAFETY: fd is live and the checked, NUL-terminated path fits in address for the full length passed.
    if unsafe { libc::connect(fd, std::ptr::from_ref(&address).cast(), length as libc::socklen_t) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == ErrorKind::WouldBlock {
            return Err(ErrorKind::TimedOut.into());
        }
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        let mut poll = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        let millis = remaining(deadline)?.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: one writable pollfd for the descriptor owned by stream, both alive for the call.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => return Err(ErrorKind::TimedOut.into()),
            _ => {}
        }
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
    }
    #[cfg(not(target_os = "linux"))]
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Only an absent instance permits startup. A busy or unresponsive instance still owns the profile.
pub fn send_to_running_instance(socket: &Path, args: &[String], cwd: &Path) -> io::Result<bool> {
    send_until(socket, args, cwd, Instant::now() + IPC_IO_TIMEOUT)
}

/// Serialize stale recovery with UnixListener::bind, which publishes the name before calling listen.
/// Lock the existing directory so replacing the socket cannot replace the lock. A runtime directory
/// can hold several profiles, so release the lock before forwarding or waiting for the UI.
#[cfg(unix)]
fn lock_socket_directory(socket: &Path, deadline: Instant) -> io::Result<std::fs::File> {
    use std::fs::{File, TryLockError};
    use std::os::unix::fs::OpenOptionsExt;

    let parent = socket.parent().ok_or(ErrorKind::InvalidInput)?;
    let directory = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let lock = File::options().read(true).custom_flags(libc::O_DIRECTORY).open(directory)?;
    loop {
        let budget = remaining(deadline)?;
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) => std::thread::sleep(budget.min(IPC_BUSY_RETRY_INTERVAL)),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// main.ts `claimInstance` recovers a refused Unix socket. The first refusal may belong to a listener
/// still starting, or to a crashed listener another process has already replaced. Probe again under
/// the same lock as bind and only remove the socket that actually refused the second connection.
#[cfg(unix)]
fn recheck_refused_socket(socket: &Path, deadline: Instant) -> io::Result<Option<Stream>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let _claim = lock_socket_directory(socket, deadline)?;
    let before = match std::fs::symlink_metadata(socket) {
        Ok(metadata) if metadata.file_type().is_socket() => metadata,
        Ok(_) => return Err(ErrorKind::ConnectionRefused.into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match connect_until(socket, deadline) {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
            let after = std::fs::symlink_metadata(socket)?;
            if !after.file_type().is_socket() || (before.dev(), before.ino()) != (after.dev(), after.ino()) {
                return Err(io::Error::new(ErrorKind::AddrInUse, "the launch socket changed during recovery"));
            }
            std::fs::remove_file(socket)?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn send_until(socket: &Path, args: &[String], cwd: &Path, retry_deadline: Instant) -> io::Result<bool> {
    let stream = match connect_until(socket, retry_deadline) {
        Ok(stream) => stream,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        #[cfg(unix)]
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
            let Some(stream) = recheck_refused_socket(socket, retry_deadline)? else { return Ok(false) };
            stream
        }
        Err(error) => return Err(error),
    };
    forward_until(stream, socket, args, cwd, retry_deadline)?;
    Ok(true)
}

/// Two cold starts can both find no server. As in main.ts `claimInstance`, the loser of the bind
/// forwards to the winner. Never unlink the winner's socket while it is between bind and listen.
pub fn listen_or_forward(socket: &Path, args: &[String], cwd: &Path) -> io::Result<Option<UnboundedReceiver<Launch>>> {
    let deadline = Instant::now() + IPC_IO_TIMEOUT;
    let conflict = match listen_with_max_line_bytes(socket, IPC_MAX_LINE_BYTES, deadline) {
        Ok(launches) => return Ok(Some(launches)),
        Err(error) if error.kind() == ErrorKind::AddrInUse || (cfg!(windows) && error.kind() == ErrorKind::PermissionDenied) => error,
        Err(error) => return Err(error),
    };
    let stream = loop {
        match connect_until(socket, deadline) {
            Ok(stream) => break stream,
            Err(error) if cfg!(unix) && error.kind() == ErrorKind::ConnectionRefused => {
                std::thread::sleep(remaining(deadline)?.min(IPC_BUSY_RETRY_INTERVAL));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Err(conflict),
            Err(error) => return Err(error),
        }
    };
    forward_until(stream, socket, args, cwd, deadline)?;
    Ok(None)
}

fn forward_until(mut stream: Stream, socket: &Path, args: &[String], cwd: &Path, deadline: Instant) -> io::Result<()> {
    let launched_from_cli = std::env::var("VSCODE_CLI").is_ok_and(|cli| cli == "1");
    let message = json!({ "args": args, "cwd": cwd, "launchedFromCli": launched_from_cli });
    let payload = format!("{message}\n");
    loop {
        // main.ts `windowsAllowSetForegroundWindow`: the running instance may bring its window to the front.
        #[cfg(windows)]
        if let Ok(pid) = stream.server_process_id() {
            // SAFETY: takes a process id; no pointers pass.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid) };
        }
        // The listener can reject a request before the entire payload reaches it.
        let written = write_message(&stream, payload.as_bytes(), deadline);
        let answer = read_reply(&stream, 64, deadline)?;
        match answer.trim() {
            "ok" => return written,
            "too_large" => return Err(io::Error::new(ErrorKind::InvalidInput, "launch arguments exceed the maximum IPC message size")),
            "busy" => {
                drop(stream);
                std::thread::sleep(remaining(deadline)?.min(IPC_BUSY_RETRY_INTERVAL));
                stream = connect_until(socket, deadline)?;
            }
            _ => return Err(io::Error::new(ErrorKind::InvalidData, "unexpected response from the running instance")),
        }
    }
}

/// A Unix socket can return a partial write on timeout. Never give the remaining bytes a new full timeout.
fn write_message(mut stream: &Stream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_reply(stream: &Stream, max_bytes: usize, deadline: Instant) -> io::Result<String> {
    match read_ipc_line(stream, &AtomicBool::new(false), deadline, max_bytes) {
        ReadLineOutcome::Line(line) => Ok(line),
        ReadLineOutcome::TooLarge => Err(io::Error::new(ErrorKind::InvalidData, "the launch response is too large")),
        ReadLineOutcome::Aborted if Instant::now() >= deadline => Err(ErrorKind::TimedOut.into()),
        ReadLineOutcome::Aborted => Err(io::Error::new(ErrorKind::UnexpectedEof, "the running instance did not reply")),
    }
}

/// `diagnosticsMainService.getMainDiagnostics` of the instance listening on `socket`; None when none listens.
pub fn request_main_diagnostics(socket: &Path) -> Option<crate::diagnostics::MainDiagnostics> {
    let deadline = Instant::now() + IPC_IO_TIMEOUT;
    let stream = connect_until(socket, deadline).ok()?;
    write_message(&stream, b"{\"status\":true}\n", deadline).ok()?;
    let answer = read_reply(&stream, IPC_MAX_LINE_BYTES, deadline).ok()?;
    serde_json::from_str(&answer).ok()
}

fn bind_listener(socket: &Path, _deadline: Instant) -> std::io::Result<Listener> {
    #[cfg(unix)]
    let _claim = lock_socket_directory(socket, _deadline)?;
    #[cfg(windows)]
    for attempt in 0..5 {
        match Listener::bind(socket) {
            Ok(listener) => return Ok(listener),
            Err(error) if attempt < 4 && matches!(error.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AddrInUse) => {
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(error) => return Err(error),
        }
    }
    Listener::bind(socket)
}

enum ReadLineOutcome {
    Line(String),
    TooLarge,
    Aborted,
}

/// Reads a single newline-delimited IPC message with a bounded total deadline, line length limit, and cancellation.
fn read_ipc_line(mut stream: &Stream, stop: &AtomicBool, deadline: Instant, max_bytes: usize) -> ReadLineOutcome {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut timeout = Duration::ZERO;
    loop {
        let slice = deadline.saturating_duration_since(Instant::now()).min(IPC_READ_SLICE);
        if stop.load(Ordering::SeqCst) || slice.is_zero() {
            return ReadLineOutcome::Aborted;
        }
        if slice != timeout {
            if stream.set_read_timeout(Some(slice)).is_err() {
                return ReadLineOutcome::Aborted;
            }
            timeout = slice;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let slice = &chunk[..read];
                if let Some(newline) = slice.iter().position(|&byte| byte == b'\n') {
                    if bytes.len() + newline + 1 > max_bytes {
                        return ReadLineOutcome::TooLarge;
                    }
                    bytes.extend_from_slice(&slice[..=newline]);
                    break;
                }
                if bytes.len() + read > max_bytes {
                    return ReadLineOutcome::TooLarge;
                }
                bytes.extend_from_slice(slice);
            }
            Err(error) if matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => continue,
            Err(_) => return ReadLineOutcome::Aborted,
        }
    }
    if bytes.is_empty() || !bytes.ends_with(b"\n") {
        return ReadLineOutcome::Aborted;
    }
    match String::from_utf8(bytes) {
        Ok(line) => ReadLineOutcome::Line(line),
        Err(_) => ReadLineOutcome::Aborted,
    }
}

struct SlotGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> SlotGuard<'a> {
    fn try_acquire(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        if counter.fetch_add(1, Ordering::AcqRel) >= limit {
            counter.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self { counter })
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reject_busy(stream: Stream) {
    #[cfg(unix)]
    let _ = stream.set_nonblocking(true);
    let _ = (&stream).write_all(b"busy\n");
}

fn reject_too_large(stream: Stream) {
    #[cfg(unix)]
    let _ = stream.set_nonblocking(true);
    let _ = (&stream).write_all(b"too_large\n");
}

fn handle_client(
    stream: Stream,
    sender: &futures::channel::mpsc::UnboundedSender<Launch>,
    stop: &AtomicBool,
    reader_slot: SlotGuard<'_>,
    status_clients: &AtomicUsize,
    max_line_bytes: usize,
) {
    let line = match read_ipc_line(&stream, stop, Instant::now() + IPC_IO_TIMEOUT, max_line_bytes) {
        ReadLineOutcome::Line(line) => line,
        ReadLineOutcome::TooLarge => {
            reject_too_large(stream);
            return;
        }
        ReadLineOutcome::Aborted => return,
    };
    let Ok(message) = serde_json::from_str::<Value>(&line) else { return };
    if message["status"] == true {
        drop(reader_slot);
        let Some(_status_slot) = SlotGuard::try_acquire(status_clients, MAX_PENDING_STATUS_CLIENTS) else {
            reject_busy(stream);
            return;
        };
        let (reply, mut answer) = futures::channel::oneshot::channel();
        if sender.unbounded_send(Launch::Status(reply)).is_err() {
            return;
        }
        let reply_deadline = Instant::now() + IPC_IO_TIMEOUT;
        let diagnostics = loop {
            match answer.try_recv() {
                Ok(Some(diagnostics)) => break Some(diagnostics),
                Ok(None) if !stop.load(Ordering::SeqCst) && Instant::now() < reply_deadline => std::thread::sleep(Duration::from_millis(10)),
                _ => break None,
            }
        };
        if let Some(diagnostics) = diagnostics
            && let Ok(mut bytes) = serde_json::to_vec(&diagnostics)
        {
            bytes.push(b'\n');
            let _ = write_message(&stream, &bytes, Instant::now() + IPC_IO_TIMEOUT);
        }
        return;
    }
    let args = message["args"].as_array().into_iter().flatten().filter_map(|arg| arg.as_str().map(str::to_owned)).collect();
    let cwd = PathBuf::from(message["cwd"].as_str().unwrap_or_default());
    let launched_from_cli = message["launchedFromCli"] == true;
    if sender.unbounded_send(Launch::Open { args, cwd, launched_from_cli }).is_err() {
        return;
    }
    let _ = (&stream).write_all(b"ok\n");
}

/// The first instance: each second instance's launch, answered once it is read.
pub fn listen(socket: &Path) -> io::Result<UnboundedReceiver<Launch>> {
    listen_with_max_line_bytes(socket, IPC_MAX_LINE_BYTES, Instant::now() + IPC_IO_TIMEOUT)
}

fn listen_with_max_line_bytes(socket: &Path, max_line_bytes: usize, deadline: Instant) -> io::Result<UnboundedReceiver<Launch>> {
    if handle_too_long(socket) {
        eprintln!("[launch] the main socket path is longer than a unix socket allows, try a shorter --user-data-dir: {}", socket.display());
    }
    let mut active = ACTIVE_LISTENER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if active.is_some() {
        return Err(io::Error::new(ErrorKind::AddrInUse, "the launch listener is already running"));
    }
    let mut listener = bind_listener(socket, deadline)?;
    let (sender, receiver) = unbounded();
    let (stop, requests) = mpsc::channel::<StopRequest>();
    std::thread::Builder::new().name("launch".into()).spawn(move || {
        let readers = AtomicUsize::new(0);
        let status_clients = AtomicUsize::new(0);
        loop {
            let stopping = AtomicBool::new(false);
            // Borrow the listener until every client (including a blocked diagnostics writer) has exited.
            let request = std::thread::scope(|scope| {
                let sender = &sender;
                let stopping = &stopping;
                let status_clients = &status_clients;
                loop {
                    if let Ok(request) = requests.try_recv() {
                        // The caller can time out before its wake reaches accept. Leave the worker
                        // running if a real launch woke us instead.
                        if matches!(request.resume.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                            continue;
                        }
                        stopping.store(true, Ordering::Release);
                        break request;
                    }
                    #[cfg(unix)]
                    let accepted = listener.accept().map(|(stream, _)| stream);
                    #[cfg(windows)]
                    let accepted = listener.accept(None);
                    let Ok(stream) = accepted else { continue };
                    if stream.set_write_timeout(Some(IPC_IO_TIMEOUT)).is_err() {
                        continue;
                    }
                    let Some(slot) = SlotGuard::try_acquire(&readers, MAX_ACTIVE_CLIENTS) else {
                        reject_busy(stream);
                        continue;
                    };
                    if let Err(error) = std::thread::Builder::new().name("launch-client".into()).spawn_scoped(scope, move || {
                        handle_client(stream, sender, stopping, slot, status_clients, max_line_bytes);
                    }) {
                        eprintln!("[launch] starting client worker: {error}");
                    }
                }
            });
            listener = match request.drained.send(listener) {
                // The caller timed out. Keep the same endpoint and the original UI's receiver.
                Err(cancelled) => cancelled.0,
                Ok(()) => match request.resume.recv() {
                    Ok(listener) => listener, // Unlink failed.
                    Err(_) => return, // Released.
                },
            };
        }
    })?;
    *active = Some(ActiveListener { socket: socket.to_path_buf(), stop });
    Ok(receiver)
}

/// windows.ts `isHiddenWindowMode`: `--hidden-window` is honored only while running extension tests.
pub fn is_hidden_window_mode(hidden_window: bool, extension_tests: bool) -> bool {
    hidden_window && extension_tests
}

/// Set at startup when this instance runs in `is_hidden_window_mode`: nothing it opens may activate the application.
pub struct HiddenWindowMode;

impl gpui::Global for HiddenWindowMode {}

/// launchMainService.ts `start` (`app.focus({ steal: true })`): on macOS a window focused programmatically does not
/// activate the application, so a second instance's launch brings the app to the foreground itself. An
/// instance in hidden-window mode never activates the app.
fn activate_on_launch(macos: bool, hidden_window_mode: bool, activate: impl FnOnce()) {
    if macos && !hidden_window_mode {
        activate();
    }
}

/// Opens each launch until the app quits.
pub fn handle_launches(mut launches: UnboundedReceiver<Launch>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(launch) = launches.next().await {
            let _ = cx.update(|cx| match launch {
                Launch::Open { args, cwd, launched_from_cli } => {
                    activate_on_launch(cfg!(target_os = "macos"), cx.has_global::<HiddenWindowMode>(), || cx.activate(true));
                    crate::workbench::host::start_open_window(args, cwd, false, launched_from_cli, cx);
                }
                Launch::Status(reply) => drop(reply.send(main_diagnostics(cx))),
            });
        }
    })
    .detach();
}

/// `getMainDiagnostics`: the open windows with their titles and folders, and the extension hosts by name.
fn main_diagnostics(cx: &mut App) -> crate::diagnostics::MainDiagnostics {
    let main_pid = std::process::id();
    let mut windows = Vec::new();
    for handle in cx.windows().into_iter().filter_map(|handle| handle.downcast::<crate::workbench::Workbench>()) {
        let _ = handle.update(cx, |workbench, _, _| {
            let folders = workbench.workspace().map(|workspace| workspace.folders.iter().map(Into::into).collect()).unwrap_or_default();
            windows.push(crate::diagnostics::WindowDiagnostics { id: handle.window_id().as_u64(), pid: main_pid, title: workbench.window_title(), folders });
        });
    }
    // utilityProcess.ts names a window's host `extension-host [<window id>]`; the port does not keep the host's pid
    // per window, so the hosts are numbered in start (pid) order.
    let hosts = crate::ps::list_processes(main_pid, 0.).map(|root| root.children).unwrap_or_default();
    let pid_to_names = hosts.iter().filter(|child| child.cmd.contains("bootstrap-exthost.js")).enumerate().map(|(index, host)| (host.pid, format!("extension-host [{}]", index + 1))).collect();
    let screen_reader = crate::workbench::accessibility::screen_reader_running();
    crate::diagnostics::MainDiagnostics { main_pid, main_arguments: std::env::args().skip(1).collect(), windows, pid_to_names, screen_reader }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Keep tests on their own local endpoint and serialize access to the process-wide listener.
    pub(crate) struct TestListener {
        pub(crate) dir: PathBuf,
        pub(crate) socket: PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl TestListener {
        pub(crate) fn new() -> Self {
            static LOCK: Mutex<()> = Mutex::new(());
            let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = std::env::temp_dir().join(format!("rs-l-{}", &exthost::main_thread_storage::generate_uuid()[..8]));
            std::fs::create_dir(&dir).unwrap();
            #[cfg(unix)]
            let socket = dir.join("main.sock");
            #[cfg(windows)]
            let socket = windows_pipe_name(&dir, &crate::VERSION);
            Self { dir, socket, _guard: guard }
        }
    }

    impl Drop for TestListener {
        fn drop(&mut self) {
            let _ = shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn assert_released(socket: &Path) {
        drop(Listener::bind(socket).expect("a new instance must be able to bind immediately"));
        #[cfg(unix)]
        std::fs::remove_file(socket).unwrap();
    }

    fn next_launch(launches: &mut UnboundedReceiver<Launch>) -> Launch {
        let deadline = Instant::now() + IPC_IO_TIMEOUT;
        loop {
            if let Ok(launch) = launches.try_recv() {
                return launch;
            }
            assert!(Instant::now() < deadline, "timed out waiting for a launch");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_windows_pipe_is_named_from_the_user_data_hash_as_create_static_ipc_handle() {
        // Node: createHash('sha256').update('C:\\Users\\Ann\\AppData\\Roaming\\RSCode').digest('hex').substr(0, 8)
        let name = windows_pipe_name(Path::new(r"C:\Users\Ann\AppData\Roaming\RSCode"), "1.147.0");
        assert_eq!(name, PathBuf::from(r"\\.\pipe\bce52311-1.147.0-main-sock"));
        assert_eq!(windows_pipe_name(Path::new("C:/Users/Ann/AppData/Roaming/RSCode/"), "1.147.0"), name);
        assert_eq!(normalize_windows_user_data(Path::new(r"C:\")), r"C:\");
    }

    #[test]
    fn the_unix_socket_name_keeps_four_characters_of_the_version_as_create_static_ipc_handle() {
        assert_eq!(unix_socket_name("1.151.0"), "1.15-main.sock");
        assert_eq!(unix_socket_name("1.151.0-insider"), "1.15-insider-main.sock");
        assert_eq!(unix_socket_name("1.9"), "1.9-main.sock");
    }

    #[test]
    fn runtime_sockets_fit_long_user_paths_and_distinguish_profiles() {
        let runtime = Path::new("/run/user/1000");
        let profile = PathBuf::from(format!("/profile/{}", "a".repeat(120)));
        let socket = unix_socket_path(&profile, "1.151.0", Some(runtime));
        assert_eq!(socket.parent(), Some(runtime));
        assert!(socket.as_os_str().len() < 107);
        assert_ne!(socket, unix_socket_path(&profile.join("other"), "1.151.0", Some(runtime)));
        assert_eq!(unix_socket_path(&profile, "1.151.0", None), profile.join("1.15-main.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn runtime_socket_scope_uses_the_original_profile_path_bytes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let profile = |byte: &'static [u8]| Path::new(OsStr::from_bytes(byte));
        assert_ne!(socket_scope(profile(&[0xfe])), socket_scope(profile(&[0xff])));
    }

    #[test]
    #[cfg(unix)]
    fn a_socket_path_over_the_sockaddr_limit_is_reported() {
        assert!(!handle_too_long(Path::new("/tmp/1.15-main.sock")));
        assert!(handle_too_long(&PathBuf::from(format!("/{}/1.15-main.sock", "a".repeat(120)))));
    }

    #[test]
    fn a_second_instance_hands_its_arguments_to_the_first() {
        let fixture = TestListener::new();
        let socket = &fixture.socket;
        assert!(!send_to_running_instance(socket, &[], &fixture.dir).unwrap(), "nothing listens yet");
        #[cfg(unix)]
        {
            std::fs::write(socket, "").unwrap();
            assert!(send_to_running_instance(socket, &[], &fixture.dir).is_err());
            std::fs::remove_file(socket).expect("leave non-socket files alone");
            drop(Listener::bind(socket).unwrap());
            assert!(!send_to_running_instance(socket, &[], &fixture.dir).unwrap());
            assert!(!socket.exists(), "a stale socket file is removed");
        }
        let mut launches = listen(socket).unwrap();
        let args = vec!["rscode".to_owned(), "folder".to_owned()];
        assert!(send_to_running_instance(socket, &args, Path::new("/tmp")).unwrap());
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("an open launch") };
        assert_eq!((sent, cwd), (args, PathBuf::from("/tmp")));
        let request = std::thread::spawn({
            let socket = socket.clone();
            move || request_main_diagnostics(&socket)
        });
        let Launch::Status(reply) = next_launch(&mut launches) else { panic!("a status request") };
        reply.send(crate::diagnostics::MainDiagnostics { main_pid: 7, ..Default::default() }).unwrap();
        assert_eq!(request.join().unwrap().map(|info| info.main_pid), Some(7));
        shutdown().unwrap();
    }

    #[test]
    fn the_loser_of_two_cold_starts_forwards_to_the_winner() {
        let fixture = TestListener::new();
        let args = vec!["rscode".to_owned(), "second.txt".to_owned()];
        assert!(!send_to_running_instance(&fixture.socket, &[], &fixture.dir).unwrap());
        assert!(!send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let mut launches = listen_or_forward(&fixture.socket, &[], &fixture.dir).unwrap().expect("the first start owns the socket");
        // A separate process sees only the OS bind conflict, not our process-local registration.
        let winner = ACTIVE_LISTENER.lock().unwrap().take().unwrap();
        let loser = listen_or_forward(&fixture.socket, &args, &fixture.dir);
        *ACTIVE_LISTENER.lock().unwrap() = Some(winner);
        assert!(loser.unwrap().is_none());
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("an open launch") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));
        assert!(launches.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_initial_probe_and_bind_wait_for_the_same_bounded_claim() {
        let fixture = TestListener::new();
        let socket = &fixture.socket;
        // Model the interval between a competing bind publishing the pathname and listen succeeding.
        let claim = lock_socket_directory(socket, Instant::now() + IPC_IO_TIMEOUT).unwrap();
        drop(Listener::bind(socket).unwrap());
        let deadline = || Instant::now() + Duration::from_millis(50);
        assert_eq!(send_until(socket, &[], &fixture.dir, deadline()).unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(socket.exists(), "a refused probe may not unlink a socket while another instance owns the claim");
        assert_eq!(bind_listener(socket, deadline()).unwrap_err().kind(), ErrorKind::TimedOut);
        drop(claim);
        assert!(!send_to_running_instance(socket, &[], &fixture.dir).unwrap());
        assert!(!socket.exists(), "a crashed listener is still recoverable");
    }

    #[cfg(unix)]
    #[test]
    fn a_delayed_initial_refusal_forwards_to_the_replacement_listener() {
        let fixture = TestListener::new();
        let socket = &fixture.socket;
        drop(Listener::bind(socket).unwrap());
        // Pause the first launch after its initial refusal. A second launch recovers the crashed
        // listener and publishes its own at the exact same pathname before the first can recheck.
        let deadline = Instant::now() + IPC_IO_TIMEOUT;
        assert_eq!(connect_until(socket, deadline).unwrap_err().kind(), ErrorKind::ConnectionRefused);
        assert!(!send_to_running_instance(socket, &[], &fixture.dir).unwrap());
        let mut winner = listen_or_forward(socket, &[], &fixture.dir).unwrap().expect("the second launch recovered the endpoint");
        let args = vec!["rscode".to_owned(), "delayed.txt".to_owned()];
        let stream = recheck_refused_socket(socket, deadline).unwrap().expect("the first launch must keep the new listener");
        forward_until(stream, socket, &args, &fixture.dir, deadline).unwrap();
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut winner) else { panic!("an open launch") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));
        assert_eq!(Listener::bind(socket).unwrap_err().kind(), ErrorKind::AddrInUse);
        assert!(winner.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_probe_never_unlinks_a_symlink_to_another_socket() {
        let fixture = TestListener::new();
        let other = fixture.dir.join("other.sock");
        drop(Listener::bind(&other).unwrap());
        std::os::unix::fs::symlink(&other, &fixture.socket).unwrap();
        assert!(send_to_running_instance(&fixture.socket, &[], &fixture.dir).is_err());
        assert!(fixture.socket.is_symlink());
        assert!(other.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_accept_queue_bounds_both_forwarding_and_the_shutdown_wake() {
        use std::os::fd::AsRawFd;

        let fixture = TestListener::new();
        let listener = Listener::bind(&fixture.socket).unwrap();
        // SAFETY: the live listener owns this descriptor. Linux admits one pending connection at backlog zero.
        let listening = unsafe { libc::listen(listener.as_raw_fd(), 0) };
        assert_eq!(listening, 0);
        let _queued = connect_until(&fixture.socket, Instant::now() + IPC_IO_TIMEOUT).unwrap();
        let (stop, _requests) = mpsc::channel();
        *ACTIVE_LISTENER.lock().unwrap() = Some(ActiveListener { socket: fixture.socket.clone(), stop });
        let socket = fixture.socket.clone();
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let budget = Duration::from_millis(100);
            let forward = send_until(&socket, &[], Path::new("/"), Instant::now() + budget);
            let wake = shutdown_with_timeout(budget);
            done.send((forward, wake)).unwrap();
        });
        let result = completed.recv_timeout(Duration::from_secs(2));
        drop(listener); // Also unblock the worker if a regression made connect wait forever.
        worker.join().unwrap();
        let _ = ACTIVE_LISTENER.lock().unwrap().take();
        let (forward, wake) = result.expect("the full accept queue must respect both deadlines");
        assert_eq!(forward.unwrap_err().kind(), ErrorKind::TimedOut);
        assert_eq!(wake.unwrap_err().kind(), ErrorKind::TimedOut);
    }

    /// windows.ts `isHiddenWindowMode`: `--hidden-window` only counts while running extension tests.
    #[test]
    fn hidden_window_mode_needs_extension_tests() {
        assert!(!is_hidden_window_mode(false, false));
        assert!(!is_hidden_window_mode(true, false));
        assert!(!is_hidden_window_mode(false, true));
        assert!(is_hidden_window_mode(true, true));
    }

    /// launchMainService.ts `start`: a second instance's launch activates the app on macOS, unless the instance runs in
    /// hidden-window mode.
    #[test]
    fn a_second_launch_activates_the_app_on_macos_unless_hidden() {
        let calls = std::cell::Cell::new(0);
        activate_on_launch(true, false, || calls.set(calls.get() + 1));
        assert_eq!(calls.get(), 1);
        for (macos, hidden) in [(true, true), (false, false), (false, true)] {
            let calls = std::cell::Cell::new(0);
            activate_on_launch(macos, hidden, || calls.set(calls.get() + 1));
            assert_eq!(calls.get(), 0, "macos={macos} hidden={hidden}");
        }
    }

    #[test]
    fn shutdown_does_not_wait_for_a_client_holding_a_partial_line() {
        let fixture = TestListener::new();
        let _launches = listen(&fixture.socket).unwrap();
        let mut stalled = Stream::connect(&fixture.socket).unwrap();
        stalled.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        stalled.write_all(b"{\"args\":[\"partial\"").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let started = Instant::now();
        assert_eq!(shutdown().unwrap().as_ref(), Some(&fixture.socket));
        assert!(started.elapsed() < Duration::from_secs(1), "shutdown waited {:?} on a stalled client", started.elapsed());
        let mut byte = [0u8; 1];
        match stalled.read(&mut byte) {
            Ok(0) => {}
            // A socket closed before it read the partial line may report a reset instead of EOF.
            Err(error) if matches!(error.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {}
            result => panic!("shutdown must close client workers before returning, got {result:?}"),
        }
        drop(stalled);
        assert_released(&fixture.socket);
    }

    pub(crate) fn stalled_diagnostics_writer(socket: &Path, launches: &mut UnboundedReceiver<Launch>) -> Stream {
        use crate::diagnostics::{MainDiagnostics, WindowDiagnostics};
        let mut stalled = Stream::connect(socket).unwrap();
        stalled.set_read_timeout(Some(IPC_IO_TIMEOUT)).unwrap();
        stalled.write_all(b"{\"status\":true}\n").unwrap();
        let Launch::Status(reply) = next_launch(launches) else { panic!("a diagnostics request") };
        // Fill more than a Unix socket or Win32 pipe buffer. Reading one byte proves the write has begun.
        let window = WindowDiagnostics { title: "x".repeat(2 * 1024 * 1024), ..Default::default() };
        reply.send(MainDiagnostics { windows: vec![window], ..Default::default() }).unwrap();
        let mut byte = [0];
        stalled.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"{");
        stalled
    }

    #[test]
    fn shutdown_releases_a_diagnostics_writer_when_the_client_stops_reading() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let stalled = stalled_diagnostics_writer(&fixture.socket, &mut launches);
        let (done, released) = mpsc::channel();
        let stopping = std::thread::spawn(move || done.send(shutdown()).unwrap());
        let result = released.recv_timeout(IPC_IO_TIMEOUT + Duration::from_secs(2));
        drop(stalled);
        assert_eq!(result.expect("shutdown must finish while the client is still open").unwrap().as_ref(), Some(&fixture.socket));
        stopping.join().unwrap();
        assert_released(&fixture.socket);
    }

    #[test]
    fn a_shutdown_timeout_keeps_the_old_listener_registered_until_release() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let stalled = stalled_diagnostics_writer(&fixture.socket, &mut launches);
        // Expire before the wake can connect. A real launch may be the first client to wake accept.
        assert_eq!(shutdown_with_timeout(Duration::ZERO).unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(matches!(listen(&fixture.socket), Err(error) if error.kind() == ErrorKind::AddrInUse));
        drop(stalled);
        let args = vec!["rscode".to_owned(), "first-after-timeout.txt".to_owned()];
        assert!(send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let Launch::Open { args: sent, .. } = next_launch(&mut launches) else { panic!("an open launch") };
        assert_eq!(sent, args);
        assert_eq!(shutdown().unwrap().as_ref(), Some(&fixture.socket));
        assert_released(&fixture.socket);
    }

    #[cfg(unix)]
    #[test]
    fn the_unix_socket_stays_bound_while_shutdown_drains_a_writer() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let stalled = stalled_diagnostics_writer(&fixture.socket, &mut launches);
        // A second worker waiting for the UI closes as soon as the accept loop enters the drain.
        let mut waiting = Stream::connect(&fixture.socket).unwrap();
        waiting.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        waiting.write_all(b"{\"status\":true}\n").unwrap();
        let Launch::Status(_reply) = next_launch(&mut launches) else { panic!("a pending status request") };
        let stopping = std::thread::spawn(shutdown);
        assert_eq!(waiting.read(&mut [0]).unwrap(), 0);
        assert!(!stopping.is_finished(), "the first client still holds the writer");
        let reconnect = connect_until(&fixture.socket, Instant::now() + IPC_IO_TIMEOUT).expect("the draining socket must still accept connections");
        assert_eq!(Listener::bind(&fixture.socket).unwrap_err().kind(), ErrorKind::AddrInUse);
        drop(stalled);
        assert_eq!(stopping.join().unwrap().unwrap().as_ref(), Some(&fixture.socket));
        drop(reconnect);
        assert_released(&fixture.socket);
    }

    #[test]
    fn ordinary_launch_succeeds_while_sixteen_diagnostics_requests_are_pending() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let requests: Vec<_> = (0..MAX_PENDING_STATUS_CLIENTS)
            .map(|_| {
                let socket = fixture.socket.clone();
                std::thread::spawn(move || request_main_diagnostics(&socket))
            })
            .collect();
        let mut pending_replies = Vec::with_capacity(MAX_PENDING_STATUS_CLIENTS);
        for _ in 0..MAX_PENDING_STATUS_CLIENTS {
            let Launch::Status(reply) = next_launch(&mut launches) else { panic!("expected pending status request") };
            pending_replies.push(reply);
        }

        let args = vec!["rscode".to_owned(), "after-status".to_owned()];
        assert!(send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("expected open launch") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));

        for reply in pending_replies {
            reply.send(crate::diagnostics::MainDiagnostics { main_pid: 42, ..Default::default() }).unwrap();
        }
        for request in requests {
            assert_eq!(request.join().unwrap().map(|info| info.main_pid), Some(42));
        }
    }

    fn hold_reader_slots(socket: &Path) -> Vec<Stream> {
        (0..MAX_ACTIVE_CLIENTS)
            .map(|_| {
                let mut stream = Stream::connect(socket).unwrap();
                stream.write_all(b"{\"args\":[\"hold\"").unwrap();
                stream
            })
            .collect()
    }

    #[test]
    fn exhausted_busy_retries_cannot_start_a_second_instance() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let _held = hold_reader_slots(&fixture.socket);
        let exhausted = send_until(&fixture.socket, &[], &fixture.dir, Instant::now() + Duration::from_millis(150));
        assert_eq!(exhausted.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(launches.try_recv().is_err());
    }

    #[test]
    fn saturated_reader_slots_reply_busy_and_client_retries_until_queued() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let mut held = hold_reader_slots(&fixture.socket);

        let args = vec!["rscode".to_owned(), "retried".to_owned()];
        let launch_socket = fixture.socket.clone();
        let launch_args = args.clone();
        let launch_dir = fixture.dir.clone();
        let launcher = std::thread::spawn(move || send_to_running_instance(&launch_socket, &launch_args, &launch_dir));

        std::thread::sleep(Duration::from_millis(100));
        assert!(!launcher.is_finished(), "the client should still be retrying");
        held.pop();

        assert!(launcher.join().unwrap().unwrap(), "client should retry on busy until a slot opens");
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("expected retried open launch") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));
    }

    #[test]
    fn a_launch_over_one_mib_reaches_the_running_instance() {
        let fixture = TestListener::new();
        let mut launches = listen(&fixture.socket).unwrap();
        let item = "p".repeat(100);
        let mut args = Vec::with_capacity(12_001);
        args.push("rscode".to_owned());
        args.extend((0..12_000).map(|_| item.clone()));
        assert!(send_to_running_instance(&fixture.socket, &args, &fixture.dir).unwrap());
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("expected large open launch") };
        assert_eq!((sent, cwd), (args, fixture.dir.clone()));
    }

    #[test]
    fn an_oversized_launch_is_rejected_without_falling_back_to_a_second_instance() {
        let fixture = TestListener::new();
        let mut launches = listen_with_max_line_bytes(&fixture.socket, 1024, Instant::now() + IPC_IO_TIMEOUT).unwrap();
        let oversized = vec!["rscode".to_owned(), "a".repeat(128 * 1024)];
        assert!(send_to_running_instance(&fixture.socket, &oversized, &fixture.dir).is_err());

        let small = vec!["rscode".to_owned(), "after-too-large".to_owned()];
        assert!(send_to_running_instance(&fixture.socket, &small, &fixture.dir).unwrap());
        let Launch::Open { args: sent, cwd, .. } = next_launch(&mut launches) else { panic!("expected follow-up open launch") };
        assert_eq!((sent, cwd), (small, fixture.dir.clone()));
    }

    /// diagnosticsMainService.ts `getMainDiagnostics`: each window with its title and folders.
    #[gpui::test]
    fn the_main_diagnostics_list_each_window_with_its_folders(cx: &mut gpui::TestAppContext) {
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let theme = crate::theme::load_theme(&[exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
        let folder = std::env::temp_dir().join(format!("rscode-launch-diagnostics-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let workspace = config::workspace::Workspace::folder(folder.clone());
        let (workbench, cx) = cx.add_window_view(|_, cx| crate::workbench::Workbench::new(theme, app_root.clone(), Some(workspace), crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx));
        let title = workbench.read_with(cx, |workbench, _| workbench.window_title());
        let windows: Vec<_> = cx.cx.update(main_diagnostics).windows.into_iter().map(|window| (window.pid, window.title, window.folders)).collect();
        assert_eq!(windows, [(std::process::id(), title, vec![crate::diagnostics::DiagnosticsFolder::Local(folder.clone())])]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
