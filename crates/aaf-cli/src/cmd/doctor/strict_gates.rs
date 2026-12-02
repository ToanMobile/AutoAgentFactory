//! Advisory `strict_gates` check: says when the effective cross-audit is
//! looser than AAF's strict values (score gate on, 95 average, 90 per
//! criterion, every task audited), so a repository that lowered them does
//! not merge weaker work silently. It changes nothing: those values are the
//! repository owner's call.

use aaf_domain::config::{
    AuditScope, CrossAuditConfig, DEFAULT_MIN_AVERAGE_SCORE, DEFAULT_MIN_CRITERION_SCORE,
};

pub fn check(cfg: &CrossAuditConfig) -> Result<String, String> {
    let mut looser = Vec::new();
    if !cfg.score_gate {
        looser.push(
            "score_gate = false (strict: true): audit scores never block a merge".to_string(),
        );
    }
    if cfg.min_average_score < DEFAULT_MIN_AVERAGE_SCORE {
        looser.push(format!(
            "min_average_score = {} (strict: {DEFAULT_MIN_AVERAGE_SCORE})",
            cfg.min_average_score
        ));
    }
    if cfg.min_criterion_score < DEFAULT_MIN_CRITERION_SCORE {
        looser.push(format!(
            "min_criterion_score = {} (strict: {DEFAULT_MIN_CRITERION_SCORE})",
            cfg.min_criterion_score
        ));
    }
    if cfg.audit_scope < AuditScope::Always {
        looser.push(format!(
            "audit_scope = \"{}\" (strict: \"always\"): some changes merge with no post-gate cross-audit",
            cfg.audit_scope.as_str()
        ));
    }
    if looser.is_empty() {
        Ok(format!(
            "strict: score_gate on, min {DEFAULT_MIN_AVERAGE_SCORE}/{DEFAULT_MIN_CRITERION_SCORE}, audit_scope = \"always\""
        ))
    } else {
        Err(format!(
            "[cross_audit] looser than strict: {}",
            looser.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict() -> CrossAuditConfig {
        CrossAuditConfig {
            audit_scope: AuditScope::Always,
            score_gate: true,
            ..CrossAuditConfig::default()
        }
    }

    #[test]
    fn strict_values_pass() {
        assert!(check(&strict()).is_ok());
    }

    #[test]
    fn lowered_thresholds_and_scope_are_named() {
        let live = CrossAuditConfig {
            audit_scope: AuditScope::Large,
            min_average_score: 90,
            min_criterion_score: 85,
            ..strict()
        };
        let why = check(&live).unwrap_err();
        assert!(why.contains("min_average_score = 90 (strict: 95)"), "{why}");
        assert!(
            why.contains("min_criterion_score = 85 (strict: 90)"),
            "{why}"
        );
        assert!(why.contains("audit_scope = \"large\""), "{why}");
    }
}
