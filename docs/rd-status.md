# YunqiAgent 3.0.0 研发状态

本文件是当前阶段的活台账。只记录已经在仓库里发生并经实测的事。没有跑过的验收保持未验收。

## 基线

- 仓库：https://github.com/abc123669/yunqiagent
- 工作区版本：**`3.1.0`**（基于 `3.0.0` 并入上游 `main`，19 个 Rust crate，PostgreSQL 迁移 `001`–`030` 共 30 个，含 `024`–`029` 伙伴/压缩与 `030` 提醒抢占/重复，分布式协议 **v3**）
- 当前发布冲刺分支：**`feat/v3.0`**（在 `feat/partner-evolution` 基础上完成 3.0.0 封版前冲刺：全量 `rustfmt`、版本与打包流升级至 `3.0.0`、`yunqiagent gateway` 安全加固、40/40 隔离真库验证、5 分钟短档 soak + 单机断连模拟、文档与 `systemd/` 模板对齐）
- 工具链：仓库根目录 `rust-toolchain.toml` 锁定 **`rustc 1.90.0`**（含 `rustfmt`、`clippy` 组件）；根 `Cargo.toml` 声明 `rust-version = "1.85"`、edition 2024。可选 `yq-plugin --features wasm` 仅在 CI 单一步骤使用 `1.97.0`（因 `wasmtime 51` 要求 `rustc >= 1.97`）。
- 历史操作基线：`main` @ `6801455`（PR #1 合入协议 v3 与迁移 022）及 `812c670`（2026-12-11 真机 v11→v23 部署实测）。发布与回滚见 `docs/release-rollback.md`，soak 与跨机入口见 `docs/soak-acceptance.md`。
- 维护署名：云栖。既有版权与上游声明保持原样。

## 3.0.0 核心能力与入口状态

| 模块 / 入口 | 源码位置与配置 | 状态 |
|---|---|---|
| **伙伴级演进（迁移 `024`–`028`）** | `024_constrained_delegation.sql` ~ `028_partner_evolution.sql`、`yq-memory` / `yq-actor` / `yq-life` | ✅ 已实现并通过单测与独立 PG16+pgvector 真库集成测试 |
| **上下文压缩引擎 v2（迁移 `029`）** | `[compaction]` / `YQ_AUTO_COMPACT*`、`crates/yq-core/src/compaction.rs`、`crates/yq-db/src/compaction.rs` | ✅ 已实现（自适应水位 + Stage 1 观测遮罩 + Stage 2 六槽位摘要 + 压缩前记忆外溢 + 五端跨重启恢复），通过不变量压测与真库回归 |
| **统一跨端网关（`yunqiagent gateway`）** | `[gateway]` / `YQ_GATEWAY_TOKEN`、`crates/yq-cli/src/gateway.rs` | ✅ 已实现并完成 3.0 安全加固（非回环空 token fail-closed 拒启、同会话并发锁 HTTP `409`/WS `busy`、HTTP 15s 读超时与 1 MiB `413` 限流、错误脱敏） |
| **多模态视觉（`[vision]`）** | `[vision]`（`enabled`/`detail`/`max_images`）、`crates/yq-cli/src/config.rs`、`crates/yq-llm` | ✅ 已实现 OpenAI Vision `image_url` / 本地图片 base64 与非视觉模型优雅降级 |
| **远程分级授权（`[remote_auth]`）** | `[remote_auth]`、`crates/yq-cli/src/remote_auth.rs`、`/request-write` + `/confirm <code>` | ✅ 已实现私聊管理员只读直通 + 写操作一次性确认码门禁（群聊永不提权）；缺真实线上平台复验 |
| **systemd 参数化模板与安装保护** | `systemd/install-official.sh`、`systemd/yunqiagent{,-official,-kenkin,-gateway,-worker}.service` | ✅ 已清理旧主机硬编码，默认 fail-closed 要求 `--i-understand-override`，补齐 `gateway`/`worker` 标准模板并与 `docs/deploy-runbook.md` 对齐 |

## 分布式（DIST-01 ~ DIST-04）目标状态

| 目标 | 状态 |
|---|---|
| DIST-01 启动围栏：未授权的 v2 预约可以自动重领，已授权或旧协议尝试进入 recovering | 规则保持不变，相关单测与真库回归通过。多机验收原本就未关闭 |
| DIST-02 事件按连续序号应用 | ACK 规则保持不变，相关单测与真库回归通过 |
| DIST-03 进程树、续租确认、验收取消 | 仍是部分修复。Unix 侧 bash/备份/Hub/Worker 已按进程组隔离；Windows 侧仅 Worker 有 Job Object，跨机器和真实掉电未验收 |
| DIST-04 离线预算、租约撤销通知、可重放标记 | 软件控制与隔离真库回归已全部通过；300s 短档 `stage3_soak` 与本机 TCP 中继/`SIGSTOP`/`SIGKILL` 演练通过；真实双机断电浸泡未做，条目保持**部分修复 / 未验收** |
| DIST-04 真实多机断电压力测试与 2/6/24h 正式长档 soak | **未做，未验收** |

