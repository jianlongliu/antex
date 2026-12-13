# 实现与验收（细节分册）

> 本文是 [README](../README.md) 的细节分册（2026-10-02 拆出）：实现过程、验证法、审批流程、排错开关都在这里，别当入门材料读。

## 实现清单

**未实现（一条也不再单独列：分类、补法、依据都在 [README](../README.md) 的「状态」那份清单里）**

**已实现（均已实测）**

- [x] **真 v2 TUI 起界** —— 顶栏、块字 logo、composer、页脚全部由垫片喂出
- [x] **提示词送达** —— `POST /api/session` → `POST …/model` → `POST …/prompt`
- [x] **真 Ante 回复** —— `ante-sdk` 连 `ante serve --stdio`；模型名、耗时、token 均为真实数据
- [x] **流式文本** —— `step.started` → `text.started` → `text.delta` ×N → `text.ended`
- [x] **推理（thinking）** —— `session.reasoning.started/delta/ended`，显示为 `+ Thought · 762ms`
- [x] **工具调用** —— 发出去的工具名按**客户端的拼法**映射，于是每一步都由客户端自己的单元格渲染，而不是通用的 key/value 块。映射表（`client_tool_name` / `client_tool_args`）：`Bash`→`shell`、`Read`→`read`、`Write`→`write`、`Glob`→`glob`、`Grep`→`grep`、`WebFetch`→`webfetch`、`WebSearch`→`websearch`、`Agent`→`subagent`、`AskUser`→`question`，另把 `Read`/`Write` 的 `file_path` 补一个 `path`（客户端只读 `path`）。实测渲染：`$ echo hi` + 输出、`✓ General Subagent — 查 activspot 是什么`、`→ Read demo.md`（探索类会被客户端并成 `Explored: 1 read` / `1 search`）、`→ Asked 1 question`（**选项不在这一格里**，见下条「提问」）。**没映射的**：`Edit`（它的单元格要预计算的 patch 元数据，硬映射只会退化成空块）、`TodoWrite`、`ViewImage` —— 保留 Ante 原名、继续走通用块（参数与输出都在）。**也没转的**：Ante 的 `ToolUpdate`（子代理排队等 slot 时才发）没转成 `session.tool.progress`——那个事件只喂单元格的 metadata 字段，而 Subagent 单元格不读它，转了界面上看不出差别。**子代理只有这一层**：Ante 不推子代理内部活动，所以块里不会长出子会话（见 [README](../README.md) 的「遗弃」）
- [x] **提问（`AskUser`）—— 选项列表** —— 工具单元格只会写 `→ Asked 1 question`：**选项在客户端自己的「表单」里**（`routes/session/form.tsx`；单选的坑位是 `string` 字段带 `options`，客户端没有 enum 字段类型），而垫片原先从不发 `form.created`、`/api/session/{id}/form` 还恒答空，于是提问在界面上等于没有选项。现在 `ToolStart(AskUser)` 除三个 tool 事件外再发一条 **`form.created`**：Ante 的 `questions[]` 逐条落成一个 field（`header`→`title`、`question`→`description`、`options[].label` 同时当 `value` 与 `label`、`multiple` 决定 `multiselect` 还是 `string`、`custom` 默认开＝允许写选项外的答案），form 的 `id` 由 `call_…` 推出（同一问不会开两次）、`metadata.tool` 指回那条调用。三条路由补齐：`GET …/form`（列在挂的那份，裸 `{data:[…]}`，schema 同 `/inbox` 一样严格）、`POST …/form/{id}/reply`、`DELETE …/form/{id}`（取消）。**答案怎么回到 Ante**：Ante **没有「作答」这个 op** —— 提问是被**下一条用户输入**结掉的（实测 `ToolStart` 之后 56 秒才 `ToolEnd{Completed}`，正是用户下一条消息到达那一刻），所以 reply 把选中的 label 拼成一条普通用户消息（`回答提问：` + 每问一行 `- <header>：<label>`）走**原本的 prompt 路由**（`session_prompt`），转录里出现的就是用户自己那句话、模型那边收到的也是它；`DELETE` 则什么都不发（Ante 撤不回，下一条消息照样结掉）。调用结束时（`ToolEnd`）按 call id 清掉在挂的 form 并发 `form.cancelled`，提示不会比调用活得久。**必须带 `location`**：客户端 store 里**第二段 switch 的开头就是 `if (!event.location) return`**（`packages/client/src/solid/data.ts`），`form.created` 正落在那道门后面——而垫片所有事件都不带 `location`，于是这条被读进来又**静默丢掉**：没有报错、没有日志、`GET …/form` 照样取得到，只按 curl 验会误判成「垫片没问题」。现在这三条 form 事件改走 `publish_located()`（事件级 `{"directory":…}`），而且 **form 对象自己也带一份**：客户端的 `removeForm` 对没有 location 的 form 一律放行（＝永远摘不掉提示）。同一支里还有 `provider.updated` / `model.updated` / `vcs.branch.updated` 那类目录事件，垫片**有意**不发它们（`permission.asked` 在前一段，所以审批一直好使）。**验证法**：`antex serve PORT` + `curl` 只能验垫片这一侧——`POST /api/session` 建会话 → prompt 一句「请调用一次 AskUser 问我…」→ `ANTE_SHIM_TRACE` 里出现 `PUB form.created` 且 `GET /api/session/<id>/form` 取得到它 → `POST …/form/<formID>/reply -d '{"answer":{"q0":"…"}}'` 回 204、列表随即为空、trace 里 `Evt::UserInput` 带的正是那条「回答提问」文本。**要算过必须进 TUI**：`script/tui_drive.py --send '18:请调用一次 AskUser 问我：午饭吃什么？两个选项：吃面、吃饭。\r' --send '45:\r' --after 45` → 屏上先出 `1. 吃面 … 3. Type your own answer` 与 `↑↓ select  enter submit  esc dismiss`，回车后转录里出现用户那条 `回答提问：` `- 午饭：吃面`、模型接着往下走（本机已实测）
- [x] **审批** —— Ante 暂停 → TUI 弹 `△ Permission required` → 在 TUI 批准 → `ApprovalResponse` → Ante 继续执行
- [x] **消息顺序与去重** —— `inbox.enqueued`+`delivered` 入列表；复用客户端提交自带的 message id。**顺序的坑**：客户端收到 `session.inbox.delivered` 会把那条 prompt **移到转录末尾**（`packages/client/src/solid/data.ts` 的 `draft.splice` + `draft.push`），而 `session.step.started` 会追加助手消息——所以垫片**必须先发 `delivered`、再发 `step.started`**，反过来就把回复画在提问上面。另有一处重复：回合结束的收尾（`take_steers`）会把**已经送达过**的 steer 消息再宣布一次，客户端于是又把它推到末尾（这一次推到回复之后）；现在 step 边界发过 `delivered` 的会记进 `Store::delivered`，收尾时用 `claim_delivered` 跳过。**验证法（不必进 TUI）**：`ANTE_SHIM_TRACE=/tmp/t.log antex serve PORT` → 建会话并发一条 prompt → `/tmp/t.log` 里 `PUB session.inbox.delivered` 必须**只有一条**，且紧跟在 `PUB session.step.started` **之前**
- [x] **多轮消息落位** —— 三条连发实测：用户与回复正确交错（前两条因排队相邻属正常）
- [x] **中断收尾** —— Esc 两下（第一下上膛、第二下中断）后 Ante 正常收尾：工具单元格变 `✗`、转轮停止
- [x] **失败可见** —— Ante 那轮失败时补发 `session.step.failed` + `session.execution.failed`（两者都必带 `error`），TUI 显示 `Error: …` 而不是空转
- [x] **会话列表 / `/sessions`** —— `GET /api/session` 列 `~/.ante/sessions/*/`（实测 209 条 = `ls ~/.ante/sessions | wc -l`、时间倒序、标题=首条用户消息；用户改过名的读 `title.txt`，见 `/rename`）。**优先读 `meta.json`；缺失时从 `events.jsonl` 兜底**——Ante 只在 `TurnEnd` 写 `meta.json`，回合没跑完的会话只有日志（见下条）。**选择器实测已列出真 Ante 会话**；**每条都报垫片自己的 location**（`prj_shim` @ `default_directory()`）——报 Ante 的真实 `dir` 会让选择器去 sync 一个 `/api/location` 答不出的目录，于是第二次打开变成 "Could not load sessions."
- [x] **恢复会话：历史渲染** —— `/sessions` 选中一条即加载历史（用户消息 + 助手回复 + 工具块）。**病根：`GET /api/session/{id}` 少了 `data` 信封**（该路由 schema 是 `{data: Session.Info}` 且 `additionalProperties:false`），客户端读 `response.data.id` 得 undefined，抛 `undefined is not an object (evaluating 'Ae.id')`，**只在界面上弹个小 toast、不换视图**——所以看着像「点了没反应」
- [x] **记录回读（打开会话时那份 transcript）** —— 打开一条会话，客户端会 `GET /api/session/{id}/message`（`limit=20&order=desc`），拿到后**按 id reconcile 整份替换**本地记录。垫片这份数据原先有两个毛病：① 会话正在跑时它回的是自己的内存副本，**而那份只有用户自己发的提示词**（助手内容一律由客户端自己从事件里折）——于是再读一次，回答、思考、工具全被抹掉，只剩一串光秃秃的用户消息（顺序看着也就错了）；② 不在跑时走的是 v1 折叠，**只认 `UserInput` / `TurnStart` / 最终文本**：思考块、工具调用、多步全丢，且 `AgentMessage` 只认「上一条是 assistant」——**插嘴一条之后，后面每一步的回答都被静默丢掉**。现在改成**一律从 Ante 的 `events.jsonl` 重放**，按 opencode 的真实形状折：**一个 step（一次模型调用）一条 assistant 消息**，内含 `reasoning` / `text` / `tool` 三种 part，工具由 `ToolEnd` 收尾成 `completed`/`error`、`UsageUpdate` 填 tokens、`TurnEnd` 收尾（失败的回合单独落一条带 `error` 的 assistant 消息）。两处 id 必须和客户端对得上，否则一次重读要么翻倍要么丢：
  - **assistant**：id = `msg_<turn_id>_<第几步>`（`step_message_id`）。活会话的 pump 与日志重放**用同一个函数算**，所以同一 step 在哪边都是同一个 id；
  - **user**：`Store.handed`（交给 Ante 的文本 → 客户端自己的消息 id）在重放时认领回去——客户端那条是它自己铸的 id，换一个就会出现两条一样的提问。`forget_sent` 会在交付时清掉映射，所以这份另存；
  - 客户端自己的会话 id 与 Ante 存档名不同时，回读要先用 `Ante::archive_of` 映射到存档（否则读的是不存在的目录，transcript 直接空）。
  **客户端补两处**（见 [client-patches.md](client-patches.md) 的补丁清单）：拉取不再丢掉「这次没提到的行」（idle / compaction / 切换 / 正在流的那一步都是客户端自己从事件折的），以及 `editText` 在缺 text part 时补建一个（重读恰好落在一步中间时，后续 delta 才不会无处可落）。**验证法**：`antex serve PORT` → `curl -s 'localhost:PORT/api/session/<存档 id>/message'`，一条多步会话应是「用户 → 每步 think/text/tool → …」，`TurnEnd` 那条带 `time.completed`；活会话再抓一遍 SSE 里 `session.step.started` 的 `assistantMessageID`，应与回读出的 id 逐条相等。**TUI 验证法**：`script/tui_drive.py --send '12:/sessions\r'`，帧里应列出真 Ante 标题；再手动选一条带工具的会话，帧里应看到 `+ Thought` 与 `✓ Bash [...]` 行（选择器里发键不落：中英文都试过，最终帧仍停在未过滤的列表上——这一步留给手） **Ante 0.3.5 起 rewind 是追加的 `SessionRewound` 记录，不再重写 `events.jsonl`**：`replay_session()` 必须按 `to`（turn id）截断，否则重开已撤销的会话会把撤掉的提示词/回合吐回来；`log_title()` 同样跳过被撤销的首条提示词。2026-11-14 已修并实测（撤销 `exit` 的那条会话，回放变为空、标题回到 `untitled`）。
