//! What the scheduler does with the outcome of a worker and the verdict of
//! the gate thread, and the gate thread itself.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::Scope;
use std::time::Duration;

use aaf_domain::blocked::BlockedReason;
use aaf_domain::budget::{BudgetCheck, RootBudget};
use aaf_domain::event::EventKind;
use aaf_domain::pipeline::PlanContract;
use aaf_domain::ports::{PortError, PortResult};
use aaf_domain::task::{Task, TaskState};
use serde_json::json;

use super::dispatch::WorkerLane;
use super::{GateStats, Msg, Scheduler, TickBoard, judge_round};
use crate::factory::finish::Resolution;
use crate::factory::ports::{AccountPool, Purpose};
use crate::factory::stage_router::{ProviderKey, StageRouter};
use crate::factory::worker::{self, GateJob, Job, Next, Outcome};
use crate::factory::{Deps, plan_job, schedule_order, unblock};
use crate::plan_debate::PLAN_DEBATE_STALLED_PREFIX;
use crate::plan_debate::state::{DebateNext, DebateRole};

impl Scheduler<'_> {
    pub(in crate::factory) fn provider_key_for(&self, is_audit: bool) -> ProviderKey {
        if is_audit {
            self.audit
                .map(|a| ProviderKey::from_executor(&a.provider))
                .unwrap_or_else(|| {
                    ProviderKey::from_executor(&self.deps.settings.repo.run.executor)
                })
        } else {
            self.router
                .map(StageRouter::default_provider_key)
                .unwrap_or_else(|| {
                    ProviderKey::from_executor(&self.deps.settings.repo.run.executor)
                })
        }
    }

    pub(in crate::factory) fn pool_for_provider(
        &self,
        provider: &ProviderKey,
        is_audit: bool,
    ) -> Arc<dyn AccountPool> {
        if is_audit
            && let Some(backend) = self.audit
            && ProviderKey::from_executor(&backend.provider) == *provider
        {
            return Arc::clone(&backend.accounts);
        }
        if let Some(router) = self.router
            && let Some(pool) = router.pool_for(provider)
        {
            return pool;
        }
        match (is_audit, self.audit) {
            (true, Some(backend)) => Arc::clone(&backend.accounts),
            _ => Arc::clone(&self.deps.accounts),
        }
    }

    pub(super) fn clear_gating(&mut self, task_id: &str) {
        self.gating_in_flight.remove(task_id);
        self.state.gate_retries.remove(task_id);
        self.state.gate_transient_retries.remove(task_id);
        self.state.gate_slot_retries.remove(task_id);
        self.state.gate_proof_device_retries.remove(task_id);
        self.state.gate_retry_after.remove(task_id);
        self.state.pre_audits.remove(task_id);
    }

    pub(super) fn handle_worker(
        &mut self,
        lane: WorkerLane,
        mut outcome: Outcome,
    ) -> PortResult<()> {
        match lane {
            WorkerLane::Coding => self.state.coding_active -= 1,
            WorkerLane::Aux => self.state.aux_active -= 1,
        }
        if let Some(count) = self.state.in_flight_tasks.get_mut(&outcome.task_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.state.in_flight_tasks.remove(&outcome.task_id);
            }
        }
        self.summary.errors.extend(outcome.error.take());
        if self
            .state
            .dual_review_in_flight
            .contains_key(&outcome.task_id)
        {
            return self.handle_dual_sibling_outcome(outcome);
        }
        if self
            .state
            .plan_debate_in_flight
            .contains_key(&outcome.task_id)
        {
            return self.handle_plan_challenger_sibling_outcome(outcome);
        }
        if !matches!(
            outcome.next,
            Next::Gate(_)
                | Next::GateAudited(..)
                | Next::Unblock { .. }
                | Next::SwitchJob(_)
                | Next::RetryAudit(_)
        ) {
            self.gating_in_flight.remove(&outcome.task_id);
        }
        if !matches!(outcome.next, Next::GateAudited(..) | Next::SwitchJob(_)) {
            self.state.pre_audits.remove(&outcome.task_id);
        }
        let stopping = self.is_stopping();
        match outcome.next {
            Next::Gate(job) => {
                self.state.clear_retry_counters(&outcome.task_id);
                if stopping {
                    self.clear_gating(&outcome.task_id);
                } else {
                    self.queue_gate(job)?;
                }
            }
            Next::GateAudited(job, pre) => {
                self.state.clear_retry_counters(&outcome.task_id);
                if stopping {
                    self.clear_gating(&outcome.task_id);
                } else {
                    self.state.pre_audits.insert(outcome.task_id.clone(), pre);
                    self.queue_gate(job)?;
                }
            }
            Next::Unblock {
                task_id,
                worktree,
                signal,
            } => {
                self.state.clear_retry_counters(&task_id);
                if stopping {
                    self.clear_gating(&task_id);
                } else {
                    self.state.jobs.push_front(Job::Unblock {
                        job: GateJob {
                            task_id,
                            worktree,
                            audited: false,
                            cached_receipt: None,
                        },
                        signal,
                        needs_account: false,
                    });
                }
            }
            Next::Ready => {
                self.state.clear_retry_counters(&outcome.task_id);
                self.summary.requeued.push(outcome.task_id);
            }
            Next::Switch => {
                if stopping {
                    let state = self.deps.store.get_task(&outcome.task_id)?.state;
                    if state == TaskState::Gating {
                        self.clear_gating(&outcome.task_id);
                    } else {
                        self.requeue_if_ready(outcome.task_id, state);
                    }
                } else {
                    self.handle_switch(outcome.task_id, outcome.provider)?;
                }
            }
            Next::SwitchJob(job) => {
                if stopping {
                    let state = self.deps.store.get_task(&outcome.task_id)?.state;
                    self.clear_gating(&outcome.task_id);
                    self.requeue_if_ready(outcome.task_id, state);
                } else {
                    self.handle_switch_job(outcome.task_id, outcome.provider, *job)?;
                }
            }
            Next::RetryAudit(job) => {
                if stopping {
                    self.clear_gating(&outcome.task_id);
                } else {
                    self.state.jobs.push_back(*job);
                }
            }
            Next::Wait { until } => self.handle_wait(outcome.task_id, outcome.provider, until)?,
            Next::RetryAfter {
                until,
                attempt,
                detail,
                oauth_refreshed,
            } => self.handle_retry_after(
                outcome.task_id,
                outcome.provider,
                until,
                attempt,
                detail,
                oauth_refreshed,
            )?,
            Next::Halt(why) => {
                let state = self.deps.store.get_task(&outcome.task_id)?.state;
                self.record_halt(&outcome.task_id, why);
                self.requeue_if_ready(outcome.task_id, state);
            }
            Next::Blocked => {
                self.state.clear_retry_counters(&outcome.task_id);
                self.summary.blocked.push(outcome.task_id);
            }
            Next::DualReviewPartial { .. } | Next::PlanChallengerPartial { .. } => {}
        }
        Ok(())
    }

    pub(super) fn handle_gate(
        &mut self,
        job: GateJob,
        resolution: Result<Resolution, String>,
    ) -> PortResult<()> {
        self.state.in_gate -= 1;
        let stopping = self.is_stopping();
        match resolution {
            Ok(Resolution::Settled(state)) => {
                self.clear_gating(&job.task_id);
                self.state.clear_retry_counters(&job.task_id);
                match state {
                    TaskState::Done => self.summary.done.push(job.task_id),
                    TaskState::Review => self.summary.review.push(job.task_id),
                    // A gate never settles an Adopting task (the adopt lane owns it): count nothing.
                    TaskState::Adopting => {}
                    _ => self.summary.blocked.push(job.task_id),
                }
            }
            Ok(Resolution::NeedsAudit { lock_fp }) => {
                self.state.pre_audits.remove(&job.task_id);
                if stopping {
                    self.clear_gating(&job.task_id);
                } else {
                    self.state.jobs.push_back(Job::Audit { job, lock_fp });
                }
            }
            Ok(Resolution::NeedsPostAudit { receipt }) => {
                let pre_audit = self.state.pre_audits.remove(&job.task_id);
                if stopping {
                    self.clear_gating(&job.task_id);
                } else if self.deps.settings.repo.cross_audit.dual_review {
                    // §D.4.1: PreGateAudit never bypasses Dual-Review.
                    self.start_dual_review(job, receipt)?;
                } else {
                    self.state.jobs.push_back(Job::PostAudit {
                        job,
                        receipt,
                        pre_audit,
                    });
                }
            }
            Ok(Resolution::Failed(signal)) => {
                self.state.pre_audits.remove(&job.task_id);
                if stopping {
                    self.clear_gating(&job.task_id);
                } else {
                    self.state.jobs.push_front(Job::Unblock {
                        job,
                        signal,
                        needs_account: false,
                    });
                }
            }
            Ok(Resolution::Retry(kind)) => {
                if stopping {
                    self.clear_gating(&job.task_id);
                } else {
                    self.handle_gate_retry(job, kind)?;
                }
            }
            Err(error) => {
                self.clear_gating(&job.task_id);
                let outcome = worker::block_infra(self.deps, &job.task_id, &error);
                self.summary.errors.extend(outcome.error);
                self.summary.blocked.push(job.task_id);
            }
        }
        Ok(())
    }

    /// Blocks `task` on the scheduler thread when its root budget is exhausted
    /// before dispatching a Plan Debate turn (R3-CONC-4), preventing worker-level
    /// double-freeze races.
    pub(super) fn block_budget_exceeded(
        &mut self,
        task: &Task,
        budget: &RootBudget,
    ) -> PortResult<()> {
        let detail = format!(
            "root budget exceeded (tokens {}/{}, wall {}s/{}s, cycles {}/{})",
            budget.tokens_used,
            budget.token_limit,
            budget.wall_secs_used,
            budget.wall_secs_limit,
            budget.cycles_used,
            budget.cycles_limit,
        );
        if !budget.frozen {
            self.deps.store.set_frozen(&task.root_id, true)?;
            self.deps.emit(
                EventKind::BudgetFrozen,
                &task.root_id,
                json!({ "root_id": task.root_id, "why": detail }),
            )?;
        }
        let reason = BlockedReason::BudgetExceeded {
            detail: detail.clone(),
        };
        self.deps
            .move_to(&task.id, TaskState::Blocked, Some(&reason), &detail)?;
        if !budget.frozen {
            unblock::ladder(self.deps).record_distinct_repo_root_result(
                &self.deps.settings.repo_root,
                &task.root_id,
                false,
            )?;
        }
        self.summary.blocked.push(task.id.clone());
        Ok(())
    }

    /// Computes how long `Scheduler::drive` waits before waking an idle slot in
    /// `Mode::Auto`, bounded to `[200ms, 5s]`.
    pub(super) fn next_wake_duration(&self) -> Duration {
        const MIN_WAKE: Duration = Duration::from_millis(200);
        const MAX_WAKE: Duration = Duration::from_secs(5);
        let now = self.deps.now();
        let earliest = self
            .state
            .task_wait_until
            .values()
            .copied()
            .chain(self.state.default_wait_until.values().copied())
            .min();
        let mut wake = match earliest {
            Some(deadline) => {
                let secs = deadline.saturating_sub(now);
                if secs <= 0 {
                    MIN_WAKE
                } else {
                    Duration::from_secs(u64::try_from(secs).unwrap_or(5)).clamp(MIN_WAKE, MAX_WAKE)
                }
            }
            None => MAX_WAKE,
        };
        if let Some(earliest_retry) = self
            .state
            .gate_retry_after
            .values()
            .map(|(at, _)| *at)
            .min()
        {
            let rem = earliest_retry
                .saturating_duration_since(std::time::Instant::now())
                .clamp(MIN_WAKE, MAX_WAKE);
            wake = wake.min(rem);
        }
        wake
    }
}

