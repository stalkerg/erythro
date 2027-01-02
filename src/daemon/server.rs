//! RPC routing and worktree lifecycle. Only trusted sessions own a watcher,
//! admit Cargo work, or start a semantic worker.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::*;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, from_value, json, to_value};
use tokio::sync::{Mutex as AsyncMutex, RwLockReadGuard};
use tokio::time::{sleep, timeout};

use crate::daemon::DaemonServer;
use crate::daemon::context::Query;
use crate::daemon::resolve;
use crate::daemon::scheduler::{
    Priority, Scheduler, Task, Work, diagnostics_response, skipped_verification,
};
use crate::daemon::transport;
use crate::daemon::trust::TrustStore;
use crate::daemon::watcher::Watching;
use crate::daemon::workspace::{
    Workspace, discover_cargo_root, discover_root, verify_workspace_root,
};

impl DaemonServer {
    /// Serve clients until a daemon.shutdown request.
    pub async fn run(self) -> Result<()> {
        self.run_until(std::future::pending()).await
    }

    /// Also accept an external shutdown signal, using the same cleanup path.
    pub async fn run_until(self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let socket = self.config.socket_path.clone();
        let daemon = Arc::new(Coordinator {
            trust: Arc::new(AsyncMutex::new(TrustStore::load(
                self.config.trust_file.clone(),
                self.config.auto_trust,
                self.config.trusted_dirs.clone(),
            )?)),
            scheduler: Scheduler::new(self.cargo.clone(), self.config.global_cpu_budget),
            trees: Mutex::default(),
            server: self,
        });
        transport::serve(daemon, &socket, shutdown).await
    }
}

pub(crate) struct Coordinator {
    pub(crate) server: DaemonServer,
    trust: Arc<AsyncMutex<TrustStore>>,
    trees: Mutex<HashMap<PathBuf, Arc<Workspace>>>,
    scheduler: Arc<Scheduler>,
}

#[derive(Debug, thiserror::Error)]
#[error("untrusted_workspace: use workspace.trust before running tools")]
pub(crate) struct Untrusted;

impl Coordinator {
    pub async fn maintain(self: Arc<Self>) {
        let cfg = &self.server.config;
        loop {
            sleep(Duration::from_secs(30)).await;
            let pss = self.server.cargo.sample_total_pss_mb().await;
            let (idle, max) = if pss > cfg.max_pss_mb {
                (0, 0)
            } else {
                (cfg.semantic_idle_secs, cfg.max_semantic_workers)
            };
            self.server.lsp.reap_idle(idle, max).await;
            if let Err(error) = self.scheduler.gc().await {
                tracing::warn!(%error, "artifact lane GC failed");
            }
        }
    }

    pub async fn shutdown(&self) {
        self.scheduler.shutdown().await;
        let trees: Vec<_> = self.trees.lock().unwrap().values().cloned().collect();
        for tree in trees {
            if tree.session.write().await.take().is_some()
                && let Err(error) = self.server.lsp.stop_worktree(&tree.id).await
            {
                tracing::warn!(%error, "failed to stop semantic worker");
            }
        }
    }

    fn tree(&self, root: PathBuf) -> Arc<Workspace> {
        let mut trees = self.trees.lock().unwrap();
        trees
            .entry(root.clone())
            .or_insert_with(|| Arc::new(Workspace::new(root, self.server.docs.clone())))
            .clone()
    }

    pub(crate) async fn open(self: &Arc<Self>, ctx: &ClientContext) -> Result<Arc<Workspace>> {
        self.open_root(discover_root(ctx).await?, ctx).await
    }

    async fn open_root(
        self: &Arc<Self>,
        root: PathBuf,
        ctx: &ClientContext,
    ) -> Result<Arc<Workspace>> {
        // A trusted prefix authorizes its Cargo roots, not the whole directory tree.
        verify_workspace_root(&root).await?;
        let tree = self.tree(root);
        let trusted = self.trust.lock().await.is_trusted(&tree.root);
        let has_session = tree.session.read().await.is_some();
        if trusted && !has_session {
            let mut session = tree.session.write().await;
            if session.is_none() && self.trust.lock().await.is_trusted(&tree.root) {
                *session = Some(self.watch(&tree, ctx).await?);
                self.maybe_prewarm_semantic(&tree, ctx.clone());
            }
        } else if !trusted && has_session {
            self.close_if_revoked(&tree).await?;
        }
        Ok(tree)
    }

