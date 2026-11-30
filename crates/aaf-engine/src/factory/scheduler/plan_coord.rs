//! Parallel Tri-Party Plan Debate challenger coordination on the scheduler
//! thread, reusing [`DeferredSiblingOutcome`] and [`dual_audit::merge_deferred_outcome`]
//! so multi-challenger rounds execute concurrently across distinct providers
//! with atomic `Running -> Ready/Blocked` completion.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::thread::Scope;

use aaf_domain::pipeline::{PlanContract, PlanCritique};
use aaf_domain::ports::{PortError, PortResult};
use aaf_domain::task::{Task, TaskState};

use super::dispatch::WorkerLane;
use super::{Scheduler, TickBoard};
use crate::factory::dual_audit::{self, DeferredSiblingOutcome};
use crate::factory::ports::{AccountPool, Grant, Purpose};
use crate::factory::stage_router::{ProviderKey, StageRouter};
use crate::factory::worker::{self, Job, Next, Outcome, PlanChallengerPartialOutcome};
use crate::factory::{Deps, plan_job};

/// Coordinator state tracking parallel Plan Debate challenger siblings for one
/// `Running` task.
pub(crate) struct PlanChallengerCoord {
    pub round: u32,
    pub plan: Box<PlanContract>,
    pub plan_hash: String,
    pub in_flight: usize,
    pub aborted: bool,
    pub deferred_outcome: Option<DeferredSiblingOutcome>,
    pub critiques: Vec<(String, String, PlanCritique)>,
    pub failed_errors: Vec<(String, Option<String>, String)>,
}

fn missing_challenger_err(id: &str) -> PortError {
    PortError::Invalid(format!(
        "plan challenger {id:?} is not configured in StageRouter"
    ))
}

/// Executes [`Job::PlanChallengerTurn`] on a worker thread, wrapping
/// [`Next::Switch`] back into [`Next::SwitchJob`].
pub(crate) fn run_plan_challenger_job(
    deps: &Deps,
    router: Option<&StageRouter>,
    job: Job,
    grant: &Grant,
) -> PortResult<Next> {
    let Job::PlanChallengerTurn {
        task_id,
        round,
        challenger_id,
    } = job
    else {
        return Err(PortError::Invalid(
            "unexpected non-plan-challenger job".to_string(),
        ));
    };
    let target = router
        .and_then(|r| r.plan_challenger_by_id(&challenger_id))
        .ok_or_else(|| missing_challenger_err(&challenger_id))?;
    match plan_job::run_parallel_challenger_turn(
        deps,
        target,
        &task_id,
        &challenger_id,
        round,
        grant,
    )? {
        Next::Switch => Ok(Next::SwitchJob(Box::new(Job::PlanChallengerTurn {
            task_id,
            round,
            challenger_id,
        }))),
        other => Ok(other),
    }
}

fn purge_plan_challenger_turns(queue: &mut VecDeque<Job>, task_id: &str) -> usize {
    let before = queue.len();
    queue.retain(|j| !matches!(j, Job::PlanChallengerTurn { task_id: id, .. } if id == task_id));
    before.saturating_sub(queue.len())
}

fn exhausted_sibling(count: usize, provider: ProviderKey) -> DeferredSiblingOutcome {
    if count == 0 {
        DeferredSiblingOutcome::Wait {
            until: None,
            provider,
        }
    } else {
        DeferredSiblingOutcome::Switch { provider }
    }
}

