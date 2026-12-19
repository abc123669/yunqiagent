# 任务：yunqiagent 3.0 发布冲刺

目标：把当前仓库（分支 feat/partner-evolution，HEAD b44c360）推进到可发布的 **3.0.0** 版本。

## 第一步（本轮只做这个，别扩大范围）
1. 通读 docs/ 下验收与状态文档：capability-gaps.md、rd-status.md、stage3-acceptance.md、soak-acceptance.md、first-usable.md、upgrade-ledger.md，以及仓库根 README.md / SPEC.md。
2. 运行全量测试（例如 cargo test --workspace，必要时 cargo check 先过编译）。记录真实结果：通过数/失败清单/编译错误。
3. 产出 `V3-GAP-REPORT.md`：离「3.0 发布」还差什么。每条含：缺口描述、对应代码位置、验收标准、优先级(P0/P1/P2)、预计改动面。必须基于你实际跑出来的结果和文档，不要编。

## 红线
- 不要 push 到远端（github/gitea），只在本地 git commit。
- 不改 ~/.yunqiagent/ 生产配置，不动生产服务。
- 编译工具链用仓库 rust-toolchain.toml 指定的版本；若 cargo 卡在下载工具链，先报告再换 1.90.0。

## 交付
完成后在本目录留下 V3-GAP-REPORT.md，并用一段话总结：当前能否编译、测试通过率、最大阻塞项。
