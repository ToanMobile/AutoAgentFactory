---
name: aaf_heath
description: Giám sát 4 trụ cột AAF mỗi 1 giờ (Lỗi/Rò rỉ, Chất lượng, Tốc độ/Slot, Token), tự chẩn đoán và sửa lỗi trong worktree cô lập rồi tiếp tục theo dõi.
---

# AAF Board Health, Quality, Speed & Token Monitor (`/aaf_heath`)

> [!NOTE]
> Giám sát & tự phục hồi 24/7 không tốn token (khởi động lại UI khi rảnh, dọn slot/run mồ côi, cắt worker lặp/treo sau 2 tick không tiến triển, checkpoint WAL, quét panic và gửi thông báo) đã được đảm nhiệm bởi **`aaf watchdog --install-service --interval 1800`** (30 phút/lần, hoặc `--interval 3600` cho 1 giờ/lần).
> Hãy giữ **`/aaf_heath once`** cho các lần kiểm tra chuyên sâu 4 trụ cột theo yêu cầu hoặc khi watchdog báo có lỗi lặp lại cần phân tích nguyên nhân gốc & sửa mã nguồn AAF.

Skill giám sát toàn diện **4 trụ cột** của AutoAgentFactory (`aaf`) định kỳ mỗi **1 giờ** (hoặc chạy 1 lần theo yêu cầu), kèm vòng lặp **tự phát hiện lỗi → tự sửa → tự build cài lại → tiếp tục theo dõi**:
1. **Lỗi & Rò rỉ hệ thống** (factory bug, deadlock, RAM/FD trend, orphan worker, WAL/disk/worktree bloat).
2. **Chất lượng đầu ra** (Factory Score & 5 pillars, First-Pass Gate, `mechanical_score` & `llm_average` của Cross-Audit, cảnh báo `vacuous test`, vòng lặp rework/churn).
3. **Tốc độ & Thông lượng** (thời gian `coding`/`audit`/`gate` p50/p90, throughput `done_1h`/`done_24h`, hàng đợi `throttle/queue/*.wait`, phát hiện worker đứng im không xuất stream và deadlock `drain.lock` ↔ dead orphan slot).
4. **Hiệu quả Token & Chi phí** (tổng token, `in:out`, `wasted%`, `audit%`, `avg_coding`/`avg_audit`, `tokens/done task`, top 3 task ngốn token nhất, `unmeasured_token_leak`, `duplicate_post_gate_audit`, `root_budget`, cooldown tài khoản).

> [!CAUTION]
> - Tuyệt đối **KHÔNG** đụng vào `/Volumes/Data/Toan/agent-workbench` (repo đã blacklisted).
> - Tuyệt đối **KHÔNG** sửa trực tiếp trên checkout `main` của `/Volumes/Data/Toan/AutoAgentFactory` trong cron tự động — mọi bản vá tự động phải thực hiện trên **worktree cô lập** (`/Volumes/Data/Toan/aaf-wt/heath-<ts>`, nhánh `fix/heath-<ts>` từ `origin/main`).
> - Tuyệt đối **KHÔNG** tự ý `git commit`, `git push`, `gh pr create`, hoặc chạy lệnh Tier-A (`aaf board unblock`, `aaf board unfreeze`, `aaf approve`).
> - Tuyệt đối **KHÔNG** dùng `sleep` trong shell để vòng lặp chờ — trên Antigravity chỉ dùng tool `schedule`; trên host khác (Claude Code / Codex không có `schedule`/`manage_task`) chỉ chạy chế độ `once`.
> - Tuyệt đối **KHÔNG** dùng `Monitor` tool để poll chờ `aaf slot` (`aaf slot` tự block đồng bộ đến khi được cấp slot), và **KHÔNG** tự ý bật `ui-supervisor` nếu `ui-supervisor.json` đang đặt `"enabled": false`.

---

## 1. Xác định chế độ chạy

| Ý định người dùng | Hành động |
|---|---|
| Mặc định (`/aaf_heath`, "bật monitor 1h") | Chạy kiểm tra ngay lập tức 1 lần → kiểm tra `manage_task(Action="list")` để tránh trùng → tạo cron `0 * * * *` (1 giờ/lần, `IsDaemon: true`). |
| Kiểm tra nhanh 1 lần (`/aaf_heath once`, "check 1 lần") | Chỉ chạy script kiểm tra và báo cáo đủ 4 trụ cột, **không** tạo cron. |
| Tắt lịch monitor (`/aaf_heath stop`, "tắt monitor") | Gọi `manage_task(Action="list")` tìm task cron có `[AAF Board Auto-Monitor Tick]` → gọi `manage_task(Action="kill", TaskId=...)`. |

