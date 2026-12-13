# 客户端补丁与上游魔改

> 本文是 [README](../README.md) 的细节分册（2026-10-02 拆出）：自编客户端打了哪些补丁、摘掉了哪些入口、怎么跟上游同步。

## 首页 logo（改过客户端）

首页那个大字 logo 是**客户端里写死的常量**（`packages/tui/src/logo.ts`）——不是服务端给的，**垫片喂不进去**；而官方二进制（203MB）**内容是压缩的**，也没法做字节替换。所以这一处只能**改源码、自己编客户端**：

```sh
./script/build-tui.sh        # 编本机平台，产物 ~177MB，约 1 分钟
```

- 补丁清单（`packages/client/src/solid/data.ts` 那处是两改）：
  - `packages/tui/src/logo.ts` —— 首页大字 logo 换成 Ante 面具 + `ANTEX`；
  - `packages/tui/src/component/dialog-model.tsx` —— 模型选择器的条目**永远带供应商**（分组标题 + 过滤时行尾的供应商名）。上游把这一栏压在 `connected()` 后面，而那个判断看的是 integration 连接数；antex 没有 integration 概念、恒假，于是 81 个模型的列表里同名条目完全分不出来。
  - `packages/tui/src/config/keybind.ts` + `routes/session/index.tsx` —— 加 `queued_prompt.steer` = **`ctrl+s`**（对齐 Ante 自己的「把排队消息插进正在跑的回合」；上游 v2 没这个键位），命令体复用客户端的 `mutatePending("steer", queuedPrompts()[0].id)`。
  - `packages/tui/src/routes/session/index.tsx` —— 首 token 前那段空窗补一行 `⠦ Thinking` 占位（会话 running 且没有任何未完成的助手消息时显示；有内容即撤）。
  - `packages/tui/src/feature-plugins/home/footer.tsx` —— 首页**右下角的版本号**改成 `ante <后端版本> · antex <构建日期>`，取自 `/api/info`（`createResource` 拉一次；拉不到才回落到客户端自己的版本）。上游那行画的是 `app.version`＝客户端二进制的版本，既不是 Ante 的也不是 antex 的，而它又是写死在界面里的，所以同样只能改源码。**验证法**：`script/tui_drive.py --dump /tmp/x.txt` 抓首页帧（不发键就只等 `--after`），右下角出 `ante 0.2.5 · antex 2026-09-29`。
  - `packages/cli/src/services/server-connection.ts` —— `--server` 模式下**不再对垫片报版本不匹配**。垫片答的是 Ante 的版本（`0.2.5`）、还带一个 `antex` 字段，跟客户端版本永远不等；上游那行 warning 会直接打在 TUI 首行、常驻不退（截图和日常观感都被它毁掉）。判断改成「带 `antex` 字段就静默」，只有连到真 server 且版本确实不同才警告。
  - `packages/tui/src/routes/session/index.tsx` —— 待递送的消息在正文下方挂一枚**斜体 `Pending...`** 角标（`ctx.pendingDelivery(id)` 有值就是还没送到），队列 dock 的 `N queued` 改成 `N Pending... · 内容`。**判据在垫片那边**（见 [implementation.md](implementation.md)），客户端只负责画。
  - `packages/tui/src/context/keymap.tsx` —— `useCommands()` 里加一张黑名单（按 slash 名 / 命令 id 匹配），把 Ante 做不了的命令从**命令面板与斜杠补全一次摘掉**（两处都从这份 entry 列表生成，所以只改这一处）。名单：~~`mcps`~~、~~`undo`~~、~~`redo`~~（2026-10-22 撤出——前者 Ante 会报 MCP 服务器，后两者对应 `Op::RewindSession`，见 [implementation.md](implementation.md)）`status` `reload` `share` `fork` `unshare` `worktrees` `terminal` `update` `restart` `session.background`。~~`pair`~~ 2026-12-05 撤出：垫片补了 `POST /api/pair` 与带 LAN 地址的 `GET /api/info.urls`，TUI 的 `/pair` 可直接出码。`fork` 仍留黑名单（垫片虽有 fork，但 TUI 的 fork 流程还要另验）。（`rename`/`copy`/`export`/`skills` 2026-10-02 起撤出名单——垫片有真接口了；`connect` 2026-10-14 起撤出，理由见下。）
  - `packages/tui/src/component/dialog-integration.tsx` —— `INTEGRATION_PRIORITY` 里补上 Ante 的 provider id（`openai-subscription` / `anthropic-subscription` / `antix`）。上游那张表只认它自己的 id，于是「Popular」被 API key 那些占满，**真正要登录的两项（ChatGPT、Antix）被压到「Services」里按字母排序**；补完就在最上面。只动这张表一行，不改逻辑。
  - `packages/client/src/solid/data.ts`（`session.revert.committed` 一处，见 [implementation.md](implementation.md) 的「回溯」：上游按 id 字符串切行，而 Ante 的两种 id 形态不按字典序排，改成按边界行位置切）
  - `packages/client/src/solid/data.ts`（两处，见 [implementation.md](implementation.md) 的「记录回读」）—— ① `message.sync` 不再把「这次 read 没提到的行」删掉，保留后**按 `time.created` 插回原位**（`mergeHeldRows`：一律追加到末尾会把还没被 Ante 读走的那条挂在模型后续步骤**下面**，看着像顺序错）；垫片那份 transcript 来自 Ante 的日志，客户端自己从事件折出来的行（idle / compaction / 正在流的那一步 / 待递送的 prompt）不在里面，原先的 reconcile 一读就抹。**`agent-switched` 是例外**：上游 `solid-eviction.test.ts` 钉住它不跨重读，所以保留集里排除了这个类型。② `editText` 在没有 text part 时补建一个空 part，使重读忽然插进「一句话正流到一半」时后续 delta 仍有处可落（否则那一步的回答永远不显示）。
  - `packages/tui/test/fixture/tui-client.ts` —— **测试基建**：侧栏额度面板会请求 `/api/rpc/antex.quota/panel`，而上游 fixture 对未知请求直接抛错；补一条 `{output:null}`，否则全量测试里有 6 条会被这条 RPC 打成失败（2026-11-14）。
  - `packages/tui/src/feature-plugins/sidebar/quota.tsx`（**新文件**）+ `packages/tui/src/plugin/builtins.ts`（注册 `SidebarQuota`）—— 侧栏那块 `▼ Quota` 额度面板。**为什么不装现成的 opencode 插件**（`@slkiser/opencode-quota`）：插件的取数半边在 opencode 自己的 server 进程里，垫片换掉了那个 server 又不跑 JS，装上去不会动（见 [pitfalls.md](pitfalls.md)）。取数走 `context.client.rpc.call({rpcID:"antex.quota", method:"panel", input:{sessionID}})`——生成式 client 里**唯一**「任意 id + 任意方法」的通路，所以这道补丁不用动生成代码，也不必自造 `/api/quota`；失败只 `console.warn`，旧数据留在屏上。刷新是 60 秒定时 + 每个 `session.step.ended`。
  - `packages/tui/src/feature-plugins/sidebar/footer.tsx` —— 侧栏那张 `Getting started / Connect provider` 卡片不再渲染：它读 `/api/integration`（垫片空），点「Connect provider」进的是空对话框，纯死路（同文件里那个工作目录行是好的，留着）
  - `packages/tui/src/util/renderer.ts` —— 设置窗口标题前先**把控制字符换成空格**，并把原生异常吞掉。OpenTUI 0.8 的 `ot_session_control` 只收可打印文本，C0/DEL/C1 一律 `InvalidArgument`；标题又来自会话首条消息（含换行），这个异常从 Solid effect 冒出来会把整个 TUI 带走（2026-11-14：粘一段多行内容就崩，见 [pitfalls.md](pitfalls.md)）。垫片侧的 `clean_title()` 同步拍平标题，见 [implementation.md](implementation.md)。
  - `packages/tui/src/component/session-frame.tsx` —— sidebar 拿到焦点时 composer 会被 `InteractivityProvider` 禁用，但 `pane.focus.left` 只在 terminal/panel 时启用，键盘回不到会话。把 sidebar 也纳入 `pane.focus.left`，并在收起 sidebar 时主动 `focusSession()`；否则输入框保持 muted，回车和 `--prompt` 都静默失败（2026-12-05）。
  - `packages/tui/src/component/prompt/index.tsx` —— `PromptRef.submit()` 是程序化提交（`--prompt`、startup、恢复草稿），不应因 TUI 失焦被 `disabled()` 静默拦掉。给它加 `force`：只绕过 interactivity 失焦，仍尊重权限/表单的 `props.disabled`（同上）。
