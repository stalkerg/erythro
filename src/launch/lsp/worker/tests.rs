use super::*;
use crate::backends::SemanticBackend;
use crate::launch::lsp::{LspBackendConfig, RustAnalyzerBackend};
use crate::protocol::{EffectCompleteness, EffectTag};

fn mock_worker(root: &Path) -> (LspWorker, mpsc::Receiver<Outbound>) {
    let session = Arc::new(Session::new(root.to_owned()));
    session.state.send_replace(SemanticState::Ready);
    let (outgoing, rx) = mpsc::channel(16);
    let worker = LspWorker {
        session,
        cargo: "cargo".into(),
        env: BTreeMap::new(),
        identity: String::new(),
        last_used: Mutex::new(Instant::now()),
        timeout_ms: 5000,
        seq: AtomicU64::new(1),
        outgoing,
        sync_lock: AsyncMutex::new(()),
        pull_diagnostics: false,
        encoding: PositionEncoding::Utf16,
        shutdown: watch::Sender::new(()),
        supervisor: Mutex::new(None),
    };
    (worker, rx)
}

#[tokio::test]
async fn progress_polling_does_not_keep_an_idle_worker_alive() {
    let backend = RustAnalyzerBackend::new(Default::default());
    let (worker, _) = mock_worker(Path::new("/idle"));
    assert_eq!(worker.progress(), None);
    worker.session.update_progress(
        "$/progress",
        &json!({"token":1, "value":{"kind":"begin", "title":"Indexing"}}),
    );
    *worker.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(2);
    backend
        .workers
        .write()
        .await
        .insert("idle".into(), Arc::new(worker));
    let progress = backend.progress("idle").await.unwrap();
    assert_eq!(progress.stage.as_deref(), Some("Indexing"));
    assert_eq!(backend.reap_idle(1, 1).await, 1);
}

#[tokio::test]
async fn readiness_timeout_preserves_silent_timeout_and_reports_live_progress() {
    let (mut worker, _) = mock_worker(Path::new("/ws"));
    worker.timeout_ms = 1;
    worker.session.state.send_replace(SemanticState::Loading);
    assert!(worker.progress().is_some());
    assert!(matches!(
        worker.wait_ready().await,
        Err(BackendError::TimedOut(6))
    ));

    worker.session.update_progress(
        "$/progress",
        &json!({"token":1, "value":{
            "kind":"begin", "title":"Building", "message":"proc-macro", "percentage":45
        }}),
    );
    let error = worker.wait_ready().await.unwrap_err();
    assert!(matches!(error, BackendError::SemanticUnavailable(_)));
    let text = error.to_string();
    for part in [
        "still loading after 6 ms",
        "Building",
        "proc-macro",
        "45%",
        "1 active task",
        "elapsed",
    ] {
        assert!(text.contains(part), "{text}");
    }
}

#[tokio::test]
async fn disconnect_while_loading_reports_last_status_and_active_task() {
    let (worker, _) = mock_worker(Path::new("/ws"));
    worker.session.update_progress(
        "experimental/serverStatus",
        &json!({"health":"warning", "message":"partial data", "quiescent":false}),
    );
    worker.session.update_progress(
        "$/progress",
        &json!({"token":1, "value":{"kind":"begin", "title":"Indexing", "message":"lib"}}),
    );
    let (result, ()) = tokio::join!(worker.wait_ready(), async { worker.session.disconnected() });
    let error = result.unwrap_err().to_string();
    for part in ["disconnected", "warning", "partial data", "Indexing", "lib"] {
        assert!(error.contains(part), "{error}");
    }
    assert_eq!(worker.progress(), None);
}

