//! One private rust-analyzer process and its full-duplex LSP connection.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::backends::BackendError;
use crate::host::isolated_command;
use crate::protocol::{
    Diagnostic, SemanticProgress, SemanticState, ToolchainIdentity, canonical_hash,
};
use serde_json::{Value, json};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::launch::lsp::framing::write_frame;
use crate::launch::lsp::mapping;
use crate::launch::lsp::session::{Outbound, Session};
use crate::launch::lsp::source::{PositionEncoding, Source};
use crate::launch::lsp::uri::file_uri;

fn missing_rust_analyzer_error(toolchain: &ToolchainIdentity) -> BackendError {
    let rustup_toolchain = toolchain
        .sysroot
        .parent()
        .and_then(|parent| parent.file_name())
        .filter(|name| *name == "toolchains")
        .and_then(|_| toolchain.sysroot.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    let message = match rustup_toolchain {
        Some(name) => format!(
            "rust-analyzer is not installed for toolchain '{name}' ({}); install it with: rustup component add --toolchain {name} rust-analyzer",
            toolchain.rustc_version
        ),
        None => format!(
            "rust-analyzer is not installed for active toolchain ({}); install it with: rustup component add rust-analyzer",
            toolchain.rustc_version
        ),
    };
    BackendError::SemanticUnavailable(message)
}

struct ProcessGroup {
    child: Child,
    pid: libc::pid_t,
}

fn command(program: &Path, root: &Path, env: &BTreeMap<String, String>) -> Command {
    isolated_command(program, root, env)
}

impl ProcessGroup {
    fn spawn(exe: &Path, root: &Path, env: &BTreeMap<String, String>) -> io::Result<Self> {
        let mut cmd = command(exe, root, env);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: post-fork, use only the async-signal-safe setpgid and errno.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let pid = child.id().expect("just spawned") as libc::pid_t;
        Ok(Self { child, pid })
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        // SAFETY: the negative child PID targets only our private process group.
        if unsafe { libc::kill(-self.pid, signal) } == -1 {
            let err = io::Error::last_os_error();
            let gone = err.raw_os_error() == Some(libc::ESRCH)
                || (cfg!(target_os = "macos") && err.raw_os_error() == Some(libc::EPERM));
            if gone {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(true)
    }

    async fn terminate(mut self) -> io::Result<()> {
        if self.signal(libc::SIGTERM)? {
            // The leader may exit immediately while cargo or proc-macro-srv ignores TERM.
            sleep(Duration::from_millis(150)).await;
            let _ = self.child.try_wait();
            self.signal(libc::SIGKILL)?;
        }
        self.pid = 0;
        self.child.wait().await?;
        Ok(())
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Also cover an aborted supervisor (e.g. runtime shutdown).
        if self.pid > 0 {
            let _ = self.signal(libc::SIGKILL);
        }
    }
}

async fn write_loop(
    mut stdin: ChildStdin,
    mut rx: mpsc::Receiver<Outbound>,
    budget: Duration,
) -> io::Result<()> {
    while let Some((msg, written)) = rx.recv().await {
        timeout(budget, write_frame(&mut stdin, &msg))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        if let Some(tx) = written {
            let _ = tx.send(());
        }
    }
    Ok(())
}

pub(crate) const STALE_DOCUMENT_ERROR: &str =
    "document changed during semantic query; retry with current source";

pub struct LspWorker {
    session: Arc<Session>,
    cargo: PathBuf,
    env: BTreeMap<String, String>,
    pub identity: String,
    last_used: Mutex<Instant>,
    timeout_ms: u64,
    seq: AtomicU64,
    outgoing: mpsc::Sender<Outbound>,
    sync_lock: AsyncMutex<()>,
    pull_diagnostics: bool,
    pub encoding: PositionEncoding,
    shutdown: watch::Sender<()>,
    supervisor: Mutex<Option<JoinHandle<io::Result<()>>>>,
}

// Remove abandoned requests even when the caller cancels the entire future.
struct Pending<'a> {
    worker: &'a LspWorker,
    id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self
            .worker
            .session
            .pending
            .lock()
            .unwrap()
            .remove(&self.id)
            .is_some()
        {
            let cancel = notification("$/cancelRequest", json!({"id": self.id}));
            let _ = self.worker.outgoing.try_send((cancel, None));
        }
    }
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "method":method, "params":params})
}

