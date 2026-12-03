//! Tiers T2..T5: decide the next unblock action and record it.
//!
//! The ladder never executes an action. Which tiers were already tried for a
//! failure is read back from marker lines in the task's `context_notes`, so
//! the decision survives a factory restart without extra storage.

mod repo_freeze;

use serde::Serialize;

use aaf_domain::blocked::{BlockedReason, UnblockAction, UnblockTier};
use aaf_domain::budget::{BudgetCheck, RootBudget, can_spawn_subtask};
use aaf_domain::config::UnblockerConfig;
use aaf_domain::event::{EventKind, FactoryEvent};
use aaf_domain::gate::Receipt;
use aaf_domain::ports::{
    BudgetStore, Clock, EventSink, KvStore, META_FACTORY_FROZEN, PortError, PortResult, TaskStore,
};
use aaf_domain::task::Task;

use super::classifier::{
    FailureSignal, budget_detail, classify, extract_gate_diagnostics, failure_digest,
    failure_error_count, one_line, truncate_chars,
};
use super::proposer::{SubtaskProposer, validate_plans};

pub use repo_freeze::{
    DEFAULT_REPO_FREEZE_THRESHOLD, MAX_REPO_PROBE_COUNT, PROOF_DEVICE_PAUSE_SECS,
    REPO_FREEZE_COOLDOWN_SECS, clear_proof_device_pause, is_proof_device_paused, is_repo_frozen,
    pause_proof_device, record_repo_root_result, repo_consecutive_fails_key, repo_frozen_key,
    repo_frozen_until_key, repo_no_change_roots_key, repo_probe_count_key,
    repo_proof_paused_until_key, try_begin_repo_probe, unfreeze_repo,
};

const NOTE_MAX_CHARS: usize = 300;
const MAX_T3_ATTEMPTS_ON_PROGRESS: usize = 2;
/// How much of the failure an escalation reason repeats.
const LAST_FAILURE_MAX_CHARS: usize = 200;
const TREE_NOTE_CHARS: usize = 16;

/// What a task can do after its account ran into a usage limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaRoute {
    /// Another account may take the task now.
    Switch,
    /// No other account may: the task waits for a cooldown to end.
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnblockDecision {
    pub tier: UnblockTier,
    pub reason: BlockedReason,
    pub action: UnblockAction,
}

pub struct Ladder<'a> {
    pub tasks: &'a dyn TaskStore,
    pub budgets: &'a dyn BudgetStore,
    pub kv: &'a dyn KvStore,
    pub events: &'a dyn EventSink,
    pub clock: &'a dyn Clock,
    pub cfg: &'a UnblockerConfig,
}

#[derive(Serialize)]
struct StepPayload<'a> {
    tier: &'static str,
    reason: &'a BlockedReason,
    action: &'a UnblockAction,
    digest: &'a str,
    cycle: u32,
}

enum WalkOutcome {
    Decision(UnblockTier, BlockedReason, UnblockAction),
    /// Proposer aborted due to infra/quota; never charge a cycle or emit T5Escalate.
    ProposerTransient(UnblockTier, BlockedReason, UnblockAction),
}

fn to_json<T: Serialize>(value: &T) -> PortResult<String> {
    serde_json::to_string(value).map_err(|e| PortError::Invalid(format!("event payload: {e}")))
}

/// Set once a root was charged a cycle for a flaky digest.
fn flaky_charged_key(root_id: &str, digest: &str) -> String {
    format!("unblock_flaky_charged:{root_id}:{digest}")
}

fn marker(tier: UnblockTier, digest: &str) -> String {
    format!("unblock[{}] digest={digest}", tier.as_str())
}

/// Noted when a CLEAR gate came after the task's last unblock step: the
/// failures its markers were made for are fixed, so the ladder starts over.
const LADDER_RESET_NOTE: &str = "ladder reset: a gate cleared after the last unblock step";

/// Where the current ladder episode starts in `context_notes`: after the
/// most recent human `rework:` / `unblocked:` note or CLEAR-gate reset.
fn episode_start(task: &Task) -> usize {
    task.context_notes
        .iter()
        .rposition(|n| {
            n.starts_with("rework:") || n.starts_with("unblocked:") || n == LADDER_RESET_NOTE
        })
        .map_or(0, |idx| idx + 1)
}

