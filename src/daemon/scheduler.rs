//! Result identity is a JobKey; serialization is by the much coarser ArtifactLane.
//! Lane transitions, joins, publication and cancellation share one short lock.
//! No backend call, semaphore wait, or filesystem operation holds that lock.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::backends::*;
use crate::protocol::*;
use anyhow::{Result, bail, ensure};
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;

use crate::daemon::watcher::index_locked;
use crate::daemon::workspace::Workspace;

const HISTORY: usize = 16;
const LOGS: usize = 32;

pub(crate) enum Priority {
    Speculative,
    Explicit,
    Refresh,
}

pub(crate) struct Work {
    pub tree: Arc<Workspace>,
    pub snapshot: WorkspaceSnapshot,
    pub task: Task,
}

pub(crate) enum Task {
    Check {
        spec: CheckSpec,
        env: BTreeMap<String, String>,
        touched: Vec<PathBuf>,
    },
    Tests {
        spec: CheckSpec,
        params: TestsRunParams,
    },
    Verify {
        toolchain_id: String,
        params: VerifyRunParams,
    },
}

impl Work {
    fn lane(&self) -> ArtifactLane {
        let (toolchain_id, purpose) = match &self.task {
            Task::Check { spec, .. } => (&spec.toolchain_id, LanePurpose::L2CheckClippy),
            Task::Tests { spec, .. } => (&spec.toolchain_id, LanePurpose::L3Test),
            Task::Verify { toolchain_id, .. } => (toolchain_id, LanePurpose::L4Verify),
        };
        ArtifactLane {
            worktree_id: self.tree.id.clone(),
            toolchain_id: toolchain_id.clone(),
            purpose,
        }
    }

    fn touched(&self) -> &[PathBuf] {
        match &self.task {
            Task::Check { touched, .. } => touched,
            Task::Tests { params, .. } => &params.touched_paths,
            Task::Verify { params, .. } => &params.touched_paths,
        }
    }
}

pub(crate) fn diagnostics_response(
    spec: &CheckSpec,
    revision: RevisionId,
    status: DiagnosticStatus,
) -> DiagnosticsGetResponse {
    DiagnosticsGetResponse {
        check_spec_id: if status == DiagnosticStatus::UntrustedWorkspace {
            String::new()
        } else {
            spec.id()
        },
        requested_revision: revision,
        current_revision: revision,
        scope: spec.scope_label(),
        completeness: spec.completeness(),
        source: CheckLevel::L2,
        authoritative: matches!(status, DiagnosticStatus::Ok | DiagnosticStatus::Failed),
        status,
        summary: DiagnosticsSummary::default(),
        diagnostics: vec![],
        build_error: None,
        job_id: None,
        duration_ms: 0,
        from_cache: false,
    }
}

pub(crate) fn skipped_verification(
    kind: VerifyKind,
    revision_id: RevisionId,
    status: VerifyStatus,
) -> VerifyRunResponse {
    VerifyRunResponse {
        revision_id,
        kind,
        // No validated backend result is available to name a concrete tool.
        tool: format!("{kind:?}").to_ascii_lowercase(),
        status,
        summary: VerifySummary::default(),
        findings: vec![],
        install_hint: None,
        build_error: None,
        job_id: None,
    }
}

type Check = Arc<DiagnosticsGetResponse>;

enum Outcome {
    Check(Check),
    Tests {
        response: Box<TestsRunResponse>,
        effective_filtered: bool,
    },
    Verify(Box<VerifyRunResponse>),
    Superseded,
    Error(String),
}

struct Job {
    id: JobId,
    key: JobKey,
    work: Work,
    cancel: watch::Sender<bool>,
    done: watch::Sender<Option<Arc<Outcome>>>,
}

impl Job {
    async fn wait(&self) -> Arc<Outcome> {
        let mut rx = self.done.subscribe();
        // The job itself owns the sender, including when all clients time out.
        rx.wait_for(Option::is_some)
            .await
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    }

    fn finish(&self, result: Outcome) {
        self.done.send_replace(Some(Arc::new(result)));
    }

