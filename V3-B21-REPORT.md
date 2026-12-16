# V3-B21 交付验收报告 · QQ 官方网关富文本直发 + 系统消息格式统一

- **任务编号**：B21
- **分支**：`feat/v3.0`（仅本地提交，未 push）
- **红线核验**：
  - 未触碰生产配置 `~/.yunqiagent/config.toml`、生产数据库容器、任何运行中二进制与在线服务；
  - 未修改协议字段语义、命令解析逻辑、数据库 schema 或 `yq-plugin`（MC 菜单保持纯文字）；
  - OneBot11 发送路径（`format_reply` / `Action::send_*_msg`）行为完全保持不变。

---

## 1. 改动清单

### A. QQ 官方渠道富文本直发（API v2 `msg_type = 2`）

| 文件 | 改动摘要 |
| --- | --- |
| `crates/yq-qqofficial/src/api.rs` | 新增 `MSG_TYPE_TEXT`、`MSG_TYPE_MARKDOWN`、`MarkdownBody`；扩展 `SendMessageBody`（新增 `msg_type: Option<u8>` 与 `markdown: Option<MarkdownBody>`，均 `skip_serializing_if = "Option::is_none"`）；新增 `SendMessageBody::markdown()`（主动）与 `SendMessageBody::reply_markdown()`（被动）；**既有 `text()` / `reply()` 行为与 JSON 序列化逐字节不变**。 |
| `crates/yq-qqofficial/src/config.rs` | `OfficialConfig` 新增 `pub markdown: bool`（默认 `true`）及 `.with_markdown(bool)`。 |
| `crates/yq-qqofficial/src/lib.rs` | 重导出 `MSG_TYPE_MARKDOWN`、`MSG_TYPE_TEXT`、`MarkdownBody`、`SendMessageBody`。 |
| `crates/yq-qq/src/markdown.rs` | 保留 `markdown_to_plain()` 不变；新增 `adapt_markdown_for_qq()`（保留全部 QQ 支持的原生 Markdown 语法，仅将代码块外的 GFM 表格通过既有 `render_table()` 适配为缩进列表）与 `needs_markdown()`（区分富文本与纯文本/结构化系统消息）。 |
| `crates/yq-qq/src/format.rs` | 保留既有 OneBot/纯文本分片函数不变；新增 `MARKDOWN_CONTINUATION_PREFIX`（`"（续）\n\n"`）、`PreparedOfficialMessage`、`split_markdown_safe()` 与 `prepare_official_message()`。 |
| `crates/yq-qq/src/lib.rs` | 重导出 `adapt_markdown_for_qq`、`needs_markdown`、`MARKDOWN_CONTINUATION_PREFIX`、`PreparedOfficialMessage`、`prepare_official_message`、`split_markdown_safe`。 |
| `crates/yq-cli/src/config.rs` | `QqOfficialConfig` 新增 `#[serde(default = "default_qq_official_markdown")] pub markdown: bool`（默认 `true`），`app_id` / `client_secret` 补 `#[serde(default)]`；`AppConfig::qq_official` 增加 `#[serde(default, alias = "qqofficial")]` 同时支持既有 `[qq_official]` 与 `[qqofficial]` 配置段名；`to_official()` 透传 `.with_markdown(self.markdown)`。 |
| `crates/yq-cli/src/notify.rs` | 新增共享出站构造函数 `build_official_bodies()`，统一收敛开关判断、表格适配、语法安全分片以及被动（`reply_markdown` / `reply`）与主动（`markdown` / `text`）请求体构造；`Notifier` 新增 `markdown: bool` 字段与 `.with_markdown(bool)` 并切换至 `build_official_bodies()`。 |
| `crates/yq-cli/src/life_cli.rs` | `LifeNotifier::Official` 新增 `markdown: bool` 字段，主动 C2C 推送经 `build_official_bodies()` 支持 Markdown 直发（并保持既有多片失败语义，保留 `send_parts` 签名兼容）。 |
| `crates/yq-cli/src/main.rs` | `cmd_serve_official` 全量接线 `markdown_enabled`（包含 `send_with_ledger` 模型主回复、孤儿台账补发、实时进度流、斜杠命令回复、`/stop` 回执、过载/会话繁忙/异常兜底、`Notifier` 与 `LifeNotifier::Official`）；环境变量凭据路径同样继承 `[qq_official].markdown`。 |
| `docs/first-usable.md` | 补充 `[qq_official]`（兼容 `[qqofficial]`）的 `markdown = true` 开关说明。 |

