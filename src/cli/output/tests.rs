use super::*;

fn clean_check() -> Value {
    json!({
        "requested_revision":42, "current_revision":42, "check_spec_id":"0123456789abcdef",
        "scope":"workspace", "completeness":"workspace", "source":"L2", "authoritative":true,
        "status":"ok", "summary":{"errors":0,"warnings":0,"total_before_limit":0},
        "diagnostics":[], "job_id":"1234567-89", "duration_ms":14, "from_cache":true
    })
}

fn passing_tests() -> Value {
    json!({
        "revision_id":42, "check_spec_id":"0123456789abcdef", "backend":"cargo-nextest",
        "complete":true, "selection_reason":"workspace", "tests":[], "job_id":"1234567-89",
        "summary":{"passed":21,"failed":0,"timed_out":0,"skipped":0,"duration_ms":590}
    })
}

#[test]
fn compact_green_payloads_fit_in_120_bytes() {
    let check = compact("diagnostics.get", clean_check()).unwrap();
    assert_eq!(
        check,
        json!({
            "rev":42, "status":"ok", "level":"L2", "auth":true, "scope":"workspace",
            "errors":0, "warnings":0, "cached":true
        })
    );
    let tests = compact("tests.run", passing_tests()).unwrap();
    assert_eq!(
        tests,
        json!({
            "rev":42, "ok":true, "complete":true, "passed":21, "failed":0, "ms":590
        })
    );
    let mut raw = passing_tests();
    raw["backend"] = json!("cargo-test");
    raw["fallback_reason"] = json!("cargo-nextest not found on PATH");
    raw["summary"]["doc_count"] = json!(0);
    let no_docs = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(no_docs["doc_count"], 0);
    raw["summary"]["doc_count"] = json!(1);
    raw["tests"] = json!([
        {"binary_id":"doctest:lib", "name":"doc", "status":"passed", "duration_ms":0}
    ]);
    let docs = compact("tests.run", raw).unwrap();
    assert_eq!(docs["doctests"], true);
    assert!(docs.get("doc_count").is_none());
    assert_eq!(docs["fallback"], "no nextest");
    for (name, payload) in [
        ("check", check),
        ("test", tests),
        ("test with zero doctests and fallback", no_docs),
        ("test with doctests and fallback", docs),
    ] {
        let bytes = serde_json::to_vec(&payload).unwrap().len();
        println!("{name}: {bytes} bytes: {payload}");
        assert!(bytes <= 120, "{name}: {bytes} bytes");
    }
}

#[test]
fn compact_checks_expose_job_handles_without_build_error_details() {
    let mut raw = clean_check();
    for status in ["timeout", "build_error", "superseded"] {
        raw["status"] = json!(status);
        raw["job_id"] = json!("check-7");
        let out = compact("diagnostics.get", raw.clone()).unwrap();
        assert_eq!(out["job"], "check-7", "{status}");
        raw["job_id"] = Value::Null;
        let out = compact("diagnostics.get", raw.clone()).unwrap();
        assert!(out.get("job").is_none(), "{status}");
    }
    raw["job_id"] = json!("check-7");
    for status in ["ok", "failed", "untrusted_workspace"] {
        raw["status"] = json!(status);
        let out = compact("diagnostics.get", raw.clone()).unwrap();
        assert!(out.get("job").is_none(), "{status}");
    }
}

#[test]
fn no_hidden_failures_in_empty_diffs_or_nonfinal_checks() {
    let mut raw = clean_check();
    raw["scope"] = json!("packages:core");
    raw["completeness"] = json!("partial_package");
    raw["requested_revision"] = json!(41);
    raw["authoritative"] = json!(false);
    raw["summary"] = json!({
        "errors":9, "warnings":3, "truncated":true, "total_before_limit":2,
        "added_since_diff":2, "resolved_since_diff":0
    });
    for status in ["failed", "timeout", "superseded", "untrusted_workspace"] {
        raw["status"] = json!(status);
        let v = compact("diagnostics.get", raw.clone()).unwrap();
        assert_eq!(v["status"], status);
        assert_eq!(v["req_rev"], 41);
        assert_eq!(v["rev"], 42);
        assert_eq!(v["auth"], false);
        assert_eq!(v["scope"], "packages:core");
        assert_eq!(v["comp"], "pkg");
        assert_eq!(v["errors"], 9);
        assert_eq!(v["warnings"], 3);
        assert_eq!(v["added"], 2);
        assert_eq!(v["resolved"], 0);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["total"], 2);
        assert!(v.get("diags").is_none());
    }
    assert!(compact("diagnostics.get", json!({"status":"ok"})).is_err());
}

