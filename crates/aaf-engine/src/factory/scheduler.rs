//! The loop itself: the scheduler on the caller's thread, one thread per job
//! that needs an account, and one gate thread for the repository.

mod adopt;
mod cost_guard;
mod dispatch;
pub(super) mod dual_coord;
mod gate_retry;
mod halt;
mod merge_retry_job;
mod outcome;
pub(super) mod plan_coord;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::Scope;
use std::time::Instant;

use aaf_domain::ports::{PortError, PortResult};
use aaf_domain::task::{Task, TaskState};

use super::adopt_lane::AdoptDone;
use super::audit_backend::AuditBackend;
use super::dual_audit::DualReviewCoord;
use super::finish::Resolution;
pub(super) use super::finish::{GateStats, judge_round};
use super::schedule_order;
pub use super::schedule_order::{
    MAX_TRANSIENT_BACKOFF_SECS, MAX_TRANSIENT_RETRIES, transient_backoff_secs,
};
use super::stage_router::{ProviderKey, StageRouter};
use super::sweep;
pub use super::sweep::recover;
use super::worker::{self, GateJob, Job, Outcome, PreGateAudit};
use super::{Deps, Mode, RunSummary, is_frozen, is_repo_frozen};
pub(super) use cost_guard::CostGate;
use dispatch::WorkerLane;
use outcome::gate_loop;
use plan_coord::PlanChallengerCoord;

const MAX_GATE_RETRIES: u32 = 3;
pub(super) const DEFAULT_RATE_LIMIT_COOLDOWN_SECS: i64 = 300;

/// What the caller supplies besides the ports.
pub struct Hooks<'a> {
    /// Called in [`Mode::Auto`] when nothing can run right now; returns `false` to stop.
    pub idle: &'a (dyn Fn() -> bool + Sync),
    /// Kills what is left of an interrupted run (`executors::reaper::reap`).
    pub reap: &'a (dyn Fn(&str) -> PortResult<()> + Sync),
}

enum Msg {
    Worker(WorkerLane, Outcome),
    /// A turn of the adopt lane: its own message, never an `Outcome`.
    Adopt(AdoptDone),
    /// Due PR merge retries, run off the scheduler thread.
    MergeRetry(merge_retry_job::MergeRetryDone),
    Gate(GateJob, Result<Resolution, String>),
}

/// Runs the factory for `deps.settings` until idle ([`Mode::Once`]), stopped, or frozen.
pub fn run(deps: &Deps, mode: Mode, hooks: &Hooks<'_>) -> PortResult<RunSummary> {
    run_with_router(deps, None, None, mode, hooks)
}

/// [`run`] with an optional separate [`AuditBackend`] for cross-provider audits.
pub fn run_with_audit(
    deps: &Deps,
    audit: Option<&AuditBackend>,
    mode: Mode,
    hooks: &Hooks<'_>,
) -> PortResult<RunSummary> {
    run_with_audit_and_stop(deps, audit, mode, hooks, &|| false)
}

/// [`run_with_audit`] with a cooperative stop predicate checked between turns and gates.
pub fn run_with_audit_and_stop(
    deps: &Deps,
    audit: Option<&AuditBackend>,
    mode: Mode,
    hooks: &Hooks<'_>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> PortResult<RunSummary> {
    run_with_router_and_stop(deps, audit, None, mode, hooks, should_stop)
}

/// [`run`] with an optional [`AuditBackend`] and per-stage [`StageRouter`].
pub fn run_with_router(
    deps: &Deps,
    audit: Option<&AuditBackend>,
    router: Option<&StageRouter>,
    mode: Mode,
    hooks: &Hooks<'_>,
) -> PortResult<RunSummary> {
    run_with_router_and_stop(deps, audit, router, mode, hooks, &|| false)
}

