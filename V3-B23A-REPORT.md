# V3-B23A 交付验收报告 · 小云「过程播报静默」（仅改 `agent.rs`）

- **任务编号**：B23-A
- **分支**：`feat/b23-a`（基线 `feat/v3.0` = `4c06cdb`，仅本地提交，**未 push**）
- **实现提交 SHA**：`e099af20db862cf88d5ef4a303887e100ff62b66`（短 SHA：`e099af2`）
- **工作目录说明**：`~/ytask-A` 目录不存在，本任务在当前已检出 `feat/b23-a`（基线 `4c06cdb`）的 `/home/yunqi/yunqiagent-main` 工作区完成。
- **约束核验**：
  - 代码改动**仅限 `crates/yq-cli/src/agent.rs`**（含内部单测），未触碰 `main.rs` 或任何其他源码文件；
  - `RoundProgress::render(&self, verbose: bool) -> Option<String>` 签名完全不变；
  - 字符串拼装继续沿用 `format_tool_notice`，参数摘要继续走 `summarize_args`（先脱敏再截断），最终输出继续走 `yq_redact::redact_secrets`；
  - 仅在本地 `feat/b23-a` 提交，未执行 `git push`。

---

## 1. 改动点清单（`crates/yq-cli/src/agent.rs`）

1. **新增结构化进度条目 `ToolNote`**（`crates/yq-cli/src/agent.rs`）：
   - `pub struct ToolNote { pub text: String, pub ok: bool }`，明确区分每条进度通知的成功/失败状态，避免按字符串前缀误判。
   - `ToolNote::from_tool(tool, args_summary, ok)`：沿用 `format_tool_notice(tool, args_summary, ok)` 拼装文案，保证既有输出逐字节不变。
   - `ToolNote::error(text)`：用于工具调用格式错误等告警提示（`ok = false`）。
2. **更新 `RoundProgress` 与 `RoundProgress::render(&self, verbose: bool) -> Option<String>`**：
   - `tool_notes` 字段类型由 `Vec<String>` 升级为 `Vec<ToolNote>`（对外调用点均仅调用 `render`，零破坏）。
   - `verbose = false`（默认静默）：仅过滤并逐行输出 `!note.ok` 的失败/格式错误项（`⚠️`），**完全静默成功项（`🔧`）**，不再输出「本轮 N 个工具：」汇总行，不输出思维链；全部成功时返回 `None`。
   - `verbose = true`（`/verbose`）：与旧版逐字节一致——输出脱敏截断后的 `💭` 思维链、单条直接输出或多条带「本轮 N 个工具：」汇总头 + 全量 `🔧`/`⚠️` 通知。
   - 最终拼接结果仍统一经过 `yq_redact::redact_secrets`。
3. **更新两处 `RoundProgress` 构造点**：
   - 工具调用格式错误重试点：`ToolNote::error(format!("⚠️ 工具调用格式错误，正在重试（第 {} 次）", malformed_rounds))`，默认模式下照常输出。
   - 每轮工具执行汇总点：`round_tools: Vec<ToolNote>`，逐条通过 `ToolNote::from_tool(&it.call.tool, &args_summary, !result.is_error)` 写入（`args_summary` 仍来自 `summarize_args`）。
4. **单元测试（`crates/yq-cli/src/agent.rs` 内部 `mod tests`）**：
   - 更新既有 `tool_evidence_and_console_diagnostics_redact_secrets` 使用 `ToolNote::from_tool`。
   - 新增 5 项单测：`round_progress_default_mode_silences_successful_tools`、`round_progress_default_mode_emits_only_failures_without_header`、`round_progress_default_mode_keeps_malformed_retry_warning`、`round_progress_verbose_mode_preserves_full_output`、`round_progress_redacts_secrets_and_summarizes_args_on_failure`。

---

## 2. 先红后绿对照（真实输出）

### 2.1 Red（实现前，在既有 `RoundProgress` 上运行新增测试）

命令：
```bash
cargo test --locked -p yq-cli --bin yunqiagent round_progress_ --no-fail-fast
```

真实输出：
```text
running 5 tests
test agent::tests::round_progress_verbose_mode_preserves_full_output ... ok
test agent::tests::round_progress_default_mode_keeps_malformed_retry_warning ... ok
test agent::tests::round_progress_default_mode_silences_successful_tools ... FAILED
test agent::tests::round_progress_redacts_secrets_and_summarizes_args_on_failure ... ok
test agent::tests::round_progress_default_mode_emits_only_failures_without_header ... FAILED

failures:

---- agent::tests::round_progress_default_mode_silences_successful_tools stdout ----

thread 'agent::tests::round_progress_default_mode_silences_successful_tools' panicked at crates/yq-cli/src/agent.rs:5780:9:
assertion `left == right` failed: 默认模式下单个成功工具不应产生任何通知
  left: Some("🔧 read（/tmp/a.txt）")
 right: None

---- agent::tests::round_progress_default_mode_emits_only_failures_without_header stdout ----

thread 'agent::tests::round_progress_default_mode_emits_only_failures_without_header' panicked at crates/yq-cli/src/agent.rs:5823:9:
assertion `left == right` failed
  left: "本轮 4 个工具：\n🔧 read（/tmp/a.txt）\n⚠️ bash（false）\n🔧 edit（/tmp/b.txt）\n⚠️ write（/root/denied）"
 right: "⚠️ bash（false）\n⚠️ write（/root/denied）"

failures:
    agent::tests::round_progress_default_mode_emits_only_failures_without_header
    agent::tests::round_progress_default_mode_silences_successful_tools

test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 353 filtered out; finished in 0.00s
```

### 2.2 Green（实现 `ToolNote` 与静默 `render` 后，同组测试全绿）

命令：
```bash
cargo test --locked -p yq-cli --bin yunqiagent round_progress_ --no-fail-fast
```

真实输出：
```text
running 5 tests
test agent::tests::round_progress_default_mode_silences_successful_tools ... ok
test agent::tests::round_progress_default_mode_keeps_malformed_retry_warning ... ok
test agent::tests::round_progress_default_mode_emits_only_failures_without_header ... ok
test agent::tests::round_progress_redacts_secrets_and_summarizes_args_on_failure ... ok
test agent::tests::round_progress_verbose_mode_preserves_full_output ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 353 filtered out; finished in 0.00s
```

---

## 3. 三道门禁真实输出

| 门禁 | 执行命令 | 真实结果 |
| --- | --- | --- |
| 格式检查 | `cargo fmt --check` | **PASS**（exit 0） |
| 静态检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS**（exit 0，0 warnings） |
| 全仓测试 | `cargo test --workspace --locked` | **PASS**（exit 0，**1397 passed / 0 failed / 41 ignored**；相对 B22 基线 1392 passed 新增 +5 项通过用例，0 回归） |

---

## 4. 提交记录

- 代码提交：`e099af20db862cf88d5ef4a303887e100ff62b66`（`feat,test(cli): silence successful tool progress notices by default (B23-A)`，仅改动 `crates/yq-cli/src/agent.rs`，`+175 / -15`）
- 报告提交：紧随其后于本地分支 `feat/b23-a` 提交 `V3-B23A-REPORT.md`（未 push）。
