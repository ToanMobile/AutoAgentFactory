---
name: ui-ux-pro-max
description: Cross-platform Mobile, Web, and Unity UI/UX standards: accessibility, hit targets, semantic tokens, motion, and anti-slop baseline.
triggers: ui, ux, design, accessibility, a11y, contrast, token, layout, theme, motion
paths: app/**, src/**, lib/**, ios/**, android/**, web/**, Assets/**
profiles: android, ios, flutter, react-native, expo, web, unity
---

# UI/UX Pro Max — Cross-Platform Design Intelligence

Owns **shared UI/UX standards and token foundations** across **Mobile**, **Web**, and **Unity UI** (uGUI / UI Toolkit). Pair with `taste-mobile-app` for native mobile screen architecture, `impeccable` for iterative craft/polish passes, and `qa-visual` for post-render geometric verification.

## Core Standards (Single Source of Truth)

1. **Accessibility (Critical)**: Text contrast `>= 4.5:1` (`>= 3:1` large text), semantic labels/alt text, logical focus order, visible focus rings, and support for `200%` text scaling.
2. **Interaction Ergonomics (Critical)**: Interactive hit targets `>= 48dp` (Android) / `>= 44pt` (iOS) / `>= 44px` (Web) with `>= 8px` gaps; expensive actions (submit, pay, sign, approve) disable immediately on first tap with loading feedback and `>= 1000ms` debounce.
3. **Token & Anti-Slop Floor (High)**: Honor existing `DESIGN.md` / `PRODUCT.md`. Use semantic tokens (`surface`, `onSurface`, `primary`, `danger`) with subtle `3–5%` tinted neutrals and spacing rhythm `4/8/12/16/24/32` — ban bare `#808080`, cliché purple-blue gradients, card-in-card nesting, icon-tile boxes above every heading, and raw emoji as UI chrome.
4. **Layout Performance & Motion (High)**: Reserve media/skeleton bounds to prevent `CLS >= 0.1`; animate `transform`/`opacity` only and respect OS reduced-motion preferences. On Unity UI, use sprite atlases, 9-slice bevels, pressed scale feedback (`0.95`), and disable `raycastTarget` on decorative elements.
5. **Forms, Navigation & Data (Medium)**: Keep visible form labels (never placeholder-only), inline validation preserving input, predictable back-stack navigation (`<= 5` bottom-nav items), and never encode chart/status meaning by color alone.

## Headless / `AAF_RUN_ID` Mode

When `AAF_RUN_ID` is set, never stop to ask questions or wait for confirmation, and never invoke blocked host commands (`aaf gate`, `aaf approve`, `aaf proof record`, `aaf merge`, `aaf board add|ready|rework|adopt|unblock|unfreeze|approve-plan|undo|steer|split|dep|import-issues|sync-github|cancel`, `aaf skills sync`, `aaf memory add|prune`, `aaf gc`, `aaf handover --out/--open`, `aaf run`, `aaf init`, `aaf plan`, `aaf sop run|init|approve|send-back`, `aaf cockpit|telegram|ui|update|upgrade`). Apply the accessibility, target-size, and token standards autonomously from `DESIGN.md`/`PRODUCT.md`, verify with the project's tests, and finish cleanly on the task branch.
