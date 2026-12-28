use std::path::PathBuf;

use erythro_protocol::*;

use super::*;

fn parse(args: &str) -> Cli {
    Cli::try_parse_from(std::iter::once("erythro").chain(args.split_whitespace())).unwrap()
}

fn rpc(args: &str) -> RpcRequest {
    let cli = parse(args);
    cli.command
        .request(ClientContext {
            root: cli.root,
            ..Default::default()
        })
        .unwrap()
}

#[test]
fn clap_graph_and_global_flags() {
    Cli::command().debug_assert();
    let cli = parse(
        "daemon start --jobs 3 --socket run.sock --lanes-dir lanes --trust-file db --debounce-ms 0",
    );
    assert_eq!(cli.socket, Some("run.sock".into()));
    assert!(
        matches!(cli.command, Command::Daemon(Daemon::Start { jobs: Some(j), .. }) if j.get() == 3)
    );
    assert!(Cli::try_parse_from(["erythro", "daemon", "start", "--jobs", "0"]).is_err());
    assert_eq!(rpc("daemon stop").method, "daemon.shutdown");
    assert_eq!(rpc("daemon shutdown").method, "daemon.shutdown");
    assert_eq!(rpc("daemon status").method, "daemon.ping");
    assert_eq!(rpc("trust --untrust --json").params["trusted"], false);
    assert_eq!(rpc("logs --job-id 8 --tail 10").params["tail_lines"], 10);
    assert_eq!(rpc("cancel --job-id 8").params["job_id"], "8");
    assert!(parse("check --json --full").full);
    assert_eq!(parse("--json check").json, Some(None));
    assert_eq!(
        parse("context refs --symbol Config --json").json,
        Some(None)
    );
    assert!(parse("--full context outline lib.rs").full);
    assert!(Cli::try_parse_from(["erythro", "check", "--pretty", "--full"]).is_err());
    assert!(Cli::try_parse_from(["erythro", "check", "--json", "--pretty"]).is_err());
}

#[test]
fn deny_warnings_is_opt_in_for_check_and_clippy() {
    for (args, command) in [("check", "check"), ("check --clippy", "clippy")] {
        assert_eq!(rpc(args).params["deny_warnings"], false);
        let req = rpc(&format!("{args} --deny-warnings"));
        assert_eq!(req.params["command"], command);
        assert_eq!(req.params["deny_warnings"], true);
    }
}

#[test]
fn check_maps_spec_and_rejects_ambiguous_targets() {
    assert_eq!(rpc("check").params["retry_superseded"], false);
    assert_eq!(
        rpc("check --retry-superseded").params["retry_superseded"],
        true
    );
    let req = rpc(
        "--root /repo check --clippy --package a -p b --lib --target host --features one,two --no-default-features --min-level l1 --wait-ms 17 --severity warning --limit 2 --diff-from 9 --force-refresh --touched a.rs --touched b.rs --unlocked",
    );
    assert_eq!(req.method, "diagnostics.get");
    let p: DiagnosticsGetParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.ctx.root, Some("/repo".into()));
    assert_eq!(p.command, Some(CheckCommand::Clippy));
    assert_eq!(p.packages, ["a", "b"]);
    assert_eq!(p.target_kinds, Some(TargetKindScope::Lib));
    assert_eq!(p.target_triple.as_deref(), Some("host"));
    assert_eq!(p.features, ["one", "two"]);
    assert_eq!(p.min_level, Some(CheckLevel::L1));
    assert_eq!(p.severity, Some(DiagnosticSeverity::Warning));
    assert_eq!(p.touched_paths.len(), 2);
    assert_eq!(p.diff_from_revision, Some(9));
    assert_eq!(p.lockfile_mode, Some(LockfileMode::Unlocked));
    assert!(Cli::try_parse_from(["erythro", "check", "--lib", "--all-targets"]).is_err());
    assert!(Cli::try_parse_from(["erythro", "check", "--workspace", "-p", "a"]).is_err());
    assert_eq!(
        rpc("check --workspace --all-targets").params["workspace"],
        true
    );
}