- [x] **恢复旧会话后继续对话** —— 从前垫片只认「本进程第一个 prompt」建的那一个 Ante 会话（进程级 `started` 标志），此后的 prompt 一律 `UpdateSession`+`UserInput`，**从不看 URL 里的会话 id，也从不发 `Op::ResumeSession`**——消息因此进了当时那个新会话，只是事件按 `active` 路由，**看着**留在旧会话里（磁盘上则是另一条会话）。现在 `Ante.live` 记住当前连接驱动的会话：prompt 指向别的会话、且 `~/.ante/sessions/<id>/` 有存档就 `ResumeSession`（真续写，Ante 把新内容写回该 id 的日志），没有存档才 `StartSession`。**顺带处理 ResumeSession 自带的整份历史重放**：`Ante.replay_turn` 守卫把它丢掉，直到我们自己那条 `UserInput` op 触发的 `TurnStart.turn_id` 出现（该值就是那条 op 的 id）；被拒或 20s 超时则放行并清掉绑定，下一条消息重新定位。**验证法（不必进 TUI）**：`antex serve PORT` 起服务 → `POST /api/session` 建会话并 prompt 一次（Ante 那边落一条新目录 `ses_A`）→ 再 prompt `ses_A`、以及另一个已有目录的会话 → 核对各自的 `.ante/sessions/<id>/events.jsonl` 有没有收到新 `UserInput`（判据：消息落进**被指向的那条**）；同时本轮 SSE 里 `session.step.started` 只能出现一次，多于一次就是重放没挡住。垫片日志出现 `ante: 切到旧会话 <id>（ResumeSession）` 即走了恢复路径——一体化模式看 `/tmp/antex.log`
- [x] **删除会话（`Ctrl+D`，按两下确认）** —— `DELETE /api/session/{id}` → 删掉 `~/.ante/sessions/<id>/`（**Ante 自己的存档，删了所有前端都看不到**，返回 204）；id 必须是单一路径段（否则 400），没有存档回 404，正在跑的那条拒删（400，先 Esc 中断）。**要删的是 Ante 的存档名，而客户端新会话用的是它自己编的 id**（`StartSession` 不接收 id，Ante 自己铸 `ses_01M3…`）——靠 `Evt::SessionStart` 里带的 `session_id` 建立对应（`Ante.archives`），否则按客户端 id 删会 404。**顺带修掉两个「会话凭空消失」**：① 列表原先只读 `meta.json`，而 Ante **只在 `TurnEnd` 写它**——回合没跑完（卡在提问 / 被杀）的会话只剩 `events.jsonl`，于是从列表里消失；现在缺 `meta.json` 就从日志取首条 `UserInput` 当标题、首个事件时间当创建时间（模型回落到当前配置）。② 续写判据同样从「有 `meta.json`」改成「有目录」，再进而是在 resume 前把缺的存档补出来（见「存档修复」），这种会话被打开时不会**另开一条新会话**、历史也不会少一半。**已知边界**：删完若还有**孤儿 Ante 进程**（`fuser -k` 只杀垫片，`ante serve --stdio` 子进程还活着），它退出时会把 `meta.json`/`dialog.json` 写回目录（实测复现，`events.jsonl` 不会回来）——真要清干净就确认目录不在了。**验证法（不必进 TUI）**：`antex serve PORT` → （a）`curl -X DELETE localhost:PORT/api/session/<编的 id>` → 404；（b）`POST /api/session` 建会话 + prompt 一次 → 用**客户端那个 id** 删 → 204 且 Ante 目录消失、垫片日志出现 `session: 删除会话 <id>（存档 …）`；（c）挑一条没有 `meta.json` 的存档（`ls ~/.ante/sessions/*/meta.json` 比对）→ 列表能看到它，prompt 一次垫片日志出现 `切到旧会话 …（ResumeSession）` 且新事件落进**同一个**目录
- [x] **插嘴 / 排队（`Ctrl+S`）** —— opencode 的提交带 `delivery`：`steer`（回车，默认）走 Ante 的 **`Op::Steer`**，插进正在跑的那一轮；`queue`（`<leader>return`）**由垫片自己持有**（`Store::pending`），到回合边界（`TurnEnd`）才作为 `Op::UserInput` 交给 Ante——Ante 撤不回已提交的输入，放在垫片手里「插嘴 / 删除」才都算数。补齐 inbox 三件套：`GET …/inbox`（列出持有的条目，字段含 `delivery`/`payload.text`）、`PATCH …/inbox/{id}`（`{"delivery":"steer"}` 插嘴、`"queue"` 保持；该条已交给 Ante 时回 **409**）、`DELETE …/inbox/{id}`（丢弃；同样对已交给 Ante 的回 409）。**客户端侧补了上游没有的键位**：`ctrl+s`（见 [client-patches.md](client-patches.md) 的三处补丁）
- [x] **「未送达」标记（插嘴 / 排队的消息，模型读到没有）** —— 递出去 ≠ 模型看见了：`Op::Steer` / `Op::UserInput` 只是**递给** Ante，`Evt::UserInput` 也只是 Ante **收下**（实测工具还在跑时就发），真正进上下文是**下一个 step 开始**那一下。所以 `session.inbox.delivered` 不再在提交时发：收 `Evt::UserInput` 只把该条记进 `Store::acked`，等 `session.step.started` 才发 `delivered`（`take_acked`）；`TurnEnd` 把仍没送到的（`take_steers`）按已送达收尾——否则角标会一直挂着。`flush_queue` 与 `PATCH …/inbox/{id}` 也只把持有时那条改成 `steer`（**不**算送达），「已交给 Ante 的改不回去」由此自洽。客户端在消息下方画一枚**斜体 `Pending...`** 角标，队列 dock 从 `N queued` 改成 `N Pending... · 内容`（`routes/session/index.tsx`）。**验证法（不必进 TUI）**：`antex serve PORT` → `POST …/prompt`（`delivery: steer`）后立刻 `GET …/inbox` 应看到那条挂着；`ANTE_SHIM_TRACE` 里 `Evt::UserInput` 之后**不能**紧跟 `PUB session.inbox.delivered`，要等该轮的下一个 step。**TUI 验证法**：`script/tui_drive.py --send '8:请调用一次 Bash 跑 sleep 30，然后再汇报。\r' --send '22:插一句：结束后末尾加一行 END。\r'`，插嘴那条的角标应一直挂到 `sleep` 跑完、下一步开始
- [x] **多标签（session tabs）临时关掉** —— 垫片现在按会话建独立 Ante runtime，多会话可以并发；但 opencode 的 tabs 仍被强制关闭：每个标签会预取所有会话的 message / pending / permission，客户端状态同步还没按多 runtime 验证。入口留在 `~/.config/opencode/cli.json` 的 `tabs.mode = "off"`；要开先理清客户端预取行为
- [x] **Ante 做不了的入口从界面里摘掉** —— 见 [client-patches.md](client-patches.md)
- [x] **思考块按时收尾** —— 真 server 的推理是「一次性 `reasoning.ended` + 全文」，Ante 是流式 delta、而聚合的 `Thinking` 要等整步结束才到（实测比正文晚 1 秒以上，期间那行 `Thought` 一直转圈）。垫片自己缓存 delta，遇到首个正文 delta / 工具调用 / 回合结束就把 `reasoning.ended`（带缓存全文）补在正文前面，顺序回到标准的 `reasoning.ended` → `text.started`
- [x] **首 token 那几秒不空屏** —— 实测「提交 → 模型吐第一个字」有 **2.3 秒**（思考型模型预填期间不产出任何内容），那段的转录区**一片空白**，只有页脚在动；垫片造不出不存在的 part（硬塞会留下假 `Thought` 行）。改成客户端补一行占位（`routes/session/index.tsx`：会话在跑、且没有任何未完成的助手消息时画 `⠦ Thinking`），实测空窗 **2341ms → 169ms**，真推理行一到即接管（见 [client-patches.md](client-patches.md) 的第四处补丁）
- [x] **模型选择** —— `/api/model`、`/api/provider` 由 **`ante catalog` 的合并目录驱动**，再筛成「**连得上的**」：有 env key（进程环境或 `auth/api_keys.json`）、有 OAuth 凭证（`auth/<preset>.json`）、或本来就免凭证的才列（`settings.json` 那对永远保留）。**口径跟 Ante 自己的 `/providers` 一致**——合并目录是「Ante 能跑的全部」，把没凭证的也列出来只会换来一次失败的回合；用户的 `catalog.json` 只是这份列表的一部分，**内置供应商（`openai-subscription`、`antix` …）只存在于合并结果里**，只读那个文件就永远选不到它们（实测：旧口径 81 个模型 / 9 个 provider，新口径 112 个模型 / 11 个 provider，`/connect` 签完 ChatGPT 会变成 12 个）。默认项取 `settings.json` 的 `provider`+`provider_model` 并排在首位；客户端选的模型在建会话与 `POST …/model` 两条路径都会下发 Ante（对应 `StartSession` / `UpdateSession`）。**会话对外报的模型**跟客户端走：建会话时记下 body 里的那对、切模型时就地更新，`GET /session/{id}` / 会话列表 / 历史回放各读各的（内存副本或 Ante 自己的 `meta.json`）；只有客户端一次都没选过才回落到 `settings.json`——之前这几处一律报 `settings.json` 那对，于是列表里显示着一个该会话从没跑过的模型。
- [x] **`/connect`：Ante 的供应商登录** —— opencode 的 `/connect` 读的是 `GET /api/integration`（integration = 要凭证的服务），而 Ante 的 provider 正好同构（`auth.bearer.env_key` / `auth.bearer.oauth_preset`），所以是**翻译**不是打桩：每条 provider 一条 integration，方法给 `oauth` / `key` / `env`，已持有凭证的报成 connection（`auth/api_keys.json` 的 key、`auth/<preset>.json` 的 OAuth）。**签名三条路**：① `POST …/connect/key` 把 key 写进 Ante 自己的 `auth/api_keys.json`（读-改-写 + 临时文件 rename，权限 600，首次写入前留一份 `.bak`）；② **ChatGPT（`oauth_preset = openai`）由垫片自己跑** Codex OAuth——`client_id=app_EMoamEEZ73f0CkXaXp7hrann`、`redirect_uri=http://localhost:1455/auth/callback`、`id_token_add_organizations` 与 `codex_cli_simplified_flow` 全部**从 Ante 二进制里读出来的**（`strings`），PKCE S256 + 本地回调 + 令牌交换，成功后写 `~/.ante/auth/openai.json`；③ **Antix 交给 `ante auth login antix`**（子进程带 `Authorize URL:` 那行取出来交给对话框，退出码定成败，取消即 kill）。**Anthropic 订阅明确报「还没实现」**（它的端点与回调在二进制里不成套，宁可说不做）。`/api/credential` 的 list / delete / activate 一并接上（delete 删的是 Ante 那份真凭证）；rename 拒绝，因为 Ante 的凭证按供应商命名、没有标签可改。
- [x] **`shift+tab` 切权限模式** —— 三项**直接用 Ante 自己的说法**（`auto`/`strict`/`yolo`，不经过 opencode 的 build/plan 再翻译），实测 composer 循环 `Auto → Strict → Yolo`，且**以 `settings.json` 里配的那个打头**；切换是真差别（`strict` 下危险命令弹审批）。**agent 是在「建会话」的 body 里传的**（`{agent, id, model, location}`），不是发消息时
- [x] **boot 接口全套** —— `health` `location` `fs/list` `agent` `provider` `model` `config` `vcs` `project` `plugin` `migration` …。**`/api/health`（同 `/api/info`）的版本自报**：`version` = **Ante 后端版本**（启动自检时 `ante --version` 读到的，如 `0.2.5`；读不到则 `unknown`），`antex` = **构建日期**（`build.rs` 烤进去，如 `2026-09-29`——垫片自己没有发布节奏，跟着 Ante 和 opencode 走，日期就是它的版本）。响应还带 `urls`/`paths`，凑齐客户端 `ServerInfo` schema 声明的字段。**首页右下角就渲染这两项**（见 [client-patches.md](client-patches.md) 的第五处补丁）。**验证法**：`antex serve 41999` 后 `curl -s localhost:41999/api/health`，与 `ante --version` 对照
- [x] **`@` 文件补全** —— 垫片**自己读文件系统**（Ante 无文件 API）：`/api/fs/list` 列目录、`/api/fs/find` 递归搜索（跳过 `.git`/`node_modules`，深度≤6、limit≤50）。实测敲 `@` 列出家目录、输入 `main.rs` 命中真文件
- [x] **`/rename`** —— `PATCH /api/session/{id}`，body 里三个键只有 `title` 是 Ante 真有对应的：对**当前那条**会话发 Ante 的 `SessionUpdate{title}`（真标题——Ante 自己的前端也看得见，resume 也带回来）；别的会话 Ante 没有「改那一条」的 op（只有 `StartSession` 时定目录、`UpdateSession` 改当前），**不为改名去 resume**（那条路会把整份历史重放灌进正在看的会话），于是改名只落**垫片自己的 `title.txt`**。会话列表与选择器读的正是它：`derived_title()` = `title.txt` → `meta.json` 的 `first_user_message` → 日志首条 `UserInput`。**不写 `meta.json`**——Ante 会整份重写它，而且它本来就没有 title 字段（实读一份：id/provider/model/enable_auto_memory/dir/first_user_message/message_count/usage/duration/started_time）。Ante 那边报来的 title（`Evt::SessionStart`/`SessionUpdated`，含别的前端改的）会镜像进 `title.txt`，两边不打架；改名收尾发 `session.renamed`。**验证法**：`antex serve PORT` → 建会话 → `curl -X PATCH localhost:PORT/api/session/<id> -H 'content-type: application/json' -d '{"title":"改名了"}'` 应回 **204**；`GET /api/session` 里那条 title 变成「改名了」；再 `-d '{"title":""}'` 清掉，标题回到首条消息；改当前会话时 `ANTE_SHIM_TRACE` 里应出现 `Op::UpdateSession` 与 Ante 回的 `SessionUpdated`。**回退**：删掉 `~/.ante/sessions/<存档>/title.txt` 就回到派生标题（Ante 的文件一个没动）。**标题里的控制字符**（换行/制表/C0/C1）在落 `title.txt`、`entry["title"]` 与 `session.renamed` 之前由 `clean_title()` 换成空格——窗口标题要走 OSC，客户端原生控制只收可打印文本，漏一个换行就能把整个 TUI 崩掉（2026-11-14，见 [pitfalls.md](pitfalls.md)）
- [x] **`/copy`、`/export`** —— `GET /api/experimental/session/{id}/export` → `{data:{info, messages}}`：`messages` 就是「记录回读」那份重放（同一个 `replay_session`，客户端 `formatSessionTranscript` 直接吃得下），`info` 复用会话信息但 **`time.created` 必须是数字**（字符串会让客户端抛 RangeError）。`sanitize` 查询参数**有意忽略**：载荷是 Ante 的日志原文，垫片不改写路径。**验证法**：`curl localhost:PORT/api/experimental/session/<id>/export` 应拿到非空 `data.messages`，与同一条的 `/message` 逐条相等
- [x] **`/stats`** —— `GET /api/experimental/session/stats`，数字全部来自 Ante 自己写的 `meta.json`：`sessions`、`tokens`（input/output/cache read/cache write；Ante 不单列 reasoning，所以那一项是 0）、`activity`（按会话开始那天的**本地**日期，客户端日历按天分桶）、`models`（按 provider+model 分组）、`streak`（`activity` 里最长连续天）。两处是近似/派生，写明：`prompts` 数 `events.jsonl` 里 `UserInput` 出现次数（meta 里没有这个数），`steps` = Σ`message_count`（一次模型调用 ≈ 一条助手消息）。**Ante 没写的报 0，不猜**：协议里没有报价 ⇒ `cost: 0`；子代理只是父回合里一次 `Agent` 调用 ⇒ `subagents: 0`；工具明细 `{mode:"none"}`（客户端会传 `tools` 查询参数，垫片不做那几种模式）。只统计**Ante 写过 meta 的会话**，且先按 `from` 过滤再读日志（客户端一次要一年，读 159MB 日志不划算）。**验证法**：`curl 'localhost:PORT/api/experimental/session/stats?from=0'`，与 `ls ~/.ante/sessions | wc -l`、任取一条 `meta.json` 的 usage 对照；把 `from` 设成未来应回全 0 且 `activity: []`
- [x] **`/skills`** —— `GET /api/skill` 优先回 **Ante 播报的清单**（`SessionInfo.skills`，随 `SessionStart`/`SessionUpdated` 来）——那才是真能调用的集合（含项目域与 `no_skills`）；首轮提示词之前 Ante 还没播报，退到**磁盘扫描**兜底（`~/.ante/skills`、`~/.ante/.system/skills`、`<cwd>/.ante/skills`，取 `<name>/SKILL.md` 的 frontmatter）。客户端只用 `id`/`name`/`description`、选中插入 `@<name>`，而技能清单本来就在 Ante 的 system prompt 里，所以 `Op::UserInput` 纯文本就够、不用额外传参。**验证法**：`curl localhost:PORT/api/skill` 应列出本机真技能（`repo-workflow`、`writing-docs` 等，各带 description）；进 TUI 敲 `/skills` 应弹选择框、选中后输入框出现 `@名字 `
- [x] **会话内 `/cd`：明确报错而非静默** —— Ante 的目录在 `StartSession` 时由 `SessionRequest.cwd` 定死，`SessionUpdate` 里没有目录字段，`~/Projects/ante` 全仓也没有换目录的 op。原先这条路由落通用 fallback（200 + 空 data），客户端把它显示成 `UnexpectedStatus: 200`（`POST /api/session/{id}/move` 的 schema 要 204）；现在回 **400 + 人话**（「Ante 的会话目录在建会话时就定死了…要换目录请开一条新会话」），TUI 放进 toast。**没做「按新目录重开会话」的退化**：历史留在旧会话、列表里多一条，代价比收益大（只在 README 待定里留着）
- [x] **次要事件** —— `session.step.streamed`（每个 step 一次，`ensure_streamed!`）、`session.renamed`（新会话首条消息定标题；`/rename` 与 Ante 自己报来的改名也发这条）、`session.model.selected`（切模型，带 `previous`，读旧值在覆写之前）。`instructions.updated` 不适用（Ante 无此概念）

