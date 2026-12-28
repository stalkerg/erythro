//! Incremental Rust documentation and self/Rust capability discovery engine for `erythro`.

mod cache;
mod capabilities;
mod index;
mod macros;
mod metadata;
mod parser;
mod query;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use erythro_protocol::{
    BackendError, CAPTURED_ENV_KEYS, DocOrigin, DocsBackend, DocsCapabilitiesResponse,
    DocsCratesResponse, DocsItemResponse, DocsItemsResponse, DocsSearchResponse, ToolchainIdentity,
};
use tokio::process::Command;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::{JoinError, JoinSet, spawn_blocking};

use cache::Cache;
use metadata::{Catalog, CrateSpec, Graph, INSTALL, NO_SRC, std_src};

type Env = BTreeMap<String, String>;

// Every query worker can cold-load dependencies, including through re-exports.
// Move the permit into the blocking job so cancellation cannot free it early.
const PARSE_LIMIT: usize = 8;
static PARSE_SLOTS: Semaphore = Semaphore::const_new(PARSE_LIMIT);

async fn parse_permit() -> SemaphorePermit<'static> {
    PARSE_SLOTS
        .acquire()
        .await
        .expect("parse semaphore is never closed")
}

/// Configuration for `RealDocsBackend`.
#[derive(Debug, Clone)]
pub struct DocsBackendConfig {
    pub cache_dir: PathBuf,
}

impl Default for DocsBackendConfig {
    fn default() -> Self {
        let base = std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cache")
            });
        Self {
            cache_dir: base.join("erythro").join("docs"),
        }
    }
}

