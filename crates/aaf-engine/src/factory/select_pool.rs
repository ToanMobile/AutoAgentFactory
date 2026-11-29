//! [`AccountPool`] with the `accounts.selection` modes (PLAN C.8) on top of
//! the router's leases: which account a job of this repository may take.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aaf_domain::account::{AccountProfile, AccountState, ProviderKind};
use aaf_domain::config::AccountSelection;
use aaf_domain::ports::{LimitHit, PortResult};
use serde::Serialize;

use super::adapters::RouterPool;
use super::ports::{AccountPool, Grant, Purpose};
use crate::accounts::selection::{self, Binding, BindingSource, RunHistory};
use crate::unblocker::QuotaRoute;

type GatingAuthorsFn = Arc<dyn Fn(ProviderKind) -> Vec<Option<String>> + Send + Sync>;

/// The pool of one `aaf run`: one repository, one provider.
pub struct SelectingPool {
    inner: RouterPool,
    selection: AccountSelection,
    repo_root: PathBuf,
    history: Arc<dyn RunHistory>,
    /// Pinned mode, repository without history: the account its first job got.
    first_use: Mutex<Option<String>>,
    /// Finish-First predicate: keep one ready slot free for `Purpose::Audit`.
    audit_reserve: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Author-aware Finish-First probe returning author ids of `Gating` tasks.
    gating_authors: Option<GatingAuthorsFn>,
    /// For single-account auxiliary providers, yield even the sole slot.
    reserve_strict: bool,
    /// Minimum remaining Claude OAuth TTL (secs) required for coding runs.
    oauth_min_ttl_secs: u64,
}

/// The binding as `aaf accounts next` and `aaf doctor` show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BindingView {
    pub selection: AccountSelection,
    /// `pinned`: the account the repository is bound to. `sticky`: the one
    /// it prefers. `least_used`, or nothing to go by yet: `None`.
    pub account: Option<AccountProfile>,
    pub source: Option<BindingSource>,
    /// End of the bound account's cooldown, while it is cooling down.
    pub cooldown_until: Option<i64>,
    /// `account` of `.claude/settings.local.json`, as written there.
    pub settings_account: Option<String>,
    /// False when the settings file names no usable account of the
    /// executor's provider: the binding then falls back to the history.
    pub settings_account_known: bool,
}

impl SelectingPool {
    pub fn new(
        inner: RouterPool,
        selection: AccountSelection,
        repo_root: impl Into<PathBuf>,
        history: Arc<dyn RunHistory>,
    ) -> SelectingPool {
        SelectingPool {
            inner,
            selection,
            repo_root: repo_root.into(),
            history,
            first_use: Mutex::new(None),
            audit_reserve: None,
            gating_authors: None,
            reserve_strict: false,
            oauth_min_ttl_secs: 0,
        }
    }

    /// Requires sandboxed Claude coding accounts to have at least `secs` of OAuth TTL remaining.
    pub fn with_oauth_min_ttl_secs(mut self, secs: u64) -> Self {
        self.oauth_min_ttl_secs = secs;
        self
    }

    pub fn with_audit_reserve(
        mut self,
        should_reserve: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.audit_reserve = Some(should_reserve);
        self.gating_authors = None;
        self.reserve_strict = false;
        self
    }

    pub fn with_gating_audit_reserve(mut self, authors: GatingAuthorsFn) -> Self {
        self.gating_authors = Some(authors);
        self.audit_reserve = None;
        self.reserve_strict = false;
        self
    }

    pub fn with_strict_audit_reserve(
        mut self,
        should_reserve: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.audit_reserve = Some(should_reserve);
        self.gating_authors = None;
        self.reserve_strict = true;
        self
    }

    fn gating_exclusions(
        &self,
        provider: ProviderKind,
        purpose: Purpose,
    ) -> Option<Vec<Option<String>>> {
        if purpose != Purpose::Work {
            return None;
        }
        if let Some(f) = &self.gating_authors {
            let list = f(provider);
            return (!list.is_empty()).then_some(list);
        }
        self.audit_reserve
            .as_ref()
            .is_some_and(|pred| pred())
            .then(Vec::new)
    }

