# YunqiAgent 产品化冲刺 · B17 交付报告 — 真实渠道端到端验收（P-1，OneBot v11 协议级 + 上线验收清单）

- **任务编号**：B17（对应 `docs/PRODUCT-GAPS.md` 缺口 `P-1`：真实渠道端到端验收）
- **分支**：`feat/v3.0`（仅本地 commit，未 push）
- **日期**：2026-12-15
- **红线核验**：
  - 全程未触碰生产 QQ 官方入口 `1903780610`(YUNQI) 与 `1905278430`(云栖bot)；
  - 全程未修改宿主机 `~/.yunqiagent/`（前后核验 `~/.yunqiagent/config.toml` 均为 `size=384 mtime=2026-12-05 14:40:53.290408636 +0800`）；
  - 全程未触碰生产容器 `yunqiagent-pg`（`127.0.0.1:5432`）；全部实测均在临时 `HOME`（`/tmp/yq-b17-*`）与临时隔离 Docker 容器 `yq-b17-e2e-pg`（`127.0.0.1:55447`）上运行并于收尾销毁。

---

## 一、改前现状与先红后绿实测（Baseline）

改动前先跑现有 `yq-onebot` / `yq-qq` 单元测试并用新建的 OneBot v11 反向 WS 模拟端对**改前 Release 二进制（`target/release/yunqiagent`）**执行全链路探测，实测结果如下：

1. **改前单测现状**：`cargo test --locked -p yq-onebot -p yq-qq --no-fail-fast` 通过（`yq-onebot`: 2 passed，`yq-qq`: 63 passed），但协议与 `serve` 接线存在 4 处真实缺口：
   - `yq-onebot` 的 `Event` 缺少 `notice_type` / `operator_id` / `meta_event_type` / `interval` / `status`，`Action` 缺少 `delete_msg` 与 `get_status`，且 `ws.rs` 对模拟端回发的 `ApiResponse` 直接丢弃无日志；
   - `yq-qq` 的 `Router::build` / `TriggerPolicy` 仅读取 `raw_message`，当 OneBot v11 客户端以段数组 `message: [...]` 发送图片/文本且 `raw_message` 为空时直接判空丢弃，且 `[CQ:image,...]` URL 查询参数中的敏感 token 未做清洗；
   - `cmd_serve` 缺少 `partner_outbox` 的 `onebot`/`kenkin` 渠道消费者（`gateway.rs` 有 `gateway` 消费者、`yq-life` 有 `local` 消费者，唯独 OneBot 未消费导致主动分享无法经 Outbox 送达）；
   - `cmd_serve` 忽略 `meta_event: heartbeat`（无心跳回执）、未记录 `notice: group_recall` 审计日志、无管理员受控 `/recall <id>` → `delete_msg` 指令，且 `events_group_cache()` 忽略了 `[qq].heartbeat_group` 配置。
2. **改前先红实测（针对改前 `target/release/yunqiagent` 执行 `scripts/onebot_v11_e2e_acceptance.py`）**：
   - 退出码 **`1`**，结果 **`6/10 passed, 4 failed`**：
     - `[FAIL] S1`：`Timeout (8.0s) waiting for get_status heartbeat receipt`（心跳元事件无回执）；
     - `[FAIL] S4`：`Timeout (35.0s) waiting for send_private_msg reply to image segment message`（段数组图片消息被静默丢弃）；
     - `[FAIL] S5`：`Timeout (8.0s) waiting for group /recall denial message`（群聊 `/recall 5001` 竟透传给了 LLM，且无 `delete_msg`）；
     - `[FAIL] S6`：`Timeout (10.0s) waiting for proactive share send_private_msg from partner_outbox`（OneBot 未消费 `partner_outbox`）。

---

## 二、核心交付物与改动摘要

### 1. OneBot v11 协议层、路由层与 `serve` 接线补全
- **[`crates/yq-onebot/src/protocol.rs`](crates/yq-onebot/src/protocol.rs)** / **[`lib.rs`](crates/yq-onebot/src/lib.rs)** / **[`ws.rs`](crates/yq-onebot/src/ws.rs)**：
  - `Event` 兼容扩展 OneBot v11 标准可选字段（`notice_type`、`operator_id`、`meta_event_type`、`interval`、`status`）与 `is_recall()` / `is_heartbeat()` 判定方法（`Default` 派生，零破坏性）；
  - 新增 `DeleteMsg` 与 `Action::delete_msg(message_id)`、`Action::get_status()` 动作构造器；
  - `forward_loop` / `reverse_loop` 解析并记录 `ApiResponse`（成功 `debug`、失败 `warn` 含 `status/retcode/echo`），新增 2 项协议单测。
- **[`crates/yq-qq/src/filter.rs`](crates/yq-qq/src/filter.rs)** / **[`router.rs`](crates/yq-qq/src/router.rs)**：
  - 群聊触发判定同时支持 `raw_message` 与 OneBot v11 `message` 段数组（`at` / `text`）；
  - `Router::build` 支持 `raw_message` 为空时从 `message` 段数组提取文本与图片摘要，并将 `[CQ:image,...]` 与 `image` 段统一规整为 `[图片: <文件名>]`（剥离 URL 查询串，杜绝签名 token 泄露），新增 3 项单测。
