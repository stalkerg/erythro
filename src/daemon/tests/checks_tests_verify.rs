use super::*;

#[tokio::test]
async fn speculative_checks_debounce_ignore_outputs_and_wait_for_git() {
    let mut fixture = Fixture::launch(35).await;
    let c = &fixture.client;
    let params = json!({"env":{"CC":"clang"}});
    c.call("workspace.trust", params.clone()).await;
    for name in [".git", "target", ".erythro", "src/target"] {
        let ignored = c.root.join(name);
        fs::create_dir_all(&ignored).unwrap();
        fs::write(ignored.join("ignored.rs"), "ignored").unwrap();
    }
    sleep(Duration::from_millis(110)).await;
    assert_eq!(fixture.mock.checks(), 0);
    let lock = c.root.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    for index in 0..10 {
        c.edit(&format!("edit {index}"));
    }
    sleep(Duration::from_millis(110)).await;
    assert_eq!(fixture.mock.checks(), 0);
    fs::remove_file(lock).unwrap();
    eventually(|| fixture.mock.checks() == 1).await;
    c.idle().await;
    let cached = c.check(params).await;
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["authoritative"], true);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    let check = fixture.mock.checks.lock().unwrap()[0].clone();
    assert_eq!(check.spec.command, CheckCommand::Check);
    assert_eq!(check.spec.lockfile_mode, LockfileMode::Locked);
    assert_eq!(check.env["CC"], "clang");
    assert!(check.spec.workspace);
    assert!(
        fixture
            .mock
            .scans
            .lock()
            .unwrap()
            .iter()
            .any(|paths| paths.contains(&c.root.join("src/lib.rs")))
    );
    fixture.stop().await;
}

#[tokio::test]
async fn external_revocation_stops_speculation_and_drains_active_jobs_without_a_pull() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    let mock = &fixture.mock;
    mock.hold.store(true, SeqCst);
    c.check(json!({"wait_ms":10})).await;
    eventually(|| mock.active_jobs.load(SeqCst) > 0).await;
    let tools = mock.tools.load(SeqCst);
    fs::write(&fixture.config.trust_file, b"[]\n").unwrap();
    c.edit("trigger speculative check");
    eventually(|| mock.lsp_stop.load(SeqCst) == 1).await;
    assert_eq!(mock.cancelled.load(SeqCst), 1);
    assert_eq!(mock.active_jobs.load(SeqCst), 0);
    assert_eq!(mock.tools.load(SeqCst), tools);
    assert_eq!(mock.checks(), 1);
    fixture.stop().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn future_mtime_does_not_supersede_subsequent_checks() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    let file = fs::File::open(c.root.join("src/lib.rs")).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    // Wait for the FSEvents notification before starting the next check.
    eventually(|| fixture.mock.checks() > 0).await;
    c.idle().await;
    assert_eq!(c.check(json!({"force_refresh":true})).await["status"], "ok");
    fixture.stop().await;
}

#[tokio::test]
async fn deny_warnings_changes_the_compiler_flags_and_the_cached_spec() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    for command in ["check", "clippy"] {
        let base = c.check(json!({"command":command})).await;
        let params = json!({"command":command, "deny_warnings":true});
        let strict = c.check(params.clone()).await;
        assert_eq!(strict["from_cache"], false);
        assert_ne!(base["check_spec_id"], strict["check_spec_id"]);
        let mut spec = fixture
            .mock
            .checks
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .spec
            .clone();
        assert_eq!(spec.compiler_flags, ["-Dwarnings"]);
        assert_eq!(strict["check_spec_id"], spec.id());
        spec.compiler_flags.clear();
        assert_eq!(base["check_spec_id"], spec.id());
        assert_eq!(c.check(params).await["job_id"], strict["job_id"]);
        assert_eq!(
            c.check(json!({"command":command})).await["job_id"],
            base["job_id"]
        );
    }
    fixture.stop().await;
}

