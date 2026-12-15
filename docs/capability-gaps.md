# 能力缺口清单：从「助手」到「伙伴」

这份清单回答一个问题：**离一个真正像人、像伙伴的产品，还差什么？**
写法是「现状 → 缺口 → 代码位置 → 影响」，每条都能落到具体文件，不写口号。

背景：2026-12-11 的评语是「现在还只是助手，而且还不是很强」。当时把巡检方向从
SEC-05 静态旁路清理转到补齐能力上限，这份文档就是那次转向的第一步盘点。
2026-12-13 在 `feat/partner-evolution` 分支完成了「从助手跃升为真正的伙伴」全量升级，
下表同步反映最新已补齐能力与剩余长尾演进项。

维护署名：云栖。本文件与仓库同许可（BUSL-1.1，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）。

## 一、工具面

**现状**：注册表固定十三个工具 —— `read` / `write` / `edit` / `bash` / `delegate` /
`memory` / `todo` / `distributed_task` / `persona` / `fetch` / `search` / `ask_user` / `timezone`
（`crates/yq-core/src/tools/mod.rs`）。顺序写死、schema 是编译期字面量，进固定区。
远程聊天已支持 `[remote_auth]` 分级授权：非授权用户走 `render_for_remote_chat` 最小权限
（`memory` / `todo` / `ask_user` / `timezone`），经配置认证的管理员/本人走 `render_for_remote_admin_readonly`
开放只读工具，写操作与高危动作走显式二次确认门禁（`crates/yq-cli/src/remote_auth.rs`）；
OneBot `serve` 管理员私聊会话额外挂载受控渠道工具 `recall_message`（与 `/recall <id|last>` 共享权限与审计闭环，见 `crates/yq-cli/src/onebot_recall.rs`），群聊与非授权用户绝不暴露。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~前台没有联网取页能力~~（2026-12-12 已补 `fetch`；2026-12-15 B9 补齐同 URL 短时本地缓存默认 60s TTL、容量淘汰、`bypass_cache` 与错误不缓存，见 `crates/yq-core/src/tools/fetch.rs`） | `crates/yq-core/src/tools/fetch.rs`、`crates/yq-life/src/explore.rs` | 已闭环 |
| ~~没有「向用户提问」的通道~~（2026-12-13 已补：`ask_user` 工具 `[tool 11]`，支持 REPL `/dev/tty` 实时提问回调与 QQ / Kenkin / TUI / 网关异步澄清停顿，见 `crates/yq-core/src/tools/ask_user.rs`） | `crates/yq-core/src/tools/ask_user.rs`、`crates/yq-cli/src/agent.rs` | 已闭环 |
| ~~没有文件检索工具（按名/按内容）~~（2026-12-12 已补 `search`；2026-12-15 B9 补齐可选 `regex=true` 零依赖线性时间 Thompson NFA 正则模式与 `case_sensitive`，见 `crates/yq-core/src/tools/search.rs`、`regex_engine.rs`） | `crates/yq-core/src/tools/search.rs`、`crates/yq-core/src/tools/regex_engine.rs` | 已闭环 |
| ~~没有时间注入与独立时区换算~~（2026-12-13 升级动态区时间流逝间隔感知；2026-12-15 B9 补齐 `[tool 12] timezone` 独立纯 Rust 时区换算工具，支持 IANA/中英文别名/夏令时/Unix/多目标换算） | `crates/yq-core/src/prompt/clock.rs`、`crates/yq-core/src/tools/timezone.rs` | 已闭环 |
| ~~多模态视觉（看图/截图）桥接缺失~~（2026-12-13 已补：消息模型 `ImageAttachment` + OpenAI Vision `image_url` 协议 + `[vision]` 配置与纯文本优雅降级） | `crates/yq-core/src/message.rs`、`crates/yq-llm/src/types.rs`、`crates/yq-llm/src/assemble.rs` | 已闭环（默认关闭，开启 `[vision].enabled = true` 或 `YQ_LLM_VISION_ENABLED=true` 生效） |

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
| ~~REPL 每进程从空历史开始，不读回上次对话~~（2026-12-11 `--session`，2026-12-12 `--continue` 已补齐） | `crates/yq-cli/src/main.rs` | 已闭环 |
| ~~没有会话归档闭环~~（2026-12-12 已补；2026-12-13 升级：归档时自动抽取关心线索注入 `life_interests`） | `crates/yq-cli/src/main.rs`、`crates/yq-life/src/consolidation.rs` | 已闭环 |
| ~~记忆注入只有字符预算，没有「本轮最相关」的二次筛选~~（2026-12-13 已补：`rerank_hits` + `build_context_aware_memory_block`，按当前问句、近期话题、类型权重与近重复去重精筛） | `crates/yq-memory/src/rerank.rs`、`crates/yq-core/src/tools/memory.rs` | 已闭环 |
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
| ~~主动消息只能回到 QQ 会话~~（2026-12-13 已补：`partner_presence` + `partner_outbox` 多端智能选路、WS 实时推送与 `local` 超时改道） | `crates/yq-life/src/outbox.rs`、`crates/yq-cli/src/gateway.rs` | 已闭环 |
| ~~没有「到这个点提醒我」的语义~~（2026-12-12 已补 `life_reminders` + `life remind`） | `crates/yq-life/src/reminders.rs` | 已闭环 |
| ~~主动性没有「人设与分寸」维度~~（2026-12-13 已补：作息画像打扰成本模型 + 熟人分享改写 + 前后台「同一个我」短期上下文回流） | `crates/yq-life/src/interruptibility.rs`、`crates/yq-cli/src/partner_runtime.rs` | 已闭环 |

