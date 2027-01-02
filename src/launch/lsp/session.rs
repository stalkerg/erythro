//! State shared by the request side and the single stdout reader.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::backends::{DocumentGuard, SessionWatermark};
use crate::protocol::{SemanticProgress, SemanticState};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};

use crate::launch::lsp::framing::read_frame;
use crate::launch::lsp::uri::{file_path, file_uri};

/// The optional acknowledgement is for notifications that must reach stdin before returning.
pub type Outbound = (Value, Option<oneshot::Sender<()>>);

#[derive(Default)]
struct Document {
    version: i32,
    // Session-monotonic generation prevents ABA when a document is closed and reopened at version 1.
    generation: u64,
    // A diagnostics push can create an entry without a corresponding didOpen.
    synced_digest: Option<String>,
    // Decode positions against the synced text on demand, not on the stdout reader.
    published: watch::Sender<Option<Arc<[Value]>>>,
}

pub struct Session {
    pub root: PathBuf,
    pub state: watch::Sender<SemanticState>,
    pub pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    started_at: Instant,
    progress: Mutex<Progress>,
    stderr_tail: Mutex<String>,
    documents: Mutex<HashMap<PathBuf, Document>>,
    next_generation: AtomicU64,
    edit_generation: AtomicU64,
}

impl Session {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            state: watch::Sender::new(SemanticState::Loading),
            pending: Mutex::default(),
            started_at: Instant::now(),
            progress: Mutex::default(),
            stderr_tail: Mutex::default(),
            documents: Mutex::default(),
            next_generation: AtomicU64::new(1),
            edit_generation: AtomicU64::new(0),
        }
    }

    pub fn initialize_params(&self) -> io::Result<Value> {
        let uri = file_uri(&self.root)?;
        let name = self.root.file_name().unwrap_or_default().to_string_lossy();
        Ok(json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": name}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-32", "utf-16", "utf-8"]},
                "window": {"workDoneProgress": true},
                "workspace": {
                    "workspaceFolders": true,
                    "workspaceEdit": {"documentChanges": true},
                    "configuration": true,
                    "diagnostics": {"refreshSupport": true}
                },
                "textDocument": {
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "rename": {"prepareSupport": true},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "publishDiagnostics": {"versionSupport": true},
                    "diagnostic": {}
                },
                "experimental": {"serverStatusNotification": true}
            },
            "initializationOptions": {
                "checkOnSave": false,
                "check": {"command": "check"},
                "cargo": {"buildScripts": {"enable": true}, "extraArgs": ["--locked"]},
                "procMacro": {"enable": true}
            }
        }))
    }

    pub fn open_documents(&self) -> Vec<(PathBuf, String)> {
        self.documents
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(path, doc)| {
                let digest = doc.synced_digest.as_ref()?;
                Some((path.clone(), digest.clone()))
            })
            .collect()
    }

    pub fn watermark(&self) -> SessionWatermark {
        // Read under the documents lock so open_generation and edit_generation are coherent.
        let _docs = self.documents.lock().unwrap();
        SessionWatermark {
            open_generation: self.next_generation.load(Ordering::Relaxed),
            edit_generation: self.edit_generation.load(Ordering::Relaxed),
        }
    }

    pub fn document_generation(&self, path: &Path) -> Option<u64> {
        self.documents
            .lock()
            .unwrap()
            .get(path)
            .filter(|doc| doc.synced_digest.is_some())
            .map(|doc| doc.generation)
    }

    pub fn document_snapshot(&self, path: &Path) -> Option<DocumentGuard> {
        self.documents.lock().unwrap().get(path).and_then(|doc| {
            let digest = doc.synced_digest.clone()?;
            Some(DocumentGuard {
                digest: Some(digest),
                generation: Some(doc.generation),
            })
        })
    }

    pub fn update_and_enqueue<R>(
        &self,
        path: &Path,
        digest: String,
        enqueue: impl FnOnce(i32) -> R,
    ) -> Option<R> {
        let mut docs = self.documents.lock().unwrap();
        let doc = docs.entry(path.into()).or_default();
        // A navigation request following sync_files is not another edit.
        // Compare content, not timestamps, and keep current push diagnostics.
        if doc.synced_digest.as_ref() == Some(&digest) {
            return None;
        }
        doc.synced_digest = Some(digest);
        doc.version += 1;
        doc.generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        if doc.version > 1 {
            self.edit_generation.fetch_add(1, Ordering::Relaxed);
        }
        doc.published.send_replace(None);
        // Commit pre-reserved outbound notifications before releasing `docs`, so no
        // observer can see the new generation/watermark before didOpen/didChange is queued.
        Some(enqueue(doc.version))
    }

    #[cfg(test)]
    pub fn update(&self, path: &Path, digest: String) -> Option<i32> {
        self.update_and_enqueue(path, digest, |version| version)
    }

    pub fn close_and_enqueue<R>(&self, path: &Path, enqueue: impl FnOnce() -> R) -> Option<R> {
        let mut docs = self.documents.lock().unwrap();
        let closed = docs
            .remove(path)
            .is_some_and(|doc| doc.synced_digest.is_some());
        if closed {
            self.edit_generation.fetch_add(1, Ordering::Relaxed);
            Some(enqueue())
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn close(&self, path: &Path) -> bool {
        self.close_and_enqueue(path, || ()).is_some()
    }

    pub fn published(&self, path: &Path) -> Option<watch::Receiver<Option<Arc<[Value]>>>> {
        self.documents
            .lock()
            .unwrap()
            .get(path)
            .map(|doc| doc.published.subscribe())
    }

    pub(super) fn publish(&self, mut params: Value) {
        let Some(path) = params["uri"].as_str().and_then(file_path) else {
            return;
        };
        let Value::Array(items) = params["diagnostics"].take() else {
            return;
        };
        let diagnostics = Arc::from(items);
        let mut docs = self.documents.lock().unwrap();
        let doc = docs.entry(path).or_default();
        if doc.version != 0
            && params["version"]
                .as_i64()
                .is_some_and(|v| v != i64::from(doc.version))
        {
            return;
        }
        doc.published.send_replace(Some(diagnostics));
    }

    pub fn progress(&self) -> Option<SemanticProgress> {
        let progress = self.progress.lock().unwrap();
        progress.snapshot(*self.state.borrow(), self.started_at)
    }

    pub fn progress_summary(&self) -> Option<String> {
        let progress = self.progress.lock().unwrap();
        progress.summary(*self.state.borrow(), self.started_at)
    }

    pub fn disconnected(&self) {
        {
            let mut progress = self.progress.lock().unwrap();
            // Save the last useful context before waking readiness waiters.
            progress.disconnect_summary = progress.summary(*self.state.borrow(), self.started_at);
            progress.active.clear();
            self.state.send_replace(SemanticState::Stopped);
        }
        self.pending.lock().unwrap().clear();
        self.documents.lock().unwrap().clear();
    }

    pub(super) fn update_progress(&self, method: &str, params: &Value) {
        if let Some(message) = params["message"]
            .as_str()
            .or_else(|| params["value"]["message"].as_str())
        {
            self.check_message(
                message,
                matches!(params["health"].as_str(), Some("warning" | "error")),
            );
        }
        let mut progress = self.progress.lock().unwrap();
        if let Some(state) = progress.update(method, params) {
            // Ordinary progress must not mask a proc-macro ABI error.
            self.state.send_if_modified(|current| {
                if *current == SemanticState::Degraded || *current == state {
                    return false;
                }
                *current = state;
                true
            });
        }
    }

    fn check_message(&self, message: &str, error: bool) {
        let msg = message.to_ascii_lowercase();
        if (msg.contains("proc-macro-srv")
            || msg.contains("proc-macro server")
            || msg.contains("proc macro server"))
            && (error
                || [
                    "failed",
                    "error",
                    "mismatch",
                    "incompatible",
                    "not found",
                    "unsupported",
                    "too new",
                ]
                .iter()
                .any(|word| msg.contains(word)))
        {
            self.state.send_replace(SemanticState::Degraded);
        }
    }

    pub fn stderr_summary(&self) -> Option<String> {
        let tail = self.stderr_tail.lock().unwrap();
        let trimmed = tail.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub async fn drain_stderr(&self, stderr: ChildStderr) {
        const STDERR_TAIL_LIMIT: usize = 512;
        let mut lines = BufReader::new(stderr);
        let mut line = Vec::new();
        // An arbitrarily long build-script error must not grow the buffer without bound.
        while let Ok(1..) = (&mut lines)
            .take(64 * 1024)
            .read_until(b'\n', &mut line)
            .await
        {
            let text = String::from_utf8_lossy(&line);
            self.check_message(&text, false);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let mut tail = self.stderr_tail.lock().unwrap();
                if !tail.is_empty() {
                    tail.push_str(" | ");
                }
                tail.push_str(trimmed);
                if tail.len() > STDERR_TAIL_LIMIT {
                    let excess = tail.len() - STDERR_TAIL_LIMIT;
                    let cut = tail.ceil_char_boundary(excess);
                    tail.drain(..cut);
                }
            }
            line.clear();
        }
    }

    pub async fn read_loop(
        &self,
        stdout: ChildStdout,
        outgoing: &mpsc::Sender<Outbound>,
        init: &Value,
    ) -> io::Result<()> {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut msg = read_frame(&mut reader).await?;
            let Some(method) = msg["method"].as_str() else {
                if let Some(id) = msg["id"].as_u64()
                    && let Some(tx) = self.pending.lock().unwrap().remove(&id)
                {
                    let _ = tx.send(msg);
                }
                continue;
            };
            let params = &msg["params"];
            if let Some(id) = msg.get("id") {
                let reply = server_reply(id, method, params, init);
                outgoing
                    .send((reply, None))
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                continue;
            }
            match method {
                "$/progress" | "experimental/serverStatus" => {
                    self.update_progress(method, params);
                }
                "window/logMessage" | "window/showMessage" => {
                    if let Some(message) = params["message"].as_str() {
                        self.check_message(message, params["type"] == 1);
                    }
                }
                "textDocument/publishDiagnostics" => self.publish(msg["params"].take()),
                _ => {}
            }
        }
    }
}

