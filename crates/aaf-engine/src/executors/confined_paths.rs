//! Sandbox path assembly for confined agent runs (Seatbelt / Bubblewrap).

use std::path::{Path, PathBuf};
use std::thread;

use aaf_domain::ports::{AgentRequest, PortError, PortResult};

use super::env::{STABLE_ANDROID_HOME_REL, push_denied_entries, toolchain_home};
use super::sandbox::{self, SandboxPaths, secondary_volume_temp_dir};
use super::{
    AccountPaths, BUILD_CACHE_DIRS, DEFAULT_WARM_SLOTS_REL, DEFAULT_WORKTREES_REL, ExecEnv,
    should_deny_macos_keychain,
};

/// Sensitive paths inside writable caches (scripts, PATH bins, configs, signing
/// keys, credentials); a trailing `*` closes every matching prefix. See SECURITY.md.
const CACHE_WRITE_DENIED: [&str; 13] = [
    ".gradle/init.d",
    ".gradle/gradle.properties",
    ".gradle/init.gradle*",
    ".cargo/bin",
    ".cargo/env",
    ".cargo/config*",
    ".cargo/credentials*",
    ".android/adbkey*",
    ".android/debug.keystore",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".pub-cache/bin",
    ".pub-cache/credentials.json",
];

/// The part of an Android SDK the owner's shell runs (`adb`, `fastboot`);
/// the rest of the SDK is where builds install platforms and build tools.
const SDK_WRITE_DENIED: [&str; 1] = ["platform-tools"];
const CARGO_WRITE_DENIED: [&str; 4] = ["bin", "env", "config*", "credentials*"];
const GRADLE_WRITE_DENIED: [&str; 3] = ["init.d", "gradle.properties", "init.gradle*"];
const ANDROID_WRITE_DENIED: [&str; 1] = ["adbkey*"];
/// macOS TCC-protected user folders denied from sandboxed agent reads unless the
/// active task/worktree explicitly lives inside one of them, preventing spurious
/// `"aaf" would like to access files in your Desktop/Documents/Downloads folder`
/// prompts triggered by child tools scanning `$HOME`.
#[cfg(target_os = "macos")]
const MACOS_TCC_PERSONAL_DIRS: [&str; 6] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
];
/// Personal credential files and directories under `$HOME` denied from
/// sandboxed agent reads across platforms unless the active task/worktree lives
/// inside one.
const HOME_CREDENTIAL_PATHS: [&str; 6] = [
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".git-credentials",
];

/// The part of the data dir a confined agent queues its heavy builds in
/// (`aaf slot`): the throttle's directory to read and lock, its guest
/// directory to write. Both are made ready first, because the agent can
/// create nothing there.
fn open_queue(env: &ExecEnv) -> PortResult<(Vec<String>, Vec<String>)> {
    use crate::throttle::{GroupControl, SystemGroup, paths, slots};
    let Some(data_dir) = &env.data_dir else {
        return Ok((Vec::new(), Vec::new()));
    };
    let data_dir = Path::new(data_dir);
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    slots::prepare_for_guests(data_dir, cpus, &|pgid| SystemGroup.group_state(pgid))
        .map_err(|err| PortError::Io(format!("throttle directory: {err}")))?;
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    Ok((
        vec![text(paths::throttle_dir(data_dir))],
        vec![text(paths::guest_dir(data_dir))],
    ))
}