#[test]
fn compact_diagnostics_retain_fixes_context_and_provisional_markers() {
    let mut raw = clean_check();
    raw["source"] = json!("L1");
    raw["authoritative"] = json!(false);
    raw["status"] = json!("failed");
    raw["completeness"] = json!("file_only");
    let span = json!({"file":"a.rs","line_start":3,"col_start":5,"line_end":3,"col_end":6});
    let mut fix = span.clone();
    fix["replacement"] = json!("&x");
    let error = json!({
        "span":span, "severity":"error", "message":"moved", "code":"E0382",
        "provisional":true, "suggested_fixes":[fix], "related_spans":[span,span],
        "semantic_context":{"enclosing_symbol":"send","involved_types":["Packet"],
            "conflicting_signatures":["fn send(x: Packet)"],"await_points":[4],"callers_count":0}
    });
    raw["summary"] = json!({"errors":2,"warnings":1,"total_before_limit":5});
    raw["diagnostics"] = json!([
        error,error,{"severity":"warning","message":"unused"},
        {"severity":"note","message":"For more information about this error, try `rustc --explain E0382`."},
        {"severity":"note","message":"a useful note"}
    ]);
    let v = compact("diagnostics.get", raw).unwrap();
    assert_eq!(v["level"], "L1");
    assert_eq!(v["comp"], "file");
    assert_eq!(v["errors"], 2);
    assert_eq!(v["warnings"], 1);
    assert_eq!(
        v["diags"],
        json!([{
            "at":"a.rs:3:5","sev":"err","msg":"moved","code":"E0382","fix":"&x",
            "provisional":true, "rel":["a.rs:3"], "n":2,
            "ctx":{"sym":"send","types":["Packet"],"sigs":["fn send(x: Packet)"],"await":[4],"callers":0}
        }, {"sev":"warn","msg":"unused"}, {"sev":"note","msg":"a useful note"}])
    );
}

#[test]
fn compact_related_spans_keep_distinct_labels_and_deduplicate_plain_lines() {
    let span = |line, col, label: Option<&str>| {
        json!({
            "file":"a.rs","line_start":line,"col_start":col,"line_end":line,"col_end":col+1,"label":label
        })
    };
    let long = format!("{}{}", "α".repeat(100), "β".repeat(100));
    let mut raw = clean_check();
    raw["status"] = json!("failed");
    raw["summary"] = json!({"errors":1,"warnings":0,"total_before_limit":1});
    raw["diagnostics"] = json!([{
        "severity":"error","message":"not Send","span":span(1, 1, Some(" future ")),
        "related_spans":[
            span(3, 5, Some("  held across await  ")),
            span(3, 5, Some("held across await")),
            span(3, 5, Some("borrowed here")),
            span(3, 7, Some("borrowed here")),
            span(3, 9, None), span(3, 11, None),
            span(4, 1, Some("  ")), span(5, 1, Some(" not Send ")),
            span(6, 1, Some("future")), span(7, 2, Some(&long))
        ]
    }]);
    let out = compact("diagnostics.get", raw).unwrap();
    assert_eq!(
        out["diags"][0]["rel"],
        json!([
            "a.rs:3:5 | held across await",
            "a.rs:3:5 | borrowed here",
            "a.rs:3:7 | borrowed here",
            "a.rs:3",
            "a.rs:4",
            "a.rs:5",
            "a.rs:6",
            format!("a.rs:7:2 | {}…{}", "α".repeat(80), "β".repeat(79))
        ])
    );
}

#[test]
fn compact_multiplicity_counts_projected_matches_without_changing_summary_or_order() {
    let mut raw = clean_check();
    raw["status"] = json!("failed");
    raw["summary"] = json!({"errors":7,"warnings":3,"total_before_limit":10,"truncated":true});
    let error = json!({
        "severity":"error","message":"moved",
        "span":{"file":"a.rs","line_start":2,"col_start":1,"line_end":2,"col_end":3}
    });
    let mut wider = error.clone();
    wider["span"]["col_end"] = json!(5);
    raw["diagnostics"] = json!([error, {"severity":"warning","message":"unused"}, wider, error]);
    let out = compact("diagnostics.get", raw).unwrap();
    assert_eq!(out["errors"], 7);
    assert_eq!(out["warnings"], 3);
    assert_eq!(
        out["diags"],
        json!([
            {"sev":"err","msg":"moved","at":"a.rs:2:1","n":3},
            {"sev":"warn","msg":"unused"}
        ])
    );
}

#[test]
fn compact_fix_range_compares_the_file_and_both_endpoints() {
    let mut raw = clean_check();
    raw["status"] = json!("failed");
    raw["summary"] = json!({"errors":1,"warnings":0,"total_before_limit":1});
    let span = json!({"file":"a.rs","line_start":3,"col_start":5,"line_end":4,"col_end":6});
    let mut fix = span.clone();
    fix["replacement"] = json!("&x");
    raw["diagnostics"] = json!([{
        "span":span, "severity":"error", "message":"moved", "suggested_fixes":[fix]
    }]);
    let out = compact("diagnostics.get", raw.clone()).unwrap();
    assert!(out["diags"][0].get("fix_at").is_none());
    for (field, value, expected) in [
        ("file", json!("b.rs"), "b.rs:3:5-4:6"),
        ("line_start", json!(2), "a.rs:2:5-4:6"),
        ("col_start", json!(1), "a.rs:3:1-4:6"),
        ("line_end", json!(5), "a.rs:3:5-5:6"),
        ("col_end", json!(7), "a.rs:3:5-4:7"),
    ] {
        let mut changed = raw.clone();
        changed["diagnostics"][0]["suggested_fixes"][0][field] = value;
        let out = compact("diagnostics.get", changed).unwrap();
        let diag = &out["diags"][0];
        assert_eq!(diag["at"], "a.rs:3:5");
        assert_eq!(diag["fix"], "&x");
        assert_eq!(diag["fix_at"], expected);
    }
    raw["diagnostics"][0]["span"] = Value::Null;
    let out = compact("diagnostics.get", raw).unwrap();
    assert_eq!(out["diags"][0]["fix_at"], "a.rs:3:5-4:6");
}

