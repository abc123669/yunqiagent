# 能力缺口清单：从「助手」到「伙伴」

这份清单回答一个问题：**离一个真正像人、像伙伴的产品，还差什么？**
写法是「现状 → 缺口 → 代码位置 → 影响」，每条都能落到具体文件，不写口号。

背景：2026-12-11 的评语是「现在还只是助手，而且还不是很强」。当时把巡检方向从
SEC-05 静态旁路清理转到补齐能力上限，这份文档就是那次转向的第一步盘点。
2026-12-13 在 `feat/partner-evolution` 分支完成了「从助手跃升为真正的伙伴」全量升级，
下表同步反映最新已补齐能力与剩余长尾演进项。

维护署名：云栖。本文件与仓库同许可（BUSL-1.1，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）。

## 一、工具面

**现状**：注册表顺序写死（`crates/yq-core/src/tools/mod.rs`）—— 基础五工具 `read` / `write` / `edit` / `bash` /
`delegate`（0–4），顺序追加 `memory` / `todo` / `distributed_task` / `persona` / `fetch` / `search` /
`ask_user` / `timezone` / `time` / `ask` / `remind`（5–15）。schema 是编译期字面量，进固定区；新增只能追加在末尾
（固定区变长一次，属重启边界）。
远程聊天已支持 `[remote_auth]` 分级授权：非授权用户走 `render_for_remote_chat` 最小权限
（`memory` / `todo` / `ask_user` / `timezone` / `time` / `ask` / `remind`，前缀与运行时白名单同源于
`REMOTE_CHAT_DEFS` / `REMOTE_CHAT_TOOLS`），经配置认证的管理员/本人走 `render_for_remote_admin_readonly`
开放只读工具，写操作与高危动作走显式二次确认门禁（`crates/yq-cli/src/remote_auth.rs`）；
OneBot `serve` 管理员私聊会话额外挂载受控渠道工具 `recall_message`（与 `/recall <id|last>` 共享权限与审计闭环，
见 `crates/yq-cli/src/onebot_recall.rs`），QQ 官方授权私聊动态挂载 `notify`（`crates/yq-cli/src/notify.rs`），
群聊与非授权用户绝不暴露。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~前台没有联网取页能力~~（2026-12-12 已补 `fetch`；并已补齐同 URL 进程内缓存：默认 300s TTL、容量 64 淘汰、`bypass_cache` 强制刷新、错误不缓存，缓存存原始正文，每次渲染仍过 `<untrusted>` 包裹与 128KB 裁剪，见 `crates/yq-core/src/tools/fetch.rs`） | `crates/yq-core/src/tools/fetch.rs`、`crates/yq-life/src/explore.rs` | 已闭环 |
| ~~没有「向用户提问」的通道~~（已同时具备 `[tool 11] ask_user`（REPL `/dev/tty` 实时提问回调与异步澄清停顿）与 `[tool 14] ask`（Agent 循环级 `ask_pause` 停顿，options 上限 6 条）；两者均已开放至远程聊天 `REMOTE_CHAT_TOOLS`） | `crates/yq-core/src/tools/ask_user.rs`、`crates/yq-core/src/tools/ask.rs`、`crates/yq-cli/src/agent.rs` | 已闭环 |
| ~~没有文件检索工具（按名/按内容）~~（2026-12-12 已补 `search`；已补齐可选 `regex=true` 线性时间正则模式（`RegexBuilder` 1 MiB 大小上限，非法模式如实报错）与 `case_sensitive`，默认仍是子串语义） | `crates/yq-core/src/tools/search.rs` | 已闭环 |
| ~~没有时间注入与独立时间/时区工具~~（动态区时间流逝间隔感知 + `[tool 12] timezone` 纯 Rust 多目标时区换算 + `[tool 13] time` IANA 时区 `now / convert / add / diff` 与夏令时处理） | `crates/yq-core/src/prompt/clock.rs`、`crates/yq-core/src/tools/timezone.rs`、`crates/yq-core/src/tools/time.rs` | 已闭环 |
| ~~多模态视觉（看图/截图）桥接缺失~~（消息模型 `ImageAttachment` + OpenAI Vision `image_url` 协议 + `[vision]` 配置与纯文本优雅降级；Telegram 与飞书图片直通多模态链） | `crates/yq-core/src/message.rs`、`crates/yq-llm/src/types.rs`、`crates/yq-llm/src/assemble.rs`、`crates/yq-cli/src/media.rs` | 已闭环 |
| ~~分布式任务不能追加指令~~（2026-12-14 已补：`distributed_task` 的 `steer` 接入 `MasterStore::request_steer`，`status` 带回最近 5 条指令回执状态；真库用例 `crates/yq-core/tests/steer_tool_db.rs`） | `crates/yq-core/src/tools/distributed_task.rs`、`crates/yq-master/src/lib.rs` | 已闭环 |
| ~~提醒只能「取消再新建」且不支持按周重复~~（2026-12-15/16 已补：`[tool 15] remind` 支持 `add / list / cancel / reschedule` 与 `daily / weekdays / weekly` 按周重复，见迁移 `030_life_reminder_claim_and_repeat.sql`） | `crates/yq-core/src/tools/remind.rs`、`crates/yq-life/src/reminders.rs`、`crates/yq-cli/src/main.rs`、`crates/yq-cli/src/life_cli.rs` | 已闭环（仍未做 `monthly` 每月某日） |

