//! Default daemon discovery (bd-4knw): with no `HASHLINE_SOCKET` /
//! `HASHLINE_URL` in the environment, one-shot CLI calls must find a
//! daemon at the hardcoded default socket (`~/.hashline/daemon.sock`)
//! on their own — SessionStart hooks cannot export env vars into later
//! CLI processes. Absent/stale defaults must fall through to local
//! execution without failing or hanging the command.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;

fn run_read(home: &Path, file: &Path, extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::cargo_bin("hashline").expect("hashline binary");
    cmd.arg("read")
        .arg(file)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("HASHLINE_SOCKET")
        .env_remove("HASHLINE_URL")
        .env_remove("HASHLINE_NO_FALLBACK");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run hashline read")
}

fn write_fixture(home: &Path) -> std::path::PathBuf {
    let file = home.join("sample.txt");
    std::fs::write(&file, "hello default daemon\n").unwrap();
    file
}

#[test]
fn daemon_at_default_socket_is_used_without_env_vars() {
    let home = tempfile::tempdir().unwrap();
    let sock_dir = home.path().join(".hashline");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&sock_dir)
        .unwrap();
    let listener = UnixListener::bind(sock_dir.join("daemon.sock")).unwrap();

    // Minimal fake daemon: record the request, answer with a marker no
    // local execution could produce, so routing is directly observable.
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("daemon accept");
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        assert!(request.contains("\"initialize\""));
        let reply = serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "result": {
                "serverInfo": {"name": "hashline", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimental": {"hashline.local": {}}}
            }
        });
        writeln!(&stream, "{reply}").unwrap();
        request.clear();
        reader.read_line(&mut request).unwrap();
        let _ = tx.send(request);
        let mut writer = stream;
        writer
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"OK via-default-daemon\\n\"}]}}\n",
            )
            .unwrap();
        writer.flush().unwrap();
    });

    let file = write_fixture(home.path());
    let output = run_read(home.path(), &file, &[]);
    assert!(
        output.status.success(),
        "read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("via-default-daemon"),
        "CLI did not route to the default-socket daemon; stdout: {stdout}"
    );
    let request = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("daemon received a request");
    assert!(request.contains("\"tools/call\""), "request: {request}");
    assert!(request.contains("\"read\""), "request: {request}");
}

#[test]
fn older_default_daemon_never_receives_a_tool_call() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hashline");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
    let (tx, rx) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let legacy = serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "result": {
                "serverInfo": {"name": "hashline", "version": "0.9.26"}
            }
        });
        writeln!(&stream, "{legacy}").unwrap();
        assert!(request.contains("\"initialize\""));
        assert_eq!(reader.read_line(&mut request).unwrap(), 0);
        tx.send(()).unwrap();
    });
    let output = run_read(home.path(), &write_fixture(home.path()), &[]);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("expected compatibility probe and disconnect");
    peer.join().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("hello default daemon"));
}

#[test]
fn public_default_directory_is_not_trusted() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hashline");
    std::fs::create_dir(&dir).unwrap();
    for path in [home.path(), dir.as_path()] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let output = run_read(home.path(), &write_fixture(home.path()), &[]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("hello default daemon"));
    let sock = dir.join("daemon.sock");
    let strict = run_read(
        home.path(),
        &write_fixture(home.path()),
        &[
            ("HASHLINE_SOCKET", sock.to_str().unwrap()),
            ("HASHLINE_NO_FALLBACK", "1"),
        ],
    );
    assert!(!strict.status.success());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn no_daemon_no_env_runs_locally() {
    let home = tempfile::tempdir().unwrap();
    let file = write_fixture(home.path());
    let output = run_read(home.path(), &file, &[]);
    assert!(
        output.status.success(),
        "local read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("hello default daemon"),
        "local read output changed; stdout: {stdout}"
    );
}

#[test]
fn stale_default_socket_falls_through_to_local() {
    let home = tempfile::tempdir().unwrap();
    let sock_dir = home.path().join(".hashline");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&sock_dir)
        .unwrap();
    let sock_path = sock_dir.join("daemon.sock");
    // Bind then drop: the socket file remains, nobody listens — exactly
    // what a killed daemon leaves behind.
    drop(UnixListener::bind(&sock_path).unwrap());
    assert!(sock_path.exists(), "stale socket file should remain");

    let file = write_fixture(home.path());
    // Even HASHLINE_NO_FALLBACK=1 must not fail this: it only makes an
    // explicitly configured daemon mandatory, never an implicit one.
    let output = run_read(home.path(), &file, &[("HASHLINE_NO_FALLBACK", "1")]);
    assert!(
        output.status.success(),
        "stale-socket read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("hello default daemon"),
        "stale socket did not fall through to local; stdout: {stdout}"
    );
}

#[test]
fn explicit_socket_with_no_fallback_still_fails_loudly() {
    // Preserved semantics: HASHLINE_NO_FALLBACK makes an explicitly
    // configured daemon mandatory.
    let home = tempfile::tempdir().unwrap();
    let file = write_fixture(home.path());
    let missing = home.path().join("missing.sock");
    let output = run_read(
        home.path(),
        &file,
        &[
            ("HASHLINE_SOCKET", missing.to_str().unwrap()),
            ("HASHLINE_NO_FALLBACK", "1"),
        ],
    );
    assert!(
        !output.status.success(),
        "explicit dead daemon + NO_FALLBACK should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("daemon error"), "stderr: {stderr}");
}