#[tokio::test]
async fn cache_and_force_refresh_are_exact_per_spec_and_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let base = c.check(json!({})).await;
    assert_eq!(base["from_cache"], false);
    assert_eq!(base["source"], "L2");
    let variants = [
        json!({"command":"clippy"}),
        json!({"features":["a"]}),
        json!({"no_default_features":true}),
        json!({"target_kinds":"tests"}),
        json!({"all_targets":true}),
        json!({"target_triple":"host"}),
        json!({"packages":["leaf"]}),
        json!({"workspace":false}),
        json!({"env":{"RUSTFLAGS":"-Dwarnings"}}),
        json!({"lockfile_mode":"frozen"}),
    ];
    for params in &variants {
        let result = c.check(params.clone()).await;
        assert_eq!(result["from_cache"], false, "{params}");
        assert_ne!(result["check_spec_id"], base["check_spec_id"]);
        assert_eq!(c.check(params.clone()).await["from_cache"], true);
    }
    assert_eq!(fixture.mock.checks(), variants.len() + 1);
    assert_eq!(c.check(json!({})).await["job_id"], base["job_id"]);
    let refresh = c.check(json!({"force_refresh":true})).await;
    assert_eq!(refresh["from_cache"], false);
    assert_ne!(refresh["job_id"], base["job_id"]);
    c.edit("error:new");
    let next = c.check(json!({"touched_paths":["src/lib.rs"]})).await;
    assert_ne!(next["current_revision"], base["current_revision"]);
    assert_eq!(next["from_cache"], false);
    assert_eq!(next["status"], "failed");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_edit_supersedes_a_green_check_without_poisoning_the_cache() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.edit("error:changed");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    let old = running.await.unwrap().result.unwrap();
    assert_eq!(old["status"], "superseded");
    assert_eq!(old["authoritative"], false);
    assert_ne!(old["current_revision"], old["requested_revision"]);
    let new = c.check(json!({})).await;
    assert_eq!(new["requested_revision"], old["current_revision"]);
    assert_eq!(new["from_cache"], false);
    assert_eq!(new["status"], "failed");
    assert_eq!(new["summary"]["errors"], 1);
    assert_eq!(c.check(json!({})).await["from_cache"], true);
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn retry_superseded_is_opt_in_and_checks_the_new_revision() {
    for retry in [false, true] {
        let mut fixture = Fixture::launch(NO_SPECULATION).await;
        let c = &fixture.client;
        c.edit("error:old");
        c.trust().await;
        fixture.mock.hold.store(true, SeqCst);
        let running = c.start(
            "diagnostics.get",
            json!({"retry_superseded":retry, "touched_paths":["src/deleted.rs"]}),
        );
        eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
        c.edit("warning:updated");
        fixture.mock.hold.store(false, SeqCst);
        fixture.mock.permits.add_permits(1);
        let result = running.await.unwrap().result.unwrap();
        assert_eq!(result["current_revision"], 2);
        if retry {
            assert_eq!(result["status"], "ok");
            assert_eq!(result["authoritative"], true);
            assert_eq!(result["requested_revision"], 2);
            assert_eq!(result["diagnostics"][0]["message"], "updated");
            assert_eq!(fixture.mock.checks(), 2);
            // A deleted path is not retained in the observed file set.
            let deleted = PathBuf::from("src/deleted.rs");
            let scans = fixture.mock.scans.lock().unwrap();
            assert!(scans.iter().all(|paths| paths.contains(&deleted)));
        } else {
            assert_eq!(result["status"], "superseded");
            assert_eq!(result["authoritative"], false);
            assert_eq!(result["requested_revision"], 1);
            assert_eq!(fixture.mock.checks(), 1);
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn retry_superseded_stops_after_a_second_overlapping_edit() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("diagnostics.get", json!({"retry_superseded":true}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.edit("first edit");
    fixture.mock.permits.add_permits(1);
    eventually(|| fixture.mock.checks() == 2).await;
    c.edit("error:second edit");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    let result = running.await.unwrap().result.unwrap();
    assert_eq!(result["status"], "superseded");
    assert_eq!(result["authoritative"], false);
    assert_eq!(result["requested_revision"], 2);
    assert_eq!(result["current_revision"], 3);
    assert_eq!(
        result["job_id"],
        fixture.mock.checks.lock().unwrap()[1].job_id
    );
    assert_eq!(fixture.mock.checks(), 2);
    fixture.stop().await;
}

#[tokio::test]
async fn retry_superseded_skips_short_budgets_and_reports_retry_timeout() {
    for (wait_ms, status, attempts) in [(149, "superseded", 1), (500, "timeout", 2)] {
        let mut fixture = Fixture::launch(NO_SPECULATION).await;
        let c = &fixture.client;
        c.trust().await;
        fixture.mock.hold.store(true, SeqCst);
        let running = c.start(
            "diagnostics.get",
            json!({"retry_superseded":true, "wait_ms":wait_ms}),
        );
        eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
        c.edit("changed");
        // Release only the superseded job. A retry must time out on its own ticket.
        fixture.mock.permits.add_permits(1);
        let result = running.await.unwrap().result.unwrap();
        assert_eq!(result["status"], status);
        assert_eq!(result["authoritative"], false);
        assert_eq!(fixture.mock.checks(), attempts);
        assert_eq!(result["requested_revision"], attempts);
        assert_eq!(result["current_revision"], 2);
        assert_eq!(
            result["job_id"],
            fixture.mock.checks.lock().unwrap()[attempts - 1].job_id
        );
        fixture.stop().await;
    }
}

#[tokio::test]
async fn diagnostic_diff_uses_full_same_spec_history_before_filtering() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:old\nwarning:kept");
    c.trust().await;
    let prev = c.check(json!({"limit":0})).await;
    assert_eq!(prev["diagnostics"], json!([]));
    c.edit("warning:kept\nwarning:new\nerror:beta\nerror:alpha");
    let params =
        json!({"diff_from_revision":prev["requested_revision"],"severity":"error","limit":1});
    let result = c.check(params.clone()).await;
    assert_eq!(
        result["summary"],
        json!({
            "errors":2, "warnings":2, "total_before_limit":2, "truncated":true,
            "added_since_diff":3, "resolved_since_diff":1,
        })
    );
    assert_eq!(result["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(result["diagnostics"][0]["message"], "alpha");
    assert_eq!(c.check(params).await["summary"], result["summary"]);
    let clippy = c
        .check(json!({"command":"clippy","diff_from_revision":prev["requested_revision"]}))
        .await;
    assert!(clippy["summary"]["resolved_since_diff"].is_null());
    assert_eq!(clippy["diagnostics"].as_array().unwrap().len(), 4);
    fixture.stop().await;
}

#[tokio::test]
async fn build_failures_and_test_runs_retain_their_own_log_tails() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("build.fail");
    c.trust().await;
    let failed = c.check(json!({})).await;
    assert_eq!(failed["status"], "build_error");
    assert_eq!(failed["build_error"]["kind"], "build_script");
    let latest = c.call("build.logs", json!({"tail_lines":2})).await;
    assert_eq!(latest["stderr_tail"], "second\nbuild.rs failed");
    assert_eq!(latest["exit_code"], 101);
    let tests = c
        .call(
            "tests.run",
            json!({
                "touched_paths":["src/lib.rs"],"filter":"smoke","features":["extra"],
                "include_doctests":true,"timeout_ms":101,"env":{"CC":"gcc"}
            }),
        )
        .await;
    assert_eq!(tests["summary"]["passed"], 1);
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.spec.command, CheckCommand::Test);
    assert_eq!(request.spec.features, ["extra"]);
    assert_eq!(request.lane.purpose, LanePurpose::L3Test);
    assert_eq!(request.env["CC"], "gcc");
    assert_eq!(request.mode, TestRunMode::Filter);
    assert_eq!(request.timeout_ms, Some(101));
    assert!(request.include_doctests);
    assert_eq!(
        c.call("build.logs", json!({})).await["job_id"],
        tests["job_id"]
    );
    let log = c
        .call(
            "build.logs",
            json!({"job_id":failed["job_id"],"tail_lines":1}),
        )
        .await;
    assert_eq!(log["stderr_tail"], "build.rs failed");
    assert_eq!(log["stdout_tail"], "finish");
    let status = c.call("workspace.status", json!({})).await;
    assert_eq!(status["disk_mb"], 24);
    assert_eq!(status["total_pss_mb"], 11);
    fixture.stop().await;
}

#[tokio::test]
async fn verification_requires_trust_and_discovery_stamps_the_synced_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let params = json!({
        "cwd": c.root.join("src"), "packages":["base","bindings"], "env":{"CC":"clang"}
    });
    let blocked = c.rpc("verify.discover", params.clone()).await;
    assert_eq!(blocked.error.unwrap().code, -32002);
    let run = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(run["status"], "untrusted_workspace");
    assert_eq!(run["kind"], "miri");
    assert_eq!(run["tool"], "miri");
    assert_eq!(run["revision_id"], 0);
    assert!(run["job_id"].is_null());
    assert!(fixture.mock.scans.lock().unwrap().is_empty());
    assert_eq!(fixture.mock.tools.load(SeqCst), 0);
    assert!(fixture.mock.discoveries.lock().unwrap().is_empty());
    assert!(fixture.mock.verifications.lock().unwrap().is_empty());

    c.trust().await;
    assert_eq!(c.call("verify.discover", json!({})).await["revision_id"], 1);
    c.edit("new harness");
    let found = c.call("verify.discover", params).await;
    assert_eq!(found["revision_id"], 2);
    assert_eq!(found["harnesses"][0]["kind"], "proptest");
    assert_eq!(found["harnesses"][0]["name"], "roundtrip");
    assert_eq!(found["miri_candidate_packages"], json!(["base"]));
    assert_eq!(found["ffi_excluded_packages"], json!(["bindings"]));
    let request = fixture.mock.discoveries.lock().unwrap()[1].clone();
    assert_eq!(request.ctx.root.as_ref(), Some(&c.root));
    assert_eq!(request.ctx.env["CC"], "clang");
    assert_eq!(request.packages, ["base", "bindings"]);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn verification_uses_an_uncached_lane_and_keeps_logs_and_affected_hints() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = fixture.client.clone();
    c.trust().await;
    let check = c.check(json!({"env":{"CC":"clang"}})).await;
    let params = json!({
        "kind":"harness", "harness_kind":"proptest", "target":"roundtrip",
        "cases":256, "packages":["base"], "timeout_ms":5000,
        "touched_paths":["src/lib.rs"], "env":{"CC":"clang"}
    });
    let result = c.call("verify.run", params.clone()).await;
    assert_eq!(result["revision_id"], check["requested_revision"]);
    assert_eq!(result["status"], "passed");
    assert_eq!(result["kind"], "harness");
    assert_eq!(result["tool"], "mock-verifier");
    assert_eq!(result["summary"]["passed"], 1);
    let request = fixture.mock.verifications.lock().unwrap()[0].clone();
    assert_eq!(request.root, c.root);
    assert_eq!(request.job_id, result["job_id"]);
    assert_eq!(request.lane.purpose, LanePurpose::L4Verify);
    assert_eq!(request.lane.worktree_id, worktree_id_for_path(&c.root));
    let check_lane = fixture.mock.checks.lock().unwrap()[0].lane.clone();
    assert_eq!(request.lane.toolchain_id, check_lane.toolchain_id);
    assert_eq!(request.env["CC"], "clang");
    assert_eq!(request.params.harness_kind, Some(HarnessKind::Proptest));
    assert_eq!(request.params.target.as_deref(), Some("roundtrip"));
    assert_eq!(request.params.cases, Some(256));
    assert_eq!(request.params.packages, ["base"]);
    assert_eq!(request.params.timeout_ms, Some(5000));
    let again = c.call("verify.run", params).await;
    assert_ne!(again["job_id"], result["job_id"]);
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 2);
    assert!(fixture.mock.tests.lock().unwrap().is_empty());
    let cached = c.check(json!({"env":{"CC":"clang"}})).await;
    assert_eq!(cached["from_cache"], true);
    assert_eq!(cached["job_id"], check["job_id"]);
    assert_eq!(fixture.mock.checks(), 1);

    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(
        fixture.mock.selections.lock().unwrap()[0]
            .paths
            .contains(&PathBuf::from("src/lib.rs"))
    );
    let log = c
        .call(
            "build.logs",
            json!({"job_id":result["job_id"],"tail_lines":1}),
        )
        .await;
    assert_eq!(log["command"], "mock-verifier");
    assert_eq!(log["stdout_tail"], "finish verification");
    assert_eq!(log["exit_code"], 0);
    let status = c.call("workspace.status", json!({})).await;
    assert_eq!(status["disk_mb"], 36);
    assert_eq!(status["lane_states"].as_array().unwrap().len(), 3);

    // The persistent L4 lane is visible even before the next job is admitted.
    fixture.stop().await;
    fixture.start().await;
    let status: WorkspaceStatusResponse =
        serde_json::from_value(c.call("workspace.status", json!({})).await).unwrap();
    let lane = status
        .lane_states
        .iter()
        .find(|s| s.lane == request.lane.dir_name())
        .unwrap();
    assert_eq!(lane.disk_mb, 12);
    assert!(status.active_jobs.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn unavailable_verifier_returns_an_install_hint_without_an_empty_lane() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let run = c
        .call(
            "verify.run",
            json!({"kind":"mutants", "files":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(run["status"], "tool_unavailable");
    assert_eq!(run["tool"], "cargo-mutants");
    assert_eq!(run["install_hint"], "cargo install cargo-mutants");
    assert_eq!(run["summary"]["checked"], 0);
    assert_eq!(
        fixture.mock.verifications.lock().unwrap()[0].params.files,
        [PathBuf::from("src/lib.rs")]
    );
    assert_eq!(
        c.call("build.logs", json!({})).await["job_id"],
        run["job_id"]
    );
    assert_eq!(
        c.call("workspace.status", json!({})).await["lane_states"],
        json!([])
    );
    fixture.stop().await;
}

#[tokio::test]
async fn verification_shares_the_cpu_budget_and_can_be_cancelled_by_job_id() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    c.check(json!({"wait_ms":10})).await;
    let tests = c.start("tests.run", json!({}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) == 4).await;
    let running = c.start("verify.run", json!({"kind":"miri"}));
    let lane = timeout(DEADLINE, async {
        loop {
            let status: WorkspaceStatusResponse =
                serde_json::from_value(c.call("workspace.status", json!({})).await).unwrap();
            if let Some(lane) = status
                .lane_states
                .into_iter()
                .find(|s| s.lane.ends_with("-l4"))
            {
                assert_eq!(status.active_jobs.len(), 3);
                break lane;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(lane.disk_mb, 0);
    let job_id = lane.active_job.unwrap();
    assert!(fixture.mock.verifications.lock().unwrap().is_empty());
    fixture.mock.permits.add_permits(1);
    eventually(|| !fixture.mock.verifications.lock().unwrap().is_empty()).await;
    assert_eq!(fixture.mock.verifications.lock().unwrap()[0].job_id, job_id);
    assert_eq!(fixture.mock.peak_jobs.load(SeqCst), 4);
    let cancelled = c.call("job.cancel", json!({"job_id":job_id})).await;
    assert_eq!(cancelled["cancelled"], json!([job_id]));
    assert_eq!(running.await.unwrap().error.unwrap().message, "cancelled");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    fixture.mock.permits.add_permits(1);
    assert_eq!(tests.await.unwrap().result.unwrap()["complete"], true);
    c.idle().await;
    fixture.stop().await;
}

#[tokio::test]
async fn revoking_trust_cancels_an_in_flight_verifier_and_clears_its_logs() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let finished = c.call("verify.run", json!({"kind":"miri"})).await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.call("workspace.trust", json!({"trusted":false})).await;
    assert_eq!(running.await.unwrap().error.unwrap().message, "cancelled");
    assert_eq!(fixture.mock.cancelled.load(SeqCst), 1);
    assert_eq!(fixture.mock.active_jobs.load(SeqCst), 0);
    let blocked = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(blocked["status"], "untrusted_workspace");
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 2);
    c.trust().await;
    let log = c
        .rpc("build.logs", json!({"job_id":finished["job_id"]}))
        .await;
    assert!(log.error.is_some());
    fixture.stop().await;
}

#[tokio::test]
async fn regression_file_writes_preserve_failed_verification_and_counterexamples() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    let regression = c.root.join("proptest-regressions/lib.txt");
    fs::create_dir_all(regression.parent().unwrap()).unwrap();
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start(
        "verify.run",
        json!({"kind":"harness", "harness_kind":"proptest", "target":"failing_property"}),
    );
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    fs::write(&regression, "abc123").unwrap();
    // Ensure the watcher observed the new file, even though the mock digest
    // covers only src/lib.rs. The failure must survive generation validation.
    timeout(DEADLINE, async {
        loop {
            c.call("workspace.status", json!({})).await;
            if fixture
                .mock
                .scans
                .lock()
                .unwrap()
                .iter()
                .any(|paths| paths.contains(&regression))
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.mock.permits.add_permits(1);
    let result = running.await.unwrap().result.unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["revision_id"], 1);
    assert_eq!(result["summary"]["failed"], 1);
    assert_eq!(result["findings"][0]["counterexample"], "value = 42");
    assert_eq!(result["findings"][0]["seed"], "abc123");
    fixture.stop().await;
}

#[tokio::test]
async fn edits_supersede_both_running_and_queued_verification() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start("verify.run", json!({"kind":"miri"}));
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    let queued = c.start(
        "verify.run",
        json!({"kind":"sanitizer","sanitizer":"thread"}),
    );
    timeout(DEADLINE, async {
        while c.call("workspace.status", json!({})).await["lane_states"][0]["pending"] != true {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    c.edit("changed during verification");
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    for job in [running, queued] {
        let stale = job.await.unwrap().result.unwrap();
        assert_eq!(stale["status"], "superseded");
        assert_eq!(stale["revision_id"], 1);
        assert_eq!(stale["summary"]["passed"], 0);
    }
    assert_eq!(fixture.mock.verifications.lock().unwrap().len(), 1);
    let fresh = c.call("verify.run", json!({"kind":"miri"})).await;
    assert_eq!(fresh["revision_id"], 2);
    assert_eq!(fresh["status"], "passed");
    fixture.stop().await;
}

#[tokio::test]
async fn tests_forward_runner_options_and_include_extra_args_in_spec_identity() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let defaults = c.call("tests.run", json!({})).await;
    let configured = c
        .call(
            "tests.run",
            json!({
                "test_threads": 2, "no_hooks": true, "extra_args": ["--skip", "with spaces"]
            }),
        )
        .await;
    assert!(
        c.rpc("tests.run", json!({"test_threads":0}))
            .await
            .error
            .is_some()
    );
    {
        let requests = fixture.mock.tests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].test_threads, None);
        assert!(!requests[0].no_hooks && requests[0].spec.extra_args.is_empty());
        let run = &requests[1];
        assert_eq!(run.test_threads, Some(2));
        assert!(run.no_hooks);
        assert_eq!(run.spec.extra_args, ["--skip", "with spaces"]);
        assert_eq!(configured["check_spec_id"], run.spec.id());
        assert_ne!(defaults["check_spec_id"], configured["check_spec_id"]);
        let mut spec = run.spec.clone();
        spec.extra_args.clear();
        assert_eq!(defaults["check_spec_id"], spec.id());
    }
    fixture.stop().await;
}

#[tokio::test]
async fn affected_tests_select_from_watcher_and_caller_edits_until_full_fallback() {
    let mut fixture = Fixture::launch(25).await;
    let c = &fixture.client;
    c.trust().await;
    c.edit("changed");
    // Let speculation drain the actual watcher event before the tests pull.
    eventually(|| fixture.mock.checks() == 1).await;
    c.idle().await;
    c.check(json!({"touched_paths":["src/deleted.rs"]})).await;
    let fast = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "env":{"CC":"clang"}, "touched_paths":["src/caller.rs"]
            }),
        )
        .await;
    assert_eq!(fast["complete"], false);
    assert_eq!(
        fast["selection_reason"],
        "changed crates and reverse dependencies"
    );
    assert!(fast["fallback_reason"].is_null());
    let expected = ["src/caller.rs", "src/deleted.rs", "src/lib.rs"].map(PathBuf::from);
    {
        let selections = fixture.mock.selections.lock().unwrap();
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].root, c.root);
        assert_eq!(selections[0].env["CC"], "clang");
        assert_eq!(selections[0].paths, expected);
    }
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.mode, TestRunMode::Affected);
    assert!(!request.spec.workspace);
    assert_eq!(request.spec.packages, ["base", "consumer"]);
    assert_eq!(fast["check_spec_id"], request.spec.id());

    let full = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "touched_paths":["Cargo.toml"]
            }),
        )
        .await;
    assert_eq!(full["complete"], true);
    assert_eq!(full["selection_reason"], "fallback_full_workspace");
    assert_eq!(full["fallback_reason"], "no safe subset");
    let mut with_manifest = vec![PathBuf::from("Cargo.toml")];
    with_manifest.extend(expected);
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        with_manifest
    );
    let request = fixture.mock.tests.lock().unwrap()[1].clone();
    assert!(request.spec.workspace);
    assert!(request.spec.packages.is_empty());
    assert_eq!(full["check_spec_id"], request.spec.id());
    // Reading a file for navigation is not itself an edit.
    c.call("context.outline", json!({"path":"src/lib.rs"}))
        .await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[2].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn passing_affected_targets_remain_partial_and_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let fast = c
        .call(
            "tests.run",
            json!({"mode":"affected", "touched_paths":["tests/foo.rs"]}),
        )
        .await;
    let request = fixture.mock.tests.lock().unwrap()[0].clone();
    assert_eq!(request.mode, TestRunMode::Affected);
    assert_eq!(request.spec.packages, ["pkg"]);
    assert_eq!(request.spec.target_args, ["--test", "foo"]);
    assert_eq!(request.spec.completeness(), Completeness::PartialPackage);
    assert_eq!(fast["check_spec_id"], request.spec.id());
    assert_eq!(fast["selection_reason"], "affected_targets:pkg:test:foo");
    assert_eq!(fast["summary"]["passed"], 1);
    assert_eq!(fast["complete"], false);

    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[1].paths,
        [PathBuf::from("tests/foo.rs")]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn package_filtered_failed_and_incomplete_runs_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    let explicit = c
        .call(
            "tests.run",
            json!({
                "mode":"affected", "packages":["explicit"], "touched_paths":["src/lib.rs"]
            }),
        )
        .await;
    assert_eq!(explicit["complete"], false);
    assert!(fixture.mock.selections.lock().unwrap().is_empty());
    assert_eq!(
        fixture.mock.tests.lock().unwrap()[0].spec.packages,
        ["explicit"]
    );
    c.call("tests.run", json!({"filter":"smoke"})).await;
    c.call(
        "tests.run",
        json!({"mode":"workspace","extra_args":["--skip","slow"]}),
    )
    .await;
    fixture.mock.test_summary.lock().unwrap().failed = 1;
    c.call("tests.run", json!({"mode":"workspace"})).await;
    fixture.mock.test_summary.lock().unwrap().failed = 0;
    fixture.mock.test_summary.lock().unwrap().timed_out = 1;
    c.call("tests.run", json!({})).await;
    fixture.mock.test_summary.lock().unwrap().timed_out = 0;
    fixture.mock.test_complete.store(false, SeqCst);
    c.call("tests.run", json!({})).await;
    fixture.mock.test_complete.store(true, SeqCst);
    let fast = c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(fast["complete"], false);
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    c.call("tests.run", json!({"mode":"workspace"})).await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[1].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn backend_filtered_workspace_tests_do_not_retire_edits() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.test_filtered.store(true, SeqCst);
    let result = c
        .call(
            "tests.run",
            json!({"mode":"workspace", "touched_paths":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(result["complete"], true);
    assert_eq!(result["summary"]["passed"], 1);
    assert!(
        fixture.mock.tests.lock().unwrap()[0]
            .spec
            .extra_args
            .is_empty()
    );
    fixture.mock.test_filtered.store(false, SeqCst);
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    c.call("tests.run", json!({"mode":"workspace"})).await;
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fixture.mock.selections.lock().unwrap()[1].paths.is_empty());
    fixture.stop().await;
}

#[tokio::test]
async fn no_matches_is_reported_and_never_retires_edits_even_if_complete() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.test_no_matches.store(true, SeqCst);
    fixture.mock.test_summary.lock().unwrap().passed = 0;
    let result = c
        .call(
            "tests.run",
            json!({"mode":"workspace", "touched_paths":["src/lib.rs"]}),
        )
        .await;
    assert_eq!(result["no_matches"], true);
    assert_eq!(result["complete"], true);

    fixture.mock.test_no_matches.store(false, SeqCst);
    let fast = c.call("tests.run", json!({"mode":"affected"})).await;
    assert!(fast.get("no_matches").is_none());
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        [PathBuf::from("src/lib.rs")]
    );
    fixture.stop().await;
}