    async fn stop_session(&self, tree: &Workspace, session: &mut Option<Watching>) -> Result<()> {
        // Speculation runs on the watcher's own task. Dropping it before the
        // last await would abort that task in the middle of revocation.
        if let Some(_watching) = session.take() {
            tree.changes.cancel_debounce();
            self.scheduler.revoke(&tree.id).await;
            self.server.lsp.stop_worktree(&tree.id).await?;
        }
        Ok(())
    }

    async fn close_if_revoked(&self, tree: &Workspace) -> Result<()> {
        let mut session = tree.session.write().await;
        // A concurrent grant may have won the write lease.
        if !self.trust.lock().await.is_trusted(&tree.root) {
            self.stop_session(tree, &mut session).await?;
        }
        Ok(())
    }

    async fn background_session<'a>(
        &self,
        tree: &'a Workspace,
    ) -> Option<RwLockReadGuard<'a, Watching>> {
        let session = trusted(tree).await.ok()?;
        if self.trust.lock().await.is_trusted(&tree.root) {
            return Some(session);
        }
        drop(session);
        if let Err(error) = self.close_if_revoked(tree).await {
            tracing::warn!(%error, "failed to stop revoked worktree");
        }
        None
    }

    fn maybe_prewarm_semantic(self: &Arc<Self>, tree: &Arc<Workspace>, ctx: ClientContext) {
        let config = &self.server.config;
        if !config.prewarm_semantic || config.max_semantic_workers == 0 {
            return;
        }
        let tree = tree.clone();
        let daemon = self.clone();
        tokio::spawn(async move {
            let DaemonServer {
                config, cargo, lsp, ..
            } = &daemon.server;
            // floor(3 * max / 4), without overflowing on large budgets.
            let threshold = config.max_pss_mb - config.max_pss_mb.div_ceil(4);
            // Do not probe tools if revocation began during a slow PSS sample.
            if daemon.background_session(&tree).await.is_none()
                || lsp.state(&tree.id).await != SemanticState::Stopped
                || cargo.sample_total_pss_mb().await >= threshold
                || verify_workspace_root(&tree.root).await.is_err()
                || daemon.background_session(&tree).await.is_none()
            {
                return;
            }
            let toolchain = match cargo.resolve_toolchain(&tree.root, &ctx.env).await {
                Ok(toolchain) => toolchain,
                Err(error) => {
                    tracing::debug!(%error, "semantic prewarm could not resolve toolchain");
                    return;
                }
            };
            // Explicit queries acquire session before semantic. Never wait for
            // a session lease in reverse order, or hold one across startup.
            if lsp.state(&tree.id).await != SemanticState::Stopped
                || daemon.background_session(&tree).await.is_none()
            {
                return;
            }
            let Ok(semantic) = tree.semantic.try_lock() else {
                return;
            };
            if let Err(error) = lsp
                .ensure_started(&tree.id, &tree.root, &toolchain, &ctx.env)
                .await
            {
                tracing::debug!(%error, "semantic prewarm failed");
            }
            drop(semantic);
            if tree.session.read().await.is_none() {
                // An explicit revocation may have stopped the worker before
                // ensure_started finished publishing it.
                if let Err(error) = lsp.stop_worktree(&tree.id).await {
                    tracing::warn!(%error, "failed to stop revoked semantic worker");
                }
            } else {
                // An external revocation during startup still needs cleanup.
                drop(daemon.background_session(&tree).await);
            }
        });
    }

    async fn watch(
        self: &Arc<Self>,
        tree: &Arc<Workspace>,
        ctx: &ClientContext,
    ) -> Result<Watching> {
        let daemon = Arc::downgrade(self);
        let workspace = Arc::downgrade(tree);
        Watching::start(
            tree.root.clone(),
            tree.changes.clone(),
            ctx.clone(),
            Duration::from_millis(self.server.config.debounce_ms.max(1)),
            move |ticket| {
                let daemon = daemon.upgrade();
                let tree = workspace.upgrade();
                async move {
                    if let (Some(daemon), Some(tree)) = (daemon, tree)
                        && let Err(error) = daemon.speculate(&tree, ticket).await
                    {
                        tracing::debug!(%error, "speculative check skipped");
                    }
                }
            },
        )
        .await
    }

    async fn trust(self: &Arc<Self>, p: WorkspaceTrustParams) -> Result<WorkspaceTrustResponse> {
        if p.prefix {
            let input = match p.ctx.root.as_ref().or(p.ctx.cwd.as_ref()) {
                Some(path) => path.clone(),
                None => std::env::current_dir()?,
            };
            let dir = tokio::fs::canonicalize(input).await?;
            ensure!(
                tokio::fs::metadata(&dir).await?.is_dir(),
                "trusted prefix must be a directory: {}",
                dir.display()
            );
            let dir_for_store = dir.clone();
            let mut store = self.trust.clone().lock_owned().await;
            tokio::task::spawn_blocking(move || {
                store.set_prefix_trusted(&dir_for_store, p.trusted)
            })
            .await??;
            if !p.trusted {
                let open_trees: Vec<_> = self.trees.lock().unwrap().values().cloned().collect();
                for tree in open_trees {
                    if !self.trust.lock().await.is_trusted(&tree.root) {
                        self.close_if_revoked(&tree).await?;
                    }
                }
            }
            return Ok(WorkspaceTrustResponse {
                worktree_id: worktree_id_for_path(&dir),
                root: dir,
                trusted: p.trusted,
            });
        }
        let root = discover_root(&p.ctx).await?;
        // Revocation must still work after a manifest is deleted or a package joins a workspace.
        if p.trusted {
            verify_workspace_root(&root).await?;
        }
        let tree = self.tree(root);
        let mut session = tree.session.write().await;
        // Register first so a watcher error cannot leave a silent persistent
        // grant. Speculation cannot acquire its read lease until commit.
        let watching = if p.trusted && session.is_none() {
            Some(self.watch(&tree, &p.ctx).await?)
        } else {
            None
        };
        let root = tree.root.clone();
        let mut store = self.trust.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || store.set_trusted(&root, p.trusted)).await??;
        if p.trusted {
            if let Some(active) = &*session {
                active.update_client(&p.ctx);
            } else {
                *session = watching;
            }
            self.maybe_prewarm_semantic(&tree, p.ctx);
        } else {
            self.stop_session(&tree, &mut session).await?;
            drop(session);
            // Revoking a main checkout also revokes linked worktrees that inherited its trust.
            let open_trees: Vec<_> = self.trees.lock().unwrap().values().cloned().collect();
            for other in open_trees {
                if other.root != tree.root && !self.trust.lock().await.is_trusted(&other.root) {
                    self.close_if_revoked(&other).await?;
                }
            }
        }
        Ok(WorkspaceTrustResponse {
            worktree_id: tree.id.clone(),
            root: tree.root.clone(),
            trusted: p.trusted,
        })
    }

    async fn speculate(&self, tree: &Arc<Workspace>, ticket: u64) -> Result<()> {
        let Some(watch) = self.background_session(tree).await else {
            return Ok(());
        };
        if !tree.changes.is_current(ticket) {
            return Ok(());
        }
        let (generation, params) = watch.speculative_params();
        // The package may have joined another workspace since the grant.
        verify_workspace_root(&tree.root).await?;
        let snapshot = tree.scan(self.server.cargo.as_ref(), &[]).await?;
        drop(watch);
        if snapshot.git_index_locked || !tree.changes.is_current(ticket) {
            return Ok(());
        }
        let Some(session) = self.background_session(tree).await else {
            return Ok(());
        };
        let toolchain = self
            .server
            .cargo
            .resolve_toolchain(&tree.root, &params.ctx.env)
            .await?;
        drop(session);
        let work = Work {
            tree: tree.clone(),
            snapshot,
            task: Task::Check {
                spec: tree.check_spec(&params, toolchain.id()),
                env: params.ctx.env,
                touched: Vec::new(),
            },
        };
        // Hold WatchState across the generation check and synchronous admission so a
        // concurrent overview/pull cannot slip an env or template reset in between.
        if let Some(session) = self.background_session(tree).await {
            session.admit_if_generation(generation, || {
                if tree.changes.is_current(ticket) {
                    self.scheduler.submit(work, Priority::Speculative).map(Some)
                } else {
                    Ok(None)
                }
            })?;
        }
        Ok(())
    }

    async fn overview(
        self: &Arc<Self>,
        p: WorkspaceOverviewParams,
    ) -> Result<WorkspaceOverviewResponse> {
        let tree = self.open(&p.ctx).await?;
        let session = tree.session.read().await;
        let mut response = WorkspaceOverviewResponse {
            root: tree.root.clone(),
            worktree_id: tree.id.clone(),
            trusted: session.is_some(),
            revision_id: 0,
            semantic_state: SemanticState::Stopped,
            semantic_progress: None,
            crates: vec![],
            // The wire type requires a toolchain even when probing it is forbidden.
            toolchain_identity: ToolchainIdentity {
                rustc_path: PathBuf::new(),
                cargo_path: PathBuf::new(),
                clippy_path: None,
                rust_analyzer_path: None,
                nextest_path: None,
                rustc_version: String::new(),
                commit_hash: String::new(),
                host: String::new(),
                sysroot: PathBuf::new(),
            },
        };
        if let Some(watch) = &*session {
            watch.update_client(&p.ctx);
            let cargo = &self.server.cargo;
            // Complete scan first: it drains watcher hints and is not cancellation-safe.
            response.revision_id = tree.scan(cargo.as_ref(), &[]).await?.revision_id;
            let (toolchain_identity, crates) = tokio::try_join!(
                cargo.resolve_toolchain(&tree.root, &p.ctx.env),
                cargo.load_metadata(&tree.root, &p.ctx.env),
            )?;
            response.toolchain_identity = toolchain_identity;
            response.crates = crates;
            response.semantic_state = self.server.lsp.state(&tree.id).await;
            response.semantic_progress = self.server.lsp.progress(&tree.id).await;
        }
        Ok(response)
    }

    async fn status(self: &Arc<Self>, p: WorkspaceStatusParams) -> Result<WorkspaceStatusResponse> {
        let tree = self.open(&p.ctx).await?;
        let session = tree.session.read().await;
        let daemon_version = env!("CARGO_PKG_VERSION");
        let version_warning = match p.client_version.as_deref() {
            Some(v) if v == daemon_version => None,
            Some(v) => Some(format!(
                "client version {v} differs from daemon {daemon_version}; restart the MCP server/session or run `erythro daemon stop`"
            )),
            None => Some(format!(
                "client did not report its version (older than daemon {daemon_version}); restart the MCP server/session or upgrade erythro"
            )),
        };
        let mut response = WorkspaceStatusResponse {
            worktree_id: tree.id.clone(),
            root: tree.root.clone(),
            trusted: session.is_some(),
            revision_id: 0,
            semantic_state: SemanticState::Stopped,
            semantic_progress: None,
            active_jobs: vec![],
            lane_states: vec![],
            total_pss_mb: 0,
            disk_mb: 0,
            version_warning,
        };
        if session.is_some() {
            response.revision_id = tree
                .scan(self.server.cargo.as_ref(), &[])
                .await?
                .revision_id;
            // Failure to resolve a toolchain must not hide running jobs.
            let toolchain_id = self
                .server
                .cargo
                .resolve_toolchain(&tree.root, &p.ctx.env)
                .await
                .ok()
                .map(|toolchain| toolchain.id());
            response.lane_states = self.scheduler.status(&tree.id, toolchain_id).await;
            response.active_jobs = response
                .lane_states
                .iter()
                .filter_map(|l| l.active_job.clone())
                .collect();
            response.disk_mb = response.lane_states.iter().map(|l| l.disk_mb).sum();
            response.total_pss_mb = self.server.cargo.sample_total_pss_mb().await;
            response.semantic_state = self.server.lsp.state(&tree.id).await;
            response.semantic_progress = self.server.lsp.progress(&tree.id).await;
        }
        Ok(response)
    }

    async fn diagnostics_attempt(
        &self,
        tree: &Arc<Workspace>,
        p: &DiagnosticsGetParams,
        started: Instant,
        wait: Duration,
    ) -> Result<DiagnosticsGetResponse> {
        let Ok(session) = pull(tree, &p.ctx).await else {
            let mut response = diagnostics_response(
                &tree.check_spec(p, String::new()),
                0,
                DiagnosticStatus::UntrustedWorkspace,
            );
            response.source = p.min_level.unwrap_or(CheckLevel::L2);
            return Ok(response);
        };
        let local = p.min_level == Some(CheckLevel::L1);
        let _semantic = if local {
            Some(tree.semantic.lock().await)
        } else {
            None
        };
        let (snapshot, _) = tree
            .scan_touched(self.server.cargo.as_ref(), &p.touched_paths)
            .await?;
        let toolchain = self
            .server
            .cargo
            .resolve_toolchain(&tree.root, &p.ctx.env)
            .await?;
        let spec = tree.check_spec(p, toolchain.id());
        if local {
            let lsp = &self.server.lsp;
            let changed = tree.sync_semantic(lsp.as_ref(), &toolchain, &p.ctx).await?;
            let paths = if p.touched_paths.is_empty() {
                &changed
            } else {
                &p.touched_paths
            };
            let mut diagnostics = lsp.file_diagnostics(&tree.id, &tree.root, paths).await?;
            for diagnostic in &mut diagnostics {
                diagnostic.provisional = true;
            }
            let mut result =
                diagnostics_response(&spec, snapshot.revision_id, DiagnosticStatus::Ok);
            if diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error)
            {
                result.status = DiagnosticStatus::Failed;
            }
            result.source = CheckLevel::L1;
            result.completeness = Completeness::FileOnly;
            result.authoritative = false;
            result.diagnostics = diagnostics;
            result.duration_ms = started.elapsed().as_millis() as u64;
            Ok(result)
        } else {
            let priority = if p.force_refresh {
                Priority::Refresh
            } else {
                Priority::Explicit
            };
            let work = Work {
                tree: tree.clone(),
                snapshot,
                task: Task::Check {
                    spec,
                    env: p.ctx.env.clone(),
                    touched: p.touched_paths.clone(),
                },
            };
            let ticket = session.admit_and_record(p, || self.scheduler.submit(work, priority))?;
            drop(session);
            ticket
                .diagnostics(wait.saturating_sub(started.elapsed()))
                .await
        }
    }

    async fn diagnostics(
        self: &Arc<Self>,
        p: DiagnosticsGetParams,
    ) -> Result<DiagnosticsGetResponse> {
        ensure!(
            !matches!(p.command, Some(CheckCommand::Test | CheckCommand::Doctest)),
            "diagnostics.get only accepts check and clippy"
        );
        let started = Instant::now();
        let wait = Duration::from_millis(p.wait_ms.unwrap_or(30_000));
        let tree = self.open(&p.ctx).await?;
        let attempt = || self.diagnostics_attempt(&tree, &p, started, wait);
        let mut response = attempt().await?;
        let remaining = wait.saturating_sub(started.elapsed());
        if p.retry_superseded
            && response.status == DiagnosticStatus::Superseded
            && remaining >= Duration::from_millis(150)
        {
            // Let burst writes settle, then reacquire trust and scan afresh.
            // Both attempts and the delay share the original wait budget.
            sleep((remaining / 3).min(Duration::from_millis(120))).await;
            response = attempt().await?;
        }
        let baseline = p
            .diff_from_revision
            .filter(|_| response.authoritative)
            .and_then(|rev| {
                self.scheduler
                    .baseline(&tree.id, &response.check_spec_id, rev)
            });
        filter(&mut response, &p, baseline.as_deref());
        // Enrich only the visible copy, never the cached L2 result. Do not
        // start a worker or queue behind a semantic request loading build data.
        if response.authoritative
            && response.source == CheckLevel::L2
            && response.status == DiagnosticStatus::Failed
            && response
                .diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error)
            // The L2 wait released its lease. Skip enrichment during revocation or
            // while a semantic request/rename owns the worktree's semantic mutex.
            && let Ok(session) = tree.session.try_read()
            && session.is_some()
            && let Ok(_semantic) = tree.semantic.try_lock()
            && self.server.lsp.state(&tree.id).await == SemanticState::Ready
        {
            let _ = timeout(
                Duration::from_millis(250),
                self.server
                    .lsp
                    .enrich_diagnostics(&tree.id, &tree.root, &mut response.diagnostics),
            )
            .await;
        }
        Ok(response)
    }

    async fn tests(self: &Arc<Self>, p: TestsRunParams) -> Result<TestsRunResponse> {
        let tree = self.open(&p.ctx).await?;
        let session = pull(&tree, &p.ctx).await?;
        ensure!(p.test_threads != Some(0), "test_threads must be positive");
        let (snapshot, edits_through) = tree
            .scan_touched(self.server.cargo.as_ref(), &p.touched_paths)
            .await?;
        let toolchain = self
            .server
            .cargo
            .resolve_toolchain(&tree.root, &p.ctx.env)
            .await?;
        let check = DiagnosticsGetParams {
            ctx: p.ctx.clone(),
            command: Some(CheckCommand::Test),
            workspace: match p.mode {
                Some(TestRunMode::Crate) => Some(false),
                Some(TestRunMode::Workspace) => Some(true),
                _ => None,
            },
            packages: p.packages.clone(),
            features: p.features.clone(),
            all_features: p.all_features,
            no_default_features: p.no_default_features,
            lockfile_mode: p.lockfile_mode,
            ..Default::default()
        };
        let mut spec = tree.check_spec(&check, toolchain.id());
        spec.extra_args = p.extra_args.clone();
        let selection = if p.mode == Some(TestRunMode::Affected) && p.packages.is_empty() {
            let changed_paths = tree.changed_for_tests().await;
            let selection = self
                .server
                .cargo
                .select_affected_packages(&tree.root, &p.ctx.env, &changed_paths)
                .await?;
            spec.workspace = selection.full_workspace;
            if !selection.full_workspace {
                spec.packages = selection.packages.clone();
                if !selection.target_args.is_empty() {
                    spec.target_args = selection.target_args.clone();
                }
            }
            Some(selection)
        } else {
            None
        };
        let work = Work {
            tree: tree.clone(),
            snapshot,
            task: Task::Tests { spec, params: p },
        };
        let ticket = self.scheduler.submit(work, Priority::Explicit)?;
        drop(session);
        ticket.tests(selection, edits_through).await
    }

    async fn discover_verifiers(
        self: &Arc<Self>,
        p: VerifyDiscoverParams,
    ) -> Result<VerifyDiscoverResponse> {
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let cargo = &self.server.cargo;
        let snapshot = tree.scan(cargo.as_ref(), &[]).await?;
        let mut response = cargo
            .discover_verifiers(&tree.root, &p.ctx.env, &p.packages)
            .await?;
        response.revision_id = snapshot.revision_id;
        Ok(response)
    }

    async fn verify(self: &Arc<Self>, p: VerifyRunParams) -> Result<VerifyRunResponse> {
        let tree = self.open(&p.ctx).await?;
        let Ok(session) = pull(&tree, &p.ctx).await else {
            return Ok(skipped_verification(
                p.kind,
                0,
                VerifyStatus::UntrustedWorkspace,
            ));
        };
        let cargo = &self.server.cargo;
        let (snapshot, _) = tree.scan_touched(cargo.as_ref(), &p.touched_paths).await?;
        let toolchain = cargo.resolve_toolchain(&tree.root, &p.ctx.env).await?;
        let work = Work {
            tree: tree.clone(),
            snapshot,
            task: Task::Verify {
                toolchain_id: toolchain.id(),
                params: p,
            },
        };
        let ticket = self.scheduler.submit(work, Priority::Explicit)?;
        drop(session);
        ticket.verify().await
    }

    async fn docs_inputs(
        &self,
        tree: &Workspace,
        ctx: &ClientContext,
    ) -> Result<(RevisionId, ToolchainIdentity)> {
        let cargo = &self.server.cargo;
        let revision_id = tree.scan(cargo.as_ref(), &[]).await?.revision_id;
        let toolchain = cargo.resolve_toolchain(&tree.root, &ctx.env).await?;
        Ok((revision_id, toolchain))
    }

    async fn docs_capabilities(
        self: &Arc<Self>,
        p: DocsCapabilitiesParams,
    ) -> Result<DocsCapabilitiesResponse> {
        let tree = match discover_cargo_root(&p.ctx).await {
            Some(root) => Some(self.open_root(root, &p.ctx).await?),
            None => None,
        };
        // Keep the trust lease through the backend call, just as for other pulls.
        let (session, revision_id, toolchain) = if let Some(tree) = &tree
            && let Ok(session) = pull(tree, &p.ctx).await
        {
            let (rev, toolchain) = self.docs_inputs(tree, &p.ctx).await?;
            (Some(session), rev, Some(toolchain))
        } else {
            (None, 0, None)
        };
        let mut response = self
            .server
            .docs
            .capabilities(
                tree.as_ref().map(|tree| tree.root.as_path()),
                &p.ctx.env,
                session.is_some(),
                toolchain.as_ref(),
                p.include_self,
                p.include_rust,
            )
            .await?;
        response.revision_id = revision_id;
        Ok(response)
    }

    async fn docs_crates(self: &Arc<Self>, p: DocsCratesParams) -> Result<DocsCratesResponse> {
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let (revision_id, toolchain) = self.docs_inputs(&tree, &p.ctx).await?;
        let mut response = self
            .server
            .docs
            .list_crates(
                &tree.root,
                &p.ctx.env,
                &toolchain,
                p.include_deps,
                p.include_std,
            )
            .await?;
        response.revision_id = revision_id;
        Ok(response)
    }

    async fn docs_item(self: &Arc<Self>, p: DocsItemParams) -> Result<DocsItemResponse> {
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let (revision_id, toolchain) = self.docs_inputs(&tree, &p.ctx).await?;
        let mut response = self
            .server
            .docs
            .get_item(
                &tree.root,
                &p.ctx.env,
                &toolchain,
                &p.path,
                p.max_children.unwrap_or(60),
                p.include_full_docs,
            )
            .await?;
        response.revision_id = revision_id;
        Ok(response)
    }

    async fn docs_items(self: &Arc<Self>, p: DocsItemsParams) -> Result<DocsItemsResponse> {
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let (revision_id, toolchain) = self.docs_inputs(&tree, &p.ctx).await?;
        let mut response = self
            .server
            .docs
            .get_items(
                &tree.root,
                &p.ctx.env,
                &toolchain,
                &p.paths,
                p.max_children.unwrap_or(60),
                p.include_full_docs,
            )
            .await?;
        response.revision_id = revision_id;
        Ok(response)
    }

    async fn docs_search(self: &Arc<Self>, p: DocsSearchParams) -> Result<DocsSearchResponse> {
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let (revision_id, toolchain) = self.docs_inputs(&tree, &p.ctx).await?;
        let mut response = self
            .server
            .docs
            .search(
                &tree.root,
                &p.ctx.env,
                &toolchain,
                &p.query,
                p.crate_name.as_deref(),
                p.include_deps,
                p.include_std,
                p.limit.unwrap_or(20),
            )
            .await?;
        response.revision_id = revision_id;
        Ok(response)
    }

    pub async fn dispatch(self: &Arc<Self>, request: RpcRequest) -> RpcResponse {
        let RpcRequest {
            method, id, params, ..
        } = request;
        match self.route(&method, params).await {
            Ok(value) => RpcResponse::ok(id, value),
            Err(err) => {
                let code = if err.is::<serde_json::Error>() {
                    -32602
                } else if err.is::<Untrusted>() {
                    -32002
                } else if err.is::<UnknownMethod>() {
                    -32601
                } else {
                    -32000
                };
                let mut response = RpcResponse::err(id, code, err.to_string());
                if let Some(ambiguous) = err.downcast_ref::<resolve::Ambiguous>()
                    && let Some(error) = &mut response.error
                {
                    error.data = Some(json!({ "candidates": ambiguous.candidates }));
                }
                response
            }
        }
    }

    async fn route(self: &Arc<Self>, method: &str, params: Value) -> Result<Value> {
        let params = if params.is_null() { json!({}) } else { params };
        Ok(match method {
            "daemon.ping" => json!({
                "ok": true, "pid": std::process::id(),
                "version": env!("CARGO_PKG_VERSION"), "protocol": 1
            }),
            "daemon.shutdown" => json!({"ok": true}),
            "workspace.trust" => to_value(self.trust(from_value(params)?).await?)?,
            "workspace.overview" => to_value(self.overview(from_value(params)?).await?)?,
            "workspace.status" => to_value(self.status(from_value(params)?).await?)?,
            "diagnostics.get" => to_value(self.diagnostics(from_value(params)?).await?)?,
            "tests.run" => to_value(self.tests(from_value(params)?).await?)?,
            "verify.discover" => to_value(self.discover_verifiers(from_value(params)?).await?)?,
            "verify.run" => to_value(self.verify(from_value(params)?).await?)?,
            "docs.capabilities" => to_value(self.docs_capabilities(from_value(params)?).await?)?,
            "docs.crates" => to_value(self.docs_crates(from_value(params)?).await?)?,
            "docs.item" => to_value(self.docs_item(from_value(params)?).await?)?,
            "docs.items" => to_value(self.docs_items(from_value(params)?).await?)?,
            "docs.search" => to_value(self.docs_search(from_value(params)?).await?)?,
            "build.logs" => {
                let p: BuildLogsParams = from_value(params)?;
                let tree = self.open(&p.ctx).await?;
                let _session = trusted(&tree).await?;
                to_value(self.scheduler.logs(&tree.id, &p)?)?
            }
            "job.cancel" => {
                let p: JobCancelParams = from_value(params)?;
                let tree = self.open(&p.ctx).await?;
                let _session = trusted(&tree).await?;
                let cancelled = self.scheduler.cancel(&tree.id, p.job_id.as_deref());
                to_value(JobCancelResponse { cancelled })?
            }
            "context.batch" => to_value(self.context_batch(from_value(params)?).await?)?,
            "context.outline" => self.context(Query::Outline(from_value(params)?)).await?,
            "context.search_api" => self.context(Query::Search(from_value(params)?)).await?,
            "context.symbol" => self.context(Query::Symbol(from_value(params)?)).await?,
            "context.references" => self.context(Query::References(from_value(params)?)).await?,
            "context.implementations" => {
                self.context(Query::Implementations(from_value(params)?))
                    .await?
            }
            "context.expand_macro" => self.context(Query::Expand(from_value(params)?)).await?,
            "context.rename" => self.context(Query::Rename(from_value(params)?)).await?,
            "effects.inspect" => self.context(Query::Effects(from_value(params)?)).await?,
            _ => bail!(UnknownMethod),
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("method not found")]
struct UnknownMethod;

async fn trusted(tree: &Workspace) -> Result<RwLockReadGuard<'_, Watching>, Untrusted> {
    RwLockReadGuard::try_map(tree.session.read().await, Option::as_ref).map_err(|_| Untrusted)
}

pub(crate) async fn pull<'a>(
    tree: &'a Workspace,
    ctx: &ClientContext,
) -> Result<RwLockReadGuard<'a, Watching>, Untrusted> {
    let session = trusted(tree).await?;
    tree.changes.cancel_debounce();
    session.update_client(ctx);
    Ok(session)
}

fn filter(
    response: &mut DiagnosticsGetResponse,
    p: &DiagnosticsGetParams,
    baseline: Option<&DiagnosticsGetResponse>,
) {
    // Counts describe the complete result even if the client requests a tiny
    // diff or a limit of zero. Never turn hidden errors into a green summary.
    let all = &response.diagnostics;
    let summary = &mut response.summary;
    summary.errors = all
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .count();
    summary.warnings = all
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Warning)
        .count();
    let added;
    let visible = if let Some(baseline) = baseline {
        let (new, resolved) = diff_diagnostics(&baseline.diagnostics, all);
        summary.added_since_diff = Some(new.len());
        summary.resolved_since_diff = Some(resolved);
        added = new;
        &added
    } else {
        all
    };
    let (diagnostics, total, truncated) =
        filter_and_budget_diagnostics(visible, p.severity, p.limit);
    summary.total_before_limit = total;
    summary.truncated = truncated;
    response.diagnostics = diagnostics;
}