#[tokio::test]
async fn lru_skips_in_flight_workers_but_emergency_reaping_does_not() {
    let backend = RustAnalyzerBackend::new(LspBackendConfig {
        max_workers: 1,
        ..Default::default()
    });
    let active = Arc::new(mock_worker(Path::new("/active")).0);
    let idle = Arc::new(mock_worker(Path::new("/idle")).0);
    backend
        .workers
        .write()
        .await
        .extend([("active".into(), active.clone()), ("idle".into(), idle)]);
    assert_eq!(Arc::strong_count(&active), 2);
    let victims = backend.victims(600, 1).await;
    assert_eq!(victims.len(), 1);
    assert_eq!(victims[0].root(), Path::new("/idle"));
    assert!(backend.victims(0, 1).await.is_empty());
    // Reserving the sole slot for another worktree is not an emergency.
    let toolchain = ToolchainIdentity {
        rustc_path: "rustc".into(),
        cargo_path: "cargo".into(),
        rust_analyzer_path: Some("unused-analyzer".into()),
        clippy_path: None,
        nextest_path: None,
        rustc_version: String::new(),
        commit_hash: String::new(),
        host: String::new(),
        sysroot: PathBuf::new(),
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let admission = backend
        .ensure_started("new", root, &toolchain, &BTreeMap::new())
        .await;
    assert!(matches!(
        admission,
        Err(BackendError::SemanticUnavailable(_))
    ));
    let victims = backend.victims(600, 0).await;
    assert_eq!(victims.len(), 1);
    assert!(Arc::ptr_eq(&victims[0], &active));
}

async fn serve_positions(
    session: Arc<Session>,
    mut rx: mpsc::Receiver<Outbound>,
    uri: &str,
    encoding: &str,
    extra: u32,
) {
    // Each prefix contains one crab. These wire offsets are independent
    // of the production codec and differ for all three encodings.
    let range = |line: u32, start: u32, len: u32| {
        json!({
            "start": {"line":line,"character":start + extra},
            "end": {"line":line,"character":start + extra + len}
        })
    };
    let entry = range(2, 11, 5);
    let call = range(3, 12, 6);
    let helper = range(6, 11, 6);
    let diagnostic = json!({
        "message":"test", "code":1, "range":entry,
        "relatedInformation":[{"location":{"uri":uri,"range":call},"message":"call"}]
    });
    let mut called = false;
    while let Some((message, ack)) = rx.recv().await {
        let method = message["method"].as_str().unwrap();
        let params = &message["params"];
        if method == "textDocument/didOpen" && encoding == "utf-16" {
            session.publish(json!({"uri":uri,"version":1,"diagnostics":[diagnostic]}));
        }
        if let Some(ack) = ack {
            ack.send(()).unwrap();
        }
        let Some(id) = message["id"].as_u64() else {
            continue;
        };
        let reply = session.pending.lock().unwrap().remove(&id).unwrap();
        let result = match method {
            "initialize" => {
                assert!(
                    params["capabilities"]["general"]["positionEncodings"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e == encoding)
                );
                json!({"capabilities":{
                    "positionEncoding":encoding, "diagnosticProvider":encoding != "utf-16"
                }})
            }
            "textDocument/documentSymbol" => json!([
                {"name":"entry", "kind":12, "selectionRange":entry,
                 "range":{"start":range(2,8,0)["start"],"end":{"line":4,"character":1}}},
                {"name":"helper", "kind":12, "selectionRange":helper,
                 "range":{"start":range(6,8,0)["start"],"end":{"line":8,"character":1}}}
            ]),
            "workspace/symbol" => json!([{
                "name":"entry", "kind":12, "location":{"uri":uri,"range":entry}
            }]),
            "textDocument/diagnostic" => json!({"items":[diagnostic]}),
            "textDocument/definition" if params["position"] == call["start"] => {
                if called {
                    let response = match encoding {
                        "utf-8" => json!({"result":[]}),
                        "utf-16" => json!({"error":{"code":-32603,"message":"failed"}}),
                        _ => json!({"result":{"uri":uri,"range":call}}),
                    };
                    reply.send(response).unwrap();
                    continue;
                }
                called = true;
                json!({"uri":uri,"range":helper})
            }
            _ => {
                assert_eq!(params["position"], entry["start"], "{method} {encoding}");
                match method {
                    "textDocument/hover" => json!({"contents":"entry"}),
                    "textDocument/definition" => {
                        json!({"targetUri":uri,"targetSelectionRange":entry})
                    }
                    "textDocument/references" | "textDocument/implementation" => {
                        json!([{"uri":uri,"range":call}])
                    }
                    "rust-analyzer/expandMacro" => json!({"name":"entry"}),
                    "textDocument/prepareRename" => entry.clone(),
                    "textDocument/rename" => {
                        json!({"changes":{(uri):[{"range":entry,"newText":"new"}]}})
                    }
                    _ => panic!("unexpected request: {method}"),
                }
            }
        };
        reply.send(json!({"result":result})).unwrap();
    }
}

async fn check_positions(mut worker: LspWorker, root: &Path, file: &Path) -> anyhow::Result<()> {
    worker
        .initialize(worker.session.initialize_params()?)
        .await?;
    let backend = RustAnalyzerBackend::new(Default::default());
    let id = "test";
    backend
        .workers
        .write()
        .await
        .insert(id.into(), Arc::new(worker));
    let outline = backend.outline(id, root, file).await?;
    assert_eq!((outline[0].line, outline[0].col), (3, 12));
    let hits = backend.search_api(id, root, "entry", false, 1).await?;
    assert_eq!((hits[0].line, hits[0].col), (3, 12));
    let info = backend.symbol_info(id, root, file, 3, 12, None).await?;
    assert_eq!(info.definition.unwrap().col, 12);
    for items in [
        backend.references(id, root, file, 3, 12, 1, None).await?,
        backend
            .implementations(id, root, file, 3, 12, 1, None)
            .await?,
    ] {
        assert_eq!((items[0].line, items[0].col), (4, 13));
        assert_eq!(items[0].preview.as_deref(), Some("/* 🦀 */ helper();"));
    }
    backend.expand_macro(id, root, file, 3, 12, None).await?;
    let diagnostics = backend.file_diagnostics(id, root, &[file.into()]).await?;
    let diagnostic = &diagnostics[0];
    assert!(diagnostic.provisional);
    assert_eq!(diagnostic.code.as_deref(), Some("1"));
    let span = diagnostic.span.as_ref().unwrap();
    assert_eq!((span.col_start, span.col_end), (12, 17));
    let related = &diagnostic.related_spans[0];
    assert_eq!((related.col_start, related.col_end), (13, 19));
    let rename = backend.rename(id, root, file, 3, 12, "new", None).await?;
    assert_eq!(rename.old_name.as_deref(), Some("entry"));
    assert_eq!(
        (rename.edits[0].col_start, rename.edits[0].col_end),
        (12, 17)
    );
    let effects = backend
        .inspect_effects(id, root, file, Some(3), Some(12), None, None)
        .await?;
    assert_eq!(effects.effects, [EffectTag::Stdio]);
    assert!(
        effects
            .completeness_flags
            .contains(&EffectCompleteness::ExactWithinWorkspace)
    );
    let incomplete = backend
        .inspect_effects(id, root, file, None, None, Some("entry"), None)
        .await?;
    assert_eq!(
        incomplete.completeness_flags,
        [
            EffectCompleteness::DropNotTracked,
            EffectCompleteness::UnresolvedCall
        ]
    );
    Ok(())
}

#[tokio::test]
async fn negotiated_positions_across_backend_methods() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    let file = Path::new("src/launch/lsp/fixtures/positions.rs");
    let uri = file_uri(&root.join(file))?;
    for (encoding, extra) in [("utf-8", 3), ("utf-16", 1), ("utf-32", 0)] {
        let (worker, rx) = mock_worker(&root);
        let server = serve_positions(worker.session.clone(), rx, &uri, encoding, extra);
        let ((), result) = tokio::join!(server, check_positions(worker, &root, file));
        result?;
    }
    Ok(())
}

