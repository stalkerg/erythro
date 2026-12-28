mod hooks;
mod output;

use std::path::PathBuf;

use crate::backends::{BackendError, L3ExecutionResult, L3RunRequest};
use crate::protocol::{
    BuildErrorInfo, BuildLogRecord, CheckCommand, CodegenKind, LinkerKind, TestCaseResult,
    TestOutcome, TestRunMode, TestSummary,
};
use tokio::sync::watch;

use crate::launch::cargo::RealCargoBackend;
use crate::launch::cargo::affected::selection_reason;
use crate::launch::cargo::config::{self, TestConfig};
use crate::launch::cargo::lanes::Lease;
use crate::launch::cargo::process::{
    Job, LOG_LIMIT, Stage, append_tail, build_error, cargo_command, lockfile_error,
};
use crate::launch::cargo::toolchain::{self, find_program};
use output::{Libtest, Nextest, binary_id};

enum Linker {
    Default,
    Lld,
    Mold,
    Wild(PathBuf),
}

fn resolve_linker(req: &L3RunRequest) -> Result<Linker, BackendError> {
    let find = |name| find_program(name, &req.root, &req.env);
    let wild = || find("wild").or_else(|| find("ld.wild"));
    let mold = || find("mold").or_else(|| find("ld.mold"));
    match req.linker.unwrap_or(LinkerKind::Default) {
        LinkerKind::Default => Ok(Linker::Default),
        LinkerKind::Lld => Ok(Linker::Lld),
        LinkerKind::Mold => mold().map(|_| Linker::Mold).ok_or_else(|| {
            BackendError::Toolchain(
                "mold not found on PATH; install the mold package and add it to PATH".into(),
            )
        }),
        LinkerKind::Wild => wild().map(Linker::Wild).ok_or_else(|| {
            BackendError::Toolchain(
                "wild not found on PATH; cargo install --locked wild-linker".into(),
            )
        }),
        #[cfg(target_os = "linux")]
        LinkerKind::Auto => Ok(
            if let Some(path) = wild()
                && find("clang").is_some()
            {
                Linker::Wild(path)
            } else if mold().is_some() {
                Linker::Mold
            } else if find("ld.lld").is_some() {
                Linker::Lld
            } else {
                Linker::Default
            },
        ),
        #[cfg(not(target_os = "linux"))]
        LinkerKind::Auto => Ok(Linker::Default),
    }
}

async fn accelerators(
    req: &mut L3RunRequest,
    job: &mut Job,
    lease: &mut Lease,
) -> Result<(), BackendError> {
    let mut flags = Vec::new();
    match resolve_linker(req)? {
        Linker::Default => {}
        Linker::Lld => {
            // Explicit LLD historically shares the baseline lane. Auto can
            // change with PATH, so keep its selected artifacts separate.
            if req.linker == Some(LinkerKind::Auto) {
                *lease = lease.isolate("lld").await?;
            }
            flags.extend(["-C".into(), "link-arg=-fuse-ld=lld".into()]);
        }
        Linker::Mold => {
            *lease = lease.isolate("mold").await?;
            flags.extend(["-C".into(), "link-arg=-fuse-ld=mold".into()]);
        }
        Linker::Wild(path) => {
            *lease = lease.isolate("wild").await?;
            // Clang accepts an absolute path even without an ld.wild symlink.
            flags.extend([
                "-C".into(),
                "linker=clang".into(),
                "-C".into(),
                format!("link-arg=--ld-path={}", path.display()),
            ]);
        }
    }
    if req.codegen == Some(CodegenKind::Cranelift) {
        let missing = || {
            BackendError::Toolchain(
                concat!(
                    "Cranelift requires nightly; rustup toolchain install nightly && ",
                    "rustup +nightly component add rustc-codegen-cranelift-preview",
                )
                .into(),
            )
        };
        if find_program("rustup", &req.root, &req.env).is_none() {
            return Err(missing());
        }
        *lease = lease.isolate("cranelift").await?;
        // Do not ask a rustup proxy to install a missing nightly implicitly.
        for args in [
            &["run", "nightly", "rustc", "-V"][..],
            &["component", "list", "--installed", "--toolchain", "nightly"],
        ] {
            let mut probe = toolchain::command("rustup", &req.root, &req.env);
            lease.configure(&mut probe);
            probe.args(args).env("RUSTUP_AUTO_INSTALL", "0");
            let log = job.run(&req.job_id, &mut probe, |_| {}, |_| {}).await?;
            if log.exit_code != Some(0)
                || (args[0] == "component"
                    && !log
                        .stdout_tail
                        .lines()
                        .any(|line| line.starts_with("rustc-codegen-cranelift")))
            {
                return Err(missing());
            }
        }
        flags.push("-Zcodegen-backend=cranelift".into());
    }
    if !flags.is_empty() {
        if !req.spec.compiler_flags.is_empty() {
            req.env.remove("CARGO_ENCODED_RUSTFLAGS");
            req.env
                .insert("RUSTFLAGS".into(), req.spec.compiler_flags.join(" "));
            req.spec.compiler_flags.clear();
        }
        toolchain::append_rustflags(&mut req.env, &flags);
    }
    Ok(())
}