impl<'a> Scheduler<'a> {
    /// Starts parallel Plan Debate challengers for `task` at `round`.
    ///
    /// Returns `Ok(false)` (leaving the task `Ready`) when challenger #0's
    /// provider (or any distinct sibling provider) is currently exhausted or
    /// unavailable so we never strand a task in `Running`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_parallel_plan_challengers<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
        board: &mut TickBoard,
        idx: usize,
        round: u32,
        plan: PlanContract,
        plan_hash: String,
        challengers: Vec<(String, ProviderKey, Arc<dyn AccountPool>)>,
        exhausted: &mut HashSet<ProviderKey>,
    ) -> PortResult<bool>
    where
        'a: 'scope,
    {
        let Some((first_id, first_prov, first_pool)) = challengers.first() else {
            return Ok(false);
        };
        if exhausted.contains(first_prov)
            || challengers
                .iter()
                .skip(1)
                .any(|(_, p, _)| p != first_prov && exhausted.contains(p))
        {
            return Ok(false);
        }
        let task_id = board.candidates[idx].id.clone();
        let Some(first_grant) = first_pool.acquire_for(&task_id, Purpose::Work)? else {
            exhausted.insert(first_prov.clone());
            return Ok(false);
        };
        let mut extra_grants: Vec<Option<Grant>> = Vec::with_capacity(challengers.len() - 1);
        for (_, prov, pool) in challengers.iter().skip(1) {
            if prov == first_prov {
                extra_grants.push(pool.acquire_for(&task_id, Purpose::Work)?);
            } else {
                match pool.acquire_for(&task_id, Purpose::Work)? {
                    Some(g) => extra_grants.push(Some(g)),
                    None => {
                        exhausted.insert(prov.clone());
                        drop(extra_grants);
                        drop(first_grant);
                        return Ok(false);
                    }
                }
            }
        }

        let task: Task = board.candidates.remove(idx);
        self.deps.move_to(
            &task.id,
            TaskState::Running,
            None,
            &format!("plan debate parallel challengers round {round}"),
        )?;
        board.open_review += 1;
        if !task.scope_paths.is_empty() {
            board.active_scopes.push(task.scope_paths);
        }
        self.parked.remove(&task.id);
        self.summary.requeued.retain(|id| id != &task.id);

        let coord = PlanChallengerCoord {
            round,
            plan: Box::new(plan),
            plan_hash,
            in_flight: challengers.len(),
            aborted: false,
            deferred_outcome: None,
            critiques: Vec::with_capacity(challengers.len()),
            failed_errors: Vec::new(),
        };
        self.state
            .plan_debate_in_flight
            .insert(task.id.clone(), coord);

        self.spawn_worker(
            scope,
            WorkerLane::Aux,
            Job::PlanChallengerTurn {
                task_id: task.id.clone(),
                round,
                challenger_id: first_id.clone(),
            },
            first_prov.clone(),
            Some(first_grant),
            false,
        );
        for ((cid, prov, _), grant_opt) in challengers.into_iter().skip(1).zip(extra_grants) {
            let job = Job::PlanChallengerTurn {
                task_id: task.id.clone(),
                round,
                challenger_id: cid,
            };
            if let Some(grant) = grant_opt {
                self.spawn_worker(scope, WorkerLane::Aux, job, prov, Some(grant), false);
            } else {
                self.state.jobs.push_back(job);
            }
        }
        Ok(true)
    }

    pub(super) fn abort_missing_plan_challenger(
        &mut self,
        task_id: String,
        message: &str,
        deferred: &mut VecDeque<Job>,
    ) -> PortResult<()> {
        let removed = purge_plan_challenger_turns(&mut self.state.jobs, &task_id)
            + purge_plan_challenger_turns(deferred, &task_id);
        let outcome = worker::block_infra(self.deps, &task_id, message);
        self.summary.errors.extend(outcome.error);
        let Some(coord) = self.state.plan_debate_in_flight.get_mut(&task_id) else {
            self.push_blocked_unique(task_id);
            return Ok(());
        };
        coord.in_flight = coord.in_flight.saturating_sub(1 + removed);
        coord.aborted = true;
        coord.deferred_outcome = Some(dual_audit::merge_deferred_outcome(
            coord.deferred_outcome.take(),
            DeferredSiblingOutcome::Blocked,
        ));
        if coord.in_flight == 0
            && let Some(coord) = self.state.plan_debate_in_flight.remove(&task_id)
            && let Some(def) = coord.deferred_outcome
        {
            self.apply_deferred_sibling_outcome(task_id, def);
        }
        Ok(())
    }

    /// Handles completion of one parallel [`Job::PlanChallengerTurn`] sibling.
    pub(super) fn handle_plan_challenger_sibling_outcome(
        &mut self,
        outcome: Outcome,
    ) -> PortResult<()> {
        let (task_id, provider) = (outcome.task_id, outcome.provider);
        let Some(aborted_before) = self.state.plan_debate_in_flight.get_mut(&task_id).map(|c| {
            c.in_flight = c.in_flight.saturating_sub(1);
            c.aborted
        }) else {
            return Ok(());
        };
        let non_partial = match outcome.next {
            Next::PlanChallengerPartial {
                challenger_id,
                outcome: PlanChallengerPartialOutcome::Critique { run_id, critique },
            } => {
                if let Some(coord) = self.state.plan_debate_in_flight.get_mut(&task_id) {
                    coord.critiques.retain(|(id, _, _)| id != &challenger_id);
                    coord.critiques.push((challenger_id, run_id, *critique));
                }
                None
            }
            Next::PlanChallengerPartial {
                challenger_id,
                outcome: PlanChallengerPartialOutcome::TurnFailed { run_id, error },
            } => {
                if let Some(coord) = self.state.plan_debate_in_flight.get_mut(&task_id) {
                    coord.failed_errors.push((challenger_id, run_id, error));
                }
                None
            }
            Next::SwitchJob(job) => match self
                .pool_for_provider(&provider, false)
                .provider_account_count()
            {
                Err(err) => {
                    let out = worker::block_infra(self.deps, &task_id, &err.to_string());
                    self.summary.errors.extend(out.error);
                    Some(DeferredSiblingOutcome::Blocked)
                }
                Ok(count) => {
                    if !aborted_before && !self.is_stopping() && count > 0 {
                        let restarts = self
                            .state
                            .restarts
                            .entry((task_id.clone(), provider.clone()))
                            .or_insert(0);
                        if *restarts < count {
                            *restarts += 1;
                            if let Some(coord) = self.state.plan_debate_in_flight.get_mut(&task_id)
                            {
                                coord.in_flight += 1;
                            }
                            self.state.jobs.push_back(*job);
                            return Ok(());
                        }
                    }
                    Some(exhausted_sibling(count, provider))
                }
            },
            Next::Halt(why) => Some(DeferredSiblingOutcome::Halt(why)),
            Next::Blocked => Some(DeferredSiblingOutcome::Blocked),
            Next::RetryAfter {
                until,
                attempt,
                detail,
                oauth_refreshed,
            } => Some(DeferredSiblingOutcome::RetryAfter {
                until,
                attempt,
                detail,
                provider,
                oauth_refreshed,
            }),
            Next::Wait { until } => Some(DeferredSiblingOutcome::Wait { until, provider }),
            Next::Switch => match self
                .pool_for_provider(&provider, false)
                .provider_account_count()
            {
                Ok(count) => Some(exhausted_sibling(count, provider)),
                Err(err) => {
                    let out = worker::block_infra(self.deps, &task_id, &err.to_string());
                    self.summary.errors.extend(out.error);
                    Some(DeferredSiblingOutcome::Blocked)
                }
            },
            _ => {
                let out = worker::block_infra(
                    self.deps,
                    &task_id,
                    "unexpected Next variant from plan debate challenger sibling",
                );
                self.summary.errors.extend(out.error);
                Some(DeferredSiblingOutcome::Blocked)
            }
        };
        if let Some(incoming) = non_partial {
            let removed = purge_plan_challenger_turns(&mut self.state.jobs, &task_id);
            if let Some(coord) = self.state.plan_debate_in_flight.get_mut(&task_id) {
                coord.in_flight = coord.in_flight.saturating_sub(removed);
                coord.aborted = true;
                coord.deferred_outcome = Some(dual_audit::merge_deferred_outcome(
                    coord.deferred_outcome.take(),
                    incoming,
                ));
            }
        }
        if !self
            .state
            .plan_debate_in_flight
            .get(&task_id)
            .is_some_and(|c| c.in_flight == 0)
        {
            return Ok(());
        }
        let Some(coord) = self.state.plan_debate_in_flight.remove(&task_id) else {
            return Ok(());
        };
        if coord.aborted || self.summary.halted.is_some() || self.is_stopping() {
            if let Ok(task) = self.deps.store.get_task(&task_id)
                && task.state == TaskState::Running
                && !matches!(
                    coord.deferred_outcome,
                    Some(DeferredSiblingOutcome::Blocked)
                )
            {
                let _ = self.deps.move_to(
                    &task_id,
                    TaskState::Ready,
                    None,
                    "plan debate parallel challengers deferred",
                );
            }
            if let Some(deferred) = coord.deferred_outcome {
                self.apply_deferred_sibling_outcome(task_id, deferred);
            }
            return Ok(());
        }
        match plan_job::finalize_parallel_challengers(
            self.deps,
            &task_id,
            coord.round,
            &coord.plan,
            &coord.plan_hash,
            &coord.critiques,
            &coord.failed_errors,
        ) {
            Ok(Next::Ready) => {
                self.state.clear_retry_counters(&task_id);
                self.summary.requeued.push(task_id);
            }
            Ok(Next::Blocked) => {
                self.state.clear_retry_counters(&task_id);
                self.push_blocked_unique(task_id);
            }
            Ok(_) => {
                let out = worker::block_infra(
                    self.deps,
                    &task_id,
                    "unexpected Next variant from finalize_parallel_challengers",
                );
                self.summary.errors.extend(out.error);
                self.push_blocked_unique(task_id);
            }
            Err(err) => {
                let out = worker::block_infra(self.deps, &task_id, &err.to_string());
                self.summary.errors.extend(out.error);
                self.push_blocked_unique(task_id);
            }
        }
        Ok(())
    }
}