---

## 2. Chạy snapshot 4 trụ cột trong 1 lệnh duy nhất

```bash
bash ~/.gemini/config/skills/aaf_heath/scripts/aaf_health_check.sh
```

*(Đường dẫn trực tiếp trong repo: `bash /Volumes/Data/Toan/AutoAgentFactory/.agent/skills/aaf_heath/scripts/aaf_health_check.sh`.)*

Script **đồng bộ trực tiếp với `/api/report?since=24` của `http://127.0.0.1:4317/health`** (tên cũ `/studio` vẫn hoạt động song song; `score`, `ops_diagnostics`, `token_diagnostics`, `runtime_health` — **Single Source of Truth**, không tính trùng trong bash; tự đọc token từ `~/.local/share/autofactory/ui-service.token`, không in lộ token) **và** bổ sung các check tầng OS (`metrics.jsonl` 5-tick RSS/FD trend, macOS `memory_pressure`/swap, orphan worker process) vào chuỗi mẫu vòng tròn atomic tại `~/.cache/aaf-health/metrics.jsonl` (tối đa 288 mẫu = 12 ngày @ 1 giờ):

### A. Trụ cột Chất lượng (Quality — từ Studio `score` + `ops_diagnostics.quality`)
- **Factory Score & Grade** (`score/100`, 5 pillars: `first_pass_gate`, `autonomy_discipline`, `audit_integrity`, `block_health`, `flow_efficiency`, và top bottlenecks).
- **First-Pass Gate, Cross-Audit & Quality Taxonomy:** `studio_ops:quality:low_first_pass_gate` (`< 70%` WARN, `< 40%` ANOMALY khi `>= 3` task), `studio_ops:quality:high_cross_audit_fail_rate` (`> 45%` WARN khi `>= 3` audit), và `quality_recurring_pattern` (trích từ `gate_failure_taxonomy` khi lỗi `gate:*` hoặc `cross_audit:*` lặp `>= 3x/24h`).
- **Tồn đọng hàng đợi (`Flow Efficiency`):** `queue_backlog_bloat` (`ready + backlog >= 50`), `needs_human_backlog` (`needs_human >= 5`), kèm phân bổ theo repo (`by_repo` 24h + Live Queue Snapshot).
- **Điểm cơ học & Oracle:** `mech_avg`, `audit_effective_avg`, `llm_avg`, phát hiện ngay **`studio_ops:quality:clear_gate_with_mechanical_score_zero`** (gate `CLEAR` nhưng `mechanical_score == 0`), `studio_ops:quality:vacuous_test_warnings` (`>= 3` trong 24h), và **`studio_ops:quality:high_rework_churn`** (task `running`/`gating` có `unblock_cycles >= 4`).

### B. Trụ cột Tốc độ & Thông lượng (Speed, Slots & Stalls — từ Health `ops_diagnostics.speed`)
- **Độ trễ & Thông lượng:** `done_1h`, `done_24h`, `coding_dur` (p50/p90 — đã loại `plan`/`split`), `audit_dur` (p50), `gate_dur` (p50/p90), `gate_avg` (`studio_ops:speed:slow_gate_avg` `> 3m` WARN, `> 7m` ANOMALY), `lead_time` (p50).
- **Hàng đợi Heavy Slot & Deadlock:** Health probe trực tiếp `$AAF_DATA_DIR/throttle/` (gồm cả host `heavy.*.lock` và Seatbelt `guest/heavy.*.rec`):
  - `studio_ops:speed:dead_orphan_heavy_slots` (lock hoặc guest `.rec` chứa PGID đã chết).
  - `studio_ops:speed:heavy_slot_drain_deadlock` (`drain.lock` giữ khi `active_slots == 0 && waiters > 0 && oldest_wait >= 30s`).
  - `studio_ops:speed:heavy_slot_queue_slow` / `heavy_slot_queue_stalled` (`oldest_wait >= 3m` WARN / `>= 5m` ANOMALY).