fn command(program: &Path, dir: &Path, env: &Env) -> Command {
    let mut cmd = Command::new(program);
    if env.contains_key("PATH") {
        for key in CAPTURED_ENV_KEYS {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(dir)
        .envs(env)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn worker_error(e: JoinError) -> BackendError {
    BackendError::Execution(format!("documentation worker: {e}"))
}

/// Source-based Rust documentation. No build scripts, rustdoc or proc macros
/// are run; only trusted workspace metadata and host rustc probes use processes.
pub struct RealDocsBackend {
    cache: Arc<Cache>,
    catalog: Catalog,
}

impl RealDocsBackend {
    pub fn new(config: DocsBackendConfig) -> Self {
        Self {
            cache: Arc::new(Cache::new(config.cache_dir)),
            catalog: Catalog::default(),
        }
    }

    async fn graph(
        &self,
        root: &Path,
        env: &Env,
        tc: &ToolchainIdentity,
    ) -> Result<Arc<Graph>, BackendError> {
        self.catalog
            .load(&tokio::fs::canonicalize(root).await?, env, tc)
            .await
    }
}

#[async_trait]
impl DocsBackend for RealDocsBackend {
    async fn capabilities(
        &self,
        root: Option<&Path>,
        env: &Env,
        trusted: bool,
        toolchain: Option<&ToolchainIdentity>,
        include_self: bool,
        include_rust: bool,
    ) -> Result<DocsCapabilitiesResponse, BackendError> {
        let mut result =
            capabilities::discover(root, env, toolchain, trusted, include_self, include_rust).await;
        if let Some(rust) = &mut result.rust {
            // Never discover a workspace, toolchain override or Cargo config from
            // an untrusted checkout, even if the caller supplied its absolute path.
            if let (true, Some(root), Some(tc)) = (trusted, root, toolchain) {
                let crates = self.list_crates(root, env, tc, true, false).await?;
                rust.workspace_crates = crates.workspace;
                rust.direct_dependencies = crates.dependencies;
            }
            capabilities::describe(rust);
        }
        Ok(result)
    }

    async fn list_crates(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        include_deps: bool,
        include_std: bool,
    ) -> Result<DocsCratesResponse, BackendError> {
        let graph = self.graph(root, env, toolchain).await?;
        let cache = self.cache.clone();
        let stdlib = Graph::stdlib(toolchain);
        spawn_blocking(move || {
            let available = stdlib.packages[0].src.is_file();
            DocsCratesResponse {
                revision_id: 0,
                workspace: graph
                    .packages
                    .iter()
                    .filter(|p| p.info.origin == DocOrigin::Workspace)
                    .map(|p| cache.info(p))
                    .collect(),
                dependencies: graph
                    .packages
                    .iter()
                    .filter(|p| include_deps && p.direct)
                    .map(|p| cache.info(p))
                    .collect(),
                stdlib: stdlib
                    .packages
                    .iter()
                    .filter(|p| include_std && p.src.is_file())
                    .map(|p| cache.info(p))
                    .collect(),
                rust_src_available: available,
                rust_src_hint: (!available).then(|| INSTALL.into()),
            }
        })
        .await
        .map_err(worker_error)
    }

    async fn get_item(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        path: &str,
        max_children: usize,
        include_full_docs: bool,
    ) -> Result<DocsItemResponse, BackendError> {
        let path = path.to_owned();
        let graph = if query::is_std(&path) {
            Arc::new(Graph::stdlib(toolchain))
        } else {
            self.graph(root, env, toolchain).await?
        };
        let cache = self.cache.clone();
        let permit = parse_permit().await;
        spawn_blocking(move || {
            let _permit = permit;
            query::item(
                &mut query::Lookup::new(&cache),
                &graph,
                &path,
                max_children,
                include_full_docs,
            )
        })
        .await
        .map_err(worker_error)?
    }

    async fn get_items(
        &self,
        root: &Path,
        env: &Env,
        toolchain: &ToolchainIdentity,
        paths: &[String],
        max_children: usize,
        include_full_docs: bool,
    ) -> Result<DocsItemsResponse, BackendError> {
        if paths.len() > 32 {
            return Err(BackendError::Execution(
                "batch docs limit is 32 paths".into(),
            ));
        }
        let workspace = if paths.iter().any(|path| !query::is_std(path)) {
            self.graph(root, env, toolchain).await?
        } else {
            Arc::default()
        };
        let stdlib = if paths.iter().any(|path| query::is_std(path)) {
            Graph::stdlib(toolchain)
        } else {
            Graph::default()
        };
        let paths = paths.to_vec();
        let cache = self.cache.clone();
        let permit = parse_permit().await;
        spawn_blocking(move || {
            let _permit = permit;
            query::items(
                &cache,
                &workspace,
                &stdlib,
                paths,
                max_children,
                include_full_docs,
            )
        })
        .await
        .map_err(worker_error)?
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
    ) -> Result<DocsSearchResponse, BackendError> {
        let mut result = DocsSearchResponse {
            revision_id: 0,
            query: query.into(),
            hits: vec![],
            note: None,
        };
        let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        if terms.is_empty() || limit == 0 {
            return Ok(result);
        }
        let scope = crate_name.map(CrateSpec::parse);
        let mut graphs = Vec::new();
        if !scope.as_ref().is_some_and(CrateSpec::is_std) {
            graphs.push(self.graph(root, env, toolchain).await?);
        }
        if scope.as_ref().map_or(include_std, CrateSpec::is_std) {
            let name = scope.as_ref().map_or("std", |s| s.name.as_str());
            if tokio::fs::metadata(std_src(&toolchain.sysroot, name))
                .await
                .is_ok_and(|m| m.is_file())
            {
                graphs.push(Arc::new(Graph::stdlib(toolchain)));
            } else {
                result.note = Some(NO_SRC.into());
            }
        }

        // A broad search visits workspace and direct packages, not the
        // entire transitive dependency graph.
        let mut jobs = JoinSet::new();
        let mut ranked = Vec::new();
        let mut skipped = Vec::new();
        let mut collect = |(name, outcome): (String, Result<Vec<query::Ranked>, BackendError>)| {
            match outcome {
                Ok(hits) => ranked.extend(hits),
                Err(e) if scope.is_none() => {
                    tracing::debug!(%name, "skipping unavailable source during docs search: {e}");
                    skipped.push(name);
                }
                Err(e) => return Err(e),
            }
            Ok(())
        };
        for graph in graphs {
            let selected = scope.as_ref().map(|s| graph.find(s));
            for (i, p) in graph.packages.iter().enumerate() {
                if let Some(selected) = &selected {
                    if !selected.iter().any(|s| s.id == p.id) {
                        continue;
                    }
                } else if p.info.origin == DocOrigin::Dependency && !(include_deps && p.direct) {
                    continue;
                }
                if p.info.origin == DocOrigin::Stdlib
                    && !tokio::fs::metadata(&p.src).await.is_ok_and(|m| m.is_file())
                {
                    continue;
                }
                if jobs.len() >= PARSE_LIMIT
                    && let Some(job) = jobs.join_next().await
                {
                    collect(job.map_err(worker_error)?)?;
                }
                let graph = graph.clone();
                let terms = terms.clone();
                let cache = self.cache.clone();
                let scoped = scope.is_some();
                let permit = parse_permit().await;
                jobs.spawn_blocking(move || {
                    let _permit = permit;
                    let package = &graph.packages[i];
                    (
                        package.name.clone(),
                        query::search(&cache, &graph, package, &terms, scoped),
                    )
                });
            }
        }
        while let Some(job) = jobs.join_next().await {
            collect(job.map_err(worker_error)?)?;
        }
        if !skipped.is_empty() {
            skipped.sort();
            let note = result.note.get_or_insert_default();
            if !note.is_empty() {
                note.push_str("; ");
            }
            note.push_str(&format!(
                "Skipped unavailable source for: {}",
                skipped.join(", ")
            ));
        }
        ranked.sort_unstable_by(|(a, x), (b, y)| {
            a.cmp(b)
                .then(x.path.len().cmp(&y.path.len()))
                .then(x.path.cmp(&y.path))
                .then(x.crate_name.cmp(&y.crate_name))
                .then(x.crate_version.cmp(&y.crate_version))
        });
        let mut seen = HashSet::new();
        result.hits = ranked
            .into_iter()
            .map(|(_, hit)| hit)
            .filter(|hit| {
                seen.insert((
                    hit.crate_name.clone(),
                    hit.crate_version.clone(),
                    hit.path.clone(),
                ))
            })
            .take(limit)
            .collect();
        Ok(result)
    }

    async fn invalidate_paths(&self, root: &Path, changed_paths: &[PathBuf]) {
        let root = tokio::fs::canonicalize(root)
            .await
            .unwrap_or_else(|_| root.to_owned());
        if changed_paths.is_empty()
            || changed_paths
                .iter()
                .any(|p| p.ends_with("Cargo.toml") || p.ends_with("Cargo.lock"))
        {
            self.catalog.invalidate(&root);
        }
        let cache = self.cache.clone();
        let changed_paths = changed_paths.to_owned();
        let _ = spawn_blocking(move || cache.invalidate(&root, &changed_paths)).await;
    }
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
#[cfg(test)]
mod tests;
