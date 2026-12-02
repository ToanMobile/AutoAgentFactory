#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `aaf run` installs the Antigravity workspace hook (`.agents/hooks.json`)
//! into the primary checkout on a machine that has Antigravity. Live on
//! GeelyEx2 an Antigravity IDE session edited `main` directly: only Claude
//! had `aaf-hook` registered, and the Antigravity registration AAF knew
//! (`.gemini/settings.json`) is a file Antigravity never reads.
//! Real binary and git; `aaf-hook` is a stand-in script, HOME is a temp dir.

#[path = "factory_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use support::{Fixture, Out, git};

#[path = "../../aaf-fp/tests/exec_support.rs"]
mod exec_support;

const CONFIG: &str = "[commands]\ntest_scoped = \"true\"\n";
const REL: &str = ".agents/hooks.json";

struct World {
    fx: Fixture,
    hook: PathBuf,
    path: String,
}

impl World {
    fn new(antigravity: bool) -> World {
        let fx = Fixture::new();
        let dir = fx.repo.join(".autofactory");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), CONFIG).unwrap();
        git(&fx.repo, &["add", ".autofactory/config.toml"]);
        git(&fx.repo, &["commit", "--quiet", "-m", "configure aaf"]);
        if antigravity {
            fs::create_dir_all(fx.root().join("home/.gemini/antigravity")).unwrap();
        }
        let hook_bin = fx.root().join("hook-bin");
        fs::create_dir_all(&hook_bin).unwrap();
        let hook = hook_bin.join("aaf-hook");
        exec_support::write_executable(&hook, "#!/bin/sh\nexit 0\n");
        // No task is queued; the run only needs an executor to start.
        exec_support::write_executable(&hook_bin.join("claude"), "#!/bin/sh\nexit 0\n");
        let path = format!("{}:/usr/bin:/bin", hook_bin.display());
        World { fx, hook, path }
    }

    fn run(&self) -> Out {
        self.fx.aaf_in(
            &self.fx.repo,
            &["run", "--unsandboxed"],
            &[("PATH", self.path.as_str())],
        )
    }

    fn file(&self) -> PathBuf {
        self.fx.repo.join(REL)
    }

    fn read(&self) -> Option<Value> {
        let text = fs::read_to_string(self.file()).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }
}

fn warnings(out: &Out) -> String {
    out.json
        .get("warnings")
        .map(Value::to_string)
        .unwrap_or_default()
}

fn hook_command(path: &Path) -> String {
    format!("{} --host antigravity", path.display())
}

#[test]
fn a_run_installs_the_antigravity_guard_and_keeps_other_hook_sets() {
    let world = World::new(true);
    fs::create_dir_all(world.file().parent().unwrap()).unwrap();
    fs::write(world.file(), r#"{"mine":{"PreToolUse":[]}}"#).unwrap();

    let out = world.run();

    let hooks = world.read().expect(&out.stderr);
    assert_eq!(hooks["mine"], json!({"PreToolUse": []}), "{}", out.stderr);
    assert_eq!(
        hooks["aaf-hook"],
        json!({"PreToolUse": [{
            "matcher": "*",
            "hooks": [{"type": "command", "command": hook_command(&world.hook)}],
        }]}),
        "{}",
        out.stderr
    );
    // Untracked, and the checkout stays clean for the fast-forward.
    assert_eq!(
        git(&world.fx.repo, &["status", "--porcelain", "-uno"]).trim(),
        ""
    );

    let before = fs::read_to_string(world.file()).unwrap();
    let again = world.run();
    assert_eq!(
        fs::read_to_string(world.file()).unwrap(),
        before,
        "{}",
        again.stderr
    );
    assert!(
        !warnings(&again).contains("Antigravity"),
        "{}",
        warnings(&again)
    );
}

#[test]
fn a_tracked_hooks_file_is_left_alone_with_a_warning() {
    let world = World::new(true);
    fs::create_dir_all(world.file().parent().unwrap()).unwrap();
    fs::write(world.file(), "{}\n").unwrap();
    git(&world.fx.repo, &["add", REL]);
    git(&world.fx.repo, &["commit", "--quiet", "-m", "team hooks"]);

    let out = world.run();

    assert_eq!(fs::read_to_string(world.file()).unwrap(), "{}\n");
    assert!(
        warnings(&out).contains("Antigravity main guard not installed")
            && warnings(&out).contains("tracked"),
        "{} / {}",
        warnings(&out),
        out.stderr
    );
}

#[test]
fn a_machine_without_antigravity_gets_no_file() {
    let world = World::new(false);
    let out = world.run();
    assert!(world.read().is_none(), "{}", out.stderr);
}

#[test]
fn doctor_install_guards_outside_a_repo_covers_every_known_repo() {
    // `/aaf-update` runs this after a reinstall, so a repository no
    // `aaf run` touched since is guarded too.
    let world = World::new(true);
    world.fx.add("a task, so aaf knows the repository");
    let outside = world.fx.root().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();

    let out = world.fx.aaf_in(
        &outside,
        &["doctor", "--install-guards"],
        &[("PATH", world.path.as_str())],
    );

    let hooks = world.read().expect(&out.stderr);
    assert_eq!(
        hooks["aaf-hook"]["PreToolUse"][0]["hooks"][0]["command"],
        json!(hook_command(&world.hook)),
        "{}",
        out.stderr
    );
    let again = world.fx.aaf_in(
        &outside,
        &["doctor", "--install-guards", "--json"],
        &[("PATH", world.path.as_str())],
    );
    assert!(
        again.json.to_string().contains("already current"),
        "{}",
        again.json
    );
}
