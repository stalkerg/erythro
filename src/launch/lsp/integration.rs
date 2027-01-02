//! End-to-end tests of the public backend, including the real toolchain's proc-macro server.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::backends::{BackendError, SemanticBackend};
use crate::launch::lsp::{LspBackendConfig, RustAnalyzerBackend};
use crate::protocol::{
    Diagnostic, DiagnosticSeverity, EffectCompleteness, EffectTag, SemanticState, SourceSpan,
    ToolchainIdentity,
};
use anyhow::{Context, Result};
use serde_json::Value;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Result<Self> {
        let home_tmp =
            PathBuf::from(std::env::var_os("HOME").context("HOME is required")?).join("tmp");
        let base = std::env::temp_dir();
        let base = if base.starts_with(&home_tmp) {
            base
        } else {
            home_tmp.join("erythro-lsp")
        };
        fs::create_dir_all(&base)?;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("workspace #{}-{stamp}-{seq}", std::process::id()));
        fs::create_dir(&root)?;
        Ok(Self(root.canonicalize()?))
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
        let err = std::io::Error::last_os_error().raw_os_error();
        let gone =
            err == Some(libc::ESRCH) || (cfg!(target_os = "macos") && err == Some(libc::EPERM));
        assert!(gone, "unexpected kill(-{pid}, 0) errno: {err:?}");
    })
    .await
    .expect("worker process group survived stop");
}

#[tokio::test]
async fn real_rust_analyzer_navigation_diagnostics_and_stop() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let root = &sandbox.0;
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/fixtures/erythro-bench-ws");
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
    let ext_vec = backend
        .search_api(id, root, "alloc::vec::Vec", true, 5)
        .await?
        .into_iter()
        .find(|s| s.name == "Vec" && Path::new(&s.file).is_absolute())
        .context("missing alloc::vec::Vec in library index")?;
    let ext_path = PathBuf::from(&ext_vec.file);
    let ext_def = backend
        .definition(id, root, &ext_path, ext_vec.line, ext_vec.col)
        .await?
        .context("missing definition for external Vec")?;
    let ext_def_path = PathBuf::from(&ext_def.file);
    let ext_refs = backend
        .references(id, root, &ext_def_path, ext_def.line, ext_def.col, 50, None)
        .await?;
    assert!(
        ext_refs.iter().any(|r| r.file == "crates/core/src/lib.rs"),
        "expected workspace reference to Vec in crates/core/src/lib.rs, got {ext_refs:#?}"
    );
    assert!(
        ext_refs.iter().all(|r| !Path::new(&r.file).is_absolute()),
        "external references should filter to workspace files: {ext_refs:#?}"
    );
    let ext_info = backend
        .symbol_info(id, root, &ext_def_path, ext_def.line, ext_def.col, None)
        .await?;
    assert!(ext_info.signature.is_some());
    assert_eq!(ext_info.callers_count, ext_refs.len());

    let info = backend
        .symbol_info(id, root, core, function.line, function.col, None)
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
        .references(id, root, core, function.line, function.col, 50, None)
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
        .implementations(id, root, core, parser.line, parser.col, 10, None)
        .await?;
    assert_eq!(impls.len(), 2);
    assert!(impls.iter().all(|r| {
        r.preview
            .as_deref()
            .is_some_and(|s| s.starts_with("impl Parser for Parser"))
    }));
    assert_eq!(
        backend
            .implementations(id, root, core, parser.line, parser.col, 1, None)
            .await?
            .len(),
        1
    );
    let expansion = backend.expand_macro(id, root, leaf, 6, 10, None).await?;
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
    // A deleted file at the front of the batch must not hide the next file's error.
    let removed = PathBuf::from("crates/leaf-a/src/removed.rs");
    fs::write(root.join(&removed), "fn removed() {}\n")?;
    backend
        .sync_files(id, root, std::slice::from_ref(&removed))
        .await?;
    fs::remove_file(root.join(&removed))?;
    fs::write(&absolute, broken)?;
    let paths = [removed, absolute.clone()];
    backend.sync_files(id, root, &paths).await?;
    let diagnostics = backend.file_diagnostics(id, root, &paths).await?;
    assert!(diagnostics.iter().all(|d| d.provisional));
    assert!(
        diagnostics
            .iter()
            .all(|d| d.file.as_deref() == leaf.to_str())
    );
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
async fn rename_validates_the_target_before_contacting_a_worker() {
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    for name in ["", "two words", "trailing\u{2003}", "bad\nname", "\u{7f}"] {
        let result = backend
            .rename(
                "unstarted",
                Path::new("."),
                Path::new("lib.rs"),
                1,
                1,
                name,
                None,
            )
            .await;
        assert!(matches!(
            result,
            Err(BackendError::Execution(message)) if message == "invalid rename target"
        ));
    }
}

