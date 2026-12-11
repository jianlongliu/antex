# Rune 桌面客户端

OpenCode (Rune) 是 anomalyco 的 Rust 桌面客户端，直接说 opencode v2 的 HTTP/SSE API。antex 不 fork 它：兼容层在 `src/adapters/rune`，启动器是 `script/antex-rune`。

## 连接

- 本地：`script/antex-rune`（无参）→ 确认 `42100` 服务 → 以 `--server http://127.0.0.1:42100 --no-local-server` 启动 Rune。
- 远程：`script/antex-rune http://<host>:42100`；或在 Rune 的 `Settings → Servers → Add server` 填地址和 token/密码（用户名 `opencode`，antex 取 Basic 的 password 段）。
- Rune 自己无参会去发现或启动它的 opencode sidecar（`service.json` / `4096`），**不会**找 antex 的 `42100`；这就是启动器始终传 `--no-local-server` 的原因。
- Rune 已经在运行时，`--server` 只对首次启动生效；切换服务器用 Rune 的服务器列表。

## Arch

Arch 包会装 `/usr/bin/antex-rune`，但不带 Rune 本体；Rune 自己装 AppImage/DEB/RPM。找不到可执行文件时用 `ANTEX_RUNE_BIN=/path/to/OpenCode-Rune.AppImage` 指过去。启动器无参连本机 `42100`，带 URL 连远程。

## Windows（远程）

antex 服务仍跑在 macOS/Arch 主机上；Windows 只跑 Rune，所以不需要 Windows 版 antex。

- 最省事：装 Rune 的 Windows setup，`Settings → Servers → Add server`，填 `http://<host>:42100` 和 token/密码。
- 命令行入口：`script\antex-rune.cmd http://<host>:42100`（或 `pwsh -File script\antex-rune.ps1 ...`）。它只做三件事：补 `http://`、加 `--server` / `--no-local-server`、把 `ANTEX_TOKEN` 复制给 `OPENCODE_SERVER_PASSWORD`。
- 远程主机侧要先把 antex 暴露出去：`ANTEX_BIND=0.0.0.0`（或 Tailscale/Cloudflare 地址）并设 `ANTEX_TOKEN`/配对；否则回环外连不上或没有鉴权。
- Windows 脚本没有在 Windows 实机跑过（本机不是 Windows）；Rune 自带的 Add server 是主路径，脚本只是快捷方式。

## 当前支持

以 Rune `0.0.0-dev-588` 实测（2026-12-11）：

| 能力 | 状态 |
| --- | --- |
| 首页、会话列表、完整转录、模型目录 | 已实测 |
| 新建会话、prompt、SSE、回复渲染 | 已实测（`Reply with exactly: PONG` → `PONG`） |
| `GET /api/fs/read/*` 原始字节 | 已实现；目录逃逸和 symlink 越界都拒绝 |
| permission / form / inbox 的 Rune 端交互 | 路由已有（TUI/Android 在用），Rune 端未实测 |
| `persistentPty` / `worktree` / `vcs` / `artifacts` / `media` / `jobs` / `automations` | 未支持；`GET /api/info` 的 `capabilities` 里报 `false` |

模型显示 `(unavailable)` 只在隔离的 `ANTE_HOME` 没有 catalog/auth 时出现；连真实 `42100` 时模型目录正常。

## 注意

- Rune 只有 `dev` 通道，没有 stable；每 6 小时可发版，dev 构建默认自动更新。测试期间锁一个 build，并关掉自动检查。
- 桌面端专属路由和字段变化比核心协议快；新能力走 `features/*` + capability，不进 core 的客户端分支。
- 需要发送 prompt 的 headless 验证要同时给 `--harness-writes` 和 `RUNE_DIRS_ROOT`，否则 headless 只读不写。
