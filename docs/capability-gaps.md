# 能力缺口清单：从「助手」到「伙伴」

> 历史研发记录。当前入口、边界和验收命令见 [README](../README.md)；本页结论只对原记录所指的源码及环境成立。


这份清单回答一个问题：**离一个真正像人、像伙伴的产品，还差什么？**
写法是「现状 → 缺口 → 代码位置 → 影响」，每条都能落到具体文件，不写口号。

背景：2026-12-11 的评语是「现在还只是助手，而且还不是很强」。当时把巡检方向从
SEC-05 静态旁路清理转到补齐能力上限，这份文档就是那次转向的第一步盘点。
它不是路线图承诺，只是把已有实现与缺口摆在一起，供后续逐项推进（一项一个 PR）。

维护署名：云栖。本文件与仓库同许可（MIT OR Apache-2.0）。

## 一、工具面

**现状**：注册表顺序写死 —— 基础五工具 `read` / `write` / `edit` / `bash` /
`delegate`（`crates/yq-core/src/tools/mod.rs`），再顺序追加 `memory` / `todo` /
`distributed_task` / `persona` / `fetch` / `search` / `time` / `ask`（索引 5–12）。
schema 是编译期字面量，进固定区；新增只能追加在末尾（固定区变长一次，属重启边界）。
远程聊天（QQ / 官方通道）走 `render_for_remote_chat`，只给 `memory` / `todo` /
`time` / `ask` / `remind`（前缀与运行时白名单同源于 `REMOTE_CHAT_DEFS` / `REMOTE_CHAT_TOOLS`）。

**缺口**

| 缺口 | 代码位置 | 影响 |
|---|---|---|
| ~~前台没有联网取页能力~~（2026-12-12 已补：`fetch` 工具接真抓取，白名单与 `<untrusted>` 包裹和后台 `explore` 共用 `yq_core::net`，见 `crates/yq-core/src/tools/fetch.rs`、`crates/yq-core/src/net.rs`） | `crates/yq-life/src/explore.rs`（`Explorer`，只读 + 域名白名单） | ~~取页结果没有缓存~~（2026-12-12 已补：`FetchTool` 进程内缓存，TTL 300 秒、容量 32，命中时在标题后注明「未重新抓取」；缓存存原始正文，每次渲染仍过 `<untrusted>` 包裹与 128KB 裁剪，见 `crates/yq-core/src/tools/fetch.rs`） |
| ~~没有「向用户提问」的通道~~（2026-12-13 已补：`ask` 工具把「停下来问一句」变成明确动作——工具只校验并渲染问题，暂停语义在 Agent 循环（`crates/yq-cli/src/agent.rs` 的 `ask_pause`）：成功执行即结束本轮，把问题原样当作答复返回，交互入口用下一条消息回答，非交互入口如实交回调用方；见 `crates/yq-core/src/tools/ask.rs`） | `crates/yq-core/src/tools/ask.rs`、`crates/yq-cli/src/agent.rs` | 剩「一次问一件」：`options` 上限 6 条。远程入口已于 2026-12-13 开放 `ask` 与 `time`（`REMOTE_CHAT_TOOLS`），前缀与 retain 同源，不再有两处手写的漂移 |
| ~~没有文件检索工具（按名/按内容）~~（2026-12-12 已补：`search` 工具，纯 Rust 遍历、不跟随符号链接、跳过 .git/target 与大文件与二进制，见 `crates/yq-core/src/tools/search.rs`） | 同上 | ~~剩「没有正则」~~（2026-12-13 已补：`regex=true` 时按正则匹配，大小写不敏感、编译程序上限 1 MiB、非法模式如实报错；默认仍是子串语义） |
| ~~没有时间注入~~（2026-12-11 已补：`respond` 每轮把「现在」放进动态区尾部，见 `crates/yq-core/src/prompt/clock.rs`、`crates/yq-llm/src/assemble.rs` 的 `build_chat_request_with_context`；固定区字节不变） | `crates/yq-core/src/prompt/prefix.rs:38`（固定区组成）、`crates/yq-cli/src/agent.rs`（`respond`） | ~~没有独立的时间工具~~（2026-12-13 已补：`time` 工具 `now / convert / add / diff`，IANA 时区 + 夏令时空档与重复段如实处理，见 `crates/yq-core/src/tools/time.rs`） |
| ~~分布式任务不能追加指令~~（2026-12-14 已补：`distributed_task` 的 `steer` 不再恒返回「尚未实现」，改为真的调用 `MasterStore::request_steer` 落一条命令；能不能追加由 Master 判定——任务必须在运行中，且执行器必须声明 `steer_running_session`（claude-code 的 `--input-format stream-json` 探测通过时才为真），拒绝原因原样带回。工具**不把入队说成送达**：回复只给 `command_id`，Worker 回执 `delivered` 才算送到，五分钟未回执以 `steer_delivery_timeout` 失败关闭。`status` 会把最近 5 条指令的回执状态（`pending` / `dispatched` / `acknowledged` / `failed` + 原因码）一起带出来，`command_id` 不是查不到结果的黑洞。见 `crates/yq-core/src/tools/distributed_task.rs`、`crates/yq-master/src/lib.rs` 的 `recent_commands`，真库用例 `crates/yq-core/tests/steer_tool_db.rs`） | `crates/yq-master/src/lib.rs`（`request_steer` / `pending_steers`） | 任务跑偏时能像对同事说一句那样把它拨回来，而不是只能取消重来；执行器不支持时当场说清，不会凭空许诺 |

| ~~提醒只能「取消再新建」~~（2026-12-15 已补：`remind` 新增 `reschedule`，只挪 `due_at`，内容 / 渠道 / 重复规则 / 会话键都不动；已送达与已撤销的拒绝改期，读到的 `pending` 在写之前被别人处理掉时如实回「未改动」。接线侧的 `get_reminder` / `reschedule_reminder` 走条件 UPDATE，模型侧只校验 `id` 与 `when` 非空，时刻解析仍在接线方。见 `crates/yq-core/src/tools/remind.rs`、`crates/yq-life/src/reminders.rs`，真库用例 `tests::reschedule_moves_pending_reminder_and_refuses_settled_ones_against_real_db`） | `crates/yq-core/src/tools/remind.rs`（`RemindOp::Reschedule`）、`crates/yq-life/src/reminders.rs`（`get_reminder` / `reschedule_reminder`）、`crates/yq-cli/src/main.rs`（`remind_fn_for`）、`crates/yq-cli/src/life_cli.rs`（`life remind reschedule`） | 用户说「晚十分钟」「别九点了，改成十点半」时改的是同一条提醒，而不是取消再新建：id 不变、重复规则不丢、列表里也不会多一条已取消的残行 |

## 二、长期记忆与跨会话上下文

**现状**：`memory` 工具支持 `add/replace/remove/list/search/history`
（`crates/yq-core/src/tools/memory.rs:47`），写入前扫提示注入；检索是四路 RRF
（向量 / 全文 / 时间衰减 / 字符 bigram，`crates/yq-memory/src/search.rs:1`）；
每轮按输入检索后经 `build_memory_block` 按 4000 字符预算裁剪
（`crates/yq-core/src/tools/memory.rs:349`）。

**缺口**