#[test]
fn test_and_context_mapping() {
    let affected = rpc("test --mode affected --touched src/lib.rs");
    assert_eq!(affected.params["mode"], "affected");
    assert_eq!(affected.params["touched_paths"][0], "src/lib.rs");
    let req = rpc(
        "test --mode filter --filter smoke -p leaf --doctests --all-features --timeout-ms 200 --touched lib.rs",
    );
    assert_eq!(req.method, "tests.run");
    let p: TestsRunParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.mode, Some(TestRunMode::Filter));
    assert_eq!(p.filter.as_deref(), Some("smoke"));
    assert!(p.all_features && p.include_doctests);
    assert_eq!(p.timeout_ms, Some(200));
    assert_eq!(rpc("context refs lib.rs 3 8 --limit 2").params["col"], 8);
    assert_eq!(
        rpc("context search Foo --include-deps=false").params["include_deps"],
        false
    );
    let outline = rpc("context outline src/lib.rs");
    assert_eq!(outline.method, "context.outline");
    assert_eq!(outline.params["path"], "src/lib.rs");
    assert!(outline.params.get("file").is_none());
    assert!(Cli::try_parse_from(["erythro", "context", "symbol", "lib.rs", "0", "1"]).is_err());
}

#[test]
fn context_batch_shorthand_preserves_order_names_and_aliases() {
    let req = rpc(
        "--root /repo context batch symbol:DaemonConfig refs:DaemonConfig::max_pss_mb impls:SemanticBackend outline:src/lib.rs search:Watch expand:my_macro effects:load",
    );
    assert_eq!(req.method, "context.batch");
    assert_eq!(req.params["root"], "/repo");
    let q = &req.params["queries"];
    assert_eq!(q[0]["symbol"], "DaemonConfig");
    assert_eq!(q[1]["symbol"], "DaemonConfig::max_pss_mb");
    assert_eq!(q[2]["symbol"], "SemanticBackend");
    assert_eq!(q[3]["path"], "src/lib.rs");
    assert_eq!(q[4]["query"], "Watch");
    assert_eq!(q[4]["include_deps"], true);
    assert_eq!(q[5]["symbol"], "my_macro");
    assert_eq!(q[6]["symbol"], "load");
    let canonical = rpc(
        "context batch symbol:DaemonConfig references:DaemonConfig::max_pss_mb implementations:SemanticBackend outline:src/lib.rs search_api:Watch expand_macro:my_macro effects:load",
    );
    assert_eq!(canonical.params["queries"], *q);
    let p: ContextBatchParams = serde_json::from_value(req.params).unwrap();
    let kinds: Vec<_> = p.queries.iter().map(ContextBatchQuery::kind_name).collect();
    assert_eq!(
        kinds,
        [
            "symbol",
            "references",
            "implementations",
            "outline",
            "search_api",
            "expand_macro",
            "effects"
        ]
    );
}

#[test]
fn context_batch_json_and_stdin_accept_structured_queries() {
    let data = r#"[
        {"kind":"references","file":"my lib.rs","line":2,"col":9,"limit":3},
        {"kind":"search_api","query":"Foo","include_deps":false},
        {"kind":"outline","file":"a.rs"},
        {"kind":"outline","path":"b.rs"}
    ]"#;
    let cli =
        Cli::try_parse_from(["erythro", "context", "batch", "--json", data, "--pretty"]).unwrap();
    assert!(cli.pretty);
    assert_eq!(cli.json, Some(Some(data.into())));
    let req = cli.command.request(ClientContext::default()).unwrap();
    assert_eq!(req.method, "context.batch");
    let q = &req.params["queries"];
    assert_eq!(q[0]["file"], "my lib.rs");
    assert_eq!(q[0]["line"], 2);
    assert_eq!(q[0]["col"], 9);
    assert_eq!(q[0]["limit"], 3);
    assert_eq!(q[1]["include_deps"], false);
    assert_eq!(q[2], json!({"kind":"outline","path":"a.rs"}));
    assert_eq!(q[3], json!({"kind":"outline","path":"b.rs"}));
    let Command::Context(Context::Batch(batch)) = parse("context batch --stdin").command else {
        panic!("expected batch");
    };
    let from_stdin = batch
        .request(ClientContext::default(), data.as_bytes())
        .unwrap();
    assert_eq!(from_stdin.params, req.params);
}

