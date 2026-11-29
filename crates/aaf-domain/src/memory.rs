//! Structured long-term per-repository memory types, validation, decay,
//! ranking, and storage port trait (`aaf 0.7.0`).
//!
//! Pure domain module: zero I/O, zero external regex/YAML dependencies.

pub mod glob;
pub mod rank;

use serde::{Deserialize, Serialize};

use crate::ports::PortResult;

pub const MAX_KEY_BYTES: usize = 64;
pub const MAX_SCOPE_GLOB_BYTES: usize = 128;
pub const MAX_CONTENT_BYTES: usize = 512;
pub const MAX_MEMORIES_PER_REPO: usize = 200;
pub const MEMORY_DECAY_STEP_DAYS: i64 = 14;
pub const MEMORY_DECAY_STEP_POINTS: u8 = 3;
pub const MEMORY_EVICT_BELOW_CONFIDENCE: u8 = 20;
pub const MEMORY_REINFORCE_DELTA: u8 = 5;
pub const MEMORY_MACHINE_TTL_SECS: i64 = 90 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Convention,
    Pitfall,
    Path,
    Test,
}

impl MemoryCategory {
    pub const ALL: [MemoryCategory; 4] = [
        MemoryCategory::Convention,
        MemoryCategory::Pitfall,
        MemoryCategory::Path,
        MemoryCategory::Test,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MemoryCategory::Convention => "convention",
            MemoryCategory::Pitfall => "pitfall",
            MemoryCategory::Path => "path",
            MemoryCategory::Test => "test",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(s.trim()))
    }
}

/// Strictly closed provenance set — agents can NEVER self-author memories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceKind {
    Cli,
    GateRecovery,
    AuditRework,
}

impl MemorySourceKind {
    pub const ALL: [MemorySourceKind; 3] = [
        MemorySourceKind::Cli,
        MemorySourceKind::GateRecovery,
        MemorySourceKind::AuditRework,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MemorySourceKind::Cli => "cli",
            MemorySourceKind::GateRecovery => "gate_recovery",
            MemorySourceKind::AuditRework => "audit_rework",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str().eq_ignore_ascii_case(s.trim()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMemory {
    pub id: i64,
    pub repo_root: String,
    pub category: MemoryCategory,
    pub scope_glob: String,
    pub key: String,
    pub content: String,
    pub confidence: u8,
    pub hits: u64,
    pub source_kind: MemorySourceKind,
    pub source_task_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
}

/// Validated input for creating or upserting one structured repo memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRepoMemory {
    pub repo_root: String,
    pub category: MemoryCategory,
    pub scope_glob: String,
    pub key: String,
    pub content: String,
    pub confidence: u8,
    pub source_kind: MemorySourceKind,
    pub source_task_id: Option<String>,
    pub now: i64,
    pub expires_at: Option<i64>,
}

/// Summary of rows removed (or eligible in `--dry-run`) during memory pruning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPruneSummary {
    pub expired: u64,
    pub low_confidence: u64,
    pub over_cap: u64,
    pub deleted_ids: Vec<i64>,
}

impl MemoryPruneSummary {
    pub fn total(&self) -> u64 {
        self.expired + self.low_confidence + self.over_cap
    }
}

/// Sanitizes a key to lowercase ASCII `[a-z0-9_:\-.]` within [`MAX_KEY_BYTES`].
pub fn sanitize_memory_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
        .take(MAX_KEY_BYTES)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Shared validator for memory `content` (1..=512 UTF-8 bytes, no NUL) and
/// `confidence` (`min_confidence..=100`). Used by both `validate_new_memory`
/// and `MemoryStore::update_memory_by_id` so update paths never drift.
pub fn validate_memory_content_and_confidence(
    content: &str,
    confidence: u8,
    min_confidence: u8,
) -> Result<(), String> {
    let trimmed = content.trim();
    if trimmed.is_empty() || content.len() > MAX_CONTENT_BYTES {
        return Err(format!(
            "content must be 1..={MAX_CONTENT_BYTES} UTF-8 bytes"
        ));
    }
    if content.bytes().any(|b| b == 0) {
        return Err("content must not contain NUL bytes".to_string());
    }
    if confidence < min_confidence || confidence > 100 {
        return Err(format!("confidence must be in {min_confidence}..=100"));
    }
    Ok(())
}

/// Enforces all anti-poisoning and UTF-8 byte-length invariants before persistence.
pub fn validate_new_memory(m: &NewRepoMemory) -> Result<(), String> {
    if m.repo_root.trim().is_empty() {
        return Err("repo_root must not be empty".to_string());
    }
    if m.key.is_empty() || m.key.len() > MAX_KEY_BYTES {
        return Err(format!("key must be 1..={MAX_KEY_BYTES} UTF-8 bytes"));
    }
    if sanitize_memory_key(&m.key) != m.key {
        return Err("key must be lowercase ASCII [a-z0-9_:-.]".to_string());
    }
    if m.scope_glob.is_empty() || m.scope_glob.len() > MAX_SCOPE_GLOB_BYTES {
        return Err(format!(
            "scope_glob must be 1..={MAX_SCOPE_GLOB_BYTES} UTF-8 bytes"
        ));
    }
    let allow_wildcard_all =
        m.source_kind == MemorySourceKind::Cli && m.category == MemoryCategory::Convention;
    glob::validate_scope_glob(&m.scope_glob, allow_wildcard_all)?;
    validate_memory_content_and_confidence(&m.content, m.confidence, 0)?;
    match m.source_kind {
        MemorySourceKind::Cli if m.source_task_id.is_some() => {
            return Err("cli memory must not carry source_task_id".to_string());
        }
        MemorySourceKind::GateRecovery | MemorySourceKind::AuditRework
            if m.source_task_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty()) =>
        {
            return Err("distilled memory requires source_task_id".to_string());
        }
        _ => {}
    }
    Ok(())
}

