<div align="center">

# ANTEX = ANTE AGENT + OPENTUI + OPENCODE APP + RUNE

**Ante's agent backend, wearing OpenTUI's interface — with the official OpenCode Android app and OpenCode Rune at the edge.**
**Ante 的智能体后端，穿 OpenTUI 的界面；手机是官方 OpenCode Android App，桌面可接 OpenCode Rune。**

Interface, theme and keybindings come from OpenTUI; the phone runs the official OpenCode Android app; every byte of data comes from Ante.
界面、主题、键位来自 OpenTUI；手机端是官方 OpenCode Android App；所有数据来自 Ante。

[![release](https://img.shields.io/github/v/release/jianlongliu/antex?label=release&color=2f81f7)](https://github.com/jianlongliu/antex/releases)
[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![platform](https://img.shields.io/badge/platform-Arch%20%7C%20macOS-4b5563)](#installation--安装)
[![rustc](https://img.shields.io/badge/rustc-1.99.1%20%C2%B7%20edition%202024-dea584)](#dependencies--依赖)
[![client](https://img.shields.io/badge/opencode-2.4.3-111827)](#dependencies--依赖)

**Web:** [jianl.dev/antex](https://jianl.dev/antex/) · [GitHub Pages](https://jianlongliu.github.io/antex/) · [Interface showcase](https://jianl.dev/antex/showcase.html) · [技术文档](https://jianl.dev/antex/docs/)

<p align="center">
  <img src="website/assets/home.png" width="46%" alt="antex running in OpenTUI">
  <img src="website/assets/rune.png" width="34%" alt="antex connected in OpenCode Rune">
  <img src="website/assets/mobile.png" width="16%" alt="antex in the official OpenCode Android app">
</p>

<p align="center"><sub>OpenTUI · OpenCode Rune · Official Android app · screenshots 2026-12-13</sub></p>



</div>

---

## Table of contents / 目录

| English | 中文 |
| --- | --- |
| [What it is](#what-it-is) | [这是什么](#%E8%BF%99%E6%98%AF%E4%BB%80%E4%B9%88) |
| [Multi-client architecture](#multi-client-architecture) | [多客户端架构](#multi-client-architecture) |
| [Features](#features) | [功能](#%E5%8A%9F%E8%83%BD) |
| [Mobile](#mobile--%E6%89%8B%E6%9C%BA) | [手机](#mobile--%E6%89%8B%E6%9C%BA) |
| [Privacy and telemetry](#privacy-and-telemetry) | [隐私与遥测](#%E9%9A%90%E7%A7%81%E4%B8%8E%E9%81%A5%E6%B5%8B) |
| [Requirements](#requirements) | [环境要求](#%E7%8E%AF%E5%A2%83%E8%A6%81%E6%B1%82) |
| [Installation](#installation) | [安装](#%E5%AE%89%E8%A3%85) |
| [Usage](#usage) | [使用](#%E4%BD%BF%E7%94%A8) |
| [Updating](#updating) | [更新](#%E6%9B%B4%E6%96%B0) |
| [Uninstalling](#uninstalling) | [移除](#%E7%A7%BB%E9%99%A4) |
| [Building from source](#building-from-source) | [手动编译](#%E6%89%8B%E5%8A%A8%E7%BC%96%E8%AF%91) |
| [Dependencies](#dependencies) | [依赖](#%E4%BE%9D%E8%B5%96) |
| [Project layout](#project-layout) | [目录结构](#%E7%9B%AE%E5%BD%95%E7%BB%93%E6%9E%84) |
| [Done](#done) | [已完成](#%E5%B7%B2%E5%AE%8C%E6%88%90) |
| [Todo](#todo) | [待做](#%E5%BE%85%E5%81%9A) |
| [Abandoned](#abandoned) | [遗弃](#%E9%81%97%E5%BC%83) |
| [Troubleshooting](#troubleshooting) | [常见问题](#%E5%B8%B8%E8%A7%81%E9%97%AE%E9%A2%98) |
| [Design notes](#design-notes) | [设计取舍](#%E8%AE%BE%E8%AE%A1%E5%8F%96%E8%88%8D) |
| [Credits](#credits) | [致谢](#%E8%87%B4%E8%B0%A2) |

---

## What it is

```
OpenTUI (TUI)        Android app        OpenCode Rune (desktop)   ← three client edges
        \                 |                 /
         \       opencode v2 HTTP/SSE     /
                      antex (this repo, one binary — the "shim")
                              |
                        ante-sdk / `ante serve --stdio`
                              |
                   Ante (installed by you: official script, `ante update`)
```

Ante is **not** vendored here and needs no special build — install yours, upgrade it as you like.
The only coupling is the protocol. If Ante changes it, the fix is usually a bump of the
`ante-sdk` version in `Cargo.toml` plus `cargo build`.

## 这是什么

```
OpenTUI（TUI）        Android App        OpenCode Rune（桌面）   ← 三个客户端边缘
        \                 |                 /
         \       opencode v2 HTTP/SSE     /
                  antex（本仓库一个二进制，协议「垫片」）
                              |
                        ante-sdk / `ante serve --stdio`
                              |
                   Ante（你自己装的：官方脚本装、`ante update` 升级）
```

**Ante 不在本仓库里，也不用管它**——你装你的、它更它的，垫片按它的协议趴在上面。
唯一耦合点是协议：若 Ante 升级改了协议，通常只动 `Cargo.toml` 里的 `ante-sdk` 版本 + `cargo build`。

## Multi-client architecture

The shim is one state owner with three client edges: OpenTUI, Android, and Rune. **`core` owns every shared
session, turn, transcript, inbox, approval and event; `adapters/*` only translate the wire
shape and launch the client.** A client can be deleted without touching the other two.

```text
                         +--------------------------------------+
                         |               clients                |
                         |    OpenTUI        Android      Rune  |
                         +------+--------------+----------+-----+
                                |              |          |
                             HTTP/SSE       HTTP/SSE   HTTP/SSE
                                |              |          |
                         +------v--------------v----------v-----+
                         |            adapters/*                |
                         |  tui / android / rune                |
                         |  wire shape · launch · capability    |
                         |  stateless: no session or queue copy |
                         +------------------+-------------------+
                                            |
                                     core commands
                                            |
                         +------------------v-------------------+
                         |                core                  |
                         |  session · turn · transcript         |
                         |  inbox · approval · event bus        |
                         |  delivery ledger · runtime registry  |
                         |  the only owner of shared state      |
                         +------------------+-------------------+
                                            |
                                     Op / Evt
                                            |
                         +------------------v-------------------+
                         |             ante/ driver             |
                         |  connect · pump · runtime · repair   |
                         +------------------+-------------------+
                                            |
                                         stdio
                                            |
                         +------------------v-------------------+
                         |         ante serve --stdio           |
                         |  one child per live session runtime  |
                         +--------------------------------------+
```

```text
request:  client -> adapter -> core -> ante/ driver -> ante serve --stdio
events:   ante serve --stdio -> ante/ driver -> core -> event bus
                            -> adapter -> SSE -> subscribed clients
```

- **`core`** is the only place that owns shared state. It knows no client name and no wire route.
- **`adapters/*`** are stateless edge translators: wire DTOs, client launch and capability
  declaration. They never keep a second session, queue or transcript.
- **`features/*`** hold optional opencode features (`fs/read`, `vcs`, `worktree`, `pty`,
  `artifacts`). They are exposed by capability; any shared state they create is still owned by
  `core`.
- **`protocol/`** holds the shared opencode v2 DTOs and event projection used by all clients.

Deleting one adapter means deleting its directory, its registration line and its contract
fixture. Core tests stay green and the other clients are unchanged.

Ante is not an HTTP upstream: the SDK spawns `ante serve --stdio`, and the driver speaks
`Op` / `Evt` over stdio. One child runs per live session runtime.

Rune is the third edge: it connects through its own `Settings → Servers → Add server`. There
is no launcher; Rune keeps its local opencode sidecar and antex as separate servers, so a
launcher that forced `--no-local-server` would break using both at once. Rune gets Review,
Terminal and Open file from the same `/api/vcs*`, persistent-PTY and `/api/fs/*` routes.

The tree is still `src/main.rs`-centric while the split lands; **new client-specific code goes
in `adapters/*`**, and new shared behavior goes in `core` — never `if rune` / `if android` in
the core.

同一套状态核心，OpenTUI、Android、Rune 三个客户端只是边缘适配器。**共享的会话、回合、转录、收件箱、审批和事件
只有 `core` 一份；`adapters/*` 只做 wire 翻译和启动，不持有第二份状态。**删掉一个客户端
不应该动到另外两个，也不应该让 core 测试变红。

- 请求上行：`client -> adapter -> core -> ante/ driver -> ante serve --stdio`
- 事件下行：`ante serve --stdio -> ante/ driver -> core -> event bus -> adapter -> SSE -> client`
- 允许的差异只有四类：wire 形状、capability、启动方式、纯 UI。
- 客户端专属功能只允许是 opencode 功能，放 `features/*`，用 capability 暴露；它产生的
  共享状态仍归 `core`。
- 删除验收：删掉一个 adapter 的目录、注册行和契约 fixture，core 测试全绿，另外两个客户端
  行为不变。

当前 `src/main.rs` 仍是主要落点；新的客户端专属代码直接进 `adapters/*`，新的共享行为进
`core`，不要在核心层写 `if rune` / `if android`。

---

## Features

Everything you see is real data translated from Ante's event stream — nothing is simulated.
Per-feature implementation notes and verification steps live in [`docs/implementation.md`](docs/implementation.md).

| Feature | Notes |
| --- | --- |
| **Real data stream** | Startup, prompt delivery, streaming text, reasoning, tool calls, approvals and failures all come from live Ante events |
| **Sessions** | List, resume, continue after resume, delete (`Ctrl+D` twice — deletes Ante's own archive directory). Opening a session **rebuilds the full transcript from its `events.jsonl`** |
| **Session ids** | One public id per conversation: the client id → Ante archive id pair is indexed in `~/.ante/sessions/client_ids.json` (0600) and copied to `client_id.txt` beside the archive. The list, `GET /api/session/{id}` and push use it; the JSON is hand-editable |
| **Auto-compaction** | Ante compacts at `compact_at` (default 90% of `context_limit`); the shim mirrors `CompactStart` / `CompactEnd` to both clients and labels the row `manual` only for a client `/compact`. The shim never starts compaction on its own |
| **Concurrent sessions** | Each live session owns an `ante serve --stdio`; the default cap is 8 (`ANTEX_MAX_RUNTIMES`), idle runtimes are reclaimed after 30 minutes (`ANTEX_RUNTIME_IDLE_SECS`), and a prompt returns 429 when every runtime is busy |
| **Steering & queueing** (`Ctrl+S`) | Insert a queued message into the running turn, marked with an italic `Pending...`. Delivery is judged at Ante's real boundary — *accepted* is not *read*; the next step starting is |
| **Throughput** (`· N tok/s`) | Per-step average. The client computes `Σ(output+reasoning) ÷ Σ(streamed−created)`, and Ante never records "when the first token arrived", so both timestamps are derived by the shim |
| **Effort levels** (`/variants`, `/thinking`, `/effort`) | opencode's variant picker *is* Ante's effort. The list reports what Ante is actually running — unsupported levels are rounded down |
| **Provider sign-in** (`/connect`) | Ante's provider login translated into opencode's integration API. ChatGPT runs Codex OAuth inside the shim; Antix delegates to `ante auth login antix`; Anthropic subscription reports "not implemented" rather than pretending |
| **Model / provider list** | Fed from `ante catalog`'s merged catalog, filtered to providers that actually have credentials — the same rule Ante's own `/providers` uses |
| **Quota sidebar** (`▼ Quota`) | DeepSeek balance, Command Code 5h/W/M + balance, ChatGPT subscription windows, OpenCode Go usage. Only providers with working credentials appear; `Unavailable` is reserved for real failures |
| **Todos** (`▼ Todo`) | The sidebar list is derived from Ante's `TodoWrite` tool calls. Requires `include_tools: ["TodoWrite"]` at session start — Ante 0.3 does not offer it by default, and `SessionUpdate`/`ResumeSession` cannot add it, so **existing sessions must be reopened** |
| **Image paste** | Paste and send. Ante caps at ≈240KB base64 / ≈170KB raw; the shim compresses to ≤160KB and says so when it cannot |
| **Reconnect** | Backoff reconnect, honest `/api/health` (per-runtime aggregate), one transcript notice, queued messages survive the gap, and a reconnecting SSE client replays from a 1024-frame `Last-Event-ID` ring. Sessions whose turn was killed mid-flight are repaired (`src/repair.rs`) so you can keep talking |
| **Terminal is never held hostage** | Catchable signals are forwarded to the client, which restores raw mode. On Linux the client is bound with `PR_SET_PDEATHSIG`, so even `SIGKILL` is survivable (macOS lacks this mechanism and can still orphan) |
| **Common commands** | `/compact`, `/rename`, `/copy`, `/export`, `/stats`, `/skills` — all backed by real Ante data |
| **Interactions** | Model picker, `shift+tab` permission mode, `@` file completion, Herdr status reporting, full boot API. Multi-tab is temporarily disabled (`tabs.mode = "off"`) |
| **Phone client** | The official OpenCode Android app pairs over QR and shares the same live session: prompts, approvals, AskUser forms, attachments, session folders. Token auth; no antex account, and prompts go straight to your machine. Push notifications use OpenCode's official end-to-end encrypted relay. Verified on a Pixel 9 Pro XL / Android 17 |
| **Rune desktop** | Add antex in `Settings → Servers → Add server`; Review, Terminal, Open file and image paste use the real routes. Rune keeps its own local opencode sidecar; Browser is not supported |

| **Phone notifications** | Finished turns, permission requests and AskUser questions can notify the official Android app. Permission notifications reply Allow / Deny, plus Always when the server can name the save scope. Per-device and per-session `all` / `attention` / `none` levels, per-device and global pauses; the relay only sees an AES-256-GCM box |
| **Undo / redo** (`/undo`, `/redo`) | Wired to `Op::RewindSession`. Ante really rewrites its own `events.jsonl` and `meta.json` — this is not a UI overlay. Ante only rewinds an input **this** connection sent; a resumed conversation's earlier turns answer `out of reach` |
| **`!` commands** | Run a shell command from the composer; output and exit code land in the transcript. Backed by `Op::ShellInput`, one request per `ShellOutput` |
| **MCP servers** (`/mcps`) | Configured in `~/.ante/settings.json` (`mcp_servers`), empty until the first prompt, and **cannot be started/stopped from the UI** — Ante has no runtime switch |
| **Subagent progress** | While an `Agent` call runs, the block shows the last line the subagent said, fed by Ante's live `Evt::ToolUpdate`. The line stays after the call ends — a fast subagent emits it and its result in the same tick |
| **No fake doors** | TUI entries Ante cannot back (LSP, subagent sessions) are removed rather than left as dead entries; Rune's VCS and Terminal panels use the real `/api/vcs*` and persistent-PTY routes |

## Mobile / 手机

antex 新增远程手机连接：官方 OpenCode Android App（`ai.opencode.mobilecode`）可以连接同一个常驻 `42100` server，和 TUI 共用同一条 live Ante 会话。手机端支持发消息、流式输出、工具审批、AskUser、附件和会话目录；二维码配对，token 持久化，直连 LAN / Tailscale / ZeroTier，提示词不经过 antex 账号或中转。推送通知走 OpenCode 官方 relay，内容由手机公钥做端到端加密。

```sh
antex                    # TUI client; starts/attaches to the 42100 service
# in the TUI: /pair      # show the pairing QR for the Android app
antex pair --origin http://<host>:42100   # or print links/QR from the CLI
```

TUI 和手机打开同一条会话时实时同步；完整设置、网络、安全和限制见 [`docs/mobile.md`](docs/mobile.md) 与 [Android client](#android-client)。

## Privacy and telemetry

**antex has telemetry disabled: it sends none of its own and forces OTLP export off in every Ante child.**

Every Ante child the shim spawns — `ante serve --stdio`, `ante catalog`, `ante auth`, `ante usage`, and
version probes — is started with `ANTE_TELEMETRY=off`, so an inherited `ANTE_TELEMETRY=on` cannot
re-enable Ante's OTLP metrics or application logs. The shim sends no telemetry containing usage analytics,
crash reports, or session content.

The bundled opencode TUI has its own OTLP export, but only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set;
antex never sets it. Running `ante` directly is outside the shim's control — set `ANTE_TELEMETRY=off`
yourself. `ante rage` is a manual, redacted bug-report bundle, not automatic telemetry.

## 功能

界面里看到的每一条都是真数据，不是模拟。逐条实现细节与验证法见 [`docs/implementation.md`](docs/implementation.md)。

| 功能 | 说明 |
| --- | --- |
| **真数据流** | 起界、提示词送达、流式文本、推理、工具调用、审批、失败可见——全由垫片喂 Ante 的真事件 |
| **会话** | 列表、恢复、恢复后继续、删除（`Ctrl+D` 两下，删的是 Ante 自己的存档目录）；**打开一条会话即从它的 `events.jsonl` 重建整份记录** |
| **会话 id** | 一条对话只报一个公开 id：客户端 id → Ante 存档 id 的映射写在 `~/.ante/sessions/client_ids.json`（0600），并在存档目录的 `client_id.txt` 留副本。列表、`GET /api/session/{id}` 和推送都用它；JSON 可手工修复 |
| **自动压缩** | Ante 按 `compact_at`（默认上下文的 90%）自动压缩；垫片把 `CompactStart` / `CompactEnd` 镜像给两端，只有客户端主动 `/compact` 才标 `manual`。垫片不自己发起压缩 |
| **并发会话** | 每个活跃会话有自己的 `ante serve --stdio`；默认上限 8（`ANTEX_MAX_RUNTIMES`），空闲 30 分钟回收（`ANTEX_RUNTIME_IDLE_SECS`），全忙时新 prompt 返回 429 |
| **插嘴与排队**（`Ctrl+S`） | 把排队消息插进正在跑的回合，带斜体 `Pending...` 角标。送到时机按 Ante 的真实边界判——**收下不算，下一个 step 开始才算模型读到** |
| **输出速率**（`· N tok/s`） | 每步行尾的均值。客户端算式是 `Σ(output+reasoning) ÷ Σ(streamed−created)`，而 Ante 从不落盘「第一个 token 何时到」，两个时刻都由垫片反推 |
| **思考档位**（`/variants`，别名 `/thinking`、`/effort`） | opencode 的档位选择器就是 Ante 的 effort。列表回报的是 Ante 实际在跑的档位——provider 支持不了会被它向下取整 |
| **供应商登录**（`/connect`） | Ante 的供应商登录翻译成 opencode 的 integration 接口。ChatGPT 由垫片自己跑 Codex OAuth；Antix 交给 `ante auth login antix`；Anthropic 订阅明确报「还没实现」 |
| **模型 / 供应商列表** | 读 `ante catalog` 的合并目录，再筛掉没凭证的——与 Ante 自己的 `/providers` 同一口径 |
| **侧栏额度面板**（`▼ Quota`） | DeepSeek 余额、Command Code 的 5h/W/M + 余额、ChatGPT 订阅窗口、OpenCode Go 用量。**配过凭据、且订阅可用**的才出现；`Unavailable` 只留给真故障 |
| **待办**（`▼ Todo`） | 数据就是 Ante 的 `TodoWrite` 工具调用。新建会话时 `StartSession.include_tools` 要 **`TodoWrite`**——Ante 0.3 默认工具集里没有它，而 `SessionUpdate`/`ResumeSession` 都带不了这个参数，**所以旧会话要重开才有** |
| **贴图** | 粘贴即发。Ante 侧硬上限 ≈240KB base64（≈170KB 原文件），垫片先压到 160KB 以内，压不下就明说 |
| **断线重连** | 退避重连 + `/api/health` 按 runtime 聚合说真话 + 转录里一行说明，掉线期间排队的消息不丢；SSE 客户端带 `Last-Event-ID` 重连时从 1024 帧环形缓冲增量补发。**回合没跑完就被杀掉的会话照样接着聊**（`src/repair.rs` 补 `meta.json`/`dialog.json`） |
| **终端不会被占住** | 一体化模式下垫片或客户端死掉，终端都会回到可用 shell。可捕获信号由垫片转给客户端；Linux 上另用 `PR_SET_PDEATHSIG` 兜住 `SIGKILL`（**macOS 没有这个机制，仍会留孤儿**） |
| **常用命令** | `/compact`、`/rename`、`/copy`、`/export`、`/stats`、`/skills`——全部有真接口 |
| **交互** | 模型选择、`shift+tab` 权限模式、`@` 文件补全、Herdr 状态上报、boot 接口全套。多标签**临时**关掉（`tabs.mode = "off"`） |
| **手机客户端** | 官方 OpenCode Android App 扫码配对，共用同一条 live 会话：发消息、审批、AskUser、附件、会话目录。token 鉴权；无 antex 账号，提示词直达你的机器；推送通知走 OpenCode 官方 relay，端到端加密。已在 Pixel 9 Pro XL / Android 17 实测 |
| **Rune 桌面端** | 在 `Settings → Servers → Add server` 里加 antex；Review、Terminal、Open file、图片粘贴走真实路由。Rune 保留自己的本地 opencode sidecar；Browser 暂不支持 |
| **手机通知** | 回合完成、工具审批、AskUser 问题可通知官方 Android App。审批通知可直接 Allow / Deny；服务端能给出保存范围时还有 Always。设备级/会话级 `all` / `attention` / `none`，设备级与全局暂停；relay 只看到 AES-256-GCM 密文 |
| **回溯**（`/undo`、`/redo`） | 接到 Ante 的 `Op::RewindSession`。**Ante 会改写自己的 `events.jsonl` 与 `meta.json`**，不是前端遮一层。Ante 只能回溯**本连接自己发过**的输入；恢复旧会话后再撤回更早的回合会被 Ante 拒绝（`out of reach`） |
| **`!` 命令** | composer 里 `!cmd` 直接跑 shell，输出与退出码进转录，走 `Op::ShellInput`，一个请求换一个 `ShellOutput` |
| **MCP 服务器**（`/mcps`） | 配在 `~/.ante/settings.json` 的 `mcp_servers`，**第一个提示词之前列表是空的**，面板里**不能启停**——Ante 没有运行时开关 |
| **子代理进度** | `Agent` 调用跑的时候，块里显示子代理说的最后一句，数据来自 Ante 的 `Evt::ToolUpdate`。**跑完那行也留着**——快子代理在同一 tick 里发完它和结果 |
| **不装样子** | Ante 没有的概念（LSP、VCS、终端、子代理会话）从界面里摘掉，而不是留个点了没反应的入口 |

## 隐私与遥测

**antex 已禁止遥测：自身不发，且强制关闭所有 Ante 子进程的 OTLP 导出。**

垫片 spawn 的每个 Ante 子进程——`ante serve --stdio`、`ante catalog`、`ante auth`、`ante usage` 和
版本探测——都带 `ANTE_TELEMETRY=off`，所以调用环境里的 `ANTE_TELEMETRY=on` 不能把 Ante 的 OTLP
metrics 或应用日志重新打开。垫片不向任何遥测端点发送使用统计、崩溃报告或会话内容。

自编 opencode TUI 有自己的 OTLP 导出，但只在设了 `OTEL_EXPORTER_OTLP_ENDPOINT` 时启用；antex 从不设
这个变量。直接运行 `ante` 不在垫片控制范围内——请自己设 `ANTE_TELEMETRY=off`。`ante rage` 是手动、
脱敏的 bug 报告包，不是自动遥测。

---

## Requirements

| | Requirement |
| --- | --- |
| **Ante** | Installed separately — official script puts it at `~/.ante/bin/ante`; upgrade with `ante update`. `antex` refuses to start without it |
| **OS** | Arch Linux (x86_64) or macOS on Apple Silicon |
| **Terminal** | Any terminal that supports 256 colours. Image preview needs the kitty graphics protocol (Ghostty and Omarchy do) |
| **Rust** | 1.99.1 with `edition = "2024"` — **only needed to build from source** |

## 环境要求

| | 要求 |
| --- | --- |
| **Ante** | 需自行安装——官方脚本装到 `~/.ante/bin/ante`，`ante update` 升级。找不到 `ante` 时 `antex` 直接报错退出 |
| **系统** | Arch Linux（x86_64）或 macOS（Apple Silicon） |
| **终端** | 支持 256 色即可。图片预览需要 kitty 图形协议（Ghostty、Omarchy 支持） |
| **Rust** | 1.99.1，`edition = "2024"`——**只在手动编译时需要** |

---

## Installation

### One-line install (latest stable)

```sh
curl -fsSL https://raw.githubusercontent.com/jianlongliu/antex/master/script/install.sh | bash
```

The script detects Arch Linux x86_64 or macOS Apple Silicon, reads the latest stable release, verifies `SHA256SUMS`, and installs it. It never picks a prerelease. Source: [`script/install.sh`](script/install.sh). Install Ante first.

Prefer a specific version? Use the manual steps below.

### Arch Linux

Download the package from [Releases](https://github.com/jianlongliu/antex/releases) and install it:

```sh
pkexec pacman -U antex-<version>-1-x86_64.pkg.tar.zst
```

This installs `antex` and `antex-tui` into `/usr/bin`.

### macOS (Apple Silicon)

```sh
curl -LO https://github.com/jianlongliu/antex/releases/download/v<version>/antex-<version>-macos-arm64.tar.gz
tar -xzf antex-<version>-macos-arm64.tar.gz
install -m 755 antex-<version>-macos-arm64/bin/antex antex-<version>-macos-arm64/bin/antex-tui ~/.local/bin/
xattr -c ~/.local/bin/antex          # macOS may SIGKILL a copied binary otherwise
```

`~/.local/bin` is not on `PATH` by default on macOS — either add it or call `~/.local/bin/antex` directly.

Folder-access grants (Documents, Desktop, Downloads) are bound to the binary's code signature. CI builds are ad-hoc signed, so every upgrade counts as a new program and macOS asks again. With a local code-signing identity, re-sign after installing and the designated requirement stays stable across upgrades:

```sh
codesign --force --sign '<identity>' --identifier dev.jianl.antex ~/.local/bin/antex
```

`script/install.sh` re-signs automatically when `ANTEX_SIGN_IDENTITY` is set.

### From source

See [Building from source](#building-from-source).

## 安装

### 一键安装（自动取最新正式版）

```sh
curl -fsSL https://raw.githubusercontent.com/jianlongliu/antex/master/script/install.sh | bash
```

脚本自动识别 Arch Linux x86_64 / macOS Apple Silicon，读取最新正式版，校验 `SHA256SUMS` 后安装；不会选中预览版。源码见 [`script/install.sh`](script/install.sh)。需要先装好 Ante。

要指定版本？用下面的手动步骤。

### Arch Linux

从 [Releases](https://github.com/jianlongliu/antex/releases) 取包安装：

```sh
pkexec pacman -U antex-<版本>-1-x86_64.pkg.tar.zst
```

包装到 `/usr/bin`，含 `antex`、`antex-tui` 两个文件。

### macOS（Apple Silicon）

```sh
curl -LO https://github.com/jianlongliu/antex/releases/download/v<版本>/antex-<版本>-macos-arm64.tar.gz
tar -xzf antex-<版本>-macos-arm64.tar.gz
install -m 755 antex-<版本>-macos-arm64/bin/antex antex-<版本>-macos-arm64/bin/antex-tui ~/.local/bin/
xattr -c ~/.local/bin/antex          # 不清理的话 macOS 可能直接 SIGKILL 掉拷贝过的二进制
```

macOS 默认 `PATH` 不含 `~/.local/bin`——要么加进去，要么直接写全路径 `~/.local/bin/antex`。

「文稿 / 桌面 / 下载」的访问授权绑在二进制的代码签名上。CI 产物是 adhoc 签名，每升一次级都会被系统当成新程序、重新询问。本机若有自己的代码签名身份，装完重签一次，designated requirement 就不会随版本变化：

```sh
codesign --force --sign '<身份>' --identifier dev.jianl.antex ~/.local/bin/antex
```

`script/install.sh` 在设置了 `ANTEX_SIGN_IDENTITY` 时会自动重签。

### 从源码

见[手动编译](#%E6%89%8B%E5%8A%A8%E7%BC%96%E8%AF%91)。

---

## Usage

With no arguments, `antex` uses the persistent server on `42100`: it starts the packaged user service if needed, then opens the TUI against it. The TUI is only a client; exiting it leaves the service (and the phone connection) alive. If no user service is available, it falls back to a temporary local shim:

```sh
antex
```

Or run the pieces explicitly:

```sh
antex serve 41999                             # terminal A: temporary shim, stays in foreground
antex-tui --server http://127.0.0.1:41999     # terminal B: the client
```

| Flag / variable | Meaning |
| --- | --- |
| `antex PORT` | Explicit port: run the temporary one-command shim on `PORT` instead of attaching to the persistent service |
| `antex --session <id> [PORT]` | Resume that session by id (the id the session list shows), instead of the directory's last one |
| `antex --continue [PORT]` | Resume the directory's last session (`-c`) |
| `antex --prompt <text> [PORT]` | Start the TUI with a first prompt, submitted automatically once the model is ready; combine with `--session`/`--continue` to send it into that session |
| `antex serve [PORT]` | Serve only; do not start the TUI |
| `antex pair [PORT]` | Ask a running serve for a fresh pairing link/QR (default port `42100`) |
| `antex -v` / `--version` | Print shim, backend and client versions |
| `antex -h` / `--help` | Usage |
| `ANTE_BIN` | Path to the `ante` binary (default: `$PATH`, then `~/.ante/bin/ante`) |
| `ANTEX_CLIENT` | Client to run (default: `~/.local/bin/antex-tui`; an upstream `opencode` is only a fallback) |

- **One persistent server, not one per TUI.** The systemd user service owns the live session; the TUI and phone attach to it. An explicit `antex PORT` still starts an independent temporary shim, with the old auto-increment-if-busy behaviour.
- **Logs.** The TUI wrapper writes `/tmp/antex.log` (`$TMPDIR/antex.log` on macOS) because stdout would scribble over the TUI. `serve` mode logs to stdout.
- **Startup self-check.** Without `ante` the shim exits rather than leaving a TUI that swallows messages.
  If `ante --version` and the compiled-in `ante-sdk` disagree on the *version series* (first two
  components, e.g. `0.3.x`), it writes a warning to the log — Ante and its SDK have never shipped in
  lockstep, so comparing full versions would warn on every launch. The check never prints to the
  terminal; the TUI owns it next.
- **Remote use needs a tty:** `ssh -t <host> '~/.local/bin/antex'`.

### Android client

The official Android app (`ai.opencode.mobilecode`) speaks the same v2 HTTP/SSE API, so it can use the shim without client changes. The packaged persistent service on `42100` is the phone endpoint:

```sh
systemctl --user daemon-reload
systemctl --user enable --now antex.service
journalctl --user -u antex -n 12 --no-pager   # startup pairing links
```

`loginctl enable-linger "$USER"` keeps it running after logout; otherwise it follows the login session. Manage it with `systemctl --user status|restart|stop|disable --now antex.service`. For a source install, copy `packaging/antex.service` to `~/.config/systemd/user/antex.service` first.

Ask the running service for a fresh link and terminal QR (the QR carries `{"code","urls"}`, the same shape the official app scans):

```sh
antex pair              # packaged service, port 42100
antex pair 41999        # a manually started serve
antex pair --origin http://<host>:42100   # QR/links for one address only
```

`ANTEX_PAIR_URL=https://<host>` points `antex pair` at a different base URL; `ANTEX_PAIR_ORIGIN` (comma-separated) sets the QR addresses when `--origin` is not given. The TUI's `/pair` command calls the same `POST /api/pair` route; `antex pair` is its CLI equivalent.

The shim prints one pairing URL for each reachable LAN/overlay address. Paste one into the app (Add Server → paste pairing link), or enter the address manually and use the token from `$ANTE_HOME/.antex-pairing.json` as the password. A code is single-use and expires after ten minutes; the token survives restarts. `ANTEX_TOKEN` sets a fixed token instead of pairing. Plain HTTP is accepted only on private/overlay networks; use HTTPS or a Tailscale Serve front end elsewhere.

Behind Tailscale Serve, keep the shim on loopback and advertise the HTTPS origin:

```sh
ANTEX_PAIRING=1 ANTEX_ADVERTISE_URL=https://<host>.ts.net antex serve 41999
tailscale serve --bg http://127.0.0.1:41999
```

A loopback request that carries `X-Forwarded-For`, `Forwarded`, `X-Real-IP` or `CF-Connecting-IP` is treated as proxied and refused unless `ANTEX_TRUST_PROXY=1` (or a valid token is supplied). Set that only when a trusted proxy — Cloudflare Access, Tailscale Serve, an SSH tunnel — is the actual boundary.

Limitations: in-session `/cd`, background shells, server media references and slash commands other than `/compact` are unsupported; `/fork` works for the current conversation or a boundary sent by this process. AskUser forms, permissions, session folders and file uploads (`$TMPDIR/uploads`) work. Sessions are independent: each has its own Ante connection, so the TUI and phone can stay on different sessions and run them concurrently. The session list reports one public id per conversation (the client id when known, otherwise Ante's archive id), backed by `~/.ante/sessions/client_ids.json` and the archive's `client_id.txt`; the JSON is hand-editable, so both clients address the same conversation.

### Rune desktop

OpenCode Rune speaks the same v2 HTTP/SSE API. antex does not launch it: install Rune yourself, then add the shim as a second server. Upstream latest dev builds are expected to work; the matrix below was verified on `0.0.0-dev-588`.

- Repo: [anomalyco/opencode-rune](https://github.com/anomalyco/opencode-rune) · Downloads: [Releases](https://github.com/anomalyco/opencode-rune/releases).

- `Settings → Servers → Add server`: address `http://<host>:42100`, username `opencode`, password from pairing or `ANTEX_TOKEN`.
- Keep Rune's local opencode sidecar if you want both; the shim is just another server.
- **Arch:** the package only installs `antex` and `antex-tui`. Download Rune separately from [opencode-rune Releases](https://github.com/anomalyco/opencode-rune/releases) (AppImage/DEB/RPM), then add antex as a server.
- Review, Terminal, Open file and image paste use the real `/api/vcs*`, persistent-PTY, `/api/fs/*` and `/api/model` routes. Browser is not supported.
- No `antex-rune` launcher; local and remote use the same Add server flow. Full matrix: [`docs/rune.md`](docs/rune.md).

## 使用

无参数直接复用 `42100` 的常驻服务：需要时自动启用包的 systemd user unit，然后把 TUI 当客户端连上去；TUI 退出不会停服务，手机连接也不断。没有可用的用户服务时才回落到本地临时 shim：

```sh
antex
```

想显式分开：

```sh
antex serve 41999                             # 终端 A：临时垫片，留在前台
antex-tui --server http://127.0.0.1:41999     # 终端 B：客户端
```

| 参数 / 变量 | 含义 |
| --- | --- |
| `antex PORT` | 显式端口：起临时一体化 shim，不 attach 常驻服务 |
| `antex --session <id> [PORT]` | 按会话 id 直接恢复（id 就是会话列表里显示的那个），而不是目录里最后一个 |
| `antex --continue [PORT]` | 恢复当前目录最后一个会话（`-c`） |
| `antex --prompt <文本> [PORT]` | 给 TUI 一条首条消息，模型就绪后自动提交；可和 `--session`/`--continue` 组合，发进那个会话 |
| `antex serve [PORT]` | 只起服务，不进 TUI |
| `antex pair [PORT]` | 向运行中的 serve 要一张新配对链接/二维码（默认 `42100`） |
| `antex -v` / `--version` | 打印垫片、后端、客户端三方版本 |
| `antex -h` / `--help` | 用法 |
| `ANTE_BIN` | 指定 `ante` 可执行文件（默认 `$PATH`，再退到 `~/.ante/bin/ante`） |
| `ANTEX_CLIENT` | 指定客户端（默认 `~/.local/bin/antex-tui`；上游 `opencode` 只是回退） |

- **一个常驻 server，不是每个 TUI 一个。** systemd user service 持有 live 会话，TUI 和手机都 attach；显式 `antex PORT` 仍会起独立临时 shim（端口被占时仍自动顺延）。
- **日志。** TUI wrapper 写 `/tmp/antex.log`（macOS 是 `$TMPDIR/antex.log`），写 stdout 会糊在 TUI 上；`serve` 模式仍打在 stdout。
- **启动自检。** 找不到 `ante` 直接退出，不留一个「消息全石沉大海」的 TUI。`ante --version` 与编进二进制的 `ante-sdk` **不在同一版本系列**（前两段，如 `0.3.x`）才在日志里写一行警告——Ante 与它发的 sdk 从来不同步，比全等会每次启动都误报。自检结果只进日志，不打印到终端。
- **远程使用要带 `-t`**（TUI 要 tty）：`ssh -t <主机> '~/.local/bin/antex'`。

### Android 客户端

官方 Android App（`ai.opencode.mobilecode`）走同一套 v2 HTTP/SSE 协议，不需要改客户端。包里的常驻服务 `42100` 就是手机端点：

```sh
systemctl --user daemon-reload
systemctl --user enable --now antex.service
journalctl --user -u antex -n 12 --no-pager   # 启动时的配对链接
```

`loginctl enable-linger "$USER"` 可让它在登出后继续跑；不设就跟随登录会话。日常管理：`systemctl --user status|restart|stop|disable --now antex.service`。从源码安装则先把 `packaging/antex.service` 复制到 `~/.config/systemd/user/antex.service`。

向运行中的服务要一张新的链接和二维码（二维码内容是官方向量的 `{"code","urls"}`，App 直接扫）：

```sh
antex pair              # 包里的服务，端口 42100
antex pair 41999        # 手动起的 serve
antex pair --origin http://<host>:42100   # 只把这一条放进链接/二维码
```

`ANTEX_PAIR_URL=https://<host>` 可让 `antex pair` 连别的地址；`--origin` 省略时用 `ANTEX_PAIR_ORIGIN`（逗号分隔）选 QR 里的地址。TUI 里的 `/pair` 走同一条 `POST /api/pair`，`antex pair` 是命令行等价物。

启动时会为每个可达的局域网/ Overlay 地址打印一条配对链接。在 App 的 Add Server 里粘贴任意一条，或手动填地址、把 `$ANTE_HOME/.antex-pairing.json` 里的 token 当密码。配对码单次有效、十分钟过期；token 重启后复用。想用固定 token 就设 `ANTEX_TOKEN`，不启用配对。明文 HTTP 只允许私网/Overlay 地址；公网入口请用 HTTPS 或 Tailscale Serve。

走 Tailscale Serve 时，让垫片留在回环地址，只对外宣告 HTTPS origin：

```sh
ANTEX_PAIRING=1 ANTEX_ADVERTISE_URL=https://<host>.ts.net antex serve 41999
tailscale serve --bg http://127.0.0.1:41999
```

回环请求如果带 `X-Forwarded-For`、`Forwarded`、`X-Real-IP` 或 `CF-Connecting-IP`，会被当代理流量拒绝，除非设 `ANTEX_TRUST_PROXY=1` 或提供有效 token。只有可信代理（Cloudflare Access、Tailscale Serve、SSH 隧道）确实是入口时才开这个开关。

限制：会话内 `/cd`、后台 shell、服务端 media 引用、除 `/compact` 外的 slash 命令不支持；`/fork` 只支持当前会话或本进程发送过的边界。AskUser 表单、审批、会话目录和附件上传（`$TMPDIR/uploads`）可用。每个会话有独立的 Ante 连接，TUI 和手机可以停在不同会话上并发跑；会话列表对一条对话只报一个公开 id（知道客户端 id 就用它，否则用 Ante 存档 id），映射存在 `~/.ante/sessions/client_ids.json`，存档目录的 `client_id.txt` 是副本；JSON 可手工修复，两端因此指向同一条会话。

### Rune 桌面端

OpenCode Rune 说同一套 v2 HTTP/SSE 协议。antex 不负责启动它：自己装 Rune，再把垫片当成第二台 server。一般以上游最新 dev 构建为准；下面矩阵在 `0.0.0-dev-588` 实测。

- 仓库：[anomalyco/opencode-rune](https://github.com/anomalyco/opencode-rune) · 下载：[Releases](https://github.com/anomalyco/opencode-rune/releases)。

- `Settings → Servers → Add server`：地址 `http://<host>:42100`，用户名 `opencode`，密码用配对 token 或 `ANTEX_TOKEN`。
- 想同时用 Rune 本地 opencode 和 antex，就保留它的 sidecar；两者是并列 server。
- **Arch：** 包只装 `antex`、`antex-tui`。Rune 本体从 [opencode-rune Releases](https://github.com/anomalyco/opencode-rune/releases) 自己下载（AppImage/DEB/RPM），再把它加成 server。
- Review、Terminal、Open file、图片粘贴分别走真实的 `/api/vcs*`、persistent-PTY、`/api/fs/*` 和 `/api/model`；Browser 暂不支持。
- 没有 `antex-rune` 启动器；本机和远程都走 Add server。完整矩阵见 [`docs/rune.md`](docs/rune.md)。

---

## Updating

```sh
# Arch
pkexec pacman -U antex-<new-version>-1-x86_64.pkg.tar.zst

# macOS
curl -LO https://github.com/jianlongliu/antex/releases/download/v<new-version>/antex-<new-version>-macos-arm64.tar.gz
tar -xzf antex-<new-version>-macos-arm64.tar.gz
install -m 755 antex-<new-version>-macos-arm64/bin/antex antex-<new-version>-macos-arm64/bin/antex-tui ~/.local/bin/
xattr -c ~/.local/bin/antex
```

An already-running `antex` keeps the old binary — **restart it** to pick up a new one. If you sign locally, re-sign after installing (see [macOS install](#macos-apple-silicon)).

### Release channels

Versions are always `date + same-day sequence`; the channel is the suffix:

| Version | Channel | Release flag |
| --- | --- | --- |
| `2026.11.02` | stable | latest |
| `2026.11.02rc1` | preview | prerelease |

- `2026.11.02rc1` < `2026.11.02rc2` < `2026.11.02` by Arch's `vercmp`, so upgrading from a preview to
  stable works normally. Two-digit preview numbers (`rc10`) also order correctly.
- A prerelease can never become "latest" on GitHub, so `/releases/latest` always points at stable.
- **Suffixes must be letters only.** `2026.11.02.rc.1` would be judged *newer* than `2026.11.02` because
  `vercmp` reads the dot as a new segment, and `pacman` would install a preview as an upgrade.
- Stable and preview share one `pkgver`; the tag must equal `v$pkgver` exactly (CI rejects mismatches).

## 更新

```sh
# Arch
pkexec pacman -U antex-<新版本>-1-x86_64.pkg.tar.zst

# macOS
curl -LO https://github.com/jianlongliu/antex/releases/download/v<新版本>/antex-<新版本>-macos-arm64.tar.gz
tar -xzf antex-<新版本>-macos-arm64.tar.gz
install -m 755 antex-<新版本>-macos-arm64/bin/antex antex-<新版本>-macos-arm64/bin/antex-tui ~/.local/bin/
xattr -c ~/.local/bin/antex
```

**在跑的 `antex` 不会自己换二进制**——装完要重开。本机签过名的，装完再重签一次（见 [macOS 安装](#macosapple-silicon)）。

### 两个通道

版本号一律是 `日期 + 当日序号`，通道由后缀区分：

| 版本号 | 通道 | Release 标记 |
| --- | --- | --- |
| `2026.11.02` | 正式 | latest |
| `2026.11.02rc1` | 预览 | prerelease |

- **升级关系天然成立**：`2026.11.02rc1` < `2026.11.02rc2` < `2026.11.02`（Arch `vercmp`），装过预览也能正常升到正式；两位数（`rc10`）同样正确。
- **正式版不会被预览顶掉**：GitHub 不允许 prerelease 成为 latest。
- **后缀只能用字母**（`rc`/`beta`/`alpha`/`pre`），**别加点**：`2026.11.02.rc.1` 会被 `vercmp` 判成比 `2026.11.02` 更新，`pacman` 就把预览当升级装上去。
- 正式与预览共用一个 `PKGBUILD` 的 `pkgver`，tag 必须逐字等于 `v$pkgver`（CI 会校验并拦下不一致的）。

---

## Uninstalling

```sh
# Arch
pkexec pacman -Rns antex

# macOS
rm -f ~/.local/bin/{antex,antex-tui}
```

Remove the log and any leftover state if you want a clean slate:

```sh
rm -f /tmp/antex.log                 # macOS: rm -f "$TMPDIR/antex.log"
```

**Your Ante data is untouched.** Sessions live in `~/.ante/sessions`, credentials in `~/.ante/auth`,
settings in `~/.ante/settings.json` — `antex` only reads and writes them through Ante's own formats.
Delete those only if you mean to remove Ante itself.

## 移除

```sh
# Arch
pkexec pacman -Rns antex

# macOS
rm -f ~/.local/bin/{antex,antex-tui}
```

想清干净就顺手删掉日志：

```sh
rm -f /tmp/antex.log                 # macOS: rm -f "$TMPDIR/antex.log"
```

**Ante 的数据一个没动。** 会话在 `~/.ante/sessions`、凭据在 `~/.ante/auth`、配置在 `~/.ante/settings.json`——`antex` 只是按 Ante 自己的格式读它们，不另起炉灶。除非你要卸掉 Ante 本身，否则别删这些。

---

## Building from source

### Dependencies

- Rust 1.99.1 (edition 2024)
- [Bun](https://bun.sh) 1.4.4 — only for building the client
- A C toolchain (the vendored client has native modules)

### Steps

```sh
git clone https://github.com/jianlongliu/antex.git
cd antex

# 1. Shim
cargo build --release
install -m 755 target/release/antex ~/.local/bin/antex

# 2. Client (patched opencode build, ~6 minutes)
./script/build-tui.sh
```

`script/build-tui.sh` links the build to `~/.local/bin/antex-tui`, which is what `antex` looks for by
default. The build output lands in `vendor/opencode/packages/cli/dist/cli-<os>-<arch>/bin/opencode`.

### Following upstream opencode

The client source lives in `vendor/opencode/` as a git subtree:

```sh
./script/upgrade-upstream.sh v2.3.0    # subtree pull + bun install + rebuild
```

Omit the argument to track upstream's default branch (`dev`). After a subtree pull, re-check the client
patches — they are listed in [`docs/client-patches.md`](docs/client-patches.md), and the merge conflicts
always look the same: upstream added new capability on the same lines.

## 手动编译

### 依赖

- Rust 1.99.1（edition 2024）
- [Bun](https://bun.sh) 1.4.4——只在编客户端时要用
- C 工具链（vendored 客户端带原生模块）

### 步骤

```sh
git clone https://github.com/jianlongliu/antex.git
cd antex

# 1. 垫片
cargo build --release
install -m 755 target/release/antex ~/.local/bin/antex

# 2. 客户端（打过补丁的 opencode 构建，约 6 分钟）
./script/build-tui.sh
```

`script/build-tui.sh` 会把产物软链到 `~/.local/bin/antex-tui`——那正是 `antex` 默认找的位置。产物落在
`vendor/opencode/packages/cli/dist/cli-<os>-<arch>/bin/opencode`。

### 跟上游 opencode

客户端源码以 git subtree 放在 `vendor/opencode/`：

```sh
./script/upgrade-upstream.sh v2.3.0    # 拉子树 + bun install + 重建
```

不给参数就跟上游默认分支（`dev`）。拉完要复核一遍客户端补丁——清单在
[`docs/client-patches.md`](docs/client-patches.md)，冲突形态每次都一样：**上游在同一处加了新能力**。

---

## Dependencies

### Toolchain

| Item | Version |
| --- | --- |
| rustc / cargo | **1.99.1** |
| edition | **2024** (the `let`-chain syntax needs it; reverting to 2021 will not compile) |

### Cargo crates (resolved versions from `Cargo.lock`)

| Crate | Version | Used for |
| --- | --- | --- |
| axum | 0.8.9 | HTTP routing and SSE |
| tokio | 1.53.1 | runtime |
| tokio-stream | 0.1.19 | broadcast → event stream (needs the `sync` feature) |
| serde | 1.0.229 | derive |
| serde_json | 1.0.151 | envelopes and event payloads |
| futures | 0.3.34 | stream plumbing |
| ante-sdk | 0.4.1 | the `Op`/`Evt` protocol; follows Ante's version series |
| reqwest | 0.12.28 | OAuth round-trips, quota fetching (rustls) |
| image | 0.25.10 | image compression |
| qrcode | 0.15.0 | terminal QR for `antex pair` |
| base64 | 0.22.1 | inline `data:` URLs |
| sha2 | 0.10.9 | attachment deduplication |
| chrono | 0.4.45 | RFC3339 timestamps in Ante's logs |

### External

| Item | Notes |
| --- | --- |
| Ante | **0.4.1** target, via `ante-sdk` **0.4.1** (published on crates.io). The startup self-check compares version series |
| opencode client | **2.4.3**, vendored from upstream tag `v2.4.3`, built with `script/build-tui.sh`. The stock binary in `~/.opencode/bin` (2.0.18) is kept only as a fallback |
| Network | Direct access is enough; the `script/*.sh` helpers only set a proxy when something actually listens on `127.0.0.1:7890` |

## 依赖

### 工具链

| 项 | 版本 |
| --- | --- |
| rustc / cargo | **1.99.1** |
| edition | **2024**（`let` 链语法需要，改回 2021 会编译失败） |

### Cargo 依赖（`Cargo.lock` 实际解析值）

| 依赖 | 版本 | 用途 |
| --- | --- | --- |
| axum | 0.8.9 | HTTP 路由与 SSE |
| tokio | 1.53.1 | 运行时 |
| tokio-stream | 0.1.19 | 广播转事件流（**必须开 `sync` feature**） |
| serde | 1.0.229 | 派生 |
| serde_json | 1.0.151 | 信封与事件载荷 |
| futures | 0.3.34 | 流拼接 |
| ante-sdk | 0.4.1 | 连 Ante（`Op`/`Evt` 协议），跟着 Ante 的版本系列走 |
| reqwest | 0.12.28 | OAuth 往返、额度取数（rustls） |
| image | 0.25.10 | 贴图压缩 |
| qrcode | 0.15.0 | `antex pair` 的终端二维码 |
| base64 | 0.22.1 | 内联 `data:` URL 收发 |
| sha2 | 0.10.9 | 附件去重 |
| chrono | 0.4.45 | 读 Ante 日志里的 RFC3339 时间戳 |

### 外部依赖

| 项 | 说明 |
| --- | --- |
| Ante | 目标 **0.4.1**，经 `ante-sdk` **0.4.1**（crates.io 已发布）。启动自检比对版本系列 |
| opencode 客户端 | **2.4.3**，来自上游 tag `v2.4.3`，用 `script/build-tui.sh` 自编。`~/.opencode/bin` 那份官方 2.0.18 只作兜底 |
| 网络 | 直连即可；`script/*.sh` 只在 `127.0.0.1:7890` 真在监听时才设代理 |

---

## Project layout

```
src/main.rs          the shim: routes, envelopes, SSE, session/message store, event translation
src/attachments.rs   image paste: inline data: URL ↔ Ante's @path mention
src/integrations.rs  /connect: Ante provider login ↔ opencode integration API
src/quota.rs         quota sidebar fetching and layout
src/repair.rs        rebuilds meta.json/dialog.json for sessions killed mid-turn
src/terminal.rs      raw-mode capture, signal forwarding, parent-death signal
build.rs             bakes the compiled-in ante-sdk version into the binary
script/              build-tui.sh · upgrade-upstream.sh · shot-home.py · tui_drive.py
packaging/           antex.service — systemd user unit installed by the Arch package
vendor/opencode/     upstream opencode as a git subtree — the thing being patched
docs/                implementation notes (see below)
```

Documentation is split by subject:

| File | Contents |
| --- | --- |
| [`docs/implementation.md`](docs/implementation.md) | Implementation checklist (each item measured) · approval flow · debug switches · release history |
| [`docs/pitfalls.md`](docs/pitfalls.md) | Honest list of traps · v2 API conventions and event names · Herdr integration · authoritative sources |
| [`docs/client-patches.md`](docs/client-patches.md) | Every client patch · what was removed from the UI and why · following upstream |
| [`docs/rune.md`](docs/rune.md) | Rune desktop: Add server, support matrix, capabilities |
| [`SPEC.md`](SPEC.md) | Engineering contract: scope, clients, invariants, protocol, acceptance |
| [`STATUS.md`](STATUS.md) | Living status: current phase, pending, deferred, known limitations |

## 目录结构

```
src/main.rs          垫片本体：路由、信封、SSE、会话/消息存储、事件翻译
src/attachments.rs   贴图：内联 data: URL ↔ Ante 的 @path 提及
src/integrations.rs  /connect：供应商登录 ↔ opencode integration 接口
src/quota.rs         侧栏额度面板的取数与排版
src/repair.rs        回合被杀的会话，补 meta.json/dialog.json
src/terminal.rs      raw mode 存取、信号转发、父进程死亡信号
build.rs             把编译用的 ante-sdk 版本写进二进制
script/              build-tui.sh · upgrade-upstream.sh · shot-home.py · tui_drive.py
packaging/           antex.service —— Arch 包安装的 systemd user unit
vendor/opencode/     上游 opencode（git subtree）——魔改对象
docs/                细节分册（见下表）
```

细节按主题分册：

| 文件 | 内容 |
| --- | --- |
| [`docs/implementation.md`](docs/implementation.md) | 实现清单（逐条实测）· 审批 · 排错开关 · 发版记录 |
| [`docs/pitfalls.md`](docs/pitfalls.md) | 关键坑 · v2 API 约定与事件名 · Herdr 集成 · 权威出处 |
| [`docs/client-patches.md`](docs/client-patches.md) | 客户端补丁清单 · 屏蔽做不了的入口 · 跟上游的步骤 |
| [`docs/rune.md`](docs/rune.md) | Rune 桌面端：Add server、支持矩阵、capability |
| [`SPEC.md`](SPEC.md) | 工程契约：范围、客户端、不变量、协议、验收 |
| [`STATUS.md`](STATUS.md) | 活状态：当前阶段、待做、暂不做、已知限制 |

---

## Done

Implemented and measured. Details in [`docs/implementation.md`](docs/implementation.md).

Real data stream · sessions (list/resume/continue/delete/transcript rebuild) · steering and queueing ·
throughput · effort levels · `/connect` · model and provider lists · quota sidebar · todos · image paste ·
reconnect and session repair · terminal restoration · `/compact` `/rename` `/copy` `/export` `/stats`
`/skills` · undo/redo · `!` commands · MCP servers · model picker · `shift+tab` permission modes ·
`@` file completion · Herdr status reporting · startup self-check · dual-platform packaging ·
Android client (pairing, token auth, AskUser forms, uploads, session folders) · phone notifications ·
per-session runtimes · durable client-id index · auto-compaction mirroring · `/fork` (current
conversation, or a boundary sent by this process).

## 已完成

已实现并实测，细节见 [`docs/implementation.md`](docs/implementation.md)。

真数据流 · 会话（列表/恢复/继续/删除/转录重建）· 插嘴与排队 · 输出速率 · 思考档位 · `/connect` ·
模型与供应商列表 · 侧栏额度面板 · 待办 · 贴图 · 断线重连与会话修复 · 终端还原 ·
`/compact` `/rename` `/copy` `/export` `/stats` `/skills` · 回溯 · `!` 命令 · MCP 服务器 ·
模型选择 · `shift+tab` 权限模式 · `@` 文件补全 · Herdr 状态上报 · 启动自检 · 双平台打包 ·
Android 客户端（配对、token 鉴权、AskUser 表单、附件上传、会话目录）· 手机通知 ·
每会话 runtime · 客户端 id 持久索引 · 自动压缩镜像 · `/fork`（当前会话，或本进程发送过的边界）。

---

## Todo

Reachable but not built yet.

- **In-session `/cd`** — Ante fixes a session's directory at `SessionRequest.cwd`; `SessionUpdate` has no
  field for it. New sessions can choose their folder (the Android project sheet does), but changing it
  inside a running session is not possible; the shim answers `400` with an explanation and the TUI shows
  it as a toast. `/cd` before a session exists is pure client behaviour and works normally.
- **Real session tabs** — the shim now runs one Ante connection per live session; what remains is the
  client side. Tabs are still forced off, and each tab prefetches every session's state. Re-enable the
  entry in the vendored client only after that tab/state behaviour is checked.

## 待做

做得到、还没做。

- **会话内 `/cd`** —— Ante 的目录在建会话时由 `SessionRequest.cwd` 定死，`SessionUpdate` 里没有这个字段。新会话可以选目录（Android 的 Project 选择器已接），但运行中的会话改不了；垫片回 `400` + 说明，TUI 原样弹在 toast 里。**没开会话时**的 `/cd` 是纯客户端行为，照常可用。
- **真多标签** —— 垫片现在按会话建独立 Ante runtime；剩下的是客户端：tabs 仍被强制关掉，且每个标签会预取所有会话的状态。先理清客户端的标签/状态行为，再打开入口。

---

## Abandoned

Ante has no such concept, and no amount of shim code will invent one. These were removed from the UI
rather than left as dead entries.

| Removed | Why |
| --- | --- |
| `/share`, `/unshare` | No cloud sharing; the client itself reports "not implemented for V2 sessions" |
| `/status` | No session status API |
| `/diff`, `/worktrees` | The TUI removes them; Rune's Review uses the real `/api/vcs*` routes. Worktrees themselves remain unsupported |
| `/terminal`, Terminals panel | The TUI removes them; Rune's Terminal uses the persistent-PTY routes (`/api/experimental/...terminal`). `Bash` and `!cmd` are not terminals |
| `/plugins`, `/btw` | No opencode plugin system; `/btw` needs an independent generate op |
| `/reload`, `/update`, `/restart`, `Ctrl+B` backgrounding | Reloading server config, updating opencode, or backgrounding tool calls mean nothing to Ante |
| LSP, formatter | No counterpart; entries removed |
| **Subagent pane / drilling into a subagent** | The client's entire subagent UI hangs off "a subagent is a child session" (`session.parentID` + its own event stream), and Ante does not model one: a subagent is one `Agent` tool call inside the parent turn. What *does* exist since Ante 0.3.2: live `Evt::ToolUpdate` lines (shown under the block now), and a full transcript at `sessions/<parent>/subagents/<suba_>/events.jsonl`. Neither is an event stream the client can subscribe to as a session, so drilling in still needs upstream. |

## 遗弃

Ante 底层没这个概念，写多少垫片代码也变不出来。这些是从界面里**摘掉**的，不是留个点了没反应的入口。

| 摘掉 | 原因 |
| --- | --- |
| `/share`、`/unshare` | 无云端分享；客户端自己也报 "not implemented for V2 sessions" |
| `/status` | 无会话状态接口 |
| `/diff`、`/worktrees` | TUI 里摘掉；Rune 的 Review 走真实 `/api/vcs*`。worktree 本身仍未支持 |
| `/terminal`、Terminals 面板 | TUI 里摘掉；Rune 的 Terminal 走 persistent-PTY 路由（`/api/experimental/...terminal`）。`Bash` 和 `!cmd` 都不是终端 |
| `/plugins`、`/btw` | 无 opencode 插件系统；`/btw` 要的是独立 generate op |
| `/reload`、`/update`、`/restart`、`Ctrl+B` 后台化 | 重新加载配置 / 更新 opencode / 把工具调用扔后台，对 Ante 都无意义 |
| LSP、formatter | 无对应概念，入口已摘 |
| **子代理面板 / 点进子代理** | 客户端的子代理 UI **整套挂在「子代理 = 独立 child session」上**（`session.parentID` + 自己的事件流），而 Ante 不这样建模：子代理只是父回合中的一次 `Agent` 工具调用。Ante 0.3.2 起**有的**：实时 `Evt::ToolUpdate` 行（现在显示在块下面），以及 `sessions/<父>/subagents/<suba_>/events.jsonl` 的完整对话。两者都不是客户端能当会话订阅的事件流，所以「点进去」仍要等上游。 |

---

## Troubleshooting

**The UI is up but messages go nowhere.**
Check `/tmp/antex.log` (`$TMPDIR/antex.log` on macOS). The startup self-check line states whether `ante`
was found and whether the version series matches, e.g.
`自检：… → ante 0.4.1；antex 编译于 ante-sdk 0.4.1，同一版本系列`. Runtime failures — not connected,
event stream ended, message dropped — are written there too; nothing fails silently.

**The model list takes a few seconds.**
The shim runs `ante catalog` per request (uncached), and the TUI fires three of them at startup.
`antex` sets `ANTE_TELEMETRY=off` on every Ante child, so no OTLP export waits on the network; in Ante
0.3.9 `ante catalog` skips telemetry export anyway. If the delay persists, check `/tmp/antex.log` and
the startup self-check line.

If you run Ante directly, disable its telemetry yourself:

```sh
export ANTE_TELEMETRY=off      # off / false / 0 / disable / disabled, case-insensitive
```

This only stops OTLP export; Ante's local logs in `~/.ante/logs` are unaffected.

**A pasted image is not visible to the model.**
Ante drops anything above ≈240KB base64 (≈170KB raw) — the shim compresses to ≤160KB first and says so
when it cannot. If the model reports `no vision support`, that is unrelated: the catalog entry lacks
`support_vision: true`.

**The quota sidebar shows `Unavailable`.**
Panel text is English, matching the TUI. Which providers appear is decided by credentials — no
credentials, no row; credentials present but the subscription unusable (401/403) also hides the row.
`Unavailable` is reserved for genuine failures (network, timeout, unparseable response) so a broken API
is visible instead of looking like a missing subscription.

**Can I install an opencode plugin to add features?**
No — the shim does not run JavaScript. A plugin's data half lives in opencode's own server process. To
add UI you either patch the vendored client (built-in plugins) or have the shim serve the data directly.

**Nothing changed after installing.**
A running `antex` keeps its old binary; restart it. If you changed client sources under
`vendor/opencode/`, run `script/build-tui.sh` — otherwise the old client is still in use.

**Starting under Windows Terminal over SSH put junk in the composer** (`:ffff/ffff/ffff:eeee/ffff/ffff`).
Known and upstream. Windows Terminal answers the `OSC 10/11` colour queries
(`\x1b]10;rgb:ffff/ffff/ffff\x07`), and opentui's terminal parser consumes part of that reply across an
SSH packet boundary, leaving the tail in the input stream. Omarchy and local PTYs are unaffected;
opentui 0.8.0 and 0.8.1 share identical code here.

## 常见问题

**界面在跑，发消息却没反应？**
先看 `/tmp/antex.log`（macOS 是 `$TMPDIR/antex.log`）。启动自检那行会明说 `ante` 找没找到、版本是否同一系列，例如
`自检：… → ante 0.4.1；antex 编译于 ante-sdk 0.4.1，同一版本系列`。运行期的「未连接 / 事件流结束 / 消息被丢弃」也写同一处，不会静默。

**启动后模型列表要等几秒？**
垫片每个请求都 spawn 一个 `ante catalog`（不缓存），TUI 起来时会并发拉三个。`antex` 会给所有 Ante 子进程
强制加 `ANTE_TELEMETRY=off`，所以没有 OTLP 导出在等网络；Ante 0.3.9 的 `ante catalog` 本身也跳过遥测导出。
如果仍然慢，看 `/tmp/antex.log` 和启动自检那行。

直接跑 Ante 时，遥测要自己关：

```sh
export ANTE_TELEMETRY=off      # 取值 off / false / 0 / disable / disabled，大小写不敏感
```

只停 OTLP 导出，Ante 自己的本地日志（`~/.ante/logs`）与功能都不受影响。

**贴的图模型说看不到？**
Ante 侧硬上限：约 240KB base64（≈170KB 原文件）以上直接丢弃。垫片先压到 160KB 以内，压不下会明说。模型报
`no vision support` 是另一回事——catalog 里那个模型缺 `support_vision: true`。

**侧栏额度显示 `Unavailable`？**
面板文案是英文，跟 TUI 走。哪几家出现由凭据决定——没凭据不显示；凭据在但订阅用不了（401/403）也不显示。
`Unavailable` 只留给**真故障**（断网、超时、响应看不懂），接口坏了要能看见，不能看着像「这家没了」。

**想装个 opencode 插件加功能？**
不行——垫片**不跑 JS**，插件的取数半边在 opencode 自己的 server 进程里。要加界面只有两条路：改自编客户端（内置插件），或让垫片直接喂数据。

**装完没生效 / 改了界面没变化？**
在跑的进程不会自己换二进制，装完要重开 `antex`。改的是 `vendor/opencode/` 里的客户端源码时，还要先
`script/build-tui.sh` 重建。

**Windows Terminal 走 SSH 启动后输入框有脏字符**（`:ffff/ffff/ffff:eeee/ffff/ffff`）。
已知问题，属上游。Windows Terminal 会回 `OSC 10/11` 颜色查询（`\x1b]10;rgb:ffff/ffff/ffff\x07`），opentui 的终端解析器在跨 SSH 包边界时把这条回复吃掉一半，残尾漏进输入流。Omarchy 与本地 PTY 不受影响；opentui 0.8.0 与 0.8.1 这块代码完全相同。

---

## Design notes

Hand-reimplementing opencode's TUI would never reach its completion — its interface layer alone is about
17k lines. Doing it the other way round makes the shim a **disposable** layer: when upstream ships a new
UI, pull it and fix the shim. The cost is that concepts Ante lacks must be stubbed out.

A few settled decisions:

- **The shim is Rust.** It is a long-running process; it needs to be steady and ship as one binary.
- **Upstream lives in this repo** (`vendor/opencode/`, a git subtree tracking upstream): upgrading is
  pulling upstream, which is really just applying patches.
- **Shim only, no forked UI.** Day-to-day use does not depend on a self-built frontend (source mode needs
  3.1G of `node_modules`); forking is only necessary when changing the interface itself.
- **Mapping principle.** Only map what Ante genuinely has (`shift+tab` → permission mode, model picker →
  provider/model). What it lacks (LSP, formatter, VCS) is stubbed as empty rather than faked.

## 设计取舍

手写复刻 opencode 的 TUI 到不了它的完成度——光界面层就约 17k 行。反过来做，垫片是**可丢弃**的一层：
上游界面升级时重新拉 TUI 即可，只需跟着修垫片。代价是 Ante 没有的概念必须打桩。

几条定下来的选择：

- **Rust 写垫片**：它是长驻进程，要稳、要单文件产物。
- **上游进同一个仓**（`vendor/opencode/`，git subtree 跟主线）：升级即拉上游，本质就是打补丁。
- **只做垫片、不 fork 界面**：日常使用不必依赖自建前端（源码模式要 3.1G `node_modules`），只有要改界面本身才必须 fork。
- **映射原则**：Ante 真有对应概念的才做成真差别（`shift+tab` → 权限模式、模型选择 → provider/model）；没有的（LSP/formatter/VCS）打桩显示为空，不假装。

---

## Credits

**The TUI, keybinding system, rendering, plugin mechanism — and the very idea of driving an existing
client through a server API** — all come from **[opencode](https://github.com/sst/opencode)**. This repo
only vendors it as a git subtree and patches the "client talks to backend" layer to speak Ante. If
upstream stops shipping, this stops with it. Thanks to the opencode authors and every contributor.

**The backend** is **[Ante](https://github.com/AntigmaLabs/ante)**. The shim is a translator on top of it;
all the actual work is Ante's.

Licensed under MIT, same as upstream — see [`LICENSE`](LICENSE).

## 致谢

**TUI、键位系统、渲染、插件机制，连「用服务端 API 驱动一个现成客户端」这条路子本身**，全部来自
**[opencode](https://github.com/sst/opencode)**。本仓库只是把它 git subtree 收进来，在「TUI 调后端」那一层打几个补丁接到 Ante 上。上游不再更新，这里也就跟着停。感谢 opencode 的作者和所有贡献者。

**后端**是 **[Ante](https://github.com/AntigmaLabs/ante)**。垫片只是它上面的一层翻译，真正的活都是 Ante 干的。

许可跟上游一致（MIT，见 [`LICENSE`](LICENSE)）——随意分发修改。

<div align="center"><sub>Powered by Deepseek</sub></div>
