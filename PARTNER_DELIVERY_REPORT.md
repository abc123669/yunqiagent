# YunqiAgent「从助手跃升为真正的伙伴」全量升级验收报告

- **分支**：`feat/partner-evolution`（基线 `main@aad4323`）
- **交付日期**：2026-12-13
- **工作区**：`/home/yunqi/yunqiagent-partner-dev`
- **硬约束守门结果**：
  - ✅ KV-cache 固定区字节稳定（`cache_prefix_stability` 4/4 + `dual_track_prefixes_keep_kv_cache_sha256_stable_over_10_rounds` + `partner_kv_cache_prefix_stability` 全部 100% 通过）
  - ✅ 数据库迁移纯追加无损（`028_partner_evolution.sql` 通过 `partner_migrations_are_append_only` 守门测试，无 `DROP TABLE` / `TRUNCATE` / `DELETE FROM`，无分区表 `memories` DDL）
  - ✅ 向后兼容与零密钥泄漏（保留全部既有子命令，所有新增配置段均带 `#[serde(default)]`，零硬编码密钥/token）
  - ✅ 零 `TODO` / `unimplemented!()` / 占位存根；未触碰任何运行中的生产 Master/Worker 进程

---

## 一、新增数据库迁移

- `crates/yq-db/migrations/028_partner_evolution.sql`（编译期通过 `sqlx::migrate!` 完整内嵌，`yq-db` 25/25 单测通过）：
  1. `memory_anchors` 无损扩列（`due_at` / `follow_up` / `relation` / `mention_count` / `source` / `updated_at` / `resolved_at` + 部分索引），统一承载伙伴三层记忆（未竟之事、共同经历与梗、人物关系图谱），与 `yq-actor/dramatic_memory` 共用单表；
  2. `partner_audit_log`：睡眠整理 / 冷归档 / 冲突降权 / 恢复 / 远程确认等自治动作全链路审计（含 `reversible` / `reverted_at` / `reverted_by`）；
  3. `memory_recall_stats`：独立召回频次与最近召回时间表（软遗忘评分依据，不动分区表 `memories`）；
  4. `partner_relationship_state`：长期相处状态（相识时间、活跃天数、累计回合、默契约定、表达偏好演化、后台事件游标）；
  5. `partner_presence`：各端最近活跃时间、目标与 24 小时作息直方图；
  6. `partner_proactive_log`：主动消息打扰成本评估决策留痕；
  7. `partner_outbox`：跨进程多端投递队列（支持原子领取与超时改道）。

---

## 二、核心模块与能力清单

