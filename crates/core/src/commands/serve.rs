use std::io;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

// Paths the SIGINT/SIGTERM/SIGHUP cleanup handler unlinks. Written once
// during daemon startup as leaked CStrings (the handler cannot borrow the
// stack) and read via atomic loads — signal-safe and free of `static mut`
// (bd-mcp-serve-parity-batch-nh8w).
#[cfg(unix)]
static CLEANUP_SOCKET: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(unix)]
static CLEANUP_PID: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());

use crate::cli::ServeCmd;
use crate::context::CommandContext;
use crate::error::HashlineError;
#[cfg(unix)]
use crate::mcp;

/// Default Unix socket path under ~/.hashline/
pub fn default_daemon_socket() -> PathBuf {
    let home = crate::config::hashline_home_dir().unwrap_or_else(std::env::temp_dir);
    home.join(".hashline").join("daemon.sock")
}

/// The session export may use a resolved path even when HOME has a symlinked
/// ancestor (for example /var on macOS). Neither spelling is a custom socket.
#[cfg(unix)]
pub fn is_default_socket(path: &Path) -> bool {
    path == default_daemon_socket()
        || crate::config::hashline_home_dir()
            .and_then(|home| home.canonicalize().ok())
            .is_some_and(|home| path == home.join(".hashline/daemon.sock"))
}

/// Check from the root down and use the resolved path for all subsequent IPC.
/// A private leaf alone does not prevent replacement by a writable ancestor.
#[cfg(unix)]
fn trusted_home() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let home = crate::config::hashline_home_dir().filter(|p| p.is_absolute())?;
    if !std::fs::symlink_metadata(&home).ok()?.is_dir() {
        return None;
    }
    let home = home.canonicalize().ok()?;
    let uid = rustix::process::geteuid().as_raw();
    let root = std::fs::metadata("/").ok()?.uid();
    let mut private = false;
    for path in home.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let owner = meta.uid();
        if !meta.is_dir() || (owner != uid && owner != 0 && owner != root) {
            return None;
        }
        // Sticky parents protect the next owned entry. Group write below
        // an owner-only directory cannot be reached by a different user.
        let mode = meta.mode();
        if mode & 0o1000 == 0 && (mode & 0o002 != 0 || (!private && mode & 0o020 != 0)) {
            return None;
        }
        private |= owner == uid && mode & 0o077 == 0;
    }
    Some(home)
}

/// Automatic discovery must not trust a shared temp directory or a socket
/// another user can substitute. One directory must block traversal even
/// during the interval between bind and chmod, including under umask 000.
#[cfg(unix)]
pub fn private_daemon_socket() -> Option<PathBuf> {
    private_socket_in(&trusted_home()?)
}

#[cfg(unix)]
fn private_socket_in(home: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let dir = home.join(".hashline");
    let uid = rustix::process::geteuid().as_raw();
    let trusted = |path: &Path| {
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0).then_some(meta.mode())
    };
    let home_mode = trusted(home)?;
    let dir_mode = trusted(&dir)?;
    if home_mode & 0o077 != 0 && dir_mode & 0o077 != 0 {
        return None;
    }
    let socket = dir.join("daemon.sock");
    match std::fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => Some(socket),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(socket),
        _ => None,
    }
}

/// Never change permissions on an existing directory or follow a pre-existing
/// lock or PID link. The session can still register a lease without a daemon.
#[cfg(unix)]
pub(crate) fn prepare_daemon_socket() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let home = trusted_home()?;
    let dir = home.join(".hashline");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return None,
        _ => {}
    }
    let socket = private_socket_in(&home)?;
    let uid = rustix::process::geteuid().as_raw();
    for path in [socket.with_extension("sock.lock"), dir.join("daemon.pid")] {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && m.nlink() == 1 && m.uid() == uid => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(socket)
}