    fn acquire_work_where(
        &self,
        reserve: Option<&[Option<String>]>,
        allow: &dyn Fn(&AccountProfile) -> bool,
        min_ttl_secs: u64,
        strict_ttl: bool,
    ) -> PortResult<Option<Grant>> {
        let Some(excl) = reserve else {
            return self
                .inner
                .acquire_where_with_ttl(allow, min_ttl_secs, strict_ttl);
        };
        if self.reserve_strict {
            return Ok(None);
        }
        self.inner.acquire_where_reserving_for_auditors_with_ttl(
            allow,
            excl,
            min_ttl_secs,
            strict_ttl,
        )
    }

    /// Accounts of the provider whose config dir still exists: a binding to
    /// a removed account would make the repository wait forever.
    fn usable(&self) -> PortResult<Vec<AccountState>> {
        let mut accounts = self.inner.provider_accounts()?;
        accounts.retain(|state| Path::new(&state.profile.config_dir).is_dir());
        Ok(accounts)
    }

    fn remembered(&self) -> Option<String> {
        // A poisoned lock only means a worker panicked; the value is whole.
        match self.first_use.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn remember(&self, account_id: &str) {
        let mut guard = match self.first_use.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get_or_insert_with(|| account_id.to_string());
    }

    fn resolve(
        &self,
        provider: ProviderKind,
        accounts: &[AccountState],
    ) -> PortResult<Option<Binding>> {
        let profiles: Vec<AccountProfile> = accounts.iter().map(|s| s.profile.clone()).collect();
        let bound = selection::resolve(&self.repo_root, provider, &profiles, &*self.history)?;
        if bound.is_some() {
            return Ok(bound);
        }
        Ok(self
            .remembered()
            .and_then(|id| profiles.into_iter().find(|p| p.id == id))
            .map(|account| Binding {
                account,
                source: BindingSource::FirstUse,
            }))
    }

    fn pinned(
        &self,
        provider: ProviderKind,
        purpose: Purpose,
        reserve: Option<&[Option<String>]>,
    ) -> PortResult<Option<Grant>> {
        let ttl = if purpose == Purpose::Audit {
            0
        } else {
            self.oauth_min_ttl_secs
        };
        let Some(bound) = self.resolve(provider, &self.usable()?)? else {
            // No settings entry and no history: the least-used free account
            // becomes the binding.
            let grant = self.acquire_work_where(reserve, &|_| true, ttl, false)?;
            if let Some(id) = grant.as_ref().and_then(Grant::account_id) {
                self.remember(id);
            }
            return Ok(grant);
        };
        // That account or nothing: busy or cooling down means wait.
        self.acquire_work_where(reserve, &|p| p.id == bound.account.id, ttl, false)
    }

    fn acquire_for_audit(
        &self,
        provider: ProviderKind,
        task_id: &str,
    ) -> PortResult<Option<Grant>> {
        let of_task = self.history.last_account_of_task(task_id, provider)?;
        // The auditor should not be the author where there is a choice.
        let other = self
            .inner
            .acquire_where(&|p| Some(&p.id) != of_task.as_ref())?;
        if other.is_some() {
            return Ok(other);
        }
        // V2-SEC-07: when multiple accounts exist in this provider's pool, wait
        // for a free non-author account instead of silently leasing the author's
        // own account (`same_account = true`), which wastes tokens on rejected
        // Tier-1 audits. Keep single-account fallback for solo-dev Tier-2 pools.
        if self.inner.provider_account_count()? > 1 {
            return Ok(None);
        }
        self.inner.acquire()
    }

    fn sticky(
        &self,
        provider: ProviderKind,
        task_id: &str,
        purpose: Purpose,
        reserve: Option<&[Option<String>]>,
    ) -> PortResult<Option<Grant>> {
        if purpose == Purpose::Audit {
            return self.acquire_for_audit(provider, task_id);
        }
        let of_task = self.history.last_account_of_task(task_id, provider)?;
        let settings_account_id = match selection::settings_account(&self.repo_root) {
            Some(wanted) => {
                let profiles: Vec<AccountProfile> = self
                    .usable()?
                    .into_iter()
                    .map(|state| state.profile)
                    .collect();
                selection::match_account(&wanted, &profiles).map(|profile| profile.id.clone())
            }
            None => None,
        };
        let repo = self.repo_root.to_string_lossy();
        let of_repo = self.history.last_account_of_repo(&repo, provider)?;
        let mut seen: Vec<String> = Vec::with_capacity(3);
        for preferred in [of_task, settings_account_id, of_repo]
            .into_iter()
            .flatten()
        {
            if seen.contains(&preferred) {
                continue;
            }
            seen.push(preferred.clone());
            // Strict TTL on preferred pass: if the preferred account is in the
            // mid-run danger zone, fail over to a durable/refreshable peer.
            if let Some(grant) = self.acquire_work_where(
                reserve,
                &|p| p.id == preferred,
                self.oauth_min_ttl_secs,
                true,
            )? {
                return Ok(Some(grant));
            }
        }
        // Limited, busy, or expiring: move on (tier 2 longest-TTL fallback
        // ensures solo / all-danger pools still make progress).
        self.acquire_work_where(reserve, &|_| true, self.oauth_min_ttl_secs, false)
    }

    /// What the repository is bound to right now, without leasing anything.
    pub fn binding(&self, now: i64) -> PortResult<BindingView> {
        let settings_account = selection::settings_account(&self.repo_root);
        let mut view = BindingView {
            selection: self.selection,
            account: None,
            source: None,
            cooldown_until: None,
            settings_account_known: false,
            settings_account,
        };
        let (Some(provider), false) = (
            self.inner.provider,
            self.selection == AccountSelection::LeastUsed,
        ) else {
            return Ok(view);
        };
        let accounts = self.usable()?;
        if let Some(bound) = self.resolve(provider, &accounts)? {
            view.settings_account_known = bound.source == BindingSource::Settings;
            view.cooldown_until = accounts
                .iter()
                .find(|s| s.profile.id == bound.account.id && s.in_cooldown(now))
                .and_then(|s| s.cooldown_until);
            view.source = Some(bound.source);
            view.account = Some(bound.account);
        }
        Ok(view)
    }
}

impl AccountPool for SelectingPool {
    fn acquire(&self) -> PortResult<Option<Grant>> {
        self.inner.acquire()
    }

