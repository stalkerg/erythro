//! Async backend traits decoupling `erythro-daemon` from `erythro-cargo` and `erythro-lsp`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::watch;

use crate::rpc::*;
use crate::types::*;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("workspace root not found: {0}")]
    WorkspaceNotFound(String),
    #[error("toolchain error: {0}")]
    Toolchain(String),
    #[error("execution error: {0}")]
    Execution(String),
    #[error("semantic backend unavailable: {0}")]
    SemanticUnavailable(String),
    #[error("cancelled")]
    Cancelled,
    #[error("timed out after {0} ms")]
    TimedOut(u64),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Raw outcome from a single L2 `cargo check` / `cargo clippy` execution.
#[derive(Debug, Clone)]
pub struct L2ExecutionResult {
    pub job_id: JobId,
    pub status: DiagnosticStatus,
    pub diagnostics: Vec<Diagnostic>,
    pub build_error: Option<BuildErrorInfo>,
    pub log: BuildLogRecord,
    pub duration_ms: u64,
}

/// Raw outcome from an L3 test execution (`cargo-nextest` / `cargo test` / doctests).
#[derive(Debug, Clone)]
pub struct L3ExecutionResult {
    pub job_id: JobId,
    pub backend: String,
    pub complete: bool,
    pub no_matches: bool,
    pub effective_filtered: bool,
    pub selection_reason: Option<String>,
    pub fallback_reason: Option<String>,
    pub summary: TestSummary,
    pub tests: Vec<TestCaseResult>,
    pub build_error: Option<BuildErrorInfo>,
    pub log: BuildLogRecord,
}

/// Parameters for executing a single L2 check/clippy invocation.
#[derive(Debug, Clone)]
pub struct L2RunRequest {
    pub job_id: JobId,
    pub spec: CheckSpec,
    pub lane: ArtifactLane,
    pub env: BTreeMap<String, String>,
    pub jobs: usize,
    pub timeout_ms: Option<u64>,
}

/// Parameters for executing an L3 test invocation.
#[derive(Debug, Clone)]
pub struct L3RunRequest {
    pub job_id: JobId,
    pub root: PathBuf,
    pub spec: CheckSpec,
    pub lane: ArtifactLane,
    pub env: BTreeMap<String, String>,
    pub mode: TestRunMode,
    pub filter: Option<String>,
    pub include_doctests: bool,
    pub jobs: usize,
    pub timeout_ms: Option<u64>,
    pub linker: Option<LinkerKind>,
    pub codegen: Option<CodegenKind>,
    pub test_threads: Option<usize>,
    pub no_hooks: bool,
}

/// Parameters for executing an L4 deep verification run.
#[derive(Debug, Clone)]
pub struct L4RunRequest {
    pub job_id: JobId,
    pub root: PathBuf,
    pub lane: ArtifactLane,
    pub env: BTreeMap<String, String>,
    pub params: VerifyRunParams,
    pub jobs: usize,
}

/// Raw outcome from an L4 verification run.
#[derive(Debug, Clone)]
pub struct L4ExecutionResult {
    pub job_id: JobId,
    pub kind: VerifyKind,
    pub tool: String,
    pub status: VerifyStatus,
    pub summary: VerifySummary,
    pub findings: Vec<VerifyFinding>,
    pub install_hint: Option<String>,
    pub build_error: Option<BuildErrorInfo>,
    pub log: BuildLogRecord,
}

/// Backend responsible for Cargo metadata, toolchain resolution, causal fs-sync, L2, L3, and resource metrics.
#[async_trait]
pub trait CargoBackend: Send + Sync {
    /// Locate the Cargo workspace root containing `path`.
    async fn resolve_workspace_root(&self, path: &Path) -> Result<PathBuf, BackendError>;

