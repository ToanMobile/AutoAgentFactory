//! `aaf ui`: zero-dependency authenticated local/LAN Web & Mobile Cockpit.
//! Human-only (refuses `AAF_RUN_ID`), enforces `--key`/`AAF_UI_TOKEN` on LAN
//! binds, re-verifies `lock_fp` on disk before signing, and honors `--read-only`.

pub(crate) mod accounts_panel;
mod actions;
mod backend;
mod decision_advice;
mod diff_parse;
mod extras;
mod knowledge;
mod proof_stop;
mod report_cache;
pub(crate) mod service;
pub(crate) mod service_env;
mod studio;
mod studio_health;
pub(crate) mod studio_ops;
mod studio_repos;
mod studio_tokens;
mod supervisor;
mod supervisor_mode;
mod supervisor_ops;
mod tailscale;

use std::io::{self, ErrorKind, Read};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use aaf_domain::ports::Clock;
use aaf_engine::web_ui::qr::display_host_for_pairing;
use aaf_engine::web_ui::{
    DEFAULT_HOST, DEFAULT_PORT, UiBackend, UiConfig, UiError, is_loopback_host, pairing_url,
    render_pairing_card, start_server,
};
use serde_json::json;

use self::actions::resolve_explicit_key;
use super::board::store::{SharedRoDb, refuse_inside_agent_run};
use super::scope::resolve_scope;
use crate::ctx::{Ctx, SystemClock};
use crate::output::{CmdError, CmdOutput, CmdResult};

const DETAIL_EVENTS_LIMIT: u32 = 100;
const POLL_TICK: Duration = Duration::from_millis(100);

#[derive(Debug, clap::Args)]
pub struct UiArgs {
    /// Bind address (default: 127.0.0.1; non-loopback requires AAF_UI_TOKEN or --key).
    #[arg(long, default_value = DEFAULT_HOST)]
    pub host: String,
    /// Listening TCP port (default: 4317).
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// Explicit bearer token (prefer AAF_UI_TOKEN env var; --key exposes the token in argv/ps).
    #[arg(long)]
    pub key: Option<String>,
    /// Disable all mutating endpoints (approve, rework, steer, unblock, unfreeze).
    #[arg(long)]
    pub read_only: bool,
    /// Opt in to POST /api/approve head-lock signing from the Web UI (disabled by default; ignored with --read-only).
    #[arg(long)]
    pub allow_approve: bool,
    /// Print a scannable terminal QR code alongside the pairing URL.
    #[arg(long)]
    pub qr: bool,
    /// Open the pairing URL in the default browser on macOS interactive TTYs.
    #[arg(long)]
    pub open: bool,
    /// Aggregate tasks and telemetry across all repositories.
    #[arg(long, conflicts_with = "repo")]
    pub all: bool,
    /// Scope cockpit data to a specific repository path.
    #[arg(long)]
    pub repo: Option<PathBuf>,
    /// Run as an always-on loopback service with a persistent token in data_dir/ui-service.token.
    #[arg(
        long,
        conflicts_with_all = ["install_service", "uninstall_service", "service_url", "allow_approve", "key", "qr", "open"]
    )]
    pub service: bool,
    /// Install/restart the macOS launchd agent (`com.autoagentfactory.ui`) for the Cockpit service.
    #[arg(
        long,
        conflicts_with_all = ["service", "uninstall_service", "service_url", "allow_approve", "key", "open"]
    )]
    pub install_service: bool,
    /// Unload and remove the macOS launchd agent (`com.autoagentfactory.ui`).
    #[arg(long, conflicts_with_all = ["service", "install_service", "service_url"])]
    pub uninstall_service: bool,
    /// Print the fixed bookmark URL of the Cockpit service and exit.
    #[arg(long, conflicts_with_all = ["service", "install_service", "uninstall_service"])]
    pub service_url: bool,
    /// Opt in to board actions (ready, cancel, unblock, rework, steer, unfreeze) in `--service` / `--install-service` mode (approve remains locked).
    #[arg(long, conflicts_with_all = ["read_only", "allow_approve"])]
    pub allow_actions: bool,
    /// Trusted HTTPS reverse-proxy origin (e.g. Tailscale Serve `https://mac.tailnet.ts.net`).
    #[arg(long)]
    pub public_url: Option<String>,
    /// Configure persistent `tailscale serve --bg` and save the Tailscale HTTPS URL in Tier-1 config.
    #[arg(long, conflicts_with = "public_url")]
    pub tailscale: bool,
}