## 二、长期记忆与跨会话上下文

**现状**：`memory` 工具支持 `add/replace/remove/list/search/history/archive/restore/archived`
（`crates/yq-core/src/tools/memory.rs`），写入走 `remember_resolving` 自动检测冲突并对未核实旧事实
`superseded` 降权归档（操作员已确认事实严格走 `memory_conflicts` 保护）；检索是四路 RRF +
语境敏感二次精筛与近重复去重（`crates/yq-memory/src/rerank.rs`），并统计 `memory_recall_stats`；
后台 `LifeLoop` 周期执行睡眠整理、软遗忘冷归档与全链路审计（`crates/yq-memory/src/lifecycle.rs`、
`crates/yq-life/src/consolidation.rs`），并由 `yunqiagent mem consolidate/archived/restore/audit` 提供可追溯一键恢复。
未竟之事（Open Loops）、共同经历与梗（Shared Episodes）与人物关系图谱（People Graph）统一合流到
迁移 `028_partner_evolution.sql` 扩列后的 `memory_anchors` 单表（`crates/yq-actor/src/dramatic_memory.rs`）。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~REPL 每进程从空历史开始，不读回上次对话~~（2026-12-11 `--session`，2026-12-12 `--continue`，2026-12-13 新会话开场带「上次会话」归档线索 `welcome_back_hint`） | `crates/yq-cli/src/main.rs`、`crates/yq-core/src/prompt/recall.rs` | 已闭环 |
| ~~没有会话归档闭环~~（确定性等距采样摘要 + 未收尾清单前缀 `unfinished_todos_prefix` + 脱离终端子进程 `session-digest` 语义改写 + 归档自动抽取关心线索注入 `life_interests`；REPL / TUI / `serve-api` / `serve-telegram` / `serve-feishu` 退出均归档） | `crates/yq-cli/src/main.rs`、`crates/yq-cli/src/digest.rs`、`crates/yq-life/src/consolidation.rs` | 已闭环 |
| ~~记忆注入只有字符预算，没有「本轮最相关」的二次筛选~~（`rerank_hits` + `select_for_injection` 去重按 kind 轮转 + `build_context_aware_memory_block` + 子串路词元稀有度加权 `token_idf`） | `crates/yq-memory/src/rerank.rs`、`crates/yq-memory/src/search.rs`、`crates/yq-core/src/tools/memory.rs` | 已闭环 |
| ~~记忆只进不出、无冲突消解与软遗忘~~（2026-12-13 已补：睡眠整理、冲突自动 `superseded`、可恢复冷归档与审计） | `crates/yq-memory/src/lifecycle.rs`、`crates/yq-db/migrations/028_partner_evolution.sql` | 已闭环 |

## 三、主动性

