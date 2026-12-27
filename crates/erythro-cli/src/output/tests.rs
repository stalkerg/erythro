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
    raw["tests"] = json!([
        {"binary_id":"doctest:lib", "name":"doc", "status":"passed", "duration_ms":0}
    ]);
    let docs = compact("tests.run", raw).unwrap();
    assert_eq!(docs["doctests"], true);
    assert_eq!(docs["fallback"], "no nextest");
    for (name, payload) in [
        ("check", check),
        ("test", tests),
        ("test with doctests and fallback", docs),
    ] {
        let bytes = serde_json::to_vec(&payload).unwrap().len();
        println!("{name}: {bytes} bytes: {payload}");
        assert!(bytes <= 120, "{name}: {bytes} bytes");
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
    assert_eq!(
        v["diags"],
        json!([{
            "at":"a.rs:3:5","sev":"err","msg":"moved","code":"E0382","fix":"&x",
            "provisional":true, "rel":["a.rs:3"],
            "ctx":{"sym":"send","types":["Packet"],"sigs":["fn send(x: Packet)"],"await":[4],"callers":0}
        }, {"sev":"warn","msg":"unused"}, {"sev":"note","msg":"a useful note"}])
    );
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
    raw["tests"] = json!([
        {"binary_id":"lib","name":"fail","status":"failed","duration_ms":0,"failure_tail":"◇".repeat(900)},
        {"binary_id":"lib","name":"slow","status":"timed_out","duration_ms":50},
        {"binary_id":"doctest:lib","name":"doc","status":"skipped","duration_ms":0}
    ]);
    let v = compact("tests.run", raw.clone()).unwrap();
    assert_eq!(v["timed_out"], 1);
    assert_eq!(v["skipped"], 1);
    assert_eq!(v["failures"][0]["test"], "fail");
    assert_eq!(
        v["failures"][0]["tail"].as_str().unwrap().chars().count(),
        350
    );
    assert_eq!(v["failures"][1], json!({"test":"slow","timed_out":true}));
    assert_eq!(v["doctests"], true);
    assert_eq!(v["doc_passed"], false);
    raw["tests"][2]["status"] = json!("passed");
    let v = compact("tests.run", raw).unwrap();
    assert_eq!(v["doctests"], true);
    assert!(v.get("doc_passed").is_none());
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
