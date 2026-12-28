//! CLI argument definitions and RPC request builders shared with the MCP facade.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;

use crate::protocol::*;
use anyhow::{Context as _, Result, ensure};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{ArgGroup, Args, Parser, Subcommand};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::cli::batch::{Batch, nonempty, validate_target};
use crate::cli::client::request;
use crate::cli::setup;

#[derive(Parser)]
#[command(
    name = "erythro",
    version,
    about = "Rust workspace checks, tests, deep verification and semantic navigation"
)]
pub(crate) struct Cli {
    /// Unix socket (default: ERYTHRO_SOCKET or the user runtime directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) socket: Option<PathBuf>,
    /// Workspace root (default: discover from the current directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) root: Option<PathBuf>,
    /// Print JSON (compact by default).
    // Clap propagates the local `context batch --json ARRAY` value back up
    // to this global. Elsewhere --json is still a flag with no argument.
    #[arg(long, global = true, num_args = 0, conflicts_with = "pretty")]
    pub(crate) json: Option<Option<String>>,
    /// Return the full, unmodified daemon result instead of compact JSON.
    #[arg(long, global = true, conflicts_with = "pretty")]
    pub(crate) full: bool,
    /// Print human-readable summaries and formatted results.
    #[arg(long, global = true)]
    pub(crate) pretty: bool,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Check local tools and daemon reachability without starting it or trusting a workspace.
    Doctor,
    /// Install the embedded skill and configure a coding agent's MCP server.
    Setup(setup::Setup),
    /// Allow build scripts and proc macros for this workspace or a parent directory, or revoke trust.
    Trust {
        #[arg(long)]
        untrust: bool,
        /// Trust or untrust all workspaces under this parent directory (e.g. ~/projects).
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
    },
    /// Show the crate graph, toolchain and semantic state.
    Overview,
    /// Discover erythro and Rust capabilities or look up local Rust documentation.
    Docs(Docs),
    /// Inspect this worktree's active jobs and resource usage.
    Status,
    /// Pull current diagnostics (authoritative L2 by default).
    Check(Check),
    /// Run filtered, crate, workspace or affected tests.
    Test(Test),
    /// Discover or run targeted deep verification (L4).
    #[command(subcommand)]
    Verify(Verify),
    /// Inspect best-effort workspace effects for navigation, not test caching.
    Effects(Target),
    /// Fetch the output of a job (default: the latest).
    Logs {
        #[arg(long)]
        job_id: Option<JobId>,
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Navigate and rename Rust symbols by name (--symbol) or 1-based FILE LINE COL.
    #[command(subcommand)]
    Context(Context),
    /// Cancel a job or all active jobs in this worktree.
    Cancel {
        #[arg(long)]
        job_id: Option<JobId>,
    },
    /// Manage the user-level coordinator.
    #[command(subcommand)]
    Daemon(Daemon),
    /// Serve MCP over stdin/stdout.
    Mcp,
}

#[derive(Args)]
struct Build {
    /// Select one or more packages (repeatable).
    #[arg(short = 'p', long = "package", value_name = "NAME")]
    packages: Vec<String>,
    /// Enable features (repeatable or comma-separated).
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,
    #[arg(long)]
    all_features: bool,
    #[arg(long)]
    no_default_features: bool,
    /// Verify files just edited outside the daemon (repeatable).
    #[arg(long = "touched", value_name = "PATH")]
    touched_paths: Vec<PathBuf>,
}

// Reuse protocol enum spellings while still advertising clap's possible values.
fn choices<T: DeserializeOwned + Clone + Send + Sync + 'static>(
    names: &'static [&'static str],
) -> impl TypedValueParser<Value = T> {
    PossibleValuesParser::new(names.iter().copied())
        .try_map(|name| serde_json::from_value(Value::String(name)))
}

