# V3-B22 交付验收报告 · 主动通知工具（`notify`）与 QQ 官方渠道受控接线

- **任务编号**：B22
- **分支**：`feat/v3.0`（仅本地提交，**未 push**）
- **实现提交 SHA**：`fbb92429d2c0a1116e15555af9398e8d26256080`（短 SHA：`fbb9242`）
- **真机验证状态**：**真机验证未完成**（详见 §5，交主控在树莓派与真实 QQ 账号侧接管完成）
- **红线核验**：
  - 未触碰生产配置 `~/.yunqiagent/config.toml`、生产数据库容器及 `~/.yunqiagent/` 下任何文件；
  - 仅在本地 `feat/v3.0` 提交，未执行 `git push`；
  - 未修改协议字段语义、命令解析逻辑或数据库 schema（本批**无任何迁移**）；
  - 动手前已核验 tracked 工作区干净；
  - 仅 QQ 官方渠道（`serve-official`）接线，OneBot / Kenkin 路径完全未接入、行为不变。

---

## 1. 改动文件清单

| 文件 | 改动摘要 |
| --- | --- |
| `crates/yq-core/Cargo.toml` | 新增工作区内部依赖 `yq-redact = { workspace = true }`，供 `NotifyTool` 发送前统一脱敏。 |
| `Cargo.lock` | 同步 `yq-core` 对内部 crate `yq-redact` 的依赖声明（零外部依赖新增）。 |
| `crates/yq-core/src/tools/notify.rs` | 新增 `NotifyTool`（工具名 `notify`）、`NotifyTarget`、`NotifyRequest`、`NotifyReceipt`、`NotifyFn`、`noop_notifier()`、`NOTIFY_SCHEMA`、`NOTIFY_DESCRIPTION`；内置单会话滑窗频控（默认 60 秒最多 4 条）、`yq_redact::redact_secrets` 脱敏、任意接收者参数拦截（拒绝 `openid`/`user_openid`/`group_openid`/`user_id`/`group_id`/`target_id`/`recipient`）、结构化 `tracing::info!` 审计与 6 项单元测试。 |
| `crates/yq-core/src/tools/mod.rs` | 导出 `pub mod notify;`；**未改动**固定区 `0..=12` 工具注册表与 `render_for_prefix*` 渲染字节。 |
| `crates/yq-core/src/ops.rs` | `audit_target()` 补充 `"notify" => args.get("text")`，使 `op_audit.target` 记录脱敏限长后的通知摘要。 |
| `crates/yq-cli/src/notify.rs` | `Notifier::send_once` 透传 QQ 返回的 `Option<String>` 消息 ID；新增受控工具出口 `Notifier::send_tool_notification()`（复用 `build_official_bodies` 分片/Markdown 开关与 3 次退避重试，并尽力写入 `delivery_ledger` 台账）；新增 `should_register_official_notify()` 权限门禁与 `OfficialNotifyWire`（记录会话 240s 内最新入站 `msg_id` 以复用被动回复窗口，过期/缺失时回退纯主动推送）及 2 项单元测试。 |
| `crates/yq-cli/src/agent.rs` | `Agent` 新增 `dynamic_tools` 字段与 `render_dynamic_tools_context()`，在动态区尾部（`merged_context`，固定区字节零变化）注入经 `append_tool` 挂载的渠道专属工具声明（原生 function-calling 与文本协议均可见）；新增 `has_tool()` 与测试用 `tool_names()`。 |
| `crates/yq-cli/src/main.rs` | `SessionStore` 新增 `official_notify: Option<OfficialNotifyWire>` 与 `with_official_notify()`；`agent_for()` 仅在 QQ 官方授权私聊（`AdminReadonly` / `TrustedOwner`）动态区挂载 `NotifyTool`；`cmd_serve_official` 装配 `OfficialNotifyWire` 并在收到消息时登记 `record_incoming_msg_id`；新增接线权限门禁单测（覆盖 Guest / 群聊 / AdminReadonly / TrustedOwner / 非官方渠道隔离）。 |
| `crates/yq-cli/tests/v3_notify_tool_b22_guard.rs` | 新增 B22 回归守门集成测试（3 项），用于先红后绿验证与长期防回归。 |

---

## 2. 设计要点与安全/防滥用策略

1. **工具名与入参 Schema（`notify`）**：
   - `text`（必填 string，非空）：通知正文；
   - `target`（可选 string，枚举 `["user", "group"]`，默认 `"user"`）；
   - `markdown`（可选 bool，省略则跟随服务端 `[qq_official].markdown` 配置）；
   - **绝不接受任意 openid / 群号**：schema 中无任何接收者 ID 字段，且 `execute` 内部额外显式拒绝 `openid` / `user_openid` / `group_openid` / `user_id` / `group_id` / `target_id` / `recipient` 参数。
