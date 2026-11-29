//! `UiBackend` implementation for `aaf ui`, extracted from `cmd/ui.rs` to keep
//! every file comfortably under the 600-LOC house rule.

use std::io::ErrorKind;
use std::path::Path;

use aaf_domain::ports::{Clock, EventSink, RunStore, TaskStore};
use aaf_engine::db::Db;
use aaf_engine::executors::stream_log::read_tail_lines;
use aaf_engine::telemetry::{
    RunCounts, StatusQuery, TaskCounts, collect_status_from_db_with_throttle, scan_throttle,
};
use aaf_engine::watch::{WatchQuery, collect_watch_overlay_with_scan};
use aaf_engine::web_ui::{APPROVE_DISABLED_MSG, UiBackend};
use serde_json::{Value, json};

use super::actions::{collect_recent_runs, do_approve_commit, s_err};
use super::{
    CliUiBackend, DETAIL_EVENTS_LIMIT, accounts_panel, actions, decision_advice, extras, knowledge,
    proof_stop, studio,
};
use crate::cmd::board::store::open_db;
use crate::ctx::SystemClock;

impl CliUiBackend {
    pub(super) fn invalidate_status_cache(&self) {
        self.caches.invalidate_all();
    }

    pub(super) fn require_db_ro(&self) -> Result<Db, String> {
        self.ro_db
            .get()
            .map_err(|e| e.message)?
            .ok_or_else(|| "not found: database not initialized yet".into())
    }
}

impl UiBackend for CliUiBackend {
    fn report_json(&self, since_hours: Option<u64>) -> Result<Value, String> {
        self.report_json_scoped(since_hours, None)
    }