**现状**：Life Loop 按 360 分钟基准 ±20% 抖动唤醒，默认 `enabled = false`。
2026-12-13 补齐了四大伙伴级主动能力：
1. 日常对话与会话归档自动收割「未竟之事 / 近期关注点」注入 `life_interests`（`crates/yq-life/src/consolidation.rs`）；
2. 基于 `partner_presence` 24 小时活跃直方图的作息画像与打扰成本评估模型（`crates/yq-life/src/interruptibility.rs`），决策留痕至 `partner_proactive_log`；
3. 有温度的熟人口吻分享改写（`crates/yq-life/src/share.rs::rewrite_warm_share`）；
4. 基于最近活跃渠道的多端智能投递路由与超时改道 `partner_outbox`（`crates/yq-life/src/outbox.rs`）。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~主动消息只能回到 QQ 会话~~（`partner_presence` + `partner_outbox` 多端智能选路、WS 实时推送、`yq notices` 收件箱与 `--desktop` / `--watch` 系统通知中心、TUI 30 秒轮询 `TuiEvent::Notice`、无远程通道时自动改投本地收件箱） | `crates/yq-life/src/outbox.rs`、`crates/yq-cli/src/gateway.rs`、`crates/yq-cli/src/notices.rs`、`crates/yq-cli/src/desktop_notify.rs` | 已闭环（剩 Windows 原生系统通知弹窗） |
| ~~没有「到这个点提醒我」的语义~~（迁移 `026` + `030_life_reminder_claim_and_repeat.sql`：`remind` 工具 `add/list/cancel/reschedule` + `life remind` CLI；并发「先抢占再投递」`delivering`；`daily` / `weekdays` / `weekly` 重复与跨夏令时本地偏移；前台 `reminder_tick` + `serve` / `serve-official` / `serve-api` / `serve-telegram` / `serve-feishu` 常驻投递与按 `session_key` 精确回推） | `crates/yq-life/src/reminders.rs`、`crates/yq-core/src/tools/remind.rs`、`crates/yq-cli/src/reminder_tick.rs` | 已闭环（仍未做 `monthly` 每月某日） |
| ~~主动性没有「人设与分寸」维度~~（作息画像打扰成本模型 + 熟人分享改写 + 人格称呼/语气/禁忌词 `persona_taboo` 门禁 + 关系远近分档 `relationship.rs` + 前后台「同一个我」短期上下文回流） | `crates/yq-life/src/interruptibility.rs`、`crates/yq-life/src/persona.rs`、`crates/yq-life/src/relationship.rs`、`crates/yq-cli/src/partner_runtime.rs` | 已闭环 |

## 四、人格与语气

**现状**：`Persona` 持久化于 `~/.yunqiagent/persona.toml`，支持 `yq persona show/set/add/remove/preset/history/rollback`
与模型侧 `persona` 工具自主微调，全字段拦截提示注入、核心安全底线锁死、每次变更留快照支持一键回滚
（`crates/yq-core/src/persona/store.rs`、`crates/yq-core/src/persona/tool.rs`）；REPL 的 `/new` 会话边界支持
`Agent::reload_prefix` 重载人格固定区。长期相处状态（相识天数、默契约定、表达偏好演化）持久化于
`partner_relationship_state`（`crates/yq-actor/src/relationship.rs`），与「读空气」自适应短句/深夜/情绪/关系远近
（`crates/yq-core/src/prompt/{style,scene,mood}.rs`、`crates/yq-actor/src/presence.rs`）、
`BurstBuffer` 连发合并防抖、流式分块（`StreamChunker`）、投递清洗（`strip_delivery_artifacts`）及 Anti-OOC 拦截一起在各入口接实，
且**严格仅注入动态区，零污染 KV-cache 固定区**。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~没有 persona 工具与安全护栏 / 回滚~~（2026-12-13 已补齐并加固：全标量+列表注入检测、核心边界锁死、版本快照回滚；2026-12-14 补齐 REPL `/new` 会话边界 `Agent::reload_prefix` 重载） | `crates/yq-core/src/persona/store.rs`、`crates/yq-cli/src/persona_cli.rs`、`crates/yq-cli/src/agent.rs` | 已闭环（会话内坚持 KV-cache 固定区字节稳定） |
| ~~没有语气自适应与「读空气」~~（`read_the_room` + `brevity_hint` / `scene_hint` / `frustration_hint` / `distance_hint` + `AsyncBurstDebouncer` + 气泡节奏 + 长期默契演化） | `crates/yq-core/src/prompt/{style,scene,mood}.rs`、`crates/yq-actor/src/presence.rs`、`crates/yq-actor/src/relationship.rs`、`crates/yq-cli/src/partner_runtime.rs` | 已闭环 |

## 五、日常入口渠道