/// Only MethodNotFound is optional. A successful null result is still Some(Null).
fn request_result(method: &str, mut response: Value) -> Result<Option<Value>, BackendError> {
    if let Some(error) = response.get("error") {
        let code = error["code"].as_i64();
        if code == Some(-32601) {
            return Ok(None);
        }
        // RA uses InvalidParams for an unrenameable token. This is a
        // rejected refactoring, not an unavailable semantic worker.
        if matches!(method, "textDocument/prepareRename" | "textDocument/rename")
            && matches!(code, Some(-32602 | -32803))
        {
            let message = error["message"].as_str().unwrap_or("rename failed");
            return Err(BackendError::Execution(message.to_owned()));
        }
        return Err(BackendError::SemanticUnavailable(format!(
            "{method}: {error}"
        )));
    }
    let result = response.get_mut("result").ok_or_else(|| {
        BackendError::SemanticUnavailable(format!("{method}: missing LSP result"))
    })?;
    Ok(Some(result.take()))
}

impl LspWorker {
    pub async fn start(
        root: PathBuf,
        toolchain: &ToolchainIdentity,
        env: &BTreeMap<String, String>,
        identity: String,
        timeout_ms: u64,
    ) -> Result<Self, BackendError> {
        let exe = toolchain
            .rust_analyzer_path
            .as_deref()
            .ok_or_else(|| missing_rust_analyzer_error(toolchain))?;
        let session = Arc::new(Session::new(root));
        let params = session.initialize_params()?;
        let mut group = ProcessGroup::spawn(exe, &session.root, env)?;
        let stdin = group.child.stdin.take().expect("piped stdin");
        let stdout = group.child.stdout.take().expect("piped stdout");
        let stderr = group.child.stderr.take().expect("piped stderr");
        let (outgoing, rx) = mpsc::channel(64);
        let (shutdown, mut stop) = watch::channel(());
        let budget = Duration::from_millis(timeout_ms);
        let supervisor = tokio::spawn({
            let tx = outgoing.clone();
            let session = Arc::clone(&session);
            let init = params.clone();
            async move {
                let mut stderr_task = tokio::spawn({
                    let session = Arc::clone(&session);
                    async move { session.drain_stderr(stderr).await }
                });
                let mut stopped = false;
                // Never cancel a partial frame to service another request. Only a
                // terminal event drops the independent reader and writer futures.
                tokio::select! {
                    _ = stop.changed() => { stopped = true; }
                    result = group.child.wait() => tracing::debug!(?result, "rust-analyzer exited"),
                    result = session.read_loop(stdout, &tx, &init) => tracing::debug!(?result, "LSP reader stopped"),
                    result = write_loop(stdin, rx, budget) => tracing::debug!(?result, "LSP writer stopped"),
                }
                if !stopped {
                    // Let stderr finish flushing the process's final diagnostic before waking callers.
                    let _ = timeout(Duration::from_millis(50), &mut stderr_task).await;
                }
                session.disconnected();
                let res = group.terminate().await;
                stderr_task.abort();
                res
            }
        });
        let mut worker = Self {
            session,
            cargo: toolchain.cargo_path.clone(),
            env: env.clone(),
            identity,
            last_used: Mutex::new(Instant::now()),
            timeout_ms,
            seq: AtomicU64::new(1),
            outgoing,
            sync_lock: AsyncMutex::new(()),
            pull_diagnostics: false,
            encoding: PositionEncoding::Utf16,
            shutdown,
            supervisor: Mutex::new(Some(supervisor)),
        };
        match worker.initialize(params).await {
            Ok(()) => Ok(worker),
            Err(error) => {
                worker.stop().await?;
                Err(error)
            }
        }
    }

