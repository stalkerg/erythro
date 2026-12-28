//! End-to-end tests: real line framing, watchers and disk snapshots; controlled
//! backends so checks can be paused exactly between the two validation scans.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use erythro_protocol::*;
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
    async fn resolve_workspace_root(&self, path: &Path) -> Backend<PathBuf> {
        self.tools.fetch_add(1, SeqCst);
        Ok(path.to_owned())
    }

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
                job_id: job_id.clone(),
                command: "cargo check".into(),
                exit_code,
                stdout_tail: "start\nfinish".into(),
                stderr_tail: "first\nsecond\nbuild.rs failed\n".into(),
            },
            job_id,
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
            job_id: req.job_id.clone(),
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
            job_id: req.job_id.clone(),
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
        let mut items = self
            .search_results
            .lock()
            .unwrap()
            .get(query)
            .cloned()
            .unwrap_or_default();
        items.truncate(limit);
        Ok(items)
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
        DaemonServer::new(self.config.clone(), self.mock.clone(), self.mock.clone())
            .with_docs(self.docs.clone())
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

#[tokio::test]
async fn trust_is_canonical_persistent_and_required_for_all_execution() {
    let mut fixture = Fixture::launch(25).await;
    let c = fixture.client.clone();
    for method in ["workspace.overview", "workspace.status"] {
        assert_eq!(c.call(method, json!({})).await["trusted"], false);
    }
    for params in [json!({}), json!({"min_level":"L1"})] {
        let blocked = c.check(params).await;
        assert_eq!(blocked["status"], "untrusted_workspace");
        assert_eq!(blocked["authoritative"], false);
    }
    for method in ["tests.run", "context.outline"] {
        let response = c.rpc(method, json!({"path":"src/lib.rs"})).await;
        assert_eq!(response.error.unwrap().code, -32002);
    }
    c.edit("changed");
    sleep(Duration::from_millis(75)).await;
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert_eq!(fixture.mock.checks(), 0);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());

    let alias = fixture.dir.join("alias");
    symlink(&c.root, &alias).unwrap();
    let trust = c.call("workspace.trust", json!({"root":alias})).await;
    assert_eq!(trust["root"], json!(c.root));
    let roots: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(&fixture.config.trust_file).unwrap()).unwrap();
    assert_eq!(roots, std::slice::from_ref(&c.root));
    assert_eq!(c.check(json!({})).await["status"], "ok");
    fixture.stop().await;
    fixture.start().await;
    let overview = c
        .call("workspace.overview", json!({"cwd":c.root.join("src")}))
        .await;
    assert_eq!(overview["trusted"], true);
    assert_eq!(overview["toolchain_identity"]["rustc_version"], "mock");

    fixture.mock.hold.store(true, SeqCst);
    assert_eq!(c.check(json!({"wait_ms":10})).await["status"], "timeout");
    eventually(|| fixture.mock.checks() == 2).await;
    c.call("workspace.trust", json!({"trusted":false})).await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(c.check(json!({})).await["status"], "untrusted_workspace");
    c.edit("after revoke");
    sleep(Duration::from_millis(75)).await;
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn workspace_reports_live_semantic_progress_only_for_trusted_sessions() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let methods = ["workspace.status", "workspace.overview"];
    let progress = SemanticProgress {
        stage: Some("Indexing".into()),
        message: Some("crate 3/4".into()),
        percentage: Some(75),
        active_tasks: 1,
        quiescent: Some(false),
        health: Some("ok".into()),
        elapsed_ms: 1234,
    };
    *mock.lsp_state.lock().unwrap() = SemanticState::Loading;
    *mock.lsp_progress.lock().unwrap() = Some(progress.clone());
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert_eq!(response["trusted"], false);
        assert!(response.get("semantic_progress").is_none());
    }
    assert!(mock.progress_calls.lock().unwrap().is_empty());

    c.trust().await;
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert_eq!(response["semantic_progress"], json!(progress));
    }
    let id = worktree_id_for_path(&c.root);
    assert_eq!(*mock.progress_calls.lock().unwrap(), [id.clone(), id]);
    *mock.lsp_progress.lock().unwrap() = None;
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert!(response.get("semantic_progress").is_none());
    }
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

fn prewarm_config() -> DaemonConfig {
    DaemonConfig {
        prewarm_semantic: true,
        debounce_ms: NO_SPECULATION,
        ..Default::default()
    }
}

#[tokio::test]
async fn explicit_member_roots_are_rejected_before_trust_or_tool_execution() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = &fixture.client;
    let member = Fixture::client(&c.root, "crates/first", &c.socket);
    fs::write(
        c.root.join("Cargo.toml"),
        "[ workspace ]\nmembers = ['crates/*', 'crates/first']\nexclude = ['crates/first']\n",
    )
    .unwrap();
    fs::write(
        member.root.join("Cargo.toml"),
        "[package]\nname = 'first'\ndescription = '''\n[workspace]\n'''\n",
    )
    .unwrap();
    // A nested .git directory and a literal member also listed in exclude
    // must not turn a package into an independent workspace.
    for method in [
        "workspace.trust",
        "workspace.status",
        "diagnostics.get",
        "docs.capabilities",
    ] {
        let err = member.rpc(method, json!({})).await.error.unwrap();
        assert!(err.message.contains("Cargo workspace root"), "{err:?}");
        assert!(
            err.message
                .contains(&format!("--root {}", c.root.display()))
        );
    }
    let nested = member
        .rpc("workspace.trust", json!({"root":member.root.join("src")}))
        .await;
    assert!(
        nested
            .error
            .unwrap()
            .message
            .contains(&format!("--root {}", c.root.display()))
    );
    assert!(!fixture.config.trust_file.exists());
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_package_workspace_is_checked_even_outside_the_ancestor_chain() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let parent = Fixture::client(&fixture.dir, "parent #1", &c.socket);
    for text in [
        "[package]\nname = 'first'\nworkspace = \"../parent #1\" # not an ancestor\n",
        "package.name = 'first'\npackage.workspace = '../parent #1'\n",
        "package = { name = 'first', authors = ['a', 'b'], workspace = '../parent #1' }\n",
    ] {
        fs::write(c.root.join("Cargo.toml"), text).unwrap();
        let error = c.rpc("workspace.trust", json!({})).await.error.unwrap();
        assert!(
            error.message.contains(&parent.root.display().to_string()),
            "{error:?}"
        );
    }
    assert!(!fixture.config.trust_file.exists());
    // Old grants can still be revoked without trusting the real workspace.
    fs::create_dir_all(fixture.config.trust_file.parent().unwrap()).unwrap();
    fs::write(&fixture.config.trust_file, json!([c.root]).to_string()).unwrap();
    assert!(c.rpc("diagnostics.get", json!({})).await.error.is_some());
    c.call("workspace.trust", json!({"trusted":false})).await;
    let roots: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(&fixture.config.trust_file).unwrap()).unwrap();
    assert!(roots.is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn excluded_packages_and_nested_workspaces_can_be_trusted_independently() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let excluded = Fixture::client(&c.root, "crates/alone #1", &c.socket);
    let nested = Fixture::client(&c.root, "nested", &c.socket);
    fs::write(
        c.root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\n 'other', # comment\n \"crates/alone #1\",\n]\n",
    )
    .unwrap();
    fs::write(
        excluded.root.join("Cargo.toml"),
        "[package]\nname='alone'\n",
    )
    .unwrap();
    for independent in [&excluded, &nested] {
        independent.trust().await;
        assert_eq!(independent.check(json!({})).await["status"], "ok");
    }
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_during_prewarm_stops_before_toolchain_resolution() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.pss_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| mock.pss_samples.load(SeqCst) == 1).await;
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    mock.pss_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_during_startup_reaps_the_late_worker_without_a_pull() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.lsp_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    mock.lsp_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);
    fixture.stop().await;
}