#[derive(Args)]
pub(crate) struct Check {
    #[command(flatten)]
    build: Build,
    /// Run clippy rather than cargo check.
    #[arg(long)]
    clippy: bool,
    /// Fail on compiler or Clippy warnings (CI-equivalent -D warnings).
    #[arg(long)]
    deny_warnings: bool,
    #[arg(long, conflicts_with = "packages")]
    workspace: bool,
    #[arg(long, group = "targets")]
    all_targets: bool,
    #[arg(long, group = "targets")]
    lib: bool,
    #[arg(long, group = "targets")]
    bins: bool,
    #[arg(long, group = "targets")]
    tests: bool,
    /// Explicit target triple; omit to use Cargo's default.
    #[arg(long)]
    target: Option<String>,
    /// L1 is provisional and cannot certify a build.
    #[arg(long, value_parser = ["l1", "l2"], ignore_case = true)]
    min_level: Option<String>,
    #[arg(long)]
    wait_ms: Option<u64>,
    #[arg(long, value_parser = choices::<DiagnosticSeverity>(&["error","warning","note","help"]))]
    severity: Option<DiagnosticSeverity>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long, value_name = "REV")]
    diff_from: Option<RevisionId>,
    #[arg(long)]
    force_refresh: bool,
    /// Retry once if workspace edits supersede the check.
    #[arg(long)]
    retry_superseded: bool,
    /// Permit Cargo to update the lockfile for this explicit request.
    #[arg(long)]
    unlocked: bool,
}

impl Check {
    fn params(self, ctx: ClientContext) -> DiagnosticsGetParams {
        let build = self.build;
        DiagnosticsGetParams {
            ctx,
            command: Some(if self.clippy {
                CheckCommand::Clippy
            } else {
                CheckCommand::Check
            }),
            deny_warnings: self.deny_warnings,
            workspace: self.workspace.then_some(true),
            packages: build.packages,
            features: build.features,
            all_features: build.all_features,
            no_default_features: build.no_default_features,
            touched_paths: build.touched_paths,
            all_targets: self.all_targets,
            target_kinds: if self.lib {
                Some(TargetKindScope::Lib)
            } else if self.bins {
                Some(TargetKindScope::Bins)
            } else if self.tests {
                Some(TargetKindScope::Tests)
            } else {
                None
            },
            target_triple: self.target,
            min_level: self.min_level.map(|s| {
                if s.eq_ignore_ascii_case("l1") {
                    CheckLevel::L1
                } else {
                    CheckLevel::L2
                }
            }),
            wait_ms: self.wait_ms,
            severity: self.severity,
            limit: self.limit,
            diff_from_revision: self.diff_from,
            force_refresh: self.force_refresh,
            retry_superseded: self.retry_superseded,
            lockfile_mode: self.unlocked.then_some(LockfileMode::Unlocked),
        }
    }
}

pub(crate) const LINKERS: &[&str] = &["default", "auto", "lld", "mold", "wild"];

#[derive(Args)]
pub(crate) struct Test {
    #[command(flatten)]
    build: Build,
    /// Affected prunes Cargo targets; use workspace for final verification.
    #[arg(long, value_parser = choices::<TestRunMode>(&["filter","crate","workspace","affected"]))]
    mode: Option<TestRunMode>,
    /// Run tests matching this name.
    #[arg(long)]
    filter: Option<String>,
    /// Also run Cargo doctests.
    #[arg(long)]
    doctests: bool,
    #[arg(long)]
    timeout_ms: Option<u64>,
    /// Override the test linker. Auto uses an available Linux linker or the native default.
    #[arg(long, value_parser = choices::<LinkerKind>(LINKERS))]
    linker: Option<LinkerKind>,
    /// Override the codegen backend for this test build.
    #[arg(long, value_parser = choices::<CodegenKind>(&["llvm","cranelift"]))]
    codegen: Option<CodegenKind>,
    /// Override test concurrency (not the Cargo build job count).
    #[arg(long, value_name = "N")]
    test_threads: Option<NonZeroUsize>,
    /// Skip the workspace's test setup and teardown hooks.
    #[arg(long)]
    no_hooks: bool,
    /// Additional arguments for the test runner.
    #[arg(last = true)]
    extra_args: Vec<String>,
}

