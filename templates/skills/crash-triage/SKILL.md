---
name: crash-triage
description: Root-cause crash, ANR, and native failure triage with paired RED->GREEN regression oracles.
triggers: crash, anr, panic, exception, stacktrace, crashlytics, sigsegv, bug, triage
paths: crates/**, src/**, app/**, lib/**, android/**, ios/**
---

# Crash & Production Triage

1. **Gather Evidence Before Editing**
   - Inspect stack traces, failure notes in your prompt, and `traces.txt` / Crashlytics logs (in operator sessions, also check `aaf board trace <task_id>`).
   - Normalize noisy frames (PIDs, timestamps, temp paths) to confirm whether an existing open task or recent 72h closure matches the fingerprint.

2. **Surgical Reproduction & Fix**
   - Identify the exact state invariant, lifecycle race, nullability gap, or main-thread blocking I/O causing the crash.
   - Write a minimal failing test (RED) at the real boundary before modifying production code.
   - Apply the smallest reversible fix so the paired test flips GREEN without loosening existing assertions.

3. **Verification**
   - Confirm no `unwrap()`/`expect()` (Rust) or unchecked `!!` / swallowed exceptions were introduced, run the project's test suite, and in operator sessions re-run `aaf gate`.

## Headless / `AAF_RUN_ID` Mode

When `AAF_RUN_ID` is set, never stop to ask questions or wait for confirmation, and never invoke blocked host commands (`aaf gate`, `aaf approve`, `aaf proof record`, `aaf merge`, `aaf board add|ready|rework|adopt|unblock|unfreeze|approve-plan|undo|steer|split|dep|import-issues|sync-github|cancel`, `aaf skills sync`, `aaf memory add|prune`, `aaf gc`, `aaf handover --out/--open`, `aaf run`, `aaf init`, `aaf plan`, `aaf sop run|init|approve|send-back`, `aaf cockpit|telegram|ui|update|upgrade`). Diagnose from the prompt notes, stack traces, and repository tests directly, land the paired RED -> GREEN regression fix on the task branch, and let the factory run `aaf gate` automatically.