| 缺口 | 代码位置 | 影响 |
|---|---|---|
| ~~REPL 每进程从空历史开始，不读回上次对话~~（2026-12-11 已补：`repl --session <uuid>` 用与桌面桥逐字相同的查询回读最近 40 条，见 `crates/yq-cli/src/main.rs` 的 `load_session_history`） | `crates/yq-cli/src/main.rs`（`cmd_repl`） | ~~「默认续上一场」~~（2026-12-12 已补：`repl --continue` 自动挑最近一次会话（`latest_session_id`），与 `--session` 同时给出时以 `--session` 为准；2026-12-13 起全新会话开场还会带一行「上次会话」的归档线索，见推进顺序第 18 条） |
| ~~桌面桥反而会回读~~（2026-12-11 起 REPL 与桌面桥同一张表、同一条查询、同一映射回读，2026-12-12 再补 `--continue`；见 `crates/yq-cli/src/desktop.rs:127` 与 `load_session_history`） | — | ~~两条入口的连续性不一致~~（已对齐：两条入口都能接着聊） |
| ~~没有会话归档闭环~~（2026-12-12 已补：`build_session_summary` 在退出、EOF 与 `/new` 时确定性写入 `session_summary`，零额外模型成本、不阻塞退出；上下文压缩时另写一版更长的，见 `crates/yq-cli/src/main.rs` 的 `archive_session_summary` 与压缩分支） | `crates/yq-memory/src/lib.rs:7`（`MemoryKind::SessionSummary`） | ~~摘要只是首尾轮次的裁剪拼接~~（2026-12-13 已补：`build_session_summary` 改为等距采样——不超过 6 条时逐条保留，更长时按 6 个等距点位取首、中、末，每条按剩余预算裁剪，中间轮次的关键结论不再整段丢失；见 `crates/yq-cli/src/main.rs`。仍是抽取式拼接，不是语义摘要，做不到替模型下判断） |
| ~~归档只记得「聊了什么」，不记得「还剩什么没做完」~~（2026-12-14 已补：会话收尾（退出 / EOF / `/new`）时把本会话清单里没做完的条目并进归档，排在摘要**最前面**——开场线索只截前 400 字符，放末尾等于白写；条目仍不落独立表，注册表只留一份同锁句柄，见 `crates/yq-core/src/tools/todo.rs` 的 `unfinished_items`、`crates/yq-core/src/tools/mod.rs` 的 `unfinished_todos` 与 `crates/yq-cli/src/main.rs` 的 `unfinished_todos_prefix`） | `crates/yq-core/src/tools/todo.rs:72`（`unfinished_items`） | 下一场开场能顺口提一句「上次还有两件没收尾」，而不是只记得聊过什么 |
| ~~记忆注入只有字符预算，没有「本轮最相关」的二次筛选~~（2026-12-12 已补：`select_for_injection` 先按内容去重（规范化后相同只留第一次出现），再按 `kind` 轮转，保证后面 kind 的条目不被饿死；渲染仍按相关度序，见 `crates/yq-core/src/tools/memory.rs`） | — | ~~剩「召回质量」：筛选只解决预算怎么分，不改检索本身的四路 RRF 打分~~（2026-12-13 已补子串路的词元稀有度加权：`token_idf` 按窗口内文档频率给每个查询词元折算权重，「设置」这类几乎每条都有的词元权重低、「暗色主题」这类稀有词元权重高；RRF 融合公式与四路权重本身未动，见 `crates/yq-memory/src/search.rs`） |

## 三、主动性

**现状**：Life 循环按 360 分钟基准 ±20% 抖动唤醒（`crates/yq-life/src/config.rs:14`，
`crates/yq-life/src/scheduler.rs:67`），先过确定性门禁再叫模型；分享有 mode 分级、
勿扰 defer、日配额与判重（`crates/yq-life/src/share.rs`）。**默认 `enabled = false`**
（`crates/yq-life/src/config.rs:134`）。

**缺口**

| 缺口 | 代码位置 | 影响 |
|---|---|---|
| ~~主动消息只能回到 QQ 会话~~（2026-12-13 部分补齐：`yq notices` 收件箱 + REPL 启动播报，读过的行不重复念，见 `crates/yq-cli/src/notices.rs`；同日再把收件箱接到桌面通知中心：`yq notices --desktop` 弹一次，`yq notices --watch <秒>` 常驻轮询、新通知一到就弹，Linux 走 `notify-send`、macOS 走 `osascript`，见 `crates/yq-cli/src/desktop_notify.rs`） | `crates/yq-cli/src/notify.rs:91`（注释里写着「预留给主动通知」） | ~~TUI 内弹窗~~（2026-12-13 已补：TUI 宿主每 30 秒轮询一次收件箱，新通知以「通知」署名直接落进对话，见 `crates/yq-cli/src/main.rs` 与 `crates/yq-tui/src/app.rs`）；剩 Windows 的系统通知（Windows 的气泡要 WinRT 或常驻进程托 `NotifyIcon`，没真机不做） |
| ~~没有「到这个点提醒我」的语义~~（2026-12-12 已补：迁移 026 `life_reminders` + `yq life remind add/list/cancel` + 手动 `flush`；LifeLoop 每轮唤醒前轮询一次，到点按渠道投递——`local` 落盘 `~/.yunqiagent/notices/`、`qq` 走通知回调，见 `crates/yq-life/src/reminders.rs`） | `crates/yq-core/src/tools/remind.rs`（索引 13 的 `remind` 工具） | ~~「模型自己不会设提醒」~~（2026-12-13 已补：`remind` 追加在工具索引 13，`add / list / cancel` 三个动作，时间解析、渠道规范化与落库复用 `yq_life::reminders`，与 `yq life remind add` 同一张表同一套校验；没有数据库池的路径不接线、调用即诚实失败，不会出现「说设好了、库里没有」。见 `crates/yq-core/src/tools/remind.rs` 与 `crates/yq-cli/src/main.rs` 的 `remind_fn_for`）。~~远程聊天白名单（`REMOTE_CHAT_TOOLS`）里仍没有 `remind`，QQ / 官方通道只能敲命令~~（2026-12-13 已补：`remind` 进 `REMOTE_CHAT_DEFS` / `REMOTE_CHAT_TOOLS`（索引 4），远程会话里缺省渠道切到 `qq`（`restrict_remote_tools` 时拨上 `set_remote_reminder_channel`，模型显式写 `local` / `both` 仍以它为准）；serve / serve-official 另有常驻投递循环，见推进顺序第 23 条）~~心迹没开时提醒到点不会自己响~~（2026-12-13 已补：`crates/yq-cli/src/reminder_tick.rs` 把「投递已到点的 pending」搬到前台入口——REPL 每轮开头、TUI 的 30 秒轮询、`yq notices` 与 `--watch` 都先投递再念；`qq` 渠道没有远程出口时同样降级落本地收件箱；连不上库时最多等 3 秒就跳过，通知面板离线仍可用）。~~多个入口同时投递会把同一条提醒发两遍~~（2026-12-13 已补：迁移 028 加 `delivering` 中途态与 `claimed_at`，`flush_due_reminders` 改成「先抢占、再投递」——条件 UPDATE 只有一个赢家，投失败退回 `pending`，抢占超过 5 分钟视为进程已死并放回队列；见 `crates/yq-life/src/reminders.rs` 的 `claim_reminder` / `requeue_stale_claims`）~~提醒只回到「配置里的缺省群」，不是设它的那个会话~~（2026-12-13 已补：`session_key` 一路带到出站口——`RemindTool` 记下当前会话键（`set_reminder_session_key`，入口取 Agent 时拨上）、落库进 `life_reminders.session_key`，`RemindSink` 把键交给 `LifeNotifier::deliver_to`，按 `group:` / `private:` / `qqc2c:` 精确回推；键缺失或解析不出的旧数据逐字退回既有缺省目标。见推进顺序第 25 条） |
| ~~主动性没有「人设」维度~~（2026-12-13 已补：人格里能确定的**称呼 / 语气 / 禁忌词**进 planner 的 user 消息，分享文案按「跟谁说话」起草；禁忌词同时进确定性门禁——命中文案即 `discard 'persona_taboo'`，不靠模型自觉；人格文件缺失或损坏时 prompt 与门禁逐字回到旧行为，见 `crates/yq-life/src/persona.rs`、`crates/yq-life/src/share.rs`） | `crates/yq-life/src/planner.rs` | ~~「关系远近」在主动分享这一侧只到称呼与语气~~（2026-12-13 已补：`crates/yq-life/src/relationship.rs` 把关系做成确定性判据——**累计用户发言**与**认识天数**两个维度各给一档、取更不熟的那一档（陌生 / 认识 / 熟 / 老朋友），渲染成 planner user 消息里的一行分寸提示；只读 `sessions` 里 `role='user'` 的发言、计数按窗口上限渲染成「400+ 句」，统计失败只少一行、不阻塞唤醒。固定区（system 前缀）字节不变） |

## 四、人格与语气

