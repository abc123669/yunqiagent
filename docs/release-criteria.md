# YunqiAgent 3.0.0 上线门槛清单（Release Criteria）

> **核心判定口径**：**代码闭环 ≠ 产品可上线**。本清单依据 [`docs/PRODUCT-GAPS.md`](PRODUCT-GAPS.md) 的 `P-1`..`P-7` 制定，将所有条目严格划分为 **A 类：上线必备项（Release Blockers）** 与 **B 类：可标注边界项（Documentable Known Boundaries）**。
>
> **诚实勾选铁律**：
> 1. 任何勾选为 `[x]` 的条目，必须附带仓库内可复现的真实证据（脚本、报告、门禁数字、真库/真机/真渠道日志）；
> 2. 尚未完成真机、真库或真渠道实测的条目必须保持 `[ ]`，**严禁**将沙箱推理、单测夹具或短档模拟伪装为生产验收通过；
> 3. **正式生产上线（GA）放行条件**：全部 **A 类上线必备项** 均为 `[x]`，且全部 **B 类可标注边界项** 均已在文档、发行说明与首次启动引导中完成诚实声明并通过自动化守门。任一 A 类条目为 `[ ]` 时，仅允许作为 **RC / 内部受限预发布**。

---

## 一、P-1..P-7 缺口映射总览

| 缺口编号 | 主题 | 门槛分级 | 当前真实状态（2026-12-15） | 已有证据 / 跟踪文档 |
| --- | --- | --- | --- | --- |
| **P-1** | 真实渠道端到端验收（QQ 官方 / OneBot11） | **A 类（上线必备）** | ⚠️ B17 已在隔离 HOME + 隔离 PG16+pgvector + 真实 LLM（`LongCat-2.5`）上通过 OneBot v11 协议级反向 WS 端到端全链路 `10/10`（收发/图片/撤回/心率回执/主动分享/定时提醒/`/request-write`+`/confirm`/故障降级）；真实 QQ 小号/测试群实机复验因缺独立测试小号与 `napcatf` 离线保持待执行（阻塞 GA） | `scripts/onebot_v11_e2e_acceptance.py`、`docs/channel-acceptance-checklist.md`、`V3-B17-REPORT.md` |
| **P-2** | 生活系统（`[life]`）默认策略与首次启动引导 | **A 类（上线必备）** | ⚠️ 软件与引导已落地，待干净真机走查 | `crates/yq-cli/src/onboarding.rs`、`README.md`、`docs/quickstart.md`、`v3_release_criteria_and_onboarding_guard.rs` |
| **P-3** | 稳定性与长时间连续浸泡 | **A 类（2h/6h 连续长跑必备） + B 类（24h 双机真断电可标注边界）** | ⚠️ 已完成 30 分钟扩展长跑（`stage3_soak` + 伴随 `gateway` + 53 轮网络断连浸泡，0% 错误率）；2h/6h 正式长档待执行 | `V3-BATCH4-REPORT.md`、`V3-BATCH14-REPORT.md`、`docs/soak-acceptance.md`、`docs/rd-status.md` |
| **P-4** | SPEC §17 性能预算与资源实测 | **A 类（基线脚本与真实采集必备） + B 类（100 万行检索 / 树莓派硬件可标注边界）** | ⚠️ 本地 x86_64 启动/空闲与负载 RSS/PG RSS/网关 P99/心跳精度/端到端 10 轮 LCP 稳态 96.0% 已实测达标，25k 检索超预算已通过 `EXPLAIN (ANALYZE, BUFFERS)` 实证定位（主瓶颈为 `rec` CTE 缺索引 + `work_mem=2MB` 溢出）；外网真实 Provider 缓存命中率待实测 | `scripts/perf_baseline.py`、`V3-B10-REPORT.md`、`V3-B15-REPORT.md`、`crates/yq-usage` 缓存命中率报表 |
| **P-5** | 发布工程（许可、校验和/签名、升级回滚演练） | **A 类（上线必备）** | ⚠️ BUSL-1.1 许可定案、源码头、标准化 `SHA256SUMS`、版本号三处一致校验、对外 `RELEASE-NOTES` 与隔离真机升级/回滚演练已完成；待正式发 tag 核验多架构总 `SHA256SUMS` | `LICENSE`、`LICENSE-NOTICE`、`LICENSE-APACHE`、`scripts/package-first-usable.sh`、`docs/release-rollback.md`、`packaging/RELEASE-NOTES.md`、`V3-B16-REPORT.md` |
| **P-6** | 明文上线门槛定义与伙伴感门槛回归 | **A 类（上线必备）** | ✅ 已关闭（含 B18 上线门槛版伙伴感套件 `yunqiagent-partner-release-gate` 15/15 全绿） | 本文件 `docs/release-criteria.md`、`crates/yq-life/src/eval.rs`、`v3_release_criteria_and_onboarding_guard.rs`、`v3_partner_gate_and_p2_b18_guard.rs` |
| **P-7** | P2 长尾事项收口决策（MCP / Hub 心跳 / 检查点 / zhparser） | **A 类（决策与最小闭环必备） + B 类（3.1 延后项可标注边界）** | ✅ 3.0.x 纳入 / 3.1 路线结论已全部固化至 `README.md` 与 `SPEC.md` | `README.md`、`SPEC.md`、`docs/mcp-roadmap.md`、`V3-B8-REPORT.md`、`V3-B9-REPORT.md`、`docs/chinese-retrieval-eval.md`、`V3-B18-REPORT.md` |

