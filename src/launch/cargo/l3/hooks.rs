use std::path::PathBuf;

use crate::backends::{BackendError, L3RunRequest};
use crate::protocol::{BuildErrorInfo, BuildLogRecord};
use tokio::sync::watch;

use super::Step;
use crate::launch::cargo::config::TestConfig;
use crate::launch::cargo::lanes::Lease;
use crate::launch::cargo::process::{Job, LOG_LIMIT, append_tail, build_error, command_log};
use crate::launch::cargo::toolchain;

const CLEANUP_TIMEOUT_MS: u64 = 30_000;

struct HookResult {
    log: BuildLogRecord,
    started: bool,
    error: Option<BackendError>,
}

async fn run_hook(req: &L3RunRequest, job: &mut Job, lease: &Lease, argv: &[String]) -> HookResult {
    let program = if argv[0].contains('/') {
        req.root.join(&argv[0])
    } else {
        PathBuf::from(&argv[0])
    };
    let mut cmd = toolchain::command(program, &req.root, &req.env);
    lease.configure(&mut cmd);
    cmd.env("ERYTHRO_WORKTREE_ROOT", &req.root).args(&argv[1..]);
    match job.run(&req.job_id, &mut cmd, |_| {}, |_| {}).await {
        Ok(log) => HookResult {
            log,
            started: true,
            error: None,
        },
        Err(error) => {
            let started = job.interrupted_log.is_some();
            let mut log = job
                .interrupted_log
                .take()
                .unwrap_or_else(|| command_log(&req.job_id, &cmd));
            append_tail(&mut log.stderr_tail, &format!("\n{error}\n"), LOG_LIMIT);
            HookResult {
                log,
                started,
                error: Some(error),
            }
        }
    }
}

fn failure(phase: &str, log: &BuildLogRecord) -> BuildErrorInfo {
    let mut error = build_error(log, false);
    error.kind = format!("test_{phase}_failed");
    error.message = format!("Test {phase} failed");
    if let Some(code) = log.exit_code {
        error.message.push_str(&format!(" (exit code {code})"));
    }
    error
}

// Reserve room for both hook tails even when nextest emits thousands of events.
fn join(setup: &str, tests: &mut String, teardown: &str) {
    fn tail(s: &str, limit: usize) -> &str {
        &s[s.ceil_char_boundary(s.len().saturating_sub(limit))..]
    }
    if setup.is_empty() && teardown.is_empty() {
        return;
    }
    let setup = tail(setup, LOG_LIMIT / 4);
    let teardown = tail(teardown, LOG_LIMIT / 4);
    let body = tail(tests, LOG_LIMIT - setup.len() - teardown.len() - 2);
    *tests = [setup, body, teardown]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
}

pub(super) async fn with_hooks(
    req: &L3RunRequest,
    cfg: &TestConfig,
    job: &mut Job,
    lease: &Lease,
    tests: impl AsyncFnOnce(&mut Job) -> Result<Step, BackendError>,
) -> Result<Step, BackendError> {
    if req.no_hooks || (cfg.setup.is_empty() && cfg.teardown.is_empty()) {
        return tests(job).await;
    }

    job.check_running()?;
    let mut setup = None;
    let mut needs_cleanup = cfg.setup.is_empty();
    let outcome = async {
        if !cfg.setup.is_empty() {
            let hook = run_hook(req, job, lease, &cfg.setup).await;
            needs_cleanup = hook.started;
            if let Some(e @ (BackendError::Cancelled | BackendError::TimedOut(_))) = hook.error {
                return Err(e);
            }
            let log = hook.log;
            if log.exit_code != Some(0) {
                return Ok(Step {
                    tests: Vec::new(),
                    doc_count: None,
                    error: Some(failure("setup", &log)),
                    log,
                    unsupported: false,
                });
            }
            setup = Some(log);
        }
        tests(job).await
    }
    .await;

    // Never propagate a failure before cleanup. Setup may have partially
    // initialized external resources, and the original budget may be spent.
    let mut teardown = if !needs_cleanup || cfg.teardown.is_empty() {
        None
    } else {
        let mut cleanup = Job::new(watch::channel(false).1, Some(CLEANUP_TIMEOUT_MS));
        let log = run_hook(req, &mut cleanup, lease, &cfg.teardown).await.log;
        if log.exit_code != Some(0) && outcome.is_err() {
            tracing::warn!(job_id = %req.job_id, exit_code = ?log.exit_code, "test teardown failed after interruption");
        }
        Some(log)
    };

    let mut step = outcome?;
    if let Some(log) = &mut teardown
        && log.exit_code != Some(0)
    {
        let error = failure("teardown", log);
        // Keep the primary failure and still make a silent cleanup exit visible.
        if step.error.is_some() {
            append_tail(
                &mut log.stderr_tail,
                &format!("\n{}\n", error.message),
                LOG_LIMIT,
            );
        } else {
            step.error = Some(error);
        }
        if step.log.exit_code == Some(0) {
            step.log.exit_code = log.exit_code;
        }
    }
    let combine = |body: &mut String, field: fn(&BuildLogRecord) -> &str| {
        join(
            setup.as_ref().map_or("", field),
            body,
            teardown.as_ref().map_or("", field),
        );
    };
    combine(&mut step.log.command, |log| &log.command);
    combine(&mut step.log.stdout_tail, |log| &log.stdout_tail);
    combine(&mut step.log.stderr_tail, |log| &log.stderr_tail);
    Ok(step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_logs_preserve_all_three_tails_on_character_boundaries() {
        let noise = "🦀".repeat(LOG_LIMIT);
        let mut body = format!("{noise}suite");
        join(
            &format!("{noise}setup"),
            &mut body,
            &format!("{noise}teardown"),
        );
        assert!(body.len() <= LOG_LIMIT);
        assert!(body.contains("setup\n") && body.contains("suite\n") && body.ends_with("teardown"));
    }
}