### B. 系统消息格式统一（原创 `✦ ◆ ◇ · ─` 结构化风格，零 emoji）

| 文件 | 改动摘要 |
| --- | --- |
| `crates/yq-cli/src/agent.rs` | 新增 `Agent::provider(&self) -> Option<String>`（优先返回 `provider_id`，未配置时从 `base_url` 安全剥离凭据提取 host），为 `/new`、`/model` 提供动态提供方字段。 |
| `crates/yq-qq/src/commands.rs` | 统一全部系统文案为 `✦` 标题行 / `◆` 字段行 / `◇` 提示行 / `·` 明细行 / `─` 分隔（零 emoji）：`new_conversation_text(model, provider)`、`model_text(model, provider)`、`model_switched_text(model, provider)`、`model_switch_failed_text`、`unknown_command_text`、`compress_empty_text`、`compress_done_text`、`compress_failed_text`、`verbose_state_text`、`verbose_on_text`、`verbose_off_text`、`help_text`、`help_text_full`、`format_usage`、`COMPRESS_PLACEHOLDER`。REPL 与 Serve 均调用同一来源。 |
| `crates/yq-cli/src/main.rs` | 统一 `OVERLOAD_TEXT`、`SESSION_BUSY_TEXT`、`stop_rollback_notice`、`ReplIntent::VerboseUnsupported`、内部错误提示及 `/confirm` `/request-write` 确认门禁通知（保留 `"已核销确认码"` / `"未列入"` / `"CFM-"` 等既有验收关键字，移除全部 emoji）。 |
| `crates/yq-cli/src/notify.rs` | `Notifier::error` 与 `Notifier::warn` 统一为 `✦ 执行出错` / `✦ 运行提醒` 结构化文案，移除 `⚠️`。 |
| `crates/yq-cli/tests/v3_qq_markdown_and_sysmsg_b21_guard.rs` | 新增 B21 专项回归守门测试（含 Red→Green 实证）。 |

---

## 2. 语法安全分片与降级策略说明

`yq_qq::split_markdown_safe(input, max_chars)` 设计如下：
1. **未超限**：总字符数 `<= max_chars` 时原样单片返回。
2. **原子块解析**：按空行将正文拆分为顶层段落，同时将围栏代码块（```` ``` ```` / `~~~`）视为**不可拆分的原子块**（即使代码块内部包含空行也不拆分）。
3. **续片语法保护**：多片发送时，第 2 片起统一前置独立段落 `"（续）\n\n"`（5 字符）并在装箱阶段提前扣减预算，防止直接拼接 `（续）## 标题` 或 `（续）- 列表` 破坏 Markdown 块级语法。
4. **单块超限处理**：
   - 若超限块为非围栏多行块（如超长列表），仅当每一行均不超过续片预算且单行内联语法（`` ` ``、`**`、`~~`、`[]`）配平时按行边界切分；
   - 若超限块为**围栏代码块**或**单行超限富文本**（无法在不破坏 Markdown 语法的前提下切分），`split_markdown_safe` 返回 `None`，`prepare_official_message` 整体降级为 `markdown_to_plain` + `format_reply_with_limit` 并以纯文本发送（`is_markdown = false`），杜绝截断语法造成客户端乱码。

---

## 3. 配置开关说明

在 `~/.yunqiagent/config.toml` 中支持以下配置（同时兼容 `[qq_official]` 与 `[qqofficial]` 段名）：

```toml
[qq_official]
app_id = "..."
client_secret = "..."
sandbox = false
markdown = true   # 默认 true；设为 false 时完全回退旧的纯文本降级路径（markdown_to_plain）
```

向后兼容行为：
- 老配置文件完全缺少 `[qq_official]` 段或仅配了 `app_id`/`client_secret` 而无 `markdown` 字段时，均正常反序列化且 `markdown` 默认为 `true`；
- 设为 `markdown = false` 时，无论凭据来自配置文件还是环境变量，全部 QQ 官方出站路径（被动回复、主动推送、进度汇报、错误上报、Life 分享）均完全走旧的纯文本降级路径（不携带 `msg_type` 与 `markdown` 字段）。

---

## 4. Red / Green 实证

### 4.1 Red（实现前，守门测试在旧代码上真实失败）

命令：
```bash
cargo test --locked -p yq-cli --test v3_qq_markdown_and_sysmsg_b21_guard --no-fail-fast
```

真实输出（节选）：
```text
running 4 tests
test b21_guard_system_messages_follow_structured_style_no_emoji ... FAILED
test b21_guard_send_message_body_supports_markdown_msg_type_2 ... FAILED
test b21_guard_qq_markdown_direct_send_and_syntax_safe_chunking ... FAILED
test b21_guard_config_supports_qqofficial_markdown_switch ... FAILED