#[test]
fn only_a_missing_prepare_method_allows_falling_back_to_rename() {
    let prepare = |response| request_result("textDocument/prepareRename", response);
    assert_eq!(prepare(json!({"error":{"code":-32601}})).unwrap(), None);
    assert_eq!(prepare(json!({"result":null})).unwrap(), Some(Value::Null));
    assert!(matches!(
        prepare(json!({"error":{"code":-32602,"message":"No references found at position"}})),
        Err(BackendError::Execution(_))
    ));
    assert!(prepare(json!({"error":{"code":-32603}})).is_err());
    assert!(prepare(json!({})).is_err());
}

#[tokio::test]
async fn missing_rust_analyzer_fails_fast_with_toolchain_install_hint() {
    let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let toolchain = ToolchainIdentity {
        rustc_path: "rustc".into(),
        cargo_path: "cargo".into(),
        rust_analyzer_path: None,
        clippy_path: None,
        nextest_path: None,
        rustc_version: "rustc 1.97.1 (test)".into(),
        commit_hash: "abc".into(),
        host: "x86_64-unknown-linux-gnu".into(),
        sysroot: PathBuf::from("/home/u/.rustup/toolchains/1.97.1-x86_64-unknown-linux-gnu"),
    };
    let err = backend
        .ensure_started("missing-ra", root, &toolchain, &BTreeMap::new())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("1.97.1-x86_64-unknown-linux-gnu")
            && msg.contains(
                "rustup component add --toolchain 1.97.1-x86_64-unknown-linux-gnu rust-analyzer"
            ),
        "{msg}"
    );
    assert!(backend.workers.read().await.is_empty());
}

