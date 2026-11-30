---
name: mobile-proof-qa
description: Verify real Android/iOS UI via host proof flows (adb + agy) or mobile-mcp and record HMAC-signed proof artifacts in aaf.
triggers: proof, screenshot, mobile, android, ios, device, emulator, adb, agy, mobile-mcp
paths: app/**, android/**, ios/**, lib/**, src/**
profiles: android, ios, flutter, react-native, expo, unity
---

# Mobile Proof QA (`[[proof.flows]]` + `adb` + `agy` + `aaf proof`)

## 1. Standardize on Host `[[proof.flows]]` (`adb` + `agy`, Android) / `mobile-mcp` (iOS Fallback)

- **Android (Recommended):** Run deterministic `adb` + `uiautomator` + headless `agy` (`--mode plan --model gemini-3.8-flash-medium`) visual checks inside host-side `[[proof.flows]]` (`scripts/.../aaf_proof_emulator.sh`) outside the sandbox — zero external API keys or extra Python runtimes required.
- **iOS / optional MCP fallback:** If configuring `mobile-mcp` (`@mobilenext/mobile-mcp`) in `.mcp.json`, set `MOBILEMCP_DISABLE_TELEMETRY=1` and save PNGs via `mobile_save_screenshot`.
- Check `.adb-denylist` in the repo root before any capture; list **both** AVD names (e.g. `PhoneConnect`) and device serials/UDIDs (`emulator-5556`). Never target a denylisted device.
- Save verification PNGs via `[[proof.flows]]` (`host:proof_flows`) or `mobile-mcp:mobile_save_screenshot` (`saveTo`: `<repo>/reports/proof.png`). Arbitrary capture tools remain rejected by default `[proof].allowed_tools`.

## 2. Headless / `AAF_RUN_ID` Mode vs. Operator Session

- **Headless / `AAF_RUN_ID` mode (Inside `aaf run`)**: never stop to ask questions or wait for confirmation. Keep `GRADLE_USER_HOME` and `ANDROID_USER_HOME` as pinned by the sandbox, and wrap heavy Gradle/Xcode builds synchronously via `aaf slot -- <cmd>` (never poll with `Monitor` waiting for `aaf slot`). Ensure your changes build and pass automated tests cleanly; `aaf gate` runs host `[[proof.flows]]` (`adb` + `agy`) and signs the proof outside the sandbox before clearing. Do **not** invoke blocked host/operator commands (`aaf gate`, `aaf approve`, `aaf proof record`, `aaf merge`, `aaf board add|ready|rework|adopt|unblock|unfreeze|approve-plan|undo|steer|split|dep|import-issues|sync-github|cancel`, `aaf skills sync`, `aaf memory add|prune`, `aaf gc`, `aaf handover --out/--open`, `aaf run`, `aaf init`, `aaf plan`, `aaf sop run|init|approve|send-back`, `aaf cockpit|telegram|ui|update|upgrade`) — `receipt.key` is outside the sandbox and the host/factory handles proof signing and gating automatically.
- **Operator / interactive session**: sign and verify the captured PNG against the current `tree_fp` before gating or opening a PR:
  ```sh
  aaf proof record --image reports/proof.png --tool mobile-mcp:mobile_save_screenshot --device <device_id> --task-id <task_id>
  aaf proof verify
  ```
  When `[proof].required = true`, `aaf gate` enforces a valid HMAC-signed proof matching `tree_fp` (PNG magic/`IHDR`/`IDAT`/`IEND`, `min_bytes`, `min_width`/`min_height`, denylist, `allowed_tools`) and invalidates receipt reuse if the tree or screenshot changes.

## 3. PR Embedding

- PR bodies generated via `pr_body_with_proof` include verified tool, device, resolution, SHA-256, and `tree_fp`. Never embed blank, stale, or unverified screenshots.
