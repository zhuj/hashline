use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "hashline-local-only-routing-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create routing test directory");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn base_command(dir: &TestDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hashline"));
    command
        .env("HOME", &dir.0)
        .env("HASHLINE_LOG_PATH", dir.path("hashline.log"))
        .env_remove("HASHLINE_SOCKET")
        .env_remove("HASHLINE_NO_FALLBACK");
    command
}

#[test]
fn serve_http_flag_is_rejected() {
    let dir = TestDir::new("serve-http");
    let mut child = base_command(&dir)
        .args(["serve", "--http", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hashline serve");

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = child.try_wait().expect("poll hashline serve") {
            let mut stderr_text = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr_text);
            }
            assert_eq!(
                status.code(),
                Some(2),
                "serve --http must be rejected by the CLI with exit 2, got {status}; stderr={stderr_text}"
            );
            assert!(
                stderr_text.contains("--http"),
                "CLI error must name --http: {stderr_text}"
            );
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve --http is still running; the HTTP daemon must be removed");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn legacy_hashline_url_is_ignored() {
    let dir = TestDir::new("legacy-env");
    let target = dir.path("input.txt");
    fs::write(&target, "legacy env ignored\n").expect("write routing fixture");
    let target_arg = target.to_string_lossy().into_owned();

    let output = base_command(&dir)
        .args(["read", &target_arg])
        .env("HASHLINE_URL", "http://192.0.2.1:17300")
        .env("HASHLINE_TOKEN", "ignored")
        .output()
        .expect("run hashline read");

    assert!(
        output.status.success(),
        "legacy HASHLINE_URL must be ignored: status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("legacy env ignored"),
        "expected local read output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn strict_legacy_hashline_url_blocks_local_mutation() {
    let dir = TestDir::new("strict-legacy");
    let target = dir.path("created.txt");
    let target_arg = target.to_string_lossy().into_owned();

    let output = base_command(&dir)
        .args(["write", &target_arg, "blocked"])
        .env("HASHLINE_URL", "http://192.0.2.1:17300")
        .env("HASHLINE_NO_FALLBACK", "1")
        .output()
        .expect("run hashline write");

    assert!(
        !output.status.success(),
        "strict legacy HASHLINE_URL must block local execution: status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !target.exists(),
        "strict legacy HASHLINE_URL must not create {}",
        target.display()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("HASHLINE_URL") && stderr.contains("no longer supported"),
        "expected unsupported-routing config error: {stderr}"
    );
    assert!(
        !stderr.contains("192.0.2.1"),
        "config error must not print the HASHLINE_URL value: {stderr}"
    );
}
