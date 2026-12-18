# V3-B23B 交付验收报告 · 小云「可选发送」（Prompt 静默哨兵 + 通道发送前守卫）

- **任务编号**：B23-B
- **分支**：`feat/b23-b`（基线 `feat/v3.0` = `4c06cdb`，仅本地提交，**未 push**）
- **实现提交 SHA**：`6998de2228e38abc3749b6ac7a69265952ca7236`（短 SHA：`6998de2`）
- **工作目录说明**：启动时 `~/ytask-B` 不存在，当前仓库 `/home/yunqi/yunqiagent-main` 已签出在 `feat/b23-b`（基线 `4c06cdb`），在严格遵守文件白名单前提下原地完成改动与本地提交。
- **红线核验**：
  - 仅修改 `crates/yq-core/src/prompt/mod.rs` 与 `crates/yq-cli/src/main.rs`（以及本报告 `V3-B23B-REPORT.md`），**未触碰** `crates/yq-cli/src/agent.rs` 及任何其他源码/配置/迁移文件；
  - 固定区前缀 `0..=12` 字节（含 `SYSTEM_PROMPT`、`STATIC_RULES` 与完整 `StaticPrefix::build(...)`）逐字节未改动，已加单测锁死；
  - 进度消息（`on_progress`）与错误回执（`diagnostics::format_qq_error_receipt`）完全不受静默守卫影响，失败仍照常发送错误回执；
  - 归档入库（`sessions` 表）、压缩检查点持久化与历史窗口更新（`store.push_history`）均在发送守卫之前完成、照常执行；
  - 仅在本地 `feat/b23-b` 提交，未执行 `git push`。

---

## 1. 改动点

| 文件 | 改动摘要 |
| --- | --- |
| `crates/yq-core/src/prompt/mod.rs` | 1. 在 `STATIC_RULES` 的 `工具调用协议：` 段内新增静默回复约定：`· 如果你已经通过工具把结果发给了用户（例如用 notify 发送），最终回复请只输出 \`∅\`（单独一行、仅此一个符号），不要再复述一遍。`（位于协议段中部，不触碰固定区及常量前 `0..=12` 字节）。<br>2. 新增 2 项单元测试：`static_rules_declares_optional_silent_reply_protocol`（校验规则位于工具调用协议段）与 `static_prefix_leading_0_to_12_bytes_unchanged`（锁死 `SYSTEM_PROMPT`、`STATIC_RULES` 与完整 `StaticPrefix` 的 `0..=12` 字节）。 |
| `crates/yq-cli/src/main.rs` | 1. 新增 `SILENT_REPLY_SENTINEL = "∅"`、`should_skip_reply_send(reply_text)`（`trim()` 后为空串或恰好等于 `"∅"` 时返回 `true`）与 `prepare_reply_bubbles(...)`（在交给 `partner_runtime::format_partner_bubbles` 前执行守卫，命中时返回空 `Vec`）。<br>2. **QQ 官方通道（`cmd_serve_official`）**：回复发送入口由直接调用 `format_partner_bubbles` 改为 `prepare_reply_bubbles`；命中静默时跳过全部 `send_with_ledger` 调用（零条 QQ 消息、不写无意义投递台账），仅记录 `tracing::info!`；`on_progress`、`Err` 错误回执、`sessions` 归档及历史窗口更新完全不受影响。<br>3. **OneBot / Kenkin 通道（`cmd_serve`）**：复用同一套 `prepare_reply_bubbles` 守卫（OneBot 与 Kenkin 共用 `cmd_serve` 分支），命中静默时同样跳过全部 `actions.send`（零条出站消息），错误回执、`sessions` 归档与历史窗口更新不受影响。<br>4. 新增 `optional_reply_send_tests`（4 项单测），覆盖 `∅`（含前后空白/换行/全角空格）、纯空白回复、正常回复（含正文顺带提及 `∅` 与 `∅\n补充说明`）、归档保留以及错误回执必发（含空错误与 `∅` 错误文本）。 |

