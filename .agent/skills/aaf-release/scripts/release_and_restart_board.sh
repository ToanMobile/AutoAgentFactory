#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
DEFAULT_AAF_REPO="/Volumes/Data/Toan/AutoAgentFactory"
if [[ -f "$SCRIPT_DIR/../../../../Cargo.toml" ]]; then
  DEFAULT_AAF_REPO="$(cd "$SCRIPT_DIR/../../../.." && pwd -P)"
fi

AAF_REPO="${AAF_REPO:-$DEFAULT_AAF_REPO}"
BUMP_PART="patch"
BUMP_EXPLICIT=0
DRY_RUN=0
WATCH_CI=1
FORCE_RESTART=0
RESUME_RUNNERS=0
DRAIN_TIMEOUT_SECS=300

usage() {
  cat <<'EOF'
Usage: release_and_restart_board.sh [patch|minor|major] [OPTIONS]

Release AutoAgentFactory to GitHub, atomically build/sign/install `aaf` &
`aaf-hook` globally, restart the entire AAF board stack (drain workers,
Cockpit UI LaunchAgent, Watchdog LaunchAgent + reconcile pass, global skills),
and wait until the GitHub Release (4 tarballs + SHA256SUMS + minisig) is live.

Arguments:
  patch | minor | major       SemVer part to bump (default: patch)

Options:
  --dry-run                   Preview version, commits, active workers & steps without mutating anything
  --no-watch-ci               Do not wait for GitHub Actions release.yml to publish the Release page
  --watch-ci                  Wait for GitHub Actions release.yml and verify GitHub Release assets (default)
  --drain-timeout <secs>      Max seconds to wait for active `aaf run` workers to drain (default: 300)
  --force-restart             Do not wait for active workers; force Cockpit UI restart immediately
  --resume-runners            Re-launch standalone drained repos via `aaf run --detach` after install
  --repo <path>               Override AutoAgentFactory checkout path
  -h, --help                  Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    patch|minor|major)
      if [[ "$BUMP_EXPLICIT" -eq 1 ]]; then
        echo "error: SemVer bump part specified more than once ('$BUMP_PART' and '$1')" >&2
        exit 2
      fi
      BUMP_PART="$1"
      BUMP_EXPLICIT=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --watch-ci)
      WATCH_CI=1
      shift
      ;;
    --no-watch-ci)
      WATCH_CI=0
      shift
      ;;
    --force-restart)
      FORCE_RESTART=1
      shift
      ;;
    --resume-runners)
      RESUME_RUNNERS=1
      shift
      ;;
    --drain-timeout)
      DRAIN_TIMEOUT_SECS="${2:?missing seconds for --drain-timeout}"
      if [[ ! "$DRAIN_TIMEOUT_SECS" =~ ^[0-9]+$ ]]; then
        echo "error: --drain-timeout must be a non-negative integer (got '$DRAIN_TIMEOUT_SECS')" >&2
        exit 2
      fi
      shift 2
      ;;
    --repo)
      AAF_REPO="${2:?missing path for --repo}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

canonicalize_path() {
  local p="$1"
  if [[ -d "$p" ]]; then
    (cd "$p" >/dev/null 2>&1 && pwd -P)
  else
    printf '%s\n' "${p%/}"
  fi
}

BLACKLIST_REPO="$(canonicalize_path "/Volumes/Data/Toan/agent-workbench")"

is_blacklisted() {
  local target
  target="$(canonicalize_path "$1")"
  [[ "$target" == "$BLACKLIST_REPO" || "$target" == "$BLACKLIST_REPO/"* || "$target" == *"/agent-workbench"* ]]
}

if is_blacklisted "$AAF_REPO"; then
  echo "error: refusing to touch blacklisted repo: $AAF_REPO" >&2
  exit 2
fi

if [[ ! -f "$AAF_REPO/Cargo.toml" ]]; then
  echo "error: AutoAgentFactory repo not found at $AAF_REPO" >&2
  exit 1
fi

UPDATE_SCRIPT="$AAF_REPO/.agent/skills/aaf-update/scripts/update_aaf.sh"
if [[ ! -f "$UPDATE_SCRIPT" ]]; then
  echo "error: missing update script at $UPDATE_SCRIPT" >&2
  exit 1
fi

if [[ -n "${AAF_RUN_ID:-}" ]]; then
  echo "error: refusing to run aaf-release inside an agent worker (AAF_RUN_ID is set)" >&2
  exit 2
fi

