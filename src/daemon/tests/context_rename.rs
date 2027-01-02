use super::*;

fn rename_params() -> Value {
    json!({"file":"src/lib.rs", "line":1, "col":4, "new_name":"renamed", "apply":true})
}

fn rename_edit(file: &str, start: (u32, u32), end: (u32, u32)) -> TextEditItem {
    TextEditItem {
        file: file.into(),
        line_start: start.0,
        col_start: start.1,
        line_end: end.0,
        col_end: end.1,
        new_text: "renamed".into(),
    }
}

fn symbol_item(kind: &str, name: &str, file: &str, line: u32, col: u32) -> SymbolItem {
    let (container, name) = name
        .rsplit_once("::")
        .map_or((None, name), |(parent, leaf)| {
            (Some(parent.to_owned()), leaf)
        });
    SymbolItem {
        name: name.into(),
        kind: kind.into(),
        file: file.into(),
        line,
        col,
        container,
        detail: None,
    }
}

#[tokio::test]
async fn unattributed_edits_require_a_successful_open_document_refresh() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = fixture.mock.as_ref();
    // No watcher: the scan is guaranteed to see the edit before any path hints.
    let tree = crate::daemon::workspace::Workspace::new(c.root.clone(), fixture.docs.clone());
    let toolchain = mock_toolchain();
    let ctx = ClientContext::default();
    let sync = || tree.sync_semantic(mock, &toolchain, &ctx);
    tree.scan(mock, &[]).await.unwrap();
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 0);

    c.edit("unattributed");
    tree.scan(mock, &[]).await.unwrap();
    // A later scan of the same bytes must not forget the pending refresh.
    tree.scan(mock, &[]).await.unwrap();
    mock.refresh_fails.store(true, SeqCst);
    assert!(sync().await.is_err());
    assert_eq!(mock.refreshes.load(SeqCst), 1);
    mock.refresh_fails.store(false, SeqCst);
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 2);
    sync().await.unwrap();
    assert_eq!(mock.refreshes.load(SeqCst), 2);

    c.edit("attributed");
    let touched = [PathBuf::from("src/lib.rs")];
    tree.scan_touched(mock, &touched).await.unwrap();
    assert_eq!(sync().await.unwrap(), touched);
    assert_eq!(mock.refreshes.load(SeqCst), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn outline_accepts_file_or_path_but_not_both_in_single_and_batch_queries() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let file = "src/lib.rs";
    for key in ["file", "path"] {
        let single = c.call("context.outline", json!({key: file})).await;
        let batch = c
            .call(
                "context.batch",
                json!({"queries": [{"kind": "outline", key: file}]}),
            )
            .await;
        let entry = &batch["results"][0];
        assert_eq!(entry["ok"], true);
        assert_eq!(entry["target"], file);
        assert_eq!(entry["result"], single);
    }
    for (method, params) in [
        ("context.outline", json!({"file": file, "path": file})),
        (
            "context.batch",
            json!({"queries": [{"kind": "outline", "file": file, "path": file}]}),
        ),
    ] {
        let err = c.rpc(method, params).await.error.unwrap();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("duplicate field `file`"), "{err:?}");
    }
    assert_eq!(
        fixture.mock.take_semantic_calls(),
        vec![json!(["outline", file]); 4]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_shares_one_barrier_and_matches_single_queries_in_order() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let alias = "src/link.rs";
    let other = "src/other.rs";
    c.edit("fn old() {}");
    symlink("lib.rs", c.root.join(alias)).unwrap();
    fs::write(c.root.join(other), "fn run() {}").unwrap();
    let old = symbol_item("function", "old", file, 1, 4);
    mock.outline_items.lock().unwrap().push(old.clone());
    mock.search_results
        .lock()
        .unwrap()
        .insert("old".into(), vec![old]);
    c.trust().await;
    let queries = json!([
        {"kind":"outline", "path":alias},
        {"kind":"search_api", "query":"old", "limit":3},
        {"kind":"symbol", "file":file, "symbol":"old"},
        {"kind":"references", "file":alias, "line":1, "symbol":"old", "limit":2},
        {"kind":"implementations", "file":other, "line":1, "col":4},
        {"kind":"expand_macro", "file":file, "line":1, "col":4},
        {"kind":"effects", "file":alias}
    ]);
    let batch: ContextBatchResponse =
        serde_json::from_value(c.call("context.batch", json!({"queries":queries})).await).unwrap();
    assert_eq!(batch.revision_id, 1);
    assert_eq!(batch.results.len(), 7);
    assert_eq!(mock.tools.load(SeqCst), 1);
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    let paths = [vec![PathBuf::from(file), PathBuf::from(other)]];
    assert_eq!(*mock.scans.lock().unwrap(), paths);
    assert_eq!(*mock.sync.lock().unwrap(), paths);
    let calls = mock.take_semantic_calls();
    let expected = [
        json!(["outline", file]),
        json!(["search", "old", true, 3]),
        json!(["outline", file]),
        json!(["symbol", file, 1, 4]),
        json!(["references", file, 1, 4, 3]),
        json!(["implementations", other, 1, 4, 51]),
        json!(["expand_macro", file, 1, 4]),
        json!(["effects", file, null, null, null]),
    ];
    let mut actual_sorted: Vec<_> = calls.iter().map(Value::to_string).collect();
    let mut expected_sorted: Vec<_> = expected.iter().map(Value::to_string).collect();
    actual_sorted.sort();
    expected_sorted.sort();
    assert_eq!(actual_sorted, expected_sorted);
    // Slot 2 resolves `symbol` via `outline` before calling `symbol_info`.
    let first_outline = calls
        .iter()
        .position(|call| call == &json!(["outline", file]))
        .unwrap();
    let symbol_call = calls
        .iter()
        .position(|call| call == &json!(["symbol", file, 1, 4]))
        .unwrap();
    assert!(first_outline < symbol_call);

    let targets = [
        alias,
        "old",
        "old",
        "old",
        "src/other.rs:1:4",
        "src/lib.rs:1:4",
        alias,
    ];
    let queries: Vec<ContextBatchQuery> = serde_json::from_value(queries).unwrap();
    for ((entry, query), target) in batch.results.iter().zip(queries).zip(targets) {
        assert_eq!(entry.kind, query.kind_name());
        assert_eq!(entry.target.as_deref(), Some(target));
        assert!(
            entry.ok && entry.error.is_none() && entry.candidates.is_empty(),
            "{entry:?}"
        );
        let result = entry.result.as_ref().unwrap();
        assert_eq!(result["revision_id"], batch.revision_id);
        let mut params = json!(query);
        params.as_object_mut().unwrap().remove("kind");
        assert_eq!(result, &c.call(query.method_name(), params).await);
    }
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_isolates_invalid_paths_addresses_and_symbol_errors() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let candidates = vec![
        symbol_item("method", "A::run", file, 1, 4),
        symbol_item("method", "B::run", file, 2, 4),
    ];
    mock.search_results
        .lock()
        .unwrap()
        .insert("run".into(), candidates.clone());
    c.trust().await;
    let response = c
        .call(
            "context.batch",
            json!({"queries":[
                {"kind":"outline", "path":file},
                {"kind":"symbol", "symbol":"missing"},
                {"kind":"references", "symbol":"run"},
                {"kind":"outline", "path":"../escape.rs"},
                {"kind":"effects", "file":"../escape.rs"},
                {"kind":"implementations", "file":"Cargo.toml", "line":0, "col":1},
                {"kind":"expand_macro", "file":"Cargo.toml", "line":1, "col":0},
                {"kind":"symbol", "symbol":" "},
                {"kind":"symbol", "file":file, "line":1, "col":1}
            ]}),
        )
        .await;
    let entries = response["results"].as_array().unwrap();
    assert_eq!(entries.len(), 9);
    for entry in [&entries[0], &entries[8]] {
        assert_eq!(entry["ok"], true);
        assert_eq!(entry["result"]["revision_id"], response["revision_id"]);
        assert!(entry.get("error").is_none());
    }
    for (entry, message) in entries[1..8].iter().zip([
        "symbol 'missing' not found",
        "ambiguous symbol 'run'",
        "traversal",
        "traversal",
        "1-based",
        "1-based",
        "symbol must not be empty",
    ]) {
        assert_eq!(entry["ok"], false);
        assert!(entry.get("result").is_none());
        assert!(
            entry["error"].as_str().unwrap().contains(message),
            "{entry}"
        );
    }
    assert_eq!(entries[2]["candidates"], json!(candidates));
    assert_eq!(entries[3]["target"], "../escape.rs");
    assert_eq!(*mock.scans.lock().unwrap(), [vec![PathBuf::from(file)]]);
    assert_eq!(*mock.sync.lock().unwrap(), [vec![PathBuf::from(file)]]);
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_enforces_size_before_trust_and_requires_a_trusted_workspace() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let params =
        |count| json!({"queries":vec![json!({"kind":"outline", "path":"src/lib.rs"}); count]});
    for count in [0, MAX_CONTEXT_BATCH + 1] {
        let err = c.rpc("context.batch", params(count)).await.error.unwrap();
        assert!(err.message.contains("1..=16"), "{err:?}");
    }
    let err = c.rpc("context.batch", params(1)).await.error.unwrap();
    assert_eq!(err.code, -32002);
    assert!(mock.scans.lock().unwrap().is_empty());
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);

    c.trust().await;
    let response = c.call("context.batch", params(MAX_CONTEXT_BATCH)).await;
    assert_eq!(
        response["results"].as_array().unwrap().len(),
        MAX_CONTEXT_BATCH
    );
    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_reports_a_shared_scan_failure_as_an_rpc_error() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    // The mock snapshot reads this file even for workspace-wide queries.
    fs::remove_file(c.root.join("src/lib.rs")).unwrap();
    c.trust().await;
    let response = c
        .rpc(
            "context.batch",
            json!({"queries":[
                {"kind":"outline", "path":"../escape.rs"},
                {"kind":"search_api", "query":"run"}
            ]}),
        )
        .await;
    assert!(response.result.is_none());
    assert_eq!(response.error.unwrap().code, -32000);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 1);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.take_semantic_calls().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn semantic_queries_route_all_four_address_modes_and_only_apply_on_request() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let old = symbol_item("function", "old", file, 1, 4);
    mock.outline_items.lock().unwrap().push(old.clone());
    mock.search_results.lock().unwrap().insert(
        "old".into(),
        vec![
            old.clone(),
            old,
            symbol_item("function", "old", "/external/lib.rs", 2, 4),
        ],
    );
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    for (mut params, effects_call) in [
        (
            json!({"file":file, "line":1, "col":4}),
            json!(["effects", file, 1, 4, null]),
        ),
        (
            json!({"file":file, "line":1, "symbol":"old"}),
            json!(["effects", file, 1, null, "old"]),
        ),
        (
            json!({"file":file, "symbol":"old"}),
            json!(["effects", file, null, null, "old"]),
        ),
        (
            json!({"symbol":"old"}),
            json!(["effects", file, 1, 4, "old"]),
        ),
    ] {
        c.edit("fn old() {}  \n");
        let resolved = params
            .get("symbol")
            .map(|_| json!({"file":file, "line":1, "col":4, "preview":"fn old() {}"}));
        params["limit"] = json!(7);
        for (method, call) in [
            ("context.symbol", json!(["symbol", file, 1, 4])),
            ("context.references", json!(["references", file, 1, 4, 8])),
            (
                "context.implementations",
                json!(["implementations", file, 1, 4, 8]),
            ),
            ("context.expand_macro", json!(["expand_macro", file, 1, 4])),
        ] {
            let result = c.call(method, params.clone()).await;
            assert_eq!(
                result.get("resolved"),
                resolved.as_ref(),
                "{method}: {params}"
            );
            assert_eq!(mock.take_semantic_calls().last(), Some(&call), "{method}");
        }
        c.call("effects.inspect", params.clone()).await;
        assert_eq!(mock.take_semantic_calls().last(), Some(&effects_call));

        params["new_name"] = json!("renamed");
        for apply in [false, true] {
            params["apply"] = json!(apply);
            let result = c.call("context.rename", params.clone()).await;
            assert_eq!(result.get("resolved"), resolved.as_ref());
            assert_eq!(result["applied"], apply);
            assert!(
                mock.take_semantic_calls()
                    .ends_with(&[json!(["refresh"]), json!(["rename", file, 1, 4, "renamed"])])
            );
            let expected = if apply {
                "fn renamed() {}"
            } else {
                "fn old() {}"
            };
            assert_eq!(
                fs::read_to_string(c.root.join(file)).unwrap().trim(),
                expected
            );
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn location_queries_report_truncation_only_when_an_extra_item_exists() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let file = "src/lib.rs";
    *fixture.mock.locations.lock().unwrap() = (1..=51)
        .map(|line| LocationItem {
            file: file.into(),
            line,
            col: 4,
            preview: None,
        })
        .collect();
    for method in ["context.references", "context.implementations"] {
        for limit in [None, Some(0), Some(2), Some(51), Some(usize::MAX)] {
            let params = json!({"file":file, "line":1, "col":4, "limit":limit});
            let result: ContextLocationsResponse =
                serde_json::from_value(c.call(method, params).await).unwrap();
            let limit = limit.unwrap_or(50);
            assert_eq!(result.truncated, limit < 51, "{method}, limit {limit}");
            assert_eq!(result.locations.len(), limit.min(51));
            if let Some(last) = result.locations.last() {
                assert_eq!(last.line as usize, limit.min(51));
            }
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn workspace_lookup_matches_path_and_container_and_falls_back_to_parent_outlines() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "crates/my-server/src/api/auth.rs";
    fs::create_dir_all(c.root.join(file).parent().unwrap()).unwrap();
    fs::write(
        c.root.join(file),
        "struct Config {\n    jwt_secret: String,\n}\nimpl Config {\n    fn load() {}\n}",
    )
    .unwrap();
    let config = symbol_item("struct", "Config", file, 1, 8);
    mock.search_results.lock().unwrap().insert(
        "Config".into(),
        vec![
            symbol_item("struct", "Config", "crates/other/src/api/auth.rs", 1, 8),
            symbol_item("struct", "Config", "/deps/config.rs", 1, 8),
            config.clone(),
            config,
        ],
    );
    mock.search_results.lock().unwrap().insert(
        "jwt_secret".into(),
        vec![
            symbol_item("function", "jwt_secret_key", file, 10, 1),
            symbol_item("field", "Config::jwt_secret", "/deps/config.rs", 2, 5),
        ],
    );
    *mock.outline_items.lock().unwrap() = vec![
        symbol_item("field", "Config::jwt_secret", file, 2, 5),
        symbol_item("field", "Other::jwt_secret", file, 9, 5),
        symbol_item("method", "impl Config::load", file, 5, 8),
    ];
    c.trust().await;
    let params = json!({"symbol":"my_server::api::auth::Config::jwt_secret"});
    let expected = json!({"file":file, "line":2, "col":5, "preview":"jwt_secret: String,"});
    let result = c.call("context.references", params.clone()).await;
    assert_eq!(result["resolved"], expected);
    assert_eq!(
        mock.take_semantic_calls(),
        [
            json!(["search", "jwt_secret", false, 257]),
            json!(["search", "Config", false, 65]),
            json!(["outline", file]),
            json!(["references", file, 2, 5, 51]),
        ]
    );
    assert!(
        mock.sync
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&PathBuf::from(file))
    );
    let result = c.call("effects.inspect", params).await;
    assert_eq!(result["target"], "jwt_secret");
    assert_eq!(result["sources"][0]["location"], format!("{file}:2:5"));

    let result = c
        .call(
            "context.symbol",
            json!({"file":c.root.join(file), "symbol":"Config::jwt_secret"}),
        )
        .await;
    assert_eq!(result["resolved"], expected);
    let result = c
        .call(
            "context.symbol",
            json!({"symbol":"my_server::Config::load"}),
        )
        .await;
    assert_eq!(result["resolved"]["line"], 5);
    let result = c
        .call(
            "context.symbol",
            json!({"symbol":"my_server::auth::Config"}),
        )
        .await;
    assert_eq!(result["resolved"]["file"], file);
    assert_eq!(result["resolved"]["line"], 1);

    mock.search_results.lock().unwrap().insert(
        "load".into(),
        vec![
            symbol_item("method", "Config::load", file, 5, 8),
            symbol_item("method", "Other::load", file, 10, 8),
        ],
    );
    mock.take_semantic_calls();
    c.call("context.symbol", json!({"symbol":"Config::load"}))
        .await;
    assert_eq!(
        mock.take_semantic_calls(),
        [
            json!(["search", "load", false, 257]),
            json!(["symbol", file, 5, 8]),
        ]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn line_lookup_uses_identifier_boundaries_raw_tokens_and_unicode_columns() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("first\r\n  /*🦀é*/ r#type, type1, _type, ntype, type_  \r\n");
    c.trust().await;
    for symbol in ["type", "r#type", "::module::type::"] {
        let result = c
            .call(
                "context.symbol",
                json!({"file":"src/lib.rs", "line":2, "symbol":symbol}),
            )
            .await;
        assert_eq!(
            result["resolved"],
            json!({
                "file":"src/lib.rs", "line":2, "col":10,
                "preview":"/*🦀é*/ r#type, type1, _type, ntype, type_"
            })
        );
    }
    for (line, expected) in [(1, "not found"), (3, "line 3")] {
        let error = c
            .rpc(
                "context.symbol",
                json!({"file":"src/lib.rs", "line":line, "symbol":"type"}),
            )
            .await
            .error
            .unwrap();
        assert!(error.message.contains(expected), "{error:?}");
    }
    fixture.stop().await;
}

#[tokio::test]
async fn ambiguous_rename_never_requests_edits_and_returns_bounded_candidates() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let text = "fn old() { old(); }";
    c.edit(text);
    let items: Vec<_> = (1..=12)
        .map(|line| symbol_item("method", "Config::old", file, line, 4))
        .collect();
    *mock.outline_items.lock().unwrap() = items.clone();
    mock.search_results
        .lock()
        .unwrap()
        .insert("old".into(), items);
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    for mut params in [
        json!({}),
        json!({"file":file}),
        json!({"file":file, "line":1}),
    ] {
        params["symbol"] = json!("Config::old");
        params["new_name"] = json!("renamed");
        params["apply"] = json!(true);
        let error = c.rpc("context.rename", params.clone()).await.error.unwrap();
        assert!(error.message.contains("ambiguous"), "{error:?}");
        let data = error.data.unwrap();
        let candidates = data["candidates"].as_array().unwrap();
        if params.get("line").is_some() {
            assert!(error.message.contains("columns [4, 12]"));
            assert_eq!(candidates[1]["col"], 12);
        } else {
            assert!(error.message.contains("method Config::old src/lib.rs:1:4"));
            assert_eq!(candidates.len(), 10);
            assert_eq!(candidates[0]["container"], "Config");
            assert_eq!(candidates[9]["line"], 10);
        }
        assert!(
            mock.take_semantic_calls()
                .iter()
                .all(|call| call[0] != "rename")
        );
        assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    }
    fixture.stop().await;
}

#[tokio::test]
async fn truncated_symbol_searches_cannot_authorize_renames_or_claim_no_match() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    c.edit("fn old() {}");
    mock.outline_items
        .lock()
        .unwrap()
        .push(symbol_item("field", "Config::old", file, 1, 4));
    c.trust().await;
    for (symbol, query, hit, limit) in [
        (
            "old",
            "old",
            symbol_item("function", "old", file, 1, 4),
            256,
        ),
        (
            "Config::old",
            "Config",
            symbol_item("struct", "Config", file, 1, 8),
            64,
        ),
    ] {
        let mut items = vec![symbol_item("function", "unrelated", file, 1, 1); limit + 1];
        items[0] = hit;
        let set_items = |items: &[SymbolItem]| {
            *mock.search_results.lock().unwrap() = BTreeMap::from([(query.into(), items.to_vec())]);
        };
        set_items(&items);
        let rename = json!({"symbol":symbol, "new_name":"renamed"});
        let lookup = json!({"symbol":symbol});
        for apply in [false, true] {
            let mut params = rename.clone();
            params["apply"] = json!(apply);
            let error = c.rpc("context.rename", params).await.error.unwrap();
            assert!(error.message.contains("truncated"), "{error:?}");
            assert!(error.message.contains("file:line:col"), "{error:?}");
            assert!(
                mock.take_semantic_calls()
                    .iter()
                    .all(|call| call[0] != "rename")
            );
        }
        let result = c.call("context.symbol", lookup.clone()).await;
        assert_eq!(result["resolved"]["file"], file);

        // The lookahead item is not a candidate. Without a visible match, even
        // a read-only lookup must explain truncation rather than report absence.
        items.swap(0, limit);
        set_items(&items);
        let error = c.rpc("context.symbol", lookup).await.error.unwrap();
        assert!(error.message.contains("truncated"), "{error:?}");

        // An exactly full list is complete, so its unique hit is safe to use.
        items.swap_remove(0);
        set_items(&items);
        c.call("context.rename", rename).await;
        mock.take_semantic_calls();
    }
    fixture.stop().await;
}

#[tokio::test]
async fn rename_checks_the_requested_leaf_before_preview_or_apply() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let file = "src/lib.rs";
    let text = "fn old() {}";
    c.edit(text);
    mock.rename_edits
        .lock()
        .unwrap()
        .push(rename_edit(file, (1, 4), (1, 7)));
    c.trust().await;
    let mut params = json!({"file":file, "line":1, "symbol":"module::r#old", "new_name":"renamed"});
    *mock.rename_old_name.lock().unwrap() = Some("other".into());
    for apply in [false, true] {
        params["apply"] = json!(apply);
        let error = c.rpc("context.rename", params.clone()).await.error.unwrap();
        assert!(error.message.contains("mismatch"), "{error:?}");
        assert!(error.message.contains("'old'") && error.message.contains("'other'"));
        assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    }

    params["apply"] = json!(false);
    *mock.rename_old_name.lock().unwrap() = Some("old".into());
    c.call("context.rename", params.clone()).await;
    params["symbol"] = json!("module::old");
    *mock.rename_old_name.lock().unwrap() = Some("r#old".into());
    c.call("context.rename", params.clone()).await;
    *mock.rename_old_name.lock().unwrap() = None;
    c.call("context.rename", params).await;

    mock.take_semantic_calls();
    mock.refresh_fails.store(true, SeqCst);
    let error = c
        .rpc("context.rename", rename_params())
        .await
        .error
        .unwrap();
    assert!(error.message.contains("refresh failed"), "{error:?}");
    assert_eq!(mock.take_semantic_calls(), [json!(["refresh"])]);
    assert_eq!(fs::read_to_string(c.root.join(file)).unwrap(), text);
    fixture.stop().await;
}