    /// Resolve exact toolchain identity honoring `rust-toolchain.toml` and client `env`.
    async fn resolve_toolchain(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<ToolchainIdentity, BackendError>;

    /// Read workspace crates, targets, and features via `cargo metadata --no-deps`.
    async fn load_metadata(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<CrateInfo>, BackendError>;

    /// Causal fs-sync barrier: compute deterministic content digest over watched workspace files.
    async fn scan_snapshot(
        &self,
        root: &Path,
        touched_paths: &[PathBuf],
        prev_revision: RevisionId,
        prev_digest: Option<&str>,
    ) -> Result<WorkspaceSnapshot, BackendError>;

    /// Execute an L2 `cargo check` or `cargo clippy` run in its own process group.
    async fn run_l2(
        &self,
        req: L2RunRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<L2ExecutionResult, BackendError>;

    /// Execute an L3 test run (`cargo-nextest` with `cargo test` fallback + optional doctests).
    async fn run_l3(
        &self,
        req: L3RunRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<L3ExecutionResult, BackendError>;

    /// Measure current disk usage (MiB) of a physical artifact lane directory.
    async fn lane_disk_mb(&self, lane: &ArtifactLane) -> u64;

    /// Garbage-collect inactive lane directories exceeding the disk budget or idle TTL.
    async fn gc_lanes(&self, active_lanes: &[ArtifactLane]) -> Result<u64, BackendError>;

    /// Sample total process-tree PSS (MiB) for the daemon and all its descendants.
    async fn sample_total_pss_mb(&self) -> u64;

    /// Stage-1 Cargo target pruning: map changed workspace paths to affected packages + reverse deps.
    async fn select_affected_packages(
        &self,
        _root: &Path,
        _env: &BTreeMap<String, String>,
        _changed_paths: &[PathBuf],
    ) -> Result<AffectedSelection, BackendError> {
        Ok(AffectedSelection {
            packages: vec![],
            target_args: vec![],
            full_workspace: true,
            reason: "fallback_full_workspace".into(),
            fallback_reason: Some("affected package selection not implemented".into()),
        })
    }

    /// Discover L4 verification harnesses (`proptest`, `loom`, `kani`) and non-FFI Miri candidates.
    async fn discover_verifiers(
        &self,
        _root: &Path,
        _env: &BTreeMap<String, String>,
        _packages: &[String],
    ) -> Result<VerifyDiscoverResponse, BackendError> {
        Ok(VerifyDiscoverResponse {
            revision_id: 0,
            harnesses: vec![],
            miri_candidate_packages: vec![],
            ffi_excluded_packages: vec![],
        })
    }

    /// Execute an L4 deep verification run (`miri`, `sanitizer`, `mutants`, `harness`).
    async fn run_l4(
        &self,
        req: L4RunRequest,
        _cancel_rx: watch::Receiver<bool>,
    ) -> Result<L4ExecutionResult, BackendError> {
        Ok(L4ExecutionResult {
            job_id: req.job_id.clone(),
            kind: req.params.kind,
            tool: format!("{:?}", req.params.kind).to_lowercase(),
            status: VerifyStatus::ToolUnavailable,
            summary: VerifySummary::default(),
            findings: vec![],
            install_hint: Some("L4 backend not implemented".into()),
            build_error: None,
            log: BuildLogRecord {
                job_id: req.job_id,
                command: String::new(),
                exit_code: None,
                stdout_tail: String::new(),
                stderr_tail: String::new(),
            },
        })
    }
}

/// Backend responsible for per-worktree private `rust-analyzer` LSP lifecycle and L1 queries.
#[async_trait]
pub trait SemanticBackend: Send + Sync {
    /// Ensure a private `rust-analyzer` worker is started for `root` (or return current state).
    async fn ensure_started(
        &self,
        worktree_id: &str,
        root: &Path,
        toolchain: &ToolchainIdentity,
        env: &BTreeMap<String, String>,
    ) -> Result<SemanticState, BackendError>;

    /// Current lifecycle state for `worktree_id`.
    async fn state(&self, worktree_id: &str) -> SemanticState;

    /// Live cold-start / indexing progress for `worktree_id` when loading or degraded.
    async fn progress(&self, _worktree_id: &str) -> Option<SemanticProgress> {
        None
    }

    /// Synchronize changed on-disk files into the worktree's LSP session.
    async fn sync_files(
        &self,
        worktree_id: &str,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<(), BackendError>;

    /// Re-verify every currently open document against disk (`didChange` or `didClose`),
    /// preventing stale LSP overlays when filesystem watcher events are delayed or missed.
    async fn refresh_open_documents(
        &self,
        _worktree_id: &str,
        _root: &Path,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Provisional per-file L1 diagnostics (never authoritative).
    async fn file_diagnostics(
        &self,
        worktree_id: &str,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<Vec<Diagnostic>, BackendError>;

    /// Document outline (`textDocument/documentSymbol`).
    async fn outline(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
    ) -> Result<Vec<SymbolItem>, BackendError>;

    /// Workspace + dependency symbol search (`workspace/symbol`).
    async fn search_api(
        &self,
        worktree_id: &str,
        root: &Path,
        query: &str,
        include_deps: bool,
        limit: usize,
    ) -> Result<Vec<SymbolItem>, BackendError>;

    /// Symbol hover signature, docs, definition, and caller count.
    async fn symbol_info(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Result<ContextSymbolResponse, BackendError>;

    /// Concrete `file:line` references (`textDocument/references`).
    async fn references(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
    ) -> Result<Vec<LocationItem>, BackendError>;

    /// Concrete `file:line` trait implementations (`textDocument/implementation`).
    async fn implementations(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
    ) -> Result<Vec<LocationItem>, BackendError>;

    /// Macro expansion at cursor (`rust-analyzer/expandMacro`).
    async fn expand_macro(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Result<ContextExpandMacroResponse, BackendError>;

    /// Terminate idle worker processes to reclaim 100% RSS, or stop a specific worktree.
    async fn stop_worktree(&self, worktree_id: &str) -> Result<(), BackendError>;

    /// Reap workers idle longer than `idle_secs` or exceeding `max_workers`.
    async fn reap_idle(&self, idle_secs: u64, max_workers: usize) -> usize;

    /// Enrich L2 borrow-checker / async `!Send` diagnostics with non-blocking L1 context.
    async fn enrich_diagnostics(
        &self,
        _worktree_id: &str,
        _root: &Path,
        _diagnostics: &mut [Diagnostic],
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Best-effort workspace-scoped Effect Footprint inspection (never used for test caching).
    async fn inspect_effects(
        &self,
        _worktree_id: &str,
        _root: &Path,
        _file: &Path,
        _line: Option<u32>,
        _col: Option<u32>,
        _symbol: Option<&str>,
    ) -> Result<EffectsInspectResponse, BackendError> {
        Err(BackendError::SemanticUnavailable(
            "effects inspection not implemented".into(),
        ))
    }

    /// Semantically rename a symbol via `rust-analyzer` (`textDocument/rename`), returning exact edits.
    async fn rename(
        &self,
        _worktree_id: &str,
        _root: &Path,
        _file: &Path,
        _line: u32,
        _col: u32,
        _new_name: &str,
    ) -> Result<ContextRenameResponse, BackendError> {
        Err(BackendError::SemanticUnavailable(
            "semantic rename not implemented".into(),
        ))
    }
}

/// Incremental workspace, `Cargo.lock` dependency, stdlib, and self-capability documentation backend.
#[async_trait]
pub trait DocsBackend: Send + Sync {
    /// Describe `erythro`'s own capabilities, host tools, and active Rust/workspace capabilities.
    async fn capabilities(
        &self,
        root: Option<&Path>,
        env: &BTreeMap<String, String>,
        trusted: bool,
        toolchain: Option<&ToolchainIdentity>,
        include_self: bool,
        include_rust: bool,
    ) -> Result<DocsCapabilitiesResponse, BackendError>;

    /// List workspace crates, direct `Cargo.lock` dependencies, and sysroot stdlib crates.
    async fn list_crates(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        toolchain: &ToolchainIdentity,
        include_deps: bool,
        include_std: bool,
    ) -> Result<DocsCratesResponse, BackendError>;

    /// Inspect a crate, module, type, trait, or function by Rust path (e.g. `tokio::sync::watch::Sender`).
    async fn get_item(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        toolchain: &ToolchainIdentity,
        path: &str,
        max_children: usize,
        include_full_docs: bool,
    ) -> Result<DocsItemResponse, BackendError>;

    /// Batch-inspect multiple Rust paths in one request, sharing the resolved graph and cache.
    async fn get_items(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        toolchain: &ToolchainIdentity,
        paths: &[String],
        max_children: usize,
        include_full_docs: bool,
    ) -> Result<DocsItemsResponse, BackendError> {
        let mut items = Vec::with_capacity(paths.len());
        for path in paths {
            let reply = self
                .get_item(root, env, toolchain, path, max_children, include_full_docs)
                .await?;
            items.push(DocsItemsEntry {
                path: path.clone(),
                found: reply.found,
                item: reply.item,
                suggestions: reply.suggestions,
                note: reply.note,
            });
        }
        Ok(DocsItemsResponse {
            revision_id: 0,
            items,
        })
    }

    /// Search across item names, signatures, and doc comments.
    #[allow(clippy::too_many_arguments)]
    async fn search(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        toolchain: &ToolchainIdentity,
        query: &str,
        crate_name: Option<&str>,
        include_deps: bool,
        include_std: bool,
        limit: usize,
    ) -> Result<DocsSearchResponse, BackendError>;

    /// Incrementally invalidate cached workspace file docs when files change on disk.
    async fn invalidate_paths(&self, _root: &Path, _changed_paths: &[PathBuf]) {}
}

/// Default no-op `DocsBackend` for tests or minimal daemons.
pub struct NoopDocsBackend;

#[async_trait]
impl DocsBackend for NoopDocsBackend {
    async fn capabilities(
        &self,
        _root: Option<&Path>,
        _env: &BTreeMap<String, String>,
        trusted: bool,
        _toolchain: Option<&ToolchainIdentity>,
        _include_self: bool,
        _include_rust: bool,
    ) -> Result<DocsCapabilitiesResponse, BackendError> {
        Ok(DocsCapabilitiesResponse {
            erythro_version: env!("CARGO_PKG_VERSION").to_string(),
            trusted,
            revision_id: 0,
            capabilities: Vec::new(),
            verdict_rules: Vec::new(),
            host_tools: Vec::new(),
            rust: None,
        })
    }

    async fn list_crates(
        &self,
        _root: &Path,
        _env: &BTreeMap<String, String>,
        _toolchain: &ToolchainIdentity,
        _include_deps: bool,
        _include_std: bool,
    ) -> Result<DocsCratesResponse, BackendError> {
        Ok(DocsCratesResponse {
            revision_id: 0,
            workspace: Vec::new(),
            dependencies: Vec::new(),
            stdlib: Vec::new(),
            rust_src_available: false,
            rust_src_hint: None,
        })
    }

    async fn get_item(
        &self,
        _root: &Path,
        _env: &BTreeMap<String, String>,
        _toolchain: &ToolchainIdentity,
        _path: &str,
        _max_children: usize,
        _include_full_docs: bool,
    ) -> Result<DocsItemResponse, BackendError> {
        Ok(DocsItemResponse {
            revision_id: 0,
            found: false,
            item: None,
            suggestions: Vec::new(),
            note: Some("docs backend not configured".into()),
        })
    }

    async fn search(
        &self,
        _root: &Path,
        _env: &BTreeMap<String, String>,
        _toolchain: &ToolchainIdentity,
        query: &str,
        _crate_name: Option<&str>,
        _include_deps: bool,
        _include_std: bool,
        _limit: usize,
    ) -> Result<DocsSearchResponse, BackendError> {
        Ok(DocsSearchResponse {
            revision_id: 0,
            query: query.to_string(),
            hits: Vec::new(),
            note: Some("docs backend not configured".into()),
        })
    }
}
