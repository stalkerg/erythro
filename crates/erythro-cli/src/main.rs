//! `erythro` CLI and MCP stdio facade.
mod client;
mod doctor;
mod mcp;
mod output;
mod setup;

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Result, ensure};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{ArgGroup, Args, CommandFactory, Parser, Subcommand};
use erythro_cargo::{CargoBackendConfig, RealCargoBackend};
use erythro_daemon::{DaemonConfig, DaemonServer};
use erythro_docs::{DocsBackendConfig, RealDocsBackend};
use erythro_lsp::{LspBackendConfig, RustAnalyzerBackend};
use erythro_protocol::*;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use client::{capture_client_context, request};

#[derive(Parser)]
#[command(
    name = "erythro",
    version,
    about = "Rust workspace checks, tests, deep verification and semantic navigation"
)]
struct Cli {
    /// Unix socket (default: ERYTHRO_SOCKET or the user runtime directory).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Workspace root (default: discover from the current directory).
    #[arg(long, global = true, value_name = "PATH")]
    root: Option<PathBuf>,
    /// Print JSON (compact by default).
    #[arg(long, global = true, conflicts_with = "pretty")]
    json: bool,
    /// Return the full, unmodified daemon result instead of compact JSON.
    #[arg(long, global = true, conflicts_with = "pretty")]
    full: bool,
    /// Print human-readable summaries and formatted results.
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check local tools and daemon reachability without starting it or trusting a workspace.
    Doctor,
    /// Install the embedded skill and configure a coding agent's MCP server.
    Setup(setup::Setup),
    /// Allow build scripts and proc macros for this workspace, or revoke trust.
    Trust {
        #[arg(long)]
        untrust: bool,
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
    Effects(Effects),
    /// Fetch the output of a job (default: the latest).
    Logs {
        #[arg(long)]
        job_id: Option<JobId>,
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Query Rust symbols using 1-based line and column numbers.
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
struct Check {
    #[command(flatten)]
    build: Build,
    /// Run clippy rather than cargo check.
    #[arg(long)]
    clippy: bool,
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

const LINKERS: &[&str] = &["default", "auto", "lld", "mold", "wild"];

#[derive(Args)]
struct Test {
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
struct VerifyScope {
    /// Select one or more packages (repeatable).
    #[arg(short = 'p', long = "package", value_name = "NAME")]
    packages: Vec<String>,
    /// Limit the verification run in milliseconds.
    #[arg(long, value_name = "N")]
    timeout_ms: Option<u64>,
}

#[derive(Subcommand)]
enum Verify {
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
struct Docs {
    /// Rust paths to look up together (up to 32). Use "erythro" or "self" alone for capabilities.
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

const MAX_DOC_PATHS: usize = 32;

// CLI modes and MCP actions share validation and protocol translation.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum DocsAction {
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
    fn request(self, ctx: ClientContext, full: bool) -> Result<RpcRequest> {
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
struct Effects {
    file: PathBuf,
    /// 1-based line.
    #[arg(long)]
    line: Option<NonZeroU32>,
    /// 1-based column.
    #[arg(long)]
    col: Option<NonZeroU32>,
    #[arg(long)]
    symbol: Option<String>,
}

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    file: PathBuf,
    /// 1-based line.
    line: NonZeroU32,
    /// 1-based column.
    col: NonZeroU32,
}

#[derive(Args, Deserialize)]
struct Locations {
    #[command(flatten)]
    #[serde(flatten)]
    pos: Position,
    #[arg(long)]
    limit: Option<usize>,
}

#[derive(Subcommand, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Context {
    /// List declarations in a Rust source file.
    Outline { path: PathBuf },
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
    /// Find references to a symbol.
    #[command(name = "refs")]
    References(Locations),
    /// Find implementations of a trait.
    #[command(name = "impls")]
    Implementations(Locations),
    /// Expand a macro at a source position.
    #[command(name = "expand")]
    ExpandMacro(Position),
    /// Preview a semantic rename. Only --apply writes the edits to disk.
    Rename {
        #[command(flatten)]
        #[serde(flatten)]
        pos: Position,
        new_name: String,
        /// Write the edits to disk instead of previewing them.
        #[arg(long)]
        #[serde(default)]
        apply: bool,
    },
    // MCP routes effects through rust_context; the CLI exposes a top-level command.
    #[command(skip)]
    Effects(Effects),
}

impl Context {
    fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        match self {
            Self::Outline { path } => {
                request("context.outline", ContextOutlineParams { ctx, path })
            }
            Self::SearchApi {
                query,
                include_deps,
                limit,
            } => request(
                "context.search_api",
                ContextSearchApiParams {
                    ctx,
                    query,
                    include_deps: include_deps.unwrap_or(true),
                    limit,
                },
            ),
            Self::Symbol(p) => request(
                "context.symbol",
                ContextSymbolParams {
                    ctx,
                    file: p.file,
                    line: p.line.get(),
                    col: p.col.get(),
                },
            ),
            Self::References(l) => request("context.references", l.params(ctx)),
            Self::Implementations(l) => request("context.implementations", l.params(ctx)),
            Self::ExpandMacro(p) => request(
                "context.expand_macro",
                ContextExpandMacroParams {
                    ctx,
                    file: p.file,
                    line: p.line.get(),
                    col: p.col.get(),
                },
            ),
            Self::Rename {
                pos,
                new_name,
                apply,
            } => {
                ensure!(!new_name.trim().is_empty(), "new_name must not be empty");
                request(
                    "context.rename",
                    ContextRenameParams {
                        ctx,
                        file: pos.file,
                        line: pos.line.get(),
                        col: pos.col.get(),
                        new_name,
                        apply,
                    },
                )
            }
            Self::Effects(p) => request(
                "effects.inspect",
                EffectsInspectParams {
                    ctx,
                    file: p.file,
                    line: p.line.map(NonZeroU32::get),
                    col: p.col.map(NonZeroU32::get),
                    symbol: p.symbol,
                },
            ),
        }
    }
}

impl Locations {
    fn params(self, ctx: ClientContext) -> ContextLocationsParams {
        ContextLocationsParams {
            ctx,
            file: self.pos.file,
            line: self.pos.line.get(),
            col: self.pos.col.get(),
            limit: self.limit,
        }
    }
}

#[derive(Subcommand)]
enum Daemon {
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
    Stop,
    /// Ping the running daemon without starting a new one.
    Status,
}

impl Command {
    fn request(self, ctx: ClientContext) -> Result<RpcRequest> {
        match self {
            Self::Trust { untrust } => request(
                "workspace.trust",
                WorkspaceTrustParams {
                    ctx,
                    trusted: !untrust,
                },
            ),
            Self::Overview => request("workspace.overview", WorkspaceOverviewParams { ctx }),
            Self::Docs(docs) => docs.request(ctx),
            Self::Status => request("workspace.status", WorkspaceStatusParams { ctx }),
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

async fn run(cli: Cli) -> Result<ExitCode> {
    let socket = cli.socket.unwrap_or_else(default_socket_path);
    let command = match cli.command {
        Command::Doctor => return doctor::run(&socket, cli.pretty).await,
        Command::Setup(setup) => return setup.run(&socket, cli.root, cli.pretty).await,
        Command::Mcp => {
            mcp::serve(&socket, cli.root).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Daemon(Daemon::Start {
            lanes_dir,
            trust_file,
            debounce_ms,
            jobs,
        }) => {
            let mut config = DaemonConfig {
                socket_path: socket,
                ..Default::default()
            };
            if let Some(file) = trust_file {
                config.trust_file = file;
            }
            if let Some(ms) = debounce_ms {
                config.debounce_ms = ms;
            }
            if let Some(jobs) = jobs {
                config.global_cpu_budget = jobs.get();
            }
            let mut cargo_config = CargoBackendConfig::default();
            if let Some(path) = lanes_dir {
                cargo_config.lanes_root = path;
            }
            let cargo = Arc::new(RealCargoBackend::new(cargo_config));
            let lsp = Arc::new(RustAnalyzerBackend::new(LspBackendConfig::default()));
            let docs = Arc::new(RealDocsBackend::new(DocsBackendConfig::default()));
            DaemonServer::new(config, cargo, lsp)
                .with_docs(docs)
                .run()
                .await?;
            return Ok(ExitCode::SUCCESS);
        }
        command => command,
    };
    let req = command.request(capture_client_context(cli.root)?)?;
    let (result, ok) = match client::call(&socket, &req).await {
        Ok(result) => {
            let ok = client::succeeded(&req, &result);
            (result, ok)
        }
        Err(error) => {
            println!("{}", json!({"error":error}));
            return Ok(ExitCode::FAILURE);
        }
    };
    if cli.pretty {
        println!("{}", output::pretty(&req.method, result)?);
    } else if cli.full {
        println!("{result}");
    } else {
        println!("{}", output::compact(&req.method, result)?);
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // clap checks conflicts within each subcommand before propagating globals.
    // Also reject flags split across levels, e.g. --pretty check --full.
    if cli.pretty && (cli.full || cli.json) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--pretty cannot be combined with --full or --json",
            )
            .exit();
    }
    let mcp = matches!(cli.command, Command::Mcp);
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    // Only the daemon needs a pool. Keep short-lived shell invocations cheap.
    let mut runtime = if matches!(cli.command, Command::Daemon(Daemon::Start { .. })) {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    match runtime
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(run(cli)))
    {
        Ok(code) => code,
        Err(error) => {
            if mcp {
                eprintln!("{error:#}");
            } else {
                println!("{}", json!({"error": {"message":format!("{error:#}")}}));
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> Cli {
        Cli::try_parse_from(std::iter::once("erythro").chain(args.split_whitespace())).unwrap()
    }

    fn rpc(args: &str) -> RpcRequest {
        let cli = parse(args);
        cli.command
            .request(ClientContext {
                root: cli.root,
                ..Default::default()
            })
            .unwrap()
    }

    #[test]
    fn clap_graph_and_global_flags() {
        Cli::command().debug_assert();
        let cli = parse(
            "daemon start --jobs 3 --socket run.sock --lanes-dir lanes --trust-file db --debounce-ms 0",
        );
        assert_eq!(cli.socket, Some("run.sock".into()));
        assert!(
            matches!(cli.command, Command::Daemon(Daemon::Start { jobs: Some(j), .. }) if j.get() == 3)
        );
        assert!(Cli::try_parse_from(["erythro", "daemon", "start", "--jobs", "0"]).is_err());
        assert_eq!(rpc("daemon stop").method, "daemon.shutdown");
        assert_eq!(rpc("daemon status").method, "daemon.ping");
        assert_eq!(rpc("trust --untrust --json").params["trusted"], false);
        assert_eq!(rpc("logs --job-id 8 --tail 10").params["tail_lines"], 10);
        assert_eq!(rpc("cancel --job-id 8").params["job_id"], "8");
        assert!(parse("check --json --full").full);
        assert!(parse("--full context outline lib.rs").full);
        assert!(Cli::try_parse_from(["erythro", "check", "--pretty", "--full"]).is_err());
    }

    #[test]
    fn check_maps_spec_and_rejects_ambiguous_targets() {
        assert_eq!(rpc("check").params["retry_superseded"], false);
        assert_eq!(
            rpc("check --retry-superseded").params["retry_superseded"],
            true
        );
        let req = rpc(
            "--root /repo check --clippy --package a -p b --lib --target host --features one,two --no-default-features --min-level l1 --wait-ms 17 --severity warning --limit 2 --diff-from 9 --force-refresh --touched a.rs --touched b.rs --unlocked",
        );
        assert_eq!(req.method, "diagnostics.get");
        let p: DiagnosticsGetParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.ctx.root, Some("/repo".into()));
        assert_eq!(p.command, Some(CheckCommand::Clippy));
        assert_eq!(p.packages, ["a", "b"]);
        assert_eq!(p.target_kinds, Some(TargetKindScope::Lib));
        assert_eq!(p.target_triple.as_deref(), Some("host"));
        assert_eq!(p.features, ["one", "two"]);
        assert_eq!(p.min_level, Some(CheckLevel::L1));
        assert_eq!(p.severity, Some(DiagnosticSeverity::Warning));
        assert_eq!(p.touched_paths.len(), 2);
        assert_eq!(p.diff_from_revision, Some(9));
        assert_eq!(p.lockfile_mode, Some(LockfileMode::Unlocked));
        assert!(Cli::try_parse_from(["erythro", "check", "--lib", "--all-targets"]).is_err());
        assert!(Cli::try_parse_from(["erythro", "check", "--workspace", "-p", "a"]).is_err());
        assert_eq!(
            rpc("check --workspace --all-targets").params["workspace"],
            true
        );
    }

    #[test]
    fn test_and_context_mapping() {
        let affected = rpc("test --mode affected --touched src/lib.rs");
        assert_eq!(affected.params["mode"], "affected");
        assert_eq!(affected.params["touched_paths"][0], "src/lib.rs");
        let req = rpc(
            "test --mode filter --filter smoke -p leaf --doctests --all-features --timeout-ms 200 --touched lib.rs",
        );
        assert_eq!(req.method, "tests.run");
        let p: TestsRunParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.mode, Some(TestRunMode::Filter));
        assert_eq!(p.filter.as_deref(), Some("smoke"));
        assert!(p.all_features && p.include_doctests);
        assert_eq!(p.timeout_ms, Some(200));
        assert_eq!(rpc("context refs lib.rs 3 8 --limit 2").params["col"], 8);
        assert_eq!(
            rpc("context search Foo --include-deps=false").params["include_deps"],
            false
        );
        assert_eq!(
            rpc("context outline src/lib.rs").params["path"],
            "src/lib.rs"
        );
        assert!(Cli::try_parse_from(["erythro", "context", "symbol", "lib.rs", "0", "1"]).is_err());
    }

    #[test]
    fn test_runner_overrides_and_trailing_args_are_opt_in() {
        let defaults = rpc("test").params;
        assert!(defaults["test_threads"].is_null());
        assert_eq!(defaults["extra_args"], json!([]));
        assert_eq!(defaults["no_hooks"], false);
        let req = rpc("test --test-threads 2 --no-hooks -- --skip slow --exact");
        let p: TestsRunParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.test_threads, Some(2));
        assert!(p.no_hooks);
        assert_eq!(p.extra_args, ["--skip", "slow", "--exact"]);
        assert!(Cli::try_parse_from(["erythro", "test", "--test-threads", "0"]).is_err());
        assert!(Cli::try_parse_from(["erythro", "test", "--skip", "slow"]).is_err());
    }

    #[test]
    fn context_rename_is_a_preview_unless_apply_is_explicit() {
        for apply in [false, true] {
            let flag = if apply { " --apply" } else { "" };
            let req = rpc(&format!("context rename src/lib.rs 3 9 new_name{flag}"));
            assert_eq!(req.method, "context.rename");
            let p: ContextRenameParams = serde_json::from_value(req.params).unwrap();
            assert_eq!(p.file, PathBuf::from("src/lib.rs"));
            assert_eq!((p.line, p.col), (3, 9));
            assert_eq!(p.new_name, "new_name");
            assert_eq!(p.apply, apply);
        }
        assert!(
            Cli::try_parse_from(["erythro", "context", "rename", "lib.rs", "1", "0", "x"]).is_err()
        );
        assert!(Cli::try_parse_from(["erythro", "context", "rename", "lib.rs", "1", "1"]).is_err());
    }

    #[test]
    fn test_accelerators_are_opt_in_and_typed() {
        let baseline = rpc("test");
        assert!(baseline.params["linker"].is_null() && baseline.params["codegen"].is_null());
        for linker in ["default", "auto", "lld", "mold", "wild"] {
            for codegen in ["llvm", "cranelift"] {
                let run = rpc(&format!("test --linker {linker} --codegen {codegen}"));
                assert_eq!(run.params["linker"], linker);
                assert_eq!(run.params["codegen"], codegen);
            }
        }
        assert!(Cli::try_parse_from(["erythro", "test", "--linker", "custom"]).is_err());
        assert!(Cli::try_parse_from(["erythro", "test", "--codegen", "custom"]).is_err());
    }

    #[test]
    fn verify_subcommands_select_the_right_rpc_and_scope() {
        assert!(matches!(parse("doctor --pretty").command, Command::Doctor));
        let discover = rpc("verify discover --package core -p api");
        assert_eq!(discover.method, "verify.discover");
        assert_eq!(discover.params["packages"], json!(["core", "api"]));
        assert!(discover.params.get("kind").is_none());
        for (args, kind) in [
            ("miri", VerifyKind::Miri),
            ("sanitizer --sanitizer thread", VerifyKind::Sanitizer),
            ("mutants --file a.rs --file b.rs", VerifyKind::Mutants),
            ("harness --kind proptest --cases 64", VerifyKind::Harness),
        ] {
            let req = rpc(&format!(
                "verify {args} --root /repo -p a --package b --target smoke --timeout-ms 400"
            ));
            assert_eq!(req.method, "verify.run");
            let p: VerifyRunParams = serde_json::from_value(req.params).unwrap();
            assert_eq!(p.kind, kind);
            assert_eq!(p.ctx.root, Some("/repo".into()));
            assert_eq!(p.packages, ["a", "b"]);
            assert_eq!(p.target.as_deref(), Some("smoke"));
            assert_eq!(p.timeout_ms, Some(400));
            assert_eq!(
                p.sanitizer,
                (kind == VerifyKind::Sanitizer).then_some(SanitizerKind::Thread)
            );
            assert_eq!(
                p.harness_kind,
                (kind == VerifyKind::Harness).then_some(HarnessKind::Proptest)
            );
            assert_eq!(p.cases, (kind == VerifyKind::Harness).then_some(64));
            if kind == VerifyKind::Mutants {
                assert_eq!(p.files, [PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
            } else {
                assert!(p.files.is_empty());
            }
        }
        for args in [
            "verify discover --target smoke",
            "verify miri --file a.rs",
            "verify sanitizer --sanitizer memory",
            "verify mutants --cases 1",
            "verify harness --kind custom",
            "verify harness --cases 0",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("erythro").chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn docs_defaults_and_aliases_discover_erythro_and_rust() {
        for args in [
            "docs",
            "docs --self",
            "docs self",
            "docs erythro",
            "docs --rust",
        ] {
            let req = rpc(args);
            assert_eq!(req.method, "docs.capabilities");
            assert_eq!(req.params["include_self"], args != "docs --rust");
            assert_eq!(req.params["include_rust"], true);
        }
        assert!(parse("docs --rust --pretty").pretty);
    }

    #[test]
    fn docs_crates_and_search_have_different_std_defaults() {
        let crates = rpc("docs --crates");
        assert_eq!(crates.method, "docs.crates");
        assert_eq!(crates.params["include_deps"], true);
        assert_eq!(crates.params["include_std"], true);
        let local = rpc("docs --crates --no-deps --no-std");
        assert_eq!(local.params["include_deps"], false);
        assert_eq!(local.params["include_std"], false);

        let search = rpc("docs --search watch");
        assert_eq!(search.method, "docs.search");
        assert_eq!(search.params["query"], "watch");
        assert_eq!(search.params["include_deps"], true);
        assert_eq!(search.params["include_std"], false);
        assert!(search.params["crate_name"].is_null() && search.params["limit"].is_null());
        let req = rpc("--root /repo docs --search init --crate std --no-deps --std --limit 3");
        let p: DocsSearchParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.ctx.root, Some("/repo".into()));
        assert_eq!(p.crate_name.as_deref(), Some("std"));
        assert_eq!(p.limit, Some(3));
        assert!(!p.include_deps && p.include_std);
    }

    #[test]
    fn docs_item_forwards_the_path_child_budget_and_global_full_flag() {
        let req = rpc("docs tokio::sync::watch");
        assert_eq!(req.method, "docs.item");
        assert_eq!(req.params["path"], "tokio::sync::watch");
        assert!(req.params["max_children"].is_null());
        assert_eq!(req.params["include_full_docs"], false);
        for args in [
            "--full docs std::sync::OnceLock --max-children 5",
            "docs std::sync::OnceLock --max-children 5 --full",
        ] {
            let p: DocsItemParams = serde_json::from_value(rpc(args).params).unwrap();
            assert_eq!(p.path, "std::sync::OnceLock");
            assert_eq!(p.max_children, Some(5));
            assert!(p.include_full_docs);
        }
    }

    #[test]
    fn docs_batches_multiple_paths_in_order_even_with_capability_aliases() {
        let req = rpc("docs tokio::sync::watch::Sender tokio::sync::watch::Receiver");
        assert_eq!(req.method, "docs.items");
        assert_eq!(
            req.params["paths"],
            json!(["tokio::sync::watch::Sender", "tokio::sync::watch::Receiver"])
        );
        assert!(req.params["max_children"].is_null());
        assert_eq!(req.params["include_full_docs"], false);
        let req = rpc("--full docs self erythro pkg::Thing --max-children 7");
        assert_eq!(req.method, "docs.items");
        let p: DocsItemsParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.paths, ["self", "erythro", "pkg::Thing"]);
        assert_eq!(p.max_children, Some(7));
        assert!(p.include_full_docs);
    }

    #[test]
    fn docs_rejects_conflicting_modes_and_misplaced_options() {
        for args in [
            "--self --rust",
            "--rust std",
            "--crates std tokio",
            "std tokio --self",
            "--crates --search send",
            "std --search send",
            "--std",
            "--no-deps",
            "--self --no-deps",
            "--crates --std",
            "--crates --limit 2",
            "--rust --crate std",
            "--search send --max-children 2",
            "--search send --no-std",
            "tokio --no-std",
            "--crate tokio",
            "tokio --limit 3",
            "--max-children 4",
            "--search send --limit -1",
        ] {
            assert!(
                Cli::try_parse_from(
                    ["erythro", "docs"]
                        .into_iter()
                        .chain(args.split_whitespace())
                )
                .is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn effects_supports_file_position_and_symbol() {
        let req = rpc("effects src/lib.rs --line 2 --col 3 --symbol load");
        assert_eq!(req.method, "effects.inspect");
        let p: EffectsInspectParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.file, PathBuf::from("src/lib.rs"));
        assert_eq!((p.line, p.col), (Some(2), Some(3)));
        assert_eq!(p.symbol.as_deref(), Some("load"));
        let file = rpc("effects src/lib.rs");
        assert!(file.params["line"].is_null() && file.params["symbol"].is_null());
        assert!(Cli::try_parse_from(["erythro", "effects", "lib.rs", "--line", "0"]).is_err());
    }

    #[test]
    fn replay_harness_help_lists_legacy_and_real_modes() {
        let output = std::process::Command::new("python3")
            .arg("-B")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../benchmarks/scripts/wf_replay_harness.py"
            ))
            .arg("--help")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let help = String::from_utf8(output.stdout).unwrap();
        for option in [
            "--erythro-bin",
            "baseline",
            "simulated-erythro",
            "both",
            "erythro",
            "all",
        ] {
            assert!(help.contains(option), "missing {option}");
        }
    }
}