**现状**：`Persona` 字段（称呼 / 语气 / 语言 / 禁忌词 / 偏好 / 额外规则 / 性格特征 /
说话示例 / 边界 / 出戏兜底），渲染格式在 `crates/yq-core/src/persona/mod.rs`；
启动时从 `~/.yunqiagent/persona.toml` 读一次（`crates/yq-cli/src/main.rs`）。
两条写入路径：命令 `yq persona show/set/add/remove`（`crates/yq-cli/src/persona_cli.rs`），
以及模型自己能调用的 `persona` 工具（`crates/yq-core/src/persona/tool.rs`，含
`preset` 预设与 `history` 变更审计）。固定区里的系统提示由 `Persona` 渲染
（Worker 轨 `render_worker_system_prompt` / Actor 轨 `render_actor_system_prompt`，
见 `crates/yq-core/src/persona/mod.rs`）；`crates/yq-core/src/prompt/mod.rs` 里的
`SYSTEM_PROMPT` 常量已不进入固定区，只剩测试拿它当样本。

**缺口**

| 缺口 | 代码位置 | 影响 |
|---|---|---|
| ~~没有 persona 的读写入口~~（2026-12-11 已补：`yq persona show/set/add/remove` 用 `toml_edit` 保格式改写、写前按 `Persona` 校验、临时文件 + rename 原子落盘，见 `crates/yq-cli/src/persona_cli.rs`） | `crates/yq-cli/src/main.rs`（`Command::Persona`） | ~~模型自己也改不了~~（2026-12-12 已补：`persona` 工具，`show/set/add/remove/preset/history`，写盘经 `PersonaStore` 校验并记审计）；剩「写盘后要重启才生效」——见下一行 |
| ~~persona 只在启动时读一次~~（2026-12-14 已补：REPL 的 `/new` 是会话边界，那里重新读 `persona.toml` 并重建固定区——`Agent::reload_prefix` 只在字节真变了才换对象、才打一行提示，人格没改的 `/new` 输出逐字不变；会话内固定区仍逐字节稳定，KV-cache 纪律不变。见 `crates/yq-cli/src/main.rs` 的 `ResetHistory` 分支与 `crates/yq-cli/src/agent.rs` 的 `reload_prefix`） | `crates/yq-cli/src/main.rs`（`cmd_repl`） | ~~会话中改了文件要重启才生效~~（REPL 里 `/new` 即可；serve / 桌面等其它入口仍是下次启动） |
| ~~角色卡与 persona 双轨~~（2026-12-12 已补：硬编码角色卡不再进入固定区，系统提示由 `Persona` 的两轨渲染函数生成，见 `crates/yq-core/src/persona/mod.rs`；`prompt::SYSTEM_PROMPT` 常量只剩测试在用） | `crates/yq-core/src/prompt/mod.rs`（遗留常量） | 换人格不必改代码，但仍要改 `persona.toml` 并重启（见上一行）；内置 `preset` 只有 default / hutao / calm_engineer 三档 |
| ~~没有语气自适应~~（2026-12-13 部分补齐：用户最近几条都很短时，动态区尾部追加一行「压短回复」提示；判据是确定性的，见 `crates/yq-core/src/prompt/style.rs`、`crates/yq-cli/src/agent.rs`。固定区字节不变） | — | ~~「读空气」的另外三维~~（2026-12-13 已补：**场合**——深夜 23:00–06:00 追加一行收敛提示，见 `crates/yq-core/src/prompt/scene.rs`；**情绪**——最新一句出现强信号词或连续两个感叹号时先接住情绪，见 `crates/yq-core/src/prompt/mood.rs` 的 `frustration_hint`；**关系远近**——会话早期的敬语与熟络后的口语各给一行称呼/客套提示，见同文件的 `distance_hint`。三者都只进动态区尾部，固定区字节不变） |

## 五、日常入口渠道

**现状**：`repl`（带 `--session`）、`tui`、`serve`（OneBot11）、`serve-kenkin`、
`serve-official`（QQ 开放平台）、`serve-api`（本机 HTTP）、`serve-telegram`、
`serve-feishu`（飞书事件订阅回调）、`desktop-stdio`
（`crates/yq-cli/src/main.rs:73` 起）。回复投递有台账与孤儿重投
（`crates/yq-cli/src/delivery.rs`）。

**缺口**

| 缺口 | 代码位置 | 影响 |
|---|---|---|
| ~~只有 QQ 与终端两条真正的对话入口~~（2026-12-14 部分补齐：`serve-telegram` 用长轮询接 Telegram Bot API，与 `serve-api` 共用同一个 `HttpChat`——同一张 `sessions` 表、同一份 todo、同一条记忆检索，只是传输层换成「拉更新 → 按 chat 分会话 → 切片发回」。白名单 `--allow-chat` 必填，不给就拒绝启动；重启先排空积压、不重放旧消息；令牌不进日志，401/404 直接退出，429 与 5xx 退避重试。见 `crates/yq-cli/src/telegram.rs` 与 `crates/yq-cli/src/main.rs` 的 `cmd_serve_telegram`；2026-12-15 起到点提醒也回推这条对话，见下第 32 条） | `Command` 枚举 | 微信 / 邮件仍要另写适配（飞书已补，见第 37 条）；Telegram 侧文字、图片、语音都能进模型（语音要先配转写端点，见第 36 条），视频 / 贴纸仍回一句「看不了」（第 33 条）；飞书侧文字、图片、语音都能进模型（图片 `image_key` → 下载 → `data:` URL，见第 39 条；语音要先配转写端点，见第 40 条），文件 / 卡片回一句「看不了」；到点提醒已接回飞书（第 38 条） |
| ~~没有 HTTP API~~（2026-12-14 已补：`yq serve-api` 一条 `POST /v1/chat` 进一句、回一句 JSON，`GET /healthz` 回状态；只监听回环、必须带 `YQ_API_TOKEN`（≥16 字符、定长比较）、请求头/正文各设上限、chunked 与 upgrade 直接 400；与 repl / tui 共用同一个 Agent、同一张 `sessions` 表，Ctrl-C 退出时按 `api:` 前缀写会话归档，见 `crates/yq-cli/src/api.rs` 与 `crates/yq-cli/src/main.rs` 的 `cmd_serve_api`）。限流已补（2026-12-14：每会话令牌桶，默认 120 次/分、突发 20，超了 429 + `Retry-After`，桶数有上限；见同文件的 `RateLimiter`） | `docs/first-usable.md`「不在范围内」 | ~~第三方或手机端无法接入~~（2026-12-14 已补多客户端隔离：请求体里的 `session` 是客户端标签，同名标签共享一段历史与一份 todo 清单、互不串话；标签名派生固定会话 ID（UUIDv5），重启后仍落回同一行历史；内存里最多记 16 段、按最久没用淘汰，退出时逐条写归档。见 `crates/yq-cli/src/main.rs` 的 `ApiSessions`。~~收件箱到不了手机~~（2026-12-14 已补：`GET /v1/notices` 把本地收件箱交出去，默认 peek 不改账、`?consume=1` 才推进偏移，见 `crates/yq-cli/src/api.rs` 与 `notices.rs` 的 `Inbox::peek_unseen`）。~~没有 TLS~~（2026-12-14 已补：`--tls-cert` / `--tls-key` 两个 PEM 参数，配了才允许监听非回环地址；证书与私钥在启动时装载并校验匹配，TLS 握手有 10 秒上限，并发满时 503 也走 TLS 回；默认行为逐字不变，仍是回环明文。见 `crates/yq-cli/src/api.rs` 的 `TlsFiles` 与 `serve_tls`）。到点提醒在 serve-api 里也已常驻投递（2026-12-14：每 60 秒投一次，落本地收件箱；见 `crates/yq-cli/src/main.rs` 的 `cmd_serve_api`） |
| ~~没有系统级通知~~（2026-12-13 部分补齐：`crates/yq-cli/src/desktop_notify.rs` 接系统通知中心，`yq notices --desktop` / `--watch` 可用；不经过 shell、2 秒超时即收场、没有可用后端时如实说不支持） | `crates/yq-cli/src/notify.rs` | ~~后台任务结束仍不会自动弹窗~~（2026-12-13 已补：Life 循环的**主动分享**在没有远程通道（未配 OneBot 目标群 / 未配官方私聊 openid）时改投本地收件箱，`yq notices`、`--watch` 与 TUI 轮询都能看到，不再因为少配一个通道就彻底消失；见 `crates/yq-cli/src/life_cli.rs` 的 `LifeNotifier::Local` 与 `yq_life::reminders::append_notice_line`）。`serve` / `serve-official` 另有常驻投递循环（每 60 秒投一次已到点提醒，带远程出口），见推进顺序第 23 条；桌面通知仍需要用户开着 `yq notices --watch` 才会弹（自动弹窗要常驻进程，未做） |