/// [`run_with_router`] with a cooperative stop predicate checked between turns and gates.
pub fn run_with_router_and_stop(
    deps: &Deps,
    audit: Option<&AuditBackend>,
    router: Option<&StageRouter>,
    mode: Mode,
    hooks: &Hooks<'_>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> PortResult<RunSummary> {
    let mut summary = RunSummary::default();
    if is_repo_frozen(&*deps.store, &deps.settings.repo_root, deps.now())? {
        summary.frozen = true;
        return Ok(summary);
    }
    let resumed = recover(deps, hooks.reap)?;
    summary.errors.extend(sweep::startup_sweep(deps));
    let (msg_tx, msg_rx) = mpsc::channel::<Msg>();
    let (gate_tx, gate_rx) = mpsc::channel::<Vec<GateJob>>();
    let stats = GateStats::default();
    let result = std::thread::scope(|scope| {
        let (gate_msgs, stats) = (msg_tx.clone(), &stats);
        scope.spawn(move || gate_loop(deps, &gate_rx, &gate_msgs, stats));
        let mut scheduler = Scheduler {
            deps,
            audit,
            router,
            mode,
            should_stop,
            stopping: false,
            msg_tx,
            msg_rx,
            gate_tx,
            parked: HashMap::new(),
            gating_in_flight: HashSet::new(),
            state: LoopState::default(),
            summary,
        };
        scheduler
            .drive(scope, hooks, resumed)
            .map(|()| scheduler.summary)
    });
    let mut summary = result?;
    summary.gate_runs = stats.runs.load(Ordering::Relaxed);
    if let Ok(mut warnings) = stats.warnings.lock() {
        summary.errors.append(&mut warnings);
    }
    Ok(summary)
}

#[derive(Default)]
pub(super) struct LoopState {
    pub(super) jobs: VecDeque<Job>,
    pub(super) coding_active: usize,
    pub(super) aux_active: usize,
    /// A lane turn is running (`aux_active` counts it too).
    pub(super) adopt_active: bool,
    /// Merge retries are running on their own thread (`aux_active` too).
    pub(super) merge_retry_active: bool,
    /// Set while the busy loop sweeps: due retries are collected into
    /// `pending_merge_retry` instead of run on the scheduler thread.
    pub(super) defer_merge_retry: bool,
    pub(super) pending_merge_retry: Vec<aaf_domain::task::Task>,
    pub(super) in_flight_tasks: HashMap<String, usize>,
    in_gate: usize,
    pub(super) started: HashSet<String>,
    pub(super) restarts: HashMap<(String, ProviderKey), usize>,
    gate_retries: HashMap<String, u32>,
    gate_transient_retries: HashMap<String, u32>,
    gate_slot_retries: HashMap<String, u32>,
    gate_proof_device_retries: HashMap<String, u32>,
    pub(super) gate_retry_after: HashMap<String, (Instant, GateJob)>,
    pub(super) transient_retries: HashMap<String, u32>,
    pub(super) oauth_retries: HashMap<String, u32>,
    pub(super) default_wait_until: HashMap<ProviderKey, i64>,
    pub(super) task_wait_until: HashMap<String, i64>,
    pub(super) last_review_sweep: Option<Instant>,
    pub(super) last_review_sweep_now: Option<i64>,
    /// Clock time of the last landed sweep (`sweep_landed`).
    pub(super) last_landed_sweep_now: Option<i64>,
    pub(super) last_disk_sweep: Option<Instant>,
    /// When `disk_paused` last read free space (b178).
    pub(super) last_disk_probe: Option<Instant>,
    pub(super) last_pr_feedback: HashMap<String, i64>,
    pre_audits: HashMap<String, Box<PreGateAudit>>,
    pub(super) dual_review_in_flight: HashMap<String, DualReviewCoord>,
    pub(super) plan_debate_in_flight: HashMap<String, PlanChallengerCoord>,
    pub(super) cost_checked_at: Option<i64>,
    pub(super) cost_cached_paused: bool,
}

impl LoopState {
    pub(super) fn total_active(&self) -> usize {
        self.coding_active + self.aux_active
    }

    pub(super) fn clear_retry_counters(&mut self, task_id: &str) {
        self.transient_retries.remove(task_id);
        self.oauth_retries.remove(task_id);
    }
}

pub(super) struct TickBoard {
    pub(super) candidates: Vec<Task>,
    pub(super) open_review: usize,
    pub(super) active_scopes: Vec<Vec<String>>,
    pub(super) has_review_dep_waiter: bool,
}

pub(super) fn next_runnable(board: &TickBoard) -> Option<usize> {
    board.candidates.iter().position(|t| {
        !board
            .active_scopes
            .iter()
            .any(|s| schedule_order::scopes_overlap(&t.scope_paths, s))
    })
}

