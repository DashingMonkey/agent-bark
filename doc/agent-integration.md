# Agent 接入方法与排查

[返回首页](../README.md) · [快速开始](getting-started.md) · [配置参考](configuration.md)

本文是**每种 agent 的接入细节 + 出问题时的排查手册**：写哪个配置文件、注册哪些事件、需要你在应用侧做什么、以及接不进来该怎么一步步查。

改 adapter 之前请先读这里。**文档与实测冲突时以实测为准**——文中每处结论都标了实测日期/版本，官方文档滞后是常态（已有两例：Qoder CN 的配置路径、Qoder 的授权事件）。

**2026-10-29 状态策略更新**：取消公共层及 Kimi Work、豆包工作降级分支的静默超时终止。每 5 分钟与托盘「检测运行状态」触发来源核验；缺少可靠证据时保留最后已知状态。下文历史排障记录中的「10 分钟判死」「15 分钟静默中止」不再是当前行为。首次启动仍避免重放陈旧历史会话。事件流可「移除」本地会话显示，不停止宿主、不生成终态或通知；缓存心跳不会立即复活它，真实新活动可恢复。Kimi Work 与豆包工作降级分支在日志连续 5 分钟无增长后停发合成心跳，保留最后状态。

Codex 的 `PreToolUse` 中，`request_user_input` / `request_user_input_async`（含命名空间前缀）归为等待确认。同步回答由工具返回解除；异步 `accepted=true` 仅表示问题提交，等待真实用户消息或终态才解除。本地 JSONL 补偿按会话、回合和时间戳过滤提问/回答、完成、失败及中止；SQLite 只用于定位 rollout 文件，不以文件停止增长推断终止。新增测试使用脱敏的本机记录结构。

---

## 0. 统一的接入模型

三类接入方式，本质都是「让 agent 在事件发生时调起 `AgentBark.exe hook` 或直接 POST `/event`」：

| 类型 | 做法 | 使用者 |
| --- | --- | --- |
| **Hook 型** | 写 agent 自己的 hooks 配置，事件点上 agent 执行 `"<AgentBark.exe>" hook --agent <id> --event <事件名>`，hook 进程读 stdin JSON 后上报 | Claude Code、TRAE、WorkBuddy Code、Qoder（含国内版 Qoder CN）、Codex、ZCode、Gemini CLI、Qwen Code、Factory Droid、Grok CLI、Cursor、Copilot CLI、Antigravity、Kimi Code（hooks 对 CLI / 桌面客户端 / VS Code 插件三个前端通用，共用同一份 config.toml） |
| **插件型** | 生成插件文件并登记到宿主的插件配置里，插件内部直接 POST `/event` | OpenCode、DeepSeek Harness |
| **监控型** | 轮询 agent 本地会话库（SQLite / JSONL），靠状态跃迁推断事件 | WorkBuddy、Kimi Work、豆包工作 |

**统一事件**（所有 agent 归一化到这 9 类；`activity` 与 `tool_finished` 只用于状态推导，不通知、不入历史）：

| 统一事件 | 含义 | 通知 |
| --- | --- | --- |
| `session_start` | 会话开始 | 否（仅统计） |
| `activity` | 心跳：回合开始 / 工具调用 | 否（只用于流光与「运行中会话」） |
| `tool_finished` | **工具收尾**（某次工具调用正常结束，回合仍在跑）；等待状态解除的第一信号——答完提问 / 批完权限后把相位从等待中打回思考中 | 否（只用于流光与「运行中会话」） |
| `tool_failed` | **工具级失败**（某次工具调用出错，agent 会自行重试，回合仍在跑） | 否（事件流里记一条中性色，可排查不吓人） |
| `permission_required` | 等人授权/确认 | 是 |
| `input_required` | 等人输入 | 是 |
| `run_completed` | 回合完成 | 是 |
| `run_failed` | 回合出错 | 是 |
| `run_aborted` | **已终止**（用户停止/中断或外部取消） | 否（流光在没有别的会话在跑时直接收起，见 configuration.md 的状态推导表） |

所有接入共用 `NormalizedEvent / EventKind → state.rs 会话状态机 → 事件流、悬浮窗、流光和通知`。适配器负责把宿主信号翻译为统一事件，并补齐结束原因；状态机负责跃迁、移除运行态和抑制重复终态。正常完成、明确取消、执行失败分别为 `run_completed`、`run_aborted`、`run_failed`，不应仅凭宿主字段名 `completed` 就认定成功。前端事件流和悬浮窗共用事件标签，取消统一展示「已终止」。

> **「本地证据」终态补偿的扩展点**：有些 agent 的关键终态**不发 hook**（Codex 的 `task_complete.error`、Qoder 的合成 API 错误、CodeBuddy 漏收的 `Stop`），只能读它自己的 transcript / 日志补出统一事件。这类 watcher 在 `app/src-tauri/src/evidence.rs` 注册：声明所属 agent、事件 id 前缀、入口过滤和「是否仍属于当前回合」的判据。`run_pipeline` / `is_stale_replay` 只做一次通用询问，**不含具体 agent 分支**；新增一个这类源 = 新 watcher 模块 + 注册表一行，状态机不用改。

> **为什么要单独一类 `tool_failed`**：`PostToolUseFailure` 是「这次工具调用没成功」，不是「回合失败」——实测 ZCode 编辑前没先读文件报错，下一秒重试就成功。以前映射成 `run_failed` 时，一次瞬时工具失败会亮失败色全屏特效 + 弹「任务失败」+ 把会话摘出运行中列表，全是噪音。现在它当心跳处理：会话留在表里、相位回落思考中、不通知、不亮失败色；真回合失败只由明确失败信号确认；Codex 异步提问未回答时保留等待相位，工具事件仍正常记录。

> **为什么要单独一类**：同一个动作（手动点停止）在不同 agent 上落到不同信号——Qoder 是 `SessionEnd`、DSH 是 `turn/end` 的 `aborted`、ZCode 只能读它的日志推断、WorkBuddy 要从回合记录区分取消与完成、TRAE 只能读 renderer.log。以前有的报「完成」（亮完成色，谎报跑完）有的报「失败」（亮失败色 + 弹「任务失败」，而那是用户自己按的），现在统一成 `run_aborted`：**不亮失败色、不亮完成色、不通知**，没有别的会话在跑时直接收起光效。

**各 agent 的「手动中止」信号现状**（2026-09 核对，详情见各节）：

| Agent | 中止信号 | 中止回合的表现 |
| --- | --- | --- |
| Qoder | `SessionEnd`（实测） | 立即释放（run_aborted） |
| ZCode | 本地日志推断（非官方，~1s） | 立即释放（run_aborted） |
| Claude Code | `SessionEnd`（官方文档，未实测） | 退出会话时释放；中断后继续对话则刷新 |
| WorkBuddy Code（原 CodeBuddy） | `SessionEnd`（官方文档；未实测） | 同 Claude Code |
| OpenCode | `session.error` 带 `MessageAbortedError`（社区插件实证，未实测） | 立即释放（run_aborted，其后的 idle 被压制） |
| WorkBuddy | 回合 JSONL 的 assistant/incomplete + skipRun + `Interrupted by user`；运行中被归档也视为终止 | 下一轮轮询释放（约 5 秒） |
| TRAE | **无官方事件**；补读本地 renderer.log 的 canceled 终态 | 秒级清除运行态；日志不可用时保留最后已知状态，可本地移除 |
| Codex | `Interrupt` / `SessionEnd`（当前 hooks 映射） | 收到信号后释放（需要已信任对应 hooks） |
| Grok CLI | `StopCancelled`（官方事件，未实测） | **立即释放**——显式的用户取消信号，比 Claude 系干净 |
| Kimi Code | `Interrupt`（官方事件，未实测） | **立即释放**（显式中断信号） |
| Kimi Work | `turn.cancel`（本机 wire.jsonl 实测） | **立即释放**（run_aborted） |
| 豆包工作 | `saman_*.log` 的 `sdk.message.break.request` 确认用户停止 | 按会话 ID + 运行消息 ID 关联后显示已终止；缺少日志/运行消息 ID 时仍按数据库结束信号兜底 |
| Cursor | `stop.status=aborted`；`sessionEnd.reason` 按完成/取消/失败分类 | 收到信号后释放；已做载荷测试，未现场实测 |
| Copilot CLI | `sessionEnd.reason=abort/user_exit` 释放；complete 为完成，error/timeout 为失败 | 会话级信号；未现场验证每次取消是否触发 |
| Gemini CLI / Qwen Code / Factory Droid | `SessionEnd`（官方文档，未实测） | 退出会话时释放；中断后继续对话则刷新 |
| Antigravity | `Stop.terminationReason=USER_CANCELED` + 本地 `language_server.log` / CLI 日志取消记录（2026-11-27 本机实测，~1s） | 秒级清除运行态（run_aborted）；日志缺失或格式变化时保留最后已知状态，可本地移除 |

**三条硬约束**（见 `crates/bark-cli/src/lib.rs` 模块注释，改 hook 逻辑必须守住）：
1. 永远退出码 0——绝不能阻塞 agent；
2. 读 stdin 必须带超时；
3. 只读配置，绝不写盘（daemon 离线时改为落盘 `pending.jsonl` 兜底）。

**token 不落到 agent 配置里**：hook 命令只有 `--agent/--event`，端口与 token 由 `bark-cli` 运行时从 `config.json` 读取。

**接入成功 = 三件事都到位**：① UI 上打开开关（写入 agent 配置）→ ② 应用侧确认/信任/重启（插件型必须重启宿主，见 §8；ZCode 需**新建会话**）→ ③ 事件真的到达（事件流页能看到）。

**开关显示的是「实际接上了」**，不只是配置里那个标记（= 配置开着 **且** 校验通过）。因为有的目标应用会重写自己的配置文件、把我们写的 hook 冲掉（实测：Qoder CN 桌面应用启动时整份重写 `~/.qoder-cn/settings.json`，连 CN IDE 自己的插件键都一起冲掉）。这时开关显示为**关**、徽标显示「hook 已丢失」，**点一下开关即重新写入**——不用先关再开。启动时还会**对齐一遍**所有已开启的接入（`state::sync_hook_integrations`）：`hook 失效` / `hook 已丢失` 就地重写（自愈，开关意图不变），内容没变则一个字节都不写（配置与生成的插件文件都是内容比较后才写）；这也让「升级 agent-bark → 重启应用」能把新版生成产物刷到机器上——否则旧版插件会一直留着（实测踩过：应用重编重启后 `plugin.js` 还是旧模板）。只有配置本身无法解析（`配置损坏`，写下去会覆盖掉用户配置）才把开关落成未启用，并把原因显示在 Agents 页的「启动自检发现问题」横幅里；**该横幅按 agent 记录，处理过就消失**——重新开启（或关闭）这个 agent 时后端会清掉它那条告警（`clear_startup_warnings`），不用等下次重启。

**一个 agent 都没接上时，启动会直接引导**：主窗口默认隐藏、例行启动只走托盘（见 README），新用户装完不知道要先开接入——这一页可能永远不会被打开。所以启动时若**一个 agent 都没接上**（判定口径与上面的开关一致：配置开着 **且** 校验通过，见 `commands::needs_agent_setup`），会自动弹出主面板并停在「Agents 接入」页；接上任意一个后条件不再成立，后续启动不再打扰（关掉全部接入则下次启动又会引导）。

**关闭接入会发生什么（回收边界）**：

- **只摘自己写的东西**：hook 型按「可执行文件名恰为 `AgentBark(.exe)`」逐条摘除（不是子串匹配，避免误删用户自己的 hook），组空删组、事件键空删键；OpenCode 摘 `opencode.json` 的 `plugin[]` 条目并删插件文件；DSH 摘 `cordis.patch.yml` 里的 insert 条目并删插件文件（patch 文件本身保留、写成 `[]`，它可能是用户手写的）；监控型只是停掉轮询线程（它从不写盘）。同文件里你自己的条目一律不动；
- **解析不了的文件不碰**：配置/patch 解析失败时跳过该文件（宁可留着自己的条目，也不把你的配置改成空对象）；写入前备份 `<文件名>.agent-bark.bak`（只备份一次，留的是你最初的版本，**关闭时不删除**）；所有写入都是「同目录临时文件 → rename」，不留半写文件与临时文件；
- **残留只有我们自己的痕迹**：上面那个 `.bak`，以及「文件原本不存在、由我们创建」时留下的空壳（如 `{"hooks":{}}`）。重新开启是幂等的，不会重复追加条目；
- **关闭 ≠ 宿主立即停止上报**：插件型（DSH / OpenCode）删的是磁盘文件，宿主进程里已加载的插件仍在内存中继续 POST，必须重启宿主才彻底停止。在宿主重启前，daemon 会按开关忽略该 agent 的事件（只进事件流与历史，不参与状态机、不亮流光、不通知——见 `run_pipeline` 里「已关闭接入的 agent」那道门），所以不会有残留通知；
- **关闭即从「运行中会话」面板消失**：管道那道门要等该 agent 的下一条事件才清表，而 hook 型 agent 关掉后可能再也不上报，所以关闭开关时会立刻摘掉它的会话条目并推一次快照（`drop_agent_sessions_and_sync`，两条路径共用），`list_active_sessions` 也按开关过滤（页面 15s 对账一次）；
- **摘完会话必须把流光重新对齐**：同一个 `drop_agent_sessions_and_sync` 会在表空时收回光效（终态绿/红除外，它们自己淡出）、表非空时按剩余会话重新推导——否则关掉正在跑的最后一个 agent 会留下一盏熄不掉的灯（它的事件从此被门丢弃，后续核验也无法再从该接入取得事件），或把僵尸橙色（等待指示）留在屏幕上；
- `pending.jsonl`（离线兜底队列）里可能还有关闭前落盘的事件，会在下次启动补投一次（与开关无关；靠事件 id 去重，不会重复通知）。

---

## 1. Claude Code

| 项 | 值 |
| --- | --- |
| id | `claude-code` |
| 配置文件 | `~/.claude/settings.json` |
| 安装标记 | `~/.claude` 目录存在 |
| 注册事件 | `SessionStart`→session_start、`UserPromptSubmit`/`PreToolUse`→activity、`Notification`→input_required、`PostToolUseFailure`→tool_failed、`Stop`→run_completed、**`StopFailure`→run_failed（回合因 API 错误结束）**、**`SessionEnd`→run_aborted（会话结束释放）** |
| 需要你做 | 无（改完配置即时生效） |

**坑**：`~/.claude/settings.json` 常被手工编辑，若文件不是合法 JSON，我们**拒绝写入**（不会把你的配置覆盖成空对象）。UI 会显示「配置损坏」并给出文件路径。

