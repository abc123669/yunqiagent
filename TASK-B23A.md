# B23-A · 小云「过程播报静默」（只改 agent.rs）

## 背景
云栖要求：小云（yunqiagent 3.0）调用工具时**不要播报**「🔧 调用了 XX」这类过程消息；
默认只在**失败/出错**时才提示。`/verbose` 保持全量播报。

## 工作目录
`~/ytask-A`（git worktree，分支 `feat/b23-a`，基线 `feat/v3.0`=4c06cdb）。
**只允许修改 `crates/yq-cli/src/agent.rs`**（含其内部测试）。其他文件一律不碰。

## 现状（已核实）
- `RoundProgress { reasoning: Option<String>, tool_notes: Vec<String> }`（约 L349）
- `RoundProgress::render(&self, verbose: bool) -> Option<String>`（约 L360）
  - `verbose=false`：只输出 `tool_notes`；`true`：先 `💭 reasoning` 再 `tool_notes`。
  - 多条时前缀「本轮 N 个工具：」。
- `format_tool_notice(tool, args_summary, ok) -> String`（约 L3306）：`🔧` 成功 / `⚠️` 失败。
- 构造点：约 L1794（工具调用格式错误，⚠️）、约 L2166（每轮工具，🔧/⚠️ 混合）。

## 要做的改动
1. 让 `RoundProgress` 能区分每条通知的**成功/失败**（例如把 `tool_notes: Vec<String>` 换成
   携带 `ok` 的结构；字符串拼装仍用 `format_tool_notice`，保持既有输出逐字节不变）。
2. `render(verbose=false)`（默认）：
   - **只输出失败项（⚠️）**；成功的 🔧 一律不输出。
   - 「本轮 N 个工具：」这行**不要**再出现（默认静默，失败项直接逐行输出）。
   - 格式错误提示（⚠️ 那条）照常输出。
3. `render(verbose=true)`：**行为与现在完全一致**（成功+失败+思维链全量，含「本轮 N 个工具：」）。
4. **不得改动 `render` 的签名**，不得改 `main.rs`（另一条并行工作流在用）。

## 约束
- 参数摘要仍走 `summarize_args`（先脱敏再截断），不得输出完整参数。
- 输出前仍走 `yq_redact::redact_secrets`。
- 中文注释风格与现有一致。

## 验收（先红后绿）
1. 先写失败测试：默认模式下成功工具不产生任何通知、失败工具产生 ⚠️；verbose 模式两者都有。
2. 实现到测试通过。
3. 门禁全绿：
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo test --workspace --locked`
4. 落盘 `V3-B23A-REPORT.md`：改动点、红→绿证据、门禁输出、提交号。
5. **只在本地 commit（`feat/b23-a`），绝不 push。**

## 禁止
- 禁止输出成功工具通知（默认模式）。
- 禁止改 `render` 签名 / `main.rs` / 其他文件。
- 禁止 `// 在此省略`。
