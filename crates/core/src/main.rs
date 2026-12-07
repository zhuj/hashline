// Binary entrypoint. All implementation lives in the `hashline`
// library crate (this same package). Modules previously declared
// here as `mod foo;` are now `pub mod foo;` in `lib.rs` so both
// the bin and external library consumers can reach them.
//
// Items consumed below come from `hashline::*`.

#[cfg(unix)]
use std::io::BufRead;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use clap::Parser;
use serde_json::Value;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::writer::MakeWriter;

use hashline::cli::{Cli, Commands};
use hashline::context::{CommandContext, json_pretty_for, output_mode_for};
use hashline::error::HashlineError;
use hashline::orchestration::command_name;

fn main() {
    let cli = Cli::parse();
    init_tracing();
    debug!(command = command_name(&cli.command), "parsed CLI arguments");
    info!(command = command_name(&cli.command), "command started");

    // Resolve the daemon tool call up front. `None` means the command
    // uses flags the daemon cannot honor — run it locally rather than
    // silently dropping them (a dropped `--safe` would mean non-atomic
    // writes; a dropped `--json` would corrupt machine-readable output).
    let route = daemon_route(&cli.command);
    let legacy_url = std::env::var_os("HASHLINE_URL").is_some_and(|value| !value.is_empty());
    let no_fallback = hashline::config::env_flag("HASHLINE_NO_FALLBACK");
    #[cfg(unix)]
    if let Some((tool_name, arguments)) = &route {
        if let Some(DaemonSocket { path, explicit }) = select_daemon_socket(
            std::env::var_os("HASHLINE_SOCKET").map(PathBuf::from),
            legacy_url,
            hashline::commands::serve::default_daemon_socket(),
        ) {
            match route_via_socket((tool_name, arguments), &path, &cli.command) {
                Ok(exit_code) => {
                    std::process::exit(exit_code);
                }
                Err(RouteError::Connect(e)) => {
                    // HASHLINE_NO_FALLBACK only makes an explicitly
                    // configured daemon mandatory. An implicit default
                    // that is absent/stale must never change local
                    // behavior or fail the command.
                    if explicit && no_fallback {
                        eprintln!("hashline daemon error: {e}");
                        std::process::exit(1);
                    }
                    // The tool request was never sent. Falling back cannot
                    // double-apply a mutation, even after a failed handshake.
                }
                Err(RouteError::Fatal(e)) => {
                    // The request may already have been executed by the
                    // daemon — falling back could run the mutation twice.
                    eprintln!("hashline daemon error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
    // A legacy URL must never send a request to an implicit daemon, or
    // silently run a routable mutation locally when fallback is forbidden.
    if route.is_some() && legacy_url && no_fallback {
        eprintln!(
            "hashline daemon error: HASHLINE_URL routing is no longer supported (no network access)"
        );
        std::process::exit(1);
    }

    if let Commands::Mcp(cmd) = &cli.command {
        info!("starting MCP server");
        if let Err(error) = hashline::mcp::run(cmd.clone()) {
            error!(%error, "mcp command failed");
            eprintln!("mcp error: {error}");
            std::process::exit(1);
        }
        info!("mcp server exited cleanly");
        return;
    }

    let output_mode = output_mode_for(&cli.command);
    let json_pretty = json_pretty_for(&cli.command);
    // Wrap stdout/stderr in BufWriter so large outputs (e.g. `read --json`
    // on a 200k-line file) don't take one syscall per write — serde_json
    // emits many small writes per record, and a fresh `io::stdout()` handle
    // is not block-buffered when piped.
    let stdout_lock = io::stdout().lock();
    let mut stdout = io::BufWriter::with_capacity(1024 * 1024, stdout_lock);
    let stderr_lock = io::stderr().lock();
    let mut stderr = io::BufWriter::with_capacity(8 * 1024, stderr_lock);

    let exit_code = match run(cli, &mut stdout, &mut stderr) {
        Ok(code) => {
            info!(exit_code = code, "command completed");
            code
        }
        Err(error) => {
            if error.log_as_error() {
                error!(%error, "command failed");
            } else {
                warn!(%error, "command rejected");
            }
            let mut context = CommandContext::new(&mut stdout, &mut stderr, output_mode)
                .with_json_pretty(json_pretty);
            let _ = hashline::output::write_error(&mut context, &error);
            1
        }
    };

    // `process::exit` skips destructors, so the BufWriters above must be
    // explicitly flushed or buffered output is silently dropped. We ignore
    // flush errors — there is no useful action to take if writing to a
    // closed pipe fails at process exit.
    let _ = stdout.flush();
    let _ = stderr.flush();

    std::process::exit(exit_code);
}

fn init_tracing() {
    // An invalid HASHLINE_LOG filter warns and falls back to `info`
    // rather than silently disabling all logging.
    let filter = match tracing_filter() {
        Ok(filter) => filter,
        Err(error) => {
            eprintln!("warning: invalid HASHLINE_LOG filter ({error}); using 'info'");
            match EnvFilter::try_new("info") {
                Ok(filter) => filter,
                Err(_) => return,
            }
        }
    };

    let log_path = match resolve_log_path() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("warning: tracing log path unavailable: {error}");
            return;
        }
    };

    let writer = match SharedFileWriter::new(&log_path) {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!(
                "warning: failed to open hashline log file {}: {error}",
                log_path.display()
            );
            return;
        }
    };

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .compact()
        .try_init();
}

fn tracing_filter() -> Result<EnvFilter, tracing_subscriber::filter::ParseError> {
    // Default to `warn`, not `info`: every invocation writes `info`
    // events (command started/completed, ...) to ~/.hashline/hashline.log.
    // For an agent tool invoked hundreds of times a day that is pure
    // per-invocation disk I/O for logs nobody reads by default.
    // Explicit HASHLINE_LOG still wins; warnings/errors are still logged.
    match std::env::var("HASHLINE_LOG") {
        Ok(value) if !value.trim().is_empty() => EnvFilter::try_new(value),
        Ok(_) | Err(std::env::VarError::NotPresent) => EnvFilter::try_new("warn"),
        Err(std::env::VarError::NotUnicode(_)) => EnvFilter::try_new("warn"),
    }
}

fn resolve_log_path() -> Result<PathBuf, String> {
    match std::env::var("HASHLINE_LOG_PATH") {
        Ok(value) if !value.trim().is_empty() => Ok(PathBuf::from(value)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(default_log_path(hashline_home_dir()?)),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("HASHLINE_LOG_PATH is not valid unicode".into())
        }
    }
}

fn hashline_home_dir() -> Result<PathBuf, String> {
    hashline::config::hashline_home_dir().ok_or_else(|| "home directory not set".into())
}

fn default_log_path(home: PathBuf) -> PathBuf {
    home.join(".hashline").join("hashline.log")
}

/// Default cap on the hashline log file. When the log exceeds this many
/// bytes the writer truncates the file to the most recent half so the
/// process never runs the disk out of space from accumulated log lines.
const DEFAULT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB

fn log_max_bytes_from_env() -> u64 {
    match std::env::var("HASHLINE_LOG_MAX_BYTES") {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_LOG_MAX_BYTES),
        _ => DEFAULT_LOG_MAX_BYTES,
    }
}

#[derive(Clone)]
struct SharedFileWriter {
    file: Arc<Mutex<std::fs::File>>,
    path: PathBuf,
    bytes_written: Arc<std::sync::atomic::AtomicU64>,
    max_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl SharedFileWriter {
    fn new(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            if parent.ends_with(".hashline") {
                // Logging is usually the first creator of the daemon's directory.
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.recursive(true).create(parent)?;
        }

        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let initial_size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
            path: path.to_path_buf(),
            bytes_written: Arc::new(std::sync::atomic::AtomicU64::new(initial_size)),
            max_bytes: Arc::new(std::sync::atomic::AtomicU64::new(log_max_bytes_from_env())),
        })
    }

    /// Truncate the log to retain the most recent `keep` bytes.
    ///
    /// Reads the trailing `keep` bytes (rounded to the next newline so we
    /// never slice a UTF-8 multi-byte sequence) from the current file
    /// and writes the retained tail back via `std::fs::write`. The caller
    /// is responsible for holding the writer mutex.
    fn rotate_locked(&self, _file: &mut std::fs::File, keep: u64, path: &Path) -> io::Result<()> {
        use std::io::Read;
        let len = std::fs::metadata(path)?.len();
        if len <= keep {
            return Ok(());
        }
        let skip = len - keep;
        // Open a dedicated read handle (not the mutex-guarded one) so we
        // never hit EBADF from racing with the MutexGuard's file handle.
        let mut read_file = std::fs::File::open(path)?;
        use std::io::Seek;
        read_file.seek(std::io::SeekFrom::Start(skip))?;
        let mut tail = Vec::with_capacity(keep as usize);
        read_file.read_to_end(&mut tail)?;
        // Find the first newline so we start on a complete log line.
        let start = tail
            .iter()
            .position(|b| *b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let tail = tail.split_off(start);
        // Overwrite the file via a fresh write-only handle. This avoids
        // any interaction with the MutexGuard's append-mode handle.
        std::fs::write(path, &tail)?;
        self.bytes_written
            .store(0, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

impl Write for SharedFileGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.guard.write(buf)?;
        let new_total = self
            .writer
            .bytes_written
            .fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed)
            + written as u64;
        let cap = self
            .writer
            .max_bytes
            .load(std::sync::atomic::Ordering::Relaxed);
        if cap > 0 && new_total > cap {
            let keep = cap / 2;
            if self
                .writer
                .rotate_locked(&mut self.guard, keep, &self.writer.path)
                .is_err()
            {
                // best-effort
            }
            if let Ok(new_file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.writer.path)
            {
                let _ = std::mem::replace(&mut *self.guard, new_file);
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.guard.flush()
    }
}

struct SharedFileGuard<'a> {
    guard: MutexGuard<'a, std::fs::File>,
    writer: &'a SharedFileWriter,
}

impl<'a> MakeWriter<'a> for SharedFileWriter {
    type Writer = SharedFileGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        SharedFileGuard {
            guard: self
                .file
                .lock()
                .expect("hashline tracing file lock poisoned"),
            writer: self,
        }
    }
}

fn run<W: Write, E: Write>(cli: Cli, stdout: &mut W, stderr: &mut E) -> Result<i32, HashlineError> {
    hashline::orchestration::run_command(cli.command, stdout, stderr).map(|(code, _)| code)
}

/// A hook's shared daemon may have started in a different workspace. Never
/// let discovery reinterpret a caller-relative path, a lossy filename or
/// CLI input syntax as literal MCP arguments, even via a session export.
#[cfg(unix)]
fn can_auto_route(command: &Commands) -> bool {
    let portable = |path: &Path| path.is_absolute() && path.to_str().is_some();
    match command {
        Commands::Read(cmd) => portable(&cmd.file),
        Commands::FindBlock(cmd) => portable(&cmd.file),
        Commands::Remove(cmd) => portable(&cmd.file),
        Commands::Rename(cmd) => portable(&cmd.src) && portable(&cmd.dst),
        Commands::Write(cmd) => portable(&cmd.file) && cmd.content != "-",
        Commands::Patch(cmd) => {
            portable(&cmd.file)
                && cmd.patch != "-"
                && !cmd.patch.starts_with('@')
                // MCP patch rejects file operations (REM/MV); the CLI supports them.
                && hashline::parser::parse_patch(&cmd.patch).2.is_none()
        }
        _ => false,
    }
}

/// Map a CLI command to the MCP tool name and arguments the daemon
/// expects, or `None` when the command uses flags the daemon cannot
/// honor (in which case the caller runs it locally — never silently
/// drop a flag like `--safe`, which would mean non-atomic writes).
///
/// The MCP tool surface is narrower than the CLI: `patch`/`write` have
/// no `--safe`/`--verbose` (`--safe` would mean non-atomic writes and
/// `--verbose` has no daemon equivalent), `find_block` has no
/// `--verbose`/`--pretty`, `remove`/`rename` are exposed as
/// `remove_file`/`rename_file`, and `rename --force` has no daemon
/// equivalent (the tool always refuses to overwrite). `--json`,
/// `--dry-run`, `--force` (write), and `--emit-anchors` do map onto
/// tool arguments.
fn daemon_route(command: &Commands) -> Option<(&'static str, Value)> {
    match command {
        Commands::Read(cmd) => {
            // Ranged reads have no daemon equivalent yet (the MCP `read`
            // tool takes no range params) — run locally rather than
            // silently dropping `--range`/`--offset`/`--limit`.
            if cmd.range.is_some() || cmd.offset.is_some() || cmd.limit.is_some() {
                return None;
            }
            Some((
                "read",
                serde_json::json!({
                    "file": cmd.file.to_string_lossy(),
                    "json": cmd.json,
                }),
            ))
        }
        Commands::Patch(cmd) => {
            if cmd.safe || cmd.verbose {
                return None;
            }
            // Structured JSON input has no daemon equivalent yet: the
            // daemon route builds a text `patch` argument, so a JSON
            // document would be parsed as DSL and rejected. Run locally
            // instead (same precedent as ranged reads).
            if cmd.input_format == hashline::cli::InputFormat::Json {
                return None;
            }
            Some((
                "patch",
                serde_json::json!({
                    "file": cmd.file.to_string_lossy(),
                    "patch": cmd.patch.as_str(),
                    "dry_run": cmd.dry_run,
                    "json": cmd.json,
                    // The MCP tool calls this `return_updated_anchors`;
                    // the CLI flag/env var is `emit_anchors`.
                    "return_updated_anchors": cmd.emit_anchors || hashline::commands::patch::emit_anchors_from_env(),
                    "strict": cmd.strict || hashline::commands::patch::strict_from_env(),
                    // Forwarded so a --lock patch routed to the daemon is
                    // still serialized by the daemon while it applies.
                    "lock": cmd.lock || hashline::config::env_flag("HASHLINE_LOCK"),
                }),
            ))
        }
        Commands::Write(cmd) => {
            if cmd.safe || cmd.verbose {
                return None;
            }
            Some((
                "write",
                serde_json::json!({
                    "file": cmd.file.to_string_lossy(),
                    "content": cmd.content.as_str(),
                    "force": cmd.force,
                    "json": cmd.json,
                }),
            ))
        }
        Commands::FindBlock(cmd) => {
            if cmd.verbose || cmd.pretty {
                return None;
            }
            Some((
                "find_block",
                serde_json::json!({
                    "file": cmd.file.to_string_lossy(),
                    "anchor": cmd.anchor.as_str(),
                    "json": cmd.json,
                }),
            ))
        }
        Commands::Remove(cmd) => {
            if cmd.verbose {
                return None;
            }
            Some((
                "remove_file",
                serde_json::json!({
                    "file": cmd.file.to_string_lossy(),
                    "json": cmd.json,
                }),
            ))
        }
        Commands::Rename(cmd) => {
            if cmd.verbose || cmd.force {
                return None;
            }
            Some((
                "rename_file",
                serde_json::json!({
                    "src": cmd.src.to_string_lossy(),
                    "dst": cmd.dst.to_string_lossy(),
                    "json": cmd.json,
                }),
            ))
        }
        Commands::Search(_)
        | Commands::Verify(_)
        | Commands::Guide(_)
        | Commands::Serve(_)
        | Commands::Mcp(_)
        | Commands::Session(_)
        | Commands::AgentInstructions(_)
        | Commands::Hook(_) => None,
    }
}

/// Why a daemon-routed command failed.
///
/// `Connect` means no tool call reached the daemon, so falling back
/// to local execution cannot double-apply a mutation. `Fatal` means the
/// request may already have been executed (or the daemon answered with
/// an error) — falling back could run the mutation twice, so the caller
/// must surface the error instead.
#[cfg(unix)]
enum RouteError {
    Connect(String),
    Fatal(String),
}

/// IO timeout for Unix-socket daemon routing. Without it a wedged daemon
/// hangs every CLI invocation indefinitely.
#[cfg(unix)]
const DAEMON_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct DaemonSocket {
    path: PathBuf,
    explicit: bool,
}

/// SessionStart hooks cannot export env vars into later CLI processes.
/// Discover their socket only when no endpoint was explicitly configured.
#[cfg(unix)]
fn select_daemon_socket(
    socket_env: Option<PathBuf>,
    legacy_url: bool,
    default_socket: PathBuf,
) -> Option<DaemonSocket> {
    if let Some(path) = socket_env {
        return Some(DaemonSocket {
            path,
            explicit: true,
        });
    }
    (!legacy_url && default_socket.exists()).then_some(DaemonSocket {
        path: default_socket,
        explicit: false,
    })
}

/// Heuristic for daemon text that reports failure without the MCP
/// `isError` flag. Tool handlers prefix errors with `Error:` but at
/// least one path emits `Error writing file: ...` — and older/foreign
/// daemons may not set `isError` at all. Command success output always
/// starts with `OK `, `[`, `{`, or `Dry-run`, so an `Error` prefix is a
/// reliable failure signal.
#[cfg(any(unix, test))]
fn daemon_text_is_error(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Error:") || t.starts_with("Error ")
}

/// Emit a daemon tool result and return the exit code the CLI should use.
///
/// The daemon answers with the MCP `CallToolResult` shape. A tool failure
/// is flagged with the MCP `isError` field *or* an `Error`-prefixed text
/// payload: its text belongs on stderr and the command must fail.
/// Without this, a routed command reports exit 0 for every error and
/// writes the error text into the machine-readable stdout stream, so a
/// caller sees a failed edit as a successful one.
#[cfg(any(unix, test))]
fn emit_daemon_result(result: &Value) -> i32 {
    let mut is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut text = String::new();
    if let Some(items) = result.get("content").and_then(|c| c.as_array()) {
        for item in items {
            if let Some(chunk) = item.get("text").and_then(|v| v.as_str()) {
                text.push_str(chunk);
            }
        }
    }
    is_error = is_error || daemon_text_is_error(&text);

    if is_error {
        if !text.is_empty() {
            eprint!("{text}");
        }
        1
    } else {
        if !text.is_empty() {
            print!("{text}");
        }
        0
    }
}

/// True when `structuredContent` has the legacy daemon envelope shape
/// (`{stdout, stderr, exit_code, data}`) rather than the current MCP
/// shape, where `structuredContent` is the tool handler's own object
/// and the human-readable output lives in `result.content[].text`.
#[cfg(any(unix, test))]
fn is_legacy_daemon_envelope(content: &Value) -> bool {
    content.is_object()
        && ["stdout", "stderr", "exit_code", "data"]
            .iter()
            .any(|key| content.get(key).is_some())
}

/// Emit the `{stdout, stderr, exit_code, data}` (or legacy MCP `content`)
/// envelope a daemon returns inside `structuredContent`, and return the
/// exit code. Failure is detected via `isError` on either the outer
/// result or the structured content itself, or an `Error`-prefixed
/// payload — older daemons may nest `isError` inside
/// `structuredContent`, which a top-level-only check would miss.
#[cfg(any(unix, test))]
fn emit_structured_daemon_content(content: &Value, outer_is_error: bool) -> i32 {
    let mut is_error = outer_is_error
        || content
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

    let stdout_text = content.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    let has_stdout = !stdout_text.is_empty();

    // Collect any fallback text up front so the error heuristic can see it.
    let mut fallback_text = String::new();
    if content.get("data").is_none() && !has_stdout {
        if let Some(content_arr) = content.get("content").and_then(|c| c.as_array()) {
            for item in content_arr {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    fallback_text.push_str(text);
                }
            }
        }
    }
    is_error =
        is_error || daemon_text_is_error(stdout_text) || daemon_text_is_error(&fallback_text);

    if !stdout_text.is_empty() {
        if is_error {
            eprint!("{stdout_text}");
        } else {
            print!("{stdout_text}");
        }
    }
    if let Some(stderr_text) = content.get("stderr").and_then(|v| v.as_str()) {
        if !stderr_text.is_empty() {
            eprint!("{stderr_text}");
        }
    }
    if !has_stdout {
        if let Some(data) = content.get("data") {
            let _ = serde_json::to_writer(std::io::stdout().lock(), data);
            println!();
        } else if !fallback_text.is_empty() {
            // On failure the text is an error message — keep it off the
            // machine-readable stdout stream.
            if is_error {
                eprint!("{fallback_text}");
            } else {
                print!("{fallback_text}");
            }
        }
    }
    let exit_code = content
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    if is_error { 1 } else { exit_code }
}