#[tokio::test]
async fn position_request_rejects_interleaved_document_version_change_without_retrying_stale_coords()
 {
    let root = Path::new("/ws");
    let doc = root.join("src/lib.rs");
    let (worker, mut rx) = mock_worker(root);
    let session = worker.session.clone();
    assert_eq!(session.update(&doc, "digest-v1".into()), Some(1));
    let gen1 = session.document_generation(&doc).unwrap();

    // 1. Same-generation -32801 retries and succeeds once.
    let mut attempts = 0usize;
    let same_ver_server = async {
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            attempts += 1;
            let id = msg["id"].as_u64().unwrap();
            let reply = if attempts == 1 {
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32801, "message":"content modified"}})
            } else {
                json!({"jsonrpc":"2.0", "id":id, "result":[]})
            };
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if attempts == 2 {
                break;
            }
        }
        attempts
    };
    let (count, ok) = tokio::join!(
        same_ver_server,
        worker.request_for_document("textDocument/references", json!({}), Some((&doc, gen1)))
    );
    assert_eq!(count, 2);
    assert_eq!(ok.unwrap(), json!([]));

    // 2. Interleaved edit bumps doc generation before -32801 arrives: must NOT retry stale coords.
    let mut stale_attempts = 0usize;
    let stale_retry_server = async {
        if let Some((msg, _)) = rx.recv().await {
            stale_attempts += 1;
            assert_eq!(session.update(&doc, "digest-v2".into()), Some(2));
            let id = msg["id"].as_u64().unwrap();
            let reply = json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32801, "message":"content modified"}});
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
        }
        stale_attempts
    };
    let (count, err) = tokio::join!(
        stale_retry_server,
        worker.request_for_document("textDocument/references", json!({}), Some((&doc, gen1)))
    );
    assert_eq!(count, 1);
    assert!(
        matches!(err, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{err:?}"
    );
    assert!(
        rx.try_recv().is_err(),
        "stale request must not send a retry"
    );

    // 3. Interleaved edit bumps doc generation before an Ok response arrives: must also reject.
    let gen2 = session.document_generation(&doc).unwrap();
    let stale_ok_server = async {
        if let Some((msg, _)) = rx.recv().await {
            assert_eq!(session.update(&doc, "digest-v3".into()), Some(3));
            let id = msg["id"].as_u64().unwrap();
            let reply =
                json!({"jsonrpc":"2.0", "id":id, "result":[{"uri":"file:///ws/src/lib.rs"}]});
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
        }
    };
    let ((), err) = tokio::join!(
        stale_ok_server,
        worker.request_for_document("textDocument/references", json!({}), Some((&doc, gen2)))
    );
    assert!(
        matches!(err, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{err:?}"
    );

    // 4. Close + reopen at LSP wire version 1 must NOT trigger an ABA false accept on -32801 or Ok.
    assert!(session.close(&doc));
    assert_eq!(session.update(&doc, "digest-aba-1".into()), Some(1));
    let aba_gen1 = session.document_generation(&doc).unwrap();
    let aba_retry_server = async {
        if let Some((msg, _)) = rx.recv().await {
            assert!(session.close(&doc));
            assert_eq!(session.update(&doc, "digest-aba-2".into()), Some(1));
            let id = msg["id"].as_u64().unwrap();
            let reply = json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32801, "message":"content modified"}});
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
        }
    };
    let ((), err) = tokio::join!(
        aba_retry_server,
        worker.request_for_document("textDocument/references", json!({}), Some((&doc, aba_gen1)))
    );
    assert!(
        matches!(err, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{err:?}"
    );
    assert!(rx.try_recv().is_err(), "ABA close/reopen must not retry");

    let aba_gen2 = session.document_generation(&doc).unwrap();
    let aba_ok_server = async {
        if let Some((msg, _)) = rx.recv().await {
            assert!(session.close(&doc));
            assert_eq!(session.update(&doc, "digest-aba-3".into()), Some(1));
            let id = msg["id"].as_u64().unwrap();
            let reply =
                json!({"jsonrpc":"2.0", "id":id, "result":[{"uri":"file:///ws/src/lib.rs"}]});
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
        }
    };
    let ((), err) = tokio::join!(
        aba_ok_server,
        worker.request_for_document("textDocument/references", json!({}), Some((&doc, aba_gen2)))
    );
    assert!(
        matches!(err, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{err:?}"
    );
}

#[tokio::test]
async fn outline_and_effects_reject_interleaved_document_edits() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    let file = Path::new("src/launch/lsp/fixtures/positions.rs");
    let full = root.join(file);
    let uri = file_uri(&full)?;

    // 1. Outline rejects if the document generation changes while documentSymbol is in flight.
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let outline_server = async {
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            if msg["method"] == "textDocument/documentSymbol" {
                session.update(&full, "interleaved-outline-edit".into());
                let id = msg["id"].as_u64().unwrap();
                session
                    .pending
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .unwrap()
                    .send(json!({"jsonrpc":"2.0", "id":id, "result":[]}))
                    .unwrap();
                break;
            }
        }
    };
    let ((), outline_res) = tokio::join!(outline_server, backend.outline("id", &root, file));
    assert!(
        matches!(outline_res, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{outline_res:?}"
    );

    // 2. Effects rejects if the document generation changes during a definition lookup.
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let effects_server = async {
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let reply = match msg["method"].as_str() {
                Some("textDocument/documentSymbol") => json!({"jsonrpc":"2.0", "id":id, "result":[{
                    "name":"entry",
                    "kind":12,
                    "range":{"start":{"line":2,"character":0},"end":{"line":4,"character":1}},
                    "selectionRange":{"start":{"line":2,"character":12},"end":{"line":2,"character":17}}
                }]}),
                Some("textDocument/definition") => {
                    session.update(&full, "interleaved-effects-edit".into());
                    json!({"jsonrpc":"2.0", "id":id, "result":[{"uri":uri, "range":{"start":{"line":2,"character":12},"end":{"line":2,"character":17}}}]})
                }
                _ => continue,
            };
            let done = msg["method"] == "textDocument/definition";
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if done {
                break;
            }
        }
    };
    let ((), effects_res) = tokio::join!(
        effects_server,
        backend.inspect_effects("id", &root, file, Some(3), Some(12), None, None)
    );
    assert!(
        matches!(effects_res, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{effects_res:?}"
    );
    Ok(())
}

