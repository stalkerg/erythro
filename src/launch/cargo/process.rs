use std::collections::BTreeMap;
use std::future::pending;
use std::io;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::backends::BackendError;
use crate::protocol::{BuildErrorInfo, BuildLogRecord, CheckSpec, LockfileMode, TargetKindScope};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::sleep;

use crate::launch::cargo::{lanes::Lease, toolchain};

pub(crate) const LOG_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Check,
    Clippy,
    Nextest,
    Test,
    Doctest,
}

pub(crate) fn cargo_command(
    stage: Stage,
    spec: &CheckSpec,
    env: &BTreeMap<String, String>,
    jobs: usize,
    lease: &Lease,
    nightly: bool,
) -> Command {
    let mut cmd = toolchain::command("cargo", &spec.cwd, env);
    lease.configure(&mut cmd);
    if nightly {
        cmd.arg("+nightly").env("RUSTUP_AUTO_INSTALL", "0");
    }
    if !spec.compiler_flags.is_empty() {
        // Cargo gives the encoded variant precedence over RUSTFLAGS.
        cmd.env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTFLAGS", spec.compiler_flags.join(" "));
    }
    let jobs = jobs.max(1).to_string();
    match stage {
        Stage::Check | Stage::Clippy => {
            cmd.arg(if stage == Stage::Check {
                "check"
            } else {
                "clippy"
            })
            .arg("--message-format=json");
        }
        Stage::Nextest => {
            cmd.args([
                "nextest",
                "run",
                "--no-fail-fast",
                "--message-format",
                "libtest-json",
                "--no-tests",
                "pass",
                "--build-jobs",
                &jobs,
            ])
            .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1");
        }
        Stage::Test | Stage::Doctest => {
            cmd.args(["test", "--no-fail-fast", "--color", "never"]);
            if stage == Stage::Doctest {
                cmd.arg("--doc");
            }
        }
    }
    cmd.arg("--manifest-path").arg(&spec.manifest_path);
    if stage != Stage::Nextest {
        cmd.args(["--jobs", &jobs]);
    }
    match spec.lockfile_mode {
        LockfileMode::Locked => {
            cmd.arg("--locked");
        }
        LockfileMode::Frozen => {
            cmd.arg("--frozen");
        }
        LockfileMode::Unlocked => {}
    }
    if spec.packages.is_empty() && spec.workspace {
        cmd.arg("--workspace");
    }
    for package in &spec.packages {
        cmd.args(["-p", package]);
    }
    if stage != Stage::Doctest && !spec.target_args.is_empty() {
        // Selectors replace the broad defaults: adding --tests to --test NAME
        // would also run every other test target in the package.
        cmd.args(&spec.target_args);
    } else if stage != Stage::Doctest {
        match spec.target_kinds {
            // Explicit --tests selects unit and integration tests, not doctests.
            TargetKindScope::Default if stage == Stage::Test => {
                cmd.arg("--tests");
            }
            TargetKindScope::Default => {}
            TargetKindScope::Lib => {
                cmd.arg("--lib");
            }
            TargetKindScope::Bins => {
                cmd.arg("--bins");
            }
            TargetKindScope::Tests => {
                cmd.arg("--tests");
            }
            TargetKindScope::AllTargets => {
                cmd.arg("--all-targets");
            }
        }
    }
    if let Some(target) = &spec.target_triple {
        cmd.args(["--target", target]);
    }
    if let Some(profile) = &spec.profile {
        cmd.arg(if stage == Stage::Nextest {
            "--cargo-profile"
        } else {
            "--profile"
        })
        .arg(profile);
    }
    if !spec.features.is_empty() {
        cmd.arg("--features").arg(spec.features.join(","));
    }
    if spec.all_features {
        cmd.arg("--all-features");
    }
    if spec.no_default_features {
        cmd.arg("--no-default-features");
    }
    cmd
}

pub(crate) fn append_tail(tail: &mut String, text: &str, limit: usize) {
    if text.len() >= limit {
        tail.clear();
        tail.push_str(&text[text.ceil_char_boundary(text.len() - limit)..]);
    } else {
        let excess = (tail.len() + text.len()).saturating_sub(limit);
        tail.drain(..tail.ceil_char_boundary(excess));
        tail.push_str(text);
    }
}

pub(crate) fn command_log(job_id: &str, cmd: &Command) -> BuildLogRecord {
    let cmd = cmd.as_std();
    let mut command = String::new();
    for arg in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        if !command.is_empty() {
            append_tail(&mut command, " ", LOG_LIMIT);
        }
        append_tail(&mut command, &arg.to_string_lossy(), LOG_LIMIT);
    }
    BuildLogRecord {
        job_id: job_id.into(),
        command,
        exit_code: None,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
    }
}

