//! Core data models for `erythro`: CheckSpec, JobKey, ArtifactLane, ToolchainIdentity,
//! diagnostics, test results, semantic navigation, and daemon status.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Monotonic revision identifier for a worktree snapshot.
pub type RevisionId = u64;

/// Stable identifier for a canonicalized worktree root (hex blake3 prefix).
pub type WorktreeId = String;

/// Canonical hash of a `CheckSpec`.
pub type CheckSpecId = String;

/// Unique identifier for a scheduled or completed daemon job.
pub type JobId = String;

/// Build-relevant client environment variables captured from CLI/MCP sessions.
pub const CAPTURED_ENV_KEYS: &[&str] = &[
    "PATH",
    "RUSTUP_TOOLCHAIN",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "RUSTC",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_NET_OFFLINE",
    "CARGO_BUILD_JOBS",
    "CC",
    "CXX",
    "AR",
    "LD",
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_SYSROOT_DIR",
    "OPENSSL_DIR",
    "OPENSSL_LIB_DIR",
    "OPENSSL_INCLUDE_DIR",
    "PROTOC",
    "LIBCLANG_PATH",
    "DATABASE_URL",
    "SQLX_OFFLINE",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "SDKROOT",
    "DEVELOPER_DIR",
    "ERYTHRO_BUILD_MODE",
];

/// Compute a short, deterministic hex BLAKE3 digest for any serializable value.
pub fn canonical_hash<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).expect("protocol types are JSON-serializable");
    let hash = blake3::hash(&bytes);
    hash.to_hex()[..16].to_string()
}

/// Compute a deterministic `WorktreeId` from a canonical root path.
pub fn worktree_id_for_path(root: &std::path::Path) -> WorktreeId {
    let hash = blake3::hash(root.to_string_lossy().as_bytes());
    hash.to_hex()[..16].to_string()
}

/// Compute a deterministic digest of a sorted environment map.
pub fn env_digest(env: &BTreeMap<String, String>) -> String {
    canonical_hash(env)
}

/// Exact resolved identity of a Rust toolchain (never just `"stable"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainIdentity {
    pub rustc_path: PathBuf,
    pub cargo_path: PathBuf,
    pub clippy_path: Option<PathBuf>,
    pub rust_analyzer_path: Option<PathBuf>,
    pub nextest_path: Option<PathBuf>,
    pub rustc_version: String,
    pub commit_hash: String,
    pub host: String,
    pub sysroot: PathBuf,
}

impl ToolchainIdentity {
    pub fn id(&self) -> String {
        canonical_hash(&(
            &self.rustc_path,
            &self.commit_hash,
            &self.host,
            &self.sysroot,
        ))
    }
}

/// L2/L3 command kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckCommand {
    Check,
    Clippy,
    Test,
    Doctest,
}

/// Lockfile policy for Cargo invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LockfileMode {
    #[default]
    Locked,
    Frozen,
    Unlocked,
}

/// Target kind selection for Cargo checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKindScope {
    Default,
    Lib,
    Bins,
    Tests,
    AllTargets,
}

/// Exact identity of a verification command (no unsound cross-spec deduplication).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub command: CheckCommand,
    pub cwd: PathBuf,
    pub manifest_path: PathBuf,
    pub packages: Vec<String>,
    pub workspace: bool,
    pub target_kinds: TargetKindScope,
    /// Explicit `--target <triple>` differs from `None` (affects host RUSTFLAGS).
    pub target_triple: Option<String>,
    pub profile: Option<String>,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub toolchain_id: String,
    pub compiler_flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_args: Vec<String>,
    pub extra_args: Vec<String>,
    pub environment_digest: String,
    pub lockfile_mode: LockfileMode,
}

impl CheckSpec {
    pub fn id(&self) -> CheckSpecId {
        canonical_hash(self)
    }

    pub fn scope_label(&self) -> String {
        if self.workspace && self.packages.is_empty() && self.target_args.is_empty() {
            match self.target_kinds {
                TargetKindScope::Default | TargetKindScope::AllTargets => "workspace".to_string(),
                TargetKindScope::Lib => "workspace:lib".to_string(),
                TargetKindScope::Bins => "workspace:bins".to_string(),
                TargetKindScope::Tests => "workspace:tests".to_string(),
            }
        } else if !self.packages.is_empty() {
            format!("packages:{}", self.packages.join(","))
        } else {
            "default_members".to_string()
        }
    }

    pub fn completeness(&self) -> Completeness {
        if self.workspace
            && self.packages.is_empty()
            && self.target_args.is_empty()
            && matches!(
                self.target_kinds,
                TargetKindScope::Default | TargetKindScope::AllTargets
            )
        {
            Completeness::Workspace
        } else {
            Completeness::PartialPackage
        }
    }
}