#[test]
fn context_batch_requires_exactly_one_source_and_valid_read_only_lookups() {
    for args in [
        "",
        "symbol:Config --stdin",
        "--json [] --stdin",
        "refs:x --json []",
        "--json",
        "rename:old",
        "batch:other",
        "missing_colon",
    ] {
        assert!(
            Cli::try_parse_from(
                ["erythro", "context", "batch"]
                    .into_iter()
                    .chain(args.split_whitespace())
            )
            .is_err(),
            "{args}"
        );
    }
    for args in [
        "--json []",
        "--json {}",
        "--json not-json",
        "refs:x outline:",
        "search:",
        "effects:",
        r#"--json [{"kind":"outline","file":""}]"#,
        r#"--json [{"kind":"outline","path":""}]"#,
        r#"--json [{"kind":"outline","file":"a.rs","path":"b.rs"}]"#,
        r#"--json [{"kind":"symbol","symbol":"x","line":1}]"#,
        r#"--json [{"kind":"references","file":"a.rs","line":1,"col":0}]"#,
        r#"--json [{"kind":"rename","symbol":"x","new_name":"y"}]"#,
    ] {
        assert!(
            parse(&format!("context batch {args}"))
                .command
                .request(ClientContext::default())
                .is_err(),
            "{args}"
        );
    }
    let specs = "symbol:Config ".repeat(MAX_CONTEXT_BATCH);
    let at_limit = rpc(&format!("context batch {specs}"));
    assert_eq!(
        at_limit.params["queries"].as_array().unwrap().len(),
        MAX_CONTEXT_BATCH
    );
    assert!(
        parse(&format!("context batch {specs}symbol:Config"))
            .command
            .request(ClientContext::default())
            .is_err()
    );
}

#[test]
fn context_accepts_names_with_optional_file_and_line_or_exact_positions() {
    for (command, method) in [
        ("symbol", "context.symbol"),
        ("refs", "context.references"),
        ("impls", "context.implementations"),
        ("expand", "context.expand_macro"),
    ] {
        for (args, file, line) in [
            ("--symbol Config::secret", None, None),
            ("--symbol Config::secret lib.rs", Some("lib.rs"), None),
            (
                "--symbol Config::secret --file lib.rs",
                Some("lib.rs"),
                None,
            ),
            (
                "--symbol Config::secret lib.rs --line 42",
                Some("lib.rs"),
                Some(42),
            ),
            (
                "--symbol Config::secret --file lib.rs --line 42",
                Some("lib.rs"),
                Some(42),
            ),
        ] {
            let req = rpc(&format!("context {command} {args}"));
            assert_eq!(req.method, method);
            assert_eq!(req.params["symbol"], "Config::secret");
            assert_eq!(req.params["file"], json!(file));
            assert_eq!(req.params["line"], json!(line));
            assert!(req.params["col"].is_null());
        }
        for args in ["lib.rs 3 8", "--file lib.rs --line 3 --col 8"] {
            let req = rpc(&format!("context {command} {args}"));
            assert_eq!(req.method, method);
            assert_eq!(req.params["file"], "lib.rs");
            assert_eq!(req.params["line"], 3);
            assert_eq!(req.params["col"], 8);
            assert!(req.params["symbol"].is_null());
        }
    }
    for command in ["refs", "impls"] {
        for args in [
            "lib.rs 3 8",
            "--symbol Handler",
            "--symbol Handler lib.rs --line 3",
        ] {
            let req = rpc(&format!("context {command} {args} --limit 7"));
            assert_eq!(req.params["limit"], 7);
        }
    }
}

#[test]
fn context_rejects_missing_or_conflicting_targets_before_rpc() {
    for (args, message) in [
        ("context symbol", "provide a symbol"),
        ("context refs lib.rs", "provide a symbol"),
        ("context impls lib.rs 3", "provide a symbol"),
        ("context expand --symbol=", "symbol must not be empty"),
        ("context refs --symbol A --line 3", "line requires file"),
        ("context symbol lib.rs --col 2", "col requires line"),
        ("context refs lib.rs 3 2 --symbol A", "not both"),
        ("context refs lib.rs --symbol A --file other.rs", "not both"),
        ("context rename --symbol old", "requires new_name"),
        (
            "context rename --symbol old src/lib.rs",
            "requires new_name",
        ),
        (
            "context rename --symbol old --file lib.rs",
            "requires new_name",
        ),
        (
            "context rename --symbol old --to=",
            "new_name must not be empty",
        ),
        ("context rename --to new", "provide a symbol"),
        (
            "context rename --symbol old --to new --line 1",
            "line requires file",
        ),
        ("context rename --symbol old lib.rs 2 4 new", "not both"),
        ("context rename lib.rs 0 4 new", "positive integer"),
        ("effects", "requires a file or symbol"),
        ("effects --symbol=", "symbol must not be empty"),
        ("effects lib.rs --col 3", "col requires line"),
        ("effects --symbol run --line 1", "line requires file"),
    ] {
        let error = parse(args)
            .command
            .request(ClientContext::default())
            .unwrap_err();
        assert!(error.to_string().contains(message), "{args}: {error}");
    }
    for args in [
        "context refs --symbol A lib.rs --line 0",
        "context impls lib.rs 1 2 --line 3",
        "context expand lib.rs 1 2 --col 3",
        "context rename lib.rs 1 2 new --to other",
        "context rename --symbol old --to first --new-name second",
    ] {
        assert!(
            Cli::try_parse_from(std::iter::once("erythro").chain(args.split_whitespace())).is_err(),
            "{args}"
        );
    }
}