## DIST-04 软件控制要点（协议 v3 / 迁移 022）

1. `LeaseRenewed` / `RevokeLease`。匹配的执行器收到撤销后进入 `TaskControl::Fence`，事件种类是 `LeaseFenced`。操作员取消仍是 `ExecutionCancelled`。
2. `replay_capability`。缺省为 `unproven`。只有字符串 `proven` 写入尝试的 `replay_capable`。确认重放对未证明的尝试返回 `ReplayNotProven`。有执行证据时，`start_fenced` 也不再自动重领。
3. 连接还在时，未应答续租的预算是 60 秒，且不超过授予的 `lease_expires_at`。断线后的停止点是 `lease_expires_at` 加 15 秒宽限。协议是 v3，注册阶段双方都拒绝非 v3 对端。

当前没有任何适配器标成 `proven`。

## 已执行的 3.0.0 验证（`feat/v3.0`，2026-12-15）

Rust 工具链：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循 `rust-toolchain.toml`）。

### 1. 工作区三道门禁

```text
cargo --locked fmt --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --workspace --locked --no-fail-fast
```

实测结果：
- `cargo --locked fmt --check`：通过（退出码 `0`）
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：通过（0 errors、0 warnings）
- `cargo test --workspace --locked --no-fail-fast`：**1208 passed / 0 failed / 41 ignored**（含 1 项 doctest；41 条 ignored = 40 条真库集成用例 + 1 条 `opencode serve` 实机用例）

### 2. 独立隔离 PostgreSQL 16 + pgvector 真库集成测试

在一次性隔离容器（PostgreSQL `16.15` + `vector 0.8.7`，每条用例独立新建并销毁空库）上执行：
- 既有 32 条真库用例（含 `upgrade_db` `011→029`、`provider_failover_db`、`steer_commands_db`、`capacity_claim_db`、`terminal_state_db`、`scoped_memory_db`、`stage3_soak` 等）：**32 / 32 通过**；
- 新增 `024–029` 迁移与伙伴/压缩仓储真库集成测试（已接入 `.github/workflows/db-tests.yml`）：**8 / 8 通过**；
- 合计：**40 / 40 真库集成用例 100% 通过**（0 失败）。

### 3. 短档浸泡、单机断连与 3.0.0 打包实测

- `scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu --version 3.0.0 --tag v3.0.0`（B16 许可定案 BUSL-1.1 + 发布标准化）：通过二进制 `--version` / `Cargo.toml` / 包名 / 标签四重一致性校验（反向错配测试均 fail-closed 退出），产出 `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz`、顶层 `dist/SHA256SUMS`（`1/1` `sha256sum -c --strict` 通过）与包内 `SHA256SUMS`（`11/11` 通过，含 `LICENSE`、`LICENSE-NOTICE`、`LICENSE-APACHE` 与校验命令说明）；
- B16 隔离真机升级与回滚演练（`docs/release-rollback.md` §6、`V3-B16-REPORT.md`）：在独立临时目录与一次性 Docker PG16+pgvector 容器（`127.0.0.1:55446`）上完整演练 `0.1.0`（`8c0c1f7`，迁移 `001`–`023`）备份配置/数据/二进制 → 配对升级 `3.0.0`（迁移 `024`–`029`）→ 3.0.0 冒烟（含 `gateway` `/health` & `/api/v1/status`）→ 旧二进制拒接 029 库反向验证 → 保全增量 + 配对回退 + 新空库恢复快照 → `0.1.0` 回滚后再冒烟，全部通过且宿主机 `~/.yunqiagent/` 与生产容器零触碰；
- `stage3_soak` 可配置短档 `YQ_SOAK_SECONDS=300`（B4）：实跑 `304.03s`，61 条观察，`model_calls=0`，错误率 `0.00%`，RSS 恒定 `16,480 kB`，FD 恒定 `14`，PG 连接恒定 `3`；
- B14 30 分钟扩展长跑（`V3-BATCH14-REPORT.md`）：在两台独立隔离 PG16+pgvector 容器上使用 3.0.0 Release 真二进制并行执行：① `scripts/stage3_soak_runner.py --duration-seconds 1800 --gateway-bin target/release/yunqiagent` 实跑 `1804.471s`（30m04s），361 条观察 `model_calls=0`，错误率 `0.00%`，`stage3_soak` RSS 恒定 `8,140 kB`（波动 `0 kB`）/ FD `12` / 线程 `2` / PG 连接 `3`，伴随 `gateway` RSS `13,420→13,468 kB` / FD `12` / 30/30 探活平均 `1.80 ms`；② `scripts/stage2_network_smoke.py --rounds 0 --duration-seconds 1800` 实跑 `1801.599s`（30m02s），完成 **53 / 53 轮**断连重放与在线/离线取消循环（159 项任务，错误率 `0.00%`，Master RSS 均值 `12,039 kB` / Worker RSS 均值 `6,190 kB`）（**均低于 2h 正式门槛，不等价于 2h/6h/24h 正式长档及双物理机断电验收**）；
- B15 SPEC §17 性能预算实测（`V3-B15-REPORT.md`）：在严格按 SPEC §5 参数调优的隔离 PG16+pgvector 容器（`shared_buffers=64MB, work_mem=2MB, max_connections=20, jit=off`）与 3.0.0 Release 真二进制上执行 `scripts/perf_baseline.py` 全量采集：启动耗时 `yunqiagent --version` 热 `p50=2.698 ms / p99=3.246 ms`（`gateway` 就绪 `52.504 ms`，预算 `<200 ms`）；`gateway` 空闲 RSS `12.992 MB` / 240 请求 8 并发峰值 `13.566 MB`（0 错误，预算 `<80 MB` / `MemoryMax=150M`）；PG16 空闲 `45.91 MiB` / 25k 行 1024 维 HNSW 后 `124.3 MiB`（预算 `<150 MB`）；网关非 LLM HTTP `p99=8.547 ms`（预算 `<10 ms`）；`yq-heartbeat::spawn` 10 轮最大绝对抖动 `4.410 ms`（预算 `±1000 ms`）；补齐 `gateway` 用量采集接线后，真实 10 轮连续对话 `StaticPrefix`/`tools` 均 `10/10` 字节恒定、稳态 2~10 轮 LCP 缓存命中率 `96.01%`（`yunqiagent usage` 报表 `86.8%` 含冷首轮）；**超标项**：25,000 行混合向量检索 `p99=25.650 ms`（10,000 行 `54.331 ms`），经 `EXPLAIN (ANALYZE, BUFFERS)` 实证主瓶颈为 `rec` CTE（`9.808 ms`，缺 `(created_at DESC, importance DESC)` 索引致全分区 Seq Scan 及 `work_mem=2MB` 下 `475` 块临时文件溢出）与 1k–10k 向量预编译通用计划退化（100 万行规模、树莓派 aarch64 实机与外网真实 Provider 缓存命中率 `P-4.3` 均诚实保持未验收）；
- 本机断连演练：`scripts/stage2_network_smoke.py`、Worker `SIGSTOP`/`SIGCONT` 恢复、`SIGKILL` 对账转 `recovering` + `reconcile-task` 拒绝未证明重放、`dist04_cross_machine_drill.py --self-test`、`dist04_power_loss_soak.py --self-test` 全部通过（**不等价于双物理机断电验收**）。