/// Creates every missing writable root that encloses a closed path, so Seatbelt
/// can guard the root entry without preventing the first build from creating it.
fn create_missing_roots<'a>(
    roots: &[String],
    closed: impl Iterator<Item = &'a String> + Clone,
) -> PortResult<()> {
    for root in roots {
        let root = Path::new(root);
        let guards = closed
            .clone()
            .any(|path| Path::new(path) != root && Path::new(path).starts_with(root));
        if !guards {
            continue;
        }
        match std::fs::symlink_metadata(root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if root != Path::new("/tmp") && root != Path::new("/var") {
                    return Err(PortError::Invalid(format!(
                        "refusing symlinked sandbox root {}",
                        root.display()
                    )));
                }
                continue;
            }
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(PortError::Io(format!("stat {}: {err}", root.display())));
            }
        }
        let mut missing = Vec::new();
        let mut anc = root;
        loop {
            match std::fs::symlink_metadata(anc) {
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(anc.to_path_buf());
                    anc = match anc.parent() {
                        Some(p) => p,
                        None => break,
                    };
                }
                Err(err) => {
                    return Err(PortError::Io(format!("stat {}: {err}", anc.display())));
                }
            }
        }
        for dir in missing.into_iter().rev() {
            if let Some(parent) = dir.parent()
                && std::fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink())
                && parent != Path::new("/tmp")
                && parent != Path::new("/var")
            {
                return Err(PortError::Invalid(format!(
                    "refusing symlinked ancestor {}",
                    parent.display()
                )));
            }
            if let Err(err) = std::fs::create_dir(&dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(PortError::Io(format!("create {}: {err}", dir.display())));
            }
        }
    }
    Ok(())
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn clean_path(raw: &str) -> PathBuf {
    Path::new(raw).components().collect()
}