- **Task bị kẹt, Đói tài khoản & Vòng lặp (`studio_ops:speed:*`):**
  - `account_pool_exhausted`: toàn bộ tài khoản đang leased/cooling hoặc supervisor báo `waiting for an account` khi còn task `ready`/`gating` (HIGH nếu toàn bộ tài khoản cạn sạch).
  - `stuck_gating_tasks`: task kẹt trong `gating` `>= 20p` (WARN) / `>= 45p` (HIGH), kèm nguyên nhân cụ thể (`all_accounts_leased`, `all_accounts_cooling`, `waiting_for_account`, `heavy_slot_waiting`, `audit_or_worker_running`, `idle_post_gate_no_run`).
  - `gating_spin_loop`: task lặp `>= 3` sự kiện `gate_result` trong 30p mà không thoát khỏi `gating` (HIGH).
  - `worker_command_loop`: worker lặp cùng 1 tool/target `>= 5` lần liên tiếp trong stream tail 16 KiB (HIGH).
  - `stalled_worker`: `streams/<run_id>.jsonl` im lặng `>= 5p` (WARN) / `>= 10p` (HIGH), kèm `last_tool: last_target` và `waiting_on_slot`.
  - `long_running_worker`: worker chạy liên tục `>= 25p` (WARN) / `>= 40p` (HIGH).
  - `dag_upstream_bottleneck`: 1 blocker đang chặn `>= 2` task `ready` phía sau (WARN).
  - `stale_review_tasks`: task nằm ở `review` `>= 4h` chưa được duyệt/merge (WARN).

### C. Trụ cột Hiệu quả Token & Chi phí (Token Efficiency — từ Health `token_diagnostics` + `ops_diagnostics.efficiency`)
- Đồng bộ 100% từ `/health` (`/api/report?since=24`): `total_tokens`, tỷ lệ `in:out`, `wasted%`, `audit%`, `avg_coding_tokens`, `avg_audit_tokens`, `burn_rate` (`5m`/`1h`/`24h`), `unmeas_long`, `zero_tok`, `dup_audits`, và **top 3 task đốt nhiều token nhất**.
- Cảnh báo hiệu quả: `studio_ops:efficiency:high_tokens_per_done` (`> 450K tok/done`, mẫu số chỉ tính task `done` có run thật), `studio_ops:efficiency:high_burn_zero_done` (`> 800K tok` mà `0 done`), `token_spike_since_prev_tick` (`> +900K` / `<= 75p`), `token_burn_spike_1h` (theo `burn_rate.spike_limit_1h` hoặc mặc định `> 350K` / `1h`), `accounts_in_cooldown`.

### D. Trụ cột Sức khoẻ Hệ thống, OS & Đồng bộ (Memory / FD / WAL / Disk / Daemons)
- `health_sync_failed`: UI `/api/health` sống nhưng `/api/report?since=24` timeout/lỗi HTTP (ANOMALY ngay lập tức + tự kích hoạt fallback SQLite/FS cho `stuck_gating`, `stalled_worker`, `long_running_worker`, `queue/*.wait`).
- `ui_memory_leak_trend` / `ui_fd_leak_trend` (tăng 5 tick liên tiếp `>= +20 MB` / `>= +32 FDs` trên cùng PID), `ui_memory_high`, `ui_fds_high`, `ui_log_panic_or_fatal` (panic/fatal trong 65p cuối của `aaf-ui.log`).
- `low_disk_space` (`< 15 GiB` hoặc `>= 88%` WARN; `< 5 GiB` hoặc `>= 95%` ANOMALY), `orphan_gradle_daemons` / `gradle_daemons_high` (tổng số & RSS của `GradleDaemon`/`KotlinCompileDaemon`).
- `orphan_running_runs_no_aaf_run` (DB có run `running` nhưng `active_aaf_run_procs == 0` — phát hiện crash `aaf run` tức thì 0 giây), `supervisor_repo_backoff` (repo bị backoff trong `/api/status`), `orphan_worker_process`, `system_memory_pressure` (`free < 15%`), `high_swap_usage` (`> 6 GB`), `sqlite_wal_bloat` (`> 64 MB`).
- `cockpit_ui_unreachable`, `factory_frozen`, `factory_blocked_tasks` (chỉ báo lỗi factory thật, bỏ qua `needs_human`/`dependency`).

---

## 3. Đăng ký cron 1 giờ/lần (chế độ mặc định trên Antigravity)

> **Lưu ý đa host:** `schedule` và `manage_task` là tool riêng của **Antigravity**. Khi chạy skill này trên **Claude Code** hoặc **Codex**, chỉ chạy bước 2 (chế độ `once`) rồi báo cáo — không tự dựng vòng lặp `sleep`.