- 编出来的客户端装在 `~/.local/bin/antex-tui`，**`antex` 默认就用它**（源码模式启动不慢，且底部没有 dev 模式的 `✓ Server ○ UI…` 那行）。
- **上游更新后**（`git subtree pull`）跑一次 `script/build-tui.sh` 即可；两步合一就是下面那条 `./script/upgrade-upstream.sh`。
- 想临时切回官方二进制：`ANTEX_CLIENT=opencode2 antex`。

## 文案语言：界面英文，日志中文

**规则（2026-10-15 定）：垫片喂进界面的字符串一律英文。** 这个 TUI 的壳、按钮、报错全是上游英文，中英混排看着像坏了一半；而**只给人读的日志与终端输出保留中文**（`/tmp/antex.log` 里那些 `ante: …`、`antex serve` 的启动横幅、CLI 参数错误）。

判据是「会不会画进 TUI」——按这条，这六处是英文：

| 处 | 在哪 |
| --- | --- |
| 额度面板的标签与失败原因 | `src/quota.rs`（`Balance` / `Unavailable` / `Status` / `not signed in (/connect)` / 各类取数错误） |
| `/connect` 对话框的正文 | `src/integrations.rs`（未实现、超时、令牌交换被拒…） |
| agents / 权限模式的描述 | `src/main.rs` 的 `agent_description()`（`Ask unless provably safe (Ante's default)`…） |
| 转录里垫片自己插的说明行 | 断线重连、会话打不开那两条 |
| 会话类接口的报错原文 | `/cd` 的拒绝、删除会话的三种失败（客户端原样显示垫片的 message） |
| 附件被丢时的那句 | 追加进消息正文的 `[attachment not sent: …]` + `omarchy-osd` 的角标卡片 |

