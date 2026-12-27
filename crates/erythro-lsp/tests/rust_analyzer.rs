//! End-to-end tests of the public backend, including the real toolchain's proc-macro server.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use erythro_lsp::{LspBackendConfig, RustAnalyzerBackend};
use erythro_protocol::{DiagnosticSeverity, SemanticBackend, SemanticState, ToolchainIdentity};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Result<Self> {
        let base = PathBuf::from(std::env::var_os("HOME").context("HOME is required")?)
            .join("tmp/erythro-p0/worker2/test-sandboxes");
        fs::create_dir_all(&base)?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = base.join(format!("workspace #{}-{stamp}", std::process::id()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn launcher(&self, script: &str) -> Result<ToolchainIdentity> {
        let path = self.0.join("analyzer");
        fs::write(
            &path,
            format!("#!/bin/sh\nset -eu\necho $$ > \"$PID_FILE\"\n{script}\n"),
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(ToolchainIdentity {
            rust_analyzer_path: Some(path),
            rustc_path: "rustc".into(),
            cargo_path: "cargo".into(),
            clippy_path: None,
            nextest_path: None,
            rustc_version: String::new(),
            commit_hash: String::new(),
            host: String::new(),
            sysroot: PathBuf::new(),
        })
    }

    fn pid(&self, name: &str) -> Result<libc::pid_t> {
        Ok(fs::read_to_string(self.0.join(name))?.trim().parse()?)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        let dest = dst.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&dest)?;
            copy_tree(&entry.path(), &dest)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn env(pid_file: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PID_FILE".into(), pid_file.into()),
        ("CARGO_NET_OFFLINE".into(), "true".into()),
    ])
}

async fn assert_group_gone(pid: libc::pid_t) {
    tokio::time::timeout(Duration::from_secs(3), async {
        // SAFETY: signal 0 probes existence without delivering a signal.
        while unsafe { libc::kill(-pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    })
    .await
    .expect("worker process group survived stop");
}

#[tokio::test]
async fn real_rust_analyzer_navigation_diagnostics_and_stop() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let root = &sandbox.0;
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/fixtures/erythro-bench-ws");
    copy_tree(&fixture, root)?;
    let toolchain = sandbox.launcher("exec rust-analyzer")?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig {
        request_timeout_ms: 45_000,
        ..Default::default()
    });
    let id = "bench";
    let initial = backend
        .ensure_started(id, root, &toolchain, &env("worker.pid"))
        .await?;
    assert!(matches!(
        initial,
        SemanticState::Loading | SemanticState::Ready
    ));
    let pid = sandbox.pid("worker.pid")?;
    // SAFETY: getpgid only reads the group of our own child.
    assert_eq!(unsafe { libc::getpgid(pid) }, pid);

    let core = Path::new("crates/core/src/lib.rs");
    let leaf = Path::new("crates/leaf-a/src/lib.rs");
    let outline = backend.outline(id, root, core).await?;
    assert_eq!(backend.state(id).await, SemanticState::Ready);
    let field = outline
        .iter()
        .find(|s| s.name == "units")
        .context("missing field")?;
    assert_eq!(field.container.as_deref(), Some("Reading"));
    assert_eq!((field.line, field.col), (9, 9));
    let parser = outline
        .iter()
        .find(|s| s.name == "Parser")
        .context("missing trait")?;
    assert_eq!(parser.kind, "trait");

    let symbols = backend
        .search_api(id, root, "parse_lines", false, 1)
        .await?;
    assert_eq!(symbols.len(), 1);
    let function = &symbols[0];
    assert_eq!(function.name, "parse_lines");
    assert_eq!(function.file, "crates/core/src/lib.rs");
    assert_eq!((function.line, function.col), (38, 8));
    let deps = backend.search_api(id, root, "VecDeque", true, 3).await?;
    assert!(
        deps.iter()
            .any(|s| s.name == "VecDeque" && Path::new(&s.file).is_absolute())
    );

    let info = backend
        .symbol_info(id, root, core, function.line, function.col)
        .await?;
    assert!(
        info.signature
            .context("missing signature")?
            .starts_with("pub fn parse_lines")
    );
    assert!(
        info.docs
            .context("missing docs")?
            .starts_with("Parse an entire batch")
    );
    let definition = info.definition.context("missing definition")?;
    assert_eq!(definition.file, function.file);
    assert_eq!((definition.line, definition.col), (38, 8));
    let refs = backend
        .references(id, root, core, function.line, function.col, 50)
        .await?;
    assert_eq!(info.callers_count, refs.len());
    assert!(refs.iter().any(|r| {
        r.file == "crates/leaf-b/src/lib.rs"
            && r.preview
                .as_deref()
                .is_some_and(|s| s.starts_with("let readings = bench_core::parse_lines"))
    }));
    assert!(!refs.contains(&definition));

    let impls = backend
        .implementations(id, root, core, parser.line, parser.col, 10)
        .await?;
    assert_eq!(impls.len(), 2);
    assert!(impls.iter().all(|r| {
        r.preview
            .as_deref()
            .is_some_and(|s| s.starts_with("impl Parser for Parser"))
    }));
    assert_eq!(
        backend
            .implementations(id, root, core, parser.line, parser.col, 1)
            .await?
            .len(),
        1
    );
    let expansion = backend.expand_macro(id, root, leaf, 6, 10).await?;
    assert_eq!(expansion.name.as_deref(), Some("Label"));
    assert!(
        expansion
            .expanded
            .context("missing proc macro expansion")?
            .contains("impl Invoice")
    );

    let absolute = root.join(leaf);
    let source = fs::read_to_string(&absolute)?;
    let broken = format!("{source}\npub fn bad() -> u32 {{ false }}\n");
    fs::write(&absolute, broken)?;
    let paths = [absolute.clone()];
    backend.sync_files(id, root, &paths).await?;
    let diagnostics = backend.file_diagnostics(id, root, &paths).await?;
    assert!(diagnostics.iter().all(|d| d.provisional));
    assert!(
        diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error
                && d.file.as_deref() == leaf.to_str()
                && d.span
                    .as_ref()
                    .is_some_and(|s| s.line_start as usize == source.lines().count() + 2)),
        "{diagnostics:#?}"
    );
    fs::write(&absolute, source)?;
    let fixed = backend.file_diagnostics(id, root, &paths).await?;
    assert!(
        !fixed
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error),
        "{fixed:#?}"
    );

    backend.stop_worktree(id).await?;
    assert_eq!(backend.state(id).await, SemanticState::Stopped);
    assert_group_gone(pid).await;
    Ok(())
}