/// Dispatch a daemon `result` object to the right emitter.
///
/// Two `structuredContent` shapes exist in the wild:
///  - legacy envelope `{stdout, stderr, exit_code, data}` →
///    [`emit_structured_daemon_content`];
///  - current MCP shape, where `structuredContent` is the tool handler's
///    own object and the output text lives in `result.content[].text` →
///    [`emit_daemon_result`]. When neither text nor envelope is present,
///    the structured object itself is printed so the caller is not left
///    with silent empty output.
#[cfg(any(unix, test))]
fn emit_daemon_response(result: Option<&Value>) -> i32 {
    let Some(result) = result else {
        return 0;
    };
    if let Some(sc) = result.get("structuredContent") {
        if is_legacy_daemon_envelope(sc) {
            let outer_is_error = result
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            return emit_structured_daemon_content(sc, outer_is_error);
        }
        let has_text = result
            .get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("text")
                        .and_then(|v| v.as_str())
                        .is_some_and(|t| !t.is_empty())
                })
            });
        if !has_text {
            let is_error = result
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || sc.get("isError").and_then(|v| v.as_bool()).unwrap_or(false)
                || sc.get("success").and_then(|v| v.as_bool()) == Some(false);
            if let Ok(s) = serde_json::to_string(sc) {
                println!("{s}");
            }
            return if is_error { 1 } else { 0 };
        }
    }
    emit_daemon_result(result)
}

