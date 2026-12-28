//! On-demand verification. A successful process exit is not sufficient:
//! require evidence that at least one selected test or proof actually ran.
mod discover;
mod output;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use erythro_protocol::{
    BackendError, BuildLogRecord, HarnessKind, L4ExecutionResult, L4RunRequest, LanePurpose,
    SanitizerKind, VerifyDiscoverResponse, VerifyKind, VerifyStatus, VerifySummary,
};
use tokio::process::Command;
use tokio::sync::watch;

use crate::lanes::Lease;
use crate::process::{Job, LOG_LIMIT, append_tail, build_error, lockfile_error};
use crate::{RealCargoBackend, blocking, toolchain};
use output::{Output, Report};

pub(crate) async fn discover(
    backend: &RealCargoBackend,
    root: &Path,
    env: &BTreeMap<String, String>,
    packages: &[String],
    run: Option<(&mut Job, &Lease)>,
) -> Result<VerifyDiscoverResponse, BackendError> {
    let root = tokio::fs::canonicalize(root).await?;
    let graph = backend.workspace_graph(&root, env, run).await?;
    let packages = packages.to_owned();
    blocking(move || discover::scan(&root, &graph, &packages)).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Miri,
    Asan,
    Tsan,
    Mutants,
    Proptest,
    Loom,
    Kani,
}

impl From<HarnessKind> for Tool {
    fn from(kind: HarnessKind) -> Self {
        match kind {
            HarnessKind::Proptest => Self::Proptest,
            HarnessKind::Loom => Self::Loom,
            HarnessKind::Kani => Self::Kani,
        }
    }
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Miri => "miri",
            Self::Asan => "asan",
            Self::Tsan => "tsan",
            Self::Mutants => "cargo-mutants",
            Self::Proptest => "proptest",
            Self::Loom => "loom",
            Self::Kani => "kani",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Miri => "rustup toolchain install nightly && rustup +nightly component add miri",
            Self::Asan | Self::Tsan => {
                "rustup toolchain install nightly && rustup +nightly component add rust-src"
            }
            Self::Mutants => "cargo install --locked cargo-mutants",
            Self::Kani => "cargo install --locked kani-verifier && cargo kani setup",
            Self::Proptest | Self::Loom => "install Cargo and add it to PATH",
        }
    }
}

struct Run {
    req: L4RunRequest,
    job: Job,
    result: L4ExecutionResult,
}

fn harness_matches(name: &str, filter: &str) -> bool {
    name.strip_suffix(filter)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with("::"))
}

// An out-of-line module may add a prefix unknown to lexical discovery.
// Always pass the more specific path to both libtest and the output parser.
fn harness_filter<'a>(discovered: &'a str, target: Option<&'a str>) -> Option<&'a str> {
    match target {
        None => Some(discovered),
        Some(t) if harness_matches(discovered, t) => Some(discovered),
        Some(t) if harness_matches(t, discovered) => Some(t),
        _ => None,
    }
}

impl Run {
    fn command(&self, lease: &Lease, program: &str) -> Command {
        let mut cmd = toolchain::command(program, &self.req.root, &self.req.env);
        lease.configure(&mut cmd);
        cmd.env("CARGO_BUILD_JOBS", self.req.jobs.max(1).to_string())
            .env("CARGO_TERM_COLOR", "never")
            .env("RUSTUP_AUTO_INSTALL", "0");
        cmd
    }

    fn unavailable(&mut self, tool: Tool) {
        self.result.status = VerifyStatus::ToolUnavailable;
        self.result.install_hint = Some(tool.hint().into());
    }