Trước khi tạo cron trên Antigravity, gọi `manage_task(Action="list")`. Nếu đã có cron `[AAF Board Auto-Monitor Tick]` đang chạy với chu kỳ cũ (ví dụ `*/30 * * * *`), hủy task cũ rồi tạo lại theo chu kỳ `0 * * * *`; nếu đã đúng lịch `1 giờ/lần` thì **không** tạo trùng (chỉ báo lại TaskId đang chạy).

Nếu chưa có, gọi tool `schedule`:
- `CronExpression`: `"0 * * * *"`
- `IsDaemon`: `true`
- `ExactTiming`: `false`
- `Prompt`:

```text
[AAF Board Auto-Monitor Tick] Kiểm tra toàn diện 4 trụ cột (Lỗi/Rò rỉ + Chất lượng + Tốc độ/Slot + Hiệu quả Token) mỗi 1 giờ của board AAF trên GeelyEx2, OfficeReader và các repo đang auto-run, tự động sửa lỗi AAF xác nhận được trong worktree cô lập rồi tiếp tục theo dõi liên tục:
1. Chạy `bash ~/.gemini/config/skills/aaf_heath/scripts/aaf_health_check.sh` để thu thập snapshot đầy đủ: `aaf status --all`, Factory Score/pillars, First-Pass Gate, Cross-Audit & mechanical_score, vacuous tests, tốc độ coding/audit/gate & throughput, hàng đợi heavy slot & deadlock, worker treo stream, hiệu quả token, và xu hướng RAM/FD/WAL/worktree.
2. CHỈ tự động sửa code AAF khi xác nhận có **factory bug thật** thuộc danh sách cho phép (`speed:heavy_slot_drain_deadlock`, `speed:dead_orphan_heavy_slots`, `speed:gating_spin_loop`, `quality:clear_gate_with_mechanical_score_zero`, `quality:high_rework_churn` do lỗi AAF, `ui_memory_leak_trend`, `ui_fd_leak_trend`, `ui_log_panic_or_fatal`, `sqlite_wal_bloat`, `sqlite_probe_failed`, `unmeasured_token_leak`, `duplicate_post_gate_audit`, `orphan_running_runs_no_aaf_run`, `cockpit_ui_unreachable`) — **KHÔNG** sửa code vì `accounts_in_cooldown`, `low_disk_space`, `needs_human`, `stale_review`, hay `paused`:
   - Chủ động drill-down sự kiện/log tìm root cause thật sự.
   - Tạo **worktree cô lập từ `origin/main`** (TUYỆT ĐỐI không sửa thẳng checkout `main` tại `/Volumes/Data/Toan/AutoAgentFactory`):
     `WT="/Volumes/Data/Toan/aaf-wt/heath-$(date +%Y%m%d-%H%M%S)" && git -C /Volumes/Data/Toan/AutoAgentFactory worktree add "$WT" -b "fix/$(basename "$WT")" origin/main`
   - Sửa triệt để root cause + viết test hồi quy trong `$WT`, rồi chạy test qua `aaf slot` + reset `SIGHUP`:
     `cd "$WT" && aaf slot --label "heath-verify" -- python3 -c 'import os, signal; signal.signal(signal.SIGHUP, signal.SIG_DFL); os.execvp("cargo", ["cargo", "test", "--workspace"])'` (hoặc gói liên quan + `AAF_REQUIRE_REAL=1`, `cargo test -p aaf-cli --test repo_rules`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`).
   - Rebuild & cài đặt nguyên tử từ worktree đã qua kiểm thử (KHÔNG truyền `--force-restart-ui` khi còn `aaf run` đang sống):
     `AAF_REPO="$WT" bash /Volumes/Data/Toan/AutoAgentFactory/.agent/skills/aaf-update/scripts/update_aaf.sh --local`
   - Chạy lại `aaf_health_check.sh` để kiểm chứng. Nếu `update_aaf.sh` báo `UI binary stale until restart`, ghi rõ bản fix phía UI đang chờ restart sau khi worker xong (không báo giả là đã verify).
   - KHÔNG tự chạy Tier-A (`aaf board unblock` / `unfreeze`); thay vào đó in rõ câu lệnh `aaf board unblock <id>` để người dùng xác nhận nếu có task cần mở khóa.
   - Báo cáo ngắn gọn đường dẫn worktree `$WT`, nhánh `fix/...`, lỗi gốc + bản fix + kết quả test, và **giữ nguyên lịch cron 1 giờ/lần để tiếp tục theo dõi** (không tự `git commit`/`git push`).