#[tokio::test]
async fn a_truncated_parent_search_cannot_authorize_a_rename() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mut parents = Vec::new();
    for i in 0..6 {
        let file = format!("src/config{i}.rs");
        fs::write(c.root.join(&file), "struct Config { old: u8 }").unwrap();
        parents.push(symbol_item("struct", "Config", &file, 1, 8));
    }
    let mock = &fixture.mock;
    mock.search_results
        .lock()
        .unwrap()
        .insert("Config".into(), parents);
    mock.outline_items.lock().unwrap().push(symbol_item(
        "field",
        "Config::old",
        "src/config0.rs",
        1,
        17,
    ));
    c.trust().await;
    let error = c
        .rpc(
            "context.rename",
            json!({
                "symbol":"Config::old", "new_name":"renamed", "apply":true
            }),
        )
        .await
        .error
        .unwrap();
    assert!(error.message.contains("too many files"), "{error:?}");
    let calls = mock.take_semantic_calls();
    assert_eq!(calls.iter().filter(|call| call[0] == "outline").count(), 5);
    assert!(calls.iter().all(|call| call[0] != "rename"));
    fixture.stop().await;
}

#[tokio::test]
async fn missing_symbols_suggest_only_nearby_workspace_items_and_never_guess() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let file = "src/lib.rs";
    let mut items = vec![symbol_item("struct", "Conf", "/deps/conf.rs", 1, 1)];
    items.extend((1..=6).map(|i| symbol_item("struct", &format!("Config{i}"), file, i, 1)));
    fixture
        .mock
        .search_results
        .lock()
        .unwrap()
        .insert("Conf".into(), items);
    c.trust().await;
    // Rename stays strictly workspace-only even when a dependency has an exact match.
    let error = c
        .rpc(
            "context.rename",
            json!({"symbol":"Conf", "new_name":"Renamed"}),
        )
        .await
        .error
        .unwrap();
    assert!(error.message.contains("Config5"), "{error:?}");
    assert!(!error.message.contains("Config6"), "{error:?}");
    assert!(!error.message.contains("/deps"), "{error:?}");
    // Read-only lookups keep workspace suggestions over fuzzy dependency hits.
    fixture
        .mock
        .search_results
        .lock()
        .unwrap()
        .get_mut("Conf")
        .unwrap()[0]
        .name = "ConfDep".into();
    let error = c
        .rpc("context.symbol", json!({"symbol":"Conf"}))
        .await
        .error
        .unwrap();
    assert!(error.message.contains("Config5"), "{error:?}");
    assert!(!error.message.contains("Config6"), "{error:?}");
    assert!(!error.message.contains("/deps"), "{error:?}");
    let error = c
        .rpc("context.references", json!({"file":file, "symbol":"Conf"}))
        .await
        .error
        .unwrap();
    assert!(error.message.contains("Conf") && error.message.contains(file));
    fixture.stop().await;
}