#[test]
fn multipart_fixes_keep_all_edits_but_locate_only_the_first_nonempty_replacement() {
    let span = json!({"file":"a.rs","line_start":3,"col_start":5,"line_end":3,"col_end":6});
    let mut delete = span.clone();
    delete["replacement"] = json!("");
    let mut same = span.clone();
    same["replacement"] = json!("x");
    let mut other = same.clone();
    other["line_start"] = json!(1);
    let mut raw = clean_check();
    raw["status"] = json!("failed");
    raw["summary"] = json!({"errors":3,"warnings":0,"total_before_limit":3});
    raw["diagnostics"] = json!([
        {"span":span,"severity":"error","message":"delete","suggested_fixes":[delete]},
        {"span":span,"severity":"error","message":"move","suggested_fixes":[delete,other]},
        {"span":span,"severity":"error","message":"replace","suggested_fixes":[same,other]}
    ]);
    let out = compact("diagnostics.get", raw).unwrap();
    let diags = &out["diags"];
    assert_eq!(diags[0]["fix"], r#"a.rs:3:5-3:6 => """#);
    assert!(diags[0].get("fix_at").is_none());
    assert_eq!(
        diags[1]["fix"],
        r#"a.rs:3:5-3:6 => ""; a.rs:1:5-3:6 => "x""#
    );
    assert_eq!(diags[1]["fix_at"], "a.rs:1:5-3:6");
    assert!(diags[2].get("fix_at").is_none());
}

#[test]
fn build_errors_keep_the_cause_policy_and_log_handle() {
    let mut raw = clean_check();
    raw["status"] = json!("build_error");
    raw["authoritative"] = json!(false);
    raw["build_error"] = json!({
        "kind":"build_error","message":"error: failed to run custom build command","exit_code":101,
        "stderr_tail":format!("{}\n--- stderr\nthread panicked at build.rs:7\nmissing input\n", "◇".repeat(800))
    });
    let v = compact("diagnostics.get", raw).unwrap();
    assert_eq!(v["level"], "L2");
    assert_eq!(v["auth"], false);
    assert_eq!(v["status"], "build_error");
    assert_eq!(v["job"], "1234567-89");
    let err = v["err"].as_str().unwrap();
    assert!(err.chars().count() <= 350 && err.lines().count() <= 6);
    assert!(err.contains("missing input") && err.contains("erythro logs --job-id 1234567-89"));

    let mut raw = passing_tests();
    raw["build_error"] = json!({
        "kind":"lockfile_out_of_date", "message":"cannot update the lock file because --locked was passed",
        "exit_code":101
    });
    let v = compact("tests.run", raw).unwrap();
    assert_eq!(v["status"], "lockfile_out_of_date");
    assert_eq!(v["ok"], false);
    assert!(v["err"].as_str().unwrap().contains("--locked"));
}

#[test]
fn unmatched_filter_is_not_a_success_even_without_failures() {
    let mut raw = passing_tests();
    raw["summary"]["passed"] = json!(0);
    raw["no_matches"] = json!(true);
    assert!(!client::tests_succeeded(&raw));
    let out = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(out["ok"], false);
    assert_eq!(out["no_matches"], true);
    assert!(
        pretty("tests.run", raw)
            .unwrap()
            .contains("No tests matched filter")
    );

    let mut matched = passing_tests();
    matched["no_matches"] = json!(false);
    assert_eq!(
        compact("tests.run", matched.clone()).unwrap(),
        compact("tests.run", passing_tests()).unwrap()
    );
    assert!(
        !pretty("tests.run", matched)
            .unwrap()
            .contains("No tests matched filter")
    );
}

#[test]
fn zero_doctests_distinguishes_an_empty_stage_from_an_unreported_one() {
    let mut raw = passing_tests();
    raw["tests"] = json!([{"binary_id":"lib","name":"smoke","status":"passed","duration_ms":1}]);
    let out = compact("tests.run", raw.clone()).unwrap();
    assert!(out.get("doc_count").is_none());
    assert!(
        !pretty("tests.run", raw.clone())
            .unwrap()
            .contains("Doctests:")
    );

    raw["summary"]["doc_count"] = json!(0);
    let out = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(out["doc_count"], 0);
    assert!(out.get("doctests").is_none());
    assert!(out.get("doc_passed").is_none());
    assert_eq!(out["ok"], true);
    assert!(
        pretty("tests.run", raw)
            .unwrap()
            .contains("Doctests: 0 observed")
    );
}

#[test]
fn tests_distinguish_affected_timeouts_and_skipped_doctests() {
    let mut raw = passing_tests();
    raw["complete"] = json!(false);
    raw["selection_reason"] = json!("affected_crates:leaf");
    raw["fallback_reason"] = json!("runner unavailable");
    let v = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["complete"], false);
    assert_eq!(v["sel"], "affected_crates:leaf");
    assert_eq!(v["fallback"], "runner unavailable");
    assert!(v.get("doctests").is_none());

    raw["summary"]["failed"] = json!(1);
    raw["summary"]["timed_out"] = json!(1);
    raw["summary"]["skipped"] = json!(1);
    raw["summary"]["doc_count"] = json!(1);
    raw["tests"] = json!([
        {"binary_id":"lib","name":"fail","status":"failed","duration_ms":0,"failure_tail":"◇".repeat(900)},
        {"binary_id":"lib","name":"slow","status":"timed_out","duration_ms":50},
        {"binary_id":"doctest:lib","name":"doc","status":"skipped","duration_ms":0}
    ]);
    let v = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(v["timed_out"], 1);
    assert_eq!(v["skipped"], 1);
    assert_eq!(v["failures"][0]["test"], "fail");
    assert_eq!(v["failures"][0]["bin"], "lib");
    assert_eq!(
        v["failures"][0]["tail"].as_str().unwrap().chars().count(),
        350
    );
    assert_eq!(
        v["failures"][1],
        json!({"test":"slow","bin":"lib","timed_out":true})
    );
    assert_eq!(v["doctests"], true);
    assert!(v.get("doc_count").is_none());
    assert_eq!(v["doc_passed"], false);
    raw["tests"][2]["status"] = json!("passed");
    let v = compact("tests.run", raw).unwrap();
    assert_eq!(v["doctests"], true);
    assert!(v.get("doc_passed").is_none());
}