**中止信号（2026-09 按官方文档补齐，⚠️ 本机未安装 Claude Code，未实测）**：官方 hooks 文档（code.claude.com/docs/en/hooks，33 事件）明确 **Stop 在用户中断（Esc）时不触发**——中断的回合收不到完成信号。归途有二：
- `SessionEnd`（reason: clear / logout / prompt_input_exit / other）：会话级结束。中断回合后**退出会话**就靠它释放「运行中」条目（归一成 run_aborted，不通知不亮失败色）；正常回合 Stop 之后紧跟的 SessionEnd 落在 10s 终态回声宽限窗内被抑制，更晚退出会记一条「已中止」（会话确实结束了，语义成立）。
- **中断后不退出、也不再继续**的会话仍无信号，保留最后已知状态，可从事件流移除本地显示（能力边界，非遗漏）。
另：`StopFailure`（回合因 API 错误结束）是 Claude Code 唯一的回合真失败信号，较新版本才有；若老版本对未知事件键严格校验会丢整份 hooks——真遇到就关掉开关回退，事件流可观测。

---

## 2. TRAE（原 TraeCode / TraeWork）

| 项 | 值 |
| --- | --- |
| id | `trae-code` |
| 配置文件 | `~/.trae-cn/hooks.json`（国内版）与 `~/.trae/hooks.json`（国际版），**存在哪个写哪个，都存在则都写** |
| 安装标记 | 上述任一目录存在 |
| 注册事件 | `SessionStart`、`UserPromptSubmit`→activity、`PreToolUse`→activity、`PostToolUse`→tool_finished、`Stop`→run_completed；`Notification` 按通知类型识别权限/输入等待，忽略 `idle_prompt` 完成回声 |
| 需要你做 | 在 IDE 的 **设置 > Hooks** 启用全局配置，并将「运行方式」从默认的「沙箱运行」改为「本地自动运行」，否则不生效 |