## 推进顺序（后续每轮取一项，一个 PR）

1. ~~**时间感知**：把「现在」注入动态区（不动固定区字节），让相对时间可换算。~~ 已完成（2026-12-11）。
2. ~~**REPL 跨会话续聊**：与桌面桥对齐，按会话 ID 回读最近若干条。~~ 已完成（2026-12-11 `--session`；2026-12-12 补齐 `--continue` 自动续上一场）。
3. ~~**会话归档**：会话结束/`/new` 时写 `session_summary`，下一轮自动带上。~~ 已完成（2026-12-12，确定性摘要写入 `MemoryKind::SessionSummary`，不阻塞退出）。
4. ~~**persona 读写入口**：`yq persona show/set`，并支持会话内热加载。~~ 读写已完成（2026-12-11，`show/set/add/remove`）；**会话边界重载**已完成（2026-12-14，REPL 的 `/new` 重新读文件并重建固定区，见 `Agent::reload_prefix`）——会话**内**固定区必须稳定（KV-cache 纪律），所以换人格的生效点是下一场会话，不是随便哪一轮；serve / 桌面等入口仍是下次启动。
5. ~~**定时提醒**：`remind` 语义 + 到点投递到当前入口。~~ 已完成（2026-12-12，迁移 026 `life_reminders` + `life remind add/list/cancel/flush` + LifeLoop 自动轮询与 `~/.yunqiagent/notices/` 本地落盘）。
7. ~~**文件检索**：给前台一个按名/按内容找文件的工具，跨平台行为一致，不依赖 `grep`。~~ 已完成（2026-12-12，`search` 工具；不跟随符号链接，跳过 VCS/构建目录、>1 MiB 与二进制文件，命中上限 200 且在结果里明说截断）。
6. ~~**联网取页**：把 `explore` 的白名单与 `<untrusted>` 包裹复用到前台工具。~~ 已完成（2026-12-12：判定与包裹上收到 `yq_core::net`，前台 `fetch` 工具接 `Explorer` 真抓取；未接线时诚实失败）。
8. ~~**记忆注入二次筛选**：去重 + 按 kind 轮转，别让一种记忆吃满预算。~~ 已完成（2026-12-12，`select_for_injection`）。
9. ~~**取页缓存**：同一链接短时间内复用上次结果，不重复发请求。~~ 已完成（2026-12-12，`FetchTool` 内 300 秒 TTL 缓存）。
10. ~~**独立时间工具**：时区换算、加减时长、算时间差，跨夏令时不靠心算。~~ 已完成（2026-12-13，`time` 工具，追加在工具索引 11；`add` 按绝对时长语义并在结果里写明）。
11. ~~**通知回到前台**：把 `~/.yunqiagent/notices/` 落盘的通知做成收件箱，REPL 启动播报未读、`yq notices` 可查。~~ 部分完成（2026-12-13，`crates/yq-cli/src/notices.rs`，已读偏移落盘、不重复念）。~~**桌面推送**：收件箱接系统通知中心，`--desktop` 弹一次、`--watch` 常驻轮询。~~ 已完成（2026-12-13，`crates/yq-cli/src/desktop_notify.rs`；Linux `notify-send`、macOS `osascript`，正文单行化并截断，2 秒超时杀子进程，`YQ_NOTIFY_BACKEND` 可强制指定或关掉；Windows 仍未做）。~~**TUI 内看到**：TUI 宿主轮询收件箱，新通知直接进对话。~~ 已完成（2026-12-13，`TuiEvent::Notice`，不碰文件系统、退出时随 worker 一起 abort）。
12. ~~**语气自适应（句长 + 场合 + 情绪 + 关系远近）**：用户连续几条都很短时压短回复；深夜时收敛主动性；语气急/烦躁时先接住情绪；关系阶段不同时调整称呼与客套。~~ 已完成（2026-12-13，`brevity_hint` / `scene_hint` / `frustration_hint` / `distance_hint` 都只进动态区，固定区字节不变；情绪与关系判据写死且保守，见 `crates/yq-core/src/prompt/mood.rs`）。
13. ~~**向用户提问**：遇到歧义能停住问一句，而不是猜。~~ 已完成（2026-12-13，`ask` 工具追加在工具索引 12；暂停由 Agent 循环负责，`run` / REPL / serve 行为一致：问题即本轮答复，回答走下一条消息）。
14. ~~**检索正则**：`search` 支持正则，复杂模式不必退到 `bash grep`。~~ 已完成（2026-12-13，`regex=true` 走 `RegexBuilder`，大小写不敏感、编译程序上限 1 MiB、非法模式如实报错；默认子串语义逐字不变）。
15. ~~**远程入口的工具面**：QQ / 官方通道不再只有记忆与清单，把「几点了」「停下来问一句」也给到。~~ 已完成（2026-12-13，`REMOTE_CHAT_DEFS` / `REMOTE_CHAT_TOOLS` 一张表同时供固定区前缀与运行时 retain；前两个工具字节不变，新工具追加在索引 2、3）。
16. ~~**主动性的人设维度**：自主分享按称呼、语气与禁忌词来写。~~ 已完成（2026-12-13，`crates/yq-life/src/persona.rs`；称呼/语气进 planner 的 user 消息，禁忌词进确定性门禁 `persona_taboo`，人格文件缺失时逐字回到旧行为）。
17. ~~**主动性里的关系远近**：自主分享按「跟这个人有多熟」调整分寸，而不是对所有人一个语气。~~ 已完成（2026-12-13，`crates/yq-life/src/relationship.rs`；累计用户发言与认识天数两维取更不熟的一档，进 planner 的 user 消息；`Store::relationship_turns` 只取普通列、计数在应用侧累加，遵守列选择纪律）。

18. ~~**开场记得上一场**：新会话第一轮带上「上次会话」的归档线索，而不是每次重开终端都像第一次见面。~~ 已完成（2026-12-13，`crates/yq-core/src/prompt/recall.rs`；判据写死——间隔 <30 分钟（刚关掉又打开）、>30 天（归档太旧）、归档时间在「现在」之后（时钟回拨）一律不提示；归档正文压成一行并截到 400 字符，只进动态区尾部，固定区字节不变；REPL 只在历史为空时读一次，`--continue` 不受影响）。

19. ~~**模型自己会设提醒**：把 `remind` 做成工具（追加工具索引 13），让「明天九点提醒我」在对话里就能落地，而不是只能敲 `yq life remind add`。~~ 已完成（2026-12-13，`crates/yq-core/src/tools/remind.rs`；`add / list / cancel` 三个动作，参数校验在工具内、时间解析与落库在接线方 `crates/yq-cli/src/main.rs::remind_fn_for`，过去的时刻当场拒绝；未接线时诚实失败，`fetch` 同一种回调接法）。

20. ~~**提醒要自己响**：心迹（LifeLoop）没开时，前台入口（repl / tui / `yq notices`）也要在到点把 pending 提醒投递成通知，而不是静静躺在库里。~~ 已完成（2026-12-13，`crates/yq-cli/src/reminder_tick.rs`；REPL 每轮开头投递后再念未读，TUI 轮询先投递再取收件箱，`yq notices` 与 `--watch` 同样先投递；真库用例 `tests::due_reminders_deliver_once_against_real_db` 覆盖「到点只投一次」。仍未做：完全空闲且没有常驻进程时不会弹窗——那要一个常驻进程）。

21. ~~**归档摘要别只记得首尾**：长会话的中间轮次也要有机会进会话归档，而不是只留开场与最后两句。~~ 已完成（2026-12-13，`build_session_summary` 等距采样 6 个点位、首尾必取、每条按预算裁剪；仍是抽取式，不是语义摘要，见 `crates/yq-cli/src/main.rs` 的 `session_summary_samples_middle_turns_not_just_edges`）。