impl Test {
    fn params(self, ctx: ClientContext) -> TestsRunParams {
        let build = self.build;
        TestsRunParams {
            ctx,
            mode: self.mode,
            filter: self.filter,
            packages: build.packages,
            include_doctests: self.doctests,
            features: build.features,
            all_features: build.all_features,
            no_default_features: build.no_default_features,
            touched_paths: build.touched_paths,
            timeout_ms: self.timeout_ms,
            lockfile_mode: None,
            linker: self.linker,
            codegen: self.codegen,
            test_threads: self.test_threads.map(NonZeroUsize::get),
            extra_args: self.extra_args,
            no_hooks: self.no_hooks,
        }
    }
}

#[derive(Args)]
pub(crate) struct VerifyScope {
    /// Select one or more packages (repeatable).
    #[arg(short = 'p', long = "package", value_name = "NAME")]
    packages: Vec<String>,
    /// Limit the verification run in milliseconds.
    #[arg(long, value_name = "N")]
    timeout_ms: Option<u64>,
}

#[derive(Subcommand)]
pub(crate) enum Verify {
    /// List existing harnesses, Miri candidates and packages excluded for FFI.
    Discover {
        #[arg(short = 'p', long = "package", value_name = "NAME")]
        packages: Vec<String>,
    },
    /// Check tests for undefined behavior under Miri.
    Miri {
        #[command(flatten)]
        scope: VerifyScope,
        /// Filter existing tests by name.
        #[arg(long, value_name = "TEST_FILTER")]
        target: Option<String>,
    },
    /// Run tests with AddressSanitizer or ThreadSanitizer.
    Sanitizer {
        #[command(flatten)]
        scope: VerifyScope,
        /// Select the sanitizer (default: address).
        #[arg(long, value_parser = choices::<SanitizerKind>(&["address","thread"]))]
        sanitizer: Option<SanitizerKind>,
        /// Filter existing tests by name.
        #[arg(long, value_name = "TEST_FILTER")]
        target: Option<String>,
    },
    /// Check whether tests catch mutations in selected files.
    Mutants {
        #[command(flatten)]
        scope: VerifyScope,
        /// Restrict mutations to a source file (repeatable).
        #[arg(long = "file", value_name = "PATH")]
        files: Vec<PathBuf>,
        /// Filter mutation descriptions by regex.
        #[arg(long, value_name = "REGEX")]
        target: Option<String>,
    },
    /// Run an existing property, concurrency or proof harness.
    Harness {
        #[command(flatten)]
        scope: VerifyScope,
        /// Select the harness type rather than inferring it from discovery.
        #[arg(long, value_parser = choices::<HarnessKind>(&["proptest","loom","kani"]))]
        kind: Option<HarnessKind>,
        /// Select a harness by name.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
        /// Number of generated proptest cases.
        #[arg(long, value_name = "N")]
        cases: Option<NonZeroU32>,
    },
}

impl VerifyScope {
    fn params(
        self,
        ctx: ClientContext,
        kind: VerifyKind,
        target: Option<String>,
    ) -> VerifyRunParams {
        VerifyRunParams {
            ctx,
            kind,
            packages: self.packages,
            timeout_ms: self.timeout_ms,
            target,
            sanitizer: None,
            harness_kind: None,
            files: vec![],
            cases: None,
            touched_paths: vec![],
        }
    }
}

impl Verify {
    fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        let params = match self {
            Self::Discover { packages } => {
                return request("verify.discover", VerifyDiscoverParams { ctx, packages });
            }
            Self::Miri { scope, target } => scope.params(ctx, VerifyKind::Miri, target),
            Self::Sanitizer {
                scope,
                sanitizer,
                target,
            } => VerifyRunParams {
                sanitizer,
                ..scope.params(ctx, VerifyKind::Sanitizer, target)
            },
            Self::Mutants {
                scope,
                files,
                target,
            } => VerifyRunParams {
                files,
                ..scope.params(ctx, VerifyKind::Mutants, target)
            },
            Self::Harness {
                scope,
                kind,
                target,
                cases,
            } => VerifyRunParams {
                harness_kind: kind,
                cases: cases.map(NonZeroU32::get),
                ..scope.params(ctx, VerifyKind::Harness, target)
            },
        };
        request("verify.run", params)
    }
}

