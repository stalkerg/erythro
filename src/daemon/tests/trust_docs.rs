use super::*;

#[tokio::test]
async fn trust_is_canonical_persistent_and_required_for_all_execution() {
    let mut fixture = Fixture::launch(25).await;
    let c = fixture.client.clone();
    for method in ["workspace.overview", "workspace.status"] {
        assert_eq!(c.call(method, json!({})).await["trusted"], false);
    }
    for params in [json!({}), json!({"min_level":"L1"})] {
        let blocked = c.check(params).await;
        assert_eq!(blocked["status"], "untrusted_workspace");
        assert_eq!(blocked["authoritative"], false);
    }
    for method in ["tests.run", "context.outline"] {
        let response = c.rpc(method, json!({"path":"src/lib.rs"})).await;
        assert_eq!(response.error.unwrap().code, -32002);
    }
    c.edit("changed");
    sleep(Duration::from_millis(75)).await;
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert_eq!(fixture.mock.checks(), 0);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());

    let alias = fixture.dir.join("alias");
    symlink(&c.root, &alias).unwrap();
    let trust = c.call("workspace.trust", json!({"root":alias})).await;
    assert_eq!(trust["root"], json!(c.root));
    let roots: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(&fixture.config.trust_file).unwrap()).unwrap();
    assert_eq!(roots, std::slice::from_ref(&c.root));
    assert_eq!(c.check(json!({})).await["status"], "ok");
    fixture.stop().await;
    fixture.start().await;
    let overview = c
        .call("workspace.overview", json!({"cwd":c.root.join("src")}))
        .await;
    assert_eq!(overview["trusted"], true);
    assert_eq!(overview["toolchain_identity"]["rustc_version"], "mock");

    fixture.mock.hold.store(true, SeqCst);
    assert_eq!(c.check(json!({"wait_ms":10})).await["status"], "timeout");
    eventually(|| fixture.mock.checks() == 2).await;
    c.call("workspace.trust", json!({"trusted":false})).await;
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(c.check(json!({})).await["status"], "untrusted_workspace");
    c.edit("after revoke");
    sleep(Duration::from_millis(75)).await;
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn workspace_reports_live_semantic_progress_only_for_trusted_sessions() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let mock = &fixture.mock;
    let methods = ["workspace.status", "workspace.overview"];
    let progress = SemanticProgress {
        stage: Some("Indexing".into()),
        message: Some("crate 3/4".into()),
        percentage: Some(75),
        active_tasks: 1,
        quiescent: Some(false),
        health: Some("ok".into()),
        elapsed_ms: 1234,
    };
    *mock.lsp_state.lock().unwrap() = SemanticState::Loading;
    *mock.lsp_progress.lock().unwrap() = Some(progress.clone());
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert_eq!(response["trusted"], false);
        assert!(response.get("semantic_progress").is_none());
    }
    assert!(mock.progress_calls.lock().unwrap().is_empty());

    c.trust().await;
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert_eq!(response["semantic_progress"], json!(progress));
    }
    let id = worktree_id_for_path(&c.root);
    assert_eq!(*mock.progress_calls.lock().unwrap(), [id.clone(), id]);
    *mock.lsp_progress.lock().unwrap() = None;
    for method in methods {
        let response = c.call(method, json!({})).await;
        assert!(response.get("semantic_progress").is_none());
    }
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

fn prewarm_config() -> DaemonConfig {
    DaemonConfig {
        prewarm_semantic: true,
        debounce_ms: NO_SPECULATION,
        auto_trust: false,
        trusted_dirs: vec![],
        ..Default::default()
    }
}