#[tokio::test]
async fn prewarm_runs_in_background_only_on_trust_and_reopening_a_trusted_tree() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = fixture.client.clone();
    let mock = fixture.mock.clone();
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(mock.pss_samples.load(SeqCst), 0);
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);

    // Both RPCs must finish even while the worker is starting.
    mock.lsp_hold.send_replace(true);
    c.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    c.trust().await;
    mock.lsp_hold.send_replace(false);
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Ready).await;
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    assert_eq!(mock.pss_samples.load(SeqCst), 1);
    fixture.stop().await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);

    fixture.start().await;
    assert_eq!(c.call("workspace.status", json!({})).await["trusted"], true);
    eventually(|| mock.lsp_starts.load(SeqCst) == 2).await;
    // A normal status pull must not restart a worker reaped while idle.
    *mock.lsp_state.lock().unwrap() = SemanticState::Stopped;
    c.call("workspace.status", json!({})).await;
    assert_eq!(mock.lsp_starts.load(SeqCst), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn prewarm_respects_memory_and_worker_budgets_before_resolving_tools() {
    // The mock reports 11 MiB, above the first budget and at the second threshold.
    for budget in [12, 15] {
        let mut fixture = Fixture::launch_with(DaemonConfig {
            max_pss_mb: budget,
            ..prewarm_config()
        })
        .await;
        fixture.client.trust().await;
        eventually(|| fixture.mock.pss_samples.load(SeqCst) == 1).await;
        assert_eq!(fixture.mock.tools.load(SeqCst), 0);
        assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
        fixture.stop().await;
    }
    let mut fixture = Fixture::launch_with(DaemonConfig {
        max_semantic_workers: 0,
        ..prewarm_config()
    })
    .await;
    fixture.client.trust().await;
    fixture.stop().await;
    assert_eq!(fixture.mock.pss_samples.load(SeqCst), 0);
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
}

#[tokio::test]
async fn revocation_during_prewarm_stops_even_a_late_worker() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.lsp_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    fixture
        .client
        .call("workspace.trust", json!({"trusted":false}))
        .await;
    assert_eq!(mock.lsp_stop.load(SeqCst), 1);
    // Simulate ensure_started publishing a worker after the first stop.
    mock.lsp_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 2).await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn docs_capabilities_never_probes_cargo_without_a_trusted_manifest() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    // Even an explicitly trusted directory is not a Cargo workspace by itself.
    let outside = fixture.dir.join("outside");
    fs::create_dir_all(outside.join(".git")).unwrap();
    c.call("workspace.trust", json!({"root": outside})).await;
    for (cwd, root) in [
        (c.root.join("src"), Some(&c.root)),
        (outside.clone(), None),
        (outside.join("missing"), None),
    ] {
        let response = c
            .call(
                "docs.capabilities",
                json!({"cwd": cwd, "env": {"CC": "clang"}, "include_self": false}),
            )
            .await;
        assert_eq!(response["trusted"], false);
        assert_eq!(response["revision_id"], 0);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": "docs.capabilities", "root": root, "env": {"CC": "clang"},
                "toolchain": null,
                "args": {"trusted": false, "include_self": false, "include_rust": true},
            })
        );
    }
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn trusted_docs_capabilities_resolves_the_toolchain_and_stamps_each_snapshot() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    for revision in 1..=2 {
        c.edit(&format!("revision {revision}"));
        let include_rust = revision == 1;
        let response = c
            .call(
                "docs.capabilities",
                json!({"cwd": c.root.join("src"), "env": {"CC": "clang"}, "include_rust": include_rust}),
            )
            .await;
        assert_eq!(response["trusted"], true);
        assert_eq!(response["revision_id"], revision);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": "docs.capabilities", "root": c.root, "env": {"CC": "clang"},
                "toolchain": mock_toolchain(),
                "args": {"trusted": true, "include_self": true, "include_rust": include_rust},
            })
        );
    }
    c.call("workspace.trust", json!({"trusted": false})).await;
    let revoked = c.call("docs.capabilities", json!({})).await;
    assert_eq!(revoked["trusted"], false);
    assert_eq!(revoked["revision_id"], 0);
    assert!(fixture.docs.take_call()["toolchain"].is_null());
    assert_eq!(fixture.mock.tools.load(SeqCst), 2);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 2);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn docs_queries_require_trust_and_forward_arguments_at_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let requests = [
        (
            "docs.crates",
            json!({"include_deps": false, "include_std": true}),
        ),
        (
            "docs.item",
            json!({"path": "pkg::Thing", "max_children": 3, "include_full_docs": true}),
        ),
        (
            "docs.items",
            json!({"paths": ["pkg::Thing", "pkg::Other"], "max_children": 4, "include_full_docs": true}),
        ),
        (
            "docs.search",
            json!({
                "query": "sender", "crate_name": "std", "include_deps": false,
                "include_std": true, "limit": 7,
            }),
        ),
    ];
    for (method, args) in &requests {
        let error = c.rpc(method, args.clone()).await.error.unwrap();
        assert_eq!(error.code, -32002);
        assert!(error.message.starts_with("untrusted_workspace"));
    }
    assert!(fixture.docs.calls.lock().unwrap().is_empty());
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);

    c.trust().await;
    for (index, (method, args)) in requests.into_iter().enumerate() {
        c.edit(method);
        let mut params = args.clone();
        params["env"] = json!({"CC": "clang"});
        params["cwd"] = json!(c.root.join("src"));
        let response = c.call(method, params).await;
        assert_eq!(response["revision_id"], index + 1);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": method, "root": c.root, "env": {"CC": "clang"},
                "toolchain": mock_toolchain(), "args": args,
            })
        );
    }
    c.call("docs.crates", json!({"include_std": false})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"include_deps": true, "include_std": false})
    );
    c.call("docs.item", json!({"path": "pkg"})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"path": "pkg", "max_children": 60, "include_full_docs": false})
    );
    let batch = c.call("docs.items", json!({"paths":["foo","bar"]})).await;
    assert_eq!(batch["revision_id"], 4);
    assert_eq!(
        batch["items"],
        json!([
            {"path":"foo", "found":false, "note":"mock miss"},
            {"path":"bar", "found":false, "note":"mock miss"}
        ])
    );
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"paths":["foo","bar"], "max_children":60, "include_full_docs":false})
    );
    c.call("docs.search", json!({"query": "send"})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({
            "query": "send", "crate_name": null, "include_deps": true,
            "include_std": false, "limit": 20,
        })
    );
    assert_eq!(fixture.mock.tools.load(SeqCst), 8);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 8);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn watcher_invalidates_docs_without_a_client_pull() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    c.call("docs.item", json!({"path": "pkg"})).await;
    c.edit("new docs");
    let path = c.root.join("src/lib.rs");
    eventually(|| {
        fixture
            .docs
            .invalidations
            .lock()
            .unwrap()
            .iter()
            .any(|(root, paths)| *root == c.root && paths.contains(&path))
    })
    .await;
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_edits_invalidate_only_distinct_workspace_docs_inputs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    c.check(json!({"touched_paths": [
        "src/deleted.rs", "Cargo.lock", "member/Cargo.toml", c.root.join("Cargo.lock"),
        "README.md", "../another.rs", fixture.dir.join("another.rs"),
    ]}))
    .await;
    assert_eq!(
        *fixture.docs.invalidations.lock().unwrap(),
        [(
            c.root.clone(),
            vec![
                c.root.join("Cargo.lock"),
                c.root.join("member/Cargo.toml"),
                c.root.join("src/deleted.rs"),
            ]
        )]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn docs_pull_revalidates_a_changed_snapshot_even_without_watcher_hints() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({"path": "pkg"});
    c.trust().await;
    assert_eq!(c.call("docs.item", params.clone()).await["revision_id"], 1);
    c.call("workspace.trust", json!({"trusted": false})).await;
    c.edit("edited while the watcher was stopped");
    c.trust().await;
    assert_eq!(c.call("docs.item", params).await["revision_id"], 2);
    assert_eq!(
        *fixture.docs.invalidations.lock().unwrap(),
        [(c.root.clone(), vec![])]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn speculative_checks_debounce_ignore_outputs_and_wait_for_git() {
    let mut fixture = Fixture::launch(35).await;
    let c = &fixture.client;
    let params = json!({"env":{"CC":"clang"}});
    c.call("workspace.trust", params.clone()).await;
    for name in [".git", "target", ".erythro", "src/target"] {
        let ignored = c.root.join(name);
        fs::create_dir_all(&ignored).unwrap();
        fs::write(ignored.join("ignored.rs"), "ignored").unwrap();
    }
    sleep(Duration::from_millis(110)).await;
    assert_eq!(fixture.mock.checks(), 0);
    let lock = c.root.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    for index in 0..10 {
        c.edit(&format!("edit {index}"));
    }
    sleep(Duration::from_millis(110)).await;
    assert_eq!(fixture.mock.checks(), 0);
    fs::remove_file(lock).unwrap();
    eventually(|| fixture.mock.checks() == 1).await;
    c.idle().await;
    let cached = c.check(params).await;
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["authoritative"], true);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    let check = fixture.mock.checks.lock().unwrap()[0].clone();
    assert_eq!(check.spec.command, CheckCommand::Check);
    assert_eq!(check.spec.lockfile_mode, LockfileMode::Locked);
    assert_eq!(check.env["CC"], "clang");
    assert!(check.spec.workspace);
    assert!(
        fixture
            .mock
            .scans
            .lock()
            .unwrap()
            .iter()
            .any(|paths| paths.contains(&c.root.join("src/lib.rs")))
    );
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_stops_speculation_and_drains_active_jobs_without_a_pull() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    let mock = &fixture.mock;
    mock.hold.store(true, SeqCst);
    c.check(json!({"wait_ms":10})).await;
    eventually(|| mock.active_jobs.load(SeqCst) > 0).await;
    let tools = mock.tools.load(SeqCst);
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    c.edit("trigger speculative check");
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(mock.cancelled.load(SeqCst), 1);
    assert_eq!(mock.active_jobs.load(SeqCst), 0);
    assert_eq!(mock.tools.load(SeqCst), tools);
    assert_eq!(mock.checks(), 1);
    fixture.stop().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn future_mtime_does_not_supersede_subsequent_checks() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    let file = fs::File::open(c.root.join("src/lib.rs")).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    // Wait for the FSEvents notification before starting the next check.
    eventually(|| fixture.mock.checks() > 0).await;
    c.idle().await;
    assert_eq!(c.check(json!({"force_refresh":true})).await["status"], "ok");
    fixture.stop().await;
}

#[tokio::test]
async fn deny_warnings_changes_the_compiler_flags_and_the_cached_spec() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    for command in ["check", "clippy"] {
        let base = c.check(json!({"command":command})).await;
        let params = json!({"command":command, "deny_warnings":true});
        let strict = c.check(params.clone()).await;
        assert_eq!(strict["from_cache"], false);
        assert_ne!(base["check_spec_id"], strict["check_spec_id"]);
        let mut spec = fixture
            .mock
            .checks
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .spec
            .clone();
        assert_eq!(spec.compiler_flags, ["-Dwarnings"]);
        assert_eq!(strict["check_spec_id"], spec.id());
        spec.compiler_flags.clear();
        assert_eq!(base["check_spec_id"], spec.id());
        assert_eq!(c.check(params).await["job_id"], strict["job_id"]);
        assert_eq!(
            c.check(json!({"command":command})).await["job_id"],
            base["job_id"]
        );
    }
    fixture.stop().await;
}