    async fn initialize(&mut self, params: Value) -> Result<(), BackendError> {
        let result = self.request("initialize", params).await?;
        if !result["capabilities"].is_object() {
            return Err(BackendError::SemanticUnavailable(
                "initialize: missing server capabilities".into(),
            ));
        }
        let provider = &result["capabilities"]["diagnosticProvider"];
        self.pull_diagnostics = provider.is_object() || provider == true;
        // LSP defaults to UTF-16 when the server omits positionEncoding.
        self.encoding = match result["capabilities"]["positionEncoding"].as_str() {
            Some("utf-8") => PositionEncoding::Utf8,
            Some("utf-32") => PositionEncoding::Utf32,
            _ => PositionEncoding::Utf16,
        };
        self.notify("initialized", json!({})).await
    }

    pub fn root(&self) -> &Path {
        &self.session.root
    }

    pub fn cargo(&self) -> Command {
        command(&self.cargo, self.root(), &self.env)
    }

    pub fn touch(&self) {
        *self.last_used.lock().unwrap() = Instant::now();
    }

    pub fn last_used(&self) -> Instant {
        *self.last_used.lock().unwrap()
    }

    pub fn state(&self) -> SemanticState {
        *self.session.state.borrow()
    }

    pub fn progress(&self) -> Option<SemanticProgress> {
        self.session.progress()
    }

