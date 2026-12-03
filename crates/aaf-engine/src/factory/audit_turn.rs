//! Auditor turn execution (with up to 2 format/citation-repair retries on
//! `Inconclusive`), lockfile-summarized short-circuit guard for empty/truncated
//! diffs, and runner outcome watcher.

use aaf_domain::budget::BudgetCheck;
use aaf_domain::event::EventKind;
use aaf_domain::ports::{
    AgentOutcome, AgentRunner, InfraFailure, InfraKind, LimitHit, PortError, PortResult,
};
use aaf_domain::run::RunStatus;
use aaf_domain::task::{Task, TaskState};
mod watch;

pub(super) use watch::InfraWatch;
use watch::classify_auditor_log_tail;

use super::adapters::provider_for;
use super::audit_backend::{AuditBackend, audit_accounts, audit_cmd_is_claude};
use super::git_real::COMMIT_DEFERRED;
use super::ports::{AccountPool, Grant, IntegrationGuard};
use super::stage_router::StageTarget;
use super::worker::{self, Next};
use super::{Deps, unblock};
use crate::cross_audit::{self, AUDIT_EXECUTOR, AuditInput, AuditReport, AuditVerdict};
use crate::git::TaskWorktree;
use crate::unblocker::{FailureSignal, QuotaRoute};

/// An account whose login was refused rests this long while others work.
const AUTH_QUARANTINE_SECS: i64 = 3600;
/// A commit that may pass later (signing, a slow hook, the commit lock)
/// waits this long between tries ...
const COMMIT_WAIT_SECS: i64 = 900;
/// ... this many times for the same failure, then a person is asked.
const MAX_COMMIT_WAITS: usize = 2;
const COMMIT_WAIT_MARKER: &str = "commit_wait digest=";
const NOTE_TEXT_CHARS: usize = 1500;
const NO_CHANGE_REASON_CHARS: usize = 300;
const HISTORY_EVENTS: u32 = 50;

/// Maximum format/citation-repair retries when an auditor returns `Inconclusive`.
pub(super) const MAX_AUDITOR_INCONCLUSIVE_RETRIES: usize = 2;

/// True when a non-timed-out CLI run exited because it exhausted `--max-turns`
/// before emitting its final JSON reply (e.g. `grok`: `Error: max turns reached`).
pub(super) fn is_max_turns_exhausted(outcome: &AgentOutcome) -> bool {
    !outcome.timed_out
        && (says_max_turns_reached(&outcome.log_tail)
            || says_max_turns_reached(&outcome.final_text))
}

fn says_max_turns_reached(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("max turns reached") || low.contains("maximum turns") || low.contains("max_turns")
}

/// Builds a 0-tool wrap-up prompt after a read-only turn hit `--max-turns`
/// while exploring files, forcing an immediate JSON verdict from the supplied context.
pub(super) fn max_turns_wrap_up_prompt(role: &str, base_prompt: &str) -> String {
    format!(
        "PREVIOUS {role} TURN HIT THE MAX-TURNS LIMIT WHILE EXPLORING FILES. \
         Do NOT call any tools (0 Read/Grep/Glob/Bash calls). Evaluate strictly \
         from the supplied context below and IMMEDIATELY output ONLY the final \
         strict JSON object.\n\n{base_prompt}"
    )
}

/// Returns a 0-tool wrap-up prompt on `attempt == 0` when a failed read-only
/// turn exhausted `--max-turns` and the root budget is still healthy.
pub(super) fn try_max_turns_wrap_up(
    deps: &Deps,
    root_id: &str,
    attempt: u8,
    outcome: &AgentOutcome,
    role: &str,
    base_prompt: &str,
) -> PortResult<Option<String>> {
    if attempt == 0
        && is_max_turns_exhausted(outcome)
        && worker::ensure_budget(deps, root_id)?.check() == BudgetCheck::Ok
    {
        return Ok(Some(max_turns_wrap_up_prompt(role, base_prompt)));
    }
    Ok(None)
}

/// Formats a concise one-line diagnostic for a failed non-zero/timed-out CLI run.
pub(super) fn outcome_failure_text(outcome: &AgentOutcome, label: &str) -> String {
    if outcome.timed_out {
        return format!("{label} timed out");
    }
    let tail = unblock::one_line(&outcome.log_tail, 240);
    match outcome.exit_code {
        Some(code) if !tail.is_empty() => format!("exit code {code}: {tail}"),
        Some(code) => format!("exit code {code}"),
        None if !tail.is_empty() => tail,
        None => format!("{label} failed without exit code"),
    }
}

