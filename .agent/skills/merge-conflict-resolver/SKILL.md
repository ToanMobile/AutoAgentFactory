---
name: merge-conflict-resolver
description: Safe Git merge, rebase, and cherry-pick conflict resolution preserving both intents with post-resolution verification.
triggers: merge, conflict, rebase, cherry-pick, unmerged, theirs, ours
paths: **/*
---

# Merge Conflict Resolver

1. **Understand Both Sides Before Editing**
   - Inspect conflicted paths (`git status --short`, `git diff --check`) and read both ours (`HEAD`) and theirs (`MERGE_HEAD` / incoming commit) surrounding context before choosing lines.
   - Preserve the behavioral intent of **both** branches unless one side explicitly supersedes the other in the task spec; never blindly take `ours` or `theirs` on shared logic, migrations, or config.

2. **Clean Resolution Hygiene**
   - Remove every conflict marker (`<<<<<<<`, `=======`, `>>>>>>>`, `|||||||`) and verify `git diff --check` reports zero stray markers or trailing whitespace artifacts.
   - Never hand-edit generated lockfiles or build artifacts into invalid syntax; regenerate them cleanly or resolve according to the package manager's rules.
   - Respect head-locked files (`.autofactory/config.toml`, `.claude/**`, `.agents/**`, `.mcp.json`, existing tests): if a conflict touches them, flag the change clearly for review.

3. **Post-Resolution Verification**
   - Re-run scoped unit/integration tests covering both merged behaviors after resolving conflicts.
   - In operator sessions, re-run `aaf gate` on the resolved tree before merging or pushing; never reuse a pre-conflict receipt.

## Headless / `AAF_RUN_ID` Mode

When `AAF_RUN_ID` is set, never stop to ask questions or wait for confirmation, and never invoke blocked host commands (`aaf gate`, `aaf approve`, `aaf proof record`, `aaf merge`, `aaf board add|ready|rework|adopt|unblock|unfreeze|approve-plan|undo|steer|split|dep|import-issues|sync-github|cancel`, `aaf skills sync`, `aaf memory add|prune`, `aaf gc`, `aaf handover --out/--open`, `aaf run`, `aaf init`, `aaf plan`, `aaf sop run|init|approve|send-back`, `aaf cockpit|telegram|ui|update|upgrade`). Resolve conflicts cleanly via `git rebase`, verify with `git diff --check` and the repo's own test runner, and finish cleanly on the task branch so the factory runs `aaf gate` automatically.