**启动自检是双语**（它只进日志与 `serve` 的 stdout）：中文那行在前、`self-check:` 那行在后，两边同义，见 `src/main.rs` 的 `ante_selfcheck`。

**改文案的注意**：① 面板按 36 列排版（`quota.rs` 的 `WIDTH`），英文标签更长，改完要跑一次 PTY 探针看换行；② `display_width` 那套「CJK 算两列」留着——面板上仍可能贴出接口回的中文错误详情；③ 只改文案不动逻辑：客户端判「有没有数据」看的是 `available` 字段，不解析文字；④ 两处测试断言跟着文案走（`the_answer_reads_back_as_the_user_would_say_it`、`a_dropped_attachment_says_so_in_the_message`）。

## 屏蔽做不了的入口

Ante 没有 VCS/diff、分享、PTY（**MCP 与 undo/redo 已于 2026-10-22 转正**，不再属于这类）。TUI 对这些入口仍靠客户端补丁摘除；垫片**不再用 200 空兜底**——未知 GET 现在回 404，TUI 真正依赖的空读（如 `/api/config/shell`）是显式路由。Rune 的 VCS/PTY 是真实功能，不在 TUI 黑名单之列。这类入口分四层摘：

**`/connect` 不在其列**（2026-10-14 起）：垫片接了 integration 接口与供应商登录，命令从黑名单里撤掉了。**唯一还挂在「Ante 没有」上的登录**是 Anthropic 订阅——它的按钮照样在，点了会明确报「还没实现」，不是静默。

