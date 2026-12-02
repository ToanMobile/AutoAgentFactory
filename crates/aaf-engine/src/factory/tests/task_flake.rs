//! Plan v2 item 5 (live GeelyEx2 t-e609177c-s3/s4: "1 of 1 reruns passed
//! without a code change"): a task's scoped flake files one deflake task
//! for the repository, unless the task's own diff touched the failing test.

use aaf_domain::gate::{CommandResult, GateStatus};

use super::world::World;
use crate::factory::full_gate::note_task_flake;

fn flaky_receipt() -> aaf_domain::gate::Receipt {
    let mut rec = super::fakes::receipt(
        std::path::Path::new("/wt/t1"),
        GateStatus::Blocked,
        vec!["command test_scoped failed (exit 1)".into()],
    );
    rec.commands.push(CommandResult {
        name: "test_scoped".into(),
        command: "bash scripts/aaf_scoped_test.sh".into(),
        exit_code: Some(1),
        timed_out: false,
        duration_ms: 1_000,
        log_tail: "EnergyStripTest > rounds_kwh FAILED\n".into(),
        slot_wait_ms: 0,
        slot_waiting_at_kill: false,
    });
    rec
}

const OTHER_DIFF: &str = "diff --git a/app/src/main/Energy.kt b/app/src/main/Energy.kt\n";

#[test]
fn a_flake_files_one_deflake_task_and_notes_repeats_on_it() {
    let world = World::new();
    world.add("t1");
    world.add("t2");
    let deps = world.deps();
    let first = note_task_flake(&deps, "t1", &flaky_receipt(), OTHER_DIFF)
        .unwrap()
        .expect("filed");
    let again = note_task_flake(&deps, "t2", &flaky_receipt(), OTHER_DIFF)
        .unwrap()
        .expect("noted");
    assert_eq!(first, again, "one open deflake task per failing command");
    let task = world.task(&first);
    assert!(
        task.spec.description.contains("t1"),
        "{}",
        task.spec.description
    );
    assert!(
        task.spec.description.contains("<untrusted-data"),
        "test output is quoted as untrusted: {}",
        task.spec.description
    );
}

#[test]
fn a_flake_in_a_test_the_task_itself_changed_is_not_filed() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let own = "diff --git a/app/src/test/EnergyStripTest.kt b/app/src/test/EnergyStripTest.kt\n";
    assert!(
        note_task_flake(&deps, "t1", &flaky_receipt(), own)
            .unwrap()
            .is_none()
    );
}

/// R22 (agy P2): a production file whose name also appears in the failing
/// output (Gradle prints the classes it compiles) does not make the flake the
/// task's own test; only a test file the task changed does.
#[test]
fn a_production_file_named_in_the_output_still_files_the_flake() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let prod = "diff --git a/app/src/main/Config.kt b/app/src/main/Config.kt\n";
    let mut receipt = flaky_receipt();
    receipt.commands[0].log_tail =
        "> Task :app:compileDebugKotlin Config\nEnergyStripTest > rounds_kwh FAILED\n".into();
    assert!(
        note_task_flake(&deps, "t1", &receipt, prod)
            .unwrap()
            .is_some()
    );
}

/// R23 (grok P2): a test file whose stem is a test runner's own word
/// (`tests.rs`, `src/test/tests.kt`) matched the word "tests" in any test
/// output, so every flake looked like the task's own test and none was filed.
#[test]
fn a_test_file_named_like_a_runner_word_does_not_claim_every_flake() {
    let world = World::new();
    world.add("t1");
    let deps = world.deps();
    let diff = "diff --git a/core/src/tests.rs b/core/src/tests.rs\n\
                diff --git a/app/src/test/kotlin/Tests.kt b/app/src/test/kotlin/Tests.kt\n";
    let mut receipt = flaky_receipt();
    receipt.commands[0].log_tail =
        "running 12 tests\nEnergyStripTest > rounds_kwh FAILED\ntest result: FAILED. 11 passed; 1 failed\n"
            .into();
    assert!(
        note_task_flake(&deps, "t1", &receipt, diff)
            .unwrap()
            .is_some()
    );
}