#[test]
fn test_runner_overrides_and_trailing_args_are_opt_in() {
    let defaults = rpc("test").params;
    assert!(defaults["test_threads"].is_null());
    assert_eq!(defaults["extra_args"], json!([]));
    assert_eq!(defaults["no_hooks"], false);
    let req = rpc("test --test-threads 2 --no-hooks -- --skip slow --exact");
    let p: TestsRunParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.test_threads, Some(2));
    assert!(p.no_hooks);
    assert_eq!(p.extra_args, ["--skip", "slow", "--exact"]);
    assert!(Cli::try_parse_from(["erythro", "test", "--test-threads", "0"]).is_err());
    assert!(Cli::try_parse_from(["erythro", "test", "--skip", "slow"]).is_err());
}

#[test]
fn context_rename_is_a_preview_unless_apply_is_explicit() {
    for apply in [false, true] {
        let flag = if apply { " --apply" } else { "" };
        let req = rpc(&format!("context rename src/lib.rs 3 9 new_name{flag}"));
        assert_eq!(req.method, "context.rename");
        let p: ContextRenameParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.file, Some(PathBuf::from("src/lib.rs")));
        assert_eq!((p.line, p.col), (Some(3), Some(9)));
        assert!(p.symbol.is_none());
        assert_eq!(p.new_name, "new_name");
        assert_eq!(p.apply, apply);
    }
    assert!(
        Cli::try_parse_from(["erythro", "context", "rename", "lib.rs", "1", "0", "x"]).is_err()
    );
    assert!(Cli::try_parse_from(["erythro", "context", "rename", "lib.rs", "1", "1"]).is_err());
}

#[test]
fn rename_by_symbol_distinguishes_files_from_positional_names() {
    for (args, file, line) in [
        ("--to renamed", None, None),
        ("--new-name renamed", None, None),
        ("renamed", None, None),
        ("--to renamed src/lib.rs", Some("src/lib.rs"), None),
        (
            "src/lib.rs --new-name renamed --line 1",
            Some("src/lib.rs"),
            Some(1),
        ),
        (
            "--to renamed --file src/lib.rs --line 1",
            Some("src/lib.rs"),
            Some(1),
        ),
        ("--file src/lib.rs renamed", Some("src/lib.rs"), None),
        ("src/lib.rs renamed", Some("src/lib.rs"), None),
    ] {
        for (flag, apply) in [("", false), ("--apply", true)] {
            let req = rpc(&format!(
                "context rename --symbol Config::old {args} {flag}"
            ));
            assert_eq!(req.method, "context.rename");
            assert_eq!(req.params["symbol"], "Config::old");
            assert_eq!(req.params["file"], json!(file));
            assert_eq!(req.params["line"], json!(line));
            assert!(req.params["col"].is_null());
            assert_eq!(req.params["new_name"], "renamed");
            assert_eq!(req.params["apply"], apply);
        }
    }
    assert_eq!(
        rpc("context rename --symbol old renamed").params["new_name"],
        "renamed"
    );
}

#[test]
fn test_accelerators_are_opt_in_and_typed() {
    let baseline = rpc("test");
    assert!(baseline.params["linker"].is_null() && baseline.params["codegen"].is_null());
    for linker in ["default", "auto", "lld", "mold", "wild"] {
        for codegen in ["llvm", "cranelift"] {
            let run = rpc(&format!("test --linker {linker} --codegen {codegen}"));
            assert_eq!(run.params["linker"], linker);
            assert_eq!(run.params["codegen"], codegen);
        }
    }
    assert!(Cli::try_parse_from(["erythro", "test", "--linker", "custom"]).is_err());
    assert!(Cli::try_parse_from(["erythro", "test", "--codegen", "custom"]).is_err());
}