#[tokio::test]
async fn real_rust_analyzer_rename_previews_exact_cross_crate_edits() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let root = &sandbox.0;
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/fixtures/erythro-bench-ws");
    copy_tree(&fixture, root)?;
    let core = Path::new("crates/core/src/lib.rs");
    let leaf_a = Path::new("crates/leaf-a/src/lib.rs");
    let leaf_b = Path::new("crates/leaf-b/src/lib.rs");
    // Force byte, UTF-16 and Unicode scalar offsets to differ at the cursor.
    let prefix = "/* 🦀 */ pub fn ";
    let source =
        fs::read_to_string(root.join(core))?.replace("pub fn scaled", &format!("{prefix}scaled"));
    fs::write(root.join(core), &source)?;
    let line = source
        .lines()
        .position(|line| line.starts_with(prefix))
        .unwrap() as u32
        + 1;
    let col = prefix.chars().count() as u32 + 1;
    let originals = BTreeMap::from([
        (core, source),
        (leaf_a, fs::read_to_string(root.join(leaf_a))?),
        (leaf_b, fs::read_to_string(root.join(leaf_b))?),
    ]);
    let backend = RustAnalyzerBackend::new(LspBackendConfig {
        request_timeout_ms: 45_000,
        ..Default::default()
    });
    let id = "rename";
    let toolchain = sandbox.launcher("exec rust-analyzer")?;
    backend
        .ensure_started(id, root, &toolchain, &env("rename.pid"))
        .await?;
    let preview = backend
        .rename(id, root, core, line, col, "scale_units", None)
        .await?;
    assert_eq!(preview.revision_id, 0);
    assert!(!preview.applied);
    assert_eq!(preview.old_name.as_deref(), Some("scaled"));
    assert_eq!(preview.new_name, "scale_units");
    assert_eq!(preview.files_changed, originals.len());
    assert!(
        preview
            .edits
            .iter()
            .any(|e| { Path::new(&e.file) == core && (e.line_start, e.col_start) == (line, col) })
    );
    for (&file, source) in &originals {
        assert_eq!(&fs::read_to_string(root.join(file))?, source);
        assert!(
            preview
                .edits
                .iter()
                .any(|edit| Path::new(&edit.file) == file)
        );
    }
    for edit in &preview.edits {
        assert_eq!(edit.new_text, "scale_units");
        assert_eq!(edit.line_start, edit.line_end);
        let source = &originals[Path::new(&edit.file)];
        let line = source.lines().nth(edit.line_start as usize - 1).unwrap();
        let chars: Vec<_> = line.chars().collect();
        let range = edit.col_start as usize - 1..edit.col_end as usize - 1;
        let occurrence: String = chars[range].iter().collect();
        assert_eq!(occurrence, "scaled", "{edit:?}");
    }

    backend.outline(id, root, leaf_a).await?;
    // Miss the caller's watcher event entirely: only the refresh can move
    // its open overlay before the next rename at the definition.
    fs::write(root.join(leaf_a), format!("\n\n{}", originals[leaf_a]))?;
    backend.refresh_open_documents(id, root).await?;
    let refreshed = backend
        .rename(id, root, core, line, col, "scale_units", None)
        .await?;
    let mut expected = preview.edits;
    for edit in &mut expected {
        if Path::new(&edit.file) == leaf_a {
            edit.line_start += 2;
            edit.line_end += 2;
        }
    }
    assert_eq!(refreshed.edits, expected);

    let error = backend
        .rename(id, root, core, 1, 9, "nothing", None)
        .await
        .unwrap_err();
    assert!(matches!(error, BackendError::Execution(_)), "{error}");
    backend.stop_worktree(id).await?;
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
        Err(crate::backends::BackendError::TimedOut(250))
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
            Err(crate::backends::BackendError::SemanticUnavailable(_))
        ));
        assert_eq!(backend.state("crash").await, SemanticState::Stopped);
    })
    .await?;
    backend.stop_worktree("crash").await?;
    assert_group_gone(pid).await;
    Ok(())
}