## 四、人格与语气

**现状**：`Persona` 持久化于 `~/.yunqiagent/persona.toml`，支持 `yq persona show/set/add/remove/preset/history/rollback`
与模型侧 `persona` 工具自主微调，全字段拦截提示注入、核心安全底线锁死、每次变更留快照支持一键回滚
（`crates/yq-core/src/persona/store.rs`、`crates/yq-core/src/persona/tool.rs`）。
长期相处状态（相识天数、默契约定、表达偏好演化）持久化于 `partner_relationship_state`（`crates/yq-actor/src/relationship.rs`），
与「读空气」自适应短句/深夜/遇挫节奏、时间间隔感知（`crates/yq-actor/src/presence.rs`）、
`BurstBuffer` 连发合并防抖、气泡拆条与 Anti-OOC 拦截一起在 `repl` / `serve` / `serve-kenkin` / `serve-official` / `desktop-stdio` / `gateway`
全链路接实，且**严格仅注入动态区，零污染 KV-cache 固定区**。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~没有 persona 工具与安全护栏 / 回滚~~（2026-12-13 已补齐并加固：全标量+列表注入检测、核心边界锁死、版本快照回滚） | `crates/yq-core/src/persona/store.rs`、`crates/yq-cli/src/persona_cli.rs` | 已闭环（会话内坚持重启边界以守 KV-cache 固定区稳定） |
| ~~没有语气自适应与「读空气」~~（2026-12-13 已补：`read_the_room` + `AsyncBurstDebouncer` + 气泡节奏 + 长期默契演化） | `crates/yq-actor/src/presence.rs`、`crates/yq-actor/src/relationship.rs`、`crates/yq-cli/src/partner_runtime.rs` | 已闭环 |

## 五、日常入口渠道

**现状**：`repl`（含 `--session` / `--continue`）、`tui`、`serve`（OneBot11）、`serve-kenkin`、
`serve-official`（QQ 开放平台）、`desktop-stdio`，以及新增的统一本地/内网 HTTP + WebSocket 网关
`yunqiagent gateway`（`crates/yq-cli/src/gateway.rs`），提供跨端实时会话同步、主动推送、状态与审计查询、记忆一键恢复。

**缺口与完成状态**

| 缺口 | 代码位置 | 状态 / 剩余演进 |
|---|---|---|
| ~~没有 HTTP / WebSocket API~~（2026-12-13 已补：`yunqiagent gateway` 统一 HTTP + WS 网关，默认回环 `127.0.0.1:7430` + Bearer Token 鉴权） | `crates/yq-cli/src/gateway.rs` | 微信 / 飞书 / Telegram 等外部 IM 可基于该网关按需外挂适配器 |
| ~~没有系统级跨端通知~~（2026-12-13 已补：`partner_outbox` 多端智能路由 + WS `proactive_push` + `~/.yunqiagent/notices/` 本地落盘） | `crates/yq-life/src/outbox.rs`、`crates/yq-cli/src/gateway.rs` | OS 原生弹窗（如 notify-send / Windows Toast）可由客户端监听 `/ws` 触发 |

## 六、可审计、可撤销与伙伴感评测

- 全链路审计表 `partner_audit_log`（迁移 `028_partner_evolution.sql`）与 CLI 入口
  `yunqiagent mem consolidate / archived / restore / audit`、`yunqiagent persona history / rollback`、
  网关 `GET /api/v1/audit` / `POST /api/v1/memory/:id/restore` 已全量打通；
- `crates/yq-life/src/eval.rs` 已扩展为「上线门槛版」伙伴感自动化回归评测（`evaluate_partner_suite` / `evaluate_partner_release_gate_suite`，共 15 项伙伴感用例，合并入 `evaluate_builtin_suite` 共 22 项，100% 通过；支持 `yunqiagent state eval-report --suite release-gate` 离线校验），在原有 7 项基础伙伴感用例之上新增真实会话回放（多天多轮互动 + 两阶段压缩检查点延续）、跨天召回与防刷屏冷却、6 场景打扰克制矩阵与群聊时机门控、全 8 类 FaultKind Anti-OOC 零泄漏与人设提示注入防线。