    async fn diagnostics(&self, wait: Duration) -> Result<DiagnosticsGetResponse> {
        let status = match timeout(wait, self.wait()).await {
            Ok(result) => match result.as_ref() {
                Outcome::Check(check) => return Ok((**check).clone()),
                Outcome::Error(err) => bail!("{err}"),
                Outcome::Superseded => DiagnosticStatus::Superseded,
                Outcome::Tests { .. } | Outcome::Verify(_) => unreachable!(),
            },
            Err(_) => DiagnosticStatus::Timeout,
        };
        let Task::Check { spec, .. } = &self.work.task else {
            unreachable!()
        };
        let mut response = diagnostics_response(spec, self.work.snapshot.revision_id, status);
        response.job_id = Some(self.id.clone());
        response.current_revision = self.work.tree.revision();
        Ok(response)
    }
}

pub(crate) struct Ticket(Admission);

enum Admission {
    Cached(Check),
    Job(Arc<Job>),
}

impl Ticket {
    pub async fn diagnostics(self, wait: Duration) -> Result<DiagnosticsGetResponse> {
        match self.0 {
            Admission::Cached(check) => {
                let mut result = (*check).clone();
                result.from_cache = true;
                Ok(result)
            }
            Admission::Job(job) => job.diagnostics(wait).await,
        }
    }

    pub async fn tests(
        self,
        selection: Option<AffectedSelection>,
        edits_through: u64,
    ) -> Result<TestsRunResponse> {
        let Admission::Job(job) = self.0 else {
            unreachable!()
        };
        let (mut response, effective_filtered) = match job.wait().await.as_ref() {
            Outcome::Tests {
                response,
                effective_filtered,
            } => ((**response).clone(), *effective_filtered),
            Outcome::Superseded => {
                bail!("test run superseded by workspace edits or a newer request")
            }
            Outcome::Error(err) => bail!("{err}"),
            Outcome::Check(_) | Outcome::Verify(_) => unreachable!(),
        };
        if let Some(selection) = selection {
            response.selection_reason = Some(selection.reason);
            response.fallback_reason = selection.fallback_reason.or(response.fallback_reason);
        }
        let work = &job.work;
        let Task::Tests { spec, params } = &work.task else {
            unreachable!()
        };
        let full_workspace = spec.completeness() == Completeness::Workspace
            && params.filter.is_none()
            && params.mode != Some(TestRunMode::Filter);
        if params.mode == Some(TestRunMode::Affected) {
            // Even if the runner finished every selected test, L3-fast is partial.
            response.complete &= full_workspace;
        }
        // Wait for optimistic validation and cancellation before retiring edits.
        // Even a completed workspace run may have been narrowed by opaque
        // runner arguments (e.g. --skip) from the client or project config.
        if full_workspace
            && !effective_filtered
            && spec.extra_args.is_empty()
            && response.complete
            && !response.no_matches
            && response.build_error.is_none()
            && response.summary.failed == 0
            && response.summary.timed_out == 0
            && response
                .tests
                .iter()
                .all(|case| matches!(case.status, TestOutcome::Passed | TestOutcome::Skipped))
        {
            work.tree.workspace_tests_passed(edits_through).await;
        }
        Ok(response)
    }

    pub async fn verify(self) -> Result<VerifyRunResponse> {
        let Admission::Job(job) = self.0 else {
            unreachable!()
        };
        match job.wait().await.as_ref() {
            Outcome::Verify(response) => Ok((**response).clone()),
            Outcome::Superseded => {
                let Task::Verify { params, .. } = &job.work.task else {
                    unreachable!()
                };
                let mut response = skipped_verification(
                    params.kind,
                    job.work.snapshot.revision_id,
                    VerifyStatus::Superseded,
                );
                response.job_id = Some(job.id.clone());
                Ok(response)
            }
            Outcome::Error(err) => bail!("{err}"),
            Outcome::Check(_) | Outcome::Tests { .. } => unreachable!(),
        }
    }
}

struct Slot {
    job: Arc<Job>,
    explicit: bool,
}

