# 任务：YunqiAgent 产品化冲刺 · B16 — 发布工程与许可定案（P-5）

## 本批已拍板的决定（照做，不要另起方案）
1. **许可证定为 BUSL-1.1**（Business Source License 1.1），并按 SPEC §二「商用需授权，其余自由」的口径落地：
   - `LICENSE` 使用标准 BSL-1.1 全文；附加条款中 **Change License = Apache-2.0**，
     **Change Date = 各版本发布日 + 4 年**（BSL 允许的最长，兼顾保护期与开源承诺）。
   - 在 `LICENSE-NOTICE` 写明：非商用场景按 BSL 默认自由使用；**商用授权联系方式留作者字段**（写「云栖 · 见仓库 README 联系方式」，不要编造邮箱/电话）。
   - 全仓库源码头按现有约定补齐许可证头（若现状缺失）。
2. **发布产物标准化**：打包脚本产出 `SHA256SUMS`（含校验命令说明）、统一版本号一致性检查（二进制 `--version` / 包名 / 标签三处一致）。
3. **升级与回滚演练**：用隔离环境真机演一次（备份配置+数据 → 升级 → 冒烟 → 回滚 → 再冒烟），记录命令与结果；写入 `docs/release-rollback.md`。
4. **RELEASE-NOTES 改写**为对外可读的上线路径：新装用户怎么装、怎么升、怎么回滚、在哪反馈。

## 通用规则
- 改前跑现状并贴输出，改后重跑；涉及脚本/行为变更需配测试或真机实证。
- 收尾必跑三道门禁并贴真实数字：`cargo --locked fmt --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked --no-fail-fast`。
- 红线：只在 `feat/v3.0` 本地 commit，**不 push**；不动 `~/.yunqiagent/` 与生产服务。
- 交付：`/home/yunqi/yunqiagent-main/V3-B16-REPORT.md`，并 git commit。
