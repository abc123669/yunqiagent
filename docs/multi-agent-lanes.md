# 双车道协调

两名编码代理并行时，先改本文件的「当前占用」，再写代码。同一路径族同时只有一条有效认领。

维护署名：云栖。本文件与仓库同许可（MIT OR Apache-2.0）。既有版权与上游声明保持原样。

## 目标

推向第一版可用的正式发布。范围是 CLI、核心和服务。桌面和 TUI 可选，不挡住这条线。

DIST-04 仍是部分修复。2/6/24 小时 soak、跨机和断电都还没有验收。软件控制，以及 [#24](https://github.com/abc123669/yunqiagent/pull/24) 接进 CI 的两条真库用例，都不是 soak 通过。没有浸泡证据，就保持未验收。

## 车道

**Lane A · 小云（巡查例程 + 其云端 agent）** 默认负责：

- SEC-04 剩余脱敏
- Hub 适配器、事件、取消的正确性
- LIFE-01
- serve-api 与打包文档
- 本协调文件
- 巡查发现的安全或正确性小修

**Lane B · 并行 Agent（云栖另排）** 默认负责：

- SEC-05 后续加深（站在已合入的 [#25](https://github.com/abc123669/yunqiagent/pull/25) 上，一小片一小片做）
- DIST-04 真库 / soak 证据与脚本
- lean settings CLI
- HUB 可恢复工作台与动态能力发现

Lane B 还没有被点名时，Lane A 可以暂做空着的门禁项。开写之前必须先在「当前占用」登记。

## 认领

写代码前改下面的表，填上：代理名、车道、分支、触及的 crate / 路径、PR 链接或 `TBD`、开始时间（Asia/Shanghai）。

同一路径族只能有一条有效认领。已有认领盖住你要碰的路径，就停，换一片。合入或明确放弃后，删掉该行或标成已释放。

本文件是共享登记板。改自己那一行不算抢占产品路径。不要把 `docs/multi-agent-lanes.md` 写成某条产品切片的独占路径。两人同时改表时，后推的人先接到最新 `main`。

## PR

- 一个 PR 只做一片。
- 标题和正文用中文。
- 合入前先接到最新 `main`（rebase 或 merge 均可）。
- 不要 force-push 到 `main`。
- 不要再开第二份与 SEC-05 重叠的大 PR。[#25](https://github.com/abc123669/yunqiagent/pull/25) 已合入。[#23](https://github.com/abc123669/yunqiagent/pull/23) 已关闭且未合入，不要把它复活成第二份。

## 合并

CI 全绿，并且和仍在认领中的路径没有冲突，就可以合。云栖已授权忙时直合。

只为堵住灾难性问题的安全修复，仍可单独自动合并。范围限于那一个修复。

## 避免重做

开工前先 `gh pr list`，并读开着的 PR。已有 PR 覆盖这一片，就去补那个 PR，或等它合入。不要平行再开一份。

## 当前占用

快照时间：2026-12-08 21:28 +08。当时没有开着的 PR。

| 代理 | 车道 | 分支 | 触及路径 | PR | 开始（Asia/Shanghai） |
| --- | --- | --- | --- | --- | --- |
| Lane A · LIFE-01 | A | `cursor/life-01-share-delivery-1d45` | LIFE-01 分享 claim 与送达：`crates/yq-life/src/lib.rs` 的候选投递；`crates/yq-life/src/store.rs` 的 `life_notifications`；`crates/yq-life/src/share_delivery.rs`；`crates/yq-cli/src/life_cli.rs` 的 `LifeNotifier::deliver` 分片；`crates/yq-db/migrations/023_life_share_delivery.sql`；`crates/yq-db/src/lib.rs` 里确认迁移 023 已嵌入；`docs/upgrade-ledger.md` 的 LIFE-01。CI 补了一处 `crates/yq-hub/src/adapters/dsh.rs` 的 ETXTBSY 重试，不是 Hub 功能改动。不改 SEC-04 脱敏，不改 SEC-05 confine | [#28](https://github.com/abc123669/yunqiagent/pull/28) | 2026-12-08 21:28 |
| （空，待云栖点名） | B | — | — | — | — |

分支或 PR 一旦出现，由占着这一行的代理把 `尚未推送` / `TBD` 改成实链。

备注：

- SEC-04：[#27](https://github.com/abc123669/yunqiagent/pull/27) 已合入 `main`（`74b3079`）。上一行占用已释放，不再占着检查点 / 工具证据 / 控制台脱敏路径。
- SEC-05：[#25](https://github.com/abc123669/yunqiagent/pull/25) 已于 2026-12-08 21:15 +08 合入 `main`（`081ba1a`）。这是部分修复，不是一条占用。后续加深从这条 `main` 另开小片。
- DIST-04 仍是部分修复。[#24](https://github.com/abc123669/yunqiagent/pull/24) 只让两条真库用例可在 CI 里跑。soak 未验收。
