use super::*;

fn project() -> Result<Sandbox> {
    let mut s = Sandbox::new()?;
    fs::write(
        s.root.join(".erythro.toml"),
        r#"
        [test]
        test_threads = 3
        nextest_profile = "ci"
        extra_args = ["--skip", "from_project"]
        setup = ["scripts/prepare", "literal $RUST_LOG; *"]
        teardown = ["finish-test"]
        [test.env]
        RUST_LOG = "warn"
        OVERRIDE = "project"
        ERYTHRO_WORKTREE_ROOT = "wrong"
        CARGO_TARGET_DIR = "wrong"
        "#,
    )?;
    fs::create_dir_all(s.root.join(".config"))?;
    fs::write(
        s.root.join(".config/nextest.toml"),
        "[profile.ci]\nretries = 0\n",
    )?;
    fs::create_dir(s.root.join("scripts"))?;
    let script = s.root.join("scripts/prepare");
    fs::write(
        &script,
        r#"#!/bin/sh
        set -eu
        test "$#" = 1 && test "$1" = 'literal $RUST_LOG; *' || exit 30
        test "$PWD" = "$ERYTHRO_WORKTREE_ROOT"
        test "$RUST_LOG/$OVERRIDE" = "warn/caller"
        test -f "$CARGO_TARGET_DIR/.erythro-lease"
        test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR"
        echo setup >> events
        echo setup-stdout
        echo setup-stderr >&2
    "#,
    )?;
    fs::set_permissions(script, fs::Permissions::from_mode(0o755))?;
    s.script(
        "finish-test",
        r#"
        set -eu
        test "$PWD" = "$ERYTHRO_WORKTREE_ROOT"
        test "$RUST_LOG/$OVERRIDE" = "warn/caller"
        test -f "$CARGO_TARGET_DIR/.erythro-lease"
        echo teardown >> events
        echo teardown-stdout
        echo teardown-stderr >&2
        if test -f fail-teardown; then exit 18; fi
    "#,
    )?;
    let member = s.root.join("crates/leaf-a");
    fs::write(member.join(".erythro.toml"), "not the workspace config")?;
    fs::write(
        member.join("src/lib.rs"),
        r#"
        /// ```
        /// let root = std::env::var("ERYTHRO_WORKTREE_ROOT").unwrap();
        /// let events = std::path::Path::new(&root).join("events");
        /// assert_eq!(std::fs::read_to_string(&events).unwrap(), "setup\ntest\n");
        /// std::fs::write(events, "setup\ntest\ndoc\n").unwrap();
        /// ```
        pub fn documented() {}

        #[test] fn from_project() { panic!("project argument was lost"); }
        #[test] fn from_request() { panic!("request argument was lost"); }
        #[test] fn actual_test() {
            use std::io::Write;
            println!("uncaptured test output");
            assert_eq!(std::env::var("RUST_LOG").unwrap(), "warn");
            assert_eq!(std::env::var("OVERRIDE").unwrap(), "caller");
            let target = std::env::var("CARGO_TARGET_DIR").unwrap();
            assert!(std::path::Path::new(&target).join(".erythro-lease").is_file());
            let root = std::env::var("ERYTHRO_WORKTREE_ROOT").unwrap();
            let root = std::path::Path::new(&root);
            let mut out = std::fs::OpenOptions::new()
                .create(true).append(true).open(root.join("events")).unwrap();
            writeln!(out, "test").unwrap();
            assert!(!root.join("fail-test").exists(), "fixture failure");
        }
    "#,
    )?;
    Ok(s)
}

fn request(s: &Sandbox) -> L3RunRequest {
    let mut req = s.tests();
    req.mode = TestRunMode::Crate;
    req.spec.packages = vec!["leaf-a".into()];
    req.spec.cwd = s.root.join("crates/leaf-a");
    req.spec.target_kinds = TargetKindScope::Lib;
    req.spec.extra_args = vec!["--skip".into(), "from_request".into()];
    req.test_threads = Some(1);
    req.env.insert("OVERRIDE".into(), "caller".into());
    req
}