## 已知风险与未验收边界

- 连接还在时，未应答续租满 60 秒会围栏，但不会超过授予租约。断线后的停止点是授予租约加 15 秒宽限，即使没有 `RevokeLease`。这仍然不是物理断开的同一瞬间。
- 执行器被本地围栏后，Master 要等到 `LeaseFenced` 入库或租约清扫，才会把仍在运行且未请求取消的尝试改成 recovering。断电若发生在回执写出之前，Master 只能靠原有租约过期。
- 非 v3 的 Worker 在注册时被拒绝，不能假定旧进程自己停掉执行器。Master 与 Worker 必须同版本配对升级/回滚。
- 进程树在 Windows Job 与 Unix 进程组上的终止路径尚未经双物理机真实掉电证明；Windows 侧除 Worker 外（bash/备份/Hub）仍只收直接子进程。
- `yq-plugin` 在 3.0.0 定位为实验性独立库组件（未接入运行时，热插拔接入延后至 3.1；可选 `--features wasm` 需 `rustc >= 1.97`，与工作区 `1.90.0` 隔离）；**`yq-mcp`（GAP-12）正式决策不纳入 3.0.0 / 3.0.x，归入 3.1 路线图**（不含 `crates/yq-mcp` 且不加载 `mcp_servers.toml`，评估依据与 3.1 准入条件见 `docs/mcp-roadmap.md`）；**Windows 为实验性支持**（CLI/Worker 配置目录已统一按 `HOME` → `USERPROFILE` 回退，但发布包与 `scripts/quickstart.ps1` 尚无真实 Windows 宿主机端到端冒烟证据，且 Windows Job Object 进程树回收仅覆盖 `yunqiagent-worker`）；**OpenCode 与 Hermes 适配器在 3.0.0 为实验性支持**（OpenCode 已清空 `TODO-实测` 并完成本地 HTTP/SSE 夹具锁定，但本机无真实 `opencode` / `hermes` 上游二进制实跑证据；`Hub::boot` 已接入 60s 后台心跳与 `hub capacity --live` 只读实时探活）。

## 下一入口

在具备专用双物理机硬件窗口时，执行 `scripts/dist04_cross_machine_drill.py` 与 `scripts/dist04_power_loss_soak.py`，并在隔离库完成 2h / 6h / 24h `stage3_soak` 长跑，同时满足 `docs/soak-acceptance.md` 三条硬证据（Worker 进程消失且工作区写入停止、Master 进入 `recovering` 或 `LeaseFenced` 入库、未证明适配器不被自动重放）。在那之前，**绝不把 DIST-04 改成已验收**。
