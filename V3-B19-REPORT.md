# YunqiAgent 3.0.0 · B19 交付报告 — 修复 OneBot 撤回通知闭环（S5 真实 E2E 缺陷）

- **任务编号**：B19（修复树莓派真实 E2E 验收暴露的唯一失败项 `S5`）
- **分支**：`feat/v3.0`（仅本地 commit，绝未 push）
- **日期**：2026-12-15
- **红线核验**：
  - 全程未触碰生产配置 `~/.yunqiagent/config.toml`（前后核验均为 `size=384 mtime=2026-12-05 14:40:53.290408636 +0800`）；
  - 全程未触碰生产数据库容器 `yunqiagent-pg`（`127.0.0.1:5432`）及宿主机任何在线服务，未触碰树莓派运行中二进制；
  - 本机实测全部运行在临时隔离 PG16+pgvector 容器 `yq-b19-e2e-pg`（`127.0.0.1:55449`）与临时 HOME（`/tmp/yq-b19-*`）上，测完即销毁清理。

---

## 一、根因定位（实证分析）

树莓派 3.0.0 真二进制 + 真 LLM 跑 B17 E2E 结果为 **9/10 passed, 1 failed（仅 S5 失败）**，现场现象为：
`ws_trace.jsonl` 第 38 行注入 `notice/group_recall(message_id=7777)` → `serve.log` 打印 `收到 OneBot 消息撤回通知` → 随后 agent 发出一条普通 `send_private_msg` 给 `10001`，**未产生任何 `delete_msg`**。

逐层审计事件分发链路与端到端时序，确认存在 **两层真实缺陷**：

1. **直接触发 S5 失败的跨轮多气泡竞态（S4 → S5）**：
   - `crates/yq-cli/src/main.rs` 气泡节奏发送循环对第 2+ 条气泡执行 `typing_delay_ms(text).min(2000)`（区间 **`600ms ~ 2000ms`**，见 `crates/yq-actor/src/rhythm.rs:88`）；且气泡休眠期间未监听 `StopSignal` 中断信号。
   - 在 mc99 跑 B17 时，`LongCat-2.5` 对 S4 图片消息碰巧返回了单行 38 字（`<= 48` 字且无换行），只产生 **1 条气泡**，因此掩盖了问题；而在树莓派上真 LLM 对 S4 返回了多行或 `> 48` 字的 **2+ 条气泡**。
   - S4 收到第 1 条气泡即判定通过；随后 S5 仅做了 `await asyncio.sleep(0.6)`（`600ms`，严格小于 2+ 气泡 `600~2000ms` 延迟上限），即刻注入 `group_recall(7777)` 并启动 `assert_no_action(duration=2.0)`。
   - 几百毫秒后，**S4 的第 2 条气泡醒来向 `10001` 发送 `send_private_msg`**，被 S5 的 5a 负向断言当场捕获报错中止，导致后续 5b（群聊 `/recall` 拒绝）与 5c（管理员私聊 `/recall` → `delete_msg`）**根本未执行**，与树莓派 `ws_trace.jsonl` / `serve.log` 现象 100% 吻合。
2. **OneBot 撤回事件分发链路本身的结构性缺口（notice → 会话事件 → agent 工具面 → OneBot action）**：
   - **协议回执层（`yq-onebot`）**：`ws.rs` 收到 OneBot 回发的 `ApiResponse`（含机器人发消息后由对端分配的 `data.message_id` 与 `delete_msg` 回执）后仅打日志即丢弃，无法追踪机器人自身已发出的 `message_id`。
   - **路由与指令层（`yq-qq`）**：缺少类型化 `RecallNotice` 会话事件抽象；`cmd_serve` 的 `/recall` 判断硬编码为 `strip_prefix("/recall ")`，导致裸 `/recall`、`/RECALL 5003`、`/recall\t5003`、`/recall last` 全部漏过指令拦截并透传给 LLM。
   - **会话事件与审计层（`yq-cli`）**：`event.is_recall()` 仅打印 `tracing::info!`、未落盘 `partner_audit_log` 也未维护会话撤回台账。
   - **Agent 工具面（`yq-cli`）**：管理员私聊会话的 Agent 缺少受控 `recall_message` 工具，无法在自然语言请求下经工具面触发 `Action::delete_msg`。

---

## 二、先红后绿对照（Red → Green）

### 2.1 修复前真实失败输出（Red）