fn progress_text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(200).collect())
}

#[derive(Default)]
struct ProgressTask {
    title: Option<String>,
    message: Option<String>,
    percentage: Option<u32>,
    updated: u64,
}

#[derive(Default)]
struct Progress {
    active: HashMap<Value, ProgressTask>,
    sequence: u64,
    quiescent: Option<bool>,
    health: Option<String>,
    status_message: Option<String>,
    disconnect_summary: Option<String>,
}

impl Progress {
    fn update(&mut self, method: &str, params: &Value) -> Option<SemanticState> {
        if method == "experimental/serverStatus" {
            self.quiescent = params["quiescent"].as_bool();
            self.health = progress_text(&params["health"]);
            self.status_message = progress_text(&params["message"]);
            if self.health.as_deref() == Some("error") {
                return Some(SemanticState::Degraded);
            }
        } else {
            let token = params.get("token")?;
            let value = &params["value"];
            match value["kind"].as_str()? {
                "begin" | "report" => {
                    if value["kind"] == "begin" {
                        self.active.insert(token.clone(), ProgressTask::default());
                    }
                    // Reports are partial updates, not new work-done tokens.
                    let task = self.active.get_mut(token)?;
                    self.sequence += 1;
                    task.updated = self.sequence;
                    if let Some(title) = value.get("title") {
                        task.title = progress_text(title);
                    }
                    if let Some(message) = value.get("message") {
                        task.message = progress_text(message);
                    }
                    if let Some(percent) = value["percentage"].as_u64() {
                        task.percentage = Some(percent.min(100) as u32);
                    }
                }
                "end" => {
                    self.active.remove(token)?;
                }
                _ => return None,
            }
        }
        // Fetching, build data and index priming are separate phases with gaps.
        // Prefer RA's quiescence barrier; older servers only provide work tokens.
        Some(if self.active.is_empty() && self.quiescent != Some(false) {
            SemanticState::Ready
        } else {
            SemanticState::Loading
        })
    }