#[test]
fn compact_failures_distinguish_same_named_tests_and_omit_empty_binary_ids() {
    let mut raw = passing_tests();
    raw["summary"]["failed"] = json!(2);
    raw["summary"]["timed_out"] = json!(1);
    raw["tests"] = json!([
        {"binary_id":"api","name":"smoke","status":"failed","duration_ms":1},
        {"binary_id":"db","name":"smoke","status":"timed_out","duration_ms":100},
        {"binary_id":"","name":"other","status":"failed","duration_ms":2},
        {"binary_id":"cli","name":"smoke","status":"passed","duration_ms":1}
    ]);
    let out = compact("tests.run", raw).unwrap();
    assert_eq!(out["ok"], false);
    assert_eq!(
        out["failures"],
        json!([
            {"test":"smoke","bin":"api"},
            {"test":"smoke","bin":"db","timed_out":true},
            {"test":"other"}
        ])
    );
}

#[test]
fn compact_navigation_and_effects_preserve_locations_and_incompleteness() {
    let loc = json!({"file":"lib.rs","line":2,"col":3,"preview":"fn read()"});
    let v = compact(
        "context.symbol",
        json!({
            "revision_id":5,"signature":"fn read()", "definition":loc,
            "callers_count":0,"docs":"◇".repeat(450)
        }),
    )
    .unwrap();
    assert_eq!(v["sig"], "fn read()");
    assert_eq!(v["def"], "lib.rs:2:3");
    assert_eq!(v["callers"], 0);
    assert_eq!(v["docs"].as_str().unwrap().chars().count(), 300);
    for method in ["context.references", "context.implementations"] {
        let v = compact(method, json!({"revision_id":5,"locations":[loc]})).unwrap();
        assert_eq!(v, json!({"rev":5,"locs":["lib.rs:2:3 | fn read()"]}));
    }
    let v = compact(
        "effects.inspect",
        json!({
            "revision_id":5,"target":"read","effects":["fs"],"direct_unsafe":true,
            "completeness_flags":["dynamic_dispatch","drop_not_tracked"],
            "sources":[{"tag":"fs","location":"lib.rs:2:3","reason":"File::open"}]
        }),
    )
    .unwrap();
    assert_eq!(
        v,
        json!({
            "rev":5,"target":"read","effects":["fs"],"unsafe":true,
            "flags":["dynamic_dispatch","drop_not_tracked"],"sources":["fs @lib.rs:2:3: File::open"]
        })
    );
}

#[test]
fn batch_projects_each_lookup_and_keeps_ambiguity_candidates_with_the_error() {
    let candidate = json!({"kind":"fn","name":"read","file":"src/lib.rs","line":3,"col":4});
    let raw = json!({"revision_id":7,"results":[
        {"kind":"references","target":"Config::secret","ok":true,"result":{
            "revision_id":7,"resolved":{"file":"config.rs","line":3,"col":6},
            "locations":[{"file":"main.rs","line":8,"col":9,"preview":"cfg.secret"}],"truncated":true
        }},
        {"kind":"symbol","target":"read","ok":false,"error":"ambiguous","candidates":[candidate]},
        {"kind":"search_api","ok":true,"result":{"revision_id":7,"matches":[candidate]}},
        {"kind":"effects","target":"load","ok":true,"result":{
            "revision_id":7,"target":"load","effects":["fs"],"direct_unsafe":false,
            "completeness_flags":[],"sources":[]
        }},
        {"kind":"outline","ok":false,"error":"not found"}
    ]});
    assert_eq!(
        compact("context.batch", raw.clone()).unwrap(),
        json!({"rev":7,"results":[
            {"kind":"references","target":"Config::secret","ok":true,"at":"config.rs:3:6",
             "locs":["main.rs:8:9 | cfg.secret"],"truncated":true},
            {"kind":"symbol","target":"read","ok":false,"error":"ambiguous","candidates":["fn read src/lib.rs:3:4"]},
            {"kind":"search_api","ok":true,"matches":["fn read src/lib.rs:3:4"]},
            {"kind":"effects","target":"load","ok":true,"effects":["fs"],"unsafe":false,"flags":[],"sources":[]},
            {"kind":"outline","ok":false,"error":"not found"}
        ]})
    );
    let text = pretty("context.batch", raw).unwrap();
    assert!(text.starts_with("Batch @ 7 (3/5 ok)"));
    for section in [
        "[1/5] references Config::secret\nResolved: config.rs:3:6\nmain.rs:8:9: cfg.secret",
        "[2/5] symbol read\nERROR: ambiguous\n  - fn read src/lib.rs:3:4",
        "[3/5] search_api\nsrc/lib.rs:3:4: fn read",
        "[4/5] effects load\nload @ 7 (best effort)",
        "[5/5] outline\nERROR: not found",
    ] {
        assert!(text.contains(section), "{text}");
    }
}

