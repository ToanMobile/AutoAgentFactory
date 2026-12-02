#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::path;
use super::shell::{
    ConfineMode, REASON_NO_DATA_DIR, build_bwrap_argv, build_seatbelt_profile,
    linux_shell_argv_with_probe_and_container, macos_shell_argv, shell_argv,
};

fn canon_tempdir() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

#[test]
fn seatbelt_profile_rules_and_ancestors_for_normal_path() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("p/data");
    let repo = root.join("repo");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let profile = build_seatbelt_profile(&data, &repo).unwrap();
    let d = data.to_str().unwrap();
    assert!(profile.starts_with("(version 1)\n(allow default)\n"));
    assert!(profile.contains(&format!(
        "(deny file-write* (literal \"{}\"))\n",
        root.join("p").display()
    )));
    assert!(profile.contains(&format!("(deny file-write* (literal \"{d}\"))\n")));
    assert!(profile.contains(&format!(
        "(deny file-read* file-write* (subpath \"{d}\"))\n"
    )));
    assert!(profile.contains(&format!("(allow file-read* (subpath \"{d}/throttle\"))\n")));
    assert!(profile.contains(&format!(
        "(allow file-read* file-write* (subpath \"{d}/throttle/guest\"))\n"
    )));
    assert!(profile.contains(&format!(
        "(deny file-write* (literal \"{d}/throttle/guest\"))\n"
    )));
    let escaped = path::regex_escape(d);
    assert!(profile.contains(&format!(
        "(allow file-read* (regex #\"^{escaped}/locks/heavy\\.[0-9]+\\.token$\"))\n"
    )));
    assert!(!profile.contains(&format!("(subpath \"{}\")", repo.display())));
}

#[test]
fn seatbelt_profile_guards_leaf_intermediate_and_two_hop_symlinks() {
    let (_tmp, root) = canon_tempdir();
    let repo = root.join("repo");
    let real = root.join("dir3/real");
    let dir1 = root.join("dir1");
    let dir2 = root.join("dir2");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&real).unwrap();
    fs::create_dir_all(&dir1).unwrap();
    fs::create_dir_all(&dir2).unwrap();

    // 1-hop leaf symlink
    let leaf_link = dir1.join("leaf");
    symlink(&real, &leaf_link).unwrap();
    let p_leaf = build_seatbelt_profile(&leaf_link, &repo).unwrap();
    assert!(p_leaf.contains(&format!(
        "(deny file-write* (literal \"{}\"))\n",
        leaf_link.display()
    )));
    assert!(p_leaf.contains(&format!(
        "(deny file-read* file-write* (subpath \"{}\"))\n",
        real.display()
    )));

    // Intermediate symlink
    let mid_real = root.join("mid_real");
    fs::create_dir_all(mid_real.join("data")).unwrap();
    let mid_link = root.join("mid_link");
    symlink(&mid_real, &mid_link).unwrap();
    let through_mid = mid_link.join("data");
    let p_mid = build_seatbelt_profile(&through_mid, &repo).unwrap();
    assert!(p_mid.contains(&format!(
        "(deny file-write* (literal \"{}\"))\n",
        mid_link.display()
    )));
    assert!(p_mid.contains(&format!(
        "(deny file-write* (literal \"{}\"))\n",
        mid_real.join("data").display()
    )));

    // 2-hop symlink chain: dir1/link1 -> dir2/link2 -> dir3/real
    let link2 = dir2.join("link2");
    let link1 = dir1.join("link1");
    symlink(&real, &link2).unwrap();
    symlink(&link2, &link1).unwrap();
    let p_chain = build_seatbelt_profile(&link1, &repo).unwrap();
    for expected in [&link1, &dir1, &link2, &dir2, &real, &root.join("dir3")] {
        assert!(
            p_chain.contains(&format!(
                "(deny file-write* (literal \"{}\"))\n",
                expected.display()
            )),
            "missing literal guard for {} in:\n{p_chain}",
            expected.display()
        );
    }
}

#[test]
fn seatbelt_profile_quotes_spaces_and_regex_special_chars() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("my data.v1+test");
    let repo = root.join("repo");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let profile = build_seatbelt_profile(&data, &repo).unwrap();
    let d = data.to_str().unwrap();
    assert!(profile.contains(&format!(
        "(deny file-read* file-write* (subpath \"{d}\"))\n"
    )));
    assert!(profile.contains("my data\\.v1\\+test/locks/heavy\\.[0-9]+\\.token$"));
}

