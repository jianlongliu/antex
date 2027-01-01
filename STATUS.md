# STATUS

状态基线：2027-01-01。`cargo test --locked` 216 passed；协议跟到 Ante 0.5.1（ante-sdk 0.5.0）。Rune `0.0.0-dev-588` 上 Review 与 Terminal 已实测；Open file 的根路径/相对路径修复已落，UI 已确认可用。

本文件是**活状态**：契约在 [`SPEC.md`](SPEC.md)，用户安装/功能在 [`README.md`](README.md)，实现细节在 [`docs/implementation.md`](docs/implementation.md)。每完成一项任务或提交，更新本文件的「待做 / 已完成 / 已知限制」，不写流水账。

## 原则

- **客户端零改动**：Rune 与 Android 官方客户端不 patch；antex 只做 adapter / protocol projection，用客户端既有 UI。断联提示、Review、Terminal、Open file 都走这条。
- 需要改 Rune 客户端才能实现的能力（例如 Browser 的 CEF/网络隧道 UI）不做；要么 antex 侧提供完整兼容层，要么明确不支持。
- TUI 的历史补丁是例外，集中记在 `docs/client-patches.md`。

## 暂不做

### Rune Browser 面板

**结论：暂不做。** 不是缺一个路由，而是 Rune 的远程浏览器依赖服务端 tunnel。

- Rune 的页面渲染在本机 CEF；但所有非 sidecar server 都被当作 `RemoteServer`，强制 `require_proxy`。没有实时认证的 loopback tunnel 就报 `browser.proxy.required`，面板显示 “Paused while reconnecting to the server.”
- antex 没有 `experimental.browser` 的 gateway/tunnel；把 capability 伪装成 true 只会得到一个坏面板。

如果将来要做，只在需要「预览 server 本机页面」时做 A：

- **A（pane 打开/导航）**：`state` + held `attach` + SSE `rpc.experimental.browser.control` 的 `attached` + legacy `tunnel.open/read/write/close`。
- 参考量：1,200–1,700 行 Rust，5–8 个开发日。
- 必须同批做安全：block metadata/link-local/private（或显式 env 放开）、block 管理端口、**必须 block antex 自己的 42100**、DNS rebinding、单 tunnel 单 pending read、64 KiB read、半关闭、64 tunnel 上限、attachment 清理。
- 不做 WS mux/ticket/`tunnel.grant`；legacy 已能覆盖 HTTP/CONNECT/WS。

**B（agent 驱动 browser 工具）：NO-GO。** Rune 对远程 server 禁用本地 `browser_*` MCP；antex 也没有把 browser 工具注入 Ante 的入口，command/result 做了没有消费者。

**C（完整 tabs/权限/下载/截图）：NO-GO。** 面板本机的 tabs/权限/下载/截图随 A 免费获得；agent 工具侧需要文件传输、权限映射和完整 action schema，约 +2,500–4,000 行。

**临时办法**：在 Rune `Settings → Plugins` 里关掉 Browser 插件，右侧 `+` 菜单入口会消失；浏览器用外部 Chrome + `browse` MCP。

## 待做

1. **resumed 会话的 undo**：Ante 硬限制，`RewindSession` 到旧 turn 会回 `out of reach`；shim 已诚实报错。客户端侧可在 resumed 会话隐藏/灰掉 undo 入口，等 Ante 后端起支持。
2. **loopback 代理鉴权复验**：默认已拒绝带代理头的回环请求；本机 wrapper 显式 `ANTEX_TRUST_PROXY=1`。需在重启后通过 Cloudflare Access 再验一次远程/手机链路。
3. **Rune 断联提示（已有，下次只做缺口）**：Rune 已有 `session.error.unreachable` 面板（“Can't reach this server” + 说明 + Reconnect，`apps/desktop/src/shell/view/server_unavailable.rs:35-111`）；服务器列表有健康指示灯（`apps/desktop/src/shell/view/home/servers.rs:76-134`）；`apps/desktop/src/workspace/lifecycle/reconnect.rs` 管 link/重试；Browser 会显示 “Paused while reconnecting to the server.”。手机客户端也有。**不改 Rune 客户端**；下次做的是：① 验 antex 的 `/api/info`/SSE 断开能让 Rune 及时进 unreachable；② 若触发不及时，只补 antex 的 health/SSE 事件映射。
4. **Review 剩余 P2**：fs Range 边界（`bytes=-0`/`If-Range`）、PTY scrollback/TERM/环境清洗、capabilities 平台探测、VCS 路径/UTF-8、`vcs.init`/`filesystem.changed`。

