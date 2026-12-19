# 任务：YunqiAgent 产品化冲刺 · B13 — 产品化·上线门槛与首次启动引导

## 本批范围
1. 新增 `docs/release-criteria.md`：定义「可上线」的必备项与可标注边界项，逐条可勾选（依据 `docs/PRODUCT-GAPS.md` 的 P-1..P-7）
2. 首次启动引导：检测到空配置/空库时给出引导（生成模板 + 如何开启生活系统 + 隐私边界与可关闭声明）；`[life]` 默认策略与 README/quickstart 对齐

## 通用规则（每批都适用）
- 改前跑现状并贴输出，改后重跑；新行为必须配自动化测试，先红后绿。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务；凭据不进提交与报告。
- 交付：`/home/yunqi/yunqiagent-main/V3-B13-REPORT.md`，并 git commit。