fn package(root: &Path, name: &str, manifest: &str, lib: &str) -> Result<()> {
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}"
        ),
    )?;
    fs::write(root.join("src/lib.rs"), lib)?;
    Ok(())
}

// Exercise the real rustc span layout rather than guessing which token is
// primary or which child diagnostic contains a type declaration.
fn compiler_errors(root: &Path) -> Result<Vec<Diagnostic>> {
    let output = std::process::Command::new("cargo")
        .current_dir(root)
        .args(["check", "--offline", "--message-format=json"])
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(101),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut errors = vec![];
    for line in String::from_utf8(output.stdout)?.lines() {
        let value = serde_json::from_str::<Value>(line)?;
        let msg = &value["message"];
        if msg["level"] != "error" {
            continue;
        }
        let mut diagnostic = Diagnostic {
            message: msg["message"].as_str().unwrap().into(),
            code: msg["code"]["code"].as_str().map(str::to_owned),
            severity: DiagnosticSeverity::Error,
            provisional: false,
            file: None,
            span: None,
            semantic_context: None,
            related_spans: vec![],
            suggested_fixes: vec![],
        };
        for message in std::iter::once(msg).chain(msg["children"].as_array().into_iter().flatten())
        {
            for s in message["spans"].as_array().into_iter().flatten() {
                let span = SourceSpan {
                    file: s["file_name"].as_str().unwrap().into(),
                    line_start: serde_json::from_value(s["line_start"].clone())?,
                    line_end: serde_json::from_value(s["line_end"].clone())?,
                    col_start: serde_json::from_value(s["column_start"].clone())?,
                    col_end: serde_json::from_value(s["column_end"].clone())?,
                    label: s["label"].as_str().map(str::to_owned),
                };
                if s["is_primary"] == true && diagnostic.span.is_none() {
                    diagnostic.file = Some(span.file.clone());
                    diagnostic.span = Some(span);
                } else {
                    diagnostic.related_spans.push(span);
                }
            }
        }
        if diagnostic.span.is_some() {
            errors.push(diagnostic);
        }
    }
    Ok(errors)
}

