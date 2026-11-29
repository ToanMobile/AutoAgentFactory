#!/usr/bin/env bash
# Safely reset historical AAF Health (/health, legacy /studio, /api/report) telemetry data so
# post-fix measurements start clean without interrupting live running workers.
set -euo pipefail

DRY_RUN=0
ARCHIVE_CLOSED=1
RESET_CYCLES=0
UNFREEZE=0
RESTART_UI=0
DO_BACKUP=1
DATA_DIR="${AAF_DATA_DIR:-$HOME/.local/share/autofactory}"
HEALTH_CACHE_DIR="${AAF_HEALTH_CACHE_DIR:-$HOME/.cache/aaf-health}"

usage() {
  cat <<'EOF'
Usage: reset_studio.sh [OPTIONS]

Safely clear historical AAF Health telemetry (finished runs, closed-task
telemetry events, orphan v8 memory injections, root budget counters, deleted-run
streams, health time-series cache, and optionally archive old done/cancelled
tasks) while preserving active tasks, open-task gate/audit evidence, accounts,
repo memories, receipt keys, and live running workers.

Options:
  --dry-run        Preview counts without modifying DB or files
  --keep-closed    Do not archive existing done/cancelled tasks
  --reset-cycles   Reset unblock_cycles=0 on ready/gating tasks (removes retry cap)
  --unfreeze       Also clear root_budgets.frozen and meta.factory_frozen (human TTY only; refused inside AAF_RUN_ID)
  --restart-ui     Restart com.autoagentfactory.ui (may interrupt active runs!)
  --no-backup      Skip automatic SQLite backup before reset
  -h, --help       Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --keep-closed) ARCHIVE_CLOSED=0; shift ;;
    --reset-cycles) RESET_CYCLES=1; shift ;;
    --unfreeze) UNFREEZE=1; shift ;;
    --restart-ui) RESTART_UI=1; shift ;;
    --no-backup) DO_BACKUP=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ "$UNFREEZE" -eq 1 ]]; then
  if [[ -n "${AAF_RUN_ID:-}" ]]; then
    echo "error: --unfreeze is a Tier-A human action and is refused inside an agent run (AAF_RUN_ID is set)" >&2
    exit 2
  fi
  if [[ ! -t 0 ]]; then
    echo "error: --unfreeze requires an interactive human TTY" >&2
    exit 2
  fi
fi

DB_PATH="$DATA_DIR/aaf.db"
if [[ ! -f "$DB_PATH" ]]; then
  echo "error: AAF database not found at $DB_PATH" >&2
  exit 1
fi

python3 - "$DB_PATH" "$DATA_DIR" "$HEALTH_CACHE_DIR" "$DRY_RUN" "$ARCHIVE_CLOSED" "$RESET_CYCLES" "$UNFREEZE" "$DO_BACKUP" <<'PY'
import datetime
import fcntl
import os
import pathlib
import sqlite3
import sys
import time

db_path = pathlib.Path(sys.argv[1])
data_dir = pathlib.Path(sys.argv[2])
health_cache_dir = pathlib.Path(sys.argv[3])
dry_run = sys.argv[4] == "1"
archive_closed = sys.argv[5] == "1"
reset_cycles = sys.argv[6] == "1"
unfreeze = sys.argv[7] == "1"
do_backup = sys.argv[8] == "1"

# Global/run telemetry safe to delete for non-running runs.
RUN_TELEMETRY_KINDS = (
    "run_started",
    "run_finished",
    "budget_frozen",
    "factory_frozen",
    "factory_unfrozen",
    "factory_halted",
    "account_cooldown",
)
# Task-evidence and epoch-boundary events: NEVER delete for open tasks
# (only for tasks already done, cancelled, or archived).
CLOSED_TASK_ONLY_KINDS = (
    "gate_result",
    "cross_audit",
    "unblock_step",
    "merge_result",
    "pr_feedback",
    "rework_requested",
    "task_state_changed",
)

now = int(time.time())
conn = sqlite3.connect(str(db_path), timeout=30.0)
conn.isolation_level = None  # explicit transactions
cur = conn.cursor()

