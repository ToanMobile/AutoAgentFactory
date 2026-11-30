#![allow(
    dead_code,
    unused_imports,
    unused_macros,
    clippy::unwrap_used,
    clippy::expect_used
)]

macro_rules! fwd_field {
    ($field:ident; $(fn $name:ident(&self $(, $a:ident: $t:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&self $(, $a: $t)*) -> $ret { self.$field.$name($($a),*) })*
    };
}
pub(crate) use fwd_field;

macro_rules! git_const {
    ($(fn $name:ident(&self $(, _: $t:ty)*) -> $ret:ty => $body:expr;)*) => {
        $(fn $name(&self $(, _: $t)*) -> $ret { $body })*
    };
}
pub(crate) use git_const;

macro_rules! impl_non_task_store_forwarders {
    ($ty:ty, $field:ident) => {
        impl aaf_domain::ports::BudgetStore for $ty {
            fn put_budget(
                &self,
                b: &aaf_domain::budget::RootBudget,
            ) -> aaf_domain::ports::PortResult<()> {
                self.$field.put_budget(b)
            }
            fn get_budget(
                &self,
                id: &str,
            ) -> aaf_domain::ports::PortResult<aaf_domain::budget::RootBudget> {
                self.$field.get_budget(id)
            }
            fn add_usage(
                &self,
                id: &str,
                tok: u64,
                secs: u64,
                cyc: u32,
            ) -> aaf_domain::ports::PortResult<aaf_domain::budget::RootBudget> {
                self.$field.add_usage(id, tok, secs, cyc)
            }
            fn set_frozen(&self, id: &str, frozen: bool) -> aaf_domain::ports::PortResult<()> {
                self.$field.set_frozen(id, frozen)
            }
        }
        impl aaf_domain::ports::RunStore for $ty {
            fn insert_run(
                &self,
                run: &aaf_domain::run::RunRecord,
            ) -> aaf_domain::ports::PortResult<()> {
                self.$field.insert_run(run)
            }
            fn finish_run(
                &self,
                id: &str,
                finish: &aaf_domain::run::RunFinish,
            ) -> aaf_domain::ports::PortResult<()> {
                self.$field.finish_run(id, finish)
            }
            fn runs_for_task(
                &self,
                task_id: &str,
            ) -> aaf_domain::ports::PortResult<Vec<aaf_domain::run::RunRecord>> {
                self.$field.runs_for_task(task_id)
            }
            fn tokens_since(
                &self,
                account_id: &str,
                since: i64,
            ) -> aaf_domain::ports::PortResult<u64> {
                self.$field.tokens_since(account_id, since)
            }
        }
        impl aaf_domain::ports::EventSink for $ty {
            fn emit(
                &self,
                ev: &aaf_domain::event::FactoryEvent,
            ) -> aaf_domain::ports::PortResult<i64> {
                self.$field.emit(ev)
            }
            fn events_for_task(
                &self,
                id: &str,
                limit: u32,
            ) -> aaf_domain::ports::PortResult<Vec<aaf_domain::event::FactoryEvent>> {
                self.$field.events_for_task(id, limit)
            }
        }
        impl aaf_domain::ports::KvStore for $ty {
            fn get_meta(&self, key: &str) -> aaf_domain::ports::PortResult<Option<String>> {
                self.$field.get_meta(key)
            }
            fn set_meta(&self, key: &str, value: &str) -> aaf_domain::ports::PortResult<()> {
                self.$field.set_meta(key, value)
            }
        }
        impl aaf_domain::ports::FingerprintStore for $ty {
            fn record_closed(
                &self,
                closed: &aaf_domain::ports::ClosedFingerprint,
            ) -> aaf_domain::ports::PortResult<()> {
                self.$field.record_closed(closed)
            }
            fn find_closed_since(
                &self,
                fp: &str,
                repo: &str,
                since: i64,
            ) -> aaf_domain::ports::PortResult<Option<aaf_domain::ports::ClosedFingerprint>> {
                self.$field.find_closed_since(fp, repo, since)
            }
            fn find_open_task(
                &self,
                fp: &str,
                repo: &str,
            ) -> aaf_domain::ports::PortResult<Option<String>> {
                self.$field.find_open_task(fp, repo)
            }
        }
        impl aaf_engine::factory::Store for $ty {}
    };
}
pub(crate) use impl_non_task_store_forwarders;