impl<'a> Scheduler<'a> {
    pub(super) fn try_start_board_candidate<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        board: &mut TickBoard,
        exhausted: &mut HashSet<ProviderKey>,
        proof_device_paused: bool,
    ) -> PortResult<bool>
    where
        'a: 'scope,
    {
        let mut idx = 0;
        while idx < board.candidates.len() {
            let overlaps = board
                .active_scopes
                .iter()
                .any(|s| schedule_order::scopes_overlap(&board.candidates[idx].scope_paths, s));
            if overlaps {
                idx += 1;
                continue;
            }
            let debate_step =
                plan_job::next_debate_step_for_task(self.deps, &board.candidates[idx])?;
            match debate_step {
                Some(DebateNext::Stalled { reason }) => {
                    let task = board.candidates.remove(idx);
                    unblock::block_untried(
                        self.deps,
                        &task.id,
                        &format!("{PLAN_DEBATE_STALLED_PREFIX} {reason}"),
                    )?;
                    self.summary.blocked.push(task.id);
                    continue;
                }
                Some(DebateNext::RunAuthor { round }) => {
                    let resolved = match self.router {
                        Some(r) => r.resolve_plan_author(&self.deps.settings.repo),
                        None => Err(PortError::Invalid(
                            "plan debate is enabled, but no StageRouter was configured".to_string(),
                        )),
                    };
                    let target = match resolved {
                        Ok(t) => t,
                        Err(err) => {
                            let task = board.candidates.remove(idx);
                            let out = worker::block_infra(self.deps, &task.id, &err.to_string());
                            self.summary.errors.extend(out.error);
                            self.summary.blocked.push(task.id);
                            continue;
                        }
                    };
                    if exhausted.contains(&target.provider_key) {
                        idx += 1;
                        continue;
                    }
                    let budget = worker::ensure_budget(self.deps, &board.candidates[idx].root_id)?;
                    if budget.check() != BudgetCheck::Ok {
                        let task = board.candidates.remove(idx);
                        self.block_budget_exceeded(&task, &budget)?;
                        if crate::factory::is_repo_frozen(
                            &*self.deps.store,
                            &self.deps.settings.repo_root,
                            self.deps.now(),
                        )? {
                            return Ok(false);
                        }
                        continue;
                    }
                    let Some(grant) = target
                        .accounts
                        .acquire_for(&board.candidates[idx].id, Purpose::Work)?
                    else {
                        exhausted.insert(target.provider_key.clone());
                        idx += 1;
                        continue;
                    };
                    let provider = target.provider_key.clone();
                    let task = board.candidates.remove(idx);
                    self.deps
                        .move_to(&task.id, TaskState::Running, None, "plan debate turn")?;
                    board.open_review += 1;
                    if !task.scope_paths.is_empty() {
                        board.active_scopes.push(task.scope_paths);
                    }
                    self.parked.remove(&task.id);
                    self.summary.requeued.retain(|id| id != &task.id);
                    self.spawn_worker(
                        scope,
                        WorkerLane::Coding,
                        Job::PlanTurn {
                            task_id: task.id,
                            role: DebateRole::Author,
                            round,
                            challenger_id: None,
                        },
                        provider,
                        Some(grant),
                        false,
                    );
                    return Ok(true);
                }
                Some(DebateNext::RunChallenger { round }) => {
                    let snap = plan_job::load_snapshot(self.deps, &board.candidates[idx].id)?;
                    let resolved = match self.router {
                        Some(r) => r.resolve_plan_challengers_for_repo(
                            &board.candidates[idx],
                            snap.latest_plan.as_ref(),
                            &self.deps.settings.repo,
                            snap.had_multi_challenger,
                            Some(std::path::Path::new(&self.deps.settings.repo_root)),
                        ),
                        None => Err(PortError::Invalid(
                            "plan debate is enabled, but no StageRouter was configured".to_string(),
                        )),
                    };
                    let targets = match resolved {
                        Ok(ts) if !ts.is_empty() => ts,
                        Ok(_) => {
                            let task = board.candidates.remove(idx);
                            let out = worker::block_infra(
                                self.deps,
                                &task.id,
                                "pipeline.plan_challenger is not configured for plan debate",
                            );
                            self.summary.errors.extend(out.error);
                            self.summary.blocked.push(task.id);
                            continue;
                        }
                        Err(err) => {
                            let task = board.candidates.remove(idx);
                            let out = worker::block_infra(self.deps, &task.id, &err.to_string());
                            self.summary.errors.extend(out.error);
                            self.summary.blocked.push(task.id);
                            continue;
                        }
                    };
                    let budget = worker::ensure_budget(self.deps, &board.candidates[idx].root_id)?;
                    if budget.check() != BudgetCheck::Ok {
                        let task = board.candidates.remove(idx);
                        self.block_budget_exceeded(&task, &budget)?;
                        if crate::factory::is_repo_frozen(
                            &*self.deps.store,
                            &self.deps.settings.repo_root,
                            self.deps.now(),
                        )? {
                            return Ok(false);
                        }
                        continue;
                    }
                    if targets.len() > 1 {
                        let Some(plan) = snap.latest_plan else {
                            let task = board.candidates.remove(idx);
                            let out = worker::block_infra(
                                self.deps,
                                &task.id,
                                "parallel challenger requires a prior author plan",
                            );
                            self.summary.errors.extend(out.error);
                            self.summary.blocked.push(task.id);
                            continue;
                        };
                        let plan_hash = snap.latest_plan_hash.unwrap_or_else(|| {
                            crate::plan_debate::schema::canonical_plan_hash(&plan)
                        });
                        let specs = targets
                            .into_iter()
                            .map(|(cid, t)| {
                                (
                                    cid.to_string(),
                                    t.provider_key.clone(),
                                    Arc::clone(&t.accounts),
                                )
                            })
                            .collect();
                        if self.start_parallel_plan_challengers(
                            scope,
                            board,
                            idx,
                            round,
                            plan,
                            plan_hash,
                            specs,
                            snap.round_partial_critiques,
                            exhausted,
                        )? {
                            return Ok(true);
                        }
                        idx += 1;
                        continue;
                    }
                    let (cid, target) = targets[0];
                    if exhausted.contains(&target.provider_key) {
                        idx += 1;
                        continue;
                    }
                    let Some(grant) = target
                        .accounts
                        .acquire_for(&board.candidates[idx].id, Purpose::Work)?
                    else {
                        exhausted.insert(target.provider_key.clone());
                        idx += 1;
                        continue;
                    };
                    let provider = target.provider_key.clone();
                    let challenger_id = Some(cid.to_string());
                    let task = board.candidates.remove(idx);
                    self.deps
                        .move_to(&task.id, TaskState::Running, None, "plan debate turn")?;
                    board.open_review += 1;
                    if !task.scope_paths.is_empty() {
                        board.active_scopes.push(task.scope_paths);
                    }
                    self.parked.remove(&task.id);
                    self.summary.requeued.retain(|id| id != &task.id);
                    self.spawn_worker(
                        scope,
                        WorkerLane::Coding,
                        Job::PlanTurn {
                            task_id: task.id,
                            role: DebateRole::Challenger,
                            round,
                            challenger_id,
                        },
                        provider,
                        Some(grant),
                        false,
                    );
                    return Ok(true);
                }
                Some(DebateNext::Converged { plan, .. }) => {
                    if !proof_device_paused
                        && self.try_start_agent(scope, board, idx, Some(&plan), exhausted)?
                    {
                        return Ok(true);
                    }
                    idx += 1;
                }
                None => {
                    if !proof_device_paused {
                        let latest = if self.router.is_some() {
                            plan_job::latest_converged_plan(self.deps, &board.candidates[idx].id)?
                                .map(|(p, _)| p)
                        } else {
                            None
                        };
                        if self.try_start_agent(scope, board, idx, latest.as_ref(), exhausted)? {
                            return Ok(true);
                        }
                    }
                    idx += 1;
                }
            }
        }
        Ok(false)
    }

    fn try_start_agent<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        board: &mut TickBoard,
        idx: usize,
        plan: Option<&PlanContract>,
        exhausted: &mut HashSet<ProviderKey>,
    ) -> PortResult<bool>
    where
        'a: 'scope,
    {
        let task = &board.candidates[idx];
        let (provider, pool) = if let Some(router) = self.router {
            let (target, _, _) = router.resolve_implementer_for_repo(
                task,
                plan,
                &self.deps.settings.repo,
                Some(std::path::Path::new(&self.deps.settings.repo_root)),
            );
            (target.provider_key.clone(), Arc::clone(&target.accounts))
        } else {
            (
                self.provider_key_for(false),
                Arc::clone(&self.deps.accounts),
            )
        };
        if exhausted.contains(&provider) {
            return Ok(false);
        }
        let Some(grant) = pool.acquire_for(&task.id, Purpose::Work)? else {
            exhausted.insert(provider);
            return Ok(false);
        };
        let task = board.candidates.remove(idx);
        self.deps
            .move_to(&task.id, TaskState::Running, None, "picked by aaf run")?;
        board.open_review += 1;
        if !task.scope_paths.is_empty() {
            board.active_scopes.push(task.scope_paths);
        }
        self.state.started.insert(task.id.clone());
        // The worker moves the task to `Gating` before its outcome is
        // handled: `poll_gating` must not queue a second gate for it.
        // `handle_worker` releases it for every non-gate outcome.
        self.gating_in_flight.insert(task.id.clone());
        self.parked.remove(&task.id);
        self.summary.requeued.retain(|id| id != &task.id);
        self.summary.agent_runs += 1;
        self.spawn_worker(
            scope,
            WorkerLane::Coding,
            Job::Agent { task_id: task.id },
            provider,
            Some(grant),
            false,
        );
        Ok(true)
    }
}

pub(super) fn gate_loop(
    deps: &Deps,
    queue: &Receiver<Vec<GateJob>>,
    tx: &Sender<Msg>,
    stats: &GateStats,
) {
    while let Ok(mut jobs) = queue.recv() {
        jobs.extend(queue.try_iter().flatten());
        let pending = Mutex::new(jobs.clone());
        let round = catch_unwind(AssertUnwindSafe(|| {
            judge_round(deps, jobs, stats, &|job, resolution| {
                if let Ok(mut pending) = pending.lock() {
                    pending.retain(|p| p.task_id != job.task_id);
                }
                let _ = tx.send(Msg::Gate(job, resolution));
            });
        }));
        if round.is_err() {
            let left = pending.lock().map(|mut p| std::mem::take(&mut *p));
            for job in left.unwrap_or_default() {
                let _ = tx.send(Msg::Gate(job, Err("the gate thread panicked".to_string())));
            }
        }
    }
}
