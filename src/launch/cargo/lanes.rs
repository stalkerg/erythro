use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::backends::BackendError;
use crate::protocol::ArtifactLane;
use tokio::process::Command;
use walkdir::WalkDir;

use crate::launch::cargo::{CargoBackendConfig, blocking};

const MIB: u64 = 1024 * 1024;
const LEASE: &str = ".erythro-lease";

/// A shared file lock closes the race between the scheduler's active-lane
/// snapshot and a newly started job. The timestamp also survives daemon restarts.
pub(crate) struct Lease {
    dir: PathBuf,
    file: File,
}

impl Lease {
    pub(crate) async fn acquire(
        config: &CargoBackendConfig,
        lane: &ArtifactLane,
    ) -> Result<Self, BackendError> {
        let name = lane.dir_name();
        if Path::new(&name).file_name() != Some(name.as_ref()) {
            return Err(BackendError::Execution("invalid artifact lane name".into()));
        }
        let dir = config.lanes_root.join(name);
        blocking(move || {
            loop {
                fs::create_dir_all(&dir)?;
                if !dir.symlink_metadata()?.is_dir() {
                    return Err(io::Error::other("artifact lane is not a directory"));
                }
                let path = dir.join(LEASE);
                let file = match File::options()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)
                {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                file.lock_shared()?;
                // GC may have unlinked the old lane while we waited for the lock.
                if file.metadata()?.nlink() == 0 {
                    continue;
                }
                file.set_modified(SystemTime::now())?;
                return Ok(Self {
                    dir: dir.canonicalize()?,
                    file,
                });
            }
        })
        .await
    }

    pub(crate) fn configure(&self, cmd: &mut Command) {
        cmd.env("CARGO_TARGET_DIR", &self.dir)
            .env("CARGO_BUILD_BUILD_DIR", &self.dir);
    }

    /// Keep the parent lease while isolating incompatible tool artifacts.
    pub(crate) async fn isolate(&self, name: &str) -> Result<Self, BackendError> {
        let path = self.dir.join(name);
        tokio::fs::create_dir_all(&path).await?;
        if !tokio::fs::symlink_metadata(&path).await?.is_dir() {
            return Err(BackendError::Execution(
                "invalid artifact subdirectory".into(),
            ));
        }
        Ok(Self {
            dir: path,
            file: self.file.try_clone()?,
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Count idle time from job completion, even for very long builds.
        let _ = self.file.set_modified(SystemTime::now());
    }
}

fn bytes(path: &Path) -> io::Result<u64> {
    let mut seen = HashSet::new();
    let mut total = 0;
    for entry in WalkDir::new(path).follow_root_links(false) {
        let entry = match entry {
            Err(e)
                if e.io_error()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                continue;
            }
            entry => entry?,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let meta = match entry.metadata() {
            Err(e)
                if e.io_error()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                continue;
            }
            m => m?,
        };
        if meta.nlink() == 1 || seen.insert((meta.dev(), meta.ino())) {
            total += meta.len();
        }
    }
    Ok(total)
}

pub(crate) fn lane_disk_mb(path: &Path) -> io::Result<u64> {
    Ok(bytes(path)?.div_ceil(MIB))
}

/// Returns the number of whole lanes removed. Never collect unmarked directories,
/// even if the configured cache root also contains unrelated files.
pub(crate) fn gc_lanes(config: &CargoBackendConfig, active: &[ArtifactLane]) -> io::Result<u64> {
    let dirs = match fs::read_dir(&config.lanes_root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        dirs => dirs?,
    };
    let active: HashSet<_> = active.iter().map(ArtifactLane::dir_name).collect();
    let mut candidates = Vec::new();
    let mut total = 0;
    for dir in dirs {
        let dir = dir?;
        if !dir.file_type()?.is_dir() {
            continue;
        }
        let path = dir.path();
        let lease = path.join(LEASE);
        if !lease.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        let size = bytes(&path)?;
        total += size;
        if !active.contains(dir.file_name().to_string_lossy().as_ref()) {
            candidates.push((lease.metadata()?.modified()?, path, size));
        }
    }
    candidates.sort_unstable();
    let budget = config.max_disk_mb.saturating_mul(MIB);
    let ttl = Duration::from_secs(config.lane_idle_ttl_secs);
    let mut removed = 0;
    for (last_use, path, size) in candidates {
        if total <= budget && last_use.elapsed().unwrap_or_default() < ttl {
            break;
        }
        let lease = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.join(LEASE))?;
        if lease.try_lock().is_err() || lease.metadata()?.modified()? != last_use {
            continue;
        }
        fs::remove_dir_all(path)?;
        total -= size;
        removed += 1;
    }
    Ok(removed)
}
