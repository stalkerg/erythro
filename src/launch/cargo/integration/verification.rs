use super::*;

impl Sandbox {
    fn verify(&self, kind: VerifyKind) -> L4RunRequest {
        L4RunRequest {
            job_id: "verify".into(),
            root: self.root.clone(),
            lane: self.lane(LanePurpose::L4Verify),
            env: self.env.clone(),
            params: VerifyRunParams {
                kind,
                ctx: ClientContext::default(),
                sanitizer: None,
                harness_kind: None,
                target: None,
                packages: vec![],
                files: vec![],
                cases: None,
                timeout_ms: Some(60_000),
                touched_paths: vec![],
            },
            jobs: 2,
        }
    }
}

#[tokio::test]
async fn cargo_tools_and_hooks_do_not_inherit_daemon_secrets() -> Result<()> {
    const SECRET: &str = "ERYTHRO_LEAK_TEST_SECRET";
    let mut s = Sandbox::new()?;
    if std::env::var_os("ERYTHRO_ENV_TEST_CHILD").is_none() {
        // Spawn a fresh test process rather than mutate the parallel test runner's env.
        for tool in ["cargo", "rustc", "rustup", "hook"] {
            s.script(
                tool,
                r#"
                test -n "$HOME" || exit 20
                test -z "$RUSTC_WRAPPER$CARGO_BUILD_TARGET$ERYTHRO_ENV_TEST_CHILD" || exit 21
                echo "$1:${ERYTHRO_LEAK_TEST_SECRET-unset}" >> events
                case "$1" in
                    locate-project) echo "$PWD/Cargo.toml" ;;
                    -vV) printf 'rustc test\ncommit-hash: test\nhost: test-host\n' ;;
                    --print) echo "$PWD" ;;
                    check) echo '{"reason":"build-finished","success":true}' ;;
                    run) echo 'host: test-host' ;;
                    +nightly) echo 'test smoke ... ok' ;;
                esac
            "#,
            )?;
        }
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "launch::cargo::integration::verification::cargo_tools_and_hooks_do_not_inherit_daemon_secrets",
            ])
            .env("PATH", s.base.join("cargo/bin"))
            .env("ERYTHRO_ENV_TEST_CHILD", "1")
            .env(SECRET, "1")
            .env("RUSTC_WRAPPER", "wrong-wrapper")
            .env("CARGO_BUILD_TARGET", "wrong-target")
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return Ok(());
    }

    assert_eq!(std::env::var(SECRET)?, "1");
    s.cargo.resolve_toolchain(&s.root, &s.env).await?;
    let mut check = s.check();
    check.env.remove("PATH"); // Fall back to host PATH, not the whole host env.
    let result = s.cargo.run_l2(check.clone(), no_cancel()).await?;
    assert_eq!(result.status, DiagnosticStatus::Ok);
    check.env.insert(SECRET.into(), "client".into());
    s.cargo.run_l2(check, no_cancel()).await?;
    let verify = s
        .cargo
        .run_l4(s.verify(VerifyKind::Sanitizer), no_cancel())
        .await?;
    assert_eq!(verify.status, VerifyStatus::Passed, "{:?}", verify.log);
    let events = s.root.join("events");
    let lines: Vec<_> = fs::read_to_string(&events)?
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 6, "{lines:?}");
    let mut probe = lines[..2].to_vec();
    probe.sort();
    assert_eq!(probe, ["--print:unset", "-vV:unset"]);
    assert_eq!(
        lines[2..],
        ["check:unset", "check:client", "run:unset", "+nightly:unset"]
    );

    for (project, client, expected) in [
        (false, false, "unset"),
        (true, false, "project"),
        (true, true, "client"),
    ] {
        fs::write(&events, "")?;
        let mut cfg = "[test]\nsetup=['hook', 'setup']\nteardown=['hook', 'teardown']\n".to_owned();
        if project {
            cfg.push_str("[test.env]\nERYTHRO_LEAK_TEST_SECRET='project'\n");
        }
        fs::write(s.root.join(".erythro.toml"), cfg)?;
        let mut req = s.tests();
        if client {
            req.env.insert(SECRET.into(), "client".into());
        }
        let run = s.cargo.run_l3(req, no_cancel()).await?;
        assert!(run.build_error.is_none(), "{:?}", run.log);
        assert_eq!(
            fs::read_to_string(&events)?,
            format!("setup:{expected}\ntest:{expected}\nteardown:{expected}\n")
        );
    }
    Ok(())
}

