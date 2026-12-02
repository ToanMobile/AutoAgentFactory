---
name: aaf-release
description: Release phiên bản AutoAgentFactory mới lên GitHub (bump SemVer, gate --release, commit, tag vX.Y.Z, push kích hoạt release.yml), sau đó build/ký TCC/cài đè aaf & aaf-hook toàn máy và restart lại toàn bộ AAF board (drain workers, Cockpit UI, Watchdog, đồng bộ global skills). Kích hoạt khi người dùng yêu cầu "release aaf", "release lên github rồi cài lại", "aaf-release", hoặc "release và restart board".
---

# AAF Release & Full Board Restart (`aaf-release`)

Skill một lệnh trọn gói cho `/Volumes/Data/Toan/AutoAgentFactory` để:
1. **Drain mượt các worker `aaf run` đang chạy** trên mọi board (gọi `aaf run --stop` và chờ hoàn tất turn dở dang) để không làm hỏng worktree/DB.
2. **Release bản mới lên GitHub**: kiểm tra `main` sạch, bump SemVer trong `Cargo.toml` & `Cargo.lock`, chạy đủ **5 Workspace Gate bắt buộc** (`cargo fmt --all --check`, `repo_rules`, `module_layers`, `cargo clippy --workspace --all-targets -- -D warnings`, `AAF_REQUIRE_REAL=1 cargo test --workspace --no-fail-fast`), commit `chore(release): vX.Y.Z`, tạo annotated tag `vX.Y.Z`, `git push origin main vX.Y.Z` kích hoạt `.github/workflows/release.yml` (build 4 tarball + `SHA256SUMS.txt` + chữ ký minisign).
3. **Cài đè nguyên tử toàn máy**: build release bản `origin/main` mới vừa push, ký macOS TCC (`com.autoagentfactory.aaf` & `com.autoagentfactory.aaf-hook`), smoke-test `aaf-hook` fail-closed (`exit 2`), sao lưu `.prev` và thay nguyên tử vào `~/.cargo/bin/`.
4. **Restart lại toàn bộ AAF board**: khởi động lại dịch vụ nền **Cockpit UI** (`com.autoagentfactory.ui --allow-actions`, tự nạp lại Supervisor cho các board đã bật trong `ui-supervisor.json`), làm mới **Watchdog** (`com.autoagentfactory.watchdog`), chạy 1 lượt `aaf watchdog --once` đối soát toàn máy, đồng bộ symlink global skills, và xác minh `/api/health` + `aaf status --all`.
5. **Chờ & xác minh GitHub Release xuất bản thật (mặc định bật)**: theo dõi workflow `release.yml` (`gh run watch --exit-status`) cho đến khi job `publish` hoàn tất, sau đó chạy `gh release view vX.Y.Z` kiểm tra trang GitHub Release đã hiện công khai với đủ ≥ 6 asset (4 tarball nền tảng + `SHA256SUMS.txt` + `SHA256SUMS.txt.minisig`). *(Chỉ bỏ qua chờ khi truyền `--no-watch-ci`.)*

> [!CAUTION]
> - **CHỈ chạy lệnh release thật (không `--dry-run`) khi người dùng YÊU CẦU TƯỜNG MINH** phát hành/đẩy bản mới lên GitHub (vì thao tác này tạo commit, tag và `git push origin main vX.Y.Z`).
> - Tuyệt đối **KHÔNG** đụng `/Volumes/Data/Toan/agent-workbench` (repo blacklisted).
> - Không hạ/bỏ qua `aaf gate --release` hay smoke-test fail-closed của `aaf-hook`.

---

## 1. Cách dùng nhanh

### Xem trước an toàn (không sửa git, không push, không restart)

```bash
bash ~/.gemini/config/skills/aaf-release/scripts/release_and_restart_board.sh --dry-run
```

### Release GitHub + Cài toàn máy + Restart toàn bộ AAF board

