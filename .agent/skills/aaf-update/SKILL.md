---
name: aaf-update
description: Build, ký macOS TCC, smoke-test và cài đặt nguyên tử aaf & aaf-hook toàn máy từ origin/main hoặc local worktree, kèm đồng bộ global skills.
---

# AAF Global Update (`aaf-update`)

Skill một bước (lưu trực tiếp trong repo tại `.agent/skills/aaf-update/`) để build/cài đè 2 binary toàn máy (`~/.cargo/bin/aaf` và `~/.cargo/bin/aaf-hook`) từ `AutoAgentFactory`. Vì mọi repo trên máy đều gọi chung 2 binary qua `PATH`, cài 1 lần là **toàn bộ các repo tự động chạy bản `aaf` mới nhất**.

> [!CAUTION]
> - Tuyệt đối **KHÔNG** đụng vào `/Volumes/Data/Toan/agent-workbench` (repo cũ đã blacklisted).
> - Tuyệt đối **KHÔNG** tự ý `git commit`, `git push`, hay `git reset --hard` trên bất kỳ repo nào nếu người dùng chưa yêu cầu tường minh.

---

## 1. Quy trình chuẩn (Mặc định — Cập nhật binary toàn máy)

Chạy script đi kèm skill (tự động nhận diện đường dẫn repo từ vị trí script, không cần cấu hình tay sau khi cài lại máy):

```bash
bash ~/.gemini/config/skills/aaf-update/scripts/update_aaf.sh
```

*(Hoặc chạy trực tiếp từ repo: `bash .agent/skills/aaf-update/scripts/update_aaf.sh`)*

Script tự động thực hiện 5 bước, **không cần cờ nào**:
1. `git fetch origin main` rồi build **đúng bản mới nhất của `origin/main`** (mọi thứ đã merge, kể cả web UI Cockpit/Studio nhúng trong binary) trong worktree riêng `~/.cache/aaf-update/src`. Checkout `AutoAgentFactory` đang ở nhánh nào, có file chưa commit gì cũng **không bị đụng**. Cache build ở `~/.cache/aaf-update/target` nên lần sau nhanh.
2. Build vào thư mục stage tạm, ký macOS TCC (`codesign`) và **smoke-test `aaf-hook` fail-closed trước khi thay binary live** (payload JSON lỗi → exit `2`; `git push --force` → exit `2`), sau đó lưu bản cũ thành `aaf.prev` / `aaf-hook.prev` rồi `mv -f` nguyên tử vào `~/.cargo/bin`.
3. Xác minh binary cài đặt thành công (`aaf --version`, `aaf executors list`). Máy **chưa có** `~/.config/autofactory/config.toml` (hoặc `$AAF_CONFIG_DIR/config.toml`), ví dụ vừa cài lại, sẽ được chép cấu hình máy mẫu `machine.template.toml` (Gradle 2 slot theo RAM, debate kế hoạch, reviewer antigravity + grok, trần token); file đã có thì **không bao giờ bị ghi đè**. Mẫu nằm trong repo công khai nên tự điền thêm `[accounts] discovery_globs`, `[safety] owner_github_allowlist`, `[notifications] cockpit_url`.
4. Tự khởi động lại dịch vụ nền `com.autoagentfactory.ui` (`aaf ui --service`, bảo toàn các biến môi trường gồm cả `GRADLE_USER_HOME` & `ANDROID_USER_HOME`) nếu không có worker nào đang chạy — nếu có worker đang chạy, script bỏ qua restart và in rõ cảnh báo `UI binary stale until restart` (truyền `--force-restart-ui` để ép restart hoặc `AAF_SKIP_UI_SERVICE=1` để bỏ qua).
5. Tự đồng bộ symlink toàn bộ **6 global skill** (`aaf-update`, `aaf-audit`, `aaf_heath`, `aaf_clean`, `aaf-studio-reset`, `aaf-workflow`) qua `scripts/link-global-skills.sh` vào Antigravity, Claude (`~/.claude` & `~/.claude-max`) và Codex.

*(Lưu ý: không tự chạy `aaf doctor --fix` sửa config các repo khác trừ khi truyền rõ `--migrate-defaults`.)*

---

## 2. Các tuỳ chọn mở rộng (chỉ chạy khi cần)

| Mục đích | Lệnh |
|---|---|
| **Tăng version + tạo tag + push GitHub Release + cài toàn máy** *(chỉ chạy khi user yêu cầu tường minh)* | `bash .../update_aaf.sh --release patch` (hoặc `minor` / `major`) |
| Build nhánh khác thay vì `origin/main` | `bash .../update_aaf.sh --branch <tên-nhánh>` |
| Build đúng checkout local (dùng `CARGO_TARGET_DIR` riêng, kể cả chưa commit) | `bash .../update_aaf.sh --local` (thêm `--pull` để fast-forward trước) |
| Chỉ nâng SemVer cục bộ (`Cargo.toml` + `Cargo.lock`, không commit/push) | `bash .../update_aaf.sh --local --bump patch` (hoặc `minor` / `major`) |
| Kiểm tra `aaf doctor` trên nhiều repo sau khi cài | `bash .../update_aaf.sh --check-repos <repo1> [repo2...]` |
| Opt-in dọn init defaults cũ (`aaf doctor --fix`) trên các repo đã biết | `bash .../update_aaf.sh --migrate-defaults` |
| Chỉ đồng bộ lại `.claude/skills` (khi skill pack đổi) | `bash .../update_aaf.sh --sync-skills <repo1> [repo2...]` |
| Đăng ký thêm hook Codex + Gemini cho repo | `bash .../update_aaf.sh --sync-hooks <repo1> [repo2...]` |

*Lưu ý:*
- Chế độ `--release <patch|minor|major>` tự kiểm tra nhánh `main` sạch (không có tracked diff), chạy `cargo fmt --all --check` + `repo_rules`, tăng version trong `Cargo.toml` + đồng bộ `Cargo.lock`, commit `chore(release): vX.Y.Z`, tạo annotated tag `vX.Y.Z`, `git push origin main vX.Y.Z` (kích hoạt `.github/workflows/release.yml` build 4 tarball lên GitHub Release), rồi build & cài bản mới toàn máy. **Chỉ chạy khi người dùng yêu cầu tường minh release/đẩy bản mới lên GitHub.**
- Khi dùng `--sync-hooks` hoặc `--sync-skills`, script chỉ ghi file cục bộ (không ghi đè skill đã sửa tay) và **không tự commit**; nhắc người dùng kiểm tra `git diff` trước khi commit.

---

## 3. Khôi phục nhanh sau khi cài lại máy tính

Chỉ cần clone repo `AutoAgentFactory` về máy rồi chạy đúng 1 lệnh:

```bash
bash scripts/link-global-skills.sh && bash .agent/skills/aaf-update/scripts/update_aaf.sh
```

Lệnh này tự gắn lại toàn bộ global skills (`aaf-update`, `aaf-audit`, `aaf-workflow`) cho Antigravity, Claude Code và Codex, build & cài `aaf` + `aaf-hook`, và bật dịch vụ nền Cockpit/Studio.