/// Identity of a scheduled verification job.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobKey {
    pub worktree_id: WorktreeId,
    pub source_generation: RevisionId,
    pub check_spec_id: CheckSpecId,
}

/// Purpose of a persistent Cargo artifact lane on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanePurpose {
    /// Shared sequential L2 lane for `check` and `clippy`.
    L2CheckClippy,
    /// Dedicated L3 lane for test builds when flags/profiles differ.
    L3Test,
    /// Isolated L4 lane for deep verification (miri, sanitizers, mutants, harnesses).
    L4Verify,
}

/// Physical artifact placement identity (separated from `CheckSpec` to avoid disk blowup).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactLane {
    pub worktree_id: WorktreeId,
    pub toolchain_id: String,
    pub purpose: LanePurpose,
}

impl ArtifactLane {
    pub fn dir_name(&self) -> String {
        let purpose = match self.purpose {
            LanePurpose::L2CheckClippy => "l2",
            LanePurpose::L3Test => "l3",
            LanePurpose::L4Verify => "l4",
        };
        format!("{}-{}-{}", self.worktree_id, self.toolchain_id, purpose)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticState {
    Stopped,
    Loading,
    Ready,
    Degraded,
}

/// Live cold-start and indexing progress reported by `rust-analyzer`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SemanticProgress {
    /// Active LSP progress stage/title (e.g. `"Fetching"`, `"Indexing"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Most recent progress or server status detail message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional completion percentage (`0..=100`) when reported by `rust-analyzer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentage: Option<u32>,
    /// Number of currently active LSP work-done progress tokens.
    #[serde(default)]
    pub active_tasks: usize,
    /// Whether `rust-analyzer` has reported `quiescent: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiescent: Option<bool>,
    /// Health reported by `experimental/serverStatus` (`"ok"`, `"warning"`, `"error"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// Milliseconds elapsed since the semantic worker started.
    #[serde(default)]
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckLevel {
    #[serde(rename = "L1")]
    L1,
    #[serde(rename = "L2")]
    L2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Workspace,
    PartialPackage,
    FileOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Note,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStatus {
    Ok,
    Failed,
    Superseded,
    BuildError,
    LockfileOutOfDate,
    Timeout,
    UntrustedWorkspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: String,
    pub line_start: u32,
    pub col_start: u32,
    pub line_end: u32,
    pub col_end: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedFix {
    pub file: String,
    pub line_start: u32,
    pub col_start: u32,
    pub line_end: u32,
    pub col_end: u32,
    pub replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiagnosticSemanticContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub involved_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicting_signatures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub await_points: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callers_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub severity: DiagnosticSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub provisional: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_fixes: Vec<SuggestedFix>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_spans: Vec<SourceSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_context: Option<DiagnosticSemanticContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildErrorInfo {
    pub kind: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiagnosticsSummary {
    pub errors: usize,
    pub warnings: usize,
    pub total_before_limit: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_since_diff: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_since_diff: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateInfo {
    pub name: String,
    pub version: String,
    pub manifest_path: String,
    pub targets: Vec<TargetInfo>,
    pub features: Vec<String>,
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    pub name: String,
    pub kinds: Vec<String>,
    pub src_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneStatus {
    pub lane: String,
    pub active_job: Option<JobId>,
    pub pending: bool,
    pub disk_mb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestRunMode {
    Filter,
    Crate,
    Workspace,
    Affected,
}

/// Result of Stage-1 Cargo target pruning for `TestRunMode::Affected`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedSelection {
    pub packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_args: Vec<String>,
    pub full_workspace: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// External/environment side-effect categories for workspace-scoped Effect Footprint (P1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectTag {
    Fs,
    Net,
    Env,
    Clock,
    Process,
    Ffi,
    GlobalState,
    Rand,
    Spawn,
    Stdio,
}

/// Explicit incompleteness flags for best-effort Effect Footprint analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectCompleteness {
    ExactWithinWorkspace,
    GenericParam,
    DynamicDispatch,
    UnlistedDep,
    DropNotTracked,
    MacroNotExpanded,
    UnresolvedCall,
    BudgetExhausted,
}

/// Concrete source site explaining an inferred effect or local `unsafe` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectSource {
    pub tag: String,
    pub location: String,
    pub reason: String,
}

/// Optional L3 linker override (baseline is `lld` / native `rust-lld`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkerKind {
    Default,
    Auto,
    Lld,
    Mold,
    Wild,
}

/// Optional L3 codegen backend override (baseline is `llvm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodegenKind {
    Llvm,
    Cranelift,
}

/// L4 deep verification tool class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyKind {
    Miri,
    Sanitizer,
    Mutants,
    Harness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SanitizerKind {
    Address,
    Thread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Proptest,
    Loom,
    Kani,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    Passed,
    Failed,
    ToolUnavailable,
    NoTargets,
    BuildError,
    TimedOut,
    Superseded,
    UntrustedWorkspace,
}

/// A discovered L4 verification harness in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHarness {
    pub kind: HarnessKind,
    pub package: String,
    pub name: String,
    pub file: String,
    pub line: u32,
}

/// Compact finding from an L4 tool (UB trace, sanitizer report, surviving mutant, or counterexample).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyFinding {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
}

/// Structured summary of an L4 verification run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VerifySummary {
    pub checked: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Passed,
    Failed,
    TimedOut,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseResult {
    pub binary_id: String,
    pub name: String,
    pub status: TestOutcome,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_tail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TestSummary {
    pub passed: usize,
    pub failed: usize,
    pub timed_out: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    /// Number of doctest cases observed when the doctest stage ran (`Some(0)` proves
    /// `cargo test --doc` executed and found zero doctests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_count: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolItem {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationItem {
    pub file: String,
    pub line: u32,
    pub col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Concrete single-range text edit returned by semantic rename (1-based line and column).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEditItem {
    pub file: String,
    pub line_start: u32,
    pub col_start: u32,
    pub line_end: u32,
    pub col_end: u32,
    pub new_text: String,
}

/// Snapshot of a workspace's watched files used for `fs-sync barrier` and optimistic validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub revision_id: RevisionId,
    pub content_digest: String,
    pub file_count: usize,
    pub git_index_locked: bool,
}

/// Stored bounded log output from a Cargo or test job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildLogRecord {
    pub job_id: JobId,
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

/// Kind of documented Rust item indexed by `erythro-docs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocItemKind {
    Crate,
    Module,
    Struct,
    Enum,
    Trait,
    Function,
    Method,
    TypeAlias,
    Const,
    Static,
    Macro,
    Reexport,
}

/// Origin of a documented crate (`workspace`, `Cargo.lock` dependency, or `rustc` sysroot stdlib).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocOrigin {
    Workspace,
    Dependency,
    Stdlib,
}

/// Metadata and 1-line summary for a documented crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocCrateInfo {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust_version: Option<String>,
    pub origin: DocOrigin,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub indexed: bool,
}