#[test]
fn batch_does_not_treat_missing_or_nested_success_payloads_as_valid() {
    for entry in [
        json!({"kind":"symbol","ok":true}),
        json!({"kind":"batch","ok":true,"result":{"revision_id":1,"results":[]}}),
    ] {
        let raw = json!({"revision_id":1,"results":[entry]});
        assert!(compact("context.batch", raw.clone()).is_err());
        assert!(pretty("context.batch", raw).is_err());
    }
}

#[test]
fn workspace_summaries_include_live_progress_and_leave_ready_output_unchanged() {
    let mut raw = json!({
        "root":"/repo","worktree_id":"id","revision_id":3,"trusted":true,
        "semantic_state":"ready","active_jobs":[],"lane_states":[],"total_pss_mb":42,"disk_mb":9,
        "crates":[],"toolchain_identity":{
            "rustc_path":"rustc","cargo_path":"cargo","rustc_version":"rustc 1.95.0",
            "commit_hash":"abc","host":"host","sysroot":"/sysroot"
        }
    });
    for method in ["workspace.status", "workspace.overview"] {
        let text = pretty(method, raw.clone()).unwrap();
        assert_eq!(
            text.lines().next(),
            Some("/repo @ 3: trusted=true, semantic=Ready")
        );
    }
    for (state, progress, expected) in [
        (
            "loading",
            json!({"stage":"Indexing","percentage":64,"message":"128/200 crates","elapsed_ms":4200}),
            "semantic=Loading (Indexing 64%: 128/200 crates, 4.2s)",
        ),
        (
            "degraded",
            json!({"health":"error","message":"proc-macro ABI mismatch","elapsed_ms":1500}),
            "semantic=Degraded (error: proc-macro ABI mismatch, 1.5s)",
        ),
    ] {
        raw["semantic_state"] = json!(state);
        raw["semantic_progress"] = progress;
        for method in ["workspace.status", "workspace.overview"] {
            assert_eq!(compact(method, raw.clone()).unwrap(), raw);
            let text = pretty(method, raw.clone()).unwrap();
            assert!(text.lines().next().unwrap().ends_with(expected), "{text}");
        }
    }
    raw["version_warning"] = json!("client version 0.7.1 differs from daemon 0.8.1");
    let text = pretty("workspace.status", raw.clone()).unwrap();
    assert!(text.contains("Daemon tree memory 42 MiB"), "{text}");
    assert!(
        text.contains("Warning: client version 0.7.1 differs from daemon 0.8.1"),
        "{text}"
    );
}

#[test]
fn navigation_flags_only_truncated_location_lists() {
    for method in ["context.references", "context.implementations"] {
        let mut raw = json!({
            "revision_id":5, "locations":[{"file":"lib.rs","line":2,"col":3,"preview":"read()"}],
            "truncated":false
        });
        let full = compact(method, raw.clone()).unwrap();
        assert!(full.get("truncated").is_none());
        let text = pretty(method, raw.clone()).unwrap();
        assert!(!text.contains("truncated"));

        raw["truncated"] = json!(true);
        let cut = compact(method, raw.clone()).unwrap();
        assert_eq!(cut["locs"], full["locs"]);
        assert_eq!(cut["truncated"], true);
        assert_eq!(
            pretty(method, raw).unwrap(),
            format!("{text}\n(truncated; pass --limit N for more)")
        );
    }
}

#[test]
fn navigation_shows_the_resolved_target_only_when_present() {
    let loc = json!({"file":"src/lib.rs","line":7,"col":4,"preview":"fn load()"});
    for (method, mut raw, mut expected) in [
        (
            "context.symbol",
            json!({"revision_id":5,"callers_count":0,"definition":{"file":"def.rs","line":1,"col":2}}),
            json!({"rev":5,"callers":0,"def":"def.rs:1:2"}),
        ),
        (
            "context.references",
            json!({"revision_id":5,"locations":[]}),
            json!({"rev":5,"locs":[]}),
        ),
        (
            "context.implementations",
            json!({"revision_id":5,"locations":[{"file":"impl.rs","line":2,"col":3}]}),
            json!({"rev":5,"locs":["impl.rs:2:3"]}),
        ),
        (
            "context.expand_macro",
            json!({"revision_id":5,"expanded":"fn load() {}\n"}),
            json!({"rev":5,"code":"fn load() {}\n"}),
        ),
        (
            "context.rename",
            json!({"revision_id":5,"new_name":"read","files_changed":0,"applied":false}),
            json!({"rev":5,"old":null,"new":"read","files":0,"applied":false,"edits":[]}),
        ),
    ] {
        assert_eq!(compact(method, raw.clone()).unwrap(), expected, "{method}");
        let original = pretty(method, raw.clone()).unwrap();
        assert!(!original.contains("Resolved:"), "{method}");
        raw["resolved"] = loc.clone();
        expected["at"] = json!("src/lib.rs:7:4");
        assert_eq!(compact(method, raw.clone()).unwrap(), expected, "{method}");
        let text = pretty(method, raw).unwrap();
        assert_eq!(
            text.lines().next(),
            Some("Resolved: src/lib.rs:7:4"),
            "{method}"
        );
        assert_eq!(
            text.lines().skip(1).collect::<Vec<_>>(),
            original.lines().collect::<Vec<_>>(),
            "{method}"
        );
    }
}