read_semver_plan() {
  python3 - "$AAF_REPO/Cargo.toml" "$BUMP_PART" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
part = sys.argv[2]
m = re.search(r'\[workspace\.package\][\s\S]*?^version\s*=\s*"(\d+)\.(\d+)\.(\d+)"', text, re.M)
if not m:
    sys.exit("error: could not parse [workspace.package] version in Cargo.toml")
maj, min_, pat = int(m.group(1)), int(m.group(2)), int(m.group(3))
cur = f"{maj}.{min_}.{pat}"
if part == "major":
    nxt = f"{maj + 1}.0.0"
elif part == "minor":
    nxt = f"{maj}.{min_ + 1}.0"
else:
    nxt = f"{maj}.{min_}.{pat + 1}"
print(f"{cur} {nxt}")
PY
}

read -r CUR_SEMVER NEXT_SEMVER < <(read_semver_plan)
NEXT_TAG="v${NEXT_SEMVER}"
CUR_BRANCH="$(git -C "$AAF_REPO" branch --show-current)"
CUR_HEAD="$(git -C "$AAF_REPO" rev-parse --short HEAD)"
LAST_TAG="$(git -C "$AAF_REPO" describe --tags --abbrev=0 2>/dev/null || echo "")"

discover_active_run_repos() {
  python3 - "$BLACKLIST_REPO" <<'PY'
import os, pathlib, subprocess, sys
blacklist = sys.argv[1]
uid = str(os.getuid())
res = subprocess.run(
    ["pgrep", "-u", uid, "-f", r"(^|/)aaf([[:space:]]+[^[:space:]]+)*[[:space:]]+run([[:space:]]|$)"],
    text=True,
    capture_output=True,
)
pids = [p.strip() for p in res.stdout.splitlines() if p.strip().isdigit()]
repos = []
seen = set()
for pid in pids:
    if pid == str(os.getpid()):
        continue
    lsof = subprocess.run(
        ["lsof", "-a", "-p", pid, "-d", "cwd", "-Fn"],
        text=True,
        capture_output=True,
    )
    for line in lsof.stdout.splitlines():
        if line.startswith("n/"):
            cwd = line[1:].strip()
            try:
                real = str(pathlib.Path(cwd).resolve())
            except OSError:
                real = cwd
            if real == blacklist or real.startswith(blacklist + "/") or "/agent-workbench" in real:
                continue
            if real not in seen and os.path.isdir(real):
                seen.add(real)
                repos.append(real)
for r in repos:
    print(r)
PY
}

ACTIVE_REPOS=()
while IFS= read -r repo_line; do
  [[ -n "$repo_line" ]] && ACTIVE_REPOS+=("$repo_line")
done < <(discover_active_run_repos)

DATA_DIR="${AAF_DATA_DIR:-$HOME/.local/share/autofactory}"
SUPERVISOR_FILE="$DATA_DIR/ui-supervisor.json"
SUPERVISOR_SUMMARY="(none)"
if [[ -f "$SUPERVISOR_FILE" ]]; then
  SUPERVISOR_SUMMARY="$(cat "$SUPERVISOR_FILE")"
fi

echo "==> AAF Release & Full Board Restart Plan"
echo "    repo       : $AAF_REPO ($CUR_BRANCH @ $CUR_HEAD)"
echo "    version    : v${CUR_SEMVER} -> ${NEXT_TAG} (--bump ${BUMP_PART})"
echo "    last tag   : ${LAST_TAG:-none}"
echo "    active runs: ${#ACTIVE_REPOS[@]} repo(s) ${ACTIVE_REPOS[*]:-(none)}"
echo "    supervisor : $SUPERVISOR_SUMMARY"
echo "    mode       : dry_run=${DRY_RUN}, force_restart=${FORCE_RESTART}, drain_timeout=${DRAIN_TIMEOUT_SECS}s, watch_ci=${WATCH_CI}, resume_runners=${RESUME_RUNNERS}"

if [[ "$CUR_BRANCH" != "main" ]]; then
  echo "error: release requires $AAF_REPO to be on branch 'main' (currently '${CUR_BRANCH:-detached}')" >&2
  exit 2
fi

if ! git -C "$AAF_REPO" diff --quiet || ! git -C "$AAF_REPO" diff --cached --quiet; then
  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "    [WARN] tracked files have uncommitted changes (must commit/stash before real release):"
    git -C "$AAF_REPO" status --short
  else
    echo "error: tracked files in $AAF_REPO have uncommitted changes; commit or stash before release" >&2
    git -C "$AAF_REPO" status --short >&2
    exit 2
  fi
fi

if git -C "$AAF_REPO" rev-parse -q --verify "refs/tags/${NEXT_TAG}" >/dev/null; then
  echo "error: git tag ${NEXT_TAG} already exists locally" >&2
  exit 2
fi