| 维度 | 新增 / 改造文件 | 核心能力 |
|---|---|---|
| **1. 记忆的生命循环** | `crates/yq-memory/src/lifecycle.rs`<br>`crates/yq-memory/src/rerank.rs`<br>`crates/yq-memory/src/search.rs`<br>`crates/yq-core/src/tools/memory.rs`<br>`crates/yq-actor/src/dramatic_memory.rs` | 冲突检测与自动 `superseded` 降权归档（严格保护操作员已确认事实）；睡眠整理合并近重复与可追溯软遗忘冷归档；`memory` 工具支持 `archive/restore/archived`；RRF 后语境敏感二次精筛与近重复抑制（`rerank_hits` + `build_context_aware_memory_block` + `record_recall`）；未竟之事 / 共同经历与梗 / 人物关系图谱三层合流与自动抽取。 |
| **2. 双向平等活人交互** | `crates/yq-core/src/tools/ask_user.rs`<br>`crates/yq-core/src/tools/mod.rs`<br>`crates/yq-actor/src/presence.rs`<br>`crates/yq-cli/src/agent.rs`<br>`crates/yq-cli/src/partner_runtime.rs`<br>`crates/yq-cli/src/main.rs`<br>`crates/yq-cli/src/desktop.rs` | 新增 `[tool 11] ask_user` 主动反问澄清工具（REPL `/dev/tty` 实时问答 + IM/TUI/网关异步澄清停顿）；「读空气」自适应回复篇幅与语气（短句连发/深夜/连续遇挫）与 5 档时间间隔感知；`AsyncBurstDebouncer`（包装 `BurstBuffer`）、时机门控、气泡打字节奏与 Anti-OOC 拦截全链路接实至 `repl` / `serve` / `serve-kenkin` / `serve-official` / `desktop-stdio`；前后台「同一个我」短期上下文汇入（`life_activities` + `life_reminders` + `hub_tasks`）。 |
| **3. 有温度与分寸的主动性** | `crates/yq-life/src/consolidation.rs`<br>`crates/yq-life/src/interruptibility.rs`<br>`crates/yq-life/src/outbox.rs`<br>`crates/yq-life/src/share.rs`<br>`crates/yq-life/src/planner.rs`<br>`crates/yq-life/src/lib.rs` | `LifeLoop` 周期性后台睡眠整理 + 从日常会话/归档自动收割关心线索注入 `life_interests`；基于 `partner_presence` 24 小时作息直方图的打扰成本模型（`evaluate_interruptibility` + `partner_proactive_log`）；熟人自然口吻分享改写（`rewrite_warm_share`）；基于最近活跃渠道的多端智能投递与超时改道 `local`。 |
| **4. 人格成长与受控自维护** | `crates/yq-actor/src/relationship.rs`<br>`crates/yq-core/src/persona/store.rs`<br>`crates/yq-core/src/persona/tool.rs`<br>`crates/yq-cli/src/persona_cli.rs` | 长期默契演化（`RelationshipState` 仅注动态区尾部）；`PersonaStore` 与 `PersonaTool` 全字段（含标量）提示注入拦截、默认安全底线锁死、每版快照与一键回滚（`persona rollback` / tool `action=rollback`）。 |
| **5. 跨端一体、远程分级授权与多模态** | `crates/yq-core/src/message.rs`<br>`crates/yq-llm/src/types.rs`<br>`crates/yq-llm/src/config.rs`<br>`crates/yq-llm/src/assemble.rs`<br>`crates/yq-cli/src/remote_auth.rs`<br>`crates/yq-cli/src/gateway.rs`<br>`crates/yq-cli/src/config.rs` | 标准 OpenAI Vision `image_url` 多模态协议 + `[image:...]` / `[CQ:image,...]` / 本地图片 base64 编码 + 非视觉模型优雅降级；`[remote_auth]` 远程本人分级授权（管理员只读工具直通 + 写/高危操作 `/request-write` + `/confirm <code>` 二次确认门禁，非授权用户保持最小权限）；统一本地/内网 HTTP + WebSocket 网关 `yunqiagent gateway`（`/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore`、`/ws` 实时同步与 `partner_outbox` 主动推送）。 |
| **6. 可审计、可撤销与伙伴感评测集** | `crates/yq-life/src/eval.rs`<br>`crates/yq-cli/src/main.rs`<br>`docs/capability-gaps.md` | 新增 `yunqiagent mem consolidate [--dry-run]` / `archived` / `restore <id>` / `audit` 与 `yunqiagent persona rollback`；扩展 `yq-life/src/eval.rs` 增加 7 项伙伴感专项回归评测（`evaluate_partner_suite`，合并入内置套件共 14 项，100% 通过）。 |

---

## 三、真实编译与测试验证记录

### 1. 全量工作区测试 (`cargo test --workspace`)

```text
Command exited with code 0.
WORKSPACE_TESTS: passed=1183 failed=0 ignored=33
```

关键专项测试明细：
- `yq-db`：25 passed, 0 failed（含 `embedded_migrations_include_partner_evolution`、`partner_migrations_are_append_only`）
- `yq-memory`：40 passed, 0 failed（含 `lifecycle` 冲突检测/睡眠整理/软遗忘/提炼、`rerank` 二次精筛与去重）
- `yq-core`：169 passed + 4 `cache_prefix_stability` passed, 0 failed（含 `ask_user`、`persona` 护栏与回滚、`message` 多模态提取）
- `yq-llm`：111 passed, 0 failed（含 `multimodal_vision_serializes_openai_image_url_and_gracefully_degrades`、`empty_context_keeps_old_bytes`）
- `yq-actor`：18 passed, 0 failed（含 `presence`、`relationship`、`dramatic_memory` 三层合流、`dual_track_prefixes_keep_kv_cache_sha256_stable_over_10_rounds`）
- `yq-life`：130 passed, 0 failed（含 `eval::tests::partner_sense_eval_suite_passes_100_percent`、`eval::tests::builtin_behavior_quality_suite_passes_100_percent`、`consolidation`、`interruptibility`、`outbox`、`warm_share`）
- `yq-cli`：308 passed, 0 failed（含 `gateway_serves_http_health_auth_and_websocket_ping_pong`、`remote_auth`、`partner_runtime`）
- `yq-worker`：24 passed, 0 failed

