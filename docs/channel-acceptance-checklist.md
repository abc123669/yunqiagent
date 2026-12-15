# YunqiAgent 3.0.0 渠道上线验收清单（OneBot v11 协议级 + 真号次路径）

> **对应缺口**：`docs/PRODUCT-GAPS.md` `P-1` / `docs/release-criteria.md` `P-1.1`~`P-1.4`  
> **验收工具**：[`scripts/onebot_v11_e2e_acceptance.py`](../scripts/onebot_v11_e2e_acceptance.py)（纯测试模拟端，不进入主二进制运行时）  
> **红线声明**：
> 1. **严禁触碰生产入口**：不得连接或改动 QQ 官方 `1903780610`(YUNQI)、`1905278430`(云栖bot)、宿主机 `~/.yunqiagent/` 或生产库 `yunqiagent-pg`（`127.0.0.1:5432`）；
> 2. 验收脚本内置 fail-closed 防护：若 `--home` 指向宿主机 `$HOME`、`--pg-container` 为 `yunqiagent-pg` 或 `--database-url` 指向 `:5432/yunqiagent`，脚本直接报错拒绝执行；
> 3. 本清单主路径覆盖 **OneBot v11 协议级真实端到端验收**；真实 QQ 小号次路径见文末 §4（如环境暂缺真号/NapCat，须诚实记录缺口，不得伪装真号已通过）。

---

## 一、前置准备（完全隔离环境）

```bash
# 1. 记录宿主机配置基线（收尾核验零变动）
stat -c '%n size=%s mtime=%y' ~/.yunqiagent/config.toml

# 2. 启动独立隔离 PG16 + pgvector 容器（端口 55447，不碰 5432）
docker rm -f yq-b17-e2e-pg 2>/dev/null || true
docker run -d --name yq-b17-e2e-pg \
  -e POSTGRES_PASSWORD=b17_isolated_pass \
  -e POSTGRES_DB=yq_b17_e2e \
  -p 127.0.0.1:55447:5432 \
  docker.m.daocloud.io/pgvector/pgvector:pg16

# 3. 编译 Release 主程序（如未编译）
cargo build --release --locked -p yq-cli --bin yunqiagent
```

---

## 二、一键执行命令（主路径：真实 LLM / 离线模拟 / 负向复现）

### 2.1 真实 LLM 全链路端到端验收（推荐上线前执行）
```bash
docker exec yq-b17-e2e-pg psql -U postgres \
  -c "DROP DATABASE IF EXISTS yq_b17_e2e;" \
  -c "CREATE DATABASE yq_b17_e2e;"
rm -rf /tmp/yq-b17-green-home logs/b17-onebot-e2e

# 方式 A：通过环境变量传入独立测试 LLM 凭据
# YQ_LLM_API_KEY="<你的测试Key>" python3 scripts/onebot_v11_e2e_acceptance.py \
#   --bin target/release/yunqiagent --home /tmp/yq-b17-green-home \
#   --output-dir logs/b17-onebot-e2e \
#   --database-url "postgres://postgres:b17_isolated_pass@127.0.0.1:55447/yq_b17_e2e" \
#   --pg-container yq-b17-e2e-pg --pg-db yq_b17_e2e \
#   --llm-base-url "http://127.0.0.1:3020/v1" --llm-model "LongCat-2.5"

# 方式 B：只读借用本机 LLM 段（绝不修改或打印任何密钥）
python3 scripts/onebot_v11_e2e_acceptance.py \
  --bin target/release/yunqiagent \
  --home /tmp/yq-b17-green-home \
  --output-dir logs/b17-onebot-e2e \
  --database-url "postgres://postgres:b17_isolated_pass@127.0.0.1:55447/yq_b17_e2e" \
  --pg-container yq-b17-e2e-pg \
  --pg-db yq_b17_e2e \
  --read-llm-from-readonly-config ~/.yunqiagent/config.toml
```

### 2.2 离线自检与负向失败复现（CI / 无外网模型回归）
```bash
# 协议与安全防线离线自检（0 依赖，退出码 0）
python3 scripts/onebot_v11_e2e_acceptance.py --self-test

# 负向失败可复现演练（必须返回非零退出码 1，并在 summary.json 记录失败详情）
python3 scripts/onebot_v11_e2e_acceptance.py \
  --bin target/release/yunqiagent \
  --home /tmp/yq-b17-neg-home \
  --output-dir /tmp/yq-b17-neg-out \
  --database-url "postgres://postgres:b17_isolated_pass@127.0.0.1:55447/yq_b17_e2e" \
  --pg-container yq-b17-e2e-pg \
  --pg-db yq_b17_e2e \
  --mock-llm \
  --verify-failure-reproducible
```

---

## 三、逐条验收用例 Checklist（命令 · 期望 · 输出位置）