#[tokio::test]
async fn cache_and_force_refresh_are_exact_per_spec_and_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let base = c.check(json!({})).await;
    assert_eq!(base["from_cache"], false);
    assert_eq!(base["source"], "L2");
    let variants = [
        json!({"command":"clippy"}),
        json!({"features":["a"]}),
        json!({"no_default_features":true}),
        json!({"target_kinds":"tests"}),
        json!({"all_targets":true}),
        json!({"target_triple":"host"}),
        json!({"packages":["leaf"]}),
        json!({"workspace":false}),
        json!({"env":{"RUSTFLAGS":"-Dwarnings"}}),
        json!({"lockfile_mode":"frozen"}),
    ];
    for params in &variants {
        let result = c.check(params.clone()).await;
        assert_eq!(result["from_cache"], false, "{params}");
        assert_ne!(result["check_spec_id"], base["check_spec_id"]);
        assert_eq!(c.check(params.clone()).await["from_cache"], true);
    }
    assert_eq!(fixture.mock.checks(), variants.len() + 1);
    assert_eq!(c.check(json!({})).await["job_id"], base["job_id"]);
    let refresh = c.check(json!({"force_refresh":true})).await;
    assert_eq!(refresh["from_cache"], false);
    assert_ne!(refresh["job_id"], base["job_id"]);
    c.edit("error:new");
    let next = c.check(json!({"touched_paths":["src/lib.rs"]})).await;
    assert_ne!(next["current_revision"], base["current_revision"]);
    assert_eq!(next["from_cache"], false);
    assert_eq!(next["status"], "failed");
    assert!(
        fixture
            .mock
            .scans
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&PathBuf::from("src/lib.rs"))
    );
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_edit_supersedes_a_green_check_without_poisoning_the_cache() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.edit("error:changed");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    let old = running.await.unwrap().result.unwrap();
    assert_eq!(old["status"], "superseded");
    assert_eq!(old["authoritative"], false);
    assert_ne!(old["current_revision"], old["requested_revision"]);
    let new = c.check(json!({})).await;
    assert_eq!(new["requested_revision"], old["current_revision"]);
    assert_eq!(new["from_cache"], false);
    assert_eq!(new["status"], "failed");
    assert_eq!(new["summary"]["errors"], 1);
    assert_eq!(c.check(json!({})).await["from_cache"], true);
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn retry_superseded_is_opt_in_and_checks_the_new_revision() {
    for retry in [false, true] {
        let mut fixture = Fixture::launch(NO_SPECULATION).await;
        let c = &fixture.client;
        c.edit("error:old");
        c.trust().await;
        fixture.mock.hold.store(true, SeqCst);
        let running = c.start(
            "diagnostics.get",
            json!({"retry_superseded":retry, "touched_paths":["src/deleted.rs"]}),
        );
        eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
        c.edit("warning:updated");
        fixture.mock.hold.store(false, SeqCst);
        fixture.mock.permits.add_permits(1);
        let result = running.await.unwrap().result.unwrap();
        assert_eq!(result["current_revision"], 2);
        if retry {
            assert_eq!(result["status"], "ok");
            assert_eq!(result["authoritative"], true);
            assert_eq!(result["requested_revision"], 2);
            assert_eq!(result["diagnostics"][0]["message"], "updated");
            assert_eq!(fixture.mock.checks(), 2);
            // A deleted path is not retained in the observed file set.
            let deleted = PathBuf::from("src/deleted.rs");
            let scans = fixture.mock.scans.lock().unwrap();
            assert!(scans.iter().all(|paths| paths.contains(&deleted)));
        } else {
            assert_eq!(result["status"], "superseded");
            assert_eq!(result["authoritative"], false);
            assert_eq!(result["requested_revision"], 1);
            assert_eq!(fixture.mock.checks(), 1);
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn retry_superseded_stops_after_a_second_overlapping_edit() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({"retry_superseded":true}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.edit("first edit");
    fixture.mock.permits.add_permits(1);
    eventually(|| fixture.mock.checks() == 2).await;
    c.edit("error:second edit");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    let result = running.await.unwrap().result.unwrap();
    assert_eq!(result["status"], "superseded");
    assert_eq!(result["authoritative"], false);
    assert_eq!(result["requested_revision"], 2);
    assert_eq!(result["current_revision"], 3);
    assert_eq!(
        result["job_id"],
        fixture.mock.checks.lock().unwrap()[1].job_id
    );
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn retry_superseded_skips_short_budgets_and_reports_retry_timeout() {
    for (wait_ms, status, attempts) in [(149, "superseded", 1), (500, "timeout", 2)] {
        let mut fixture = Fixture::launch(NO_SPECULATION).await;
        let c = &fixture.client;
        c.trust().await;
        fixture.mock.hold.store(true, SeqCst);
        let running = c.start(
            "diagnostics.get",
            json!({"retry_superseded":true, "wait_ms":wait_ms}),
        );
        eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
        c.edit("changed");
        // Release only the superseded job. A retry must time out on its own ticket.
        fixture.mock.permits.add_permits(1);
        let result = running.await.unwrap().result.unwrap();
        assert_eq!(result["status"], status);
        assert_eq!(result["authoritative"], false);
        assert_eq!(fixture.mock.checks(), attempts);
        assert_eq!(result["requested_revision"], attempts);
        assert_eq!(result["current_revision"], 2);
        assert_eq!(
            result["job_id"],
            fixture.mock.checks.lock().unwrap()[attempts - 1].job_id
        );
        fixture.stop().await;
    }
}

#[tokio::test]
async fn diagnostic_diff_uses_full_same_spec_history_before_filtering() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:old\nwarning:kept");
    c.trust().await;
    let prev = c.check(json!({"limit":0})).await;
    assert_eq!(prev["diagnostics"], json!([]));
    c.edit("warning:kept\nwarning:new\nerror:beta\nerror:alpha");
    let params =
        json!({"diff_from_revision":prev["requested_revision"],"severity":"error","limit":1});
    let result = c.check(params.clone()).await;
    assert_eq!(
        result["summary"],
        json!({
            "errors":2, "warnings":2, "total_before_limit":2, "truncated":true,
            "added_since_diff":3, "resolved_since_diff":1,
        })
    );
    assert_eq!(result["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(result["diagnostics"][0]["message"], "alpha");
    assert_eq!(c.check(params).await["summary"], result["summary"]);
    let clippy = c
        .check(json!({"command":"clippy","diff_from_revision":prev["requested_revision"]}))
        .await;
    assert!(clippy["summary"]["resolved_since_diff"].is_null());
    assert_eq!(clippy["diagnostics"].as_array().unwrap().len(), 4);
    fixture.stop().await;
}

#[tokio::test]
async fn build_failures_and_test_runs_retain_their_own_log_tails() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("build.fail");
    c.trust().await;
    let failed = c.check(json!({})).await;
    assert_eq!(failed["status"], "build_error");
    assert_eq!(failed["build_error"]["kind"], "build_script");
    let latest = c.call("build.logs", json!({"tail_lines":2})).await;
    assert_eq!(latest["stderr_tail"], "second\nbuild.rs failed");
    assert_eq!(latest["exit_code"], 101);
    let tests = c
        .call(
            "tests.run",
            json!({
                "touched_paths":["src/lib.rs"],"filter":"smoke","features":["extra"],
                "include_doctests":true,"timeout_ms":101,"env":{"CC":"gcc"}
            }),
        )
        .await;
    assert_eq!(tests["summary"]["passed"], 1);
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.spec.command, CheckCommand::Test);
    assert_eq!(request.spec.features, ["extra"]);
    assert_eq!(request.lane.purpose, LanePurpose::L3Test);
    assert_eq!(request.env["CC"], "gcc");
    assert_eq!(request.mode, TestRunMode::Filter);
    assert_eq!(request.timeout_ms, Some(101));
    assert!(request.include_doctests);
    assert_eq!(
        c.call("build.logs", json!({})).await["job_id"],
        tests["job_id"]
    );
    let log = c
        .call(
            "build.logs",
            json!({"job_id":failed["job_id"],"tail_lines":1}),
        )
        .await;
    assert_eq!(log["stderr_tail"], "build.rs failed");
    assert_eq!(log["stdout_tail"], "finish");
    let status = c.call("workspace.status", json!({})).await;
    assert_eq!(status["disk_mb"], 24);
    assert_eq!(status["total_pss_mb"], 11);
    fixture.stop().await;
}

#[tokio::test]
async fn verification_requires_trust_and_discovery_stamps_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({
        "cwd": c.root.join("src"), "packages":["base","bindings"], "env":{"CC":"clang"}
    });
    let blocked = c.rpc("verify.discover", params.clone()).await;
    assert_eq!(blocked.error.unwrap().code, -32002);
    let run = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(run["status"], "untrusted_workspace");
    assert_eq!(run["kind"], "miri");
    assert_eq!(run["tool"], "miri");
    assert_eq!(run["revision_id"], 0);
    assert!(run["job_id"].is_null());
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert!(fixture.mock.discoveries.lock().unwrap().is_empty());
    assert!(fixture.mock.verifications.lock().unwrap().is_empty());

    c.trust().await;
    assert_eq!(c.call("verify.discover", json!({})).await["revision_id"], 1);
    c.edit("new harness");
    let found = c.call("verify.discover", params).await;
    assert_eq!(found["revision_id"], 2);
    assert_eq!(found["harnesses"][0]["kind"], "proptest");
    assert_eq!(found["harnesses"][0]["name"], "roundtrip");
    assert_eq!(found["miri_candidate_packages"], json!(["base"]));
    assert_eq!(found["ffi_excluded_packages"], json!(["bindings"]));
    let request = fixture.mock.discoveries.lock().unwrap()[1].clone();
    assert_eq!(request.ctx.root.as_ref(), Some(&c.root));
    assert_eq!(request.ctx.env["CC"], "clang");
    assert_eq!(request.packages, ["base", "bindings"]);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn verification_uses_an_uncached_lane_and_keeps_logs_and_affected_hints() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = fixture.client.clone();
    c.trust().await;
    let check = c.check(json!({"env":{"CC":"clang"}})).await;
    let params = json!({
        "kind":"harness", "harness_kind":"proptest", "target":"roundtrip",
        "cases":256, "packages":["base"], "timeout_ms":5000,
        "touched_paths":["src/lib.rs"], "env":{"CC":"clang"}
    });
    let result = c.call("verify.run", params.clone()).await;
    assert_eq!(result["revision_id"], check["requested_revision"]);
    assert_eq!(result["status"], "passed");
    assert_eq!(result["kind"], "harness");
    assert_eq!(result["tool"], "mock-verifier");
    assert_eq!(result["summary"]["passed"], 1);
    let request = fixture.mock.verifications.lock().unwrap()[0].clone();
    assert_eq!(request.root, c.root);
    assert_eq!(request.job_id, result["job_id"]);
    assert_eq!(request.lane.purpose, LanePurpose::L4Verify);
    assert_eq!(request.lane.worktree_id, worktree_id_for_path(&c.root));
    let check_lane = fixture.mock.checks.lock().unwrap()[0].lane.clone();
    assert_eq!(request.lane.toolchain_id, check_lane.toolchain_id);
    assert_eq!(request.env["CC"], "clang");
    assert_eq!(request.params.harness_kind, Some(HarnessKind::Proptest));
    assert_eq!(request.params.target.as_deref(), Some("roundtrip"));
    assert_eq!(request.params.cases, Some(256));
    assert_eq!(request.params.packages, ["base"]);
    assert_eq!(request.params.timeout_ms, Some(5000));
    let again = c.call("verify.run", params).await;
    assert_ne!(again["job_id"], result["job_id"]);
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 2);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
    let cached = c.check(json!({"env":{"CC":"clang"}})).await;
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["job_id"], check["job_id"]);
    assert_eq!(fixture.mock.checks(), 1);

    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(
        fixture.mock.selections.lock().unwrap()[0]
            .paths
            .contains(&PathBuf::from("src/lib.rs"))
    );
    let log = c
        .call(
            "build.logs",
            json!({"job_id":result["job_id"],"tail_lines":1}),
        )
        .await;
    assert_eq!(log["command"], "mock-verifier");
    assert_eq!(log["stdout_tail"], "finish verification");
    assert_eq!(log["exit_code"], 0);
    let status = c.call("workspace.status", json!({})).await;
    assert_eq!(status["disk_mb"], 36);
    assert_eq!(status["lane_states"].as_array().unwrap().len(), 3);

    // The persistent L4 lane is visible even before the next job is admitted.
    fixture.stop().await;
    fixture.start().await;
    let status: WorkspaceStatusResponse =
        serde_json::from_value(c.call("workspace.status", json!({})).await).unwrap();
    let lane = status
        .lane_states
        .iter()
        .find(|s| s.lane == request.lane.dir_name())
        .unwrap();
    assert_eq!(lane.disk_mb, 12);
    assert!(status.active_jobs.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn unavailable_verifier_returns_an_install_hint_without_an_empty_lane() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let run = c
        .call(
            "verify.run",
            json!({"kind":"mutants", "files":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(run["status"], "tool_unavailable");
    assert_eq!(run["tool"], "cargo-mutants");
    assert_eq!(run["install_hint"], "cargo install cargo-mutants");
    assert_eq!(run["summary"]["checked"], 0);
    assert_eq!(
        fixture.mock.verifications.lock().unwrap()[0].params.files,
        [PathBuf::from("src/lib.rs")]
    );
    assert_eq!(
        c.call("build.logs", json!({})).await["job_id"],
        run["job_id"]
    );
    assert_eq!(
        c.call("workspace.status", json!({})).await["lane_states"],
        json!([])
    );
    fixture.stop().await;
}

#[tokio::test]
async fn verification_shares_the_cpu_budget_and_can_be_cancelled_by_job_id() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.check(json!({"wait_ms":10})).await;
    let tests = c.start("tests.run", json!({}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    let running = c.start("verify.run", json!({"kind":"miri"}));
    let lane = timeout(DEADLINE, async {
        loop {
            let status: WorkspaceStatusResponse =
                serde_json::from_value(c.call("workspace.status", json!({})).await).unwrap();
            if let Some(lane) = status
                .lane_states
                .into_iter()
                .find(|s| s.lane.ends_with("-l4"))
            {
                assert_eq!(status.active_jobs.len(), 3);
                break lane;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(lane.disk_mb, 0);
    let job_id = lane.active_job.unwrap();
    assert!(fixture.mock.verifications.lock().unwrap().is_empty());
    fixture.mock.permits.add_permits(1);
    eventually(|| !fixture.mock.verifications.lock().unwrap().is_empty()).await;
    assert_eq!(fixture.mock.verifications.lock().unwrap()[0].job_id, job_id);
    assert_eq!(fixture.mock.peak_jobs.load(SeqCst), 4);
    let cancelled = c.call("job.cancel", json!({"job_id":job_id})).await;
    assert_eq!(cancelled["cancelled"], json!([job_id]));
    assert_eq!(running.await.unwrap().error.unwrap().message, "cancelled");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.mock.permits.add_permits(1);
    assert_eq!(tests.await.unwrap().result.unwrap()["complete"], true);
    c.idle().await;
    fixture.stop().await;
}

#[tokio::test]
async fn revoking_trust_cancels_an_in_flight_verifier_and_clears_its_logs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let finished = c.call("verify.run", json!({"kind":"miri"})).await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.call("workspace.trust", json!({"trusted":false})).await;
    assert_eq!(running.await.unwrap().error.unwrap().message, "cancelled");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(fixture.mock.active_jobs.load(SeqCst), 0);
    let blocked = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(blocked["status"], "untrusted_workspace");
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 2);
    c.trust().await;
    let log = c
        .rpc("build.logs", json!({"job_id":finished["job_id"]}))
        .await;
    assert!(log.error.is_some());
    fixture.stop().await;
}

#[tokio::test]
async fn regression_file_writes_preserve_failed_verification_and_counterexamples() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let regression = c.root.join("proptest-regressions/lib.txt");
    fs::create_dir_all(regression.parent().unwrap()).unwrap();
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start(
        "verify.run",
        json!({"kind":"harness", "harness_kind":"proptest", "target":"failing_property"}),
    );
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    fs::write(&regression, "abc123").unwrap();
    // Ensure the watcher observed the new file, even though the mock digest
    // covers only src/lib.rs. The failure must survive generation validation.
    timeout(DEADLINE, async {
        loop {
            c.call("workspace.status", json!({})).await;
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&regression))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.mock.permits.add_permits(1);
    let result = running.await.unwrap().result.unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["revision_id"], 1);
    assert_eq!(result["summary"]["failed"], 1);
    assert_eq!(result["findings"][0]["counterexample"], "value = 42");
    assert_eq!(result["findings"][0]["seed"], "abc123");
    fixture.stop().await;
}

#[tokio::test]
async fn edits_supersede_both_running_and_queued_verification() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    let queued = c.start(
        "verify.run",
        json!({"kind":"sanitizer","sanitizer":"thread"}),
    );
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    c.edit("changed during verification");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    for job in [running, queued] {
        let stale = job.await.unwrap().result.unwrap();
        assert_eq!(stale["status"], "superseded");
        assert_eq!(stale["revision_id"], 1);
        assert_eq!(stale["summary"]["passed"], 0);
    }
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 1);
    let fresh = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(fresh["revision_id"], 2);
    assert_eq!(fresh["status"], "passed");
    fixture.stop().await;
}

#[tokio::test]
async fn tests_forward_runner_options_and_include_extra_args_in_spec_identity() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let defaults = c.call("tests.run", json!({})).await;
    let configured = c
        .call(
            "tests.run",
            json!({
                "test_threads": 2, "no_hooks": true, "extra_args": ["--skip", "with spaces"]
            }),
        )
        .await;
    assert!(
        c.rpc("tests.run", json!({"test_threads":0}))
            .await
            .error
            .is_some()
    );
    {
        let requests = fixture.mock.tests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].test_threads, None);
        assert!(!requests[0].no_hooks && requests[0].spec.extra_args.is_empty());
        let run = &requests[1];
        assert_eq!(run.test_threads, Some(2));
        assert!(run.no_hooks);
        assert_eq!(run.spec.extra_args, ["--skip", "with spaces"]);
        assert_eq!(configured["check_spec_id"], run.spec.id());
        assert_ne!(defaults["check_spec_id"], configured["check_spec_id"]);
        let mut spec = run.spec.clone();
        spec.extra_args.clear();
        assert_eq!(defaults["check_spec_id"], spec.id());
    }
    fixture.stop().await;
}

#[tokio::test]
async fn affected_tests_select_from_watcher_and_caller_edits_until_full_fallback() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    c.edit("changed");
    // Let speculation drain the actual watcher event before the tests pull.
    eventually(|| fixture.mock.checks() == 1).await;
    c.idle().await;
    c.check(json!({"touched_paths":["src/deleted.rs"]})).await;
    let fast = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "env":{"CC":"clang"}, "touched_paths":["src/caller.rs"]
            }),
        )
        .await;
    assert_eq!(fast["complete"], false);
    assert_eq!(
        fast["selection_reason"],
        "changed crates and reverse dependencies"
    );
    assert!(fast["fallback_reason"].is_null());
    let expected = ["src/caller.rs", "src/deleted.rs", "src/lib.rs"].map(PathBuf::from);
    {
        let selections = fixture.mock.selections.lock().unwrap();
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].root, c.root);
        assert_eq!(selections[0].env["CC"], "clang");
        assert_eq!(selections[0].paths, expected);
    }
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.mode, TestRunMode::Affected);
    assert!(!request.spec.workspace);
    assert_eq!(request.spec.packages, ["base", "consumer"]);
    assert_eq!(fast["check_spec_id"], request.spec.id());

    let full = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "touched_paths":["Cargo.toml"]
            }),
        )
        .await;
    assert_eq!(full["complete"], true);
    assert_eq!(full["selection_reason"], "fallback_full_workspace");
    assert_eq!(full["fallback_reason"], "no safe subset");
    let mut with_manifest = vec![PathBuf::from("Cargo.toml")];
    with_manifest.extend(expected);
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        with_manifest
    );
    let request = fixture.mock.tests.lock().unwrap()[1].clone();
    assert!(request.spec.workspace);
    assert!(request.spec.packages.is_empty());
    assert_eq!(full["check_spec_id"], request.spec.id());
    // Reading a file for navigation is not itself an edit.
    c.call("context.outline", json!({"path":"src/lib.rs"}))
        .await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[2].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn passing_affected_targets_remain_partial_and_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let fast = c
        .call(
            "tests.run",
            json!({"mode":"affected", "touched_paths":["tests/foo.rs"]}),
        )
        .await;
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.mode, TestRunMode::Affected);
    assert_eq!(request.spec.packages, ["pkg"]);
    assert_eq!(request.spec.target_args, ["--test", "foo"]);
    assert_eq!(request.spec.completeness(), Completeness::PartialPackage);
    assert_eq!(fast["check_spec_id"], request.spec.id());
    assert_eq!(fast["selection_reason"], "affected_targets:pkg:test:foo");
    assert_eq!(fast["summary"]["passed"], 1);
    assert_eq!(fast["complete"], false);

    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        [PathBuf::from("tests/foo.rs")]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn package_filtered_failed_and_incomplete_runs_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let explicit = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "packages":["explicit"], "touched_paths":["src/lib.rs"]
            }),
        )
        .await;
    assert_eq!(explicit["complete"], false);
    assert!(fixture.mock.selections.lock().unwrap().is_empty());
    assert_eq!(
        fixture.mock.tests.lock().unwrap()[0].spec.packages,
        ["explicit"]
    );
    c.call("tests.run", json!({"filter":"smoke"})).await;
    c.call(
        "tests.run",
        json!({"mode":"workspace","extra_args":["--skip","slow"]}),
    )
    .await;
    fixture.mock.test_summary.lock().unwrap().failed = 1;
    c.call("tests.run", json!({"mode":"workspace"})).await;
    fixture.mock.test_summary.lock().unwrap().failed = 0;
    fixture.mock.test_summary.lock().unwrap().timed_out = 1;
    c.call("tests.run", json!({})).await;
    fixture.mock.test_summary.lock().unwrap().timed_out = 0;
    fixture.mock.test_complete.store(false, SeqCst);
    c.call("tests.run", json!({})).await;
    fixture.mock.test_complete.store(true, SeqCst);
    let fast = c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(fast["complete"], false);
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    c.call("tests.run", json!({"mode":"workspace"})).await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[1].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn backend_filtered_workspace_tests_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.test_filtered.store(true, SeqCst);
    let result = c
        .call(
            "tests.run",
            json!({"mode":"workspace", "touched_paths":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(result["complete"], true);
    assert_eq!(result["summary"]["passed"], 1);
    assert!(
        fixture.mock.tests.lock().unwrap()[0]
            .spec
            .extra_args
            .is_empty()
    );
    fixture.mock.test_filtered.store(false, SeqCst);
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    c.call("tests.run", json!({"mode":"workspace"})).await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[1].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn no_matches_is_reported_and_never_retires_edits_even_if_complete() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.test_no_matches.store(true, SeqCst);
    fixture.mock.test_summary.lock().unwrap().passed = 0;
    let result = c
        .call(
            "tests.run",
            json!({"mode":"workspace", "touched_paths":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(result["no_matches"], true);
    assert_eq!(result["complete"], true);

    fixture.mock.test_no_matches.store(false, SeqCst);
    let fast = c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fast.get("no_matches").is_none());
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn full_run_does_not_erase_newer_hints_at_the_same_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start(
        "tests.run",
        json!({"touched_paths":["before.rs", "again.rs"]}),
    );
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.check(json!({"min_level":"L1", "touched_paths":["again.rs", "during.rs"]}))
        .await;
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    assert_eq!(running.await.unwrap().result.unwrap()["complete"], true);
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        ["again.rs", "during.rs"].map(PathBuf::from)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn only_visible_l2_errors_are_enriched_by_an_already_ready_worker() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    for state in [
        SemanticState::Stopped,
        SemanticState::Loading,
        SemanticState::Degraded,
    ] {
        *fixture.mock.lsp_state.lock().unwrap() = state;
        let result = c.check(json!({})).await;
        assert_eq!(result["status"], "failed");
        assert!(result["diagnostics"][0]["semantic_context"].is_null());
    }
    *fixture.mock.lsp_state.lock().unwrap() = SemanticState::Ready;
    c.check(json!({"limit":0})).await;
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 0);
    let result = c.check(json!({})).await;
    assert_eq!(result["from_cache"], true);
    assert_eq!(result["authoritative"], true);
    assert_eq!(
        result["diagnostics"][0]["semantic_context"]["enclosing_symbol"],
        "compute"
    );
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 1);
    // A later failure to enrich must still return the original cached error.
    *fixture.mock.enrichment.lock().unwrap() = Enrichment::Error;
    let plain = c.check(json!({})).await;
    assert_eq!(plain["status"], "failed");
    assert!(plain["diagnostics"][0]["semantic_context"].is_null());
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 2);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn slow_enrichment_times_out_without_losing_the_authoritative_error() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    *fixture.mock.lsp_state.lock().unwrap() = SemanticState::Ready;
    *fixture.mock.enrichment.lock().unwrap() = Enrichment::Slow;
    let result = timeout(Duration::from_secs(1), c.check(json!({})))
        .await
        .unwrap();
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 1);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["authoritative"], true);
    assert_eq!(result["diagnostics"][0]["message"], "borrow");
    assert!(result["diagnostics"][0]["semantic_context"].is_null());
    fixture.stop().await;
}