#[test]
fn rejects_forbidden_characters_in_paths() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("data");
    let repo = root.join("repo");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&repo).unwrap();

    for bad in ["bad\"quote", "bad\\slash", "bad\nline", "bad\x07ctrl"] {
        let bad_path = root.join(bad);
        assert!(build_seatbelt_profile(&bad_path, &repo).is_err(), "{bad:?}");
        assert!(build_seatbelt_profile(&data, &bad_path).is_err(), "{bad:?}");
        assert!(
            build_bwrap_argv(Path::new("/usr/bin/bwrap"), "true", &repo, &bad_path).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn cwd_rules_reject_data_dir_and_locks_but_reopen_warm_slots() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("data");
    let locks = data.join("locks");
    let slot = data.join("warm-slots/oracle/slot-0");
    fs::create_dir_all(&locks).unwrap();
    fs::create_dir_all(&slot).unwrap();

    assert!(build_seatbelt_profile(&data, &data).is_err());
    assert!(build_seatbelt_profile(&data, &locks).is_err());
    assert!(build_bwrap_argv(Path::new("/usr/bin/bwrap"), "true", &data, &data).is_err());
    assert!(build_bwrap_argv(Path::new("/usr/bin/bwrap"), "true", &locks, &data).is_err());

    let profile = build_seatbelt_profile(&data, &slot).unwrap();
    assert!(profile.contains(&format!(
        "(allow file-read* file-write* (subpath \"{}\"))\n",
        slot.display()
    )));
}

#[test]
fn none_or_missing_data_dir_returns_bare_sh() {
    let (_tmp, root) = canon_tempdir();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();

    let (argv, mode) = shell_argv("echo hi", &repo, None).unwrap();
    assert_eq!(
        argv,
        vec![OsString::from("/bin/sh"), "-c".into(), "echo hi".into()]
    );
    assert_eq!(
        mode,
        ConfineMode::Unconfined {
            reason: REASON_NO_DATA_DIR.to_string()
        }
    );

    let missing = root.join("does-not-exist");
    let (argv2, mode2) = shell_argv("echo hi", &repo, Some(&missing)).unwrap();
    assert_eq!(argv2, argv);
    assert_eq!(mode2, mode);
}

#[test]
fn macos_missing_sandbox_exec_fails_closed() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("data");
    let repo = root.join("repo");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let err =
        macos_shell_argv("true", &repo, &data, Path::new("/nonexistent/sandbox-exec")).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("gate commands cannot be confined:")
    );
}

#[test]
fn bwrap_argv_pins_ancestors_shallow_to_deep_before_tmpfs_and_rejects_symlinks() {
    let (_tmp, root) = canon_tempdir();
    let data = root.join("a/b/data");
    let repo = root.join("repo");
    fs::create_dir_all(data.join("throttle/guest")).unwrap();
    fs::create_dir_all(data.join("locks")).unwrap();
    fs::write(data.join("locks/heavy.0.token"), "token=abc\n").unwrap();
    fs::write(data.join("locks/repo.run.lock"), "").unwrap();
    fs::create_dir_all(&repo).unwrap();

    let argv = build_bwrap_argv(Path::new("/usr/bin/bwrap"), "echo ok", &repo, &data).unwrap();
    let strs: Vec<&str> = argv.iter().map(|s| s.to_str().unwrap()).collect();

    assert_eq!(strs[0], "/usr/bin/bwrap");
    assert!(strs.contains(&"--die-with-parent"));
    assert!(!strs.contains(&"--new-session"));

    let tmpfs_pos = strs.iter().position(|&s| s == "--tmpfs").unwrap();
    assert_eq!(strs[tmpfs_pos + 1], data.to_str().unwrap());

    let mut expected_ancestors: Vec<&Path> = data
        .ancestors()
        .skip(1)
        .filter(|p| p.parent().is_some())
        .collect();
    expected_ancestors.reverse();
    assert!(expected_ancestors.len() >= 2);
    let mut prev_pos = 0usize;
    for anc in &expected_ancestors {
        let anc_s = anc.to_str().unwrap();
        let pos = strs
            .windows(3)
            .position(|w| w == ["--bind", anc_s, anc_s])
            .unwrap_or_else(|| panic!("missing --bind for {anc_s}: {strs:?}"));
        assert!(pos < tmpfs_pos, "--bind {anc_s} must precede --tmpfs");
        assert!(pos > prev_pos, "ancestors must be ordered shallow->deep");
        prev_pos = pos;
    }
    assert!(strs.windows(3).any(|w| w
        == [
            "--ro-bind",
            data.join("locks/heavy.0.token").to_str().unwrap(),
            data.join("locks/heavy.0.token").to_str().unwrap(),
        ]));
    assert!(!strs.iter().any(|s| s.contains("repo.run.lock")));
    assert!(
        strs.windows(2)
            .any(|w| w == ["--chdir", repo.to_str().unwrap()])
    );

    // Symlinked data dir -> ConfineError when bwrap probe succeeded.
    let link = root.join("data_link");
    symlink(&data, &link).unwrap();
    let err = build_bwrap_argv(Path::new("/usr/bin/bwrap"), "true", &repo, &link).unwrap_err();
    assert_eq!(
        err.0,
        "data dir path goes through a symlink; set AAF_DATA_DIR to its resolved path"
    );

    // When bwrap probe fails outside a container, gate confinement fails closed;
    // inside a hardened container, it falls back to Unconfined.
    let probe_err =
        linux_shell_argv_with_probe_and_container("true", &repo, &link, Err("bwrap missing"), None)
            .unwrap_err();
    assert!(
        probe_err
            .to_string()
            .starts_with("gate commands cannot be confined:")
    );
    assert_eq!(probe_err.0, "bwrap missing");

    let (cont_argv, cont_mode) = linux_shell_argv_with_probe_and_container(
        "true",
        &repo,
        &link,
        Err("bwrap missing"),
        Some("docker"),
    )
    .unwrap();
    assert_eq!(cont_argv, super::shell::bare_sh("true"));
    assert_eq!(
        cont_mode,
        ConfineMode::Unconfined {
            reason: "hardened container (docker); bwrap missing".to_string()
        }
    );
}