#### (A) 端到端真二进制复现（未改 `target/release/yunqiagent` + 未改 `scripts/onebot_v11_e2e_acceptance.py`，S4 返回 2 气泡回复）
```text
[PASS] S0 反向 WS 鉴权拦截(401)与断线重连 (415.0ms)
[PASS] S1 OneBot 心跳元事件回执(get_status)与定时心跳推送 (1503.9ms)
[PASS] S2 私聊消息 → LLM 真实应答 → 回复送达与入库 (533.6ms)
[PASS] S3 群聊过滤（未@忽略）与 @ 触发真实应答 (2527.3ms)
[PASS] S4 图片段消息注入与敏感查询参数脱敏 (1220.1ms)
[FAIL] S5 撤回通知处理与管理员 /recall → delete_msg 闭环: Observed unexpected action on recall notice: action=send_private_msg params={'auto_escape': False, 'message': '看起来层次很清晰，需要我帮你逐层分析一下各模块之间的调用关系吗？', 'user_id': 10001}
[PASS] S6 主动分享（partner_outbox → OneBot 智能投递与回写） (1881.8ms)
[PASS] S7 定时提醒（life remind add +2s → 到点自动送达） (4997.0ms)
[PASS] S8 /request-write + /confirm 分级提权与越权/重放防线 (104.1ms)
[PASS] S9 上游故障降级（Anti-OOC + [cid:] + 零密钥泄露 + 恢复） (5814.6ms)

Summary: 9/10 passed, 1 failed -> /tmp/yq-b19-red-out/summary.json
EXIT_CODE= 1
```
对应 `ws_trace.jsonl` 与 `serve.log` 精确复现树莓派现场：
- `09:41:17.395`：S4 第 1 气泡 `send_private_msg(10001)` 发出
- `09:41:17.996`：注入 `group_recall(message_id=7777, user_id=20002, operator_id=10001)`
- `09:41:17.997`：`INFO 收到 OneBot 消息撤回通知 notice_type=Some("group_recall") message_id=Some(7777)`
- `09:41:19.191`：S4 第 2 气泡 `send_private_msg(10001)` 发出 → S5 5a 失败中止，全程 **0 条 `delete_msg`**。

#### (B) Rust 回归守门测试修复前输出（`cargo test --locked -p yq-cli --test v3_onebot_recall_b19_guard`）
```text
running 2 tests
thread 'onebot_recall_event_dispatch_chain_covers_notice_session_tool_and_action' panicked at crates/yq-cli/tests/v3_onebot_recall_b19_guard.rs:64:5:
yq-onebot ApiResponse 必须提供 message_id() 提取方法以追踪机器人自身已发消息 ID
test onebot_recall_event_dispatch_chain_covers_notice_session_tool_and_action ... FAILED

thread 's5_e2e_harness_drains_multi_bubble_tail_and_verifies_full_recall_closure' panicked at crates/yq-cli/tests/v3_onebot_recall_b19_guard.rs:38:5:
S5 必须通过 wait_until_quiet 排空 S4 多气泡延迟回复，杜绝延迟气泡串入撤回负向断言窗
test s5_e2e_harness_drains_multi_bubble_tail_and_verifies_full_recall_closure ... FAILED

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### 2.2 修复后通过输出（Green）

#### (A) Rust 单元与回归守门测试（全绿）
```text
# yq-onebot
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

# yq-qq
test result: ok. 68 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

# yq-cli B19 & B17 守门测试
test s5_e2e_harness_drains_multi_bubble_tail_and_verifies_full_recall_closure ... ok
test onebot_recall_event_dispatch_chain_covers_notice_session_tool_and_action ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

test release_criteria_records_b17_evidence_while_keeping_real_qq_p1_honestly_unchecked ... ok
test channel_acceptance_checklist_covers_all_scenarios_and_honest_real_qq_gap ... ok
test onebot_v11_e2e_simulator_script_passes_offline_self_test ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

# yq-cli onebot_recall 闭环单测（notice → 会话台账 → /recall <id|last> → recall_message 工具面 → delete_msg + 权限边界）
test onebot_recall::tests::inbound_group_recall_notice_records_session_event_without_spurious_actions ... ok
test onebot_recall::tests::group_and_guest_recall_commands_are_denied_with_zero_delete_msg ... ok
test onebot_recall::tests::agent_recall_tool_enforces_remote_tier_and_emits_delete_msg ... ok
test onebot_recall::tests::admin_private_recall_by_id_and_last_tracked_message_emits_delete_msg ... ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