#[test]
fn verify_subcommands_select_the_right_rpc_and_scope() {
    assert!(matches!(parse("doctor --pretty").command, Command::Doctor));
    let discover = rpc("verify discover --package core -p api");
    assert_eq!(discover.method, "verify.discover");
    assert_eq!(discover.params["packages"], json!(["core", "api"]));
    assert!(discover.params.get("kind").is_none());
    for (args, kind) in [
        ("miri", VerifyKind::Miri),
        ("sanitizer --sanitizer thread", VerifyKind::Sanitizer),
        ("mutants --file a.rs --file b.rs", VerifyKind::Mutants),
        ("harness --kind proptest --cases 64", VerifyKind::Harness),
    ] {
        let req = rpc(&format!(
            "verify {args} --root /repo -p a --package b --target smoke --timeout-ms 400"
        ));
        assert_eq!(req.method, "verify.run");
        let p: VerifyRunParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(p.kind, kind);
        assert_eq!(p.ctx.root, Some("/repo".into()));
        assert_eq!(p.packages, ["a", "b"]);
        assert_eq!(p.target.as_deref(), Some("smoke"));
        assert_eq!(p.timeout_ms, Some(400));
        assert_eq!(
            p.sanitizer,
            (kind == VerifyKind::Sanitizer).then_some(SanitizerKind::Thread)
        );
        assert_eq!(
            p.harness_kind,
            (kind == VerifyKind::Harness).then_some(HarnessKind::Proptest)
        );
        assert_eq!(p.cases, (kind == VerifyKind::Harness).then_some(64));
        if kind == VerifyKind::Mutants {
            assert_eq!(p.files, [PathBuf::from("a.rs"), PathBuf::from("b.rs")]);
        } else {
            assert!(p.files.is_empty());
        }
    }
    for args in [
        "verify discover --target smoke",
        "verify miri --file a.rs",
        "verify sanitizer --sanitizer memory",
        "verify mutants --cases 1",
        "verify harness --kind custom",
        "verify harness --cases 0",
    ] {
        assert!(
            Cli::try_parse_from(std::iter::once("erythro").chain(args.split_whitespace())).is_err(),
            "{args}"
        );
    }
}

#[test]
fn docs_defaults_and_aliases_discover_erythro_and_rust() {
    for args in [
        "docs",
        "docs --self",
        "docs self",
        "docs erythro",
        "docs --rust",
    ] {
        let req = rpc(args);
        assert_eq!(req.method, "docs.capabilities");
        assert_eq!(req.params["include_self"], args != "docs --rust");
        assert_eq!(req.params["include_rust"], true);
    }
    assert!(parse("docs --rust --pretty").pretty);
}

#[test]
fn docs_crates_and_search_have_different_std_defaults() {
    let crates = rpc("docs --crates");
    assert_eq!(crates.method, "docs.crates");
    assert_eq!(crates.params["include_deps"], true);
    assert_eq!(crates.params["include_std"], true);
    let local = rpc("docs --crates --no-deps --no-std");
    assert_eq!(local.params["include_deps"], false);
    assert_eq!(local.params["include_std"], false);

    let search = rpc("docs --search watch");
    assert_eq!(search.method, "docs.search");
    assert_eq!(search.params["query"], "watch");
    assert_eq!(search.params["include_deps"], true);
    assert_eq!(search.params["include_std"], false);
    assert!(search.params["crate_name"].is_null() && search.params["limit"].is_null());
    let req = rpc("--root /repo docs --search init --crate std --no-deps --std --limit 3");
    let p: DocsSearchParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.ctx.root, Some("/repo".into()));
    assert_eq!(p.crate_name.as_deref(), Some("std"));
    assert_eq!(p.limit, Some(3));
    assert!(!p.include_deps && p.include_std);
}

#[test]
fn docs_item_forwards_the_path_child_budget_and_global_full_flag() {
    let req = rpc("docs tokio::sync::watch");
    assert_eq!(req.method, "docs.item");
    assert_eq!(req.params["path"], "tokio::sync::watch");
    assert_eq!(
        rpc("docs tokio@1.55.0::sync").params["path"],
        "tokio@1.55.0::sync"
    );
    assert!(req.params["max_children"].is_null());
    assert_eq!(req.params["include_full_docs"], false);
    for args in [
        "--full docs std::sync::OnceLock --max-children 5",
        "docs std::sync::OnceLock --max-children 5 --full",
    ] {
        let p: DocsItemParams = serde_json::from_value(rpc(args).params).unwrap();
        assert_eq!(p.path, "std::sync::OnceLock");
        assert_eq!(p.max_children, Some(5));
        assert!(p.include_full_docs);
    }
}