fn rename_params() -> Value {
    json!({"file":"src/lib.rs", "line":1, "col":4, "new_name":"renamed", "apply":true})
}

fn rename_edit(file: &str, start: (u32, u32), end: (u32, u32)) -> TextEditItem {
    TextEditItem {
        file: file.into(),
        line_start: start.0,
        col_start: start.1,
        line_end: end.0,
        col_end: end.1,
        new_text: "renamed".into(),
    }
}

fn symbol_item(kind: &str, name: &str, file: &str, line: u32, col: u32) -> SymbolItem {
    let (container, name) = name
        .rsplit_once("::")
        .map_or((None, name), |(parent, leaf)| {
            (Some(parent.to_owned()), leaf)
        });
    SymbolItem {
        name: name.into(),
        kind: kind.into(),
        file: file.into(),
        line,
        col,
        container,
        detail: None,
    }
}

#[tokio::test]
async fn unattributed_edits_require_a_successful_open_document_refresh() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = fixture.mock.as_ref();
    // No watcher: the scan is guaranteed to see the edit before any path hints.
    let tree = crate::workspace::Workspace::new(c.root.clone(), fixture.docs.clone());
    let toolchain = mock_toolchain();
    let ctx = ClientContext::default();
    let sync = || tree.sync_semantic(mock, &toolchain, &ctx);
    tree.scan(mock, &[]).await.unwrap();
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 0);

    c.edit("unattributed");
    tree.scan(mock, &[]).await.unwrap();
    // A later scan of the same bytes must not forget the pending refresh.
    tree.scan(mock, &[]).await.unwrap();
    mock.refresh_fails.store(true, SeqCst);
    assert!(sync().await.is_err());
    assert_eq!(mock.refreshes.load(SeqCst), 1);
    mock.refresh_fails.store(false, SeqCst);
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 2);
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 2);

    c.edit("attributed");
    let touched = [PathBuf::from("src/lib.rs")];
    tree.scan_touched(mock, &touched).await.unwrap();
    assert_eq!(sync().await.unwrap(), touched);
    assert_eq!(mock.refreshes.load(SeqCst), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_shares_one_barrier_and_matches_single_queries_in_order() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let alias = "src/link.rs";
    let other = "src/other.rs";
    c.edit("fn old() {}");
    symlink("lib.rs", c.root.join(alias)).unwrap();
    fs::write(c.root.join(other), "fn run() {}").unwrap();
    let old = symbol_item("function", "old", file, 1, 4);
    mock.outline_items.lock().unwrap().push(old.clone());
    mock.search_results
        .lock()
        .unwrap()
        .insert("old".into(), vec![old]);
    c.trust().await;
    let queries = json!([
        {"kind":"outline", "path":alias},
        {"kind":"search_api", "query":"old", "limit":3},
        {"kind":"symbol", "file":file, "symbol":"old"},
        {"kind":"references", "file":alias, "line":1, "symbol":"old", "limit":2},
        {"kind":"implementations", "file":other, "line":1, "col":4},
        {"kind":"expand_macro", "file":file, "line":1, "col":4},
        {"kind":"effects", "file":alias}
    ]);
    let batch: ContextBatchResponse =
        serde_json::from_value(c.call("context.batch", json!({"queries":queries})).await).unwrap();
    assert_eq!(batch.revision_id, 1);
    assert_eq!(batch.results.len(), 7);
    assert_eq!(mock.tools.load(SeqCst), 1);
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    let paths = [vec![PathBuf::from(file), PathBuf::from(other)]];
    assert_eq!(*mock.scans.lock().unwrap(), paths);
    assert_eq!(*mock.sync.lock().unwrap(), paths);
    assert_eq!(
        mock.take_semantic_calls(),
        [
            json!(["outline", file]),
            json!(["search", "old", true, 3]),
            json!(["outline", file]),
            json!(["symbol", file, 1, 4]),
            json!(["references", file, 1, 4, 3]),
            json!(["implementations", other, 1, 4, 51]),
            json!(["expand_macro", file, 1, 4]),
            json!(["effects", file, null, null, null]),
        ]
    );

    let targets = [
        alias,
        "old",
        "old",
        "old",
        "src/other.rs:1:4",
        "src/lib.rs:1:4",
        alias,
    ];
    let queries: Vec<ContextBatchQuery> = serde_json::from_value(queries).unwrap();
    for ((entry, query), target) in batch.results.iter().zip(queries).zip(targets) {
        assert_eq!(entry.kind, query.kind_name());
        assert_eq!(entry.target.as_deref(), Some(target));
        assert!(
            entry.ok && entry.error.is_none() && entry.candidates.is_empty(),
            "{entry:?}"
        );
        let result = entry.result.as_ref().unwrap();
        assert_eq!(result["revision_id"], batch.revision_id);
        let mut params = json!(query);
        params.as_object_mut().unwrap().remove("kind");
        assert_eq!(result, &c.call(query.method_name(), params).await);
    }
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_isolates_invalid_paths_addresses_and_symbol_errors() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let candidates = vec![
        symbol_item("method", "A::run", file, 1, 4),
        symbol_item("method", "B::run", file, 2, 4),
    ];
    mock.search_results
        .lock()
        .unwrap()
        .insert("run".into(), candidates.clone());
    c.trust().await;
    let response = c
        .call(
            "context.batch",
            json!({"queries":[
                {"kind":"outline", "path":file},
                {"kind":"symbol", "symbol":"missing"},
                {"kind":"references", "symbol":"run"},
                {"kind":"outline", "path":"../escape.rs"},
                {"kind":"effects", "file":"../escape.rs"},
                {"kind":"implementations", "file":"Cargo.toml", "line":0, "col":1},
                {"kind":"expand_macro", "file":"Cargo.toml", "line":1, "col":0},
                {"kind":"symbol", "symbol":" "},
                {"kind":"symbol", "file":file, "line":1, "col":1}
            ]}),
        )
        .await;
    let entries = response["results"].as_array().unwrap();
    assert_eq!(entries.len(), 9);
    for entry in [&entries[0], &entries[8]] {
        assert_eq!(entry["ok"], true);
        assert_eq!(entry["result"]["revision_id"], response["revision_id"]);
        assert!(entry.get("error").is_none());
    }
    for (entry, message) in entries[1..8].iter().zip([
        "symbol 'missing' not found",
        "ambiguous symbol 'run'",
        "traversal",
        "traversal",
        "1-based",
        "1-based",
        "symbol must not be empty",
    ]) {
        assert_eq!(entry["ok"], false);
        assert!(entry.get("result").is_none());
        assert!(
            entry["error"].as_str().unwrap().contains(message),
            "{entry}"
        );
    }
    assert_eq!(entries[2]["candidates"], json!(candidates));
    assert_eq!(entries[3]["target"], "../escape.rs");
    assert_eq!(*mock.scans.lock().unwrap(), [vec![PathBuf::from(file)]]);
    assert_eq!(*mock.sync.lock().unwrap(), [vec![PathBuf::from(file)]]);
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_enforces_size_before_trust_and_requires_a_trusted_workspace() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let params =
        |count| json!({"queries":vec![json!({"kind":"outline", "path":"src/lib.rs"}); count]});
    for count in [0, MAX_CONTEXT_BATCH + 1] {
        let err = c.rpc("context.batch", params(count)).await.error.unwrap();
        assert!(err.message.contains("1..=16"), "{err:?}");
    }
    let err = c.rpc("context.batch", params(1)).await.error.unwrap();
    assert_eq!(err.code, -32002);
    assert!(mock.scans.lock().unwrap().is_empty());
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);

    c.trust().await;
    let response = c.call("context.batch", params(MAX_CONTEXT_BATCH)).await;
    assert_eq!(
        response["results"].as_array().unwrap().len(),
        MAX_CONTEXT_BATCH
    );
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_reports_a_shared_scan_failure_as_an_rpc_error() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    // The mock snapshot reads this file even for workspace-wide queries.
    fs::remove_file(c.root.join("src/lib.rs")).unwrap();
    c.trust().await;
    let response = c
        .rpc(
            "context.batch",
            json!({"queries":[
                {"kind":"outline", "path":"../escape.rs"},
                {"kind":"search_api", "query":"run"}
            ]}),
        )
        .await;
    assert!(response.result.is_none());
    assert_eq!(response.error.unwrap().code, -32000);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 1);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.take_semantic_calls().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn semantic_queries_route_all_four_address_modes_and_only_apply_on_request() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let old = symbol_item("function", "old", file, 1, 4);
    mock.outline_items.lock().unwrap().push(old.clone());
    mock.search_results.lock().unwrap().insert(
        "old".into(),
        vec![
            old.clone(),
            old,
            symbol_item("function", "old", "/external/lib.rs", 2, 4),
        ],
    );
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    for (mut params, effects_call) in [
        (
            json!({"file":file, "line":1, "col":4}),
            json!(["effects", file, 1, 4, null]),
        ),
        (
            json!({"file":file, "line":1, "symbol":"old"}),
            json!(["effects", file, 1, null, "old"]),
        ),
        (
            json!({"file":file, "symbol":"old"}),
            json!(["effects", file, null, null, "old"]),
        ),
        (
            json!({"symbol":"old"}),
            json!(["effects", file, 1, 4, "old"]),
        ),
    ] {
        c.edit("fn old() {}  \n");
        let resolved = params
            .get("symbol")
            .map(|_| json!({"file":file, "line":1, "col":4, "preview":"fn old() {}"}));
        params["limit"] = json!(7);
        for (method, call) in [
            ("context.symbol", json!(["symbol", file, 1, 4])),
            ("context.references", json!(["references", file, 1, 4, 8])),
            (
                "context.implementations",
                json!(["implementations", file, 1, 4, 8]),
            ),
            ("context.expand_macro", json!(["expand_macro", file, 1, 4])),
        ] {
            let result = c.call(method, params.clone()).await;
            assert_eq!(
                result.get("resolved"),
                resolved.as_ref(),
                "{method}: {params}"
            );
            assert_eq!(mock.take_semantic_calls().last(), Some(&call), "{method}");
        }
        c.call("effects.inspect", params.clone()).await;
        assert_eq!(mock.take_semantic_calls().last(), Some(&effects_call));

        params["new_name"] = json!("renamed");
        for apply in [false, true] {
            params["apply"] = json!(apply);
            let result = c.call("context.rename", params.clone()).await;
            assert_eq!(result.get("resolved"), resolved.as_ref());
            assert_eq!(result["applied"], apply);
            assert!(
                mock.take_semantic_calls()
                    .ends_with(&[json!(["refresh"]), json!(["rename", file, 1, 4, "renamed"])])
            );
            let expected = if apply {
                "fn renamed() {}"
            } else {
                "fn old() {}"
            };
            assert_eq!(
                fs::read_to_string(c.root.join(file)).unwrap().trim(),
                expected
            );
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn location_queries_report_truncation_only_when_an_extra_item_exists() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let file = "src/lib.rs";
    *fixture.mock.locations.lock().unwrap() = (1..=51)
        .map(|line| LocationItem {
            file: file.into(),
            line,
            col: 4,
            preview: None,
        })
        .collect();
    for method in ["context.references", "context.implementations"] {
        for limit in [None, Some(0), Some(2), Some(51), Some(usize::MAX)] {
            let params = json!({"file":file, "line":1, "col":4, "limit":limit});
            let result: ContextLocationsResponse =
                serde_json::from_value(c.call(method, params).await).unwrap();
            let limit = limit.unwrap_or(50);
            assert_eq!(result.truncated, limit < 51, "{method}, limit {limit}");
            assert_eq!(result.locations.len(), limit.min(51));
            if let Some(last) = result.locations.last() {
                assert_eq!(last.line as usize, limit.min(51));
            }
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn workspace_lookup_matches_path_and_container_and_falls_back_to_parent_outlines() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "crates/my-server/src/api/auth.rs";
    fs::create_dir_all(c.root.join(file).parent().unwrap()).unwrap();
    fs::write(
        c.root.join(file),
        "struct Config {\n    jwt_secret: String,\n}\nimpl Config {\n    fn load() {}\n}",
    )
    .unwrap();
    let config = symbol_item("struct", "Config", file, 1, 8);
    mock.search_results.lock().unwrap().insert(
        "Config".into(),
        vec![
            symbol_item("struct", "Config", "crates/other/src/api/auth.rs", 1, 8),
            symbol_item("struct", "Config", "/deps/config.rs", 1, 8),
            config.clone(),
            config,
        ],
    );
    mock.search_results.lock().unwrap().insert(
        "jwt_secret".into(),
        vec![
            symbol_item("function", "jwt_secret_key", file, 10, 1),
            symbol_item("field", "Config::jwt_secret", "/deps/config.rs", 2, 5),
        ],
    );
    *mock.outline_items.lock().unwrap() = vec![
        symbol_item("field", "Config::jwt_secret", file, 2, 5),
        symbol_item("field", "Other::jwt_secret", file, 9, 5),
        symbol_item("method", "impl Config::load", file, 5, 8),
    ];
    c.trust().await;
    let params = json!({"symbol":"my_server::api::auth::Config::jwt_secret"});
    let expected = json!({"file":file, "line":2, "col":5, "preview":"jwt_secret: String,"});
    let result = c.call("context.references", params.clone()).await;
    assert_eq!(result["resolved"], expected);
    assert_eq!(
        mock.take_semantic_calls(),
        [
            json!(["search", "jwt_secret", false, 257]),
            json!(["search", "Config", false, 65]),
            json!(["outline", file]),
            json!(["references", file, 2, 5, 51]),
        ]
    );
    assert!(
        mock.sync
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&PathBuf::from(file))
    );
    let result = c.call("effects.inspect", params).await;
    assert_eq!(result["target"], "jwt_secret");
    assert_eq!(result["sources"][0]["location"], format!("{file}:2:5"));

    let result = c
        .call(
            "context.symbol",
            json!({"file":c.root.join(file), "symbol":"Config::jwt_secret"}),
        )
        .await;
    assert_eq!(result["resolved"], expected);
    let result = c
        .call(
            "context.symbol",
            json!({"symbol":"my_server::Config::load"}),
        )
        .await;
    assert_eq!(result["resolved"]["line"], 5);
    let result = c
        .call(
            "context.symbol",
            json!({"symbol":"my_server::auth::Config"}),
        )
        .await;
    assert_eq!(result["resolved"]["file"], file);
    assert_eq!(result["resolved"]["line"], 1);

    mock.search_results.lock().unwrap().insert(
        "load".into(),
        vec![
            symbol_item("method", "Config::load", file, 5, 8),
            symbol_item("method", "Other::load", file, 10, 8),
        ],
    );
    mock.take_semantic_calls();
    c.call("context.symbol", json!({"symbol":"Config::load"}))
        .await;
    assert_eq!(
        mock.take_semantic_calls(),
        [
            json!(["search", "load", false, 257]),
            json!(["symbol", file, 5, 8]),
        ]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn line_lookup_uses_identifier_boundaries_raw_tokens_and_unicode_columns() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("first\r\n  /*🦀é*/ r#type, type1, _type, ntype, type_  \r\n");
    c.trust().await;
    for symbol in ["type", "r#type", "::module::type::"] {
        let result = c
            .call(
                "context.symbol",
                json!({"file":"src/lib.rs", "line":2, "symbol":symbol}),
            )
            .await;
        assert_eq!(
            result["resolved"],
            json!({
                "file":"src/lib.rs", "line":2, "col":10,
                "preview":"/*🦀é*/ r#type, type1, _type, ntype, type_"
            })
        );
    }
    for (line, expected) in [(1, "not found"), (3, "line 3")] {
        let error = c
            .rpc(
                "context.symbol",
                json!({"file":"src/lib.rs", "line":line, "symbol":"type"}),
            )
            .await
            .error
            .unwrap();
        assert!(error.message.contains(expected), "{error:?}");
    }
    fixture.stop().await;
}

#[tokio::test]
async fn ambiguous_rename_never_requests_edits_and_returns_bounded_candidates() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let text = "fn old() { old(); }";
    c.edit(text);
    let items: Vec<_> = (1..=12)
        .map(|line| symbol_item("method", "Config::old", file, line, 4))
        .collect();
    *mock.outline_items.lock().unwrap() = items.clone();
    mock.search_results
        .lock()
        .unwrap()
        .insert("old".into(), items);
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    for mut params in [
        json!({}),
        json!({"file":file}),
        json!({"file":file, "line":1}),
    ] {
        params["symbol"] = json!("Config::old");
        params["new_name"] = json!("renamed");
        params["apply"] = json!(true);
        let error = c.rpc("context.rename", params.clone()).await.error.unwrap();
        assert!(error.message.contains("ambiguous"), "{error:?}");
        let data = error.data.unwrap();
        let candidates = data["candidates"].as_array().unwrap();
        if params.get("line").is_some() {
            assert!(error.message.contains("columns [4, 12]"));
            assert_eq!(candidates[1]["col"], 12);
        } else {
            assert!(error.message.contains("method Config::old src/lib.rs:1:4"));
            assert_eq!(candidates.len(), 10);
            assert_eq!(candidates[0]["container"], "Config");
            assert_eq!(candidates[9]["line"], 10);
        }
        assert!(
            mock.take_semantic_calls()
                .iter()
                .all(|call| call[0] != "rename")
        );
        assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    }
    fixture.stop().await;
}

#[tokio::test]
async fn truncated_symbol_searches_cannot_authorize_renames_or_claim_no_match() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    c.edit("fn old() {}");
    mock.outline_items
        .lock()
        .unwrap()
        .push(symbol_item("field", "Config::old", file, 1, 4));
    c.trust().await;
    for (symbol, query, hit, limit) in [
        (
            "old",
            "old",
            symbol_item("function", "old", file, 1, 4),
            256,
        ),
        (
            "Config::old",
            "Config",
            symbol_item("struct", "Config", file, 1, 8),
            64,
        ),
    ] {
        let mut items = vec![symbol_item("function", "unrelated", file, 1, 1); limit + 1];
        items[0] = hit;
        let set_items = |items: &[SymbolItem]| {
            *mock.search_results.lock().unwrap() = BTreeMap::from([(query.into(), items.to_vec())]);
        };
        set_items(&items);
        let rename = json!({"symbol":symbol, "new_name":"renamed"});
        let lookup = json!({"symbol":symbol});
        for apply in [false, true] {
            let mut params = rename.clone();
            params["apply"] = json!(apply);
            let error = c.rpc("context.rename", params).await.error.unwrap();
            assert!(error.message.contains("truncated"), "{error:?}");
            assert!(error.message.contains("file:line:col"), "{error:?}");
            assert!(
                mock.take_semantic_calls()
                    .iter()
                    .all(|call| call[0] != "rename")
            );
        }
        let result = c.call("context.symbol", lookup.clone()).await;
        assert_eq!(result["resolved"]["file"], file);

        // The lookahead item is not a candidate. Without a visible match, even
        // a read-only lookup must explain truncation rather than report absence.
        items.swap(0, limit);
        set_items(&items);
        let error = c.rpc("context.symbol", lookup).await.error.unwrap();
        assert!(error.message.contains("truncated"), "{error:?}");

        // An exactly full list is complete, so its unique hit is safe to use.
        items.swap_remove(0);
        set_items(&items);
        c.call("context.rename", rename).await;
        mock.take_semantic_calls();
    }
    fixture.stop().await;
}

#[tokio::test]
async fn rename_checks_the_requested_leaf_before_preview_or_apply() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let text = "fn old() {}";
    c.edit(text);
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    let mut params = json!({"file":file, "line":1, "symbol":"module::r#old", "new_name":"renamed"});
    *mock.rename_old_name.lock().unwrap() = Some("other".into());
    for apply in [false, true] {
        params["apply"] = json!(apply);
        let error = c.rpc("context.rename", params.clone()).await.error.unwrap();
        assert!(error.message.contains("mismatch"), "{error:?}");
        assert!(error.message.contains("'old'") && error.message.contains("'other'"));
        assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    }

    params["apply"] = json!(false);
    *mock.rename_old_name.lock().unwrap() = Some("old".into());
    c.call("context.rename", params.clone()).await;
    params["symbol"] = json!("module::old");
    *mock.rename_old_name.lock().unwrap() = Some("r#old".into());
    c.call("context.rename", params.clone()).await;
    *mock.rename_old_name.lock().unwrap() = None;
    c.call("context.rename", params).await;

    mock.take_semantic_calls();
    mock.refresh_fails.store(true, SeqCst);
    let error = c
        .rpc("context.rename", rename_params())
        .await
        .error
        .unwrap();
    assert!(error.message.contains("refresh failed"), "{error:?}");
    assert_eq!(mock.take_semantic_calls(), [json!(["refresh"])]);
    assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    fixture.stop().await;
}

