//! Filesystem events are hints; a pull always performs its own snapshot scan.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::protocol::ClientContext;
use anyhow::Result;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub(crate) struct Changes {
    paths: Mutex<BTreeSet<PathBuf>>,
    // Unlike the timer this counter is never reset by a client pull. It catches
    // edits followed by a revert between the two build snapshots.
    generation: AtomicU64,
    // Highest observed mtime/ctime (or wall clock for deletes/rescans) across
    // watcher events, used on macOS to distinguish delayed FSEvents deliveries
    // of already-scanned writes from true mutations during a build.
    latest_mutation_at: Mutex<Option<SystemTime>>,
    // Timestamp of the last explicit cancel_debounce(), used on macOS so a
    // second delayed FSEvents notification for an already-pulled edit does not
    // re-arm the speculative timer.
    suppressed_before: Mutex<Option<SystemTime>>,
    // A single replaceable wakeup, not an unbounded queue of filesystem events.
    wake: watch::Sender<Option<u64>>,
}

#[derive(Clone, Copy)]
pub(crate) struct ChangeMarker {
    #[cfg(not(target_os = "macos"))]
    generation: u64,
    #[cfg(target_os = "macos")]
    since: SystemTime,
}

impl Changes {
    pub fn new() -> Self {
        Self {
            paths: Mutex::default(),
            generation: AtomicU64::new(0),
            latest_mutation_at: Mutex::new(None),
            suppressed_before: Mutex::new(None),
            wake: watch::Sender::new(None),
        }
    }

    fn record(&self, root: &Path, started_at: SystemTime, event: notify::Result<Event>) {
        let event = match event {
            Ok(event) if event.need_rescan() => None,
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event) => Some(event),
            Err(error) => {
                tracing::warn!(%error, "watcher lost events; requesting a full scan");
                None
            }
        };
        let mut dirty = self.paths.lock().unwrap();
        let mut mutation_at: Option<SystemTime> = None;
        if let Some(event) = event {
            let mut relevant = false;
            for path in event.paths {
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                // Only the replacement target belongs in affected-test selection.
                if crate::daemon::rename::is_staging_file(relative) {
                    continue;
                }
                if relative
                    .components()
                    .any(|c| matches!(c.as_os_str().to_str(), Some(".git" | "target" | ".erythro")))
                {
                    continue;
                }
                if is_pre_watch_replay(&path, started_at) || is_directory_hint(&path) {
                    continue;
                }
                let path_time = path_mutation_time(&path).unwrap_or_else(SystemTime::now);
                mutation_at = Some(mutation_at.map_or(path_time, |prev| prev.max(path_time)));
                dirty.insert(path);
                relevant = true;
            }
            if !relevant {
                return;
            }
        } else {
            mutation_at = Some(SystemTime::now());
        }
        if let Some(at) = mutation_at {
            let mut latest = self.latest_mutation_at.lock().unwrap();
            *latest = Some(latest.map_or(at, |prev| prev.max(at)));
        }
        let generation = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        #[cfg(target_os = "macos")]
        if let (Some(at), Some(suppressed)) = (mutation_at, *self.suppressed_before.lock().unwrap())
            && at < suppressed
        {
            return;
        }
        self.wake.send_replace(Some(generation));
    }

    pub fn marker(&self, scan_started: SystemTime) -> ChangeMarker {
        let _ = scan_started;
        ChangeMarker {
            #[cfg(not(target_os = "macos"))]
            generation: self.generation.load(Ordering::Relaxed),
            #[cfg(target_os = "macos")]
            since: scan_started,
        }
    }

    pub fn changed_since(&self, marker: ChangeMarker) -> bool {
        #[cfg(not(target_os = "macos"))]
        {
            marker.generation != self.generation.load(Ordering::Relaxed)
        }
        #[cfg(target_os = "macos")]
        {
            self.latest_mutation_at
                .lock()
                .unwrap()
                .is_some_and(|at| at >= marker.since)
        }
    }

    pub fn drain(&self) -> BTreeSet<PathBuf> {
        std::mem::take(&mut *self.paths.lock().unwrap())
    }

    pub fn cancel_debounce(&self) {
        *self.suppressed_before.lock().unwrap() = Some(SystemTime::now());
        self.wake.send_replace(None);
    }

    pub fn is_current(&self, ticket: u64) -> bool {
        *self.wake.borrow() == Some(ticket)
    }
}