pub fn run(args: &UiArgs, ctx: &Ctx) -> CmdResult {
    if let Some(refused) = refuse_inside_agent_run(ctx, "aaf ui") {
        return Ok(refused);
    }
    if args.uninstall_service {
        return service::run_uninstall(ctx);
    }
    if args.service_url {
        return service::run_service_url(ctx, args.port, args.public_url.as_deref(), args.qr);
    }
    if args.install_service {
        return service::run_install(
            ctx,
            args.allow_actions,
            args.public_url.as_deref(),
            args.tailscale,
            args.qr,
        );
    }
    if args.service && !is_loopback_host(&args.host) {
        return Ok(CmdOutput::policy(
            "refused",
            format!(
                "aaf ui --service must bind to loopback (127.0.0.1 / localhost / ::1), got '{}'",
                args.host
            ),
        ));
    }
    if args.key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
        eprintln!(
            "warning: --key exposes the bearer token in process argv (ps); prefer AAF_UI_TOKEN env var"
        );
    }
    let scope_all = args.all || (args.service && args.repo.is_none());
    let (scope, repo_root, config_base) = resolve_scope(args.repo.as_deref(), scope_all, ctx)?;
    let read_only = args.read_only || (args.service && !args.allow_actions);
    let allow_approve = args.allow_approve && !read_only && !args.service;
    let explicit_key = if args.service {
        Some(
            service::load_or_migrate_token(&ctx.data_dir, &ctx.config_dir)
                .map_err(|e| CmdError::new(format!("service token: {e}")))?,
        )
    } else {
        resolve_explicit_key(args.key.as_deref(), ctx)
    };
    let trusted_origin =
        tailscale::resolve_public_origin(args.public_url.as_deref(), ctx).map_err(CmdError::new)?;
    let cfg = match UiConfig::resolve(args.host.clone(), args.port, explicit_key, !read_only) {
        Ok(c) => c
            .with_allow_approve(allow_approve)
            .with_trusted_origin(trusted_origin.clone()),
        Err(err @ UiError::InsecureLanBind { .. }) => {
            return Ok(CmdOutput::policy("refused", err.to_string()));
        }
        Err(err) => return Err(CmdError::new(err.to_string())),
    };
    let effective_allow_approve = cfg.effective_allow_approve();
    let supervisor = supervisor::UiSupervisor::new(ctx.clone(), repo_root.clone(), !read_only);
    let sup_shutdown = Arc::clone(&supervisor);
    let backend: Arc<dyn UiBackend> = Arc::new(CliUiBackend {
        ro_db: SharedRoDb::for_ctx(ctx),
        ctx: ctx.clone(),
        scope: scope.clone(),
        repo_root,
        config_base,
        read_only,
        allow_approve: effective_allow_approve,
        supervisor,
        server_started_at: SystemClock.now(),
        caches: report_cache::UiCaches::default(),
    });
    let handle = match start_server(cfg.clone(), backend) {
        Ok(h) => h,
        Err(UiError::Io(e)) if e.kind() == ErrorKind::AddrInUse => {
            sup_shutdown.shutdown();
            let msg = service::port_in_use_message(args.port, args.service, &ctx.data_dir);
            return Err(CmdError::new(msg));
        }
        Err(e) => {
            sup_shutdown.shutdown();
            return Err(CmdError::new(e.to_string()));
        }
    };
    let bound = handle.addr();
    let pairing_host = display_host_for_pairing(&cfg.host);
    let url = pairing_url(&pairing_host, bound.port(), &cfg.token);
    if args.service {
        service::trim_log_if_large(&ctx.home);
        let mode = if read_only {
            "read-only"
        } else {
            "actions enabled; approve locked"
        };
        let tok_path = service::token_path(&ctx.data_dir);
        eprintln!(
            "AAF Cockpit service ({mode}) listening on http://{bound} (scope: {scope}; token file: {})",
            tok_path.display()
        );
    } else {
        let card = render_pairing_card(&url, read_only, cfg.lan_mode, args.qr);
        eprintln!(
            "{card}\nHealth (monitoring & diagnostics): {}",
            studio::studio_url(&url)
        );
        if let Some(orig) = &trusted_origin {
            eprintln!(
                "{}",
                aaf_engine::web_ui::render_remote_pairing_card(
                    orig, &cfg.token, read_only, args.qr
                )
            );
        }
        eprintln!("Listening on http://{bound} (press q + Enter or Ctrl-C to stop)");
    }
    #[cfg(target_os = "macos")]
    if args.open && ctx.stdin_is_tty && !args.service {
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }
    if ctx.stdin_is_tty && !args.service {
        let quit = Arc::new(AtomicBool::new(false));
        let q = Arc::clone(&quit);
        let _ = thread::Builder::new()
            .name("aaf-ui-stdin".into())
            .spawn(move || {
                let (mut stdin, mut buf) = (io::stdin(), [0u8; 64]);
                while let Ok(n) = stdin.read(&mut buf) {
                    if n == 0 || buf[..n].iter().any(|b| matches!(b, b'q' | b'Q')) {
                        break;
                    }
                }
                q.store(true, Ordering::Relaxed);
            });
        while !quit.load(Ordering::Relaxed) {
            thread::sleep(POLL_TICK);
        }
    } else if args.service {
        let stop_path = ctx.data_dir.join("ui-service.stop");
        let _ = std::fs::remove_file(&stop_path);
        let ui_watch = std::env::current_exe()
            .ok()
            .and_then(super::run::binary_watch::BinaryWatch::at_path);
        loop {
            if stop_path.exists() {
                let _ = std::fs::remove_file(&stop_path);
                break;
            }
            if sup_shutdown.active_worker_count() == 0
                && ui_watch
                    .as_ref()
                    .is_some_and(super::run::binary_watch::BinaryWatch::should_recycle)
            {
                eprintln!(
                    "aaf ui --service: binary updated on disk while idle; exiting for service respawn"
                );
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
    } else {
        loop {
            thread::park();
        }
    }
    handle.join();
    sup_shutdown.shutdown();
    Ok(CmdOutput::ok("ok", "web cockpit stopped")
        .field("scope", json!(scope))
        .field("addr", json!(bound.to_string()))
        .field("read_only", json!(read_only))
        .field("allow_approve", json!(effective_allow_approve)))
}

struct CliUiBackend {
    ro_db: SharedRoDb,
    ctx: Ctx,
    scope: String,
    repo_root: Option<PathBuf>,
    config_base: PathBuf,
    read_only: bool,
    allow_approve: bool,
    supervisor: Arc<supervisor::UiSupervisor>,
    server_started_at: i64,
    caches: report_cache::UiCaches,
}

#[cfg(test)]
use aaf_domain::ports::{EventSink, TaskStore};
#[cfg(test)]
use aaf_engine::db::Db;
#[cfg(test)]
mod knowledge_tests;
#[cfg(test)]
mod tests;