| 层 | 怎么摘 | 覆盖 |
| --- | --- | --- |
| 上游插件 | `cli.json` 的 `plugins` 写 `"-opencode.<id>"` | `-opencode.diffs`（`/diff`）、`-opencode.plugins`（`/plugins`）、`-opencode.btw`（`/btw`）。**`-opencode.stats` 2026-10-02 撤掉**（`/stats` 有真接口了）、**`-opencode.sidebar.mcp` 2026-10-22 撤掉**（Ante 报 MCP 服务器，卡片有真数据） |
| 键位 | `cli.json` 的 `keybinds` 设 `"none"` | `session.background`、`terminal.toggle`/`select`/`close`（`session.export` 2026-10-02 撤掉，`<leader>x` 现在真能导出；`session.undo`/`session.redo` 2026-10-22 撤掉，`<leader>u`/`<leader>r` 现在真能回溯；`diff.open`、`mcp.list`、`provider.connect`、`session.fork`、`session.share` 上游本来就是 `none`） |
| 命令本体 | 客户端补丁 `context/keymap.tsx` 的黑名单 | 上游把内建斜杠命令**从 keymap 注册表直接摊出来**，配置里没有过滤字段，只能改源码（见本节上面的补丁清单） |
| 整块面板 | `cli.json` 的 `session.sidebar: "hide"` 可关掉侧栏 | 侧栏里那张 `Getting started / Connect provider` 卡片，由补丁清单里的 `sidebar/footer.tsx` 那处摘掉 |

本机 `~/.config/opencode/cli.json` 现在长这样（改前备份到 `~/.local/state/backups/.config/opencode/cli.json.bak-<后缀>`；**这份文件会被客户端整份重写**，见 [implementation.md](implementation.md) 的「贴图」那节）：

```json
{
  "$schema": "https://opencode.ai/v2/cli.json",
  "diffs": { "wrap": "word" },
  "session": { "sidebar": "auto", "scrollbar": false, "thinking": "hide", "verbosity": "medium", "image_preview": true },
  "tabs": { "mode": "off" },
  "animations": true,
  "plugins": ["./herdr-opencode", "-opencode.diffs", "-opencode.plugins", "-opencode.btw"],
  "prompt": { "image_preview": true },
  "keybinds": { "session.background": "none", "terminal.toggle": "none", "terminal.select": "none", "terminal.close": "none" }
}
```

⚠ **靠文件的那两层丢了就回面板**（症状：`/diff`、`/plugins`、`/btw` 重新出现在面板里，`<leader>t`、`<leader>u` 这些键又活了）⇒ 文件里要有，垫片（`.6` 起）也把它们钉住。**`keybinds` 那层不是装饰**：`config/keybind.ts` 给 `terminal.toggle/select/close`、`session.background` 都配了默认键（`<leader>t/down/up`、`ctrl+b`），而客户端补丁的黑名单只把它们从**面板**里摘掉，**按键照样触发**——那些请求现在会收到 404，不再是静默 200。

**不摘的**：`/cd`、`/editor`、`/timeline`、`/variants`、`/themes`、`/settings`、`/debug`、`/open`、`/sessions`——要么纯客户端、要么垫片答得出真数据；`/cd` 现在会明确报「Ante 没有换目录接口」而不是静默；**`/variants` 有真实现了**（垫片把模型档位梯子报进 `/api/model` 的 `variants`，选中后落到 Ante 的 effort，见 [implementation.md](implementation.md)「思考档位」）。