#[derive(Args)]
#[command(group(ArgGroup::new("mode").args(["paths", "show_self", "rust", "crates", "search"])))]
#[command(group(ArgGroup::new("search_options")
    .args(["crate_name", "std", "limit"])
    .multiple(true)
    .requires("search")
    .conflicts_with_all(["paths", "show_self", "rust", "crates"])))]
pub(crate) struct Docs {
    /// Up to 32 Rust paths. Use crate@version::Item to disambiguate locked versions, or "erythro" or "self" alone for capabilities.
    #[arg(value_name = "PATH")]
    paths: Vec<String>,
    /// Show erythro and active Rust/workspace capabilities (default).
    #[arg(long = "self")]
    show_self: bool,
    /// Show only active Rust and workspace capabilities.
    #[arg(long)]
    rust: bool,
    /// List workspace crates, locked dependencies and standard library crates.
    #[arg(long, group = "catalog")]
    crates: bool,
    /// Search names, signatures and doc comments.
    #[arg(long, group = "catalog", value_name = "QUERY")]
    search: Option<String>,
    /// Restrict the search to one crate.
    #[arg(long = "crate", value_name = "NAME")]
    crate_name: Option<String>,
    /// Exclude dependencies from --crates or --search.
    #[arg(long, requires = "catalog")]
    no_deps: bool,
    /// Exclude the standard library from --crates.
    #[arg(long, requires = "crates", conflicts_with_all = ["paths", "show_self", "rust", "search"])]
    no_std: bool,
    /// Include the standard library in --search.
    #[arg(long)]
    std: bool,
    /// Maximum search hits.
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    /// Maximum children to show per Rust path.
    #[arg(long, requires = "paths", conflicts_with_all = ["show_self", "rust", "catalog"], value_name = "N")]
    max_children: Option<usize>,
    #[arg(from_global)]
    full: bool,
}

impl Docs {
    fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        let action = if self.crates {
            DocsAction::Crates {
                include_deps: !self.no_deps,
                include_std: !self.no_std,
            }
        } else if let Some(query) = self.search {
            DocsAction::Search {
                query,
                crate_name: self.crate_name,
                include_deps: !self.no_deps,
                include_std: self.std,
                limit: self.limit,
            }
        } else if self.paths.len() > 1 {
            DocsAction::Items {
                paths: self.paths,
                limit: self.max_children,
            }
        } else if let Some(path) = self.paths.into_iter().next()
            && !matches!(path.as_str(), "erythro" | "self")
        {
            DocsAction::Item {
                path,
                limit: self.max_children,
            }
        } else {
            ensure!(
                self.max_children.is_none(),
                "--max-children requires a Rust item path"
            );
            DocsAction::Capabilities {
                include_self: !self.rust,
                include_rust: true,
            }
        };
        action.request(ctx, self.full)
    }
}

fn default_true() -> bool {
    true
}

pub(crate) const MAX_DOC_PATHS: usize = 32;

// CLI modes and MCP actions share validation and protocol translation.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum DocsAction {
    Capabilities {
        #[serde(default = "default_true")]
        include_self: bool,
        #[serde(default = "default_true")]
        include_rust: bool,
    },
    Crates {
        #[serde(default = "default_true")]
        include_deps: bool,
        #[serde(default = "default_true")]
        include_std: bool,
    },
    Item {
        path: String,
        limit: Option<usize>,
    },
    Items {
        paths: Vec<String>,
        limit: Option<usize>,
    },
    Search {
        query: String,
        crate_name: Option<String>,
        #[serde(default = "default_true")]
        include_deps: bool,
        #[serde(default)]
        include_std: bool,
        limit: Option<usize>,
    },
}

