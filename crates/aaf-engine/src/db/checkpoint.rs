//! WAL checkpoint helper for bounding `aaf.db-wal` growth.

use aaf_domain::ports::PortResult;

use super::{Db, sql_err};

impl Db {
    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` on this handle's SQLite thread,
    /// returning `(busy, log_frames, checkpointed_frames)`.
    pub fn wal_checkpoint_truncate(&self) -> PortResult<(i64, i64, i64)> {
        self.call(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(sql_err)
        })
    }

    /// Runs `PRAGMA wal_checkpoint(PASSIVE)` (non-blocking) for active daemons.
    pub fn wal_checkpoint_passive(&self) -> PortResult<(i64, i64, i64)> {
        self.call(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(sql_err)
        })
    }
}
