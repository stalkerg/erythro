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
    let info = backend.symbol_info(id, root, file, 3, 12).await?;
    assert_eq!(info.definition.unwrap().col, 12);
    for items in [
        backend.references(id, root, file, 3, 12, 1).await?,
        backend.implementations(id, root, file, 3, 12, 1).await?,
    ] {
        assert_eq!((items[0].line, items[0].col), (4, 13));
        assert_eq!(items[0].preview.as_deref(), Some("/* 🦀 */ helper();"));
    }
    backend.expand_macro(id, root, file, 3, 12).await?;
    let diagnostics = backend.file_diagnostics(id, root, &[file.into()]).await?;
    let diagnostic = &diagnostics[0];
    assert!(diagnostic.provisional);
    assert_eq!(diagnostic.code.as_deref(), Some("1"));
    let span = diagnostic.span.as_ref().unwrap();
    assert_eq!((span.col_start, span.col_end), (12, 17));
    let related = &diagnostic.related_spans[0];
    assert_eq!((related.col_start, related.col_end), (13, 19));
    let rename = backend.rename(id, root, file, 3, 12, "new").await?;
    assert_eq!(rename.old_name.as_deref(), Some("entry"));
    assert_eq!(
        (rename.edits[0].col_start, rename.edits[0].col_end),
        (12, 17)
    );
    let effects = backend
        .inspect_effects(id, root, file, Some(3), Some(12), None)
        .await?;
    assert_eq!(effects.effects, [EffectTag::Stdio]);
    assert!(
        effects
            .completeness_flags
            .contains(&EffectCompleteness::ExactWithinWorkspace)
    );
    let incomplete = backend
        .inspect_effects(id, root, file, None, None, Some("entry"))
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