#[tokio::test]
async fn discovery_reuses_graph_but_scans_current_sources_and_member_dependencies() -> Result<()> {
    let s = Sandbox::new()?;
    let discover = |packages| s.cargo.discover_verifiers(&s.root, &s.env, packages);
    let initial = discover(&[]).await?;
    assert!(initial.harnesses.is_empty() && initial.ffi_excluded_packages.is_empty());
    assert_eq!(
        initial.miri_candidate_packages,
        ["build-gen", "core", "leaf-a", "leaf-b", "macros"]
    );
    let crates = s.root.join("crates");
    for ignored in ["target", ".git", ".erythro"] {
        let dir = crates.join("core").join(ignored);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("fake.rs"),
            "#[kani::proof] fn fake() { libc::foo() }",
        )?;
    }
    fs::write(
        crates.join("core/src/lib.rs"),
        r#"unsafe fn read(p: *const u8) -> u8 { unsafe { *p } }
proptest! { #[test] fn roundtrip(x in 0..5) {} }
#[test] fn order() { loom::model(|| {}); }
#[kani::proof] fn checked() {}"#,
    )?;
    fs::write(
        crates.join("leaf-b/src/lib.rs"),
        "unsafe extern \"C\" { fn close(fd: i32); }",
    )?;
    fs::write(
        crates.join("macros/src/lib.rs"),
        "fn pid() { unsafe { libc::getpid(); } }",
    )?;
    fs::write(
        crates.join("build-gen/build.rs"),
        "fn main() { cc::Build::new(); }",
    )?;
    let edited = discover(&[]).await?;
    assert_eq!(edited.miri_candidate_packages, ["core", "leaf-a"]);
    assert_eq!(
        edited.ffi_excluded_packages,
        ["build-gen", "leaf-b", "macros"]
    );
    assert_eq!(edited.harnesses.len(), 3);
    assert!(
        edited
            .harnesses
            .iter()
            .all(|h| h.file == "crates/core/src/lib.rs" && h.package == "core")
    );
    assert_eq!(edited.harnesses[2].line, 4);
    let manifest = crates.join("leaf-a/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?
            + "\n[build-dependencies]\nrenamed = { package = 'native-sys', version = '1' }\n",
    )?;
    let packages = ["leaf-a".into(), "leaf-b".into()];
    let selected = discover(&packages).await?;
    assert_eq!(selected.ffi_excluded_packages, packages);
    assert!(selected.miri_candidate_packages.is_empty() && selected.harnesses.is_empty());
    Ok(())
}

#[tokio::test]
async fn restricted_path_checks_optional_tools_before_running_cargo() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.env.insert("PATH".into(), "/nonexistent".into());
    s.script(
        "cargo",
        r#"
        if test "$*" = "+nightly miri --version"; then exit 1; fi
        echo "$*" >> unexpected
        exit 0
    "#,
    )?;
    for kind in [
        VerifyKind::Mutants,
        VerifyKind::Sanitizer,
        VerifyKind::Miri,
        VerifyKind::Harness,
    ] {
        let mut req = s.verify(kind);
        if kind == VerifyKind::Harness {
            req.params.harness_kind = Some(HarnessKind::Kani);
        }
        let unavailable = s.cargo.run_l4(req, no_cancel()).await?;
        assert_eq!(unavailable.status, VerifyStatus::ToolUnavailable);
        assert!(
            unavailable
                .install_hint
                .is_some_and(|hint| !hint.is_empty())
        );
        assert_eq!(unavailable.summary.checked, 0);
    }
    for linker in [Some(LinkerKind::Mold), Some(LinkerKind::Wild), None] {
        let mut req = s.tests();
        req.linker = linker;
        req.codegen = linker.is_none().then_some(CodegenKind::Cranelift);
        assert!(
            matches!(s.cargo.run_l3(req, no_cancel()).await, Err(BackendError::Toolchain(msg)) if msg.contains("install"))
        );
    }
    assert!(!s.root.join("unexpected").exists());
    Ok(())
}

