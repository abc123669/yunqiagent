# 任务：3.0 发布马拉松 · B7 — GAP-09 yq-plugin 策略 + GAP-10 Windows 一致性

## 本批范围
1. GAP-09：给出 3.0.0 明确策略（接入运行时 或 文档标注实验性），并落地所选分支的最小闭环
2. GAP-10：统一 Windows 下 HOME→USERPROFILE 配置回退顺序，消除 CLI/Worker 分叉；Windows 实机冒烟若无法做，写明边界

## 通用规则（每批都适用）
- 先读 `/home/yunqi/yunqiagent-main/V3-GAP-REPORT.md` 中对应 GAP 条目的「缺口描述 / 对应代码位置 / 验收标准」，按验收标准执行。
- 改前跑一遍现状并贴输出，改后再跑；新行为必须配自动化测试，且先验证测试在旧实现下真实失败（红灯）再修（绿灯）。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B7-REPORT.md`（改动清单、改前/改后实证、门禁数字、遗留阻塞），并 git commit。
