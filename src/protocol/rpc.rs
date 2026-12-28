//! JSON-RPC 2.0 wire types and method request/response payloads for the `erythro` daemon.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::types::*;

/// Default Unix socket filename inside `$XDG_RUNTIME_DIR` (or fallback user runtime dir).
pub const DEFAULT_SOCKET_NAME: &str = "erythro.sock";

/// Resolve the default daemon Unix socket path consistently across shells and
/// stripped-environment MCP launchers without touching global `/tmp`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("ERYTHRO_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join(DEFAULT_SOCKET_NAME);
    }
    #[cfg(target_os = "linux")]
    if let Some(dir) = linux_user_runtime_dir() {
        return dir.join(DEFAULT_SOCKET_NAME);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("erythro")
        .join(DEFAULT_SOCKET_NAME)
}

#[cfg(target_os = "linux")]
fn linux_user_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.is_dir() && meta.uid() == uid && (meta.mode() & 0o077) == 0).then_some(dir)
}

/// JSON-RPC 2.0 request envelope (newline-delimited JSON over Unix domain socket).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    pub fn new(id: impl Into<Value>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Common request context forwarded by every CLI/MCP client.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientContext {
    #[serde(default)]
    pub root: Option<PathBuf>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceTrustParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default = "default_true")]
    pub trusted: bool,
    /// When true, trust/untrust a parent directory prefix instead of a single Cargo workspace root.
    #[serde(default)]
    pub prefix: bool,
}

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceTrustResponse {
    pub worktree_id: WorktreeId,
    pub root: PathBuf,
    pub trusted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceOverviewParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceOverviewResponse {
    pub worktree_id: WorktreeId,
    pub root: PathBuf,
    pub trusted: bool,
    pub revision_id: RevisionId,
    pub toolchain_identity: ToolchainIdentity,
    pub semantic_state: SemanticState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_progress: Option<SemanticProgress>,
    pub crates: Vec<CrateInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceStatusParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusResponse {
    pub worktree_id: WorktreeId,
    pub root: PathBuf,
    pub trusted: bool,
    pub revision_id: RevisionId,
    pub semantic_state: SemanticState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_progress: Option<SemanticProgress>,
    pub active_jobs: Vec<JobId>,
    pub lane_states: Vec<LaneStatus>,
    pub total_pss_mb: u64,
    pub disk_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_warning: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticsGetParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub touched_paths: Vec<PathBuf>,
    #[serde(default)]
    pub command: Option<CheckCommand>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub workspace: Option<bool>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub all_features: bool,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub all_targets: bool,
    #[serde(default)]
    pub target_kinds: Option<TargetKindScope>,
    #[serde(default)]
    pub target_triple: Option<String>,
    #[serde(default)]
    pub min_level: Option<CheckLevel>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub severity: Option<DiagnosticSeverity>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub diff_from_revision: Option<RevisionId>,
    #[serde(default)]
    pub force_refresh: bool,
    #[serde(default)]
    pub retry_superseded: bool,
    #[serde(default)]
    pub lockfile_mode: Option<LockfileMode>,
    #[serde(default)]
    pub deny_warnings: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsGetResponse {
    pub check_spec_id: CheckSpecId,
    pub requested_revision: RevisionId,
    pub current_revision: RevisionId,
    pub scope: String,
    pub completeness: Completeness,
    pub source: CheckLevel,
    pub authoritative: bool,
    pub status: DiagnosticStatus,
    pub summary: DiagnosticsSummary,
    pub diagnostics: Vec<Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_error: Option<BuildErrorInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    pub duration_ms: u64,
    pub from_cache: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildLogsParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub job_id: Option<JobId>,
    #[serde(default)]
    pub tail_lines: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildLogsResponse {
    pub job_id: JobId,
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestsRunParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub touched_paths: Vec<PathBuf>,
    #[serde(default)]
    pub mode: Option<TestRunMode>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub include_doctests: bool,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub all_features: bool,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub lockfile_mode: Option<LockfileMode>,
    #[serde(default)]
    pub linker: Option<LinkerKind>,
    #[serde(default)]
    pub codegen: Option<CodegenKind>,
    #[serde(default)]
    pub test_threads: Option<usize>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub no_hooks: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestsRunResponse {
    pub revision_id: RevisionId,
    pub check_spec_id: CheckSpecId,
    pub backend: String,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_matches: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub summary: TestSummary,
    pub tests: Vec<TestCaseResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_error: Option<BuildErrorInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextOutlineParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(rename(deserialize = "file"), alias = "path")]
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextOutlineResponse {
    pub revision_id: RevisionId,
    pub items: Vec<SymbolItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextSearchApiParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub query: String,
    #[serde(default = "default_true")]
    pub include_deps: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSearchApiResponse {
    pub revision_id: RevisionId,
    pub matches: Vec<SymbolItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionTarget {
    pub file: PathBuf,
    pub line: u32,
    pub col: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextSymbolParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSymbolResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<LocationItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<LocationItem>,
    pub callers_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextLocationsParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextLocationsResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<LocationItem>,
    pub locations: Vec<LocationItem>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextExpandMacroParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextExpandMacroResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<LocationItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextRenameParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub symbol: Option<String>,
    pub new_name: String,
    #[serde(default)]
    pub apply: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextRenameResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<LocationItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_name: Option<String>,
    pub new_name: String,
    pub applied: bool,
    pub files_changed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<TextEditItem>,
}

/// Maximum number of read-only semantic queries in a single `context.batch` call.
pub const MAX_CONTEXT_BATCH: usize = 16;

/// One read-only semantic query inside `context.batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextBatchQuery {
    Outline {
        #[serde(rename(deserialize = "file"), alias = "path")]
        path: PathBuf,
    },
    SearchApi {
        query: String,
        #[serde(default = "default_true")]
        include_deps: bool,
        #[serde(default)]
        limit: Option<usize>,
    },
    Symbol {
        #[serde(default)]
        file: Option<PathBuf>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
        #[serde(default)]
        symbol: Option<String>,
    },
    References {
        #[serde(default)]
        file: Option<PathBuf>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
        #[serde(default)]
        symbol: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Implementations {
        #[serde(default)]
        file: Option<PathBuf>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
        #[serde(default)]
        symbol: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    ExpandMacro {
        #[serde(default)]
        file: Option<PathBuf>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
        #[serde(default)]
        symbol: Option<String>,
    },
    Effects {
        #[serde(default)]
        file: Option<PathBuf>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        col: Option<u32>,
        #[serde(default)]
        symbol: Option<String>,
    },
}

impl ContextBatchQuery {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Outline { .. } => "outline",
            Self::SearchApi { .. } => "search_api",
            Self::Symbol { .. } => "symbol",
            Self::References { .. } => "references",
            Self::Implementations { .. } => "implementations",
            Self::ExpandMacro { .. } => "expand_macro",
            Self::Effects { .. } => "effects",
        }
    }

    #[cfg(test)]
    pub fn method_name(&self) -> &'static str {
        match self {
            Self::Outline { .. } => "context.outline",
            Self::SearchApi { .. } => "context.search_api",
            Self::Symbol { .. } => "context.symbol",
            Self::References { .. } => "context.references",
            Self::Implementations { .. } => "context.implementations",
            Self::ExpandMacro { .. } => "context.expand_macro",
            Self::Effects { .. } => "effects.inspect",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextBatchParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub queries: Vec<ContextBatchQuery>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBatchEntry {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBatchResponse {
    pub revision_id: RevisionId,
    pub results: Vec<ContextBatchEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobCancelParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub job_id: Option<JobId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobCancelResponse {
    pub cancelled: Vec<JobId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EffectsInspectParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectsInspectResponse {
    pub revision_id: RevisionId,
    pub target: String,
    pub completeness_flags: Vec<EffectCompleteness>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectTag>,
    pub direct_unsafe: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<EffectSource>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyDiscoverParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default)]
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyDiscoverResponse {
    pub revision_id: RevisionId,
    pub harnesses: Vec<DiscoveredHarness>,
    pub miri_candidate_packages: Vec<String>,
    pub ffi_excluded_packages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyRunParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub kind: VerifyKind,
    #[serde(default)]
    pub sanitizer: Option<SanitizerKind>,
    #[serde(default)]
    pub harness_kind: Option<HarnessKind>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub files: Vec<PathBuf>,
    #[serde(default)]
    pub cases: Option<u32>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub touched_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyRunResponse {
    pub revision_id: RevisionId,
    pub kind: VerifyKind,
    pub tool: String,
    pub status: VerifyStatus,
    pub summary: VerifySummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<VerifyFinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_error: Option<BuildErrorInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsCapabilitiesParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default = "default_true")]
    pub include_self: bool,
    #[serde(default = "default_true")]
    pub include_rust: bool,
}

impl Default for DocsCapabilitiesParams {
    fn default() -> Self {
        Self {
            ctx: ClientContext::default(),
            include_self: true,
            include_rust: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsCapabilitiesResponse {
    pub erythro_version: String,
    pub trusted: bool,
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verdict_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_tools: Vec<HostToolStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust: Option<RustCapabilities>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsCratesParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    #[serde(default = "default_true")]
    pub include_deps: bool,
    #[serde(default = "default_true")]
    pub include_std: bool,
}

impl Default for DocsCratesParams {
    fn default() -> Self {
        Self {
            ctx: ClientContext::default(),
            include_deps: true,
            include_std: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsCratesResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace: Vec<DocCrateInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<DocCrateInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stdlib: Vec<DocCrateInfo>,
    pub rust_src_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust_src_hint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocsItemParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub path: String,
    #[serde(default)]
    pub max_children: Option<usize>,
    #[serde(default)]
    pub include_full_docs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsItemResponse {
    pub revision_id: RevisionId,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<DocItemDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocsItemsParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub paths: Vec<String>,
    #[serde(default)]
    pub max_children: Option<usize>,
    #[serde(default)]
    pub include_full_docs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsItemsEntry {
    pub path: String,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<DocItemDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsItemsResponse {
    pub revision_id: RevisionId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<DocsItemsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsSearchParams {
    #[serde(flatten)]
    pub ctx: ClientContext,
    pub query: String,
    #[serde(default)]
    pub crate_name: Option<String>,
    #[serde(default = "default_true")]
    pub include_deps: bool,
    #[serde(default)]
    pub include_std: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsSearchResponse {
    pub revision_id: RevisionId,
    pub query: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<DocSearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_runtime_dir_matches_xdg_runtime_dir_when_present() {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
            && xdg.starts_with("/run/user/")
        {
            assert_eq!(linux_user_runtime_dir(), Some(PathBuf::from(xdg)));
        }
    }
}