#[tokio::test]
async fn full_run_does_not_erase_newer_hints_at_the_same_revision() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.trust().await;
    fixture.mock.hold.store(true, SeqCst);
    let running = c.start(
        "tests.run",
        json!({"touched_paths":["before.rs", "again.rs"]}),
    );
    eventually(|| fixture.mock.active_jobs.load(SeqCst) > 0).await;
    c.check(json!({"min_level":"L1", "touched_paths":["again.rs", "during.rs"]}))
        .await;
    fixture.mock.hold.store(false, SeqCst);
    fixture.mock.permits.add_permits(1);
    assert_eq!(running.await.unwrap().result.unwrap()["complete"], true);
    c.call("tests.run", json!({"mode":"affected"})).await;
    assert_eq!(
        fixture.mock.selections.lock().unwrap()[0].paths,
        ["again.rs", "during.rs"].map(PathBuf::from)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn only_visible_l2_errors_are_enriched_by_an_already_ready_worker() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    for state in [
        SemanticState::Stopped,
        SemanticState::Loading,
        SemanticState::Degraded,
    ] {
        *fixture.mock.lsp_state.lock().unwrap() = state;
        let result = c.check(json!({})).await;
        assert_eq!(result["status"], "failed");
        assert!(result["diagnostics"][0]["semantic_context"].is_null());
    }
    *fixture.mock.lsp_state.lock().unwrap() = SemanticState::Ready;
    c.check(json!({"limit":0})).await;
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 0);
    let result = c.check(json!({})).await;
    assert_eq!(result["from_cache"], true);
    assert_eq!(result["authoritative"], true);
    assert_eq!(
        result["diagnostics"][0]["semantic_context"]["enclosing_symbol"],
        "compute"
    );
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 1);
    // A later failure to enrich must still return the original cached error.
    *fixture.mock.enrichment.lock().unwrap() = Enrichment::Error;
    let plain = c.check(json!({})).await;
    assert_eq!(plain["status"], "failed");
    assert!(plain["diagnostics"][0]["semantic_context"].is_null());
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 2);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn slow_enrichment_times_out_without_losing_the_authoritative_error() {
    let mut fixture = Fixture::launch(NO_SPECULATION).await;
    let c = &fixture.client;
    c.edit("error:borrow");
    c.trust().await;
    *fixture.mock.lsp_state.lock().unwrap() = SemanticState::Ready;
    *fixture.mock.enrichment.lock().unwrap() = Enrichment::Slow;
    let result = timeout(Duration::from_secs(1), c.check(json!({})))
        .await
        .unwrap();
    assert_eq!(fixture.mock.enrichments.load(SeqCst), 1);
    assert_eq!(fixture.mock.lsp_starts.load(SeqCst), 0);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["authoritative"], true);
    assert_eq!(result["diagnostics"][0]["message"], "borrow");
    assert!(result["diagnostics"][0]["semantic_context"].is_null());
    fixture.stop().await;
}