- **[`crates/yq-cli/src/main.rs`](crates/yq-cli/src/main.rs)**：
  - `cmd_serve` 新增非阻塞后台任务每 2s 轮询 `partner_outbox`（`channel = "onebot" | "kenkin"`），经纯函数 `build_onebot_outbox_actions`（已配单测）按 `user:<id>` / `group:<id>` / 默认群兜底投递，并回写 `delivered` / `failed`；
  - `cmd_serve` 接入 `meta_event: heartbeat` → 非阻塞回发 `Action::get_status().with_echo("hb-ack-<seq>")`；
  - `cmd_serve` 接入 `notice: group_recall / friend_recall` 结构化审计日志（不误触发回复）；
  - `cmd_serve` 新增管理员私聊受控 `/recall <message_id>` → 发出 `Action::delete_msg(mid)` 并写 `partner_audit_log(action='remote_recall')`，群聊与陌生人一律拒绝；
  - `events_group_cache()` 优先读 `YQ_HEARTBEAT_GROUP`，其次回退读取 `[qq].heartbeat_group`。

### 2. OneBot v11 反向 WS 模拟端与自动化验收框架（纯测试工具，不进主运行时）
- **[`scripts/onebot_v11_e2e_acceptance.py`](scripts/onebot_v11_e2e_acceptance.py)**（携带 `SPDX-License-Identifier: BUSL-1.1` 头）：
  - 实现 `OneBotV11ReverseClient`：支持 Bearer 鉴权握手校验、断线重连、真实 OneBot v11 事件注入（`lifecycle`、`heartbeat`、私聊、群聊、图片段数组/CQ 码、`group_recall`/`friend_recall`），以及对 agent 出站 API（`send_private_msg`、`send_group_msg`、`delete_msg`、`get_status`）的回执、JSONL 全程抓包与断言；
  - 内置可控故障 LLM Stub（HTTP 500 + 假密钥注入 → 切回 200 OK 恢复）、脱敏断言与对宿主机 `$HOME` / 生产容器 `yunqiagent-pg` / `:5432/yunqiagent` 的 fail-closed 安全防线；
  - 支持三种运行模式：真实 LLM 全链路实测、离线 `--self-test`（4/4 协议与防护自检）、以及 `--verify-failure-reproducible` 负向失败复现模式。

### 3. 上线验收 Checklist 与自动化守门测试
- **[`docs/channel-acceptance-checklist.md`](docs/channel-acceptance-checklist.md)**：可重复执行的上线验收清单，覆盖隔离准备、一键命令、S0–S9 + S-NEG 逐条「命令 / 期望 / 实际输出位置」对照表、真号次路径前置条件与收尾清理。
- **[`crates/yq-cli/tests/v3_channel_acceptance_b17_guard.rs`](crates/yq-cli/tests/v3_channel_acceptance_b17_guard.rs)**（3 项测试）：自动守门模拟脚本 SPDX 头与 `--self-test`、验收清单完整性、以及 `docs/release-criteria.md` 索引与诚实边界。
- 同步更新 **[`docs/release-criteria.md`](docs/release-criteria.md)** 总览表 `P-1` 状态说明，如实记录 B17 协议级 10/10 证据并诚实保持 `P-1.1`~`P-1.4` 为 `[ ]`。

---

## 三、改后全链路真实 LLM 端到端实测结果（Green）

在独立隔离 HOME（`/tmp/yq-b17-green-home`）+ 独立隔离 PG16+pgvector（`yq-b17-e2e-pg`，`127.0.0.1:55447`）+ 新编译 Release `target/release/yunqiagent` + **真实 LLM（`LongCat-2.5` @ `http://127.0.0.1:3020/v1`）** 上执行全套 OneBot v11 端到端验收，**10/10 全部通过（退出码 `0`）**，脱敏产物位于 `logs/b17-onebot-e2e/`（`summary.json`、`ws_trace.jsonl`、`serve.log`、`serve-degrade.log`）：

