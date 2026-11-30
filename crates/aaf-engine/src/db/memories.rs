//! SQLite v8 implementation of [`aaf_domain::memory::MemoryStore`].

use aaf_domain::memory::rank::select_prune_candidates;
use aaf_domain::memory::{
    MAX_MEMORIES_PER_REPO, MEMORY_REINFORCE_DELTA, MemoryCategory, MemoryPruneSummary,
    MemorySourceKind, MemoryStore, NewRepoMemory, RepoMemory, UpsertMemoryOutcome,
    validate_memory_content_and_confidence, validate_new_memory,
};
use aaf_domain::ports::{PortError, PortResult};
use rusqlite::{OptionalExtension, Row, params};

use super::Db;

const MEMORY_SCHEMA_VERSION: i64 = 8;

impl Db {
    /// Returns `(run_id, task_id, created_at)` injection rows joined to
    /// `repo_memories.repo_root` for deduplicated observational telemetry.
    pub fn memory_injection_pairs_for_repo(
        &self,
        repo_root: &str,
    ) -> PortResult<Vec<(String, String, i64)>> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(Vec::new());
        }
        let repo = repo_root.to_string();
        self.call(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT i.run_id, i.task_id, i.created_at \
                     FROM repo_memory_injections i \
                     JOIN repo_memories m ON m.id = i.memory_id \
                     WHERE m.repo_root = ?1",
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
            let rows = stmt
                .query_map(params![repo], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| PortError::Io(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| PortError::Io(e.to_string()))?);
            }
            Ok(out)
        })
    }

    /// Counts reinforcement rows for `repo_root` (optionally since `since_ts`).
    pub fn memory_reinforcement_count_for_repo(
        &self,
        repo_root: &str,
        since_ts: Option<i64>,
    ) -> PortResult<u64> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(0);
        }
        let repo = repo_root.to_string();
        self.call(move |conn| {
            let count: i64 = match since_ts {
                Some(since) => conn
                    .query_row(
                        "SELECT COUNT(*) \
                         FROM repo_memory_reinforcements r \
                         JOIN repo_memories m ON m.id = r.memory_id \
                         WHERE m.repo_root = ?1 AND r.reinforced_at >= ?2",
                        params![repo, since],
                        |r| r.get(0),
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?,
                None => conn
                    .query_row(
                        "SELECT COUNT(*) \
                         FROM repo_memory_reinforcements r \
                         JOIN repo_memories m ON m.id = r.memory_id \
                         WHERE m.repo_root = ?1",
                        params![repo],
                        |r| r.get(0),
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?,
            };
            Ok(u64::try_from(count.max(0)).unwrap_or(0))
        })
    }
}

fn row_to_memory(row: &Row<'_>) -> rusqlite::Result<RepoMemory> {
    let cat_str: String = row.get(2)?;
    let src_str: String = row.get(8)?;
    let category = MemoryCategory::parse(&cat_str).unwrap_or(MemoryCategory::Convention);
    let source_kind = MemorySourceKind::parse(&src_str).unwrap_or(MemorySourceKind::Cli);
    let conf_i: i64 = row.get(6)?;
    let hits_i: i64 = row.get(7)?;
    Ok(RepoMemory {
        id: row.get(0)?,
        repo_root: row.get(1)?,
        category,
        scope_glob: row.get(3)?,
        key: row.get(4)?,
        content: row.get(5)?,
        confidence: u8::try_from(conf_i.clamp(0, 100)).unwrap_or(0),
        hits: u64::try_from(hits_i.max(0)).unwrap_or(0),
        source_kind,
        source_task_id: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        last_used_at: row.get(12)?,
        expires_at: row.get(13)?,
    })
}

fn select_all_for_repo(
    conn: &rusqlite::Connection,
    repo_root: &str,
) -> PortResult<Vec<RepoMemory>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, repo_root, category, scope_glob, key, content, confidence, hits, \
                    source_kind, source_task_id, created_at, updated_at, last_used_at, expires_at \
             FROM repo_memories \
             WHERE repo_root = ?1 \
             ORDER BY confidence DESC, updated_at DESC, id ASC",
        )
        .map_err(|e| PortError::Io(e.to_string()))?;
    let rows = stmt
        .query_map(params![repo_root], row_to_memory)
        .map_err(|e| PortError::Io(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| PortError::Io(e.to_string()))?);
    }
    Ok(out)
}

