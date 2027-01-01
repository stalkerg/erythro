//! End-to-end tests: real line framing, watchers and disk snapshots; controlled
//! backends so checks can be paused exactly between the two validation scans.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::backends::*;
use crate::protocol::*;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::{DaemonConfig, DaemonServer};

type Backend<T> = Result<T, BackendError>;
type Env = BTreeMap<String, String>;
const DEADLINE: Duration = Duration::from_secs(5);
const NO_SPECULATION: u64 = 60_000;

struct SelectionInput {
    root: PathBuf,
    env: Env,
    paths: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
enum Enrichment {
    Immediate,
    Slow,
    Error,
}

struct Mock {
    tools: AtomicUsize,
    checks: Mutex<Vec<L2RunRequest>>,
    tests: Mutex<Vec<L3RunRequest>>,
    discoveries: Mutex<Vec<VerifyDiscoverParams>>,
    verifications: Mutex<Vec<L4RunRequest>>,
    verify_artifacts: Mutex<HashSet<ArtifactLane>>,
    selections: Mutex<Vec<SelectionInput>>,
    test_complete: AtomicBool,
    test_no_matches: AtomicBool,
    test_filtered: AtomicBool,
    test_summary: Mutex<TestSummary>,
    scans: Mutex<Vec<Vec<PathBuf>>>,
    hold: AtomicBool,
    permits: Semaphore,
    active_jobs: AtomicUsize,
    peak_jobs: AtomicUsize,
    cancelled: AtomicUsize,
    pss_samples: AtomicUsize,
    pss_hold: watch::Sender<bool>,
    lsp_starts: AtomicUsize,
    lsp_stop: AtomicUsize,
    lsp_hold: watch::Sender<bool>,
    lsp_state: Mutex<SemanticState>,
    lsp_progress: Mutex<Option<SemanticProgress>>,
    progress_calls: Mutex<Vec<WorktreeId>>,
    enrichments: AtomicUsize,
    enrichment: Mutex<Enrichment>,
    sync: Mutex<Vec<Vec<PathBuf>>>,
    refreshes: AtomicUsize,
    refresh_fails: AtomicBool,
    search_results: Mutex<BTreeMap<String, Vec<SymbolItem>>>,
    definitions: Mutex<BTreeMap<(String, u32, u32), LocationItem>>,
    outline_items: Mutex<Vec<SymbolItem>>,
    locations: Mutex<Vec<LocationItem>>,
    semantic_calls: Mutex<Vec<Value>>,
    rename_old_name: Mutex<Option<String>>,
    rename_edits: Mutex<Vec<TextEditItem>>,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            tools: AtomicUsize::default(),
            checks: Mutex::default(),
            tests: Mutex::default(),
            discoveries: Mutex::default(),
            verifications: Mutex::default(),
            verify_artifacts: Mutex::default(),
            selections: Mutex::default(),
            test_complete: AtomicBool::new(true),
            test_no_matches: AtomicBool::new(false),
            test_filtered: AtomicBool::new(false),
            test_summary: Mutex::new(TestSummary {
                passed: 1,
                ..Default::default()
            }),
            scans: Mutex::default(),
            hold: AtomicBool::new(false),
            permits: Semaphore::new(0),
            active_jobs: AtomicUsize::default(),
            peak_jobs: AtomicUsize::default(),
            cancelled: AtomicUsize::default(),
            pss_samples: AtomicUsize::default(),
            pss_hold: watch::Sender::new(false),
            lsp_starts: AtomicUsize::default(),
            lsp_stop: AtomicUsize::default(),
            lsp_hold: watch::Sender::new(false),
            lsp_state: Mutex::new(SemanticState::Stopped),
            lsp_progress: Mutex::default(),
            progress_calls: Mutex::default(),
            enrichments: AtomicUsize::default(),
            enrichment: Mutex::new(Enrichment::Immediate),
            sync: Mutex::default(),
            refreshes: AtomicUsize::default(),
            refresh_fails: AtomicBool::default(),
            search_results: Mutex::default(),
            definitions: Mutex::default(),
            outline_items: Mutex::default(),
            locations: Mutex::default(),
            semantic_calls: Mutex::default(),
            rename_old_name: Mutex::new(Some("old".into())),
            rename_edits: Mutex::default(),
        }
    }
}