#[tokio::test]
async fn context_paths_cannot_escape_the_workspace_even_during_sync() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let outside = fixture.dir.join("outside.rs");
    fs::write(&outside, "fn old() {}").unwrap();
    symlink(&outside, c.root.join("src/link.rs")).unwrap();
    c.trust().await;
    for (file, expected) in [
        (Path::new("../outside.rs"), "traversal"),
        (Path::new("src/../src/lib.rs"), "traversal"),
        (outside.as_path(), "outside workspace"),
        (Path::new("src/link.rs"), "outside workspace"),
    ] {
        for line in [None, Some(1)] {
            let error = c
                .rpc(
                    "context.symbol",
                    json!({"file":file, "line":line, "symbol":"old"}),
                )
                .await
                .error
                .unwrap();
            assert!(error.message.contains(expected), "{error:?}");
        }
        for method in [
            "context.outline",
            "context.symbol",
            "context.references",
            "context.implementations",
            "context.expand_macro",
            "context.rename",
            "effects.inspect",
        ] {
            let params = json!({"file":file, "line":1, "col":4, "new_name":"renamed"});
            let error = c.rpc(method, params).await.error.unwrap();
            assert!(error.message.contains(expected), "{method}: {error:?}");
        }
    }
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert!(fixture.mock.sync.lock().unwrap().is_empty());
    assert!(fixture.mock.take_semantic_calls().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn outline_references_and_effects_use_the_checked_path() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let alias = c.root.join("src/link.rs");
    symlink("lib.rs", &alias).unwrap();
    c.trust().await;
    c.call("context.outline", json!({"path":alias})).await;
    c.call(
        "context.references",
        json!({"file":alias, "line":1, "col":1}),
    )
    .await;
    c.call("effects.inspect", json!({"file":alias})).await;
    assert_eq!(
        fixture.mock.take_semantic_calls(),
        [
            json!(["outline", "src/lib.rs"]),
            json!(["references", "src/lib.rs", 1, 1, 51]),
            json!(["effects", "src/lib.rs", null, null, null]),
        ]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn incomplete_or_mixed_addresses_never_reach_a_semantic_operation() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let file = "src/lib.rs";
    c.trust().await;
    for params in [
        json!({}),
        json!({"file":file}),
        json!({"file":file, "line":1}),
        json!({"file":file, "col":4}),
        json!({"file":file, "line":0, "col":4}),
        json!({"file":file, "line":1, "col":0}),
        json!({"symbol":" "}),
        json!({"symbol":"::"}),
        json!({"symbol":"old","line":1}),
        json!({"symbol":"old","col":1}),
        json!({"line":1,"col":4}),
        json!({"file":file,"line":1,"col":4,"symbol":"old"}),
    ] {
        assert!(
            c.rpc("context.symbol", params.clone())
                .await
                .error
                .is_some(),
            "{params}"
        );
    }
    for params in [
        json!({}),
        json!({"symbol":"old","line":1}),
        json!({"symbol":""}),
        json!({"file":file,"symbol":" "}),
        json!({"file":file,"col":1}),
        json!({"file":file,"line":0}),
    ] {
        assert!(c.rpc("effects.inspect", params).await.error.is_some());
    }
    assert!(fixture.mock.take_semantic_calls().is_empty());
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn rename_previews_then_atomically_replaces_and_tracks_all_edited_files() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let lib = c.root.join("src/lib.rs");
    let other = c.root.join("src/other.rs");
    let original = "fn old() {\r\n/*🦀é*/ old(); old();\r\n}\r\n";
    c.edit(original);
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o754)).unwrap();
    // An in-place write would also mutate this hard link outside the worktree.
    let backup = fixture.dir.join("original.rs");
    fs::hard_link(&lib, &backup).unwrap();
    fs::write(&other, "use crate::\nold;").unwrap();
    let edits = vec![
        rename_edit("src/lib.rs", (2, 8), (2, 11)),
        rename_edit(other.to_str().unwrap(), (1, 12), (2, 4)),
        rename_edit("src/lib.rs", (1, 4), (1, 7)),
        rename_edit("src/lib.rs", (2, 15), (2, 18)),
    ];
    *fixture.mock.rename_edits.lock().unwrap() = edits.clone();
    let mut preview = rename_params();
    preview.as_object_mut().unwrap().remove("apply");
    for params in [preview.clone(), rename_params()] {
        let err = c.rpc("context.rename", params).await.error.unwrap();
        assert_eq!(err.code, -32002);
    }
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());

    c.trust().await;
    // Establish a baseline snapshot and retire any pre-trust writes that macOS
    // FSEvents may replay when the watcher starts.
    c.call("tests.run", json!({"mode":"workspace"})).await;
    let mut expected = json!({
        "revision_id":1, "old_name":"old", "new_name":"renamed",
        "applied":false, "files_changed":2, "edits":edits
    });
    assert_eq!(c.call("context.rename", preview).await, expected);
    assert_eq!(fs::read_to_string(&lib).unwrap(), original);
    assert_eq!(fs::read_to_string(&other).unwrap(), "use crate::\nold;");
    assert!(fixture.docs.invalidations.lock().unwrap().is_empty());
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[0].paths.is_empty());

    expected["applied"] = json!(true);
    expected["revision_id"] = json!(2);
    assert_eq!(c.call("context.rename", rename_params()).await, expected);
    assert_eq!(
        fs::read_to_string(&lib).unwrap(),
        original.replace("old", "renamed")
    );
    assert_eq!(fs::read_to_string(&other).unwrap(), "use crate::renamed;");
    assert_eq!(fs::read_to_string(backup).unwrap(), original);
    assert_eq!(
        fs::metadata(&lib).unwrap().permissions().mode() & 0o777,
        0o754
    );
    assert_eq!(fs::read_dir(c.root.join("src")).unwrap().count(), 2);
    assert!(
        fixture
            .docs
            .invalidations
            .lock()
            .unwrap()
            .iter()
            .any(|(root, paths)| { root == &c.root && paths == &[lib.clone(), other.clone()] })
    );
    let outline = c
        .call("context.outline", json!({"path":"src/lib.rs"}))
        .await;
    assert_eq!(outline["revision_id"], 2);
    assert!(
        fixture
            .mock
            .sync
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&other)
    );
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        ["src/lib.rs", "src/other.rs"].map(PathBuf::from)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn rename_rejects_escapes_and_invalid_or_overlapping_ranges_before_writing() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let outside = fixture.dir.join("outside.rs");
    fs::write(&outside, "old").unwrap();
    symlink(&outside, c.root.join("src/link.rs")).unwrap();
    symlink(&fixture.dir, c.root.join("src/escape")).unwrap();
    let other = c.root.join("src/z.rs");
    fs::write(&other, "old\r\n").unwrap();
    symlink(&other, c.root.join("src/alias.rs")).unwrap();
    c.edit("fn old() {}");
    c.trust().await;
    for (invalid, expected) in [
        (rename_edit("../outside.rs", (1, 1), (1, 4)), "traversal"),
        (
            rename_edit(outside.to_str().unwrap(), (1, 1), (1, 4)),
            "outside workspace",
        ),
        (
            rename_edit("src/link.rs", (1, 1), (1, 4)),
            "outside workspace",
        ),
        (
            rename_edit("src/escape/outside.rs", (1, 1), (1, 4)),
            "outside workspace",
        ),
        (rename_edit("src/alias.rs", (1, 2), (1, 4)), "overlapping"),
        (rename_edit("src/z.rs", (1, 4), (1, 2)), "reversed"),
        (
            rename_edit("src/z.rs", (0, 1), (1, 2)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (1, 0), (1, 2)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (1, 4), (1, 5)),
            "invalid rename position",
        ),
        (
            rename_edit("src/z.rs", (2, 1), (3, 1)),
            "invalid rename position",
        ),
    ] {
        *fixture.mock.rename_edits.lock().unwrap() = vec![
            rename_edit("src/lib.rs", (1, 4), (1, 7)),
            rename_edit("src/z.rs", (1, 1), (1, 4)),
            invalid,
        ];
        let err = c
            .rpc("context.rename", rename_params())
            .await
            .error
            .unwrap();
        assert!(err.message.contains(expected), "{err:?}");
        assert_eq!(
            fs::read_to_string(c.root.join("src/lib.rs")).unwrap(),
            "fn old() {}"
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "old\r\n");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "old");
    }
    assert!(fixture.docs.invalidations.lock().unwrap().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn rename_does_not_overwrite_a_newer_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("fn old() {}");
    c.trust().await;
    *fixture.mock.rename_edits.lock().unwrap() = vec![rename_edit("src/lib.rs", (1, 4), (1, 7))];
    fixture.mock.lsp_hold.send_replace(true);
    let pending = c.start("context.rename", rename_params());
    eventually(|| fixture.mock.lsp_starts.load(SeqCst) == 1).await;
    c.edit("fn new() {}");
    fixture.mock.lsp_hold.send_replace(false);
    let err = pending.await.unwrap().error.unwrap();
    assert!(err.message.contains("workspace changed"), "{err:?}");
    assert_eq!(
        fs::read_to_string(c.root.join("src/lib.rs")).unwrap(),
        "fn new() {}"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn effects_inspection_requires_trust_and_uses_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({"file":"src/lib.rs", "line":3, "col":9, "symbol":"load"});
    let blocked = c.rpc("effects.inspect", params.clone()).await;
    assert_eq!(blocked.error.unwrap().code, -32002);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    c.trust().await;
    assert_eq!(
        c.call("workspace.status", json!({})).await["revision_id"],
        1
    );
    c.edit("new body");
    let result = c.call("effects.inspect", params).await;
    assert_eq!(result["revision_id"], 2);
    assert_eq!(result["target"], "load");
    assert_eq!(result["effects"], json!(["fs"]));
    assert_eq!(result["sources"][0]["location"], "src/lib.rs:3:9");
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 1);
    assert!(
        fixture
            .mock
            .scans
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&PathBuf::from("src/lib.rs"))
    );
    fixture.stop().await;
}