22. ~~**同一条提醒只响一次**：REPL、TUI、`yq notices --watch`、心迹与 serve 同时 flush 时， 到点提醒会被重复投递（先投、后标 delivered 的写法没有互斥）。~~ 已完成（2026-12-13，迁移 028 `delivering` + `claimed_at`，`claim_reminder` 条件 UPDATE 抢独占、`release_claim` 失败退回、`requeue_stale_claims` 收拾崩溃残局；真库用例 `concurrent_flushes_deliver_each_reminder_once_against_real_db` 与 `stale_claim_is_requeued_and_delivered_against_real_db` 已接进 `db-tests.yml`）。

23. ~~**远程通道里也能设提醒，到点回推同一条通道**：QQ / 官方私聊说「明天九点提醒我」，此前只能落服务器的本地收件箱（那边看不见）。~~ 已完成（2026-12-13，`remind` 进远程白名单；远程会话缺省渠道为 `qq`，`RemindTool` 持共享开关、`restrict_remote_tools` 时拨上；`serve` / `serve-official` 加常驻投递循环 `reminder_tick::spawn_resident_loop`（60 秒一轮，`qq` 走 OneBot / 官方私聊出口，推不出去降级落本地收件箱）；与 REPL / TUI 同时跑不会重发，靠迁移 028 的先抢占再投递）。
25. ~~**提醒回到当初设它的那个会话**：群里说「明天九点提醒我」，到点却推回配置里的缺省群。~~ 已完成（2026-12-13，`RemindOp::Add` 带上 `session_key`，`create_reminder` 落库，`RemindSink` 把它交给 `LifeNotifier::deliver_to` 按 `group:` / `private:` / `qqc2c:` 路由（官方群与旧数据退回缺省目标）；真库用例 `reminder_delivery_carries_the_session_key_against_real_db` 接了 CI）。

24. ~~**召回质量：常见词元不该压过稀有词元**：查询里的「设置」「用户」几乎每条记忆都有，等权重叠率会把泛泛而谈的记录排到真正相关的那条前面。~~ 已完成（2026-12-13，子串路改按 `token_idf` 加权：先在窗口内数每个查询词元的文档频率，再 `Σ idf(命中) / Σ idf(查询)` 算重叠；窗口很小或权重表为空时逐字退化为旧打分。RRF 融合与四路权重未动）。

26. ~~**重复提醒**：每天 / 每个工作日都要响的那条，现在只能响一次，「明天再设一遍」得用户自己记着。~~ 已完成（2026-12-14，迁移 029 加 `repeat_rule`（`NULL` / `daily` / `weekdays`，纯加法，老行行为逐字不变）；投递成功后把**同一行**推向下一次并退回 `pending`，条件 UPDATE 仍以 `delivering` 为栅栏（并发下只有一个入口能推一步）；「下一次」按本地墙钟推而不是 `due_at + 24h`，`weekdays` 跳过周六周日，停机错过的日子直接跳过、不连发补课；`remind` 工具与 `yq life remind add --repeat` 都开放，真库用例 `repeating_reminder_rearms_after_delivery_against_real_db` 接了 CI。**2026-12-14 补齐残留**：下一次时刻改按**目标那一天的真实本地偏移**解析（生产 `chrono::Local`，测试用 `chrono_tz` 具名时区），跨夏令时切换后仍落在本地同一钟点；春季切换当天不存在的钟点（如 02:30）顺延到缺口之后的第一分钟（通常 03:00），秋季重叠取较早的一次——不再沿用「设提醒那一刻」的旧偏移）。

27. ~~**上次没收尾的事，下一场提一句**：会话归档只记了「聊了什么」，清单里没做完的条目随会话结束一起消失，隔一天回来像没发生过。~~ 已完成（2026-12-14，`TodoTool` 的清单改由 `Arc<Mutex<Vec<TodoItem>>>` 持有，注册表留同锁句柄；收尾时只读取最多 3 条未收尾条目（`pending` / `in_progress`），超出报「另有 N 条」，前缀写进归档最前面，摘要预算相应降到 240 字符，两者合起来仍落在开场线索的 400 字符内；清单仍不落独立表。见 `crates/yq-cli/src/main.rs` 的 `archive_session_summary`）。

28. ~~**TUI 也要记得上一场**：REPL 退出会写会话归档，TUI 关窗口就什么都不留——常驻入口反而是记忆的盲区。~~ 已完成（2026-12-14，TUI 的 worker 收到 `Exit` 时写同一张 `session_summary`（scope 用 `tui:`，与 REPL 的 `repl:` 并存），开场与 REPL 共用 `welcome_back_hint` 判据、只把线索放进第一轮动态区；固定区字节不变，归档写入失败只 warn、不阻塞退出。见 `crates/yq-cli/src/main.rs` 的 `cmd_tui` 与 `archive_session_summary`）。

29. ~~**手机端 / 脚本接入**：日常入口只有终端与 QQ，别的程序没法「说一句、拿一句」。~~ 已完成（2026-12-14，`yq serve-api`：`POST /v1/chat` 进一句、回一句 JSON，`GET /healthz` 回状态；只监听回环（非回环当场拒绝）、令牌来自 `YQ_API_TOKEN` 且至少 16 字符、比较定长、请求头 8 KiB / 正文 64 KiB 上限、chunked 与 upgrade 直接 400；与 repl / tui 共用同一个 Agent、同一张 `sessions` 表，Ctrl-C 退出时按 `api:` 写会话归档，让「上次会话」也覆盖这条入口。见 `crates/yq-cli/src/api.rs`）。

30. ~~**一条接口服务多个客户端**：手机和脚本同时接进来时，所有请求挤在同一段历史里——脚本跑的一次任务会混进手机上的闲聊，响应里的 `session` 字段还只是个没人用的回声。~~ 已完成（2026-12-14，`session` 变成真正的客户端标签：同名标签共享一段历史与一份 todo 清单，标签名派生固定会话 ID（UUIDv5），重启后仍落回同一行历史；内存里最多记 16 段、按最久没用淘汰（行还在库里，下次用到再读）；每轮把该会话的清单换进注册表、跑完换回，`todo` 工具看到的始终是当前会话那一份；退出时逐条写归档，脚本那条不会被手机那条顶掉。`default` 仍接着最近一次会话。见 `crates/yq-cli/src/main.rs` 的 `ApiSessions` 与 `crates/yq-core/src/tools/mod.rs` 的 `swap_todos`）。

31. ~~**手机上的入口（Telegram）**：日常入口只有终端与 QQ，手机上除了 `serve-api` 的脚本接口没有「像聊天一样说话」的地方。~~ 已完成（2026-12-14，`serve-telegram`：长轮询 `getUpdates`，按 chat 分会话（标签 `tg:<chat_id>`，重启后仍落回同一行历史），回复按 4000 个 UTF-16 单元切片、优先断在换行处；`--allow-chat` 必填，未授权对话不回应也不进模型；启动先做一次 `timeout=0` 排空，不重放停机期间的消息；令牌被拒直接退出、限流与 5xx 退避重试，错误信息不带 URL（令牌在 URL 里）。见 `crates/yq-cli/src/telegram.rs`。~~仍在做：图片~~（2026-12-15 已补，见第 35 条）；仍未做：语音、微信 / 飞书 / 邮件）。

32. ~~**提醒响在手机上看不见的地方**：`serve-telegram` 里设的提醒到点只落服务器的本机收件箱，远程会话缺省还投 `local`——手机上看不到那台机器的 `yq notices`，等于设了不响。~~ 已完成（2026-12-15，三处接线：① `LifeNotifier::Telegram { api, default_chat }` 成为 Telegram 出站口，`SessionTarget` 新增 `Telegram(i64)` 解析 `tg:<chat_id>`（chat id 可为负数），长提醒复用 `split_reply` 按 4000 UTF-16 单元切片；没有会话键时落 `--allow-chat` 的第一个，发送失败如实报错由 `flush_due_reminders` 降级落本机收件箱。② `serve-telegram` 的常驻投递循环改带这个出口，并把 `remind` 的缺省渠道切到当前通道（`Agent::use_remote_reminder_channel`，不动工具白名单）。③ `HttpChat` 每个请求拨一次 `set_reminder_session_key`，提醒记住「在哪条对话设的」；为此 `set_reminder_session_key` 改为 `&self`（键在 `Arc<Mutex<…>>` 里，常驻入口按请求复用同一个 Agent，不必独占）。见 `crates/yq-cli/src/life_cli.rs`、`crates/yq-cli/src/telegram.rs`、`crates/yq-cli/src/reminder_tick.rs`）。