- [x] **待办（`▼ Todo`）** —— 2026-11-02 补上，两处缺一不可：
  - **`StartSession.include_tools` 要 `TodoWrite`**。Ante 0.3 的默认工具集是 Bash/Read/Write/Edit/Glob/Grep/WebFetch/Agent/AskUser，**没有 TodoWrite**——不显式要的话模型会直接回「我没有这个工具」（`ante serve --stdio` 直连、`include_tools:["TodoWrite"]` 后同一条提示词就能 `ToolStart{tool_name:"TodoWrite"}`，已实测）。而 **`SessionUpdate` 与 `ResumeSession` 都不带工具集参数**，所以只有新建会话这条路能带上：**升级前就开着的旧会话要重开才有待办**。
  - **工具名要转成 `todowrite`**。客户端不调接口取待办：`util/todo.ts` 的 `sessionTodos()` 从消息里找**最后一次** `todowrite` 调用、解析 `state.input.todos`，而且是**精确字符串匹配**（`item.name === "todowrite"`）。垫片原先保留 Ante 原名，于是侧栏整块不画、转录里那次调用只画成通用 key/value 块。Ante 的 `todos` 字段本来就是 `{content, status}` 形状，`parseTodos()` 直接吃得下（多出来的 `activeForm` 被忽略）。
  - **只显示最后一次**：Ante 的 `TodoWrite` 是全量覆盖语义，与客户端「取最新一条」的假设一致，不会丢状态。
  - **验证法**：`tui_drive.py --cmd "~/.local/bin/antex PORT" --send '6:用 TodoWrite 建一个三步计划，只完成第一步\r'`，侧栏应出 `▼ Todo` 带 `[•]` 进行中 / `[ ]` 待办；`cargo test tools_the_client_draws_get_its_name` 钉住改名。

- [x] **`/compact` 与自动压缩** —— `POST …/compact` → Ante 的 **`Op::Compact`**（真压缩，不是假动作）。Ante 0.4 用 **`Evt::CompactStart` / `CompactEnd{summary}`** 报进度：`Some` 写 `compaction.ended`，`None` 写 `compaction.failed`；没有内容可压时 Ante 发一条 `Info`（headline 含 `nothing to compact`），同样开/闭一行。**`reason` 按本进程是否收到过客户端 `/compact` 请求区分 `manual` / `auto`**；自动压缩完全由 Ante 后端按模型 catalog 的 `compact_at`（默认 `context_limit` 的 90%）触发，垫片不自己发起。另补 **inbox 握手**（`enqueued`+`delivered`），否则客户端把队列项一直挂在底部不落正文。
- [x] **多会话 runtime 与资源上限** —— 每条活跃会话一个 `ante serve --stdio`；`ANTEX_MAX_RUNTIMES` 默认 8，达到上限先回收最久空闲的 runtime，全忙时 prompt 回 429；空闲回收 `ANTEX_RUNTIME_IDLE_SECS` 默认 1800 秒。`/api/health` 把 shared 连接与每个 runtime 的 link 聚合成 `degraded` / `ante.runtimes`。
- [x] **SSE 游标与消息 ledger** —— `/api/event` 每帧带单调递增的 SSE id，环形缓冲 1024 帧；带 `Last-Event-ID` 重连按游标补发，跨进程的旧游标按新连接重放。已接受 prompt 的幂等收据持久化在 `~/.local/state/antex/message-ledger.json`（24 小时、4096 条上限），重启后同 message id 返回原回执。
- [x] **客户端实际调用的接口全覆盖** —— 对照一次完整使用过程收集到的 **32 条请求**，补齐了原先漏掉的 9 个：`/api/form`、`/api/shell`（GET+POST）、`/api/reference`、`/api/integration`、`/api/project`（**裸数组**，同 `/api/config`）、`/api/mcp/resource`（`{resources,templates}`）、`/api/vcs/base`（`data: null`）、`/api/vcs/diff`、`/api/experimental/session/{id}/terminal`（`{data}`）。Ante 没有这些数据，**但形状严格照 schema**——原先落到通用 fallback，它多带一个 `info` 字段，恰好违反这些路由的 `additionalProperties:false`，客户端会把整个响应校验掉、面板**静默为空**
- [x] **Herdr 上报** —— 跑在 herdr pane 里时由**垫片自己**把 pane 状态（`idle`/`working`/`blocked`）与 Ante 会话 id 写成 **OSC 7501**（herdr-core 唯一的通道；老 `herdr pane report-agent` 在 herdr-app 的 `wZ:p1` pane id 下全部静默失败），压过 herdr 内置的「把客户端认成 opencode」的检测。见 [pitfalls.md](pitfalls.md) 的「Herdr 集成」
- [x] **贴图（图片附件）** —— 客户端把粘贴的图作为 `data:` URL 放进 prompt body 的 `files`，而 **Ante 协议里没有图像字段**（`Op::UserInput(String)`，只有文本）。垫片走 Ante 自己认的那条路：**把图落盘到 Ante 的 paste 缓存（`$TMPDIR/ante-paste-cache/`）并在文本末尾追加 `@路径`**——Ante 的 TUI 和它的 ACP 前端都是这么送图的。细节与坑：
  - **必须压**：Ante 对超过约 240KB base64（≈170KB 原文件）的图是**丢弃**（给模型一句「图太大」），不缩放；实测 2400×1600/118KB 能读、2000×1400/15.5MB 读不到。垫片自带阶梯压缩（`src/attachments.rs`，`image` crate：长边压到 ≤1568，PNG 源优先 PNG、照片走 JPEG 质量阶梯），目标 ≤160KB，达标即停。
  - **回显**：客户端自己不带图（源码注释写明 file 内容由 server 加载），所以垫片把压好的图塞回 `files`（`{data, mime, source:{type:"inline"}, name}`）——`payload.files` 给 inbox、message 对象的 `files` 给转录区。**没开 TUI 的图片预览开关时，转录区只显示一个 ` file <名字> ` 标签**。
  - **`Evt::UserInput` 的回显会变长**：Ante 会把提及展开（提到某目录时加一段 `<folder-structure>`），所以「消息送达没」的比对不能拿用户原文比——垫片另存「实际发给 Ante 的那份文本」（`Store::sent`，按 inbox id），比对时先剥掉展开段。
  - **`file://` 附件**（`@` 补全带上的文件）**不加提及**：客户端文本里本来就有 `@路径`，Ante 自己会读；只回显。
  - **历史回放**：Ante 日志里存的是带提及的文本，回放时把垫片自己暂存的提及（文件名前缀 `antex-`）反解回附件，并把提及与展开段从正文里去掉；缓存文件已被清掉就保留提及原文（对应 Ante 自己的「附件过期」语义）。名字里的时间戳在前（`antex-<纳秒>-<pid>-<原名>.<ext>`），所以原名的数字后缀不会被当成时间戳吃掉。
  - **本机开关**：`~/.config/opencode/cli.json` 里 `session.image_preview`（转录区）与 `prompt.image_preview`（输入框上方）默认都是 off——本机已开；终端要支持 kitty 图形协议（本机 Ghostty 支持）。⚠ **这份文件会被客户端整份重写**：在配置对话框里改任何一项，它按内存里的配置写回文件，**不在内存里的键就跟着没了**；而**读不到文件 = 空配置**（不是「回落到默认」，是什么都没有），于是两个不想要的默认同时回来——预览 off、**`tabs.mode` 缺失 ⇒ `resolve()` 判成 `auto` ⇒ 标签栏开**（`tui/config/index.tsx`；A/B：`off` 无标签栏、`on` 时顶栏出现会话名 + `+`）。**症状与判据**：转录区只剩一个 ` file <名字> ` 标签、输入框上方空着 ⇒ 先看这份文件里那几个键在不在，**不要去查垫片的回显**（回显一直是好的）。
  - **垫片兜底（`.6` 起钉三层）**：一体化模式启动客户端前，读客户端那份 `cli.json`——`OPENCODE_CONFIG_DIR` **就是配置目录本身**（客户端把它直接当 `Global.Path.config`），`$XDG_CONFIG_HOME`、`$HOME/.config` 两个 fallback 才是它的父目录——把文件没说的键补进 `OPENCODE_CLI_CONFIG_CONTENT`（客户端把这份内容**深合并、覆盖在文件之上**，见 `cli/src/config/config.ts` 的 `merge(file, env)`），所以改写/丢失文件都翻不了盘；文件里**写了**某个键（哪怕 `false`/`"on"`）或用户自己设了这个变量，垫片对该键不插手。补的是三样：`tabs.mode:"off"`、两处 `image_preview:true`、以及「做不了的命令」那七个 `keybinds` 置 `"none"`；`plugins` 走**并集**——数组在合并里是整体替换，所以要把文件原有条目（如 `./herdr-opencode`）搬过来再补 `-opencode.*`。手动连的客户端收不到注入，`antex serve` 的提示会把这条前缀原样打出来。
  - **附件被丢时不再静默（`.6` 起）**：`data:` 附件超过 20MB、base64 解不开、或类型 Ante 读不了时，垫片会把「附件没有发出去：<原因>」写进**交给 Ante 的那份文本**（模型不会当自己看过图），并在屏幕上弹一张 `omarchy-osd` 卡片（同剪贴板补丁那套；非 Omarchy 上就是没卡片，只剩日志）。**别指望客户端显示原因**：非 2xx 只有状态码能到客户端（`client/src/promise/generated/client.ts` 把正文丢了），而客户端可能用本地乐观副本盖掉服务端改写的正文——所以给人看的那条走卡片。
  - **请求体上限（`.6` 起）**：客户端把**原始**图当 `data:` URL 塞进 prompt body，屏幕截图转成 base64 轻易到几 MB，而 axum `Json` 抽取器**默认只收 2MB**，超了回 `413 Payload Too Large`（`Failed to buffer the request body`）——客户端只报发送失败，垫片日志一行都没有，看着像随机（小图能过）。垫片把上限抬到 **32MB**（`src/main.rs` 的 `MAX_REQUEST_BYTES` + `DefaultBodyLimit`），解析之后再交给压缩阶梯。**验法**：`antex serve PORT` → 建会话 → `POST …/prompt` 带一个 3MB 左右的 `data:` URL（`delivery:"queue"` 就不会真的交给 Ante），应回 200 而不是 413。
  - **验证法**：`cargo test`（8 项：压缩达标、提及转义、回显形状、日志反解、未知类型丢弃）；端到端 —— `antex serve PORT` → `POST /api/session` 建会话 → `POST …/prompt` 带上 `files:[{uri:"data:image/jpeg;base64,…", name:…}]` → `~/.ante/sessions/<新目录>/events.jsonl` 里 `UserInput` 应带 `@…/ante-paste-cache/antex-…`，`AgentMessage` 应能复述图里的字（实测 510KB 的图压到 152KB 后模型仍读出「SHRINK-7」）
- [x] **事件流（SSE）** —— `{id, type, created, data}` 帧，首帧 `server.connected`
- [x] **断线重连（Ante 掉了自己爬起来）** —— 原来 `spawn_ante` 里事件流一断只写一行日志：`ops` 留着旧句柄、`health` 照答 `healthy: true`、之后的每条 prompt 静默丢弃。现在拆成「连接 / 泵事件 / 重连循环」三块：
  - **状态**：`Link::{Connecting,Up,Down{reason,since,attempt}}` 进 `/api/health`；转录里「后端没了」那行按 `OFFLINE_NOTICE_FLOOR = 20s` 节流（`notice_due()` 取槽，两个调用方不会各发一条）。
  - **退避**：`reconnect_delay()` 首次 1s（多数情况是主机刚被人重启），封顶 30s；连接**活过 `LINK_HEALTHY = 5s`** 才把失败计数清零，否则「一启动就死」的后端会被永久按 1s 重试。断线时 `forget_link_state()` 清掉「它驱动的会话 / 重放判定 / 挂着的审批 / 在跑的回合」——留下的会被当成新连接的事实。
  - **排队不丢**：断线期间提交的 prompt 不进 Ante，也不丢，留在 `Store::pending`（客户端看到的是那段 `session.step.failed` + 排队标记）；重连后 `flush_after_reconnect()` 先切回那条会话、再交队列；顺手把界面上那行 spinner 收掉。
  - **回合进行中掉线是特例**：Ante **只在 `TurnEnd` 写 `meta.json`/`dialog.json`**，所以回合没跑完就被杀的会话在盘上**只有 `events.jsonl`**——目录在、`ResumeSession` 却回 `Failed to resume session: No such file or directory (os error 2)`。垫片原判据 `stored_session()` 只看目录存不存在，于是排队的消息被投进这条打不开的会话，Ante 回 `session not initialized`，**消息就没了**。现在：`resumable_archive_of()` **先把缺的那份存档补出来**（见下条「存档修复」），补得出来就照常 `ResumeSession`，接着原会话聊；只有日志里一条提示都没有、补不出来时才走「新开一条」并把排队消息带走。`Replay::Unresumed`（Ante 仍拒绝，或等不到它自己那个 turn）时把已递出去的消息**退回队列**并在转录里说明——否则一次静默的上下文断档，用户只会看到「回复忽略了上文」。
  - **验证法**（不必进 TUI，端口别用 41999——那是本机 TUI 占的）：`antex serve PORT`（带 `ANTE_SHIM_TRACE=/tmp/trace.log` 更好）→ `POST /api/session` → prompt 一条**至少跑 8 秒**的（例如让它跑 `sleep 8`）→ 3 秒后 `kill $(pgrep -P <shim pid> -f 'ante serve --stdio')` → 掉线期间再 prompt 一条 → 期望日志：`事件流结束；1s 后重连（第 1 次）`、`未连接…排进队列等重连`、`已连接，开始转发事件`、`排队消息 … 交给 Ante`、`…已被 Ante 收下`、`…送达（模型开始读）`，SSE 里出现对应行的 `session.execution.succeeded`。**回合之间**掉线（第一条跑完再 kill）应仍走 `切到旧会话 …（ResumeSession）`，上下文接着上——两条都要跑，只测一条会把另一边测坏。
  - **存档修复（`src/repair.rs`）**：Ante 只在 `TurnEnd` 写 `meta.json` 与 `dialog.json`，于是**首回合被杀**的会话盘上只剩 `events.jsonl`，`ResumeSession` 回 `Failed to resume session: No such file or directory (os error 2)`。隔离 `ANTE_HOME` 实测 Ante 0.3 的判据：`meta.json` 缺 → 拒（`dialog.json` 在不在都一样）；`dialog.json` 缺 → 拒（`meta.json` 在不在都一样）；两份都在 → 恢复，`marks`/`system`/`told_environment` 缺了也不影响。所以判据从「有 `meta.json` 才算存档」改成「**能补出缺的那份**就能恢复」：只缺摘要就补 `meta.json` 并原样保留 Ante 自己的 `dialog.json`（那是模型真看到的上下文，比重建的忠实）；两份都缺才按日志重建（`UserInput`→User/Text、`Thinking`/`AgentMessage`/`ToolStart`→Model 的 Parts、`ToolEnd`→User 的 ToolResult，`status: exited\nexit_code: N\n\nstdout:\n…` 与 Ante 自己写的一致）。**两个坑**：① `dir`/`provider`/`model` 日志里根本没有（被杀存档的第一行就是 `UserInput`，没有 `SessionStart`），写成空串会让 Ante 回 `Failed to resume session: session cwd does not exist: `——必须由调用方用本会话当前的值兜底；② 重建的 `dialog.json` **不写 `marks`**——它的 `len` 是 Ante 自己消息列表中的位置，日志推不出来，写错会让 `/undo` 截在错的地方，不写只是那一轮不能回溯。**验证法**：`cargo test repair`；端到端则用隔离 `ANTE_HOME` 跑一条长命令（`sleep 30`）→ 中途 `kill -9` 掉 `ante`（按 `/proc/<pid>/environ` 匹配，别用 `pkill -f`，匹配串会把执行它的 shell 一起杀掉）→ 确认存档只剩 `events.jsonl` → `antex serve PORT` → `POST /api/session/<id>/prompt`（正文放在顶层 `text` 字段）→ 日志出现 `从 events.jsonl 重建 …` 与 `切到旧会话 …（ResumeSession）`、`dialog.json`/`meta.json` 出现、**同一个会话 id** 里多出问答，且模型能答上崩溃前那条命令的细节。
