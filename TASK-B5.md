# 任务：3.0 发布马拉松 · B5 — GAP-08 文档漂移 + GAP-11 systemd 模板风险

## 本批范围
1. GAP-08：README/first-usable/rd-status/upgrade-ledger/quickstart 全部版本号、测试计数、工具链与 gateway/vision/remote_auth/compaction 入口对齐 3.0.0 源码
2. GAP-11：清理 install-official.sh 误执行风险（加显式确认开关 + 参数化路径），补 gateway/worker 标准 unit 模板并与 deploy-runbook 对齐

## 通用规则（每批都适用）
- 先读 `/home/yunqi/yunqiagent-main/V3-GAP-REPORT.md` 中对应 GAP 条目的「缺口描述 / 对应代码位置 / 验收标准」，按验收标准执行。
- 改前跑一遍现状并贴输出，改后再跑；新行为必须配自动化测试，且先验证测试在旧实现下真实失败（红灯）再修（绿灯）。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B5-REPORT.md`（改动清单、改前/改后实证、门禁数字、遗留阻塞），并 git commit。
