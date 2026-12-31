//! Black-box integration tests against the compiled `erythro` binary.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home_tmp = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
        let parent = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .filter(|dir| dir.starts_with(&home_tmp))
            .unwrap_or(home_tmp);
        fs::create_dir_all(&parent).unwrap();
        let dir = parent.join(format!(
            "erythro-cli-bin-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_erythro")
}

#[test]
fn version_reports_package_version() {
    let out = Command::new(bin()).arg("--version").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "unexpected --version output: {stdout}"
    );
}

#[test]
fn setup_dry_run_plans_without_writing_files() {
    let tmp = Scratch::new("setup");
    let home = tmp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let out = Command::new(bin())
        .args(["setup", "--client", "codex", "--dry-run"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["dry_run"], true);
    assert!(!json["actions"].as_array().unwrap().is_empty());
    assert!(!home.join(".codex").exists());
}

#[test]
fn mcp_initialize_and_tools_list_return_valid_jsonrpc_on_stdout() {
    let tmp = Scratch::new("mcp");
    let mut child = Command::new(bin())
        .args([
            "--socket",
            &tmp.0.join("unused.sock").display().to_string(),
            "mcp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"test","version":"0"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "erythro");
    assert_eq!(
        lines[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        lines[0]["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("rust_check") && s.contains("rust_docs"))
    );
    assert_eq!(lines[1]["id"], 2);
    assert!(lines[1]["result"]["tools"].as_array().unwrap().len() >= 7);
}

#[test]
fn daemon_lifecycle_on_isolated_socket() {
    let tmp = Scratch::new("daemon");
    let sock = tmp.0.join("erythro.sock");
    let lanes = tmp.0.join("lanes");
    let trust = tmp.0.join("trusted.json");
    let mut daemon = Command::new(bin())
        .args([
            "--socket",
            &sock.display().to_string(),
            "daemon",
            "start",
            "--lanes-dir",
            &lanes.display().to_string(),
            "--trust-file",
            &trust.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let status_out = loop {
        let out = Command::new(bin())
            .args(["--socket", &sock.display().to_string(), "daemon", "status"])
            .output()
            .unwrap();
        if out.status.success() {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not respond on isolated socket"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let status: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));

    let stop_out = Command::new(bin())
        .args(["--socket", &sock.display().to_string(), "daemon", "stop"])
        .output()
        .unwrap();
    assert!(stop_out.status.success(), "{stop_out:?}");

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exit) = daemon.try_wait().unwrap() {
            assert!(exit.success(), "daemon exited with {exit}");
            break;
        }
        if Instant::now() >= wait_deadline {
            let _ = daemon.kill();
            panic!("daemon did not shut down cleanly");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