- [x] **`!` 命令（composer 里 `!cmd`）** —— 客户端把 composer 切到 shell 模式后发 `POST /api/session/{id}/shell`，垫片翻成 Ante 的 `Op::ShellInput`。
  - **契约（实测 0.2.14）**：`ShellInput(String)` 进，`Evt::ShellOutput{command, stdout, stderr, exit_code}` 出，**一问一答**，没有中间进度；`exit_code` 是 `Option<i32>`（被信号杀掉时为空）。**输出也落盘**：`events.jsonl` 里会有一条 `ShellOutput`，`replay_session` 把它折成一条 `type: "shell"` 的行（不属于任何 step，因为它不对应模型调用），所以会话重新打开时那段 `!cmd` 还在。`parent` 字段就是发它的 op id —— 这是唯一能把答案对回请求的东西。
  - **HTTP 是同步的，这是对的**：客户端的 transport 注释写明「The HTTP response is the completion signal」，它靠 `session.shell.started/ended` 画行、靠这条请求结束收尾。所以垫片**阻塞等**（上限 600 秒），拿到 `ShellOutput` 才回 204。别改成「立刻 202 + 异步补事件」——那会让客户端以为命令瞬间完成。
  - **id 对回**：`ShellInput` 不带 session，答案只带 `parent`。所以垫片发 op 前把自己的 op id 连同 `{sessionID, shellID}` 存进 `Ante::shell_waits`，pump 收到 `ShellOutput` 时按 `parent` 取走并发布两条事件；shellID 用 `sh_<op 的 ULID>`（客户端 shell id 的前缀是 `sh_`）。
  - **必须先 `active`**：pump 对**任何**事件都要先能判定「这条属于哪条会话」，`active` 为空时在 match 之前就 `continue` 了 —— 所以路由在发 op 前要像提示词那样设一次 `active`，否则命令跑了、`ShellOutput` 也回来了，事件却一条不发（症状：HTTP 204、屏上什么都没有）。
  - **重放守卫要认得自己那一份**：切会话要先 `attach_session`，它会武装重放守卫（等这个连接的 `TurnStart` 才解除），而 shell 不会产生 `TurnStart`。于是「切过去再 `!cmd`」的输出会被当成重放吞掉。判据是 `shell_waits` 里有没有它：**在等的那一份放行，其余仍是重放**（历史里的 `ShellOutput` 确实该丢，客户端已从 `/message` 画过）。
  - **回合进行中拒绝**（409 + 文案）：Ante 一次只驱动一个回合，`ShellInput` 塞进运行中的回合虽然协议不拦，但它的事件会和回合的交错，TUI 上的 `$ cmd` 行会插进回答中间。
  - **`Shell.Info` 的假字段**：客户端要 `file`/`pid`/`cwd`/`shell`，Ante 一个都不给。`file` 填 `shell:<id>`（只是给界面显示，客户端不会去读它——输出已经随事件到了）；`cwd` 填 `default_directory()`（Ante 实际在自己的 cwd 里跑，这是垫片能看到的最接近的值）；`shell` 填 `sh`。
  - **验证法（数据面）**：`antex serve PORT` → `POST /api/session` → `POST …/shell -d '{"command":"echo hi; echo oops >&2; exit 3"}'` 应在零点几秒内回 **204**，`ANTE_SHIM_TRACE` 里先后出现 `PUB session.shell.started` 与 `session.shell.ended`，后者的 `output.output` 是 `"hi\noops\n"`、`shell.exit` 是 3；再用事件里的 `shell.id` 打 `GET /api/shell/{id}/output` 与 `GET /api/shell/{id}`，应分别答那一页输出与那条 Info。**另一条必须单独验**：先给别的会话发提示词把连接切走，再 `!cmd` —— 这条走的是「切会话 + 重放守卫」那段，最容易漏（漏了就是 204 但无事件）。**忙碌**：`POST …/prompt` 一条长回答后立刻 `POST …/shell`，应回 409。
  - **验证法（画面）**：`tui_drive.py` 进会话发 `9:!echo hi` + `10:\r`（`!` 是 composer 的 shell 模式前缀，不是斜杠命令），屏上应出 `$ echo hi` 与 `hi`；`!printf bad; exit 7` 应多一行 `Command exited with code 7`。
- [x] **回溯（`/undo`、`/redo`）** —— 客户端的两步 revert 接在 Ante 的 `Op::RewindSession` 上。
  - **契约（实测 0.2.14）**：`RewindSession{to}` 的 `to` 是 **turn id**，也就是提交那条输入的 **op id**（`Evt::TurnStart` 报的就是它）；成功回 `Evt::SessionRewound{to}`，忙/不可恢复回 `Evt::Error`。**它会真的改 Ante 的盘**：`events.jsonl` 被截断到边界之前、`meta.json` 的 `message_count`/`usage` 清零——不是前端遮一层。之后的对话从边界继续，同一个会话 id 不变。`CompactStart` 或换过 provider 之后的老 turn 不保证能回溯，Ante 会明着拒。
  - **两步语义**：客户端 `/undo` 只 `stage`（记边界），真正的截断发生在**下一次提交**时的 `commit`。所以 stage 只登记、不发 op，commit 才发；`/redo` 是 `DELETE …/revert`，因为 stage 只是垫片自己的账，清掉即可。
  - **id 翻译是这层唯一的真难点**：客户端用 message id 指边界，Ante 要 turn id，两者毫无结构关系。映射在发 prompt 时埋（`note_turning`：op id → 客户端 message id），由 `TurnStart` 认领（`take_pending_turn`）。**键必须是 archive id**：会话列表里的 id 是 Ante 的存档名，而建会话时用的是客户端 id，`TurnStart` 又早于 `SessionStart`（那时才拿到存档名）——所以 `remember_archive` 里把整张表重键过去，并两个名字都查。
  - **`/wait` 不能少**：`/undo` 先 `interrupt` 再 `POST /experimental/session/{id}/wait`，然后才 stage；垫片没有这条路由时它落进通用 fallback，虽不报错但语义缺失。现在按自己的 busy 标志轮询（上限 20s）——Ante 拒绝在回合进行中回溯。
  - **三条事件**：`session.revert.staged`（画"N messages will be reverted"并隐藏那些行）、`session.revert.cleared`（撤掉）、`session.revert.committed`（真截断后切行）；**都必须带 `location` 之外的正确 sessionID**，且 staged 只对已知会话生效，所以 `session_get` 也要回报 `revert`——否则重开 TUI 后 `/redo` 不知道有东西可撤。
  - **客户端一处补丁**（`packages/client/src/solid/data.ts` 的 `session.revert.committed`）：上游按 `item.id >= event.data.to` **字符串比较**切行，而 Ante 的 id 有两种形态（`msg_<hex 时间戳>` 给用户、`msg_<turn id>_<step>` 给助手），`'op…' > '0…'`，于是每个助手行都大于每个用户行，切点会落在第一条回复上、把后面的提问全留下。改成按边界行的**位置**切。**别去改 id 格式**：`msg_<turn>_<step>` 同时被反查与重放共用，动它会把已存的会话搞断。
  - **验证法（数据面，不必进 TUI）**：`antex serve PORT` → `POST /api/session` → 发两轮 prompt（`delivery` 用 `steer`，`queue` 只是入队）→ `POST …/revert/stage -d '{"messageID":"msg_f2"}'` 应 200 且 `GET /api/session/{id}` 出现 `revert` → `DELETE …/revert` 后 `revert` 变 null → 再 stage + `POST …/revert/commit` 应 204，随后 `GET …/message` 只剩第一轮。失败分支：stage 一个没发过的 message id 应 400 并说明"只能回溯本会话发出的提示"。
  - **验证法（画面）**：`tui_drive.py` 进会话发 `9:/undo` + `10:\r`，屏上应出 `1 message reverted` 与 `or /redo to restore`；`/redo` 后两轮都在。**注意每次 `tui_drive.py` 都是新进程**，而 staged 状态只在垫片进程内存里——同一条命令里 undo 完再 redo 才连贯，分两次跑要靠 `session_get` 回报的 `revert`（已实现）。
- [x] **MCP 服务器（`/mcps`、侧栏 `▼ MCP`）** —— Ante 0.2.12 起自己连 MCP（stdio 子进程或 Streamable HTTP），并把它连到的**服务器与工具**报出来；垫片不再打桩，而是把这层翻译给客户端。
  - **契约（实测 0.2.14，`ante serve --stdio` 直连）**：会话启动即发 `Evt::SessionStart`，紧跟一条 `ExtensionRefreshed`（`mcp_servers` 为空，因为热身才刚开始）；热身结束后**第二条** `ExtensionRefreshed` 带真数据——`McpServerInfo{name, command, args, url, tools[]}`，`tools[]` 是 `McpToolInfo{name, qualified_name, description, parameters[]}`，`qualified_name` 形如 `mcp__<server>__<tool>`（模型侧就是靠这个名字调用的）。远程服务器的 `command` 为空、`url` 有值（0.2.12 起加的字段）。**失败不上线**：连不上的服务器仍然出现，但 `tools` 为空，失败原文只进 `InfoBlockAppend`（`MCP server 'x' failed: …`，与 `Ante` 自己的热身提示同一块）。
  - **映射**：`mcp_server_info()` 把 `tools` 非空判成 `connected`、空判成 `failed`（带一句 `error`）。**没有 `disabled` / `needs_auth`**：Ante 既没有运行时开关也没有按服务器登录，写成这两种会让面板长出一个后端做不到的动作。列表状态存在 `Ante::mcp`（`remember_mcp` / `announced_mcp`），`SessionStart` 时清空、每条 `ExtensionRefreshed` **整份替换**（Ante 每次给的是全集，不是增量）。
  - **刷新靠事件**：每条 `ExtensionRefreshed` 里的每个服务器发一条 **`mcp.status.changed`**，走 **`publish_located()`**——客户端的处理在 `if (!event.location) return` 那道门后面（`packages/client/src/solid/data.ts` 的 `case "mcp.status.changed"`），不带 `location` 就会被读进来又静默丢掉，面板永不刷新。客户端收到后 `invalidate` + `sync` 拉一次 `/api/mcp`。
  - **`GET /api/mcp`** 答 `envelope(mcp[])`（客户端 schema：`{location, data: Mcp.Server[]}`，`Mcp.Server` 只有 `name` + `status`）。**首轮提示词之前是空的**：Ante 侧的会话要等第一个 `UserInput` 才 `StartSession`，热身也才开工——`POST /api/session` 建出来的只是垫片这边的记录。
  - **启停一律明说做不了**：`PUT`/`DELETE /api/experimental/mcp/{server}` 与 `…/{server}/connect`、`…/disconnect` 全落到 `mcp_runtime_unsupported`，回 **400** + `{server, message}`（客户端对这四个路由声明了 400，`declared()` 会把 `message` 塞进 `toast.error`）。**别回 200 空**：那样对话框会显示「disconnect 成功」而状态一动不动。Ante 的 `Op` 里确实没有任何启停 MCP 的指令，服务器固定来自 `settings.json`、每会话连一次。
  - **验证法（数据面，不必进 TUI）**：`ante serve --stdio` 直连最干净——用隔离的 `ANTE_HOME` 写一份带 `mcp_servers` 的 `settings.json`，发一条 `{"op":{"StartSession":{}}}`（**op id 必须是 `op_<ULID>`**，纯 ULID 或缺前缀都回 `Invalid OpMsg JSON`），14 秒左右应看到第二条 `ExtensionRefreshed` 带 `tools`；把 `command` 改成不存在的路径，则 `mcp_servers` 里那条 `tools` 为空、`InfoBlockAppend` 里写明 `failed to spawn`。垫片侧：`antex serve PORT` → `POST /api/session` → prompt 一条（**`delivery` 不能是 `queue`**，那只是入队不发给 Ante）→ 约 8 秒后 `curl /api/mcp` 应列出服务器。
  - **验证法（画面）**：`tui_drive.py` 进会话后发 `10:/mcps` + `11:\r`，屏上应出现 `MCP servers` 标题、搜索行、`<name>  Connected ✓` 与 `disconnect space`；再发 `15: `（space）应弹 toast，正文就是上面那句 `message`——**`--after` 给 1.5 秒**，toast 默认 5 秒就撤，等 20 秒只会看到一张干净的对话框。侧栏卡片在列表非空时自动出现，空列表时它整块不画（上游行为）。
- [x] **侧栏额度面板** —— 文本由垫片拼（`src/quota.rs`），客户端只画（`tui/src/feature-plugins/sidebar/quota.tsx` + `plugin/builtins.ts` 注册）。四家各自的接口：`api.deepseek.com/user/balance`、`api.commandcode.ai/alpha/billing/credits`（没有 M 窗口时再问 `…/alpha/billing/subscriptions`，按 `planId` 查额度表再换算百分比）、`chatgpt.com/backend-api/wham/usage`（`rate_limit.primary_window` / `secondary_window` 的 `used_percent` + `reset_at`，账号 id 从 access token 的 `chatgpt_account_id` 取）、`opencode.ai/zen/go/v1/usage`。
  - **实现在一张表里**：`PROVIDERS`（`src/quota.rs`）一行一家 —— `id`（Ante catalog 的供应商 id）、`env_keys`、表头、取数函数。面板照着表走，**不在表里的供应商不会出现**（每家都是专用额度接口，写死也变不出数）；加一家＝加一行 + 写一个取数函数。取数函数收自己那行的 `env_keys`，所以「拿哪些名字找凭据」只有一处 —— 表说配过、取数却说没配，是这张表要消掉的对不上。
  - **没登记就隐藏**：`Provider::ready` 认两种「配过」——Ante 认的凭据（`integrations::credentialed_ids`，与选模型那份列表同一把尺子）或本行另列的 `env_keys`（catalog 之外的凭据，如 `OPENCODE_CONSOLE_TOKEN`）。没凭据的整块不出现，也不为它打上游。**另有一层：订阅不可用（HTTP 401/403、`no Go subscription`、Command Code 的 `data:null` 或非 `active`/`trialing` 状态）也收起整块**，原因记日志；`Unavailable` 只留给真故障（断网/超时/5xx/响应看不懂），否则接口坏了会被误读成「这家没了」。
  - **注意 `credentialed_ids` 与 `connected_providers` 的区别**：后者有一条例外——「Ante 当前配置的 provider 无条件算连接」，那是给模型选择器用的（composer 开头的 pair 不能消失）。额度面板不能用它：凭据删了还显示，等于报一个不存在的订阅。两条规则共用 `has_credentials`。
  - **契约**：`POST /api/rpc/antex.quota/panel`，body `{input:{sessionID}}` → `{output:{data:{lines:[…],active,updatedAt}}}`。客户端的侧栏把 `[名字]` 开头的行加粗（与上游插件的约定一致，所以面板读起来像它的）。别的 id / 方法回 `{type:"rpc.unavailable", message}`，客户端就知道是「这个位置没注册 RPC」。
  - **缓存**：按 provider 存整块，成功 5 分钟、失败 60 秒——5 分钟对齐上游插件的 `minIntervalMs` 默认值，失败短缓存是因为这些接口都算敏感，失败还去重试只会更快被限流。收起来的块也缓存（`None`，60 秒），免得每次刷新都去打一个已知不可用的接口。会话 token 行读 Ante 自己的 `sessions/<id>/meta.json`（`input/output_tokens`），没有就整行不出现。
  - **排版是 36 列**（上游插件的侧栏宽度）：百分比行 = 名字 27 + 倒计时 7，第二行 = 进度条 25 + `NN% used` 9；值行 = 名字 **25** + 值 9（**别照抄百分比行的 27**：27+2+9=38 会被客户端切掉值的尾巴，本机就是这么先错了一版）。用掉 0% 的窗口不显示倒计时（与上游一致）。
  - **验证法**（数据面，不必进 TUI）：`set -a; . ~/.zshenv; set +a`（四家的 key 在 `~/.zshenv`）后 `./target/release/antex serve 41997`（**别用 41999**，那是本机 TUI 占的；撞上时垫片直接退出，测的其实是旧进程），再 `curl -s -X POST -H 'content-type: application/json' -d '{"input":{"sessionID":"ses_…"}}' http://127.0.0.1:41997/api/rpc/antex.quota/panel | python3 -m json.tool`，逐行量宽度应 ≤36。**验「隐藏」要反向测**：把某家的 key 从 `auth/api_keys.json` 移走再问一次，那块应整块消失（`active` 少 1）——只验「有 key 时显示」测不出闸门。
  - **验证法**（画面）：`uv run --with pyte script/tui_drive.py --cmd "cd $HOME && exec ~/.local/bin/antex-tui --server http://127.0.0.1:41997 $HOME" --send $'3:\x18l' --send $'6:\r' --after 30 --cols 150 --rows 46`（`ctrl+x` `l` 开会话列表、回车进最新一条），侧栏应出现 `▼ Quota` 与四块内容。
  - **OpenCode Go 的实情（2026-10-14 实测）**：`/zen/go/v1/usage` 对没有 Go 订阅的 key 回 `403 EntitlementError`；连 Go 模型调用都回 `403 … An active OpenCode Go subscription is required to use Go models`（`deepseek-v4-flash` / `glm-5.2` / `minimax-m3` 都一样，且推理请求必须带 `x-opencode-session` 头，否则是另一条 `MissingSessionID`）。所以这一行现在**整块收起**（见上面「没登记就隐藏」）而不是假装有窗口，原因记进日志。真要看 5h/周/月窗口得走 console（`opencode.ai/console/api/go/status`，`access.meters.{fiveHour,week,month}`），那需要 console 会话令牌：垫片认 `OPENCODE_CONSOLE_TOKEN`（+ 可选 `OPENCODE_CONSOLE_ORG_ID`）环境变量，给了就走 console、没给才退回 key。