struct Step {
    tests: Vec<TestCaseResult>,
    doc_count: Option<usize>,
    error: Option<BuildErrorInfo>,
    log: BuildLogRecord,
    unsupported: bool,
}

impl Step {
    fn merge_docs(&mut self, docs: Self) {
        self.tests.extend(docs.tests);
        self.doc_count = docs.doc_count;
        self.error = docs.error;
        self.log.command.push('\n');
        self.log.command.push_str(&docs.log.command);
        if self.log.exit_code == Some(0) {
            self.log.exit_code = docs.log.exit_code;
        }
        append_tail(&mut self.log.stdout_tail, &docs.log.stdout_tail, LOG_LIMIT);
        append_tail(&mut self.log.stderr_tail, &docs.log.stderr_tail, LOG_LIMIT);
    }
}

fn unsupported_nextest(line: &str) -> bool {
    // A failed build prints the full inner Cargo command, which also
    // contains --message-format=json-render-diagnostics.
    let line = line.strip_prefix("error: ").unwrap_or(line);
    if line.starts_with("command ") {
        return false;
    }
    line.contains("NEXTEST_EXPERIMENTAL_LIBTEST_JSON")
        || line.contains("libtest-json")
        || (line.contains("no such command") && line.contains("nextest"))
        || ([
            "unexpected",
            "invalid",
            "unknown",
            "unsupported",
            "unrecognized",
            "Found argument",
        ]
        .iter()
        .any(|s| line.starts_with(s))
            && ["--message-format", "--build-jobs", "--no-tests"]
                .iter()
                .any(|s| line.contains(s)))
}

async fn run_step(
    req: &L3RunRequest,
    job: &mut Job,
    lease: &Lease,
    stage: Stage,
    nextest_profile: Option<&str>,
) -> Result<Step, BackendError> {
    let mut cmd = cargo_command(
        stage,
        &req.spec,
        &req.env,
        req.jobs,
        lease,
        req.codegen == Some(CodegenKind::Cranelift),
    );
    cmd.env("ERYTHRO_WORKTREE_ROOT", &req.root);
    let threads = req.test_threads.unwrap_or(req.jobs.max(1));
    if stage == Stage::Nextest {
        if let Some(profile) = nextest_profile {
            cmd.args(["--profile", profile]);
        }
        cmd.arg("--test-threads").arg(threads.to_string());
        if req.filter.is_some() || !req.spec.extra_args.is_empty() {
            cmd.arg("--");
        }
    } else {
        cmd.args(["--", "--format", "pretty", "--test-threads"])
            .arg(threads.to_string());
    }
    cmd.args(&req.spec.extra_args);
    if let Some(filter) = &req.filter {
        // Even a filter starting with '-' is a substring, not a harness flag.
        cmd.arg("--").arg(filter);
    }

    let uncaptured = req
        .spec
        .extra_args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--nocapture" | "--no-capture"));
    let mut json = Nextest::default();
    let mut plain = Libtest::new(uncaptured && threads == 1);
    let mut binaries = Vec::new();
    let mut locked = false;
    let mut format_error = false;
    let log = job
        .run(
            &req.job_id,
            &mut cmd,
            |line| {
                if stage == Stage::Nextest && uncaptured {
                    json.uncaptured_line(line);
                } else if stage == Stage::Nextest {
                    json.line(line);
                } else {
                    plain.line(line);
                }
            },
            |line| {
                locked |= lockfile_error(line);
                if stage == Stage::Nextest {
                    format_error |= unsupported_nextest(line);
                } else if let Some(binary) = binary_id(line) {
                    binaries.push(binary);
                }
            },
        )
        .await?;

    // Only retry a rejected runner/format, never a failing build or test suite.
    let unsupported = stage == Stage::Nextest
        && !json.started
        && !locked
        && log.exit_code != Some(0)
        && format_error;
    let malformed = json.malformed;
    let mut tests = if stage == Stage::Nextest {
        json.finish()
    } else {
        plain.finish(&binaries, stage == Stage::Doctest)
    };
    let mut test_failure = false;
    for test in &mut tests {
        if matches!(test.status, TestOutcome::Failed | TestOutcome::TimedOut) {
            test_failure = true;
            let tail = test.failure_tail.get_or_insert_default();
            if tail.trim().is_empty() {
                append_tail(tail, &log.stderr_tail, 2048);
            }
            *tail = tail.trim().to_owned();
        }
    }
    let error = (malformed || locked || (log.exit_code != Some(0) && !test_failure))
        .then(|| build_error(&log, locked));
    // Count before merging. Failed cases count, but a build error or signal can leave partial output.
    let doc_count = (stage == Stage::Doctest
        && req.include_doctests
        && error.is_none()
        && log.exit_code.is_some())
    .then_some(tests.len());
    Ok(Step {
        tests,
        doc_count,
        error,
        log,
        unsupported,
    })
}