    fn acquire_for(&self, task_id: &str, purpose: Purpose) -> PortResult<Option<Grant>> {
        // A custom executor has no provider and runs without an account.
        let Some(provider) = self.inner.provider else {
            return self.inner.acquire();
        };
        let reserve_owned = self.gating_exclusions(provider, purpose);
        let reserve = reserve_owned.as_deref();
        match self.selection {
            AccountSelection::LeastUsed if purpose == Purpose::Audit => {
                self.acquire_for_audit(provider, task_id)
            }
            AccountSelection::LeastUsed => {
                self.acquire_work_where(reserve, &|_| true, self.oauth_min_ttl_secs, false)
            }
            AccountSelection::Pinned => self.pinned(provider, purpose, reserve),
            AccountSelection::Sticky => self.sticky(provider, task_id, purpose, reserve),
        }
    }

    fn after_limit(&self) -> PortResult<Option<QuotaRoute>> {
        if self.selection == AccountSelection::Pinned {
            return Ok(Some(QuotaRoute::Wait));
        }
        let now = self.inner.clock.now();
        let free = self.usable()?.iter().any(|state| !state.in_cooldown(now));
        Ok(Some(if free {
            QuotaRoute::Switch
        } else {
            QuotaRoute::Wait
        }))
    }

    fn report_limit(&self, account_id: &str, hit: &LimitHit) -> PortResult<()> {
        self.inner.report_limit(account_id, hit)
    }

    fn profiles(&self) -> PortResult<Vec<AccountProfile>> {
        self.inner.profiles()
    }

    fn provider_account_count(&self) -> PortResult<usize> {
        self.inner.provider_account_count()
    }
}

#[cfg(test)]
mod tests;