#[tokio::test]
async fn prefix_trust_does_not_open_a_manifestless_monorepo() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = &fixture.client;
    let root = fixture.dir.join("monorepo");
    fs::create_dir_all(root.join(".git")).unwrap();
    let apirs = Fixture::client(&root, "services/apirs", &c.socket);
    Fixture::client(&root, "services/pcirs", &c.socket);
    let grant = c
        .call(
            "workspace.trust",
            json!({"root": root, "prefix": true, "trusted": true}),
        )
        .await;
    assert_eq!(grant["trusted"], true);

    let expected = format!(
        r#"No Cargo.toml found at {}. Pass root (e.g. "services/apirs", "services/pcirs"). File paths are relative to the selected root."#,
        root.display()
    );
    for (method, mut params) in [
        ("workspace.status", json!({})),
        ("workspace.overview", json!({"root": root})),
        ("diagnostics.get", json!({})),
        ("tests.run", json!({})),
        (
            "context.outline",
            json!({"file": "services/apirs/src/lib.rs"}),
        ),
        (
            "context.batch",
            json!({"queries": [{"kind": "outline", "path": "services/pcirs/src/lib.rs"}]}),
        ),
        ("verify.discover", json!({})),
        ("verify.run", json!({"kind": "miri"})),
        ("docs.crates", json!({})),
        ("docs.item", json!({"path": "pkg"})),
        ("docs.items", json!({"paths": ["pkg"]})),
        ("docs.search", json!({"query": "pkg"})),
        ("workspace.trust", json!({"root": root, "trusted": true})),
    ] {
        params["cwd"] = json!(root);
        let err = c.rpc(method, params).await.error.unwrap();
        assert_eq!(err.message, expected, "{method}");
    }
    let capabilities = c.call("docs.capabilities", json!({"cwd": root})).await;
    assert_eq!(capabilities["trusted"], false);
    assert_eq!(capabilities["erythro_version"], "mock");
    assert!(fixture.docs.take_call()["root"].is_null());
    let mock = &fixture.mock;
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);
    assert_eq!(mock.pss_samples.load(SeqCst), 0);
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert!(mock.scans.lock().unwrap().is_empty());
    assert_eq!(mock.checks(), 0);

    let status = c
        .call("workspace.status", json!({"cwd": root, "root": apirs.root}))
        .await;
    assert_eq!(status["root"], json!(apirs.root));
    assert_eq!(status["trusted"], true);
    eventually(|| mock.lsp_starts.load(SeqCst) == 1).await;
    fixture.stop().await;
    // Shutdown stops one worker per watch session, even if prewarm never ran.
    assert_eq!(fixture.mock.lsp_stop.load(SeqCst), 1);
}

#[tokio::test]
async fn single_workspace_trust_requires_a_regular_manifest() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = &fixture.client;
    let manifest = c.root.join("Cargo.toml");
    fs::remove_file(&manifest).unwrap();
    for is_directory in [false, true] {
        if is_directory {
            fs::create_dir(&manifest).unwrap();
        }
        let err = c.rpc("workspace.trust", json!({})).await.error.unwrap();
        assert_eq!(
            err.message,
            format!(
                "No Cargo.toml found at {} or its ancestors. Run inside a Cargo workspace or pass root.",
                c.root.display()
            )
        );
        assert!(!fixture.config.trust_file.exists());
    }
    fixture.stop().await;
    assert_eq!(fixture.mock.lsp_stop.load(SeqCst), 0);
}