#[test]
fn idle_timeout_ignores_supervisor_paused_duration() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    struct PauseSupervisor {
        pause_for: Duration,
        started: Instant,
    }
    impl super::proc::Supervise for PauseSupervisor {
        fn tick(&mut self, _pgid: u32, _elapsed: Duration) -> bool {
            self.started.elapsed() < self.pause_for
        }
    }

    // Command sleeps 0.9s with no output. Supervisor reports paused for 0.8s,
    // so unpaused silent duration (~0.1s) stays far under the 0.5s idle timeout.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "sleep 0.9; echo done"]);
    let mut sup = PauseSupervisor {
        pause_for: Duration::from_millis(800),
        started: Instant::now(),
    };
    let done = super::proc::capture_supervised_with_idle(
        cmd,
        Duration::from_secs(10),
        Some(Duration::from_millis(500)),
        Some(1024),
        true,
        &mut sup,
    )
    .unwrap();
    assert!(
        !done.timed_out,
        "paused silence must not trigger idle timeout"
    );
    assert_eq!(done.exit_code, Some(0));
    assert!(String::from_utf8_lossy(&done.output).contains("done"));
}

#[test]
fn seatbelt_reopen_warm_slot_allows_canonicalize_and_keeps_data_dir_denied() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let slot_dir = data_dir.join("warm-slots/oracle/repo123/slot-0");
    fs::create_dir_all(&slot_dir).unwrap();
    fs::write(data_dir.join("aaf.db"), "secret-db").unwrap();
    fs::write(data_dir.join("receipt.key"), "secret-key").unwrap();
    fs::write(slot_dir.join("marker.txt"), "ok").unwrap();

    let profile = super::shell::build_seatbelt_profile(&data_dir, &slot_dir).unwrap();
    let data_canon = fs::canonicalize(&data_dir).unwrap();
    let oracle_parent = fs::canonicalize(data_dir.join("warm-slots/oracle/repo123")).unwrap();
    assert!(
        profile.contains(&format!(
            "(allow file-read-metadata (literal \"{}\"))",
            data_canon.display()
        )),
        "expected file-read-metadata literal for data_dir:\n{profile}"
    );
    assert!(
        profile.contains(&format!(
            "(allow file-read-metadata (literal \"{}\"))",
            oracle_parent.display()
        )),
        "expected file-read-metadata literal for oracle repo ancestor:\n{profile}"
    );

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        let script = format!(
            "python3 -c 'import os; p = os.path.realpath(\".\"); assert os.path.isfile(os.path.join(p, \"marker.txt\"))' && \
             (! cat \"{}/receipt.key\" 2>/dev/null) && \
             (! ls \"{}\" >/dev/null 2>&1)",
            data_canon.display(),
            data_canon.display()
        );
        let (argv, _mode) = super::shell::shell_argv(&script, &slot_dir, Some(&data_dir)).unwrap();
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&slot_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "confined warm-slot probe failed: status={:?}\nstdout={}\nstderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

/// R21 (all three judges): the gate keeps a 4 KB tail, and the `aaf slot`
/// admission line comes before the build output, so a late-admitted command
/// that printed more lost the line its starvation is read from.
#[test]
fn a_capped_capture_keeps_the_slot_lines_that_scrolled_out() {
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args([
        "-c",
        "echo 'aaf slot: test_scoped: waiting for a heavy slot, 600s'; \
         echo 'aaf slot: test_scoped: admitted to heavy slot 1 after 900s'; \
         i=0; while [ $i -lt 400 ]; do echo 'Task :compile building module output line'; i=$((i+1)); done; \
         echo last",
    ]);
    let got =
        super::proc::capture(cmd, std::time::Duration::from_secs(30), Some(4096), true).unwrap();
    let text = String::from_utf8_lossy(&got.output);
    assert_eq!(aaf_domain::slot_log::slot_wait_secs(&text), 900, "{text}");
    assert!(text.trim_end().ends_with("last"), "{text}");
    assert!(got.output.len() < 4096 + 1024, "{}", got.output.len());
}
