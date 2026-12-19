# 任务：YunqiAgent 产品化冲刺 · B14 — 产品化·真实长跑浸泡（P-3）

## 本批范围
1. 用隔离 PG + 真二进制跑 `stage3_soak` 长档（目标 2h，最短 30 分钟起），按采样间隔记录 RSS/FD/线程/PG 连接/吞吐/错误率
2. 补 `stage2_network_smoke.py` 的长跑重复版本；产出数据表与结论，达不到 2h 如实写实际时长与边界

## 通用规则（每批都适用）
- 改前跑现状并贴输出，改后重跑；新行为必须配自动化测试，先红后绿。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-BATCH14-REPORT.md`，并 git commit。
