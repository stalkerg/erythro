//! Cargo execution, toolchain resolution, fs-sync barrier, artifact lanes, and process-tree memory tracking.

mod affected;
mod fs_sync;
mod l2;
mod l3;
mod l4;
mod lanes;
mod process;
mod resources;
mod rust_source;
mod toolchain;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use erythro_protocol::*;
use tokio::sync::watch;

/// Configuration for `RealCargoBackend`.
#[derive(Debug, Clone)]
pub struct CargoBackendConfig {
    pub lanes_root: PathBuf,
    pub max_disk_mb: u64,
    pub lane_idle_ttl_secs: u64,
}

impl Default for CargoBackendConfig {
    fn default() -> Self {
        let base = std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cache")
            });
        Self {
            lanes_root: base.join("erythro").join("lanes"),
            max_disk_mb: 32 * 1024,
            lane_idle_ttl_secs: 7 * 24 * 3600,
        }
    }
}

type FileStamp = Option<(u64, u64)>;
type WorkspaceCacheKey = (PathBuf, String, FileStamp, FileStamp);

const TOOLCHAIN_CACHE_TTL: Duration = Duration::from_secs(30);

fn file_stamp(path: impl AsRef<Path>) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

/// Real Cargo L2/L3/L4 execution backend.
pub struct RealCargoBackend {
    pub config: CargoBackendConfig,
    toolchain_cache: RwLock<HashMap<WorkspaceCacheKey, (Instant, ToolchainIdentity)>>,
    metadata_cache: RwLock<HashMap<WorkspaceCacheKey, Arc<affected::WorkspaceGraph>>>,
}

impl RealCargoBackend {
    pub fn new(config: CargoBackendConfig) -> Self {
        Self {
            config,
            toolchain_cache: RwLock::new(HashMap::new()),
            metadata_cache: RwLock::new(HashMap::new()),
        }
    }

    async fn workspace_graph(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        run: Option<(&mut process::Job, &lanes::Lease)>,
    ) -> Result<Arc<affected::WorkspaceGraph>, BackendError> {
        let key = (
            root.to_owned(),
            env_digest(env),
            file_stamp(root.join("Cargo.lock")),
            file_stamp(root.join("Cargo.toml")),
        );
        let cached = self
            .metadata_cache
            .read()
            .ok()
            .and_then(|cache| cache.get(&key).cloned());
        if let Some(graph) = cached
            && graph.is_current()
        {
            return Ok(graph);
        }

        // No cache lock across the Cargo process or filesystem validation.
        let (crates, sys_dependents) = toolchain::load_metadata(root, env, run).await?;
        let graph = Arc::new(affected::WorkspaceGraph::new(root, crates, sys_dependents));
        if let Ok(mut cache) = self.metadata_cache.write() {
            // Do not retain old lockfiles or an unbounded history of client environments.
            cache.retain(|old, _| old.0 != key.0 || (old.2, old.3) == (key.2, key.3));
            if cache.len() >= 64
                && let Some(victim) = cache.keys().next().cloned()
            {
                cache.remove(&victim);
            }
            cache.insert(key, graph.clone());
        }
        Ok(graph)
    }
}

#[async_trait]
impl CargoBackend for RealCargoBackend {
    async fn resolve_workspace_root(&self, path: &Path) -> Result<PathBuf, BackendError> {
        toolchain::resolve_workspace_root(path).await
    }

    async fn resolve_toolchain(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<ToolchainIdentity, BackendError> {
        let mut relevant = BTreeMap::new();
        for key in ["PATH", "RUSTUP_TOOLCHAIN", "RUSTUP_HOME", "CARGO_HOME"] {
            if let Some(value) = env.get(key) {
                relevant.insert(key.to_string(), value.clone());
            }
        }
        let key = (
            root.to_path_buf(),
            env_digest(&relevant),
            file_stamp(root.join("rust-toolchain.toml")),
            file_stamp(root.join("rust-toolchain")),
        );
        if let Ok(guard) = self.toolchain_cache.read()
            && let Some((cached_at, identity)) = guard.get(&key)
            && cached_at.elapsed() < TOOLCHAIN_CACHE_TTL
        {
            return Ok(identity.clone());
        }
        let identity = toolchain::resolve_toolchain(root, env).await?;
        if let Ok(mut guard) = self.toolchain_cache.write() {
            guard.insert(key, (Instant::now(), identity.clone()));
        }
        Ok(identity)
    }

    async fn load_metadata(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<CrateInfo>, BackendError> {
        Ok(self
            .workspace_graph(&root.canonicalize()?, env, None)
            .await?
            .crates
            .clone())
    }

    async fn select_affected_packages(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        changed_paths: &[PathBuf],
    ) -> Result<AffectedSelection, BackendError> {
        affected::select(self, root, env, changed_paths).await
    }

    async fn scan_snapshot(
        &self,
        root: &Path,
        touched_paths: &[PathBuf],
        prev_revision: RevisionId,
        prev_digest: Option<&str>,
    ) -> Result<WorkspaceSnapshot, BackendError> {
        let root = root.to_owned();
        let touched = touched_paths.to_owned();
        let previous = prev_digest.map(str::to_owned);
        blocking(move || {
            fs_sync::scan_snapshot(&root, &touched, prev_revision, previous.as_deref())
        })
        .await
    }

    async fn run_l2(
        &self,
        req: L2RunRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<L2ExecutionResult, BackendError> {
        l2::run_l2(&self.config, req, cancel_rx).await
    }

    async fn run_l3(
        &self,
        req: L3RunRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<L3ExecutionResult, BackendError> {
        l3::run_l3(&self.config, req, cancel_rx).await
    }

    async fn discover_verifiers(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
        packages: &[String],
    ) -> Result<VerifyDiscoverResponse, BackendError> {
        l4::discover(self, root, env, packages, None).await
    }

    async fn run_l4(
        &self,
        req: L4RunRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<L4ExecutionResult, BackendError> {
        l4::run_l4(self, req, cancel_rx).await
    }

    async fn lane_disk_mb(&self, lane: &ArtifactLane) -> u64 {
        let path = self.config.lanes_root.join(lane.dir_name());
        blocking(move || lanes::lane_disk_mb(&path))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(lane = %lane.dir_name(), %error, "could not measure artifact lane");
                0
            })
    }

    async fn gc_lanes(&self, active_lanes: &[ArtifactLane]) -> Result<u64, BackendError> {
        let config = self.config.clone();
        let active = active_lanes.to_owned();
        blocking(move || lanes::gc_lanes(&config, &active)).await
    }

    async fn sample_total_pss_mb(&self) -> u64 {
        tokio::task::spawn_blocking(resources::sample_total_pss_mb)
            .await
            .unwrap_or_default()
    }
}

/// Keep directory walks and synchronous filesystem work off the daemon's async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, BackendError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| BackendError::Execution(err.to_string()))?
        .map_err(BackendError::from)
}