#[tokio::test]
async fn a_truncated_parent_search_cannot_authorize_a_rename() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mut parents = Vec::new();
    for i in 0..6 {
        let file = format!("src/config{i}.rs");
        fs::write(c.root.join(&file), "struct Config { old: u8 }").unwrap();
        parents.push(symbol_item("struct", "Config", &file, 1, 8));
    }
    let mock = &fixture.mock;
    mock.search_results
        .lock()
        .unwrap()
        .insert("Config".into(), parents);
    mock.outline_items.lock().unwrap().push(symbol_item(
        "field",
        "Config::old",
        "src/config0.rs",
        1,
        17,
    ));
    c.trust().await;
    let error = c
        .rpc(
            "context.rename",
            json!({
                "symbol":"Config::old", "new_name":"renamed", "apply":true
            }),
        )
        .await
        .error
        .unwrap();
    assert!(error.message.contains("too many files"), "{error:?}");
    let calls = mock.take_semantic_calls();
    assert_eq!(calls.iter().filter(|call| call[0] == "outline").count(), 5);
    assert!(calls.iter().all(|call| call[0] != "rename"));
    fixture.stop().await;
}

#[tokio::test]
async fn missing_symbols_suggest_only_nearby_workspace_items_and_never_guess() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let file = "src/lib.rs";
    let mut items = vec![symbol_item("struct", "Conf", "/deps/conf.rs", 1, 1)];
    items.extend((1..=6).map(|i| symbol_item("struct", &format!("Config{i}"), file, i, 1)));
    fixture
        .mock
        .search_results
        .lock()
        .unwrap()
        .insert("Conf".into(), items);
    c.trust().await;
    let error = c
        .rpc("context.symbol", json!({"symbol":"Conf"}))
        .await
        .error
        .unwrap();
    assert!(error.message.contains("Config5"));
    assert!(!error.message.contains("Config6"));
    assert!(!error.message.contains("/deps"));
    let error = c
        .rpc("context.references", json!({"file":file, "symbol":"Conf"}))
        .await
        .error
        .unwrap();
    assert!(error.message.contains("Conf") && error.message.contains(file));
    fixture.stop().await;
}