| 编号 | 验收场景 | 耗时 | 实测关键证据（摘自 `logs/b17-onebot-e2e/summary.json` & `serve*.log`） | 结论 |
| --- | --- | --- | --- | --- |
| **S0** | 反向 WS 鉴权拦截与重连 | `409.8 ms` | 无 token / 错 token 均返回 HTTP `401`（`OneBot reverse handshake rejected`）；合法 Bearer token 断线重连成功 | ✅ PASS |
| **S1** | OneBot 心跳元事件回执与定时心跳推送 | `1506.8 ms` | 注入 `meta_event:heartbeat` → 收到 `get_status`（`echo="hb-ack-1"`）且回执成功；`yq-heartbeat` 发出 `[心跳] - B17 心跳验收：检查 OneBot 反向 WS 通路正常` 并归档 `2026-12-15.md` | ✅ PASS |
| **S2** | 私聊消息 → 真实 LLM 应答 → 送达与入库 | `3722.8 ms` | `LongCat-2.5` 真实应答：`收到测试消息，暗号 B17OK。`（`message_id=5003`）；隔离库 `sessions=2`，`partner_presence=onebot\|user:10001\|1` | ✅ PASS |
| **S3** | 群聊过滤（未 `@` 忽略）与 `@` 触发应答 | `9290.7 ms` | 未 `@` 群消息 2.5s 内零出站；`[CQ:at,qq=9900010001]` 触发 `send_group_msg` 真实回复 `收到。`（`message_id=5009`） | ✅ PASS |
| **S4** | 图片段消息注入与敏感查询参数脱敏 | `8957.2 ms` | 注入 `raw_message=""` + `image` 段数组（含 `?token=SECRET_IMG_TOKEN_987654321`）→ `LongCat-2.5` 真实回复：`收到图片了，一张架构图（b17_arch.png）。需要我帮你看什么内容吗？`；回复与 `serve.log` 零 token 泄露 | ✅ PASS |
| **S5** | 撤回通知处理 + `/recall` → `delete_msg` | `2124.1 ms` | `group_recall` 仅写日志（`notice_type=Some("group_recall") message_id=Some(7777)`）无误回复；群聊 `/recall 5001` 被拒且未发 `delete_msg`；管理员私聊 `/recall 5003` 发出 `delete_msg(message_id=5003, echo="recall-5003")` 并落盘 `partner_audit_log(remote_recall)=1` | ✅ PASS |
| **S6** | 主动分享（`partner_outbox` 智能路由送达） | `1870.5 ms` | 写入 `partner_outbox(onebot, user:10001, share)` → 自动推送 `send_private_msg(echo="outbox-1-0")`：`【主动分享】刚才翻到一篇 Rust 异步背压笔记...`；DB 状态回写 `delivered` | ✅ PASS |
| **S7** | 定时提醒（`life remind add` → 到点送达） | `7001.0 ms` | 执行 `yunqiagent life remind add +2s "..." --channel qq` → 到点自动向测试群发出 `[提醒] B17定时提醒验收：起身活动一下并喝口水（计划 2026-12-15 08:44 UTC）`；DB `life_reminders.status = delivered` | ✅ PASS |
| **S8** | `/request-write` + `/confirm` 提权与防线 | `91.7 ms` | 陌生人与群聊均被拒；管理员私聊签发 `CFM-0001`；跨会话核销被拒（`不属于当前会话`）；本人核销成功并写 `partner_audit_log(remote_confirm)=1`；同码重放被拒（`不存在或已过期`） | ✅ PASS |
| **S9** | 上游故障降级、密钥脱敏与恢复 | `4947.7 ms` | 上游连返含 `sk-FAILDEGRADESECRET1234567890` 的 HTTP `500` → 退避重试后向用户返回 Anti-OOC 兜底：`对面脑子临时掉线了，我先记下这茬，等链路稳了再陪用户接着说。 [cid:ce4fd8b8]`；`serve-degrade.log` 自动脱敏为 `[REDACTED]`；上游切回 `200 OK` 后下一条立即恢复正常应答 | ✅ PASS |

### 失败用例可复现核验
- 除改前 4 项真实红用例外，使用 `--mock-llm --verify-failure-reproducible` 执行负向校验：
  - `S0`–`S9` 全部 `10/10` 通过，`S-NEG` 精确触发断言失败 `DELIBERATE_FAILURE_CHECK: simulated assertion mismatch to verify failure reproducibility`；
  - 汇总 `10/11 passed, 1 failed`，退出码严格返回 **`1`**（`NEG_REPRO_EXIT=1`），证明断言失败必然暴露且可稳定复现。

---

## 四、次路径（真实 QQ 测试小号）诚实边界说明

本次**未执行真实 QQ 小号端到端实机验收**，原因明确记录如下（亦同步写入 [`docs/channel-acceptance-checklist.md`](docs/channel-acceptance-checklist.md) §4）：
1. 现网 `1903780610`(YUNQI) 与 `1905278430`(云栖bot) 为生产入口，按红线严禁触碰；
2. 宿主机 mc99 上既有 OneBot 容器 `napcatf` 已处于 `Exited (137)` 停机状态，且当前环境缺少独立测试 QQ 小号登录态与独立测试群；
3. 因此 `docs/release-criteria.md` 中的 `P-1.1`~`P-1.4` 真实平台复选框**诚实保持 `[ ]`**，待具备独立测试小号或独立腾讯开放平台测试 AppID 后，直接按 `docs/channel-acceptance-checklist.md` 补齐实机截图与复验即可。

---

## 五、三道收尾门禁实测结果

| 门禁命令 | 退出码 | 实测数字 / 结论 |
| --- | --- | --- |
| `cargo --locked fmt --check` | `0` | 通过（0 格式差异） |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | 通过（0 errors / 0 warnings，覆盖全部 19 个 crate 与测试目标） |
| `cargo test --workspace --locked --no-fail-fast` | `0` | **65 个测试套件：1336 passed / 0 failed / 41 ignored**（较 B16 新增 9 项自动化断言，含 `v3_channel_acceptance_b17_guard` 与 `v3_release_engineering_b16_guard` 全绿） |