#[tokio::test]
async fn speculative_check_adapts_to_last_explicit_workspace_spec_and_resets_safely() {
    let mut fixture = Fixture::launch(40).await;
    let c = &fixture.client;
    c.trust().await;

    // 1. Explicit workspace-scoped locked strict clippy becomes the speculative template.
    let strict_params = json!({
        "command": "clippy",
        "all_targets": true,
        "deny_warnings": true,
        "features": ["extra"],
    });
    let explicit = c.check(strict_params.clone()).await;
    assert_eq!(explicit["status"], "ok");
    assert_eq!(fixture.mock.checks(), 1);

    // Non-workspace, L1, or Unlocked requests must NOT overwrite the speculative template.
    c.check(json!({
        "command": "check",
        "packages": ["subcrate"],
        "features": ["pkg_only"],
    }))
    .await;
    c.check(json!({
        "command": "check",
        "workspace": false,
    }))
    .await;
    c.check(json!({
        "command": "check",
        "lockfile_mode": "unlocked",
    }))
    .await;
    c.check(json!({
        "command": "check",
        "min_level": "L1",
    }))
    .await;
    assert_eq!(fixture.mock.checks(), 4);

    // 2. Subsequent edit triggers speculation matching the strict workspace clippy spec.
    c.edit("fn adapted_speculation() {}");
    eventually(|| fixture.mock.checks() == 5).await;
    c.idle().await;
    let spec_run = fixture.mock.checks.lock().unwrap().last().unwrap().clone();
    assert_eq!(spec_run.spec.command, CheckCommand::Clippy);
    assert_eq!(spec_run.spec.target_kinds, TargetKindScope::AllTargets);
    assert_eq!(spec_run.spec.features, vec!["extra"]);
    assert_eq!(spec_run.spec.compiler_flags, vec!["-Dwarnings"]);
    assert!(spec_run.spec.workspace && spec_run.spec.packages.is_empty());
    assert_eq!(spec_run.spec.lockfile_mode, LockfileMode::Locked);

    // Explicit pull with the same strict clippy params hits the speculative cache!
    let cached = c.check(strict_params).await;
    assert_eq!(cached["status"], "ok");
    assert_eq!(cached["from_cache"], true);
    assert_eq!(fixture.mock.checks(), 5);

    // 3. Changing client env on a pull resets the speculative template back to default check.
    let env_changed = c
        .call(
            "context.outline",
            json!({"path": "src/lib.rs", "env": {"RUSTFLAGS": "-C debuginfo=0"}}),
        )
        .await;
    assert!(env_changed["items"].is_array());
    c.edit("fn reset_after_env_change() {}");
    eventually(|| fixture.mock.checks() == 6).await;
    c.idle().await;
    let reset_run = fixture.mock.checks.lock().unwrap().last().unwrap().clone();
    assert_eq!(reset_run.spec.command, CheckCommand::Check);
    assert_eq!(reset_run.spec.target_kinds, TargetKindScope::Default);
    assert!(reset_run.spec.features.is_empty());
    assert!(reset_run.spec.compiler_flags.is_empty());
    assert_eq!(
        reset_run.env.get("RUSTFLAGS").map(String::as_str),
        Some("-C debuginfo=0")
    );

    // 4. Revoking and re-granting trust with the SAME env starts with a clean default template.
    c.check(json!({
        "command": "clippy",
        "deny_warnings": true,
        "env": {"RUSTFLAGS": "-C debuginfo=0"},
    }))
    .await;
    assert_eq!(fixture.mock.checks(), 7);
    c.call("workspace.trust", json!({"trusted": false})).await;
    assert_eq!(
        c.call(
            "workspace.trust",
            json!({"trusted": true, "env": {"RUSTFLAGS": "-C debuginfo=0"}})
        )
        .await["trusted"],
        true
    );
    c.edit("fn reset_after_revoke() {}");
    eventually(|| fixture.mock.checks() == 8).await;
    c.idle().await;
    let post_revoke = fixture.mock.checks.lock().unwrap().last().unwrap().clone();
    assert_eq!(post_revoke.spec.command, CheckCommand::Check);
    assert!(post_revoke.spec.compiler_flags.is_empty());
    assert_eq!(
        post_revoke.env.get("RUSTFLAGS").map(String::as_str),
        Some("-C debuginfo=0")
    );

    // 5. Concurrent overview changing env while speculation is paused in resolve_toolchain
    // must drop the obsolete speculative clippy job before admission.
    c.check(json!({
        "command": "clippy",
        "deny_warnings": true,
        "env": {"RUSTFLAGS": "-C debuginfo=0"},
    }))
    .await;
    assert_eq!(fixture.mock.checks(), 9);
    fixture.mock.toolchain_hold.send_replace(true);
    c.edit("fn paused_speculation() {}");
    let mut waiting = fixture.mock.toolchain_waiting.subscribe();
    timeout(DEADLINE, waiting.wait_for(|&n| n >= 1))
        .await
        .unwrap()
        .unwrap();
    // Change client env via workspace.overview (does not cancel debounce ticket on its own),
    // bumping WatchState.generation while speculation is paused.
    let overview = c.start(
        "workspace.overview",
        json!({"env": {"RUSTFLAGS": "-C opt-level=1"}}),
    );
    // Wait until overview also reaches resolve_toolchain (after update_client ran).
    timeout(DEADLINE, waiting.wait_for(|&n| n >= 2))
        .await
        .unwrap()
        .unwrap();
    fixture.mock.toolchain_hold.send_replace(false);
    let ov = overview.await.unwrap();
    assert!(ov.error.is_none(), "{:?}", ov.error);
    // Deterministic barrier: Watching's debounce task runs speculate(ticket1).await
    // to completion before dequeuing a subsequent edit. Triggering one more edit and
    // waiting for exactly one new check proves ticket1 was dropped (never admitted)
    // and only ticket2's post-reset default check with opt-level=1 ran.
    c.edit("fn after_overview_reset() {}");
    eventually(|| fixture.mock.checks() == 10).await;
    c.idle().await;
    assert_eq!(
        fixture.mock.checks(),
        10,
        "obsolete speculative clippy check must not be submitted after env/generation change"
    );
    let after_ov = fixture.mock.checks.lock().unwrap().last().unwrap().clone();
    assert_eq!(after_ov.spec.command, CheckCommand::Check);
    assert!(after_ov.spec.compiler_flags.is_empty());
    assert_eq!(
        after_ov.env.get("RUSTFLAGS").map(String::as_str),
        Some("-C opt-level=1")
    );

    fixture.stop().await;
}