> 注：33 个 `ignored` 用例均为既有的 `#[ignore]` 真库集成测试（需提供一次性 `YQ_TEST_DATABASE_URL`）。

### 2. 全量静态检查 (`cargo clippy --workspace --all-targets -- -D warnings`)

```text
Finished `dev` profile [unoptimized + debuginfo] target(s) in 15.13s
Command exited with code 0. (0 warnings, 0 errors)
```

### 3. Release 产物编译 (`cargo build --release -p yq-cli --bin yunqiagent -p yq-worker --bin yunqiagent-worker`)

```text
Finished `release` profile [optimized] target(s) in 2m 38s
-rwxrwxr-x 2 yunqi yunqi  16M 12月13日 12:50 target/release/yunqiagent
-rwxrwxr-x 2 yunqi yunqi 4.4M 12月13日 12:48 target/release/yunqiagent-worker
```

---

## 四、新增可选配置说明（全 `#[serde(default)]`，老配置零改动兼容）

可在 `~/.yunqiagent/config.toml` 按需追加以下可选段：

```toml
[remote_auth]
# 认证通过的本人/管理员私聊标识（支持 user_openid / c2c:<openid> / qqc2c:<openid> / private:<qq>）
admin_users = []
readonly_tools = ["read", "search", "fetch", "memory", "todo", "ask_user", "persona"]
confirm_write_tools = ["write", "edit", "bash", "delegate", "distributed_task"]
confirm_ttl_secs = 300

[gateway]
# 默认仅绑定本机回环；内网暴露请务必设置 auth_token（或环境变量 YQ_GATEWAY_TOKEN）
bind = "127.0.0.1:7430"
auth_token = ""
enable_outbox_push = true

[vision]
# 开启 OpenAI Vision image_url 直传（默认 false，关闭时自动优雅降级为文字描述）
# 也可通过环境变量 YQ_LLM_VISION_ENABLED=true 临时开启
enabled = false
detail = "auto"
max_images = 4
```

---

## 五、上线部署注意事项

1. **先执行数据库迁移**：上线新版 `yunqiagent` 二进制前，先运行一次 `yunqiagent migrate` 应用 `028_partner_evolution.sql`（纯加法，可安全热升级，不锁/不改分区表 `memories` 结构）。
2. **向后兼容与零停机切换**：所有新能力均采用保守默认值（`life.enabled = false`、`vision.enabled = false`、`remote_auth.admin_users = []`、`gateway.bind = "127.0.0.1:7430"`），不改任何既有子命令行为。
3. **跨端网关安全**：如需在局域网或 Tailnet 暴露 `yunqiagent gateway`，务必通过 `[gateway].auth_token` 或 `YQ_GATEWAY_TOKEN` 配置强随机 Bearer Token，不要裸露无鉴权端口。
4. **自治动作可追溯回滚**：后台记忆睡眠整理与冷归档可通过 `yunqiagent mem audit` / `yunqiagent mem archived` 审计，随时使用 `yunqiagent mem restore <id>` 恢复；人格变更随时可通过 `yunqiagent persona history` 与 `yunqiagent persona rollback` 回滚。

---

## 六、提交记录（`feat/partner-evolution`）

- `bb5084c` `feat(db): 028 伙伴级迁移——记忆生命周期审计、默契状态、作息画像与多端投递队列（纯追加）`
- `22f9e52` `feat(memory,core,llm): 记忆代谢与语境精筛、ask_user 澄清、人格安全回滚与多模态视觉桥接`
- `f0a6b5c` `feat(actor,life): 伙伴三层记忆合流、读空气与默契演化、睡眠整理、作息打扰模型、多端路由与伙伴感评测集`
- `363b4dd` `feat(cli): 全链路伙伴运行时接实、远程分级授权、统一 HTTP+WS 跨端网关与审计回滚 CLI`
- 后续文档提交：`docs: 更新能力缺口清单并交付伙伴级全量升级验收报告`