#[test]
fn rename_reports_exact_edits_and_distinguishes_preview_from_apply() {
    let mut raw = json!({
        "revision_id":7,"new_name":"load","old_name":"read","files_changed":1,
        "edits":[{"file":"lib.rs","line_start":3,"col_start":5,"line_end":3,"col_end":9,
                  "new_text":"load: read"}]
    });
    for applied in [false, true] {
        raw["applied"] = json!(applied);
        let v = compact("context.rename", raw.clone()).unwrap();
        assert_eq!(
            v,
            json!({
                "applied":applied,"rev":7,"new":"load","old":"read","files":1,
                "edits":["lib.rs:3:5-3:9 => \"load: read\""]
            })
        );
        let text = pretty("context.rename", raw.clone()).unwrap();
        assert!(text.contains(if applied { "Applied" } else { "Dry run" }));
        assert_eq!(text.contains("--apply"), !applied);
        assert!(text.contains("read → load") && text.contains("lib.rs:3:5-3:9"));
        assert!(text.contains("load: read"));
    }
}

#[test]
fn docs_capabilities_keep_verdict_rules_tool_status_and_the_active_toolchain() {
    let raw = json!({
        "revision_id":11,"erythro_version":"0.3.0","trusted":true,
        "capabilities":[{"name":"check","category":"build","cli":"erythro check",
                         "mcp_tool":"rust_check","summary":"Compile the workspace."}],
        "verdict_rules":["L1 is provisional."],
        "host_tools":[{"name":"miri","available":false,"detail":"Needs nightly."}],
        "rust":{
            "rustc_version":"rustc 1.95.0","host":"x86_64-unknown-linux-gnu","sysroot":"/rust",
            "rust_src_available":false,"rust_src_hint":"rustup component add rust-src",
            "editions":["2021","2024"],"msrv":"1.90","language_features":["async closures"],
            "workspace_crates":[{"name":"app","version":"1.0.0","origin":"workspace"}],
            "direct_dependencies":[{"name":"tokio","version":"1.40.0","origin":"dependency"}]
        }
    });
    let v = compact("docs.capabilities", raw.clone()).unwrap();
    assert_eq!(v["rev"], 11);
    assert_eq!(v["trusted"], true);
    assert_eq!(v["erythro"], "0.3.0");
    assert!(
        v["capabilities"][0]
            .as_str()
            .unwrap()
            .contains("rust_check")
    );
    assert_eq!(v["verdict_rules"], raw["verdict_rules"]);
    assert_eq!(v["tools"]["miri"], false);
    assert_eq!(v["rust"]["editions"], json!(["2021", "2024"]));
    assert_eq!(v["rust"]["features"], json!(["async closures"]));
    assert_eq!(v["rust"]["rust_src"], false);
    assert_eq!(v["rust"]["workspace"][0], "app@1.0.0");
    assert_eq!(v["rust"]["deps"][0], "tokio@1.40.0");
    let text = pretty("docs.capabilities", raw).unwrap();
    for expected in [
        "erythro check",
        "rust_check",
        "Compile the workspace.",
        "L1 is provisional.",
        "miri: missing",
        "Needs nightly.",
        "rustc 1.95.0",
        "x86_64-unknown-linux-gnu",
        "Editions: 2021, 2024",
        "MSRV: 1.90",
        "async closures",
        "rustup component add rust-src",
        "app@1.0.0",
        "tokio@1.40.0",
    ] {
        assert!(text.contains(expected), "{text}");
    }

    let minimal = json!({"revision_id":0, "erythro_version":"0.3.0", "trusted":false});
    let v = compact("docs.capabilities", minimal.clone()).unwrap();
    assert_eq!(v, json!({"rev":0, "erythro":"0.3.0", "trusted":false}));
    assert!(
        !pretty("docs.capabilities", minimal)
            .unwrap()
            .contains("Rust:")
    );
}

#[test]
fn rust_only_docs_skip_self_discovery_and_keep_the_rust_src_hint() {
    let raw = json!({
        "revision_id":0, "trusted":false, "erythro_version":"0.3.0",
        "rust":{"rust_src_available":false, "rust_src_hint":"Install rust-src."}
    });
    let v = compact("docs.capabilities", raw.clone()).unwrap();
    assert!(v.get("erythro").is_none() && v.get("capabilities").is_none());
    assert_eq!(v["rust"]["rust_src_hint"], "Install rust-src.");
    let text = pretty("docs.capabilities", raw).unwrap();
    assert!(!text.contains("erythro"));
    assert!(text.contains("toolchain unknown") && text.contains("Install rust-src."));
}