#[tokio::test]
async fn real_wf4_library_index_borrow_context_and_workspace_effects() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let root = &sandbox.0.join("bench");
    let external = &sandbox.0.join("locked-api");
    package(
        external,
        "locked-api",
        "",
        r#"
pub trait ReplayCodec { fn describe(&self) -> usize; }
pub fn hidden() { unsafe { std::env::set_var("VAR", "1"); } }
"#,
    )?;
    package(
        &root.join("vendor/foreign"),
        "foreign",
        "",
        r#"
pub fn hidden() { println!("outside"); }
"#,
    )?;
    package(
        &root.join("member"),
        "member",
        "",
        r#"
pub fn step() {
    let _ = std::fs::read("file");
    let _ = std::env::var("USER");
    let _ = std::net::TcpListener::bind("127.0.0.1:0");
}
"#,
    )?;
    package(
        root,
        "agent",
        r#"
[workspace]
members = ["member"]
exclude = ["vendor/foreign"]
[dependencies]
locked-api = { path = "../locked-api" }
foreign = { path = "vendor/foreign" }
member = { path = "member" }
"#,
        r#"pub struct Packet { pub text: String, pub count: usize }
impl Packet {
    fn read(&self) -> &String { &self.text }
    fn change(&mut self) { self.count += 1; }
}
pub fn send(p: Packet) -> usize {
    let moved = p;
    p.text.len() + moved.text.len()
}
pub fn update(p: &mut Packet) -> usize {
    let borrowed = p.read();
    p.change();
    borrowed.len()
}
fn require_send<T: Send>(_: T) {}
pub fn schedule() {
    require_send(async {
        let ptr = std::rc::Rc::new(1);
        std::future::ready(()).await;
        drop(ptr);
    });
}
pub fn invoke(p: Packet) -> usize { send(p) }
pub fn entry(n: u32) { if n > 0 { inner(n - 1); } }
fn inner(n: u32) { member::step(); entry(n); }
pub fn via_dep() { foreign::hidden(); locked_api::hidden(); }
pub unsafe fn local_only() {}
"#,
    )?;
    let mut errors = compiler_errors(root)?;
    assert_eq!(errors.len(), 3, "{errors:#?}");
    errors.push(errors[0].clone());
    let backend = RustAnalyzerBackend::new(LspBackendConfig {
        request_timeout_ms: 45_000,
        ..Default::default()
    });
    let id = "workspace";
    let toolchain = sandbox.launcher("exec rust-analyzer")?;
    backend
        .ensure_started(id, root, &toolchain, &env("p1.pid"))
        .await?;
    let file = Path::new("src/lib.rs");
    let outline = backend.outline(id, root, file).await?;
    assert_eq!(backend.state(id).await, SemanticState::Ready);

    // Model a replay think interval, not a first search to warm the index.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let start = Instant::now();
    let hits = backend
        .search_api(id, root, "ReplayCodec", true, 50)
        .await?;
    let latency = start.elapsed();
    eprintln!("first WF-4 search including dependencies: {latency:?}");
    let max_latency_ms = if std::env::var_os("CI").is_some() {
        1_500
    } else {
        400
    };
    assert!(
        latency < Duration::from_millis(max_latency_ms),
        "expected < {max_latency_ms}ms, got {latency:?}"
    );
    assert!(
        hits.iter()
            .any(|s| s.name == "ReplayCodec" && Path::new(&s.file).starts_with(external))
    );
    assert!(
        backend
            .search_api(id, root, "ReplayCodec", false, 50)
            .await?
            .is_empty()
    );
    assert!(
        backend
            .search_api(id, root, "VecDeque", true, 5)
            .await?
            .iter()
            .any(|s| s.name == "VecDeque")
    );

    let start = Instant::now();
    backend.enrich_diagnostics(id, root, &mut errors).await?;
    eprintln!(
        "three real compiler errors enriched in {:?}",
        start.elapsed()
    );
    assert!(start.elapsed() < Duration::from_millis(250));
    assert!(errors.last().unwrap().semantic_context.is_none());
    let context = |name: &str| {
        errors
            .iter()
            .filter_map(|d| d.semantic_context.as_ref())
            .find(|ctx| ctx.enclosing_symbol.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name}: {errors:#?}"))
    };
    let moved = context("send");
    assert!(errors.iter().any(|d| d.code.as_deref() == Some("E0382")));
    assert!(
        moved
            .involved_types
            .iter()
            .any(|t| t.contains("struct Packet") && t.contains("text: String")),
        "{moved:?}"
    );
    assert_eq!(moved.callers_count, Some(1));
    let borrow = context("update");
    assert!(errors.iter().any(|d| d.code.as_deref() == Some("E0502")));
    for signature in ["fn read(&self)", "fn change(&mut self)"] {
        assert!(
            borrow
                .conflicting_signatures
                .iter()
                .any(|s| s.contains(signature)),
            "{borrow:?}"
        );
    }
    assert_eq!(context("schedule").await_points, [19]);

    let effects = backend
        .inspect_effects(id, root, file, None, None, Some("entry"), None)
        .await?;
    assert_eq!(effects.target, "entry");
    assert_eq!(
        effects.effects,
        [EffectTag::Fs, EffectTag::Net, EffectTag::Env]
    );
    assert!(
        effects
            .sources
            .iter()
            .all(|s| s.location.starts_with("member/src/lib.rs:"))
    );
    assert!(
        effects
            .completeness_flags
            .contains(&EffectCompleteness::ExactWithinWorkspace)
    );
    assert!(!effects.direct_unsafe);
    let entry = outline.iter().find(|s| s.name == "entry").unwrap();
    let by_position = backend
        .inspect_effects(
            id,
            root,
            file,
            Some(entry.line),
            Some(entry.col),
            None,
            None,
        )
        .await?;
    assert_eq!(by_position.effects, effects.effects);

    let foreign = backend
        .inspect_effects(id, root, file, None, None, Some("via_dep"), None)
        .await?;
    assert!(foreign.effects.is_empty() && !foreign.direct_unsafe);
    assert!(
        foreign
            .completeness_flags
            .contains(&EffectCompleteness::UnlistedDep)
    );
    let all = backend
        .inspect_effects(id, root, file, None, None, None, None)
        .await?;
    assert!(all.direct_unsafe && all.effects.contains(&EffectTag::Net));
    std::os::unix::fs::symlink(external.join(file), root.join("escape.rs"))?;
    for bad in [
        "vendor/foreign/src/lib.rs",
        "../locked-api/src/lib.rs",
        "escape.rs",
    ] {
        assert!(
            backend
                .inspect_effects(id, root, Path::new(bad), None, None, None, None)
                .await
                .is_err()
        );
    }
    backend.stop_worktree(id).await?;
    Ok(())
}