/// Route a CLI command through a Unix socket daemon.
#[cfg(unix)]
fn route_via_socket(
    (tool_name, arguments): (&str, &Value),
    path: &Path,
    command: &Commands,
) -> Result<i32, RouteError> {
    use hashline::commands::serve;

    let managed = serve::is_default_socket(path);
    let verified;
    let socket_path = if managed {
        verified = serve::private_daemon_socket()
            .ok_or_else(|| RouteError::Connect("untrusted default daemon path".into()))?;
        if !can_auto_route(command) {
            return Err(RouteError::Connect(
                "default daemon requires absolute paths and literal inputs".into(),
            ));
        }
        verified.as_path()
    } else {
        path
    };
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        RouteError::Connect(format!(
            "cannot connect to daemon at {}: {e}",
            socket_path.display()
        ))
    })?;
    if managed {
        serve::verify_local_daemon(&stream).map_err(|e| RouteError::Connect(e.to_string()))?;
    }
    // Bound every subsequent read/write so a wedged daemon cannot hang
    // the CLI forever.
    stream
        .set_read_timeout(Some(DAEMON_IO_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(DAEMON_IO_TIMEOUT)))
        .map_err(|e| RouteError::Fatal(format!("cannot set daemon timeout: {e}")))?;

    let mut reader = io::BufReader::new(
        stream
            .try_clone()
            .map_err(|e| RouteError::Fatal(format!("clone error: {e}")))?,
    );
    let mut writer = &stream;

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        },
        "id": 1,
    });

    let request_str = serde_json::to_string(&request)
        .map_err(|e| RouteError::Fatal(format!("json error: {e}")))?;

    writer
        .write_all(request_str.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|e| RouteError::Fatal(format!("write error: {e}")))?;

    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .map_err(|e| RouteError::Fatal(format!("read error: {e}")))?;

    let response: Value = serde_json::from_str(&response_line)
        .map_err(|e| RouteError::Fatal(format!("parse response error: {e}")))?;

    if let Some(error) = response.get("error") {
        let msg = error["message"].as_str().unwrap_or("unknown error");
        // The daemon answered — the tool may or may not have run, but a
        // JSON-RPC error means we cannot trust a local retry either way
        // for mutations. Surface it; never fall back.
        return Err(RouteError::Fatal(msg.to_string()));
    }

    Ok(emit_daemon_response(response.get("result")))
}