pub(super) struct Scheduler<'a> {
    pub(super) deps: &'a Deps,
    pub(super) audit: Option<&'a AuditBackend>,
    pub(super) router: Option<&'a StageRouter>,
    pub(super) mode: Mode,
    should_stop: &'a (dyn Fn() -> bool + Sync),
    stopping: bool,
    msg_tx: Sender<Msg>,
    msg_rx: Receiver<Msg>,
    /// One message is one set of jobs the gate thread takes together.
    gate_tx: Sender<Vec<GateJob>>,
    pub(super) parked: HashMap<String, ProviderKey>,
    pub(super) gating_in_flight: HashSet<String>,
    pub(super) state: LoopState,
    pub(super) summary: RunSummary,
}

impl<'a> Scheduler<'a> {
    pub(super) fn is_stopping(&mut self) -> bool {
        if !self.stopping && (self.should_stop)() {
            self.stopping = true;
        }
        self.stopping
    }

    fn drive<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        hooks: &Hooks<'scope>,
        resumed: Vec<String>,
    ) -> PortResult<()>
    where
        'a: 'scope,
    {
        let fresh = self.fetch_base();
        self.sweep_review(fresh)?;
        // Only against a freshly fetched base: a stale one finds nothing new.
        if fresh {
            self.sweep_landed()?;
        }
        self.state.last_review_sweep = Some(Instant::now());
        self.state.last_review_sweep_now = Some(self.deps.now());
        if !self.is_stopping() {
            self.queue_gating_tasks(resumed)?;
        }
        let closed = || PortError::Io("factory message channel closed".to_string());
        loop {
            // A deadline can pass while the loop waits for any message, not
            // only on the idle-slot timeout: un-park its task either way.
            self.expire_waits();
            let frozen = is_repo_frozen(
                &*self.deps.store,
                &self.deps.settings.repo_root,
                self.deps.now(),
            )?;
            let gate = if frozen {
                CostGate::Allow
            } else {
                self.cost_gate()?
            };
            let frozen = frozen || gate == CostGate::Frozen;
            let paused = gate == CostGate::Paused;
            let halted = self.summary.halted.is_some();
            let stopping = self.is_stopping();
            let abort_retries = stopping || frozen || halted || paused;
            self.dispatch_due_gate_retries(abort_retries)?;
            if !frozen && !halted && !paused && !stopping {
                super::conflict_wait::hold_unmoved_conflicts(self.deps)?;
                let _woken = self
                    .deps
                    .store
                    .wake_due_blocked_tasks(&self.deps.settings.repo_root, self.deps.now())?;
                if matches!(self.mode, Mode::Auto | Mode::Drain) {
                    self.poll_gating()?;
                }
                // Before anything is started: work a chat session merged
                // meanwhile must not be picked up again.
                self.maybe_sweep_landed()?;
                // Plan v2 item 7: due merge retries run while other tasks
                // work too, on their own thread (b168).
                self.busy_sweep_review(scope)?;
                self.start_jobs(scope)?;
                self.start_adopt_job(scope, hooks.reap)?;
            }
            let coding_limit = self.coding_parallel_limit();
            let aux_limit = self.aux_parallel_limit();
            let pending_gate_retries = !abort_retries && !self.state.gate_retry_after.is_empty();
            if self.state.total_active() > 0 || self.state.in_gate > 0 || pending_gate_retries {
                let poll_for_work = pending_gate_retries
                    || self.mode == Mode::Auto
                    || (self.mode == Mode::Drain && !self.state.jobs.is_empty());
                let msg = if poll_for_work
                    && !frozen
                    && !halted
                    && !stopping
                    && (pending_gate_retries
                        || self.state.coding_active < coding_limit
                        || self.state.aux_active < aux_limit)
                {
                    match self.msg_rx.recv_timeout(self.next_wake_duration()) {
                        Ok(msg) => Some(msg),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Err(closed()),
                    }
                } else {
                    Some(self.msg_rx.recv().map_err(|_| closed())?)
                };
                match msg {
                    Some(Msg::Worker(lane, outcome)) => {
                        self.state.cost_checked_at = None;
                        if matches!(
                            outcome.next,
                            worker::Next::Gate(_)
                                | worker::Next::GateAudited(..)
                                | worker::Next::Unblock { .. }
                                | worker::Next::Ready
                                | worker::Next::Blocked
                                | worker::Next::DualReviewPartial { .. }
                                | worker::Next::PlanChallengerPartial { .. }
                        ) {
                            self.state
                                .restarts
                                .remove(&(outcome.task_id.clone(), outcome.provider.clone()));
                        }
                        self.handle_worker(lane, outcome)?;
                    }
                    Some(Msg::Adopt(done)) => {
                        self.finish_adopt_job(done);
                    }
                    Some(Msg::MergeRetry(done)) => {
                        self.finish_merge_retry_job(done);
                    }
                    Some(Msg::Gate(job, resolution)) => {
                        if matches!(resolution, Ok(Resolution::Settled(_))) {
                            self.clear_restarts_for_task(&job.task_id);
                        }
                        self.handle_gate(job, resolution)?;
                    }
                    None => {}
                }
                continue;
            }
            let stopping = self.is_stopping();
            self.summary.frozen = frozen;
            self.summary.cost_paused = paused;
            let board = self.load_tick_board()?;
            let capped = !board.candidates.is_empty()
                && self
                    .review_cap()
                    .is_some_and(|cap| board.open_review >= cap);
            let parked = self
                .parked
                .keys()
                .filter(|id| !board.candidates.iter().any(|t| t.id == **id))
                .count();
            let waiting = if paused || frozen {
                0
            } else {
                self.state.jobs.len()
                    + parked
                    + if capped || self.summary.proof_device_paused || self.summary.disk_paused {
                        0
                    } else {
                        board.candidates.len()
                    }
            };
            if !halted && !stopping {
                self.summary.waiting_for_account = u32::try_from(waiting).unwrap_or(u32::MAX);
            }
            if frozen
                || halted
                || stopping
                || matches!(self.mode, Mode::Once | Mode::Drain)
                || !(hooks.idle)()
            {
                return Ok(());
            }
            let now = self.deps.now();
            let unpark: Vec<(String, ProviderKey)> = self
                .parked
                .iter()
                .filter(|(id, provider)| {
                    !self
                        .state
                        .task_wait_until
                        .get(*id)
                        .is_some_and(|&u| u > now)
                        && !self.is_cooling_down(provider)
                })
                .map(|(id, p)| (id.clone(), p.clone()))
                .collect();
            for (id, provider) in unpark {
                self.parked.remove(&id);
                self.state.restarts.remove(&(id, provider));
            }
            super::conflict_wait::hold_unmoved_conflicts(self.deps)?;
            let _woken = self
                .deps
                .store
                .wake_due_blocked_tasks(&self.deps.settings.repo_root, self.deps.now())?;
            if self
                .state
                .last_review_sweep
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(30))
            {
                self.sweep_review(false)?;
                self.state.last_review_sweep = Some(Instant::now());
                self.state.last_review_sweep_now = Some(self.deps.now());
            }
            let cpus = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
            let _ = crate::throttle::slots::reap_dead_system_slots(
                &self.deps.settings.data_dir,
                crate::throttle::slots::ceiling(0, cpus).max(16),
            );
            if self.mode == Mode::Auto
                && self
                    .state
                    .last_disk_sweep
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(300))
                && !self.deps.settings.data_dir.as_os_str().is_empty()
                && self.deps.settings.data_dir.join("aaf.db").is_file()
            {
                let worktrees_dir = if self.deps.settings.worktrees_dir.as_os_str().is_empty() {
                    self.deps.settings.data_dir.join("worktrees")
                } else {
                    self.deps.settings.worktrees_dir.clone()
                };
                let _ = crate::gc::active_disk_guard_sweep(
                    std::path::Path::new(&self.deps.settings.repo_root),
                    &self.deps.settings.data_dir,
                    &worktrees_dir,
                    self.deps.now(),
                );
                self.state.last_disk_sweep = Some(Instant::now());
            }
        }
    }

    pub(super) fn queue_gating_task(&mut self, task_id: String) -> PortResult<()> {
        self.queue_gating_tasks(vec![task_id])
    }

    /// Hands `Gating` tasks to the gate thread as one round, so they are
    /// batched together instead of split by when the gate thread wakes up.
    pub(super) fn queue_gating_tasks(&mut self, task_ids: Vec<String>) -> PortResult<()> {
        let mut jobs = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            match self.deps.git.task_worktree(&task_id) {
                Ok(worktree) => jobs.push(GateJob {
                    task_id,
                    worktree,
                    audited: false,
                    cached_receipt: None,
                }),
                Err(err) => {
                    let outcome = worker::block_infra(self.deps, &task_id, &err.to_string());
                    self.summary.errors.extend(outcome.error);
                    self.summary.blocked.push(task_id);
                }
            }
        }
        self.queue_gates(jobs)
    }

    pub(super) fn review_cap(&self) -> Option<usize> {
        (!self.deps.settings.effective_land().auto_lands()
            && self.deps.settings.repo.run.max_open_review > 0)
            .then_some(self.deps.settings.repo.run.max_open_review as usize)
    }

    /// Single-snapshot board view: ready candidates (deps Done, priority + critical
    /// path order), open-review count, and active (`Running | Gating`) scopes.
    pub(super) fn load_tick_board(&mut self) -> PortResult<TickBoard> {
        self.expire_waits();
        let now = self.deps.now();
        let stopping = self.is_stopping();
        let store = &*self.deps.store;
        let can_settle = self.summary.halted.is_none()
            && !stopping
            && !is_repo_frozen(store, &self.deps.settings.repo_root, now)?;
        let repo = Some(self.deps.settings.repo_root.as_str());
        loop {
            let all_tasks = store.list_tasks(repo, None)?;
            let all_deps = store.all_deps()?;
            let (open_review, active_scopes) = schedule_order::open_review_and_scopes(&all_tasks);
            let mut ready: Vec<Task> = all_tasks
                .iter()
                .filter(|t| t.state == TaskState::Ready)
                .cloned()
                .collect();
            schedule_order::sort_ready_by_priority_and_critical_path(&mut ready, &all_deps);
            self.summary.blocked_upstream =
                schedule_order::blocked_upstream_tasks(&ready, &all_tasks, &all_deps);
            let states: HashMap<&str, TaskState> =
                all_tasks.iter().map(|t| (t.id.as_str(), t.state)).collect();
            let deps_map = schedule_order::deps_by_task(&all_deps);
            let dep_done = |d: &str| {
                states.get(d).copied().map_or_else(
                    || store.get_task(d).is_ok_and(|t| t.state == TaskState::Done),
                    |s| s == TaskState::Done,
                )
            };
            let (mut candidates, mut settled_parent, mut has_review_dep_waiter) =
                (Vec::new(), false, false);
            for task in ready {
                let waiting = self
                    .state
                    .task_wait_until
                    .get(&task.id)
                    .is_some_and(|&u| u > now);
                if (self.mode == Mode::Once && self.state.started.contains(&task.id))
                    || self.parked.contains_key(&task.id)
                    || self.state.in_flight_tasks.contains_key(&task.id)
                    || self.gating_in_flight.contains(&task.id)
                    || waiting
                {
                    continue;
                }
                if let Some(ds) = deps_map.get(task.id.as_str())
                    && ds.iter().any(|d| !dep_done(d))
                {
                    if ds
                        .iter()
                        .any(|&d| states.get(d).copied() == Some(TaskState::Review))
                    {
                        has_review_dep_waiter = true;
                    }
                    continue;
                }
                if can_settle && self.try_auto_complete_split_parent(&task)? {
                    settled_parent = true;
                    continue;
                }
                candidates.push(task);
            }
            if !settled_parent {
                return Ok(TickBoard {
                    candidates,
                    open_review,
                    active_scopes,
                    has_review_dep_waiter,
                });
            }
        }
    }

    pub(super) fn queue_gate(&mut self, job: GateJob) -> PortResult<()> {
        self.queue_gates(vec![job])
    }

    fn queue_gates(&mut self, jobs: Vec<GateJob>) -> PortResult<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        // b178: a gate round cuts a batch tree; on a full disk `--auto`
        // holds it (no retry spent) until the pause is over. `--once` and
        // `--drain` must end, so they run it (a full disk is then an infra
        // block that comes back).
        if self.mode == Mode::Auto && self.disk_paused(self.deps.now())? {
            let at = Instant::now() + super::disk_pause::GATE_RECHECK;
            for job in jobs {
                self.gating_in_flight.insert(job.task_id.clone());
                self.state
                    .gate_retry_after
                    .insert(job.task_id.clone(), (at, job));
            }
            return Ok(());
        }
        let ids: Vec<String> = jobs.iter().map(|job| job.task_id.clone()).collect();
        self.gating_in_flight.extend(ids.iter().cloned());
        self.state.in_gate += ids.len();
        if self.gate_tx.send(jobs).is_err() {
            for id in &ids {
                self.gating_in_flight.remove(id);
            }
            self.state.in_gate -= ids.len();
            return Err(PortError::Io("the gate thread is gone".to_string()));
        }
        Ok(())
    }

    pub(super) fn requeue_if_ready(&mut self, task_id: String, state: TaskState) {
        if state == TaskState::Ready && !self.summary.requeued.contains(&task_id) {
            self.summary.requeued.push(task_id);
        }
    }
}