#[test]
fn docs_batches_multiple_paths_in_order_even_with_capability_aliases() {
    let req = rpc("docs tokio::sync::watch::Sender tokio::sync::watch::Receiver");
    assert_eq!(req.method, "docs.items");
    assert_eq!(
        req.params["paths"],
        json!(["tokio::sync::watch::Sender", "tokio::sync::watch::Receiver"])
    );
    assert!(req.params["max_children"].is_null());
    assert_eq!(req.params["include_full_docs"], false);
    let req = rpc("--full docs self erythro pkg::Thing --max-children 7");
    assert_eq!(req.method, "docs.items");
    let p: DocsItemsParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.paths, ["self", "erythro", "pkg::Thing"]);
    assert_eq!(p.max_children, Some(7));
    assert!(p.include_full_docs);
}

#[test]
fn docs_rejects_conflicting_modes_and_misplaced_options() {
    for args in [
        "--self --rust",
        "--rust std",
        "--crates std tokio",
        "std tokio --self",
        "--crates --search send",
        "std --search send",
        "--std",
        "--no-deps",
        "--self --no-deps",
        "--crates --std",
        "--crates --limit 2",
        "--rust --crate std",
        "--search send --max-children 2",
        "--search send --no-std",
        "tokio --no-std",
        "--crate tokio",
        "tokio --limit 3",
        "--max-children 4",
        "--search send --limit -1",
    ] {
        assert!(
            Cli::try_parse_from(
                ["erythro", "docs"]
                    .into_iter()
                    .chain(args.split_whitespace())
            )
            .is_err(),
            "{args}"
        );
    }
}

#[test]
fn effects_supports_file_position_and_symbol() {
    let req = rpc("effects src/lib.rs --line 2 --col 3 --symbol load");
    assert_eq!(req.method, "effects.inspect");
    let p: EffectsInspectParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(p.file, Some(PathBuf::from("src/lib.rs")));
    assert_eq!((p.line, p.col), (Some(2), Some(3)));
    assert_eq!(p.symbol.as_deref(), Some("load"));
    let file = rpc("effects src/lib.rs");
    assert!(file.params["line"].is_null() && file.params["symbol"].is_null());
    let position = rpc("effects src/lib.rs --line 2 --col 3");
    assert_eq!(position.params["line"], 2);
    assert_eq!(position.params["col"], 3);
    assert!(position.params["symbol"].is_null());
    for (args, file) in [
        ("effects --symbol load", None),
        ("effects src/lib.rs --symbol load", Some("src/lib.rs")),
        (
            "effects --symbol load --file src/lib.rs",
            Some("src/lib.rs"),
        ),
    ] {
        let req = rpc(args);
        assert_eq!(req.method, "effects.inspect");
        assert_eq!(req.params["symbol"], "load");
        assert_eq!(req.params["file"], json!(file));
        assert!(req.params["line"].is_null() && req.params["col"].is_null());
    }
    assert!(Cli::try_parse_from(["erythro", "effects", "lib.rs", "--line", "0"]).is_err());
}

#[test]
fn trust_supports_prefix_dir_and_rejects_root_conflict() {
    let req = rpc("trust --dir /work/projects");
    assert_eq!(req.method, "workspace.trust");
    assert_eq!(req.params["trusted"], true);
    assert_eq!(req.params["prefix"], true);
    assert_eq!(req.params["root"], "/work/projects");

    let revoke = rpc("trust --dir /work/projects --untrust");
    assert_eq!(revoke.params["trusted"], false);
    assert_eq!(revoke.params["prefix"], true);

    let regular = rpc("trust");
    assert_eq!(regular.params["trusted"], true);
    assert_eq!(regular.params["prefix"], false);

    let conflict =
        Cli::try_parse_from(["erythro", "--root", "/a", "trust", "--dir", "/b"]).unwrap();
    let ctx = ClientContext {
        root: conflict.root,
        cwd: Some(PathBuf::from("/")),
        env: Default::default(),
    };
    assert!(conflict.command.request(ctx).is_err());
}

#[test]
fn replay_harness_help_lists_legacy_and_real_modes() {
    let output = std::process::Command::new("python3")
        .arg("-B")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../benchmarks/scripts/wf_replay_harness.py"
        ))
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    for option in [
        "--erythro-bin",
        "baseline",
        "simulated-erythro",
        "both",
        "erythro",
        "all",
    ] {
        assert!(help.contains(option), "missing {option}");
    }
}