**坑**：
- [官方配置文档](https://docs.trae.cn/ide_hook-configuration-reference)（2026-10-14 核对）明确 Windows 默认用 PowerShell。命令必须写成 `& 'D:/path/AgentBark.exe' hook ...`；只有双引号路径会报 `UnexpectedToken: hook`，本机 Agent Hooks 日志已复现。Codex 的 Windows PowerShell 命令也采用此调用格式；使用 Bash/cmd 的适配器保留原命令格式。
- TRAE 的 `Notification` 包括 `permission_prompt`（权限确认）、`ask_user_question` / `document_review` / `browser_interaction`（输入等待），以及 `idle_prompt`（任务完成）。完成由 `Stop` 上报，不能将 `idle_prompt` 重新解释为等待。
- 首次或更新配置后，检查 **设置 > Hooks** 的全局配置已启用，且运行方式为 **本地自动运行**；同页可打开 **Agent Hooks** 执行日志。说明在启用接入后的 message 和卡片提示中显示，接入页不再显示顶部「接入更新提醒」。
- TRAE **没有失败事件**，所以收不到 `run_failed`；
- **手动中止不发 Hook**：2026-10-14 本机日志确认只有 SessionStart / UserPromptSubmit，但 `renderer.log` 的 `[DoneHandler] Stream done event received` 带 `status: "canceled"` 和准确的 sessionId。GUI 每秒增量读取国内版/国际版最新启动目录下各窗口日志，合成 RunAborted（静默移除运行态，不报任务失败）。日志时间早于会话最新活动时忽略，管道消费时再次校验，防止旧中止清掉新回合。此补充机制依赖非官方日志格式，日志缺失或版本变化时保留最后已知状态；
- `PreToolUse` 是阻塞型 hook，我们的子命令恒为放行（exit 0、不输出 stdout），不影响工具执行；
- 心跳（activity）是「思考中 / 执行工具」实时状态的来源，缺了它流光只会亮等待 / 完成 / 失败色，不会亮思考色。
- **每条 hook 载荷都带 `agent_id` / `agent_type`（实测恒为 `solo_agent`）**：2026-11-23 的 Agent Hooks 日志里 `SessionStart` / `UserPromptSubmit` / `Stop` / `Notification` 完全一致。通用的「`agent_id`/`agent_type` 非空即子代理」启发式（Claude Code 只在子代理内部才给这两个字段）会把主会话的**每一条**事件都判成子代理——通知被静默丢掉（音效与屏幕流光同样按 `is_subagent` 短路），悬浮窗还会把主会话的完成行标成「子代理 01」。适配器里按 ZCode 同款覆盖：TRAE 只认显式布尔字段 `is_subagent` / `subagent`（首个布尔字段优先，与 bark-core 同口径）；
- **合并后的两种模式（Agent / IDE）都会触发同一套 hooks**（2026-11-26 实测：Agent 模式问天气、IDE 模式问电影票，`SessionStart` / `UserPromptSubmit` / `Stop` / `Notification` 齐全，工具类 hook 只对 Grep 这类本地工具触发）。事件按 `session_id` 归属，载荷里没有区分模式的字段——数据层唯一差异是 workspace（Agent 模式跑在 `solo-lite-runtime.code-workspace`，IDE 模式是普通 folder 工作区），接入侧不需要分两套。

---

## 3. WorkBuddy Code（原 CodeBuddy）

> 2026-12-15 官方公告：CodeBuddy 更名为 **WorkBuddy Code**（5.0）。id 仍是 `codebuddy`，CLI 二进制（`codebuddy` / `cbc` / `codebuddy-code`）、配置目录 `~/.codebuddy`、环境变量 `CODEBUDDY_CONFIG_DIR` 均未变，所以路径与钩子配置全部沿用。以下记录里写「CodeBuddy」处指的是同一个产品的旧名。

| 项 | 值 |
| --- | --- |
| id | `codebuddy` |
| 配置文件 | `~/.codebuddy/settings.json` |
| 安装标记 | `~/.codebuddy/settings.json` / `.mcp.json` / `skills/`，或原生二进制 `%LOCALAPPDATA%\codebuddy\bin`、`~/.local/bin/codebuddy`（**不能只看 `~/.codebuddy` 目录**：WorkBuddy 也会创建它） |
| 注册事件 | `SessionStart`、`UserPromptSubmit`/`PreToolUse`→activity、`Notification`→input_required（**`idle_prompt` 丢弃**）、`PostToolUseFailure`→tool_failed、`Stop`→run_completed、**`StopFailure`→run_failed**、**`SessionEnd`→run_aborted（会话结束释放）** |
| 需要你做 | 无（**实测 5.14.0 直接生效**，不需要 `/hooks` 审核）；事件流一直没有记录时，才在会话内运行 `/hooks` 面板确认 hooks 已加载 |

**坑**：官方 CLI 事件表此前未公开，现在已挂出（codebuddy.ai/docs/zh/cli/hooks，CodeBuddy Code CLI v1.16.0+ Beta，27+ 事件，近逐字镜像 Claude Code）——已按 Claude Code 同款口径补齐 SessionEnd / StopFailure / 心跳。官方同样明确 Stop 在用户中断时不触发，中止释放逻辑与 §1 Claude Code 一致。升级后需**重新开关一次**让新事件写入配置（校验只认 exe 路径，旧配置不会误报失效，但缺新事件）。

**不需要审核（2026-12-14 本机实测，CodeBuddy Code CLI 5.14.0）**：官方文档仍写「所有外部修改需在 `/hooks` 面板审核后生效」，实测**不成立**——写进 `~/.codebuddy/settings.json` 的 hooks 下一个回合就直接执行（`~/.codebuddy/logs/<date>/*.log` 里 `[HookExecutor] spawn ... --event UserPromptSubmit` 在写完配置约 1 分钟后出现），配置里没有任何 trust/approved 字段，CodeBuddy 自己的日志里也没有审核记录。所以接入提示不再把「先审核」写成必做步骤，只说「没生效再去 `/hooks` 确认」。

**`Notification` 分两类，`idle_prompt` 必须丢弃（2026-12-14 本机实测）**：官方 hooks 文档把该事件的 matcher 列为 `permission_prompt`（要授权）/ `idle_prompt`（空闲超过 60 秒）/ `auth_success` / `elicitation_dialog`。`~/.codebuddy/logs/<date>/*.log` 里的 `[cbc-kw=HOOK] event=Stop` → `[HookExecutor] ... --event Notification` 两次都是**整 60 秒**后（20:00:26.194 → 20:01:57.910、19:59:02.307 → 20:00:02.310）：这是回合结束后的空闲回声，不是新的等待信号。它远超状态机的 10 秒终态回声窗（`state::IDLE_ECHO_GRACE_MS`），按 `InputRequired` 收下就会给**刚完成的会话**在完成色之后凭空建一行「等待输入」——用户反馈的「结束之后过一段时间会变成等待输入」即此。现在适配层对 CodeBuddy 的 `idle_prompt`（含大小写变体；无 `notification_type` 的旧载荷按正文「waiting for your input」/「等待你的输入」认）整条丢弃，`permission_prompt` 照旧升级为「需要确认」，未知类型仍按「等待输入」保底。Claude Code 的同名正文通知**不跟着改**——它的提问等待没有别的信号，见 §1。

**漏收 Stop 的兜底（2026-11-20，本机未安装 CodeBuddy，未现场实测）**：CodeBuddy 的 `Stop` hook 是 fire-and-forget，IDE 版还有「任务已完成但 hook 没送达 / 宿主提前回收进程」的反馈；此前 5 分钟核验对 CodeBuddy 没有任何来源可读，一次漏收就会永远停在「思考中」。现在 daemon 按 hook 声明的 `transcript_path`（官方 hooks 口径是每条 hook 都带；本机未实测）做只读核验：

- CLI / WebUI 的 `~/.codebuddy/projects/<mangled-cwd>/<session_id>.jsonl`：只认最后一条记录是助手回答、`status=completed`，且没有失败/中断标记（`error`、`isApiErrorMessage`、`aborted`、`providerData.skipRun`）；后面还有 `function_call` / `function_call_result` / `reasoning` 或任何**非元数据**记录（只放行 `session-meta` / `file-history-snapshot` / `turn-metrics` / `summary` / `ai-title`），或状态是 `incomplete`、缺 `status`、缺时间戳，都不算完成。末尾没有换行的最后一条记录也会被读取。
- IDE / VS Code 扩展的 `CodeBuddyExtension/Data/.../history/<ws>/<conversation>/index.json`：只认 `messages[]` 最后一条是 `assistant`，**以它的 `messages/<id>.json` 为准**（每秒重读：索引不变时 body 后落盘/半写也能补到）；body 缺失或不可解析时才退回索引里的内联副本。最后一条是 `tool` 或 `user`、没有显式 `status`、没有时间戳都不收档；索引里的 `id` 必须是单段文件名（防跨目录读取）。
- 候选还必须晚于本回合起点与最近一次 hook 活动，并稳定 5 秒才投递（防止模型先落文本、随后才追加工具调用的半回合误报；这个窗口只是代理证据，实测到更大的「文本记录 → 工具记录」间隔时应调大）；5 分钟定时核验和托盘「检测运行状态」都会重读，已投递的同一答案不会重复通知。
- 读取失败、文件不存在、格式漂移都**保留最后已知状态**，等 hook 或下一次核验；只读，不写 CodeBuddy 任何文件。`transcript_path` 缺失/非法时**不做全盘扫描、也不按 session id 查找**（CodeBuddy 没有 Qoder 那种精确查找兜底），只保留最后已知状态。若反馈者仍复现，先设 `BARK_DEBUG=1` 看 hook 是否带 `transcript_path`、该文件是否就是上述两种形态之一，再决定是否补新格式。

---

## 4. Qoder（国际版 + 国内版 Qoder CN）

| 项 | 值 |
| --- | --- |
| id | `qoder` |
| 配置文件 | **`~/.qoder/settings.json`（国际版，桌面应用 / IDE / CLI 三个入口共用）** · **`~/.qoder-cn/settings.json`（国内版 Qoder CN）** |
| 安装标记 | `~/.qoder` 或 `~/.qoder-cn` 目录存在（装任一版本都能检测到） |
| 注册事件 | `UserPromptSubmit`→activity、`PreToolUse`→activity、`Notification`→**见下（授权等待=等待色）**、`PostToolUseFailure`→tool_failed、`Stop`→run_completed、**`SessionEnd`→run_aborted（主动中断清场）** |
| 需要你做 | 桌面版实测改完即生效；若未生效，完全退出并重启对应应用 |

> 国际版与国内版**合并成一条 adapter**（与 TRAE 的「国际版 / 国内版」同样式）：存在哪个配置文件就写哪个，两个都在就都写——一般人不会同时装两个版本。原来的独立条目 `qoder-cn` 已下线，老配置里的开关会在加载时并到 `qoder` 上。

**事件表取两个版本都支持的交集**（没注册的两个实测都无功能损失）：`SessionStart` 在本仓库是空操作（不通知、不建档，见 `state.rs` 的 `apply_session_event`）；`PermissionRequest` 国际版实测**从不触发**（授权等待走 `Notification`），CN 文档也没列它。

**2026-09 探针实测**（探针方法见本文最后一节）：

- **国际版**：桌面应用 `Qoder v0.2.3`（`QODER_HOOK_SOURCE=cli`、hook 协议 `1.1.47`）与 IDE（`=ide`、`1.29.0`）**都从 `~/.qoder/settings.json` 读 hooks**；应用重写该文件时会**保留**我们写入的 `hooks` 键；
- **国内版**：CN IDE **实测读 `~/.qoder-cn/settings.json`**（`QODER_HOOK_SOURCE=ide`、协议 `1.29.0`）。⚠️ 官方帮助文档（`help.aliyun.com/zh/lingma/hooks`）至今仍写 `~/.lingma/settings.json`，那是灵码时代「VS Code 插件线」的家——埋在那儿的探针**一次都没被调起**，CN 自带引擎（`resources/app/resources/bin/…/QoderCN.exe`）里也搜不到任何 `.lingma` 文件路径，只有 `.qoder-cn/shared_client`。**别照文档改回去**；
- 「等你授权」两版一致：**`Notification` + `notification_type=permission_prompt`**（`message` 形如 `Tool Bash requires confirmation`）→ 归一到 `InputRequired` 后被 `normalize()` 升级为 `PermissionRequired` → 等待色「需要确认」；
- 「主动中断」两版一致：正常回合是 `… Stop` + `SessionEnd`（相隔约 150ms），**用户主动中断的回合只有 `SessionEnd`、没有 `Stop`**。不注册 `SessionEnd` 的话，被中断的会话会永远留在「运行中」列表、流光一直停在思考色；它归一成 `run_aborted`（中止）——会话立即清出列表，流光在没有别的会话在跑时直接收起（不亮失败色也不亮完成色、不通知，那是你自己按的停止）。正常回合那条 `SessionEnd` 会被状态机的**终态回声**抑制（不重复处理、不压掉完成色）；
- `Stop` 带 `last_assistant_message`（助手回复全文），已优先取作通知正文；桌面应用模式下 `cwd` 是它自己的会话目录（`…\Documents\Qoder\<日期>\<会话id>`），项目名推导会自动跳过会话 id / 日期这类目录段；
- **额度用尽 / 鉴权失效不发任何 hook**（2026-11-16 本机实测，Qoder CN 0.5.12，账户额度耗尽）：模型请求被服务端拒绝时 hooks 停在上一条 `UserPromptSubmit`，**没有 `Stop`、没有 `SessionEnd`**，会话会一直停在「思考中」。引擎会在 transcript 末尾写一条 `model="<synthetic>"`、`isApiErrorMessage=true` 的助手消息（实测原文：`inference.remoteChat.stream failed (403): {"pricingUrl":"https://qoder.com.cn/pricing?client=qoder"}`）。daemon 每秒增量尾读**当前回合**的 transcript，把它合成 `run_failed`（通知提示「额度或套餐不足」并带 pricing 链接），与 Codex 的 `usage_limit_exceeded` 同口径。只认当前回合：错误早于会话 `started_at`、之后又有 `user` 记录（新提示或工具结果）或正常助手回复、`aborted:true` 的合成消息都不算；transcript 路径优先取 hook 的 `transcript_path`，缺失时按精确 session id 在 `~/.qoder/projects/<项目>/<id>.jsonl` 与 `~/.qoder-cn/projects/...` 下查找；读不到或格式变化时保留最后已知状态（非官方格式，只读不写）。
- **回合结束后还会跑「记忆」后台代理，工具 hook 会晚到且没有终态**（2026-11-18 本机实测，Qoder CN 0.5.14）：内置 `qoder-memory` 插件注册的是 **async `Stop` hook**，主回合 `Stop` 之后约 1 分钟起跑一个 **memory-fork 回合**，用 `Read / Write / Edit / Glob` 读写 `~/.qoder-cn/memory/*.md` 与 `~/.qoder-cn/projects/<项目>/memory/`。这些工具调用**按父会话 id 触发我们注册的 `PreToolUse` / `PostToolUse`**，但那个 fork 回合**没有 `Stop`、没有 `SessionEnd`**——放行进状态机就会给刚完成的会话凭空建出一行「执行工具 → 思考中」，而且没有任何事件能收掉它（用户可见症状：**「Qoder 完成后过几分钟又自动变成思考中」**，实测 16:00:29 `Stop` → 16:01:33 起 memory-fork 的 `Read/Write/Edit` 全部打到我们的 hook，之后再无终态）。adapter 侧按**路径**过滤：工具事件里的文件落在 `~/.qoder` / `~/.qoder-cn` 里就判为 agent 内部维护，整条丢弃（判据与实测记录见 `claude_style::touches_qoder_home`）。用户的工程不会在这两个目录里；代价上限是「有人让 Qoder 改 `~/.qoder` 里的文件时，这一轮少显示执行工具相位」；
- ⚠️ **国内版桌面应用启动时会整份重写 `~/.qoder-cn/settings.json`**（连 CN IDE 自己的插件键都一起冲掉），我们写的 hooks 会被清掉。UI 侧已把「配置开着但 hook 不在」显示成开关关闭，点一下即重新写入（见 §0 与排查清单）。

**实测状态**：

| 入口 | 是否读对应配置 | 状态 |
| --- | --- | --- |
| Qoder 桌面应用（国际版）/ IDE / CLI | ✅ `~/.qoder/settings.json` | 探针实测通过 |
| Qoder CN IDE | ✅ `~/.qoder-cn/settings.json` | **端到端验证通过**（2026-09-10：授权弹窗亮起等待色、主动中断立刻清场不卡在思考色） |
| Qoder CN JetBrains 插件 | 同家目录、同引擎（`shared_client/bin/QoderCN.exe`） | 不适用（见下） |
| Qoder CN CLI（独立发行版） | 官方 CLI 文档写的就是这份 | 待验证 |
| Qoder CN VS Code 插件 | ✖ 不读——`tongyi-lingma 2.6.7` 引擎里没有任何 hook 事件代码 | 该产品线不支持 hooks |

> 插件线**只在你用它的 Agent / 对话功能时才会触发 hook**。只用它做代码自动补全（不走 agent）的话，一条事件都不会产生——这种用法既不需要接入，也不需要验证。

---

## 5. Codex

| 项 | 值 |
| --- | --- |
| id | `codex` |
| 配置文件 | `~/.codex/hooks.json` |
| 安装标记 | `~/.codex` 目录存在 |
| 注册事件 | `SessionStart`；`UserPromptSubmit` / `PreToolUse`→activity；`PostToolUse`→tool_finished；`PermissionRequest`→permission_required；`Stop`→run_completed；`Interrupt` / `SessionEnd`→run_aborted |
| 需要你做 | 首次接入或新增/修改钩子后，在 Codex CLI 的 `/hooks` 中审阅并信任对应定义 |

[官方 Hooks 文档](https://learn.chatgpt.com/docs/hooks)（2026-10-14 核对；本机 CLI `0.162.0-alpha.17.2`）已包含回合、工具与中断事件。此前仅注册 SessionStart / Stop / PermissionRequest，缺少 activity 来源：SessionStart 只表示会话建立，本程序不会据此显示思考中。现在使用实际回合与工具事件推进状态。

`agent-turn-complete` 属于旧 `notify` 机制，不注册进 `hooks.json`。`Interrupt` 用于主会话的活动回合中断，`SessionEnd` 用于主会话结束；两者按中止收场，不冒充成功。

2026-10-15 本机确认额度耗尽时只留下 `task_complete.error.codex_error_info = "usage_limit_exceeded"`，没有结束 hook。daemon 每秒增量读取已跟踪会话的 transcript，将带明确 `error` 的 `task_complete` 补为 `run_failed`，额度不足显示「额度已用完」。日志路径优先取 hook 的 `transcript_path`，缺失时只读查询 `CODEX_HOME`（默认 `~/.codex`）下 `state_5.sqlite` 的对应会话。只匹配当前 `turn_id`，不重放历史错误；普通工具错误和可重试错误不触发回合失败。失败事件进入原有历史、通知、流光和音效管道。

桌面端 `composer_predictions` 会自动请求下一句输入建议，也会触发 hooks。按已验证的内部 prompt 前缀标记并过滤该回合的后续事件，避免生成额外「思考中」行。已结束回合按 `turn_id` 拦截迟到工具事件，不再只依赖 10 秒回声窗口；用户的新回合正常接入。上述日志格式、数据库和内部 prompt 都是非官方补充信号，格式变化、缺少回合标识或日志不可读时保留最后已知状态；异步等待不吞掉工具活动与失败，只有回答、明确工具错误或回合终态解除；必要时可本地移除。

Windows PowerShell 下命令使用 `& 'D:/path/AgentBark.exe' hook ...`。2026-10-14 本机复现旧双引号路径写法报 `Unexpected token 'hook'`；启动对齐会修正旧命令，保留用户其他 hooks。

Codex 的信任按钩子定义 hash 记录；新增或修改后会跳过执行，直到用户重新信任。启动对齐改动配置时显示信息提示，不自动修改信任记录。已有未变化钩子的定义保留。默认启用 hooks；若用户或管理配置显式关闭，需在相应配置层处理。

---

## 6. ZCode

Z.ai（智谱 GLM）的编程 Agent（Electron 桌面应用 `ZCode.exe`；**实测版本 3.11.2.6792 / Windows**）。桌面应用与内置 CLI 共用同一份用户级配置。

| 项 | 值 |
| --- | --- |
| id | `zcode` |
| 配置文件 | `~/.zcode/cli/config.json`（Windows `%USERPROFILE%\.zcode\cli\config.json`）。模型配置在 `~/.zcode/v2/config.json`，我们**不碰** |
| 安装标记 | `~/.zcode` 目录存在 |
| 注册事件 | `SessionStart`→session_start、`UserPromptSubmit`/`PreToolUse`→activity、`PostToolUse`→**tool_finished**（等待状态解除信号，见下）、`PermissionRequest`→permission_required（`AskUserQuestion` 时→input_required）、`PostToolUseFailure`→tool_failed（带 `is_interrupt` 时→run_aborted，防御式）、`Stop`→run_completed、手动中断→**run_aborted**（非官方，见下） |
| 需要你做 | **新建会话**（配置在会话启动时拍快照）。没有信任/审核环节 |

**写入形态**（与 Claude 系有两处结构性不同：事件多嵌一层 `events`、有文件级总开关）：

```json
{
  "hooks": {
    "enabled": true,
    "events": {
      "Stop": [
        { "hooks": [ { "type": "process", "command": "C:\\...\\AgentBark.exe",
                       "args": ["hook", "--agent", "zcode", "--event", "Stop"],
                       "enabled": true, "timeoutMs": 5000 } ] }
      ]
    }
  }
}
```

条目用 `type: "process"`（`command` 是 argv[0]，其余走 `args`，**不经过 shell**）：ZCode 的 `type: "command"` 会把整串交给系统 shell，而 Windows 上用哪个 shell 官方没写、各版本还不一样，`process` 直接绕开引号与方言问题。

**坑**：

- **事件嵌在 `hooks.events.<Event>` 两级下**。插件的 `hooks/hooks.json` 才是顶层 `hooks.<Event>`，两者混淆会让**整份 config.json 加载失败**（同类实现的原话是 "config.json fails to load"）；
- **文件级总开关 `hooks.enabled` 默认 false**，不置 true 一个 hook 都不会执行；但我们**只在该键缺失时补 true**——你显式写的 `false` 会被保留并**拒绝注册**（界面会提示怎么处理），绝不覆盖你的选择；
- **配置文件必须是「无 BOM」的合法 JSON**。实测：带 UTF-8 BOM 的文件被判 `config_file_invalid`、**整份 hooks 静默失效**——`~/.zcode/cli/log/zcode-<日期>.jsonl` 里能看到 `Config file failed to load`（`Unexpected token '锘?`）。我们写出的文件不带 BOM；手工编辑后失效先查这里；
- **`matcher` 键整个省略**：文档说缺省/空串/`*` 都是「匹配全部」，但有严格解析器会把空串当非法、进而丢弃整份来源；
- **`PermissionRequest` 是阻塞型，hook 可以返回 Allow/Deny**，而且**同事件 hook 串行执行、后写的决定覆盖先写的**（一个放行 hook 能悄悄盖掉别人写的 deny）。我们只通知：**永远不输出决定**（stdout 为空、退出 0），任何异常都 fail-closed 回 ZCode 自己的权限流程；条目 `timeoutMs` 也只给 5000（同类实现给这个事件配到 600000，是因为它真的要替用户做决定）。代价：授权提示会多等我们一下——daemon 在跑是毫秒级，daemon 未运行最坏约 2 秒（bark-cli 读 stdin 的 2s 超时）；
- **只有 7 个事件**，没有 `Notification`、`SessionEnd`、子代理生命周期事件。**实测：手动终止（停止按钮 / Esc）一个 hook 都不发**——两种时机都验过：① 模型思考中中断，探针停在 `PostToolUse`；② **工具正在执行时中断**（让它跑 `sleep 180`，在 130 秒内中断），探针停在 `PreToolUse`。更细的一层：ZCode 内部其实**试图**调 `PostToolUseFailure`，但 1ms 内就把 hook 进程取消了（日志里是 `hook.run.failed`），所以我们什么都收不到；文档里的 `is_interrupt` 字段在当前版本的中断路径上从未出现。
  **对策（非官方）**：daemon 会**每秒增量读一次 ZCode 的本地日志**（`~/.zcode/cli/log/zcode-<日期>.jsonl`），识别中断记录后合成一条 **`run_aborted`（中止）**——效果是**按停止后约 1 秒内**会话清出列表、流光在没有别的会话在跑时直接收起（不亮失败色、不亮完成色、不通知；与 Qoder 的 `SessionEnd`、DSH 的 `aborted` 统一到同一类）。判据见下文「中断信号」；应用升级改了日志格式时保留最后已知状态，不推断结束。不想让它读日志，关掉 ZCode 接入开关即可（那时它完全不工作）。
  「等你输入」只覆盖走 `PreToolUse`/`PermissionRequest` 的提问（`AskUserQuestion`），计划模式批准（`ExitPlanMode`）按「需要确认」通知——这类交互本身**不能**由 hook 代替你回答；
- **`PostToolUse` 注册为 `tool_finished`（工具收尾）**：它是**等待状态解除的唯一信号**——答完 `AskUserQuestion` / 批完权限后，agent 要先思考一段时间才可能调下一个工具，这期间没有 `PreToolUse`（下一次工具开始才有）、没有 `UserPromptSubmit`（新回合才有）。曾经以「进程开销翻倍」为由不注册它，实测代价算错了方向：每轮多 3 次起进程（毫秒级）几乎无感，而「答完问题后等待色卡几十秒、直到下一个工具才开始」是用户每天可见的（实测复现）。它当心跳处理：相位回落思考中、会话留在表里；不通知、不入历史、不响音效（与 `activity` 同口径的纯状态信号）。注意收尾时点=工具结束：被批准工具**执行期间**相位仍是等待中（那段时间本来就没有事件），收尾才解除；乱序晚到（Stop 之后才到）由状态机的回声防护抑制，不会复活刚结束的会话。
- **子代理不触发任何 hook（2026-10-21 实测，3.16.2）**：派生一个只读子代理跑完整回合，`Stop` / `SessionStart` 零投递（daemon 侧事件 id 落盘零增量），同一时刻主会话 hook 照常工作——hook 通道对子代理**全盲**。子代理的识别与显示全部走日志通道（见下文「子代理语义」）；hook 载荷路径仍保留防御式判定（显式布尔 `is_subagent`/`subagent` 与 `sess_subagent_*` 命名——旧代确实发过子代理 hook，未来版本也可能恢复），但「`agent_type` 非空即判子代理」的通用启发式对 ZCode 会误伤主会话（`agent_type` 是 `SessionStart` 的可选普通字段），适配器里已显式覆盖；
- **别指望项目级 hooks**：写在 `<工作区>/.zcode/config.json` 或 `zcode.json` 里的 `hooks` 在现行版本被整体忽略（日志记 `config_project_hooks_ignored`），设置页也隐藏了工作区作用域入口；只有用户级这份生效；
- **同一份文件里可能有别的工具的条目**（clawd / OpenViking / Hindsight 等都往这里合并 hook）。我们只在数组末尾追加**自己的独立组**、按条目摘除，既不并入也不重排别人的组；反过来，clawd 见到我们的 `PermissionRequest` 条目会拒绝注册它自己的阻塞 hook（它的自我保护，对我们无影响）；
- **`AskUserQuestion` / `ExitPlanMode` 不走授权决定通道**，对我们只是「通知怎么写」的差别：前者归一为 `input_required`（「等待输入」），其余 `PermissionRequest` 是 `permission_required`（「需要确认」）。

**实测证据**（2026-09-10，ZCode 3.11.2.6792 / Windows）：埋 `type: "process"` 探针（`command` 为含空格的 node 绝对路径）后新建会话，**10 次 hook 被真实调起**，顺序为 `SessionStart → UserPromptSubmit → PreToolUse → PostToolUse → PreToolUse → PostToolUse → PreToolUse → PermissionRequest → PostToolUse → Stop`；stdin 载荷同时保留 camelCase 与 snake_case（`hook_event_name`/`hookEventName`、`tool_name`/`toolName`、`session_id`/`sessionId`、`tool_use_id`/`toolCallId`）；`Stop` 同时带 `last_assistant_message`、`responseText`、`responsePreview`（适配器三个都试，取到即用）；`PermissionRequest` 带 `tool_name`、`riskLevel`、`reason`（如 `High risk tools require explicit approval`）；`hook.run.failed` 全程 0 条。同一轮还验证了「真实 `AgentBark.exe hook --agent zcode` 子命令 → daemon」链路（HTTP 200、退出 0、stdout 为空）。

**另一轮专门验中断**（7 个事件全埋探针）：① 会话跑到一半手动终止 → 探针序列停在 `PostToolUse`，无任何终态事件；② **工具执行中终止**——`PreToolUse` 拿到 `Bash {"command":"sleep 180 && echo WAIT_DONE_180S","timeout":200000}` 后中断，130 秒后直接是**新会话**的 `SessionStart`，中间一个事件都没有。两次中断的真相在 ZCode 自己的日志里：

```
16:28:00.959  v4.stop.foreground_execution_inspected  {"runtimeStopKind":"stopped","activeForegroundExecutionId":"runtime_command_1"}
16:28:00.960  hook.run.failed  {"hookEventName":"PostToolUseFailure","hookIndex":0,"source":"config.PostToolUseFailure.0.0"}   ← 它试了，1ms 后取消
16:28:00.982  turn.failed
16:28:00.984  "v4 background turn failed" {"error":"Turn was cancelled."}
```

**中断信号**（看门狗用的判据，跨 4 天日志实测 12 次中断 1:1 对应）：`v4.stop.foreground_execution_inspected` 且 `runtimeStopKind == "stopped"`，或一条**顶层没有 `event` 字段**的 warn 记录其 `context.error` 含 `cancelled`。**不能**用 `turn.failed` 判：实测 20 条里只有 12 条是中断，其余是真实的模型/工具失败（那种情况 hook 正常上报，再合成一条就重复了）。看门狗还有两道保险：只对「会话表里还在跑」的会话生效（正常回合的 `Stop` 已清表 → 不重复通知），同一会话 30 秒内只合成一次（两条记录相隔 25ms）。

**会话 id 单版本口径**（2026-10-21 收敛）：只认现行格式——主会话 `session_<32hex>`（3.16.2 起实测，日志、artifacts、SQLite 同源）、子代理 `sess_subagent_agent_<uuid>`（**子代理不换前缀**：bundle 里 `sess_` 前缀与 `subagent_agent_` 标记是两个独立常量，前缀更名只施加于主会话；曾推定 `session_subagent_*`，实测不存在）。历史背景：2026-10-20 曾因 `session_` 不含 `sess_` 前缀（第 5 个字符是 `i` 不是 `_`）整行丢弃新版日志——当日 GLM 额度耗尽连写 5 条 `status:"failed"` 的 `turn.failed`（`cause.message = "exceed quota limit"`，providerCode 1005），零通知、会话卡「思考中」直到心跳判死兜底。旧代 `sess_<uuid>` 主会话不再支持：ZCode 全量自动更新，没有停在旧版的用户；真出现旧版日志时保留最后已知状态，不推断结束。

**子代理语义**（ZCode 版，2026-10-21 实测 + 实现）：子代理会话**不触发任何 hook**，识别与显示全部由日志看门狗完成——子代理行的 `turn.started` / `tool.call.started` / `turn.completed`（都带 `context.parentSessionId` 血缘与 `context.toolName`）被折成合成事件塞进管道：`Activity`（思考中/执行工具，建档）与 `RunCompleted`（摘表），带 `parent_session_id` 与 `is_subagent`。建档、挂树（悬浮窗 `↳` 缩进 + 「子代理」标记，与 DSH 同一套前端）、向父会话传播存活全部复用既有机制；通知 / 音效 / 全屏特效三道 `is_subagent` 门拦着，纯显示不扰人。子代理的 `turn.failed` 走与主会话相同的终态信号路径（cancelled → 中止、其余 → 失败），照常合成以收掉会话条目——早年「子代理失败不合成」的拒绝是因为特效通道还没有门，如今门已齐（`burst_for_event` / `edge_kind`）。缺血缘的子代理行不折活动（挂不了树，宁可不显示）；`turn.completed` 摘表后若同一子代理被 `SendMessage` 续开新回合，下一条 `turn.started` 会重新建档。

另外两条**通用**的加载/行为规则值得记住：
- **hooks 配置里任何一条不合规，整份配置都会被拒**（`config.file.invalid`，日志给出精确路径如 `hooks.events.PostToolUse.0: Invalid input: expected object, received null`），不是只有那一条失效——BOM 那次是同一个机制；
- ZCode 的 Bash 调用会带**自己声明的超时**（上例 `tool_input.timeout = 200000` 毫秒），理论上可用来「按工具真实预期时长」自适应判断静默是否合理（当前实现没有使用；静默不用于推断终止）。

---

## 7. OpenCode（插件型）

| 项 | 值 |
| --- | --- |
| id | `opencode` |
| 生成的插件 | `<配置目录>/agent-bark/opencode-plugin.js`（Windows 为 `%APPDATA%\agent-bark\opencode-plugin.js`） |
| 登记位置 | `~/.config/opencode/opencode.json` 的 `plugin` 数组（绝对路径） |
| 安装标记 | `~/.config/opencode/opencode.json` 存在 |
| 事件映射 | 终态：`session.idle`→run_completed、`session.error`→run_failed（**载荷含 `MessageAbortedError`（Esc 取消）时→run_aborted**，后续 `session.idle` 压制到新 busy 回合开始）；打断：`permission.updated`→permission_required；会话：`session.created`→session_start；心跳：`session.status`（busy→activity、retry→tool_failed）、`message.part.updated` 的 tool 部件（pending/running→activity 带 tool_name、error→tool_failed） |

**心跳与元数据（事件名以官方 SDK `types.gen.ts` 为准）**：
- 旧版映射里的 `permission.asked` / `question.asked` **在 opencode 里不存在**（权限打断实际是 `permission.updated`，question 事件根本没有），导致权限打断也收不到；已修正。
- 心跳缺失曾是「跑的时候毫无表现（无思考中/执行工具、流光不亮）、完成才弹一条通知」的根因：会话「运行中」表完全靠 Activity 心跳建档。现在回合开始走 `session.status` busy（按会话去重，retry 恢复后的 busy 不重复计回合），工具执行走 `message.part.updated` 的 tool 部件（按部件 id 去重——state 会 pending→running→completed 逐态各推一条，不去重 tool_calls 会双计）。
- 运行中的事件只带 `sessionID`，cwd 唯一来源是 `session.created`/`session.updated` 的 `info.directory`，子代理标记唯一来源是 `info.parentID`——插件内按 sessionID 记忆（有界缓存），终态/等待通知才有项目名，子代理会话的终态不刷通知。
- 工具部件 `state.status === "error"` 与模型调用重试（`session.status` retry）都归一 **tool_failed**（会话保持运行中、不通知、中性色入事件流），不是回合失败。

**中止检测**：官方事件页没有 abort 语义文档；`MessageAbortedError` 判定来自社区插件 opencode-auto-resume 的实证（Esc 取消走 session.error + 同名错误）。插件 JS 里做防御式字符串匹配（错误 name 含 abort / 序列化载荷含 MessageAbortedError），匹配不上回落 run_failed——最坏情况 = 无中止检测的旧行为。升级后需**重新开关一次**刷新插件文件。

**坑**：
- 插件对象由通用 **`event` 回调**接收事件流（`event: async ({ event }) => …`）后按 `event.type` 分发；早期版本把 `"session.idle"` 当 hook 键直接挂，与官方 API 不符、根本不会被调用（已修）；
- 生成的 JS 里**内嵌 daemon token**（在注释里也写了「勿提交到版本库」）——重新登记会刷新该文件。

---

## 8. DeepSeek Harness（插件型）

| 项 | 值 |
| --- | --- |
| id | `dsh` |
| 数据根 | `$DSH_HOME`，未设置时默认 `~/.dsh` |
| 生成的插件 | `$DSH_HOME/agent-bark/plugin.js` |
| 登记位置 | `$DSH_HOME/cordis.patch.yml`（**insert 补丁**形式，按固定 `id` 寻址，不与用户条目混） |
| 安装标记 | `$DSH_HOME` 存在（不存在时**拒绝注册**，绝不凭空创建） |
| 生效方式 | **必须重启 dsh**（实测运行中的 dsh 不会挂载 patch 新增条目） |

**事件映射**（插件内部归一化后直接 POST `/event`，不经过 hook 子命令）：

| DSH 事件 | 模式 | → 统一事件 | 正文 / 说明 |
| --- | --- | --- | --- |
| `session/event` 的 `turn/start` | emit | `activity`（**唯一建档点**） | 不带 `keepalive`，daemon 允许据此新建「运行中」条目；同时启动回合内的周期保活 |
| `session/event` 的 `tool/call` | emit | `activity` | 带 `tool_name`，面板显示「执行工具」；**含子代理**（带 `is_subagent` + `parent_session_id` 血缘）；只在回合开着时发 |
| `session/event` 的 `turn/end` | emit | （记原因，不直接发终态） | 记下 `reason.kind` 与回合号、停掉保活；agent 已知静止时排一次收尾 |
| `session/event` 的 `tool/result` | emit | `tool_finished`（不带 `keepalive`，即 false） | 真实工具收尾立即上报，`force: true` 绕过节流；允许解除等待输入/确认，不等待周期心跳 |
| `session/event` 其余事件 | emit | `tool_finished` + `keepalive: true`（5s 节流保活） | `user/*`、`approval/*`、提问审计除外；**只在回合开着时**发（回合外的 title / end-seed / compaction / command / model-selection… 一律不上报——它们正是「没有会话在跑却挂着思考中」的来源） |
| `agent/status` running | emit | 只登记（**不建档**） | 唤醒但没回合（消息被清空 / 回执唤醒）、开屏预创建的空会话都会走 running，建档交给 `turn/start` |
| `agent/status` running→idle | emit | 终态（**静止边沿**） | 经 `reportAtRest` 报一次：按 `turn/end` 的 reason 分类（`completed` → 完成；`aborted`/`interrupted` → **`run_aborted`**（用户主动中止：不亮失败色、不亮完成色、不通知）；`error` → `run_failed`；`blocked` → `run_failed`「回合被拦截」；`max-tokens` → 完成但正文带「〔达到输出上限〕」前缀；未知类型按完成兜底），按**回合号**去重 |
| `agent/turn-stopping` | serial（无 `next()`） | 只记回合号提示 | **不再当终态**：官方原文 *"runs before an otherwise completed turn closes and can steer to keep it open"*，按它报完成会在运行还没结束时谎报并吞掉真终态（社区事故 agent-presence#83） |
| `agent/error` | emit | 只记正文 | 请求级错误 DSH 会重试；真正的失败落在 `turn/end` 的 `reason=error`。没有 reason 却又出过错时，收尾按失败报（不谎报完成） |
| `approval/request` | waterfall | `permission_required` | `toolName：reason`；观察完必须 `next()` |
| `user-questions/request` | waterfall | `input_required` | 首个问题的 `header：question`；同样必须 `next()` |
| `agent/disposed` | emit | `run_aborted` | 会话被关闭时把 daemon 的条目收掉（避免缺失结束事件时显示一直残留），随后清记忆表 |

**回合状态怎么判（2026-09-30 重写，这是本节的核心）**：

插件**不猜**「最近有没有事件」，而是按 DSH 官方契约分层取信号（`busyOf`）：

1. **官方回合投影**（首选）：`ctx.sessionProjections.stateOf(session, "turnBoundary").openTurnStartSeq !== null`
   ⇔ 已写 `turn/start`、还没写 `turn/end`（纯日志派生）。DSH 自己在
   `dsh-agent-instructions` / `dsh-agent-preset-registry` / `dsh-hooks-codex` 里用的就是这个
   判定式；插件开发规范（DSH 自带 `cordis-plugin-development` 技能的 `references/practices.md`）
   要求「session log 是唯一真源」「每会话状态用 `sessionProjections` 从日志派生」。
   服务读不到（老版本 DSH）时返回 `undefined`，自动降级到下一层，绝不因此静默失效；
2. **本进程日志推理**：插件自己按 `turn/start` 开、`turn/end` 关维护的开关；
3. **最老版本兜底**：`agent/status` running 或「见过回合级事件」（`seenActivity`）。

⚠️ **为什么不能用「事件静默时长」推断**：父会话等子代理、等审批、等用户回答时**回合开着却
可能十几分钟零事件**（官方口径：*a turn waiting for an approval or an answer included*）。
长静默靠**周期保活心跳**（20s，带 `keepalive: true`）兜底，而不是靠判「它不动了」。纯保活只更新时间和血缘信息，**不改相位、不建档**；等待由真实 `tool/result` / `tool/call`（或新回合 `turn/start`）恢复，回合终态则移除会话。`step/*`、计时器和未知事件不能证明用户已经回答或授权。

⚠️ **为什么不能靠 `agent/status` 当状态源**：它是**边沿通知**（官方目录：*`idle` means no
driver remains scheduled or active*，实现里只在状态跳变时 emit），官方规范明确写
*"Do not poll `agent/status`"*；而且它会在「唤醒后没有回合」时也翻到 running。

**子代理语义**（2026-10-22）：

- **回合边界与任务完成分开**：DSH 插件可靠投递 `run.turn_id`、`run.boundary` 和
  `run.children_active`，不再在插件里扣留完成。公共状态机在后代活跃时把父会话
  保留为 `waiting_children`；后代结束后进入 `settling`，等主代理恢复并完成汇总。
  不再在最后一个子代理结束时补投父代理旧完成。失败、中止立即生效。
  接入协议、事件顺序和已知边界见 [父子任务状态](task-lifecycle.md)。
- **子代理活动驱动流光、也在界面上可见，但不打扰人**：子代理心跳照发（`is_subagent` 门在 daemon
  侧只挡通知/音效/全屏特效/悬浮窗弹出），并经 `parent_session_id` 向祖先递归传播存活（daemon 侧
  `touch_ancestors_at`）——让父行最后活动时间反映后代仍在工作。
  同一条 `parent_session_id` 血缘边还**下发到前端**（`SessionStatus.parent` = 父会话 id 本体，
  展示时才截尾 6 位），悬浮窗与事件流据此渲染 `↳` 层级 + 「子代理」标记（悬浮窗的标签是
  `X 子代理`，口径见 doc/configuration.md 的「子代理怎么显示」）；
  血缘不是一次写死的：建档那条事件可能读不到 `parentSession`（会话头异步加载），所以 daemon 在
  任何带血缘的在位事件上回填（`state.rs` 的 `backfill_lineage`），并拒绝自指血缘；
- **监听器一律 `ctx.on(..., { global: true })`**（waterfall 两个除外）：DSH 经 scope
  carrier 分发 scoped 事件，不带该选项会静默丢事件（社区 dsh-notifier 实测症状：
  `turn/start` 到了、`turn/end` 永远不到，状态飘移）；
- ⚠️ 以上血缘字段（`parentSession`）、scope 分发行径都取自 **Developer Preview** 的
  DSH：升级可能改名/改语义。字段认不出时插件**不猜**，退化成修复前的行为（完成不扣、
  心跳不向父传），不会更糟；DSH 升级后若「主 agent 等子代理时又提前亮完成色」，
  优先检查插件里 `parentStringOf` 读的字段名。

**坑**：
- **cordis.patch.yml 是补丁层，不是条目清单**：顶层 `- id: xxx` 的语义是*覆盖基础树里已有的同名条目*，id 不存在时 DSH 只在 stderr 打一句 `patch: entry "xxx" not found` 然后跳过——插件根本不会挂载，且 GUI 看不到任何报错。新增插件必须写 `- insert: [{id, name}]`（早期版本写顶层 `{id, name}` 导致接入完全无效，已修；旧写法会被识别为漂移并在重新勾选时就地升级）。排障金标准：`dsh web --dump-config`（或 `dsh --profile <名> --dump-config`），条目没出现在输出里就是没挂上；
- `name` 写绝对路径即可，DSH 加载 insert 条目时会经 `pathToFileURL` 转 file:// URL，Windows 盘符路径不需要自己转；
- **改完 patch 必须重启 dsh**（2026-09-10 在 `dsh web` + 0.1.5-rc.1 实测）：往 `$DSH_HOME/cordis.patch.yml` 追加 insert 条目后 20 秒内插件不会被挂载，即使 profile 的 `patchReload` 是 `live`（HMR 只重新加载已挂载的条目）；社区通知插件文档同样写「重启 dsh 生效」。所以 UI 提示写的是「需要重启」，别信「即时生效」；
- 字段实测（0.1.5-rc.1）：sessionId 取 `agent.id`；**cwd 取 `agent.session.header.cwd`**（`session.cwd` 不存在——早期版本取它，导致通知正文没有项目名、只剩一句 `turn N`；`Agent` 上也没有 `cwd` 字段）；最后一条 assistant 文本取 `assistant/message` 的 `data.message.content` 里的 text 块（`Session` 没有 `events` 字段，只有 `eventAt()` / `snapshotEvents()` / `ownEvents()`，`seq` 是「下一个可写偏移」即有效下标 `0..seq-1`）；子代理用 `session.header.origin === 'subagent'` **或** `header.delegationDepth > 0` 判定（DSH 权威口径是 `delegationDepthOf(agent) = max(header.delegationDepth, agent.options.subagentDepth)`——运行时深度「只能加深不能降低」，只读 header 在冷 resume / 策略覆盖时可能偏低）；
- 选型参照（2026-09-30 更新）：**运行边界**照社区通行做法取 `agent/status` 的 running/idle
  边沿语义（Pasumao 以它为主信号；hotpot 明确「一次运行可能跨多个 turn，不能按 turn 通知」，
  所以本插件把收尾挂在**静止边沿**而不是每个 `turn/end` 上；agent-presence#83 的事故就是
  「把 `agent/turn-stopping` 当会话结束」——它每个 turn 都触发，且可以被 steer 打开）；
  **回合是否开着**取官方 `turnBoundary` 投影；**收尾原因**取 durable 的 `turn/end` reason；
  另有三个社区验证过的小构件照抄：Pasumao 的**空转守卫**（`turnRan`：唤醒但没真回合不报完成）、
  Dalcui 的**按 seq/回合记账去重**（`markSettled(keys, turn)`）、hotpot 的**静止宽限窗**
  （`REST_GRACE_MS = 1500`，两条通道帧序无保证）。**没有**照抄的是「用轮询/静默时长推断」这类做法；
- **开屏预创建空会话**（2026-09-28 首修，2026-09-30 加固）：web 打开一个工作区就**预创建一个空会话**
  （会话日志只有 header），但 agent 照样走 `agent/status: running`，甚至还会发零星生命周期类
  session/event。插件现在有三层门：官方回合投影 → 本进程 `turn/start`…`turn/end` 推理 →
  `agent/status` running / 见过回合级事件（`seenActivity`）。**建档只发生在 `turn/start`**，
  running 边沿不再建档（唤醒无回合、开屏空会话都走 running）。仿真用例 9（空会话）与
  用例 10（回合外的会话级事件不得再上报）锁着；
- 两个 waterfall 事件（`approval/request`、`user-questions/request`）是**观察者**：必须把 `next()` 交还下去，否则会把审批/提问请求吞掉；两者的 `reason` / `header` 都是可选字段（键可能整个不出现），取值前要兜底，别把 `undefined` 拼进正文；
- **等待类事件的历史 bug**（2026-09-28 修）：早期重构把通用 `post()` 删了、换成了 `postActivity`，但上面两个 waterfall 处理器还在调用 `post()`——`ReferenceError` 被 try/catch 吞掉，「等待授权 / 等待输入」**从未上报过**（症状：等待色/等待通知时有时无，即「状态显示不准确」的主要来源）。现在统一走 `postBestEffort`（失败补发一次），仿真用例 7 锁着它；
- **开屏预创建空会话**（2026-09-28 首修，2026-09-30 加固）：web 打开一个工作区就**预创建一个空会话**
  （会话日志只有 header），但 agent 照样走 `agent/status: running`，甚至还会发零星生命周期类
  session/event。插件现在有三层门：官方回合投影 → 本进程 `turn/start`…`turn/end` 推理 →
  `agent/status` running / 见过回合级事件（`seenActivity`）。**建档只发生在 `turn/start`**，
  running 边沿不再建档（唤醒无回合、开屏空会话都走 running）。仿真用例 9（空会话）、
  用例 10（回合外的会话级事件不得再上报）、用例 12（turn-stopping 不是终态）、
  用例 13（会话关闭补 `run_aborted`）锁着；
- **回合状态与收尾原因一律读会话日志**（2026-09-30 二次修复）：实测同一个回合里
  `turn/start` **送到了插件**（行建出来了），而 `turn/end` 与 `agent/status: idle`
  **一条都没送到**——只信事件的两条收尾路径全都没触发，卡片挂死「思考中」、光带一直亮。
  现在按官方契约（session log 是唯一真源）用 `session.seq` + `session.eventAt(i)` **回扫日志**
  取「回合是否开着 / 最近一条 `turn/end` 的回合号与 `reason.kind`」；收尾触发点扩到四个
  （`agent/turn-stopping`、`turn/end`、`agent/status: idle`、周期心跳那一下的对账），
  任一到达都能收尾，按回合号去重保证只报一次。回归：`plugin_sim.mjs` case 16（只有日志、
  没有 `turn/end` 事件）、case 17（连 status 事件也没有）、case 14（缺 idle 边沿）；
- **收尾的两条兜底**（2026-09-30 首修，与上一条同源）：
  1. 收尾原来只挂在 `agent/status: idle` 边沿上。实测 DSH 重启后**连续两个回合收尾都没有这个边沿**（终态一条都没报出去，daemon 里的条目挂死），所以 `turn/end` 现在无条件排一个 `REST_GRACE_MS`（1.5s）宽限窗：窗内没有新回合（`turn/start` 会取消它）就按 `turn/end` 的 reason 收尾；idle 边沿到了则立刻收并取消定时器（快路径）。排队输入连续多回合（实测间隔 1ms）因此仍然只报一次；
  2. `hasActiveDescendants`（当前用于上报 `children_active`）原来用插件自己的 `running` 记账，而 DSH 会在「被附着/唤醒但没有回合」时也把状态翻到 running——那种子会话（例如早就跑完、被重新附着的子代理）会把**父会话的完成永久扣住**。现在活跃判据改成**日志派生**：只有子会话 `turnOpen === true`（回合开着）才算在干活。
  两条各有回归用例（`plugin_sim.mjs` case 14 / case 15）；
- **幽灵行**（2026-09-30 修，用户实测「没有会话在跑，面板却一直挂着一条『思考中』」）：
  旧实现把「任何会话事件」当「agent 还活着」，而 DSH 会在**回合外**追加会话级事件
  （`session/title`、`session/end-seed`、`compaction/*`、`command/*`、`model/selection`…）。
  这类保活心跳到达 daemon 时，若该会话的条目早已被终态收掉，`tool_finished` 的「无条目」
  分支会**凭空建档**（只挡了 10 秒内的乱序回声）——这条行没有任何终态能收掉，挂满 10 分钟
  由判死巡检清场（**红光 + 失败音**）。两处一起修：
  1. 插件侧：心跳只在**回合开着**时发（三层门见上），回合外的会话级事件一律不上报；
  2. daemon 侧：保活心跳带 `keepalive: true`（`NormalizedEvent::keepalive`），
     `ToolFinished` 对该标志**只续命、绝不建档**（`state.rs` 的同名分支 + 单测
     `keepalive_heartbeat_never_creates_a_session`）。hook 型 agent 不发这个标志（Claude 系
     只订阅 PostToolUse，靠它建档），行为不变；
- **等待解除与保活分离**（2026-10-12）：同一回合内回答提问后可能只有 `tool/result`，没有新 `turn/start`。真实 `tool/result` 立即上报 `tool_finished`（不带 `keepalive`，按 false 处理），使 daemon 恢复思考；周期心跳和普通事件保活一律 `keepalive: true`，保留等待相位，避免用户尚未操作时等待色被计时器清掉。回归：`plugin_sim.mjs` case 18/20b/22，以及 daemon 的 `keepalive_preserves_waiting_until_real_tool_result`。
- **官方投影必须经 `ctx.get("sessionProjections")` 读取**：未声明 `inject` 时直接访问 `ctx.sessionProjections` 会被 Cordis 拒绝，异常还会中断会话事件处理。服务缺失返回 `null` 并走日志兜底；心跳闸门只认回合是否开着，不以服务可用性为前提。回归：case 18/19（属性访问抛异常、服务缺失两种情形）。
- `agent/turn-stopping` 是 serial 事件且 DSH 会 `await` 监听器返回的 Promise（现在它只记回合号，
  不再等终态投递），但 POST 仍必须带超时（插件用 `AbortSignal.timeout(2000)`）：端口被
  「只接受连接不响应」的进程占用时，否则会把 DSH 的事件分发拖住；
- **终态投递必须看响应状态码且要重投**（2026-09-23 修，用户实测「回合早已结束、流光仍是思考蓝、面板卡在『执行工具』」）：daemon 的 `/event` 在事件通道打满时用 `try_send` 回 **503**（见 `bark-server::handle_event`）——请求「成功」但事件已丢。旧插件对响应不闻不问、并且在投递**之前**就把会话标成「本回合已报过终态」，于是一次瞬时失败就让这条终态永久消失，随后的 `status idle` 兜底也被那句「已终态」挡住，daemon 的「运行中」条目只能等 10 分钟判死巡检收场（几十次里中一次，与工具调用量成正比）。现在的做法：`deliver()` 只认 2xx；终态首投失败进重投队列（1s→2s→4s→8s→16s，共 5 次，**重投复用同一个事件 id**——首投「daemon 已收下但响应丢了」时靠 daemon 的 id 去重兜住，绝不产生第二条通知）；`markSettled` 只在**确认送达**的路径上调用，并按**回合号**记账；新回合开始时取消上一回合还挂着的重投（迟到的终态会把刚开始的新回合从状态表里误删），但**不**顺手置「已终态」——那会把静止兜底这条补救路径重新堵死。心跳（`activity`）不进这个队列：丢了下一跳会补，只补一次；
- **`agent/disposed` 之后保活心跳必须能自愈**：DSH 可能在回合未结束时释放并重新附着 agent，此时不会再发 `turn/start`。`busyOf()` 确认回合开着后通过 `keepAliveIfOpen` 补排心跳，`agent/status: running` 也走此路径；回合关着时不补排。保活在这里承担存活与日志收尾对账，不能承担等待解除。同一会话的 `agent.id` / `session.id` 家族键共享 `heartbeatPending` 和 `armHeartbeat`，防止双链和清理遗漏。回归：case 20/21。
- **排障用可选诊断日志**（2026-10-10 新增，默认关闭、零成本）：DSH 处于 Developer Preview，上报路径出问题时**进程外看不见**（哪个事件到了、哪一步 return 了、心跳排没排上、POST 发没发出去）。打开方式二选一（都在 DSH **启动时**生效）：环境变量 `BARK_DSH_TRACE=1`，或放一个标记文件 `$DSH_HOME/agent-bark/trace.on`。日志写到 `$DSH_HOME/agent-bark/trace.log`（JSONL，超 2 MB 自动截断），关键行：
  - `apply {"proj":…}` = 插件挂上了、投影服务读得到（`proj:false` 说明属性读法/服务缺失，走了日志兜底）；
  - `event {...}` / `event.liveness {... "busy":…, "heartbeat":…}` / `event.toolcall {...}` / `status.running {...}` = 事件到了、忙判定与心跳是否在位（等待未解除时先核对是否收到 `tool/result` 及其 `busy`；`busy:true` 却 `heartbeat:false` 表示保活链断了，与等待解除是两条不同路径）；
  - `heartbeat.start` / `heartbeat.tick {... "logOpen":…, "projOpen":…, "open":…}` / `heartbeat.stop` / `heartbeat.cancel` = 心跳排上、对账结果、何时被停（`logOpen`/`projOpen` 谁有值就说明走的哪条判定链）；
  - `post {... "session_id":…, "keepalive":…, "status":…}` = **实际发出去的事件体 + HTTP 状态**（怀疑「同一会话两条行」时看这里：两条行的 key 差在哪一目了然）；
  - `post.activity` / `post.liveness` / `rest` / `settle` / `disposed` / `event.error` = 上报摘要与收尾决策，以及被 `catch` 吞掉的抛点（契约漂移就在这条里）。
  用完**删掉 `trace.on`**（或清掉环境变量）并重启 dsh 即恢复零开销；
- **真实工具收尾不吃节流**：所有 `tool/result` 都以 `force: true` 立即发出；`LIVENESS_MIN_MS = 5000` 只限制 `assistant/message`、`step/*` 等纯保活。每次工具收尾增加一次本地 POST，daemon 的 `ToolFinished` 不入历史、不入事件流、不响音效、不触发通知。无需 `questioned` 记账，也不能从「曾经提问 + 后来有任意事件」推断用户已作答。回归：case 20b 检查真实工具结果即时发送、普通保活仍节流；case 22 检查等待期间的周期心跳不冒充工具完成。
- **升级要重启运行中的 dsh**：daemon 启动时会刷新磁盘插件，内容或接入配置变化时在 Agents 页以「接入更新提醒」信息框显示重启提示。旧插件可能仍驻留内存，并把答完提问后的事件标成纯保活；新 daemon 会保留等待相位，直到收到真正的工具活动或回合终态。重启 dsh 后才能保证两端使用同一契约。文件内容未变时不重复提示；此提示只确认磁盘更新，不代表已经检测到宿主重载。用户重启 dsh 后可点「知道了」关闭；重新扫描和切页不会重新显示已确认的提示，真实接入故障仍单独显示为告警。
- ⚠️ **实测契约漂移：`sessionProjections` 未必读得到**（2026-10-10 trace 首行 `apply {"proj":false}`）。这个 DSH 版本里 `ctx.get("sessionProjections")` 返回空，插件一直在走**日志兜底**（`turnOpen` 推理 + `logScan`），而 trace 的 `heartbeat.tick {"logOpen":true,"projOpen":true}` 说明兜底判得正确。结论：**不要把「投影可用」当成前提**——它只是首选信号，日志推理才是真正的保底（`projectionsOf()` 返回 `null` 时功能不得降级，见用例 19）；
- 上面这条有两条回归测试锁着：`dsh.rs` 的结构断言（生成物必须出现 2xx 判定 / 重投 / `markSettled` 只在送达路径），以及 `crates/bark-adapters/tests/plugin_sim.mjs`（Node 直接跑生成物，用假 `fetch` 把 daemon 换成「503 / 连接被拒 / 正常」三种行为：用例 1/3/5 覆盖首投失败重投、静止兜底补报、新回合作废迟到终态，用例 4 覆盖心跳不重试，用例 6 覆盖子代理扣完成，用例 7/8 覆盖等待类与保活，用例 9-13 覆盖空会话 / 回合外事件不上报 / 周期保活 / turn-stopping 不是终态 / 会话关闭收尾，用例 18/19 覆盖「答完提问后等待相位必须解除」与「服务读不到时不得崩」，用例 20/20b 覆盖「agent 释放后同回合重新附着时心跳自愈」与「答完提问的收尾不吃节流」，用例 21 覆盖「双键分裂时心跳只排一条、可整体停掉」，用例 22 覆盖「等待期间纯保活不解除等待、真实工具结果立即恢复」；本机没有 node 时该测试自动跳过）；
- 插件型 adapter 只送 cwd，daemon 侧 `handle_event` 会按 hook 链路的同一规则补出 `project`，两条链路的通知正文（项目名 + 摘要）保持一致；
- 排障链路：`dsh web --dump-config` 证明条目在列；DSH 侧有没有真的发出去，看 Windows 通知历史 `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db` 的 `Notification` 表（按 AUMID `com.agentbark.app` 过滤就是 agent-bark 弹过的 toast）；
- 桥接包需在 profile 里自行安装：`dsh plugin add @deepseek-ai/dsh-hooks-claude-code`；
- `$DSH_HOME` 迁移（或程序被移动）会让 insert 条目的 `name` 指向旧路径，UI 显示 hook 失效——重新勾选即可就地修复。

---

**DSH 处于 Developer Preview：升级后核对以下契约点**

改版可能让下面任何一条失效。每条都写明「失效症状」，出问题时先看对应那条，**不要**先怀疑通知链路：

| 契约点 | 失效症状 | 插件侧位置 |
| --- | --- | --- |
| **读服务必须走 `ctx.get("sessionProjections")`**（属性访问 `ctx.sessionProjections` 在**未声明 `inject` 的插件**上直接抛 `cannot get property … without inject`，Cordis 4.x） | 「等待输入/等待确认」**答完不解除**（一直橙到终态才变完成）；派生/长工具的活动时间无法刷新 | `projectionsOf`（唯一读点）/ `startHeartbeat` 的闸门 |
| **`agent/disposed` 会在回合还开着时到达**（agent 生命周期被释放，例如 owner fiber 卸载后重新附着同一会话）；它**不保证**随后有 `turn/start` | 重新附着后保活链消失，长回合可能被 daemon 错误判为失联；等待解除另由真实工具活动负责 | `keepAliveIfOpen`（`busyOf` 的返回值上补排）/ `agent/status: running` 分支的 `busyOf(session, keys)` |
| `sessionProjections.stateOf(session, "turnBoundary").openTurnStartSeq` | 回合收尾不再发生（面板永远「思考中」），且无法确认后续回合边界 | `boundaryOf` / `turnOpenOf` |
| `agent/status` 的边沿语义（`idle` = 没有驱动器还在排队或运行） | 完成通知不来、或提前来；**边沿还可能根本不出现**（2026-09-30 实测：DSH 重启后连续两个回合收尾都没有 idle）——所以收尾**不能只挂在它上面**，插件用 `turn/end` + `REST_GRACE_MS` 宽限窗兜底 | `agent/status` 监听 + `scheduleRest` |
| `tool/result` 为真实工具收尾，纯保活不改相位 | `tool/result` 缺失时答完仍等待；把定时器当真实活动则会在未回答时误解除等待 | `session/event` 的 `resumed` / `postLiveness` / daemon 的 `ToolFinished` 分支 |
| `session/event` 的 `turn/start` / `turn/end`（后者带 `data.turn` 与 `data.reason.kind`） | 完全不建档（面板空白）、或按回合去重失效（重复通知） | `session/event` 监听 |
| `ctx.on(..., { global: true })` 的 scope 分发行径 | 偶发丢 `turn/end`，状态飘 | 5 处 `{ global: true }` |
| 两个 waterfall（`approval/request` / `user-questions/request`）必须把 `next()` 交还 | 审批/提问请求被吞 | 两个 waterfall 监听 |
| `agent/turn-stopping` 是「本可收尾、可被 steer 打开」的闸门 | 若 DSH 改成「触发即终态」，可以改回把它当收尾点（现在只记回合号） | `agent/turn-stopping` 监听 |

核对手段：`dsh --profile <名> --dump-config` 确认条目在列；**DSH 自带技能 `cordis-plugin-development`（`SKILL.md` + `references/practices.md`，Desktop 里打包在 `app.asar`）是官方插件规范**，升级后先读它；事件/服务的精确契约可用 `cordis_inspect_query`（该 profile 装了 `dsh-tool-cordis` 时才有）。
社区插件（dsh-plugin-notify / dsh-notify / dsh-session-notification 等）只在选型时调研过一次，**结论不入库**——预览版迭代快，需要时重新调研比留旧结论可靠。

---

## 9. WorkBuddy（监控型 · 非官方）

| 项 | 值 |
| --- | --- |
| id | `workbuddy` |
| 数据源 | `~/.workbuddy/workbuddy.db`（SQLite，`sessions` 表）；`projects/*/<session>.jsonl` 补充取消原因 |
| 轮询间隔 | 5 秒；运行态（`working` / `planning`）每 12 轮（60 秒）重发一次 activity 心跳 |
| 安装标记 | 上述 db 文件存在 |

**坑**：
- 非官方方案：**应用升级可能失效**（已在 2.137.1 实测校准状态机），UI 上标「监控型」；
- 读库采用「先复制 db 与 `-wal` 到临时目录再打开」，避免与宿主写锁冲突；两次复制无法保证同一时点，极端情况下会读到撕裂快照（单轮失败可接受，下轮自愈）；
- 监控型拿不到每回合的 `UserPromptSubmit`/`PreToolUse`，因此首次运行信号负责建档点亮，周期性心跳（activity、keepalive）只刷新已有会话的活动时间，不建档或改变相位。相同数据库状态无法证明宿主仍在线；没有明确终态时保留最后状态，可本地移除。
- 状态跃迁映射：`working/planning` → `pending` = 等输入；→ `completed` 默认完成；→ `terminated`/`error` 默认失败；运行中被 `archived` = `run_aborted`。在完成/失败跃迁前，用回合记录中明确的取消原因覆盖为 `run_aborted`，再交给统一状态机。
- **2026-10-14 取消误报完成修复**：本机 WorkBuddy 手动停止时 SDK 写 `TURN_COMPLETED / stopReason=cancelled`，会话库却仍为 `completed`。对应 JSONL 写 `type=message, role=assistant, status=incomplete, providerData.skipRun=true, providerData.error.message="Interrupted by user"`。仅检查最后一条有效回合记录（跳过 session-meta/file-history-snapshot），且记录时间必须在会话 `updated_at` 前 5 秒内，避免旧取消、工具失败、正文提及取消、继续对话之后的历史记录被误用。每次终态跃迁最多读取 256 KiB 尾部；记录缺失/格式不匹配时保留原数据库映射，不能保证识别取消。

---

## 10. TRAE 会话库（Token 用量 · 非官方）

> 2026-11 起 TraeCode 与 TraeWork 合并为同一个应用（Trae CN 1.107.x，`resources/app/modules/ai-agent` 内置），
> 表现为一个 agent：id 仍是 `trae-code`（兼容已安装 hooks），界面展示为 **TRAE**。
> 事件走 hooks（见 §2），**TraeWork 的监控型 adapter 已下线**；会话库现在只用于 Token 用量采集。

| 项 | 值 |
| --- | --- |
| id | `trae-code`（展示名 TRAE） |
| 事件来源 | hooks：`~/.trae-cn/hooks.json` / `~/.trae/hooks.json`（两种模式都会触发） |
| 用量数据源 | `%APPDATA%\Trae CN\ModularData\ai-agent\database.db`（**SQLCipher 4 加密**） |
| 采集节奏 | 30 秒；主库 + `-wal` 指纹（大小+修改时间）没变则跳过解密 |
| 需要你做 | Hooks 设置里启用全局配置，运行方式改「本地自动运行」（见 §2） |

**Token 口径**（`app/src-tauri/src/usage_trae.rs`）：读 `server_history_info` 里 `source='llm_default'` 的行——
每次模型调用一行，`token_usage` 是服务端回传的总 token（prompt + completion，含 reasoning），
**内置模型（积分）与外接模型都有**。`extra_info` 的 `exact_prompt_tokens_v1` / `exact_output_tokens_v1` /
`exact_total_tokens_v1` 是 provider 原始用量（内置模型另有 `exact_reasoning_tokens_v1`），
缺这些字段的早期记录退回 `token_usage - item_token_usage`。归一化后 `output` 只记可见输出
（已扣 reasoning），与 Gemini 等源同口径；本地不落缓存字段，`cache_read/write` 恒 0（算不出缓存命中率）。

**会话库与解密**（`crates/bark-adapters/src/trae_db.rs`）：SQLCipher 4（AES-256-CBC + HMAC-SHA512，
page=4096，reserve=80 即 16B IV + 64B HMAC），**密钥固定**——`mics_sj10gy` 加密数据经
`rust`/`cpp`/`electron` 三表 XOR 得密码，再 PBKDF2-HMAC-SHA256 十万次派生出密钥。页面级解密成
明文 SQLite（含 `-wal` 帧叠加）后只读查询。社区资料：[Oh-My-Trae/trae-db-decrypt](https://github.com/Oh-My-Trae/trae-db-decrypt)、
[DirWang 的逆向分析](https://www.cnblogs.com/DirWang/p/21513074)（其「SOLO CN 密钥随机」的结论已过时）。

**已下线监控的历史结论（保留备查）**：合并前的 TraeWork 走 `chat_turn.turn_status` 推断回合状态
（`canceled` = 用户主动停止，信号很干净）；`history_v2` 回合内持续追加可做心跳。这条路线已随
TraeWork 一并移除——合并后的两种模式都有 hooks，`SessionStart` / `UserPromptSubmit` / `Stop` /
`Notification` 全覆盖，不需要再靠轮询推断。

**坑**：

- **非官方机制，TRAE 升级可能失效**（换密钥常量 / 改 schema）：采集失败只在错误变化时记一次日志、下轮自愈；核对工具 `tools/traework-probe.mjs`（`verify` / `strings` / `decrypt` / `dump` / `sql`，用法见文件头注释）；
- **`-wal` 必须一起看**：宿主是 WAL 模式，新提交先落 `database.db-wal`、checkpoint 后才进主库（实测常驻 4-5MB / 上千帧）。解密要叠加 WAL 帧，指纹也要盯 `-wal`，否则新会话整场不可见（2026-09-24 事故教训）；
- 解密产物是整库明文（AI 对话内容）：写临时文件、查完立即删除，内存副本清零。


---

## 11. Gemini CLI

> **2026-09 广度扩展**：以下 9 节（§11–§19）均基于**官方 hooks 文档 + AgentPet / lazyagent / tokscale 等开源实现交叉验证**接入，标注「未实测」的映射没有实机验证过；配置路径由启动自愈检查；未知事件不推断终态，实机探针（§23）核对后请回填实测结论。

| 项 | 值 |
| --- | --- |
| id | `gemini-cli` |
| 配置文件 | `~/.gemini/settings.json`（Windows `%USERPROFILE%\.gemini\settings.json`） |
| 安装标记 | `~/.gemini/settings.json` 或 `~/.gemini/tmp` 存在。**不能**用 `~/.gemini` 目录本身：同家的 Antigravity 也会创建它（其配置在 `~/.gemini/config/`） |
| 注册事件 | `BeforeAgent`/`BeforeTool`→activity、`AfterTool`→**tool_finished**（等待解除信号）、`Notification`→input_required、`AfterAgent`→run_completed、`SessionEnd`→run_aborted |
| 需要你做 | 无信任环节（官方仅对**项目级** hooks 做指纹告警）；hooks 在会话启动时加载，注册后新开会话 |

官方 11 个事件表的子集（**未实测**）；payload 为 snake_case（`session_id`/`cwd`/`hook_event_name`）。没有独立的权限等待事件，`Notification` 靠 `notification_type` 含 permission 字样升级为「需要确认」（与 Qoder 同机制）。

---

## 12. Qwen Code

| 项 | 值 |
| --- | --- |
| id | `qwen-code` |
| 配置文件 | `~/.qwen/settings.json` |
| 安装标记 | `~/.qwen/settings.json` 或 `~/.qwen/projects` 存在 |
| 注册事件 | `UserPromptSubmit`/`PreToolUse`→activity、`PostToolUse`→tool_finished、`PostToolUseFailure`→tool_failed、`Notification`→input_required、`PermissionRequest`→permission_required、`Stop`→run_completed、`StopFailure`→run_failed、`SessionEnd`→run_aborted |
| 需要你做 | 无信任环节（项目级配置需目录受信，用户级不受影响） |

Qwen Code 是 Gemini CLI 的 fork，但事件名已全面转向 **Claude 风格**（官方 22 个事件），映射与 Claude Code 同口径（**未实测**）。payload 为 snake_case 且带 `permission_mode`。`PermissionRequest` 是否真的触发未实测——有 `Notification` 兜底，即使不触发也能收到等待信号。

---

## 13. Factory Droid

| 项 | 值 |
| --- | --- |
| id | `droid` |
| 配置文件 | `~/.factory/hooks.json` |
| 安装标记 | `~/.factory` 目录存在 |
| 注册事件 | `UserPromptSubmit`/`PreToolUse`→activity、`PostToolUse`→tool_finished、`Notification`→**input_required**（权限/审批请求或 60s 空闲）、`Stop`→run_completed、`SessionEnd`→run_aborted |
| 需要你做 | Droid 启动时快照 hooks，外部修改需在会话内 `/hooks` 面板**审核确认** |

官方 9 个事件，Claude 同构嵌套 + snake_case payload（AgentPet 实现与官方一致，**未实测**）。官方事件表里没有 `StopFailure`，无明确失败信号时不会推断回合失败。

---

## 14. Grok CLI（Grok Build）

| 项 | 值 |
| --- | --- |
| id | `grok` |
| 配置文件 | `~/.grok/hooks/agent-bark.json`（**专用文件**：该目录下每个 `*.json` 都是一份 hooks，独占文件名即不碰用户条目；目录不存在时 agent-bark 会补建最后一层） |
| 安装标记 | `~/.grok` 目录存在 |
| 注册事件 | `UserPromptSubmit`/`PreToolUse`→activity、`PostToolUse`→tool_finished、`PostToolUseFailure`→tool_failed、`Notification`→input_required、`Stop`→run_completed、`StopFailure`→run_failed、`StopCancelled`→**run_aborted**、`SessionEnd`→run_aborted |
| 需要你做 | 无信任环节（官方仅**项目级** hooks 需要 `/hooks-trust`，用户级 `~/.grok/hooks` 直接加载） |

官方 15 个事件的子集（**未实测**）。payload 是 **camelCase 键**（`sessionId`/`toolName`/`workspaceRoot`），且 `hookEventName` 携带 snake_case 值——事件名走 `--event` 参数不受影响，字段靠归一化层的别名兜底。`StopCancelled` 是显式的用户取消信号，中断回合**立即释放**，无需其他信号补充。

---

## 15. Cursor

| 项 | 值 |
| --- | --- |
| id | `cursor` |
| 配置文件 | `~/.cursor/hooks.json`（**扁平结构** + 顶层 `version: 1`，文件不存在时 agent-bark 自动创建） |
| 安装标记 | `~/.cursor` 目录存在 |
| 注册事件 | `beforeSubmitPrompt`/`preToolUse`→activity、`postToolUse`→**tool_finished**；`stop.status` 与 `sessionEnd.reason` 区分完成/终止/失败 |
| 需要你做 | 无信任环节 |

官方 18 个 agent 事件的子集（**未实测**）；payload 用 `conversation_id` + `workspace_roots`（数组）。**没有等待类钩子**（官方无 Notification 类事件）——Cursor 只有运行/完成两态，权限等待无法单独识别，保留最后已知状态。本节覆盖 IDE 端；Cursor CLI（`cursor-agent`）对 hooks 的支持官方未文档化，不承诺。

---

## 16. Copilot CLI

| 项 | 值 |
| --- | --- |
| id | `copilot-cli` |
| 配置文件 | `~/.copilot/hooks/agent-bark.json`（**专用文件**：官方按 `~/.copilot/hooks/*.json` 逐文件加载，独占文件名即不碰用户条目） |
| 安装标记 | `~/.copilot` 目录存在 |
| 注册事件 | `userPromptSubmitted`→activity、`postToolUse`→tool_finished、`postToolUseFailure`→tool_failed、`notification`→input_required、`permissionRequest`→permission_required、`agentStop`→run_completed、`sessionEnd.reason` 区分完成/终止/失败 |
| 需要你做 | 无信任环节 |

⚠️ 事件名按**官方 CLI 文档的 camelCase 主事件集**（`agentStop` 而非 `Stop`、`userPromptSubmitted` 而非 `UserPromptSubmit`）——AgentPet 写的 PascalCase 集是 VS Code 兼容层。**未实测**；若实机只认 PascalCase 回调，把映射表切过去即可（代码注释有记录）。**故意不注册 `preToolUse`**：Copilot 的 command hook 是 fail-closed（hook 出错会阻塞用户工具），少一个高风险挂载点（本子命令恒退出 0，这是纵深防御）。

---

## 17. 已移除的接入

Windsurf 已按用户要求移除检测、接入入口和适配器；旧 agent id 不再识别。

---

## 18. Antigravity

| 项 | 值 |
| --- | --- |
| id | `antigravity` |
| 配置文件 | `~/.gemini/config/hooks.json`（**命名组**结构：顶层每个键是一个组，agent-bark 独占 `agent-bark` 组，用户自己的组与 Gemini CLI 的配置互不影响） |
| 安装标记 | `~/.gemini/config` 目录存在 |
| 注册事件 | `PreInvocation`→activity（带 `lastUserInput`）、`PreToolUse`→activity（`ask_question`/`ask_user_question`/带 `BlockedOnUser` 的 `notify_user`→**input_required**，`ask_permission`→**permission_required**）、`PostToolUse`→tool_finished（带非空 `error`→tool_failed，均解除等待）、`Stop`→按 `terminationReason` / `error` 细分 run_completed / **run_aborted** / **run_failed** |
| 需要你做 | 在 Antigravity **设置中开启 Hooks** |

官方 6 个事件里取 4 个（`PostInvocation` 与 `Stop` 重合，不重复注册；**2026-11-27 本机实测 Antigravity 2.35.2 / macOS**）。两个形态细节：`PreToolUse`/`PostToolUse` 是 matcher 事件，需要 `{"matcher": "*", "hooks": [...]}` 包装；`PreInvocation`/`Stop` 是裸 handler 列表。payload 为 camelCase（`conversationId`/`workspacePaths`/`toolCall{name,args}`/`lastUserInput`/`terminationReason`/`error`），事件名由 hook 命令的 `--event` 参数提供。

**2026-11-27 本机实测要点**：
- **选项/提问等待**：Antigravity 没有独立的 `Notification` / `PermissionRequest` hook，向用户弹出选项走 `PreToolUse` 的 `ask_question`（实测 `toolCall.name="ask_question"`，参数 `questions` 兼容数组与 JSON 字符串），提交答案后由 `PostToolUse` 解除等待；`ask_permission` 归为 `permission_required`、`notify_user`（仅 `BlockedOnUser=true`）归为 `input_required`。同一回合内若有其它并行工具先结束，`antigravity_watch` 会保留等待相位，直到对应等待工具的 `PostToolUse`、下一次 `PreInvocation` 或终态到达；
- **手动中止不触发 `Stop` hook**：思考中点击停止时，宿主在 `language_server.log`（macOS `~/Library/Logs/Antigravity/language_server.log`，亦兼容 Windows/Linux 及 `~/.gemini/antigravity*/log/*.log`）立即写下 `CancelCascadeInvocation requested: cascade_id="<id>"` 与 `Cancel requested for cascade <id>`，但**不会调起 `Stop` hook**。daemon 侧 `antigravity_watch` 独立线程每秒增量尾读日志并合成 `run_aborted`（经 `evidence` 注册表按 `last_activity` 校验，旧中止不会误清下一回合）；若某入口触发了带 `terminationReason="USER_CANCELED"` 的 `Stop` hook，适配器同样按 `run_aborted` 归一。
- **Token 用量采集**：增量尾读 `~/.gemini/{antigravity,antigravity-cli,antigravity-ide}/brain/<conversation_id>/.system_generated/logs/transcript.jsonl`（忽略同目录的 `transcript_full.jsonl` 防止双计），采集 `status=DONE` 的 `PLANNER_RESPONSE` 与 `CHECKPOINT`（上下文压缩调用）。本机连续步实证 `input_tokens` 不含 `cache_read_tokens`，直接记为 `input_new`，以 `<session_id>:<step_index>` 幂等去重；
- **能力边界**：通用工具（如 `run_command`）自身的权限审批弹窗发生在 `PreToolUse` 之后、宿主不提供审批前通知 hook，这类弹窗无法由 hook 单独区分；日志缺失或格式变化时保留最后已知状态，可本地移除。

---

## 19. Kimi Code

| 项 | 值 |
| --- | --- |
| id | `kimi-code` |
| 配置文件 | `~/.kimi-code/config.toml` 的 `[[hooks]]` 数组——**唯一的 TOML 宿主**，做格式保留编辑（toml_edit 语义：用户凭据、注释、键序、空行一律不动） |
| 安装标记 | `~/.kimi-code` 目录存在；只装**桌面客户端**时补认 `%APPDATA%\kimi-code-app` |
| 注册事件 | `UserPromptSubmit`/`PreToolUse`→activity、`PostToolUse`→tool_finished、`PostToolUseFailure`→tool_failed、`PermissionRequest`→permission_required、`Notification`→input_required、`Stop`→run_completed、`StopFailure`→run_failed、`Interrupt`→**run_aborted**、`SessionEnd`→run_aborted |
| 需要你做 | 无信任环节（hooks 是 fail-open：超时/异常一律放行） |

官方 20 个事件的子集（**未实测**）。`Interrupt` 是显式的用户中断信号，中断回合**立即释放**。旧版 `kimi-cli`（`~/.kimi`）官方已归档不接，只认继任者 kimi-code。

**覆盖三个前端**：Kimi Code 的 CLI、桌面客户端（2026-09-17 发布）与 VS Code 插件共用 `~/.kimi-code/` 配置与会话数据（官方文档明示），hooks 对桌面端同样生效（官方文档 + 仓库 issue + Beacon 遥测实现三源印证）——接入这一条即覆盖三个形态。

---

## 20. Kimi Work（监控型 · 非官方）

Kimi 电脑客户端的「Work」模式（2026-06 上线 Beta，Windows/macOS）：Goal 模式任务、定时任务、Agent Swarm。**2026-09 在本机实测逆向**了它的数据布局。

| 项 | 值 |
| --- | --- |
| id | `kimi-work` |
| 数据根 | `%APPDATA%\kimi-desktop\daimon-share\daimon\runtime\kimi-code\home\`（内嵌 daimon 守护进程的 KIMI_CODE_HOME；优先跟随 `%APPDATA%\kimi-desktop\daimon-share\daimon\config.json` 里 `agents.defaults.agentFile` 的指针，Work 数据迁移存储盘后仍能找对位置） |
| 会话布局 | 与 Kimi Code CLI **完全同构**（逐文件核对）：`session_index.jsonl`（sessionId/sessionDir/workDir）+ `sessions/<工作区>/<会话id>/state.json`（标题）+ `agents/main/wire.jsonl`（协议 1.3 事件流） |
| 事件映射 | `turn.prompt`→activity、`tool.call`→activity（带工具名）、`tool.result`→tool_finished、`step.end(finishReason=end_turn)`→run_completed、`turn.cancel`→**run_aborted**；其余记录忽略 |
| 需要你做 | 无（不写盘、不需要 Kimi Work 任何设置）；Kimi Work 运行中即自动监控 |

实测要点（协议 1.3，样本 4 回合 = 3 次 `end_turn` + 1 次 `turn.cancel` 全闭环）：
- **没有 `turn.end` 记录**——模型给出最终回答就是最后一步 `step.end` 的 `finishReason=end_turn`；
- `turn.cancel` 是显式用户中止，立即释放；
- 通知正文用 `state.json` 的会话标题（wire 里只有流式分片，不拼装正文）；
- 首次发现会话，仅当文件修改时间和尾部最新 `time` 时间戳都在最近 2 分钟内，才从未收尾记录恢复运行态；历史日志或缺少可识别时间戳的日志只记录读取位置，不重放活动。之后新增的真实任务记录仍正常处理。
- 短时静默每 60s 发一次运行态心跳，但心跳不算日志增长。连续 5 分钟没有真实日志增长时停止合成心跳，保留会话与光效；后续真实日志增长恢复心跳。只有明确终态释放会话，长任务不受总时长限制。
- 真实 `end_turn` / `turn.cancel` 才收尾：真实终态之后的迟到分片和工具结果不能重新点亮，只有下一条 `turn.prompt` 才能开启新回合。启动读取只消费完整行，并以本轮观测的文件长度为界；未写完的行或中文字符等补齐后再处理，避免漏读或重复消费。豆包工作的 JSONL 读取也遵循此规则。

**为什么不做 Hook 型**：内核读的 `runtime/kimi-code/config.toml` 是**应用托管生成**的（内含 Daimon 权限规则、设备元数据，随应用启动重写），写入的 `[[hooks]]` 活不过一次 Kimi Work 重启；Watch 型零写盘，不受影响。

**已知边界**：只看主 agent（`agents/main/wire.jsonl`），Agent Swarm 子智能体不出事件；协议 1.3 只有审批**解决**记录没有**请求**记录，「等待确认」相位推不出来（表现为执行工具直到审批完成）。纯日志监控无法区分真实静默任务与已经退出的宿主，因此静默只停发合成心跳、保留显示；确认宿主已退出时可本地移除。数据布局按 2026-07 版本（daimon-bundle 0.5.36 / X-Msh-Version 0.22.3）校准，应用大版本升级可能导致监控失效。

---

## 21. 豆包工作（监控型 · 非官方）

字节跳动的 AI 工作桌面客户端 DoubaoWork（Chromium 壳 + 本地 agent 运行时 agent_infra，本地工具在其沙箱里执行）。**2026-10-10 在本机实测逆向**了它的数据布局（2.32.3）。

| 项 | 值 |
| --- | --- |
| id | `doubao-work` |
| 数据根 ① | `%LOCALAPPDATA%\DoubaoWork\User Data\<profile>\.doubaowork\agent_mode\workspace\.sessions\`（枚举全部 profile；`.doubaowork` 首次使用 Agent 模式后才出现） |
| 数据根 ② | 同 profile 的 `IndexedDB\chrome_doubaowork-chat_0.indexeddb.leveldb`（渲染进程会话状态；只读解析 `.log` WAL 与 `.ldb` SST，按 sequence 合并，缓存未变化文件） |
| 数据根 ③ | `%LOCALAPPDATA%\DoubaoWork\User Data\sdk_storage\log\saman_*.log`（增量只读；启用时从 EOF 开始，支持日志轮转） |
| 会话布局 | `.sessions/<会话id>/agents/<agentid>/system/trajectory.jsonl`（OpenAI 风格对话流，逐回合 append-only，**只记录循环内部消息：用户输入、工具调用、工具结果**）+ `assignment.md`（逐回合追加的需求流水，头部有 `- Role: main`）+ `board.md` |
| 事件映射 | trajectory `role=user`→activity（content 为任务文案）、`tool_calls`→activity（带工具名）、`interaction.ask`→**input_required**（带问题文案）、`role=tool`→tool_finished（**也是提问被回答的解除信号**）；**SDK 日志确认用户取消且会话/消息 ID 匹配→run_aborted；IndexedDB `extra.running_messages` 条目清除等待 6s 补齐取消日志后→run_completed**；无 `tool_calls` 的 assistant 行→run_completed（兜底，终态回声去重）；其余忽略 |
| 需要你做 | 无（不写盘、不需要豆包工作任何设置）；Agent 模式跑过一次即自动监控 |

实测要点（样本：一个完整会话 3 小时 / 24 条循环消息 / 1 次 `interaction.ask` 提问-回答闭环 / 多消息连发排队；IndexedDB 语义用分代 compaction 快照 + 当前日志逐点核对）：
- 2026-10-14 本机取消样本：`sdk.message.break.request` 的 `break_reason_name=click_break_button`、`result=success` 明确证明用户停止。与数据库运行消息 ID 关联后按「已终止」收场，清除提问等待、完成延迟和心跳；重复日志和旧消息不能关闭下一轮，消息 ID 变化也能识别轮询间错过空闲的新回合。正常完成最多增加约 6–9s 延迟；监控启动不重放历史停止。
- **最终回复不落盘**——trajectory 里没有任何「无 `tool_calls` 的 assistant 行」，十几次回复都只在聊天 UI 里。回合完成信号唯一来自 IndexedDB：会话记录 `extra.running_messages` 随**回合开始**写入条目（`{消息id: {started_at_ms}}`）、随**回合真正结束**清除（`{}`）；
- 2026-10-13 本机复核：任务开始先写数据库，trajectory 的 user 消息可能在任务完成时才落盘。监控按数据库运行信号点亮主 agent（已有 assignment 即可，不要求轨迹已创建），按数据库空闲信号收场；晚到的轨迹不能重新点亮。
- 数据库读取先重组 LevelDB WAL 分段、校验 CRC32C，解开 SST 块及 Chromium 值包装里的 Snappy，再解码 V8 单字节/UTF-16 字符串，最后解析 `extra` JSON。原来的原始字节搜索会漏掉压缩和双字节记录；只读当前 `.log` 也会漏掉 compaction 后进入 `.ldb` 的状态。新旧记录按 sequence 合并，文件编号不代表业务状态新旧。
- `interaction.ask` 是运行时**提问工具**：提问后回合挂起等用户回答（IndexedDB 条目保留），答完以 `role=tool` 结果恢复循环；
- 工具失败（如 `image_gen` 报错）只留 `role=tool` 的错误文本，回合继续跑——**不是 run_failed**；
- 运行中可以连发多条消息排队，trajectory 里表现为连续多条 `role=user`，每条都刷新任务文案；
- 云端生图 / 长思考期间本地零事件，每 60s 刷新已知运行状态；缓存心跳不会新建会话或改变等待相位；
- **完成后不允许旧信号复活回合**：完成标记阻止缓存的 `running=true` 继续发心跳，迟到的工具记录也不能重新点亮。IndexedDB 已确认空闲时，后续 trajectory 的 user/工具记录只消费读取位置，不上报活动；新 user 文案暂存，待 IndexedDB 下一次 `false→true` 确认运行后再开启。无 IndexedDB 空闲结论时，新的 user 记录仍可开启下一轮。
- `interaction.ask` 清除条目的宽限期内，真实 tool 回答及其后续工具仍可继续当前回合；空 trajectory 也不等于已完成，IndexedDB 确认运行的云端任务仍正常保活。首次读到空闲状态时，若之前仅凭轨迹点亮，也会收场。
- 通知正文用最近一次任务文案，项目目录取自 IndexedDB 的 `agent_task_param.workspace`。

**为什么不做 Hook 型**：豆包工作没有 hooks / CLI 扩展点；Watch 型零写盘。

**已知边界**：只看主 agent（`assignment.md` 头部 `Role: main`），子智能体不出事件（它们的「完成」不是任务的完成，且没有后续事件能收档）；**失败原因仍不可见**；取消日志缺失/格式漂移，或未观测到对应运行消息 ID 时，条目清除仍回退为完成（可能把停止或失败误报为完成），数据源失效时保留最后已知状态；IndexedDB 不可读时降级为 trajectory 单源（完成信号缺失，轨迹停止增长 5 分钟后停止合成心跳，保留会话，后续真实增长恢复心跳）；完成/运行种子覆盖 LevelDB WAL 与 SST；无法从数据库读到种子的会话按 trajectory 文件停摆时长兜底——超过 15 分钟无文件活动按空闲建档（不点亮、不心跳，否则每次重启历史会话都会被重新点亮一遍），后续任何真实事件照常接管；数据布局按 2026-10 版本（2.32.3）校准，应用大版本升级可能失效——失效时保留最后已知状态，不推断终态。

---

## 22. 已下线

| id | 说明 |
| --- | --- |
| `qoder-work` | QoderWork（本地办公 Agent），官方已从产品线除名 |
| `qoder-cn-cli` | Qoder CN CLI，几乎无人使用；其配置路径 `~/.qoder-cn/settings.json` 已由 `qoder-cn` 接管 |

两者不再注册 adapter、设置页里看不到。残留不会出问题：
- `config.json` 的 `agents` 段存的是**字符串 id**，不是枚举，所以老配置能正常解析；
- 这两个软件配置文件里残留的 AgentBark hook 只会空转——`bark-cli` 遇到未知 agent 打印一行到 stderr 并 `exit 0`，不会阻塞 agent；
- 更彻底一点：注册任意 adapter 时会顺手清掉配置里指向这两个 id 的死条目（`RETIRED_AGENT_IDS`，见 `crates/bark-adapters/src/claude_style.rs`）。

---

## 23. 通用排查清单

先看 **Agents 接入**页的徽标，再对症处理：

| 徽标 / 现象 | 含义 | 处理 |
| --- | --- | --- |
| 未安装 | 安装标记目录不存在 | 装到别的路径 / 用了别的用户目录 / 只在另一个系统账户下装过 |
| 已安装（蓝） | 检测到软件，但开关没开 | 打开开关 |
| hook 已丢失 | 配置里开关是开的，但 agent 配置文件里找不到我们的 hook（**界面会把开关显示为关**） | 目标应用把配置重写/清空了（实测 Qoder CN 桌面应用启动时重写 `~/.qoder-cn/settings.json`）→ 点一下开关重新写入，再重启目标应用 |
| 监控未运行 | 监控型开关开着，但轮询没跑起来（**界面同样显示为关**） | 会话库不可用或启动失败，点开关重试；卡片会给出具体原因 |
| 已接入（绿） | 配置文件里能找到我们的条目 | 若仍无通知，看下面「完全不通知」 |
| 监控中 | 监控型已跑起来并在产出事件 | — |
| hook 失效（红） | 条目指向的可执行文件已不存在（程序被移动/重装） | 重新勾选即可**就地修复**，不用手工改 JSON |
| 配置损坏（红） | agent 的配置文件不是合法 JSON | 先修那份文件（我们拒绝写入，避免覆盖你的配置） |

**完全不通知**，按顺序查：
1. **agent-bark 在跑吗**：托盘图标在不在、进程里有没有 `AgentBark.exe`（关了窗口只是隐藏到托盘）；
2. **事件到了吗**：GUI「事件流」页看有没有新事件。有事件但没通知 → 是规则问题（免打扰时段、聚合窗口、子代理事件不通知、渠道开关、静音）；
3. **hook 被调起了吗**：设 `BARK_DEBUG=1` 后重启 agent，hook 会在 stderr 打印上报结果（含失败原因，不含 token 明文）；
4. **端口/token 改过吗**：设置页「服务信息」会提示「需重启生效」；
5. **应用侧要不要信任/重启**：见各 agent 的「需要你做」一列——TRAE / Codex / Droid 需要信任或审核、Qoder / Qoder CN 未生效时需重启、**ZCode 需要新建会话**；CodeBuddy 实测**不需要**（5.14.0 直接生效）；
6. **ZCode 专项**：① 它读的是**用户级** `~/.zcode/cli/config.json`，写在项目里的 `hooks` 会被整体忽略；② 看看 `~/.zcode/cli/log/zcode-<日期>.jsonl`——`config.file.invalid`/`Config file failed to load` 说明那份 JSON 不被接受（**最常见的原因是文件带了 UTF-8 BOM**），`hook.run.failed` 说明我们的条目被调起但失败了。

**流光不亮但通知正常**：多半是心跳类事件没注册（见 TRAE / Qoder / CN 的 activity 说明），或者该 agent 是监控型且心跳没发出去。

**回合结束后流光一直停在思考色、「运行中会话」列表里那条不消失**：说明这次回合结束的信号没被我们收到。已知情形：
- Qoder / Qoder CN **用户主动中断**时只有 `SessionEnd`、没有 `Stop`（见 §4，已注册处理 → `run_aborted`）；
- Qoder / Qoder CN **额度用尽、鉴权失效**时一个 hook 都不发（见 §4）：daemon 每秒尾读当前回合 transcript，按合成 API 错误消息合成 `run_failed`；
- **ZCode 手动终止（停止按钮 / Esc）一个事件都不发**（实测，见 §6）：既没有 `SessionEnd` 也没有 `Stop`，连 `PostToolUseFailure` 都不带 `is_interrupt`。daemon 会读它的本地日志推断中断（非官方机制，约 1 秒）；
- **定期核验**：每 5 分钟主动请求各来源检测。Codex 重读当前回合的有限 JSONL 尾部；Qoder 的 transcript 观察器每秒增量读取（主动核验时重读有限尾部）；CodeBuddy 按 `transcript_path` 读 CLI/IDE 会话记录，只认显式 `status=completed` 且没有失败/中断标记、其后没有非元数据记录（IDE 的正文文件每秒重读，候选稳定 5 秒才收档）；WorkBuddy、Kimi Work、豆包工作唤醒已有监控线程；ZCode 与 TRAE 日志观察器继续按秒读取。
- **证据不足时保留**：没有终态事件、数据库不可读、日志静默或暂不支持核验，都不再推断失败/中止。进程仍存在也不能证明某个具体回合仍在执行。
- **立即核验**：托盘菜单 →「检测运行状态」，核验结果经原事件管道更新会话和光效，不再无条件熄灭。`BARK_STALE_AFTER_MS` 已移除。


**手动中止后流光为什么不亮失败色也不亮完成色**：这是刻意的。用户主动中止归一成 `run_aborted`——不是失败（不亮失败色、不弹「任务失败」）也不是完成（不亮完成色、不谎报跑完）；没有别的会话在跑时**直接收起光效**，还有别的会话在跑就照常显示它们的状态。若你看到某个 agent 中止后仍亮完成 / 失败色，说明它的中止信号还没被归到这一类（见 §0 的说明与各 agent 的「注册事件」一行）。

---

## 23. 探针验证法（文档与实测冲突时用）

要确认「某个 agent 到底读哪个配置文件」「哪些事件真的会触发」，唯一可靠的办法是埋一个探针：只记日志、永不阻断。

1. 备份目标配置文件；
2. 在它的 `hooks` 里加一个探针条目（命令指向一个只追加日志的脚本）：

```json
{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [ { "type": "command", "command": "\"C:/path/to/probe.cmd\" 标记 事件名" } ] }
    ]
  }
}
```

3. **完全退出并重启目标应用**（hooks 只在启动时加载）；
4. 在应用里发一条 prompt（最好让它读个文件以触发 `PreToolUse`，需要时触发一次授权）；
5. 看日志里哪个探针被调起 → 那就是该应用真正读取的配置。

**注意**：
- 探针脚本在 Windows 上若是 `.cmd`，**必须纯 ASCII**（cmd.exe 按 OEM 代码页读批处理，中文注释会导致解析错乱）；
- 探针所在的事件名要选「目标文档确认支持」的，未知事件名有让整份 hooks 配置被丢弃的风险；
- 测「旧路径是否还在用」时可以新建配置文件，但这会让 agent-bark 的「已安装」检测变成假阳性（它只看目录是否存在），**测完记得清理**；
- **配置文件必须是无 BOM 的 UTF-8**：用 PowerShell `Set-Content -Encoding utf8` 很容易带上 BOM，而不少 agent 的 JSON 解析器**不接受 BOM**（实测 ZCode 直接判 `config_file_invalid`、整份 hooks 静默失效，日志里是 `Unexpected token '锘?`）。写完先看一眼文件头三个字节是不是 `EF BB BF`。

**ZCode 的探针怎么写**（它与 Claude 系形态不同，照抄上面的例子会完全不生效）：

1. 事件写进 **`hooks.events.<事件名>`**（两级），并确保 **`hooks.enabled: true`**——插件的 `hooks/hooks.json` 才是顶层 `hooks.<事件名>`，混淆会让整份配置加载失败；
2. **用 `type: "process"`**（`command` = node 等可执行文件的**绝对路径**，参数放 `args`）：不经 shell，既能绕开 Windows 引号/方言问题，也不需要「.cmd 必须纯 ASCII」这条限制；
3. 改完**新建会话**即可（ZCode 在会话启动时拍快照），不必退出应用；探针条目与 agent-bark 的条目可以并存（各自独立组）；
4. 看两处：探针日志有没有被追加，以及 `~/.zcode/cli/log/zcode-<日期>.jsonl` 里有没有 `hook.run.failed`（有 = 条目被执行但失败了）。

```json
{
  "hooks": {
    "enabled": true,
    "events": {
      "Stop": [ { "hooks": [ { "type": "process", "command": "D:\\Program Files\\nodejs\\node.exe",
                               "args": ["D:/tmp/zprobe.mjs", "Stop"], "enabled": true } ] } ]
    }
  }
}
```

本机开发时曾有一套现成脚本（探针 / 目录快照 / 全盘找字符串）放在仓库外的 `D:\MySpace\qoder-hook-probe`（`probe.mjs` / `probe-hook.mjs` / `snapshot.mjs` / `findneedle.mjs`）；**该目录已不在**，需要时按本节自己写一个十几行的 `probe.mjs` 即可。


### ZCode 主回合与子代理完成判定（2026-10-22）

`Stop` 仅作为完成候选保留回复摘要，以日志 `turn.completed` 确认边界；`turn.started`
覆盖没有 `UserPromptSubmit` hook 的自动汇总回合。日志观察器按原始顺序提交主/子事件，
保留来源时间和回合号，不再把子代理事件与父代理事件分组重排。父子任务使用与 DSH
相同的公共判定，暂扣记录不触发完成推送、音效、光效或悬浮窗驻留。

日志读取、缺失信号的处理与其他 agent 接入要求见 [父子任务状态](task-lifecycle.md)。
