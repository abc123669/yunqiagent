# 双车道协调

两名编码代理并行时，先改本文件的「当前占用」，再写代码。同一路径族同时只有一条有效认领。

维护署名：云栖。本文件与仓库同许可（BUSL-1.1，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）。既有版权与上游声明保持原样。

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

- 2026-12-14 02:25 起的 Lane A 占用（`patrol/reminder-dst`）：重复提醒的下一次按**目标那一天的真实本地偏移**解析——跨夏令时仍落在本地同一钟点（不再沿用设提醒那一刻的旧偏移），春季缺口日顺延到缺口之后的第一分钟（通常 03:00）而不是让整条系列静默断掉，秋季重叠取较早的一次；生产传 `chrono::Local`，测试用 `chrono_tz` 具名时区。只碰 `crates/yq-life/src/reminders.rs`、`crates/yq-life/Cargo.toml`、`Cargo.lock`、`crates/yq-cli/src/main.rs`、`crates/yq-cli/src/life_cli.rs`、`docs/capability-gaps.md`、`docs/upgrade-ledger.md` 与本文件。随本 PR 合入后释放。

- 2026-12-13 09:40 起的 Lane A 占用（`patrol/tui-notice`）：主动性「即时推送」的另一半——TUI 宿主每 30 秒轮询通知收件箱，新通知以「通知」署名直接落进对话（`TuiEvent::Notice`，TUI 不碰文件系统，退出时随 worker 一起 abort，不打断正在进行的回答）。只碰 `crates/yq-tui/src/lib.rs`、`crates/yq-tui/src/app.rs`、`crates/yq-cli/src/main.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 08:55 起的 Lane A 占用（`patrol/desktop-notify`）：主动性「即时推送」——把通知收件箱接到系统通知中心：`yq notices --desktop` 弹一次，`--watch <秒>` 常驻轮询、新通知一到就弹；Linux 走 `notify-send`、macOS 走 `osascript`，不经过 shell、2 秒超时即收场、没有可用后端时如实说不支持（Windows 未做）。只碰 `crates/yq-cli/src/desktop_notify.rs`、`crates/yq-cli/src/main.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 06:55 起的 Lane A 占用（`patrol/remote-chat-tools`）：工具面「远程聊天的受信工具面」——QQ / 官方通道从 `memory` / `todo` 扩到 `memory` / `todo` / `time` / `ask`，固定区前缀与运行时 retain 改为同一张表（`REMOTE_CHAT_DEFS` / `REMOTE_CHAT_TOOLS`），前两个工具字节不变。只碰 `crates/yq-core/src/tools/mod.rs`、`crates/yq-cli/src/agent.rs`、本文件与 `docs/capability-gaps.md`。已随 [#138](https://github.com/abc123669/yunqiagent/pull/138) 合入 `main`（`3d71fa5`），占用已释放。
- 2026-12-13 07:20 起的 Lane A 占用（`patrol/scene-hint`）：人格与语气「读空气」的场合这一半——用户本地时间落在深夜 `[23:00, 06:00)` 时，在动态区尾部追加一行收敛提示（`scene_hint` / `current_scene_hint`），不判情绪、不猜用户在做什么。只碰 `crates/yq-core/src/prompt/scene.rs`、`crates/yq-core/src/prompt/mod.rs`、`crates/yq-core/src/lib.rs`、`crates/yq-cli/src/agent.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

快照时间：2026-12-09 06:22 +08。[#45](https://github.com/abc123669/yunqiagent/pull/45)（`dist-04/hub-lib-db-tests`，把 yq-hub 三条库内真库用例接进 CI）已合入 `main`（`ee56364`）。这只是回归覆盖，不是 soak，DIST-04 仍是部分修复。[#46](https://github.com/abc123669/yunqiagent/pull/46)（`patrol/hub-wait-retry-capacity`，满载等待区分「别处已领走」，`hub submit --wait` 满载后继续重试领取）已合入 `main`（`f2cc3f14`），下面 Lane A 这一行占用已释放。[#31](https://github.com/abc123669/yunqiagent/pull/31) 已合入 `main`（`73c05a12`），二进制包路径的占用已释放。

| 代理 | 车道 | 分支 | 触及路径 | PR | 开始（Asia/Shanghai） |
| --- | --- | --- | --- | --- | --- |
| 小云 | A | patrol/reminder-dst | `yq-life/src/reminders.rs`、`yq-life/Cargo.toml`、`yq-cli/src/{main,life_cli}.rs`、`docs/{capability-gaps,upgrade-ledger}.md` | [#161](https://github.com/abc123669/yunqiagent/pull/161) | 2026-12-14 02:25 |
| （空，待云栖点名） | B | — | — | — | — |

- 2026-12-13 05:45 起的 Lane A 占用（`patrol/probe-retry`）：构建可靠性——`registry::probe_path` 探测失败（启动错误 / 超时 / 非零退出）重试一次并把最后一次原因写进 debug 日志；起因是 PR #136 的 `fmt + clippy + test` 里 `adapters::agy::tests::agy_detect_and_recover_contract` 偶发失败（重跑即过）。只碰 `crates/yq-hub/src/registry.rs` 与本文件。随本 PR 合入后释放。

- 2026-12-13 05:05 起的 Lane A 占用（`patrol/search-regex`）：工具面「检索正则」——`search` 增加 `regex` 开关（`RegexBuilder`，大小写不敏感、编译程序上限 1 MiB、非法模式如实报错），默认子串语义逐字不变。只碰 `crates/yq-core/src/tools/search.rs`、`Cargo.toml`、`crates/yq-core/Cargo.toml`、`Cargo.lock`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 04:25 起的 Lane A 占用（`patrol/ask-tool`）：工具面「向用户提问的通道」——新增 `ask` 工具（校验并渲染问题，`options` 最多 6 条），**暂停语义放在 Agent 循环**（执行成功即结束本轮、问题原样作为答复返回；失败与被 `/stop` 打断照常回灌），追加在工具索引 12，前十二个工具字节不变。只碰 `crates/yq-core/src/tools/ask.rs`、`crates/yq-core/src/tools/mod.rs`、`crates/yq-cli/src/agent.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 03:55 起的 Lane A 占用（`patrol/docs-persona-card-sync`）：纯文档修正——`docs/capability-gaps.md` 人格一节仍写着「系统提示里写死胡桃角色卡」，但 2026-12-12 的双轨改造后固定区已改由 `Persona` 渲染、`SYSTEM_PROMPT` 只剩测试在用；把现状与那一行缺口改回与代码一致。只碰本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 03:20 起的 Lane A 占用（`patrol/tone-adaptive`）：人格与语气「没读空气」的确定性一半——用户最近几条都很短时，在动态区尾部追加一行压短提示（`brevity_hint`）。只碰 `crates/yq-core/src/prompt/style.rs`、`crates/yq-core/src/prompt/mod.rs`、`crates/yq-core/src/lib.rs`、`crates/yq-cli/src/agent.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 02:55 起的 Lane A 占用（`patrol/notices-inbox`）：把 Life 循环与定时提醒落盘的通知接到前台——新增 `crates/yq-cli/src/notices.rs` 收件箱（已读偏移落盘、只消费完整行）与 `yq notices` 子命令，REPL 启动播报未读。只碰 `crates/yq-cli/src/notices.rs`、`crates/yq-cli/src/main.rs`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-13 02:35 起的 Lane A 占用（`patrol/time-tool`）：工具面「独立时间工具」——新增 `time` 工具（`now / convert / add / diff`，IANA 时区 + 夏令时空档与重复段处理），追加在工具索引 11，前十个工具字节不变。只碰 `crates/yq-core/src/tools/time.rs`、`crates/yq-core/src/tools/mod.rs`、`Cargo.toml`、`crates/yq-core/Cargo.toml`、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-12 20:55 起的 Lane A 占用（`patrol/ci-toolchain-components`）修复 #119 锁定 1.90.0 minimal 后 CI 的连环失败：补 rustfmt/clippy 组件、整理 #118 未格式化代码、clippy 1.90 兼容、WASM 轨单独用 1.97.0。该片随 [#120](https://github.com/abc123669/yunqiagent/pull/120) 合入，占用行已在本 PR 内释放。

- 2026-12-12 23:20 起的 Lane A 占用（`patrol/search-tool`）：工具面「文件检索」——新增纯 Rust 的 `search` 工具（按名/按内容，不跟随符号链接），追加在索引 10。只碰 `crates/yq-core/src/tools/search.rs`、`tools/mod.rs` 的注册与固定区渲染、本文件与 `docs/capability-gaps.md`。随本 PR 合入后释放。

- 2026-12-12 22:30 起的 Lane A 占用（`patrol/fetch-tool`）：工具面第 6 项「前台联网取页」——把 `explore` 的白名单与 `<untrusted>` 包裹上收到 `yq_core::net`，新增 `fetch` 工具并接 `Explorer` 真抓取。触及 `crates/yq-core/src/net.rs`、`crates/yq-core/src/tools/fetch.rs`、`crates/yq-core/src/tools/mod.rs`、`crates/yq-life/src/explore.rs`、`crates/yq-cli/src/main.rs`、`desktop.rs`、`agent.rs`、本文件与 `docs/capability-gaps.md`。PR 见下表补链；合入后释放。

- 2026-12-12 21:40 起的 Lane A 占用（`patrol/quickstart-worker-selfcheck`）：在 quickstart 补一节「确认 worker 在跑」——`systemctl --user is-active` + `yunqiagent workers` 两条命令，明确「unit active 且 status=online 才算在跑」。起因是真机记录里重启段是空的，不能据此判断 worker 是否起来了。只改文档，不碰代码。该片已随 [#121](https://github.com/abc123669/yunqiagent/pull/121) 合入 `main`（`0c7288a`），占用行已释放。

分支或 PR 一旦出现，由占着这一行的代理把 `尚未推送` / `TBD` 改成实链。

备注：

- 2026-12-09 06:35 起的 Lane A 占用（`patrol/route-reserve-in-flight-claims`，路由按执行器预留在途领取 + 容量全满时留在队列）已随 [#48](https://github.com/abc123669/yunqiagent/pull/48) 合入 `main`（`0e61fb6`），占用行已释放。#48 之后的评审指出：把未回填的 auto 行按最坏情况算进每个候选，会让一整批领取互相判定全满并退回队列。本轮 Lane A 在 `patrol/atomic-executor-reservation` 改为在容量 advisory 锁内按优先序写入具体执行器。该片已随 [#50](https://github.com/abc123669/yunqiagent/pull/50) 合入 `main`（`61b80d2`），占用行已释放。尚未预留的 auto 领取不摊到每个候选；已经在跑但仍是 auto 的旧行按最坏情况计入每一个候选。
- SEC-04：[#27](https://github.com/abc123669/yunqiagent/pull/27) 已合入 `main`（`74b3079`）。上一行占用已释放，不再占着检查点 / 工具证据 / 控制台脱敏路径。[#32](https://github.com/abc123669/yunqiagent/pull/32) 已合入 `main`（`01bc95d`）：检查点参数预览先脱敏再截断，TUI 错误事件同样脱敏。仍是部分修复，不是一条占用。
- SEC-05：[#25](https://github.com/abc123669/yunqiagent/pull/25) 已于 2026-12-08 21:15 +08 合入 `main`（`081ba1a`）。这是部分修复，不是一条占用。后续加深从这条 `main` 另开小片。
- LIFE-01：[#28](https://github.com/abc123669/yunqiagent/pull/28) 已合入 `main`（`df99c05`）。部分修复，不是一条占用。真实 QQ 送达未验收。原先占着 life 路径的那一行已释放。
- DIST-04 仍是部分修复。[#24](https://github.com/abc123669/yunqiagent/pull/24) 只让两条真库用例可在 CI 里跑。soak 未验收。
- 第一版可用文档：[#29](https://github.com/abc123669/yunqiagent/pull/29) 已合入 `main`（`fa28cc1`）。占用行已释放。`docs/first-usable.md` 是朋友入口，不是验收。[#30](https://github.com/abc123669/yunqiagent/pull/30) 已合入 `main`（`79f605a`），只做这行释放。二进制包 [#31](https://github.com/abc123669/yunqiagent/pull/31) 已合入，上面那一行占用已释放。