## 已知限制（不是待修 bug）

- Browser：见上，暂不做。
- **断联提示各客户端都有**：Ante 自带 TUI、OpenTUI、Rune、手机均已有自己的断连/重连 UI；`script/watch-reconnect.py` 只是可选的日志 watcher，不是缺口。
- TUI 仍摘除 `/diff`、`/terminal` 等入口；Rune 走真实 VCS/PTY。
- `worktree` / `artifacts` / `media` / `jobs` / `automations` 仍 `capabilities=false`。
- 未知 GET 现在回 404；只有显式空读路由会返回空列表，不要拿未知路径探测能力。
- `export?sanitize=true` 返回 501，不返回未脱敏原文。

## 本轮已完成

- Ante 0.5.1 协议适配（ante-sdk 0.5.0）：`Evt::ShellOutput` 改吃合并后的 `output`；`SessionUpdate.model` 改 `ModelUpdate`；`ResumeSession` 补 `terminal` / `max_steps_per_turn`；0.4.x 旧日志的 `ShellOutput`（stdout/stderr）在回放时折叠成 output。`cargo test --locked` 216 passed。
- Review 2026-12-13：P0 修复 SSE 满环自噬、PTY 尺寸上限、VCS textconv/clean filter、PTY SIGHUP 升级；P1 修复 ticket 日志脱敏、enqueued 不 replay、per-session agent 上报、`/wait` 不继承别会话 busy、断线 acked 回队、删除 tombstone 双 id、session delete 清 PTY。
- PTY 多客户端：controller/takeover、`controller_changed`、`persistent-pty.added/updated/removed`、退出 2s 自动回收。
- VCS：patch 总量 10 MB / 单文件 2 MB 上限、git 超时 kill 子进程、默认 full-file context。
- inbox update：未 live 时先 `attach_session` 再发 `UserInput`。
- rc2：archive tombstone 用 raw id，不再被 canonicalize 回 client 导致删除 409；PTY `removed.ptyID`/`attachmentID` 对齐 schema；inbox update 走 per-session runtime；agent 回退 `meta.json.permission_mode`；steer 保留 `staged_text`；push 落盘移出 publish gate。
- `/api/model` 按 catalog 的 `support_vision` 投影 `capabilities.input`（`text`/`image`），Rune 不再把视觉模型误判成纯文本。
- Rune Review/VCS：`/api/vcs`、`status`、`branch`、`diff`、`base`，git working/branch diff。
- Rune Terminal：session PTY list/create、get/update/snapshot/delete、connect-token、WebSocket attach；`/read`、`shutdown`、`handoff`（null）、OSC 0/2 标题已接；回放默认 2 MiB，可用 `ANTEX_PTY_REPLAY_BYTES` 调到 64 MiB。
- Open file：`fs/list`/`fs/find` 跟随 `location[directory]`，返回 workspace 相对路径；`fs/find` 加 slot/claim/8s 超时，UI 已确认目录展开/搜索可用。
- `fs/read` 原始字节、路径逃逸/symlink 防护、危险类型降级 + CSP/nosniff；支持 `Range`（206/416）和 `If-None-Match`（304）+ ETag。
- 断联提示：各客户端已有；`script/watch-reconnect.py` 是可选的 `events.jsonl` 日志 watcher，不列为缺口。
- 诊断：`ANTEX_LOG_CLIENT=1` 记录 UA / `x-opencode-client` / capabilities / 代理来源 IP 和 session `metadata`；不记录 Authorization/token。
- 权限模式按会话隔离；删除 tombstone；发送失败回队；SSE durable 帧保护；resumed pending 清理。
- pending 状态机：`ack_text` 标记 `sent` 并保留，step 边界 delivered 后移除；TurnEnd 未读的 `sent` 回 queue；重启丢弃 `sent`（Ante 已拥有，避免重复）。`/inbox` 只暴露 `queue|steer`，`sent` 保持内部。
- loopback 代理鉴权硬化；`export sanitize` 明确 501；未知 GET 全量 404，`/api/config/shell` 显式 `[]`。
- CI：最新 `53d506bd` 已推，package run `48995526508` success（Arch + macOS artifact，无 tag/Release）。