#[tokio::test]
async fn project_skip_cannot_certify_an_unfiltered_workspace_pass() -> Result<()> {
    let s = Sandbox::new()?;
    fs::write(
        s.root.join(".erythro.toml"),
        r#"[test]
        extra_args = ["--skip", "slow"]"#,
    )?;
    fs::write(
        s.root.join("crates/leaf-a/tests/skipped.rs"),
        r#"#[test] fn slow() { panic!("should have been skipped"); }"#,
    )?;
    let result = s.cargo.run_l3(s.tests(), no_cancel()).await?;
    assert!(result.build_error.is_none(), "{:?}", result.log);
    assert_eq!(result.log.exit_code, Some(0));
    assert!(result.log.command.contains("--skip slow"));
    assert!(result.summary.passed > 0 && result.summary.failed == 0);
    assert!(result.effective_filtered && !result.complete);
    Ok(())
}

#[tokio::test]
async fn real_runners_merge_arguments_env_and_wrap_the_entire_suite_once() -> Result<()> {
    let mut s = project()?;
    let events = s.root.join("events");
    for runner in ["cargo-nextest", "cargo-test"] {
        if runner == "cargo-nextest" {
            if !std::env::split_paths(&s.env["PATH"]).any(|dir| dir.join(runner).is_file()) {
                continue;
            }
        } else {
            // Trigger the real Cargo fallback, including when nextest is installed.
            s.script(
                "cargo-nextest",
                "echo 'error: unsupported libtest-json' >&2; exit 2",
            )?;
        }
        let mut req = request(&s);
        req.include_doctests = true;
        let result = s.cargo.run_l3(req, no_cancel()).await?;
        let log = &result.log;
        assert_eq!(result.backend, runner, "{log:?}");
        assert!(
            result.effective_filtered && !result.complete && result.build_error.is_none(),
            "{log:?}"
        );
        assert_eq!(result.summary.passed, 2, "{log:?}");
        assert_eq!(result.summary.failed, 0);
        assert_eq!(fs::read_to_string(&events)?, "setup\ntest\ndoc\nteardown\n");
        assert!(
            log.stdout_tail.contains("setup-stdout") && log.stdout_tail.contains("teardown-stdout")
        );
        assert!(
            log.stderr_tail.contains("setup-stderr") && log.stderr_tail.contains("teardown-stderr")
        );

        let commands: Vec<_> = log.command.lines().collect();
        assert_eq!(commands.len(), 4, "{log:?}");
        assert!(commands[0].contains("scripts/prepare"));
        assert!(commands[3].contains("finish-test"));
        assert!(commands[2].contains("--doc"));
        for command in &commands[1..=2] {
            let (before, after) = command.split_once(" -- ").unwrap();
            assert_eq!(command.matches("--test-threads").count(), 1, "{command}");
            assert!(after.ends_with("--skip from_project --skip from_request"));
            if before.contains("nextest run") {
                assert!(before.contains("--profile ci"));
                assert!(before.contains("--test-threads 1") && before.contains("--build-jobs 2"));
            } else {
                assert!(!command.contains("--profile ci"));
                assert!(after.contains("--test-threads 1") && before.contains("--jobs 2"));
            }
        }
        fs::remove_file(&events)?;

        let mut uncaptured = request(&s);
        uncaptured.spec.extra_args.push("--nocapture".into());
        let passed = s.cargo.run_l3(uncaptured.clone(), no_cancel()).await?;
        assert_eq!(passed.summary.passed, 1, "{:?}", passed.log);
        assert!(passed.build_error.is_none());
        assert!(passed.log.stdout_tail.contains("uncaptured test output"));
        fs::remove_file(&events)?;

        fs::write(s.root.join("fail-test"), "")?;
        let failed = s.cargo.run_l3(uncaptured, no_cancel()).await?;
        assert_eq!(failed.summary.failed, 1, "{:?}", failed.log);
        assert!(failed.build_error.is_none());
        assert_eq!(fs::read_to_string(&events)?, "setup\ntest\nteardown\n");
        fs::remove_file(s.root.join("fail-test"))?;
        fs::remove_file(&events)?;
    }
    Ok(())
}