/// Returns a concise diagnostic reason when `diff` (after deterministic
/// allowlisted lockfile summarization) cannot possibly be approved by an
/// auditor (empty or exceeding `max_diff_bytes`), allowing callers to
/// short-circuit with 0 worktrees and 0 LLM tokens.
pub(super) fn short_circuit_audit_reason_with_limit(
    diff: &str,
    max_diff_bytes: usize,
) -> Option<String> {
    if diff.trim().is_empty() {
        return Some("inconclusive: empty diff: nothing to audit".to_string());
    }
    let prepared = cross_audit::prompt::summarize_diff_for_audit(diff);
    if cross_audit::prompt::truncate_diff_with_limit(&prepared, max_diff_bytes).1 {
        let top = cross_audit::prompt::top_diff_files(&prepared);
        let hint = if top.is_empty() {
            String::new()
        } else {
            format!(" [largest: {top}]")
        };
        return Some(format!(
            "inconclusive: diff was truncated ({} > {} bytes): the unseen part cannot be approved{hint}",
            prepared.len(),
            max_diff_bytes,
        ));
    }
    None
}

/// One recorded auditor run in `tree`, plus any infra failure or rate limit.
/// Summarizes allowlisted lockfiles before diff truncation and performs up to
/// [`MAX_AUDITOR_INCONCLUSIVE_RETRIES`] (2) format/citation-repair retries when
/// the auditor succeeded with unparseable / schema-invalid output (`Inconclusive`)
/// and budget remains.
pub(crate) fn run_auditor_turn(
    deps: &Deps,
    audit_backend: Option<&AuditBackend>,
    task: &Task,
    input: &AuditInput,
    tree: &TaskWorktree,
    grant: &Grant,
    require_scores: bool,
) -> PortResult<(AuditReport, Option<InfraFailure>, Option<LimitHit>)> {
    run_auditor_turn_with_oracle_red(
        deps,
        audit_backend,
        task,
        input,
        tree,
        grant,
        require_scores,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_auditor_turn_with_oracle_red(
    deps: &Deps,
    audit_backend: Option<&AuditBackend>,
    task: &Task,
    input: &AuditInput,
    tree: &TaskWorktree,
    grant: &Grant,
    require_scores: bool,
    behavioral_red_unproven: bool,
) -> PortResult<(AuditReport, Option<InfraFailure>, Option<LimitHit>)> {
    let custom_cmd = deps.settings.repo.cross_audit.executor_cmd.trim();
    let hook_required = audit_backend.map_or(deps.settings.hook_required, |a| a.hook_required)
        || (!custom_cmd.is_empty() && audit_cmd_is_claude(custom_cmd));
    let accounts = audit_accounts(deps, audit_backend);
    let runner = audit_backend.map_or(&*deps.runner, |a| &*a.runner);
    let provider = audit_backend.map_or_else(
        || provider_for(&deps.settings.repo.run.executor),
        |a| provider_for(&a.provider),
    );
    let mut run = worker::begin_run_with(
        deps,
        task,
        tree,
        AUDIT_EXECUTOR,
        provider,
        grant,
        hook_required,
        accounts,
    )?;
    const AUDIT_INITIAL_MAX_TURNS: u32 = 24;
    const AUDIT_REPAIR_MAX_TURNS: u32 = 8;
    const AUDIT_COMPACT_REPAIR_MAX_TURNS: u32 = 3;
    run.request.sandbox.read_only = true;
    run.request.max_turns = Some(AUDIT_INITIAL_MAX_TURNS);
    let prepared_input = AuditInput {
        spec: input.spec.clone(),
        diff: cross_audit::prompt::summarize_diff_for_audit(&input.diff),
        mobile: input.mobile,
    };
    let max_diff_bytes = deps.settings.repo.cross_audit.max_diff_bytes;
    let watch = InfraWatch::new(runner);
    let tokens_measured = watch.reports_tokens();
    let mut report = match cross_audit::run_scored_audit_with_options(
        &prepared_input,
        &watch,
        &run.request,
        require_scores,
        max_diff_bytes,
        behavioral_red_unproven,
    ) {
        Ok(report) => report,
        Err(err) => {
            let tok = watch.take_error_tokens(&run.request.run_id);
            let measured = (tok.0 > 0 || tok.1 > 0) && tokens_measured;
            worker::end_run(
                deps,
                task,
                &run,
                RunStatus::Failed,
                None,
                tok,
                measured,
                false,
            )?;
            return Err(err);
        }
    };
    let (
        mut infra,
        mut limit_hit,
        failed_tail,
        last_succeeded,
        mut any_timed_out,
        mut last_final_text,
    ) = watch.take_all();
    if !any_timed_out
        && limit_hit.is_none()
        && infra.is_none()
        && let Some(tail) = failed_tail.as_deref()
    {
        classify_auditor_log_tail(
            tail,
            tokens_measured,
            deps.now(),
            &mut infra,
            &mut limit_hit,
        );
    }

    let mut saw_named_blocker = false;
    let mut use_schema = true;
    // A read-only auditor that ran out of `--max-turns` while exploring gets
    // one 0-tool wrap-up turn (as the dual reviewer does), not a full re-audit.
    let mut max_turns_wrap_up = !last_succeeded
        && !any_timed_out
        && failed_tail.as_deref().is_some_and(says_max_turns_reached);
    for _attempt in 0..MAX_AUDITOR_INCONCLUSIVE_RETRIES {
        let wrap_up = std::mem::take(&mut max_turns_wrap_up);
        let reason = match &report.verdict {
            AuditVerdict::Inconclusive { reason }
                if (last_succeeded || wrap_up)
                    && !report.diff_truncated
                    && infra.is_none()
                    && limit_hit.is_none() =>
            {
                reason.clone()
            }
            _ => break,
        };
        if cross_audit::verdict::names_blocking_yes(&last_final_text, &report.checklist) {
            saw_named_blocker = true;
        }
        let mut projected = worker::ensure_budget(deps, &task.root_id)?;
        projected.add_usage(report.tokens_in.saturating_add(report.tokens_out), 0, 0);
        if projected.check() != BudgetCheck::Ok {
            break;
        }
        let prior_empty = !wrap_up && last_final_text.trim().is_empty();
        if prior_empty {
            use_schema = false;
        }
        let clipped_prior = cross_audit::prompt::clip_repair_prior(
            &last_final_text,
            cross_audit::prompt::MAX_REPAIR_PRIOR_CHARS,
        );
        let is_pure_json_syntax_err = !wrap_up
            && !prior_empty
            && (reason.starts_with("auditor did not return a valid JSON verdict")
                || reason.contains("multiple JSON objects")
                || reason.contains("no JSON object"))
            && (!saw_named_blocker
                || cross_audit::verdict::names_blocking_yes(&clipped_prior, &report.checklist))
            && cross_audit::dual_verdict::can_use_compact_format_repair(
                &clipped_prior,
                &report.checklist,
                require_scores,
            );
        let schema_str = cross_audit::scored_audit_json_schema(require_scores);
        let mut repair_req = run.request.clone();
        repair_req.run_id = unblock::unique_id();
        repair_req.max_turns = Some(if prior_empty {
            AUDIT_INITIAL_MAX_TURNS
        } else if is_pure_json_syntax_err {
            AUDIT_COMPACT_REPAIR_MAX_TURNS
        } else {
            AUDIT_REPAIR_MAX_TURNS
        });
        if wrap_up {
            repair_req.max_turns = Some(AUDIT_COMPACT_REPAIR_MAX_TURNS);
            repair_req.prompt = max_turns_wrap_up_prompt(
                "CROSS-AUDIT",
                &cross_audit::prompt::build_scored_prompt_with_oracle_red(
                    &prepared_input,
                    require_scores,
                    max_diff_bytes,
                    behavioral_red_unproven,
                ),
            );
        } else if !prior_empty {
            repair_req.prompt = if is_pure_json_syntax_err {
                cross_audit::prompt::build_compact_single_format_repair_prompt(
                    &report.checklist,
                    require_scores,
                    &schema_str,
                    &reason,
                    &last_final_text,
                )
            } else {
                cross_audit::prompt::build_format_repair_prompt_with_oracle_red(
                    &prepared_input,
                    require_scores,
                    &reason,
                    &last_final_text,
                    max_diff_bytes,
                    behavioral_red_unproven,
                )
            };
        } else {
            let base = cross_audit::prompt::build_scored_prompt_with_oracle_red(
                &prepared_input,
                require_scores,
                max_diff_bytes,
                behavioral_red_unproven,
            );
            repair_req.prompt = format!(
                "{base}\n\nYour previous reply was empty. Reply with ONE strict JSON verdict \
                 object matching the schema above."
            );
        }
        repair_req.json_schema = use_schema.then_some(schema_str);
        // Fall back to the latest Inconclusive verdict if the runner errors
        // on the retry (e.g. transient port failure or single-shot test mock).
        let repair_out = match runner.run(&repair_req) {
            Ok(o) => o,
            Err(_) => {
                let (e_in, e_out) = runner.take_error_tokens(&repair_req.run_id);
                report.tokens_in = report.tokens_in.saturating_add(e_in);
                report.tokens_out = report.tokens_out.saturating_add(e_out);
                break;
            }
        };
        report.tokens_in = report.tokens_in.saturating_add(repair_out.tokens_in);
        report.tokens_out = report.tokens_out.saturating_add(repair_out.tokens_out);
        if let Some(hit) = repair_out.limit_hit {
            limit_hit = Some(hit);
            break;
        }
        if let Some(inf) = repair_out.infra {
            infra = Some(inf);
            break;
        }
        if repair_out.timed_out {
            any_timed_out = true;
            break;
        }
        if !repair_out.succeeded() {
            if !repair_out.log_tail.trim().is_empty() {
                classify_auditor_log_tail(
                    &repair_out.log_tail,
                    tokens_measured,
                    deps.now(),
                    &mut infra,
                    &mut limit_hit,
                );
            }
            break;
        }
        let (visible_diff, _) =
            cross_audit::prompt::truncate_diff_with_limit(&prepared_input.diff, max_diff_bytes);
        let hunks = cross_audit::parse_diff_hunks_with_truncation(visible_diff, false);
        let parsed = cross_audit::validate_verdict_against_diff(
            cross_audit::parse_scored_verdict(
                &repair_out.final_text,
                &report.checklist,
                require_scores,
            ),
            &hunks,
        );
        // A blocker an earlier reply named (but left uncited or cited outside
        // the diff) may be cited now, never dropped into a pass.
        if saw_named_blocker && parsed.verdict.is_pass() {
            break;
        }
        if !matches!(parsed.verdict, AuditVerdict::Inconclusive { .. }) {
            report.verdict = parsed.verdict;
            report.scores = parsed.scores;
            break;
        }
        report.verdict = parsed.verdict;
        last_final_text = repair_out.final_text;
    }

    let verdict_decided = matches!(
        report.verdict,
        AuditVerdict::Pass { .. } | AuditVerdict::Fail { .. }
    );
    let (status, exit_code) = if limit_hit.is_some() {
        (RunStatus::LimitHit, None)
    } else if any_timed_out {
        (RunStatus::TimedOut, None)
    } else if infra.is_none() && verdict_decided {
        // Run status reflects whether the auditor CLI executed and produced a
        // decisive verdict (PASS or FAIL); the verdict itself lives in CrossAudit events.
        (RunStatus::Succeeded, Some(0))
    } else {
        (RunStatus::Failed, None)
    };
    let tokens = (report.tokens_in, report.tokens_out);
    let is_oauth_refreshed = !any_timed_out
        && infra
            .as_ref()
            .is_some_and(|i| i.kind == InfraKind::OAuthRefreshed);
    let charge_wall = !is_oauth_refreshed
        && (any_timed_out
            || (infra.is_none() && limit_hit.is_none())
            || tokens.0 > 0
            || tokens.1 > 0);
    worker::end_run(
        deps,
        task,
        &run,
        status,
        exit_code,
        tokens,
        tokens_measured,
        charge_wall,
    )?;
    Ok((report, infra, limit_hit))
}

/// What went wrong, and what a person does about it.
pub(super) fn infra_words(grant: &Grant, infra: &InfraFailure) -> (&'static str, String) {
    match infra.kind {
        InfraKind::Auth => (
            "its login or credentials were refused",
            format!(
                "log in again with account {} (or fix its credentials)",
                grant.account_id().unwrap_or("default")
            ),
        ),
        InfraKind::Network => (
            "the provider could not be reached (network)",
            "fix the network, proxy or DNS".to_string(),
        ),
        InfraKind::OAuthRefreshed => (
            "OAuth token expired mid-run and was refreshed on the host",
            format!(
                "verify macOS Keychain login for account {} if this repeats",
                grant.account_id().unwrap_or("default")
            ),
        ),
    }
}

pub(super) fn halt_message(task_id: &str, what: &str, infra: &InfraFailure, fix: &str) -> String {
    format!(
        "{task_id}: the agent CLI failed: {what}: {}. The run stopped so no \
         other task fails for the same reason; {fix}, then run aaf run again",
        unblock::one_line(&infra.raw, 300)
    )
}

/// Runs `f` inside an ephemeral clean integration worktree based on `base`.
pub(super) fn with_clean_tree<T>(
    deps: &Deps,
    f: impl FnOnce(&TaskWorktree) -> PortResult<T>,
) -> PortResult<T> {
    let clean = IntegrationGuard::acquire(&*deps.git, &[])?;
    f(&clean.integration().tree)
}

/// Maps a non-switched infrastructure failure to [`Next::RetryAfter`]
/// (network / OAuth host refresh) or [`Next::Halt`].
pub(super) fn non_auth_infra_next(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    infra: &InfraFailure,
) -> Next {
    let (what, fix) = infra_words(grant, infra);
    let detail = halt_message(task_id, what, infra, &fix);
    if matches!(infra.kind, InfraKind::Network | InfraKind::OAuthRefreshed) {
        Next::RetryAfter {
            until: deps.now(),
            attempt: 1,
            detail,
            oauth_refreshed: infra.kind == InfraKind::OAuthRefreshed,
        }
    } else {
        Next::Halt(detail)
    }
}

/// Quarantines refused auth accounts and rotates when another account is
/// eligible; otherwise delegates to [`non_auth_infra_next`].
pub(super) fn infra_next_with(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    accounts: &dyn AccountPool,
    infra: &InfraFailure,
) -> PortResult<Next> {
    if infra.kind == InfraKind::Auth && switch_after_auth(deps, task_id, grant, accounts, infra)? {
        return Ok(Next::Switch);
    }
    Ok(non_auth_infra_next(deps, task_id, grant, infra))
}

/// How long a task waits for a reviewer whose provider cannot log in.
pub(crate) const REVIEWER_AUTH_WAIT_SECS: i64 = 600;

/// Plan v2 item 2 (live GeelyEx2 run11: one revoked grok token halted the
/// whole factory mid dual review). A reviewer or plan challenger that cannot
/// work for its account is that task's problem, not the factory's: after the
/// usual account rotation, the task waits (the provider's own login may come
/// back) and blocks after [`post_audit::MAX_AUTH_WAITS`] waits, while every
/// task that does not need the provider keeps running. No other reviewer is
/// swapped in, so the quorum and its distinct providers stay as configured.
pub(super) fn reviewer_infra_next_with(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    accounts: &dyn AccountPool,
    infra: &InfraFailure,
) -> PortResult<Next> {
    let next = infra_next_with(deps, task_id, grant, accounts, infra)?;
    let Next::Halt(why) = next else {
        return Ok(next);
    };
    // R22 (agy P2): a sibling reviewer past the cap may have blocked the
    // task already; never move `Blocked -> Blocked`.
    let state = deps.store.get_task(task_id)?.state;
    if state == aaf_domain::task::TaskState::Blocked {
        return Ok(Next::Blocked);
    }
    let who = grant
        .account
        .as_ref()
        .map_or_else(|| "the reviewer".to_string(), |a| a.name.clone());
    deps.emit(
        EventKind::CrossAudit,
        task_id,
        serde_json::json!({
            "phase": "auth_wait",
            "verdict": "auth_wait",
            "provider": who,
            "why": unblock::one_line(&infra.raw, 300),
        }),
    )?;
    // An adopted PR's task cannot become Blocked (b168, blind review P2-5):
    // it keeps waiting and the adopt lane's own retry cap ends it.
    let adopting = state == aaf_domain::task::TaskState::Adopting;
    if !adopting
        && super::post_audit::count_auth_waits(deps, task_id)? > super::post_audit::MAX_AUTH_WAITS
    {
        let blocked = unblock::block_untried(
            deps,
            task_id,
            &format!(
                "reviewer {who} cannot log in: {}",
                unblock::one_line(&why, 300)
            ),
        );
        // The sibling won the race between the check above and this move.
        if let Err(err) = blocked
            && deps.store.get_task(task_id)?.state != aaf_domain::task::TaskState::Blocked
        {
            return Err(err);
        }
        return Ok(Next::Blocked);
    }
    Ok(Next::Wait {
        until: Some(deps.now().saturating_add(REVIEWER_AUTH_WAIT_SECS)),
    })
}

/// The agent CLI could not work for its account or network: the task goes
/// back to Ready without a ladder step (no note, no cycle, no failed root).
/// Network failures return [`Next::RetryAfter`]. Auth failures quarantine the
/// failing account and rotate (`Next::Switch`) when another healthy account
/// exists in `accounts`, halting only when none remain.
pub(super) fn halt_on_infra_with(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    accounts: &dyn AccountPool,
    infra: &InfraFailure,
) -> PortResult<Next> {
    let (what, _) = infra_words(grant, infra);
    let raw = unblock::one_line(&infra.raw, 300);
    deps.move_to(
        task_id,
        TaskState::Ready,
        None,
        &format!("agent CLI failed: {what} ({raw}); not counted as an attempt"),
    )?;
    infra_next_with(deps, task_id, grant, accounts, infra)
}

/// O12-R10-2 / Plan v3 auth quarantine: a login refused on one account says
/// nothing about the others: the account is quarantined and another takes the
/// task. False when no other account can (single or pinned account, or all
/// others quarantined/resting), and the run halts.
fn switch_after_auth(
    deps: &Deps,
    task_id: &str,
    grant: &Grant,
    accounts: &dyn AccountPool,
    infra: &InfraFailure,
) -> PortResult<bool> {
    let Some(acct) = &grant.account else {
        return Ok(false);
    };
    if accounts.provider_account_count()? < 2 || accounts.after_limit()? == Some(QuotaRoute::Wait) {
        return Ok(false);
    }
    let now = deps.now();
    let until = now.saturating_add(AUTH_QUARANTINE_SECS);
    let raw = format!("auth: {}", unblock::one_line(&infra.raw, 300));
    let hit = LimitHit {
        reset_at: Some(until),
        raw: raw.clone(),
    };
    accounts.report_limit(&acct.id, &hit)?;
    deps.store.set_meta(
        &format!("account_auth_quarantine:{}", acct.id),
        &until.to_string(),
    )?;
    deps.emit(
        EventKind::AccountCooldown,
        task_id,
        serde_json::json!({
            "account": acct.id,
            "reset_at": Some(until),
            "reason": "auth_quarantine",
            "raw": raw,
        }),
    )?;
    let can_rotate = match accounts.after_limit()? {
        Some(QuotaRoute::Switch) => true,
        Some(QuotaRoute::Wait) => false,
        None => accounts.profiles()?.iter().any(|profile| {
            profile.provider == acct.provider
                && profile.id != acct.id
                && deps
                    .store
                    .get_meta(&format!("account_auth_quarantine:{}", profile.id))
                    .ok()
                    .flatten()
                    .and_then(|v| v.parse::<i64>().ok())
                    .is_none_or(|exp| exp <= now)
        }),
    };
    Ok(can_rotate)
}

/// O12-R10-6: what the agent said about a run that changed nothing, for the
/// next run. The failure digest does not see it (it varies run to run).
pub(super) fn note_no_change_reason(
    deps: &Deps,
    task_id: &str,
    final_text: &str,
) -> PortResult<()> {
    let line = unblock::one_line(final_text, NO_CHANGE_REASON_CHARS);
    if line.is_empty() {
        return Ok(());
    }
    let safe = unblock::sanitize_untrusted_close_tag(&line);
    let note = format!("no_change_reason: <untrusted-data>{safe}</untrusted-data>");
    deps.store.append_context_note(task_id, &note, deps.now())
}

pub(super) enum EarlierAttempt {
    Proceed,
    SkipRebase,
    Stop(Next),
}

/// O12-R10-3 (c): the edits of an earlier run are kept as a commit before the
/// rebase. A commit the repository refuses is left for the agent to fix: it
/// works on the tree as it is, without the rebase.
pub(super) fn commit_earlier_attempt(
    deps: &Deps,
    task: &Task,
    worktree: &TaskWorktree,
) -> PortResult<EarlierAttempt> {
    let message = format!(
        "aaf: {} (earlier attempt)",
        super::landed::without_task_tags(&task.title)
    );
    match deps.git.commit_all(worktree, &message) {
        // A rerun picks up what landed on the base since (finished
        // subtasks, other tasks). A conflict is aborted and left for the
        // merge step, where it is classified as one.
        Ok(()) => deps.git.rebase(worktree).map(|_| EarlierAttempt::Proceed),
        Err(PortError::Conflict(_)) => Ok(EarlierAttempt::SkipRebase),
        Err(PortError::Io(why)) if why.starts_with(COMMIT_DEFERRED) => {
            wait_for_commit(deps, &task.id, &why).map(EarlierAttempt::Stop)
        }
        Err(other) => Err(other),
    }
}

/// O12-R10-3 (b), (e): the commit of a finished run failed. A refusal the
/// agent can fix (a commit hook, a nested repository) goes back to it through
/// the unblock ladder with the refusal in its notes; a failure that may pass
/// later waits; anything else is the factory's own error.
pub(super) fn after_commit_failure(
    deps: &Deps,
    task_id: &str,
    worktree: &TaskWorktree,
    mut outcome: AgentOutcome,
    error: PortError,
    grant: &Grant,
    stage: Option<&StageTarget>,
) -> PortResult<Next> {
    match error {
        PortError::Conflict(why) => {
            let safe =
                unblock::sanitize_untrusted_close_tag(&unblock::one_line(&why, NOTE_TEXT_CHARS));
            let note = format!(
                "commit_refused: the commit of the last run was refused; fix what it \
                 says, keep the fix on this branch: \
                 <untrusted-data id=\"commit-refusal\">{safe}</untrusted-data>"
            );
            deps.store.append_context_note(task_id, &note, deps.now())?;
            outcome.log_tail = why;
            let mut signal = FailureSignal::empty();
            signal.outcome = Some(outcome);
            unblock::handle_with(deps, task_id, Some(worktree), signal, grant, stage)
        }
        PortError::Io(why) if why.starts_with(COMMIT_DEFERRED) => {
            wait_for_commit(deps, task_id, &why)
        }
        other => Err(other),
    }
}

/// O12-R10-3 (e): a commit that may pass unchanged later waits, at most
/// [`MAX_COMMIT_WAITS`] times for the same failure since the task was last
/// blocked; then the error goes the factory-error way, to a person.
fn wait_for_commit(deps: &Deps, task_id: &str, why: &str) -> PortResult<Next> {
    let stable: String = why.chars().filter(|c| !c.is_ascii_digit()).collect();
    let digest: String = aaf_fp::sha256_hex(stable.as_bytes())
        .chars()
        .take(12)
        .collect();
    let marker = format!("{COMMIT_WAIT_MARKER}{digest}");
    let mut waited = 0;
    for event in deps.store.events_for_task(task_id, HISTORY_EVENTS)? {
        if event.kind != EventKind::TaskStateChanged {
            continue;
        }
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).unwrap_or_default();
        if payload["to"].as_str() == Some(TaskState::Blocked.as_str()) {
            break;
        }
        if payload["why"]
            .as_str()
            .is_some_and(|w| w.starts_with(&marker))
        {
            waited += 1;
        }
    }
    if waited >= MAX_COMMIT_WAITS {
        return Err(PortError::Io(why.to_string()));
    }
    let until = deps.now().saturating_add(COMMIT_WAIT_SECS);
    let note = format!("{marker}: {}", unblock::one_line(why, 300));
    deps.move_to(task_id, TaskState::Ready, None, &note)?;
    Ok(Next::Wait { until: Some(until) })
}

#[cfg(test)]
mod max_turns_tests {
    use super::*;

    fn outcome(exit_code: Option<i32>, timed_out: bool, log_tail: &str) -> AgentOutcome {
        AgentOutcome {
            exit_code,
            timed_out,
            final_text: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            limit_hit: None,
            infra: None,
            log_tail: log_tail.to_string(),
        }
    }

    #[test]
    fn is_max_turns_exhausted_detects_grok_cli_abort_and_ignores_timeouts() {
        assert!(is_max_turns_exhausted(&outcome(
            Some(1),
            false,
            "Error: max turns reached"
        )));
        assert!(!is_max_turns_exhausted(&outcome(
            Some(1),
            true,
            "Error: max turns reached"
        )));
        assert!(!is_max_turns_exhausted(&outcome(
            Some(1),
            false,
            "network connection reset"
        )));
        let wrapped = max_turns_wrap_up_prompt("DUAL-REVIEW", "BASE PROMPT");
        assert!(wrapped.contains("0 Read/Grep/Glob/Bash calls"));
        assert!(wrapped.contains("BASE PROMPT"));
    }
}
