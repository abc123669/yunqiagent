# B21 · QQ 官方网关富文本直发 + 系统消息格式统一

## 0. 红线（先读，违反即失败）

- 不碰生产配置 `~/.yunqiagent/config.toml`、生产数据库容器、任何运行中的二进制与在线服务。
- 只在本地 `feat/v3.0` 提交，**绝不 push**。
- 不改协议字段语义、不改命令解析逻辑、不改数据库 schema、不动 MC 相关（yq-plugin 的菜单仍纯文字）。
- 动手前确认工作区干净（`git status`），保证可回退。
- 只记录不实施：任何超出下面范围的东西，写进报告，不要顺手改。

## 1. 目标（用户原话）

> 「优化一下 yunqiagent 的 QQ 网关的富文本处理，不要乱改，富文本直接发，再优化一下系统消息的格式比如现在是
> 已开启新对话。之前的上下文已清空。
> 可以参考 Hermes ✨ 会话已重置！重新开始。◆ 模型：… ◆ 提供方：… ✦ 提示：…
> 这种，但不要照抄，所有系统消息都改一下」

一句话：**模型回复不再降级成纯文本符号，直接以 Markdown 富文本发给 QQ；同时把全部系统消息改成结构化、信息密度高的统一风格。**

## 2. 调研事实（已由主代理确认，可直接采用）

1. 现状：`crates/yq-qq/src/markdown.rs::markdown_to_plain()` 把模型输出**降级为纯文本**（去粗体/标题标记、表格转缩进列表、链接降级为 `文字 (url)`）。调用点集中在 `crates/yq-cli/src/main.rs`（约 10 处）、`crates/yq-cli/src/notify.rs`、`crates/yq-cli/src/life_cli.rs`。
2. **QQ 官方机器人 API v2 支持 Markdown**：`msg_type=2` + `markdown.content`；**单聊、群聊均支持发送**（2026-04-23 起全量开放，无需申请模板）。文档：https://bot.qq.com/wiki/develop/api-v2/server-inter/message/type/markdown.html 与「发送单聊/群聊消息」接口页。
3. 但当前 `crates/yq-qqofficial/src/api.rs` 的 `SendMessageBody` **只有** `content/media/msg_id/msg_seq`，没有 `msg_type`/`markdown` 字段 → 必须扩展（向后兼容，老构造函数行为不变）。
4. **QQ Markdown 不支持表格**（官方支持：标题、加粗、斜体、删除线、链接、图片、有序/无序列表、引用、分割线）。→ 表格仍走现有 `render_table()` 适配成缩进列表，不要直发竖杠。
5. 系统文案的**唯一来源**是 `crates/yq-qq/src/commands.rs` 的 `*_text()` 系列（REPL 与 Serve 共享）——这是正确收口点；`main.rs` 里另有若干系统提示（`OVERLOAD_TEXT`、`/stop` 回执、通知等）需一并统一。

## 3. 范围（只做这些，多做即越界）

### A. 富文本直发（QQ 官方渠道）

- 扩展 `SendMessageBody`：新增 `msg_type`（Option）与 `markdown`（Option），并新增构造函数（如 `markdown()` / `reply_markdown()`）；**既有 `text()`/`reply()` 行为与序列化必须保持不变**。
- 新增发送路径：当内容需要富文本时，用 `msg_type=2` 直发 **Markdown 原文**（不再调用 `markdown_to_plain`）。
- 表格：保留 `render_table` 的缩进列表适配（QQ 不支持表格渲染），在直发前只做这一处必要的格式适配。
- **分片**：`format_reply_with_limit` 的字符分片会切断 Markdown 语法。请设计并实现**语法安全的分片**（建议：按空行段落切分，保证每片语法自洽；单片超限再考虑整体降级为纯文本并在报告说明）。必须有用例覆盖。
- **配置开关**：新增 `[qqofficial] markdown = true`（默认 true）。设为 false 时完全走旧的纯文本降级路径。开关必须真正生效且被测试覆盖。
- OneBot 路径（`yq-qq` 的通用发送）：本次**不动**；若共用函数导致必须改，保持其行为完全不变。
- 被动回复（`msg_id`/`msg_seq`）与主动消息两条路径都要支持 Markdown。

### B. 系统消息格式统一

- 统一风格指南（见 §4），覆盖 `commands.rs` 全部文案：`new_conversation_text`、`model_text`、`model_switched_text`、`model_switch_failed_text`、`unknown_command_text`、`compress_empty_text`、`compress_done_text`、`compress_failed_text`、`verbose_state_text`、`verbose_on_text`、`verbose_off_text`、`help_text`、`help_text_full`、`format_usage`、`COMPRESS_PLACEHOLDER`，以及 `main.rs` 中同类系统提示（`OVERLOAD_TEXT`、`/stop` 回执、各类 notice）。
- 允许为动态字段（模型名、提供方、用量数字等）扩展函数签名，但 **REPL 与 Serve 必须调用同一来源**，并同步更新测试。
- 不要照抄 Hermes 原句与排版；只要「结构化、信息密度高、一眼扫到重点」的效果。

## 4. 系统消息风格指南（原创）

- 结构：`✦` 事件标题行；`◆` 字段行（模型/提供方等）；`·` 明细行。
- 符号只用 `✦ ◆ ◇ · ─`，**禁止 emoji**、禁止花哨装饰线与刷屏。
- 一行一信息点，结论先行，无废话。
- 示例（`/new`，动态字段允许）：

```text
✦ 会话已重置
◆ 模型：LongCat-2.5
◆ 提供方：localgw
◇ 历史已清空，从这条消息重新开始
```

- 示例（`/usage`）：

```text
✦ 本会话用量
◆ 模型：{model}
· 输入 {p} tokens
· 输出 {c} tokens
· 合计 {t} tokens · {rounds} 轮 · 平均每轮 {avg}
```

- `/help` 保持可用性与纯文本可读性（不因风格牺牲可读）。

## 5. 验收（只认真实证，先红后绿）

1. 新增守门测试**先证明旧实现失败**（Red）：例如断言「Markdown 直发时序列化体含 `msg_type=2` 与 `markdown.content` 原文」「`/new` 文案为新风格」。贴真实失败输出。
2. 实现后转绿（Green），贴真实通过输出。
3. 三道门禁（`--locked`）：
   - `cargo fmt --check`
   - `cargo clippy --locked --workspace --all-targets -- -D warnings`
   - `cargo test --locked --workspace --no-fail-fast`（基线 **1362 passed / 0 failed / 41 ignored**，只许增不许减）
4. 向后兼容：旧 `config.toml`（无新字段）解析与行为不变，需有用例。
5. 交付 `V3-B21-REPORT.md`：改动清单、Red/Green 实证、门禁数字、配置开关说明、风险与回退方式。

## 6. 交付物

- 本地 `feat/v3.0` 提交（不 push）
- `V3-B21-REPORT.md`
- 如需，更新 `docs/` 中的渠道说明
