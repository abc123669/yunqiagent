# 任务：3.0 发布马拉松 · B12 — 老项目盘点与归档（mc99 历史目录）

## 本批范围
1. 盘点 mc99 上 ~/yunqiagent-{desktop,distributed,official-dev,partner-dev,providers,src-v2,src-v3,work} 的 git 状态与可复用价值
2. 产出 ARCHIVE-REPORT.md：逐目录给「并入 feat/v3.0 / 归档保留 / 废弃」结论与依据；有价值的差异并入主线，不要直接删

## 通用规则（每批都适用）
- 先读 `/home/yunqi/yunqiagent-main/V3-GAP-REPORT.md` 中对应 GAP 条目的「缺口描述 / 对应代码位置 / 验收标准」，按验收标准执行。
- 改前跑一遍现状并贴输出，改后再跑；新行为必须配自动化测试，且先验证测试在旧实现下真实失败（红灯）再修（绿灯）。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B12-REPORT.md`（改动清单、改前/改后实证、门禁数字、遗留阻塞），并 git commit。