#[tokio::test]
async fn context_paths_cannot_escape_the_workspace_even_during_sync() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let outside = fixture.dir.join("outside.rs");
    fs::write(&outside, "fn old() {}").unwrap();
    symlink(&outside, c.root.join("src/link.rs")).unwrap();
    c.trust().await;
    for (file, expected) in [
        (Path::new("../outside.rs"), "traversal"),
        (Path::new("src/../src/lib.rs"), "traversal"),
        (outside.as_path(), "outside workspace"),
        (Path::new("src/link.rs"), "outside workspace"),
    ] {
        for line in [None, Some(1)] {
            let error = c
                .rpc(
                    "context.symbol",
                    json!({"file":file, "line":line, "symbol":"old"}),
                )
                .await
                .error
                .unwrap();
            assert!(error.message.contains(expected), "{error:?}");
        }
        for method in [
            "context.outline",
            "context.symbol",
            "context.references",
            "context.implementations",
            "context.expand_macro",
            "context.rename",
            "effects.inspect",
        ] {
            let params = json!({
                "path":file, "file":file, "line":1, "col":4, "new_name":"renamed"
            });
            let error = c.rpc(method, params).await.error.unwrap();
            assert!(error.message.contains(expected), "{method}: {error:?}");
        }
    }
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert!(fixture.mock.sync.lock().unwrap().is_empty());
    assert!(fixture.mock.take_semantic_calls().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn outline_references_and_effects_use_the_checked_path() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let alias = c.root.join("src/link.rs");
    symlink("lib.rs", &alias).unwrap();
    c.trust().await;
    c.call("context.outline", json!({"path":alias})).await;
    c.call(
        "context.references",
        json!({"file":alias, "line":1, "col":1}),
    )
    .await;
    c.call("effects.inspect", json!({"file":alias})).await;
    assert_eq!(
        fixture.mock.take_semantic_calls(),
        [
            json!(["outline", "src/lib.rs"]),
            json!(["references", "src/lib.rs", 1, 1, 51]),
            json!(["effects", "src/lib.rs", null, null, null]),
        ]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn incomplete_or_mixed_addresses_never_reach_a_semantic_operation() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let file = "src/lib.rs";
    c.trust().await;
    for params in [
        json!({}),
        json!({"file":file}),
        json!({"file":file, "line":1}),
        json!({"file":file, "col":4}),
        json!({"file":file, "line":0, "col":4}),
        json!({"file":file, "line":1, "col":0}),
        json!({"symbol":" "}),
        json!({"symbol":"::"}),
        json!({"symbol":"old","line":1}),
        json!({"symbol":"old","col":1}),
        json!({"line":1,"col":4}),
        json!({"file":file,"line":1,"col":4,"symbol":"old"}),
    ] {
        assert!(
            c.rpc("context.symbol", params.clone())
                .await
                .error
                .is_some(),
            "{params}"
        );
    }
    for params in [
        json!({}),
        json!({"symbol":"old","line":1}),
        json!({"symbol":""}),
        json!({"file":file,"symbol":" "}),
        json!({"file":file,"col":1}),
        json!({"file":file,"line":0}),
    ] {
        assert!(c.rpc("effects.inspect", params).await.error.is_some());
    }
    assert!(fixture.mock.take_semantic_calls().is_empty());
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn rename_previews_then_atomically_replaces_and_tracks_all_edited_files() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let lib = c.root.join("src/lib.rs");
    let other = c.root.join("src/other.rs");
    let original = "fn old() {\r\n/*🦀é*/ old(); old();\r\n}\r\n";
    c.edit(original);
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o754)).unwrap();
    // An in-place write would also mutate this hard link outside the worktree.
    let backup = fixture.dir.join("original.rs");
    fs::hard_link(&lib, &backup).unwrap();
    fs::write(&other, "use crate::\nold;").unwrap();
    let edits = vec![
        rename_edit("src/lib.rs", (2, 8), (2, 11)),
        rename_edit(other.to_str().unwrap(), (1, 12), (2, 4)),
        rename_edit("src/lib.rs", (1, 4), (1, 7)),
        rename_edit("src/lib.rs", (2, 15), (2, 18)),
    ];
    *fixture.mock.rename_edits.lock().unwrap() = edits.clone();
    let mut preview = rename_params();
    preview.as_object_mut().unwrap().remove("apply");
    for params in [preview.clone(), rename_params()] {
        let err = c.rpc("context.rename", params).await.error.unwrap();
        assert_eq!(err.code, -32002);
    }
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());

    c.trust().await;
    // Establish a baseline snapshot and retire any pre-trust writes that macOS
    // FSEvents may replay when the watcher starts.
    c.call("tests.run", json!({"mode":"workspace"})).await;
    let mut expected = json!({
        "revision_id":1, "old_name":"old", "new_name":"renamed",
        "applied":false, "files_changed":2, "edits":edits
    });
    assert_eq!(c.call("context.rename", preview).await, expected);
    assert_eq!(fs::read_to_string(&lib).unwrap(), original);
    assert_eq!(fs::read_to_string(&other).unwrap(), "use crate::\nold;");
    assert!(fixture.docs.invalidations.lock().unwrap().is_empty());
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[0].paths.is_empty());

    expected["applied"] = json!(true);
    expected["revision_id"] = json!(2);
    assert_eq!(c.call("context.rename", rename_params()).await, expected);
    assert_eq!(
        fs::read_to_string(&lib).unwrap(),
        original.replace("old", "renamed")
    );
    assert_eq!(fs::read_to_string(&other).unwrap(), "use crate::renamed;");
    assert_eq!(fs::read_to_string(backup).unwrap(), original);
    assert_eq!(
        fs::metadata(&lib).unwrap().permissions().mode() & 0o777,
        0o754
    );
    assert_eq!(fs::read_dir(c.root.join("src")).unwrap().count(), 2);
    assert!(
        fixture
            .docs
            .invalidations
            .lock()
            .unwrap()
            .iter()
            .any(|(root, paths)| { root == &c.root && paths == &[lib.clone(), other.clone()] })
    );
    let outline = c
        .call("context.outline", json!({"path":"src/lib.rs"}))
        .await;
    assert_eq!(outline["revision_id"], 2);
    assert!(
        fixture
            .mock
            .sync
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&other)
    );
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        ["src/lib.rs", "src/other.rs"].map(PathBuf::from)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn rename_rejects_escapes_and_invalid_or_overlapping_ranges_before_writing() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let outside = fixture.dir.join("outside.rs");
    fs::write(&outside, "old").unwrap();
    symlink(&outside, c.root.join("src/link.rs")).unwrap();
    symlink(&fixture.dir, c.root.join("src/escape")).unwrap();
    let other = c.root.join("src/z.rs");
    fs::write(&other, "old\r\n").unwrap();
    symlink(&other, c.root.join("src/alias.rs")).unwrap();
    c.edit("fn old() {}");
    c.trust().await;
    for (invalid, expected) in [
        (rename_edit("../outside.rs", (1, 1), (1, 4)), "traversal"),
        (
            rename_edit(outside.to_str().unwrap(), (1, 1), (1, 4)),
            "outside workspace",
        ),
        (
            rename_edit("src/link.rs", (1, 1), (1, 4)),
            "outside workspace",
        ),
        (
            rename_edit("src/escape/outside.rs", (1, 1), (1, 4)),
            "outside workspace",
        ),
        (rename_edit("src/alias.rs", (1, 2), (1, 4)), "overlapping"),
        (rename_edit("src/z.rs", (1, 4), (1, 2)), "reversed"),
        (
            rename_edit("src/z.rs", (0, 1), (1, 2)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (1, 0), (1, 2)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (1, 4), (1, 5)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (2, 1), (3, 1)),
            "invalid rename position",
        ),
    ] {
        *fixture.mock.rename_edits.lock().unwrap() = vec![
            rename_edit("src/lib.rs", (1, 4), (1, 7)),
            rename_edit("src/z.rs", (1, 1), (1, 4)),
            invalid,
        ];
        let err = c
            .rpc("context.rename", rename_params())
            .await
            .error
            .unwrap();
        assert!(err.message.contains(expected), "{err:?}");
        assert_eq!(
            fs::read_to_string(c.root.join("src/lib.rs")).unwrap(),
            "fn old() {}"
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "old\r\n");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "old");
    }
    assert!(fixture.docs.invalidations.lock().unwrap().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn rename_does_not_overwrite_a_newer_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("fn old() {}");
    c.trust().await;
    *fixture.mock.rename_edits.lock().unwrap() = vec![rename_edit("src/lib.rs", (1, 4), (1, 7))];
    fixture.mock.lsp_hold.send_replace(true);
    let pending = c.start("context.rename", rename_params());
    eventually(|| fixture.mock.lsp_starts.load(SeqCst) == 1).await;
    c.edit("fn new() {}");
    fixture.mock.lsp_hold.send_replace(false);
    let err = pending.await.unwrap().error.unwrap();
    assert!(err.message.contains("workspace changed"), "{err:?}");
    assert_eq!(
        fs::read_to_string(c.root.join("src/lib.rs")).unwrap(),
        "fn new() {}"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn effects_inspection_requires_trust_and_uses_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({"file":"src/lib.rs", "line":3, "col":9, "symbol":"load"});
    let blocked = c.rpc("effects.inspect", params.clone()).await;
    assert_eq!(blocked.error.unwrap().code, -32002);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    c.trust().await;
    assert_eq!(
        c.call("workspace.status", json!({})).await["revision_id"],
        1
    );
    c.edit("new body");
    let result = c.call("effects.inspect", params).await;
    assert_eq!(result["revision_id"], 2);
    assert_eq!(result["target"], "load");
    assert_eq!(result["effects"], json!(["fs"]));
    assert_eq!(result["sources"][0]["location"], "src/lib.rs:3:9");
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 1);
    assert!(
        fixture
            .mock
            .scans
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&PathBuf::from("src/lib.rs"))
    );
    fixture.stop().await;
}