---

## 二、A 类：上线必备项（Release Blockers · 全部 `[x]` 方可正式 GA）

### A0. 工程质量与安全前置门禁（基线必备）

- [x] **A0.1 工具链锁定与静态门禁零告警**：`rust-toolchain.toml` 锁定 `rustc 1.90.0`；`cargo --locked fmt --check` 与 `cargo clippy --locked --workspace --all-targets -- -D warnings` 退出码均为 `0`（0 errors / 0 warnings）。
- [x] **A0.2 全工作区自动化测试全绿**：`cargo test --workspace --locked --no-fail-fast` 全量通过（0 failed），覆盖单元、集成与文档/边界守门测试。
- [x] **A0.3 隔离真实 PostgreSQL + pgvector 集成验证**：40/40 条真库集成用例在独立隔离 PG16 + pgvector 实例上通过，迁移 `001`–`029` 纯追加幂等（见 `docs/rd-status.md`、`V3-BATCH3-REPORT.md`）。
- [x] **A0.4 能力面与伙伴感上线门槛回归闭环**：12 个原生工具、四路 RRF 记忆与重排、睡眠整理、上下文压缩 v2（迁移 `029`）、跨端 `gateway` 非回环 fail-closed 强鉴权、22 项内置行为与伙伴感回归评测（`yunqiagent state eval-report`）及 15 项上线门槛版伙伴感套件（`evaluate_partner_release_gate_suite` / `yunqiagent-partner-release-gate` / `yunqiagent state eval-report --suite release-gate`，覆盖真实会话回放、跨天召回、打扰克制、OOC 拦截四大核心维度）全部 100% 通过（见 `docs/capability-gaps.md`、`V3-B18-REPORT.md`）。
- [x] **A0.5 凭据脱敏与最小权限底线**：日志、错误 Display、检查点 JSONL、审计表与诊断路径统一经 `yq-redact` 脱敏；配置文件自动设置 `0600` 权限；仓库与发行包零明文密钥。

### A1. 真实渠道端到端验收（对应 `P-1`）

- [ ] **P-1.1 真实 QQ 官方或 OneBot11 收发闭环**：使用真实测试账号/测试群跑通「发送消息 → 真实模型回复 → 记忆入库 → 后续跨轮召回」，留存脱敏日志与截图证据。
- [ ] **P-1.2 主动推送与生活分享真实送达（`LIFE-01`）**：真实渠道验收定时提醒（`yunqiagent life remind`）、`partner_outbox` 路由投递与 `[life]` 主动分享送达，确认显式收件人隔离与勿扰窗生效。
- [ ] **P-1.3 远程分级授权真实平台复验（`[remote_auth]` / `SEC-04`）**：在真实私聊验收管理员只读直通、写操作 `/request-write <tool> <desc>` → `/confirm <code>` 二次确认放行，并在真实群聊验证永不提权。
- [ ] **P-1.4 真实渠道故障与断线恢复抽检**：实测网关断线重连、上游 429/5xx 退避及错误日志脱敏，确认不泄漏令牌或入站私密正文。

