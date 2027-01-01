//! Cargo execution, toolchain resolution, fs-sync barrier, artifact lanes, and process-tree memory tracking.

mod affected;
mod config;
mod fs_sync;
#[cfg(test)]
mod integration;
mod l2;
mod l3;
mod l4;
mod lanes;
mod process;
mod resources;
mod rust_source;
mod toolchain;

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::backends::*;
use crate::protocol::*;
use async_trait::async_trait;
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
            max_disk_mb: crate::host::env_positive_u64("ERYTHRO_MAX_DISK_MB", 32 * 1024),
            lane_idle_ttl_secs: 7 * 24 * 3600,
        }
    }
}

type FileStamp = Option<(u64, u64, u64, u64)>;
type WorkspaceCacheKey = (PathBuf, String, FileStamp, FileStamp);
type ToolchainCacheKey = (PathBuf, String);

const TOOLCHAIN_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_SMALL_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Clone)]
struct CachedToolchain {
    cached_at: Instant,
    rustc_stamp: FileStamp,
    cargo_stamp: FileStamp,
    identity: ToolchainIdentity,
}

fn file_stamp(path: impl AsRef<Path>) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((meta.dev(), meta.ino(), meta.len(), mtime))
}

fn config_file_digest(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() <= MAX_SMALL_CONFIG_BYTES
        && let Ok(bytes) = std::fs::read(path)
    {
        return Some(blake3::hash(&bytes).to_hex().to_string());
    }
    file_stamp(path).map(|stamp| canonical_hash(&stamp))
}

fn toolchain_cache_key(root: &Path, env: &BTreeMap<String, String>) -> ToolchainCacheKey {
    let mut relevant = BTreeMap::new();
    for key in [
        "HOME",
        "PATH",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "RUSTC",
    ] {
        if let Some(value) = env.get(key) {
            relevant.insert(key, value.as_str());
        }
    }
    let mut files = Vec::new();
    // Match rustup's directory walk: a toolchain file in any ancestor directory
    // overrides the workspace toolchain.
    for dir in root.ancestors() {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let path = dir.join(name);
            if let Some(digest) = config_file_digest(&path) {
                files.push((path, digest));
            }
        }
    }
    // Track the settings visible to the child, not the daemon's RUSTUP_HOME.
    let rustup_home = env
        .get("RUSTUP_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os("HOME"))
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".rustup"))
        });
    if let Some(dir) = rustup_home {
        let settings = dir.join("settings.toml");
        if let Some(digest) = config_file_digest(&settings) {
            files.push((settings, digest));
        }
    }
    (root.to_path_buf(), canonical_hash(&(relevant, files)))
}