impl Slot {
    fn matches(&self, key: &JobKey) -> bool {
        &self.job.key == key && !*self.job.cancel.borrow()
    }
}

#[derive(Default)]
struct Lane {
    active: Option<Slot>,
    pending: Option<Slot>,
}

impl Lane {
    fn preempt_speculation(&self) {
        if let Some(active) = &self.active
            && !active.explicit
        {
            active.job.cancel.send_replace(true);
        }
    }

    fn join_check(&mut self, key: &JobKey, explicit: bool) -> Option<Arc<Job>> {
        // Promote the matching active check instead of killing it. When joining
        // the pending one, first free the lane from any older speculative run.
        let slot = if let Some(active) = self.active.as_mut().filter(|s| s.matches(key)) {
            active
        } else {
            if explicit {
                self.preempt_speculation();
            }
            self.pending.as_mut().filter(|s| s.matches(key))?
        };
        slot.explicit |= explicit;
        Some(slot.job.clone())
    }
}

#[derive(Default)]
struct State {
    lanes: HashMap<ArtifactLane, Lane>,
    history: HashMap<(WorktreeId, CheckSpecId), VecDeque<Check>>,
    logs: HashMap<WorktreeId, VecDeque<BuildLogRecord>>,
    next_id: u64,
    closed: bool,
}

pub(crate) struct Scheduler {
    cargo: Arc<dyn CargoBackend>,
    state: Mutex<State>,
    cpu: Semaphore,
    budget: usize,
    gc: tokio::sync::Mutex<()>,
}