#[tokio::test]
async fn isolated_nightly_runs_use_candidates_and_nightly_host() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.env.insert("REAL_CARGO".into(), env!("CARGO").into());
    s.script(
        "rustup",
        r#"
        test "$*" = "run nightly rustc -vV" || exit 21
        echo 'host: fixture-test-host'
    "#,
    )?;
    s.script(
        "cargo",
        r#"
        test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR" || exit 22
        case "$CARGO_TARGET_DIR" in
            *-l4/miri)
                case "$*" in
                    "metadata "*) exec "$REAL_CARGO" "$@" ;;
                    "+nightly miri --version") echo "miri 1"; exit 0 ;;
                    "+nightly miri test "*) echo 'error: Undefined Behavior: unaligned read' >&2
                        printf '%20000s\n' x >&2; exit 1 ;;
                esac ;;
            *-l4/asan)
                test "$RUSTFLAGS" = "-Zsanitizer=address" || exit 23
                echo 'test smoke ... ok'; exit 0 ;;
            *-l4/tsan)
                test "$RUSTFLAGS" = "-Zsanitizer=thread" || exit 24
                echo 'WARNING: ThreadSanitizer: data race' >&2; exit 66 ;;
        esac
        exit 25
    "#,
    )?;
    fs::write(
        s.root.join("crates/leaf-b/src/lib.rs"),
        "unsafe extern \"C\" {}",
    )?;
    let mut req = s.verify(VerifyKind::Miri);
    req.params.target = Some("smoke".into());
    let miri = s.cargo.run_l4(req.clone(), no_cancel()).await?;
    assert_eq!(miri.status, VerifyStatus::Failed, "{:?}", miri.log);
    assert!(miri.log.command.contains("-p core") && !miri.log.command.contains("-p leaf-b"));
    assert!(miri.log.command.ends_with("-- smoke"));
    assert_eq!(miri.log.stderr_tail.len(), 16384);
    assert!(miri.findings[0].summary.contains("unaligned read"));
    for krate in ["core", "leaf-a", "macros", "build-gen"] {
        fs::write(
            s.root.join(format!("crates/{krate}/src/lib.rs")),
            "unsafe extern \"C\" {}",
        )?;
    }
    let empty = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(empty.status, VerifyStatus::NoTargets);
    let mut req = s.verify(VerifyKind::Sanitizer);
    req.params.packages = vec!["leaf-b".into()];
    let asan = s.cargo.run_l4(req.clone(), no_cancel()).await?;
    assert_eq!(asan.status, VerifyStatus::Passed, "{:?}", asan.log);
    assert!(
        asan.log
            .command
            .contains("--target fixture-test-host -p leaf-b")
    );
    req.params.sanitizer = Some(SanitizerKind::Thread);
    let tsan = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(tsan.status, VerifyStatus::Failed);
    assert!(tsan.findings[0].summary.contains("data race"));
    Ok(())
}