#[tokio::test]
async fn explicit_member_roots_are_rejected_before_trust_or_tool_execution() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = &fixture.client;
    let member = Fixture::client(&c.root, "crates/first", &c.socket);
    fs::write(
        c.root.join("Cargo.toml"),
        "[ workspace ]\nmembers = ['crates/*', 'crates/first']\nexclude = ['crates/first']\n",
    )
    .unwrap();
    fs::write(
        member.root.join("Cargo.toml"),
        "[package]\nname = 'first'\ndescription = '''\n[workspace]\n'''\n",
    )
    .unwrap();
    // A nested .git directory and a literal member also listed in exclude
    // must not turn a package into an independent workspace.
    for method in [
        "workspace.trust",
        "workspace.status",
        "diagnostics.get",
        "docs.capabilities",
    ] {
        let err = member.rpc(method, json!({})).await.error.unwrap();
        assert!(err.message.contains("Cargo workspace root"), "{err:?}");
        assert!(
            err.message
                .contains(&format!("--root {}", c.root.display()))
        );
    }
    let nested = member
        .rpc("workspace.trust", json!({"root":member.root.join("src")}))
        .await;
    assert!(
        nested
            .error
            .unwrap()
            .message
            .contains(&format!("--root {}", c.root.display()))
    );
    assert!(!fixture.config.trust_file.exists());
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_package_workspace_is_checked_even_outside_the_ancestor_chain() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let parent = Fixture::client(&fixture.dir, "parent #1", &c.socket);
    for text in [
        "[package]\nname = 'first'\nworkspace = \"../parent #1\" # not an ancestor\n",
        "package.name = 'first'\npackage.workspace = '../parent #1'\n",
        "package = { name = 'first', authors = ['a', 'b'], workspace = '../parent #1' }\n",
    ] {
        fs::write(c.root.join("Cargo.toml"), text).unwrap();
        let error = c.rpc("workspace.trust", json!({})).await.error.unwrap();
        assert!(
            error.message.contains(&parent.root.display().to_string()),
            "{error:?}"
        );
    }
    assert!(!fixture.config.trust_file.exists());
    // Old grants can still be revoked without trusting the real workspace.
    fs::create_dir_all(fixture.config.trust_file.parent().unwrap()).unwrap();
    fs::write(&fixture.config.trust_file, json!([c.root]).to_string()).unwrap();
    assert!(c.rpc("diagnostics.get", json!({})).await.error.is_some());
    c.call("workspace.trust", json!({"trusted":false})).await;
    let roots: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(&fixture.config.trust_file).unwrap()).unwrap();
    assert!(roots.is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn excluded_packages_and_nested_workspaces_can_be_trusted_independently() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let excluded = Fixture::client(&c.root, "crates/alone #1", &c.socket);
    let nested = Fixture::client(&c.root, "nested", &c.socket);
    fs::write(
        c.root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\n 'other', # comment\n \"crates/alone #1\",\n]\n",
    )
    .unwrap();
    fs::write(
        excluded.root.join("Cargo.toml"),
        "[package]\nname='alone'\n",
    )
    .unwrap();
    for independent in [&excluded, &nested] {
        independent.trust().await;
        assert_eq!(independent.check(json!({})).await["status"], "ok");
    }
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_during_prewarm_stops_before_toolchain_resolution() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.pss_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| mock.pss_samples.load(SeqCst) == 1).await;
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    mock.pss_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_during_startup_reaps_the_late_worker_without_a_pull() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.lsp_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    mock.lsp_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);
    fixture.stop().await;
}

