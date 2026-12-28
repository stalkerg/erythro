//! Per-root state shared by request barriers, speculative checks and job validation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};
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
    semantic_needs_refresh: bool,
    // Only a successful full L3 run retires these hints. Keep the last edit
    // number per path so an older run cannot erase a concurrent edit.
    test_dirty: BTreeMap<PathBuf, u64>,
    edit_number: u64,
}

pub(crate) struct Workspace {
    pub root: PathBuf,
    pub id: WorktreeId,
    pub changes: Arc<Changes>,
    // Read leases cover preparation and admission, not the wait for job results.
    // Revocation takes a write lease, removes the watcher and cancels the lane.
    pub session: RwLock<Option<Watching>>,
    pub semantic: Mutex<()>,
    docs: Arc<dyn DocsBackend>,
    files: Mutex<Files>,
    revision: AtomicU64,
}

impl Workspace {
    pub fn new(root: PathBuf, docs: Arc<dyn DocsBackend>) -> Self {
        Self {
            id: worktree_id_for_path(&root),
            root,
            session: RwLock::new(None),
            changes: Arc::new(Changes::new()),
            semantic: Mutex::default(),
            docs,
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
        inputs: &[PathBuf],
    ) -> Result<WorkspaceSnapshot> {
        // File queries and job revalidation need fresh bytes, not new edit hints.
        let (snapshot, _) = self.scan_inputs(cargo, inputs, &[]).await?;
        Ok(snapshot)
    }

    pub async fn scan_touched(
        &self,
        cargo: &dyn CargoBackend,
        touched: &[PathBuf],
    ) -> Result<(WorkspaceSnapshot, u64)> {
        self.scan_inputs(cargo, &[], touched).await
    }

    async fn scan_inputs(
        &self,
        cargo: &dyn CargoBackend,
        inputs: &[PathBuf],
        touched: &[PathBuf],
    ) -> Result<(WorkspaceSnapshot, u64)> {
        // Serialize scans, not builds. Otherwise an older scan can overwrite the
        // digest or assign the same generation to two different sets of bytes.
        let mut files = self.files.lock().await;
        ensure!(
            tokio::fs::canonicalize(&self.root).await? == self.root,
            "workspace root changed"
        );
        let watcher_dirty = self.changes.drain();
        let mut dirty = watcher_dirty.clone();
        dirty.extend(touched.iter().cloned());
        dirty.extend(inputs.iter().cloned());
        let paths: Vec<_> = files.observed.union(&dirty).cloned().collect();
        let previous = files.snapshot.as_ref();
        let prev_digest = previous.map(|s| s.content_digest.clone());
        let snapshot = cargo
            .scan_snapshot(
                &self.root,
                &paths,
                previous.map_or(0, |s| s.revision_id),
                prev_digest.as_deref(),
            )
            .await?;
        let content_changed = prev_digest.as_deref() != Some(snapshot.content_digest.as_str());
        let observed_edit = prev_digest.is_some() && content_changed;
        // Invalidate under the scan lock so no later docs pull can overtake
        // the notification. Query inputs and job revalidation are not edits,
        // and macOS FSEvents replays of pre-watch writes must not invalidate
        // docs when no prior snapshot changed.
        let mut docs_dirty = BTreeSet::new();
        if observed_edit {
            docs_dirty.extend(watcher_dirty.iter().cloned());
        }
        docs_dirty.extend(touched.iter().cloned());
        let changed_paths = docs_paths(&self.root, &docs_dirty);
        if !changed_paths.is_empty() {
            self.docs.invalidate_paths(&self.root, &changed_paths).await;
        } else if observed_edit && watcher_dirty.is_empty() && touched.is_empty() {
            // A pull may beat the watcher, or events may have been lost. An
            // empty path list requests revalidation of the workspace index.
            files.semantic_needs_refresh = true;
            self.docs.invalidate_paths(&self.root, &[]).await;
        }
        let mut test_changes = BTreeSet::new();
        // Watcher-only rewrites with identical bytes (e.g. build.rs regenerating
        // unchanged proto sources in-tree) must not poison affected test selection.
        if content_changed {
            test_changes.extend(watcher_dirty);
        }
        test_changes.extend(touched.iter().cloned());
        if !test_changes.is_empty() {
            files.edit_number += 1;
            let edit = files.edit_number;
            for path in &test_changes {
                // Watcher paths are absolute; callers may use relative paths.
                // Do not canonicalize: deleted inputs must reach the selector.
                let path = path.strip_prefix(&self.root).unwrap_or(path);
                files.test_dirty.insert(path.to_owned(), edit);
            }
        }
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
        Ok((snapshot, files.edit_number))
    }

    pub async fn changed_for_tests(&self) -> Vec<PathBuf> {
        self.files.lock().await.test_dirty.keys().cloned().collect()
    }

    pub async fn workspace_tests_passed(&self, through: u64) {
        self.files
            .lock()
            .await
            .test_dirty
            .retain(|_, edit| *edit > through);
    }

    pub async fn sync_semantic(
        &self,
        lsp: &dyn SemanticBackend,
        toolchain: &ToolchainIdentity,
        ctx: &ClientContext,
    ) -> Result<Vec<PathBuf>> {
        lsp.ensure_started(&self.id, &self.root, toolchain, &ctx.env)
            .await?;
        let dirty = {
            let mut files = self.files.lock().await;
            if files.semantic_needs_refresh {
                // Don't block scans on the LSP or clear a newer scan's refresh request.
                let revision = self.revision();
                drop(files);
                lsp.refresh_open_documents(&self.id, &self.root).await?;
                files = self.files.lock().await;
                if self.revision() == revision {
                    files.semantic_needs_refresh = false;
                }
            }
            std::mem::take(&mut files.semantic_dirty)
        };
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
            target_args: Vec::new(),
            extra_args: Vec::new(),
            environment_digest: env_digest(&ctx.env),
            lockfile_mode: params.lockfile_mode.unwrap_or_default(),
        }
    }
}

