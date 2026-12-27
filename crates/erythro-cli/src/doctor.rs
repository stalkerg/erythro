//! Local setup checks. Do not load a workspace, install tools or auto-start a daemon.
use std::env;
use std::fmt::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use tokio::process::Command;
use tokio::time::timeout;

use crate::client;

#[derive(Serialize)]
struct Tool {
    name: &'static str,
    level: &'static str,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    install: Option<String>,
}

fn tool(name: &'static str, level: &'static str, available: bool, install: &str) -> Tool {
    Tool {
        name,
        level,
        available,
        install: (!available).then(|| install.to_owned()),
    }
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn on_path(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|dir| dir.is_absolute() && executable(&dir.join(name)))
    })
}

fn cargo_install(package: &str) -> String {
    if cfg!(target_os = "macos") && on_path("brew") {
        format!("brew install {package}")
    } else {
        format!("cargo install --locked {package}")
    }
}

#[cfg(target_os = "linux")]
fn system_install(package: &str) -> String {
    let command = if on_path("pacman") {
        "sudo pacman -S"
    } else if on_path("dnf") {
        "sudo dnf install"
    } else if on_path("brew") {
        "brew install"
    } else {
        "sudo apt-get install"
    };
    format!("{command} {package}")
}

// A rustup proxy on PATH does not imply the component is installed. Run
// non-building probes outside the checkout, ignoring local toolchain overrides.
async fn probe(program: &str, args: &[&str]) -> Option<String> {
    let output = timeout(
        Duration::from_secs(3),
        Command::new(program)
            .args(args)
            .current_dir("/")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn tools() -> Vec<Tool> {
    let (libdir, cargo, clippy, analyzer, nightly) = tokio::join!(
        probe("rustc", &["--print", "target-libdir"]),
        probe("cargo", &["--version"]),
        probe("cargo-clippy", &["--version"]),
        probe("rust-analyzer", &["--version"]),
        probe(
            "rustup",
            &["component", "list", "--toolchain", "nightly", "--installed"]
        ),
    );
    #[cfg(not(target_os = "macos"))]
    let bundled_lld = libdir
        .as_deref()
        .and_then(|dir| Path::new(dir).parent())
        .is_some_and(|dir| executable(&dir.join("bin/rust-lld")));
    // /usr/bin/ld and clang can be stubs even without the Command Line Tools.
    #[cfg(target_os = "macos")]
    let apple_tools = probe("xcode-select", &["-p"]).await.is_some();
    let component = |name: &str| {
        nightly.as_deref().is_some_and(|items| {
            items.lines().any(|item| {
                item == name || item.strip_prefix(name).is_some_and(|s| s.starts_with('-'))
            })
        })
    };
    let rust = "rustup toolchain install stable --profile minimal";
    vec![
        tool("rustc", "required", libdir.is_some(), rust),
        tool("cargo", "required", cargo.is_some(), rust),
        tool(
            "cargo-clippy",
            "required",
            clippy.is_some(),
            "rustup component add clippy",
        ),
        tool(
            "rust-analyzer",
            "required",
            analyzer.is_some(),
            "rustup component add rust-analyzer",
        ),
        tool(
            "cargo-nextest",
            "recommended",
            on_path("cargo-nextest"),
            &cargo_install("cargo-nextest"),
        ),
        #[cfg(target_os = "macos")]
        tool(
            "ld",
            "required",
            apple_tools && on_path("ld"),
            "xcode-select --install",
        ),
        #[cfg(target_os = "macos")]
        tool(
            "clang",
            "required",
            apple_tools && on_path("clang"),
            "xcode-select --install",
        ),
        #[cfg(not(target_os = "macos"))]
        tool(
            "rust-lld",
            "optional",
            bundled_lld || on_path("rust-lld"),
            rust,
        ),
        #[cfg(target_os = "linux")]
        tool(
            "ld.lld",
            "optional",
            on_path("ld.lld"),
            &system_install("lld"),
        ),
        #[cfg(target_os = "linux")]
        tool(
            "mold",
            "optional",
            on_path("mold") || on_path("ld.mold"),
            &system_install("mold"),
        ),
        #[cfg(target_os = "linux")]
        tool(
            "wild",
            "optional",
            on_path("wild") || on_path("ld.wild"),
            "cargo install --locked wild-linker",
        ),
        tool(
            "nightly",
            "optional",
            component("rustc"),
            "rustup toolchain install nightly",
        ),
        tool(
            "miri",
            "optional",
            component("miri"),
            "rustup toolchain install nightly --component miri --component rust-src && cargo +nightly miri setup",
        ),
        tool(
            "rustc-codegen-cranelift",
            "optional",
            component("rustc-codegen-cranelift"),
            "rustup toolchain install nightly --component rustc-codegen-cranelift-preview",
        ),
        tool(
            "cargo-mutants",
            "optional",
            on_path("cargo-mutants"),
            &cargo_install("cargo-mutants"),
        ),
        tool(
            "cargo-kani",
            "optional",
            on_path("cargo-kani"),
            "cargo install --locked kani-verifier && cargo kani setup",
        ),
    ]
}

#[derive(Serialize)]
struct DaemonReport {
    daemon_pid: u64,
    daemon_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_protocol: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_warning: Option<String>,
}

impl DaemonReport {
    async fn probe(socket: &Path) -> Option<Self> {
        let (daemon_pid, daemon_version, daemon_protocol) = client::ping_info(socket).await?;
        let cli_version = env!("CARGO_PKG_VERSION");
        let daemon_warning = (daemon_version.as_deref() != Some(cli_version)).then(|| {
            let reason = match &daemon_version {
                Some(version) => format!("Daemon {version} does not match CLI {cli_version}."),
                None => format!("Daemon did not report its version (CLI {cli_version})."),
            };
            format!(
                "{reason} Run `erythro daemon shutdown`; the next workspace command will \
                 auto-start the updated daemon."
            )
        });
        Some(Self {
            daemon_pid,
            daemon_version,
            daemon_protocol,
            daemon_warning,
        })
    }
}

#[derive(Serialize)]
struct Report<'a> {
    ok: bool,
    tools: Vec<Tool>,
    socket: &'a Path,
    reachable: bool,
    #[serde(flatten)]
    daemon: Option<DaemonReport>,
}

impl<'a> Report<'a> {
    async fn collect(socket: &'a Path) -> Self {
        let (tools, daemon) = tokio::join!(tools(), DaemonReport::probe(socket));
        let ok = tools.iter().all(|t| t.level != "required" || t.available);
        Self {
            ok,
            tools,
            socket,
            reachable: daemon.is_some(),
            daemon,
        }
    }

    fn pretty(&self) -> Result<String> {
        let mut text = String::new();
        for t in &self.tools {
            let mark = if t.available { 'x' } else { ' ' };
            write!(text, "[{mark}] {} ({})", t.name, t.level)?;
            if let Some(hint) = &t.install {
                write!(text, ": {hint}")?;
            }
            text.push('\n');
        }
        write!(text, "Daemon: {} ", self.socket.display())?;
        if let Some(daemon) = &self.daemon {
            let version = daemon.daemon_version.as_deref().unwrap_or("unknown");
            write!(text, "(reachable, version {version})")?;
            if let Some(warning) = &daemon.daemon_warning {
                write!(text, "\nWarning: {warning}")?;
            }
        } else {
            text.push_str("(not reachable; auto-starts on demand)");
        }
        Ok(text)
    }
}

pub async fn run(socket: &Path, pretty: bool) -> Result<ExitCode> {
    let report = Report::collect(socket).await;
    if pretty {
        println!("{}", report.pretty()?);
    } else {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::MockDaemon;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn only_stale_or_legacy_daemons_need_a_restart() {
        let daemon = MockDaemon::new();
        for (version, warn) in [
            (Some(env!("CARGO_PKG_VERSION")), false),
            (Some("0.0.1"), true),
            (None, true),
        ] {
            let server = async {
                let (mut stream, request) = daemon.accept_request().await;
                assert_eq!(request.method, "daemon.ping");
                let mut result = json!({"ok":true,"pid":42});
                if let Some(version) = version {
                    result["version"] = json!(version);
                    result["protocol"] = json!(1);
                }
                let reply = json!({"jsonrpc":"2.0","id":request.id,"result":result});
                stream
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let (report, served) = tokio::join!(
                Report::collect(&daemon.socket),
                timeout(Duration::from_secs(5), server),
            );
            served.unwrap();
            let data = json!(report);
            assert_eq!(data["reachable"], true);
            assert_eq!(data["daemon_pid"], 42);
            assert_eq!(data.get("daemon_version"), Some(&json!(version)));
            assert_eq!(data["daemon_protocol"], json!(version.map(|_| 1)));
            let pretty = report.pretty().unwrap();
            assert!(pretty.contains(version.unwrap_or("unknown")));
            assert_eq!(pretty.contains("erythro daemon shutdown"), warn);
            assert_eq!(data.get("daemon_warning").is_some(), warn);
            if warn {
                let warning = data["daemon_warning"].as_str().unwrap();
                assert!(
                    warning.contains("erythro daemon shutdown") && warning.contains("auto-start")
                );
            }
        }
    }

    #[tokio::test]
    async fn json_has_local_tools_and_install_hints_without_a_running_daemon() {
        let socket = Path::new("nonexistent-doctor-dir/erythro.sock");
        let report = Report::collect(socket).await;
        let data = json!(report);
        assert_eq!(data["socket"], json!(socket));
        assert_eq!(data["reachable"], false);
        assert!(data.get("daemon_version").is_none());
        assert!(data.get("daemon_warning").is_none());
        assert!(!socket.exists());
        let checks = data["tools"].as_array().unwrap();
        assert_eq!(
            data["ok"],
            checks
                .iter()
                .all(|t| t["level"] != "required" || t["available"] == true)
        );
        for name in [
            "rustc",
            "cargo",
            "cargo-clippy",
            "rust-analyzer",
            "cargo-nextest",
            #[cfg(target_os = "macos")]
            "ld",
            #[cfg(target_os = "macos")]
            "clang",
            #[cfg(not(target_os = "macos"))]
            "rust-lld",
            #[cfg(target_os = "linux")]
            "ld.lld",
            #[cfg(target_os = "linux")]
            "mold",
            #[cfg(target_os = "linux")]
            "wild",
            "nightly",
            "miri",
            "cargo-mutants",
            "cargo-kani",
        ] {
            let check = checks.iter().find(|t| t["name"] == name).unwrap();
            let available = check["available"].as_bool().unwrap();
            assert_eq!(check["install"].is_string(), !available);
        }
        #[cfg(target_os = "macos")]
        for name in ["ld.lld", "mold", "wild"] {
            assert!(!checks.iter().any(|t| t["name"] == name));
        }
        let checklist = report.pretty().unwrap();
        assert!(checklist.contains("rustc (required)"));
        assert!(checklist.contains("not reachable"));
    }
}