- [x] **断线时的终端还原** —— 一体化模式下垫片被杀，客户端会变成孤儿继续霸占 tty：屏上停着 `Connection lost · Reconnecting to the server automatically.` 覆盖层，用户敲的字全被 TUI 吃掉（实测 `echo AFTER-KILL-OK` 变成 `Connection lost` 那行里的碎片），而 tty 留在 **raw mode**（`ICANON`/`ECHO`/`ISIG`/`IEXTEN` 全关）——`ISIG` 关着时 **Ctrl+C 连信号都不产生**，人也出不去。
  - **两种死法、两道闸**（`src/terminal.rs`）：
    - **垫片被信号杀死**（`kill`、宿主收终端）：垫片自己 `forward_death_signals` 收到 `TERM`/`INT`/`HUP`/`QUIT` 就转成 `SIGTERM` 发给客户端，客户端走它自己的清理路径完整还原（实测 termios 四项全回 `true`，`?1049l`/`?1000l`/`?2004l`/`?2031l` 齐）。**不用改客户端、不用重编它。**
    - **垫片被不可捕获地杀死**（`SIGKILL`、OOM）：没人能跑代码转发，只能靠内核——Linux 上拉起客户端时 `prctl(PR_SET_PDEATHSIG, SIGTERM)`，父线程一没内核就替我们发信号。**`PR_SET_PDEATHSIG` 只有 Linux 有**（`libc` 里它落在 linux_like 段，macOS 编不过），所以那半边用 `#[cfg(target_os = "linux")]` 门着；**macOS 这条仍然开着**（`SIGKILL` 会留孤儿），catchable 的那种由转发覆盖——这是平台事实，不是没写完。
    - **客户端先死**（SIGKILL、OOM）：没人替它把模式放回去，于是垫片在**启动客户端之前**存一份 termios，退出时无条件 `tcsetattr` 还原（干净退出时是空操作）。
  - **spawn 必须在主线程**：`PDEATHSIG` 在**发起调用的那条线程**退出时触发，从短命线程里 spawn 会立刻把 TUI 杀掉——所以 `command.spawn()` 在主线程，等待交给 `spawn_blocking`。
  - **超时只在转发之后才计**：TUI 正常要跑几个钟头，所以等待客户端的默认状态是**无限**；只有真转过信号之后才给它 5 秒，卡死的客户端不该连带把垫片和 tty 扣住。
  - **`pre_exec` 里那两件事不能省**：设完 `PDEATHSIG` 还要查 `getppid() == 1`——父进程若死在 fork 与 exec 之间，信号已经发过了，再 exec 出来就是一个没人管的 TUI，此时应让 spawn 失败。
  - **为什么不在垫片侧自己进/出 raw mode**：那是客户端的职责，垫片插手会跟它对打；这里只做「它死了我兜底」。
  - **验证法（判据是 shell 能不能用，不是屏幕长什么样）**：`script/tui_drive.py` 那套不够用（它按 pid 收尾），要跑真实 shell —— PTY 里 `exec zsh -f -i`，敲 `antex PORT & echo $! > /tmp/s.pid; fg`，进 TUI 后**分别** `kill -9`（内核那条）和 `kill -TERM`（转发那条）`$(cat /tmp/s.pid)`，再敲 `echo OK`：**两种情况都应立刻拿回 zsh 提示符并正常执行**。修前同法必失败（留在 `Connection lost` 覆盖层、输入被吃、`ps` 里留一条 `antex-tui --server http://127.0.0.1:PORT` 孤儿）；**另加一条回归线**：什么都不杀、让 TUI 空转 45 秒，垫片与客户端必须都还在（验「等待没有误加超时」）。`cargo test` 里 `a_child_takes_sigterm_when_its_spawning_thread_ends`（内核那半）与 `a_signal_aimed_at_us_is_forwarded_to_the_client`（转发那半）各钉一边。**收尾只按 pid 杀**——`pkill -f 'antex-tui --server'` 会把用户正在用的客户端一起杀掉（实测过两次）。
  - **`serve` 模式不受影响**：不接管终端、不 spawn 客户端，`Terminal::capture()` 在没有 tty 时是空对象。


### 未完成项的验证法

**不在这张表里了**：遗弃项不用验（Ante 没有这个概念），待定项不用验（没做就是没做）。判断某个入口该不该留在界面上，看 [README](../README.md) 的「状态」清单，再用 [client-patches.md](client-patches.md) 的验收法复核一次即可。

**待定现在只剩三条，都在 README 的「待定与遗弃」里**：真多标签（垫片已按会话建独立 runtime，剩下客户端 tabs 的预取与状态同步）、`/fork`（op 齐了、界面还没接）、会话内 `/cd` 的退化方案（`/cd` 本身已经会明确报错）。

**待办（Todo）2026-11-02 从「没做」转正**，见上面实现清单那条——它原先被误判成只差改名，实际还要在 `StartSession` 里要工具。

## 审批

Ante 暂停时（`TurnPause{Approval}`）垫片发 `permission.asked`，TUI 弹窗；用户在 TUI 里选
`once` / `always` / `reject`，垫片经 `POST /api/session/{id}/permission/{requestID}/reply` 收回，
转成 Ante 的 `Accept` / `AcceptAlways` / `Deny` 发 `ApprovalResponse`。

Ante 的权限模式由环境变量决定：`SHIM_PERMISSION_MODE=strict|auto|yolo`（默认 `auto`）。
要测审批弹窗用 `strict`——`auto` 下多数命令被判定为「可证明安全」直接放行。

## 安全边界（附件与 Origin）

- **`file://` 附件**：只允许会话目录（`meta.dir` / `dir_for`）和临时目录（`$TMPDIR`，含 uploads 与 paste cache）。路径先 canonicalize，再要求落在这些根内；`.ssh` / `.aws` / `.gnupg` / `.config` / `.ante` / `.kube` / `.docker` / `.password-store` / `keychains` / `id_rsa` / `id_ed25519` / `.env*` 一律拒绝。要加根：`ANTEX_ATTACHMENT_ROOTS=/a:/b`；完全放开：`ANTEX_ALLOW_ANY_FILE_ATTACHMENT=1`。被拒的附件会以 `[attachment not sent: …]` 进消息并打日志。
- **`fs/write`**：只写 `$TMPDIR/uploads`，逐级创建父目录并拒绝 symlink；越界或符号链接回 `400`。
- **Origin**：带 `Origin` 的请求只放行 loopback、私有网段、本机 hostname 和 `ANTEX_ALLOWED_ORIGINS`（逗号分隔）；公网域名和 `null` 回 `403`。TUI、手机、curl 不带 `Origin`，不受影响。

## 遥测

**antex 已禁止遥测：自身没有埋点，且强制关闭所有 Ante 子进程的 OTLP 导出。**

所有 `ante` 子进程都显式带 `ANTE_TELEMETRY=off`，不依赖调用环境：

- `ante serve --stdio`：`connect_ante()` 的 `ConnectOptions.env`（`src/main.rs`）。
- `ante catalog`、`ante auth list|add|rm|login`：`src/integrations.rs`。
- `ante usage`：`src/quota.rs`。
- `ante --version` 与版本探测：`src/main.rs`。

自编 opencode TUI 的 OTLP 只在 `OTEL_EXPORTER_OTLP_ENDPOINT` 存在时启用；antex 不设该变量。

**验法**：`ANTE_BIN` 指向一个把 `$ANTE_TELEMETRY` 记进文件的假 `ante`，父进程故意设
`ANTE_TELEMETRY=on`，启动 `antex serve PORT` 后请求 `/api/model` 与 `/api/integration`；假 `ante`
每次调用都必须是 `off`。`cargo test` 不覆盖子进程环境，必须用这条假二进制验。

## 验收与排错开关

- **改完垫片必须重启进程**：`target/release/antex` 是产物，旧进程不会自更新——改动不上线，看着像「没修好」。
- **别按端口杀 antex**：一体化模式端口被占会**自动顺延**，所以 `fuser -k <port>/tcp` 很可能杀掉的是**另一个正在用**的 antex（症状：那个正在用的界面走到断线态、转录里多一行 `Connection lost` 说明；终端本身现在由 `src/terminal.rs` 兜底，不会再留一屏裸 SGR）。要停就按 PID、或先 `ss -ltnp | grep antex` 认清是谁。
- **肉眼验收要加 `--print-logs --log-level debug`**——客户端抛异常只弹一个小 toast，正文里什么都不显示，「没反应」多半是它。
- **TUI 自动化验收用 PTY + pyte 探针**：`script/tui_drive.py` 驱动客户端——`--send '18:文本\r'` 按**绝对秒数**发键（`\r` 提交、`\n` 换行、`\e` 转义），`--after` 是最后一次发键后再等多久，`--dump` 把最终屏文本写文件（不写就只打印；屏上空白行会被滤掉）。**本机没装 tmux**；`uv` 已装（本机那条 `shot-home.py` / `tui_drive.py` 直接 `uv run --with pyte …` 就能跑）——不想用 uv 时另起一次性 venv：`python3 -m venv /tmp/tuivenv && /tmp/tuivenv/bin/pip install -i https://pypi.tuna.tsinghua.edu.cn/simple pyte`，再用 `/tmp/tuivenv/bin/python script/tui_drive.py …`。表单渲染、`AskUser` 作答、首页版本号都是这么验的。
- **接口级验证不必进 TUI**：`antex serve PORT` 后直接 `curl`，逐条对着「实现清单」的验证法做。
- **重新出首页截图**（showcase 那张）：`uv run --with pyte script/shot-home.py --cmd "./target/release/antex 41994" --out website/assets/home.png`（`uv` 已装，直接跑；不用 uv 就走上条的一次性 venv：`/tmp/tuivenv/bin/python`）。**用 `env -i … ANTE_HOME=<空目录>` 起一个干净环境**：垫片按「有凭证」筛模型列表，环境里带着 `DEEPSEEK_API_KEY` 之类就画上模型名，而这张图只该有 `Auto`（完整命令见 `script/shot-home.py`）。它跑 PTY、用 pyte 把屏幕（含 24 位色）还原出来，再交给 ImageMagick 的 Pango 渲染；字体取 ghostty 的 `GoogleSansCode Nerd Font Mono`，底色取 `ghostty +show-config`（TUI 把页面底色留给终端，硬编码就会跟真实观感对不上）。**方块字要贴死**：`-interline-spacing` 默认 `-4`（负值收掉行缝），否则 logo 会出现横纹。**另一个坑**：pyte 的 24 位色是**不带 `#` 的裸十六进制**（`ffffff`），当成颜色名解析会全部落空、整张图退化成单色——看着像「主题没生效」，其实是解析写错了。
- 垫片自己的开关：`ANTE_SHIM_TRACE=<文件>`（记 Ante 事件全文 + 垫片发布的事件）、`SHIM_PERMISSION_MODE=strict|auto|yolo`、`SHIM_SKIP_EVENTS=`、`SHIM_TOOL_EVENTS=`。

## 常驻服务（systemd user）

Arch 包安装 `/usr/lib/systemd/user/antex.service`，默认**不启用**。unit 运行
`/usr/bin/antex serve 42100`，环境是 `ANTEX_BIND=0.0.0.0`、`ANTEX_PAIRING=1`、
`ANTE_TELEMETRY=off`；`Restart=on-failure`，`StartLimitIntervalSec=60` /
`StartLimitBurst=5`，`WantedBy=default.target`。启用后跟随登录会话；执行
`loginctl enable-linger "$USER"` 可让它在登出/重启后继续运行。

**默认 attach。** 无参数 `antex` 先探 `http://127.0.0.1:42100/api/health`：
有服务就直接把 TUI 作为客户端连上去；没有就 `systemctl --user start
antex.service` 并最多等约 5 秒；仍没有才回落到 `41999` 的临时一体化 shim。
TUI 退出只结束客户端，不杀常驻服务。显式 `antex PORT` 仍走旧的临时 shim。

```sh
systemctl --user daemon-reload
systemctl --user enable --now antex.service
systemctl --user status antex.service
systemctl --user restart antex.service
systemctl --user stop antex.service
systemctl --user disable --now antex.service
```

**配对。** 服务启动时把链接和终端 QR 打到 journal；运行中要新码时用
`antex pair`（默认端口 42100，也可 `antex pair <PORT>` 或设
`ANTEX_PAIR_URL`）。命令请求 `GET /api/experimental/pairing`：这个路由只接受
loopback 客户端，向当前进程要一张新码，打印链接和二维码；二维码内容是
`{"code","urls"}`，排除回环地址，App 的扫码器直接认。TUI 的 `/pair` 和官方
`opencode pair` 走 `POST /api/pair`，返回 `{code, expires_in}`，再拿
`GET /api/info.urls`（带 LAN/Overlay 地址）拼链接。要给特定网络生成码，用
`antex pair --origin http://<host>:<port>`（可重复），或设
`ANTEX_PAIR_ORIGIN`（逗号分隔）；CLI 优先于环境变量，环境变量优先于服务端
返回的全部地址。配对码单次有效、十分钟过期；token 保存在
`$ANTE_HOME/.antex-pairing.json`（0600），服务重启后继续有效，已配过的客户端
不用重配。

