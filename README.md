<div align="center">

# 🏭 AutoAgentFactory

**100% Autonomous Agent Work — let AI coding agents plan, code, verify, self-heal, and ship PRs 24/7 without freezing your machine.**

[![CI](https://github.com/ToanMobile/AutoAgentFactory/actions/workflows/ci.yml/badge.svg)](https://github.com/ToanMobile/AutoAgentFactory/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/tag/ToanMobile/AutoAgentFactory?label=release)](https://github.com/ToanMobile/AutoAgentFactory/tags)
![Rust](https://img.shields.io/badge/rust-1.89%2B-orange)
![Platforms](https://img.shields.io/badge/macOS%20%7C%20Linux-supported-blue)
![Architecture](https://img.shields.io/badge/engine%20SCC%20cycles-0-brightgreen)
[![License](https://img.shields.io/badge/license-Apache--2.0-green)](LICENSE)

English · [Tiếng Việt](docs/README.vi.md) · [Quickstart](docs/QUICKSTART.md) · [Full guide](docs/GUIDE.md) · [Architecture](docs/ARCHITECTURE.md)

<br />

<img src="docs/images/architecture-3d.jpg" alt="AutoAgentFactory — 100% Autonomous Agent Work 3D Architecture" width="100%" />

</div>

---

`aaf` is a single Rust binary (plus a tiny tool guard, `aaf-hook`) that turns *"let an agent work on my repo"* into a **100% autonomous, 24/7 self-healing production loop**. Agents never declare themselves done: every change is built inside an isolated git worktree + sandbox, verified **outside** the sandbox by a cryptographically signed `aaf gate`, cross-audited, and automatically retried, split, or shipped as a PR — while you monitor or steer from Desktop or iPhone PWA only when you actually want to.

### ⚡ How the 100% Autonomous Loop Works

1. **Task Board & DAG (`aaf board`):** Queue tasks with dependencies, priorities, and acceptance criteria; run `aaf run --auto --auto-merge --auto-split` for hands-off 24/7 execution.
2. **Isolated Git Worktree + CoW Cache Seeding:** Every task runs in its own clean worktree (`aaf/<task-id>`) with automatic copy-on-write dependency seeding (Unity `Library`, npm `node_modules`, CocoaPods `Pods`) when `AAF_WORKTREE_DIR` is on the same APFS/reflink volume as your repo (disable with `AAF_SEED_CACHE=0`; verify with `aaf doctor`), zero cross-task pollution, and automatic post-merge cleanup (`aaf gc`).
3. **Sandboxed Multi-Agent Workers (`Claude · Codex · Gemini · Antigravity · OpenCode`):** Agents run inside OS confinement (macOS Seatbelt) guarded by `aaf-hook`, with multi-account cooldown scheduling and a machine-wide heavy-build throttle (`aaf slot`).
4. **Signed Gate + Proof + Dual Cross-Audit:** `aaf gate` runs outside the sandbox over head-locked tests/CI and writes an HMAC-signed `CLEAR` receipt using a key agents cannot read.
5. **Self-Healing Unblocker & Auto-Merge:** When a gate fails, the Unblocker automatically retries, splits oversized tasks, or escalates executors before ever bothering a human — then auto-merges or opens a clean PR and exports an acceptance handover report.

### 🔄 Detailed Single-Task Execution Workflow

Every task moves deterministically through a 6-stage pipeline (`Scheduler → Plan Debate → Implementer Sandbox → Quality Gate → Cross-Audit / Dual-Review → Landing & Handover`), backed by an 8-step HMAC-signed Quality Gate and a 4-tier self-healing Unblocker Ladder (`T2 → T5`):

<img src="docs/images/task-workflow.png" alt="AutoAgentFactory — Detailed Single-Task Execution Workflow (6-Stage Pipeline, 8-Step Quality Gate, T2-T5 Unblocker Ladder)" width="100%" />

<details>
<summary>Compact Mermaid flow reference</summary>

```mermaid
flowchart LR
    A["📋 Task Board<br/>& DAG"] --> B["🌿 Isolated<br/>Git Worktree"]
    B --> C["🤖 Sandboxed Agents<br/>+ aaf-hook"]
    C --> D{"✅ Signed Gate<br/>+ Cross-Audit"}
    D -->|HMAC CLEAR| E["🚀 Auto-Merge<br/>& PR (DONE)"]
    D -->|FAIL / BLOCKED| F["🔁 Self-Healing Unblocker<br/>Auto-Retry · Split · Rework"]
    F --> C
    D -. "Tailscale HTTPS + Telegram" .-> G["📱 Desktop & Mobile PWA<br/>Cockpit · Studio Score"]

    classDef step fill:#dbeafe,stroke:#1d4ed8,color:#0b1f44
    classDef ok fill:#bbf7d0,stroke:#166534,color:#052e16
    classDef heal fill:#fef3c7,stroke:#d97706,color:#451a03
    classDef ui fill:#e0e7ff,stroke:#4338ca,color:#1e1b4b
    class A,B,C step
    class D,E ok
    class F heal
    class G ui
```

</details>

## ✨ Why use it

| 😬 Without `aaf` | 🛡️ With `aaf` (100% Autonomous Factory) |
|---|---|
| The agent says "done" but the build is red | Work passes **only** when `aaf gate` writes a **signed `CLEAR` receipt** for that exact git tree |
| The agent "fixes" a failing test by deleting assertions | Tests, CI, and manifests are **head-locked**; edits require explicit human sign-off (`aaf approve`) |
| The agent fakes a green receipt or reads your secrets | Receipts & UI tokens live in `AAF_DATA_DIR`, **read-denied** by OS sandbox + `aaf-hook` |
| Five agents launch Gradle/Cargo at once and freeze your Mac | One **machine-wide heavy-build queue** (`aaf slot`) tracking peak RAM & CPU pressure |
| One stuck task stalls the whole queue overnight | **Self-Healing Unblocker** auto-retries, splits subtasks, rotates cooled-down accounts, and keeps shipping |
| You have to stay at your desk to inspect diffs or steer | **Tailscale HTTPS Mobile PWA + Telegram Deep-Links** let you review inline diffs & scores from iPhone |

Works out of the box with **Claude Code, Codex CLI, Gemini CLI, Antigravity, and OpenCode**.

## 🚀 Get started in 3 steps

```sh
# 1. Install aaf and aaf-hook (macOS / Linux, SHA-256 verified, falls back to a source build)
curl -fsSL https://raw.githubusercontent.com/ToanMobile/AutoAgentFactory/main/scripts/install.sh | sh

# 2. Set up your repo: detects your agents, registers hooks, writes config, runs checks
cd ~/code/my-app
aaf setup

# 3. Queue tasks and let the autonomous factory run 24/7
aaf board add --title "Empty state on orders screen" \
  --spec "Show an illustration and a 'Browse products' button when there are no orders." \
  --accept "Empty list shows the empty state"
aaf run --auto
```

> 💡 Commit the files `aaf setup` registers (it prints the exact `git add … && git commit` line):
> agents work from commits, so an uncommitted hook means no agent run.
> If your test commands are not detected, fill in `[commands]` in `.autofactory/config.toml`.

<details>
<summary>Other install options: Homebrew, from source</summary>

```sh
brew install --formula packaging/homebrew/aaf.rb      # Homebrew
cargo install --path crates/aaf-cli  --locked         # from source: aaf
cargo install --path crates/aaf-hook --locked         # from source: aaf-hook
```

Keep both `aaf` and `aaf-hook` on your `PATH`. Details: [Quickstart](docs/QUICKSTART.md).

</details>

> **Requirements:** macOS or Linux, git ≥ 2.34, and at least one agent CLI
> (for example `claude`) logged in. `gh` is optional, for pull requests.
> On Linux, `aaf run` sandboxes agents with Bubblewrap (`bwrap`) or an active hardened container; pass `--unsandboxed` only when no isolation layer is available.

## 🖥️ Desktop & 📱 Mobile PWA Dashboard

Zero external CDN dependencies, loopback-bound (`127.0.0.1`), Bearer-token authenticated (`AAF_DATA_DIR/ui-service.token`), with one-command **Tailscale Serve HTTPS + iPhone Add-to-Home-Screen PWA + Telegram `?task=<id>` Deep-Links**:

```sh
# Local desktop dashboard
aaf ui --open

# Always-on background service + Tailscale HTTPS + QR pairing for iPhone PWA
aaf ui --install-service --allow-actions --tailscale --qr
```

### Desktop — Cockpit Kanban Board

Live SSE-synced board across `Backlog → Ready → Running → Gating → Review → Blocked → Done`, with one-click **Auto-Run** toggle, live coding timer & **Stop / Live Stream** controls, bilingual **EN / VI** switcher, **Soft-Archive** cleanup for completed tasks, accounts, and SOP workflow runs.

![AutoAgentFactory Desktop Cockpit Kanban Board](docs/images/cockpit-kanban.png)

### Desktop — Fit-to-Screen 8-Stage Execution Pipeline & Structured Inline Diff Review

Inspect every task's deterministic `Spec → Plan → Implement → Gate → Proof → Audit → Review → Done` fit-to-screen stepper grid (with zero horizontal scrolling), then review structured diffs with `head_locked` badges, secret redaction, and **inline line-level review comments** (`Send as Steer` or `Request Rework`).

<table>
  <tr>
    <th width="50%">🧭 Fit-to-Screen 8-Stage Pipeline</th>
    <th width="50%">🔍 Structured Diff & Inline Line Review</th>
  </tr>
  <tr>
    <td><img src="docs/images/cockpit-pipeline.png" alt="Desktop Fit-to-Screen 8-Stage Task Pipeline" width="100%" /></td>
    <td><img src="docs/images/cockpit-diff.png" alt="Desktop Structured Diff with Inline Comment" width="100%" /></td>
  </tr>
</table>

### Desktop — AAF Studio, Token Burn Diagnostics & 5-Pillar Factory Score (Light & Dark)

Real-time **Token Burn Diagnostics** (wasted tokens, cross-audit ratio, 5m/1h/24h burn rate, duplicate `tree_fp` / 0-token leak detection, and per-run **Stream Log** inspector) alongside the deterministic **5-Pillar Factory Score (0–100, Grade A–F)** and automatic Top-3 Bottlenecks.

<table>
  <tr>
    <th width="50%">☀️ Studio — Token Diagnostics & Score (Light)</th>
    <th width="50%">🌙 Studio — Token Diagnostics & Score (Dark)</th>
  </tr>
  <tr>
    <td><img src="docs/images/studio.png" alt="AAF Studio Light Mode with Token Burn Diagnostics and KPIs" width="100%" /></td>
    <td><img src="docs/images/studio-dark.png" alt="AAF Studio Dark Mode with Token Burn Diagnostics and KPIs" width="100%" /></td>
  </tr>
</table>

### Mobile — iPhone PWA via Tailscale Serve + Telegram Deep-Links

Scan the `--qr` code from your Mac, tap **Share → Add to Home Screen** on iPhone, and check **Remember on this device**. Background tabs automatically pause SSE to save battery, and Telegram alerts (`aaf notify`) link directly to `https://<your-mac>.ts.net/?task=<id>` without ever putting tokens in chat messages.

<div align="center">
<table>
  <tr>
    <th>📱 Mobile Cockpit PWA</th>
    <th>📱 Fit-to-Screen Pipeline</th>
    <th>📱 Mobile Studio (Dark)</th>
  </tr>
  <tr>
    <td align="center"><img src="docs/images/mobile-cockpit-board.png" alt="Mobile iPhone PWA Cockpit Kanban Board" width="250" /></td>
    <td align="center"><img src="docs/images/mobile-cockpit-pipeline.png" alt="Mobile iPhone PWA Fit-to-Screen 8-Stage Task Pipeline" width="250" /></td>
    <td align="center"><img src="docs/images/mobile-studio.png" alt="Mobile iPhone PWA AAF Studio Dark Mode" width="250" /></td>
  </tr>
</table>
</div>

<sub>Screenshots use live demo data captured directly from `aaf ui --service --allow-actions` (`v0.4.0`) on Desktop (1440px @2x) and iPhone PWA (390×844 @2x).</sub>

## 🧰 Everyday commands

| I want to… | Command |
|---|---|
| Set up a repo | `aaf setup` |
| Check the machine and repo | `aaf doctor` |
| Add a task | `aaf board add --title … --spec … --accept …` |
| See the board | `aaf board list` · `aaf board show <id>` |
| Run agents 100% autonomously | `aaf run --auto` · `aaf run --auto --auto-merge --auto-split` |
| Open Desktop Cockpit & Studio | `aaf ui --open` |
| Pair iPhone PWA over Tailscale HTTPS | `aaf ui --install-service --allow-actions --tailscale --qr` |
| Check live factory status | `aaf status` · `aaf ui` |
| Run the signed gate myself | `aaf gate` |
| See metrics, Factory Score & lessons | `aaf report --since 168` · `aaf report --lessons` · `aaf status` |
| Steer or rework a task | `aaf board steer <id> "…"` · `aaf board rework <id>` |
| Hand a PR opened from chat to the factory | `aaf board adopt <N>` |
| Unblock a task | `aaf board unblock <id>` |
| Approve a head-locked change | `aaf approve --reviewer <name>` |
| Run a heavy build politely | `aaf slot -- ./gradlew test` |

Add `--json` to any command for machine-readable output
(exit `0` ok, `1` error, `2` blocked). `aaf <command> --help` explains each one.

<details>
<summary>Everything else in the box</summary>

| | Feature | Command |
|---|---|---|
| 👥 | Multi-account scheduling with rate-limit cooldowns | `aaf accounts` |
| 📸 | Signed device-screenshot proofs | `aaf proof` |
| 🔌 | Agent CLIs with fallback routing & MCP audit | `aaf executors` |
| 📝 | DevKit acceptance handover report (auto-exported to `reports/` on completion) | `aaf handover` |
| 📱 | Telegram companion & deep-linked "needs you" alerts | `aaf telegram` · `aaf notify` |
| 🧹 | Clean up old worktrees, snapshots, and merged `aaf/*` branches | `aaf gc` |
| ⬆️ | Install / update binary from release script | `scripts/install.sh` |

</details>

## ⚙️ Built-in defaults

What a repository gets when its `.autofactory/config.toml` leaves a key out. The source is [`crates/aaf-domain/defaults.toml`](crates/aaf-domain/defaults.toml), which is embedded in the binary: edit it, rebuild or run `/aaf-update`, and every repository follows. A key set in a repository still wins. `aaf doctor --fix` removes the `auto_merge = false`, `max_parallel = 1`, and `proof.required = false` lines that an older `aaf init` wrote, so those repositories pick up the new defaults too.

| # | Key | What it does | Default |
|---|---|---|---|
| 1 | `cross_audit.executor` | Who audits changes to head-locked files. `auto` = the first other provider installed (gemini, codex, claude, opencode); `""` = the agent's own executor, which needs `aaf approve` | `"auto"` |
| 2 | `run.auto_merge`, `run.max_parallel`, `run.max_turns` | Gate-clear tasks land on their own; parallel agents sized to accounts, CPUs and memory (`0` = automatic); default agent turn cap (`0` = unlimited) | `true`, `0`, `45` |
| 3 | `aaf run --auto-split` (flag) | Split root tasks into 2–4 parallel subtasks | off |
| 4 | `pipeline.plan_stage`, `pipeline.plan_debate` | Write a plan before coding; two models debate it | `true`, `true` |
| 5 | `pipeline.require_plan_approval` | A person approves the plan first | `false` |
| 6 | `cross_audit.score_gate` | Block the merge when the audit score is below the thresholds | `true` |
| 7 | `cross_audit.audit_scope` | When the post-gate audit runs: `head_lock`, `large` (≥ 3 files or > 200 LOC), `always` | `"large"` |
| 8 | `cross_audit.dual_review` | Two independent reviewers. Without `[[cross_audit.reviewers]]` they are `[run].executor` and the resolved auditor; with only one provider installed, one audit runs and `aaf run` warns | `true` |
| 9 | `cross_audit.require_different_provider` | Stop instead of auditing with the agent's own account | `false` |
| 10 | `gate.red_green_oracle` | New tests must fail before and pass after the fix: `off`, `warn`, `block` | `"warn"` |
| 11 | `proof.required` | Screenshot proof (`mobile-mcp:mobile_save_screenshot`) for mobile & game UI changes | `true` (`android`, `ios`, `flutter`, `react-native`, `expo`, `unity`); `false` (`backend`, `rust`, `web`, `auto`) |
| 12 | `github.enabled` | Sync tasks with a GitHub Project board | `false` |
| 13 | `telegram.enabled`, `allow_approve`, `allow_mutating` | Telegram bot; approving and state-changing commands from it | `true`, `false`, `false` |
| 14 | `notifications.webhook_url` | JSON webhook for events (`""` = off) | `""` |
| 15 | `safety.owner_github_allowlist` | GitHub logins whose issues may become tasks | `[]` |
| 16 | `cost_guard.daily_token_cap`, `spike_factor` | 24 h token cap and 1 h spike freeze (`0` = off) | `0`, `0` |
| 17 | `full_gate.cooldown_hours`, `max_days` | Full gate on the base branch while `aaf run --auto` is idle, at most once per cooldown; after `max_days` it runs even while busy. Red opens a P0 "Sửa main" task and holds auto-merge until green (`0` = off) | `24`, `7` |

The gate scopes Rust tests to what changed: `{affected_packages}` in `commands.lint` / `commands.test_scoped` becomes `-p <crate>` for the touched workspace members and everything that depends on them, or `--workspace` when the diff touches a manifest, `Cargo.lock`, a `build.rs` or a path outside the members. The whole suite runs on the base branch while `aaf run --auto` has nothing to do (row 17): skipped when the base is unchanged or changed only docs since the last green run, retried once to tell a flaky test (a P2 task) from a real failure (a P0 task, auto-merge held, the fix task still lands). Its commands share the heavy-command slots and run at `nice`. Release still runs `aaf gate --release`, which store uploads, tag pushes and `gh release create` require.

## 📚 Learn more

| Document | What is inside |
|---|---|
| [Quickstart](docs/QUICKSTART.md) | Install options (Homebrew, Docker, from source) and a first run |
| [Full guide](docs/GUIDE.md) | Every command, the configuration, the safety model, heavy builds, FAQ |
| [Architecture](docs/ARCHITECTURE.md) | 5 crates, 0-cycle `aaf-engine` module graph (Tarjan SCC ratchet), task lifecycle |
| [Security](SECURITY.md) | Threat model, token confinement (`S-UI-1`), and every guard rule |
| [Hướng dẫn tiếng Việt](docs/README.vi.md) | Vietnamese guide and verification status |

## 🤝 Contributing

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

These are the same checks CI runs. House rules (`<= 800` prod lines/file, `<= 1200` test lines/file, 0 `tokio`, 0 `unsafe` outside sandbox check, 0 SCC cycles in `aaf-engine`) are enforced as tests in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#6-house-rules).

## 📄 License

Apache-2.0. See [LICENSE](LICENSE).