def build_event_delete(running_ids):
    run_ph = ",".join("?" for _ in RUN_TELEMETRY_KINDS)
    closed_ph = ",".join("?" for _ in CLOSED_TASK_ONLY_KINDS)
    closed_clause = (
        f"(kind IN ({closed_ph}) AND task_id IN "
        f"(SELECT id FROM tasks WHERE state IN ('done', 'cancelled') OR archived_at IS NOT NULL))"
    )
    if running_ids:
        live_ph = ",".join("?" for _ in running_ids)
        where = (
            f"((kind IN ({run_ph}) AND (run_id IS NULL OR run_id NOT IN ({live_ph}))) "
            f"OR {closed_clause})"
        )
        params = list(RUN_TELEMETRY_KINDS) + sorted(running_ids) + list(CLOSED_TASK_ONLY_KINDS)
    else:
        where = f"(kind IN ({run_ph}) OR {closed_clause})"
        params = list(RUN_TELEMETRY_KINDS) + list(CLOSED_TASK_ONLY_KINDS)
    return where, params

has_mem_inj = (
    cur.execute(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'repo_memory_injections'"
    ).fetchone()
    is not None
)

running_run_ids = {
    row[0] for row in cur.execute("SELECT id FROM runs WHERE status = 'running'").fetchall()
}
finished_run_ids = [
    row[0] for row in cur.execute("SELECT id FROM runs WHERE status != 'running'").fetchall()
]
finished_runs_cnt = len(finished_run_ids)

del_events_where, del_events_params = build_event_delete(running_run_ids)
telemetry_events_cnt = cur.execute(
    f"SELECT COUNT(*) FROM events WHERE {del_events_where}", del_events_params
).fetchone()[0]
kept_events_cnt = cur.execute("SELECT COUNT(*) FROM events").fetchone()[0] - telemetry_events_cnt

orphan_mem_inj_cnt = 0
if has_mem_inj:
    orphan_mem_inj_cnt = cur.execute(
        "SELECT COUNT(*) FROM repo_memory_injections "
        "WHERE run_id NOT IN (SELECT id FROM runs WHERE status = 'running')"
    ).fetchone()[0]

root_budgets_cnt = cur.execute("SELECT COUNT(*) FROM root_budgets").fetchone()[0]
closed_visible_cnt = cur.execute(
    "SELECT COUNT(*) FROM tasks WHERE state IN ('done', 'cancelled') AND archived_at IS NULL"
).fetchone()[0]
reset_cycles_cnt = cur.execute(
    "SELECT COUNT(*) FROM tasks WHERE state IN ('ready', 'gating') AND unblock_cycles > 0 AND archived_at IS NULL"
).fetchone()[0]

streams_dir = data_dir / "streams"
finished_set = set(finished_run_ids)
stale_streams = []
if streams_dir.is_dir():
    for entry in streams_dir.iterdir():
        if entry.is_file() and entry.suffix == ".jsonl" and entry.stem in finished_set:
            stale_streams.append(entry)

metrics_file = health_cache_dir / "metrics.jsonl"
metrics_exists = metrics_file.exists() and metrics_file.stat().st_size > 0

print("=== AAF HEALTH RESET PLAN ===")
print(f"mode           : {'DRY-RUN (no changes)' if dry_run else 'APPLY'}")
print(f"db             : {db_path}")
print(f"live running   : {len(running_run_ids)} run(s) preserved")
print(f"runs to delete : {finished_runs_cnt} finished run(s)")
print(f"events         : delete {telemetry_events_cnt} telemetry/closed-task event(s), keep {kept_events_cnt} open-task/structural/live event(s)")
print(f"v8 injections  : delete {orphan_mem_inj_cnt} finished-run injection row(s) (repo_memories preserved)")
print(f"root_budgets   : reset usage counters on {root_budgets_cnt} row(s) & prune closed roots (frozen={'CLEAR (--unfreeze)' if unfreeze else 'preserved'})")
print(f"closed tasks   : {'archive ' + str(closed_visible_cnt) + ' done/cancelled task(s)' if archive_closed else 'keep visible (--keep-closed)'}")
print(f"unblock_cycles : {'reset ' + str(reset_cycles_cnt) + ' ready/gating task(s)' if reset_cycles else 'unchanged (pass --reset-cycles to zero)'}")
print(f"streams/*.jsonl: delete {len(stale_streams)} finished-run stream file(s)")
print(f"health metrics : {'clear ' + str(metrics_file) if metrics_exists else 'already empty'}")