    /// RA's normal cache priming leaves the library symbol index cold. A
    /// selective query builds it once, off the first include_deps request's
    /// critical path. Never gate Ready or keep an idle/loading worker alive.
    pub fn prime_library_index(self: &Arc<Self>) {
        let mut state = self.session.state.subscribe();
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            if state
                .wait_for(|s| *s != SemanticState::Loading)
                .await
                .is_err()
            {
                return;
            }
            if let Some(worker) = weak.upgrade()
                && worker.state() == SemanticState::Ready
            {
                let _ = worker
                    .request(
                        "workspace/symbol",
                        json!({"query":"*#__erythro_prime_index"}),
                    )
                    .await;
            }
        });
    }

    pub async fn stop(&self) -> Result<(), BackendError> {
        // The supervisor owns the group, so caller cancellation cannot interrupt escalation.
        self.shutdown.send_replace(());
        let task = self.supervisor.lock().unwrap().take();
        if let Some(task) = task {
            task.await
                .map_err(|err| BackendError::Execution(err.to_string()))??;
        }
        Ok(())
    }

    pub async fn bounded<T>(
        &self,
        operation: impl Future<Output = Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        timeout(Duration::from_millis(self.timeout_ms), operation)
            .await
            .map_err(|_| BackendError::TimedOut(self.timeout_ms))?
    }

    pub async fn wait_ready(&self) -> Result<(), BackendError> {
        // Cold rust-analyzer indexing on a fresh worktree often exceeds a single
        // warm LSP request budget (10 s); scale readiness wait accordingly.
        let ready_ms = self.timeout_ms.saturating_mul(6);
        let mut rx = self.session.state.subscribe();
        let state = timeout(
            Duration::from_millis(ready_ms),
            rx.wait_for(|s| *s != SemanticState::Loading),
        )
        .await
        .map_err(|_| match self.session.progress_summary() {
            Some(summary) => BackendError::SemanticUnavailable(format!(
                "rust-analyzer still loading after {ready_ms} ms ({summary})"
            )),
            None => BackendError::TimedOut(ready_ms),
        })?
        .map(|state| *state)
        .unwrap_or(SemanticState::Stopped);
        if state == SemanticState::Stopped {
            return Err(
                match (
                    self.session.progress_summary(),
                    self.session.stderr_summary(),
                ) {
                    (Some(summary), Some(stderr)) => BackendError::SemanticUnavailable(format!(
                        "rust-analyzer disconnected while loading ({summary}): {stderr}"
                    )),
                    (Some(summary), None) => BackendError::SemanticUnavailable(format!(
                        "rust-analyzer disconnected while loading ({summary})"
                    )),
                    (None, _) => self.disconnected(),
                },
            );
        }
        Ok(())
    }

    fn disconnected(&self) -> BackendError {
        match self.session.stderr_summary() {
            Some(stderr) => {
                BackendError::SemanticUnavailable(format!("rust-analyzer disconnected: {stderr}"))
            }
            None => BackendError::SemanticUnavailable("rust-analyzer disconnected".into()),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), BackendError> {
        self.bounded(async {
            let (tx, rx) = oneshot::channel();
            self.outgoing
                .send((notification(method, params), Some(tx)))
                .await
                .map_err(|_| self.disconnected())?;
            rx.await.map_err(|_| self.disconnected())
        })
        .await
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, BackendError> {
        self.request_for_document(method, params, None).await
    }

    pub async fn request_for_document(
        &self,
        method: &str,
        params: Value,
        doc_guard: Option<(&Path, u64)>,
    ) -> Result<Value, BackendError> {
        self.optional_request_for_document(method, params, doc_guard)
            .await?
            .ok_or_else(|| BackendError::SemanticUnavailable(format!("{method}: method not found")))
    }

    pub async fn optional_request_for_document(
        &self,
        method: &str,
        params: Value,
        doc_guard: Option<(&Path, u64)>,
    ) -> Result<Option<Value>, BackendError> {
        let stale = || BackendError::Execution(STALE_DOCUMENT_ERROR.into());
        let document_changed = || {
            doc_guard.is_some_and(|(path, generation)| {
                self.session.document_generation(path) != Some(generation)
            })
        };
        self.bounded(async {
            loop {
                if document_changed() {
                    return Err(stale());
                }
                let id = self.seq.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = oneshot::channel();
                self.session.pending.lock().unwrap().insert(id, tx);
                let _pending = Pending { worker: self, id };
                let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
                self.outgoing
                    .send((msg, None))
                    .await
                    .map_err(|_| self.disconnected())?;
                let response = rx.await.map_err(|_| self.disconnected())?;
                // RA can invalidate its analysis snapshot while a query is running.
                // Never retry stale coordinates if the target document's generation changed.
                if matches!(response["error"]["code"].as_i64(), Some(-32802..=-32800)) {
                    if document_changed() {
                        return Err(stale());
                    }
                    sleep(Duration::from_millis(10)).await;
                    continue;
                }
                if document_changed() {
                    return Err(stale());
                }
                return request_result(method, response);
            }
        })
        .await
    }

    pub fn session_watermark(&self) -> crate::backends::SessionWatermark {
        self.session.watermark()
    }

    pub fn document_generation(&self, path: &Path) -> Option<u64> {
        self.session.document_generation(path)
    }

    pub fn document_snapshot(&self, file: &Path) -> Option<crate::backends::DocumentGuard> {
        self.session.document_snapshot(&self.root().join(file))
    }

    pub async fn sync_source_versioned(
        &self,
        file: &Path,
    ) -> Result<(String, Source, Option<u64>, Option<String>), BackendError> {
        self.sync_if_present(file)
            .await?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound).into())
    }

    async fn sync_if_present(
        &self,
        file: &Path,
    ) -> Result<Option<(String, Source, Option<u64>, Option<String>)>, BackendError> {
        self.bounded(async {
            let path = self.root().join(file);
            let uri = file_uri(&path)?;
            if !path.starts_with(self.root()) {
                // External dependency/sysroot files are read-only; read from disk
                // without acquiring sync_lock, hashing, registering open_documents, or didSave.
                let text = tokio::fs::read_to_string(&path).await?;
                return Ok(Some((uri, Source::new(text, self.encoding), None, None)));
            }
            let _guard = self.sync_lock.lock().await;
            let synced = self.sync_document(&path, &uri, None).await?;
            let generation = self.session.document_generation(&path);
            Ok(synced.map(|(text, digest)| {
                (
                    uri,
                    Source::new(text, self.encoding),
                    generation,
                    Some(digest),
                )
            }))
        })
        .await
    }

    pub async fn refresh_open_documents(&self) -> Result<(), BackendError> {
        self.bounded(async {
            // Keep the snapshot current until its notifications have been queued.
            let _guard = self.sync_lock.lock().await;
            for (path, digest) in self.session.open_documents() {
                self.sync_document(&path, &file_uri(&path)?, Some(&digest))
                    .await?;
            }
            Ok(())
        })
        .await
    }

    // Called under sync_lock. A missing file closes its overlay instead of reopening it.
    async fn sync_document(
        &self,
        path: &Path,
        uri: &str,
        synced_digest: Option<&str>,
    ) -> Result<Option<(String, String)>, BackendError> {
        let text = match tokio::fs::read_to_string(path).await {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.close_document(path, uri).await?;
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let digest = canonical_hash(&text);
        if synced_digest == Some(&digest) {
            return Ok(Some((text, digest)));
        }
        // Reserve the pair together, then update session state and commit both
        // pre-reserved permits under the documents lock so no caller can observe
        // the new generation/watermark before didOpen/didChange is queued.
        let mut slots = self
            .outgoing
            .reserve_many(2)
            .await
            .map_err(|_| self.disconnected())?;
        let Some(rx) = self
            .session
            .update_and_enqueue(path, digest.clone(), |version| {
                let change = if version == 1 {
                    notification(
                        "textDocument/didOpen",
                        json!({"textDocument":{
                            "uri":uri,"languageId":"rust","version":version,"text":&text
                        }}),
                    )
                } else {
                    notification(
                        "textDocument/didChange",
                        json!({"textDocument":{"uri":uri, "version":version},"contentChanges":[{"text":&text}]}),
                    )
                };
                let save =
                    notification("textDocument/didSave", json!({"textDocument":{"uri":uri}}));
                let (tx, rx) = oneshot::channel();
                slots.next().unwrap().send((change, None));
                slots.next().unwrap().send((save, Some(tx)));
                rx
            })
        else {
            return Ok(Some((text, digest)));
        };
        rx.await.map_err(|_| self.disconnected())?;
        Ok(Some((text, digest)))
    }

    async fn close_document(&self, path: &Path, uri: &str) -> Result<(), BackendError> {
        // Reserve a slot before committing the close and enqueue it under the
        // documents lock so didClose precedes any request observing the new watermark.
        let slot = self
            .outgoing
            .reserve()
            .await
            .map_err(|_| self.disconnected())?;
        if let Some(rx) = self.session.close_and_enqueue(path, || {
            let close = notification("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
            let (tx, rx) = oneshot::channel();
            slot.send((close, Some(tx)));
            rx
        }) {
            rx.await.map_err(|_| self.disconnected())?;
        }
        Ok(())
    }

    pub async fn document_symbols(
        &self,
        uri: &str,
        doc_guard: Option<(&Path, u64)>,
    ) -> Result<Value, BackendError> {
        self.request_for_document(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
            doc_guard,
        )
        .await
    }

    pub async fn sync_changed(&self, file: &Path) -> Result<(), BackendError> {
        self.bounded(async {
            let _guard = self.sync_lock.lock().await;
            let path = self.root().join(file);
            let uri = file_uri(&path)?;
            let kind = if file.extension().is_some_and(|ext| ext == "rs") {
                if self.sync_document(&path, &uri, None).await?.is_some() {
                    return Ok(());
                }
                3
            } else if tokio::fs::try_exists(&path).await? {
                2
            } else {
                self.close_document(&path, &uri).await?;
                3
            };
            self.notify(
                "workspace/didChangeWatchedFiles",
                json!({"changes":[{"uri":uri, "type":kind}]}),
            )
            .await
        })
        .await
    }

    pub async fn diagnostics(&self, file: &Path) -> Result<Vec<Diagnostic>, BackendError> {
        let Some((uri, source, _, _)) = self.sync_if_present(file).await? else {
            return Ok(Vec::new());
        };
        let path = self.root().join(file);
        let mut published = self
            .session
            .published(&path)
            .ok_or_else(|| self.disconnected())?;
        if self.pull_diagnostics {
            // RA's resultId is constant, not a revision. Always request a full report.
            let result = self
                .request(
                    "textDocument/diagnostic",
                    json!({"textDocument":{"uri":uri}}),
                )
                .await;
            match result {
                Ok(report) => {
                    if let Some(items) = report["items"].as_array() {
                        return Ok(mapping::diagnostics(self.root(), &path, &source, items).await);
                    }
                }
                Err(err) if published.borrow().is_none() => return Err(err),
                Err(_) => {}
            }
        }
        let items = self
            .bounded(async {
                let report = published
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| self.disconnected())?;
                Ok(report.as_ref().unwrap().clone())
            })
            .await?;
        Ok(mapping::diagnostics(self.root(), &path, &source, &items).await)
    }
}

#[cfg(test)]
mod tests;