#[tokio::test]
async fn client_timeout_only_detaches_and_cancel_stops_the_shared_job() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let in_flight = c.check(json!({"wait_ms":10})).await;
    assert_eq!(in_flight["status"], "timeout");
    assert_eq!(in_flight["authoritative"], false);
    let joined = c.check(json!({"wait_ms":10})).await;
    assert_eq!(in_flight["job_id"], joined["job_id"]);
    assert_eq!(fixture.mock.checks(), 1);
    let cancelled = c
        .call("job.cancel", json!({"job_id":joined["job_id"]}))
        .await;
    assert_eq!(cancelled["cancelled"], json!([joined["job_id"]]));
    c.idle().await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.mock.hold.store(false, SeqCst);
    assert_eq!(c.check(json!({})).await["from_cache"], false);
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_pull_preempts_speculation_and_latest_pending_wins() {
    let mut fixture = Fixture::launch(30).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.edit("trigger");
    eventually(|| fixture.mock.checks() == 1).await;
    let explicit = c.start("diagnostics.get", json!({"command":"clippy"}));
    eventually(|| fixture.mock.checks() == 2).await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    let first_pending = c.start("diagnostics.get", json!({"features":["first"]}));
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let latest = c.start("diagnostics.get", json!({"features":["last"]}));
    let skipped = first_pending.await.unwrap().result.unwrap();
    assert_eq!(skipped["status"], "superseded");
    assert_eq!(fixture.mock.checks(), 2);
    fixture.mock.permits.add_permits(2);
    assert_eq!(explicit.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(latest.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(
        fixture.mock.checks.lock().unwrap()[2].spec.features,
        ["last"]
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn semantic_calls_are_causal_provisional_and_never_block_cached_l2() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    let check = c.check(json!({"touched_paths":["src/lib.rs"]})).await;
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.mock.lsp_hold.send_replace(true);
    let l1 = c.start("diagnostics.get", json!({"min_level":"L1"}));
    eventually(|| fixture.mock.lsp_starts.load(SeqCst) == 1).await;
    let cached = timeout(Duration::from_secs(1), c.check(json!({})))
        .await
        .unwrap();
    assert_eq!(cached["job_id"], check["job_id"]);
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["status"], "failed");
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 0);
    fixture.mock.lsp_hold.send_replace(false);
    let provisional = l1.await.unwrap().result.unwrap();
    assert_eq!(provisional["source"], "L1");
    assert_eq!(provisional["authoritative"], false);
    assert_eq!(provisional["completeness"], "file_only");
    assert_eq!(provisional["diagnostics"][0]["provisional"], true);
    assert!(fixture.mock.sync.lock().unwrap()[0].contains(&PathBuf::from("src/lib.rs")));

    c.edit("navigation");
    let params = json!({"path":"src/lib.rs","query":"abc","file":"src/lib.rs","line":1,"col":2});
    for method in [
        "context.outline",
        "context.search_api",
        "context.symbol",
        "context.references",
        "context.implementations",
        "context.expand_macro",
    ] {
        let result = c.call(method, params.clone()).await;
        assert_eq!(result["revision_id"], 2, "{method}");
    }
    assert_eq!(fixture.mock.sync.lock().unwrap().len(), 7);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 7);
    fixture.stop().await;
    assert_eq!(fixture.mock.lsp_stop.load(SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpu_budget_spans_worktrees_and_shutdown_drains_running_and_waiting_jobs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let a = &fixture.client;
    let b = Fixture::client(&fixture.dir, "second", &a.socket);
    a.trust().await;
    b.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let one = a.check(json!({"wait_ms":10})).await;
    let two = b.check(json!({"wait_ms":10})).await;
    assert_ne!(one["job_id"], two["job_id"]);
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    let queued = a.start("tests.run", json!({}));
    timeout(DEADLINE, async {
        while a.call("workspace.status", json!({})).await["active_jobs"]
            .as_array()
            .unwrap()
            .len()
            != 2
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.peak_jobs.load(SeqCst), 4);
    queued.abort();
    fixture.stop().await;
    assert_eq!(fixture.mock.active_jobs.load(SeqCst), 0);
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 2);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn socket_lifecycle_and_invalid_frames_are_safe() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = fixture.client.clone();
    let mode = fs::metadata(&c.socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(fixture.daemon().run().await.is_err());
    let ping = c.call("daemon.ping", json!({})).await;
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["pid"], std::process::id());
    assert_eq!(ping["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(ping["protocol"], 1);
    assert_eq!(
        c.rpc("missing", json!({})).await.error.unwrap().code,
        -32601
    );
    assert_eq!(
        c.rpc("context.outline", json!({}))
            .await
            .error
            .unwrap()
            .code,
        -32602
    );
    let mut stream = BufReader::new(UnixStream::connect(&c.socket).await.unwrap());
    stream.get_mut().write_all(b"not-json\n").await.unwrap();
    let mut reply = String::new();
    stream.read_line(&mut reply).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["error"]["code"],
        -32700
    );
    fixture.stop().await;
    fs::write(&c.socket, "not a socket").unwrap();
    assert!(fixture.daemon().run().await.is_err());
    assert_eq!(fs::read_to_string(&c.socket).unwrap(), "not a socket");
    fs::remove_file(&c.socket).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&c.socket).unwrap());
    fixture.start().await;
    fixture.stop().await;
}

#[tokio::test]
async fn pending_speculation_is_promoted_and_an_explicit_join_is_not_preempted() {
    let mut fixture = Fixture::launch(20).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.edit("first speculative revision");
    eventually(|| fixture.mock.checks() == 1).await;
    c.edit("newer speculative revision");
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // Join the pending revision. The old speculative build must be interrupted.
    let pending = c.check(json!({"wait_ms":10})).await;
    eventually(|| fixture.mock.checks() == 2).await;
    let active = c.check(json!({"wait_ms":10})).await;
    assert_eq!(pending["job_id"], active["job_id"]);
    assert_eq!(
        pending["job_id"],
        fixture.mock.checks.lock().unwrap()[1].job_id
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);

    // A different explicit spec queues; it cannot preempt the promoted check.
    let clippy = c.start("diagnostics.get", json!({"command":"clippy"}));
    fixture.mock.permits.add_permits(2);
    assert_eq!(clippy.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(c.check(json!({})).await["from_cache"], true);
    fixture.stop().await;
}

#[tokio::test]
async fn edit_then_revert_during_a_build_is_still_superseded() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({}));
    let verifying = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    c.edit("transient revision");
    c.edit("initial");
    timeout(DEADLINE, async {
        loop {
            let status = c.call("workspace.status", json!({})).await;
            assert_eq!(status["revision_id"], 1);
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&c.root.join("src/lib.rs")))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.mock.permits.add_permits(2);
    let reply = running.await.unwrap().result.unwrap();
    assert_eq!(reply["status"], "superseded");
    assert_eq!(reply["authoritative"], false);
    let verification = verifying.await.unwrap().result.unwrap();
    assert_eq!(verification["revision_id"], 1);
    assert_eq!(verification["status"], "superseded");
    fixture.stop().await;
}

#[tokio::test]
async fn log_ring_evicts_old_jobs_and_test_results_are_not_cached() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let first = c.call("tests.run", json!({})).await;
    let second = c.call("tests.run", json!({})).await;
    assert_ne!(first["job_id"], second["job_id"]);
    for _ in 0..31 {
        c.check(json!({"force_refresh":true})).await;
    }
    assert!(
        c.rpc("build.logs", json!({"job_id": first["job_id"]}))
            .await
            .error
            .is_some()
    );
    let present = c
        .call("build.logs", json!({"job_id":second["job_id"]}))
        .await;
    assert_eq!(present["command"], "cargo nextest run");
    fixture.stop().await;
}

