mod output;

use erythro_protocol::{
    BackendError, BuildErrorInfo, BuildLogRecord, CheckCommand, L3ExecutionResult, L3RunRequest,
    TestCaseResult, TestOutcome, TestRunMode, TestSummary,
};
use tokio::sync::watch;

use crate::CargoBackendConfig;
use crate::lanes::Lease;
use crate::process::{
    Job, LOG_LIMIT, Stage, append_tail, build_error, cargo_command, lockfile_error,
};
use crate::toolchain::find_program;
use output::{Libtest, Nextest, binary_id};

struct Step {
    tests: Vec<TestCaseResult>,
    error: Option<BuildErrorInfo>,
    log: BuildLogRecord,
    unsupported: bool,
}

impl Step {
    fn merge_docs(&mut self, docs: Self) {
        self.tests.extend(docs.tests);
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
) -> Result<Step, BackendError> {
    let mut cmd = cargo_command(stage, &req.spec, &req.env, req.jobs, lease);
    if stage != Stage::Nextest || req.filter.is_some() || !req.spec.extra_args.is_empty() {
        cmd.arg("--");
    }
    if stage != Stage::Nextest {
        cmd.args(["--format", "pretty", "--test-threads"])
            .arg(req.jobs.max(1).to_string());
    }
    cmd.args(&req.spec.extra_args);
    if let Some(filter) = &req.filter {
        // Even a filter starting with '-' is a substring, not a harness flag.
        cmd.arg("--").arg(filter);
    }

    let mut json = Nextest::default();
    let mut plain = Libtest::default();
    let mut binaries = Vec::new();
    let mut locked = false;
    let mut format_error = false;
    let log = job
        .run(
            &req.job_id,
            &mut cmd,
            |line| {
                if stage == Stage::Nextest {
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
    Ok(Step {
        tests,
        error,
        log,
        unsupported,
    })
}

pub(crate) async fn run_l3(
    config: &CargoBackendConfig,
    mut req: L3RunRequest,
    cancel: watch::Receiver<bool>,
) -> Result<L3ExecutionResult, BackendError> {
    let mut job = Job::new(cancel, req.timeout_ms);
    let selection = match req.mode {
        TestRunMode::Workspace => {
            req.spec.workspace = true;
            req.spec.scope_label()
        }
        TestRunMode::Crate => {
            req.spec.workspace = req.spec.packages.is_empty();
            req.spec.scope_label()
        }
        TestRunMode::Affected if !req.spec.workspace && !req.spec.packages.is_empty() => {
            format!("affected_crates:{}", req.spec.packages.join(","))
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
    let lease = Lease::acquire(config, &req.lane).await?;
    let mut fallback_reason = None;
    let mut stage = if req.spec.command == CheckCommand::Doctest {
        Stage::Doctest
    } else if find_program("cargo-nextest", &req.root, &req.env).is_some() {
        Stage::Nextest
    } else {
        fallback_reason = Some("cargo-nextest not found on PATH".into());
        Stage::Test
    };
    let mut step = run_step(&req, &mut job, &lease, stage).await?;
    if step.unsupported {
        fallback_reason = Some("cargo-nextest rejected the libtest-json invocation".into());
        stage = Stage::Test;
        step = run_step(&req, &mut job, &lease, stage).await?;
    }
    if req.include_doctests && stage != Stage::Doctest && step.error.is_none() {
        let docs = run_step(&req, &mut job, &lease, Stage::Doctest).await?;
        step.merge_docs(docs);
    }

    let mut summary = TestSummary {
        duration_ms: job.elapsed_ms(),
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
    Ok(L3ExecutionResult {
        job_id: req.job_id,
        backend: if stage == Stage::Nextest {
            "cargo-nextest"
        } else {
            "cargo-test"
        }
        .into(),
        complete: step.error.is_none()
            && (req.mode != TestRunMode::Affected || (req.spec.workspace && req.filter.is_none())),
        selection_reason: Some(selection),
        fallback_reason,
        summary,
        tests: step.tests,
        build_error: step.error,
        log: step.log,
    })
}