**边界。** unit 只装 Linux 的 systemd user 版本，macOS 没有 systemd，仍用
`antex serve` 或 launchd；从源码安装时把 `packaging/antex.service` 复制到
`~/.config/systemd/user/antex.service`。antex 为每个会话建独立 Ante 连接，
TUI 和手机可以停在不同会话上并发跑；一条对话只报一个公开 id（`client_ids.json` 记录客户端 id → 存档 id，`client_id.txt` 是存档目录里的副本；没有映射时用存档 id），两端从列表打开同一行即可。

## 下一步

**这里只放手上的活与开放问题；功能缺口（空框）看 [README](../README.md)「状态」清单。**

**思考档位（`/variants`）**

- **两端是同一样东西**：opencode 的 `/variants`（别名 `/thinking`、`/effort`）就是「模型的推理档位」选择器，对应 Ante 的 `Effort`（`min` `low` `medium` `high` `xhigh` `max`，`ante-protocol-shape` 的 `Effort`，serde 名即这些 token）。档位名两边逐字相同，不需要改名映射。
- **列表来自 `/api/model` 的 `variants`**：客户端在模型信息里读 `variants[].id` 填对话框（`component/dialog-variant.tsx`）。每项只需 `{id}`。梯子由 `model_ladder()` 决定：catalog 写了 `supported_efforts` 就照它；**没写则给全 6 档**（Ante 会回落到 provider 内建 profile，那份垫片读不到，请求不支持的档位时 Ante 向下取整，不会报错）；`supported_efforts: []` 是「该模型不吃 effort」，一个都不给。未知档位名会被过滤掉。
- **两条落地路径**（都在 `src/main.rs`）：
  - **切档位 / 切模型**：客户端 `POST /api/session/{id}/model`，body `{model:{id,providerID,variant}}` —— 那个 `variant` 就是档位。垫片把它经 `effort_for_variant()` 转成 `Effort`，塞进 `SessionUpdate.model.effort`。
  - **新会话首个回合**：客户端建会话时就带 `variant`，但那时**还没有 live 会话**，`SessionUpdate` 发不出去 —— 首回合的档位只能靠 `StartSession` 的 `SessionRequest.effort` 带（`attach_session` 的 `None` 分支读 `store.ante.effort`）。**漏了这条，新会话的第一轮一定跑默认档位**。
- **Ante 回报的才是真的**：`Evt::SessionUpdated` 带回**已解析**的 `model.effort`（provider 支持不了就取整，例如 `max` → `xhigh`）。垫片用它覆盖请求值，并同步进 `store.sessions` 里那份副本——否则 `GET /session/{id}` 会继续报用户请求的档位，和实际在跑的不一致。
- **`default` 的语义**：客户端的 `default` 项、缺键、空串、未知名，一律折算成「不设 effort」（`effort_for_variant` 返回 `None`），即沿用 catalog 默认，而不是把切换判失败。
- **验法**：`cargo test`（`a_declared_effort_ladder_is_advertised_as_it_stands`、`a_model_that_takes_no_effort_advertises_nothing`、`an_undeclared_ladder_falls_back_to_the_full_sweep`、`variant_names_map_onto_antes_effort_levels`）；接口级 —— `antex serve PORT` → `curl localhost:PORT/api/model` 每个模型都应带 `variants`（没声明的给 6 档、声明 `[]` 的给空）→ `POST /api/session` 带 `{"model":{…,"variant":"max"}}` → prompt 一条（**真回合，会花额度、落一条真会话，测完删掉那条目录**）→ 看 `~/.ante/sessions/<新目录>/events.jsonl` 里 `SessionUpdated.model.effort`：它就是 Ante 实际跑的档位（实测该 provider 把 `max` 取整成 `xhigh`）。**回退**：不给 `variant` 即回到 catalog 默认档位，无需改代码。
- **调试提示**：`log_line` 在 `serve` 模式输出到 **stdout**（重定向到你的日志文件），不是 `/tmp/antex.log` —— 那个文件只有 one-command 模式才写。

**输出速率（`· N tok/s`）**

- **客户端的算式**：`turnTokensPerSecond`（`packages/tui/src/routes/session/rows.ts`）＝ `Σ(step.tokens.output + step.tokens.reasoning) ÷ Σ(step.time.streamed − step.time.created)`（最后再 ×1000），逐个 **assistant step** 求和。渲染在每步的行尾（`routes/session/index.tsx`），由 `config.session.tps` 开关（默认开）。
- **硬门槛**：`durations.length !== steps.length` 直接返回 undefined ⇒ **一个 step 缺 `streamed`，整个回合的数字就没了**。`output <= 0 || duration <= 0` 同理。
- **为什么原本不显示**：`created` 是载荷字段（`session.step.started` 的 `started`），`streamed` 取事件信封时间（客户端把 `session.step.streamed` 的到达时刻写进 `time.streamed`，见 `core/src/session/message-updater.ts`）。垫片原来**从未发过 `session.step.streamed`**，`started` 也取的内容时间戳（＝调用结束时刻）⇒ 差值恒 0。
- **Ante 的真实事件次序**（实测 156 份 `events.jsonl` + 活 SSE）：一次调用是 `[Thinking] [AgentMessage] UsageUpdate [ToolStart … ToolEnd]` —— **`UsageUpdate` 落在该步工具调用之前**；内容与 usage **同毫秒**到达（Delta 不落盘，只有 `session.reasoning.delta` 在活流里，189 条日志里 Delta 事件 0 条）。所以：
  - `created` = **派发锚点**：回合开始（`TurnStart`），或上一步最后一个 `ToolEnd`（下一次调用的输入是它的返回值）。`streamed` = 该步自己的 `UsageUpdate` 到达时刻。
  - **一个调用可能只请求工具、没有任何文字**（`usage [tools…]`，无内容事件、无 step）⇒ usage 到达时先存 `pending_usage`，由随后 `ToolStart` 开的 step 领走。
  - **子代理复用同一条流**：它的 `UsageUpdate` 落在父 step 打开期间（`Agent` 工具在跑）且**晚于**父 step 自己的 usage ⇒ **第一个 usage 获胜**就安全。
  - **一步可并行多个工具** ⇒ 用 `open_tools` 计数，**最后一个 `ToolEnd` 才收步**。
- **两条路各改一遍**（`src/main.rs`）：活会话的 `pump_events`（`mark_streamed!` / `close_step!` 宏）与 `replay_session`（`events.jsonl` 重放，同一套规则）。失败行（`session.step.failed`，含 `publish_failure` 造的断线行）也是一条 assistant 行、也要标记；它**不是模型调用**，`created` 取它自己的时刻而不是旧锚点（否则一个 0 token 长耗时的 step 会拖低均值）。
- **`tokens.reasoning` 写 `0` 是对的**：Ante 的 `usage.output_tokens` **已含思考 token**（实测：`Thinking 100561 字` 那步 `output_tokens = 26113`，光思考估算 ≈25161；12 个样本的「思考+答案」估算与 `output` 比值中位 0.75）⇒ 分子写回真实 reasoning 会**双倍计算**。
- **验法**：`cargo test`（`every_step_of_a_turn_gets_its_streamed_marker` 等四个测试直接用合成事件驱动 `pump_events`，读它发布到广播通道的产物；`run_pump` 会滤掉 `msg_offline*` 行——流一结束 shim 就报一次断线，那是另一回事）；接口级 `antex serve PORT` → 建会话 → prompt 一句 → `curl /api/session/<id>/message` 数每个 assistant 步的 `time.streamed` 与 `tokens`，再按上面的算式复算（实测一轮：155 tok / 4.51s ＝ **34.4 tok/s**）。**注意**：跑真回合要花额度、会落一条真会话，测完删掉那条目录。
- **不算实时**：Ante 只在调用**完成后**才播报内容与 usage，所以思考期/工具期都没有数字，`· N tok/s` 是**每步的事后均值**，不是边跑边涨。

**`2026.10.15.3`（已出）：界面文案改英文 + 上游 opencode 2.0.29**

- **规则**：**垫片喂进界面的字符串一律英文**，只给人读的日志与终端输出保留中文（`/tmp/antex.log` 的 `ante: …`、`serve` 的启动横幅、CLI 参数错误）；**启动自检双语**（中文行 + `self-check:` 行，同义）。完整清单与判据见 [client-patches.md](client-patches.md) 的「文案语言」。
- **为什么**：这个 TUI 的壳、按钮、报错全是上游英文，中英混排看着像坏了一半；本机 locale 也是 `en_US.UTF-8`。
- **改了六处**：① 额度面板（`src/quota.rs`：`Balance` / `Unavailable` / `no Go subscription` / `not signed in (/connect)`，以及全部取数失败原因）；② `/connect` 对话框（`src/integrations.rs`，含 `ante auth login antix` 那串错误、回调端口被占、令牌交换被拒）；③ 转录里垫片自己插的说明行（断线重连、会话打不开）；④ 会话接口的报错原文（`/cd` 的拒绝、删除会话三种失败、rename 的 400/404，客户端原样显示垫片的 message）；⑤ agents / 权限模式的描述（`agent_description()`，之前三条里两条中文）；⑥ 附件被丢时追加进消息的 `[attachment not sent: …]` + `omarchy-osd` 卡片、herdr pane 的 `Waiting for approval: …`。
- **日志侧一个字没动**：那些 `ante: …` / `session: …` 是人读的排错线索，跟界面无关。
- **验法**：`cargo test`（26 项；两处断言跟着文案改：`the_answer_reads_back_as_the_user_would_say_it`、`a_dropped_attachment_says_so_in_the_message`）；接口级 `antex serve PORT` 后 `curl /api/agent`（三条描述应全英文）、`POST /api/session/x/move`（英文 400）、`POST /api/rpc/antex.quota/panel`（标签英文、36 列排得下）、`POST /api/integration/anthropic-subscription/connect/oauth`（英文解释）；画面用 `script/tui_drive.py` 进一条会话看侧栏。**注意**：`/api/health` 的 `reason`（`not connected yet` / `connected` / 连接失败原文）也跟着改了——它虽然不进界面，但会出现在转录那条断线说明里。