#[test]
fn docs_crates_distinguish_workspace_locked_versions_and_std() {
    let raw = json!({
        "revision_id":7, "rust_src_available":true,
        "workspace":[{"name":"app","version":"0.2.1","origin":"workspace","edition":"2024"}],
        "dependencies":[{"name":"tokio","version":"1.40.0","origin":"dependency",
                         "features":["sync","time"],"summary":"Async runtime."}],
        "stdlib":[{"name":"std","version":"1.95.0","origin":"stdlib"}]
    });
    let v = compact("docs.crates", raw.clone()).unwrap();
    assert_eq!(
        v,
        json!({
            "rev":7,"workspace":["app@0.2.1"],"deps":["tokio@1.40.0"],
            "std":["std@1.95.0"],"rust_src":true
        })
    );
    let text = pretty("docs.crates", raw).unwrap();
    for expected in [
        "Workspace",
        "app@0.2.1 (edition 2024)",
        "Dependencies",
        "tokio@1.40.0",
        "sync, time",
        "Async runtime.",
        "Standard library",
        "std@1.95.0",
        "rust-src: available",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn docs_item_preserves_signature_documentation_members_and_truncation() {
    let raw = json!({
        "revision_id":6,"found":true,
        "item":{
            "kind":"struct","path":"queue::Sender","crate_name":"queue","crate_version":"0.7.0",
            "origin":"dependency","signature":"pub struct Sender<T>","summary":"Sends values.",
            "docs":"Sends values.\n\n# Examples\nSend a message.","source":"src/lib.rs:10",
            "children":[{"kind":"const","path":"queue::Sender::MAX","name":"MAX","summary":"Capacity."}],
            "methods":[{"name":"send","signature":"pub fn send(&self, value: T)","summary":"Enqueue."}],
            "trait_impls":["Clone","Debug"],"truncated":true
        }
    });
    let v = compact("docs.item", raw.clone()).unwrap();
    assert_eq!(v["found"], true);
    assert_eq!(v["path"], "queue::Sender");
    assert_eq!(v["crate"], "queue@0.7.0");
    assert_eq!(v["origin"], "dependency");
    assert_eq!(v["at"], "src/lib.rs:10");
    assert_eq!(v["sig"], "pub struct Sender<T>");
    assert_eq!(v["docs"], raw["item"]["docs"]);
    assert_eq!(v["children"][0], "Const MAX — Capacity.");
    assert_eq!(v["methods"][0], "pub fn send(&self, value: T) — Enqueue.");
    assert_eq!(v["impls"], json!(["Clone", "Debug"]));
    assert_eq!(v["truncated"], true);
    let text = pretty("docs.item", raw).unwrap();
    for expected in [
        "queue::Sender",
        "queue@0.7.0",
        "src/lib.rs:10",
        "pub struct Sender<T>",
        "# Examples",
        "Send a message.",
        "MAX",
        "Methods:",
        "pub fn send(&self, value: T)",
        "Trait implementations:",
        "Clone",
        "Debug",
        "Truncated",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn docs_batch_shares_one_revision_and_keeps_ordered_hits_misses_and_aliases() {
    let raw = json!({
        "revision_id":8, "items":[
            {"path":"api::Sender","found":true,"item":{
                "kind":"struct","path":"queue::Sender","crate_name":"queue","crate_version":"1.0.0",
                "origin":"dependency","signature":"pub struct Sender<T>","docs":"Sends values."
            }},
            {"path":"queue::Missing","found":false,"suggestions":["queue::Receiver"],"note":"Not exported."}
        ]
    });
    let v = compact("docs.items", raw.clone()).unwrap();
    assert_eq!(
        v,
        json!({
            "rev":8, "items":[
                {"query":"api::Sender","path":"queue::Sender","found":true,"kind":"struct",
                 "crate":"queue@1.0.0","origin":"dependency","sig":"pub struct Sender<T>","docs":"Sends values."},
                {"path":"queue::Missing","found":false,"suggestions":["queue::Receiver"],"note":"Not exported."}
            ]
        })
    );
    let text = pretty("docs.items", raw).unwrap();
    for expected in [
        "2 lookups @ 8",
        "[1] api::Sender",
        "queue::Sender",
        "pub struct Sender<T>",
        "Sends values.",
        "[2] queue::Missing: Item not found.",
        "queue::Receiver",
        "Not exported.",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn docs_misses_preserve_suggestions_notes_and_empty_search_results() {
    let miss = json!({
        "revision_id":0,"found":false,"suggestions":["std::sync::OnceLock"],"note":"Install rust-src."
    });
    let v = compact("docs.item", miss.clone()).unwrap();
    assert_eq!(v["found"], false);
    assert_eq!(v["suggestions"], miss["suggestions"]);
    assert_eq!(v["note"], miss["note"]);
    let text = pretty("docs.item", miss).unwrap();
    assert!(
        text.contains("not found")
            && text.contains("std::sync::OnceLock")
            && text.contains("Install rust-src.")
    );

    let empty = json!({"revision_id":0,"query":"missing","note":"No sources."});
    let v = compact("docs.search", empty.clone()).unwrap();
    assert_eq!(v["hits"], json!([]));
    assert_eq!(v["note"], "No sources.");
    let text = pretty("docs.search", empty).unwrap();
    assert!(text.contains("missing") && text.contains("(0)") && text.contains("No sources."));
}

#[test]
fn docs_search_keeps_paths_versions_and_why_they_matched() {
    let raw = json!({
        "revision_id":7,"query":"initialize","hits":[{
            "kind":"method","path":"std::sync::OnceLock::get_or_init","crate_name":"std",
            "crate_version":"1.95.0","origin":"stdlib","signature":"pub fn get_or_init(...)",
            "summary":"Get or initialize.","matched_in":"docs","source":"sync/once_lock.rs:31"
        }]
    });
    let v = compact("docs.search", raw.clone()).unwrap();
    assert_eq!(v["query"], "initialize");
    assert_eq!(
        v["hits"][0],
        json!({
            "path":"std::sync::OnceLock::get_or_init","kind":"method","crate":"std@1.95.0",
            "origin":"stdlib","sig":"pub fn get_or_init(...)","summary":"Get or initialize.",
            "in":"docs","at":"sync/once_lock.rs:31"
        })
    );
    let text = pretty("docs.search", raw).unwrap();
    for expected in [
        "std::sync::OnceLock::get_or_init",
        "std@1.95.0",
        "matched in docs",
        "pub fn get_or_init(...)",
        "Get or initialize.",
        "sync/once_lock.rs:31",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn verification_discovery_preserves_harness_coordinates_and_ffi_exclusions() {
    let raw = json!({
        "revision_id":8, "miri_candidate_packages":["core"], "ffi_excluded_packages":["sys"],
        "harnesses":[{"kind":"loom","package":"core","name":"enqueue","file":"src/q.rs","line":72}]
    });
    let v = compact("verify.discover", raw.clone()).unwrap();
    assert_eq!(
        v,
        json!({
            "rev":8, "miri":["core"], "ffi_excluded":["sys"],
            "harnesses":[{"kind":"loom","package":"core","name":"enqueue","at":"src/q.rs:72"}]
        })
    );
    let text = pretty("verify.discover", raw).unwrap();
    assert!(text.contains("src/q.rs:72") && text.contains("enqueue"));
    assert!(text.contains("Miri candidates: core") && text.contains("Excluded for FFI: sys"));
}

#[test]
fn verification_keeps_verdict_reproducer_hints_and_failure_logs() {
    let mut raw = json!({
        "revision_id":8,"kind":"harness","tool":"proptest","status":"failed","job_id":"j3",
        "summary":{"checked":2,"passed":0,"failed":1,"skipped":1,"duration_ms":60},
        "findings":[{"kind":"property","location":"src/lib.rs:22","summary":"overflow",
                     "counterexample":"x = 8","seed":"0x12"}]
    });
    let v = compact("verify.run", raw.clone()).unwrap();
    assert_eq!(
        v,
        json!({
            "rev":8,"kind":"harness","tool":"proptest","status":"failed","job":"j3",
            "checked":2,"passed":0,"failed":1,"skipped":1,"ms":60,
            "findings":[{"kind":"property","at":"src/lib.rs:22","msg":"overflow",
                         "counterexample":"x = 8","seed":"0x12"}]
        })
    );
    let text = pretty("verify.run", raw.clone()).unwrap();
    for expected in [
        "Failed",
        "src/lib.rs:22",
        "x = 8",
        "0x12",
        "erythro logs --job-id j3",
    ] {
        assert!(text.contains(expected), "{text}");
    }

    raw["status"] = json!("tool_unavailable");
    raw["install_hint"] = json!("cargo install --locked kani-verifier");
    raw["findings"] = json!([]);
    let v = compact("verify.run", raw.clone()).unwrap();
    assert_eq!(v["status"], "tool_unavailable");
    assert_eq!(v["install_hint"], raw["install_hint"]);
    assert!(v.get("findings").is_none());
    assert!(
        pretty("verify.run", raw.clone())
            .unwrap()
            .contains("cargo install --locked kani-verifier")
    );

    raw["status"] = json!("build_error");
    raw["build_error"] = json!({"kind":"build_error","message":"missing crate","exit_code":101});
    let v = compact("verify.run", raw).unwrap();
    assert_eq!(v["status"], "build_error");
    assert!(v["err"].as_str().unwrap().contains("missing crate"));
    assert_eq!(v["job"], "j3");
    assert!(compact("verify.run", json!({"status":"passed"})).is_err());
}

#[test]
fn compact_verification_bounds_large_mutant_reports() {
    let finding = json!({"kind":"survived", "summary":"◇".repeat(800)});
    let v = compact(
        "verify.run",
        json!({
            "revision_id":8,"kind":"mutants","tool":"cargo-mutants","status":"failed",
            "summary":{"checked":30,"passed":0,"failed":30,"skipped":0,"duration_ms":200},
            "findings":vec![finding;30]
        }),
    )
    .unwrap();
    assert_eq!(v["findings"].as_array().unwrap().len(), 10);
    assert_eq!(v["omitted_findings"], 20);
    assert_eq!(
        v["findings"][0]["msg"].as_str().unwrap().chars().count(),
        240
    );
}