/// Read-time confidence decay based strictly on `updated_at` (never `last_used_at`),
/// so repeated prompt injection alone cannot keep a stale memory alive forever.
pub fn effective_confidence(confidence: u8, updated_at: i64, now: i64) -> u8 {
    let age_secs = now.saturating_sub(updated_at).max(0);
    let age_days = age_secs / 86_400;
    let steps = (age_days / MEMORY_DECAY_STEP_DAYS).min(u8::MAX as i64) as u8;
    confidence.saturating_sub(steps.saturating_mul(MEMORY_DECAY_STEP_POINTS))
}

/// Result of upserting a repository memory, including any row IDs evicted to
/// stay within `MAX_MEMORIES_PER_REPO`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertMemoryOutcome {
    pub memory: RepoMemory,
    #[serde(default)]
    pub evicted_ids: Vec<i64>,
}

/// Port trait for structured repository memory persistence.
pub trait MemoryStore: Send + Sync {
    fn upsert_memory(&self, mem: &NewRepoMemory) -> PortResult<RepoMemory>;
    /// Upserts `mem` and reports any evicted row IDs when enforcing the 200-row cap.
    fn upsert_memory_with_evictions(&self, mem: &NewRepoMemory) -> PortResult<UpsertMemoryOutcome> {
        Ok(UpsertMemoryOutcome {
            memory: self.upsert_memory(mem)?,
            evicted_ids: Vec::new(),
        })
    }
    fn get_memory(&self, id: i64) -> PortResult<RepoMemory>;
    fn list_memories(&self, repo_root: &str) -> PortResult<Vec<RepoMemory>>;
    /// Distinct `repo_root` values currently storing memories (empty on schema `< 8`).
    fn list_memory_repos(&self) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }
    /// Updates an existing memory row ONLY when it belongs to `repo_root`, forcing
    /// operator provenance (`source_kind = cli`, `source_task_id = None`).
    /// Returns `Ok(None)` when `id` does not exist or belongs to another repository.
    fn update_memory_by_id(
        &self,
        _repo_root: &str,
        _id: i64,
        _content: &str,
        _confidence: u8,
        _expires_at: Option<i64>,
        _now: i64,
    ) -> PortResult<Option<RepoMemory>> {
        Err(crate::ports::PortError::Invalid(
            "update_memory_by_id is not supported by this store".into(),
        ))
    }
    /// Deletes a single memory row ONLY when it belongs to `repo_root`.
    /// Returns `Ok(false)` when `id` does not exist or belongs to another repository.
    fn delete_memory(&self, _repo_root: &str, _id: i64) -> PortResult<bool> {
        Err(crate::ports::PortError::Invalid(
            "delete_memory is not supported by this store".into(),
        ))
    }
    /// Records that `run_id` for `task_id` injected `memory_ids` (updates `last_used_at`
    /// only; never modifies `confidence`, `hits`, or `updated_at`).
    fn record_memory_injections(
        &self,
        run_id: &str,
        task_id: &str,
        memory_ids: &[i64],
        now: i64,
    ) -> PortResult<()>;
    /// Reinforces every memory previously injected into `task_id` at most once
    /// per `(memory_id, task_id)` (`confidence = min(100, confidence + 5)`, `hits += 1`).
    fn reinforce_memories_for_task(&self, task_id: &str, now: i64) -> PortResult<u64>;
    /// Prunes expired rows, rows whose effective confidence `< below_confidence`,
    /// and excess rows beyond `MAX_MEMORIES_PER_REPO` for `repo_root`.
    fn prune_memories(
        &self,
        repo_root: &str,
        now: i64,
        below_confidence: u8,
        expired_only: bool,
        dry_run: bool,
    ) -> PortResult<MemoryPruneSummary>;
}
