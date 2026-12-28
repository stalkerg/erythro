use super::*;

fn selected_tests(s: &Sandbox, selection: AffectedSelection) -> L3RunRequest {
    let mut req = s.tests();
    req.mode = TestRunMode::Affected;
    req.spec.workspace = selection.full_workspace;
    req.spec.packages = selection.packages;
    req.spec.target_args = selection.target_args;
    req
}

#[tokio::test]
async fn library_selection_checks_current_binary_roots_and_target_discovery() -> Result<()> {
    let s = Sandbox::new()?;
    let leaf = s.root.join("crates/leaf-a");
    let lib = "crates/leaf-a/src/lib.rs";
    fs::remove_dir_all(leaf.join("tests"))?;
    fs::write(leaf.join("src/main.rs"), "fn main() {}")?;
    let library = s.affected(&[lib]).await?;
    assert_eq!(library.target_args, ["--lib"]);
    assert_eq!(library.reason, "affected_targets:leaf-a:lib");

    // Cargo auto-discovers these targets without any manifest change.
    fs::create_dir_all(leaf.join("tests/api"))?;
    fs::write(leaf.join("tests/api/main.rs"), "#[test] fn api() {}")?;
    fs::create_dir(leaf.join("src/bin"))?;
    let tool = leaf.join("src/bin/tool.rs");
    fs::write(&tool, "fn main() {}")?;
    let selection = s.affected(&[lib, "crates/leaf-a/src/model.rs"]).await?;
    assert_eq!(selection.target_args, ["--lib", "--tests"]);
    assert_eq!(selection.reason, "affected_targets:leaf-a:lib,tests");
    assert!(!selection.full_workspace);
    let result = s
        .cargo
        .run_l3(selected_tests(&s, selection), no_cancel())
        .await?;
    assert_eq!(result.summary.passed, 3, "{:?}", result.log);
    assert!(result.tests.iter().any(|test| test.name == "api"));
    assert!(result.log.command.contains("--lib --tests") && !result.complete);
    let helper = s.affected(&["crates/leaf-a/tests/api/setup.rs"]).await?;
    assert_eq!(helper.target_args, ["--test", "api"]);

    // Re-read every binary root even while the metadata cache is warm.
    fs::write(leaf.join("src/main.rs"), "mod model; fn main() {}")?;
    for file in ["model.rs", "model/mod.rs", "model/nested.rs"] {
        let selection = s.affected(&[&format!("crates/leaf-a/src/{file}")]).await?;
        assert_eq!(selection.reason, "affected_crates:leaf-a");
        assert!(selection.target_args.is_empty());
    }
    fs::write(&tool, [0xff])?;
    assert!(s.affected(&[lib]).await?.target_args.is_empty());
    Ok(())
}

#[tokio::test]
async fn mixed_or_unknown_edits_keep_the_whole_package() -> Result<()> {
    let s = Sandbox::new()?;
    let main = "crates/leaf-a/src/main.rs";
    let lib = "crates/leaf-a/src/lib.rs";
    let test = "crates/leaf-a/tests/a_quote.rs";
    let data = "crates/leaf-a/tests/data/reading.txt";
    fs::write(s.root.join(main), "fn main() {}")?;
    for paths in [
        [main, lib],
        [test, lib],
        [test, main],
        [test, data],
        [lib, "crates/leaf-a/src/data.json"],
        [lib, "crates/leaf-a/src/bin/tool/other.rs"],
    ] {
        let selection = s.affected(&paths).await?;
        assert_eq!(selection.packages, ["leaf-a"]);
        assert_eq!(selection.reason, "affected_crates:leaf-a", "{paths:?}");
        assert!(selection.target_args.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn targeted_checks_override_all_targets() -> Result<()> {
    let s = Sandbox::new()?;
    fs::write(
        s.root.join("crates/leaf-a/tests/a_fixture.rs"),
        "compile_error!(\"unselected test\");",
    )?;
    for command in [CheckCommand::Check, CheckCommand::Clippy] {
        let mut req = s.check();
        req.spec.command = command;
        req.spec.packages = vec!["leaf-a".into()];
        req.spec.target_kinds = TargetKindScope::AllTargets;
        req.spec.target_args = vec!["--test".into(), "a_quote".into()];
        let result = s.cargo.run_l2(req, no_cancel()).await?;
        assert_eq!(result.status, DiagnosticStatus::Ok, "{:?}", result.log);
        assert!(result.log.command.contains("--test a_quote"));
        assert!(!result.log.command.contains("--all-targets"));
    }
    Ok(())
}

#[tokio::test]
async fn real_l3_targets_with_nextest_and_cargo_test() -> Result<()> {
    let mut s = Sandbox::new()?;
    let leaf_a = s.root.join("crates/leaf-a");
    let leaf_b = s.root.join("crates/leaf-b");
    fs::write(
        leaf_a.join("src/main.rs"),
        "fn main() {} #[test] fn binary_only() {}",
    )?;
    fs::write(
        leaf_a.join("tests/a_fixture.rs"),
        "compile_error!(\"unselected integration test\");",
    )?;
    fs::remove_dir_all(leaf_b.join("tests"))?;
    fs::write(
        leaf_b.join("src/main.rs"),
        "compile_error!(\"unselected heavy binary\");",
    )?;
    for runner in ["cargo-nextest", "cargo-test"] {
        if runner == "cargo-nextest" {
            if !std::env::split_paths(&s.env["PATH"]).any(|dir| dir.join(runner).is_file()) {
                continue;
            }
        } else {
            // Exercise the real Cargo fallback even when nextest is installed.
            s.script(
                "cargo-nextest",
                "echo 'error: unsupported libtest-json' >&2; exit 2",
            )?;
        }
        for (path, args, expected) in [
            (
                "leaf-a/tests/a_quote.rs",
                "--test a_quote",
                &["quotes_trimmed_reading", "rejects_negative_reading"][..],
            ),
            ("leaf-a/src/main.rs", "--bin leaf-a", &["binary_only"][..]),
            (
                "leaf-b/src/lib.rs",
                "--lib",
                &["tests::empty_batch", "tests::sums_multiple_readings"][..],
            ),
        ] {
            let selection = s.affected(&[&format!("crates/{path}")]).await?;
            assert_eq!(selection.target_args.join(" "), args);
            let reason = selection.reason.clone();
            let mut req = selected_tests(&s, selection);
            req.include_doctests = args.starts_with("--bin");
            let result = s.cargo.run_l3(req, no_cancel()).await?;
            assert_eq!(result.backend, runner, "{:?}", result.log);
            assert!(
                !result.complete && result.build_error.is_none(),
                "{:?}",
                result.log
            );
            assert_eq!(result.selection_reason, Some(reason));
            assert_eq!(result.log.exit_code, Some(0), "{:?}", result.log);
            let mut tests: Vec<_> = result
                .tests
                .iter()
                .filter(|test| !test.binary_id.starts_with("doctest:"))
                .map(|test| test.name.as_str())
                .collect();
            tests.sort_unstable();
            assert_eq!(tests, expected, "{:?}", result.log);
            let mut commands = result.log.command.lines();
            let command = commands.next().unwrap();
            assert!(command.contains(args) && !command.contains("--tests"));
            if args.starts_with("--bin") {
                let docs = commands.next().unwrap();
                assert!(docs.contains("--doc") && !docs.contains("--bin"));
                assert_eq!(result.summary.passed, 2);
            }
        }
    }
    Ok(())
}