3. **Vòng tối ưu Chất lượng & Flow (`Bước 2B`)** — khi xuất hiện `studio_ops:quality:low_first_pass_gate`, `studio_ops:quality:high_cross_audit_fail_rate`, `quality_recurring_pattern`, `queue_backlog_bloat` hoặc `needs_human_backlog`:
   - Đọc khối `Quality Taxonomy & Recurring Lessons (24h)` (hoặc chạy `aaf report --all --since 168 --lessons` nếu 24h có `< 5` mẫu), `Repo Activity Rollup`, `Live Queue Snapshot`, và `aaf board trace <id>` của tối đa 2 task lỗi đại diện để phân loại đúng **3 làn xử lý**:
     - **Làn 1 — Lỗi giả / lệch hệ thống phía AAF** (ví dụ `missing_proof` do lỗi harness capture AAF, parser/prompt cross-audit gây rework oan, `clear_gate_with_mechanical_score_zero`): mở worktree `$WT` sửa theo bước 2 ở trên.
     - **Làn 2 — Lỗi lặp thực tế của repo đích (`>= 3x`, không phải lỗi AAF):** kiểm tra `aaf memory list` trong repo đích; nếu chưa có rule tương ứng và `AAF_RUN_ID` chưa đặt, tự ghi nhận pitfall phòng ngừa có phạm vi rõ ràng (tuyệt đối **không** dùng scope `**`, không sửa code repo đích, không nới gate/audit) bằng lệnh:
       `cd "<repo_root>" && aaf memory add --category pitfall --scope "<explicit-glob>" --key "<pattern-key>" --content "<rule ngắn gọn có thể kiểm tra trước khi kết thúc>"`.
     - **Làn 3 — Tồn kho & `needs_human` (`queue_backlog_bloat` / `needs_human_backlog`):** liệt kê rõ từng repo đang tồn nhiều task `ready`/`backlog`/`needs_human` kèm gợi ý lệnh dọn/xử lý (`aaf board list`, `aaf board cancel`, `aaf board unblock`) trong khối cảnh báo cuối báo cáo.