#[tokio::test]
async fn enrichment_skips_unready_workers_and_bounds_an_unresponsive_ready_worker() -> Result<()> {
    let sandbox = Sandbox::new()?;
    fs::write(sandbox.0.join("lib.rs"), "fn f() {}")?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    for (state, health, quiescent, budget_ms) in [
        (SemanticState::Loading, "ok", false, 50),
        (SemanticState::Degraded, "error", true, 50),
        (SemanticState::Ready, "ok", true, 350),
    ] {
        let init = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
        let status = serde_json::json!({"jsonrpc":"2.0","method":"experimental/serverStatus","params":{"health":health,"quiescent":quiescent}}).to_string();
        let toolchain = sandbox.launcher(&format!(
            r#"
            read -r header
            printf 'Content-Length: {}\r\n\r\n%s' '{init}'
            printf 'Content-Length: {}\r\n\r\n%s' '{status}'
            exec sleep 30
            "#,
            init.len(),
            status.len()
        ))?;
        backend
            .ensure_started("slow", &sandbox.0, &toolchain, &env("pid"))
            .await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.state("slow").await != state {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let mut errors = [serde_json::from_value(serde_json::json!({
            "severity":"error", "message":"moved", "code":"E0382",
            "span":{"file":"lib.rs","line_start":1,"line_end":1,"col_start":4,"col_end":5}
        }))?];
        tokio::time::timeout(
            Duration::from_millis(budget_ms),
            backend.enrich_diagnostics("slow", &sandbox.0, &mut errors),
        )
        .await??;
        assert!(errors[0].semantic_context.is_none());
        backend.stop_worktree("slow").await?;
    }
    Ok(())
}

#[tokio::test]
async fn startup_crash_includes_stderr_in_disconnect_error() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    let toolchain = sandbox.launcher("echo 'fatal: broken rust-analyzer startup' >&2\nexit 1\n")?;
    let err = backend
        .ensure_started("crash", &sandbox.0, &toolchain, &env("pid"))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("rust-analyzer disconnected")
            && msg.contains("fatal: broken rust-analyzer startup"),
        "{msg}"
    );
    assert_eq!(backend.state("crash").await, SemanticState::Stopped);
    Ok(())
}