**验收**：进 TUI 敲 `/un`、`/for`、`/up` 应全是 `No matching commands`，而 **`/mcps` 应该能打开**（列出的服务器来自 Ante，见 [implementation.md](implementation.md)「MCP 服务器」；没有配置服务器时显示 `No items available`）；`/` 列表里**应该**能看到 `undo` `redo`（回溯已转正），不该出现 `share` `unshare` `fork` `worktrees` `terminal` `update`（这些走客户端补丁的黑名单，与配置文件无关）。**靠 `cli.json` 那两层摘的**（`/di`、`/pl`、`/btw`）同样不该出现，只是它们不在补丁黑名单里——文件里那批 `-opencode.*` 一旦丢了就回到面板，见上一节的 ⚠。**已转正**（2026-10-02）：`/rename`、`/copy`、`/export`、`/stats`、`/skills` 四处屏蔽都撤了，`/` 列表里**应该**能看到它们，点进去有真效果（见 [implementation.md](implementation.md) 那五条）。**`/connect` 同日转正**（2026-10-14）：`/` 列表里能看到，选中后应弹出 `Connect an integration`，`Popular` 里第一屏就是 `OpenAI Subscription` / `Antix OAuth`，已连着凭证的行带 `✓`（env key 显示 `$NAME`，`auth/api_keys.json` 里的另算一条）。**PTY 验收法**：`uv run --with pyte script/tui_drive.py --cmd "./target/release/antex" --send '7:/connect' --send '9:\r' --after 5`（第一次回车是提交斜杠命令、第二次才是选中 integration）。

## 客户端现状（本机）

**日常用的是我们自己编的那份**（源码在 `vendor/opencode/`，改了 logo）：

| 命令 | 解析到 | 说明 |
| --- | --- | --- |
| `~/.local/bin/antex-tui` | `vendor/opencode/packages/cli/dist/cli-<os>-<arch>/bin/opencode` | **我们的构建**，`antex` 默认用它；`antex-tui --version` 报的是喂进去的上游版本（如 `opencode v2.2.5`）；随时可用 `./script/build-tui.sh` 重建 |
| `opencode` / `opencode2` | `~/.opencode/bin/…` | 官方 2.0.18，**留作兜底**：`ANTEX_CLIENT=opencode2 antex`，或删掉 `antex-tui` 软链即回退 |

- **产物目录名跟着平台走**（`cli-linux-x64`、`cli-darwin-arm64`…）。`script/build-tui.sh` 以前把它写死成 `cli-linux-x64`，在 arm64 Mac 上编完软链就指向不存在的路径，症状是 `antex` 一启动就 `No such file or directory`。现在按 `uname` 拼，找不到时把 `dist` 里实有的目录打出来。
- **`~/.local/bin` 里的二进制拷过去可能被 SIGKILL**（rc=137）：macOS 会追加 `com.apple.provenance`。用 `install -m 755` 并 `xattr -c` 清一遍，别直接 `cp`。

- **官方那份别删**：`~/.opencode/bin` 是官方脚本的安装位置（删掉就没有官方 v2 可回退了）。
- 升级官方用 `opencode upgrade`（自带）；我们那份随 `git subtree pull` + `./script/build-tui.sh` 跟上。
注意：omarchy 的 `stable-mirror` 冻结在 2026-09-08，pacman 看不到 v2。

## 魔改上游 TUI

上游 opencode 以 **git subtree** 放在 `vendor/opencode/`（跟上游主线，约 7.8k 文件）。**别再跟 `v2` 分支**：它 2026-10-10 就停更了（版本停在 2.0.26），上游把 v2 线并回了默认分支 `dev`、之后按 `v2.0.x` 打 tag。

```sh
### 改完跑起来（入口在 packages/cli）
cd vendor/opencode
bun install                    # 首次，需代理
bun run dev -- --server http://127.0.0.1:41999
```

**依赖**：Bun（`1.4.4`，mise 装的，`bun` 在 `~/.local/share/mise/shims`；`mise.toml` 钉的就是这个版本）。

**补丁只压一条缝**：改动集中在上游「TUI 调后端」的那层（`packages/client/`，生成式 HTTP client 所在），
`packages/tui/` 的界面代码尽量不动。这样上游更新等于 rebase 一小块，冲突可控；
散着改则每次合并都要打仗。