### A2. 生活系统（`[life]`）与首次启动引导（对应 `P-2`）

- [x] **P-2.1 `[life]` 默认策略明确且文档源码一致**：`AppConfig`、`LifeConfig`、`README.md`、`docs/quickstart.md`、`docs/first-usable.md` 与默认配置模板统一约定 **`[life].enabled = false`（出厂默认关闭）**，关闭态零后台唤醒、零 DB IO、零意外费用与外发。
- [x] **P-2.2 首次启动引导落地（空配置 / 空库）**：检测到空配置（缺少 `config.toml` 且未配置数据库/模型凭据）或空库（未迁移空库 / 新建零会话零记忆空库）时，CLI 自动输出中文引导，明确涵盖：① 配置模板生成（`yunqiagent config --init` 与一键开启模板 `yunqiagent config --init --enable-life`）；② 如何开启生活系统（`yunqiagent life enable` + `yunqiagent life run-once`）；③ 隐私边界（数据仅存本地 PostgreSQL 与 `~/.yunqiagent/`、无遥测、仅只读抓取白名单域名、受日预算与勿扰窗约束）与随时可关闭/清空声明（`yunqiagent life disable`、`YQ_LIFE_ENABLED=false`、`yunqiagent life clear all --yes`），并由 `v3_release_criteria_and_onboarding_guard.rs` 自动化守门。
- [x] **P-2.3 一键开关与配置原子写入**：`yunqiagent life enable` / `yunqiagent life disable` 采用临时文件 + `0600` + `rename` 文本级改写 `[life].enabled`，保留用户手写注释与密钥排版。
- [ ] **P-2.4 干净环境新手首启真机走查**：在无 `~/.yunqiagent/`、无既有数据库的干净机器上，严格按 `docs/quickstart.md` 完整执行「启动引导 → 建库迁移 → 首轮真实模型对话 → 开启 `[life]` 试跑 → 关闭 `[life]`」，留存完整实操记录。

### A3. 稳定性与长时间连续浸泡（对应 `P-3`）

- [x] **P-3.1 短档与 30 分钟扩展浸泡基线**：已完成 300s 短档与 **B14 30 分钟（`1804.471s`）Release 真实二进制扩展浸泡**（`stage3_soak` 361 条观察、RSS 恒定 `8,140 kB`、FD `12`、PG 连接 `3`、错误率 `0.00%`，伴随 Release `gateway` RSS `13,420→13,468 kB`、30/30 探活平均 `1.80 ms`）以及 30 分钟 `stage2_network_smoke.py` 连续 **53 / 53 轮**断连浸泡（见 `V3-BATCH4-REPORT.md`、`V3-BATCH14-REPORT.md`）。
- [ ] **P-3.2 连续长跑浸泡验收（至少 2h / 6h）**：在隔离真库 + 3.0.0 真实 Release 二进制上连续运行 `scripts/stage3_soak_runner.py`（`--duration-seconds 7200` 或 `21600`）并伴随 `gateway`/`serve` 常驻采样，确认内存 RSS、文件描述符 FD、PostgreSQL 连接数与错误率无持续漂移/泄漏，产出可复现采样报告（当前 B14 实测已达 30 分钟、尚未达 2h 正式门槛，保持未勾选）。

### A4. 性能预算与可观测基线（对应 `P-4`）

