//! macOS LaunchAgent (`com.autoagentfactory.watchdog`) install, uninstall,
//! status, and UI service kickstart helpers.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use serde_json::json;

use super::state::{load_state, state_path};
#[cfg(target_os = "macos")]
use crate::cmd::ui::service::{gui_domain, launchctl, service_loaded, write_file_atomic};
use crate::cmd::ui::service::{normalize_path_var, xml_escape};
use crate::cmd::ui::service_env::non_default_service_env;
use crate::ctx::Ctx;
use crate::output::{CmdError, CmdOutput, CmdResult};

pub(crate) const SERVICE_LABEL: &str = "com.autoagentfactory.watchdog";
pub(crate) const DEFAULT_INTERVAL_SECS: u64 = 1800;
pub(crate) const MIN_INTERVAL_SECS: u64 = 300;
pub(crate) const MAX_INTERVAL_SECS: u64 = 86_400;
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

pub(crate) fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{SERVICE_LABEL}.plist"))
}

pub(crate) fn log_path(home: &Path) -> PathBuf {
    home.join("Library/Logs/aaf-watchdog.log")
}

pub(super) fn ui_service_installed(home: &Path) -> bool {
    crate::cmd::ui::service::plist_path(home).is_file()
}

pub(super) fn validate_interval(secs: u64) -> Result<u64, String> {
    if (MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&secs) {
        Ok(secs)
    } else {
        Err(format!(
            "--interval must be between {MIN_INTERVAL_SECS}s (5m) and {MAX_INTERVAL_SECS}s (24h), got {secs}s"
        ))
    }
}

pub(super) fn validate_install_exe(exe: &Path) -> Result<PathBuf, String> {
    let canon = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    if std::env::var_os("AAF_WATCHDOG_ALLOW_DEV_EXE").is_some_and(|v| v == "1") {
        return Ok(canon);
    }
    let s = canon.to_string_lossy();
    let forbidden = [
        "/target/debug/",
        "/target/release/",
        "/aaf-wt/",
        "/.aaf-audit-tmp/",
    ];
    if forbidden.iter().any(|needle| s.contains(needle)) {
        return Err(format!(
            "refusing to install LaunchAgent pointing to build/worktree binary {}; \
             install a release binary first (e.g. ~/.cargo/bin/aaf)",
            canon.display()
        ));
    }
    Ok(canon)
}

fn service_working_dir(home: &Path, extra_env: &[(&str, String)]) -> PathBuf {
    extra_env
        .iter()
        .find(|(k, v)| *k == "AAF_DATA_DIR" && !v.trim().is_empty())
        .map(|(_, v)| PathBuf::from(v))
        .unwrap_or_else(|| home.join(".local/share/autofactory"))
}

fn trim_log_if_large(home: &Path) {
    let path = log_path(home);
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() > MAX_LOG_BYTES
    {
        let _ = OpenOptions::new().write(true).truncate(true).open(&path);
    }
}