if [[ -n "$LAST_TAG" ]]; then
  COMMIT_COUNT="$(git -C "$AAF_REPO" rev-list --count "${LAST_TAG}..HEAD")"
  echo "==> Commits since ${LAST_TAG} (${COMMIT_COUNT} total, latest 12):"
  git -C "$AAF_REPO" log --oneline -n 12 "${LAST_TAG}..HEAD" | sed 's/^/    /'
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "==> [DRY-RUN] Planned steps:"
  echo "    1. Drain active aaf run workers via 'aaf run --stop' (timeout ${DRAIN_TIMEOUT_SECS}s)."
  echo "    2. Run update_aaf.sh --release ${BUMP_PART} --force-restart-ui (SIGHUP=SIG_DFL):"
  echo "       - 5 Workspace Gates: fmt, repo_rules, module_layers, clippy -D warnings, AAF_REQUIRE_REAL=1 cargo test --workspace"
  echo "       - bump Cargo.toml + Cargo.lock -> ${NEXT_SEMVER}, commit, tag ${NEXT_TAG}, push origin main ${NEXT_TAG}"
  echo "       - build/sign macOS TCC/smoke-test aaf-hook/atomic install ~/.cargo/bin/{aaf,aaf-hook}"
  echo "       - restart com.autoagentfactory.ui & com.autoagentfactory.watchdog, sync global skills"
  echo "    3. Verify Cockpit /api/health, run 'aaf watchdog --once', check 'aaf status --all'."
  if [[ "$WATCH_CI" -eq 1 ]]; then
    echo "    4. Wait for GitHub Actions release.yml ('gh run watch') and verify published GitHub Release ${NEXT_TAG} + signed assets ('gh release view')."
  fi
  echo "==> [DRY-RUN] Complete (no files, git refs, or services were modified)."
  exit 0
fi