impl DocsAction {
    pub(crate) fn request(self, ctx: ClientContext, full: bool) -> Result<RpcRequest> {
        match self {
            Self::Capabilities {
                include_self,
                include_rust,
            } => request(
                "docs.capabilities",
                DocsCapabilitiesParams {
                    ctx,
                    include_self,
                    include_rust,
                },
            ),
            Self::Crates {
                include_deps,
                include_std,
            } => request(
                "docs.crates",
                DocsCratesParams {
                    ctx,
                    include_deps,
                    include_std,
                },
            ),
            Self::Item { path, limit } => {
                ensure!(!path.trim().is_empty(), "path must not be empty");
                request(
                    "docs.item",
                    DocsItemParams {
                        ctx,
                        path,
                        max_children: limit,
                        include_full_docs: full,
                    },
                )
            }
            Self::Items { paths, limit } => {
                ensure!(
                    (1..=MAX_DOC_PATHS).contains(&paths.len()),
                    "expected 1 to {MAX_DOC_PATHS} paths"
                );
                ensure!(
                    paths.iter().all(|p| !p.trim().is_empty()),
                    "path must not be empty"
                );
                request(
                    "docs.items",
                    DocsItemsParams {
                        ctx,
                        paths,
                        max_children: limit,
                        include_full_docs: full,
                    },
                )
            }
            Self::Search {
                query,
                crate_name,
                include_deps,
                include_std,
                limit,
            } => {
                ensure!(!query.trim().is_empty(), "query must not be empty");
                ensure!(
                    crate_name.as_ref().is_none_or(|s| !s.trim().is_empty()),
                    "crate_name must not be empty"
                );
                request(
                    "docs.search",
                    DocsSearchParams {
                        ctx,
                        query,
                        crate_name,
                        include_deps,
                        include_std,
                        limit,
                    },
                )
            }
        }
    }
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    /// Rust source file, optional with --symbol.
    #[arg(value_name = "FILE")]
    #[serde(skip)]
    positional_file: Option<PathBuf>,
    /// Resolve a name such as Handler or Config::secret without counting columns.
    #[arg(long, value_name = "NAME")]
    symbol: Option<String>,
    /// Source file instead of positional FILE.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// 1-based line in FILE, e.g. to disambiguate a name.
    #[arg(long, value_name = "N")]
    line: Option<NonZeroU32>,
    /// Exact 1-based character column (requires a file and line).
    #[arg(long, value_name = "N")]
    col: Option<NonZeroU32>,
}

impl Target {
    fn normalize(mut self, effects: bool) -> Result<Self> {
        ensure!(
            self.file.is_none() || self.positional_file.is_none(),
            "provide FILE or --file, not both"
        );
        self.file = self.file.or(self.positional_file.take());
        validate_target(
            self.file.as_deref(),
            self.line.map(NonZeroU32::get),
            self.col.map(NonZeroU32::get),
            self.symbol.as_deref(),
            effects,
        )?;
        Ok(self)
    }
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Position {
    #[command(flatten)]
    #[serde(flatten)]
    target: Target,
    /// 1-based line.
    #[arg(value_name = "LINE", conflicts_with = "line")]
    #[serde(skip)]
    positional_line: Option<NonZeroU32>,
    /// 1-based column.
    #[arg(value_name = "COL", conflicts_with = "col")]
    #[serde(skip)]
    positional_col: Option<NonZeroU32>,
}

impl Position {
    fn target(mut self) -> Result<Target> {
        self.target.line = self.target.line.or(self.positional_line);
        self.target.col = self.target.col.or(self.positional_col);
        self.target.normalize(false)
    }
}

#[derive(Args, Deserialize)]
pub(crate) struct Locations {
    #[command(flatten)]
    #[serde(flatten)]
    pos: Position,
    /// Maximum number of locations to return.
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
#[command(
    after_help = "Examples:\n  erythro context rename --symbol Config::old --to renamed --file src/lib.rs\n  erythro context rename --symbol old renamed\n  erythro context rename src/lib.rs 1 4 renamed"
)]
pub(crate) struct Rename {
    #[command(flatten)]
    #[serde(flatten)]
    target: Target,
    /// 1-based line, or the new name after FILE with --symbol.
    #[arg(value_name = "LINE")]
    #[serde(skip)]
    line_or_name: Option<String>,
    /// 1-based character column.
    #[arg(
        value_name = "COL",
        conflicts_with = "col",
        requires = "positional_name"
    )]
    #[serde(skip)]
    positional_col: Option<NonZeroU32>,
    /// Replacement name after FILE LINE COL.
    #[arg(value_name = "NEW_NAME", conflicts_with = "new_name")]
    #[serde(skip)]
    positional_name: Option<String>,
    /// Replacement name when renaming by symbol.
    #[arg(long = "to", visible_alias = "new-name", value_name = "NEW_NAME")]
    new_name: Option<String>,
    /// Write the edits to disk instead of previewing them.
    #[arg(long)]
    #[serde(default)]
    apply: bool,
}