impl MemoryStore for Db {
    fn upsert_memory(&self, mem: &NewRepoMemory) -> PortResult<RepoMemory> {
        Ok(self.upsert_memory_with_evictions(mem)?.memory)
    }

    fn upsert_memory_with_evictions(&self, mem: &NewRepoMemory) -> PortResult<UpsertMemoryOutcome> {
        validate_new_memory(mem).map_err(PortError::Invalid)?;
        let m = mem.clone();
        self.write(move |tx| {
            let mut evicted_ids = Vec::new();
            let existing_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM repo_memories WHERE repo_root = ?1 AND category = ?2 AND key = ?3",
                    params![m.repo_root, m.category.as_str(), m.key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| PortError::Io(e.to_string()))?;

            if let Some(id) = existing_id {
                // Upsert updates content/scope/expiry/updated_at; for distilled
                // rows it never raises confidence on repeat Clear (prevents self-amplification).
                let is_cli = m.source_kind == MemorySourceKind::Cli;
                if is_cli {
                    tx.execute(
                        "UPDATE repo_memories \
                         SET scope_glob = ?1, content = ?2, confidence = ?3, \
                             source_kind = 'cli', source_task_id = NULL, \
                             updated_at = ?4, expires_at = ?5 \
                         WHERE id = ?6",
                        params![
                            m.scope_glob,
                            m.content.trim(),
                            i64::from(m.confidence),
                            m.now,
                            m.expires_at,
                            id
                        ],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                } else {
                    tx.execute(
                        "UPDATE repo_memories \
                         SET scope_glob = ?1, content = ?2, updated_at = ?3, expires_at = ?4 \
                         WHERE id = ?5",
                        params![m.scope_glob, m.content.trim(), m.now, m.expires_at, id],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                }
            } else {
                let count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM repo_memories WHERE repo_root = ?1",
                        params![m.repo_root],
                        |r| r.get(0),
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                let current = usize::try_from(count.max(0)).unwrap_or(0);
                if current >= MAX_MEMORIES_PER_REPO {
                    // Evict enough lowest-ranked rows so the subsequent insert
                    // ALWAYS lands at <= MAX_MEMORIES_PER_REPO (never 201+).
                    let mut all = select_all_for_repo(tx, &m.repo_root)?;
                    let prune = select_prune_candidates(&all, m.now, 0, false);
                    let mut to_delete: Vec<i64> = prune.deleted_ids;
                    let target_after_evict = MAX_MEMORIES_PER_REPO.saturating_sub(1);
                    if all.len().saturating_sub(to_delete.len()) > target_after_evict {
                        all.retain(|r| !to_delete.contains(&r.id));
                        all.sort_by_key(|r| {
                            (
                                aaf_domain::memory::effective_confidence(
                                    r.confidence,
                                    r.updated_at,
                                    m.now,
                                ),
                                r.updated_at,
                                r.id,
                            )
                        });
                        let need = all.len().saturating_sub(target_after_evict);
                        for victim in all.iter().take(need) {
                            to_delete.push(victim.id);
                        }
                    }
                    for del_id in &to_delete {
                        delete_memory_cascade(tx, *del_id)?;
                    }
                    evicted_ids = to_delete;
                }
                tx.execute(
                    "INSERT INTO repo_memories ( \
                         repo_root, category, scope_glob, key, content, confidence, hits, \
                         source_kind, source_task_id, created_at, updated_at, last_used_at, expires_at \
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?9, NULL, ?10)",
                    params![
                        m.repo_root,
                        m.category.as_str(),
                        m.scope_glob,
                        m.key,
                        m.content.trim(),
                        i64::from(m.confidence),
                        m.source_kind.as_str(),
                        m.source_task_id,
                        m.now,
                        m.expires_at,
                    ],
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
            }

            let memory = tx
                .query_row(
                    "SELECT id, repo_root, category, scope_glob, key, content, confidence, hits, \
                            source_kind, source_task_id, created_at, updated_at, last_used_at, expires_at \
                     FROM repo_memories WHERE repo_root = ?1 AND category = ?2 AND key = ?3",
                    params![m.repo_root, m.category.as_str(), m.key],
                    row_to_memory,
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
            Ok(UpsertMemoryOutcome {
                memory,
                evicted_ids,
            })
        })
    }

    fn list_memory_repos(&self) -> PortResult<Vec<String>> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(Vec::new());
        }
        self.call(|conn| {
            let mut stmt = conn
                .prepare("SELECT DISTINCT repo_root FROM repo_memories ORDER BY repo_root ASC")
                .map_err(|e| PortError::Io(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| PortError::Io(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| PortError::Io(e.to_string()))?);
            }
            Ok(out)
        })
    }

    fn update_memory_by_id(
        &self,
        repo_root: &str,
        id: i64,
        content: &str,
        confidence: u8,
        expires_at: Option<i64>,
        now: i64,
    ) -> PortResult<Option<RepoMemory>> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(None);
        }
        validate_memory_content_and_confidence(content, confidence, 1)
            .map_err(PortError::Invalid)?;
        let repo = repo_root.to_string();
        let body = content.trim().to_string();
        self.write(move |tx| {
            let changed = tx
                .execute(
                    "UPDATE repo_memories \
                     SET content = ?1, confidence = ?2, expires_at = ?3, \
                         source_kind = 'cli', source_task_id = NULL, updated_at = ?4 \
                     WHERE id = ?5 AND repo_root = ?6",
                    params![body, i64::from(confidence), expires_at, now, id, repo],
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
            if changed == 0 {
                return Ok(None);
            }
            let updated = tx
                .query_row(
                    "SELECT id, repo_root, category, scope_glob, key, content, confidence, hits, \
                            source_kind, source_task_id, created_at, updated_at, last_used_at, expires_at \
                     FROM repo_memories WHERE id = ?1",
                    params![id],
                    row_to_memory,
                )
                .optional()
                .map_err(|e| PortError::Io(e.to_string()))?;
            Ok(updated)
        })
    }

    fn delete_memory(&self, repo_root: &str, id: i64) -> PortResult<bool> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(false);
        }
        let repo = repo_root.to_string();
        self.write(move |tx| {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM repo_memories WHERE id = ?1 AND repo_root = ?2",
                    params![id, repo],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| PortError::Io(e.to_string()))?;
            if exists.is_none() {
                return Ok(false);
            }
            delete_memory_cascade(tx, id)?;
            Ok(true)
        })
    }

    fn get_memory(&self, id: i64) -> PortResult<RepoMemory> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Err(PortError::NotFound(format!("memory {id}")));
        }
        self.call(move |conn| {
            conn.query_row(
                "SELECT id, repo_root, category, scope_glob, key, content, confidence, hits, \
                        source_kind, source_task_id, created_at, updated_at, last_used_at, expires_at \
                 FROM repo_memories WHERE id = ?1",
                params![id],
                row_to_memory,
            )
            .optional()
            .map_err(|e| PortError::Io(e.to_string()))?
            .ok_or_else(|| PortError::NotFound(format!("memory {id}")))
        })
    }

    fn list_memories(&self, repo_root: &str) -> PortResult<Vec<RepoMemory>> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(Vec::new());
        }
        let repo = repo_root.to_string();
        self.call(move |conn| select_all_for_repo(conn, &repo))
    }

    fn record_memory_injections(
        &self,
        run_id: &str,
        task_id: &str,
        memory_ids: &[i64],
        now: i64,
    ) -> PortResult<()> {
        if memory_ids.is_empty() || self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(());
        }
        let run_id = run_id.to_string();
        let task_id = task_id.to_string();
        let ids = memory_ids.to_vec();
        self.write(move |tx| {
            for id in ids {
                tx.execute(
                    "INSERT OR IGNORE INTO repo_memory_injections (run_id, memory_id, task_id, created_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![run_id, id, task_id, now],
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
                // Injection updates ONLY `last_used_at` — never `confidence`, `hits`, or `updated_at`.
                tx.execute(
                    "UPDATE repo_memories SET last_used_at = ?1 WHERE id = ?2",
                    params![now, id],
                )
                .map_err(|e| PortError::Io(e.to_string()))?;
            }
            Ok(())
        })
    }

    fn reinforce_memories_for_task(&self, task_id: &str, now: i64) -> PortResult<u64> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(0);
        }
        let tid = task_id.to_string();
        self.write(move |tx| {
            let mut stmt = tx
                .prepare("SELECT DISTINCT memory_id FROM repo_memory_injections WHERE task_id = ?1")
                .map_err(|e| PortError::Io(e.to_string()))?;
            let ids: Vec<i64> = stmt
                .query_map(params![tid], |r| r.get(0))
                .map_err(|e| PortError::Io(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| PortError::Io(e.to_string()))?;
            drop(stmt);

            let mut reinforced = 0u64;
            for mem_id in ids {
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO repo_memory_reinforcements (memory_id, task_id, reinforced_at) \
                         VALUES (?1, ?2, ?3)",
                        params![mem_id, tid, now],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                if inserted > 0 {
                    let updated = tx
                        .execute(
                            "UPDATE repo_memories \
                             SET confidence = MIN(100, confidence + ?1), \
                                 hits = hits + 1, \
                                 updated_at = ?2 \
                             WHERE id = ?3",
                            params![i64::from(MEMORY_REINFORCE_DELTA), now, mem_id],
                        )
                        .map_err(|e| PortError::Io(e.to_string()))?;
                    if updated > 0 {
                        reinforced += 1;
                    }
                }
            }
            Ok(reinforced)
        })
    }

    fn prune_memories(
        &self,
        repo_root: &str,
        now: i64,
        below_confidence: u8,
        expired_only: bool,
        dry_run: bool,
    ) -> PortResult<MemoryPruneSummary> {
        if self.schema_version() < MEMORY_SCHEMA_VERSION {
            return Ok(MemoryPruneSummary::default());
        }
        let repo = repo_root.to_string();
        if dry_run {
            return self.call(move |conn| {
                let all = select_all_for_repo(conn, &repo)?;
                Ok(select_prune_candidates(
                    &all,
                    now,
                    below_confidence,
                    expired_only,
                ))
            });
        }
        self.write(move |tx| {
            let all = select_all_for_repo(tx, &repo)?;
            let summary = select_prune_candidates(&all, now, below_confidence, expired_only);
            for id in &summary.deleted_ids {
                delete_memory_cascade(tx, *id)?;
            }
            Ok(summary)
        })
    }
}

