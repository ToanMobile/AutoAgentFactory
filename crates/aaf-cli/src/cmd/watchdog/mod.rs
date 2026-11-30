//! `aaf watchdog`: lightweight, zero-LLM always-on runtime reconciler &
//! macOS LaunchAgent (`com.autoagentfactory.watchdog`, default 30 min interval).

mod reconcile;
pub(crate) mod service;
mod state;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

use super::board::store::refuse_inside_agent_run;
use crate::ctx::Ctx;
use crate::output::CmdResult;

#[derive(Debug, clap::Args)]
pub struct WatchdogArgs {
    /// Run one check-and-reconcile pass and exit (default).
    #[arg(long, group = "mode")]
    pub once: bool,
    /// Report detected issues and planned actions without mutating anything.
    #[arg(long, conflicts_with_all = ["install_service", "uninstall_service", "status"])]
    pub dry_run: bool,
    /// LaunchAgent interval in seconds (300..=86400; default 1800 = 30m, 3600 = 1h).
    #[arg(
        long,
        default_value_t = service::DEFAULT_INTERVAL_SECS,
        value_name = "SECS",
        requires = "install_service"
    )]
    pub interval: u64,
    /// Install/update the macOS LaunchAgent (`com.autoagentfactory.watchdog`).
    #[arg(long, group = "mode")]
    pub install_service: bool,
    /// Unload and remove the macOS LaunchAgent.
    #[arg(long, group = "mode")]
    pub uninstall_service: bool,
    /// Show LaunchAgent installation/load state and recent watchdog summary.
    #[arg(long, group = "mode")]
    pub status: bool,
}

pub fn run(args: &WatchdogArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf watchdog") {
        return Ok(refused);
    }
    if args.install_service {
        return service::run_install(ctx, args.interval);
    }
    if args.uninstall_service {
        return service::run_uninstall(ctx);
    }
    if args.status {
        return service::run_status(ctx);
    }
    let _ = args.once;
    reconcile::run_once(ctx, args.dry_run)
}
