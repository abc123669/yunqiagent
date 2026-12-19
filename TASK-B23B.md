# B23-B · 小云「可选发送」（prompt + main.rs）

## 背景
云栖要求：小云（yunqiagent 3.0）**收到问题不强制回文本**；它可以用「调用工具」来回应
（例：用 `notify` 把结果发过去），此时**不必再另发一段文本复述**。
约定：模型若已经用工具送达结果，最终回复只输出一个 `∅`（单独一行、仅此一个符号）。

## 工作目录
`~/ytask-B`（git worktree，分支 `feat/b23-b`，基线 `feat/v3.0`=4c06cdb）。
**只允许修改**：`crates/yq-core/src/prompt/**` 与 `crates/yq-cli/src/main.rs`。其他文件不碰。

## 现状（已核实）
- 提示词在 `crates/yq-core/src/prompt/`（固定区 + 动态区）。固定区前缀 `0..=12` 字节不得改动。
- `main.rs` 约 L5556：
  ```rust
  let bubbles = partner_runtime::format_partner_bubbles(&reply.text, &prep.route, &prep.reading, channel_kind);
  for (b_idx, bubble) in bubbles.iter().enumerate() { ... send_with_ledger(...).await ... }
  ```
- 进度消息（`on_progress`，约 L5447）走另一条路，**不是**回复，别误伤。
- 错误回执（`reply` 为 `Err` 时 `diagnostics::format_qq_error_receipt`，约 L5466-5497）**必须照发**。

## 要做的改动
1. **提示词**：在固定区工具协议声明附近加一条（保持前缀 `0..=12` 字节不变）：
   > 如果你已经通过工具把结果发给了用户（例如用 notify 发送），最终回复请只输出 `∅`（单独一行、仅此一个符号），不要再复述一遍。
2. **`main.rs` 发送前守卫**：在把 `reply.text` 交给 `format_partner_bubbles` 之前判定——
   `reply.text` 去除首尾空白后为空、或等于 `∅` 时，**跳过本次回复发送**（一条 QQ 消息都不发）。
   - 归档入库（`sessions` 表）、历史窗口更新、台账等其他流程**照走**，只是不发送。
   - 进度消息与错误回执**不受影响**。
3. 其他通道（onebot / kenkin）若共用这段逻辑，一并生效；若改动过大，只做 QQ 官方通道并在报告里写明。

## 验收（先红后绿）
1. 先写失败测试：`∅` / 纯空白回复 → 不发送；正常回复 → 照常发送；错误回执 → 仍发送。
2. 实现到测试通过。
3. 门禁全绿：`cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`。
4. 落盘 `V3-B23B-REPORT.md`：改动点、红→绿证据、门禁输出、提交号。
5. **只在本地 commit（`feat/b23-b`），绝不 push。**

## 禁止
- 禁止改固定区前缀 `0..=12` 字节。
- 禁止让错误回执被静默掉（用户明确要求失败要吭声）。
- 禁止改 `crates/yq-cli/src/agent.rs`（另一条并行工作流在用）。
