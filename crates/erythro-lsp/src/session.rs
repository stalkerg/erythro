//! State shared by the request side and the single stdout reader.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use erythro_protocol::{Diagnostic, SemanticState};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};

use crate::framing::read_frame;
use crate::mapping;
use crate::uri::{file_path, file_uri};

/// The optional acknowledgement is for notifications that must reach stdin before returning.
pub type Outbound = (Value, Option<oneshot::Sender<()>>);

#[derive(Default)]
struct Document {
    version: i32,
    // A diagnostics push can create an entry without a corresponding didOpen.
    synced_digest: Option<String>,
    published: watch::Sender<Option<Vec<Diagnostic>>>,
}

pub struct Session {
    pub root: PathBuf,
    pub state: watch::Sender<SemanticState>,
    pub pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    documents: Mutex<HashMap<PathBuf, Document>>,
}

impl Session {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            state: watch::Sender::new(SemanticState::Loading),
            pending: Mutex::default(),
            documents: Mutex::default(),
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
                "general": {"positionEncodings": ["utf-32", "utf-16"]},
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

    pub fn update(&self, path: &Path, digest: String) -> Option<i32> {
        let mut docs = self.documents.lock().unwrap();
        let doc = docs.entry(path.into()).or_default();
        // A navigation request following sync_files is not another edit.
        // Compare content, not timestamps, and keep current push diagnostics.
        if doc.synced_digest.as_ref() == Some(&digest) {
            return None;
        }
        doc.synced_digest = Some(digest);
        doc.version += 1;
        doc.published.send_replace(None);
        Some(doc.version)
    }

    pub fn close(&self, path: &Path) -> bool {
        self.documents
            .lock()
            .unwrap()
            .remove(path)
            .is_some_and(|doc| doc.synced_digest.is_some())
    }

    pub fn published(&self, path: &Path) -> Option<watch::Receiver<Option<Vec<Diagnostic>>>> {
        self.documents
            .lock()
            .unwrap()
            .get(path)
            .map(|doc| doc.published.subscribe())
    }

    fn publish(&self, params: &Value) {
        let Some(path) = params["uri"].as_str().and_then(file_path) else {
            return;
        };
        let Some(items) = params["diagnostics"].as_array() else {
            return;
        };
        let diagnostics = mapping::diagnostics(&self.root, &path, items);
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

    pub fn disconnected(&self) {
        self.state.send_replace(SemanticState::Stopped);
        self.pending.lock().unwrap().clear();
        self.documents.lock().unwrap().clear();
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

    pub async fn drain_stderr(&self, stderr: ChildStderr) {
        let mut lines = BufReader::new(stderr);
        let mut line = Vec::new();
        // An arbitrarily long build-script error must not grow the buffer without bound.
        while let Ok(1..) = (&mut lines)
            .take(64 * 1024)
            .read_until(b'\n', &mut line)
            .await
        {
            self.check_message(&String::from_utf8_lossy(&line), false);
            line.clear();
        }
        // Closing stderr alone is not a server failure.
        std::future::pending().await
    }

    pub async fn read_loop(
        &self,
        stdout: ChildStdout,
        outgoing: &mpsc::Sender<Outbound>,
        init: &Value,
    ) -> io::Result<()> {
        let mut reader = BufReader::new(stdout);
        let mut progress = Progress::default();
        loop {
            let msg = read_frame(&mut reader).await?;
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
                    if let Some(message) = params["message"]
                        .as_str()
                        .or_else(|| params["value"]["message"].as_str())
                    {
                        self.check_message(
                            message,
                            matches!(params["health"].as_str(), Some("warning" | "error")),
                        );
                    }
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
                "window/logMessage" | "window/showMessage" => {
                    if let Some(message) = params["message"].as_str() {
                        self.check_message(message, params["type"] == 1);
                    }
                }
                "textDocument/publishDiagnostics" => self.publish(params),
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Progress {
    active: HashSet<Value>,
    quiescent: Option<bool>,
}

impl Progress {
    fn update(&mut self, method: &str, params: &Value) -> Option<SemanticState> {
        if method == "experimental/serverStatus" {
            self.quiescent = params["quiescent"].as_bool();
            if params["health"] == "error" {
                return Some(SemanticState::Degraded);
            }
        } else {
            let token = params.get("token")?;
            match params["value"]["kind"].as_str()? {
                "begin" => {
                    self.active.insert(token.clone());
                }
                "end" if self.active.remove(token) => {}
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
        session.publish(&report);
        assert!(session.open_documents().is_empty());

        let source = " ".repeat(512 * 1024 + 1);
        let digest = erythro_protocol::canonical_hash(&source);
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
        session.publish(&report);
        assert!(session.open_documents().is_empty());
        assert!(!session.close(path));
    }

    #[test]
    fn publishes_only_for_the_current_version_and_clears_on_edit() {
        let session = Session::new("/ws".into());
        let path = Path::new("/ws/a b.rs");
        let report = |version| json!({"uri":"file:///ws/a%20b.rs","version":version,"diagnostics":[{"code":1,"message":"error"}]});
        assert_eq!(session.update(path, "first".into()), Some(1));
        session.publish(&report(1));
        let rx = session.published(path).unwrap();
        let items = rx.borrow().clone().unwrap();
        assert!(items[0].provisional);
        assert_eq!(items[0].file.as_deref(), Some("a b.rs"));
        assert_eq!(items[0].code.as_deref(), Some("1"));
        assert_eq!(session.update(path, "first".into()), None);
        assert!(rx.borrow().is_some());
        assert_eq!(session.update(path, "other".into()), Some(2));
        session.publish(&report(1));
        assert!(rx.borrow().is_none());
    }
}