33. ~~**发张图过去，它一声不吭**：`serve-telegram` 只接文字，图片 / 语音 / 贴纸进来时只打一行日志——对面分不清是「它看不了」还是「它掉线了」。~~ 已完成（2026-12-15，`Incoming` 多记一个 `unsupported` 类型名（视频 / 语音 / 音频 / 视频留言 / 动图 / 贴纸 / 文件 / 位置 / 地点 / 联系人，按固定顺序取第一个，不解析内容；图片随后有了自己的取图路径，见第 35 条，不再走这句提醒）；门禁改成先过、再看有没有文字，未授权对话连「看不了」都不说；门禁之内回一句「图片我还看不了——这一版只接文字」，**每对话重启后只说一次**，文字再进来才重新上膛；认不出类型的消息仍只打日志，不编造类型。见 `crates/yq-cli/src/telegram.rs`）。

34. ~~**归档摘要只会裁剪拼接，不会替人下判断**：会话归档一直是抽取式的（等距取 6 条消息拼起来），读得出「聊过什么」，答不了「所以呢」。~~ 已完成（2026-12-15，`crates/yq-cli/src/digest.rs`：父进程照旧当场写确定性摘要（不阻塞退出、零额外延迟），随后 spawn 一个**脱离终端的子进程** `session-digest`（对话稿走 stdin），子进程调一次模型把这一场改写成 1–3 句语义记录，**原地 `UPDATE` 父进程刚写下的那一行**（条件带上读到的正文，不新插行、不碰别的会话），归档变成「未收尾：… 语义归档（自动生成）：…」；`未收尾` 前缀由父进程逐字传入、不交给模型；模型不可达 / 行不存在 / 正文已被改 / 对话不足 6 条一律安静退出、确定性摘要原样保留。真库 + 假模型端到端验证：同一条 REPL 会话退出后那一行被就地改写，没有多出行）。

35. ~~**发张图过去，它只会说看不了**：第 33 条让机器人至少回了一句人话，但图本身进不了模型——伙伴看得见你拍的东西，助手看不见。~~ 已完成（2026-12-15，整条图链落地：① `yq_llm::ChatMessage` 多一个 `images`（每项是完整 `data:` URL），序列化**手写**——没图时 `content` 仍是字符串（与旧版逐字节相同，固定区前缀缓存不受影响），有图时才变成 OpenAI 的多模态数组 `[{type:text},{type:image_url,image_url:{url}}]`，正文为空就只发图片段（空 text 段会被有的网关 400）；② `yq_core::Message` 同样带 `images`，`assemble` 把历史里那条带图的用户消息映射成数组形态，之后每一轮都随历史回传（模型看的是整段对话，不是只看最后一条）；③ `serve-telegram` 收到 `photo` 时挑**最大**那一档（Telegram 每张图给好几个尺寸），先按 Telegram 上报的 `file_size` 挡掉超过 4 MiB 的，再 `getFile` 换路径、`GET /file/bot<token>/<path>` 下载（下载途中按实际字节数卡上限，不轻信 `Content-Length`；`file_path` 里出现空段 / `.` / `..` 一律拒绝），手写 base64 组成 `data:<mime>;base64,…`（按扩展名认 mime，认不出当 jpeg）；④ 图随 caption 一起进模型（没有 caption 就一句「看看这张图」），`ChatHandler::chat_with_images` 是新增的第二个入口——默认实现**诚实失败**（「这条入口还不支持看图」），只接文字的入口根本不会走到这里；⑤ 失败三态各自说清楚：太大（说清多大、上限多少）、没取下来（「可以再发一次」）、模型不支持看图（「可以描述一下」）。图片不再算「看不了」的那一类，语音 / 视频 / 贴纸仍走第 33 条那句提醒。见 `crates/yq-llm/src/types.rs`、`crates/yq-core/src/message.rs`、`crates/yq-llm/src/assemble.rs`、`crates/yq-cli/src/telegram.rs`（`download_photo` / `handle_photo` / `base64_encode`）。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（含 6 条新用例：最大档选取、caption 当正文、空 file_id 不算图、base64 对 RFC 4648 向量、端到端「图 → data URL 进模型」、超限不做无用下载、取图失败说实话），`cargo test -p yq-llm` 的 4 条新用例覆盖「没图时请求体逐字节不变」。仍未做：语音转写、一张图里的多语言 OCR、微信 / 飞书 / 邮件渠道）。

36. ~~**按住说话，它听不懂**：手机上的日常就是发语音，第 35 条让图能进模型了，语音仍只回一句「还不会转成字」。~~ 已完成（2026-12-15，`crates/yq-cli/src/stt.rs`：`SttConfig` 从 `YQ_STT_URL` / `YQ_STT_API_KEY` / `YQ_STT_MODEL`（默认 `whisper-1`）/ `YQ_STT_LANGUAGE` 读配置，没配地址或地址不是 http(s) 就是「没配」；`Transcriber` 按 OpenAI 兼容的 `POST /v1/audio/transcriptions` 发**手写 multipart**（`model` / 可选 `language` / `file`，文件名只留 `[A-Za-z0-9._-]`、字段值单行化，不为一个 feature 牵进 `mime_guess`）；`serve-telegram` 收到 `voice` 时先按 20 MiB 挡、`getFile` + 下载（复用抽出来的 `download_file`，按类型报数）、转写成功后以「（语音留言转写）…」交给模型，失败四态各说一句实话（太大 / 没取下来 / 这一段转不了 / 接口这会儿不通）。没配端点时逐字回到旧行为：每对话重启后只说一次「语音我还不会转成字」。`serve` 保留原签名（`serve_with_stt` 才带转写），其它入口与测试不受影响。见 `crates/yq-cli/src/stt.rs`、`crates/yq-cli/src/telegram.rs` 的 `handle_voice` / `Voice` / `download_file`、`crates/yq-cli/src/main.rs` 的 `cmd_serve_telegram`。仍未做：微信 / 飞书 / 邮件渠道、一张图里的多语言 OCR。）