---- b21_guard_system_messages_follow_structured_style_no_emoji stdout ----
/usage 必须以 `✦ 本会话用量` 开头，实际:
本会话用量（模型 LongCat-2.5）：
· 输入 token：1000
· 输出 token：500
· 合计：1500
· 对话轮数：5
· 平均每轮：300

---- b21_guard_send_message_body_supports_markdown_msg_type_2 stdout ----
crates/yq-qqofficial/src/api.rs 缺少 Markdown 直发支持 `pub msg_type: Option<u8>`

---- b21_guard_qq_markdown_direct_send_and_syntax_safe_chunking stdout ----
crates/yq-qq/src/markdown.rs 缺少 QQ 富文本适配函数 `pub fn adapt_markdown_for_qq(`

---- b21_guard_config_supports_qqofficial_markdown_switch stdout ----
QqOfficialConfig 必须新增 markdown 开关字段

test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out
```

### 4.2 Green（实现后，同组守门测试全绿）

命令：
```bash
cargo test --locked -p yq-cli --test v3_qq_markdown_and_sysmsg_b21_guard --no-fail-fast
```

真实输出：
```text
running 4 tests
test b21_guard_system_messages_follow_structured_style_no_emoji ... ok
test b21_guard_send_message_body_supports_markdown_msg_type_2 ... ok
test b21_guard_config_supports_qqofficial_markdown_switch ... ok
test b21_guard_qq_markdown_direct_send_and_syntax_safe_chunking ... ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

---

## 5. 三道门禁实证

| 门禁 | 命令 | 结果 |
| --- | --- | --- |
| 格式检查 | `cargo fmt --check` | **PASS**（exit 0） |
| 静态检查 | `cargo clippy --locked --workspace --all-targets -- -D warnings` | **PASS**（exit 0，0 warnings） |
| 全仓测试 | `cargo test --locked --workspace --no-fail-fast` | **PASS**（**1380 passed / 0 failed / 41 ignored**，相对基线 1362 passed 新增 **+18** 项通过用例，0 回归） |

---

## 6. 超出范围仅记录不实施项

1. **`yq-actor` 闲聊气泡去格式化（`rhythm::deformat_for_chat`）**：日常闲聊（`Track::Actor` 且非结构化产物）在进入 `send_with_ledger` 前会经 `partner_runtime::format_partner_bubbles` → `yq_actor::split_into_bubbles` 拆分气泡，而任务型输出与结构化产物（代码块/列表/报告等）直接原样透传至 QQ 官方 Markdown 直发路径。本项属于伙伴演化层策略，超出 B21 范围，本次未改动。
2. **其他独立模块的零散提示文案**（如 `yq-qq/src/sanitize.rs`、`yq-cli/src/diagnostics.rs`、`yq-cli/src/onebot_recall.rs` 与 CLI 启动控制台日志）：不在 B21 §3B 指定范围内，本次保持原样，如需后续可单独排期统一。
3. **QQ 官方真号线上联调验证**：遵守红线未触碰生产配置与在线服务；API v2 序列化体结构与端到端出站组装已通过离线单测与守门测试验证，后续在测试 AppID 环境可直接复核实际客户端渲染效果。

---

## 7. 风险与回退方式

- **潜在风险**：
  1. 若个别 QQ 客户端版本或群权限策略对 `msg_type = 2` 存在异常限制，只需在 `~/.yunqiagent/config.toml` 的 `[qq_official]` 段设置 `markdown = false` 并重启即可**零代码回退**到旧的纯文本降级路径；
  2. 超长单段 Markdown 或超大围栏代码块会触发整体降级纯文本分片（行为与旧版一致，不丢字、不破语法）。
- **代码级回退**：
  - 所有改动收敛在本地 `feat/v3.0` 单个提交中，执行 `git revert <commit_sha>` 或 `git reset --hard HEAD~1` 即可完整无损回退。