impl Mock {
    fn checks(&self) -> usize {
        self.checks.lock().unwrap().len()
    }

    fn record(&self, call: Value) {
        self.semantic_calls.lock().unwrap().push(call);
    }

    fn take_semantic_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.semantic_calls.lock().unwrap())
    }

    fn locations(&self, limit: usize) -> Vec<LocationItem> {
        self.locations
            .lock()
            .unwrap()
            .iter()
            .take(limit)
            .cloned()
            .collect()
    }

    async fn run(&self, jobs: usize, mut cancel: watch::Receiver<bool>) -> Backend<()> {
        assert!(jobs > 0);
        let used = self.active_jobs.fetch_add(jobs, SeqCst) + jobs;
        self.peak_jobs.fetch_max(used, SeqCst);
        let cancelled = if self.hold.load(SeqCst) {
            tokio::select! {
                _ = cancel.wait_for(|stop| *stop) => true,
                permit = self.permits.acquire() => {
                    permit.unwrap().forget();
                    false
                }
            }
        } else {
            *cancel.borrow()
        };
        self.active_jobs.fetch_sub(jobs, SeqCst);
        if cancelled {
            self.cancelled.fetch_add(1, SeqCst);
            Err(BackendError::Cancelled)
        } else {
            Ok(())
        }
    }
}

fn diagnostic(severity: DiagnosticSeverity, message: &str) -> Diagnostic {
    Diagnostic {
        file: Some("src/lib.rs".into()),
        span: None,
        code: None,
        severity,
        message: message.into(),
        provisional: false,
        suggested_fixes: vec![],
        related_spans: vec![],
        semantic_context: None,
    }
}

fn mock_toolchain() -> ToolchainIdentity {
    ToolchainIdentity {
        rustc_path: "rustc".into(),
        cargo_path: "cargo".into(),
        clippy_path: None,
        rust_analyzer_path: None,
        nextest_path: None,
        rustc_version: "mock".into(),
        commit_hash: "sha".into(),
        host: "host".into(),
        sysroot: "sysroot".into(),
    }
}

#[async_trait]
impl CargoBackend for Mock {
    async fn resolve_toolchain(&self, _: &Path, _: &Env) -> Backend<ToolchainIdentity> {
        self.tools.fetch_add(1, SeqCst);
        Ok(mock_toolchain())
    }

    async fn load_metadata(&self, _: &Path, _: &Env) -> Backend<Vec<CrateInfo>> {
        self.tools.fetch_add(1, SeqCst);
        Ok(vec![])
    }

    async fn scan_snapshot(
        &self,
        root: &Path,
        touched: &[PathBuf],
        prev_revision: RevisionId,
        prev_digest: Option<&str>,
    ) -> Backend<WorkspaceSnapshot> {
        self.scans.lock().unwrap().push(touched.to_vec());
        let content_digest = canonical_hash(&fs::read(root.join("src/lib.rs"))?);
        let changed = prev_digest != Some(&content_digest);
        Ok(WorkspaceSnapshot {
            revision_id: prev_revision + u64::from(changed),
            content_digest,
            file_count: 1,
            git_index_locked: root.join(".git/index.lock").exists(),
        })
    }