/// Real Cargo L2/L3/L4 execution backend.
pub struct RealCargoBackend {
    pub config: CargoBackendConfig,
    toolchain_cache: RwLock<HashMap<ToolchainCacheKey, CachedToolchain>>,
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
        let meta = toolchain::load_metadata(root, env, run).await?;
        let graph = Arc::new(affected::WorkspaceGraph::new(
            root,
            meta.crates,
            meta.default_members,
            meta.sys_dependents,
        ));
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
    async fn resolve_toolchain(
        &self,
        root: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<ToolchainIdentity, BackendError> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let key = toolchain_cache_key(&canonical_root, env);
        if let Ok(guard) = self.toolchain_cache.read()
            && let Some(entry) = guard.get(&key)
            && entry.cached_at.elapsed() < TOOLCHAIN_CACHE_TTL
            && file_stamp(&entry.identity.rustc_path) == entry.rustc_stamp
            && file_stamp(&entry.identity.cargo_path) == entry.cargo_stamp
        {
            return Ok(entry.identity.clone());
        }
        let identity = toolchain::resolve_toolchain(&canonical_root, env).await?;
        let cached = CachedToolchain {
            cached_at: Instant::now(),
            rustc_stamp: file_stamp(&identity.rustc_path),
            cargo_stamp: file_stamp(&identity.cargo_path),
            identity: identity.clone(),
        };
        if let Ok(mut guard) = self.toolchain_cache.write() {
            guard.retain(|old, _| old.0 != key.0);
            if guard.len() >= 64
                && let Some(victim) = guard.keys().next().cloned()
            {
                guard.remove(&victim);
            }
            guard.insert(key, cached);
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
        l3::run_l3(self, req, cancel_rx).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_dir(label: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::var_os("TMPDIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"));
        let dir = base.join(format!(
            "erythro-tc-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn toolchain_cache_key_tracks_ancestor_files_and_rustup_settings() {
        let dir = scratch_dir("key");
        let project = dir.join("org/app");
        let rustup = dir.join("rustup");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&rustup).unwrap();
        let env = BTreeMap::from([("RUSTUP_HOME".into(), rustup.display().to_string())]);

        let initial = toolchain_cache_key(&project, &env);

        // Adding a parent-directory rust-toolchain.toml must invalidate the key immediately.
        let parent_tc = dir.join("org/rust-toolchain.toml");
        fs::write(&parent_tc, "[toolchain]\nchannel = \"1.100.1\"\n").unwrap();
        let with_parent = toolchain_cache_key(&project, &env);
        assert_ne!(initial, with_parent);

        // Editing the parent file with the exact same byte length must also invalidate.
        fs::write(&parent_tc, "[toolchain]\nchannel = \"1.101.0\"\n").unwrap();
        let updated_parent = toolchain_cache_key(&project, &env);
        assert_ne!(with_parent, updated_parent);

        // Changing rustup settings.toml (e.g. `rustup default` / `rustup override`) invalidates too.
        fs::write(
            rustup.join("settings.toml"),
            "default_toolchain = \"1.101.0\"\n",
        )
        .unwrap();
        let with_settings = toolchain_cache_key(&project, &env);
        assert_ne!(updated_parent, with_settings);

        // Without an explicit RUSTUP_HOME, rustup uses the child's HOME.
        let home = BTreeMap::from([("HOME".into(), dir.display().to_string())]);
        let before = toolchain_cache_key(&project, &home);
        fs::rename(&rustup, dir.join(".rustup")).unwrap();
        assert_ne!(before, toolchain_cache_key(&project, &home));

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn resolve_toolchain_invalidates_immediately_on_parent_override_and_binary_update() {
        let dir = scratch_dir("live");
        let bin = dir.join("bin");
        let project = dir.join("org/app");
        let rustup = dir.join("rustup");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&rustup).unwrap();

        let write_fake_rustc = |ver: &str| {
            let rustc = bin.join("rustc");
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" = \"--print\" ]; then echo '{}'; else printf 'rustc {ver}\\ncommit-hash: abc{ver}\\nhost: test-host\\n'; fi\n",
                dir.display()
            );
            let tmp = bin.join(format!(".rustc-{ver}"));
            fs::write(&tmp, script).unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&tmp, &rustc).unwrap();
        };
        write_fake_rustc("1.100.1");
        let cargo = bin.join("cargo");
        fs::write(&cargo, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();

        let backend = RealCargoBackend::new(CargoBackendConfig {
            lanes_root: dir.join("lanes"),
            ..Default::default()
        });
        let env = BTreeMap::from([
            ("PATH".into(), bin.display().to_string()),
            ("RUSTUP_HOME".into(), rustup.display().to_string()),
        ]);

        let first = backend.resolve_toolchain(&project, &env).await.unwrap();
        assert_eq!(first.rustc_version, "rustc 1.100.1");

        // Replace the rustc binary in place (like `rustup update stable`) within TTL.
        write_fake_rustc("1.101.0");
        let second = backend.resolve_toolchain(&project, &env).await.unwrap();
        assert_eq!(second.rustc_version, "rustc 1.101.0");
        assert_ne!(first.id(), second.id());

        // Write a parent rust-toolchain.toml and ensure the cache misses immediately.
        let parent_tc = dir.join("org/rust-toolchain.toml");
        fs::write(&parent_tc, "[toolchain]\nchannel = \"1.102.0\"\n").unwrap();
        write_fake_rustc("1.102.0");
        let third = backend.resolve_toolchain(&project, &env).await.unwrap();
        assert_eq!(third.rustc_version, "rustc 1.102.0");

        let _ = fs::remove_dir_all(dir);
    }
}