#[tokio::test]
async fn prewarm_runs_in_background_only_on_trust_and_reopening_a_trusted_tree() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let c = fixture.client.clone();
    let mock = fixture.mock.clone();
    assert_eq!(
        c.call("workspace.status", json!({})).await["trusted"],
        false
    );
    assert_eq!(mock.pss_samples.load(SeqCst), 0);
    assert_eq!(mock.tools.load(SeqCst), 0);
    assert_eq!(mock.lsp_starts.load(SeqCst), 0);

    // Both RPCs must finish even while the worker is starting.
    mock.lsp_hold.send_replace(true);
    c.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    c.trust().await;
    mock.lsp_hold.send_replace(false);
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Ready).await;
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    assert_eq!(mock.pss_samples.load(SeqCst), 1);
    fixture.stop().await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);

    fixture.start().await;
    assert_eq!(c.call("workspace.status", json!({})).await["trusted"], true);
    eventually(|| mock.lsp_starts.load(SeqCst) == 2).await;
    // A normal status pull must not restart a worker reaped while idle.
    *mock.lsp_state.lock().unwrap() = SemanticState::Stopped;
    c.call("workspace.status", json!({})).await;
    assert_eq!(mock.lsp_starts.load(SeqCst), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn prewarm_respects_memory_and_worker_budgets_before_resolving_tools() {
    // The mock reports 11 MiB, above the first budget and at the second threshold.
    for budget in [12, 15] {
        let mut fixture = Fixture::launch_with(DaemonConfig {
            max_pss_mb: budget,
            ..prewarm_config()
        })
        .await;
        fixture.client.trust().await;
        eventually(|| fixture.mock.pss_samples.load(SeqCst) == 1).await;
        assert_eq!(fixture.mock.tools.load(SeqCst), 0);
        assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
        fixture.stop().await;
    }
    let mut fixture = Fixture::launch_with(DaemonConfig {
        max_semantic_workers: 0,
        ..prewarm_config()
    })
    .await;
    fixture.client.trust().await;
    fixture.stop().await;
    assert_eq!(fixture.mock.pss_samples.load(SeqCst), 0);
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
}

#[tokio::test]
async fn revocation_during_prewarm_stops_even_a_late_worker() {
    let mut fixture = Fixture::launch_with(prewarm_config()).await;
    let mock = &fixture.mock;
    mock.lsp_hold.send_replace(true);
    fixture.client.trust().await;
    eventually(|| *mock.lsp_state.lock().unwrap() == SemanticState::Loading).await;
    fixture
        .client
        .call("workspace.trust", json!({"trusted":false}))
        .await;
    assert_eq!(mock.lsp_stop.load(SeqCst), 1);
    // Simulate ensure_started publishing a worker after the first stop.
    mock.lsp_hold.send_replace(false);
    eventually(|| mock.lsp_stop.load(SeqCst) == 2).await;
    assert_eq!(*mock.lsp_state.lock().unwrap(), SemanticState::Stopped);
    assert_eq!(mock.lsp_starts.load(SeqCst), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn docs_capabilities_never_probes_cargo_without_a_trusted_manifest() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    // An old grant must not turn a directory back into a Cargo workspace.
    let outside = Fixture::client(&fixture.dir, "outside", &c.socket);
    outside.trust().await;
    fs::remove_file(outside.root.join("Cargo.toml")).unwrap();
    for (cwd, root) in [
        (c.root.join("src"), Some(&c.root)),
        (outside.root.clone(), None),
        (outside.root.join("missing"), None),
    ] {
        let response = c
            .call(
                "docs.capabilities",
                json!({"cwd": cwd, "env": {"CC": "clang"}, "include_self": false}),
            )
            .await;
        assert_eq!(response["trusted"], false);
        assert_eq!(response["revision_id"], 0);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": "docs.capabilities", "root": root, "env": {"CC": "clang"},
                "toolchain": null,
                "args": {"trusted": false, "include_self": false, "include_rust": true},
            })
        );
    }
    let status = outside.rpc("workspace.status", json!({})).await;
    assert!(status.error.unwrap().message.contains("No Cargo.toml"));
    let revoked = outside
        .call("workspace.trust", json!({"trusted": false}))
        .await;
    assert_eq!(revoked["trusted"], false);
    let roots: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(&fixture.config.trust_file).unwrap()).unwrap();
    assert!(roots.is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn workspace_status_warns_only_on_missing_or_mismatched_client_version() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;

    let matching = c
        .call(
            "workspace.status",
            json!({"client_version": env!("CARGO_PKG_VERSION")}),
        )
        .await;
    assert!(matching.get("version_warning").is_none(), "{matching}");

    let mismatched = c
        .call("workspace.status", json!({"client_version": "0.7.1"}))
        .await;
    let warn = mismatched["version_warning"].as_str().unwrap();
    assert!(
        warn.contains("0.7.1") && warn.contains(env!("CARGO_PKG_VERSION")),
        "{warn}"
    );

    let legacy = c.call("workspace.status", json!({})).await;
    let legacy_warn = legacy["version_warning"].as_str().unwrap();
    assert!(
        legacy_warn.contains(env!("CARGO_PKG_VERSION")) && legacy_warn.contains("older"),
        "{legacy_warn}"
    );

    fixture.stop().await;
}