impl Scheduler {
    pub fn new(cargo: Arc<dyn CargoBackend>, budget: usize) -> Arc<Self> {
        let budget = budget.clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize));
        Arc::new(Self {
            cargo,
            state: Mutex::default(),
            cpu: Semaphore::new(budget),
            budget,
            gc: tokio::sync::Mutex::default(),
        })
    }

    pub fn submit(self: &Arc<Self>, work: Work, priority: Priority) -> Result<Ticket> {
        let explicit = !matches!(priority, Priority::Speculative);
        let lane_id = work.lane();
        let key = JobKey {
            worktree_id: work.tree.id.clone(),
            source_generation: work.snapshot.revision_id,
            check_spec_id: match &work.task {
                Task::Check { spec, .. } | Task::Tests { spec, .. } => spec.id(),
                Task::Verify {
                    toolchain_id,
                    params,
                } => canonical_hash(&(toolchain_id, params)),
            },
        };
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "daemon is shutting down");
        if matches!(work.task, Task::Check { .. }) {
            let series = (key.worktree_id.clone(), key.check_spec_id.clone());
            if let Some(history) = state.history.get_mut(&series) {
                if matches!(priority, Priority::Refresh) {
                    // A failed refresh must not leave an earlier green available.
                    history.retain(|c| c.requested_revision != key.source_generation);
                } else if work.tree.revision() == key.source_generation
                    && let Some(hit) = history
                        .iter()
                        .find(|c| c.requested_revision == key.source_generation)
                {
                    return Ok(Ticket(Admission::Cached(hit.clone())));
                }
            }
            if let Some(lane) = state.lanes.get_mut(&lane_id)
                && let Some(job) = lane.join_check(&key, explicit)
            {
                return Ok(Ticket(Admission::Job(job)));
            }
        } else {
            // L3 and L4 have their own artifacts, but on a small CPU budget
            // they can still queue behind speculation for the same worktree.
            let l2 = ArtifactLane {
                purpose: LanePurpose::L2CheckClippy,
                ..lane_id.clone()
            };
            if let Some(lane) = state.lanes.get_mut(&l2) {
                lane.preempt_speculation();
                if let Some(slot) = lane.pending.take_if(|s| !s.explicit) {
                    slot.job.finish(Outcome::Superseded);
                }
            }
        }

        state.next_id += 1;
        let job = Arc::new(Job {
            id: format!("{}-{}", std::process::id(), state.next_id),
            key,
            work,
            cancel: watch::Sender::new(false),
            done: watch::Sender::new(None),
        });
        let slot = Slot {
            job: job.clone(),
            explicit,
        };
        let lane = state.lanes.entry(lane_id.clone()).or_default();
        if lane.active.is_some() {
            if !explicit && lane.pending.as_ref().is_some_and(|s| s.explicit) {
                job.finish(Outcome::Superseded);
            } else if let Some(old) = lane.pending.replace(slot) {
                old.job.finish(Outcome::Superseded);
            }
        } else {
            lane.active = Some(slot);
            tokio::spawn(self.clone().run_lane(lane_id, job.clone()));
        }
        Ok(Ticket(Admission::Job(job)))
    }

    async fn run_lane(self: Arc<Self>, lane_id: ArtifactLane, mut job: Arc<Job>) {
        loop {
            // Isolate a backend panic so its lane can still drain and shut down.
            let scheduler = self.clone();
            let run = job.clone();
            let outcome = match tokio::spawn(async move { scheduler.execute(&run).await }).await {
                Ok(Ok(value)) => value,
                Ok(Err(err)) => Outcome::Error(err.to_string()),
                Err(err) => Outcome::Error(err.to_string()),
            };
            let mut state = self.state.lock().unwrap();
            if *job.cancel.borrow() {
                job.finish(Outcome::Error(BackendError::Cancelled.to_string()));
            } else {
                if let Outcome::Check(check) = &outcome
                    && check.authoritative
                {
                    let series = (job.key.worktree_id.clone(), job.key.check_spec_id.clone());
                    let history = state.history.entry(series).or_default();
                    history.push_front(check.clone());
                    history.truncate(HISTORY);
                }
                job.finish(outcome);
            }

            // Only advance after the backend has reaped the cancelled process.
            let lane = state.lanes.get_mut(&lane_id).unwrap();
            lane.active = lane.pending.take();
            let Some(next) = &lane.active else { return };
            job = next.job.clone();
        }
    }

    async fn execute(&self, job: &Job) -> Result<Outcome> {
        let mut cancel = job.cancel.subscribe();
        let work = &job.work;
        let lane = work.lane();
        let (jobs, speculative) = {
            let state = self.state.lock().unwrap();
            let count = state.lanes.values().filter(|v| v.active.is_some()).count();
            // Leave room for another worktree even when the first job arrives alone.
            let jobs = (self.budget / count.max(2)).max(1);
            let speculative = !state.lanes[&lane].active.as_ref().unwrap().explicit;
            (jobs, speculative)
        };
        let _permits = tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => return Err(BackendError::Cancelled.into()),
            permits = self.cpu.acquire_many(jobs as u32) => permits?,
        };
        // A GC pass that took its active-lane snapshot before our admission must
        // finish first. Any later pass will already see our lane in that snapshot.
        drop(self.gc.lock().await);
        let scan_started = SystemTime::now();
        let start = work.tree.scan(self.cargo.as_ref(), work.touched()).await?;
        if changed(&work.snapshot, &start)
            || (speculative && (start.git_index_locked || index_locked(&work.tree.root).await))
        {
            return Ok(Outcome::Superseded);
        }
        if *cancel.borrow() {
            return Err(BackendError::Cancelled.into());
        }

        let marker = work.tree.changes.marker(scan_started);
        let outcome = self.run_backend(job, lane, jobs, cancel).await?;
        let end = work.tree.scan(self.cargo.as_ref(), work.touched()).await?;
        if changed(&start, &end) || work.tree.changes.changed_since(marker) {
            // A failing harness may itself write a regression file. Retain
            // counterexamples at the requested revision, never a stale pass.
            if let Outcome::Verify(result) = &outcome
                && (result.status == VerifyStatus::Failed || !result.findings.is_empty())
            {
                return Ok(outcome);
            }
            return Ok(Outcome::Superseded);
        }
        Ok(outcome)
    }

    async fn run_backend(
        &self,
        job: &Job,
        lane: ArtifactLane,
        jobs: usize,
        cancel: watch::Receiver<bool>,
    ) -> Result<Outcome> {
        let work = &job.work;
        let revision_id = work.snapshot.revision_id;
        Ok(match &work.task {
            Task::Tests { spec, params } => {
                let req = L3RunRequest {
                    job_id: job.id.clone(),
                    root: work.tree.root.clone(),
                    spec: spec.clone(),
                    lane,
                    env: params.ctx.env.clone(),
                    mode: params.mode.unwrap_or_else(|| {
                        if params.filter.is_some() {
                            TestRunMode::Filter
                        } else if !params.packages.is_empty() {
                            TestRunMode::Crate
                        } else {
                            TestRunMode::Workspace
                        }
                    }),
                    filter: params.filter.clone(),
                    include_doctests: params.include_doctests,
                    jobs,
                    timeout_ms: params.timeout_ms,
                    linker: params.linker,
                    codegen: params.codegen,
                    test_threads: params.test_threads,
                    no_hooks: params.no_hooks,
                };
                let result = self.cargo.run_l3(req, cancel).await?;
                self.log(job, result.log);
                let compact_tests: Vec<TestCaseResult> = result
                    .tests
                    .into_iter()
                    .filter(|case| {
                        case.status != TestOutcome::Passed || case.binary_id.starts_with("doctest")
                    })
                    .collect();
                let response = TestsRunResponse {
                    revision_id,
                    check_spec_id: job.key.check_spec_id.clone(),
                    backend: result.backend,
                    complete: result.complete,
                    no_matches: result.no_matches,
                    selection_reason: result.selection_reason,
                    fallback_reason: result.fallback_reason,
                    summary: result.summary,
                    tests: compact_tests,
                    build_error: result.build_error,
                    job_id: Some(job.id.clone()),
                };
                Outcome::Tests {
                    response: Box::new(response),
                    effective_filtered: result.effective_filtered,
                }
            }
            Task::Verify { params, .. } => {
                let req = L4RunRequest {
                    job_id: job.id.clone(),
                    root: work.tree.root.clone(),
                    lane,
                    env: params.ctx.env.clone(),
                    params: params.clone(),
                    jobs,
                };
                let result = self.cargo.run_l4(req, cancel).await?;
                self.log(job, result.log);
                Outcome::Verify(Box::new(VerifyRunResponse {
                    revision_id,
                    kind: result.kind,
                    tool: result.tool,
                    status: result.status,
                    summary: result.summary,
                    findings: result.findings,
                    install_hint: result.install_hint,
                    build_error: result.build_error,
                    job_id: Some(job.id.clone()),
                }))
            }
            Task::Check { spec, env, .. } => {
                let req = L2RunRequest {
                    job_id: job.id.clone(),
                    spec: spec.clone(),
                    lane,
                    env: env.clone(),
                    jobs,
                    // A client's wait budget is not a deadline for a shared build.
                    timeout_ms: None,
                };
                let result = self.cargo.run_l2(req, cancel).await?;
                self.log(job, result.log);
                let mut response = diagnostics_response(spec, revision_id, result.status);
                response.job_id = Some(job.id.clone());
                response.diagnostics = result.diagnostics;
                response.build_error = result.build_error;
                response.duration_ms = result.duration_ms;
                Outcome::Check(Arc::new(response))
            }
        })
    }

    pub fn baseline(&self, tree: &str, spec: &str, revision: RevisionId) -> Option<Check> {
        self.state
            .lock()
            .unwrap()
            .history
            .get(&(tree.to_owned(), spec.to_owned()))?
            .iter()
            .find(|c| c.requested_revision == revision)
            .cloned()
    }

    fn log(&self, job: &Job, log: BuildLogRecord) {
        let mut state = self.state.lock().unwrap();
        if !*job.cancel.borrow() {
            let logs = state.logs.entry(job.key.worktree_id.clone()).or_default();
            logs.push_front(log);
            logs.truncate(LOGS);
        }
    }

    pub fn logs(&self, tree: &str, params: &BuildLogsParams) -> Result<BuildLogsResponse> {
        let record = self
            .state
            .lock()
            .unwrap()
            .logs
            .get(tree)
            .and_then(|logs| {
                logs.iter()
                    .find(|l| params.job_id.as_ref().is_none_or(|id| *id == l.job_id))
            })
            .cloned();
        let Some(log) = record else {
            bail!("no matching build log for this workspace")
        };
        Ok(BuildLogsResponse {
            job_id: log.job_id,
            command: log.command,
            exit_code: log.exit_code,
            stdout_tail: tail(log.stdout_tail, params.tail_lines),
            stderr_tail: tail(log.stderr_tail, params.tail_lines),
        })
    }

    pub async fn status(&self, tree: &str, toolchain_id: Option<String>) -> Vec<LaneStatus> {
        let mut lanes: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .lanes
            .iter()
            .filter(|(id, _)| id.worktree_id == tree)
            .map(|(id, lane)| {
                (
                    id.clone(),
                    lane.active.as_ref().map(|a| a.job.id.clone()),
                    lane.pending.is_some(),
                )
            })
            .collect();
        // A lane can outlive the daemon. Probe the current toolchain without
        // registering a job or adding an empty lane to the scheduler's table.
        if let Some(toolchain_id) = toolchain_id {
            let verify = ArtifactLane {
                worktree_id: tree.to_owned(),
                toolchain_id,
                purpose: LanePurpose::L4Verify,
            };
            if !lanes.iter().any(|(id, ..)| *id == verify) {
                lanes.push((verify, None, false));
            }
        }
        let mut result = Vec::new();
        for (id, active_job, pending) in lanes {
            let disk_mb = self.cargo.lane_disk_mb(&id).await;
            if id.purpose == LanePurpose::L4Verify && active_job.is_none() && disk_mb == 0 {
                continue;
            }
            result.push(LaneStatus {
                lane: id.dir_name(),
                active_job,
                pending,
                disk_mb,
            });
        }
        result.sort_by(|a, b| a.lane.cmp(&b.lane));
        result
    }

    pub async fn gc(&self) -> Result<()> {
        let _guard = self.gc.lock().await;
        let active: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .lanes
            .iter()
            .filter(|(_, lane)| lane.active.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        self.cargo.gc_lanes(&active).await?;
        Ok(())
    }

    pub fn cancel(&self, tree: &str, id: Option<&str>) -> Vec<JobId> {
        let mut state = self.state.lock().unwrap();
        cancel_matching(&mut state, Some(tree), id)
            .into_iter()
            .map(|job| job.id.clone())
            .collect()
    }

    pub async fn revoke(&self, tree: &str) {
        let jobs = {
            let mut state = self.state.lock().unwrap();
            state.history.retain(|(id, _), _| id != tree);
            state.logs.remove(tree);
            cancel_matching(&mut state, Some(tree), None)
        };
        for job in jobs {
            job.wait().await;
        }
    }

    pub async fn shutdown(&self) {
        let jobs = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            cancel_matching(&mut state, None, None)
        };
        for job in jobs {
            job.wait().await;
        }
    }
}

fn cancel_matching(state: &mut State, tree: Option<&str>, id: Option<&str>) -> Vec<Arc<Job>> {
    let mut cancelled = vec![];
    for (lane_id, lane) in &mut state.lanes {
        if tree.is_some_and(|root| lane_id.worktree_id != root) {
            continue;
        }
        if let Some(active) = &lane.active
            && id.is_none_or(|id| id == active.job.id)
        {
            active.job.cancel.send_replace(true);
            cancelled.push(active.job.clone());
        }
        if lane
            .pending
            .as_ref()
            .is_some_and(|p| id.is_none_or(|id| id == p.job.id))
        {
            let pending = lane.pending.take().unwrap().job;
            pending.finish(Outcome::Error(BackendError::Cancelled.to_string()));
            cancelled.push(pending);
        }
    }
    cancelled
}

fn changed(old: &WorkspaceSnapshot, new: &WorkspaceSnapshot) -> bool {
    old.revision_id != new.revision_id || old.content_digest != new.content_digest
}

fn tail(text: String, limit: Option<usize>) -> String {
    let Some(limit) = limit else { return text };
    let mut lines: Vec<_> = text.lines().rev().take(limit).collect();
    lines.reverse();
    lines.join("\n")
}