/// Launchd plist running `<exe> watchdog --once` on `StartInterval` (no `KeepAlive`).
pub(crate) fn plist_xml(
    exe: &Path,
    home: &Path,
    path_var: &str,
    extra_env: &[(&str, String)],
    interval_secs: u64,
) -> String {
    let exe_esc = xml_escape(&exe.display().to_string());
    let work_dir = xml_escape(&service_working_dir(home, extra_env).display().to_string());
    let log = xml_escape(&log_path(home).display().to_string());
    let mut raw_path = path_var.to_string();
    for rel in [".grok/bin", ".local/bin", ".cargo/bin"] {
        let candidate = home.join(rel);
        if candidate.is_dir() {
            if !raw_path.is_empty() {
                raw_path.push(':');
            }
            raw_path.push_str(&candidate.to_string_lossy());
        }
    }
    let norm_path = xml_escape(&normalize_path_var(&raw_path));
    let mut env_xml = format!("\t\t<key>PATH</key>\n\t\t<string>{norm_path}</string>");
    for (k, v) in extra_env {
        let ek = xml_escape(k);
        let ev = xml_escape(v);
        env_xml.push_str(&format!("\n\t\t<key>{ek}</key>\n\t\t<string>{ev}</string>"));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{SERVICE_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe_esc}</string>
		<string>watchdog</string>
		<string>--once</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
{env_xml}
	</dict>
	<key>WorkingDirectory</key>
	<string>{work_dir}</string>
	<key>RunAtLoad</key>
	<true/>
	<key>StartInterval</key>
	<integer>{interval_secs}</integer>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

pub(super) fn read_plist_interval(plist: &Path) -> Option<u64> {
    let text = fs::read_to_string(plist).ok()?;
    let after_key = text.split("<key>StartInterval</key>").nth(1)?;
    let after_open = after_key.split("<integer>").nth(1)?;
    let num = after_open.split("</integer>").next()?.trim();
    num.parse::<u64>().ok()
}

#[cfg(target_os = "macos")]
fn install(
    exe: &Path,
    home: &Path,
    path_var: &str,
    extra_env: &[(&str, String)],
    interval_secs: u64,
) -> Result<PathBuf, String> {
    let plist = plist_path(home);
    if let Some(dir) = plist.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if let Some(dir) = log_path(home).parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::create_dir_all(service_working_dir(home, extra_env));
    trim_log_if_large(home);

    let xml = plist_xml(exe, home, path_var, extra_env, interval_secs);
    let unchanged = fs::read_to_string(&plist).ok().as_deref() == Some(xml.as_str());
    if !unchanged {
        write_file_atomic(&plist, &xml)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&plist, fs::Permissions::from_mode(0o644));
        }
    }

    let domain = gui_domain()?;
    let target = format!("{domain}/{SERVICE_LABEL}");
    let _ = launchctl(&["enable", &target]);
    if unchanged && service_loaded(&target) {
        return Ok(plist);
    }
    if service_loaded(&target) {
        let _ = launchctl(&["bootout", &target]);
        for _ in 0..20 {
            if !service_loaded(&target) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let plist_s = plist.display().to_string();
    let mut last_err = String::new();
    for attempt in 0..3 {
        let out =
            launchctl(&["bootstrap", &domain, &plist_s]).map_err(|e| format!("launchctl: {e}"))?;
        if out.status.success() {
            return Ok(plist);
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    Err(format!(
        "launchctl bootstrap {domain} {plist_s} failed: {last_err}"
    ))
}

#[cfg(not(target_os = "macos"))]
fn install(
    _exe: &Path,
    _home: &Path,
    _path_var: &str,
    _extra_env: &[(&str, String)],
    _interval_secs: u64,
) -> Result<PathBuf, String> {
    Err(
        "--install-service is only supported on macOS (launchd); run `aaf watchdog --once` via cron/systemd timer"
            .into(),
    )
}

#[cfg(target_os = "macos")]
fn uninstall(home: &Path) -> Result<PathBuf, String> {
    let plist = plist_path(home);
    if let Ok(domain) = gui_domain() {
        let target = format!("{domain}/{SERVICE_LABEL}");
        let _ = launchctl(&["bootout", &target]);
    }
    match fs::remove_file(&plist) {
        Ok(()) => Ok(plist),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(plist),
        Err(e) => Err(format!("{}: {e}", plist.display())),
    }
}

#[cfg(not(target_os = "macos"))]
fn uninstall(_home: &Path) -> Result<PathBuf, String> {
    Err("--uninstall-service is only supported on macOS (launchd)".into())
}

#[cfg(target_os = "macos")]
pub(super) fn kickstart_ui_service(home: &Path) -> Result<bool, String> {
    if !ui_service_installed(home) {
        return Ok(false);
    }
    let gui = gui_domain()?;
    let ui_label = crate::cmd::ui::service::SERVICE_LABEL;
    let candidates = [
        format!("{gui}/{ui_label}"),
        gui.strip_prefix("gui/")
            .map_or_else(String::new, |uid| format!("user/{uid}/{ui_label}")),
    ];
    let mut last_err = String::from("launchctl kickstart failed");
    for target in candidates.iter().filter(|t| !t.is_empty()) {
        match launchctl(&["kickstart", "-k", target]) {
            Ok(out) if out.status.success() => return Ok(true),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !err.is_empty() {
                    last_err = err;
                }
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn kickstart_ui_service(_home: &Path) -> Result<bool, String> {
    Ok(false)
}

pub(crate) fn run_install(ctx: &Ctx, interval_secs: u64) -> CmdResult {
    let interval_secs = validate_interval(interval_secs).map_err(CmdError::new)?;
    let raw_exe =
        std::env::current_exe().map_err(|e| CmdError::new(format!("current_exe: {e}")))?;
    let exe = validate_install_exe(&raw_exe).map_err(CmdError::new)?;
    let path_var = ctx.path_var.to_string_lossy();
    let extra_env = non_default_service_env(ctx);
    let plist =
        install(&exe, &ctx.home, &path_var, &extra_env, interval_secs).map_err(CmdError::new)?;
    let log = log_path(&ctx.home);
    Ok(CmdOutput::ok(
        "ok",
        format!(
            "installed {SERVICE_LABEL} (every {interval_secs}s: {})\nLog: {}",
            plist.display(),
            log.display()
        ),
    )
    .field("label", json!(SERVICE_LABEL))
    .field("plist", json!(plist.display().to_string()))
    .field("log", json!(log.display().to_string()))
    .field("interval_secs", json!(interval_secs)))
}

pub(crate) fn run_uninstall(ctx: &Ctx) -> CmdResult {
    let plist = uninstall(&ctx.home).map_err(CmdError::new)?;
    Ok(CmdOutput::ok(
        "ok",
        format!("uninstalled {SERVICE_LABEL} ({})", plist.display()),
    )
    .field("label", json!(SERVICE_LABEL))
    .field("plist", json!(plist.display().to_string())))
}

pub(crate) fn run_status(ctx: &Ctx) -> CmdResult {
    let plist = plist_path(&ctx.home);
    let installed = plist.is_file();
    let interval_secs = if installed {
        read_plist_interval(&plist)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let loaded = gui_domain()
        .map(|d| service_loaded(&format!("{d}/{SERVICE_LABEL}")))
        .unwrap_or(false);
    #[cfg(not(target_os = "macos"))]
    let loaded = false;

    let (st, state_warn) = load_state(&state_path(&ctx.data_dir));
    let log = log_path(&ctx.home);
    let mut text = format!(
        "{SERVICE_LABEL}: installed={installed}, loaded={loaded}, interval_secs={}",
        interval_secs
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into())
    );
    if let Some(last) = st.last_run_at {
        text.push_str(&format!(", last_run_at={last}"));
    }
    if let Some(w) = &state_warn {
        text.push_str(&format!(" ({w})"));
    }
    Ok(CmdOutput::ok("ok", text)
        .field("label", json!(SERVICE_LABEL))
        .field("installed", json!(installed))
        .field("loaded", json!(loaded))
        .field("interval_secs", json!(interval_secs))
        .field("plist", json!(plist.display().to_string()))
        .field("log", json!(log.display().to_string()))
        .field("last_run_at", json!(st.last_run_at))
        .field("consecutive_counts", json!(st.consecutive_counts))
        .field("task_kill_counts", json!(st.task_kill_counts)))
}