#[tokio::test]
async fn no_hooks_keeps_project_defaults_and_teardown_errors_are_not_green() -> Result<()> {
    let s = project()?;
    let events = s.root.join("events");
    fs::write(s.root.join("fail-teardown"), "")?;
    let mut req = request(&s);
    req.test_threads = None;
    req.no_hooks = true;
    let skipped = s.cargo.run_l3(req, no_cancel()).await?;
    assert_eq!(skipped.summary.passed, 1, "{:?}", skipped.log);
    assert!(skipped.effective_filtered && !skipped.complete);
    assert!(skipped.log.command.contains("--test-threads 3"));
    assert_eq!(fs::read_to_string(&events)?, "test\n");
    fs::remove_file(&events)?;

    let result = s.cargo.run_l3(request(&s), no_cancel()).await?;
    assert_eq!(result.summary.passed, 1, "{:?}", result.log);
    assert!(!result.complete);
    assert_eq!(result.log.exit_code, Some(18));
    let error = result.build_error.unwrap();
    assert_eq!(error.kind, "test_teardown_failed");
    assert_eq!(error.exit_code, Some(18));
    assert!(error.stderr_tail.unwrap().contains("teardown-stderr"));
    assert_eq!(fs::read_to_string(events)?, "setup\ntest\nteardown\n");
    Ok(())
}

#[tokio::test]
async fn failed_setup_aborts_before_cargo_and_cleans_partial_state() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo", "touch ran-cargo")?;
    s.script(
        "prepare",
        "echo partial; echo 'database unavailable' >&2; exit 17",
    )?;
    s.script("finish", "echo cleaned; exit 18")?;
    fs::write(
        s.root.join(".erythro.toml"),
        "[test]\nsetup=['prepare']\nteardown=['finish']",
    )?;
    let result = s.cargo.run_l3(s.tests(), no_cancel()).await?;
    assert!(!result.complete && result.tests.is_empty() && !s.root.join("ran-cargo").exists());
    let error = result.build_error.unwrap();
    assert_eq!(error.kind, "test_setup_failed");
    assert_eq!(error.job_id, Some(result.log.job_id));
    assert_eq!(error.exit_code, Some(17));
    assert!(error.stderr_tail.unwrap().contains("database unavailable"));
    assert_eq!(result.log.exit_code, Some(17));
    assert!(
        result.log.stdout_tail.contains("partial") && result.log.stdout_tail.contains("cleaned")
    );
    assert!(result.log.stderr_tail.contains("database unavailable"));
    assert!(
        result
            .log
            .stderr_tail
            .contains("teardown failed (exit code 18)")
    );
    assert_eq!(result.log.command.lines().count(), 2);

    fs::write(
        s.root.join(".erythro.toml"),
        "[test]\nsetup=['./missing']\nteardown=['finish']",
    )?;
    let missing = s.cargo.run_l3(s.tests(), no_cancel()).await?;
    assert_eq!(missing.build_error.unwrap().kind, "test_setup_failed");
    assert!(!missing.log.stderr_tail.is_empty() && !s.root.join("ran-cargo").exists());
    assert!(!missing.log.command.contains("finish"));
    Ok(())
}