#[tokio::test]
async fn lru_and_idle_eviction_kill_even_term_resistant_descendants() -> Result<()> {
    // Only the initialize handshake matters here. Leave a child that outlives
    // the group leader on SIGTERM so the test requires escalation to SIGKILL.
    let sandbox = Sandbox::new()?;
    let root = &sandbox.0;
    let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
    let toolchain = sandbox.launcher(&format!(
        r#"
        read -r header
        (trap '' TERM; exec sleep 30) &
        printf 'Content-Length: {}\r\n\r\n%s' '{reply}'
        exec sleep 30
    "#,
        reply.len()
    ))?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    backend
        .ensure_started("a", root, &toolchain, &env("a"))
        .await?;
    let a = sandbox.pid("a")?;
    backend
        .ensure_started("b", root, &toolchain, &env("b"))
        .await?;
    let b = sandbox.pid("b")?;
    backend
        .ensure_started("a", root, &toolchain, &env("a"))
        .await?;
    assert_eq!(sandbox.pid("a")?, a);
    backend
        .ensure_started("c", root, &toolchain, &env("c"))
        .await?;
    let c = sandbox.pid("c")?;
    assert_eq!(backend.state("b").await, SemanticState::Stopped);
    assert_group_gone(b).await;
    assert_eq!(backend.state("a").await, SemanticState::Loading);
    assert_eq!(backend.reap_idle(600, 1).await, 1);
    assert_group_gone(a).await;
    assert_eq!(backend.reap_idle(0, 2).await, 1);
    assert_group_gone(c).await;
    assert_eq!(backend.reap_idle(0, 0).await, 0);
    Ok(())
}

#[tokio::test]
async fn initialize_timeout_does_not_leave_a_worker() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let toolchain = sandbox.launcher("exec sleep 30")?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig {
        request_timeout_ms: 250,
        ..Default::default()
    });
    let result = backend
        .ensure_started("slow", &sandbox.0, &toolchain, &env("pid"))
        .await;
    assert!(matches!(
        result,
        Err(erythro_protocol::BackendError::TimedOut(250))
    ));
    assert_eq!(backend.state("slow").await, SemanticState::Stopped);
    assert_group_gone(sandbox.pid("pid")?).await;
    Ok(())
}

#[tokio::test]
async fn server_exit_fails_in_flight_requests_without_waiting_for_timeout() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
    let toolchain = sandbox.launcher(&format!(
        r#"
        read -r header
        echo 'proc-macro-srv ABI mismatch' >&2
        printf 'Content-Length: {}\r\n\r\n%s' '{reply}'
        exec sleep 30
    "#,
        reply.len()
    ))?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    backend
        .ensure_started("crash", &sandbox.0, &toolchain, &env("pid"))
        .await?;
    let pid = sandbox.pid("pid")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while backend.state("crash").await != SemanticState::Degraded {
            tokio::task::yield_now().await;
        }
        let search = backend.search_api("crash", &sandbox.0, "Item", false, 1);
        let crash = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            // SAFETY: terminate only our test server, identified by its own launcher.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        };
        let (result, ()) = tokio::join!(search, crash);
        assert!(matches!(
            result,
            Err(erythro_protocol::BackendError::SemanticUnavailable(_))
        ));
        assert_eq!(backend.state("crash").await, SemanticState::Stopped);
    })
    .await?;
    backend.stop_worktree("crash").await?;
    assert_group_gone(pid).await;
    Ok(())
}
