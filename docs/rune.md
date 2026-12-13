# Rune 桌面客户端

OpenCode (Rune) 是 anomalyco 的 Rust 桌面客户端，直接说 opencode v2 的 HTTP/SSE API。仓库：[anomalyco/opencode-rune](https://github.com/anomalyco/opencode-rune)；下载：[Releases](https://github.com/anomalyco/opencode-rune/releases)。一般以上游最新 dev 构建为准；本文矩阵在 `0.0.0-dev-588` 实测。antex 不 fork 它：兼容层在 `src/adapters/rune`，连接走 Rune 自带的 `Settings → Servers → Add server`。

## 连接

- 远程：`Settings → Servers → Add server` 填 `http://<host>:42100`，密码填 token/密码；用户名 `opencode`，antex 取 Basic 的 password 段。
- 本机调试：Rune 启动参数带 `--server http://127.0.0.1:42100 --no-local-server`。这只是临时开关，不随包安装。
- Rune 自己无参会去发现或启动它的 opencode sidecar（`service.json` / `4096`），**不会**找 antex 的 `42100`；想同时在 Rune 里用本地 opencode 和 antex，就保留 sidecar，把 antex 作为另一个 server 加进去。
- Rune 已经在运行时，`--server` 只对首次启动生效；切换服务器用 Rune 的服务器列表。

## Arch

Arch 包只装 `antex`、`antex-tui`、`opencode2`，不带 Rune 本体；Rune 从 [opencode-rune Releases](https://github.com/anomalyco/opencode-rune/releases) 自己下载 AppImage/DEB/RPM（仓库见 [anomalyco/opencode-rune](https://github.com/anomalyco/opencode-rune)），再用 Add server 连 antex。

## Windows（远程）

antex 服务仍跑在 macOS/Arch 主机上；Windows 只跑 Rune，所以不需要 Windows 版 antex。

- 装 Rune 的 Windows setup，`Settings → Servers → Add server`，填 `http://<host>:42100` 和 token/密码。
- 远程主机侧要先把 antex 暴露出去：`ANTEX_BIND=0.0.0.0`（或 Tailscale/Cloudflare 地址）并设 `ANTEX_TOKEN`/配对；否则回环外连不上或没有鉴权。
- 不需要额外的命令行启动器。

## 当前支持

以 Rune `0.0.0-dev-588` 实测（2026-12-13）：

| 能力 | 状态 |
| --- | --- |
| 首页、会话列表、完整转录、模型目录 | 已实测 |
| 新建会话、prompt、SSE、回复渲染 | 已实测（`Reply with exactly: PONG` → `PONG`） |
| `GET /api/fs/read/*` 原始字节 | 已实现；目录逃逸和 symlink 越界都拒绝 |
| Review / VCS（`/api/vcs`、`status`、`branch`、`diff`、`base`） | 已实测（git working/branch diff；Review 面板能显示文件与 patch） |
| Terminal / `persistentPty` | 已实测（创建、attach、输入输出、resize、关闭；controller/takeover 与 added/updated/removed 事件已接） |
| Open file（`fs/list`/`fs/find`/`fs/read`） | 已实测（目录逐级展开、搜索、Range/ETag） |
| 图片粘贴 | 已实测；`/api/model` 按 `support_vision` 投影 `input: ["text","image"]`，antex 会把超大图压到预算内 |
| 撤回 / undo | 已实测（本进程发送的 prompt；resumed 旧 turn 受 Ante 限制报 `out of reach`） |
| permission / form / inbox 的 Rune 端交互 | 路由已有（TUI/Android 在用），Rune 端未完整实测 |
| `worktree` / `artifacts` / `media` / `jobs` / `automations` | 未支持；`GET /api/info` 的 `capabilities` 里报 `false` |

Terminal 的已知限制：输出回放默认 2 MiB，可用 `ANTEX_PTY_REPLAY_BYTES` 调到 64 MiB（64 KiB–64 MiB），超出后靠 snapshot checkpoint 恢复；`handoff` 返回 `null`（不迁移 PTY），`shutdown` 关闭全部 PTY；标题跟随 shell 的 OSC 0/2，重命名写入 `userTitle`。WebSocket 必须带 `/connect?ticket=…` 的单次 ticket；外层鉴权放行后由 handler 消费校验，没有 ticket 直接 403。Rune `0.0.0-dev-588` 已实测 Terminal 面板可创建、attach、输入输出。

模型显示 `(unavailable)` 只在隔离的 `ANTE_HOME` 没有 catalog/auth 时出现；连真实 `42100` 时模型目录正常。

## 注意

- 手机 App 当前没有撤回入口，也不会发 `revert` 请求；Rune 的撤回可用。服务端协议已支持，纯 adapter 无法给手机加 UI。
- Rune 只有 `dev` 通道，没有 stable；每 6 小时可发版，dev 构建默认自动更新。测试期间锁一个 build，并关掉自动检查。
- 桌面端专属路由和字段变化比核心协议快；新能力走 `features/*` + capability，不进 core 的客户端分支。
- 需要发送 prompt 的 headless 验证要同时给 `--harness-writes` 和 `RUNE_DIRS_ROOT`，否则 headless 只读不写。