/// An older daemon can accept tools/call but silently ignore strict or lock.
/// Negotiate on the same connection before sending any file paths or edits.
#[cfg(unix)]
pub fn verify_local_daemon(mut stream: &std::os::unix::net::UnixStream) -> io::Result<()> {
    use std::io::{BufRead, Read};

    let timeout = Some(std::time::Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let request = serde_json::json!({
        "jsonrpc": "2.0", "method": "initialize", "id": 0,
        "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "hashline", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    io::BufReader::new(stream.take(64 * 1024)).read_line(&mut line)?;
    let reply: serde_json::Value = serde_json::from_str(&line)?;
    let result = &reply["result"];
    if reply["id"] != 0
        || result["serverInfo"]["name"] != "hashline"
        || result["serverInfo"]["version"] != env!("CARGO_PKG_VERSION")
        || !result["capabilities"]["experimental"]["hashline.local"].is_object()
    {
        return Err(io::Error::other("incompatible default daemon"));
    }
    Ok(())
}

/// Remove `path` only when it is actually a socket — i.e. a stale daemon
/// socket left by a killed process. A regular file or symlink squatting on
/// the socket path is NOT ours to delete (bd-mcp-serve-parity-batch-nh8w;
/// the old `exists() → remove_file` would unlink any file there).
#[cfg(unix)]
fn remove_stale_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    let is_socket = std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false);
    if is_socket {
        let _ = std::fs::remove_file(path);
    }
}

/// Write the daemon PID to `path` — best-effort (a failure warns but does
/// not stop the daemon). Called in EVERY serve mode, not just `--detach`:
/// the pid file is how operators find and signal the running daemon, and
/// the signal handler removes it again on shutdown
/// (bd-mcp-serve-parity-batch-nh8w).
#[cfg(unix)]
fn write_pid_file(path: Option<&PathBuf>) {
    let Some(pid_path) = path else { return };
    if let Err(e) = std::fs::write(pid_path, std::process::id().to_string()) {
        eprintln!(
            "warning: failed to write PID file {}: {e}",
            pid_path.display()
        );
    }
}

/// Run the daemon: listen on the Unix socket, accepting connections and
/// serving JSON-RPC requests.
#[cfg(unix)]
pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: ServeCmd,
) -> Result<(), HashlineError> {
    run_unix(ctx, cmd)
}

#[cfg(not(unix))]
pub fn run<W: std::io::Write, E: std::io::Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: ServeCmd,
) -> Result<(), HashlineError> {
    let _ = (ctx, cmd);
    Err(HashlineError::Io(io::Error::new(
        io::ErrorKind::Unsupported,
        "Unix socket daemon is only supported on Unix platforms",
    )))
}

/// Unix-socket daemon implementation. Non-Unix targets use the stub above
/// and never reach filesystem operations.
#[cfg(unix)]
fn run_unix<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: ServeCmd,
) -> Result<(), HashlineError> {
    let (socket_path, default_pid) = match cmd.socket {
        Some(path) if !is_default_socket(&path) => {
            (path, default_daemon_socket().with_extension("pid"))
        }
        _ => {
            let socket = prepare_daemon_socket().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "default daemon requires a private, user-owned ~/.hashline directory",
                )
            })?;
            let pid = socket.with_extension("pid");
            (socket, pid)
        }
    };
    let detach = cmd.detach;
    let pid_file = cmd.pid_file.or(Some(default_pid));

    // Ensure ~/.hashline/ exists
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            HashlineError::Io(io::Error::other(format!(
                "failed to create daemon directory: {e}"
            )))
        })?;
    }
    if let Some(ref pid_file_path) = pid_file {
        if let Some(parent) = pid_file_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
    }

    // Lock the socket file to prevent multiple daemon instances
    let lock_file_path = socket_path.with_extension("sock.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&lock_file_path)
        .map_err(|e| {
            HashlineError::Io(io::Error::other(format!("failed to open lock file: {e}")))
        })?;

    // Try to acquire an exclusive lock (non-blocking)
    use std::os::unix::io::AsRawFd;
    let fd = lock_file.as_raw_fd();
    let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(HashlineError::Io(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "daemon is already running (lock held at {})",
                    lock_file_path.display()
                ),
            )));
        }
        return Err(HashlineError::Io(err));
    }

    // Clean up a stale socket file if one exists — only when it is
    // actually a socket; never unlink an unrelated file at that path.
    remove_stale_socket(&socket_path);

    // --detach: fork to background (Unix only)
    if detach {
        {
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return Err(HashlineError::Io(io::Error::other("fork failed")));
            }
            if pid > 0 {
                // Parent process exits
                if let Some(ref pid_file_path) = pid_file {
                    if let Err(e) = std::fs::write(pid_file_path, pid.to_string()) {
                        eprintln!("warning: failed to write PID file: {e}");
                    }
                }
                std::process::exit(0);
            }
            // Child continues
            // Create a new session (detach from terminal)
            unsafe {
                libc::setsid();
            }
        }
    }

    // Remove a stale socket file again after potential fork.
    remove_stale_socket(&socket_path);

    // Install signal handlers so SIGINT/SIGTERM/SIGHUP clean up the
    // lock + pid + socket files. Without this, an aborted daemon
    // leaves stale artifacts in `~/.hashline/` that block the next
    // start ("daemon is already running" / "address in use" errors).
    #[allow(clippy::missing_transmute_annotations)]
    extern "C" fn cleanup_signal(_sig: libc::c_int) {
        // We are in a signal handler: only async-signal-safe operations.
        // `_exit` is safe and prevents destructors; the lock file is
        // released by the kernel when the process exits, so we only
        // need to remove the explicit pid and socket files.
        unsafe {
            let sock = CLEANUP_SOCKET.load(Ordering::Relaxed);
            if !sock.is_null() {
                libc::unlink(sock);
            }
            let pid = CLEANUP_PID.load(Ordering::Relaxed);
            if !pid.is_null() {
                libc::unlink(pid);
            }
            libc::_exit(0);
        }
    }
    // Stash the paths the handler will use. We use leaked CStrings
    // because the signal handler may fire at any time and cannot
    // borrow from the stack.
    let sock_c =
        std::ffi::CString::new(socket_path.to_string_lossy().as_bytes()).unwrap_or_default();
    let pid_c = pid_file
        .as_ref()
        .and_then(|p| std::ffi::CString::new(p.to_string_lossy().as_bytes()).ok());
    CLEANUP_SOCKET.store(sock_c.into_raw(), Ordering::Relaxed);
    CLEANUP_PID.store(
        pid_c.map_or(std::ptr::null_mut(), |c| c.into_raw()),
        Ordering::Relaxed,
    );
    unsafe {
        libc::signal(
            libc::SIGINT,
            cleanup_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            cleanup_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            cleanup_signal as *const () as libc::sighandler_t,
        );
    }

    // Thread pool for handling connections (simple: spawn a thread per connection)
    // We use std::thread so there's no async runtime dependency.

    {
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            HashlineError::Io(io::Error::other(format!(
                "failed to bind socket at {}: {e}",
                socket_path.display()
            )))
        })?;

        // Set permissions so only the owner can connect
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

        writeln!(
            ctx.stderr(),
            "hashline daemon listening on {}",
            socket_path.display()
        )?;
        // Record the PID in every serve mode (not just --detach).
        write_pid_file(pid_file.as_ref());

        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    std::thread::spawn(|| {
                        if let Err(e) = handle_unix(stream) {
                            eprintln!("unix handler error: {e}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("accept error: {e}");
                }
            }
        }
    }

    Ok(())
}

