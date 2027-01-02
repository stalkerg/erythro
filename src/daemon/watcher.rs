//! Filesystem events are hints; a pull always performs its own snapshot scan.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::protocol::{
    CheckCommand, CheckLevel, ClientContext, DiagnosticsGetParams, LockfileMode, TargetKindScope,
};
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpeculativeCheck {
    pub command: Option<CheckCommand>,
    pub target_kinds: Option<TargetKindScope>,
    pub all_targets: bool,
    pub target_triple: Option<String>,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub deny_warnings: bool,
}

struct WatchState {
    client: ClientContext,
    speculative_check: SpeculativeCheck,
    generation: u64,
}

pub(crate) struct Watching {
    _watcher: RecommendedWatcher,
    task: JoinHandle<()>,
    state: Mutex<WatchState>,
}

impl Watching {
    pub fn update_client(&self, ctx: &ClientContext) {
        let mut state = self.state.lock().unwrap();
        if state.client.env != ctx.env || state.client.cwd != ctx.cwd {
            state.speculative_check = SpeculativeCheck::default();
            state.generation = state.generation.wrapping_add(1);
        }
        state.client = ctx.clone();
    }

    /// Run `admit` atomically under the WatchState lock only while `expected` generation still holds.
    pub fn admit_if_generation<T>(
        &self,
        expected: u64,
        admit: impl FnOnce() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let state = self.state.lock().unwrap();
        if state.generation != expected {
            return Ok(None);
        }
        admit()
    }

    /// Run explicit scheduler admission and update the speculative template atomically under WatchState.
    pub fn admit_and_record<T>(
        &self,
        p: &DiagnosticsGetParams,
        admit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        let ticket = admit()?;
        if p.min_level != Some(CheckLevel::L1)
            && p.packages.is_empty()
            && p.workspace != Some(false)
            && p.lockfile_mode.unwrap_or_default() == LockfileMode::Locked
            && state.client.env == p.ctx.env
            && state.client.cwd == p.ctx.cwd
        {
            let next = SpeculativeCheck {
                command: p.command,
                target_kinds: p.target_kinds,
                all_targets: p.all_targets,
                target_triple: p.target_triple.clone(),
                features: p.features.clone(),
                all_features: p.all_features,
                no_default_features: p.no_default_features,
                deny_warnings: p.deny_warnings,
            };
            if state.speculative_check != next {
                state.speculative_check = next;
                state.generation = state.generation.wrapping_add(1);
            }
        }
        Ok(ticket)
    }

    pub fn speculative_params(&self) -> (u64, DiagnosticsGetParams) {
        let state = self.state.lock().unwrap();
        let template = &state.speculative_check;
        (
            state.generation,
            DiagnosticsGetParams {
                ctx: state.client.clone(),
                command: template.command,
                workspace: Some(true),
                target_kinds: template.target_kinds,
                all_targets: template.all_targets,
                target_triple: template.target_triple.clone(),
                features: template.features.clone(),
                all_features: template.all_features,
                no_default_features: template.no_default_features,
                deny_warnings: template.deny_warnings,
                lockfile_mode: Some(LockfileMode::Locked),
                ..Default::default()
            },
        )
    }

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
            state: Mutex::new(WatchState {
                client,
                speculative_check: SpeculativeCheck::default(),
                generation: 0,
            }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn admit_if_generation_never_executes_closure_when_generation_is_stale() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
        let changes = Arc::new(Changes::new());
        let watch = Watching::start(
            dir,
            changes,
            ClientContext::default(),
            Duration::from_secs(60),
            |_| async {},
        )
        .await
        .unwrap();
        let (gen0, _) = watch.speculative_params();

        // Recording a workspace clippy template bumps generation atomically with admission.
        let strict = DiagnosticsGetParams {
            command: Some(CheckCommand::Clippy),
            deny_warnings: true,
            ..Default::default()
        };
        let admitted = watch.admit_and_record(&strict, || Ok(42)).unwrap();
        assert_eq!(admitted, 42);
        let (gen1, params1) = watch.speculative_params();
        assert_ne!(gen0, gen1);
        assert_eq!(params1.command, Some(CheckCommand::Clippy));
        assert!(params1.deny_warnings);

        // Stale gen0 must NOT execute the admission closure at all.
        let mut ran = false;
        let dropped = watch
            .admit_if_generation(gen0, || {
                ran = true;
                Ok(Some(()))
            })
            .unwrap();
        assert!(dropped.is_none());
        assert!(
            !ran,
            "stale generation must never execute admission closure"
        );

        // Changing client env resets template and invalidates gen1.
        watch.update_client(&ClientContext {
            env: BTreeMap::from([("RUSTFLAGS".into(), "-C opt-level=1".into())]),
            ..Default::default()
        });
        let (gen2, params2) = watch.speculative_params();
        assert_ne!(gen1, gen2);
        assert_eq!(params2.command, None);
        assert!(!params2.deny_warnings);

        let mut ran_after_env = false;
        let dropped2 = watch
            .admit_if_generation(gen1, || {
                ran_after_env = true;
                Ok(Some(()))
            })
            .unwrap();
        assert!(dropped2.is_none());
        assert!(
            !ran_after_env,
            "generation invalidated by env change must never execute admission closure"
        );
    }
}