37. ~~**国内手机上还是没有真入口**：第 31 条补的 Telegram 在国内打不开，日常入口对国内手机等于仍然为零；飞书是身边人真的会装的那个 App。~~ 已完成（2026-12-15，`serve-feishu`：飞书开放平台的事件订阅回调（`POST /feishu/event`），与 `serve-api` / `serve-telegram` 共用同一个 `HttpChat`——同一张 `sessions` 表、同一份 todo、同一条记忆检索，会话标签 `feishu:<chat_id>`。① **先回 200 再干活**：飞书只等 3 秒，模型跑一轮常常十几秒，所以收到就回 `{"code":0,"msg":"ok"}`，处理交给有界队列（64 条）；飞书重投按 `message_id` 去重（记住 512 条，最老的挤掉）。② **两道边界都是必填**：`--allow-chat <chat_id>` 至少一个、`--verification-token`（或 `YQ_FEISHU_VERIFICATION_TOKEN`）不能空，缺任一直接拒绝启动——回调地址挂着 `bash` 与文件工具，没有令牌谁都能伪造一条消息让模型跑命令；未授权对话**连「没权限」都不回**，只记一行日志。③ **默认只听回环**：飞书要求回调是 HTTPS，本进程只出不进明文，对外套反向代理；监听非回环要显式 `--allow-public-bind`。④ **令牌不当无状态**：`tenant_access_token` 缓存到过期前 5 分钟，遇到 99991661 / 99991663 / 99991668 / 99991677 清缓存重取一次再把这条消息发出去；错误信息只描述类别，不带 URL 与 body（body 里有 `app_secret`）。⑤ **不假装听得懂**：`content` 是字符串化 JSON，取 `text` 并剥掉 `@_user_N` / `@_all` 占位符；图片 / 文件 / 语音 / 卡片回一句「看不了 X，这一版只接文字」，**每对话重启后只说一次**，文字再进来才重新上膛。⑥ **退出要归档**：Ctrl-C 后把队列里已进来的话处理完（最多等 10 秒），再按 `feishu:` 前缀逐条写会话归档，`repl --continue` 与「上次会话」都读得到。见 `crates/yq-cli/src/feishu.rs`（`FeishuApi` / `parse_event` / `ChatGate` / `serve` / `worker_loop`）、`crates/yq-cli/src/main.rs` 的 `cmd_serve_feishu`；`crates/yq-cli/src/api.rs` 把 `read_head` / `read_body` / `write_response` / `error_body` / `token_matches` 提为 `pub(crate)` 复用，不复制一百行 HTTP 头解析。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（454 passed / 0 failed / 5 ignored，含 23 条飞书新用例：握手回显、伪造令牌 403 且不进模型、重投只答一遍、未授权对话一声不吭、非文字只提醒一次、令牌只取一次、令牌过期重取后消息仍发得出去、长回复切片、空白名单 / 空令牌拒启、凭据被拒报实话），`cargo clippy -p yq-cli --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。仍未做：飞书侧的图片 / 语音、加密回调（`Encrypt Key`）明确不支持而不是装着能处理）——到点提醒已接回飞书，见第 38 条。

38. ~~**飞书里设的提醒，到点了不响在飞书里**：第 37 条把日常对话搬进了飞书，但到点提醒仍然只有 OneBot / 官方 QQ / Telegram 三个出口——飞书里说「九点提醒我开会」，九点那一刻它落在服务器本机的 `yq notices`，手机上根本看不见，等于设了不响（与第 32 条同一个坑，只是换了个入口）。~~ 已完成（2026-12-15，三处接线：① `LifeNotifier::Feishu { api, default_chat }` 成为飞书出站口，`SessionTarget` 新增 `Feishu(String)` 解析 `feishu:<chat_id>`（飞书 chat_id 是 `oc_…` 这类字符串，不做数字校验），长提醒复用 `split_reply` 按 4000 UTF-16 单元切片后逐条发；没有会话键、或键属于别的通道时落 `--allow-chat` 的第一个，**会话为空时如实报错**而不是假装送到，由 `flush_due_reminders` 降级落本机收件箱。② `cmd_serve_feishu` 起一条常驻投递循环（`reminder_tick::spawn_resident_loop`，60 秒一拍）并带这个出口，同时把 `remind` 的缺省渠道切到当前通道（`Agent::use_remote_reminder_channel`，不动工具白名单）——飞书是「人不在那台机器前」的入口，提醒不该默认写本机收件箱。③ `HttpChat` 每轮已经拨 `set_reminder_session_key("feishu:<chat_id>")`，所以「在哪条会话设的」这条链不用改。见 `crates/yq-cli/src/life_cli.rs`（`LifeNotifier::Feishu` / `SessionTarget::Feishu`）、`crates/yq-cli/src/main.rs` 的 `cmd_serve_feishu`。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（含 4 条新用例：键解析 `feishu:oc_…`、空键不算目标、回推到设它的 chat、别的通道的键退回 `--allow-chat` 第一个；长文本分片；会话为空如实报错；发送被拒如实报错而不是当成已送达），`cargo clippy -p yq-cli --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。仍未做：飞书侧的图片 / 语音进模型、加密回调（`Encrypt Key`）、微信 / 邮件渠道）。

39. ~~**飞书里发张图，它照样说看不了**：第 37 条把飞书接成了真入口，但只接文字——Telegram 那边第 35 条已经能看图，飞书这边发张截图过去只回一句「图片我还看不了」，同一个伙伴在两个入口上能力不一样，用户只会觉得「这个入口是残的」。~~ 已完成（2026-12-15，整条图链复用 Telegram 那一套：① `FeishuApi::download_image` 按 `image_key` 调 `GET /open-apis/im/v1/images/{image_key}?type=message`（带 `tenant_access_token`），失败时飞书回的是 JSON（`{"code","msg"}`）而不是二进制，所以按 `code` 分类：过期码清缓存重取一次、429 / 5xx 可重试、其余 4xx 是「这一张发不出去」；② **`image_key` 要拼进 URL 路径**，所以只放行 `[A-Za-z0-9_-]` 的形状，空串与 `../` / `?` 这类一律当场拒绝且**不发请求**——不把「从对面拿来的字符串」直接拼进 URL；③ 上限在**下载途中**按实际字节卡（4 MiB，`Content-Length` 只是对面报的数），超了单独立一个 `ApiError::TooLarge` 分支，好让回话是「压小一点再发？」而不是笼统的「没取下来」；④ MIME 从响应头认（飞书给的是真类型，不像 Telegram 只能靠扩展名猜），认不出当 jpeg；⑤ 图片以 `data:<mime>;base64,…` 走已有的 `ChatHandler::chat_with_images`——与 Telegram 共用同一条多模态请求体、同一段历史回传；没有说明文字时用一句「看看这张图」当正文。⑥ 顺手把 `base64_encode` / `data_url` / `too_big` / 图片上限从 `telegram.rs` 提到新的 `crates/yq-cli/src/media.rs`：图链是跨渠道的，让飞书反过来依赖 Telegram 只是历史顺序，不是设计。见 `crates/yq-cli/src/feishu.rs`（`download_image` / `parse_image_content` / `handle_image`）、`crates/yq-cli/src/media.rs`。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（466 passed / 0 failed / 5 ignored，含 6 条新用例：`image_key` 解析、缺键算坏回调、端到端「图 → `data:image/png;base64,…` 进模型」且请求路径带 `?type=message`、超限不调模型且回「压小一点」、取图 404 如实说「没取下来」、带路径字符的 key 被拒不发明请求），`cargo clippy --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。仍未做：飞书侧的语音留言（Telegram 已有 `YQ_STT_URL` 转写，见第 36 条）、加密回调（`Encrypt Key` 明确不支持而不是装着能处理）、微信 / 邮件渠道）。

40. ~~**飞书里按住说话，它照样听不懂**：第 39 条让飞书能看图了，语音这条仍掉在「看不了」那一类——Telegram 那边第 36 条已经能转写，同一个伙伴在两个入口上能力不一样，用户只会觉得「这个入口是残的」。~~ 已完成（2026-12-15，复用 Telegram 那条转写链，只补「怎么把音频取回来」这一段：① 语音消息的 `content` 只有 `{"file_key":…,"duration":…}`，本体要走 `GET /open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=file`——比图片多一个要拼进路径的 `message_id`；② `image_key` / `file_key` / `message_id` 都来自**飞书回调用来的字符串**，所以形状检查提成 `check_resource_id`（只放行 `[A-Za-z0-9_-]`），`../` / `?` / 空串当场拒绝且不发请求；③ 图片与语音共用一条 `fetch_resource`：过期码清缓存重取一次再把同一条请求发一遍、429 与 5xx 可重试、其余 4xx 是「这一件取不到」，上限在**下载途中**按实际字节卡（`Content-Length` 只是对面报的数），超了单独立 `ApiError::TooLarge` 好让回话是「短一点再发？」而不是笼统的「没取下来」；④ 转写端点通过 `ServerOptions::with_transcriber` 注入（不是全局读环境），启动横幅里写清「配了没配」，测试也能塞一台假接口；⑤ 交给模型的那句带「（语音留言转写）」标记，失败四态各说一句实话（太大 / 没取下来 / 这一段转不了 / 接口这会儿不通）；没配 `YQ_STT_URL` 时每对话只说一次「语音我还不会转成字」，并且**不去飞书下载**那段音频——不会转写就别白拉一遍字节。见 `crates/yq-cli/src/feishu.rs`（`download_audio` / `fetch_resource` / `check_resource_id` / `parse_audio_content` / `handle_audio` / `ServerOptions::with_transcriber`）、`crates/yq-cli/src/main.rs` 的 `cmd_serve_feishu`。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（含 7 条新用例：`file_key` 解析、没有键算坏回调、端到端「音频 → 转写 → 带标记进模型」且请求路径带 `message_id` 与 `?type=file`、没配转写只提醒一次且不下载音频、取音频 404 如实说「没取下来」、过期令牌重取后同一条请求再发一遍、带路径字符的标识被拒不发明请求、超限不调模型且回「短一点」），`cargo clippy --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。仍未做：飞书侧加密回调（`Encrypt Key` 明确不支持）、微信 / 邮件渠道、一张图里的多语言 OCR。）