#[cfg(test)]
mod tests {
    use super::{
        daemon_route, daemon_text_is_error, default_log_path, emit_daemon_response,
        emit_daemon_result, emit_structured_daemon_content, is_legacy_daemon_envelope, run,
        tracing_filter,
    };
    use hashline::cli::{
        Cli, Commands, FindBlockCmd, PatchCmd, ReadCmd, RemoveCmd, RenameCmd, WriteCmd,
    };
    use std::path::PathBuf;

    #[test]
    fn pretty_errors_go_to_stderr_only() {
        let cli = Cli {
            command: Commands::Read(ReadCmd {
                file: PathBuf::from("missing.txt"),
                json: false,
                no_cache: false,

                range: None,

                offset: None,

                limit: None,
            }),
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let result = run(cli, &mut stdout, &mut stderr);
        if let Err(error) = result {
            let mut sink_out = Vec::new();
            let mut sink_err = Vec::new();
            let mut ctx = hashline::context::CommandContext::new(
                &mut sink_out,
                &mut sink_err,
                hashline::context::OutputMode::Verbose,
            );
            hashline::output::write_error(&mut ctx, &error).unwrap();
            stdout = sink_out;
            stderr = sink_err;
        }

        assert!(stdout.is_empty());
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("Error: I/O error:"));
        assert!(
            stderr.contains("Hint: check the file path and permissions, then retry the command")
        );
    }

