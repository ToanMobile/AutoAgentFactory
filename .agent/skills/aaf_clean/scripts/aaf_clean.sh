#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

DRY_RUN=0
INCLUDE_CACHES=0
TARGET_REPO=""
MIN_AGE_MINS=120

canonicalize_dir() {
  local p="$1"
  if [[ -d "$p" ]]; then
    (cd "$p" >/dev/null 2>&1 && pwd -P)
  else
    printf '%s\n' "${p%/}"
  fi
}

BLACKLIST_REPO=$(canonicalize_dir "/Volumes/Data/Toan/agent-workbench")
AAF_WT_DIR="/Volumes/Data/Toan/aaf-wt"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --include-caches)
      INCLUDE_CACHES=1
      shift
      ;;
    --repo)
      if [[ -z "${2:-}" ]]; then
        echo "Error: --repo requires a path argument" >&2
        exit 1
      fi
      if [[ ! -d "$2" ]]; then
        echo "Error: --repo path does not exist: $2" >&2
        exit 1
      fi
      TARGET_REPO=$(canonicalize_dir "$2")
      shift 2
      ;;
    --min-age-mins)
      if [[ -z "${2:-}" || ! "${2:-}" =~ ^[0-9]+$ ]]; then
        echo "Error: --min-age-mins requires a non-negative integer" >&2
        exit 1
      fi
      MIN_AGE_MINS="$2"
      shift 2
      ;;
    -h|--help)
      cat <<'EOF'
