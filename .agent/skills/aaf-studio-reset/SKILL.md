---
name: aaf-studio-reset
description: Làm sạch thống kê/telemetry cũ của AAF Health (/health, /api/report) sau khi fix bug mà giữ nguyên task đang chạy, bằng chứng task mở và repo_memories.
---

# AAF Health Data Reset (`/aaf-studio-reset`)

Skill dùng để **làm sạch toàn bộ dữ liệu thống kê cũ trên `/health` (tên cũ `/studio`, `/api/report`)** ngay sau mỗi đợt sửa lỗi AutoAgentFactory (AAF), giúp bảng điều khiển AAF Health và `/aaf_heath` bắt đầu ghi nhận số liệu hoàn toàn sạch từ mốc hiện tại (0 wasted tokens, 0 stale alerts, 0 unmeasured-long lịch sử) **mà không làm chết các worker đang chạy**.

> [!CAUTION]
> - Tuyệt đối **KHÔNG** đụng vào `/Volumes/Data/Toan/agent-workbench` (repo đã blacklisted).
> - Script **KHÔNG** xoá `accounts`, `tasks` đang mở, `task_deps`, `repo_memories`, `repo_memory_reinforcements`, `receipt.key`, `approvals/`, `audits/`, `receipts/`, `throttle/`, `ui-service.token`, `ui-supervisor.json`, **KHÔNG** xóa sự kiện bằng chứng (`gate_result`, `cross_audit`, `unblock_step`, `merge_result`, `pr_feedback`) của task đang mở, và **KHÔNG** tự động mở khóa `frozen`/`factory_frozen` trừ khi người dùng truyền `--unfreeze` trên TTY thật (bị từ chối trong `AAF_RUN_ID`).
> - Luôn tự động tạo bản backup SQLite nóng (`sqlite3.backup`, quyền `0600` từ lúc tạo) tại `$AAF_DATA_DIR/backups/` (mặc định `~/.local/share/autofactory/backups/`, giữ tối đa 5 bản gần nhất) trước khi sửa `aaf.db`.

---

## 1. Cách dùng nhanh

### Chạy mặc định (khuyến nghị sau mỗi lần fix bug AAF)
```bash
bash ~/.gemini/config/skills/aaf-studio-reset/scripts/reset_studio.sh
```
*(Đường dẫn trực tiếp trong repo: `bash /Volumes/Data/Toan/AutoAgentFactory/.agent/skills/aaf-studio-reset/scripts/reset_studio.sh`.)*

### Các tuỳ chọn hữu ích

| Cờ | Tác dụng |
|---|---|
| `--dry-run` | Chỉ thống kê số dòng/file sẽ bị xoá/archive, **không** thay đổi DB hay ổ đĩa. |
| `--keep-closed` | Giữ nguyên các task `done`/`cancelled` hiển thị trên board & Studio (mặc định sẽ đặt `archived_at = now` để ẩn khỏi bảng thống kê mới mà vẫn giữ dedup trong DB). |
| `--reset-cycles` | Đặt lại `unblock_cycles = 0` cho các task đang ở `ready`/`gating` (lưu ý: xóa trần đếm retry của các task đó). |
| `--unfreeze` | Mở khóa `root_budgets.frozen = 0` và `meta.factory_frozen = '0'` *(chỉ dành cho người vận hành trên TTY thật; bị từ chối khi có `AAF_RUN_ID`)*. |
| `--restart-ui` | Khởi động lại dịch vụ `com.autoagentfactory.ui` để xoá cache RAM ngay lập tức *(cảnh báo: nếu có `aaf run` con đang chạy dưới UI supervisor thì việc restart sẽ ngắt lượt chạy hiện tại; mặc định **không** restart, chỉ chờ cache TTL tự hết sau vài giây)*. |
| `--no-backup` | Bỏ qua bước tạo bản sao lưu SQLite trước khi xoá (không khuyến nghị). |

---

## 2. Những gì script thực hiện (chi tiết kỹ thuật)

1. **Backup an toàn**: Dùng `os.umask(0o077)` + `sqlite3.Connection.backup()` ghi ra `$AAF_DATA_DIR/backups/aaf-before-studio-reset-<YYYYMMDD-HHMMSS>.db` và tự giữ lại 5 bản gần nhất.
2. **Giao dịch SQLite nguyên tử (`BEGIN IMMEDIATE ... COMMIT`)**:
   - Snapshot trigger `events_no_delete`, danh sách run `running` và danh sách `deleted_run_ids` ngay trong write-lock.
   - Xoá lịch sử lượt chạy đã kết thúc (`DELETE FROM runs WHERE status != 'running'`) và dọn các dòng `repo_memory_injections` mồ côi của schema v8 (`run_id NOT IN (SELECT id FROM runs)`), đồng thời **giữ nguyên** `repo_memories` & `repo_memory_reinforcements`.
   - Tạm gỡ và tái tạo nguyên bản `events_no_delete` để xóa sự kiện telemetry toàn cục (`run_finished`, `budget_frozen`, `factory_*`, `account_cooldown`, `run_started` của run không còn chạy) và chỉ xóa sự kiện bằng chứng/epoch (`gate_result`, `cross_audit`, `unblock_step`, `merge_result`, `pr_feedback`, `rework_requested`, `task_state_changed`) đối với các **task đã đóng (`done`/`cancelled`/archived)** — giữ trọn vẹn bằng chứng của mọi task đang mở.
   - Đặt lại bộ đếm `tokens_used=0, wall_secs_used=0, cycles_used=0` trên `root_budgets` (giữ nguyên `frozen` và `meta.factory_frozen` trừ khi có `--unfreeze` hợp lệ từ TTY người dùng) và dọn root đã đóng (`root_id IS NOT NULL`).
   - Mặc định (trừ khi truyền `--keep-closed`): đặt `archived_at = <now>` cho các task `done`/`cancelled` cũ.
   - Nếu truyền `--reset-cycles`: đặt `unblock_cycles = 0` cho các task `ready`/`gating`.
3. **Nén WAL & dọn file rác không race**:
   - Chạy `PRAGMA wal_checkpoint(TRUNCATE);` (cảnh báo nếu `busy=1`).
   - Sau `COMMIT`, chỉ xóa đúng `streams/<run_id>.jsonl` thuộc tập `deleted_run_ids` (và loại trừ lại các run `running` mới phát sinh) — không bao giờ xóa nhầm stream của run mới mở.
   - Đặt lại `~/.cache/aaf-health/metrics.jsonl` (có `fcntl.flock`).
4. **Xác minh lại Health**:
   - In tóm tắt trước/sau và truy vấn `aaf status --all` + `http://127.0.0.1:4317/api/report?since=24` qua `curl --config -` (không lộ token trong `ps`).

---

## 3. Quy trình khi agent thực thi skill này

1. Chạy `bash ~/.gemini/config/skills/aaf-studio-reset/scripts/reset_studio.sh` (thêm `--reset-cycles` nếu vừa sửa bug gây vòng lặp rework/unblock; dùng `--dry-run` trước nếu người dùng chỉ muốn xem thử).
2. Xác nhận kết quả in ra cho thấy `total_tokens`, `wasted_runs`, `unmeasured_long_runs`, và `alerts` cũ đã về sạch (`0` / không còn cảnh báo lịch sử cũ), còn các task/worker đang chạy (`running`) vẫn nguyên vẹn.
3. Báo cáo ngắn gọn đường dẫn file backup và số liệu Studio mới cho người dùng.
