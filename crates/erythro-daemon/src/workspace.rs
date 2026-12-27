//! Per-root state shared by request barriers, speculative checks and job validation.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, ensure};
use erythro_protocol::*;
use tokio::sync::{Mutex, RwLock};

use crate::watcher::{Changes, Watching};

#[derive(Default)]
struct Files {
    snapshot: Option<WorkspaceSnapshot>,
    // The backend also hashes explicit paths outside its default file set.
    // Keep that input universe stable across pulls and post-build validation.
    observed: BTreeSet<PathBuf>,
    // L2 must never wait for the LSP, nor discard edits needed by a later L1 pull.
    semantic_dirty: BTreeSet<PathBuf>,
}

pub(crate) struct Workspace {
    pub root: PathBuf,
    pub id: WorktreeId,
    pub changes: Arc<Changes>,
    // Read leases cover preparation and admission, not the wait for job results.
    // Revocation takes a write lease, removes the watcher and cancels the lane.
    pub session: RwLock<Option<Watching>>,
    pub semantic: Mutex<()>,
    files: Mutex<Files>,
    revision: AtomicU64,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        Self {
            id: worktree_id_for_path(&root),
            root,
            session: RwLock::new(None),
            changes: Arc::new(Changes::new()),
            semantic: Mutex::default(),
            files: Mutex::default(),
            revision: AtomicU64::new(0),
        }
    }

    pub fn revision(&self) -> RevisionId {
        // A timed-out pull must not wait for another job's validation scan.
        self.revision.load(Ordering::Relaxed)
    }

    pub async fn scan(
        &self,
        cargo: &dyn CargoBackend,
        touched: &[PathBuf],
    ) -> Result<WorkspaceSnapshot> {
        // Serialize scans, not builds. Otherwise an older scan can overwrite the
        // digest or assign the same generation to two different sets of bytes.
        let mut files = self.files.lock().await;
        ensure!(
            tokio::fs::canonicalize(&self.root).await? == self.root,
            "workspace root changed"
        );
        let mut dirty = self.changes.drain();
        dirty.extend(touched.iter().cloned());
        let paths: Vec<_> = files.observed.union(&dirty).cloned().collect();
        let previous = files.snapshot.as_ref();
        let snapshot = cargo
            .scan_snapshot(
                &self.root,
                &paths,
                previous.map_or(0, |s| s.revision_id),
                previous.map(|s| s.content_digest.as_str()),
            )
            .await?;
        for path in dirty {
            // Avoid accumulating editor temporary files and deleted inputs.
            if self.root.join(&path).is_file() {
                files.observed.insert(path.clone());
            } else {
                files.observed.remove(&path);
            }
            files.semantic_dirty.insert(path);
        }
        self.revision.store(snapshot.revision_id, Ordering::Relaxed);
        files.snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }

    pub async fn sync_semantic(
        &self,
        lsp: &dyn SemanticBackend,
        toolchain: &ToolchainIdentity,
        ctx: &ClientContext,
    ) -> Result<Vec<PathBuf>> {
        lsp.ensure_started(&self.id, &self.root, toolchain, &ctx.env)
            .await?;
        let dirty = std::mem::take(&mut self.files.lock().await.semantic_dirty);
        let paths: Vec<_> = dirty.into_iter().collect();
        if let Err(err) = lsp.sync_files(&self.id, &self.root, &paths).await {
            self.files.lock().await.semantic_dirty.extend(paths);
            return Err(err.into());
        }
        Ok(paths)
    }

    pub fn check_spec(&self, params: &DiagnosticsGetParams, toolchain_id: String) -> CheckSpec {
        // A client may specify --root while invoking the CLI from an unrelated
        // directory. Never let that directory supply Cargo's local configuration.
        let ctx = &params.ctx;
        let cwd = ctx
            .cwd
            .as_ref()
            .and_then(|path| self.root.join(path).canonicalize().ok())
            .filter(|path| path.starts_with(&self.root) && path.is_dir())
            .unwrap_or_else(|| self.root.clone());
        CheckSpec {
            command: params.command.unwrap_or(CheckCommand::Check),
            cwd,
            manifest_path: self.root.join("Cargo.toml"),
            packages: params.packages.clone(),
            workspace: params.workspace.unwrap_or(params.packages.is_empty()),
            target_kinds: if params.all_targets {
                TargetKindScope::AllTargets
            } else {
                params.target_kinds.unwrap_or(TargetKindScope::Default)
            },
            target_triple: params.target_triple.clone(),
            profile: None,
            features: params.features.clone(),
            all_features: params.all_features,
            no_default_features: params.no_default_features,
            toolchain_id,
            compiler_flags: Vec::new(),
            extra_args: Vec::new(),
            environment_digest: env_digest(&ctx.env),
            lockfile_mode: params.lockfile_mode.unwrap_or_default(),
        }
    }
}

/// Discovery must be filesystem-only: CargoBackend::resolve_workspace_root may
/// invoke cargo locate-project (and rustup), even for a read-only status query.
pub(crate) async fn discover_root(ctx: &ClientContext) -> Result<PathBuf> {
    let input = match ctx.root.as_ref().or(ctx.cwd.as_ref()) {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    let mut dir = tokio::fs::canonicalize(input).await?;
    if tokio::fs::metadata(&dir).await?.is_file() {
        dir.pop();
    }
    // An explicit root is a trust boundary, not a request to trust its parent.
    if ctx.root.is_some() {
        return Ok(dir);
    }
    let mut nearest = None;
    for ancestor in dir.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        if tokio::fs::metadata(&manifest)
            .await
            .is_ok_and(|m| m.is_file())
        {
            nearest.get_or_insert(ancestor);
            let text = tokio::fs::read_to_string(manifest).await?;
            if text
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
            {
                return Ok(ancestor.to_owned());
            }
        }
        if tokio::fs::try_exists(ancestor.join(".git")).await? {
            break;
        }
    }
    Ok(nearest.unwrap_or(&dir).to_owned())
}