**跟上游的例行步骤**（上游源码在仓库里，就等于有了契约测试）：

```sh
./script/upgrade-upstream.sh             # 一条命令：拉上游子树 + 装依赖 + 重建客户端
cargo build --release                    # 垫片（源码有改动才需要）
./target/release/antex serve 41999 &
cd vendor/opencode && bun run dev -- --server http://127.0.0.1:41999
```

`script/upgrade-upstream.sh [ref]` 干的就是下面三件事，只是省得你记得后两步（忘了中间那步的症状是「构建缺包」，忘了最后一步是「上游明明更新了、界面还是旧的」）。`ref` 默认 `dev`（上游默认分支），也可以给 tag：

```sh
git subtree pull --prefix=vendor/opencode https://github.com/anomalyco/opencode dev --squash
cd vendor/opencode && bun install --frozen-lockfile
cd - && ./script/build-tui.sh
```

跑起来看界面有没有坏——**垫片假装的是接口，上游改了接口既不会有合并冲突、也不会有类型检查**，
只能靠「拿真客户端跑一遍」当场发现。这是本方案唯一的防漂移手段，别省。

**2026-11-14 那次升级（2.2.5 → 2.3.0，opentui 0.8.0 → 0.8.4）的实测结论**：

- 只有 2 处冲突：`client/solid/data.ts`（同上次那处——上游把 `local` 收窄成 outbox/admitted 并新增 `delivered` 清理；**保留我们的全量 `local` + `mergeHeldRows`，再在 batch 里接住 `delivered.forEach`**），`routes/session/index.tsx`（上游删了 `status={isBackgroundSubagent(...)}` 与整个函数，后台子代理成了默认；保留我们的 `<box>` + progress 行，只删 status）。
- **上游 2.3.0 自己修了标题控制字符崩溃**：`util/renderer.ts` 的 `setTerminalTitle` 已把 C0/DEL/C1 压成空格；我们在这之上多留一层 `try/catch`（原生异常不该带走会话）。测试合并为「上游的真渲染器用例 + 我们的 swallowed throw 用例」。
- **`verbosity` 默认从 `medium` 改成 `low`**（每串工具/思考折成一行 activity）；本机 `cli.json` 钉 `session.verbosity: "medium"` 保持原观感。
- **模型选择器在 `connected()` 恒假时的列表变了**：2.3.0 新增 `if (!connected()) return prioritizeFavorites(...)`，Favorites/Recent 分组标题消失、变成扁平优先排序；供应商名仍由我们的补丁强制显示。
- **接口漂移依然很小**：新增 durable 事件 `session.step.first-token`（垫片不发 ⇒ 只是不显示 ttft）与 `/api/experimental/job`（只有 `opencode run` 用，TUI 不碰）。生成式 client 的类型变更全是加字段。
- **`script/build-tui.sh` 的 Linux 产物路径修了**：`uname -m` 是 `x86_64`，上游目录叫 `cli-linux-x64`，原来会「编完找不到产物」；改按 `x86_64→x64`、`aarch64→arm64` 映射。
- **ante-sdk 0.3.0 → 0.3.5**：协议只加可选字段；`Op::ResumeSession` 补上 `tools/include_tools/exclude_tools/credential/permission_mode`（恢复时带 `permission_mode`），`SessionRequest` 的 `..Default::default()` 自动接住 `credential`。0.3.5 的 rewind 改成追加 `SessionRewound`，`replay_session`/`log_title` 已按边界截断。
- **测试结果（2026-11-14 全量）**：client **263/263**、Rust **86/86**；TUI 1662 通过 / 2 skip / **13 失败**。13 条里 5 条在干净的 2.3.0 基线上也失败（上游自身：resync 对话框 ×2、footer metrics、reconnect、art），8 条是 `/terminal`、`/fork` 相关用例——这两个命令被本仓的黑名单故意摘掉，属**预期失败**，别为它改上游测试。
- **`evicts a whole family`（client）**：上游测试要求 `agent-switched` 行不跨重读；`data.ts` 现在把该类型排除在保留集之外，idle/compaction/流式中行照旧保留。
- **验收**：TUI 标题 5 项、Rust 86 项全过；PTY 探针确认首页版本行、模型选择器供应商名、会话转录重建与 `/undo`、多行标题不崩、`Pending...` 角标、四家额度面板（2026-11-14 实测）。