fn delete_memory_cascade(tx: &rusqlite::Connection, id: i64) -> PortResult<()> {
    tx.execute(
        "DELETE FROM repo_memory_reinforcements WHERE memory_id = ?1",
        params![id],
    )
    .map_err(|e| PortError::Io(e.to_string()))?;
    tx.execute(
        "DELETE FROM repo_memory_injections WHERE memory_id = ?1",
        params![id],
    )
    .map_err(|e| PortError::Io(e.to_string()))?;
    tx.execute("DELETE FROM repo_memories WHERE id = ?1", params![id])
        .map_err(|e| PortError::Io(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn port_rejects_oversize_utf8_bytes_and_reinforces_once_per_task() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("aaf.db")).unwrap();
        assert_eq!(db.schema_version(), crate::db::SCHEMA_VERSION);

        // 512 chars of 4-byte emoji exceeds 512 UTF-8 bytes and must be rejected.
        let oversized = NewRepoMemory {
            repo_root: "/repo".into(),
            category: MemoryCategory::Convention,
            scope_glob: "**".into(),
            key: "emoji".into(),
            content: "🚀".repeat(200),
            confidence: 70,
            source_kind: MemorySourceKind::Cli,
            source_task_id: None,
            now: 1000,
            expires_at: None,
        };
        assert!(db.upsert_memory(&oversized).is_err());

        let m = db
            .upsert_memory(&NewRepoMemory {
                repo_root: "/repo".into(),
                category: MemoryCategory::Pitfall,
                scope_glob: "crates/db/**".into(),
                key: "gate:lint".into(),
                content: "Run cargo fmt before gating.".into(),
                confidence: 60,
                source_kind: MemorySourceKind::GateRecovery,
                source_task_id: Some("t-1".into()),
                now: 1000,
                expires_at: None,
            })
            .unwrap();
        assert_eq!(m.confidence, 60);
        assert_eq!(m.hits, 0);

        // Injection updates ONLY last_used_at, not confidence/hits/updated_at.
        db.record_memory_injections("run-1", "t-2", &[m.id], 2000)
            .unwrap();
        let after_inj = db.get_memory(m.id).unwrap();
        assert_eq!(after_inj.last_used_at, Some(2000));
        assert_eq!(after_inj.confidence, 60);
        assert_eq!(after_inj.updated_at, 1000);
        assert_eq!(after_inj.hits, 0);

        // First CLEAR reinforces +5 once; second CLEAR on same task is a no-op.
        assert_eq!(db.reinforce_memories_for_task("t-2", 3000).unwrap(), 1);
        assert_eq!(db.reinforce_memories_for_task("t-2", 4000).unwrap(), 0);
        let after_reinf = db.get_memory(m.id).unwrap();
        assert_eq!(after_reinf.confidence, 65);
        assert_eq!(after_reinf.hits, 1);
        assert_eq!(after_reinf.updated_at, 3000);
    }
}