#[tokio::test]
async fn cancelled_setup_kills_descendants_and_runs_bounded_cleanup() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script(
        "prepare",
        r#"
        trap '' TERM
        sh -c 'echo $$ > child.pid; exec sleep 30' &
        wait
    "#,
    )?;
    s.script("finish", "echo done > cleaned")?;
    fs::write(
        s.root.join(".erythro.toml"),
        "[test]\nsetup=['prepare']\nteardown=['finish']",
    )?;
    let (tx, rx) = watch::channel(false);
    let cancel = async {
        loop {
            if let Ok(text) = fs::read_to_string(s.root.join("child.pid"))
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                tx.send(true).unwrap();
                return pid;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    let (result, pid) = timeout(Duration::from_secs(5), async {
        tokio::join!(s.cargo.run_l3(s.tests(), rx), cancel)
    })
    .await?;
    assert!(matches!(result, Err(BackendError::Cancelled)));
    assert!(s.root.join("cleaned").is_file());
    timeout(Duration::from_secs(2), async {
        while !process_exited(pid) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_the_test_runner_still_cleans_up_once() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("prepare", "echo setup >> events")?;
    s.script("cargo", "echo testing >> events; exec sleep 30")?;
    s.script("finish", "echo teardown >> events")?;
    fs::write(
        s.root.join(".erythro.toml"),
        "[test]\nsetup=['prepare']\nteardown=['finish']",
    )?;
    let events = s.root.join("events");
    let (tx, rx) = watch::channel(false);
    let cancel = async {
        while !fs::read_to_string(&events).is_ok_and(|s| s.contains("testing")) {
            sleep(Duration::from_millis(5)).await;
        }
        tx.send(true).unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(s.cargo.run_l3(s.tests(), rx.clone()), cancel)
    })
    .await?;
    assert!(matches!(result, Err(BackendError::Cancelled)));
    let already_cancelled = s.cargo.run_l3(s.tests(), rx).await;
    assert!(matches!(already_cancelled, Err(BackendError::Cancelled)));
    assert_eq!(fs::read_to_string(events)?, "setup\ntesting\nteardown\n");
    Ok(())
}

#[tokio::test]
async fn teardown_only_runs_even_after_the_test_budget_expires() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo", "echo running > events; exec sleep 30")?;
    s.script("finish", "echo finished >> events")?;
    fs::write(s.root.join(".erythro.toml"), "[test]\nteardown=['finish']")?;
    let mut req = s.tests();
    req.timeout_ms = Some(500);
    let result = timeout(Duration::from_secs(5), s.cargo.run_l3(req, no_cancel())).await?;
    assert!(matches!(result, Err(BackendError::TimedOut(500))));
    assert_eq!(
        fs::read_to_string(s.root.join("events"))?,
        "running\nfinished\n"
    );
    Ok(())
}

#[tokio::test]
async fn only_l3_loads_config_and_invalid_config_prevents_execution() -> Result<()> {
    let s = Sandbox::new()?;
    fs::write(s.root.join(".erythro.toml"), "[test]\nsetpu = ['bad']")?;
    let selection = s
        .affected(&["crates/leaf-a/src/lib.rs", ".erythro.toml"])
        .await?;
    assert_eq!(
        selection.fallback_reason.as_deref(),
        Some("workspace configuration changed: .erythro.toml")
    );
    assert_eq!(
        s.cargo.run_l2(s.check(), no_cancel()).await?.status,
        DiagnosticStatus::Ok
    );
    let mut req = s.tests();
    req.no_hooks = true;
    let err = s.cargo.run_l3(req, no_cancel()).await.unwrap_err();
    assert!(
        matches!(err, BackendError::Execution(msg) if msg.starts_with(".erythro.toml:") && msg.contains("setpu"))
    );
    let outside = s.base.join("outside.toml");
    fs::write(&outside, "[test]\nsetup=['./missing']")?;
    fs::remove_file(s.root.join(".erythro.toml"))?;
    std::os::unix::fs::symlink(outside, s.root.join(".erythro.toml"))?;
    let err = s.cargo.run_l3(s.tests(), no_cancel()).await.unwrap_err();
    assert!(matches!(err, BackendError::Execution(msg) if msg.starts_with(".erythro.toml:")));
    Ok(())
}
