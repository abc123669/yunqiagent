# 任务：3.0 发布马拉松 · B9 — GAP-14 检查点对账压测 + GAP-17 工具长尾

## 本批范围
1. GAP-14：/stop 多工具并发退出窗口的确定性回滚压测；检查点恢复的人工确认对账流程与边界测试
2. GAP-17：fetch 同 URL 短时缓存、search 可选正则、时区换算工具、gateway sessions messages 返回最新 compaction 摘要

## 通用规则（每批都适用）
- 先读 `/home/yunqi/yunqiagent-main/V3-GAP-REPORT.md` 中对应 GAP 条目的「缺口描述 / 对应代码位置 / 验收标准」，按验收标准执行。
- 改前跑一遍现状并贴输出，改后再跑；新行为必须配自动化测试，且先验证测试在旧实现下真实失败（红灯）再修（绿灯）。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B9-REPORT.md`（改动清单、改前/改后实证、门禁数字、遗留阻塞），并 git commit。