- [x] **P-4.1 可复现采集脚本与观测能力落地**：`scripts/perf_baseline.py`、`perf_retrieval_bench`（含 P50/P90/P95/P99/直方图与 `EXPLAIN (ANALYZE, BUFFERS)` 分 CTE 拆解）、`perf_heartbeat_jitter`、页大小无关 `/proc/self/status` `VmRSS` 采集，以及 `gateway` + `yunqiagent usage` 缓存命中率落库与展示（兼容 OpenAI / Anthropic 口径且不伪造 `0%`）全部落地并配自动化守门（见 `V3-B10-REPORT.md`、`V3-B15-REPORT.md`）。
- [x] **P-4.2 本地 x86_64 启动、空闲/负载内存、非 LLM 延迟、心跳精度与端到端 LCP 实测达标**：B15 在 SPEC §5 调优隔离 PG16+pgvector 与 Release 二进制上实测：`yunqiagent --version` 冷启动 `2.820 ms` / 热 P99 `3.246 ms`（`config` 空目录热 P99 `3.137 ms`，`gateway` 就绪 `52.504 ms`，预算 `<200 ms`）；`gateway` 空闲 RSS `12.992 MB` / 240 请求 8 并发峰值 `13.566 MB`（0 错误，预算 `<80 MB` / `MemoryMax=150M`）；隔离 PG16+pgvector 空闲 `45.91 MiB` / 25k 行 1024 维 HNSW 后 `124.3 MiB`（预算 `<150 MB`）；网关非 LLM HTTP 路由+鉴权+查库 `P99 = 8.547 ms`（预算 `<10 ms`）；`yq-heartbeat::spawn` 10 轮实测最大绝对抖动 `4.410 ms`（预算 `±1000 ms`）；真实 `gateway` 10 轮连续对话 `StaticPrefix` 与 `tools` 均 `10/10` 字节恒定、稳态 2~10 轮 LCP 缓存命中率 `96.01%`（含冷首轮 `86.78%` 与 `yunqiagent usage` 报表 `86.8%` 精确对齐，见 `V3-B15-REPORT.md`）。
- [ ] **P-4.3 真实上游 Provider 连续多轮缓存命中率 >95% 实测**：在真实模型网关上连续对话 ≥10 轮，以 `yunqiagent usage today` / `by-model` 实测 `cache_read_tokens` 命中率并核验是否达到 SPEC §17 `>95%` 目标，留存脱敏报表。

### A5. 发布工程与运维可恢复性（对应 `P-5`）

- [x] **P-5.1 许可证定案与全仓库一致（BUSL-1.1）**：统一采用 **BUSL-1.1（Business Source License 1.1）** 落实 SPEC §二「商用需授权，其余自由」——根目录 `LICENSE` 采用标准 BSL-1.1 全文（**Change License = `Apache-2.0`**、**Change Date = 各版本发布日 + 4 年**），`LICENSE-NOTICE` 写明非商用自由使用与商用授权联系方式（`云栖 · 见仓库 README 联系方式`），保留 `LICENSE-APACHE` 作为到期转换许可全文并移除旧 `LICENSE-MIT`；根 `Cargo.toml` 与全部 19 个 crate 清单统一为 `license = "BUSL-1.1"`，全仓库 182 个 `.rs` 源码文件与 14 个运维/构建脚本补齐 `SPDX-License-Identifier: BUSL-1.1` 头，打包脚本随包附带三份许可文件（见 `V3-B16-REPORT.md`）。
- [x] **P-5.2 打包流水线、标准化 SHA256SUMS、版本号一致性检查与 systemd 防误装加固**：`scripts/package-first-usable.sh` 与 `.github/workflows/release-packs.yml` 强制校验二进制 `--version` / `Cargo.toml` / 包名 / 标签（`v<ver>`）一致，产出带校验命令说明的包内 `SHA256SUMS`（11/11 验通）与顶层 `dist/SHA256SUMS`（`sha256sum -c --strict` 验通），且 `packaging/RELEASE-NOTES.md` 已改写为面向外部用户的安装/升级/回滚/反馈上线路径；`systemd/` 3.0 标准模板已去硬编码并启用 `--i-understand-override` fail-closed 保护（见 `V3-BATCH4-REPORT.md`、`V3-B16-REPORT.md`）。
- [ ] **P-5.3 多架构发布资产总 `SHA256SUMS` 与发布校验核验**：正式发布标签产出的多架构压缩包（至少 Linux `x86_64` / `arm64`）统一生成并离线验通总 `SHA256SUMS`（如启用 GPG / cosign 签名则同步验证签名）。
- [x] **P-5.4 真机隔离实例升级与回滚全流程演练**：B16 已按 `docs/release-rollback.md` 与 `scripts/release-cutover.sh` 在独立隔离 Docker PG16+pgvector（`127.0.0.1:55446`）与临时 `HOME` 真机完整演练「旧版 `0.1.0`（`8c0c1f7`，迁移 `001`–`023`）配置+数据+二进制备份 → 校验 3.0.0 包并配对升级迁移至 `029` → 3.0.0 冒烟（含 `gateway` `/health` & `/api/v1/status`、记忆保留、`[life]` 默认关闭、Worker 探测）→ 旧二进制拒接 029 库反向护栏实证 → 保全增量 + 配对回退二进制与配置 + 新空库恢复升级前快照 → 回滚后 `0.1.0` 再冒烟」，宿主机 `~/.yunqiagent/` 与生产容器零触碰，完整命令、SHA-256 与实测输出已记录于 `docs/release-rollback.md` §6 与 `V3-B16-REPORT.md`。