/// True if any path component of `rel` under `base` is currently a symlink.
/// Prevents a 2-run Seatbelt escape where Run 1 creates a symlink at a missing
/// build-cache path (e.g. `~/.konan -> $HOME`) and Run 2 canonicalizes it open.
fn has_symlink_component(base: &Path, rel: &Path) -> bool {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

/// Rejects symlinked cache leaves (even with a trailing `/` that would make
/// POSIX `lstat` follow the link) and intermediate symlinks planted under
/// `$HOME` or any writable temp dir.
fn has_unsafe_cache_symlink(raw: &str, home: Option<&str>, temp_dirs: &[String]) -> bool {
    let clean = clean_path(raw);
    if std::fs::symlink_metadata(&clean).is_ok_and(|m| m.file_type().is_symlink()) {
        return true;
    }
    for anchor_raw in home.into_iter().chain(temp_dirs.iter().map(String::as_str)) {
        let anchor = clean_path(anchor_raw);
        if let Ok(rel) = clean.strip_prefix(&anchor)
            && has_symlink_component(&anchor, rel)
        {
            return true;
        }
        if let Ok(canon_anchor) = std::fs::canonicalize(&anchor)
            && let Ok(rel) = clean.strip_prefix(&canon_anchor)
            && has_symlink_component(&canon_anchor, rel)
        {
            return true;
        }
    }
    false
}

pub(super) fn build_sandbox_paths(
    request: &AgentRequest,
    env: &ExecEnv,
    account: AccountPaths,
    executor: &str,
    passed_env: &[(String, String)],
    extra_caches: &[String],
    run_mark: Option<String>,
) -> PortResult<SandboxPaths> {
    let (queue, queue_guest) = open_queue(env)?;
    let read_only = request.sandbox.read_only;
    // A linked worktree keeps its index, refs and objects in the main
    // repository's git dir. Not being in a repository is fine: then there
    // is no such directory to open up. Read-only runs never write to git.
    let git_dirs = if read_only {
        Vec::new()
    } else {
        match aaf_fp::git(
            Path::new(&request.cwd),
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            &[],
            aaf_fp::GIT_TIMEOUT,
        ) {
            Ok(git_dir) if !git_dir.is_empty() => vec![git_dir],
            _ => Vec::new(),
        }
    };
    let cargo_home = toolchain_home(env.cargo_home.as_deref(), &env.parent_env, "CARGO_HOME");
    let rustup_home = toolchain_home(env.rustup_home.as_deref(), &env.parent_env, "RUSTUP_HOME");
    let gradle_user_home = toolchain_home(
        env.gradle_user_home.as_deref(),
        &env.parent_env,
        "GRADLE_USER_HOME",
    );
    let android_user_home = toolchain_home(None, &env.parent_env, "ANDROID_USER_HOME");
    let mut writable = env.temp_dirs.clone();
    if !read_only {
        let home_ref = env.home.as_deref();
        if let Some(home) = home_ref {
            let home_clean = clean_path(home);
            // Pre-create the stable sandbox Android home when no symlink exists
            // along its path so both macOS Seatbelt and Linux bwrap bind it on
            // the very first Android run (keeping debug.keystore stable).
            if !has_symlink_component(&home_clean, Path::new(STABLE_ANDROID_HOME_REL)) {
                let _ = std::fs::create_dir_all(home_clean.join(STABLE_ANDROID_HOME_REL));
            }
            for dir in BUILD_CACHE_DIRS {
                if !has_symlink_component(&home_clean, Path::new(dir)) {
                    writable.push(format!("{}/{dir}", home.trim_end_matches('/')));
                }
            }
        }
        for cache in extra_caches {
            if !has_unsafe_cache_symlink(cache, home_ref, &env.temp_dirs) {
                push_unique(&mut writable, cache.clone());
            }
        }
        writable.extend(
            env.sdk_dirs
                .iter()
                .filter(|p| !has_unsafe_cache_symlink(p, home_ref, &env.temp_dirs))
                .cloned(),
        );
        for custom in [
            &cargo_home,
            &rustup_home,
            &gradle_user_home,
            &android_user_home,
        ]
        .into_iter()
        .flatten()
        {
            if !has_unsafe_cache_symlink(custom, home_ref, &env.temp_dirs) {
                push_unique(&mut writable, custom.clone());
            }
        }
    }
    writable.extend(account.writable);
    let mut write_denied = account.write_denied;
    let mut write_denied_prefix = Vec::new();
    for (base, entries) in [
        (env.home.as_deref(), CACHE_WRITE_DENIED.as_slice()),
        (cargo_home.as_deref(), CARGO_WRITE_DENIED.as_slice()),
        (gradle_user_home.as_deref(), GRADLE_WRITE_DENIED.as_slice()),
        (
            android_user_home.as_deref(),
            ANDROID_WRITE_DENIED.as_slice(),
        ),
    ] {
        if let Some(base) = base {
            push_denied_entries(base, entries, &mut write_denied, &mut write_denied_prefix);
        }
    }
    for sdk in &env.sdk_dirs {
        write_denied.extend(SDK_WRITE_DENIED.iter().map(|dir| format!("{sdk}/{dir}")));
    }
    // PATH dirs inside writable roots are closed by the sandbox profile.
    let path_dirs: Vec<String> = env
        .parent_env
        .iter()
        .filter(|(name, _)| name == "PATH")
        .flat_map(|(_, value)| std::env::split_paths(value).collect::<Vec<_>>())
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect();
    if !read_only
        && cfg!(target_os = "macos")
        && let Some(vol_tmp) =
            secondary_volume_temp_dir(Path::new(&request.cwd), env.home.as_deref())
    {
        writable.push(vol_tmp.to_string_lossy().into_owned());
    }
    let default_wt_root = env
        .home
        .as_ref()
        .map(|home| format!("{home}/{DEFAULT_WORKTREES_REL}"));
    let worktrees_root = env
        .worktrees_root
        .clone()
        .or_else(|| default_wt_root.clone());
    let mut extra_worktrees_roots = Vec::new();
    if let Some(def_wt) = default_wt_root
        && worktrees_root.as_deref() != Some(def_wt.as_str())
    {
        push_unique(&mut extra_worktrees_roots, def_wt);
    }
    // If running inside a relocated AAF task worktree `<old_root>/<repo_id>/<task_id>`,
    // also close `<old_root>/<repo_id>` so sibling worktrees there stay non-writable even
    // when `<old_root>` lies under a writable ancestor (e.g. `$TMPDIR` or `/tmp`),
    // never enclosing any of the run's own `git_dirs`.
    if !read_only && !git_dirs.is_empty() {
        let cwd_path = Path::new(&request.cwd);
        if cwd_path.join(".git").is_file()
            && let Some(repo_wt_dir) = cwd_path.parent()
            && repo_wt_dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()))
            && !git_dirs
                .iter()
                .any(|gd| Path::new(gd).starts_with(repo_wt_dir))
            && let Some(repo_wt_str) = repo_wt_dir.to_str()
            && worktrees_root
                .as_deref()
                .is_none_or(|r| !cwd_path.starts_with(Path::new(r)))
        {
            push_unique(&mut extra_worktrees_roots, repo_wt_str.to_string());
        }
    }
    if !read_only {
        for path in &request.sandbox.writable_paths {
            push_unique(&mut writable, path.clone());
        }
        let hydrated =
            crate::git::hydration::worktree_write_denied_strings(Path::new(&request.cwd))
                .map_err(|err| PortError::Io(format!("worktree hydration: {err}")))?;
        for path in hydrated {
            push_unique(&mut write_denied, path);
        }
    }
    let worktree = (!read_only).then(|| request.cwd.clone());
    let mut read_denied: Vec<String> = env.data_dir.iter().cloned().collect();
    // Defense-in-depth (S-UI-1): block reading any legacy ui-service.token in config_dir
    // even though current builds store it under `AAF_DATA_DIR` (already read-denied above).
    if let Some(cfg_dir) = toolchain_home(None, &env.parent_env, "AAF_CONFIG_DIR") {
        push_unique(
            &mut read_denied,
            format!("{}/ui-service.token", cfg_dir.trim_end_matches('/')),
        );
    }
    if let Some(home) = env.home.as_deref().filter(|h| !h.is_empty()) {
        let home = home.trim_end_matches('/');
        push_unique(
            &mut read_denied,
            format!("{home}/.config/autofactory/ui-service.token"),
        );
        push_unique(
            &mut read_denied,
            format!("{home}/.local/share/autofactory/ui-service.token"),
        );
        deny_unused_home_paths(
            home,
            &HOME_CREDENTIAL_PATHS,
            &request.cwd,
            &writable,
            &git_dirs,
            &mut read_denied,
        );
        #[cfg(target_os = "macos")]
        deny_unused_macos_tcc_dirs(home, &request.cwd, &writable, &git_dirs, &mut read_denied);
    }
    for (warm, explicit) in [
        (
            env.home
                .as_ref()
                .map(|h| format!("{h}/{DEFAULT_WARM_SLOTS_REL}")),
            false,
        ),
        (
            toolchain_home(None, &env.parent_env, "AAF_WARM_SLOTS_DIR"),
            true,
        ),
    ]
    .into_iter()
    .filter_map(|(opt, explicit)| opt.map(|p| (p, explicit)))
    {
        let warm_path = Path::new(&warm);
        let warm_canon = sandbox::canonical(&warm).ok();
        let under_writable = writable.iter().chain(&worktree).any(|root| {
            warm_path.starts_with(Path::new(root))
                || warm_canon
                    .as_ref()
                    .zip(sandbox::canonical(root).ok())
                    .is_some_and(|(w, r)| w.starts_with(r))
        });
        if under_writable || (cfg!(target_os = "linux") && explicit) {
            let _ = aaf_fp::fs_private::create_dir(warm_path);
        }
        push_unique(&mut write_denied, warm.clone());
        push_unique(&mut read_denied, warm);
    }
    if cfg!(target_os = "macos") {
        create_missing_roots(
            &writable,
            write_denied
                .iter()
                .chain(&write_denied_prefix)
                .chain(&path_dirs),
        )?;
    }
    for path in &request.sandbox.read_denied_paths {
        push_unique(&mut read_denied, path.clone());
    }
    let deny_keychain_dir = if cfg!(target_os = "macos")
        && should_deny_macos_keychain(env.keychain_policy, executor, passed_env)
    {
        env.home
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|home| format!("{}/Library/Keychains", home.trim_end_matches('/')))
    } else {
        None
    };
    let mut writable_data_files = Vec::new();
    if !read_only
        && cfg!(target_os = "macos")
        && let Some(home) = env.home.as_deref().filter(|h| !h.is_empty())
    {
        let lock = Path::new(home.trim_end_matches('/')).join(".robolectric-download-lock");
        let safe_regular = match std::fs::symlink_metadata(&lock) {
            Ok(meta) => meta.file_type().is_file(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&lock)
                .is_ok(),
            Err(_) => false,
        };
        if safe_regular {
            push_unique(
                &mut writable_data_files,
                lock.to_string_lossy().into_owned(),
            );
        }
    }
    Ok(SandboxPaths {
        writable,
        writable_regex: account.writable_regex,
        write_denied,
        write_denied_prefix,
        // Data dir + warm-slots stay closed (`~/.claude` stays open for account symlinks).
        read_denied,
        read_reopened: queue,
        write_reopened: queue_guest,
        worktree,
        git_dirs,
        worktrees_root,
        extra_worktrees_roots,
        path_dirs,
        writable_data_files,
        run_mark,
        deny_keychain_dir,
    })
}