#[tokio::test]
async fn client_timeout_only_detaches_and_cancel_stops_the_shared_job() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let in_flight = c.check(json!({"wait_ms":10})).await;
    assert_eq!(in_flight["status"], "timeout");
    assert_eq!(in_flight["authoritative"], false);
    let joined = c.check(json!({"wait_ms":10})).await;
    assert_eq!(in_flight["job_id"], joined["job_id"]);
    assert_eq!(fixture.mock.checks(), 1);
    let cancelled = c
        .call("job.cancel", json!({"job_id":joined["job_id"]}))
        .await;
    assert_eq!(cancelled["cancelled"], json!([joined["job_id"]]));
    c.idle().await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.mock.hold.store(false, SeqCst);
    assert_eq!(c.check(json!({})).await["from_cache"], false);
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_pull_preempts_speculation_and_latest_pending_wins() {
    let mut fixture = Fixture::launch(30).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.edit("trigger");
    eventually(|| fixture.mock.checks() == 1).await;
    let explicit = c.start("diagnostics.get", json!({"command":"clippy"}));
    eventually(|| fixture.mock.checks() == 2).await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    let first_pending = c.start("diagnostics.get", json!({"features":["first"]}));
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let latest = c.start("diagnostics.get", json!({"features":["last"]}));
    let skipped = first_pending.await.unwrap().result.unwrap();
    assert_eq!(skipped["status"], "superseded");
    assert_eq!(fixture.mock.checks(), 2);
    fixture.mock.permits.add_permits(2);
    assert_eq!(explicit.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(latest.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(
        fixture.mock.checks.lock().unwrap()[2].spec.features,
        ["last"]
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn semantic_calls_are_causal_provisional_and_never_block_cached_l2() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    let check = c.check(json!({"touched_paths":["src/lib.rs"]})).await;
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.mock.lsp_hold.send_replace(true);
    let l1 = c.start("diagnostics.get", json!({"min_level":"L1"}));
    eventually(|| fixture.mock.lsp_starts.load(SeqCst) == 1).await;
    let cached = timeout(Duration::from_secs(1), c.check(json!({})))
        .await
        .unwrap();
    assert_eq!(cached["job_id"], check["job_id"]);
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["status"], "failed");
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 0);
    fixture.mock.lsp_hold.send_replace(false);
    let provisional = l1.await.unwrap().result.unwrap();
    assert_eq!(provisional["source"], "L1");
    assert_eq!(provisional["authoritative"], false);
    assert_eq!(provisional["completeness"], "file_only");
    assert_eq!(provisional["diagnostics"][0]["provisional"], true);
    assert!(fixture.mock.sync.lock().unwrap()[0].contains(&PathBuf::from("src/lib.rs")));

    c.edit("navigation");
    let params = json!({"query":"abc","file":"src/lib.rs","line":1,"col":2});
    for method in [
        "context.outline",
        "context.search_api",
        "context.symbol",
        "context.references",
        "context.implementations",
        "context.expand_macro",
    ] {
        let result = c.call(method, params.clone()).await;
        assert_eq!(result["revision_id"], 2, "{method}");
    }
    assert_eq!(fixture.mock.sync.lock().unwrap().len(), 7);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 7);
    fixture.stop().await;
    assert_eq!(fixture.mock.lsp_stop.load(SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpu_budget_spans_worktrees_and_shutdown_drains_running_and_waiting_jobs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let a = &fixture.client;
    let b = Fixture::client(&fixture.dir, "second", &a.socket);
    a.trust().await;
    b.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let one = a.check(json!({"wait_ms":10})).await;
    let two = b.check(json!({"wait_ms":10})).await;
    assert_ne!(one["job_id"], two["job_id"]);
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    let queued = a.start("tests.run", json!({}));
    timeout(DEADLINE, async {
        while a.call("workspace.status", json!({})).await["active_jobs"]
            .as_array()
            .unwrap()
            .len()
            != 2
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.peak_jobs.load(SeqCst), 4);
    queued.abort();
    fixture.stop().await;
    assert_eq!(fixture.mock.active_jobs.load(SeqCst), 0);
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 2);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn socket_lifecycle_and_invalid_frames_are_safe() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = fixture.client.clone();
    let mode = fs::metadata(&c.socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(fixture.daemon().run().await.is_err());
    let ping = c.call("daemon.ping", json!({})).await;
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["pid"], std::process::id());
    assert_eq!(ping["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(ping["protocol"], 1);
    assert_eq!(
        c.rpc("missing", json!({})).await.error.unwrap().code,
        -32601
    );
    assert_eq!(
        c.rpc("context.outline", json!({}))
            .await
            .error
            .unwrap()
            .code,
        -32602
    );
    let mut stream = BufReader::new(UnixStream::connect(&c.socket).await.unwrap());
    stream.get_mut().write_all(b"not-json\n").await.unwrap();
    let mut reply = String::new();
    stream.read_line(&mut reply).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["error"]["code"],
        -32700
    );
    fixture.stop().await;
    fs::write(&c.socket, "not a socket").unwrap();
    assert!(fixture.daemon().run().await.is_err());
    assert_eq!(fs::read_to_string(&c.socket).unwrap(), "not a socket");
    fs::remove_file(&c.socket).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&c.socket).unwrap());
    fixture.start().await;
    fixture.stop().await;
}

#[tokio::test]
async fn pending_speculation_is_promoted_and_an_explicit_join_is_not_preempted() {
    let mut fixture = Fixture::launch(20).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.edit("first speculative revision");
    eventually(|| fixture.mock.checks() == 1).await;
    c.edit("newer speculative revision");
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // Join the pending revision. The old speculative build must be interrupted.
    let pending = c.check(json!({"wait_ms":10})).await;
    eventually(|| fixture.mock.checks() == 2).await;
    let active = c.check(json!({"wait_ms":10})).await;
    assert_eq!(pending["job_id"], active["job_id"]);
    assert_eq!(
        pending["job_id"],
        fixture.mock.checks.lock().unwrap()[1].job_id
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);

    // A different explicit spec queues; it cannot preempt the promoted check.
    let clippy = c.start("diagnostics.get", json!({"command":"clippy"}));
    fixture.mock.permits.add_permits(2);
    assert_eq!(clippy.await.unwrap().result.unwrap()["status"], "ok");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(c.check(json!({})).await["from_cache"], true);
    fixture.stop().await;
}

#[tokio::test]
async fn edit_then_revert_during_a_build_is_still_superseded() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({}));
    let verifying = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    c.edit("transient revision");
    c.edit("initial");
    timeout(DEADLINE, async {
        loop {
            let status = c.call("workspace.status", json!({})).await;
            assert_eq!(status["revision_id"], 1);
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&c.root.join("src/lib.rs")))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.mock.permits.add_permits(2);
    let reply = running.await.unwrap().result.unwrap();
    assert_eq!(reply["status"], "superseded");
    assert_eq!(reply["authoritative"], false);
    let verification = verifying.await.unwrap().result.unwrap();
    assert_eq!(verification["revision_id"], 1);
    assert_eq!(verification["status"], "superseded");
    fixture.stop().await;
}

