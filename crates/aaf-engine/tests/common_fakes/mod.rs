#![allow(
    dead_code,
    unused_imports,
    unused_macros,
    clippy::unwrap_used,
    clippy::expect_used
)]
//! Shared in-memory fake ports and deterministic helpers for `aaf-engine` integration tests.

mod macros;
pub(crate) use macros::*;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aaf_domain::account::AccountProfile;
use aaf_domain::config::RepoConfig;
use aaf_domain::gate::{
    GateMode, GateStatus, HeadLockReport, LockStatus, RECEIPT_SCHEMA_VERSION, Receipt,
    StaticFinding, StoreComplianceReport, StoreStatus,
};
use aaf_domain::ports::{
    AgentOutcome, AgentRequest, AgentRunner, Clock, LimitHit, PortError, PortResult,
};
use aaf_engine::factory::{
    AccountPool, GateRunner, GitOps, Grant, Hooks, Integration, Notifier, Settings,
};
use aaf_engine::git::{MergeOutcome, PrOutcome, TaskWorktree};
use aaf_engine::unblocker::QuotaRoute;
use aaf_engine::webhook::WebhookEvent;

pub struct AtomicClock(pub AtomicI64);

impl AtomicClock {
    pub fn new(now: i64) -> Self {
        Self(AtomicI64::new(now))
    }

    pub fn arc(now: i64) -> Arc<Self> {
        Arc::new(Self::new(now))
    }

    pub fn set(&self, now: i64) {
        self.0.store(now, Ordering::SeqCst);
    }

    pub fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for AtomicClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn notify(&self, _: &WebhookEvent) -> Result<bool, String> {
        Ok(false)
    }
}

#[derive(Default)]
pub struct RecordingNotifier(pub Mutex<Vec<WebhookEvent>>);

impl Notifier for RecordingNotifier {
    fn notify(&self, event: &WebhookEvent) -> Result<bool, String> {
        self.0.lock().unwrap().push(event.clone());
        Ok(false)
    }
}

#[derive(Default)]
pub struct StaticAccounts {
    pub profiles: Vec<AccountProfile>,
    pub wait_on_limit: bool,
}

impl StaticAccounts {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn new(profiles: Vec<AccountProfile>) -> Self {
        Self {
            profiles,
            wait_on_limit: false,
        }
    }

    pub fn with_wait(mut self) -> Self {
        self.wait_on_limit = true;
        self
    }
}

impl AccountPool for StaticAccounts {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(Some(Grant::new(self.profiles.first().cloned(), None)))
    }

    fn after_limit(&self) -> PortResult<Option<QuotaRoute>> {
        if self.wait_on_limit {
            Ok(Some(QuotaRoute::Wait))
        } else {
            Ok(None)
        }
    }

    fn report_limit(&self, _: &str, _: &LimitHit) -> PortResult<()> {
        Ok(())
    }

    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(self.profiles.clone())
    }
}

pub struct BusyAccounts;

impl AccountPool for BusyAccounts {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        Ok(None)
    }

    fn report_limit(&self, _: &str, _: &LimitHit) -> PortResult<()> {
        Ok(())
    }

    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        Ok(Vec::new())
    }
}

pub fn ok_outcome_with(text: &str, tokens_in: u64, tokens_out: u64) -> AgentOutcome {
    AgentOutcome {
        exit_code: Some(0),
        timed_out: false,
        final_text: text.to_string(),
        tokens_in,
        tokens_out,
        limit_hit: None,
        infra: None,
        log_tail: String::new(),
    }
}

pub fn ok_outcome(text: &str) -> AgentOutcome {
    ok_outcome_with(text, 40, 20)
}

pub struct QueueRunner {
    pub outcomes: Mutex<VecDeque<AgentOutcome>>,
    pub requests: Mutex<Vec<AgentRequest>>,
    pub calls: AtomicUsize,
    pub fallback_text: String,
    pub fallback_tokens: (u64, u64),
}

impl QueueRunner {
    pub fn from_texts(texts: &[&str]) -> Arc<Self> {
        Self::from_texts_with_tokens(texts, 40, 20, "ok")
    }