# Phase 1: Gracefully drain active `aaf run` workers across all boards.
DRAINED_REPOS=()
if [[ ${#ACTIVE_REPOS[@]} -gt 0 ]]; then
  echo "==> Phase 1: Requesting graceful drain (aaf run --stop) on ${#ACTIVE_REPOS[@]} active repo(s)..."
  for repo in "${ACTIVE_REPOS[@]}"; do
    if is_blacklisted "$repo"; then
      continue
    fi
    echo "    stopping: $repo"
    (cd "$repo" && aaf run --stop) || echo "    [WARN] aaf run --stop returned non-zero for $repo" >&2
    DRAINED_REPOS+=("$repo")
  done
  if [[ "$FORCE_RESTART" -eq 0 && "$DRAIN_TIMEOUT_SECS" -gt 0 ]]; then
    deadline=$(( $(date +%s) + DRAIN_TIMEOUT_SECS ))
    while true; do
      rem="$(discover_active_run_repos | wc -l | tr -d ' ')"
      if [[ "$rem" -eq 0 ]]; then
        echo "    all active workers drained cleanly."
        break
      fi
      now="$(date +%s)"
      if [[ "$now" -ge "$deadline" ]]; then
        echo "    [WARN] ${rem} worker(s) still running after ${DRAIN_TIMEOUT_SECS}s; proceeding with restart." >&2
        break
      fi
      sleep 2
    done
  fi
else
  echo "==> Phase 1: No active aaf run workers detected across boards."
fi

# Phase 2: Release to GitHub + atomic build/sign/smoke-test/install + restart services.
# Wrap with SIGHUP=SIG_DFL so `cli_signal_alone` inside `aaf gate --release` never hangs.
echo "==> Phase 2: Running GitHub release (${NEXT_TAG}) + atomic global install + board service restart..."
python3 -c 'import signal,os,sys; signal.signal(signal.SIGHUP, signal.SIG_DFL); os.execvp(sys.argv[1], sys.argv[1:])' \
  bash "$UPDATE_SCRIPT" --release "$BUMP_PART" --force-restart-ui

AAF_BIN="$(command -v aaf || echo "$HOME/.cargo/bin/aaf")"

# Phase 3: Full board restart verification & reconciliation.
echo "==> Phase 3: Verifying full AAF board stack on $("$AAF_BIN" --version)..."

if [[ "$(uname -s)" == "Darwin" ]]; then
  ui_plist="$HOME/Library/LaunchAgents/com.autoagentfactory.ui.plist"
  if [[ -f "$ui_plist" ]]; then
    if ! curl -fsS --max-time 2 "http://127.0.0.1:4317/api/health" >/dev/null 2>&1; then
      echo "    Cockpit UI not yet responding; kickstarting com.autoagentfactory.ui..."
      /bin/launchctl kickstart -k "gui/$(id -u)/com.autoagentfactory.ui" || true
      for _ in 1 2 3 4 5 6 7 8 9 10; do
        curl -fsS --max-time 1 "http://127.0.0.1:4317/api/health" >/dev/null 2>&1 && break
        sleep 0.5
      done
    fi
  fi
fi

UI_HEALTH="$(curl -fsS --max-time 2 "http://127.0.0.1:4317/api/health" 2>/dev/null || echo '{"ok":false}')"
echo "    Cockpit UI /api/health : $UI_HEALTH (http://127.0.0.1:4317/health)"

echo "==> Running post-restart Watchdog reconciliation pass (aaf watchdog --once)..."
"$AAF_BIN" watchdog --once || echo "    [WARN] aaf watchdog --once exited non-zero" >&2
"$AAF_BIN" watchdog --status || true

if [[ "$RESUME_RUNNERS" -eq 1 && ${#DRAINED_REPOS[@]} -gt 0 ]]; then
  echo "==> Resuming ${#DRAINED_REPOS[@]} drained repo runner(s) on new binary (--resume-runners)..."
  for repo in "${DRAINED_REPOS[@]}"; do
    if is_blacklisted "$repo"; then
      continue
    fi
    echo "    starting: $repo (aaf run --detach)"
    (cd "$repo" && python3 -c 'import signal,os,sys; signal.signal(signal.SIGHUP, signal.SIG_DFL); os.execvp(sys.argv[1], sys.argv[1:])' \
      "$AAF_BIN" run --detach) || echo "    [WARN] failed to resume $repo" >&2
  done
fi

RELEASE_VERIFIED=0
if command -v gh >/dev/null 2>&1; then
  echo "==> Phase 4: Verifying GitHub Actions release.yml & GitHub Release ${NEXT_TAG}..."
  RUN_ID=""
  for _ in 1 2 3 4 5 6; do
    RUN_ID="$(gh run list --repo ToanMobile/AutoAgentFactory --workflow release.yml --branch "${NEXT_TAG}" --limit 1 --json databaseId --jq '.[0].databaseId // empty' 2>/dev/null || true)"
    [[ -n "$RUN_ID" ]] && break
    sleep 3
  done
  gh run list --repo ToanMobile/AutoAgentFactory --workflow release.yml --limit 2 || true
  if [[ "$WATCH_CI" -eq 1 ]]; then
    if [[ -z "$RUN_ID" ]]; then
      echo "error: could not find GitHub Actions release.yml run for tag ${NEXT_TAG}" >&2
      exit 1
    fi
    echo "==> Watching release.yml run ${RUN_ID} until GitHub Release ${NEXT_TAG} is published (~6-10 min)..."
    gh run watch "$RUN_ID" --repo ToanMobile/AutoAgentFactory --exit-status
    echo "==> Verifying published GitHub Release ${NEXT_TAG} and assets..."
    gh release view "${NEXT_TAG}" --repo ToanMobile/AutoAgentFactory --json tagName,url,isDraft,assets \
      --jq '"    url     : \(.url)\n    draft   : \(.isDraft)\n    assets  : \(.assets | length) (\(.assets | map(.name) | join(", ")))"'
    ASSET_COUNT="$(gh release view "${NEXT_TAG}" --repo ToanMobile/AutoAgentFactory --json assets --jq '.assets | length')"
    if [[ "${ASSET_COUNT:-0}" -lt 6 ]]; then
      echo "error: GitHub Release ${NEXT_TAG} has only ${ASSET_COUNT:-0} assets (expected 4 tarballs + SHA256SUMS.txt + SHA256SUMS.txt.minisig)" >&2
      exit 1
    fi
    RELEASE_VERIFIED=1
  else
    echo "    [INFO] Skipped waiting for release.yml (--no-watch-ci). Tag ${NEXT_TAG} is pushed; the Release page will appear once run ${RUN_ID:-pending} finishes (~6-10 min)."
  fi
else
  echo "    [WARN] gh CLI not found; cannot watch release.yml or verify GitHub Release page." >&2
fi

echo "==> Global AAF board status (aaf status --all):"
"$AAF_BIN" status --all || true

echo "==> RELEASE & FULL BOARD RESTART COMPLETE"
echo "    version : $("$AAF_BIN" --version)"
echo "    tag     : ${NEXT_TAG}"
if [[ "$RELEASE_VERIFIED" -eq 1 ]]; then
  echo "    release : https://github.com/ToanMobile/AutoAgentFactory/releases/tag/${NEXT_TAG} (PUBLISHED & VERIFIED)"
else
  echo "    release : https://github.com/ToanMobile/AutoAgentFactory/releases/tag/${NEXT_TAG} (publishing in CI)"
fi
echo "    cockpit : http://127.0.0.1:4317/health"