Usage: aaf_clean.sh [OPTIONS]
  --dry-run            Preview changes without modifying disk or git metadata
  --repo <PATH>        Clean only a specific git repository (skips global aaf-wt & system caches)
  --include-caches     Also clean Gradle build-cache/daemon, Xcode DerivedData, npm/uv caches (when idle)
  --min-age-mins <N>   Minimum idle age (minutes) before removing worktrees or aaf-wt/* (default: 120)
EOF
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

log() { printf '[aaf_clean] %s\n' "$*"; }

is_blacklisted() {
  local p
  p=$(canonicalize_dir "$1")
  [[ "$p" == "$BLACKLIST_REPO" || "$p" == "$BLACKLIST_REPO/"* ]]
}

# Escape POSIX ERE metacharacters in a literal path
escape_ere() {
  printf '%s' "$1" | sed -e 's/[.[\*^$()+?{}|\\]/\\&/g'
}

# Fast, boundary-safe fail-closed check whether any active build/agent process holds files inside a directory
dir_in_use() {
  local dir
  dir=$(canonicalize_dir "$1")
  local base dir_re base_re rc=0
  base=$(basename "$dir")
  dir_re=$(escape_ere "$dir")
  base_re=$(escape_ere "$base")

  # Match full path or path-bounded basename in process args (fail-closed if pgrep errors with rc >= 2)
  pgrep -f "${dir_re}(/| |$)|/${base_re}(/| |$)" >/dev/null 2>&1 || rc=$?
  if [[ "$rc" -eq 0 || "$rc" -ge 2 ]]; then
    return 0
  fi

  # Also catch processes pointing CARGO_TARGET_DIR at this directory via environment
  if ps eww -ax -o args= 2>/dev/null | grep -Fq "CARGO_TARGET_DIR=${dir}"; then
    return 0
  fi

  # Check open file descriptors / cwd across common dev/agent/shell processes with exact path boundary
  local lsof_out=""
  lsof_out=$(lsof -c cargo -c rustc -c rust-analyzer -c sccache -c build-script-build -c aaf -c java -c gradle -c claude -c codex -c node -c npm -c python3 -c xcodebuild -c swift -c git -c bash -c zsh -Fn 2>/dev/null || true)
  if [[ -n "$lsof_out" ]] && printf '%s\n' "$lsof_out" | grep -Eq "^n${dir_re}(/|$)"; then
    return 0
  fi
  return 1
}

# Fail-closed check: returns 0 if any file inside dir was modified within MIN_AGE_MINS or if find errors
dir_recently_modified() {
  local dir="$1"
  if [[ "$MIN_AGE_MINS" -eq 0 ]]; then
    return 1
  fi
  local hit=""
  hit=$(find "$dir" -mmin -"$MIN_AGE_MINS" -print -quit 2>/dev/null || echo "FIND_ERR")
  if [[ -n "$hit" ]]; then
    return 0
  fi
  return 1
}

resolve_base_branch() {
  local repo="$1"
  for candidate in main master develop; do
    if git -C "$repo" show-ref --verify --quiet "refs/heads/$candidate"; then
      echo "$candidate"
      return 0
    fi
  done
  # Fallback to origin/HEAD target if local branch exists
  local origin_head=""
  origin_head=$(git -C "$repo" symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null || true)
  if [[ -n "$origin_head" ]]; then
    local short_name="${origin_head#origin/}"
    if git -C "$repo" show-ref --verify --quiet "refs/heads/$short_name"; then
      echo "$short_name"
      return 0
    fi
  fi
  return 1
}

# Fail-closed check: returns 0 ONLY if worktree is clean, unlocked, idle, and all commits are merged into base_branch
worktree_safe_to_remove() {
  local repo="$1"
  local wt
  wt=$(canonicalize_dir "$2")
  local base_branch="$3"

  # 1. Check if worktree is locked via porcelain output (fail-closed if git command fails)
  local wt_list=""
  if ! wt_list=$(git -C "$repo" worktree list --porcelain 2>/dev/null); then
    log "  SKIP (git worktree list failed): $wt"
    return 1
  fi
  if printf '%s\n' "$wt_list" | awk -v target="$wt" '
    BEGIN { found=0; is_locked=0 }
    $0 == "worktree " target { found=1; next }
    /^worktree / { found=0 }
    found && /^locked/ { is_locked=1; exit 0 }
    END { exit (is_locked ? 0 : 1) }
  '; then
    log "  SKIP (locked): $wt"
    return 1
  fi

  # 2. Check if any running process is using this worktree
  if dir_in_use "$wt"; then
    log "  SKIP (in use by process): $wt"
    return 1
  fi

  # 3. Check if recently modified
  if dir_recently_modified "$wt"; then
    log "  SKIP (recently active < ${MIN_AGE_MINS}m): $wt"
    return 1
  fi

  # 4. Check dirty status (fail-closed if git status fails)
  local status_out=""
  if ! status_out=$(git -C "$wt" status --porcelain 2>/dev/null); then
    log "  SKIP (git status failed): $wt"
    return 1
  fi
  if [[ -n "$status_out" ]]; then
    return 1
  fi

  # 5. Check unmerged commits (fail-closed: must be ancestor, OR no merge commits and 0 cherry '+' commits)
  local head_sha=""
  if ! head_sha=$(git -C "$wt" rev-parse --verify HEAD 2>/dev/null); then
    log "  SKIP (cannot resolve HEAD): $wt"
    return 1
  fi
  if git -C "$repo" merge-base --is-ancestor "$head_sha" "$base_branch" 2>/dev/null; then
    return 0
  fi

  # git cherry ignores merge commits; refuse cherry fallback if any merge commit exists in base..HEAD
  local merge_hits=""
  if ! merge_hits=$(git -C "$repo" rev-list --merges -n 1 "${base_branch}..${head_sha}" 2>/dev/null); then
    return 1
  fi
  if [[ -n "$merge_hits" ]]; then
    return 1
  fi

  local cherry_out=""
  if ! cherry_out=$(git -C "$repo" cherry "$base_branch" "$head_sha" 2>/dev/null); then
    return 1
  fi
  if printf '%s\n' "$cherry_out" | grep -q '^+'; then
    return 1
  fi
  return 0
}

get_disk_free() {
  local target_vol="/Volumes/Data"
  [[ -d "$target_vol" ]] || target_vol="/System/Volumes/Data"
  [[ -d "$target_vol" ]] || target_vol="/"
  df -h "$target_vol" 2>/dev/null | awk 'NR==2 {print $4}' || echo "unknown"
}

if [[ -n "$TARGET_REPO" ]] && is_blacklisted "$TARGET_REPO"; then
  log "ERROR: Refusing to run on blacklisted repository: $TARGET_REPO"
  exit 1
fi

free_before=$(get_disk_free)
log "Disk free before: $free_before (dry_run=$DRY_RUN)"

# Discover non-blacklisted repo roots from --repo, filesystem roots, and read-only aaf.db
collect_gc_repos() {
  if [[ -n "$TARGET_REPO" ]]; then
    echo "$TARGET_REPO"
    return
  fi
  {
    find /Volumes/Data/Toan /Volumes/Data/GalaxyHolding /Volumes/Data/Projects -maxdepth 3 -name ".git" -type d 2>/dev/null | while IFS= read -r gd; do
      canonicalize_dir "$(dirname "$gd")"
    done
    local db_path="${AAF_DATA_DIR:-$HOME/.local/share/autofactory}/aaf.db"
    if [[ -f "$db_path" ]] && command -v sqlite3 >/dev/null 2>&1; then
      sqlite3 -readonly "$db_path" "SELECT DISTINCT repo_root FROM tasks WHERE repo_root IS NOT NULL AND trim(repo_root) != '';" 2>/dev/null | while IFS= read -r r; do
        [[ -d "$r" ]] && canonicalize_dir "$r"
      done
    fi
  } | sort -u
}

# 1. Run built-in aaf gc per non-blacklisted repo (never unguarded `aaf gc --all` which has no denylist)
gc_failures=0
if command -v aaf >/dev/null 2>&1; then
  log "Step 1: Running aaf gc per non-blacklisted repo..."
  while IFS= read -r gc_repo; do
    [[ -n "$gc_repo" && -d "$gc_repo" ]] || continue
    if is_blacklisted "$gc_repo"; then
      log "  SKIP blacklisted repo in Step 1: $gc_repo"
      continue
    fi
    if [[ "$DRY_RUN" -eq 1 ]]; then
      if ! aaf gc --repo "$gc_repo" --merged-branches --dry-run; then
        log "  WARN: aaf gc --dry-run failed on $gc_repo"
        gc_failures=$((gc_failures + 1))
      fi
    else
      if ! aaf gc --repo "$gc_repo" --merged-branches; then
        log "  WARN: aaf gc failed on $gc_repo"
        gc_failures=$((gc_failures + 1))
      fi
    fi
  done < <(collect_gc_repos)
else
  log "Step 1: 'aaf' binary not found in PATH, skipping built-in gc."
fi

removed_targets=0

# 2. Clean idle aaf-wt/target-* and aaf-* directories (skipped when --repo is specified)
if [[ -z "$TARGET_REPO" && -d "$AAF_WT_DIR" ]]; then
  log "Step 2: Checking idle directories in $AAF_WT_DIR (min age: ${MIN_AGE_MINS}m)..."
  for dir in "$AAF_WT_DIR"/target-* "$AAF_WT_DIR"/aaf-*; do
    [[ -d "$dir" && ! -L "$dir" ]] || continue
    base=$(basename "$dir")

    if dir_in_use "$dir"; then
      log "  SKIP (in use by process): $base"
      continue
    fi

    if dir_recently_modified "$dir"; then
      log "  SKIP (recently active < ${MIN_AGE_MINS}m): $base"
      continue
    fi

    # For aaf-* worktree clones, enforce full git clean, unlocked, and merged check (fail-closed)
    if [[ "$base" == aaf-* ]]; then
      if [[ ! -e "$dir/.git" ]]; then
        log "  SKIP (not a git worktree): $base"
        continue
      fi
      # Resolve parent main repo using absolute git-common-dir (fail-closed if relative or empty)
      dir_canon=$(canonicalize_dir "$dir")
      common_dir=$(git -C "$dir" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
      if [[ -z "$common_dir" || "$common_dir" != /* ]]; then
        log "  SKIP (cannot resolve absolute git-common-dir): $base"
        continue
      fi
      parent_repo=$(canonicalize_dir "$(dirname "$common_dir")")
      if is_blacklisted "$parent_repo" || is_blacklisted "$dir_canon"; then
        log "  SKIP (belongs to blacklisted repo): $base"
        continue
      fi

      # Refuse to rm -rf standalone clones (may hold stashes, ignored .env, or unmerged branches)
      if [[ "$parent_repo" == "$dir_canon" ]]; then
        log "  SKIP (standalone clone, not a linked worktree): $base"
        continue
      fi

      # Check lock status in parent repo (fail-closed if git worktree list fails)
      wt_list=""
      if ! wt_list=$(git -C "$parent_repo" worktree list --porcelain 2>/dev/null); then
        log "  SKIP (git worktree list failed): $base"
        continue
      fi
      if printf '%s\n' "$wt_list" | awk -v target="$dir_canon" -v raw="$dir" '
        BEGIN { found=0; is_locked=0 }
        $0 == "worktree " target || $0 == "worktree " raw { found=1; next }
        /^worktree / { found=0 }
        found && /^locked/ { is_locked=1; exit 0 }
        END { exit (is_locked ? 0 : 1) }
      '; then
        log "  SKIP (locked): $base"
        continue
      fi

      dirty=$(git -C "$dir" status --porcelain 2>/dev/null || echo "ERR")
      if [[ "$dirty" == "ERR" || -n "$dirty" ]]; then
        log "  SKIP (dirty or unreadable git status): $base"
        continue
      fi

      base_ref=""
      for cand in origin/main main origin/master master origin/develop develop; do
        if git -C "$dir" rev-parse --verify "$cand" >/dev/null 2>&1; then
          base_ref="$cand"
          break
        fi
      done
      if [[ -z "$base_ref" ]] || ! git -C "$dir" merge-base --is-ancestor HEAD "$base_ref" 2>/dev/null; then
        log "  SKIP (unmerged commits or unknown base): $base"
        continue
      fi

      if [[ "$DRY_RUN" -eq 1 ]]; then
        log "  [DRY-RUN] Would remove idle worktree: $dir"
      else
        if git -C "$parent_repo" worktree remove "$dir" 2>/dev/null; then
          git -C "$parent_repo" worktree prune 2>/dev/null || true
          log "  REMOVED $dir"
        else
          log "  SKIP (git worktree remove refused — never falls back to rm -rf): $dir"
          continue
        fi
      fi
      removed_targets=$((removed_targets + 1))
      continue
    fi

    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "  [DRY-RUN] Would remove idle target: $dir"
    else
      size=$(du -sh "$dir" 2>/dev/null | cut -f1 || echo "?")
      rm -rf "$dir"
      log "  REMOVED $dir ($size)"
    fi
    removed_targets=$((removed_targets + 1))
  done
fi

# 3. Discover repositories to clean (.claude/worktrees + merged local branches)
collect_repos() {
  if [[ -n "$TARGET_REPO" ]]; then
    echo "$TARGET_REPO"
    return
  fi

  while IFS= read -r gitdir; do
    dirname "$gitdir"
  done < <(find /Volumes/Data/Toan /Volumes/Data/GalaxyHolding /Volumes/Data/Projects -maxdepth 3 -name ".git" -type d 2>/dev/null | sort -u)
}

removed_wt=0
removed_branches=0

log "Step 3 & 4: Scanning repositories for clean merged worktrees & merged branches..."
while IFS= read -r repo; do
  [[ -n "$repo" && -d "$repo" ]] || continue
  repo=$(canonicalize_dir "$repo")

  if is_blacklisted "$repo"; then
    log "  SKIP blacklisted repo: $repo"
    continue
  fi

  base_branch=$(resolve_base_branch "$repo" || true)

  if [[ "$DRY_RUN" -eq 0 ]]; then
    git -C "$repo" worktree prune 2>/dev/null || true
  fi

  # 3a. Clean .claude/worktrees (only if base_branch resolved; fail-closed)
  if [[ -n "$base_branch" && -d "$repo/.claude/worktrees" ]]; then
    for wt in "$repo"/.claude/worktrees/*; do
      [[ -d "$wt" && ! -L "$wt" ]] || continue
      if worktree_safe_to_remove "$repo" "$wt" "$base_branch"; then
        if [[ "$DRY_RUN" -eq 1 ]]; then
          log "  [DRY-RUN] Would remove clean+merged worktree: $wt"
        else
          git -C "$repo" worktree remove "$wt" 2>/dev/null || {
            log "  SKIP (git worktree remove failed): $wt"
            continue
          }
          log "  REMOVED worktree: $wt"
        fi
        removed_wt=$((removed_wt + 1))
      fi
    done
    if [[ "$DRY_RUN" -eq 0 ]]; then
      git -C "$repo" worktree prune 2>/dev/null || true
    fi
  fi

  # 4. Delete local branches already merged into base_branch (skipping protected, aaf/*, audit/*, and newly created branches)
  [[ -n "$base_branch" ]] || continue
  checked_out_branches=$(git -C "$repo" worktree list --porcelain 2>/dev/null | sed -n 's|^branch refs/heads/||p' || true)
  now_epoch=$(date +%s)
  min_age_secs=$((MIN_AGE_MINS * 60))

  while IFS= read -r branch; do
    [[ -n "$branch" ]] || continue
    case "$branch" in
      main|master|develop|HEAD|release/*|aaf/*|audit/*)
        continue
        ;;
    esac

    if printf '%s\n' "$checked_out_branches" | grep -Fxq -- "$branch"; then
      continue
    fi

    # Skip recently updated/created branches (including 0-commit branches just created off base)
    if [[ "$min_age_secs" -gt 0 ]]; then
      tip_ts=$(git -C "$repo" log -1 --format='%ct' "refs/heads/$branch" 2>/dev/null || echo "$now_epoch")
      ref_mtime=$(stat -f '%m' "$repo/.git/refs/heads/$branch" 2>/dev/null || echo "0")
      newest_ts="$tip_ts"
      if [[ "$ref_mtime" -gt "$newest_ts" ]]; then
        newest_ts="$ref_mtime"
      fi
      if [[ $((now_epoch - newest_ts)) -lt "$min_age_secs" ]]; then
        continue
      fi
    fi

    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "  [DRY-RUN] Would delete merged branch in $(basename "$repo"): $branch (merged into $base_branch)"
    else
      if git -C "$repo" branch -d -- "$branch" >/dev/null 2>&1; then
        log "  DELETED merged branch in $(basename "$repo"): $branch"
      else
        log "  SKIP (git branch -d refused): $branch"
        continue
      fi
    fi
    removed_branches=$((removed_branches + 1))
  done < <(git -C "$repo" for-each-ref --format='%(refname:short)' --merged="$base_branch" refs/heads 2>/dev/null || true)

done < <(collect_repos)

# 5. Optional system/build caches (skipped when --repo is specified; only when tools are idle)
if [[ -z "$TARGET_REPO" && "$INCLUDE_CACHES" -eq 1 ]]; then
  log "Step 5: Cleaning safe system, build & /private/tmp caches..."
  gradle_home="${GRADLE_USER_HOME:-$HOME/.gradle}"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "  [DRY-RUN] Would clean Gradle ($gradle_home) build-cache-1/daemon, Xcode DerivedData, npm/uv caches (when respective tools are idle)"
  else
    if ! pgrep -if "gradle" >/dev/null 2>&1; then
      rm -rf "$gradle_home/daemon"/* "$gradle_home/caches/build-cache-1" "$gradle_home/caches/journal-1" 2>/dev/null || true
    else
      log "  SKIP Gradle cache cleanup (gradle process active)"
    fi
    if ! pgrep -f "xcodebuild|Xcode\.app" >/dev/null 2>&1; then
      rm -rf ~/Library/Developer/Xcode/DerivedData/* 2>/dev/null || true
    else
      log "  SKIP Xcode DerivedData cleanup (Xcode/xcodebuild active)"
    fi
    if ! pgrep -f "(^|/)(npm|uv)( |$)" >/dev/null 2>&1; then
      rm -rf ~/.npm/_cacache ~/.npm/_logs ~/.cache/uv 2>/dev/null || true
    else
      log "  SKIP npm/uv cache cleanup (npm/uv process active)"
    fi
  fi

  # 5b. Clean idle user-owned temp directories in /private/tmp (older than 180m, no active process)
  tmp_min_age=180
  removed_tmp=0
  uid_num=$(id -u)
  claude_tmp_dir="claude-${uid_num}"
  for d in /private/tmp/*; do
    [[ -d "$d" && ! -L "$d" && -O "$d" ]] || continue
    tbase=$(basename "$d")
    case "$tbase" in
      com.apple.*|powerlog*|android-*|ccd-*|claude|"$claude_tmp_dir"|tmux-*|ssh-*|launch-*)
        continue
        ;;
    esac
    if dir_in_use "$d"; then
      continue
    fi
    thit=""
    thit=$(find "$d" -mmin -"$tmp_min_age" -print -quit 2>/dev/null || echo "FIND_ERR")
    [[ -z "$thit" ]] || continue

    if [[ "$DRY_RUN" -eq 1 ]]; then
      log "  [DRY-RUN] Would remove idle /private/tmp/$tbase (> ${tmp_min_age}m)"
    else
      rm -rf "$d" 2>/dev/null || true
    fi
    removed_tmp=$((removed_tmp + 1))
  done

  if [[ -d "/private/tmp/$claude_tmp_dir" && ! -L "/private/tmp/$claude_tmp_dir" && -O "/private/tmp/$claude_tmp_dir" ]]; then
    for sub in "/private/tmp/$claude_tmp_dir"/*/*; do
      [[ -d "$sub" && ! -L "$sub" && -O "$sub" ]] || continue
      if dir_in_use "$sub"; then
        continue
      fi
      shit=""
      shit=$(find "$sub" -mmin -"$tmp_min_age" -print -quit 2>/dev/null || echo "FIND_ERR")
      [[ -z "$shit" ]] || continue
      if [[ "$DRY_RUN" -eq 1 ]]; then
        log "  [DRY-RUN] Would remove idle $sub (> ${tmp_min_age}m)"
      else
        rm -rf "$sub" 2>/dev/null || true
      fi
      removed_tmp=$((removed_tmp + 1))
    done
  fi
  log "  /private/tmp idle entries matched: $removed_tmp"
fi

free_after=$(get_disk_free)
log "Summary: aaf_wt_matched=$removed_targets, worktrees_matched=$removed_wt, merged_branches_matched=$removed_branches, gc_failures=$gc_failures"
log "Disk free after: $free_after (was: $free_before)"