    pub fn from_texts_with_tokens(
        texts: &[&str],
        tokens_in: u64,
        tokens_out: u64,
        fallback_text: &str,
    ) -> Arc<Self> {
        let items = texts
            .iter()
            .map(|s| ok_outcome_with(s, tokens_in, tokens_out))
            .collect();
        Arc::new(Self {
            outcomes: Mutex::new(items),
            requests: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            fallback_text: fallback_text.to_string(),
            fallback_tokens: (tokens_in, tokens_out),
        })
    }
}

impl AgentRunner for QueueRunner {
    fn run(&self, req: &AgentRequest) -> PortResult<AgentOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req.clone());
        let next = self.outcomes.lock().unwrap().pop_front();
        Ok(next.unwrap_or_else(|| {
            ok_outcome_with(
                &self.fallback_text,
                self.fallback_tokens.0,
                self.fallback_tokens.1,
            )
        }))
    }
}

pub struct RejectingRunner;

impl AgentRunner for RejectingRunner {
    fn run(&self, _: &AgentRequest) -> PortResult<AgentOutcome> {
        Err(PortError::Invalid("unexpected agent run".into()))
    }
}

pub struct MemGit {
    pub base: PathBuf,
    pub wt_prefix: &'static str,
    pub create_dirs: bool,
    pub diff_text: String,
    pub fail_commit: bool,
    pub open_pr_skipped: bool,
    pub diffs: AtomicUsize,
    pub integrates: AtomicUsize,
    pub discards: AtomicUsize,
    pub fetches: AtomicUsize,
    pub is_merged_calls: AtomicUsize,
    pub merged: Mutex<HashSet<String>>,
    pub pr_notes: Mutex<Vec<Option<String>>>,
}

impl MemGit {
    pub fn new(base: PathBuf) -> Self {
        Self {
            base,
            wt_prefix: "wt-",
            create_dirs: true,
            diff_text: "diff --git a/src/lib.rs b/src/lib.rs\n+pub fn ok() {}\n".into(),
            fail_commit: false,
            open_pr_skipped: false,
            diffs: AtomicUsize::new(0),
            integrates: AtomicUsize::new(0),
            discards: AtomicUsize::new(0),
            fetches: AtomicUsize::new(0),
            is_merged_calls: AtomicUsize::new(0),
            merged: Mutex::new(HashSet::new()),
            pr_notes: Mutex::new(Vec::new()),
        }
    }

    pub fn with_wt_prefix(mut self, prefix: &'static str) -> Self {
        self.wt_prefix = prefix;
        self
    }

    pub fn with_create_dirs(mut self, create: bool) -> Self {
        self.create_dirs = create;
        self
    }

    pub fn with_diff(mut self, diff: impl Into<String>) -> Self {
        self.diff_text = diff.into();
        self
    }

    pub fn with_fail_commit(mut self, fail: bool) -> Self {
        self.fail_commit = fail;
        self
    }

    pub fn with_open_pr_skipped(mut self, skipped: bool) -> Self {
        self.open_pr_skipped = skipped;
        self
    }

    pub fn arc(self) -> Arc<Self> {
        Arc::new(self)
    }

    pub fn mark_merged(&self, task_id: &str) {
        self.merged.lock().unwrap().insert(task_id.to_string());
    }
}

impl GitOps for MemGit {
    fn task_worktree(&self, id: &str) -> PortResult<TaskWorktree> {
        let path = self.base.join(format!("{}{id}", self.wt_prefix));
        if self.create_dirs {
            std::fs::create_dir_all(&path).unwrap();
        }
        Ok(TaskWorktree {
            path,
            branch: format!("aaf/{id}"),
        })
    }

    fn commit_all(&self, _: &TaskWorktree, _: &str) -> PortResult<()> {
        if self.fail_commit {
            return Err(PortError::Io("skip".into()));
        }
        Ok(())
    }

    fn has_changes(&self, _: &TaskWorktree) -> PortResult<bool> {
        Ok(true)
    }

    fn diff(&self, _: &TaskWorktree) -> PortResult<String> {
        self.diffs.fetch_add(1, Ordering::SeqCst);
        Ok(self.diff_text.clone())
    }

    fn integrate(&self, ids: &[String]) -> PortResult<Integration> {
        let n = self.integrates.fetch_add(1, Ordering::SeqCst);
        let path = self.base.join(format!("clean-{n}"));
        if self.create_dirs {
            std::fs::create_dir_all(&path).unwrap();
        }
        Ok(Integration {
            tree: TaskWorktree {
                path,
                branch: format!("aaf/clean-{n}"),
            },
            merged: ids.to_vec(),
            conflicted: Vec::new(),
        })
    }