2. **固定区 / 动态区顺序**：
   - `ToolRegistry` 固定区 `0..=12`（`read .. timezone`）顺序与 `render_for_prefix*` 输出逐字节不变（KV-cache 零失效）；
   - `notify` 通过 `Agent::append_tool` 挂载在当前授权会话末尾（动态区），同时更新 `native_tools` 与动态区上下文 `[动态渠道工具（仅当前授权会话可用）]`。
3. **权限门禁与群聊策略（理由说明）**：
   - `Guest` 会话：**不注册**，仍保持 `restrict_remote_tools()` 4 工具最小面（`memory / todo / ask_user / timezone`）；
   - `AdminReadonly` 与 `TrustedOwner` 的 QQ 官方私聊（`qqc2c:<user_openid>`）：**注册** `notify`；
   - **群聊会话（`qqgroup:*`）默认不注册**，理由如下：
     1. 多人群聊中任意成员均可 `@bot` 输入内容，存在提示词注入诱发模型向全群主动发消息/刷屏的风险；
     2. 与 `crates/yq-cli/src/remote_auth.rs`「群聊永不自动提权（始终落入 `Guest`）」及 `onebot_recall`「群聊永不暴露」的安全基线保持一致；
     3. QQ 官方群主动推送受严格群频控限制，限制在本人/管理员私聊可避免群通道配额被误耗。
   - 若在私聊会话中模型显式传入 `target="group"`，回调层直接返回明确错误并拒绝发送。
4. **防滥用与发送安全**：
   - **频次限制**：`NotifyTool` 按每会话独立实例维护 60 秒滑窗，默认每分钟最多 **4 条**（`DEFAULT_MAX_PER_MINUTE = 4`），超限直接返回友好错误且不调用底层发送回调；
   - **内容脱敏**：发送前在 `NotifyTool::execute` 与 `Notifier::send_tool_notification` 双重经过 `yq_redact::redact_secrets`，错误回执同样脱敏；
   - **长度与分片**：完全复用 `crates/yq-cli/src/notify.rs::build_official_bodies`（含 Markdown 开关、表格适配、语法安全分片与纯文本降级），未另写发送/分片层；
   - **可核验回执**：返回目标、分片数、格式、`msg_seq` 及 QQ 官方返回的真实 `message_id`。
5. **审计通道说明（双通道落盘 + 投递台账）**：
   - **数据库 `op_audit` 通道**：`Agent::audit_tool_call` 在每次工具执行后自动落库 `op_audit`（`op_type = "notify"`、`target = 脱敏限长正文摘要`、`outcome = "ok" | "error"`、`error_summary`）；
   - **结构化日志通道**：`NotifyTool::execute` 每次调用均输出 `tracing::info!`（含 `session`、`target`、`chunks`、`seqs`、`message_ids`、`markdown_used`、`outcome`）；
   - **投递台账 `delivery_ledger`**：`Notifier::send_tool_notification` 在发送每片前后尽力写入 `delivery_ledger`（`pending` → `attempting` → `delivered` / `failed`），便于生产库按 `chat_key` / `state` 核验真实投递记录。

---

## 3. 先红后绿对照（真实输出）

### 3.1 Red（实现前，旧代码上真实失败）

命令：
```bash
cargo test --locked -p yq-cli --test v3_notify_tool_b22_guard --no-fail-fast
```

真实输出：
```text
running 3 tests
test b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit ... FAILED
test b22_guard_cli_notifier_exposes_checked_tool_exit_reusing_build_official_bodies ... FAILED
test b22_guard_serve_official_wires_notify_in_dynamic_zone_only ... FAILED

failures:

---- b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit stdout ----
thread 'b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit' panicked at crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:34:5:
必须存在 crates/yq-core/src/tools/notify.rs 实现主动通知工具

---- b22_guard_cli_notifier_exposes_checked_tool_exit_reusing_build_official_bodies stdout ----
thread 'b22_guard_cli_notifier_exposes_checked_tool_exit_reusing_build_official_bodies' panicked at crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:83:9:
crates/yq-cli/src/notify.rs 缺少受控工具出口 `pub struct OfficialNotifyWire`

---- b22_guard_serve_official_wires_notify_in_dynamic_zone_only stdout ----
thread 'b22_guard_serve_official_wires_notify_in_dynamic_zone_only' panicked at crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:100:9:
crates/yq-cli/src/main.rs 缺少 serve-official 主动通知接线 `official_notify:`

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

### 3.2 Green（实现后，同组守门测试全绿）

命令：
```bash
cargo test --locked -p yq-cli --test v3_notify_tool_b22_guard --no-fail-fast
```

真实输出：
```text
running 3 tests
test b22_guard_cli_notifier_exposes_checked_tool_exit_reusing_build_official_bodies ... ok
test b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit ... ok
test b22_guard_serve_official_wires_notify_in_dynamic_zone_only ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

---

## 4. 三道门禁真实数字