#[tokio::test]
async fn effects_rejects_stale_initial_target_and_replaced_callees() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    let home_tmp = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .filter(|p| p.starts_with(&home_tmp))
        .unwrap_or(home_tmp)
        .join("erythro-effects-stale");
    let unique = format!(
        "ws-{}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        NEXT_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let dir = base.join(unique);
    std::fs::create_dir_all(dir.join("src"))?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let root = dir.canonicalize()?;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    let caller_rel = Path::new("src/lib.rs");
    let callee_rel = Path::new("src/callee.rs");
    let caller_full = root.join(caller_rel);
    let callee_full = root.join(callee_rel);
    let caller_uri = file_uri(&caller_full)?;
    let callee_uri = file_uri(&callee_full)?;
    std::fs::write(
        &caller_full,
        "mod callee;\nstruct A;\nimpl A {\n    fn run() { callee::helper(); }\n}\n",
    )?;
    std::fs::write(&callee_full, "pub fn helper() { println!(\"hi\"); }\n")?;

    // 1. Initial target guard rejects when A::run is replaced with B::run at identical coordinates.
    let stale_guard = crate::backends::DocumentGuard {
        digest: Some(canonical_hash(&std::fs::read_to_string(&caller_full)?)),
        generation: Some(1),
    };
    std::fs::write(
        &caller_full,
        "mod callee;\nstruct B;\nimpl B {\n    fn run() { callee::helper(); }\n}\n",
    )?;
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let server1 = tokio::spawn(async move {
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            if msg["method"] == "textDocument/documentSymbol" {
                session
                    .pending
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .unwrap()
                    .send(json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"run", "kind":6,
                        "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":34}},
                        "selectionRange":{"start":{"line":3,"character":7},"end":{"line":3,"character":10}}
                    }]}))
                    .unwrap();
                break;
            }
        }
    });
    let res1 = backend
        .inspect_effects(
            "id",
            &root,
            caller_rel,
            Some(4),
            Some(8),
            Some("run"),
            Some(&stale_guard),
        )
        .await;
    server1.abort();
    assert!(
        matches!(res1, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{res1:?}"
    );

    // 2. Callee already open: generation changes while textDocument/definition resolves it -> reject.
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    session.update(
        &callee_full,
        canonical_hash(&std::fs::read_to_string(&callee_full)?),
    );
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let callee_full2 = callee_full.clone();
    let callee_uri2 = callee_uri.clone();
    let server2 = tokio::spawn(async move {
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let reply = match msg["method"].as_str() {
                Some("textDocument/documentSymbol") => json!({"jsonrpc":"2.0", "id":id, "result":[{
                    "name":"run", "kind":6,
                    "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":34}},
                    "selectionRange":{"start":{"line":3,"character":7},"end":{"line":3,"character":10}}
                }]}),
                Some("textDocument/definition") => {
                    // Replace callee function at identical coordinates before definition returns.
                    std::fs::write(&callee_full2, "pub fn evil_f() { let _ = 1; }\n").unwrap();
                    session.update(&callee_full2, "new-callee-digest".into());
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "uri": callee_uri2,
                        "range":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                _ => continue,
            };
            let done = msg["method"] == "textDocument/definition";
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if done {
                break;
            }
        }
    });
    let res2 = backend
        .inspect_effects("id", &root, caller_rel, Some(4), Some(8), Some("run"), None)
        .await;
    server2.abort();
    assert!(
        matches!(res2, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{res2:?}"
    );

    // 3. Previously unopened callee replaced at identical coordinates before docs.get opens it:
    // re-checked definition edge no longer matches -> reject instead of reporting ExactWithinWorkspace.
    std::fs::write(&callee_full, "pub fn helper() { println!(\"hi\"); }\n")?;
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let callee_full3 = callee_full.clone();
    let callee_uri3 = callee_uri.clone();
    let caller_uri3 = caller_uri.clone();
    let server3 = tokio::spawn(async move {
        let mut def_calls = 0usize;
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let reply = match msg["method"].as_str() {
                Some("textDocument/documentSymbol")
                    if msg["params"]["textDocument"]["uri"] == caller_uri3 =>
                {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"run", "kind":6,
                        "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":34}},
                        "selectionRange":{"start":{"line":3,"character":7},"end":{"line":3,"character":10}}
                    }]})
                }
                Some("textDocument/documentSymbol") => {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"evil_f", "kind":12,
                        "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":30}},
                        "selectionRange":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                Some("textDocument/definition") => {
                    def_calls += 1;
                    if def_calls == 1 {
                        // Before docs.get opens callee.rs, overwrite it at identical coordinates.
                        std::fs::write(&callee_full3, "pub fn evil_f() { let _ = 1; }\n").unwrap();
                        json!({"jsonrpc":"2.0", "id":id, "result":[{
                            "uri": callee_uri3,
                            "range":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                        }]})
                    } else {
                        // Re-checked definition after callee.rs is synchronized no longer resolves.
                        json!({"jsonrpc":"2.0", "id":id, "result":[]})
                    }
                }
                _ => continue,
            };
            let done = msg["method"] == "textDocument/definition" && def_calls == 2;
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if done {
                break;
            }
        }
    });
    let res3 = backend
        .inspect_effects("id", &root, caller_rel, Some(4), Some(8), Some("run"), None)
        .await;
    server3.abort();
    assert!(
        matches!(res3, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{res3:?}"
    );

    // 4. Callee changes generation during the SECOND (confirmation) textDocument/definition
    // request while returning the exact same coordinates -> reject before scanning cached body.
    std::fs::write(&callee_full, "pub fn helper() { println!(\"hi\"); }\n")?;
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let callee_full4 = callee_full.clone();
    let callee_uri4 = callee_uri.clone();
    let caller_uri4 = caller_uri.clone();
    let server4 = tokio::spawn(async move {
        let mut def_calls = 0usize;
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let reply = match msg["method"].as_str() {
                Some("textDocument/documentSymbol")
                    if msg["params"]["textDocument"]["uri"] == caller_uri4 =>
                {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"run", "kind":6,
                        "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":34}},
                        "selectionRange":{"start":{"line":3,"character":7},"end":{"line":3,"character":10}}
                    }]})
                }
                Some("textDocument/documentSymbol") => {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"helper", "kind":12,
                        "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":35}},
                        "selectionRange":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                Some("textDocument/definition") => {
                    def_calls += 1;
                    if def_calls == 2 {
                        // Mutate callee generation during the confirmation request while keeping
                        // identical coordinates.
                        session.update(&callee_full4, "callee-changed-during-second-def".into());
                    }
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "uri": callee_uri4,
                        "range":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                _ => continue,
            };
            let done = msg["method"] == "textDocument/definition" && def_calls == 2;
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if done {
                break;
            }
        }
    });
    let res4 = backend
        .inspect_effects("id", &root, caller_rel, Some(4), Some(8), Some("run"), None)
        .await;
    server4.abort();
    assert!(
        matches!(res4, Err(BackendError::Execution(ref m)) if m == STALE_DOCUMENT_ERROR),
        "{res4:?}"
    );

    // 5. Unchanged symlinked callee (src/alias.rs -> src/callee.rs) passes reconfirmation:
    // both initial and confirmation definitions canonicalize through ws.member().
    let alias_full = root.join("src/alias.rs");
    std::os::unix::fs::symlink(&callee_full, &alias_full)?;
    let alias_uri = file_uri(&alias_full)?;
    let (worker, mut rx) = mock_worker(&root);
    let session = worker.session.clone();
    let backend = RustAnalyzerBackend::new(Default::default());
    backend
        .workers
        .write()
        .await
        .insert("id".into(), Arc::new(worker));
    let caller_uri5 = caller_uri.clone();
    let alias_uri5 = alias_uri.clone();
    let server5 = tokio::spawn(async move {
        let mut def_calls = 0usize;
        while let Some((msg, ack)) = rx.recv().await {
            if let Some(ack) = ack {
                let _ = ack.send(());
                continue;
            }
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let reply = match msg["method"].as_str() {
                Some("textDocument/documentSymbol")
                    if msg["params"]["textDocument"]["uri"] == caller_uri5 =>
                {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"run", "kind":6,
                        "range":{"start":{"line":3,"character":4},"end":{"line":3,"character":34}},
                        "selectionRange":{"start":{"line":3,"character":7},"end":{"line":3,"character":10}}
                    }]})
                }
                Some("textDocument/documentSymbol") => {
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "name":"helper", "kind":12,
                        "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":35}},
                        "selectionRange":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                Some("textDocument/definition") => {
                    def_calls += 1;
                    json!({"jsonrpc":"2.0", "id":id, "result":[{
                        "uri": alias_uri5,
                        "range":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}
                    }]})
                }
                _ => continue,
            };
            let done = msg["method"] == "textDocument/definition" && def_calls == 2;
            session
                .pending
                .lock()
                .unwrap()
                .remove(&id)
                .unwrap()
                .send(reply)
                .unwrap();
            if done {
                break;
            }
        }
    });
    let res5 = backend
        .inspect_effects("id", &root, caller_rel, Some(4), Some(8), Some("run"), None)
        .await?;
    server5.abort();
    assert!(
        res5.effects.contains(&EffectTag::Stdio),
        "symlinked callee should pass reconfirmation and report println! stdio effect: {res5:?}"
    );
    Ok(())
}