| Mục đích | Lệnh |
|---|---|
| Release **patch** (`0.8.0` → `0.8.1`, mặc định) + cài + restart toàn bộ board | `bash ~/.gemini/config/skills/aaf-release/scripts/release_and_restart_board.sh patch` |
| Release **minor** (`0.8.0` → `0.9.0`) + cài + restart toàn bộ board | `bash ~/.gemini/config/skills/aaf-release/scripts/release_and_restart_board.sh minor` |
| Release **major** (`0.8.0` → `1.0.0`) + cài + restart toàn bộ board | `bash ~/.gemini/config/skills/aaf-release/scripts/release_and_restart_board.sh major` |
| Bỏ qua chờ CI GitHub Release (~6–10 phút) | `bash .../release_and_restart_board.sh patch --no-watch-ci` |
| Không chờ worker drain (ép restart Cockpit UI ngay) | `bash .../release_and_restart_board.sh patch --force-restart` |
| Tự khởi chạy lại các runner `aaf run --detach` độc lập vừa drain | `bash .../release_and_restart_board.sh patch --resume-runners` |

*(Cũng có thể chạy trực tiếp trong repo: `bash .agent/skills/aaf-release/scripts/release_and_restart_board.sh [patch|minor|major] [OPTIONS]`)*

---

## 2. Tuỳ chọn chi tiết

- `patch | minor | major`: phần SemVer cần tăng (mặc định: `patch`).
- `--dry-run`: in bản xem trước (version hiện tại → version mới, danh sách commit từ tag gần nhất, các worker đang chạy, trạng thái `ui-supervisor.json` và LaunchAgents) rồi thoát `0`.
- `--drain-timeout <secs>`: thời gian chờ tối đa (mặc định `300` giây) sau khi gửi `aaf run --stop` tới các repo đang chạy.
- `--force-restart`: bỏ qua chờ drain, truyền `--force-restart-ui` để restart Cockpit UI & Watchdog ngay lập tức.
- `--resume-runners`: sau khi cài binary mới và restart Cockpit UI + Watchdog xong, tự chạy lại `aaf run --detach` cho các repo chạy độc lập đã bị drain ở Bước 1 *(nếu `ui-supervisor.json` đang bật `"enabled": true`, Cockpit UI Supervisor sẽ tự động khởi chạy lại các board được phép trên binary mới mà không cần cờ này)*.
- `--no-watch-ci`: không chờ workflow `.github/workflows/release.yml` hoàn tất (mặc định bật `--watch-ci` để đợi trang Releases có đủ 4 tarball + `SHA256SUMS.txt` + `.minisig`).
- `--repo <path>`: ghi đè đường dẫn checkout `AutoAgentFactory` (mặc định tự phát hiện từ vị trí script).

---

## 3. Kiểm tra sau khi chạy & Khôi phục nhanh

Sau khi script hoàn tất, kiểm tra nhanh 4 điểm sau trong output:
1. **GitHub Release**: tag `vX.Y.Z` đã push, workflow `release.yml` đã kích hoạt tại `https://github.com/ToanMobile/AutoAgentFactory/releases/tag/vX.Y.Z`.
2. **Binary toàn máy**: `aaf --version` khớp `X.Y.Z+b<N>.<sha>` và `aaf-hook` qua smoke-test `exit 2`.
3. **Cockpit UI & Watchdog**: `http://127.0.0.1:4317/api/health` trả `{"ok":true}`, `aaf watchdog --status` báo `installed=true, loaded=true`.
4. **Trạng thái board**: `aaf status --all` báo `frozen=false`, `draining=false`, `running=0` (hoặc đang chạy trên binary mới nếu bật Supervisor/`--resume-runners`).

Nếu cần quay lại bản binary trước đó ngay lập tức:

```bash
mv -f ~/.cargo/bin/aaf.prev ~/.cargo/bin/aaf
mv -f ~/.cargo/bin/aaf-hook.prev ~/.cargo/bin/aaf-hook
launchctl kickstart -k "gui/$(id -u)/com.autoagentfactory.ui"
```