| 门禁 | 执行命令 | 真实结果 |
| --- | --- | --- |
| 格式检查 | `cargo fmt --check` | **PASS**（exit 0） |
| 静态检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS**（exit 0，0 warnings） |
| 全仓测试 | `cargo test --workspace --locked` | **PASS**（**1392 passed / 0 failed / 41 ignored**；相对基线 1380 passed / 0 failed / 41 ignored **新增 +12 项通过用例**，0 回归） |

新增 12 项用例明细：
- `yq-core`（6 项）：`notify_schema_is_valid_json_and_forbids_arbitrary_openid`、`notify_invokes_callback_and_returns_verifiable_receipt`、`notify_handles_callback_failure_and_unwired_mode`、`notify_enforces_per_session_rate_limit_and_recovers_after_window`、`notify_redacts_secrets_before_invoking_sender`、`notify_rejects_empty_text_invalid_args_and_arbitrary_recipient_fields`；
- `yq-cli` 单测（3 项）：`notify::tests::official_notify_gate_allows_only_authorized_c2c_sessions`、`notify::tests::official_notify_wire_records_fresh_msg_id_and_rejects_group_target_in_c2c`、`hub_cli_tests::official_notify_wiring_gates_guest_group_admin_and_trusted_sessions`；
- `yq-cli` 集成守门（3 项）：`v3_notify_tool_b22_guard`。

---

## 5. 真机上线验证状态

**状态：真机验证未完成（交主控接管）**

**未完成原因（如实说明）**：
1. 本次任务在构建主机 `yunqi`（`Linux x86_64`）上执行，本机不存在树莓派同步/部署脚本路径 `/mnt/kingston-data/yunqi-guardian/scripts/sync_from_mc99.sh` 与 `reverify_v3.sh`，也无树莓派在线服务重启权限；
2. 遵循红线未触碰 `~/.yunqiagent/` 与生产数据库容器，且当前无 QQ 客户端通道向云栖 bot（`1905278430`）发送真实私聊消息获取真实 QQ `message_id` / 生产库 `delivery_ledger` 记录。

**主控接管真机验证清单**：
1. 在树莓派执行：
   - `/mnt/kingston-data/yunqi-guardian/scripts/sync_from_mc99.sh`
   - `reverify_v3.sh`（确认构建、装机、migrate、重启、E2E 输出 `passed=10`）；
2. 确认测试账号的 QQ 官方 `user_openid` 已配置在 `~/.yunqiagent/config.toml` 的 `[remote_auth].admin_users` 或环境变量 `YQ_TRUSTED_OFFICIAL_OPENID` 中（否则会被门禁判定为 `Guest` 而屏蔽 `notify` 工具）；
3. 用授权测试账号给云栖 bot（`1905278430`）发送私聊消息，例如：
   > 请调用 `notify` 工具主动给我发一条内容为 `B22 主动通知真机验收 OK` 的消息，并把工具返回的完整回执告诉我。
4. 核验三处真实证据（满足任一真实回执即可确认通过）：
   - 聊天窗口收到 bot 经 `notify` 发出的独立消息 + 模型回复里引用的真实 `message_id=...`；
   - 生产库 `delivery_ledger` 中对应 `chat_key = 'qqc2c:<openid>'`、`content LIKE '%B22 主动通知真机验收 OK%'`、`state = 'delivered'` 的记录；
   - 生产库 `op_audit` 中 `op_type = 'notify'`、`outcome = 'ok'` 的审计记录与服务日志中 `主动通知工具发送成功` 条目。

---

## 6. 观察（只记不做）

1. **QQ 官方主动推送月配额与被动回复窗口**：QQ 官方 Bot API v2 对无 `msg_id` 的纯主动推送（C2C/群）有较严格的频控/月配额，而带有 5 分钟内有效 `msg_id` + 递增 `msg_seq` 的被动回复通道成功率高得多。本次 `OfficialNotifyWire` 在 240 秒窗口内自动复用该会话最新入站 `msg_id`（并共用全局 `msg_seq_counter` 防 `40054005` 冲突），超过窗口或冷启动则自动回退纯主动推送。若后续需要后台异步任务（超过 5 分钟后）通过 `notify` 推送，可考虑在文档中注明 QQ 开放平台主动推送配额上限。
2. **后台定时/心迹任务复用 `NotifyTool`**：当前 `life` 循环仍使用 `LifeNotifier::Official` 独立发送路径；若未来希望让后台自主思考回合也能按需调用 `notify` 自主决定「发或不发」，可在后续批次将 `NotifyTool` 注入后台心迹 Agent（本次未改动 `yq-life`）。
3. **OneBot / Kenkin 路径扩展**：本次严格按范围只接了 `serve-official`。后续若需在 OneBot / Kenkin 同样开放 `notify`，只需各自实现一个 `NotifyFn` 并通过 `SessionStore` 注入，无需改动 `yq-core::tools::notify`。
4. **文档台账同步**：`docs/upgrade-ledger.md` 与 `docs/stage3-acceptance.md` 中关于「独立通知工具待实现」的旧状态说明建议在真机验证闭环后统一更新（本次严格不越界，未顺手改动）。
