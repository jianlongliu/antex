# 移动端（官方 OpenCode Android App）

antex 兼容官方 OpenCode Android 客户端 `ai.opencode.mobilecode`，不需要改 App。
手机和 TUI 是同一个常驻 antex server 的两个客户端：它们共用同一条 live Ante
会话，消息、流式输出、工具审批、AskUser 表单和附件都走同一套 v2 HTTP/SSE 协议。

没有 antex 账号，提示词也不经过 antex 中转：App 直接连你机器上的 `42100`，网络可以是
同一局域网、Tailscale 或 ZeroTier。系统推送通知走 OpenCode 官方 relay，内容由手机
自己的密钥做端到端加密（见「推送通知」）。

## 快速连接

前置：Ante 已安装；antex 包已安装；手机 Android 13+。

```sh
# 1. 常驻服务（已 enable 的机器可跳过）
systemctl --user enable --now antex.service

# 2. 电脑端：TUI 连同一个 server
antex

# 3. TUI 里执行 /pair，出现链接和二维码；手机 App 扫码
#    或者命令行直接出码：
antex pair --origin http://<host>:42100
```

官方 App 从 [opencode-android Releases](https://github.com/anomalyco/opencode-android/releases)
安装。扫码后 App 会拿到一个 token；token 存在
`$ANTE_HOME/.antex-pairing.json`（0600），服务重启后继续有效，不需要每次重配。

## 网络

| 场景 | 做法 |
| --- | --- |
| 同一 Wi-Fi | 用电脑的局域网 IP，例如 `--origin http://<host>:42100`；确保 `42100/tcp` 在防火墙放行 |
| Tailscale | 直接用 `100.x` 地址，或设 `ANTEX_ADVERTISE_URL=https://<host>.ts.net` 后用 Tailscale Serve 提供 HTTPS |
| ZeroTier | 用 `10.x` 地址；若手机端 ZeroTier 不稳定，用 `--origin` 只把 Wi-Fi 地址放进二维码 |
| 公网 | 不要把裸 HTTP 端口暴露到公网；用 Tailscale/WireGuard 或带 TLS 的反向代理 |

Arch 上 firewalld 默认不会放行 `42100`：

```sh
pkexec firewall-cmd --permanent --zone=public --add-port=42100/tcp
pkexec firewall-cmd --reload
firewall-cmd --zone=public --query-port=42100/tcp
```

## 安全

- 配对码单次有效、十分钟过期；远程客户端必须带 token。
- token 文件权限 `0600`；`ANTEX_TOKEN` 可设置固定 token，替代配对。
- loopback 客户端（本机 TUI）免 token；远程请求必须通过 token。
- 不想开配对时设 `ANTEX_PAIRING=0`，改用 `ANTEX_TOKEN`；不要无鉴权暴露 LAN。

## 能做什么

- 发消息、看流式文本/思考、工具调用与结果。
- 审批工具、回答 AskUser 表单。
- 上传附件：文件落到 `$TMPDIR/uploads`，路径会进入消息文本，Ante 可读取。
- 列出/恢复会话、选择新会话目录。
- `fork` 当前会话（或本进程发送过的边界）。
- 断线重连；token 持久化。
- 自动压缩：Ante 后端按 `compact_at`（默认 90% 上下文）触发；手机和 TUI 看到同一个 Compaction 块。手机也可以用 compact 按钮手动触发 `/compact`。
- 系统通知：回合完成、工具审批、AskUser 问题；审批通知可直接 Allow / Deny，服务端能给出保存范围时还有 Always（需在 App 里打开通知）。

## 会话 id 与手动修复

`~/.ante/sessions/client_ids.json` 是客户端 id → Ante 存档 id 的持久索引（0600，
纯 JSON）。新会话在 `SessionStart` 时就写入，不依赖 Ante 的存档目录是否已经建好；
`sessions/<archive>/client_id.txt` 是同一对 id 的副本。列表、`GET /api/session/{id}`
和推送都优先使用客户端 id，所以重启后手机和 TUI 仍指向同一条会话。

映射丢失或写错时，手工补一行即可（键是客户端 id，值是存档 id）：

```json
{"ses_client_example": "ses_01M9EXAMPLEARCHIVE"}
```

保存后下一次列表/查询就会读取；如果服务还在旧版本，重启一次让新代码生效。删除会话时索引项会
自动移除。

## 推送通知

App 打开通知后，会通过 `/api/experimental/push` 注册一个 relay 回调和它自己的
P-256 公钥。服务端按 `ECDH(P-256) → HKDF-SHA256 → AES-256-GCM` 封装通知，只把
密文投到 OpenCode 官方 relay：

- `https://opencode-notify-relay.anomalyco.workers.dev`
- `https://notify.dev.opencode.ai`

只接受这两家的 `/v2/notify/<token>` https 回调，其他地址注册会返回 400。antex 不保存
手机的推送 token，也不需要 antex 账号。

级别是 `all` / `attention` / `none`：

- 设备默认级别、单设备单会话级别、全局会话级别，优先级从具体到宽泛。
- `attention` 只收审批和问题；`none` 静音；`paused` 可单独暂停一台设备或全部。
- 审批通知在能给出保存范围时带 Allow / Always / Deny 动作，否则只带 Allow / Deny；回合完成和 AskUser 通知只打开对应会话。
- 设备、铃铛和暂停状态存在 `~/.local/state/antex/push.json`（0600）。设
  `ANTEX_PUSH_STATE=off` 可完全关闭推送注册与投递。

通知内容只包含会话标题、结果/审批摘要和少量结构化字段；过大的字段会被截断并标记
`truncated`。

自动化测试覆盖注册、加密回环和路由；实际 relay 投递已在 Pixel 9 Pro XL 真机验证（通知权限与官方 relay 均可用）。审批通知里的 Allow / Always / Deny 会直接回传到本服务。

## 资源与并发

- 每个活跃会话有一个独立的 `ante serve --stdio`。默认最多同时保留 8 个
  （`ANTEX_MAX_RUNTIMES`）；达到上限时先回收最久空闲的 runtime。
- 空闲 30 分钟回收（`ANTEX_RUNTIME_IDLE_SECS`，设为 `0` 关闭）。正在跑的回合、排队
  中的提示词和运行中的 shell 不会被回收。
- 所有 runtime 都忙且达到上限时，新 prompt 返回 429，不会悄悄超出上限。

## 注意事项

- 每个会话有独立的 Ante 连接，TUI 和手机可以各开各的会话并发跑；打开**同一条**
  会话时消息、流式输出、审批和提问实时同步。
- 会话列表对一条对话只报一个公开 id：知道客户端 id 就用它，否则用 Ante 存档 id。
  两端都从列表打开同一行，就不会出现“同一会话两个名字、互相看不到直播事件”。
  这个公开 id 由 `~/.ante/sessions/client_ids.json` 持久化，存档目录的 `client_id.txt`
  是副本；服务重启后仍按它恢复。
- 不要同时开两个 antex 进程（例如 TUI 的 41999 和手机服务的 42100）跑同一条
  会话：它们各有自己的 Ante 连接和 SSE，手机能靠 REST 补读磁盘，TUI 不会实时
  看到手机回复。让 TUI 连 `42100` 即可。
- 会话内 `/cd`、后台 shell、服务端 media 引用、除 `/compact` 外的 slash 命令
  不支持。
- 手机端 ZeroTier 不稳时，用 `antex pair --origin http://<host>:42100` 只把
  Wi-Fi 地址写进二维码；也可设 `ANTEX_PAIR_ORIGIN`。
- 官方 App 版本会更新；antex 只实现 v2 协议，不修改 App。

## 排查

```sh
systemctl --user status antex.service
journalctl --user -u antex -n 30 --no-pager
curl -sS http://127.0.0.1:42100/api/health
antex pair --origin http://<host>:42100
```

- **App 提示 couldn't reach**：先确认手机和电脑同网段/同一 Tailscale/ZeroTier；
  手机浏览器打开 `http://<host>:42100/api/health`，看到 `authentication required`
  说明网络和防火墙已通。超时则查 firewalld、AP 隔离、手机 VPN。
- **对话打开报 transcript contract 错误**：升级到 `2026.12.05rc6` 或更新版本
  （修复 `tokens.cache.write: null`）。
- **配对码过期**：重新 `/pair` 或 `antex pair`；token 不变。
- **TUI 和手机不同步**：确认两端连的是同一个 `42100`，且打开同一条会话。