#### (B) 隔离真二进制端到端复验（新编译 `target/release/yunqiagent` + 隔离 PG16 `yq-b19-e2e-pg` + 多气泡 S4 `--mock-llm`）
```text
[PASS] S0 反向 WS 鉴权拦截(401)与断线重连 (411.9ms)
[PASS] S1 OneBot 心跳元事件回执(get_status)与定时心跳推送 (1504.5ms)
[PASS] S2 私聊消息 → LLM 真实应答 → 回复送达与入库 (502.5ms)
[PASS] S3 群聊过滤（未@忽略）与 @ 触发真实应答 (2524.7ms)
[PASS] S4 图片段消息注入与敏感查询参数脱敏 (1218.9ms)
[PASS] S5 撤回通知处理与管理员 /recall → delete_msg 闭环 (6059.9ms)
[PASS] S6 主动分享（partner_outbox → OneBot 智能投递与回写） (1672.1ms)
[PASS] S7 定时提醒（life remind add +2s → 到点自动送达） (6010.3ms)
[PASS] S8 /request-write + /confirm 分级提权与越权/重放防线 (109.8ms)
[PASS] S9 上游故障降级（Anti-OOC + [cid:] + 零密钥泄露 + 恢复） (5021.0ms)

Summary: 10/10 passed, 0 failed -> /tmp/yq-b19-green-out/summary.json
```
S5 实测关键证据摘录：
- `drained_prior_bubbles: 1`（排空 S4 延迟第 2 气泡）
- `inbound_recall_notice_ignored: true` + `partner_audit_log_recall_notice_rows: 1`（`group_recall(7777)` 审计落库且零误回复/零误撤回）
- `group_recall_denied` & `guest_recall_denied` 均拒绝且零 `delete_msg`
- `/recall 5002` → `delete_msg(message_id=5002, echo="recall-5002")` + 确认回复
- `/recall last` → 自动命中 S4 机器人已追踪出站消息 `5007` → `delete_msg(message_id=5007, echo="recall-5007")` + 确认回复
- `partner_audit_log_remote_recall_rows: 2`

---

## 三、改动清单

| 文件 | 改动摘要 |
| --- | --- |
| `crates/yq-onebot/src/protocol.rs` | `ApiResponse::message_id()` 提取正整数 `data.message_id`（兼容整型与数字串，失败响应返回 `None`），新增单测 |
| `crates/yq-onebot/src/ws.rs` / `lib.rs` | 新增 `ResponseStream` 与 `OneBotConnection.responses`（`forward_loop`/`reverse_loop` 以非阻塞 `try_send` 投递回执），扩展反向 WS 单测校验 `ApiResponse` 透传 |
| `crates/yq-qq/src/router.rs` / `lib.rs` | 新增 `RecallKind`、`RecallNotice`、`Router::build_recall(&Event)`、`RecallCommand`、`parse_recall_command(&str)`（覆盖 `/recall <id>`、`/RECALL`、制表符、裸 `/recall`、`/recall last|latest|上一条`），新增 2 项单测 |
| `crates/yq-core/src/tools/mod.rs` | `ToolRegistry::push_tool` 在实例末尾追加渠道专属工具，零改动核心 0..=12 工具索引与 KV-cache 固定区字节 |
| `crates/yq-cli/src/agent.rs` | 新增 `Agent::append_tool` 挂载渠道专属工具并同步刷新 `native_tools` |
| `crates/yq-cli/src/onebot_recall.rs` | **新增**：`OneBotRecallTracker`（出站 `echo`→`message_id` 追踪与撤回台账）、`dispatch_recall_notice`（写 `partner_audit_log(onebot_recall_notice)`，零误回复/零越权放大）、`dispatch_recall_command`（`/recall <id|last>`）、`OneBotRecallTool`（`recall_message` 工具面 + 纵深 `resolve_remote_tier` 权限校验 + `partner_audit_log(remote_recall)` → `Action::delete_msg`），含 4 项异步单测 |
| `crates/yq-cli/src/main.rs` | `SessionStore::with_onebot_recall` 仅对 OneBot `AdminReadonly \| TrustedOwner` 挂载 `recall_message`；`cmd_serve` 后台非阻塞消费 `conn.responses`、出站消息附带追踪 `echo`、接入 `dispatch_recall_notice`/`dispatch_recall_command`，并在多气泡休眠循环中 `tokio::select!` 监听 `StopSignal` |
| `scripts/onebot_v11_e2e_acceptance.py` | 新增 `wait_until_quiet` 在 S5 前以 `quiet_duration=2.4s`（`> 2000ms` 气泡上限）排空上轮尾部气泡；`--mock-llm` 在 S4 返回 2 气泡回复以持续回归此竞态；S5 增补 `onebot_recall_notice` 落库、陌生人私聊 `/recall` 拒绝与 `/recall last` 闭环断言；`--self-test` 升级为 5/5 检查 |
| `crates/yq-cli/tests/v3_onebot_recall_b19_guard.rs` | **新增**：B19 回归守门集成测试（2 项测试） |
| `docs/channel-acceptance-checklist.md`、`docs/capability-gaps.md` | 同步 S5 验收项口径与 OneBot 管理员私聊 `recall_message` 工具面说明 |

