//! Filesystem events are hints; a pull always performs its own snapshot scan.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use erythro_protocol::ClientContext;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub(crate) struct Changes {
    paths: Mutex<BTreeSet<PathBuf>>,
    // Unlike the timer this counter is never reset by a client pull. It catches
    // edits followed by a revert between the two build snapshots.
    generation: AtomicU64,
    // A single replaceable wakeup, not an unbounded queue of filesystem events.
    wake: watch::Sender<Option<u64>>,
}

impl Changes {
    pub fn new() -> Self {
        Self {
            paths: Mutex::default(),
            generation: AtomicU64::new(0),
            wake: watch::Sender::new(None),
        }
    }

    fn record(&self, root: &Path, event: notify::Result<Event>) {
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
        if let Some(event) = event {
            let mut relevant = false;
            for path in event.paths {
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                // Only the replacement target belongs in affected-test selection.
                if crate::rename::is_staging_file(relative) {
                    continue;
                }
                if relative
                    .components()
                    .any(|c| matches!(c.as_os_str().to_str(), Some(".git" | "target" | ".erythro")))
                {
                    continue;
                }
                dirty.insert(path);
                relevant = true;
            }
            if !relevant {
                return;
            }
        }
        let generation = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.wake.send_replace(Some(generation));
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn drain(&self) -> BTreeSet<PathBuf> {
        std::mem::take(&mut *self.paths.lock().unwrap())
    }

    pub fn cancel_debounce(&self) {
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
            let mut watcher = RecommendedWatcher::new(
                move |event| changes.record(&base, event),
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