    #[test]
    fn default_log_path_is_under_hashline_home_dir() {
        let path = default_log_path(PathBuf::from("/tmp/test-home"));
        assert_eq!(path, PathBuf::from("/tmp/test-home/.hashline/hashline.log"));
    }

    #[cfg(unix)]
    #[test]
    fn explicit_endpoints_suppress_implicit_discovery() {
        use super::{DaemonSocket, select_daemon_socket};

        let home = tempfile::tempdir().unwrap();
        let default = home.path().join("daemon.sock");
        let custom = home.path().join("custom.sock");
        assert_eq!(select_daemon_socket(None, false, default.clone()), None);
        let _listener = std::os::unix::net::UnixListener::bind(&default).unwrap();
        assert_eq!(
            select_daemon_socket(None, false, default.clone()),
            Some(DaemonSocket {
                path: default.clone(),
                explicit: false,
            })
        );
        assert_eq!(select_daemon_socket(None, true, default.clone()), None);
        for legacy_url in [false, true] {
            assert_eq!(
                select_daemon_socket(Some(custom.clone()), legacy_url, default.clone()),
                Some(DaemonSocket {
                    path: custom.clone(),
                    explicit: true,
                })
            );
        }
    }

    #[test]
    fn tracing_filter_defaults_to_warn() {
        let filter = tracing_filter().unwrap();
        let rendered = filter.to_string();
        assert!(rendered.contains("warn"));
    }