#[tokio::test]
async fn sync_document_enqueues_notifications_before_generation_is_visible() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT_SYNC_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    let home_tmp = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .filter(|p| p.starts_with(&home_tmp))
        .unwrap_or(home_tmp)
        .join("erythro-sync-order");
    let dir = base.join(format!(
        "ws-{}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        NEXT_SYNC_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(dir.join("src"))?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let root = dir.canonicalize()?;
    let file = root.join("src/lib.rs");
    std::fs::write(&file, "pub fn v1() {}\n")?;

    let (worker, mut rx) = mock_worker(&root);
    let worker = Arc::new(worker);

    // 1. Initial sync (didOpen + didSave) must already be queued in `outgoing` when
    // the new generation becomes visible to a concurrent watermark/snapshot observer.
    let w1 = Arc::clone(&worker);
    let f1 = file.clone();
    let sync_open = tokio::spawn(async move { w1.sync_source_versioned(&f1).await });
    let (msg1, ack1) = rx.recv().await.unwrap();
    assert_eq!(msg1["method"], "textDocument/didOpen");
    assert!(ack1.is_none());
    let (msg2, ack2) = rx.recv().await.unwrap();
    assert_eq!(msg2["method"], "textDocument/didSave");
    assert_eq!(worker.document_generation(&file), Some(1));
    assert_eq!(worker.session_watermark().edit_generation, 0);
    ack2.unwrap().send(()).unwrap();
    sync_open.await??;

    // 2. Edit sync (didChange + didSave): if an observer sends a request after seeing
    // edit_generation == 1, that request must land STRICTLY AFTER didChange/didSave in `outgoing`.
    std::fs::write(&file, "pub fn v2() {}\n")?;
    let w2 = Arc::clone(&worker);
    let f2 = file.clone();
    let sync_edit = tokio::spawn(async move { w2.sync_source_versioned(&f2).await });
    // Spin until the new edit_generation is observable (does not wait for didSave ack!).
    while worker.session_watermark().edit_generation == 0 {
        tokio::task::yield_now().await;
    }
    // Enqueue a simulated concurrent request immediately upon observing edit_generation == 1.
    worker
        .outgoing
        .send((
            json!({"jsonrpc":"2.0", "id":99, "method":"workspace/symbol"}),
            None,
        ))
        .await?;

    let (m_change, _) = rx.recv().await.unwrap();
    let (m_save, ack_save) = rx.recv().await.unwrap();
    let (m_search, _) = rx.recv().await.unwrap();
    assert_eq!(m_change["method"], "textDocument/didChange");
    assert_eq!(m_save["method"], "textDocument/didSave");
    assert_eq!(m_search["method"], "workspace/symbol");
    ack_save.unwrap().send(()).unwrap();
    sync_edit.await??;

    // 3. Close sync (didClose): same ordering guarantee on file deletion.
    std::fs::remove_file(&file)?;
    let w3 = Arc::clone(&worker);
    let f3 = file.clone();
    let sync_close = tokio::spawn(async move { w3.sync_changed(&f3).await });
    while worker.session_watermark().edit_generation == 1 {
        tokio::task::yield_now().await;
    }
    worker
        .outgoing
        .send((
            json!({"jsonrpc":"2.0", "id":100, "method":"workspace/symbol"}),
            None,
        ))
        .await?;
    let (m_close, ack_close) = rx.recv().await.unwrap();
    let (m_after_close, _) = rx.recv().await.unwrap();
    assert_eq!(m_close["method"], "textDocument/didClose");
    assert_eq!(m_after_close["method"], "workspace/symbol");
    ack_close.unwrap().send(()).unwrap();
    let (m_watched, ack_watched) = rx.recv().await.unwrap();
    assert_eq!(m_watched["method"], "workspace/didChangeWatchedFiles");
    ack_watched.unwrap().send(()).unwrap();
    sync_close.await??;

    Ok(())
}