/// Handle a single Unix socket connection: read JSON-RPC lines,
/// process each, write response back.
///
/// Same three-thread transport as the stdio server (`mcp::run`, issue
/// #133): a reader thread consumes input — so `notifications/cancelled`
/// reaches the cancellation registry while another request is
/// executing — the main thread executes one request at a time, and a
/// writer thread owns the socket and writes responses and progress
/// notifications as they arrive.
#[cfg(unix)]
pub(crate) fn handle_unix(stream: std::os::unix::net::UnixStream) -> io::Result<()> {
    let mut session = mcp::Session::new();
    let (out_tx, writer) = mcp::spawn_writer(stream.try_clone()?);
    let (req_tx, req_rx) = std::sync::mpsc::channel::<mcp::Incoming>();
    // Channel for the server-initiated `roots/list` round-trip (issue
    // #133), same as the stdio server (`mcp::run`).
    let (resp_tx, resp_rx) = std::sync::mpsc::channel::<mcp::ClientResponse>();
    let roots_stale = Arc::new(AtomicBool::new(false));
    session.attach_roots(out_tx.clone(), resp_rx, Arc::clone(&roots_stale));
    let mut reader = io::BufReader::new(stream.try_clone()?);
    let roots_reader = mcp::RootsReader {
        response_tx: resp_tx,
        stale: roots_stale,
    };
    std::thread::spawn(move || mcp::read_requests(&mut reader, req_tx, Some(roots_reader)));

    for incoming in req_rx {
        match incoming {
            mcp::Incoming::ParseError(msg) => {
                let response = mcp::JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id: Some(serde_json::Value::Null),
                    result: None,
                    error: Some(mcp::JsonRpcError {
                        code: -32700,
                        message: msg,
                        data: None,
                    }),
                };
                if out_tx.send(mcp::response_line(&response)).is_err() {
                    break;
                }
            }
            mcp::Incoming::Request(request) => {
                let token = mcp::progress_token_of(&request);
                crate::cancel::begin_request(request.id.as_ref(), token, Some(out_tx.clone()));
                let response = mcp::handle_request(&request, &mut session);
                crate::cancel::end_request();
                if out_tx.send(mcp::response_line(&response)).is_err() {
                    break;
                }
            }
        }
    }

    session.detach_roots();
    drop(out_tx);
    let _ = writer.join();
    Ok(())
}

#[cfg(not(unix))]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::OutputMode;

    #[test]
    fn serve_is_unsupported_without_touching_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("daemon.sock");
        std::fs::write(&socket_path, b"keep me\n").unwrap();
        let pid_file = dir.path().join("missing").join("daemon.pid");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Verbose);
        let result = run(
            &mut ctx,
            ServeCmd {
                socket: Some(socket_path.clone()),
                detach: false,
                pid_file: Some(pid_file.clone()),
            },
        );

        match result {
            Err(HashlineError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
        assert_eq!(std::fs::read(&socket_path).unwrap(), b"keep me\n");
        assert!(!socket_path.with_extension("sock.lock").exists());
        assert!(!dir.path().join("missing").exists());
    }
}