#[tokio::test]
async fn log_ring_evicts_old_jobs_and_test_results_are_not_cached() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let first = c.call("tests.run", json!({})).await;
    let second = c.call("tests.run", json!({})).await;
    assert_ne!(first["job_id"], second["job_id"]);
    for _ in 0..31 {
        c.check(json!({"force_refresh":true})).await;
    }
    assert!(
        c.rpc("build.logs", json!({"job_id": first["job_id"]}))
            .await
            .error
            .is_some()
    );
    let present = c
        .call("build.logs", json!({"job_id":second["job_id"]}))
        .await;
    assert_eq!(present["command"], "cargo nextest run");
    fixture.stop().await;
}

#[tokio::test]
async fn a_client_can_cancel_a_running_pull_on_the_same_connection() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let mut stream = BufReader::new(UnixStream::connect(&c.socket).await.unwrap());
    let check = RpcRequest::new(1, "diagnostics.get", json!({"root":c.root}));
    stream
        .get_mut()
        .write_all(format!("{}\n", json!(check)).as_bytes())
        .await
        .unwrap();
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    let job_id = fixture.mock.checks.lock().unwrap()[0].job_id.clone();
    let cancel = RpcRequest::new(2, "job.cancel", json!({"root":c.root,"job_id":job_id}));
    stream
        .get_mut()
        .write_all(format!("{}\n", json!(cancel)).as_bytes())
        .await
        .unwrap();
    let mut replies = BTreeMap::new();
    for _ in 0..2 {
        let mut line = String::new();
        timeout(DEADLINE, stream.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let reply: RpcResponse = serde_json::from_str(&line).unwrap();
        replies.insert(reply.id.as_u64().unwrap(), reply);
    }
    assert_eq!(replies[&1].error.as_ref().unwrap().message, "cancelled");
    assert_eq!(
        replies[&2].result.as_ref().unwrap()["cancelled"],
        json!([job_id])
    );
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn an_explicit_pull_cancels_the_debounce_timer() {
    let mut fixture = Fixture::launch(250).await;
    let c = &fixture.client;
    c.trust().await;
    let extra = c.root.join("src/extra.rs");
    fs::write(&extra, "pub fn changed() {}\n").unwrap();
    // Wait for the actual watcher event for the newly created file so macOS
    // FSEvents cannot satisfy this check with an earlier replay of src/lib.rs.
    timeout(DEADLINE, async {
        loop {
            c.call("workspace.status", json!({})).await;
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&extra))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(c.check(json!({"command":"clippy"})).await["status"], "ok");
    sleep(Duration::from_millis(350)).await;
    // A speculative default check has a different key, so a cache hit cannot
    // mask a missed cancellation here.
    assert_eq!(fixture.mock.checks(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn independent_trust_stores_serialize_grants_and_revocations_on_a_stable_lock() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let first = &fixture.client;
    let second = Fixture::client(&fixture.dir, "second", &first.socket);
    first.trust().await;
    let file = &fixture.config.trust_file;
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(file.with_extension("lock"))
        .unwrap();
    lock.lock().unwrap();
    let update = |root: PathBuf, grant| {
        let mut store =
            crate::daemon::trust::TrustStore::load(file.clone(), false, vec![]).unwrap();
        tokio::task::spawn_blocking(move || store.set_trusted(&root, grant))
    };
    let revoke = update(first.root.clone(), false);
    let grant = update(second.root.clone(), true);
    sleep(Duration::from_millis(30)).await;
    assert!(!revoke.is_finished() && !grant.is_finished());
    drop(lock);
    revoke.await.unwrap().unwrap();
    grant.await.unwrap().unwrap();
    let roots: Vec<PathBuf> = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(roots, [second.root]);
    fixture.stop().await;
}

#[tokio::test]
async fn external_trust_file_updates_are_reloaded_by_running_daemon() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );

    // Simulate an external process or second instance granting trust in trusted.json.
    fs::create_dir_all(fixture.config.trust_file.parent().unwrap()).unwrap();
    fs::write(
        &fixture.config.trust_file,
        serde_json::to_vec_pretty(&[&c.root]).unwrap(),
    )
    .unwrap();
    assert_eq!(c.call("workspace.status", json!({})).await["trusted"], true);
    assert_eq!(c.check(json!({})).await["status"], "ok");

    // External revocation is also picked up immediately and blocks execution.
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(c.check(json!({})).await["status"], "untrusted_workspace");
    fixture.stop().await;
}

#[tokio::test]
async fn linked_worktree_inherits_trust_and_revocation_from_main_repo() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let main_repo = &fixture.client;
    let wt_client = Fixture::client(&fixture.dir, "wt-1", &fixture.config.socket_path);
    let wt_gitdir = main_repo.root.join(".git/worktrees/wt-1");
    fs::create_dir_all(&wt_gitdir).unwrap();
    let wt_dot_git = wt_client.root.join(".git");
    if wt_dot_git.is_dir() {
        fs::remove_dir_all(&wt_dot_git).unwrap();
    }
    fs::write(&wt_dot_git, format!("gitdir: {}\n", wt_gitdir.display())).unwrap();
    fs::write(
        wt_gitdir.join("gitdir"),
        format!("{}\n", wt_dot_git.display()),
    )
    .unwrap();
    fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        false
    );

    main_repo.trust().await;
    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        true
    );
    assert_eq!(wt_client.check(json!({})).await["status"], "ok");

    // Revoking trust on the main repo immediately revokes linked worktrees too.
    assert_eq!(
        main_repo
            .call("workspace.trust", json!({"trusted": false}))
            .await["trusted"],
        false
    );
    assert_eq!(
        wt_client.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(
        wt_client.check(json!({})).await["status"],
        "untrusted_workspace"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn prefix_trust_authorizes_workspaces_under_directory_and_revokes_cleanly() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let group_dir = fixture.dir.join("group");
    fs::create_dir_all(&group_dir).unwrap();
    let child = Fixture::client(&group_dir, "child", &fixture.config.socket_path);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        false
    );

    let grant = fixture
        .client
        .call(
            "workspace.trust",
            json!({"root": group_dir, "trusted": true, "prefix": true}),
        )
        .await;
    assert_eq!(grant["trusted"], true);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        true
    );
    assert_eq!(child.check(json!({})).await["status"], "ok");

    let revoke = fixture
        .client
        .call(
            "workspace.trust",
            json!({"root": group_dir, "trusted": false, "prefix": true}),
        )
        .await;
    assert_eq!(revoke["trusted"], false);
    assert_eq!(
        child.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(
        child.check(json!({})).await["status"],
        "untrusted_workspace"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn external_dependency_symbols_resolve_for_readonly_navigation_but_never_rename() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    fixture.client.trust().await;
    // Simulate two Cargo registry crates re-exporting and defining SpotLight.
    let reg = fixture.dir.join("registry");
    let light_dir = reg.join("bevy_light-0.20.1/src");
    let pbr_dir = reg.join("bevy_pbr-0.20.1/src");
    fs::create_dir_all(&light_dir).unwrap();
    fs::create_dir_all(&pbr_dir).unwrap();
    let def_file = light_dir.join("spot_light.rs");
    let reexport_light = light_dir.join("lib.rs");
    let reexport_pbr = pbr_dir.join("lib.rs");
    fs::write(&def_file, "pub struct SpotLight;\n").unwrap();
    fs::write(&reexport_light, "pub use spot_light::SpotLight;\n").unwrap();
    fs::write(&reexport_pbr, "pub use bevy_light::SpotLight;\n").unwrap();
    let def_canon = def_file.canonicalize().unwrap();
    let def_str = def_canon.display().to_string();
    let re_light_str = reexport_light.canonicalize().unwrap().display().to_string();
    let re_pbr_str = reexport_pbr.canonicalize().unwrap().display().to_string();

    let sym = |file: &str, line: u32, col: u32| SymbolItem {
        name: "SpotLight".into(),
        kind: "struct".into(),
        file: file.into(),
        line,
        col,
        container: None,
        detail: None,
    };
    fixture.mock.search_results.lock().unwrap().insert(
        "SpotLight".into(),
        vec![
            sym(&re_pbr_str, 1, 21),
            sym(&re_light_str, 1, 21),
            sym(&def_str, 1, 12),
        ],
    );
    let canonical_loc = LocationItem {
        file: def_str.clone(),
        line: 1,
        col: 12,
        preview: Some("pub struct SpotLight;".into()),
    };
    {
        let mut defs = fixture.mock.definitions.lock().unwrap();
        defs.insert((re_pbr_str.clone(), 1, 21), Ok(Some(canonical_loc.clone())));
        defs.insert(
            (re_light_str.clone(), 1, 21),
            Ok(Some(canonical_loc.clone())),
        );
        defs.insert((def_str.clone(), 1, 12), Ok(Some(canonical_loc.clone())));
    }

    // 1. Unqualified external symbol collapses re-exports and resolves references.
    let refs = fixture
        .client
        .call("context.references", json!({"symbol": "SpotLight"}))
        .await;
    assert_eq!(refs["resolved"]["file"], def_str);
    assert_eq!(refs["resolved"]["line"], 1);
    assert_eq!(refs["resolved"]["col"], 12);
    assert!(
        fixture
            .mock
            .sync
            .lock()
            .unwrap()
            .iter()
            .all(|paths| !paths.iter().any(|p| p == &def_canon)),
        "external dependency files must not be passed to workspace sync_files"
    );

    // 2. Qualified Cargo crate-version path matches bevy_light-0.20.1.
    let sym_info = fixture
        .client
        .call("context.symbol", json!({"symbol": "bevy_light::SpotLight"}))
        .await;
    assert_eq!(sym_info["resolved"]["file"], def_str);

    let impls = fixture
        .client
        .call(
            "context.implementations",
            json!({"symbol": "bevy_light::SpotLight"}),
        )
        .await;
    assert_eq!(impls["resolved"]["file"], def_str);

    // 3. Rename must NEVER resolve external dependency symbols.
    let rename_err = fixture
        .client
        .rpc(
            "context.rename",
            json!({"symbol": "SpotLight", "new_name": "BeamLight"}),
        )
        .await
        .error
        .unwrap()
        .message;
    assert!(
        rename_err.contains("not found in workspace"),
        "{rename_err}"
    );

    // 4. Workspace definition of the same name wins over dependency symbols.
    fixture
        .mock
        .search_results
        .lock()
        .unwrap()
        .get_mut("SpotLight")
        .unwrap()
        .push(sym("src/lib.rs", 1, 1));
    let ws_refs = fixture
        .client
        .call("context.references", json!({"symbol": "SpotLight"}))
        .await;
    assert_eq!(ws_refs["resolved"]["file"], "src/lib.rs");

    fixture.stop().await;
}

#[tokio::test]
async fn context_batch_and_dependency_definitions_run_bounded_and_preserve_order() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    c.trust().await;
    for i in 0..6 {
        let rel = format!("src/mod_{i}.rs");
        fs::write(c.root.join(&rel), format!("pub fn f{i}() {{}}\n")).unwrap();
        mock.outline_items.lock().unwrap().push(symbol_item(
            "function",
            &format!("f{i}"),
            &rel,
            1,
            8,
        ));
    }

    // 1. Batch fan-out runs concurrently, stays bounded at <= 4, preserves slot order
    // and keeps validation errors isolated in their original slots.
    mock.semantic_delay_ms.store(40, SeqCst);
    let queries = json!([
        {"kind":"outline", "file":"src/mod_0.rs"},
        {"kind":"outline", "file":"src/mod_1.rs"},
        {"kind":"outline", "file":"../escape.rs"},
        {"kind":"outline", "file":"src/mod_2.rs"},
        {"kind":"outline", "file":"src/mod_3.rs"},
        {"kind":"outline", "file":"src/mod_4.rs"},
        {"kind":"outline", "file":"src/mod_5.rs"},
    ]);
    let batch: ContextBatchResponse =
        serde_json::from_value(c.call("context.batch", json!({"queries": queries})).await).unwrap();
    let peak = mock.semantic_peak.swap(0, SeqCst);
    assert!(
        (2..=4).contains(&peak),
        "expected bounded batch concurrency in 2..=4, got {peak}"
    );
    assert_eq!(batch.results.len(), 7);
    assert!(!batch.results[2].ok);
    for (slot, i) in [(0, 0), (1, 1), (3, 2), (4, 3), (5, 4), (6, 5)] {
        assert!(batch.results[slot].ok, "slot {slot} failed");
        assert_eq!(
            batch.results[slot].target.as_deref(),
            Some(format!("src/mod_{i}.rs").as_str())
        );
        assert_eq!(
            batch.results[slot].result.as_ref().unwrap()["items"][0]["name"],
            format!("f{i}")
        );
    }

    // 2. Dependency definition canonicalization runs bounded in parallel, handles
    // distinct canonical destinations, None, Err, and deliberately reversed completion
    // order while preserving deterministic candidate order.
    let reg = fixture.dir.join("registry/crates");
    fs::create_dir_all(&reg).unwrap();
    let mut dep_items = Vec::new();
    let mut expected_files = Vec::new();
    for i in 0..6 {
        let reexport = reg.join(format!("reexport_{i}.rs"));
        let canonical = reg.join(format!("canonical_{i}.rs"));
        fs::write(&reexport, "pub use inner::Color;\n").unwrap();
        fs::write(&canonical, "pub struct Color;\n").unwrap();
        let re_str = reexport.canonicalize().unwrap().display().to_string();
        let canon_str = canonical.canonicalize().unwrap().display().to_string();
        dep_items.push(symbol_item("struct", "Color", &re_str, 1, 16));
        // Reverse completion order: earlier slots sleep longer.
        mock.definition_delays_ms
            .lock()
            .unwrap()
            .insert((re_str.clone(), 1, 16), ((6 - i) * 15) as u64);
        let outcome = match i {
            2 => {
                expected_files.push(re_str.clone());
                Err("definition lookup failed".into())
            }
            3 => {
                expected_files.push(re_str.clone());
                Ok(None)
            }
            _ => {
                expected_files.push(canon_str.clone());
                Ok(Some(LocationItem {
                    file: canon_str,
                    line: 1,
                    col: 12,
                    preview: None,
                }))
            }
        };
        mock.definitions
            .lock()
            .unwrap()
            .insert((re_str, 1, 16), outcome);
    }
    mock.search_results
        .lock()
        .unwrap()
        .insert("Color".into(), dep_items);
    mock.definition_calls.store(0, SeqCst);
    let err = c
        .rpc("context.references", json!({"symbol": "Color"}))
        .await
        .error
        .unwrap();
    let dep_peak = mock.semantic_peak.swap(0, SeqCst);
    assert!(
        (2..=4).contains(&dep_peak),
        "expected bounded definition concurrency in 2..=4, got {dep_peak}"
    );
    assert_eq!(mock.definition_calls.load(SeqCst), 6);
    assert!(err.message.contains("ambiguous symbol 'Color'"), "{err:?}");
    let candidates: Vec<String> = err.data.as_ref().unwrap()["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["file"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(candidates, expected_files);

    // 3. Nested dependency canonicalization inside context.batch resolves distinct
    // re-exports concurrently and keeps exact slot results and bounded concurrency.
    let mut nested_queries = Vec::new();
    let mut nested_expected = Vec::new();
    for i in 0..4 {
        let sym_name = format!("ExtType{i}");
        let re_a = reg.join(format!("nested_re_a_{i}.rs"));
        let re_b = reg.join(format!("nested_re_b_{i}.rs"));
        let real = reg.join(format!("nested_real_{i}.rs"));
        fs::write(&re_a, format!("pub use real::{sym_name};\n")).unwrap();
        fs::write(&re_b, format!("pub use real::{sym_name};\n")).unwrap();
        fs::write(&real, format!("pub struct {sym_name};\n")).unwrap();
        let re_a_str = re_a.canonicalize().unwrap().display().to_string();
        let re_b_str = re_b.canonicalize().unwrap().display().to_string();
        let real_str = real.canonicalize().unwrap().display().to_string();
        mock.search_results.lock().unwrap().insert(
            sym_name.clone(),
            vec![
                symbol_item("struct", &sym_name, &re_a_str, 1, 15),
                symbol_item("struct", &sym_name, &re_b_str, 1, 15),
            ],
        );
        let loc = LocationItem {
            file: real_str.clone(),
            line: 1,
            col: 12,
            preview: None,
        };
        mock.definitions
            .lock()
            .unwrap()
            .insert((re_a_str.clone(), 1, 15), Ok(Some(loc.clone())));
        mock.definitions
            .lock()
            .unwrap()
            .insert((re_b_str.clone(), 1, 15), Ok(Some(loc)));
        mock.definition_delays_ms
            .lock()
            .unwrap()
            .insert((re_a_str, 1, 15), 25);
        mock.definition_delays_ms
            .lock()
            .unwrap()
            .insert((re_b_str, 1, 15), 25);
        nested_queries.push(json!({"kind": "references", "symbol": sym_name}));
        nested_expected.push(real_str);
    }
    mock.semantic_delay_ms.store(0, SeqCst);
    let nested_batch: ContextBatchResponse = serde_json::from_value(
        c.call("context.batch", json!({"queries": nested_queries}))
            .await,
    )
    .unwrap();
    let nested_peak = mock.semantic_peak.swap(0, SeqCst);
    assert!(
        (2..=8).contains(&nested_peak),
        "expected bounded nested definition concurrency in 2..=8, got {nested_peak}"
    );
    assert_eq!(nested_batch.results.len(), 4);
    for (slot, expected_file) in nested_expected.iter().enumerate() {
        assert!(nested_batch.results[slot].ok, "nested slot {slot} failed");
        assert_eq!(
            nested_batch.results[slot].result.as_ref().unwrap()["resolved"]["file"],
            *expected_file
        );
    }

    // 4. Single-query batch with 6 external candidates enforces inner BATCH_DEP_DEF_CONCURRENCY == 2.
    let mut single_batch_items = Vec::new();
    for i in 0..6 {
        let p = reg.join(format!("inner_cap_{i}.rs"));
        fs::write(&p, "pub struct InnerCap;\n").unwrap();
        let s = p.canonicalize().unwrap().display().to_string();
        single_batch_items.push(symbol_item("struct", "InnerCap", &s, 1, 12));
        mock.definition_delays_ms
            .lock()
            .unwrap()
            .insert((s.clone(), 1, 12), 25);
        mock.definitions.lock().unwrap().insert(
            (s.clone(), 1, 12),
            Ok(Some(LocationItem {
                file: s,
                line: 1,
                col: 12,
                preview: None,
            })),
        );
    }
    mock.search_results
        .lock()
        .unwrap()
        .insert("InnerCap".into(), single_batch_items);
    mock.semantic_peak.store(0, SeqCst);
    let inner_cap_batch: ContextBatchResponse = serde_json::from_value(
        c.call(
            "context.batch",
            json!({"queries": [{"kind": "references", "symbol": "InnerCap"}]}),
        )
        .await,
    )
    .unwrap();
    let inner_peak = mock.semantic_peak.swap(0, SeqCst);
    assert_eq!(
        inner_peak, 2,
        "expected single-query batch definition concurrency == 2, got {inner_peak}"
    );
    assert!(!inner_cap_batch.results[0].ok);
    assert_eq!(inner_cap_batch.results[0].candidates.len(), 6);

    // 5. More than 16 external matches must skip lsp.definition canonicalization.
    let mut many_items = Vec::new();
    for i in 0..17 {
        let p = reg.join(format!("many_{i}.rs"));
        fs::write(&p, "pub struct Many;\n").unwrap();
        let s = p.canonicalize().unwrap().display().to_string();
        many_items.push(symbol_item("struct", "Many", &s, 1, 12));
    }
    mock.search_results
        .lock()
        .unwrap()
        .insert("Many".into(), many_items);
    mock.definition_calls.store(0, SeqCst);
    let many_err = c
        .rpc("context.references", json!({"symbol": "Many"}))
        .await
        .error
        .unwrap();
    assert_eq!(
        mock.definition_calls.load(SeqCst),
        0,
        "17-candidate guard must skip lsp.definition"
    );
    assert!(many_err.message.contains("ambiguous symbol 'Many'"));
    assert_eq!(
        many_err.data.as_ref().unwrap()["candidates"]
            .as_array()
            .unwrap()
            .len(),
        10
    );

    // 6. Per-item panic isolation: a panicking slot fails in its own slot while siblings succeed.
    mock.panic_on_outline
        .lock()
        .unwrap()
        .insert("src/mod_1.rs".into());
    let panic_batch: ContextBatchResponse = serde_json::from_value(
        c.call(
            "context.batch",
            json!({"queries": [
                {"kind": "outline", "file": "src/mod_0.rs"},
                {"kind": "outline", "file": "src/mod_1.rs"},
                {"kind": "outline", "file": "src/mod_2.rs"},
            ]}),
        )
        .await,
    )
    .unwrap();
    mock.panic_on_outline.lock().unwrap().clear();
    assert_eq!(panic_batch.results.len(), 3);
    assert!(panic_batch.results[0].ok);
    assert!(!panic_batch.results[1].ok);
    assert!(
        panic_batch.results[1]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("simulated outline panic"),
        "{:?}",
        panic_batch.results[1]
    );
    assert!(panic_batch.results[2].ok);

    // 7. Resolution-to-execution staleness is rejected across outline, workspace search,
    // and file+line resolution when the file changes before execution.
    let stale_rel = "src/stale.rs";
    let stale_full = c.root.join(stale_rel);
    fs::write(&stale_full, "pub fn foo() {}\n").unwrap();
    mock.outline_items
        .lock()
        .unwrap()
        .push(symbol_item("function", "foo", stale_rel, 1, 8));
    mock.search_results.lock().unwrap().insert(
        "foo".into(),
        vec![symbol_item("function", "foo", stale_rel, 1, 8)],
    );

    // 7a. Outline-based resolution edited before positioned execution.
    mock.edit_after_outline
        .lock()
        .unwrap()
        .insert(stale_rel.into(), "pub fn bar() {}\n".into());
    let outline_stale = c
        .rpc(
            "context.references",
            json!({"file": stale_rel, "symbol": "foo"}),
        )
        .await
        .error
        .unwrap();
    assert!(
        outline_stale
            .message
            .contains("document changed during semantic query"),
        "{outline_stale:?}"
    );

    // 7b. Workspace-search resolution edited before sync/execution.
    fs::write(&stale_full, "pub fn foo() {}\n").unwrap();
    // Pre-sync stale.rs into Mock's document snapshot via outline so workspace_position sees a synced digest.
    c.call("context.outline", json!({"file": stale_rel})).await;
    mock.edit_after_search
        .lock()
        .unwrap()
        .insert("foo".into(), (stale_rel.into(), "pub fn baz() {}\n".into()));
    let ws_stale = c
        .rpc("context.references", json!({"symbol": "foo"}))
        .await
        .error
        .unwrap();
    assert!(
        ws_stale
            .message
            .contains("document changed during semantic query"),
        "{ws_stale:?}"
    );

    // 7b-2. Sibling syncs generation 2 (updating both disk and snapshot) during workspace/symbol:
    // the watermark captured before search detects the intervening sync even though disk == snapshot.
    fs::write(&stale_full, "pub fn foo() {}\n").unwrap();
    c.call("context.outline", json!({"file": stale_rel})).await;
    mock.sibling_sync_after_search
        .lock()
        .unwrap()
        .insert("foo".into(), (stale_rel.into(), "pub fn bar() {}\n".into()));
    let sibling_stale = c
        .rpc("context.references", json!({"symbol": "foo"}))
        .await
        .error
        .unwrap();
    assert!(
        sibling_stale
            .message
            .contains("document changed during semantic query"),
        "{sibling_stale:?}"
    );

    // 7b-3. Moved into `cold_batch_queries_reexports_and_missing_snapshots` so `src/unopened.rs`
    // is created before trust/watching and `search_api` call count is asserted directly.

    // 7c. File+line resolution edited deterministically after source_line_with_digest
    // and before positioned execution must reject via the carried content digest guard.
    fs::write(&stale_full, "pub fn foo() {}\n").unwrap();
    mock.edit_before_references
        .lock()
        .unwrap()
        .insert(stale_rel.into(), "pub fn qux() {}\n".into());
    let fl_stale = c
        .rpc(
            "context.references",
            json!({"file": stale_rel, "line": 1, "symbol": "foo"}),
        )
        .await
        .error
        .unwrap();
    assert!(
        fl_stale
            .message
            .contains("document changed during semantic query"),
        "{fl_stale:?}"
    );

    // 7d. Effects inspection propagates the resolved guard and rejects when A::run is
    // replaced by B::run at the same coordinates before inspect_effects executes.
    let fx_rel = "src/fx_target.rs";
    let fx_full = c.root.join(fx_rel);
    fs::write(&fx_full, "struct A;\nimpl A { fn run() {} }\n").unwrap();
    c.call("context.outline", json!({"file": fx_rel})).await;
    mock.search_results.lock().unwrap().insert(
        "run".into(),
        vec![SymbolItem {
            name: "run".into(),
            kind: "method".into(),
            file: fx_rel.into(),
            line: 2,
            col: 13,
            container: Some("impl A".into()),
            detail: None,
        }],
    );
    mock.edit_before_effects
        .lock()
        .unwrap()
        .insert(fx_rel.into(), "struct B;\nimpl B { fn run() {} }\n".into());
    let fx_stale = c
        .rpc("effects.inspect", json!({"symbol": "A::run"}))
        .await
        .error
        .unwrap();
    assert!(
        fx_stale
            .message
            .contains("document changed during semantic query"),
        "{fx_stale:?}"
    );

    fixture.stop().await;
}

#[tokio::test]
async fn cold_batch_queries_reexports_and_missing_snapshots() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;

    // Create all cold workspace files BEFORE granting trust so the watcher never pre-syncs them.
    for (rel, body) in [
        ("src/cold_a.rs", "pub fn cold_a() {}\n"),
        ("src/cold_b.rs", "pub fn cold_b() {}\n"),
        ("src/cold_c.rs", "pub fn cold_c() {}\n"),
        ("src/cold_dup.rs", "pub fn cold_dup() {}\n"),
        ("src/unopened.rs", "pub fn unopened_foo() {}\n"),
        ("src/color.rs", "pub struct Color;\n"),
        ("src/moved_color.rs", "pub struct MovedColor;\n"),
        (
            "src/split_color.rs",
            "pub struct SplitColor;\npub struct SplitColor2;\n",
        ),
        ("src/vanished.rs", "pub fn vanished() {}\n"),
    ] {
        fs::write(c.root.join(rel), body).unwrap();
    }
    c.trust().await;

    // 1. Cold batch with distinct unopened files overlapping concurrently (plus another file
    // opening during cold_a's confirmation search) must succeed with zero source edits.
    mock.search_results.lock().unwrap().insert(
        "cold_a".into(),
        vec![symbol_item("function", "cold_a", "src/cold_a.rs", 1, 8)],
    );
    mock.search_results.lock().unwrap().insert(
        "cold_b".into(),
        vec![symbol_item("function", "cold_b", "src/cold_b.rs", 1, 8)],
    );
    *mock.search_barrier.lock().unwrap() = Some((2, Arc::new(tokio::sync::Barrier::new(2))));
    mock.first_open_on_second_search
        .lock()
        .unwrap()
        .insert("cold_a".into(), "src/cold_c.rs".into());
    let cold_distinct: ContextBatchResponse = serde_json::from_value(
        c.call(
            "context.batch",
            json!({"queries": [
                {"kind": "references", "symbol": "cold_a"},
                {"kind": "references", "symbol": "cold_b"},
            ]}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(cold_distinct.results.len(), 2);
    assert!(
        cold_distinct.results[0].ok,
        "{:?}",
        cold_distinct.results[0]
    );
    assert!(
        cold_distinct.results[1].ok,
        "{:?}",
        cold_distinct.results[1]
    );

    // 2. Cold batch with duplicate symbol queries targeting the SAME unopened file overlapping
    // concurrently must also succeed with zero source edits.
    mock.search_results.lock().unwrap().insert(
        "cold_dup".into(),
        vec![symbol_item("function", "cold_dup", "src/cold_dup.rs", 1, 8)],
    );
    *mock.search_barrier.lock().unwrap() = Some((2, Arc::new(tokio::sync::Barrier::new(2))));
    let cold_dup: ContextBatchResponse = serde_json::from_value(
        c.call(
            "context.batch",
            json!({"queries": [
                {"kind": "references", "symbol": "cold_dup"},
                {"kind": "references", "symbol": "cold_dup"},
            ]}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(cold_dup.results.len(), 2);
    assert!(cold_dup.results[0].ok, "{:?}", cold_dup.results[0]);
    assert!(cold_dup.results[1].ok, "{:?}", cold_dup.results[1]);

    // 3. Previously unopened document edited before sync_files opens it: confirmation lookup
    // runs a second search_api("unopened_foo") against the synchronized overlay and rejects.
    mock.search_results.lock().unwrap().insert(
        "unopened_foo".into(),
        vec![symbol_item(
            "function",
            "unopened_foo",
            "src/unopened.rs",
            1,
            8,
        )],
    );
    mock.edit_after_search.lock().unwrap().insert(
        "unopened_foo".into(),
        (
            "src/unopened.rs".into(),
            "pub fn unopened_bar() {}\n".into(),
        ),
    );
    mock.drop_search_after_sync
        .lock()
        .unwrap()
        .insert("src/unopened.rs".into(), "unopened_foo".into());
    mock.search_call_counts.lock().unwrap().clear();
    let unopened_stale = c
        .rpc("context.references", json!({"symbol": "unopened_foo"}))
        .await
        .error
        .unwrap();
    assert!(
        unopened_stale
            .message
            .contains("document changed during semantic query"),
        "{unopened_stale:?}"
    );
    assert_eq!(
        mock.search_call_counts
            .lock()
            .unwrap()
            .get("unopened_foo")
            .copied(),
        Some(2),
        "unopened target must repeat workspace search once against the synchronized overlay"
    );

    // 4. External dependency re-export canonicalizing to an unopened workspace file succeeds on
    // cold lookup by reconfirming through its original dependency definition edge.
    let dep_dir = fixture.dir.join("registry/dep-0.1.0/src");
    fs::create_dir_all(&dep_dir).unwrap();
    let dep_lib = dep_dir.join("lib.rs");
    fs::write(&dep_lib, "pub use ws::Color;\npub use ws::MovedColor;\n").unwrap();
    let dep_lib_str = dep_lib.canonicalize().unwrap().display().to_string();
    mock.search_results.lock().unwrap().insert(
        "dep::Color".into(),
        vec![symbol_item("struct", "Color", &dep_lib_str, 1, 13)],
    );
    mock.definitions.lock().unwrap().insert(
        (dep_lib_str.clone(), 1, 13),
        Ok(Some(LocationItem {
            file: "src/color.rs".into(),
            line: 1,
            col: 12,
            preview: None,
        })),
    );
    mock.definition_calls.store(0, SeqCst);
    let cold_reexport = c
        .call("context.references", json!({"symbol": "dep::Color"}))
        .await;
    assert_eq!(cold_reexport["resolved"]["file"], "src/color.rs");
    assert_eq!(cold_reexport["resolved"]["line"], 1);
    assert_eq!(cold_reexport["resolved"]["col"], 12);
    assert_eq!(
        mock.definition_calls.load(SeqCst),
        2,
        "expected initial canonicalization plus cold reconfirmation via dep origin"
    );

    // 5. External dependency re-export to an unopened workspace file rejects if the reconfirmed
    // definition edge disappears after sync_files.
    mock.search_results.lock().unwrap().insert(
        "dep::MovedColor".into(),
        vec![symbol_item("struct", "MovedColor", &dep_lib_str, 2, 13)],
    );
    mock.definitions.lock().unwrap().insert(
        (dep_lib_str.clone(), 2, 13),
        Ok(Some(LocationItem {
            file: "src/moved_color.rs".into(),
            line: 1,
            col: 12,
            preview: None,
        })),
    );
    mock.drop_definition_after_first
        .lock()
        .unwrap()
        .insert((dep_lib_str, 2, 13));
    let moved_err = c
        .rpc("context.references", json!({"symbol": "dep::MovedColor"}))
        .await
        .error
        .unwrap();
    assert!(
        moved_err
            .message
            .contains("document changed during semantic query"),
        "{moved_err:?}"
    );

    // 5b. Multiple external re-exports collapsing onto the same unopened workspace file must ALL
    // be reconfirmed: if the second origin diverges after sync_files, reject rather than accepting
    // an ambiguous result based only on the first origin.
    let dep_a = fixture.dir.join("registry/dep_a-0.1.0/src");
    let dep_b = fixture.dir.join("registry/dep_b-0.1.0/src");
    fs::create_dir_all(&dep_a).unwrap();
    fs::create_dir_all(&dep_b).unwrap();
    let dep_a_lib = dep_a.join("lib.rs");
    let dep_b_lib = dep_b.join("lib.rs");
    fs::write(&dep_a_lib, "pub use ws::SplitColor;\n").unwrap();
    fs::write(&dep_b_lib, "pub use ws::SplitColor;\n").unwrap();
    let dep_a_str = dep_a_lib.canonicalize().unwrap().display().to_string();
    let dep_b_str = dep_b_lib.canonicalize().unwrap().display().to_string();
    mock.search_results.lock().unwrap().insert(
        "SplitColor".into(),
        vec![
            symbol_item("struct", "SplitColor", &dep_a_str, 1, 13),
            symbol_item("struct", "SplitColor", &dep_b_str, 1, 13),
        ],
    );
    mock.definitions.lock().unwrap().insert(
        (dep_a_str.clone(), 1, 13),
        Ok(Some(LocationItem {
            file: "src/split_color.rs".into(),
            line: 1,
            col: 12,
            preview: None,
        })),
    );
    mock.definitions.lock().unwrap().insert(
        (dep_b_str.clone(), 1, 13),
        Ok(Some(LocationItem {
            file: "src/split_color.rs".into(),
            line: 1,
            col: 12,
            preview: None,
        })),
    );
    mock.remap_definition_after_first.lock().unwrap().insert(
        (dep_b_str, 1, 13),
        LocationItem {
            file: "src/split_color.rs".into(),
            line: 2,
            col: 12,
            preview: None,
        },
    );
    mock.definition_calls.store(0, SeqCst);
    let split_err = c
        .rpc("context.references", json!({"symbol": "SplitColor"}))
        .await
        .error
        .unwrap();
    assert!(
        split_err
            .message
            .contains("document changed during semantic query"),
        "{split_err:?}"
    );
    assert_eq!(
        mock.definition_calls.load(SeqCst),
        4,
        "expected 2 initial canonicalizations plus 2 cold reconfirmations for both collapsed origins"
    );

    // 6. When the backend supports watermarks/snapshots yet a file has no synced snapshot after
    // sync_files (e.g. disappeared during sync), workspace_position must reject rather than
    // falling back to an unguarded disk digest.
    mock.search_results.lock().unwrap().insert(
        "vanished".into(),
        vec![symbol_item("function", "vanished", "src/vanished.rs", 1, 8)],
    );
    mock.drop_snapshot_on_sync
        .lock()
        .unwrap()
        .insert("src/vanished.rs".into());
    let vanished_err = c
        .rpc("context.references", json!({"symbol": "vanished"}))
        .await
        .error
        .unwrap();
    assert!(
        vanished_err
            .message
            .contains("document changed during semantic query"),
        "{vanished_err:?}"
    );

    fixture.stop().await;
}