pub(crate) fn tried(task: &Task, tier: UnblockTier, digest: &str) -> bool {
    let marker = marker(tier, digest);
    task.context_notes[episode_start(task)..]
        .iter()
        .any(|n| n.starts_with(&marker))
}

/// What the unblocker notes when it rebases a merge conflict.
const REBASE_NOTE: &str = "rebase and re-gate";

/// True when an audit rework came after the ladder's last step: its findings
/// are still for the agent (b177 review 2, P2-4; review 3, P3-7), and an
/// audit rework writes no `rework:` note to reset the ladder with.
fn rework_pending(task: &Task) -> bool {
    let last_step = task
        .context_notes
        .iter()
        .rposition(|n| n.starts_with("unblock["));
    let last_rework = task
        .context_notes
        .iter()
        .rposition(|n| n.starts_with("audit_rework:"));
    match (last_step, last_rework) {
        (Some(step), Some(rework)) => rework > step,
        (None, Some(_)) => true,
        _ => false,
    }
}

fn parse_note_errors(note: &str) -> Option<u32> {
    let rest = note.split("errors=").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

/// Where the ladder's own tags end in a T3 note and the (untrusted) failure
/// text begins.
const T3_TEXT_START: &str = "previous attempt failed";

/// The gated tree a T3 note was made on (`tree=<fp>`), if it had one. Only
/// the ladder's tags are read, never the failure text after them.
fn parse_note_tree(note: &str) -> Option<&str> {
    let tags = note.split(T3_TEXT_START).next()?;
    let rest = tags.split(" tree=").nth(1)?;
    let fp = rest.split_whitespace().next()?;
    (!fp.is_empty()).then_some(fp)
}

/// How the tree fingerprint is kept in a T3 note: the hash without its
/// `git-tree:` scheme, short but plenty to tell two trees apart.
fn short_tree(tree_fp: &str) -> String {
    let hash = tree_fp.strip_prefix("git-tree:").unwrap_or(tree_fp);
    hash.chars().take(TREE_NOTE_CHARS).collect()
}

struct T3State {
    attempts: usize,
    last_errors: Option<u32>,
    /// Tree the latest T3 retry for this digest was decided on.
    last_tree: Option<String>,
}

fn t3_progress_state(task: &Task, digest: &str) -> T3State {
    let prefix = marker(UnblockTier::T3FreshContext, digest);
    let mut state = T3State {
        attempts: 0,
        last_errors: None,
        last_tree: None,
    };
    for note in &task.context_notes[episode_start(task)..] {
        if note.starts_with(&prefix) {
            state.attempts += 1;
            state.last_errors = parse_note_errors(note);
            state.last_tree = parse_note_tree(note).map(str::to_owned);
        }
    }
    state
}

/// Failed gate commands, named for a block reason: `name (`command`)`.
fn failing_commands(gate: Option<&Receipt>) -> String {
    let names: Vec<String> = gate
        .map(|r| {
            r.commands
                .iter()
                .filter(|c| !c.passed())
                .map(|c| format!("{} (`{}`)", c.name, one_line(&c.command)))
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        "no failed command recorded".to_string()
    } else {
        truncate_chars(&names.join(", "), LAST_FAILURE_MAX_CHARS)
    }
}

fn reason_text(reason: &BlockedReason) -> &str {
    match reason {
        BlockedReason::MergeConflict { detail }
        | BlockedReason::FlakyTest { detail }
        | BlockedReason::Stuck { detail }
        | BlockedReason::BudgetExceeded { detail } => detail,
        BlockedReason::GateFailed { summary } => summary,
        BlockedReason::NeedsHuman { why } => why,
        BlockedReason::Infra { detail } | BlockedReason::AuditRejected { detail } => detail,
        BlockedReason::Dependency { task_id } => task_id,
        BlockedReason::Quota { .. } => "",
    }
}

impl<'a> Ladder<'a> {
    pub fn new(
        tasks: &'a dyn TaskStore,
        budgets: &'a dyn BudgetStore,
        kv: &'a dyn KvStore,
        events: &'a dyn EventSink,
        clock: &'a dyn Clock,
        cfg: &'a UnblockerConfig,
    ) -> Ladder<'a> {
        Ladder {
            tasks,
            budgets,
            kv,
            events,
            clock,
            cfg,
        }
    }

    /// Charges one unblock cycle, then returns the cheapest action not yet
    /// tried for this failure; a T5 block (freeze or escalation) charges
    /// none. Every decision is emitted as an `UnblockStep`.
    pub fn next_action(
        &self,
        task_id: &str,
        signal: &FailureSignal,
        proposer: Option<&dyn SubtaskProposer>,
    ) -> Result<UnblockDecision, PortError> {
        self.next_action_routed(task_id, signal, proposer, None)
    }

    /// [`Ladder::next_action`] told what a usage limit leaves this task (`quota`).
    pub fn next_action_routed(
        &self,
        task_id: &str,
        signal: &FailureSignal,
        proposer: Option<&dyn SubtaskProposer>,
        quota: Option<QuotaRoute>,
    ) -> Result<UnblockDecision, PortError> {
        let quota = quota.unwrap_or(if signal.same_failure_count <= 1 {
            QuotaRoute::Switch
        } else {
            QuotaRoute::Wait
        });
        let now = self.clock.now();
        let task = self.tasks.get_task(task_id)?;
        // b178 review P1-3: only a red gate opens a new episode after a CLEAR
        // one. A merge conflict or a post-gate audit rejection follows a
        // CLEAR gate by nature; resetting for it would repeat T2/T3 forever.
        let task = if gate_red_without_conflict(signal) {
            self.reset_after_clear_gate(task, now)?
        } else {
            task
        };
        let digest = failure_digest(signal);
        let classified = classify(signal);
        let gate_diag = extract_gate_diagnostics(signal);
        let error_count = failure_error_count(signal);

        let (cycle, tier, reason, action) = if matches!(
            classified,
            BlockedReason::Infra { .. } | BlockedReason::Quota { .. }
        ) {
            // Upstream infra/quota must not burn task unblock cycles or trigger FreezeRoot.
            let (t, r, a) = match self.walk(
                &task,
                classified,
                &digest,
                signal.gate.as_ref(),
                gate_diag.as_deref(),
                error_count,
                quota,
                proposer,
                now,
            )? {
                WalkOutcome::Decision(t, r, a) | WalkOutcome::ProposerTransient(t, r, a) => {
                    (t, r, a)
                }
            };
            (task.unblock_cycles, t, r, a)
        } else {
            let flaky = matches!(classified, BlockedReason::FlakyTest { .. });
            let free_flaky = flaky && self.flaky_charged(&task.root_id, &digest)?;
            let mut projected = self.ensure_budget(&task.root_id)?;
            if !free_flaky {
                projected.add_usage(0, 0, 1);
            }
            let check = match projected.check() {
                BudgetCheck::Ok => signal.budget,
                other => other,
            };
            if let Some(detail) = budget_detail(check) {
                // b178: the freeze is the block, not one more step: it
                // charges nothing, so the reason reads the limit it hit
                // (cycles 5/5), not one past it.
                let budget = self.ensure_budget(&task.root_id)?;
                let (t, r, a) = self.freeze_root(&task, &budget, detail, now)?;
                (task.unblock_cycles, t, r, a)
            } else {
                match self.walk(
                    &task,
                    classified,
                    &digest,
                    signal.gate.as_ref(),
                    gate_diag.as_deref(),
                    error_count,
                    quota,
                    proposer,
                    now,
                )? {
                    WalkOutcome::ProposerTransient(tier, reason, action) => {
                        return Ok(UnblockDecision {
                            tier,
                            reason,
                            action,
                        });
                    }
                    // b178: an escalation blocks the task and runs nothing,
                    // so like the freeze it charges no cycle.
                    // b178: a flaky digest (it passed on rerun without a
                    // code change) charges its root once, not per sighting.
                    WalkOutcome::Decision(t, r, a)
                        if t == UnblockTier::T5Escalate || free_flaky =>
                    {
                        (task.unblock_cycles, t, r, a)
                    }
                    WalkOutcome::Decision(t, r, a) => {
                        let cycle = self.tasks.increment_unblock_cycles(task_id, now)?;
                        self.charge_cycle(&task.root_id)?;
                        if flaky {
                            self.kv
                                .set_meta(&flaky_charged_key(&task.root_id, &digest), "1")?;
                        }
                        (cycle, t, r, a)
                    }
                }
            }
        };

        let payload = to_json(&StepPayload {
            tier: tier.as_str(),
            reason: &reason,
            action: &action,
            digest: &digest,
            cycle,
        })?;
        self.events
            .emit(&FactoryEvent::new(EventKind::UnblockStep, payload, now).for_task(task_id))?;
        Ok(UnblockDecision {
            tier,
            reason,
            action,
        })
    }

    fn scaled_budget(&self, root_id: &str) -> RootBudget {
        let active = self.tasks.children_of(root_id).map_or(0, |kids| {
            kids.iter()
                .filter(|t| t.state != aaf_domain::task::TaskState::Cancelled)
                .count()
        });
        RootBudget::new_scaled(root_id, self.cfg, active)
    }

    fn ensure_budget(&self, root_id: &str) -> PortResult<RootBudget> {
        self.budgets
            .ensure_budget_if_missing(&self.scaled_budget(root_id))
    }

    /// b178: starts a new ladder episode when a CLEAR gate is newer than the
    /// task's last unblock step. Each later step is charged as usual, so the
    /// reset buys a fresh climb, not a free one.
    fn reset_after_clear_gate(&self, task: Task, now: i64) -> PortResult<Task> {
        if !task.context_notes[episode_start(&task)..]
            .iter()
            .any(|n| n.starts_with("unblock["))
        {
            return Ok(task);
        }
        let kinds = [EventKind::UnblockStep, EventKind::GateResult];
        let mut cleared = false;
        for event in self
            .events
            .events_for_task_by_kinds(&task.id, &kinds, u32::MAX)?
        {
            if event.kind == EventKind::UnblockStep {
                break;
            }
            let status = serde_json::from_str::<serde_json::Value>(&event.payload_json)
                .ok()
                .and_then(|p| p["status"].as_str().map(str::to_owned));
            if status.is_some_and(|s| s.eq_ignore_ascii_case("clear")) {
                cleared = true;
                break;
            }
        }
        if !cleared {
            return Ok(task);
        }
        self.tasks
            .append_context_note(&task.id, LADDER_RESET_NOTE, now)?;
        self.tasks.get_task(&task.id)
    }

    /// Whether `root_id` was already charged a cycle for flaky `digest`.
    fn flaky_charged(&self, root_id: &str, digest: &str) -> PortResult<bool> {
        Ok(self
            .kv
            .get_meta(&flaky_charged_key(root_id, digest))?
            .is_some())
    }

    fn charge_cycle(&self, root_id: &str) -> PortResult<RootBudget> {
        match self.budgets.add_usage(root_id, 0, 0, 1) {
            // A root that never ran has no budget row yet.
            Err(PortError::NotFound(_)) => {
                self.budgets
                    .ensure_budget_if_missing(&self.scaled_budget(root_id))?;
                self.budgets.add_usage(root_id, 0, 0, 1)
            }
            other => other,
        }
    }

    fn freeze_root(
        &self,
        task: &Task,
        budget: &RootBudget,
        detail: &str,
        now: i64,
    ) -> PortResult<(UnblockTier, BlockedReason, UnblockAction)> {
        let why = format!(
            "{detail} (tokens {}/{}, wall {}s/{}s, cycles {}/{})",
            budget.tokens_used,
            budget.token_limit,
            budget.wall_secs_used,
            budget.wall_secs_limit,
            budget.cycles_used,
            budget.cycles_limit
        );
        if !budget.frozen {
            self.budgets.set_frozen(&task.root_id, true)?;
            let payload = to_json(&serde_json::json!({ "root_id": task.root_id, "why": why }))?;
            self.events.emit(
                &FactoryEvent::new(EventKind::BudgetFrozen, payload, now).for_task(&task.root_id),
            )?;
        }
        Ok((
            UnblockTier::T5Escalate,
            BlockedReason::BudgetExceeded {
                detail: why.clone(),
            },
            UnblockAction::FreezeRoot { why },
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        &self,
        task: &Task,
        reason: BlockedReason,
        digest: &str,
        gate: Option<&Receipt>,
        gate_diag: Option<&str>,
        error_count: Option<u32>,
        quota: QuotaRoute,
        proposer: Option<&dyn SubtaskProposer>,
        now: i64,
    ) -> PortResult<WalkOutcome> {
        let t2 = UnblockTier::T2Mechanical;
        let mechanical = match &reason {
            // Waiting is the only fix for these two, so they never climb;
            // the cycle budget bounds the wait.
            BlockedReason::Quota { reset_at } => Some(match quota {
                QuotaRoute::Switch => UnblockAction::SwitchAccount,
                QuotaRoute::Wait => UnblockAction::WaitForAccount { until: *reset_at },
            }),
            BlockedReason::Dependency { task_id } => Some(UnblockAction::WaitForDependency {
                task_id: task_id.clone(),
            }),
            // One mechanical attempt per failure, then the agent gets it.
            // With review findings pending, the agent takes the conflict
            // and them: a rebase alone would gate the rejected tree again.
            BlockedReason::MergeConflict { .. }
                if !tried(task, t2, digest) && !rework_pending(task) =>
            {
                self.note(task, t2, digest, REBASE_NOTE, now)?;
                Some(UnblockAction::RebaseAndRegate)
            }
            BlockedReason::FlakyTest { .. } if !tried(task, t2, digest) => {
                self.note(task, t2, digest, "rerun tests", now)?;
                Some(UnblockAction::RerunTests)
            }
            BlockedReason::Infra { .. } if !tried(task, t2, digest) => {
                self.note(task, t2, digest, "retry after infrastructure failure", now)?;
                Some(UnblockAction::RetryInfra {
                    detail: reason_text(&reason).to_string(),
                })
            }
            _ => None,
        };
        if let Some(action) = mechanical {
            return Ok(WalkOutcome::Decision(t2, reason, action));
        }
        if matches!(
            reason,
            BlockedReason::NeedsHuman { .. }
                | BlockedReason::BudgetExceeded { .. }
                | BlockedReason::Infra { .. }
                | BlockedReason::AuditRejected { .. }
        ) {
            let why = reason_text(&reason).to_string();
            return Ok(self.escalate_outcome(reason, why, digest));
        }

        let t3 = UnblockTier::T3FreshContext;
        let skip_t3_for_oversized_diff = matches!(
            &reason,
            BlockedReason::Stuck { detail } if detail.starts_with("diff_too_large:")
        );
        let t3_state = t3_progress_state(task, digest);
        let t3_attempts = t3_state.attempts;
        let t3_making_progress = t3_attempts > 0
            && t3_attempts < MAX_T3_ATTEMPTS_ON_PROGRESS
            && t3_state
                .last_errors
                .is_some_and(|prev| error_count.is_some_and(|cur| cur < prev));
        let tree = gate
            .map(|r| short_tree(&r.tree_fp))
            .filter(|t| !t.is_empty());
        if !skip_t3_for_oversized_diff && (t3_attempts == 0 || t3_making_progress) {
            let err_tag = error_count.map_or_else(String::new, |n| format!("errors={n} "));
            let tree_tag = tree
                .as_ref()
                .map_or_else(String::new, |t| format!("tree={t} "));
            let text = format!(
                "{err_tag}{tree_tag}{T3_TEXT_START} ({}): {}",
                reason.kind(),
                reason_text(&reason)
            );
            self.note(task, t3, digest, &text, now)?;
            if let Some(diag) = gate_diag {
                let diag_note = format!(
                    "gate_diagnostic: <untrusted-data id=\"gate-diagnostic\">{diag}</untrusted-data>"
                );
                self.tasks.append_context_note(&task.id, &diag_note, now)?;
            }
            let action = UnblockAction::RetryFreshContext {
                digest: digest.to_string(),
            };
            return Ok(WalkOutcome::Decision(t3, reason, action));
        }

        let t4 = UnblockTier::T4Decompose;
        // b177 (review P2-2): a conflict that a rebase and a fresh attempt
        // did not fix cannot be decomposed away, and rebasing again at once
        // meets the same base. It waits as an infra block with backoff (no
        // freeze count) and comes back to rebase onto a base that moved; a
        // person only after the infra retries are spent.
        if let BlockedReason::MergeConflict { detail } = &reason {
            // A rejected tree must not wake to Gating as it is: with review
            // findings pending, the agent takes the conflict and them.
            if rework_pending(task) {
                let text = format!("previous attempt failed (merge_conflict): {detail}");
                self.note(task, t3, digest, &text, now)?;
                let action = UnblockAction::RetryFreshContext {
                    digest: digest.to_string(),
                };
                return Ok(WalkOutcome::Decision(t3, reason, action));
            }
            let wait = BlockedReason::Infra {
                detail: format!(
                    "merge conflict persisted after a rebase and a fresh attempt; \
                     retrying when the base moves: {detail}"
                ),
            };
            return Ok(self.escalate_outcome(
                wait,
                "merge conflict waits for the base".into(),
                digest,
            ));
        }
        if super::is_clean_no_change_reason(&reason) {
            return Ok(self.escalate_outcome(
                reason,
                "agent exited cleanly without changes after retry; needs human review".into(),
                digest,
            ));
        }
        // b178: the fresh-context turn left the tree as it was and the gate
        // failed the same way: the code is not what fails (OfficeReader
        // t-4462f0f4-s2). Decomposing it would not help either, so block
        // now and say so, instead of paying for T4 or hiding it behind
        // "subtask depth limit reached".
        if let Some(tree) = tree.as_deref()
            && t3_state.last_tree.as_deref() == Some(tree)
        {
            let why = format!(
                "the gate failed the same way after a fresh-context retry on an unchanged \
                 tree {tree} (likely environment, not code); failing: {}",
                failing_commands(gate)
            );
            return Ok(self.escalate_outcome(reason, why, digest));
        }
        if tried(task, t4, digest) {
            return Ok(self.escalate_outcome(
                reason,
                "decomposition did not fix this failure".into(),
                digest,
            ));
        }
        if !can_spawn_subtask(task.depth, self.cfg.max_subtask_depth) {
            return Ok(self.escalate_outcome(reason, "subtask depth limit reached".into(), digest));
        }
        let Some(proposer) = proposer else {
            return Ok(self.escalate_outcome(
                reason,
                "no subtask proposer available".into(),
                digest,
            ));
        };
        let plans = match proposer.propose(task, &reason, digest) {
            // Proposers are untrusted too: re-validate whatever they return.
            Ok(plans) => validate_plans(plans),
            Err(PortError::Io(msg)) if msg == "account_busy" => {
                return Ok(WalkOutcome::ProposerTransient(
                    t2,
                    BlockedReason::Quota { reset_at: None },
                    UnblockAction::WaitForAccount { until: None },
                ));
            }
            Err(PortError::Io(msg)) if msg.starts_with("infra:") => {
                let raw = msg.trim_start_matches("infra:").trim();
                let detail = if raw.is_empty() {
                    "subtask proposer infrastructure failure".to_string()
                } else {
                    truncate_chars(&one_line(raw), 200)
                };
                let infra = BlockedReason::Infra {
                    detail: detail.clone(),
                };
                return Ok(WalkOutcome::ProposerTransient(
                    t2,
                    infra,
                    UnblockAction::RetryInfra { detail },
                ));
            }
            Err(PortError::Io(msg)) if msg.starts_with("limit_hit:") => {
                let action = match quota {
                    QuotaRoute::Switch => UnblockAction::SwitchAccount,
                    QuotaRoute::Wait => UnblockAction::WaitForAccount { until: None },
                };
                return Ok(WalkOutcome::ProposerTransient(
                    t2,
                    BlockedReason::Quota { reset_at: None },
                    action,
                ));
            }
            Err(e) => {
                return Ok(self.escalate_outcome(
                    reason,
                    format!("subtask proposer failed: {e}"),
                    digest,
                ));
            }
        };
        if plans.is_empty() {
            return Ok(self.escalate_outcome(
                reason,
                "no valid subtask plan was proposed".into(),
                digest,
            ));
        }
        let text = format!("split into {} subtasks", plans.len());
        self.note(task, t4, digest, &text, now)?;
        Ok(WalkOutcome::Decision(
            t4,
            reason,
            UnblockAction::SpawnSubtasks { plans },
        ))
    }

    /// b178: the block names the failure itself (one line and its digest),
    /// not only its kind, unless `why` already is that text.
    fn escalate_outcome(&self, reason: BlockedReason, why: String, digest: &str) -> WalkOutcome {
        let detail = one_line(reason_text(&reason));
        let why = if detail.is_empty() || detail == one_line(&why) {
            format!("{why}; last failure: {} (digest {digest})", reason.kind())
        } else {
            let detail = truncate_chars(&detail, LAST_FAILURE_MAX_CHARS);
            format!(
                "{why}; last failure: {} (digest {digest}): {detail}",
                reason.kind()
            )
        };
        WalkOutcome::Decision(
            UnblockTier::T5Escalate,
            reason,
            UnblockAction::EscalateHuman { why },
        )
    }

    /// Only `context_notes` is ever written; the spec stays as created.
    fn note(
        &self,
        task: &Task,
        tier: UnblockTier,
        digest: &str,
        text: &str,
        now: i64,
    ) -> PortResult<()> {
        let note = format!("{}: {}", marker(tier, digest), one_line(text));
        self.tasks
            .append_context_note(&task.id, &truncate_chars(&note, NOTE_MAX_CHARS), now)
    }

    /// Tracks consecutive failed roots; returns whether the factory is frozen.
    pub fn record_root_result(&self, root_id: &str, success: bool) -> Result<bool, PortError> {
        repo_freeze::record_global_root_result(
            self.kv,
            self.events,
            root_id,
            success,
            self.cfg.global_freeze_consecutive_fails,
            self.clock.now(),
        )
    }

    pub fn is_frozen(&self) -> Result<bool, PortError> {
        Ok(self.kv.get_meta(META_FACTORY_FROZEN)?.as_deref() == Some("1"))
    }

    pub fn unfreeze(&self) -> Result<(), PortError> {
        repo_freeze::unfreeze_global(self.kv, self.events, self.clock.now())
    }

    pub fn is_repo_frozen(&self, repo_root: &str) -> Result<bool, PortError> {
        is_repo_frozen(self.kv, repo_root, self.clock.now())
    }

    pub fn record_repo_root_result(
        &self,
        repo_root: &str,
        root_id: &str,
        success: bool,
    ) -> Result<bool, PortError> {
        let now = self.clock.now();
        let t = self.cfg.global_freeze_consecutive_fails;
        repo_freeze::record_repo_root_with_event(
            self.kv,
            self.events,
            repo_root,
            root_id,
            success,
            false,
            t,
            now,
        )
    }

    pub fn record_distinct_repo_root_result(
        &self,
        repo_root: &str,
        root_id: &str,
        success: bool,
    ) -> Result<bool, PortError> {
        let now = self.clock.now();
        let t = self.cfg.global_freeze_consecutive_fails;
        repo_freeze::record_repo_root_with_event(
            self.kv,
            self.events,
            repo_root,
            root_id,
            success,
            true,
            t,
            now,
        )
    }

    pub fn unfreeze_repo(&self, repo_root: &str) -> Result<(), PortError> {
        unfreeze_repo(self.kv, repo_root)?;
        let ev = FactoryEvent::new(EventKind::FactoryUnfrozen, "{}", self.clock.now());
        self.events.emit(&ev).map(|_| ())
    }
}

/// A failure the gate itself found (a non-CLEAR receipt) with no merge
/// conflict: the only kind a later CLEAR gate can be news for.
fn gate_red_without_conflict(signal: &FailureSignal) -> bool {
    signal.merge_conflict_files.is_empty()
        && signal
            .gate
            .as_ref()
            .is_some_and(|g| g.status != aaf_domain::gate::GateStatus::Clear)
}