**2026-11-24 那次升级（2.3.0 → 2.4.1，opentui 0.8.4 → 0.9.4）的实测结论**：

- 只有 1 处冲突：`routes/session/index.tsx`——上游在同一位置加了 `openingTab`，与我们的 `awaitingFirstChunk`（首 token 前的 Thinking 占位）并存，两边都留。
- **OpenTUI 0.9.4**：`util/renderer.ts` 依赖的 `RendererControlState` 与 `setTerminalTitle` 签名没变，控制字符压平 + `try/catch` 原样保留；`bun run typecheck` 全绿（1930 个文件）。
- 上游 2.4.0 的「新设计默认开、默认主题换成新版 `opencode`」不影响本机：`cli.json` 的 `theme.name: "system"` 仍是合法值，主题表里保留 `opencode-classic`；`session.verbosity`、`tabs.mode` 字段也还在。
- 我们的 `home/footer.tsx` 补丁把版本行挪进 `BackendVersion` 后，`View` 里的 `visibility` 成了未使用变量（`TS6133`），已删。
- **ante-sdk 0.3.5 → 0.3.9**：0.3.8 把 `Usage.cache_creation_tokens` 改名为 `cache_write_tokens`，协议结构体没有 serde 重命名，`meta.json` 的同名字段跟着变。`src/main.rs` 四处置换；`/stats` 折会话 meta 时新旧键都认（取较大值，两键互斥不会重复计）。`ModelSpec` 去掉 `top_p`/`top_k`、新增可选 `compact_at`，`SessionRequest.rollover` 与 `SessionInfo.rolled_from` 都是可选字段，本仓未引用。
- **ante-sdk 0.3.9 → 0.4.1**：0.4.1 把 `Evt::Info`/`Evt::Error` 从字符串改成 `Notice { kind, headline, details }`，删掉 `InfoBlockStart`/`InfoBlockAppend`，`TurnEndStatus::Error` 改成 tuple 变体（线格式仍是同一个对象）。`/compact` 的 no-op 现在是一条 `Info { headline: "Context is already within budget; nothing to compact." }`，垫片按 headline 识别并补 `session.compaction.started/ended`；其余 Info 只进日志。报错/回溯拒绝经 `Notice` 的 `Display` 转成原文。`Op::RegisterLocalProvider`/`RestoreLocalProvider` 被删，本仓未引用。
- **测试结果（2026-11-24 全量）**：Rust **93/93**、client **270/270**；TUI 1725 通过 / 2 skip / **12 失败**，失败名与上次记录的基线一致（resync 对话框 ×2、footer metrics、reconnect），外加本仓故意摘掉的 `/terminal`、`/fork` 用例；上次的 `art` 基线失败这次没有复现。
- **PTY 探针（2026-11-24 实测）**：首页 logo 与 `ante 0.3.9 · antex 2026-11-24` 版本行、`/models` 的供应商名、`/connect` 的 Popular 排序（OpenAI Subscription 与 Antix 在前）、`/sh` 过滤后 share/fork/terminal/update 均不出现、一次真回合（回复渲染、额度面板、MCP 连接、token 统计）。`cli.json` 升级后没有被重写。

**2026-12-01 那次升级（2.4.1 → 2.4.3，opentui 0.9.4 → 0.9.9）的实测结论**：