fn docs_paths(root: &Path, dirty: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    // Merge relative caller hints and absolute watcher paths without
    // canonicalizing files that may have been removed or renamed.
    let mut paths: Vec<_> = dirty
        .iter()
        .filter_map(|path| {
            let path = path.strip_prefix(root).unwrap_or(path);
            if path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
                return None;
            }
            let relevant = path.extension().is_some_and(|ext| ext == "rs")
                || matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("Cargo.toml" | "Cargo.lock")
                );
            relevant.then(|| root.join(path))
        })
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Only the fields that can change the boundary of a Cargo workspace.
#[derive(Default)]
struct Manifest {
    workspace: bool,
    package_workspace: Option<PathBuf>,
    members: Vec<PathBuf>,
    exclude: Vec<PathBuf>,
}

impl Manifest {
    async fn read(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join("Cargo.toml");
        match tokio::fs::metadata(&path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            meta => ensure!(meta?.is_file(), "not a regular file: {}", path.display()),
        }
        let text = tokio::fs::read_to_string(&path).await?;
        Self::inspect(&text)
            .with_context(|| format!("cannot determine workspace boundary in {}", path.display()))
            .map(Some)
    }

    fn inspect(text: &str) -> Result<Self> {
        let mut manifest = Self::default();
        let mut table = None;
        let mut rest = text.trim_start_matches('\u{feff}');
        while !rest.is_empty() {
            let tokens = statement(&mut rest)?;
            let name;
            let (section, fields) = match tokens.as_slice() {
                ["[", name, suffix @ ..] => {
                    let name = unquote(name)?;
                    manifest.workspace |= name == "workspace";
                    // A nested table cannot set package.workspace or workspace.exclude.
                    table = Some(if suffix == ["]"] { name } else { String::new() });
                    continue;
                }
                // Dotted keys and inline tables are equivalent to table headers.
                [key, ".", fields @ ..] | [key, "=", "{", fields @ .., "}"] if table.is_none() => {
                    name = unquote(key)?;
                    (name.as_str(), fields)
                }
                fields => (table.as_deref().unwrap_or_default(), fields),
            };
            if !matches!(section, "workspace" | "package" | "project") {
                continue;
            }
            manifest.workspace |= section == "workspace";
            let mut depth = 0usize;
            for field in fields.split(|&token| {
                match token {
                    "[" | "{" => depth += 1,
                    "]" | "}" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                depth == 0 && token == ","
            }) {
                let [key, "=", value @ ..] = field else {
                    continue;
                };
                let paths = match (section, unquote(key)?.as_str()) {
                    ("package" | "project", "workspace") => {
                        let path = value.first().context("missing package.workspace")?;
                        manifest.package_workspace = Some(unquote(path)?.into());
                        continue;
                    }
                    ("workspace", "members") => &mut manifest.members,
                    ("workspace", "exclude") => &mut manifest.exclude,
                    _ => continue,
                };
                for token in value {
                    if !matches!(*token, "[" | "]" | ",") {
                        paths.push(unquote(token)?.into());
                    }
                }
            }
        }
        Ok(manifest)
    }

    fn excludes(&self, dir: &Path, package: &Path) -> bool {
        // Cargo gives explicit member paths precedence over exclusions.
        // A members glob does not override a literal excluded directory.
        let covers = |path: &PathBuf| package.starts_with(dir.join(path));
        self.exclude.iter().any(covers) && !self.members.iter().any(covers)
    }
}

fn unquote(token: &str) -> Result<String> {
    for delimiter in ["'''", "\"\"\""] {
        if let Some(text) = token
            .strip_prefix(delimiter)
            .and_then(|s| s.strip_suffix(delimiter))
        {
            // Do not guess at escaped multiline paths in a trust decision.
            ensure!(
                delimiter == "'''" || !text.contains('\\'),
                "unsupported workspace path escape"
            );
            return Ok(text
                .strip_prefix("\r\n")
                .or_else(|| text.strip_prefix('\n'))
                .unwrap_or(text)
                .to_owned());
        }
    }
    if token.starts_with('"') {
        return Ok(serde_json::from_str(token)?);
    }
    Ok(token
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(token)
        .to_owned())
}

// Split a logical TOML statement, not physical lines: comments may occur
// inside arrays and quoted strings may themselves contain '#' or '[workspace]'.
fn statement<'a>(rest: &mut &'a str) -> Result<Vec<&'a str>> {
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    while !rest.is_empty() {
        *rest = rest.trim_start_matches([' ', '\t', '\r']);
        let bytes = rest.as_bytes();
        let Some(&first) = bytes.first() else { break };
        let len = match first {
            b'\n' => {
                *rest = &rest[1..];
                if depth == 0 {
                    break;
                }
                continue;
            }
            b'#' => {
                *rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
                continue;
            }
            b'[' | b'{' => {
                depth += 1;
                1
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                1
            }
            b'=' | b',' | b'.' => 1,
            b'"' | b'\'' => {
                let width = if bytes.starts_with(&[first; 3]) { 3 } else { 1 };
                let mut end = width;
                while end < bytes.len() && !bytes[end..].starts_with(&bytes[..width]) {
                    end += if first == b'"' && bytes[end] == b'\\' {
                        2
                    } else {
                        1
                    };
                }
                ensure!(end < bytes.len(), "unterminated string");
                end += width;
                if width == 3 {
                    // One or two literal quotes can precede the closing triple.
                    for _ in 0..2 {
                        if bytes.get(end) == Some(&first) {
                            end += 1;
                        }
                    }
                }
                end
            }
            _ => rest
                .find([
                    ' ', '\t', '\r', '\n', '#', '[', ']', '{', '}', '=', ',', '.',
                ])
                .unwrap_or(rest.len()),
        };
        let (token, tail) = rest.split_at(len);
        tokens.push(token);
        *rest = tail;
    }
    Ok(tokens)
}