impl Rename {
    fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        let mut target = self.target;
        // Only CLI positionals can supply the shorthand name. Never reinterpret
        // an MCP file or an explicit --file as the destination of a rename.
        let new_name = if let Some(col) = self.positional_col {
            ensure!(target.line.is_none(), "provide LINE or --line, not both");
            target.line = Some(
                self.line_or_name
                    .context("missing LINE")?
                    .parse()
                    .context("LINE must be a positive integer")?,
            );
            target.col = Some(col);
            self.positional_name
        } else if target.symbol.is_some() && self.new_name.is_none() {
            self.line_or_name
                .or_else(|| {
                    target
                        .positional_file
                        .take()?
                        .into_os_string()
                        .into_string()
                        .ok()
                })
                .filter(|s| !s.contains(['/', '\\', '.']) && s.parse::<u32>().is_err())
        } else {
            ensure!(
                self.line_or_name.is_none(),
                "expected FILE LINE COL NEW_NAME or --symbol NAME --to NEW_NAME [FILE]"
            );
            self.new_name
        }
        .context("rename requires new_name (--to NEW_NAME)")?;
        ensure!(!new_name.trim().is_empty(), "new_name must not be empty");
        let target = target.normalize(false)?;
        request(
            "context.rename",
            ContextRenameParams {
                ctx,
                file: target.file,
                line: target.line.map(NonZeroU32::get),
                col: target.col.map(NonZeroU32::get),
                symbol: target.symbol,
                new_name,
                apply: self.apply,
            },
        )
    }
}

#[derive(Subcommand, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Context {
    /// Run up to 16 read-only lookups in one request.
    #[serde(skip)]
    Batch(Batch),
    /// List declarations in a Rust source file.
    Outline {
        #[serde(rename(deserialize = "file"), alias = "path")]
        path: PathBuf,
    },
    /// Search symbols, including locked dependencies by default.
    #[command(name = "search")]
    SearchApi {
        query: String,
        #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
        include_deps: Option<bool>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Look up a signature, documentation and definition.
    Symbol(Position),
    /// Find callers and other references to a symbol.
    #[command(name = "refs")]
    References(Locations),
    /// Find implementations of a trait.
    #[command(name = "impls")]
    Implementations(Locations),
    /// Expand a macro by name or source position.
    #[command(name = "expand")]
    ExpandMacro(Position),
    /// Preview a semantic rename. Only --apply writes the edits to disk.
    Rename(Rename),
    // MCP routes effects through rust_context; the CLI exposes a top-level command.
    #[command(skip)]
    Effects(Target),
}