### A6. 上线门槛明文定义（对应 `P-6`）

- [x] **P-6.1 明文上线门槛文档落地与守门**：本文件 `docs/release-criteria.md` 定义了「必备项 / 可标注边界项」两级清单并与 `docs/PRODUCT-GAPS.md`（`P-1`..`P-7`）逐条对齐，由 `crates/yq-cli/tests/v3_release_criteria_and_onboarding_guard.rs` 持续校验防漂移。

### A7. P2 长尾事项决策与最小闭环（对应 `P-7`）

- [x] **P-7.1 MCP 客户端（`yq-mcp` / GAP-12）正式决策 → 3.1 路线**：明文决定不纳入 3.0.0 / 3.0.x，归入 3.1 路线图与 `yq-plugin` 扩展运行时一并交付；全仓库文档（含 `README.md` / `SPEC.md`）与运行时配置诚实对齐（见 `docs/mcp-roadmap.md`、`V3-B11-REPORT.md`、`V3-B18-REPORT.md`）。
- [x] **P-7.2 Hub 实时心跳与容量探活（GAP-13）→ 3.0.x 纳入**：`Hub::boot` 接入 60s 后台心跳与 `hub capacity --live` 只读实时探活已在 3.0.0 落地，3.0.x 持续补齐 OpenCode/Hermes 真机验证与可选任务级并发唯一索引，结论已固化至 `README.md` 与 `SPEC.md`（见 `V3-B8-REPORT.md`、`V3-B18-REPORT.md`）。
- [x] **P-7.3 检查点对账（GAP-14）→ 3.0.x 纳入「人工确认对账」/ 3.1 路线评估「受限自动对账」**：3.0.0 / 3.0.x 已闭环 `checkpoint inspect` 与 `checkpoint reconcile --confirm` + CAS 乐观锁与脱敏审计落盘，严守 `never_auto_replay_side_effects` 绝不自动重放未决副作用；全自动重放对账明确归入 3.1 路线（前提为执行器 `replay_capability` 实证可幂等），结论已固化至 `README.md` 与 `SPEC.md`（见 `V3-B9-REPORT.md`、`V3-B18-REPORT.md`）。
- [x] **P-7.4 中文检索 `zhparser`（GAP-16）→ 3.1 路线（可选自建镜像优化，不纳入 3.0.x 默认依赖）**：在隔离 PG16 + pgvector 上完成 40 记忆 × 20 查询实测对照，决定 3.0.0 / 3.0.x 保持零定制 `pgvector` 镜像 + Rust CJK bigram 第四路 + HNSW 向量路，`zhparser` 收敛为 3.1 路线可选自建镜像优化项，结论已固化至 `README.md` 与 `SPEC.md` §2/§6/§18（见 `docs/chinese-retrieval-eval.md`、`V3-B18-REPORT.md`）。

---

## 三、B 类：可标注边界项（允许带诚实声明上线，严禁伪装已通过）

以下条目不阻塞 3.0.0 单机/小规模个人伙伴上线，但**必须**在 `README.md`、`docs/rd-status.md`、`docs/quickstart.md`、`packaging/RELEASE-NOTES.md`、`packaging/PACK-README.md` 及对应运行路径中清晰告知用户真实边界与降级/退出方案：