    fn report_json_scoped(
        &self,
        since_hours: Option<u64>,
        req_repo: Option<&str>,
    ) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        let scoped = self.repo_root.as_deref().and_then(Path::to_str);
        studio::cached_report_json(
            &self.ctx,
            &self.config_base,
            db.as_ref(),
            scoped,
            req_repo,
            since_hours,
            !self.supervisor.is_enabled(),
            self.server_started_at,
            &self.caches,
        )
    }

    fn doctor_json(&self) -> Result<Value, String> {
        self.doctor_json_scoped(None)
    }

    fn doctor_json_scoped(&self, req_repo: Option<&str>) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        let scoped = self.repo_root.as_deref().and_then(Path::to_str);
        studio::cached_doctor_json(&self.ctx, db.as_ref(), scoped, req_repo, &self.caches)
    }

    fn meta_json(&self) -> Result<Value, String> {
        let repo = self.repo_root.as_deref().and_then(Path::to_str);
        let name = self
            .repo_root
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .unwrap_or(&self.scope);
        let db = self.ro_db.get().ok().flatten();
        let repos = extras::known_repos(db.as_ref(), self.repo_root.as_deref());
        Ok(json!({
            "repo_name": name, "scope": self.scope, "repo_root": repo,
            "read_only": self.read_only, "allow_approve": self.allow_approve,
            "repos": repos, "version": env!("CARGO_PKG_VERSION"),
        }))
    }

    fn status_json(&self) -> Result<Value, String> {
        if let Ok(cached) = self.caches.cached_status_or_gen() {
            return Ok(cached);
        }
        let _refresh = self
            .caches
            .status_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let start_gen = match self.caches.cached_status_or_gen() {
            Ok(cached) => return Ok(cached),
            Err(g) => g,
        };
        let db = self.ro_db.get().map_err(|e| e.message)?;
        let (now, repo) = (
            SystemClock.now(),
            self.repo_root.as_deref().and_then(Path::to_str),
        );
        let (throttle_snap, slot_entries) = scan_throttle(&self.ctx.data_dir);
        let drain_active = throttle_snap.drain_lock_present;
        let (mut out, accounts_summary) = match db.as_ref() {
            Some(db) => {
                let cost = self.ctx.cost_policy(db);
                let q = StatusQuery {
                    repo_root: repo,
                    data_dir: Some(&self.ctx.data_dir),
                    now,
                    cost: &cost,
                };
                let s = collect_status_from_db_with_throttle(db, &q, throttle_snap)
                    .map_err(|e| e.to_string())?;
                let val = serde_json::to_value(&s).map_err(|e| e.to_string())?;
                (val, s.accounts)
            }
            None => (
                json!({
                    "frozen": false, "consecutive_root_fails": 0, "repo_root": repo,
                    "counts": TaskCounts::default(), "blocked_reasons": {},
                    "runs": RunCounts::default(), "tokens_in": 0, "tokens_out": 0,
                    "estimated_cost_usd": null, "cost_basis": "none", "accounts": [],
                    "throttle": throttle_snap,
                }),
                Vec::new(),
            ),
        };
        let eff = self.ctx.load_config(&self.config_base).ok();
        let wq = WatchQuery {
            scope: &self.scope,
            repo_root: self.repo_root.as_deref(),
            data_dir: &self.ctx.data_dir,
            selection: eff
                .as_ref()
                .map(|c| c.global.accounts.selection)
                .unwrap_or_default(),
            executor: eff
                .as_ref()
                .map_or("claude", |c| c.repo.run.executor.as_str()),
            now,
        };
        let pressure = self.caches.cached_pressure();
        let watch = collect_watch_overlay_with_scan(
            &wq,
            db.as_ref(),
            &accounts_summary,
            pressure,
            drain_active,
            &slot_entries,
        )
        .ok();
        if let Value::Object(ref mut map) = out {
            let runs = db
                .as_ref()
                .map(|d| collect_recent_runs(d, repo))
                .unwrap_or_default();
            let freeze_thresh = eff
                .as_ref()
                .map_or(3, |c| c.repo.unblocker.global_freeze_consecutive_fails);
            map.insert("scope".into(), json!(self.scope));
            map.insert("freeze_threshold".into(), json!(freeze_thresh));
            map.insert(
                "heavy_slots".into(),
                json!(watch.as_ref().map(|w| &w.heavy_slots)),
            );
            map.insert(
                "watch_accounts".into(),
                json!(watch.as_ref().map(|w| &w.accounts)),
            );
            map.insert(
                "receipt".into(),
                json!(watch.as_ref().and_then(|w| w.receipt.as_ref())),
            );
            map.insert("recent_runs".into(), json!(runs));
            map.insert("supervisor".into(), self.supervisor.status_json());
        }
        self.caches.store_status_if_current(start_gen, &out);
        Ok(out)
    }

    fn board_json(&self, state: Option<&str>) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        let repo = self.repo_root.as_deref().and_then(Path::to_str);
        actions::build_board_json(db.as_ref(), &self.scope, repo, state)
    }

    fn task_detail_json(&self, task_id: &str) -> Result<Value, String> {
        let db = self.require_db_ro()?;
        let task = db.get_task(task_id).map_err(s_err)?;
        let plan = extras::plan_detail_json(&db, &task);
        let decision_advice = decision_advice::read_for_task(&self.ctx, &task, &plan);
        Ok(json!({
            "task": task,
            "plan": plan,
            "decision_advice": decision_advice,
            "deps": db.deps_of(task_id).map_err(s_err)?,
            "runs": db.runs_for_task(task_id).map_err(s_err)?,
            "events": db.events_for_task(task_id, DETAIL_EVENTS_LIMIT).map_err(s_err)?,
        }))
    }

    fn task_diff_json(&self, task_id: &str) -> Result<Value, String> {
        extras::read_task_diff(&self.require_db_ro()?, &self.ctx, task_id)
    }

    fn task_proof_json(&self, task_id: &str) -> Result<Value, String> {
        proof_stop::read_task_proof(&self.require_db_ro()?, &self.ctx, task_id)
    }

    fn task_proof_image(&self, task_id: &str, idx: usize) -> Result<Vec<u8>, String> {
        proof_stop::read_task_proof_image(&self.require_db_ro()?, &self.ctx, task_id, idx)
    }

    fn create_task_json(&self, body: &Value) -> Result<Value, String> {
        if self.read_only {
            return Err("refused: server is running in read-only mode".into());
        }
        let res = extras::do_create_task(&self.ctx, self.repo_root.as_deref(), body)?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn accounts_json(&self, refresh: bool) -> Result<Value, String> {
        let db = if refresh && !self.read_only {
            None
        } else {
            self.ro_db.get().map_err(|e| e.message)?
        };
        let scoped = self.repo_root.as_deref();
        let res = accounts_panel::read_accounts_panel(
            db.as_ref(),
            &self.ctx,
            &self.config_base,
            scoped,
            self.read_only,
            refresh,
        )?;
        if refresh {
            self.invalidate_status_cache();
        }
        Ok(res)
    }

    fn handover_json(&self, task_id: &str) -> Result<Value, String> {
        actions::build_handover_json(&self.require_db_ro()?, &self.ctx, task_id)
    }

    fn approve_preview_json(&self, task_id: &str) -> Result<Value, String> {
        actions::build_approve_preview_json(self.require_db_ro()?, &self.ctx, task_id)
    }

    fn approve_commit(&self, id: &str, expected_fp: &str, reviewer: &str) -> Result<Value, String> {
        if self.read_only || !self.allow_approve {
            return Err(format!("refused: {APPROVE_DISABLED_MSG}"));
        }
        let db = open_db(&self.ctx).map_err(|e| e.message)?;
        let res = do_approve_commit(&db, &self.ctx, id, expected_fp, reviewer)?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn mutate_task(&self, action: &str, task_id: &str, note: &str) -> Result<Value, String> {
        if self.read_only {
            return Err("refused: server is running in read-only mode".into());
        }
        if matches!(action, "supervisor_toggle" | "supervisor_repos") {
            let res = self.supervisor.handle_action(action, note);
            if res.is_ok() {
                self.invalidate_status_cache();
            }
            return res;
        }
        if action.starts_with("cc_") {
            let res = accounts_panel::dispatch_cc_action(
                &self.ctx,
                self.repo_root.as_deref(),
                action,
                task_id,
                note,
            );
            if res.is_ok() {
                self.invalidate_status_cache();
            }
            return res;
        }
        let db = open_db(&self.ctx).map_err(|e| e.message)?;
        let repo = self.repo_root.as_deref().and_then(Path::to_str);
        let res = actions::dispatch_db_action(
            &db,
            &self.ctx,
            &self.config_base,
            repo,
            action,
            task_id,
            note,
        );
        if res.is_ok() {
            self.invalidate_status_cache();
        }
        res
    }

    fn task_pipeline_json(&self, task_id: &str) -> Result<Value, String> {
        actions::read_task_pipeline(&self.require_db_ro()?, task_id)
    }

    fn sop_runs_json(&self) -> Result<Value, String> {
        actions::read_sop_runs(&self.ctx)
    }

    fn mutate_task_with_comments(
        &self,
        action: &str,
        task_id: &str,
        note: &str,
        comments: &[Value],
    ) -> Result<Value, String> {
        let combined = actions::parse_and_format_comments(action, note, comments)?;
        self.mutate_task(action, task_id, &combined)
    }

    fn stream_tail_lines(&self, run_id: &str, max_lines: usize) -> Result<Vec<String>, String> {
        match read_tail_lines(&self.ctx.data_dir, run_id, max_lines) {
            Ok(lines) => Ok(lines),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn memories_json(
        &self,
        repo: Option<&str>,
        category: Option<&str>,
        status: Option<&str>,
    ) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        knowledge::list_memories_json(
            db.as_ref(),
            self.repo_root.as_deref(),
            repo,
            category,
            status,
            SystemClock.now(),
        )
    }

    fn create_memory_json(&self, body: &Value) -> Result<Value, String> {
        let res = knowledge::create_memory_json(
            &self.ctx,
            self.repo_root.as_deref(),
            self.read_only,
            body,
            SystemClock.now(),
        )?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn update_memory_json(&self, id: i64, body: &Value) -> Result<Value, String> {
        let res = knowledge::update_memory_json(
            &self.ctx,
            self.repo_root.as_deref(),
            self.read_only,
            id,
            body,
            SystemClock.now(),
        )?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn delete_memory_json(&self, id: i64, repo: Option<&str>) -> Result<Value, String> {
        let res = knowledge::delete_memory_json(
            &self.ctx,
            self.repo_root.as_deref(),
            self.read_only,
            id,
            repo,
        )?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn prune_memories_preview_json(
        &self,
        repo: Option<&str>,
        below: Option<u8>,
        expired_only: bool,
    ) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        knowledge::prune_preview_json(
            db.as_ref(),
            self.repo_root.as_deref(),
            repo,
            below,
            expired_only,
            SystemClock.now(),
        )
    }

    fn prune_memories_apply_json(&self, body: &Value) -> Result<Value, String> {
        let res = knowledge::prune_apply_json(
            &self.ctx,
            self.repo_root.as_deref(),
            self.read_only,
            body,
            SystemClock.now(),
        )?;
        self.invalidate_status_cache();
        Ok(res)
    }

    fn skills_json(&self, repo: Option<&str>) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        knowledge::skills_list_json(db.as_ref(), self.repo_root.as_deref(), repo)
    }

    fn skills_match_json(&self, body: &Value) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        knowledge::skills_match_json(&self.ctx, db.as_ref(), self.repo_root.as_deref(), body)
    }

    fn knowledge_summary_json(
        &self,
        repo: Option<&str>,
        since_hours: Option<u64>,
    ) -> Result<Value, String> {
        let db = self.ro_db.get().map_err(|e| e.message)?;
        knowledge::summary_json(
            db.as_ref(),
            self.repo_root.as_deref(),
            repo,
            since_hours,
            SystemClock.now(),
        )
    }
}