pub(crate) async fn run_l3(
    backend: &RealCargoBackend,
    mut req: L3RunRequest,
    cancel: watch::Receiver<bool>,
) -> Result<L3ExecutionResult, BackendError> {
    let mut job = Job::new(cancel, req.timeout_ms);
    job.check_running()?;
    let selection = match req.mode {
        TestRunMode::Workspace => {
            req.spec.workspace = true;
            req.spec.scope_label()
        }
        TestRunMode::Crate => {
            req.spec.workspace = req.spec.packages.is_empty();
            req.spec.scope_label()
        }
        TestRunMode::Affected
            if !req.spec.target_args.is_empty()
                || (!req.spec.workspace && !req.spec.packages.is_empty()) =>
        {
            selection_reason(&req.spec.packages, &req.spec.target_args)
        }
        TestRunMode::Affected => {
            // Empty selection is a conservative fallback, not Cargo's default
            // members. An explicit all-members selection must use --workspace too.
            req.spec.workspace = true;
            if req.spec.packages.is_empty() {
                "fallback_full_workspace".into()
            } else {
                req.spec.packages.clear();
                "all_members_affected".into()
            }
        }
        TestRunMode::Filter => {
            let filter = req.filter.as_ref().ok_or_else(|| {
                BackendError::Execution("filter mode requires a test filter".into())
            })?;
            format!("filter: {filter}")
        }
    };
    let mut cfg = config::load(&req.root).await?;
    // Project arguments can silently narrow even an explicit workspace run.
    let configured_args = !cfg.extra_args.is_empty();
    apply_defaults(&mut req, &mut cfg)?;
    let mut lease = Lease::acquire(&backend.config, &req.lane).await?;
    accelerators(&mut req, &mut job, &mut lease).await?;
    let mut fallback_reason = None;
    let mut stage = if req.spec.command == CheckCommand::Doctest {
        Stage::Doctest
    } else if find_program("cargo-nextest", &req.root, &req.env).is_some() {
        Stage::Nextest
    } else {
        fallback_reason = Some("cargo-nextest not found on PATH".into());
        Stage::Test
    };
    let step = hooks::with_hooks(&req, &cfg, &mut job, &lease, async |job| {
        let mut step = run_step(&req, job, &lease, stage, cfg.nextest_profile.as_deref()).await?;
        if step.unsupported {
            fallback_reason = Some("cargo-nextest rejected the libtest-json invocation".into());
            stage = Stage::Test;
            step = run_step(&req, job, &lease, stage, None).await?;
        }
        if req.include_doctests && stage != Stage::Doctest && step.error.is_none() {
            let run_docs = {
                let canonical_root = req.root.canonicalize().unwrap_or_else(|_| req.root.clone());
                match backend
                    .workspace_graph(&canonical_root, &req.env, Some((job, &lease)))
                    .await
                {
                    Ok(graph) => graph.has_doctestable_targets(&canonical_root, &req.spec),
                    Err(err @ (BackendError::Cancelled | BackendError::TimedOut(_))) => {
                        return Err(err);
                    }
                    Err(_) => true,
                }
            };
            if run_docs {
                let docs = run_step(&req, job, &lease, Stage::Doctest, None).await?;
                step.merge_docs(docs);
            }
        }
        Ok(step)
    })
    .await?;

    let mut summary = TestSummary {
        duration_ms: job.elapsed_ms(),
        doc_count: step.doc_count,
        ..Default::default()
    };
    for case in &step.tests {
        match case.status {
            TestOutcome::Passed => summary.passed += 1,
            TestOutcome::Failed => summary.failed += 1,
            TestOutcome::TimedOut => summary.timed_out += 1,
            TestOutcome::Skipped => summary.skipped += 1,
        }
    }
    // Both runners include ignored tests as skipped cases and doctests are already merged.
    let no_matches = (req.mode == TestRunMode::Filter || req.filter.is_some())
        && step.error.is_none()
        && step.tests.is_empty();
    Ok(L3ExecutionResult {
        backend: if stage == Stage::Nextest {
            "cargo-nextest"
        } else {
            "cargo-test"
        }
        .into(),
        complete: step.error.is_none()
            && !no_matches
            && !configured_args
            && req.spec.target_args.is_empty()
            && (req.mode != TestRunMode::Affected || (req.spec.workspace && req.filter.is_none())),
        no_matches,
        effective_filtered: req.mode != TestRunMode::Workspace
            || req.filter.is_some()
            || !req.spec.packages.is_empty()
            || !req.spec.target_args.is_empty()
            || !req.spec.extra_args.is_empty(),
        selection_reason: Some(selection),
        fallback_reason,
        summary,
        tests: step.tests,
        build_error: step.error,
        log: step.log,
    })
}

fn apply_defaults(req: &mut L3RunRequest, cfg: &mut TestConfig) -> Result<(), BackendError> {
    req.test_threads = req.test_threads.or(cfg.test_threads);
    if req.test_threads == Some(0) {
        return Err(BackendError::Execution(
            "test_threads must be a positive integer".into(),
        ));
    }
    cfg.env.append(&mut req.env);
    req.env = std::mem::take(&mut cfg.env);
    cfg.extra_args.append(&mut req.spec.extra_args);
    req.spec.extra_args = std::mem::take(&mut cfg.extra_args);
    Ok(())
}
