# STATUS

状态基线：2026-12-12。`cargo test --locked` 203 passed。Rune `0.0.0-dev-588` 上 Review 与 Terminal 已实测；Open file 的根路径/相对路径修复已落，UI 待确认。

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

1. **accepted-but-unread 的 pending 持久化**：当前 `ack_text` 收到 Ante 回显就从 `pending` 删除，只留内存 `acked`；重启后无法恢复「已收下但模型未读」。需要显式 `queued`/`sent`/`delivered` 状态，并与 `events.jsonl`/delivery ledger 对账。注意：直接重发会造重复。
2. **非 experimental 的 legacy fallback 200**：未知 `/api/experimental/*` 已回 404；其他未知 GET 仍回 200 空信封以兼容 TUI。要全量 404，需先列 TUI 实际依赖的路由白名单，避免误伤面板。
3. **Terminal 补全**：`persistent-pty/handoff`、`/shutdown`、`session/{id}/terminal/read` 未实现；标题不跟随 shell OSC；回放上限 2 MiB（超出靠 snapshot checkpoint）。
4. **resumed 会话的 undo**：Ante 硬限制，`RewindSession` 到旧 turn 会回 `out of reach`；shim 已诚实报错。客户端侧可在 resumed 会话隐藏/灰掉 undo 入口，等 Ante 后端起支持。
5. **loopback 代理鉴权复验**：默认已拒绝带代理头的回环请求；本机 wrapper 显式 `ANTEX_TRUST_PROXY=1`。需在重启后通过 Cloudflare Access 再验一次远程/手机链路。
6. **Open file UI 复验**：`fs/list`/`fs/find` 已改为 `location[directory]` + workspace 相对路径；重启后确认目录可逐级展开、搜索从项目根开始。
7. **fs/read Range/ETag**：目前 200 全量、16 MiB 上限，不支持 Range/304；视频/大文件预览低优先级。
8. **断联/重连没有 UI 提示**：Ante 内核的 SSE 客户端把重连写成普通 `Info`（`Connection interrupted, reconnecting in …`、`sse stream ended gracefully, reconnecting`、`sse response ended before an event ID`），Ante TUI 没有可见状态位；`~/Projects/antex` 没有处理这几条重连字符串的逻辑（只有注释里的 `reconnecting` 字样），`looks_like_retry`（`src/main.rs:1271`）只决定桥接给 opencode/Rune 的状态，治不了 Ante TUI。可选路线：① 给 Ante 提反馈；② 写 watcher 盯当前会话 `events.jsonl` 推终端/系统通知；③ 只在 antex 侧补 `reconnecting` 匹配（只让桥接客户端有提示）。尚未选路。
9. **Rune 断联提示（已有，下次只做缺口）**：Rune 已有 `session.error.unreachable` 面板（“Can't reach this server” + 说明 + Reconnect，`apps/desktop/src/shell/view/server_unavailable.rs:35-111`）；服务器列表有健康指示灯（`apps/desktop/src/shell/view/home/servers.rs:76-134`）；`apps/desktop/src/workspace/lifecycle/reconnect.rs` 管 link/重试；Browser 会显示 “Paused while reconnecting to the server.”。手机客户端也有。**不改 Rune 客户端**；下次做的是：① 验 antex 的 `/api/info`/SSE 断开能让 Rune 及时进 unreachable；② 若触发不及时，只补 antex 的 health/SSE 事件映射；③ 若要让 Ante TUI 也有提示，补 Ante TUI/状态位或 watcher（见第 8 条）。

## 已知限制（不是待修 bug）

- Browser：见上，暂不做。
- **Ante TUI 断联/重连无可见提示**；Rune 客户端和手机客户端已有面板/健康灯/重连提示，桥接出去的 opencode/Rune 是否提示取决于 antex 的事件映射，`looks_like_retry` 不改变 Ante 自己的 TUI。
- TUI 仍摘除 `/diff`、`/terminal` 等入口；Rune 走真实 VCS/PTY。
- `worktree` / `artifacts` / `media` / `jobs` / `automations` 仍 `capabilities=false`。
- 非 experimental 的未知 GET 仍可能返回 200 空列表（TUI 兼容），不要用它探测能力。
- `export?sanitize=true` 返回 501，不返回未脱敏原文。

## 本轮已完成

- Rune Review/VCS：`/api/vcs`、`status`、`branch`、`diff`、`base`，git working/branch diff。
- Rune Terminal：session PTY list/create、get/update/snapshot/delete、connect-token、WebSocket attach（legacy/WS 已接，handoff 等未做）。
- Open file：`fs/list`/`fs/find` 跟随 `location[directory]`，返回 workspace 相对路径；`fs/find` 加 slot/claim/8s 超时。
- `fs/read` 原始字节、路径逃逸/symlink 防护、危险类型降级 + CSP/nosniff。
- 权限模式按会话隔离；删除 tombstone；发送失败回队；SSE durable 帧保护；resumed pending 清理。
- loopback 代理鉴权硬化；`export sanitize` 明确 501；`experimental` 未知 GET 404。
- CI：最新 `53d506bd` 已推，package run `48995526508` success（Arch + macOS artifact，无 tag/Release）。