41. ~~**说「晚十分钟」，它只能取消再新建**：第 5 条让提醒能在对话里落地了，但改期这条一直缺——用户说「别九点了，十点半吧」，模型只能 `cancel` 再 `add`，结果是**换了一个 id、丢掉重复规则**（每天那条变成一次性），列表里还多一条已取消的残行；要是照实说「我撤了再建一条」，用户听到的是「这条提醒被重做了」，不是「同一条往后挪了」。~~ 已完成（2026-12-15，`remind` 第四个动作 `reschedule {id, when}`：① 工具侧只校验 `id` / `when` 非空，时刻解析、对齐与落库仍在接线方（`RemindOp::Reschedule`，与 `add` 同一套 `parse_due_time`）；② 接线方先 `get_reminder` 读原行——**沿用它的重复规则**（`daily` 的「九点」今天过了就滚到明天，一次性提醒则拒绝过去的时刻），已 `delivered` / `cancelled` 的当场拒绝并说明「改期不是复活」；③ 写入走条件 UPDATE（`WHERE id = $1 AND status = 'pending'`），读到 `pending` 之后被别人投递或撤销掉时返回 `false`，回话是「刚被处理，未改动」而不是假装改好；④ 内容 / 渠道 / 重复规则 / 会话键一个字节都不动，到点仍回原来那条会话；⑤ CLI 侧对称补 `yq life remind reschedule <id> <due>`。见 `crates/yq-core/src/tools/remind.rs`、`crates/yq-life/src/reminders.rs`（`get_reminder` / `reschedule_reminder`）、`crates/yq-cli/src/main.rs`（`remind_fn_for`）、`crates/yq-cli/src/life_cli.rs`。**验证**：`cargo test -p yq-core --lib` 与 `-p yq-cli --bin yunqiagent` 全绿（含 `reschedule` 的参数校验、透传到后端不带会话键、schema 四动作），真库用例 `tests::reschedule_moves_pending_reminder_and_refuses_settled_ones_against_real_db` 进 `db-tests.yml`（pending 只挪 `due_at`、撤销与已送达都拒绝）。仍未做：飞书加密回调、微信 / 邮件渠道。）


42. ~~**后台一开加密回调，这个入口就装不上了**：第 37、39、40 条把飞书接成了能对话、能看图、能听语音的入口，但「事件订阅」里那个 `Encrypt Key` 一勾，飞书就把整份回调封成 `{"encrypt":"…"}`，本进程只会回一句「本入口不解密」。这不是「少个功能」，是**部署不上**：不少企业租户默认要求加密回调（安全合规不让人关），用户照着文档配到最后一步，得到的是一台永远 400 的机器人。~~ 已完成（2026-12-15，按飞书开放平台的规则解密，不自创一套：① 密钥是 `SHA256(encrypt_key)` 的 32 字节摘要（不是把密钥补齐到 32 字节，也不是拿密钥原文当 AES 密钥）；② 正文 `{"encrypt":"<base64>"}` 解码后**前 16 字节是 IV**，其余是密文；③ 密文是 AES-256-CBC + PKCS#7 填充，解出来才是原本那份回调 JSON。**解密解决「读得到」，令牌解决「是不是飞书」，两件事不互相顶替**：解开之后照样过 `parse_event` 的 `verification_token` 校验，不因为「解开了」就放行。④ 只认严格结构——`encrypt` 不是字符串、不是合法 base64、长度不是 16 字节整数块、密钥对不上、解出来不是 JSON，全部落到 `EventError::Bad` 并回 400，**不吞成「没消息」**：把「解不开」说成「没有新消息」，用户会以为自己的机器人只是不理人。⑤ 配了 `--encrypt-key`（或 `YQ_FEISHU_ENCRYPT_KEY`）之后**只收加密回调**：明文 POST 一律 400 且不进模型——不然「配了加密」就成了摆设，谁能明文伪造一条就被当成飞书。没配密钥却收到加密回调，日志与回包都说清「补上密钥，或把加密关掉」。⑥ 启动横幅写清当前是「已配 Encrypt Key」还是「未配」，`base64` 解码补在 `crates/yq-cli/src/media.rs`（与第 39 条那个编码器同一处、同一套 RFC 4648 规则），密码学部分引 RustCrypto 的 `aes` / `cbc` 三个小 crate——这个仓库对依赖一向吝啬，但**密码学是唯一不自己手写的地方**。见 `crates/yq-cli/src/feishu.rs`（`decrypt_envelope` / `ServerOptions::with_encrypt_key` / `dispatch`）、`crates/yq-cli/src/media.rs`（`base64_decode`）、`crates/yq-cli/src/main.rs` 的 `cmd_serve_feishu`。**验证**：`cargo test -p yq-cli --bin yunqiagent` 全绿（481 passed / 0 failed / 5 ignored，含 5 条新用例：加密消息解封后仍过令牌校验并进模型、加密握手回显 challenge、密钥不对与四种坏载荷全部拒绝、端到端「加密回调 → 解密 → 进模型 → 回话」、配了密钥后明文回调 400 且既不进模型也不回话），`cargo clippy -p yq-cli --all-targets -- -D warnings` 与 `cargo fmt --check` 干净。仍未做：微信 / 邮件渠道、一张图里的多语言 OCR、Windows 系统通知。）
43. ~~**说「每周三交周报」，它只会记成明天一次**：第 26 条让提醒能重复了，但只认 `daily` / `weekdays` 两档——「每周三」「每周日给妈妈打个电话」这类**按周**的节奏落不了地，模型只能退回「明天一次」，一周之后就失效，用户还得自己记着再设一遍。~~ 已完成（2026-12-16，把「每周几」加进同一个 TEXT 列，取值 `weekly:1` … `weekly:7`（周一 = 1 … 周日 = 7，与 ISO-8601 和 `chrono::Weekday::number_from_monday` 对齐）：① 迁移 030 只放宽 `life_reminders_repeat_rule_check`，老行（`NULL` / `daily` / `weekdays`）逐字不动、不需要回填，也没有改任何查询；② `normalize_repeat` 把「每周三」「周三」「星期三」「weekly:3」「weekly:wed」都归一成同一个 `weekly:3`，**「每周」不说周几时当场拒绝并说清缺什么**——猜成「今天」会让提醒在用户没预期的日子响，比多问一句糟得多；③ 「下一次」仍由投递方按本地日历推（`next_occurrence_after` 里按目标周几跳过其余六天），钟点不变、跨夏令时仍按目标那天真实偏移解析，停机错过的那几周**不连发补课**，只留最近一次未来时刻，`delivering` 抢占栅栏与 029 完全一致；④ `remind` 工具新增 `repeat=weekly` + `weekday`（`mon`..`sun`），只说 `weekly` 不给 `weekday`、或给了 `weekday` 却不是 `weekly`，一律当场报错而不是悄悄忽略；⑤ 通知正文 / 列表 / 改期回话共用人话标签 `repeat_label`（`weekly:3` → 「每周三」），不会出现「工具说每周三、通知上什么都没写」。见 `crates/yq-db/migrations/030_life_reminder_weekly.sql`、`crates/yq-life/src/reminders.rs`（`WEEKLY_RULES` / `normalize_repeat` / `next_occurrence_after` / `repeat_label`）、`crates/yq-core/src/tools/remind.rs`、`crates/yq-cli/src/main.rs`（`remind_fn_for`）、`crates/yq-cli/src/life_cli.rs`。**验证**：`cargo test -p yq-life --lib`（含 4 条新用例：六种写法归一、周几与钟点都落在目标那天、响过的当周推到下周三同一钟点、关机数周后只推最近一次）、`cargo test -p yq-core --lib`（含 weekly 必须带 weekday、非法 weekday、非 weekly 传 weekday 被拒）、`cargo check -p yq-cli --bins`、`cargo clippy -p yq-life -p yq-core -p yq-db --lib --tests`、`cargo fmt --check` 干净。仍未做：`monthly`（每月某日）、微信 / 邮件渠道。

判断标准不是「功能有没有」，而是：用户隔一天回来，它记不记得；用户说一句含糊的，
它会不会问；用户没开口，它该不该说。这三条不达标，就还是助手，不是伙伴。