fn deny_unused_home_paths(
    home: &str,
    entries: &[&str],
    cwd: &str,
    writable: &[String],
    git_dirs: &[String],
    read_denied: &mut Vec<String>,
) {
    let active_paths: Vec<(PathBuf, Option<PathBuf>)> = std::iter::once(cwd)
        .chain(writable.iter().map(String::as_str))
        .chain(git_dirs.iter().map(String::as_str))
        .map(|raw| (PathBuf::from(raw), sandbox::canonical(raw).ok()))
        .collect();
    for name in entries {
        let candidate = format!("{home}/{name}");
        let cand_path = Path::new(&candidate);
        let cand_canon = sandbox::canonical(&candidate).ok();
        let needed = active_paths.iter().any(|(raw, canon)| {
            raw.starts_with(cand_path)
                || cand_canon
                    .as_ref()
                    .zip(canon.as_ref())
                    .is_some_and(|(c, a)| a.starts_with(c))
        });
        if !needed {
            push_unique(read_denied, candidate);
        }
    }
}

#[cfg(target_os = "macos")]
fn deny_unused_macos_tcc_dirs(
    home: &str,
    cwd: &str,
    writable: &[String],
    git_dirs: &[String],
    read_denied: &mut Vec<String>,
) {
    deny_unused_home_paths(
        home,
        &MACOS_TCC_PERSONAL_DIRS,
        cwd,
        writable,
        git_dirs,
        read_denied,
    );
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn macos_tcc_personal_dirs_denied_unless_task_lives_inside_one() {
        let home = "/Users/tester";
        let mut denied = Vec::new();
        deny_unused_macos_tcc_dirs(
            home,
            "/Volumes/Data/repo",
            &["/tmp".to_string()],
            &[],
            &mut denied,
        );
        for d in MACOS_TCC_PERSONAL_DIRS {
            assert!(
                denied.contains(&format!("{home}/{d}")),
                "expected {home}/{d} in read_denied"
            );
        }

        let mut desktop_repo_denied = Vec::new();
        deny_unused_macos_tcc_dirs(
            home,
            "/Users/tester/Desktop/my-app",
            &["/tmp".to_string()],
            &[],
            &mut desktop_repo_denied,
        );
        assert!(!desktop_repo_denied.contains(&format!("{home}/Desktop")));
        assert!(desktop_repo_denied.contains(&format!("{home}/Documents")));
        assert!(desktop_repo_denied.contains(&format!("{home}/Downloads")));
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod unix_symlink_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn create_missing_roots_rejects_dangling_symlink_root() {
        let tmp = tempfile::tempdir().unwrap();
        let sym_root = tmp.path().join("gradle-link");
        symlink(tmp.path().join("does-not-exist-target"), &sym_root).unwrap();
        let sym_str = sym_root.to_string_lossy().into_owned();
        let closed = [format!("{sym_str}/init.d")];
        let err = create_missing_roots(&[sym_str], closed.iter()).unwrap_err();
        assert!(
            matches!(err, PortError::Invalid(_)),
            "expected symlink refusal, got {err:?}"
        );
    }

    #[test]
    fn home_credential_paths_denied_unless_active_path_lives_inside() {
        let home = "/Users/tester";
        let mut denied = Vec::new();
        deny_unused_home_paths(
            home,
            &HOME_CREDENTIAL_PATHS,
            "/Volumes/Data/repo",
            &["/tmp".to_string()],
            &[],
            &mut denied,
        );
        for rel in HOME_CREDENTIAL_PATHS {
            assert!(
                denied.contains(&format!("{home}/{rel}")),
                "expected {home}/{rel} in read_denied"
            );
        }

        let mut ssh_repo_denied = Vec::new();
        deny_unused_home_paths(
            home,
            &HOME_CREDENTIAL_PATHS,
            "/Users/tester/.ssh/repo",
            &["/tmp".to_string()],
            &[],
            &mut ssh_repo_denied,
        );
        assert!(!ssh_repo_denied.contains(&format!("{home}/.ssh")));
        assert!(ssh_repo_denied.contains(&format!("{home}/.aws")));
        assert!(ssh_repo_denied.contains(&format!("{home}/.netrc")));
    }
}
