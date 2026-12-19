# TASK B19 — 修复 OneBot 撤回通知闭环（S5，真实 E2E 发现的缺陷）

## 背景（实证，不是推测）
树莓派本机以 3.0.0 真二进制 + 真 LLM 跑了 B17 交付的端到端验收
（隔离 PG 容器 `yq-b17-e2e` + 隔离 HOME，未触碰生产）：

```
python3 scripts/onebot_v11_e2e_acceptance.py \
  --bin /usr/local/bin/yunqiagent --home <隔离HOME> --output-dir <报告目录> \
  --database-url postgresql://yunqi:***@127.0.0.1:15436/yunqiagent_b17 \
  --pg-container yq-b17-e2e --pg-user yunqi --pg-db yunqiagent_b17 \
  --read-llm-from-readonly-config <只读LLM配置>
```

结果 **9/10 passed, 1 failed**。唯一失败：

- **S5 撤回通知处理与管理员 /recall → delete_msg 闭环**
- 注入：`post_type=notice, notice_type=group_recall, group_id=931409187, user_id=20002,
  operator_id=10001, message_id=7777`
- agent 侧日志：`收到 OneBot 消息撤回通知 notice_type=Some("group_recall") message_id=Some(7777)`
  → 说明**事件已被接收并识别**
- 但随后 agent 只发了一条普通私聊回复（`send_private_msg` 给 10001），
  **没有产生 `delete_msg` 动作**，闭环未成立。
- 证据文件（树莓派）：
  - `reports/b17-e2e/summary.json`（S5 passed=false 及 error）
  - `reports/b17-e2e/ws_trace.jsonl`（第 38 行是注入的撤回通知）
  - `reports/b17-e2e/serve.log`（撤回通知被接收、随后常规回复）

## 目标
让「收到撤回通知 / 管理员 /recall」到「撤回自身消息（delete_msg）」形成可验证闭环，
且不得破坏其余 9 项已通过场景。

## 硬性要求
1. **先红后绿**：先新增一个能复现 S5 失败的回归用例（单测或集成测试），
   贴出它在**修复前真实失败**的输出（红），再修复，再贴修复后通过（绿）。
   禁止只补实现不补测试。
2. 修复方案要从**事件分发链路**入手（notice → 会话事件 → agent 工具面 → OneBot action），
   不要只在提示词层面打补丁；若涉及权限边界，须与现有分级授权语义一致
   （`operator_id`/管理员判定不得放宽）。
3. 保持既有 9 项行为不回退；如改动影响 `capability-gaps` 或 SPEC 描述，同步更新文档。
4. 三道门禁全绿并附数字：
   - `cargo fmt --check`（在仓库根，`--locked`）
   - `cargo clippy --locked --workspace --all-targets -- -D warnings`
   - `cargo test --workspace --locked --no-fail-fast`
5. **只在本地 commit，绝不 push**；不要改生产配置/数据库/服务；不要动树莓派上正在运行的二进制。
6. 产出 `V3-B19-REPORT.md`（含：红→绿对照、改动清单、门禁数字、以及一段**在树莓派复验的命令**）。

## 复验方式（写进报告）
树莓派将按你给出的命令重跑该 E2E（隔离环境）。请在报告中明确：
- 复验所需的最小隔离条件（PG 容器/端口、HOME、只读 LLM 配置借用的字段名）；
- 若 mc99 无法原样复跑端到端，则提供**等价的自动化断言**（能被树莓派执行的脚本/测试），
  并诚实标注哪一部分是单元级、哪一部分是端到端。

## 交付
- 分支 `feat/v3.0` 上的新提交（本地）
- `V3-B19-REPORT.md`