#[tokio::test]
async fn trusted_docs_capabilities_resolves_the_toolchain_and_stamps_each_snapshot() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    for revision in 1..=2 {
        c.edit(&format!("revision {revision}"));
        let include_rust = revision == 1;
        let response = c
            .call(
                "docs.capabilities",
                json!({"cwd": c.root.join("src"), "env": {"CC": "clang"}, "include_rust": include_rust}),
            )
            .await;
        assert_eq!(response["trusted"], true);
        assert_eq!(response["revision_id"], revision);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": "docs.capabilities", "root": c.root, "env": {"CC": "clang"},
                "toolchain": mock_toolchain(),
                "args": {"trusted": true, "include_self": true, "include_rust": include_rust},
            })
        );
    }
    c.call("workspace.trust", json!({"trusted": false})).await;
    let revoked = c.call("docs.capabilities", json!({})).await;
    assert_eq!(revoked["trusted"], false);
    assert_eq!(revoked["revision_id"], 0);
    assert!(fixture.docs.take_call()["toolchain"].is_null());
    assert_eq!(fixture.mock.tools.load(SeqCst), 2);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 2);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn docs_queries_require_trust_and_forward_arguments_at_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let requests = [
        (
            "docs.crates",
            json!({"include_deps": false, "include_std": true}),
        ),
        (
            "docs.item",
            json!({"path": "pkg::Thing", "max_children": 3, "include_full_docs": true}),
        ),
        (
            "docs.items",
            json!({"paths": ["pkg::Thing", "pkg::Other"], "max_children": 4, "include_full_docs": true}),
        ),
        (
            "docs.search",
            json!({
                "query": "sender", "crate_name": "std", "include_deps": false,
                "include_std": true, "limit": 7,
            }),
        ),
    ];
    for (method, args) in &requests {
        let error = c.rpc(method, args.clone()).await.error.unwrap();
        assert_eq!(error.code, -32002);
        assert!(error.message.starts_with("untrusted_workspace"));
    }
    assert!(fixture.docs.calls.lock().unwrap().is_empty());
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);

    c.trust().await;
    for (index, (method, args)) in requests.into_iter().enumerate() {
        c.edit(method);
        let mut params = args.clone();
        params["env"] = json!({"CC": "clang"});
        params["cwd"] = json!(c.root.join("src"));
        let response = c.call(method, params).await;
        assert_eq!(response["revision_id"], index + 1);
        assert_eq!(
            fixture.docs.take_call(),
            json!({
                "method": method, "root": c.root, "env": {"CC": "clang"},
                "toolchain": mock_toolchain(), "args": args,
            })
        );
    }
    c.call("docs.crates", json!({"include_std": false})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"include_deps": true, "include_std": false})
    );
    c.call("docs.item", json!({"path": "pkg"})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"path": "pkg", "max_children": 60, "include_full_docs": false})
    );
    let batch = c.call("docs.items", json!({"paths":["foo","bar"]})).await;
    assert_eq!(batch["revision_id"], 4);
    assert_eq!(
        batch["items"],
        json!([
            {"path":"foo", "found":false, "note":"mock miss"},
            {"path":"bar", "found":false, "note":"mock miss"}
        ])
    );
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({"paths":["foo","bar"], "max_children":60, "include_full_docs":false})
    );
    c.call("docs.search", json!({"query": "send"})).await;
    assert_eq!(
        fixture.docs.take_call()["args"],
        json!({
            "query": "send", "crate_name": null, "include_deps": true,
            "include_std": false, "limit": 20,
        })
    );
    assert_eq!(fixture.mock.tools.load(SeqCst), 8);
    assert_eq!(fixture.mock.scans.lock().unwrap().len(), 8);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn watcher_invalidates_docs_without_a_client_pull() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    c.call("docs.item", json!({"path": "pkg"})).await;
    c.edit("new docs");
    let path = c.root.join("src/lib.rs");
    eventually(|| {
        fixture
            .docs
            .invalidations
            .lock()
            .unwrap()
            .iter()
            .any(|(root, paths)| *root == c.root && paths.contains(&path))
    })
    .await;
    fixture.stop().await;
}

#[tokio::test]
async fn explicit_edits_invalidate_only_distinct_workspace_docs_inputs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    c.check(json!({"touched_paths": [
        "src/deleted.rs", "Cargo.lock", "member/Cargo.toml", c.root.join("Cargo.lock"),
        "README.md", "../another.rs", fixture.dir.join("another.rs"),
    ]}))
    .await;
    assert_eq!(
        *fixture.docs.invalidations.lock().unwrap(),
        [(
            c.root.clone(),
            vec![
                c.root.join("Cargo.lock"),
                c.root.join("member/Cargo.toml"),
                c.root.join("src/deleted.rs"),
            ]
        )]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn docs_pull_revalidates_a_changed_snapshot_even_without_watcher_hints() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({"path": "pkg"});
    c.trust().await;
    assert_eq!(c.call("docs.item", params.clone()).await["revision_id"], 1);
    c.call("workspace.trust", json!({"trusted": false})).await;
    c.edit("edited while the watcher was stopped");
    c.trust().await;
    assert_eq!(c.call("docs.item", params).await["revision_id"], 2);
    assert_eq!(
        *fixture.docs.invalidations.lock().unwrap(),
        [(c.root.clone(), vec![])]
    );
    fixture.stop().await;
}