impl Context {
    pub(crate) fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        match self {
            Self::Batch(batch) => batch.request(ctx, std::io::stdin().lock()),
            Self::Outline { path } => {
                nonempty("path", &path.to_string_lossy())?;
                request("context.outline", ContextOutlineParams { ctx, path })
            }
            Self::SearchApi {
                query,
                include_deps,
                limit,
            } => {
                nonempty("query", &query)?;
                request(
                    "context.search_api",
                    ContextSearchApiParams {
                        ctx,
                        query,
                        include_deps: include_deps.unwrap_or(true),
                        limit,
                    },
                )
            }
            Self::Symbol(pos) => {
                let p = pos.target()?;
                request(
                    "context.symbol",
                    ContextSymbolParams {
                        ctx,
                        file: p.file,
                        line: p.line.map(NonZeroU32::get),
                        col: p.col.map(NonZeroU32::get),
                        symbol: p.symbol,
                    },
                )
            }
            Self::References(l) => request("context.references", l.params(ctx)?),
            Self::Implementations(l) => request("context.implementations", l.params(ctx)?),
            Self::ExpandMacro(pos) => {
                let p = pos.target()?;
                request(
                    "context.expand_macro",
                    ContextExpandMacroParams {
                        ctx,
                        file: p.file,
                        line: p.line.map(NonZeroU32::get),
                        col: p.col.map(NonZeroU32::get),
                        symbol: p.symbol,
                    },
                )
            }
            Self::Rename(rename) => rename.request(ctx),
            Self::Effects(target) => {
                let p = target.normalize(true)?;
                request(
                    "effects.inspect",
                    EffectsInspectParams {
                        ctx,
                        file: p.file,
                        line: p.line.map(NonZeroU32::get),
                        col: p.col.map(NonZeroU32::get),
                        symbol: p.symbol,
                    },
                )
            }
        }
    }
}

impl Locations {
    fn params(self, ctx: ClientContext) -> Result<ContextLocationsParams> {
        let p = self.pos.target()?;
        Ok(ContextLocationsParams {
            ctx,
            file: p.file,
            line: p.line.map(NonZeroU32::get),
            col: p.col.map(NonZeroU32::get),
            symbol: p.symbol,
            limit: self.limit,
        })
    }
}

#[derive(Subcommand)]
pub(crate) enum Daemon {
    /// Run the coordinator in the foreground.
    Start {
        #[arg(long)]
        lanes_dir: Option<PathBuf>,
        #[arg(long)]
        trust_file: Option<PathBuf>,
        #[arg(long)]
        debounce_ms: Option<u64>,
        /// Global CPU budget across worktrees.
        #[arg(long)]
        jobs: Option<NonZeroUsize>,
    },
    /// Shut down the running daemon without starting a new one.
    #[command(visible_alias = "shutdown")]
    Stop,
    /// Ping the running daemon without starting a new one.
    Status,
}

impl Command {
    pub(crate) fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        match self {
            Self::Trust { untrust, dir } => {
                let mut ctx = ctx;
                let prefix = if let Some(dir) = dir {
                    ensure!(
                        ctx.root.is_none(),
                        "pass --dir PATH or --root PATH, not both"
                    );
                    ensure!(
                        !dir.to_string_lossy().trim().is_empty(),
                        "--dir must not be empty"
                    );
                    let base = ctx
                        .cwd
                        .clone()
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                    ctx.root = Some(base.join(dir));
                    true
                } else {
                    false
                };
                request(
                    "workspace.trust",
                    WorkspaceTrustParams {
                        ctx,
                        trusted: !untrust,
                        prefix,
                    },
                )
            }
            Self::Overview => request("workspace.overview", WorkspaceOverviewParams { ctx }),
            Self::Docs(docs) => docs.request(ctx),
            Self::Status => request(
                "workspace.status",
                WorkspaceStatusParams {
                    ctx,
                    client_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                },
            ),
            Self::Check(check) => request("diagnostics.get", check.params(ctx)),
            Self::Test(test) => request("tests.run", test.params(ctx)),
            Self::Verify(verify) => verify.request(ctx),
            Self::Effects(effects) => Context::Effects(effects).request(ctx),
            Self::Logs { job_id, tail } => request(
                "build.logs",
                BuildLogsParams {
                    ctx,
                    job_id,
                    tail_lines: tail,
                },
            ),
            Self::Cancel { job_id } => request("job.cancel", JobCancelParams { ctx, job_id }),
            Self::Context(context) => context.request(ctx),
            Self::Daemon(Daemon::Stop) => request("daemon.shutdown", json!({})),
            Self::Daemon(Daemon::Status) => request("daemon.ping", json!({})),
            Self::Daemon(Daemon::Start { .. }) | Self::Mcp | Self::Doctor | Self::Setup(_) => {
                unreachable!("handled locally")
            }
        }
    }
}