async fn drain(
    reader: impl AsyncRead + Unpin,
    mut on_line: impl FnMut(&str),
    tail: &mut String,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        // Bound even unterminated lines emitted by a faulty test binary.
        if (&mut reader)
            .take(8 * 1024 * 1024)
            .read_until(b'\n', &mut bytes)
            .await?
            == 0
        {
            break;
        }
        let line = String::from_utf8_lossy(&bytes);
        append_tail(tail, &line, LOG_LIMIT);
        on_line(line.trim_end_matches(['\r', '\n']));
    }
    Ok(())
}

pub(crate) fn lockfile_error(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    line.contains("cannot update the lock file")
        || line.contains("needs to be updated but --locked was passed")
        || line.contains("needs to be updated but --frozen was passed")
}

pub(crate) fn build_error(log: &BuildLogRecord, locked: bool) -> BuildErrorInfo {
    let kind = if locked {
        "lockfile_out_of_date"
    } else {
        "build_error"
    };
    let message = log
        .stderr_tail
        .lines()
        .find(|s| s.trim_start().starts_with("error"))
        .or_else(|| log.stderr_tail.lines().rfind(|s| !s.trim().is_empty()))
        .unwrap_or("Cargo did not report a successful build")
        .trim();
    // Keep the headline and the last cause (e.g. a build script's panic).
    // The full bounded streams remain available separately via build.logs.
    let mut lines: Vec<_> = log
        .stderr_tail
        .lines()
        .rev()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .take(12)
        .collect();
    lines.reverse();
    let mut tail = String::new();
    append_tail(&mut tail, &lines.join("\n"), 600);
    BuildErrorInfo {
        kind: kind.into(),
        message: message[..message.floor_char_boundary(300)].into(),
        job_id: Some(log.job_id.clone()),
        exit_code: log.exit_code,
        stderr_tail: (!tail.is_empty()).then_some(tail),
    }
}

/// Also kill the process group if the Rust future is dropped mid-execution.
struct ProcessGroup(libc::pid_t);

impl ProcessGroup {
    fn signal(&self, signal: libc::c_int) {
        if self.0 > 0 {
            // SAFETY: the child created a new process group with its own PID.
            unsafe {
                libc::killpg(self.0, signal);
            }
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

/// A single cancellation and timeout budget for all steps of a job.
pub(crate) struct Job {
    start: Instant,
    cancel: watch::Receiver<bool>,
    timeout_ms: Option<u64>,
    pub(crate) interrupted_log: Option<BuildLogRecord>,
}

impl Job {
    pub(crate) fn new(cancel: watch::Receiver<bool>, timeout_ms: Option<u64>) -> Self {
        Self {
            start: Instant::now(),
            cancel,
            timeout_ms,
            interrupted_log: None,
        }
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    async fn stopped(&mut self) -> BackendError {
        let remaining = self
            .timeout_ms
            .map(|ms| Duration::from_millis(ms).saturating_sub(self.start.elapsed()));
        tokio::select! {
            _ = async {
                let closed = self.cancel.wait_for(|cancel| *cancel).await.is_err();
                // A dropped sender is not itself a cancellation request.
                if closed {
                    pending::<()>().await;
                }
            } => BackendError::Cancelled,
            _ = async {
                match remaining {
                    Some(d) => sleep(d).await,
                    None => pending().await,
                }
            } => BackendError::TimedOut(self.timeout_ms.unwrap()),
        }
    }

    pub(crate) fn check_running(&self) -> Result<(), BackendError> {
        if *self.cancel.borrow() {
            return Err(BackendError::Cancelled);
        }
        if let Some(ms) = self.timeout_ms
            && self.elapsed_ms() >= ms
        {
            return Err(BackendError::TimedOut(ms));
        }
        Ok(())
    }

    pub(crate) async fn run(
        &mut self,
        job_id: &str,
        cmd: &mut Command,
        stdout_line: impl FnMut(&str),
        stderr_line: impl FnMut(&str),
    ) -> Result<BuildLogRecord, BackendError> {
        self.check_running()?;
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        // SAFETY: only async-signal-safe setpgid and errno access run after fork.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let mut group = ProcessGroup(child.id().expect("just spawned") as libc::pid_t);
        let mut log = command_log(job_id, cmd);
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let result = tokio::select! {
            biased;
            reason = self.stopped() => Err(reason),
            out = async {
                tokio::try_join!(
                    drain(stdout, stdout_line, &mut log.stdout_tail),
                    drain(stderr, stderr_line, &mut log.stderr_tail)
                )?;
                let status = child.wait().await?;
                Ok(status.code())
            } => out,
        };
        if result.is_err() {
            group.signal(libc::SIGTERM);
            // Do not reap the leader before escalation: a build script could
            // survive TERM and the group ID must remain reserved until KILL.
            sleep(Duration::from_millis(100)).await;
            group.signal(libc::SIGKILL);
            child.wait().await?;
        }
        group.0 = 0;
        match result {
            Ok(code) => {
                log.exit_code = code;
                Ok(log)
            }
            Err(error) => {
                self.interrupted_log = Some(log);
                Err(error)
            }
        }
    }
}