---

## 四、三道质量门禁实测结果

| 门禁命令 | 退出码 | 实测结果 |
| --- | --- | --- |
| `cargo --locked fmt --check` | `0` | 通过（0 格式差异） |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | 通过（0 errors / 0 warnings，覆盖全部 19 个 crate 与测试目标） |
| `cargo test --workspace --locked --no-fail-fast` | `0` | **67 个测试套件：1349 passed / 0 failed / 41 ignored**（较 B18 新增 9 项自动化断言，无任何回退） |

---

## 五、树莓派复验方式与诚实边界说明

### 5.1 诚实边界标注（单元级 vs 端到端）
- **已在 mc99 完成并 100% 实证**：
  - **单元 / 集成测试级**：`yq-onebot`（5/5）、`yq-qq`（68/68）、`yq-cli::onebot_recall`（4/4，直接验证 `notice → RecallNotice → tracker → /recall & recall_message tool → Action::delete_msg` 与 `RemoteTier` 边界）、`v3_onebot_recall_b19_guard`（2/2）与全工作区 1349 项测试全绿；
  - **真二进制隔离端到端级（`--mock-llm` 多气泡模式）**：使用新编译 `target/release/yunqiagent` + 独立 PG16 容器 `yq-b19-e2e-pg` + 独立 HOME 实跑 `scripts/onebot_v11_e2e_acceptance.py --mock-llm`，确认在 S4 明确输出 2 气泡回复的前提下 **10/10 全绿**（修复前同条件稳定复现 9/10、仅 S5 失败）。
- **需在树莓派复验（真实远程 LLM 端到端）**：
  - 本机 mc99 按红线未触碰树莓派运行环境与本机只读 LLM 配置；树莓派侧需用本提交重新编译出**隔离测试用二进制**（**不要覆盖 `/usr/local/bin/yunqiagent`**），在隔离 PG + 隔离 HOME 上复跑真实 LLM E2E。

### 5.2 最小隔离条件
1. **隔离 PostgreSQL 容器与端口**：独立容器（如 `yq-b17-e2e`，映射本机非 5432 端口如 `127.0.0.1:15436`），独立库名 `yunqiagent_b17`（脚本 fail-closed 拦截 `yunqiagent-pg` 与 `:5432/yunqiagent`）；
2. **隔离 HOME 目录**：临时目录（如 `/tmp/yq-b19-e2e-home`，脚本 fail-closed 拦截宿主机 `$HOME` 与 `$HOME/.yunqiagent`）；
3. **只读借用的 LLM 配置字段**（`--read-llm-from-readonly-config <只读TOML>`，仅在内存中只读读取，绝不修改原文件、绝不打印密钥）：
   - `[llm].base_url`
   - `[llm].model`
   - `[llm].api_key`

### 5.3 树莓派复验命令（不覆盖生产二进制、不触碰生产库/配置）

```bash
# 0. 在树莓派工作副本拉取/同步本提交后，仅编译本地 target/release/yunqiagent（不覆盖 /usr/local/bin/yunqiagent）
cargo build --release --locked -p yq-cli --bin yunqiagent

# 1. 等价离线/单元自动化断言（零外部依赖，可先跑）
python3 scripts/onebot_v11_e2e_acceptance.py --self-test
cargo test --locked -p yq-onebot -p yq-qq --no-fail-fast
cargo test --locked -p yq-cli --test v3_onebot_recall_b19_guard --test v3_channel_acceptance_b17_guard
cargo test --locked -p yq-cli --bin yunqiagent onebot_recall

# 2. 重置隔离测试库并跑真实 LLM 全链路 E2E（10/10 预期全绿）
docker exec yq-b17-e2e psql -U yunqi -d postgres \
  -c "DROP DATABASE IF EXISTS yunqiagent_b17;" \
  -c "CREATE DATABASE yunqiagent_b17 OWNER yunqi;"
rm -rf /tmp/yq-b19-e2e-home reports/b19-e2e

python3 scripts/onebot_v11_e2e_acceptance.py \
  --bin target/release/yunqiagent \
  --home /tmp/yq-b19-e2e-home \
  --output-dir reports/b19-e2e \
  --database-url "postgresql://yunqi:<隔离密码>@127.0.0.1:15436/yunqiagent_b17" \
  --pg-container yq-b17-e2e --pg-user yunqi --pg-db yunqiagent_b17 \
  --read-llm-from-readonly-config <只读LLM配置路径>

# 3. 核验 S5 细节与总览（预期 passed=10, failed=0, S5 含 delete_msg 与 onebot_recall_notice 审计）
jq '{passed, failed, s5: (.scenarios[] | select(.id=="S5"))}' reports/b19-e2e/summary.json
```