/// Compact summary of a child item inside a crate or module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocEntrySummary {
    pub kind: DocItemKind,
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Compact summary of an inherent `pub fn` method on a type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocMethodSummary {
    pub name: String,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Detailed documentation card for a crate, module, type, trait, or function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocItemDetail {
    pub kind: DocItemKind,
    pub path: String,
    pub crate_name: String,
    pub crate_version: String,
    pub origin: DocOrigin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<DocEntrySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<DocMethodSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trait_impls: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Ranked documentation search match across names, signatures, and doc comments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocSearchHit {
    pub kind: DocItemKind,
    pub path: String,
    pub crate_name: String,
    pub crate_version: String,
    pub origin: DocOrigin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub matched_in: String,
}

/// Self-described capability entry for `erythro`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEntry {
    pub name: String,
    pub category: String,
    pub cli: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_tool: Option<String>,
    pub summary: String,
}

/// Availability status of a host tool relevant to `erythro`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostToolStatus {
    pub name: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Resolved Rust toolchain, edition, stdlib, and workspace capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rustc_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sysroot: Option<PathBuf>,
    pub rust_src_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust_src_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub editions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msrv: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub language_features: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_crates: Vec<DocCrateInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_dependencies: Vec<DocCrateInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_spec_separates_check_and_clippy_and_target_triple() {
        let base = CheckSpec {
            command: CheckCommand::Check,
            cwd: PathBuf::from("/repo"),
            manifest_path: PathBuf::from("/repo/Cargo.toml"),
            packages: vec![],
            workspace: true,
            target_kinds: TargetKindScope::Default,
            target_triple: None,
            profile: None,
            features: vec![],
            all_features: false,
            no_default_features: false,
            toolchain_id: "tc1".into(),
            compiler_flags: vec![],
            target_args: vec![],
            extra_args: vec![],
            environment_digest: "env1".into(),
            lockfile_mode: LockfileMode::Locked,
        };
        let mut clippy = base.clone();
        clippy.command = CheckCommand::Clippy;
        assert_ne!(base.id(), clippy.id());

        let mut explicit_target = base.clone();
        explicit_target.target_triple = Some("x86_64-unknown-linux-gnu".into());
        assert_ne!(base.id(), explicit_target.id());

        let mut all_targets = base.clone();
        all_targets.target_kinds = TargetKindScope::AllTargets;
        assert_ne!(base.id(), all_targets.id());
    }
}
