# 任务：YunqiAgent 产品化冲刺 · B17 — 真实渠道端到端验收（P-1，已拍板路线）

## 已拍板的路线（照做）
- **不得触碰生产入口**：QQ 官方 `1903780610`(YUNQI) 与 `1905278430`(云栖bot) 的现网连接与配置一律只读参考；本批用**独立隔离实例**验收。
- **主路径：OneBot v11 协议级端到端**。在 mc99 上用隔离 HOME + 隔离测试库起 `yunqiagent serve`（或 `serve-official` 的测试配置），
  并实现一个 **OneBot v11 反向 WS 模拟端**（放在 `scripts/` 下，作为测试工具，不进主运行时）：
  能注入真实结构的消息事件（私聊/群聊/图片/撤回）、接收并断言 agent 发出的 API 调用（发消息/撤回/心率回执）。
  端到端跑通：**收到消息 → LLM 真实应答 → 回复送达 → 主动分享 → 定时提醒 → `/request-write` + `/confirm` 提权 → 失败降级**。
  所有断言要有真实日志，失败用例必须复现得出。
- **次路径**：若环境允许接真实 QQ 小号，追加一段真号验收（可选，不能跑就写清楚缺什么）。
- 产出**上线验收 checklist**（可重复执行），含每条用例的命令、期望、实际输出位置。

## 通用规则
- 改前跑现状并贴输出，改后重跑；新行为配自动化断言，先红后绿。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务。
- 交付：`/home/yunqi/yunqiagent-main/V3-B17-REPORT.md`，并 git commit。