4. Nếu không có factory bug (hoặc chỉ dừng hợp lệ vì `needs_human`, `aaf approve`, máy thật ADB, PR đã mở, tài khoản cooldown): báo cáo gọn đủ 4 nhóm chỉ số (Board/Chất lượng, Tốc độ/Slot, Token/Hiệu quả, RAM/FD/WAL) + nêu rõ nếu có task mới sang `review`/`done`, kết quả vòng tối ưu chất lượng (nếu có chạy Bước 2B), nút thắt tốc độ, hoặc cảnh báo `WARN:` cần tối ưu, rồi tiếp tục theo dõi ở tick sau.
5. **Quy tắc trình bày cảnh báo bắt buộc:** Mọi vấn đề, rủi ro hoặc bất thường phát hiện được (bug/race scheduler, acc mất login/quarantine, dung lượng đĩa tụt/thấp, root budget sát trần, task kẹt `gating`/`running`, tồn đọng `queue_backlog_bloat`/`needs_human_backlog`, v.v.) **BẮT BUỘC** phải luôn chủ động báo rõ nguyên nhân + hướng xử lý trong khối riêng với icon đỏ nguy hiểm **`🚨 VẤN ĐỀ PHÁT HIỆN`** đặt ở **DÒNG CUỐI CÙNG** của báo cáo.
6. Không tự tắt lịch monitor sau khi fix lỗi; luôn tiếp tục theo dõi định kỳ mỗi 1 giờ cho đến khi người dùng yêu cầu dừng (`/aaf_heath stop`).
```

---

## 4. Playbook điều tra nhanh theo từng cảnh báo

| Cảnh báo | Nơi điều tra trong `/Volumes/Data/Toan/AutoAgentFactory` |
|---|---|
| `speed:heavy_slot_drain_deadlock` / `dead_orphan_heavy_slots` | `crates/aaf-engine/src/throttle/` (`slots.rs`, `slots/orphan_reap.rs`, `admit.rs`, `drain.rs`), `throttle/guest/*.rec` |
| `speed:account_pool_exhausted` / `stuck_gating_tasks` / `gating_spin_loop` | `crates/aaf-cli/src/cmd/run/stage_wiring.rs` (`with_audit_reserve`), `crates/aaf-engine/src/factory/scheduler/dispatch.rs`, `aaf accounts list` |
| `speed:worker_command_loop` / `stalled_worker` / `long_running_worker` | `streams/<run_id>.jsonl`, `crates/aaf-engine/src/executors/claude.rs`, `crates/aaf-cli/src/cmd/ui/studio_ops/probes.rs` |
| `speed:slow_gate_avg` / `heavy_slot_queue_slow` / `dag_upstream_bottleneck` | `scripts/aaf_scoped_test.sh` của repo đích, `crates/aaf-engine/src/throttle/` (`pools.rs`, `queue.rs`), `aaf board list` |
| `health_sync_failed` / `ui_log_panic_or_fatal` | `crates/aaf-cli/src/cmd/ui/studio.rs`, `report_cache.rs` (singleflight), `~/Library/Logs/aaf-ui.log` |
| `low_disk_space` / `orphan_gradle_daemons` | `aaf gc --all`, `./gradlew --stop`, `df -h`, `~/.cache/autofactory/worktrees` |
| `quality:clear_gate_with_mechanical_score_zero` | `crates/aaf-engine/src/factory/post_audit/helpers.rs`, `crates/aaf-engine/src/proof/capture.rs`, `crates/aaf-engine/src/cross_audit/scoring.rs` |
| `quality:low_first_pass_gate` / `high_cross_audit_fail_rate` / `quality_recurring_pattern` / `high_rework_churn` | `aaf report --all --lessons`, `gate_failure_taxonomy`, `aaf board trace <id>`, `aaf memory list/add`, `crates/aaf-engine/src/factory/prompt.rs`, `cross_audit/prompt.rs` |
| `queue_backlog_bloat` / `needs_human_backlog` | `Live Queue Snapshot`, `by_repo`, `aaf board list --all`, `aaf board cancel`, `crates/aaf-engine/src/telemetry/score.rs` |
| `ui_memory_leak_trend` / `runtime:ui_memory_high` / `ui_fd_leak_trend` | `crates/aaf-engine/src/web_ui/` (`sse.rs`, `server.rs`), `crates/aaf-cli/src/cmd/ui/report_cache.rs` |
| `studio:unmeasured_token_leak` / `studio:zero_token_failures` | `crates/aaf-engine/src/executors/claude.rs`, `codex.rs`, `stream_json` parser khi bị `killed`/`timed_out` |
| `studio:duplicate_post_gate_audit` / `studio:high_audit_overhead` | `crates/aaf-engine/src/factory/post_audit.rs`, `post_audit/helpers.rs`, `executors/claude_flags.rs` |
| `token:high_tokens_per_done` / `studio:high_wasted_tokens` / `token_burn_spike_1h` | `crates/aaf-engine/src/factory/unblock.rs`, `scripts/aaf_scoped_test.sh` của repo đích |
| `runtime:sqlite_wal_bloat` / `sqlite_wal_bloat` | `crates/aaf-engine/src/db/mod.rs` (`journal_size_limit`), long-lived read transactions |
| `runtime:orphan_worktrees` / `runtime:streams_disk_bloat` | `aaf gc --all`, `crates/aaf-engine/src/gc.rs`, `crates/aaf-engine/src/git/worktree.rs` |

### Quy chuẩn sửa code bắt buộc
- File `.rs` dưới `crates/` phải `<= 800` dòng prod / `<= 1200` dòng test (`<= 1200` tổng nếu có inline test); zero `unsafe`, zero `tokio`, zero `unwrap`/`expect` trong non-test code.
- Nếu cần review kiến trúc/diff bằng Claude CLI, luôn dùng bản Opus mới nhất (`--model opus`) trên tài khoản `CLAUDE_CONFIG_DIR="$HOME/.claude-max"` (tuyệt đối không dùng `finos_lua`):
  `CLAUDE_CONFIG_DIR="$HOME/.claude-max" claude -p --model opus --no-session-persistence --strict-mcp-config`
- Bắt buộc chạy test bọc qua `aaf slot` + reset `SIGHUP`, pass test liên quan + `cargo test -p aaf-cli --test repo_rules` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo fmt --all --check` trong worktree cô lập, rồi cài đặt từ worktree đó bằng `AAF_REPO="$WT" bash .../update_aaf.sh --local`. Không tự `git commit`/`git push` khi user chưa yêu cầu.