if dry_run:
    conn.close()
    sys.exit(0)

backup_path = None
if do_backup:
    backup_dir = data_dir / "backups"
    backup_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    backup_path = backup_dir / f"aaf-before-studio-reset-{stamp}.db"
    old_umask = os.umask(0o077)
    try:
        dst = sqlite3.connect(str(backup_path))
        try:
            conn.backup(dst)
        finally:
            dst.close()
        os.chmod(backup_path, 0o600)
    finally:
        os.umask(old_umask)
    # Keep only the 5 most recent reset backups.
    backups = sorted(backup_dir.glob("aaf-before-studio-reset-*.db"))
    for old in backups[:-5]:
        try:
            old.unlink()
        except OSError:
            pass
    print(f"backup         : {backup_path}")

deleted_run_ids = set()
orig_trigger_sql = None
deleted_mem_inj = 0
try:
    cur.execute("BEGIN IMMEDIATE")
    # Snapshot trigger SQL and live/finished run IDs inside the write transaction.
    trig_row = cur.execute(
        "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'events_no_delete'"
    ).fetchone()
    orig_trigger_sql = trig_row[0] if trig_row else None

    running_run_ids = {
        row[0] for row in cur.execute("SELECT id FROM runs WHERE status = 'running'").fetchall()
    }
    deleted_run_ids = {
        row[0] for row in cur.execute("SELECT id FROM runs WHERE status != 'running'").fetchall()
    }
    del_events_where, del_events_params = build_event_delete(running_run_ids)

    cur.execute("DELETE FROM runs WHERE status != 'running'")
    deleted_runs = cur.rowcount

    if has_mem_inj:
        cur.execute(
            "DELETE FROM repo_memory_injections "
            "WHERE run_id NOT IN (SELECT id FROM runs)"
        )
        deleted_mem_inj = cur.rowcount

    if orig_trigger_sql:
        cur.execute("DROP TRIGGER IF EXISTS events_no_delete")
    cur.execute(f"DELETE FROM events WHERE {del_events_where}", del_events_params)
    deleted_events = cur.rowcount
    if orig_trigger_sql:
        cur.execute(orig_trigger_sql)

    cur.execute(
        "DELETE FROM root_budgets "
        "WHERE root_id NOT IN ("
        "  SELECT DISTINCT root_id FROM tasks "
        "  WHERE root_id IS NOT NULL AND state NOT IN ('done', 'cancelled') AND archived_at IS NULL"
        ")"
    )
    pruned_budgets = cur.rowcount
    if unfreeze:
        cur.execute(
            "UPDATE root_budgets SET tokens_used = 0, wall_secs_used = 0, cycles_used = 0, frozen = 0"
        )
    else:
        cur.execute(
            "UPDATE root_budgets SET tokens_used = 0, wall_secs_used = 0, cycles_used = 0"
        )
    reset_budgets = cur.rowcount

    meta_updates = [("consecutive_root_fails", "0")]
    if unfreeze:
        meta_updates.extend([
            ("factory_frozen", "0"),
            ("factory_unfrozen_at", str(now)),
        ])
    for k, v in meta_updates:
        cur.execute(
            "INSERT INTO meta (key, value) VALUES (?, ?) "
            "ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            (k, v),
        )

    archived_tasks = 0
    if archive_closed:
        cur.execute(
            "UPDATE tasks SET archived_at = ? "
            "WHERE state IN ('done', 'cancelled') AND archived_at IS NULL",
            (now,),
        )
        archived_tasks = cur.rowcount

    cycles_cleared = 0
    if reset_cycles:
        cur.execute(
            "UPDATE tasks SET unblock_cycles = 0 "
            "WHERE state IN ('ready', 'gating') AND unblock_cycles > 0 AND archived_at IS NULL"
        )
        cycles_cleared = cur.rowcount

    cur.execute("COMMIT")
except Exception:
    try:
        cur.execute("ROLLBACK")
    except Exception:
        pass
    raise

# Checkpoint WAL cleanly (warn if busy=1 due to active readers).
try:
    ck = cur.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
except sqlite3.Error as exc:
    ck = f"skipped ({exc})"