- **`2026.10.15.3` 出包与验收**：CI run [`38614495302`](https://github.com/jianlongliu/antex-opentui/actions/runs/38614495302) 三个 job（`pkg` / `macos` / `release`）全绿，Release 上两个产物齐（Arch 包 67.6MB、macOS tar.gz 70.5MB）。**验包不必解包安装**：`tar --zstd -xOf <包> usr/bin/antex | grep -ac 'self-check:'` 应 >0（本机 12）、`grep -ac '未取到'` 应为 0。本机 `pkexec pacman -U` 装上（装前把 `/usr/bin/{antex,antex-tui,opencode2}` 备份到 `~/.local/state/backups/usr/bin/*.bak-2026.10.15.3`），两条 `~/.local/bin` 软链指回 `/usr/bin/`；装完 `antex serve` 的自检是中英两行、`/api/rpc/antex.quota/panel` 回英文标签。

**上游同步（随 `2026.10.15.3` 出）：opencode 2.0.26 → 2.0.29**

- **上游换线了**：我们原先跟的 `v2` 分支最后提交是 **2026-10-10**、版本停在 2.0.26；上游把 v2 线并回了默认分支（`dev`），之后按 `v2.0.x` 打 tag。这次 `git subtree pull` 拉的是 **tag `v2.0.29`**（`@042d0832`，含我们那份 `4617210`）。`script/upgrade-upstream.sh` 的 ref 因此从写死的 `v2` 改成**第一个参数、默认 `dev`**（想跟着某个已发布版本就传 tag），并顺带把「按 lock 装依赖」补成脚本里的一步（`bun install --frozen-lockfile`，上游 lock 常跟着变）。
- **协议面等于零改动**：两份 `openapi.json` 逐操作对比（**142 个操作，无增无删**），唯一差异是 `GET /api/project` 多了一个可选 `archived` 查询参数——垫片对它答空数组、不理会筛选，所以**垫片一行没改**，也不必重编。
- **补丁全部自动合上、零冲突**：清单里 12 处标志串逐条 grep 全在；唯一被两边同时碰到的是 `packages/client/src/solid/data.ts`（我们的「记录回读」两处 vs 上游新加的 `solid-data.test.ts`），diff 不重叠。（上一轮 2.0.13→2.0.26 冲突的是 `packages/cli/package.json` 里被构建脚本重排的 `@opencode-ai/pty`，这次没有。）
- **上游 2.0.28 新增的「更新后弹 release highlights」在垫片这里不触发**：`/highlights` 命令只在 `app.highlights` 非空（只嵌进正式发布构建）且版本是纯 `x.y.z` 时注册，我们这份是 dev 构建 ⇒ 既不弹窗、命令也不出现在面板里，**不必进黑名单**。
- **验收（PTY + pyte，`script/tui_drive.py`）**：① 首页 logo 与右下 `ante 0.2.11 · antex 2026-10-14`，首行无版本警告；② `/sessions` 列表正常，打开一条历史会话后整份转录按时间重建（走 `data.ts` 那处补丁）；③ 侧栏 `▼ Quota` 四家照常出数（DeepSeek 余额 / Command Code 5h·W·M / ChatGPT 未登录 / Go 无订阅）；④ 一轮真对话：投递 → 流式回复 → 右上 Context 计数 → 底部模型行都对。
- **出包前后的口径**：确认改动那几天 `~/.local/bin/antex-tui` 临时指向仓库构建产物（开发态）；`2026.10.15.3` 出包装上后两条软链都指回 `/usr/bin/`，日常用的就是包里那份（客户端 2.0.29）。**在跑的 antex 进程不换二进制，重启才生效。**

**`2026.10.15.2`（已出）：macOS 产物**

- **CI 加一个 `macos-latest` job**，出 `antex-<版本>-macos-arm64.tar.gz`（`bin/{antex,antex-tui,opencode2}` + README）；同时把「挂 Release」从 Arch 那个 job 里拆出来成第三个 job（`needs: [pkg, macos]`）——两个平台各自 `upload-artifact`，最后一个 job 统一 `softprops/action-gh-release`，免得两个 job 在同一个 tag 上抢建 Release。
- **为什么必须跑在 macOS 上**：垫片要 Apple SDK；客户端是 bun `--single`，脚本只给同平台出产物（`build.ts` 里 `item.os !== process.platform` 就跳过）。**不需要本机那台 Mac mini**——`macos-latest` 就是 arm64。
- **代码只有一处平台差别**：`/connect` 打开浏览器（`src/integrations.rs` 的 `browser_opener()`，macOS 用 `open`）。其余无 Linux 专属：没有 `/proc`、没有 systemd；`omarchy-osd` 那处在 macOS 上找不到可执行文件就静默跳过；herdr 上报门控在 `HERDR_ENV=1`。
- **验法**：CI 里两个 job 都绿 + Release 上两个产物都在（`gh release view v<版本> --json assets`）。**2026.10.15.2 已在 Mac mini（macOS 27 / arm64）实测**：解包后 `bin/{antex,antex-tui,opencode2}` 放进 `~/.local/bin`，`antex-tui --version` 正常（`opencode v0.0.0-detached-21`），`antex serve 45999` 起得来——自检那行是 `ante 0.2.11；antex 编译于 ante-sdk 0.2.10，同一版本系列`，`/api/health` 回 `ante.connected: true`，`POST /api/rpc/antex.quota/panel` 也照常应答。**注意**：那台机器上额度取数走不通（DeepSeek/Command Code 回「请求发不出去」，Go 没有 key），那是它的网络/凭据问题，不是产物问题——面板照样如实显示 `Unavailable`（当时那版还是中文标签）。

**`2026.10.15`（已出）：`/connect` + 侧栏额度面板**

**`/connect`（Ante 的供应商登录 + 模型列表改按「连得上的」喂）**

- 垫片新增 `src/integrations.rs`（约 600 行）+ `main.rs` 里 11 条路由；依赖新增 `reqwest`（rustls，只为那一次令牌交换）与 `sha2`（PKCE）；客户端两处补丁（黑名单撤掉 `connect`、`INTEGRATION_PRIORITY` 补上 Ante 的 provider id 让登录项排进 Popular）。
- **凭证格式是实测出来的，不是猜的**：把 `ANTIX_API_URL` 指到本地假 OAuth 服务器，让 `ante auth login antix` 把整套流程跑完，就看到了 Ante 自己写的 `auth/<preset>.json`——`client_id` / `token_issuer` / `token_request_encoding` / `id_token` / `access_token` / `refresh_token` / `expires_at` / `scopes` 八个字段、权限 600。文件名取**预设名**（`openai.json`，不是 `openai-subscription.json`）：往 scratch home 里分别放两个名字，`ante doctor` 认前者（4 → 5 authed）。
- **验法（接口级，不必进 TUI）**：`antex serve PORT` 后 ① `curl …/api/integration` 看每条 integration 的 methods/connections；② `curl -X POST …/connect/key -d '{"key":"…"}'`（**务必用 `ANTE_HOME=/tmp/…` 的实例**，别往真凭证里灌测试 key）看 204 与文件权限；③ `DELETE …/api/credential/<id>` 看 `.bak` 与删后的 body；④ OAuth 全链路**用假浏览器**：起实例时把 `xdg-open` 换成一个 `exit 0` 的假脚本（`PATH=/tmp/noop:$PATH`），拿到 attempt 的 `url` 后自己 `curl` 回调口——错 state 应 404 且 attempt 仍 pending，`error=access_denied` 应 400 且失败信息就是 provider 的原文，真 state + 假 code 应 200 但状态落 `令牌交换被拒（HTTP 401 …）`，且**盘上不该出现凭证文件**。真登录只能由人点一次浏览器，见下。
- **别拿真凭证试**：Ante 在 refresh 被拒（401）时会**删掉** `auth/<preset>.json`（日志 `deleting openai oauth credential: refresh token rejected by issuer`），所以手写的假凭证会被它自己清掉——这正是为什么测试要用 scratch home。

**侧栏额度面板（`▼ Quota`）**

- **为什么不装现成的 opencode 插件**：`@slkiser/opencode-quota` 这类插件的取数半边跑在 opencode 自己的 server 进程里（`opencode.jsonc` 的 `plugin: […]` 由它加载），客户端那半边只通过**服务端插件 RPC** 取数。垫片换掉了那个 server、又不跑 JS，所以插件装上去一动不动；界面只能自己给——做法是**垫片出数 + 自编客户端里一块内置插件画**（`src/quota.rs` + `tui/src/feature-plugins/sidebar/quota.tsx`，注册在 `plugin/builtins.ts`）。
- **走 `rpc.call` 这条通路**：客户端侧栏调 `POST /api/rpc/antex.quota/panel`（`{input:{sessionID}}` → `{output:{data:{lines,active,updatedAt}}}`）。生成式 client 里只有 `rpc.call` 是「任意 id + 任意方法」，客户端补丁因此不必改生成代码，垫片也不必自造 `/api/quota`。
- **四家取数与凭据**：`api.deepseek.com/user/balance`、`api.commandcode.ai/alpha/billing/credits`（差 M 窗口时再问 `…/alpha/billing/subscriptions`，按 `planId` 查额度表换算百分比）、`chatgpt.com/backend-api/wham/usage`（`rate_limit.primary_window` / `secondary_window`；账号 id 取 access token 的 `chatgpt_account_id`，凭证用 `/connect` 落下的 `auth/openai.json`，过期现刷、**不写回**）、`opencode.ai/zen/go/v1/usage`。凭据顺序：环境变量 → `auth/api_keys.json`。缓存按 provider：成功 5 分钟、失败 60 秒。
- **排版按显示列，不按字符数**：面板宽 36 列（侧栏 42 宽减 4 内边距再减 1 滚动条），CJK 与全角标点算两列——按 `chars().count()` 排会让中文标签多占两列、值被切尾（本机先错的就是这个，值行还额外多算 2 列）。面板文案现在是英文，但这套宽度计算留着：接口回的错误详情可能是任何语言。推进 TUI 会显示 `No quota data available` 而不是报错：那说明**垫片那份二进制没有 `/api/rpc` 路由**（老的 `/usr/bin/antex` 对未知路径回空信封），不是面板坏了。
- **验法**：见 [README](../README.md)「功能」那条与实现清单里的命令（`set -a; . ~/.zshenv; set +a` 后 `antex serve PORT` + `curl … /api/rpc/antex.quota/panel`；画面用 `script/tui_drive.py --send $'3:\x18l' --send $'6:\r'` 进会话看侧栏）。
- **Go 那条现状**：`/zen/go/v1/usage` 对无 Go 订阅的 key 回 `403 EntitlementError`（也有 401 `api_key_expired` 这种，key 过期）；两种都归「订阅不可用」，面板整块收起、原因进日志；要看 5h/周/月窗口得走 console（`opencode.ai/console/api/go/status`），垫片认 `OPENCODE_CONSOLE_TOKEN`（+ 可选 `OPENCODE_CONSOLE_ORG_ID`）。

- **发版插曲（`tag v2026.10.14` 那次 CI 挂了）**：`ld.lld: error: undefined symbol: ring_core_0_17_14__…`。根因是 makepkg 默认把 `-flto=auto` 塞进 CFLAGS，而本版新引入的 ring（`reqwest → rustls`）的汇编目标在 `lld + -Wl,--gc-sections` 下会丢符号——本机 `cargo build --release` 不带那份 CFLAGS，所以本地怎么试都编得过，只能在容器里复现。修法一行：`PKGBUILD` 的 `options` 加 `'!lto'`（在 archlinux 容器里实测；另两条已验证的绕法是 `-Clink-arg=-fuse-ld=bfd`、`-Clink-arg=-Wl,--no-gc-sections`）。**`v2026.10.14` 这个 tag 就作废了**（CI 失败、也没产物），版本按规矩往前走到 `2026.10.15`；排查过程见 [pitfalls.md](pitfalls.md)。验包：`tar --zstd -xOf <包> usr/bin/antex | grep -c antex.quota` 应 ≥1，`usr/bin/antex-tui` 里应能找到 `antex.sidebar.quota`。

**`2026.10.23`（已出）：加 `--version` / `--help`**

- **`--version` 报三方版本**：`backend` 现问 `ante --version`；`client` 先问客户端自己的 `--version`，遇到 `antex-tui` 那种 `opencode v0.0.0-makepkg-…` 的假串就回退到编进去的上游版本；`shim` 是 `pkgver · 构建日期 · ante-sdk`。后端与客户端都**运行时 probe**——它们能被 `$ANTE_BIN` / `$ANTEX_CLIENT` 换掉，写死就是撒谎；probe 不到只降级显示，不报错。
- **两个新编译期常量**（`build.rs`）：`ANTEX_PKG_VERSION` 读 `PKGBUILD` 的 `pkgver`（与 `pacman -Q` 和 tag 对得上）、`ANTEX_CLIENT_VERSION` 读 `vendor/opencode/package.json`。构建日期 `ANTEX_VERSION` 保持独立——**本地 `cargo build` 只动它，别拿它判断包版本**。
- **`--help` 全英文**，并写明客户端子命令归客户端（`serve` / `service` / `upgrade` / `uninstall` 走的是官方 opencode，不是垫片）。错误参数 = 一行 `error: …` + 整份 help + `exit 2`，都走 stderr。
- **`antex-tui --version` 的假串也治了**：根因在上游 `packages/script/src/index.ts`——没给 `OPENCODE_VERSION`、channel 又不是 `latest` 时它自己拼 `0.0.0-<channel>-<时间戳>`。`script/build-tui.sh` 现在把 vendor 的版本喂进去，**在下次重建客户端时生效**；本版没重建，所以包里的 `antex-tui --version` 仍是旧串，`antex --version` 已经绕开它。

**`2026.11.02`（已出）：正式版，Herdr 改走 OSC 7501 转正**

- **Herdr 上报整条重写**：原先 fork `herdr pane report-agent` 子进程（`--source`/`--agent`/`--seq`，3 秒超时、输出全丢），现在只往自己的 tty 写 `ESC ] 7501 ; app=Ante:state=<状态> BEL`。**旧路在 herdr-app 下全是静默失败**：它给的 `HERDR_PANE_ID` 形如 `w12:p1`，属它自己 core 的命名空间，独立 `herdr` 二进制不认，实测报 `pane … not found`。新路不依赖 pane id，也不起子进程，写 `/dev/tty` 而非 stdout（TUI 占着 stdout，写进去会糊屏）。
- **门控跟着简化**：只看 `HERDR_ENV=1`（原先还要 `HERDR_PANE_ID` + `HERDR_BIN_PATH`）；`--seq` 那条"只增不减"的约束一起消失——7501 没有序号语义，后到覆盖先到。
- **字段值要洗控制字符**：带换行的上报会被终端整条丢掉，丢掉的是状态本身，所以消息里的控制字符拍成空格再发。
- **真机验收**（2026-11-02，herdr-core）：`hc run --bg antex` → `hc get <t>` 的 `status` 是 `{"app":"Ante","state":"idle"}`；发一条提示词变 `working`，回合结束回 `idle`（`turn` 从 0 涨到 1）。旧版垫片跑的 pane 仍显示 `opencode`，换新二进制重开即变 `Ante`。
- 本次与上游合并：本地快进到 `2d0372e1`（opencode 2.0.29 → 2.2.5 等 15 个提交），无冲突；`cargo test` 69/69。

**`2026.11.02rc3`：子代理能看见在说什么；额度面板交给 Ante；README 重写**

- **子代理进度**：Ante 一直推 `Evt::ToolUpdate`（`{tool_use_id, seq, message}`），垫片以前直接丢掉，于是子代理块只有一个转圈。现在转成 `session.tool.progress` 放进 `metadata.progress`，客户端 `Subagent` 块在标题下面多画一行。**反直觉的一点：那行跑完也留着**——第一版按 `isRunning()` 门控，快子代理在同一 tick 发完 `ToolUpdate` 和 `ToolEnd`，窗口比一帧还短，屏上永远看不到（实测三次）。标题的 ✓ 已经说明跑完了。
- **额度面板的 ChatGPT 行改用 `ante usage --json`**：以前自己打 `chatgpt.com/backend-api/wham/usage`，等于把 Ante 已经做的事又做一遍——token 刷新、`ChatGPT-Account-Id` 头、多账号挑法，每一处都可能漂开。净删 79 行。**非零退出不等于没数据**：Ante 有账号过期时退出码 1 但仍打印完整报告，所以 stdout 非空就照读。
- **README 重写**：中英双语，按标准章节（安装/使用/更新/移除/编译/依赖/完成/待做/遗弃/致谢），补了原本缺的移除与更新。标题改 `ANTEX = ANTE + OPENTUI`。
- **Ante 0.3.2 起子代理有完整落盘**：`sessions/<父>/subagents/<suba_>/events.jsonl` 是整段对话，`ToolEnd.result_json` 也带 `session_id`/`report`/`tool_use_count`/耗时/用量。客户端那套「子代理 = child session」的 UI 仍要等上游推完整事件流，但「跑完看完整过程」已经有数据基础了。

**`2026.11.20rc1`：Omarchy 切主题后 TUI 立即换色**

- **症状**：切主题（Omarchy 同时换壁纸）后，助手回复的底色还是旧配色，关掉重开才正常。
- **根因**：`theme.name=system` 时，颜色来自启动时探测的终端调色板。Omarchy 的 `omarchy-restart-opencode` 只给名为 `opencode` 的进程发 `SIGUSR2`；我们跑的是 `antex-tui`，信号打空。
- **修法**：`antex` 启动时若检测到 `~/.local/share/omarchy`，就把 `script/omarchy/theme-set.d/90-antex-tui` 安装到 `~/.config/omarchy/hooks/theme-set.d/`（内容只有 `pkill -SIGUSR2 -x antex-tui`，权限 0755）。TUI 本来就有 `SIGUSR2` → 重新探测调色板的通路；安装失败只写日志，不影响客户端启动。
- **验证**：`cargo test` 钉住「只装到 Omarchy」「信号打给 antex-tui」「第二次启动不重写」；装包后切主题，回复底色应立即变化，无需重启。

**`2026.11.02rc2`：贴图修好（2.2.5 换了附件形状）**

- **症状**：升级到 2.2.5 后粘贴图片**静默失效**——`files` 回来是空数组、模型说「没看到图片」、垫片日志一行都没有。
- **根因**：`attachments::stage_one` 只认 2.0.x 的 `{uri: "data:<mime>;base64,…", name}`。2.2.5 改成 `PromptFileAttachment = {data, mime, source, mention}`，`source` 是 `{type:"inline"}`（粘贴）或 `{type:"uri", uri}`（客户端留在盘上的文件）。旧代码 `file.get("uri")` 两头都取不到，返回 `Ok(None)`——「没事可做」，连日志都不写。
- **修法**：新增 `payload()` 把三种形状归一成一个 `data:<mime>;base64,…` 串，交给原来的 `decode_data_url` 当唯一解码口；下载/压缩/落盘/提及那段原样不动。**剪贴板粘贴仍走 `uri` 那条**（`pasteAttachment()` 建的是 `{uri, name, path, mention}`），所以两种形状都得留着。
- **2.2.5 的一条客户端规矩**：附件必须带 `mention` 锚点，否则 `syncExtmarksWithPromptParts()` 里 `if (!part?.mention) continue` 直接跳过，请求里压根不会出现这个文件——排查时要知道「文件没发出去」可能不是垫片的问题。
- **验证**：`cargo test` 69 项全过（新增 `the_newer_attachment_shape_stages_like_the_old_one`，钉住新旧形状产出同样的 base64 与同一个 `@路径` 提及）；端到端两种形状都是 `files echoed: 1`、日志 `attachments: 暂存 1 个附件`、缓存落盘、消息送达。

**已知未修（报上游，不在本仓范围内）**：`Windows Terminal → ssh → macOS` 下启动 antex，输入框会带出 `:ffff/ffff/ffff:eeee/ffff/ffff`。那是 Windows Terminal 对 `OSC 10/11` 颜色查询的回复（`\x1b]10;rgb:ffff/ffff/ffff\x07`）在跨 SSH 包边界时被 opentui 的终端解析器**部分消费**，吃掉 `\x1b]10;rgb` 前缀后残尾漏进了输入流。同机 Omarchy/herdr 链路正常，本地 PTY 也正常；opentui **0.8.0 与 0.8.1 这块代码逐字相同**，上游未修。手上有完整字节流（`OTUI_STDIN_LOG` 抓的）可复现。

**`2026.11.02rc1`：上游 opencode 2.0.29 → 2.2.5（opentui 0.5.17 → 0.8.0），待办面板转正**

- **跨了 1381 个提交**，11 处客户端补丁全部存活，只有 4 个文件冲突（`builtins.ts`、`dialog-model.tsx`、`client/solid/data.ts`、`cli/package.json`）。冲突的共同形态是「上游在同几行加了新能力」，解法一律是取上游新字段、只留我们那句判断；详细逐条见 [client-patches.md](client-patches.md) 那份「2026-11-02 实测结论」。
- **两个随升级暴露的真问题**（都不报错、只在界面上炸）：
  - `GET /api/experimental/usage/limits` 客户端当 `UsageLimitsInfo | null` 读，通用 fallback 答 `data: []`，模型选择器**直接崩**在 `t.budgets.flatMap`。加显式路由答 `null`（客户端自己的「没登录 Console」）。
  - 构建产物目录名改成 `cli-<os>-<arch>`，`script/build-tui.sh` 里写死的 `cli-linux-x64` 让软链指向不存在的路径，`antex` 一启动就 `No such file or directory`。
  - 另：`~/.local/bin` 里的二进制被 macOS 判 `com.apple.provenance` 后会 SIGKILL（rc=137），要用 `install` + `xattr -c`，别直接 `cp`。
- **待办（`▼ Todo`）转正**：`StartSession.include_tools` 要 `TodoWrite` + 工具名转 `todowrite`，两块缺一不可，见上面实现清单那条。
- **`script/tui_drive.py` 收尾卡死**：客户端一直往 pty 写，子进程卡在写里就收不掉，SIGKILL 之后 `waitpid` 也永久阻塞（探针表现为「毫无输出地挂住」）。改成先 SIGTERM + WNOHANG 轮询，不吐就排空并关掉 pty 再收尸。
- **`cli.json` 那几层**：客户端的配置对话框会**整份重写**这份文件，`plugins`/`keybinds`/`tabs` 不在内存里就跟着没。垫片会自动注入兜底（2026-11-02 专门验过：把这三层全删掉再进 TUI，`/btw`、`/diff`、`/plugins` 仍然是摘掉的）——**但手动连的客户端收不到注入**，那种情况要自己在文件里写全。

**`2026.10.22.1`（已出）：补发 2026.10.22 的包（CI 修好了）**

- **`v2026.10.22` 的 macOS job 挂在补丁应用**：`hunk #10 does not apply to photon_rs.js (expected at line 4509)`。根因不是依赖漂移，是上游 photon 补丁的 hunk #10 有 3 行上下文多了一个前导空格（`;` 该 4 空格、`};` 该无缩进、空行该是真空行）；bun ≤1.4.3 按行号盲贴能过，1.4.4 改成按上下文严格匹配（"like `git apply`"）就暴露了。`release` job 因此被 skip，Release 没有包（**Linux 的 `arch-pkg` 产物本身是好的**，当时用 `gh run download <run> -n arch-pkg` 取来装过）。
- **修法**：`vendor/opencode/patches/@silvia-odwyer%2Fphoton-node@0.3.4.patch` 的 hunk #10 上下文改回与文件一致；CI 的 bun 从 `latest` 钉到 `1.4.4`（升之前先在 `vendor/opencode` 跑一遍 `bun install --frozen-lockfile` 验补丁）。验证：`git apply --check` 10 个 hunk 全过；bun 1.4.2 / 1.4.4 下安装都能装出 `OPENCODE_PHOTON_WASM_PATH` 那行。
- **产物**：Release `v2026.10.22.1` = `antex-2026.10.22.1-1-x86_64.pkg.tar.zst` + `antex-2026.10.22.1-macos-arm64.tar.gz`；功能与 2026.10.22 相同，差别只是能正常出包。

**`2026.10.22`（已出）：跟到 Ante 0.2.14，MCP 面板转正**

- **`ante-sdk` 0.2.10 → 0.2.14**：0.2.13 的 `ante-protocol-shape` 只改了一处线格式——`McpServerInfo` 加 `url`（远程 MCP 服务器，0.2.12 起 Ante 支持 Streamable HTTP），其余是文档与测试删减；0.2.14 是 TLS 信任根（`webpki-roots` 1.0.10）与依赖跟进。垫片把它们一起提上来，顺带接住 `ExtensionRefreshed` 的 `mcp_servers`（见上面「MCP 服务器」那条）。
- **接口面**：`/api/mcp` 从 `empty_reads` 换成答真数据；新增 `/api/experimental/mcp/{server}` 的 `PUT`/`DELETE` 与 `…/connect`、`…/disconnect` 四个明确拒绝的路由。**没有新增 op**：Ante 的运行时启停确实不存在。
- **客户端**：补丁层摘掉 `/mcps` 黑名单一条（`context/keymap.tsx`），垫片层摘掉 `-opencode.sidebar.mcp`（`DISABLED_PLUGINS`）。**这两处必须同时撤**——只撤前者，侧栏卡片仍然是关的；只撤后者，`/mcps` 进不去。
- **验法**：见「MCP 服务器」那条的两套（`ante serve --stdio` 直连看 `ExtensionRefreshed`、`antex serve PORT` + `curl /api/mcp`、`tui_drive.py` 看对话框与 toast）。**别用 `delivery:"queue"` 的 prompt 去热 MCP**，那种只入队、Ante 侧会话压根没启动。

**`2026.10.13`（已出）：跟到 Ante 0.2.11 + 上游 opencode 2.0.26**

- **Ante 0.2.11 / `ante-sdk` 0.2.10**：协议面按 changelog 是纯新增（`/api/credential`、`/api/pair`、`/api/integration/{id}/connect/external`、`/api/vcs/init`、`Session.Message.Idle.error`、`Error.response`），垫片**一行没改**（`/api/integration` 与 `/api/credential` 是**之后**才接上的，见上面那条 `2026.10.15`），只把 `ante-sdk` 从 0.2.7 提到 0.2.10 重编（`^0.2.10` 仍跟着 Ante 的 0.2.x 走）。
- **上游 opencode 2.0.18 → 2.0.26**（`git subtree pull` v2 @`4617210`）：**九处客户端补丁全部自动合上**，唯一冲突是 `packages/cli/package.json` 里 `@opencode-ai/pty` 的位置——那行「挪位」不是我们的补丁，是**构建脚本自己 `bun add` 重排**的副产品（同一现象已出现两次），解析取上游、构建后再 `git checkout --` 还原即可，别当补丁留着。依赖锁有变，拉完要 `bun install` 再 `script/build-tui.sh`。
- **验法（PTY + pyte，`script/tui_drive.py`）**：① 首页右下角应为 `ante 0.2.11 · antex 2026-10-13`，且首行**没有**版本警告；② 一轮真对话（流式 + `Thought` + 右上 Context 计数）；③ 一次 `Bash` 工具调用的渲染与旧客户端**逐字符一致**（拿 `/usr/bin/antex-tui` 跑同一条 prompt 对照）——垫片那层映射没退化；④ 命令面板搜 `share` 仍是 `No results found`（黑名单在新客户端上照样生效）；⑤ 跑完 `tail /tmp/antex.log` 零 404。
- **口径**：装完包后日常用的客户端就是 `vendor/opencode/` 那份（`~/.local/bin/antex-tui` → `/usr/bin/antex-tui`，与包同步）；要单改界面才走仓库构建产物。**上游 2.0.26 与 `ante-sdk` 0.2.10 都只在包 2026.10.13 里，装完必须重开 antex**（在跑的进程仍用旧二进制）。

**`2026.10.05`（已出）：启动自检按版本系列判**

- **版本对齐：判据从「版本串相等」改成「版本系列相同」**。Ante 自己的版本与它发的 `ante-sdk` 从不同步（后端 `0.2.8` 发的是 sdk `0.2.7`，协议面又是纯新增），比全等只会每次启动打一行「协议可能对不上」——说的是假话，还会把真警告淹掉。现在 `same_series()` 只比前两段（`0.2.x` 对 `0.2.x` 即通过），拿不到可解析版本号时仍按不一致处理（保守）。**验法**：`antex serve <空闲端口>`，启动首行应为 `自检：… → ante 0.2.8；antex 编译于 ante-sdk 0.2.7，同一版本系列（协议按系列走）` 而不是那段警告；`cargo test` 里 `the_self_check_tolerates_the_version_the_backend_ships` 钉死四种情形。

**`2026.10.03.2`（已出）：恢复会话时的提问落位**

- **恢复会话时，提问会掉到它自己的回复下面**。`ResumeSession` 的重放守卫只在「我们那条 `Op::UserInput` 触发的 `TurnStart`」上抬起，而 Ante 的回显 `Evt::UserInput` 紧贴在 `TurnStart` **之前**（同一毫秒、先输入后回合）⇒ 回显被当成重放吞掉，这条 prompt 整轮都没被「收下」；回合收尾的扫尾只能补发 `delivered`，而客户端收到它就是**把那条提问移到转录末尾**（`packages/client/src/solid/data.ts` 的 `draft.splice`+`draft.push`），于是落到回复下面。**修法**：守卫武装时把「这次交出去的那条 prompt」一起记进 `ReplayArm`（turn / session / inbox / 时间），抬起来时直接 `ack_handed` 认它已收下——不等回显、也不做文本匹配；`delivered` 照旧在 step 边界、排在 `step.started` 之前发出。只在「prompt 指向的会话不是当前连接在驱动的那条」（重开会话/切会话/重启后端）时才走这条路，所以平时看不出来。
- **验法（不必进 TUI）**：`ANTE_SHIM_TRACE=/tmp/t.log antex serve PORT` → 建会话 `sesA` 并 prompt 一轮 → 用垫片日志里那句「存档是 `ses_…`」的名字当会话 id **再 prompt 一次**（这一步必然走 ResumeSession）→ `/tmp/t.log` 里那条 `PUB session.inbox.delivered` 必须排在**同一轮** `PUB session.step.started` 之前；垫片日志里不该再出现「回合结束时 … 仍未送达，按已送达处理」。**修前同法必失败**，可直接当回归线。

**`2026.10.03` 那批（已出）：改动要点**

- **跟上 Ante 0.2.8（两处）**：
  1. **`ante-sdk` 0.2.5 → 0.2.7**（crates.io 上最新；0.2.8 还没发）。协议 crate `ante-protocol-shape` 0.2.5→0.2.7 是**纯新增**：`Op::RewindSession` / `ForkSession`、`Evt::SessionRewound` / `SessionForked`、`SessionInfo.forked_from`，对应 Ante 0.2.8 的 `/rewind` 与 `/fork`。垫片不吃这些事件，**没有一处改动旧变体**，所以旧二进制照样能跑——升它是为了不落后。
  2. **模型兜底**：客户端建会话时**没带 `model`**（或只带一半），垫片从前拿**编译期占位符** `example/example-model` 去起 Ante 会话——界面却按 `settings.json` 显示真 pair，于是第一轮必以 `No API key for OPENAI_COMPATIBLE_API_KEY` 收场。现在两个决定「跑哪个模型」的地方（`attach_session`、`POST /api/session/{id}/model` 的半截请求）都退到 `active_model()`，与界面同一条链：`settings.json` → `ANTEX_PROVIDER`/`ANTEX_MODEL` → 占位符。
- **验法**：`antex serve <空闲端口>`（源码树里直接跑即可，不必专门编 release）→ `POST /api/session` **故意不带 `model`** → 发一条 prompt：应正常回话，且 `~/.ante/logs/<日期>/` 里那条后端日志出现 `model_provider=command-code`（升之前同法必失败，这就是回归线）。测完删掉 `~/.ante/sessions/` 下新建的那条。

**`2026.10.02` 那批（已出）：改动要点**

- **五条命令放开**：`/rename`、`/copy`、`/export`、`/stats`、`/skills` 从「隐藏」转「已实现」；会话内 `/cd` 从静默转明确报错。机制与验法见实现清单那五条。
- **要同时动四处，缺一处就不一致**：客户端黑名单 `ANTE_MISSING`（`vendor/…/tui/src/context/keymap.tsx`）去掉 `rename`/`copy`/`export`/`skills`；垫片 `DISABLED_PLUGINS` 去掉 `-opencode.stats`、`DEAD_KEYBINDS` 去掉 `session.export`；**本机 `~/.config/opencode/cli.json` 里那两项也要去**——注入只补文件没说的键，文件说了算，不去掉就还是隐藏（`stats` 插件 id 是 `opencode.stats`，命令 `stats.open` 本身不在黑名单里，禁掉插件即整条隐藏）。
- **改客户端源码必须重建 TUI**（`script/build-tui.sh`，首次先手动 `bun install`）；发版由 CI 重编，本机只需 `cargo test` 保证能编过。
- 回归线：`cargo test` 里 `the_commands_that_got_an_endpoint_are_no_longer_hidden` 钉的就是这四处的互相一致。

**开放问题**

- **压图目标值**：现固定 ≤160KB base64 / 长边 ≤1568，这个数是照 Ante 的接收上限定的（实现清单里记的「约 240KB base64」**没有源头**，是本机观察）。要榨质量就先量出真阈值：同一张图压到 120/160/200/240/300KB 各发一次，看从哪档开始被丢。
- **客户端侧压缩**（粘贴时就压）能免掉请求体这一层，但要改 vendored 源码 + 重建客户端，且**发送前预览会变成压过的图**、压缩逻辑裂成两份——除非非压不可，不走这条路。
- **多模态硬限只能换模型绕**：若那条接收上限真是 provider 的硬限，垫片够不着——唯一出路是让有视觉的模型先 OCR/描述，再把文字喂回当前模型。

**发版一条线**：改 `PKGBUILD` 的 `pkgver`（日期 + 当日序号）→ 提交 → 打**同名** tag 推上去（流程见 `repo-workflow`）。

**已发布**：`.6`（prompt 请求体上限 2MB → 32MB、「做不了的入口」两层钉死、附件被丢时说出来）→ `2026.10.02`（五条命令放开，见上）→ `2026.10.03`（`ante-sdk` 0.2.7；模型兜底改读 `settings.json`）→ `2026.10.03.2`（恢复会话时提问落位）→ `2026.10.05`（启动自检按版本系列判）→ `2026.10.13`（`ante-sdk` 0.2.10、上游 opencode 2.0.26）→ `2026.10.15`（`/connect` 转正、侧栏额度面板；顺带修了 CI 的 ring + LTO + lld 链接失败）→ `2026.10.15.3`（上游 opencode 2.0.29；垫片喂进界面的文案全改英文、启动自检中英双语）。过去列在缺口里的中断收尾、多轮消息落位、会话列表、agent 切换、`/compact`、恢复旧会话后继续对话都已实现并实测。

要接着做，就挑 [README](../README.md)「状态」清单里 **空框** 的那几条（会话内 `/cd` 的退化方案、真多标签）；**带删除线** 的一条都别再提议——Ante 底层没有那些概念。

**两套 id 的边界**：TUI 新建会话时 id 由客户端本地发号（`packages/tui/src/component/prompt/index.tsx` 的乐观创建），Ante 在 `SessionStart` 里另给存档 id。垫片在 `SessionStart` 把客户端 id → 存档 id 写进 `~/.ante/sessions/client_ids.json`（0600，纯 JSON，可手工修复），并在存档目录出现后回填 `client_id.txt`；`hydrate_aliases` 启动时加载索引，`public_id_for` / `archive_for_id` 双向解析。没有映射的旧会话用存档 id 作为公开 id，两端从列表打开同一行即可。