    async fn run_l2(
        &self,
        req: L2RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> Backend<L2ExecutionResult> {
        self.checks.lock().unwrap().push(req.clone());
        let root = req.spec.manifest_path.parent().unwrap();
        let src = fs::read_to_string(root.join("src/lib.rs"))?;
        self.run(req.jobs, cancel).await?;
        let diagnostics: Vec<_> = src
            .lines()
            .filter_map(|line| {
                if let Some(msg) = line.strip_prefix("error:") {
                    Some(diagnostic(DiagnosticSeverity::Error, msg))
                } else {
                    line.strip_prefix("warning:")
                        .map(|msg| diagnostic(DiagnosticSeverity::Warning, msg))
                }
            })
            .collect();
        let failed = src == "build.fail";
        let status = if failed {
            DiagnosticStatus::BuildError
        } else if diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
        {
            DiagnosticStatus::Failed
        } else {
            DiagnosticStatus::Ok
        };
        let exit_code = Some(if status == DiagnosticStatus::Ok {
            0
        } else {
            101
        });
        let job_id = req.job_id;
        Ok(L2ExecutionResult {
            status,
            diagnostics,
            build_error: failed.then(|| BuildErrorInfo {
                kind: "build_script".into(),
                message: "custom build failed".into(),
                job_id: Some(job_id.clone()),
                exit_code,
                stderr_tail: None,
            }),
            log: BuildLogRecord {
                job_id,
                command: "cargo check".into(),
                exit_code,
                stdout_tail: "start\nfinish".into(),
                stderr_tail: "first\nsecond\nbuild.rs failed\n".into(),
            },
            duration_ms: 14,
        })
    }

    async fn select_affected_packages(
        &self,
        root: &Path,
        env: &Env,
        paths: &[PathBuf],
    ) -> Backend<AffectedSelection> {
        self.selections.lock().unwrap().push(SelectionInput {
            root: root.to_owned(),
            env: env.clone(),
            paths: paths.to_vec(),
        });
        if paths.is_empty() || paths.iter().any(|path| path.ends_with("Cargo.toml")) {
            Ok(AffectedSelection {
                packages: vec![],
                target_args: vec![],
                full_workspace: true,
                reason: "fallback_full_workspace".into(),
                fallback_reason: Some("no safe subset".into()),
            })
        } else if matches!(paths, [path] if path == Path::new("tests/foo.rs")) {
            Ok(AffectedSelection {
                packages: vec!["pkg".into()],
                target_args: vec!["--test".into(), "foo".into()],
                full_workspace: false,
                reason: "affected_targets:pkg:test:foo".into(),
                fallback_reason: None,
            })
        } else {
            Ok(AffectedSelection {
                packages: vec!["base".into(), "consumer".into()],
                target_args: vec![],
                full_workspace: false,
                reason: "changed crates and reverse dependencies".into(),
                fallback_reason: None,
            })
        }
    }

    async fn run_l3(
        &self,
        req: L3RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> Backend<L3ExecutionResult> {
        self.tests.lock().unwrap().push(req.clone());
        self.run(req.jobs, cancel).await?;
        Ok(L3ExecutionResult {
            backend: "mock-nextest".into(),
            complete: self.test_complete.load(SeqCst),
            no_matches: self.test_no_matches.load(SeqCst),
            effective_filtered: self.test_filtered.load(SeqCst),
            selection_reason: Some("filter".into()),
            fallback_reason: None,
            summary: self.test_summary.lock().unwrap().clone(),
            tests: vec![],
            build_error: None,
            log: BuildLogRecord {
                job_id: req.job_id,
                command: "cargo nextest run".into(),
                exit_code: Some(0),
                stdout_tail: "one test passed".into(),
                stderr_tail: String::new(),
            },
        })
    }

    async fn discover_verifiers(
        &self,
        root: &Path,
        env: &Env,
        packages: &[String],
    ) -> Backend<VerifyDiscoverResponse> {
        self.discoveries.lock().unwrap().push(VerifyDiscoverParams {
            ctx: ClientContext {
                root: Some(root.to_owned()),
                env: env.clone(),
                ..Default::default()
            },
            packages: packages.to_vec(),
        });
        Ok(VerifyDiscoverResponse {
            revision_id: 0,
            harnesses: vec![DiscoveredHarness {
                kind: HarnessKind::Proptest,
                package: "base".into(),
                name: "roundtrip".into(),
                file: "src/lib.rs".into(),
                line: 7,
            }],
            miri_candidate_packages: vec!["base".into()],
            ffi_excluded_packages: vec!["bindings".into()],
        })
    }

    async fn run_l4(
        &self,
        req: L4RunRequest,
        cancel: watch::Receiver<bool>,
    ) -> Backend<L4ExecutionResult> {
        self.verifications.lock().unwrap().push(req.clone());
        self.run(req.jobs, cancel).await?;
        let unavailable = req.params.kind == VerifyKind::Mutants;
        let (tool, status, summary) = if unavailable {
            (
                "cargo-mutants",
                VerifyStatus::ToolUnavailable,
                VerifySummary::default(),
            )
        } else {
            self.verify_artifacts.lock().unwrap().insert(req.lane);
            (
                "mock-verifier",
                VerifyStatus::Passed,
                VerifySummary {
                    checked: 1,
                    passed: 1,
                    ..Default::default()
                },
            )
        };
        let mut result = L4ExecutionResult {
            kind: req.params.kind,
            tool: tool.into(),
            status,
            summary,
            findings: vec![],
            install_hint: unavailable.then(|| "cargo install cargo-mutants".into()),
            build_error: None,
            log: BuildLogRecord {
                job_id: req.job_id,
                command: tool.into(),
                exit_code: (!unavailable).then_some(0),
                stdout_tail: "start\nfinish verification".into(),
                stderr_tail: String::new(),
            },
        };
        if req.params.target.as_deref() == Some("failing_property") {
            result.status = VerifyStatus::Failed;
            result.summary.passed = 0;
            result.summary.failed = 1;
            result.log.exit_code = Some(1);
            result.findings.push(VerifyFinding {
                kind: "proptest".into(),
                location: Some("src/lib.rs:7".into()),
                summary: "roundtrip failed".into(),
                counterexample: Some("value = 42".into()),
                seed: Some("abc123".into()),
            });
        }
        Ok(result)
    }

    async fn lane_disk_mb(&self, lane: &ArtifactLane) -> u64 {
        if lane.purpose == LanePurpose::L4Verify
            && !self.verify_artifacts.lock().unwrap().contains(lane)
        {
            return 0;
        }
        12
    }
    async fn gc_lanes(&self, _: &[ArtifactLane]) -> Backend<u64> {
        Ok(0)
    }
    async fn sample_total_pss_mb(&self) -> u64 {
        self.pss_samples.fetch_add(1, SeqCst);
        self.pss_hold
            .subscribe()
            .wait_for(|held| !*held)
            .await
            .unwrap();
        11
    }
}

#[async_trait]
impl SemanticBackend for Mock {
    async fn ensure_started(
        &self,
        _: &str,
        _: &Path,
        _: &ToolchainIdentity,
        _: &Env,
    ) -> Backend<SemanticState> {
        self.lsp_starts.fetch_add(1, SeqCst);
        *self.lsp_state.lock().unwrap() = SemanticState::Loading;
        self.lsp_hold
            .subscribe()
            .wait_for(|held| !*held)
            .await
            .unwrap();
        *self.lsp_state.lock().unwrap() = SemanticState::Ready;
        Ok(SemanticState::Ready)
    }

    async fn state(&self, _: &str) -> SemanticState {
        *self.lsp_state.lock().unwrap()
    }

    async fn progress(&self, id: &str) -> Option<SemanticProgress> {
        self.progress_calls.lock().unwrap().push(id.to_owned());
        self.lsp_progress.lock().unwrap().clone()
    }

    async fn sync_files(&self, _: &str, _: &Path, paths: &[PathBuf]) -> Backend<()> {
        self.sync.lock().unwrap().push(paths.to_vec());
        Ok(())
    }

    async fn refresh_open_documents(&self, id: &str, root: &Path) -> Backend<()> {
        assert_eq!(id, worktree_id_for_path(root));
        self.refreshes.fetch_add(1, SeqCst);
        self.record(json!(["refresh"]));
        if self.refresh_fails.load(SeqCst) {
            return Err(BackendError::SemanticUnavailable("refresh failed".into()));
        }
        Ok(())
    }

    async fn file_diagnostics(&self, _: &str, _: &Path, _: &[PathBuf]) -> Backend<Vec<Diagnostic>> {
        Ok(vec![diagnostic(DiagnosticSeverity::Warning, "from LSP")])
    }

    async fn enrich_diagnostics(
        &self,
        id: &str,
        root: &Path,
        diagnostics: &mut [Diagnostic],
    ) -> Backend<()> {
        assert_eq!(id, worktree_id_for_path(root));
        self.enrichments.fetch_add(1, SeqCst);
        let behavior = *self.enrichment.lock().unwrap();
        match behavior {
            Enrichment::Immediate => {}
            Enrichment::Slow => sleep(DEADLINE).await,
            Enrichment::Error => return Err(BackendError::SemanticUnavailable("offline".into())),
        }
        for diagnostic in diagnostics {
            if diagnostic.severity == DiagnosticSeverity::Error {
                diagnostic.semantic_context = Some(DiagnosticSemanticContext {
                    enclosing_symbol: Some("compute".into()),
                    ..Default::default()
                });
            }
        }
        Ok(())
    }

    async fn inspect_effects(
        &self,
        id: &str,
        root: &Path,
        file: &Path,
        line: Option<u32>,
        col: Option<u32>,
        symbol: Option<&str>,
    ) -> Backend<EffectsInspectResponse> {
        assert_eq!(id, worktree_id_for_path(root));
        self.record(json!(["effects", file, line, col, symbol]));
        assert!(
            self.sync
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains(&file.to_owned())
        );
        Ok(EffectsInspectResponse {
            revision_id: 0,
            target: symbol.unwrap_or("file").into(),
            completeness_flags: vec![EffectCompleteness::DropNotTracked],
            effects: vec![EffectTag::Fs],
            direct_unsafe: false,
            sources: vec![EffectSource {
                tag: "fs".into(),
                location: format!(
                    "{}:{}:{}",
                    file.display(),
                    line.unwrap_or_default(),
                    col.unwrap_or_default()
                ),
                reason: "std::fs::read".into(),
            }],
        })
    }

    async fn outline(&self, _: &str, _: &Path, file: &Path) -> Backend<Vec<SymbolItem>> {
        self.record(json!(["outline", file]));
        Ok(self
            .outline_items
            .lock()
            .unwrap()
            .iter()
            .filter(|item| Path::new(&item.file) == file)
            .cloned()
            .collect())
    }

    async fn search_api(
        &self,
        _: &str,
        _: &Path,
        query: &str,
        include_deps: bool,
        limit: usize,
    ) -> Backend<Vec<SymbolItem>> {
        self.record(json!(["search", query, include_deps, limit]));
        let mut items: Vec<_> = self
            .search_results
            .lock()
            .unwrap()
            .get(query)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| include_deps || !Path::new(&item.file).is_absolute())
            .collect();
        items.truncate(limit);
        Ok(items)
    }

    async fn definition(
        &self,
        _: &str,
        _: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Backend<Option<LocationItem>> {
        Ok(self
            .definitions
            .lock()
            .unwrap()
            .get(&(file.display().to_string(), line, col))
            .cloned())
    }

    async fn symbol_info(
        &self,
        _: &str,
        _: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Backend<ContextSymbolResponse> {
        self.record(json!(["symbol", file, line, col]));
        Ok(ContextSymbolResponse {
            revision_id: 0,
            resolved: None,
            signature: Some("fn symbol()".into()),
            docs: None,
            definition: None,
            callers_count: 2,
        })
    }

    async fn references(
        &self,
        _: &str,
        _: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
    ) -> Backend<Vec<LocationItem>> {
        self.record(json!(["references", file, line, col, limit]));
        Ok(self.locations(limit))
    }

    async fn implementations(
        &self,
        _: &str,
        _: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
    ) -> Backend<Vec<LocationItem>> {
        self.record(json!(["implementations", file, line, col, limit]));
        Ok(self.locations(limit))
    }

    async fn expand_macro(
        &self,
        _: &str,
        _: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Backend<ContextExpandMacroResponse> {
        self.record(json!(["expand_macro", file, line, col]));
        Ok(ContextExpandMacroResponse {
            revision_id: 0,
            resolved: None,
            name: Some("macro".into()),
            expanded: None,
        })
    }

    async fn rename(
        &self,
        id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
    ) -> Backend<ContextRenameResponse> {
        assert_eq!(id, worktree_id_for_path(root));
        self.record(json!(["rename", file, line, col, new_name]));
        assert_eq!(self.state(id).await, SemanticState::Ready);
        assert!(
            self.sync
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains(&file.to_owned())
        );
        let edits = self.rename_edits.lock().unwrap().clone();
        Ok(ContextRenameResponse {
            revision_id: 999,
            resolved: None,
            old_name: self.rename_old_name.lock().unwrap().clone(),
            new_name: new_name.into(),
            applied: false,
            files_changed: edits.iter().map(|e| &e.file).collect::<HashSet<_>>().len(),
            edits,
        })
    }

    async fn stop_worktree(&self, _: &str) -> Backend<()> {
        self.lsp_stop.fetch_add(1, SeqCst);
        *self.lsp_state.lock().unwrap() = SemanticState::Stopped;
        Ok(())
    }

    async fn reap_idle(&self, _: u64, _: usize) -> usize {
        0
    }
}

#[derive(Default)]
struct FakeDocs {
    calls: Mutex<Vec<Value>>,
    invalidations: Mutex<Vec<(PathBuf, Vec<PathBuf>)>>,
}

impl FakeDocs {
    fn record(
        &self,
        method: &str,
        root: Option<&Path>,
        env: &Env,
        toolchain: Option<&ToolchainIdentity>,
        args: Value,
    ) {
        self.calls.lock().unwrap().push(json!({
            "method": method, "root": root, "env": env, "toolchain": toolchain, "args": args,
        }));
    }

    fn take_call(&self) -> Value {
        let mut calls = self.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap()
    }
}

#[async_trait]
impl DocsBackend for FakeDocs {
    async fn capabilities(
        &self,
        root: Option<&Path>,
        env: &Env,
        trusted: bool,
        toolchain: Option<&ToolchainIdentity>,
        include_self: bool,
        include_rust: bool,
    ) -> Backend<DocsCapabilitiesResponse> {
        self.record(
            "docs.capabilities",
            root,
            env,
            toolchain,
            json!({"trusted": trusted, "include_self": include_self, "include_rust": include_rust}),
        );
        Ok(DocsCapabilitiesResponse {
            erythro_version: "mock".into(),
            trusted,
            revision_id: 999,
            capabilities: vec![],
            verdict_rules: vec![],
            host_tools: vec![],
            rust: None,
        })
    }

    async fn list_crates(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        include_deps: bool,
        include_std: bool,
    ) -> Backend<DocsCratesResponse> {
        self.record(
            "docs.crates",
            Some(root),
            env,
            Some(toolchain),
            json!({"include_deps": include_deps, "include_std": include_std}),
        );
        Ok(DocsCratesResponse {
            revision_id: 999,
            workspace: vec![],
            dependencies: vec![],
            stdlib: vec![],
            rust_src_available: false,
            rust_src_hint: None,
        })
    }

    async fn get_item(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        path: &str,
        max_children: usize,
        include_full_docs: bool,
    ) -> Backend<DocsItemResponse> {
        self.record(
            "docs.item",
            Some(root),
            env,
            Some(toolchain),
            json!({"path": path, "max_children": max_children, "include_full_docs": include_full_docs}),
        );
        Ok(DocsItemResponse {
            revision_id: 999,
            found: false,
            item: None,
            suggestions: vec![],
            note: None,
        })
    }

    async fn get_items(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        paths: &[String],
        max_children: usize,
        include_full_docs: bool,
    ) -> Backend<DocsItemsResponse> {
        self.record(
            "docs.items",
            Some(root),
            env,
            Some(toolchain),
            json!({"paths":paths, "max_children":max_children, "include_full_docs":include_full_docs}),
        );
        Ok(DocsItemsResponse {
            revision_id: 999,
            items: paths
                .iter()
                .map(|path| DocsItemsEntry {
                    path: path.clone(),
                    found: false,
                    item: None,
                    suggestions: vec![],
                    note: Some("mock miss".into()),
                })
                .collect(),
        })
    }

    async fn search(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        query: &str,
        crate_name: Option<&str>,
        include_deps: bool,
        include_std: bool,
        limit: usize,
    ) -> Backend<DocsSearchResponse> {
        self.record(
            "docs.search",
            Some(root),
            env,
            Some(toolchain),
            json!({
                "query": query, "crate_name": crate_name, "include_deps": include_deps,
                "include_std": include_std, "limit": limit,
            }),
        );
        Ok(DocsSearchResponse {
            revision_id: 999,
            query: query.into(),
            hits: vec![],
            note: None,
        })
    }

    async fn invalidate_paths(&self, root: &Path, paths: &[PathBuf]) {
        self.invalidations
            .lock()
            .unwrap()
            .push((root.to_owned(), paths.to_vec()));
    }
}

async fn eventually(mut condition: impl FnMut() -> bool) {
    timeout(DEADLINE, async {
        while !condition() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition was not met");
}

#[derive(Clone)]
struct Client {
    root: PathBuf,
    socket: PathBuf,
}

impl Client {
    fn edit(&self, text: &str) {
        fs::write(self.root.join("src/lib.rs"), text).unwrap();
    }

    async fn rpc(&self, method: &str, mut params: Value) -> RpcResponse {
        if params.get("root").is_none() && params.get("cwd").is_none() {
            params["root"] = json!(self.root);
        }
        let request = RpcRequest::new("test", method, params);
        let mut stream = UnixStream::connect(&self.socket).await.unwrap();
        stream
            .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        timeout(DEADLINE, BufReader::new(stream).read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let response: RpcResponse = serde_json::from_str(&line).unwrap();
        assert_eq!(response.id, "test");
        response
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        let response = self.rpc(method, params).await;
        assert!(response.error.is_none(), "{method}: {:?}", response.error);
        response.result.unwrap()
    }

    fn start(&self, method: &'static str, params: Value) -> JoinHandle<RpcResponse> {
        let client = self.clone();
        tokio::spawn(async move { client.rpc(method, params).await })
    }

    async fn trust(&self) {
        assert_eq!(
            self.call("workspace.trust", json!({})).await["trusted"],
            true
        );
    }

    async fn check(&self, params: Value) -> Value {
        self.call("diagnostics.get", params).await
    }

    async fn idle(&self) {
        timeout(DEADLINE, async {
            while self.call("workspace.status", json!({})).await["active_jobs"] != json!([]) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}

struct Fixture {
    dir: PathBuf,
    config: DaemonConfig,
    client: Client,
    mock: Arc<Mock>,
    docs: Arc<FakeDocs>,
    server: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Fixture {
    async fn launch(debounce_ms: u64) -> Self {
        Self::launch_with(DaemonConfig {
            debounce_ms,
            prewarm_semantic: false,
            auto_trust: false,
            trusted_dirs: vec![],
            ..Default::default()
        })
        .await
    }

    async fn launch_with(config: DaemonConfig) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::var_os("TMPDIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"))
            .join(format!(
                "erythro-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, SeqCst)
            ));
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let config = DaemonConfig {
            socket_path: dir.join("run/test.sock"),
            trust_file: dir.join("config/trusted.json"),
            global_cpu_budget: 4,
            ..config
        };
        let mut fixture = Self {
            client: Self::client(&dir, "first", &config.socket_path),
            config,
            dir,
            mock: Arc::new(Mock::default()),
            docs: Arc::new(FakeDocs::default()),
            server: None,
        };
        fixture.start().await;
        fixture
    }

    fn client(dir: &Path, name: &str, socket: &Path) -> Client {
        let root = dir.join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let client = Client {
            root,
            socket: socket.to_path_buf(),
        };
        client.edit("initial");
        client
    }

    fn daemon(&self) -> DaemonServer {
        DaemonServer::new(
            self.config.clone(),
            self.mock.clone(),
            self.mock.clone(),
            self.docs.clone(),
        )
    }

    async fn start(&mut self) {
        self.server = Some(tokio::spawn(self.daemon().run()));
        timeout(DEADLINE, async {
            while UnixStream::connect(&self.client.socket).await.is_err() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn stop(&mut self) {
        assert_eq!(
            self.client.call("daemon.shutdown", json!({})).await["ok"],
            true
        );
        timeout(DEADLINE, self.server.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!self.client.socket.exists());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
        }
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

mod checks_tests_verify;
mod context_rename;
mod trust_docs;