    fn discard(&self, _: &Integration) -> PortResult<()> {
        self.discards.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn rebase(&self, _: &TaskWorktree) -> PortResult<Vec<String>> {
        Ok(Vec::new())
    }

    fn base_sha(&self) -> PortResult<String> {
        Ok("base0".into())
    }

    fn merge(
        &self,
        _: &TaskWorktree,
        _: &dyn Fn(&Path) -> Result<bool, String>,
    ) -> PortResult<MergeOutcome> {
        Ok(MergeOutcome::Merged {
            new_base_sha: "base1".into(),
        })
    }

    fn open_pr(
        &self,
        _: &TaskWorktree,
        _: &str,
        _: &Receipt,
        note: Option<&str>,
    ) -> PortResult<PrOutcome> {
        self.pr_notes.lock().unwrap().push(note.map(str::to_string));
        if self.open_pr_skipped {
            Ok(PrOutcome::Skipped {
                reason: "fake".into(),
            })
        } else {
            Ok(PrOutcome::Opened {
                url: "https://example.test/pr/1".into(),
            })
        }
    }

    fn fetch_base(&self) -> PortResult<()> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn is_merged(&self, task_id: &str) -> PortResult<bool> {
        self.is_merged_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.merged.lock().unwrap().contains(task_id))
    }

    fn cleanup(&self, _: &str) -> PortResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct ClearGate {
    pub cfg_hash: String,
    pub tree_fp_override: Option<String>,
    pub head_sha: Option<String>,
    pub base_sha: Option<String>,
    pub delay_ms: u64,
    pub findings: Vec<StaticFinding>,
    pub unresolved: Vec<String>,
    pub created_at: i64,
}

impl ClearGate {
    pub fn with_cfg_hash(cfg_hash: impl Into<String>) -> Self {
        Self {
            cfg_hash: cfg_hash.into(),
            tree_fp_override: None,
            head_sha: Some("head1".into()),
            base_sha: Some("base0".into()),
            delay_ms: 0,
            findings: Vec::new(),
            unresolved: Vec::new(),
            created_at: 2000,
        }
    }
}

impl GateRunner for ClearGate {
    fn run(&self, tree: &Path) -> PortResult<Receipt> {
        if self.delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.delay_ms));
        }
        let name = tree
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tree_fp = self
            .tree_fp_override
            .clone()
            .unwrap_or_else(|| format!("git-tree:{name}"));
        let store_compliance = if self.unresolved.is_empty() {
            StoreComplianceReport::not_applicable()
        } else {
            StoreComplianceReport {
                status: StoreStatus::Clear,
                critical: 0,
                warnings: 0,
                unresolved: self.unresolved.clone(),
                findings: Vec::new(),
            }
        };
        Ok(Receipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            repo_root: tree.to_string_lossy().into_owned(),
            tree_fp,
            head_sha: self.head_sha.clone(),
            base_sha: self.base_sha.clone(),
            mode: GateMode::Scoped,
            status: GateStatus::Clear,
            reasons: Vec::new(),
            config_hash: self.cfg_hash.clone(),
            commands: Vec::new(),
            static_findings: self.findings.clone(),
            suppressions: 0,
            head_lock: self.head_lock(tree)?,
            store_compliance,
            strip_compiler_wrappers: false,
            created_at: self.created_at,
        })
    }

    fn head_lock(&self, _: &Path) -> PortResult<HeadLockReport> {
        Ok(HeadLockReport {
            status: LockStatus::Clear,
            lock_fp: String::new(),
            locked_changes: Vec::new(),
            approval: None,
        })
    }
}

pub fn hooks_once() -> Hooks<'static> {
    Hooks {
        idle: &|| false,
        reap: &|_| Ok(()),
    }
}

pub fn default_settings(
    repo_root: impl Into<String>,
    repo: RepoConfig,
    data_dir: PathBuf,
    home: PathBuf,
) -> Settings {
    Settings {
        repo_root: repo_root.into(),
        repo,
        max_parallel: 1,
        auto_merge: false,
        sandboxed: false,
        hook_required: false,
        agent_path: Default::default(),
        mobile: false,
        data_dir,
        worktrees_dir: std::path::PathBuf::new(),
        home,
        owner_github_allowlist: Vec::new(),
    }
}