pub(crate) struct Watching {
    _watcher: RecommendedWatcher,
    task: JoinHandle<()>,
    pub client: Mutex<ClientContext>,
}

impl Watching {
    pub async fn start<F, Fut>(
        root: PathBuf,
        changes: Arc<Changes>,
        client: ClientContext,
        debounce: Duration,
        speculate: F,
    ) -> Result<Self>
    where
        F: Fn(u64) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let mut rx = changes.wake.subscribe();
        let watched = root.clone();
        let watcher = tokio::task::spawn_blocking(move || -> notify::Result<_> {
            let base = watched.clone();
            let started_at = SystemTime::now();
            let mut watcher = RecommendedWatcher::new(
                move |event| changes.record(&base, started_at, event),
                Config::default().with_follow_symlinks(false),
            )?;
            watcher.watch(&watched, RecursiveMode::Recursive)?;
            Ok(watcher)
        })
        .await??;
        let task = tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                loop {
                    let Some(ticket) = *rx.borrow_and_update() else {
                        break;
                    };
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() { return; }
                            continue;
                        }
                        _ = sleep(debounce) => {}
                    }
                    // A Git checkout can pause between bursts. Keep the wakeup alive
                    // until the lock disappears even if there are no further events.
                    if index_locked(&root).await {
                        continue;
                    }
                    speculate(ticket).await;
                    break;
                }
            }
        });
        Ok(Self {
            _watcher: watcher,
            task,
            client: Mutex::new(client),
        })
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) async fn index_locked(root: &Path) -> bool {
    let git = root.join(".git");
    let dir = if tokio::fs::metadata(&git).await.is_ok_and(|m| m.is_file()) {
        // A linked worktree has a gitdir pointer instead of a .git directory.
        let Ok(text) = tokio::fs::read_to_string(&git).await else {
            return true;
        };
        let Some(path) = text.trim().strip_prefix("gitdir: ") else {
            return true;
        };
        root.join(path)
    } else {
        git
    };
    tokio::fs::try_exists(dir.join("index.lock"))
        .await
        .unwrap_or(true)
}

#[cfg(target_os = "macos")]
fn path_mutation_time(path: &Path) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let ctime_secs = u64::try_from(meta.ctime()).ok()?;
    let ctime_nsec = u32::try_from(meta.ctime_nsec()).ok()?;
    let ctime = SystemTime::UNIX_EPOCH + Duration::new(ctime_secs, ctime_nsec);
    // A future mtime must not invalidate every subsequent scan.
    Some(modified.max(ctime).min(SystemTime::now()))
}

#[cfg(not(target_os = "macos"))]
fn path_mutation_time(_path: &Path) -> Option<SystemTime> {
    None
}

#[cfg(target_os = "macos")]
fn is_pre_watch_replay(path: &Path, started_at: SystemTime) -> bool {
    // FSEvents can deliver recent filesystem transactions committed right
    // before FSEventStreamStart. Ignore events whose mtime and ctime both
    // predate watcher startup during the initial startup window.
    if started_at
        .elapsed()
        .is_ok_and(|elapsed| elapsed > Duration::from_secs(2))
    {
        return false;
    }
    path_mutation_time(path).is_some_and(|at| at < started_at)
}

#[cfg(not(target_os = "macos"))]
fn is_pre_watch_replay(_path: &Path, _started_at: SystemTime) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn is_directory_hint(path: &Path) -> bool {
    // FSEvents emits directory-level events alongside file events during
    // atomic renames (e.g. `src` alongside `src/lib.rs`). Existing directories
    // are not file edits and would poison affected-test path selection.
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

#[cfg(not(target_os = "macos"))]
fn is_directory_hint(_path: &Path) -> bool {
    false
}