    // ---- Daemon routing must preserve failures (bd-bx2) --------------------
    //
    // A command routed through a daemon used to exit 0 for every error and
    // write the error text into stdout, so a caller could not tell a failed
    // edit from a successful one.

    #[test]
    fn daemon_error_result_exits_non_zero() {
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "Error: file not found: missing.txt"}],
            "isError": true,
        });
        assert_eq!(emit_daemon_result(&result), 1);
    }

    #[test]
    fn daemon_success_result_exits_zero() {
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "OK file.txt#abcd lines=1"}],
        });
        assert_eq!(emit_daemon_result(&result), 0);
    }

    #[test]
    fn daemon_result_without_content_exits_zero() {
        let result = serde_json::json!({});
        assert_eq!(emit_daemon_result(&result), 0);
    }

    #[test]
    fn daemon_error_writing_file_text_exits_non_zero() {
        // `handle_patch` reports write failures as "Error writing file: ..."
        // which does not start with "Error: " — the isError flag may also
        // be absent on older daemons.
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "Error writing file: permission denied"}],
        });
        assert_eq!(emit_daemon_result(&result), 1);
    }

    #[test]
    fn daemon_structured_error_nested_iserror_exits_non_zero() {
        // Older daemons may wrap the CallToolResult inside structuredContent;
        // isError lives on the inner object, not the outer result.
        let content = serde_json::json!({
            "content": [{"type": "text", "text": "Error: file not found: x"}],
            "isError": true,
        });
        assert_eq!(emit_structured_daemon_content(&content, false), 1);
    }

    #[test]
    fn daemon_structured_success_exits_zero() {
        let content = serde_json::json!({
            "stdout": "OK file.txt#abcd lines=1\n",
            "stderr": "",
            "exit_code": 0,
        });
        assert_eq!(emit_structured_daemon_content(&content, false), 0);
    }

    // ---- Current MCP result shape (content[].text + structuredContent) --

    #[test]
    fn daemon_response_uses_text_content_for_current_mcp_shape() {
        // mcp.rs tool_result: output text in content[], handler object in
        // structuredContent — NOT the legacy {stdout,...} envelope.
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "OK a.txt#1234 lines=1\n"}],
            "structuredContent": {"success": true, "file": "a.txt", "lines": 1},
        });
        assert_eq!(emit_daemon_response(Some(&result)), 0);
    }

    #[test]
    fn daemon_response_flags_structured_failure_without_text() {
        // No content[] text: the structured object's success=false must
        // still produce a non-zero exit.
        let result = serde_json::json!({
            "structuredContent": {"success": false, "kind": "IO", "error": "boom"},
        });
        assert_eq!(emit_daemon_response(Some(&result)), 1);
    }

    #[test]
    fn daemon_response_none_exits_zero() {
        assert_eq!(emit_daemon_response(None), 0);
    }

    #[test]
    fn legacy_envelope_detection() {
        assert!(is_legacy_daemon_envelope(&serde_json::json!({
            "stdout": "x", "exit_code": 0
        })));
        assert!(!is_legacy_daemon_envelope(&serde_json::json!({
            "success": true, "file": "a.txt"
        })));
        assert!(!is_legacy_daemon_envelope(&serde_json::json!("text")));
    }

    // ---- Daemon routing table (bd-daemon-routing-nzz) -------------------

    #[test]
    fn daemon_route_uses_mcp_tool_names() {
        let remove = Commands::Remove(RemoveCmd {
            file: PathBuf::from("a.txt"),
            json: false,
            verbose: false,
        });
        let (name, _) = daemon_route(&remove).unwrap();
        assert_eq!(name, "remove_file");

        let rename = Commands::Rename(RenameCmd {
            src: PathBuf::from("a.txt"),
            dst: PathBuf::from("b.txt"),
            json: false,
            verbose: false,
            force: false,
        });
        let (name, _) = daemon_route(&rename).unwrap();
        assert_eq!(name, "rename_file");
    }

    #[test]
    fn daemon_route_rejects_unsupported_flags() {
        // --safe must never be silently dropped: it is the difference
        // between atomic and non-atomic writes.
        let patch_safe = Commands::Patch(PatchCmd {
            file: PathBuf::from("a.txt"),
            patch: "DEL 1:ab".into(),
            dry_run: false,
            json: false,
            verbose: false,
            safe: true,
            emit_anchors: false,
            strict: false,
            lock: false,
            input_format: hashline::cli::InputFormat::Text,
        });
        assert!(daemon_route(&patch_safe).is_none());

        // --verbose has no daemon equivalent on any command.
        let patch_verbose = Commands::Patch(PatchCmd {
            verbose: true,
            ..match &patch_safe {
                Commands::Patch(c) => c.clone(),
                _ => unreachable!(),
            }
        });
        assert!(daemon_route(&patch_verbose).is_none());

        let write_safe = Commands::Write(WriteCmd {
            file: PathBuf::from("a.txt"),
            content: "x".into(),
            force: false,
            json: false,
            verbose: false,
            safe: true,
        });
        assert!(daemon_route(&write_safe).is_none());

        let write_verbose = Commands::Write(WriteCmd {
            verbose: true,
            ..match &write_safe {
                Commands::Write(c) => c.clone(),
                _ => unreachable!(),
            }
        });
        assert!(daemon_route(&write_verbose).is_none());

        // rename --force has no daemon equivalent (tool refuses overwrite)
        let rename_force = Commands::Rename(RenameCmd {
            src: PathBuf::from("a.txt"),
            dst: PathBuf::from("b.txt"),
            json: false,
            verbose: false,
            force: true,
        });
        assert!(daemon_route(&rename_force).is_none());

        let find_verbose = Commands::FindBlock(FindBlockCmd {
            file: PathBuf::from("a.txt"),
            anchor: "1:ab".into(),
            json: false,
            verbose: true,
            pretty: false,
        });
        assert!(daemon_route(&find_verbose).is_none());

        let find_pretty = Commands::FindBlock(FindBlockCmd {
            file: PathBuf::from("a.txt"),
            anchor: "1:ab".into(),
            json: true,
            verbose: false,
            pretty: true,
        });
        assert!(daemon_route(&find_pretty).is_none());
    }

    #[test]
    fn daemon_route_maps_emit_anchors_and_passthrough_flags() {
        let patch = Commands::Patch(PatchCmd {
            file: PathBuf::from("a.txt"),
            patch: "DEL 1:ab".into(),
            dry_run: true,
            json: false,
            verbose: false,
            safe: false,
            emit_anchors: true,
            strict: true,
            lock: true,
            input_format: hashline::cli::InputFormat::Text,
        });
        let (name, args) = daemon_route(&patch).unwrap();
        assert_eq!(name, "patch");
        assert_eq!(args["dry_run"], true);
        assert_eq!(args["return_updated_anchors"], true);
        assert_eq!(args["lock"], true);
        assert_eq!(args["strict"], true);
        assert_eq!(args["file"], "a.txt");

        // --json maps onto the tool's json argument on patch/write/read.
        let patch_json = Commands::Patch(PatchCmd {
            json: true,
            ..match &patch {
                Commands::Patch(c) => c.clone(),
                _ => unreachable!(),
            }
        });
        let (_, args) = daemon_route(&patch_json).unwrap();
        assert_eq!(args["json"], true);

        // Structured JSON input is never routed to the daemon.
        let patch_json_input = Commands::Patch(PatchCmd {
            input_format: hashline::cli::InputFormat::Json,
            ..match &patch {
                Commands::Patch(c) => c.clone(),
                _ => unreachable!(),
            }
        });
        assert!(daemon_route(&patch_json_input).is_none());

        let write = Commands::Write(WriteCmd {
            file: PathBuf::from("a.txt"),
            content: "hi".into(),
            force: true,
            json: true,
            verbose: false,
            safe: false,
        });
        let (name, args) = daemon_route(&write).unwrap();
        assert_eq!(name, "write");
        assert_eq!(args["force"], true);
        assert_eq!(args["json"], true);
    }

    #[test]
    fn daemon_route_rejects_non_tool_commands() {
        // Guide must never reach the router: it previously hit
        // unreachable!() and panicked when a daemon was reachable.
        let guide = Commands::Guide(hashline::cli::GuideCmd { json: false });
        assert!(daemon_route(&guide).is_none());
    }

    #[test]
    fn daemon_text_is_error_detects_error_prefixes() {
        assert!(daemon_text_is_error("Error: file not found"));
        assert!(daemon_text_is_error("Error writing file: denied"));
        assert!(!daemon_text_is_error("OK file.txt#abcd lines=1"));
        assert!(!daemon_text_is_error("[file.txt#ab12]"));
        assert!(!daemon_text_is_error(""));
    }
}