    fn snapshot(&self, state: SemanticState, started_at: Instant) -> Option<SemanticProgress> {
        if state == SemanticState::Stopped
            || (state == SemanticState::Ready
                && self.active.is_empty()
                && matches!(self.health.as_deref(), None | Some("ok")))
        {
            return None;
        }
        let latest = self.active.values().max_by_key(|task| task.updated);
        Some(SemanticProgress {
            stage: latest.and_then(|task| task.title.clone()),
            message: latest
                .and_then(|task| task.message.clone())
                .or_else(|| self.status_message.clone()),
            percentage: latest.and_then(|task| task.percentage),
            active_tasks: self.active.len(),
            quiescent: self.quiescent,
            health: self.health.clone(),
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        })
    }

    fn summary(&self, state: SemanticState, started_at: Instant) -> Option<String> {
        if state == SemanticState::Stopped {
            return self.disconnect_summary.clone();
        }
        let progress = self.snapshot(state, started_at)?;
        let mut parts = Vec::new();
        if let Some(stage) = progress.stage {
            parts.push(format!("stage: {stage:?}"));
        }
        if let Some(message) = &progress.message {
            parts.push(format!("message: {message:?}"));
        }
        if let Some(status) = &self.status_message
            && Some(status) != progress.message.as_ref()
        {
            parts.push(format!("status: {status:?}"));
        }
        if let Some(percentage) = progress.percentage {
            parts.push(format!("{percentage}%"));
        }
        if let Some(health) = progress.health {
            parts.push(format!("health: {health}"));
        }
        if let Some(quiescent) = progress.quiescent {
            parts.push(format!("quiescent: {quiescent}"));
        }
        // A silent server still has an elapsed time, but no diagnostic context.
        if parts.is_empty() && progress.active_tasks == 0 {
            return None;
        }
        let tasks = progress.active_tasks;
        let suffix = if tasks == 1 { "" } else { "s" };
        parts.push(format!("{tasks} active task{suffix}"));
        parts.push(format!("elapsed {}ms", progress.elapsed_ms));
        Some(parts.join(", "))
    }
}