- 4 处冲突：`client/src/solid/data.ts`、`tui/src/component/dialog-model.tsx`、`tui/src/component/dialog-integration.tsx`、`tui/src/routes/session/index.tsx`。
- `dialog-model`：上游把模型选项收进 `modelOptions()` 并新增 `listed`；保留上游结构，只把 `category` 的 `connected()` 门去掉（antex 没有 integration，不这么做行名全匿名）。
- `dialog-integration`：上游新增 `claude-agent` 优先级；合并时保留 `openai-subscription` / `anthropic-subscription` / `antix` 的提前位。
- `routes/session/index.tsx`：上游把消息文本换成 `FindText`；保留 `FindText`，并在其后继续渲染 `Pending...` 角标。
- `data.ts`：上游新增翻页桥接（`bridgePageLimits`）与 `kept`；把 `mergeHeldRows` 接在 `kept + fetched` 上，`local` 只留 idle/compaction/流式 assistant/等待中的输入，并按 delivery 区分：`steer` 按时间插回，`queue` 留到最新页之后。
- 测试：client **294/294**；TUI **1776 pass / 2 skip / 9 fail**，9 条全是本仓故意摘掉的 `/fork`、terminal pane、`/worktrees` 用例；Rust **94/94**。
- PTY 探针（2026-12-01）：首页 logo、模型供应商名、右下角 `ante 0.4.1 · antex 2026-12-01` 正常。
- `/compact` 回执（同日追加）：命令发出 toast `Session compaction started`，成功 `Compacted`，失败 `Session compaction failed: <原因>`；垫片未连接/发送失败返回 503/502。`rows.ts` 走 `useToastOptional()`，测试夹具无 `ToastProvider` 也不炸。

**2026-11-02 那次升级（2.0.29 → 2.2.5，opentui 0.5.17 → 0.8.0）的实测结论**，下次照着看：

- 4 个文件冲突（`builtins.ts`、`dialog-model.tsx`、`client/solid/data.ts`、`cli/package.json`），其余 7 处补丁自动重合。冲突的共同形态是**上游在同几行加了新能力**（`SidebarLimit`、`newDesigns()` 分支、重读保护），解的时候取上游新字段、只留我们那句判断。
- **`data.ts` 的两处补丁要盯紧**：上游后来也加了「重读不抹本地行」，但只保留 `outbox`/`admitted` 的行、并一律追加到末尾。我们的版本更宽（连客户端自己折出来的 idle/compaction/流式中行也保留）且按 `time.created` 归位，**别被上游那版覆盖掉**。同时要接住上游新增的 `stored()` / `evictMissing` / `deletionEpoch`。
- **接口漂移的两个真坑**，都不报错、只在界面上炸：
  - `GET /api/experimental/usage/limits`：客户端当 `UsageLimitsInfo | null` 读，通用 fallback 答 `data: []` 会让模型选择器崩在 `t.budgets.flatMap`。垫片已加显式路由答 `null`。
  - 产物目录改名（见上面「客户端现状」）。
- **`cli.json` 那两层还会丢**：本机那份升完只剩 `theme`/`session`，`plugins` 与 `keybinds` 都没了，`/btw`、`/diff`、`/plugins` 直接回到面板。**每次升级后都要重写一遍**。
- **验收入口**：`/tmp` 那份探针（`tui_drive.py` 的 SIGKILL 版）比仓库里那个稳——仓库版用 SIGTERM 收尾再 `waitpid`，而客户端在持有终端时不响应 SIGTERM，会永久挂住。

（网络：本机代理在路由器上做透明转发，`git subtree pull` 与 `bun` 直连即可；两个脚本会先看本地 `7890` 有没有在监听，只有本地 mihomo 在跑时才设代理。GitHub 拉不动时**先换代理节点**，别急着怀疑 git。）



**体积**：工作树约 159M，其中宣传视频（`packages/console/app/src/asset/lander/*.mp4`）与 `artifacts/` 占大头；
`.git` 经 `git gc --prune=now` 回收后约 84M。裁剪这些文件会让 subtree 每次都冲突，故保持原样。
