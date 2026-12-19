# 任务：3.0 发布马拉松 · B10 — GAP-15 性能基线 + GAP-16 中文检索评估

## 本批范围
1. GAP-15：补可复现的性能采集脚本（启动时间/空闲与负载 RSS/检索延迟/缓存命中率），出真实基线数据对比 SPEC §17 预算
2. GAP-16：zhparser/pg_trgm 取舍评估与文档口径；真实中文数据集关键词 vs 混合向量 RRF 召回对比数据

## 通用规则（每批都适用）
- 先读 `/home/yunqi/yunqiagent-main/V3-GAP-REPORT.md` 中对应 GAP 条目的「缺口描述 / 对应代码位置 / 验收标准」，按验收标准执行。
- 改前跑一遍现状并贴输出，改后再跑；新行为必须配自动化测试，且先验证测试在旧实现下真实失败（红灯）再修（绿灯）。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B10-REPORT.md`（改动清单、改前/改后实证、门禁数字、遗留阻塞），并 git commit。
