---
name: mobile-proof-qa
description: Capture real Android/iOS device UI screenshots strictly via mobile-mcp and verify HMAC-signed proof artifacts in aaf.
triggers: proof, screenshot, mobile, android, ios, device, emulator, adb, mobile-mcp
paths: app/**, android/**, ios/**, lib/**, src/**
profiles: android, ios, flutter, react-native, expo, unity
---

# Mobile Proof QA (`mobile-mcp` + `aaf proof`)

## 1. Standardize on `mobile-mcp` (`@mobilenext/mobile-mcp`)

- Configure `MOBILEMCP_DISABLE_TELEMETRY=1` in `.mcp.json` for `mobile-mcp` so tool calls and free-text prompts are never sent externally.
- Check `.adb-denylist` in the repo root before any capture; list **both** AVD names (e.g. `PhoneConnect`) and device serials/UDIDs (`emulator-5556`) because `mobile-mcp` often passes AVD names as device identifiers. Never target a denylisted device.
- Save verification PNGs strictly via `mobile_save_screenshot` (`saveTo`: `<repo>/reports/proof.png`). Other capture tools are rejected by default `[proof].allowed_tools`.

## 2. Headless / `AAF_RUN_ID` Mode vs. Operator Session

- **Headless / `AAF_RUN_ID` mode (Inside `aaf run`)**: never stop to ask questions or wait for confirmation. Keep `GRADLE_USER_HOME` and `ANDROID_USER_HOME` as pinned by the sandbox, and wrap heavy Gradle/Xcode builds synchronously via `aaf slot -- <cmd>` (never poll with `Monitor` waiting for `aaf slot`). If `mobile-mcp` is available in your session, capture the verified screenshot file (e.g. `reports/proof.png`) and record the exact device id and path in your summary; if no device or `mobile-mcp` tool is available inside the sandbox, finish code and automated tests cleanly without blocking and note the proof capture requirement for host verification. Do **not** invoke blocked host/operator commands (`aaf gate`, `aaf approve`, `aaf proof record`, `aaf merge`, `aaf board add|ready|rework|adopt|unblock|unfreeze|approve-plan|undo|steer|split|dep|import-issues|sync-github|cancel`, `aaf skills sync`, `aaf memory add|prune`, `aaf gc`, `aaf handover --out/--open`, `aaf run`, `aaf init`, `aaf plan`, `aaf sop run|init|approve|send-back`, `aaf cockpit|telegram|ui|update|upgrade`) — `receipt.key` is outside the sandbox and the host/factory handles proof signing and gating automatically.
- **Operator / interactive session**: sign and verify the captured PNG against the current `tree_fp` before gating or opening a PR:
  ```sh
  aaf proof record --image reports/proof.png --tool mobile-mcp:mobile_save_screenshot --device <device_id> --task-id <task_id>
  aaf proof verify
  ```
  When `[proof].required = true`, `aaf gate` enforces a valid HMAC-signed proof matching `tree_fp` (PNG magic/`IHDR`/`IDAT`/`IEND`, `min_bytes`, `min_width`/`min_height`, denylist, `allowed_tools = ["mobile-mcp:mobile_save_screenshot"]`) and invalidates receipt reuse if the tree or screenshot changes.

## 3. PR Embedding

- PR bodies generated via `pr_body_with_proof` include verified tool, device, resolution, SHA-256, and `tree_fp`. Never embed blank, stale, or unverified screenshots.