# Re-check currently running runs post-COMMIT so newly spawned runs are never unlinked.
post_running_ids = {
    row[0] for row in cur.execute("SELECT id FROM runs WHERE status = 'running'").fetchall()
}
conn.close()

removed_streams = 0
if streams_dir.is_dir():
    for run_id in deleted_run_ids - post_running_ids:
        candidate = streams_dir / f"{run_id}.jsonl"
        if candidate.is_file() and not candidate.is_symlink():
            try:
                candidate.unlink()
                removed_streams += 1
            except OSError:
                pass

if health_cache_dir.is_dir():
    lock_file = health_cache_dir / "metrics.jsonl.lock"
    with open(lock_file, "a+") as lf:
        fcntl.flock(lf.fileno(), fcntl.LOCK_EX)
        try:
            tmp = health_cache_dir / f".metrics.jsonl.tmp.{os.getpid()}"
            tmp.write_text("", encoding="utf-8")
            os.chmod(tmp, 0o600)
            os.replace(tmp, metrics_file)
        finally:
            fcntl.flock(lf.fileno(), fcntl.LOCK_UN)

wal_path = data_dir / "aaf.db-wal"
wal_kb = wal_path.stat().st_size // 1024 if wal_path.exists() else 0
ck_note = " (WARN: busy reader held WAL)" if isinstance(ck, tuple) and ck and ck[0] == 1 else ""

print("=== APPLIED ===")
print(f"deleted_runs   : {deleted_runs} (live running kept: {len(running_run_ids)})")
print(f"deleted_events : {deleted_events} (events_no_delete trigger restored: {bool(orig_trigger_sql)})")
print(f"v8_injections  : deleted={deleted_mem_inj} (repo_memories preserved)")
print(f"root_budgets   : reset={reset_budgets}, pruned={pruned_budgets}, unfreeze={unfreeze}")
print(f"archived_tasks : {archived_tasks}")
print(f"reset_cycles   : {cycles_cleared}")
print(f"removed_streams: {removed_streams}")
print(f"wal_checkpoint : {ck}{ck_note} (wal={wal_kb}KB)")
PY

if [[ "$DRY_RUN" -eq 1 ]]; then
  exit 0
fi

if [[ "$RESTART_UI" -eq 1 && -f "$HOME/Library/LaunchAgents/com.autoagentfactory.ui.plist" ]]; then
  echo "==> Restarting com.autoagentfactory.ui (--restart-ui)..."
  /bin/launchctl kickstart -k "gui/$(id -u)/com.autoagentfactory.ui" || true
  sleep 1
fi

echo ""
echo "=== POST-RESET STATUS ==="
aaf status --all || echo "(warn: aaf status --all exited non-zero)"

TOKEN_FILE="$DATA_DIR/ui-service.token"
if [[ -f "$TOKEN_FILE" ]] && curl -fsS --max-time 2 "http://127.0.0.1:4317/api/health" >/dev/null 2>&1; then
  TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"
  echo ""
  echo "=== LIVE /health CHECK (/api/report?since=24) ==="
  if STUDIO_JSON="$(printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" | curl -fsS --max-time 5 --config - "http://127.0.0.1:4317/api/report?since=24")"; then
    STUDIO_JSON="$STUDIO_JSON" python3 - <<'PY'
import json, os
d = json.loads(os.environ["STUDIO_JSON"])
td = d.get("token_diagnostics", {})
s = td.get("summary", {})
b = td.get("burn_rate", {})
alerts = td.get("alerts", [])
print(
    f"total_tokens={s.get('total_tokens', 0)} total_runs={s.get('total_runs', 0)} "
    f"wasted={s.get('wasted_tokens', 0)} ({s.get('wasted_runs', 0)} runs) "
    f"unmeas_long={s.get('unmeasured_long_runs', 0)}"
)
print(
    f"burn_rate: 5m={b.get('tokens_last_5m', 0)} 1h={b.get('tokens_last_1h', 0)} "
    f"24h={b.get('tokens_last_24h', 0)}"
)
print(f"alerts ({len(alerts)}): {[a.get('code') for a in alerts]}")
PY
  else
    echo "(Health report cache refreshes within ~15s)"
  fi
fi
