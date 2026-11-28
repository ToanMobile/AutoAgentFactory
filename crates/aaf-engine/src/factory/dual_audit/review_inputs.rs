//! What a reviewer turn is told rather than reads from the factory's state:
//! the scoring policy, the diff base and an optional proof verdict.

use crate::factory::Deps;

/// The scoring knobs of one reviewer turn, taken from `[cross_audit]`.
#[derive(Debug, Clone)]
pub(crate) struct ReviewPolicy {
    pub score_gate: bool,
    pub min_average_score: u8,
    pub min_criterion_score: u8,
    pub max_diff_bytes: usize,
}

impl ReviewPolicy {
    pub(crate) fn from_cross_audit(cfg: &aaf_domain::config::CrossAuditConfig) -> Self {
        Self {
            score_gate: cfg.score_gate,
            min_average_score: cfg.min_average_score,
            min_criterion_score: cfg.min_criterion_score,
            max_diff_bytes: cfg.max_diff_bytes,
        }
    }
}

/// What a reviewer turn is told rather than reads from the factory's state.
#[derive(Debug, Clone)]
pub(crate) struct ReviewInputs {
    pub policy: ReviewPolicy,
    /// `None`: review the task branch's own diff (`GitOps::diff`). `Some(sha)`:
    /// review `sha...HEAD` of the worktree (`GitOps::diff_from`), the PR's own
    /// change however far the base has moved.
    pub diff_base: Option<String>,
    /// `None`: ask [`crate::factory::post_audit::proof_verified`] as the factory does. `Some`:
    /// the caller already verified the proof and says so (see
    /// [`super::dual_mech_score_with`]).
    pub proof_ok: Option<bool>,
}

impl ReviewInputs {
    /// What the factory's own dual review has always used.
    pub(crate) fn current(deps: &Deps) -> Self {
        Self {
            policy: ReviewPolicy::from_cross_audit(&deps.settings.repo.cross_audit),
            diff_base: None,
            proof_ok: None,
        }
    }
}