#[tokio::test]
async fn cargo_runs_only_discovered_harnesses_and_uses_separate_artifacts() -> Result<()> {
    let s = Sandbox::new()?;
    let mut req = s.verify(VerifyKind::Harness);
    req.params.harness_kind = Some(HarnessKind::Loom);
    assert_eq!(
        s.cargo.run_l4(req.clone(), no_cancel()).await?.status,
        VerifyStatus::NoTargets
    );
    let lane = s.cargo.config.lanes_root.join(req.lane.dir_name());
    // Exercise the real Cargo/libtest pipeline without external test dependencies.
    let tests = s.root.join("crates/core/tests");
    fs::create_dir_all(&tests)?;
    fs::write(
        tests.join("verification.rs"),
        r#"
        macro_rules! proptest { ($($i:item)*) => { $(#[test] $i)* }; }
        proptest! {
            fn roundtrip() { assert_eq!(std::env::var("PROPTEST_CASES").unwrap(), "256"); }
            fn another() {}
        }
        #[cfg(loom)]
        #[test] fn order() { panic!("deadlock in worker"); }
        #[test] fn unrelated() { panic!("should not run"); }
    "#,
    )?;
    let loom = s.cargo.run_l4(req.clone(), no_cancel()).await?;
    assert_eq!(loom.status, VerifyStatus::Failed, "{:?}", loom.log);
    assert_eq!(loom.summary.checked, 1);
    assert!(loom.findings[0].summary.contains("deadlock in worker"));
    req.params.harness_kind = None;
    let auto = s.cargo.run_l4(req.clone(), no_cancel()).await?;
    assert_eq!(auto.tool, "proptest");
    assert_eq!(auto.status, VerifyStatus::Passed, "{:?}", auto.log);
    assert_eq!(auto.summary.passed, 2);
    req.params.cases = Some(10);
    req.params.target = Some("roundtrip".into());
    let one = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(one.status, VerifyStatus::Failed);
    assert_eq!(one.summary.checked, 1);
    assert!(lane.join("proptest/debug").exists() && lane.join("loom/debug").exists());
    assert!(!s.root.join("target").exists() && !s.base.join("wrong-build").exists());
    Ok(())
}

#[tokio::test]
async fn disabled_qualified_harness_cannot_be_certified_by_an_ordinary_test() -> Result<()> {
    let s = Sandbox::new()?;
    let tests = s.root.join("crates/core/tests");
    fs::create_dir_all(&tests)?;
    fs::write(
        tests.join("modules.rs"),
        r#"
            #[cfg(any())]
            mod prop { proptest! { fn roundtrip() {} } }
            mod unit { #[test] fn roundtrip() {} }
            mod otherprop { #[test] fn roundtrip() {} }
            #[cfg(loom)]
            mod tests { #[test] fn no_deadlock() {} }
        "#,
    )?;
    let mut req = s.verify(VerifyKind::Harness);
    req.params.packages = vec!["core".into()];
    for target in [None, Some("roundtrip"), Some("prop::roundtrip")] {
        req.params.target = target.map(str::to_owned);
        let result = s.cargo.run_l4(req.clone(), no_cancel()).await?;
        assert_eq!(result.status, VerifyStatus::NoTargets, "{:?}", result.log);
        assert_eq!(result.summary.passed, 0);
        assert!(result.log.command.ends_with("-- prop::roundtrip"));
        // Libtest's own substring match accepts otherprop::roundtrip.
        assert!(
            result
                .log
                .stdout_tail
                .contains("test otherprop::roundtrip ... ok")
        );
    }
    req.params.target = Some("no_deadlock".into());
    let loom = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(loom.status, VerifyStatus::Passed, "{:?}", loom.log);
    assert!(loom.log.command.ends_with("-- tests::no_deadlock"));
    assert_eq!(loom.summary.passed, 1);
    assert!(loom.findings.is_empty());
    Ok(())
}

#[tokio::test]
async fn scoped_mutants_and_kani_results() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo-mutants", r#"
        test "$2" = "--in-place=false" && test "$3" = "--output" || exit 22
        test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR" || exit 23
        case "$4" in "$CARGO_TARGET_DIR"/*) ;; *) exit 24;; esac
        mkdir "$4/mutants.out"
        echo '{"outcomes":[{"summary":"CaughtMutant"},{"summary":"MissedMutant","scenario":{"Mutant":{"name":"src/a.rs:1:1: replace foo"}}}]}' > "$4/mutants.out/outcomes.json"
        exit 2
    "#)?;
    s.script(
        "cargo-kani",
        r#"
        echo "VERIFICATION:- FAILED"
        echo "Counterexample: x = 8"
        exit 1
    "#,
    )?;
    let mut req = s.verify(VerifyKind::Mutants);
    req.params.packages = vec!["core".into()];
    req.params.files = vec![s.root.join("crates/core/src/lib.rs")];
    req.params.target = Some("foo.*".into());
    let mutants = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(mutants.status, VerifyStatus::Failed, "{:?}", mutants.log);
    assert_eq!(mutants.summary.checked, 2);
    assert!(
        mutants
            .log
            .command
            .contains("--package core --file crates/core/src/lib.rs --re foo.*")
    );
    assert!(mutants.findings[0].summary.contains("replace foo"));

    fs::write(
        s.root.join("crates/core/src/lib.rs"),
        "#[kani::proof] fn prove() {}",
    )?;
    let mut req = s.verify(VerifyKind::Harness);
    req.params.harness_kind = Some(HarnessKind::Kani);
    let kani = s.cargo.run_l4(req, no_cancel()).await?;
    assert_eq!(kani.status, VerifyStatus::Failed, "{:?}", kani.log);
    assert!(kani.log.command.contains("kani --harness prove -p core"));
    assert!(
        kani.findings[0]
            .counterexample
            .as_deref()
            .unwrap()
            .contains("x = 8")
    );
    Ok(())
}

#[tokio::test]
async fn proof_timeout_preserves_partial_log_and_empty_output_is_not_a_pass() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo-kani", "exit 0")?;
    s.script(
        "cargo",
        "echo started; if test \"$3\" = slow; then exec sleep 30; fi",
    )?;
    let mut req = s.verify(VerifyKind::Harness);
    req.params.harness_kind = Some(HarnessKind::Kani);
    req.params.target = Some("empty".into());
    assert_eq!(
        s.cargo.run_l4(req.clone(), no_cancel()).await?.status,
        VerifyStatus::NoTargets
    );
    req.params.target = Some("slow".into());
    req.params.timeout_ms = Some(200);
    let run = timeout(Duration::from_secs(3), s.cargo.run_l4(req, no_cancel())).await??;
    assert_eq!(run.status, VerifyStatus::TimedOut);
    assert!(run.log.stdout_tail.contains("started"));
    assert_eq!(run.log.exit_code, None);
    Ok(())
}

#[tokio::test]
async fn auto_linker_uses_available_linux_tools_in_priority_order_or_the_native_lane() -> Result<()>
{
    let mut s = Sandbox::new()?;
    s.env.insert("PATH".into(), "/nonexistent".into());
    s.script(
        "cargo",
        r#"
        test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR" || exit 20
        printf '%s\n' "$CARGO_TARGET_DIR" "$RUSTFLAGS"
    "#,
    )?;

    // Add tools cumulatively. Wild alone must not displace another linker.
    for (add, dir, flag) in [
        (None, "-l3", ""),
        (Some("ld.wild"), "-l3", ""),
        (Some("ld.lld"), "-l3/lld", "-C link-arg=-fuse-ld=lld"),
        (Some("ld.mold"), "-l3/mold", "-C link-arg=-fuse-ld=mold"),
        (Some("mold"), "-l3/mold", "-C link-arg=-fuse-ld=mold"),
        (
            Some("clang"),
            "-l3/wild",
            "-C linker=clang -C link-arg=--ld-path=",
        ),
        (
            Some("wild"),
            "-l3/wild",
            "-C linker=clang -C link-arg=--ld-path=",
        ),
    ] {
        if let Some(name) = add {
            s.script(name, "exit 0")?;
        }
        let mut req = s.tests();
        req.linker = Some(LinkerKind::Auto);
        let result = s.cargo.run_l3(req, no_cancel()).await?;
        assert!(result.build_error.is_none(), "{:?}", result.log);
        let (dir, flag) = if cfg!(target_os = "linux") {
            (dir, flag)
        } else {
            ("-l3", "")
        };
        let mut output = result.log.stdout_tail.lines();
        assert!(output.next().unwrap().ends_with(dir), "{:?}", result.log);
        let flags = output.next().unwrap();
        if dir == "-l3/wild" {
            let name = if add == Some("clang") {
                "ld.wild"
            } else {
                "wild"
            };
            assert_eq!(
                flags,
                format!("{flag}{}/cargo/bin/{name}", s.base.display())
            );
        } else {
            assert_eq!(flags, flag);
        }
    }
    Ok(())
}

#[tokio::test]
async fn l3_accelerators_preserve_client_flags_and_isolate_artifacts() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.env.insert("PATH".into(), "/nonexistent".into());
    for name in ["mold", "wild"] {
        s.script(name, "exit 0")?;
    }
    s.script("rustup", "echo rustc-codegen-cranelift-preview-host")?;
    s.script(
        "cargo",
        r#"
        test "$CARGO_TARGET_DIR" = "$CARGO_BUILD_BUILD_DIR" || exit 20
        echo "$CARGO_TARGET_DIR"
        echo "$RUSTFLAGS"
        echo "$CARGO_ENCODED_RUSTFLAGS"
    "#,
    )?;
    let mut req = s.tests();
    req.env.insert("RUSTFLAGS".into(), "--cfg use_foo".into());
    for (linker, dir, flag) in [
        (LinkerKind::Lld, "-l3", "link-arg=-fuse-ld=lld"),
        (LinkerKind::Mold, "-l3/mold", "link-arg=-fuse-ld=mold"),
        (LinkerKind::Wild, "-l3/wild", "link-arg=--ld-path="),
    ] {
        req.linker = Some(linker);
        let run = s.cargo.run_l3(req.clone(), no_cancel()).await?;
        assert!(run.build_error.is_none());
        let tail = &run.log.stdout_tail;
        assert!(tail.lines().next().unwrap().ends_with(dir), "{tail}");
        assert!(
            tail.contains("--cfg use_foo") && tail.contains(flag),
            "{tail}"
        );
    }
    req.linker = Some(LinkerKind::Default);
    req.codegen = Some(CodegenKind::Cranelift);
    req.env
        .insert("CARGO_ENCODED_RUSTFLAGS".into(), "--cfg\x1fabc".into());
    let run = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(run.log.command.starts_with("cargo +nightly test"));
    assert!(run.log.stdout_tail.contains("-l3/cranelift\n"));
    assert!(
        run.log
            .stdout_tail
            .contains("--cfg\x1fabc\x1f-Zcodegen-backend=cranelift")
    );
    Ok(())
}

#[tokio::test]
async fn mutants_copy_only_flag_compatibility_and_build_errors() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script(
        "cargo-mutants",
        r#"
        if test "$2" = --in-place=false; then
            echo "error: unexpected value 'false' for '--in-place' found; no more were expected" >&2
            exit 2
        fi
        test "$2" = --output || exit 23
        echo 'CAUGHT src/a.rs:5:2: replace x'
        echo 'MISSED src/a.rs:3:2: delete !' >&2
        exit 2
    "#,
    )?;
    let run = s
        .cargo
        .run_l4(s.verify(VerifyKind::Mutants), no_cancel())
        .await?;
    assert_eq!(run.status, VerifyStatus::Failed, "{:?}", run.log);
    assert_eq!((run.summary.passed, run.summary.failed), (1, 1));
    assert!(!run.log.command.contains("--in-place"));
    s.script(
        "cargo-mutants",
        "echo 'error: baseline failed to compile' >&2; exit 4",
    )?;
    let build = s
        .cargo
        .run_l4(s.verify(VerifyKind::Mutants), no_cancel())
        .await?;
    assert_eq!(build.status, VerifyStatus::BuildError);
    assert!(build.build_error.unwrap().message.contains("baseline"));
    assert_eq!(build.summary.checked, 0);
    Ok(())
}