### 通道覆盖说明
- **QQ 官方（`serve-official`）**：已生效。
- **OneBot（`serve`）与 Kenkin（`serve-kenkin`）**：与 QQ 官方共用同一 `prepare_reply_bubbles` 守卫逻辑，已一并生效。

---

## 2. 先红后绿对照（真实输出）

### 2.1 Red（实现前：写入测试并接入未加守卫的入口，旧行为真实失败）

命令：
```bash
cargo test --locked -p yq-core prompt::tests -- --nocapture
cargo test --locked -p yq-cli optional_reply_send_tests -- --nocapture
```

真实输出：
```text
running 2 tests

thread 'prompt::tests::static_rules_declares_optional_silent_reply_protocol' panicked at crates/yq-core/src/prompt/mod.rs:134:9:
工具调用协议段必须声明可选发送静默哨兵规则：如果你已经通过工具把结果发给了用户（例如用 notify 发送），最终回复请只输出 `∅`（单独一行、仅此一个符号），不要再复述一遍。
test prompt::tests::static_rules_declares_optional_silent_reply_protocol ... FAILED
test prompt::tests::static_prefix_leading_0_to_12_bytes_unchanged ... ok

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 191 filtered out; finished in 0.00s
=== CORE_EXIT=101 ===

running 4 tests

thread 'optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt' panicked at crates/yq-cli/src/main.rs:7866:9:
静默哨兵回复不得发送消息，实际=["∅"]

thread 'optional_reply_send_tests::silent_sentinel_reply_skips_sending' panicked at crates/yq-cli/src/main.rs:7774:21:
静默哨兵 "∅"（track=Actor, channel=ImPrivate）不得生成待发气泡，实际=[Bubble { text: "∅", delay_ms: 600 }]

thread 'optional_reply_send_tests::whitespace_only_reply_skips_sending' panicked at crates/yq-cli/src/main.rs:7794:21:
纯空白回复 ""（track=Actor, channel=ImPrivate）不得生成待发气泡，实际=[Bubble { text: "", delay_ms: 0 }]
test optional_reply_send_tests::normal_reply_still_sends_including_inline_sentinel ... ok
test optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt ... FAILED
test optional_reply_send_tests::whitespace_only_reply_skips_sending ... FAILED
test optional_reply_send_tests::silent_sentinel_reply_skips_sending ... FAILED

test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 353 filtered out; finished in 0.00s
=== CLI_EXIT=101 ===
```

### 2.2 Green（实现提示词与发送前守卫后，同组测试全绿）

命令：
```bash
cargo test --locked -p yq-core prompt::tests -- --nocapture
cargo test --locked -p yq-cli optional_reply_send_tests -- --nocapture
```

真实输出：
```text
running 2 tests
test prompt::tests::static_rules_declares_optional_silent_reply_protocol ... ok
test prompt::tests::static_prefix_leading_0_to_12_bytes_unchanged ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 191 filtered out; finished in 0.00s

running 4 tests
test optional_reply_send_tests::silent_sentinel_reply_skips_sending ... ok
test optional_reply_send_tests::whitespace_only_reply_skips_sending ... ok
test optional_reply_send_tests::normal_reply_still_sends_including_inline_sentinel ... ok
test optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt ... ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 353 filtered out; finished in 0.00s
```

---

## 3. 三道门禁真实输出

| 门禁 | 执行命令 | 真实结果 |
| --- | --- | --- |
| 格式检查 | `cargo fmt --check` | **PASS**（exit 0） |
| 静态检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS**（exit 0，0 warnings） |
| 全仓测试 | `cargo test --workspace --locked` | **PASS**（**1398 passed / 0 failed / 41 ignored**；相对 B22 基线 1392 passed / 0 failed / 41 ignored **新增 +6 项通过用例**，0 回归） |

---

## 4. 提交记录

- 实现与单测提交：`6998de2228e38abc3749b6ac7a69265952ca7236`（`6998de2`）— `feat,test(prompt,cli): add optional silent reply sentinel guard for QQ/OneBot/Kenkin (B23-B)`
- 报告提交：紧随其后落盘 `V3-B23B-REPORT.md` 于本地分支 `feat/b23-b`（**未 push**）。