- [x] **B-1 `DIST-04` 双物理机真断电、24h 超长浸泡与 `replay_capability = unproven`**：当前全部执行器适配器 `replay_capability` 保持 `unproven`，`reconcile-task` 拒绝自动重放，仅允许人工清理现场后提交新任务；跨物理机断电与 24h 浸泡明确标注「未验收」（见 `docs/rd-status.md`、`docs/release-rollback.md`）。
- [x] **B-2 `yq-plugin`（GAP-09）与 `yq-mcp`（GAP-12）延后至 3.1**：3.0.0 主二进制不自动加载 `plugins/`，也不包含 `crates/yq-mcp` 或加载 `mcp_servers.toml`；可选 `yq-plugin --features wasm` 与主工具链 `1.90.0` 隔离（见 `docs/mcp-roadmap.md`）。
- [x] **B-3 Windows 平台为实验性支持（GAP-10）**：CLI 与 Worker 已统一按 `HOME` → `USERPROFILE` 解析配置目录，但尚无真实 Windows 宿主机端到端冒烟，且 Windows Job Object 进程树回收仅覆盖 `yunqiagent-worker`（主程序 `bash`/备份/Hub 仍只回收直接子进程）。
- [x] **B-4 OpenCode 与 Hermes 执行器适配器为实验性支持（GAP-13）**：OpenCode 已锁定本地 HTTP/SSE 夹具并清空 `TODO-实测`，两者均尚未在真实上游二进制完成端到端验收。
- [x] **B-5 记忆大规模检索延迟与 `zhparser` 非默认依赖（对应 `P-4` / `P-7`）**：B15 在 SPEC §5 参数隔离 PG16+pgvector 上实测至 25,000 行混合向量检索 `P99 = 25.650 ms`（10,000 行 `P99 = 54.331 ms`，超过 SPEC §17 的 100 万行 `<10 ms` 远景预算），经 `EXPLAIN (ANALYZE, BUFFERS)` 实证定位主瓶颈为 `rec` CTE（`ORDER BY created_at DESC, importance DESC` 缺索引触发 16 分区 Seq Scan 耗时 `9.808 ms` 并与 `WindowAgg` 在 `work_mem=2MB` 下溢出 `475` 临时页）及 1k–10k 量级 `vec` CTE 预编译通用计划与距离过滤耦合（`subwin` 已走主键倒序仅 `0.180 ms`，见 `V3-B15-REPORT.md`，归入 3.0.x 性能专项）；无向量模式超过 500 行冷窗口中文词面召回下降，生产中文环境推荐配置中文/多语嵌入模型或按 `docs/chinese-retrieval-eval.md` 选用自建 `zhparser` 镜像；树莓派 `aarch64` 实机启动/内存尚待硬件实测。
- [x] **B-6 强依赖 PostgreSQL + pgvector 与无内置图形桌面**：本版无零库/SQLite 纯对话模式，也不包含 Linux/Windows 图形桌面程序（终端使用 `repl`/`tui`，跨端使用 `gateway`，已有 Windows 桌面客户端走 `desktop-stdio`）。

---

## 四、当前 3.0.0 上线放行判定快照（2026-12-15）

- **当前结论**：**暂未达到正式 GA（生产全面上线）门槛**；当前状态为 **3.0.0 RC / 隔离预发布就绪**。
- **剩余阻塞 GA 的 A 类必备项（共 8 条未勾选 `[ ]`）**：
  1. `P-1.1` ~ `P-1.4`：真实 QQ 官方 / OneBot11 渠道端到端验收（收发、主动推送/分享、远程确认码提权、故障恢复抽检）；
  2. `P-2.4`：干净无配置/无库环境的真机新手首启走查记录；
  3. `P-3.2`：至少 2h / 6h 隔离真库 + 真实二进制连续长跑浸泡采样报告；
  4. `P-4.3`：真实上游 Provider 连续 ≥10 轮对话缓存命中率实测；
  5. `P-5.3`：正式发布标签产出的多架构压缩包总 `SHA256SUMS` 离线核验（`P-5.4` 隔离升级/回滚真机演练已于 B16 关闭）。
- **签发规则**：每关闭一项，须先在对应报告或 `docs/rd-status.md` 落档可复现证据，再将本文件对应条目由 `- [ ]` 更新为 `- [x]`，严禁空口打勾。
