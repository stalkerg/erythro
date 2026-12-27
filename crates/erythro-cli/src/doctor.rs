//! Local setup checks. Do not load a workspace, install tools or auto-start a daemon.
use std::env;
use std::fmt::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use anyhow::Result;
use erythro_protocol::RpcRequest;
use serde::Serialize;
use serde_json::json;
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

async fn reachable(socket: &Path) -> bool {
    let ping = RpcRequest::new(1, "daemon.ping", json!({}));
    matches!(
        timeout(Duration::from_secs(1), client::call(socket, &ping)).await,
        Ok(Ok(reply)) if reply["ok"] == true
    )
}

#[derive(Serialize)]
struct Report<'a> {
    ok: bool,
    tools: Vec<Tool>,
    socket: &'a Path,
    reachable: bool,
}

impl<'a> Report<'a> {
    async fn collect(socket: &'a Path) -> Self {
        let (tools, reachable) = tokio::join!(tools(), reachable(socket));
        let ok = tools.iter().all(|t| t.level != "required" || t.available);
        Self {
            ok,
            tools,
            socket,
            reachable,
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
        let status = if self.reachable {
            "reachable"
        } else {
            "not reachable; auto-starts on demand"
        };
        write!(text, "Daemon: {} ({status})", self.socket.display())?;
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

    #[tokio::test]
    async fn json_has_local_tools_and_install_hints_without_a_running_daemon() {
        let socket = Path::new("nonexistent-doctor-dir/erythro.sock");
        let report = Report::collect(socket).await;
        let data = json!(report);
        assert_eq!(data["socket"], json!(socket));
        assert_eq!(data["reachable"], false);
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
