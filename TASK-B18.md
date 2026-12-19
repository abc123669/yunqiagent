# 任务：YunqiAgent 产品化冲刺 · B18 — 产品化·伙伴感回归与长尾决策（P-6/P-7）

## 本批范围
1. 把 `evaluate_partner_suite` 扩展出「上线门槛版」：新增真实会话回放、跨天召回、打扰克制、OOC 拦截用例
2. 对 P2 长尾（MCP / Hub 实时心跳 / 检查点自动对账 / zhparser）逐项给「3.0.x 纳入」或「3.1 路线」结论并在 README/SPEC 固化

## 通用规则（每批都适用）
- 改前跑现状并贴输出，改后重跑；新行为必须配自动化测试，先红后绿。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B18-REPORT.md`，并 git commit。