    async fn probe(&mut self, tool: Tool, lease: &Lease) -> Result<Option<String>, BackendError> {
        let program = match tool {
            Tool::Mutants => "cargo-mutants",
            Tool::Kani => "cargo-kani",
            Tool::Asan | Tool::Tsan => "rustup",
            Tool::Miri => "cargo",
            Tool::Proptest | Tool::Loom => return Ok(None),
        };
        if toolchain::find_program(program, &self.req.root, &self.req.env).is_none() {
            self.unavailable(tool);
            return Ok(None);
        }
        let mut cmd = self.command(lease, program);
        match tool {
            Tool::Miri => cmd.args(["+nightly", "miri", "--version"]),
            // Resolve the host of the actual nightly compiler, not the daemon
            // host or the target configured by the current workspace.
            Tool::Asan | Tool::Tsan => cmd.args(["run", "nightly", "rustc", "-vV"]),
            _ => return Ok(None),
        };
        let log = self
            .job
            .run(&self.req.job_id, &mut cmd, |_| {}, |_| {})
            .await?;
        let host = log
            .stdout_tail
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned);
        if log.exit_code != Some(0) || (tool != Tool::Miri && host.is_none()) {
            self.result.log = log;
            self.unavailable(tool);
        }
        Ok(host)
    }

    async fn discover(
        &mut self,
        backend: &RealCargoBackend,
        lease: &Lease,
    ) -> Result<VerifyDiscoverResponse, BackendError> {
        discover(
            backend,
            &self.req.root,
            &self.req.env,
            &self.req.params.packages,
            Some((&mut self.job, lease)),
        )
        .await
    }

    async fn execute(&mut self, backend: &RealCargoBackend) -> Result<(), BackendError> {
        let requested = match self.req.params.kind {
            VerifyKind::Miri => Some(Tool::Miri),
            VerifyKind::Sanitizer if self.req.params.sanitizer == Some(SanitizerKind::Thread) => {
                Some(Tool::Tsan)
            }
            VerifyKind::Sanitizer => Some(Tool::Asan),
            VerifyKind::Mutants => Some(Tool::Mutants),
            VerifyKind::Harness => self.req.params.harness_kind.map(Tool::from),
        };
        self.result.tool = requested.map_or("harness", Tool::name).into();
        if toolchain::find_program("cargo", &self.req.root, &self.req.env).is_none() {
            self.unavailable(requested.unwrap_or(Tool::Proptest));
            return Ok(());
        }
        let lane = Lease::acquire(&backend.config, &self.req.lane).await?;
        let target = self.req.params.target.clone();
        let mut discovered = None;
        let tool = if let Some(tool) = requested {
            tool
        } else {
            let metadata = lane.isolate("discover").await?;
            let harnesses = self.discover(backend, &metadata).await?.harnesses;
            let Some(first) = harnesses
                .iter()
                .filter(|h| harness_filter(&h.name, target.as_deref()).is_some())
                .min_by_key(|h| target.as_ref().is_some_and(|t| t != &h.name))
            else {
                return Ok(());
            };
            let tool = Tool::from(first.kind);
            discovered = Some(harnesses);
            tool
        };
        self.result.tool = tool.name().into();
        if tool == Tool::Proptest && self.req.params.cases == Some(0) {
            return Err(BackendError::Execution(
                "expected at least one proptest case".into(),
            ));
        }
        let lease = lane
            .isolate(if tool == Tool::Mutants {
                "mutants"
            } else {
                tool.name()
            })
            .await?;
        let host = self.probe(tool, &lease).await?;
        if self.result.status == VerifyStatus::ToolUnavailable {
            return Ok(());
        }

        let mut packages = self.req.params.packages.clone();
        let filters: Vec<_> = target.clone().into_iter().collect();
        match tool {
            Tool::Miri | Tool::Asan | Tool::Tsan => {
                if tool == Tool::Miri && packages.is_empty() {
                    packages = self
                        .discover(backend, &lease)
                        .await?
                        .miri_candidate_packages;
                    if packages.is_empty() {
                        return Ok(());
                    }
                }
                self.test(&lease, tool, &packages, &filters, host.as_deref())
                    .await?;
            }
            Tool::Mutants => self.mutants(&lease).await?,
            Tool::Kani if target.is_some() && requested.is_some() => {
                self.test(&lease, tool, &packages, &filters, None).await?;
            }
            Tool::Proptest | Tool::Loom | Tool::Kani => {
                let harnesses = match discovered {
                    Some(h) => h,
                    None => self.discover(backend, &lease).await?.harnesses,
                };
                // Group filters by owning package so a same-named test in
                // another workspace member cannot satisfy this selection.
                let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                for h in harnesses {
                    if Tool::from(h.kind) == tool
                        && let Some(name) = harness_filter(&h.name, target.as_deref())
                    {
                        groups.entry(h.package).or_default().insert(name.to_owned());
                    }
                }
                for (package, names) in groups {
                    let names: Vec<_> = names.into_iter().collect();
                    let batch = if tool == Tool::Kani { 1 } else { 256 };
                    for filters in names.chunks(batch) {
                        self.test(&lease, tool, std::slice::from_ref(&package), filters, None)
                            .await?;
                        if self.result.status == VerifyStatus::BuildError {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn test(
        &mut self,
        lease: &Lease,
        tool: Tool,
        packages: &[String],
        filters: &[String],
        host: Option<&str>,
    ) -> Result<(), BackendError> {
        let mut cmd = self.command(lease, "cargo");
        if tool == Tool::Kani {
            let [name] = filters else {
                return Err(BackendError::Execution("expected one Kani harness".into()));
            };
            cmd.args(["kani", "--harness", name]);
        } else {
            match tool {
                Tool::Miri => {
                    cmd.args(["+nightly", "miri"]);
                }
                Tool::Asan | Tool::Tsan => {
                    cmd.arg("+nightly");
                }
                _ => {}
            }
            cmd.args(["test", "--locked", "--tests", "--no-fail-fast"]);
            if let Some(host) = host {
                cmd.args(["--target", host]);
            }
            match tool {
                Tool::Proptest => {
                    cmd.env(
                        "PROPTEST_CASES",
                        self.req.params.cases.unwrap_or(256).to_string(),
                    );
                }
                Tool::Loom | Tool::Asan | Tool::Tsan => {
                    let flags = match tool {
                        Tool::Loom => "--cfg loom",
                        Tool::Asan => "-Zsanitizer=address",
                        _ => "-Zsanitizer=thread",
                    };
                    cmd.env_remove("CARGO_ENCODED_RUSTFLAGS")
                        .env("RUSTFLAGS", flags);
                }
                _ => {}
            }
        }
        if packages.is_empty() {
            cmd.arg("--workspace");
        }
        for package in packages {
            cmd.args(["-p", package]);
        }
        if tool != Tool::Kani {
            cmd.args(["--", "--format", "pretty", "--test-threads"])
                .arg(self.req.jobs.max(1).to_string());
            if !filters.is_empty() {
                cmd.arg("--").args(filters);
            }
        }
        let (log, report) = self.invoke(tool, &mut cmd, filters).await?;
        self.record(tool, log, report);
        Ok(())
    }

    async fn invoke(
        &mut self,
        tool: Tool,
        cmd: &mut Command,
        filters: &[String],
    ) -> Result<(BuildLogRecord, Report), BackendError> {
        let mut stdout = Output::default();
        let mut stderr = Output::default();
        let log = self
            .job
            .run(
                &self.req.job_id,
                cmd,
                |line| stdout.line(tool, line, filters),
                |line| stderr.line(tool, line, filters),
            )
            .await?;
        let mut report = stdout.finish(tool);
        report.merge(stderr.finish(tool));
        Ok((log, report))
    }

    fn record(&mut self, tool: Tool, log: BuildLogRecord, mut report: Report) {
        report.finish();
        let summary = &report.summary;
        let status = if summary.failed != 0 {
            VerifyStatus::Failed
        } else if tool == Tool::Mutants && log.exit_code == Some(3) {
            VerifyStatus::TimedOut
        } else if log.exit_code != Some(0) {
            self.result.build_error = Some(build_error(&log, lockfile_error(&log.stderr_tail)));
            VerifyStatus::BuildError
        } else if summary.passed != 0 {
            VerifyStatus::Passed
        } else {
            VerifyStatus::NoTargets
        };
        let result = &mut self.result;
        // Preserve failures and empty selections across multiple harnesses.
        if result.log.command.is_empty()
            || status == VerifyStatus::BuildError
            || status == VerifyStatus::Failed
            || result.status == VerifyStatus::Passed
        {
            result.status = status;
        }
        result.summary.checked += summary.checked;
        result.summary.passed += summary.passed;
        result.summary.failed += summary.failed;
        result.summary.skipped += summary.skipped;
        result.findings.extend(
            report
                .findings
                .into_iter()
                .take(output::MAX_FINDINGS - result.findings.len()),
        );
        if result.log.command.is_empty() || result.log.exit_code == Some(0) {
            result.log.exit_code = log.exit_code;
        }
        if !result.log.command.is_empty() {
            append_tail(&mut result.log.command, "\n", LOG_LIMIT);
        }
        append_tail(&mut result.log.command, &log.command, LOG_LIMIT);
        append_tail(&mut result.log.stdout_tail, &log.stdout_tail, LOG_LIMIT);
        append_tail(&mut result.log.stderr_tail, &log.stderr_tail, LOG_LIMIT);
    }

    async fn mutants(&mut self, lease: &Lease) -> Result<(), BackendError> {
        // Never read outcomes from a previous (possibly interrupted) run.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let out = lease.dir().join(format!("run-{nonce}"));
        tokio::fs::create_dir(&out).await?;
        let run = self.run_mutants(lease, &out).await;
        let _ = tokio::fs::remove_dir_all(&out).await;
        run
    }

    async fn run_mutants(&mut self, lease: &Lease, out: &Path) -> Result<(), BackendError> {
        for explicit in [true, false] {
            let mut cmd = self.command(lease, "cargo");
            cmd.arg("mutants").env("TMPDIR", out);
            if explicit {
                cmd.arg("--in-place=false");
            }
            cmd.arg("--output")
                .arg(out)
                .args(["--caught", "--unviable", "--no-times"]);
            for package in &self.req.params.packages {
                cmd.args(["--package", package]);
            }
            for file in &self.req.params.files {
                cmd.arg("--file")
                    .arg(file.strip_prefix(&self.req.root).unwrap_or(file));
            }
            if let Some(target) = &self.req.params.target {
                cmd.args(["--re", target]);
            }
            let (log, mut report) = self.invoke(Tool::Mutants, &mut cmd, &[]).await?;
            // Some cargo-mutants versions expose --in-place as a valueless
            // switch. Omission selects the same copy-only default. Retry only
            // this argument rejection, never a started run or a failed build.
            if explicit
                && log.exit_code != Some(0)
                && log.stderr_tail.lines().any(|line| {
                    line.contains("--in-place") && line.contains("unexpected value 'false'")
                })
            {
                continue;
            }
            for name in ["mutants.out/outcomes.json", "outcomes.json"] {
                let path = out.join(name);
                if tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|m| m.len() <= 16 * 1024 * 1024)
                    && let Some(json) = output::Report::mutants_json(&tokio::fs::read(path).await?)
                {
                    report = json;
                    break;
                }
            }
            self.record(Tool::Mutants, log, report);
            break;
        }
        Ok(())
    }
}

pub(crate) async fn run_l4(
    backend: &RealCargoBackend,
    req: L4RunRequest,
    cancel: watch::Receiver<bool>,
) -> Result<L4ExecutionResult, BackendError> {
    if req.lane.purpose != LanePurpose::L4Verify {
        return Err(BackendError::Execution(
            "expected an L4 verification lane".into(),
        ));
    }
    if *cancel.borrow() {
        return Err(BackendError::Cancelled);
    }
    let mut run = Run {
        job: Job::new(cancel, req.params.timeout_ms),
        result: L4ExecutionResult {
            job_id: req.job_id.clone(),
            kind: req.params.kind,
            tool: String::new(),
            status: VerifyStatus::NoTargets,
            summary: VerifySummary::default(),
            findings: vec![],
            install_hint: None,
            build_error: None,
            log: BuildLogRecord {
                job_id: req.job_id.clone(),
                command: String::new(),
                exit_code: None,
                stdout_tail: String::new(),
                stderr_tail: String::new(),
            },
        },
        req,
    };
    match run.execute(backend).await {
        Err(BackendError::TimedOut(_)) => {
            run.result.status = VerifyStatus::TimedOut;
            if let Some(mut log) = run.job.interrupted_log.take() {
                log.job_id = run.req.job_id;
                run.result.log = log;
            }
        }
        other => other?,
    }
    run.result.summary.duration_ms = run.job.elapsed_ms();
    Ok(run.result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use erythro_protocol::{ArtifactLane, VerifyRunParams};

    #[tokio::test]
    async fn restricted_path_never_certifies_an_absent_verifier() {
        let backend = RealCargoBackend::new(Default::default());
        for (kind, harness_kind, hint) in [
            (VerifyKind::Miri, None, "component add miri"),
            (VerifyKind::Sanitizer, None, "component add rust-src"),
            (
                VerifyKind::Mutants,
                None,
                "cargo install --locked cargo-mutants",
            ),
            (
                VerifyKind::Harness,
                Some(HarnessKind::Kani),
                "cargo kani setup",
            ),
        ] {
            let req = L4RunRequest {
                job_id: "missing".into(),
                root: env!("CARGO_MANIFEST_DIR").into(),
                env: BTreeMap::from([("PATH".into(), "/nonexistent".into())]),
                jobs: 1,
                lane: ArtifactLane {
                    worktree_id: "ws".into(),
                    toolchain_id: "tc".into(),
                    purpose: LanePurpose::L4Verify,
                },
                params: VerifyRunParams {
                    ctx: Default::default(),
                    kind,
                    harness_kind,
                    sanitizer: None,
                    target: None,
                    files: vec![],
                    packages: vec![],
                    cases: None,
                    timeout_ms: None,
                    touched_paths: vec![],
                },
            };
            let result = run_l4(&backend, req, watch::channel(false).1)
                .await
                .unwrap();
            assert_eq!(result.status, VerifyStatus::ToolUnavailable);
            assert!(result.install_hint.unwrap().contains(hint));
            assert_eq!(result.summary.checked, 0);
        }
    }
}