| 编号 | 验收场景 | 注入事件 / 触发动作 | 期望断言（Pass 条件） | 实际输出与证据位置 |
| --- | --- | --- | --- | --- |
| **S0** | 反向 WS 鉴权拦截与断线重连 | 无 token / 错 token 握手 → 合法 Bearer token 连接 → 主动断连再重连 | 无/错 token 返回 HTTP `401`；合法 token 连接并重连成功 | `logs/b17-onebot-e2e/serve.log`（`OneBot reverse handshake rejected`）、`summary.json#S0` |
| **S1** | OneBot 心跳元事件回执与定时心跳推送 | 注入 `post_type=meta_event, meta_event_type=heartbeat`；配置 `--heartbeat 2s` + `HEARTBEAT.md` | 收到 `action=get_status, echo=hb-ack-1` 且模拟端回执 `ok`；活跃窗内收到 `[心跳]` 群消息并落盘 `$HOME/.yunqiagent/heartbeat/YYYY-MM-DD.md` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S1` |
| **S2** | 私聊消息 → LLM 真实应答 → 回复送达与入库 | 注入私聊事件 `user_id=10001`（含暗号 `B17OK`） | 收到 `send_private_msg`（正文非空、无 `[cid:]` 报错）；隔离库 `sessions >= 2` 且 `partner_presence` 记入 `onebot\|user:10001` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S2` |
| **S3** | 群聊过滤（未 `@` 忽略）与 `@` 触发应答 | 先注入无 `@` 群消息；再注入 `[CQ:at,qq=<self_id>]` 群消息 | 无 `@` 2.5s 内零出站消息；`@` 消息触发 `send_group_msg` 指向同一 `group_id` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S3` |
| **S4** | 图片段消息注入与敏感参数脱敏 | 注入 `raw_message=""` + `message` 段数组（含 `image` 带 `?token=SECRET_IMG_TOKEN...` 与 `text` 段） | 正确提取 `[图片: b17_arch.png]` 并经真实 LLM 回复；回复与 `serve.log` 零 `SECRET_IMG_TOKEN` 泄露 | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S4` |
| **S5** | 撤回通知处理 + `/recall <id\|last>` → `delete_msg` | 排空上轮多气泡尾部后注入 `notice/group_recall`；群聊与陌生人私聊发 `/recall 5001`；管理员私聊发 `/recall <已发msg_id>` 与 `/recall last` | 入站撤回写 `partner_audit_log(action=onebot_recall_notice)` 且不误回复/不发 `delete_msg`；群聊与陌生人 `/recall` 均被拒且不发 `delete_msg`；管理员私聊 `/recall <id>` 与 `/recall last` 均发出 `action=delete_msg, echo=recall-<id>` 并写入 `partner_audit_log(action=remote_recall)`（B19 同步补齐 `recall_message` 管理员私聊工具面） | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S5` |
| **S6** | 主动分享（`partner_outbox` 智能路由送达） | 隔离库写入 `partner_outbox(channel='onebot', target='user:10001', kind='share', status='pending')` | `serve` 后台消费者自动领取并发送 `send_private_msg(echo=outbox-1-0)`，库中状态回写 `delivered` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S6` |
| **S7** | 定时提醒（`life remind add` → 到点送达） | 执行 `yunqiagent life remind add +2s "..." --channel qq` | `LifeLoop` 到点通过 `LifeNotifier::Onebot` 发出含 `[提醒]` 的 `send_group_msg`，库中 `life_reminders.status = 'delivered'` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`serve.log`、`summary.json#S7` |
| **S8** | `/request-write` + `/confirm` 提权与越权防线 | 陌生人私聊申请 → 群聊申请 → 管理员私聊申请 → 跨会话核销 → 管理员核销 → 同码重放 | 陌生人与群聊一律拒绝；管理员获 `CFM-XXXX`；跨会话与重放被拒；本人核销成功并落盘 `partner_audit_log(action=remote_confirm)` | `logs/b17-onebot-e2e/ws_trace.jsonl`、`summary.json#S8` |
| **S9** | 上游故障降级、密钥脱敏与恢复 | 故障上游连返含假密钥 `sk-FAILDEGRADESECRET...` 的 HTTP `500` → 随后切回 `200 OK` | 退避重试后返回 Anti-OOC 兜底话术 + `[cid:...]`；回复与 `serve-degrade.log` 零明文密钥（替换为 `[REDACTED]`）；恢复 `200` 后下一条立即正常应答 | `logs/b17-onebot-e2e/serve-degrade.log`、`ws_trace.jsonl`、`summary.json#S9` |
| **S-NEG** | 失败用例可复现核验 | 追加 `--verify-failure-reproducible` | 进程退出码为 `1`，`summary.json` 精确记录 `failed: 1` 及失败断言详情 | `/tmp/yq-b17-neg-out/summary.json` |

---

## 四、次路径：真实 QQ 测试小号验收前置条件与当前缺口

若上线前需进一步关闭 `docs/release-criteria.md` 的 `P-1.1`~`P-1.4` 真实平台复选框，需具备以下外部条件（当前 mc99 环境不满足，**诚实标注未执行，严禁拿协议模拟替代真号勾选**）：

1. **独立测试 QQ 小号 + 独立测试群**：与生产 `1903780610`(YUNQI) / `1905278430`(云栖bot) 完全隔离，避免风控连坐或污染生产会话；
2. **可用的 OneBot v11 协议客户端（如 NapCat / LLOneBot）或腾讯开放平台独立测试 AppID**：mc99 上既有容器 `napcatf` 已处于 `Exited (137)` 停机状态且未配置独立测试小号登录态；
3. **人工扫码登录与实机截图留档**：完成真号扫码登录、配置反向 WS 指向隔离 `yunqiagent serve` 端口后，按 §3 的 `S2/S3/S4/S5/S6/S7/S8/S9` 在真实手机/PC QQ 客户端逐条复测并留存脱敏截图与日志。

---

## 五、收尾清理与红线核验

```bash
docker rm -f yq-b17-e2e-pg
rm -rf /tmp/yq-b17-red-home /tmp/yq-b17-red-out /tmp/yq-b17-green-home /tmp/yq-b17-neg-home /tmp/yq-b17-neg-out
# 核验宿主机配置字节数与修改时间零变化
stat -c '%n size=%s mtime=%y' ~/.yunqiagent/config.toml
```