/// Never run Cargo (including rustup proxies) to decide whether to grant trust.
pub(crate) async fn verify_workspace_root(root: &Path) -> Result<()> {
    let actual = cargo_root(root, false).await?;
    ensure!(
        root == actual,
        "{} is not the Cargo workspace root; review the workspace and use --root {} for trust and subsequent commands",
        root.display(),
        actual.display()
    );
    Ok(())
}

/// Unlike a trust request, a capability probe outside Cargo has no root.
pub(crate) async fn discover_cargo_root(ctx: &ClientContext) -> Option<PathBuf> {
    let root = discover_root(ctx).await.ok()?;
    tokio::fs::metadata(root.join("Cargo.toml"))
        .await
        .ok()?
        .is_file()
        .then_some(root)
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
    cargo_root(&dir, true).await
}

async fn cargo_root(dir: &Path, implicit: bool) -> Result<PathBuf> {
    let mut nearest = None;
    for ancestor in dir.ancestors() {
        if let Some(manifest) = Manifest::read(ancestor).await? {
            let package = *nearest.get_or_insert(ancestor);
            // A manifest may redirect Cargo to an unrelated directory. Use
            // that only to reject a mismatch, never to redirect a trust grant.
            if !implicit
                && package == ancestor
                && let Some(path) = manifest.package_workspace
            {
                return Ok(tokio::fs::canonicalize(package.join(path)).await?);
            }
            if manifest.workspace {
                if manifest.excludes(ancestor, package) {
                    return Ok(package.to_owned());
                }
                return Ok(ancestor.to_owned());
            }
        }
        // Git bounds implicit discovery, but not Cargo's membership search.
        if implicit && tokio::fs::try_exists(ancestor.join(".git")).await? {
            break;
        }
    }
    Ok(nearest.unwrap_or(dir).to_owned())
}