#[tokio::test]
async fn a_client_can_cancel_a_running_pull_on_the_same_connection() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let mut stream = BufReader::new(UnixStream::connect(&c.socket).await.unwrap());
    let check = RpcRequest::new(1, "diagnostics.get", json!({"root":c.root}));
    stream
        .get_mut()
        .write_all(format!("{}\n", json!(check)).as_bytes())
        .await
        .unwrap();
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    let job_id = fixture.mock.checks.lock().unwrap()[0].job_id.clone();
    let cancel = RpcRequest::new(2, "job.cancel", json!({"root":c.root,"job_id":job_id}));
    stream
        .get_mut()
        .write_all(format!("{}\n", json!(cancel)).as_bytes())
        .await
        .unwrap();
    let mut replies = BTreeMap::new();
    for _ in 0..2 {
        let mut line = String::new();
        timeout(DEADLINE, stream.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let reply: RpcResponse = serde_json::from_str(&line).unwrap();
        replies.insert(reply.id.as_u64().unwrap(), reply);
    }
    assert_eq!(replies[&1].error.as_ref().unwrap().message, "cancelled");
    assert_eq!(
        replies[&2].result.as_ref().unwrap()["cancelled"],
        json!([job_id])
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn an_explicit_pull_cancels_the_debounce_timer() {
    let mut fixture = Fixture::launch(250).await;
    let c = &fixture.client;
    c.trust().await;
    let extra = c.root.join("src/extra.rs");
    fs::write(&extra, "pub fn changed() {}\n").unwrap();
    // Wait for the actual watcher event for the newly created file so macOS
    // FSEvents cannot satisfy this check with an earlier replay of src/lib.rs.
    timeout(DEADLINE, async {
        loop {
            c.call("workspace.status", json!({})).await;
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&extra))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(c.check(json!({"command":"clippy"})).await["status"], "ok");
    sleep(Duration::from_millis(350)).await;
    // A speculative default check has a different key, so a cache hit cannot
    // mask a missed cancellation here.
    assert_eq!(fixture.mock.checks(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn independent_trust_stores_serialize_grants_and_revocations_on_a_stable_lock() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let first = &fixture.client;
    let second = Fixture::client(&fixture.dir, "second", &first.socket);
    first.trust().await;
    let file = &fixture.config.trust_file;
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(file.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    let update = |root: PathBuf, grant| {
        let mut store = crate::trust::TrustStore::load(file.clone(), false, vec![]).unwrap();
        tokio::task::spawn_blocking(move || store.set_trusted(&root, grant))
    };
    let revoke = update(first.root.clone(), false);
    let grant = update(second.root.clone(), true);
    sleep(Duration::from_millis(30)).await;
    assert!(!revoke.is_finished() && !grant.is_finished());
    drop(lock);
    revoke.await.unwrap().unwrap();
    grant.await.unwrap().unwrap();
    let roots: Vec<PathBuf> = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(roots, [second.root]);
    fixture.stop().await;
}

#[tokio::test]
async fn external_trust_file_updates_are_reloaded_by_running_daemon() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );

    // Simulate an external process or second instance granting trust in trusted.json.
    fs::create_dir_all(fixture.config.trust_file.parent().unwrap()).unwrap();
    fs::write(
        &fixture.config.trust_file,
        serde_json::to_vec_pretty(&[&c.root]).unwrap(),
    )
    .unwrap();
    assert_eq!(c.call("workspace.status", json!({})).await["trusted"], true);
    assert_eq!(c.check(json!({})).await["status"], "ok");

    // External revocation is also picked up immediately and blocks execution.
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(c.check(json!({})).await["status"], "untrusted_workspace");
    fixture.stop().await;
}

#[tokio::test]
async fn linked_worktree_inherits_trust_and_revocation_from_main_repo() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let main_repo = &fixture.client;
    let wt_client = Fixture::client(&fixture.dir, "wt-1", &fixture.config.socket_path);
    let wt_gitdir = main_repo.root.join(".git/worktrees/wt-1");
    fs::create_dir_all(&wt_gitdir).unwrap();
    let wt_dot_git = wt_client.root.join(".git");
    if wt_dot_git.is_dir() {
        fs::remove_dir_all(&wt_dot_git).unwrap();
    }
    fs::write(&wt_dot_git, format!("gitdir: {}\n", wt_gitdir.display())).unwrap();
    fs::write(
        wt_gitdir.join("gitdir"),
        format!("{}\n", wt_dot_git.display()),
    )
    .unwrap();
    fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        false
    );

    main_repo.trust().await;
    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        true
    );
    assert_eq!(wt_client.check(json!({})).await["status"], "ok");

    // Revoking trust on the main repo immediately revokes linked worktrees too.
    assert_eq!(
        main_repo
            .call("workspace.trust", json!({"trusted": false}))
            .await["trusted"],
        false
    );
    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(
        wt_client.check(json!({})).await["status"],
        "untrusted_workspace"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn prefix_trust_authorizes_workspaces_under_directory_and_revokes_cleanly() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let group_dir = fixture.dir.join("group");
    fs::create_dir_all(&group_dir).unwrap();
    let child = Fixture::client(&group_dir, "child", &fixture.config.socket_path);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        false
    );

    let grant = fixture
        .client
        .call(
            "workspace.trust",
            json!({"root": group_dir, "trusted": true, "prefix": true}),
        )
        .await;
    assert_eq!(grant["trusted"], true);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        true
    );
    assert_eq!(child.check(json!({})).await["status"], "ok");

    let revoke = fixture
        .client
        .call(
            "workspace.trust",
            json!({"root": group_dir, "trusted": false, "prefix": true}),
        )
        .await;
    assert_eq!(revoke["trusted"], false);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(
        child.check(json!({})).await["status"],
        "untrusted_workspace"
    );
    fixture.stop().await;
}