**现状**：`repl`（含 `--session` / `--continue`）、`tui`、`doctor`、`notices`、`serve`（OneBot11）、`serve-kenkin`、
`serve-official`（QQ 开放平台）、`serve-api`（本机/可选 TLS HTTP 对话与收件箱接口）、`serve-telegram`（Telegram Bot 长轮询，含图片/语音/提醒）、
`serve-feishu`（飞书事件订阅回调，含加密回调/图片/语音/提醒）、`desktop-stdio`，以及统一本地/内网 HTTP + WebSocket 网关
`yunqiagent gateway`（`crates/yq-cli/src/gateway.rs`），提供跨端实时会话同步、主动推送、状态与审计查询、记忆一键恢复。
回复投递有台账与孤儿重投（`crates/yq-cli/src/delivery.rs`），以及 `StreamChunker` 流式分块与 `strip_delivery_artifacts` 投递清洗。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~只有 QQ 与终端两条真正的对话入口~~（已补 `serve-telegram` 与 `serve-feishu`：均与 `serve-api` 共用 `HttpChat` / `sessions` 表 / todo / 记忆检索，支持文字、图片、语音转写 `YQ_STT_URL`、到点提醒回推原会话，飞书另支持 `Encrypt Key` AES-256-CBC 加密回调） | `crates/yq-cli/src/telegram.rs`、`crates/yq-cli/src/feishu.rs`、`crates/yq-cli/src/stt.rs` | 微信 / 邮件仍需另写适配 |
| ~~没有 HTTP / WebSocket API~~（双路并存：`yunqiagent gateway` 提供完整跨端 HTTP + WS 网关，默认 `127.0.0.1:7430` + Bearer Token；`yunqiagent serve-api` 提供轻量 `POST /v1/chat` / `GET /v1/notices` / `GET /healthz`，支持多会话标签、限速、可选 TLS 与常驻提醒循环） | `crates/yq-cli/src/gateway.rs`、`crates/yq-cli/src/api.rs` | 已闭环 |
| ~~没有系统级跨端通知~~（`partner_outbox` 多端智能路由 + WS `proactive_push` + `yq notices --desktop/--watch` 系统通知中心 + TUI 内轮询 + `~/.yunqiagent/notices/` 本地落盘） | `crates/yq-life/src/outbox.rs`、`crates/yq-cli/src/gateway.rs`、`crates/yq-cli/src/notices.rs`、`crates/yq-cli/src/desktop_notify.rs` | 剩 Windows 原生系统通知弹窗 |

## 六、可审计、可撤销与伙伴感评测

- 全链路审计表 `partner_audit_log`（迁移 `028_partner_evolution.sql`）与 CLI 入口
  `yunqiagent mem consolidate / archived / restore / audit`、`yunqiagent persona history / rollback`、
  网关 `GET /api/v1/audit` / `POST /api/v1/memory/:id/restore` 已全量打通；
- `crates/yq-life/src/eval.rs` 已扩展为「上线门槛版」伙伴感自动化回归评测（`evaluate_partner_suite` / `evaluate_partner_release_gate_suite`，共 15 项伙伴感用例，合并入 `evaluate_builtin_suite` 共 22 项，100% 通过；支持 `yunqiagent state eval-report --suite release-gate` 离线校验），在原有 7 项基础伙伴感用例之上新增真实会话回放（多天多轮互动 + 两阶段压缩检查点延续）、跨天召回与防刷屏冷却、6 场景打扰克制矩阵与群聊时机门控、全 8 类 FaultKind Anti-OOC 零泄漏与人设提示注入防线。
- 上游 main 演进条目（第 1–43 项：`time` / `ask` / `remind` 含改期与按周重复、通知收件箱与桌面/TUI 推送、语气/场合/情绪/关系自适应、会话语义归档 `session-digest`、`serve-api` 含多会话/限速/TLS/收件箱、`serve-telegram` 与 `serve-feishu` 含图片/语音/加密回调/提醒回推、`yq doctor` 只读自检）已于 `3.1.0` 全部并入；迁移 `030_life_reminder_claim_and_repeat.sql` 合并承接上游提醒抢占与重复规则。

判断标准不是「功能有没有」，而是：用户隔一天回来，它记不记得；用户说一句含糊的，
它会不会问；用户没开口，它该不该说。这三条不达标，就还是助手，不是伙伴。