fn server_reply(id: &Value, method: &str, params: &Value, init: &Value) -> Value {
    let result = match method {
        "workspace/configuration" => {
            let items = params["items"].as_array().into_iter().flatten();
            Value::Array(
                items
                    .map(|item| {
                        // Returning defaults here could silently re-enable checkOnSave.
                        let mut value = &init["initializationOptions"];
                        for key in item["section"].as_str().unwrap_or("").split('.') {
                            if !matches!(key, "" | "rust-analyzer") {
                                value = &value[key];
                            }
                        }
                        value.clone()
                    })
                    .collect(),
            )
        }
        "workspace/workspaceFolders" => init["workspaceFolders"].clone(),
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability"
        | "window/showMessageRequest"
        | "workspace/diagnostic/refresh"
        | "workspace/semanticTokens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/codeLens/refresh" => Value::Null,
        _ => return json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":method}}),
    };
    json!({"jsonrpc":"2.0", "id":id, "result": result})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_uses_the_last_updated_active_task_until_healthy_and_idle() {
        let mut session = Session::new("/ws".into());
        session.started_at -= std::time::Duration::from_secs(1);
        let event = |token: Value, value: Value| {
            session.update_progress("$/progress", &json!({"token":token, "value":value}));
        };
        let status = |idle| {
            session.update_progress(
                "experimental/serverStatus",
                &json!({"quiescent":idle, "health":"ok", "message":"loading"}),
            );
        };
        status(false);
        event(json!(1), json!({"kind":"begin", "title":" Building "}));
        let progress = session.progress().unwrap();
        assert_eq!(progress.stage.as_deref(), Some("Building"));
        assert_eq!(progress.message.as_deref(), Some("loading"));
        assert_eq!(progress.quiescent, Some(false));
        assert!(progress.elapsed_ms >= 1000);

        event(
            json!(1),
            json!({"kind":"report", "message":"proc-macro", "percentage":45}),
        );
        let progress = session.progress().unwrap();
        assert_eq!(progress.stage.as_deref(), Some("Building"));
        assert_eq!(progress.message.as_deref(), Some("proc-macro"));
        assert_eq!(progress.percentage, Some(45));
        event(
            json!("1"),
            json!({"kind":"begin", "title":"Indexing", "message":"lib"}),
        );
        let progress = session.progress().unwrap();
        assert_eq!(progress.active_tasks, 2);
        assert_eq!(progress.stage.as_deref(), Some("Indexing"));
        assert_eq!(progress.percentage, None);

        event(json!(1), json!({"kind":"report", "percentage":50}));
        let progress = session.progress().unwrap();
        assert_eq!(progress.stage.as_deref(), Some("Building"));
        assert_eq!(progress.message.as_deref(), Some("proc-macro"));
        assert_eq!(progress.percentage, Some(50));
        event(json!(1), json!({"kind":"end"}));
        let progress = session.progress().unwrap();
        assert_eq!(progress.active_tasks, 1);
        assert_eq!(progress.stage.as_deref(), Some("Indexing"));
        assert_eq!(progress.message.as_deref(), Some("lib"));
        assert_eq!(progress.percentage, None);
        event(json!("1"), json!({"kind":"end"}));
        let progress = session.progress().unwrap();
        assert_eq!(progress.active_tasks, 0);
        assert_eq!(progress.stage, None);
        assert_eq!(progress.message.as_deref(), Some("loading"));
        status(true);
        assert_eq!(*session.state.borrow(), SemanticState::Ready);
        assert_eq!(session.progress(), None);
    }

    #[test]
    fn progress_keeps_warnings_and_degraded_health_but_not_stale_status_messages() {
        let session = Session::new("/ws".into());
        let status = |params| session.update_progress("experimental/serverStatus", &params);
        status(json!({"quiescent":true, "health":"warning", "message":" partial data "}));
        assert_eq!(*session.state.borrow(), SemanticState::Ready);
        let progress = session.progress().unwrap();
        assert_eq!(progress.health.as_deref(), Some("warning"));
        assert_eq!(progress.message.as_deref(), Some("partial data"));
        status(json!({"quiescent":true, "health":"warning", "message":""}));
        assert_eq!(session.progress().unwrap().message, None);

        status(json!({"quiescent":true, "health":"error", "message":"bad build"}));
        assert_eq!(*session.state.borrow(), SemanticState::Degraded);
        let progress = session.progress().unwrap();
        assert_eq!(progress.health.as_deref(), Some("error"));
        assert_eq!(progress.message.as_deref(), Some("bad build"));
        status(json!({"quiescent":true, "health":"ok"}));
        assert_eq!(*session.state.borrow(), SemanticState::Degraded);
        assert_eq!(session.progress().unwrap().message, None);
    }

    #[test]
    fn progress_bounds_unicode_strings_and_percentage() {
        let session = Session::new("/ws".into());
        let long = "🦀".repeat(300);
        session.update_progress(
            "experimental/serverStatus",
            &json!({"quiescent":false, "message":long}),
        );
        assert_eq!(session.progress().unwrap().message, Some("🦀".repeat(200)));
        session.update_progress(
            "$/progress",
            &json!({"token":1, "value":{
                "kind":"begin", "title":long, "message":"a".repeat(500), "percentage":u64::MAX
            }}),
        );
        let progress = session.progress().unwrap();
        assert_eq!(progress.stage, Some("🦀".repeat(200)));
        assert_eq!(progress.message, Some("a".repeat(200)));
        assert_eq!(progress.percentage, Some(100));
    }

    #[test]
    fn disconnect_clears_active_progress() {
        let session = Session::new("/ws".into());
        session.update_progress(
            "$/progress",
            &json!({"token":1, "value":{"kind":"begin", "title":"Indexing"}}),
        );
        assert_eq!(session.progress().unwrap().active_tasks, 1);
        session.disconnected();
        assert_eq!(session.progress(), None);
        assert!(session.progress.lock().unwrap().active.is_empty());
    }

    #[test]
    fn progress_tracks_overlaps_and_gaps_between_load_stages() {
        let mut progress = Progress::default();
        let event = |token: Value, kind| json!({"token":token,"value":{"kind":kind}});
        let status = |idle: bool| json!({"quiescent":idle,"health":"ok"});
        let loading = Some(SemanticState::Loading);
        assert_eq!(
            progress.update("experimental/serverStatus", &status(false)),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!("load"), "begin")),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!("load"), "end")),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!(1), "begin")),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!("1"), "begin")),
            loading
        );
        assert_eq!(
            progress.update("experimental/serverStatus", &status(true)),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!(1), "end")),
            loading
        );
        assert_eq!(
            progress.update("$/progress", &event(json!("1"), "end")),
            Some(SemanticState::Ready)
        );
    }

    #[test]
    fn configuration_matches_initialization_and_preserves_request_ids() {
        let session = Session::new("/ws".into());
        let init = session.initialize_params().unwrap();
        let params = json!({"items":[{"section":"rust-analyzer.checkOnSave"},{"section":"rust-analyzer.cargo.buildScripts.enable"},{"section":"other"}]});
        let reply = server_reply(&json!("cfg"), "workspace/configuration", &params, &init);
        assert_eq!(reply["id"], "cfg");
        assert_eq!(reply["result"], json!([false, true, null]));
        session.check_message("Failed to spawn proc-macro-srv: ABI mismatch", false);
        assert_eq!(*session.state.borrow(), SemanticState::Degraded);
    }

    #[test]
    fn open_documents_tracks_synced_content_but_not_unsolicited_diagnostics() {
        let session = Session::new("/ws".into());
        let path = Path::new("/ws/generated.rs");
        let report = json!({"uri":"file:///ws/generated.rs", "diagnostics":[]});
        session.publish(report.clone());
        assert!(session.open_documents().is_empty());

        let source = " ".repeat(512 * 1024 + 1);
        let digest = crate::protocol::canonical_hash(&source);
        assert_eq!(session.update(path, digest.clone()), Some(1));
        let snapshot = session.open_documents();
        assert_eq!(session.update(path, digest.clone()), None);
        assert_eq!(session.update(path, "changed".into()), Some(2));
        assert_eq!(snapshot, [(path.to_owned(), digest)]);
        assert_eq!(
            session.open_documents(),
            [(path.to_owned(), "changed".into())]
        );

        assert!(session.close(path));
        session.publish(report);
        assert!(session.open_documents().is_empty());
        assert!(!session.close(path));
    }

    #[test]
    fn publishes_only_for_the_current_version_and_clears_on_edit() {
        let session = Session::new("/ws".into());
        let path = Path::new("/ws/a b.rs");
        let report = |version| json!({"uri":"file:///ws/a%20b.rs","version":version,"diagnostics":[{"code":1,"message":"error"}]});
        assert_eq!(session.update(path, "first".into()), Some(1));
        session.publish(report(1));
        let rx = session.published(path).unwrap();
        let items = rx.borrow().clone().unwrap();
        assert_eq!(items[0]["code"], 1);
        assert_eq!(session.update(path, "first".into()), None);
        assert!(rx.borrow().is_some());
        assert_eq!(session.update(path, "other".into()), Some(2));
        session.publish(report(1));
        assert!(rx.borrow().is_none());
    }
}
