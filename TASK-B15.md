# 任务：YunqiAgent 产品化冲刺 · B15 — 产品化·性能预算实测（P-4）

## 本批范围
1. 实现可复现的性能采集脚本（启动时间、空闲/负载 RSS、记忆检索延迟分布、缓存命中率统计），对照 SPEC §17 预算出报告
2. 超标项给出原因与改进建议；所有数字必须是实测输出

## 通用规则（每批都适用）
- 改前跑现状并贴输出，改后重跑；新行为必须配自动化测试，先红后绿。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B15-REPORT.md`，并 git commit。
