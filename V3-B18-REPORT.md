# YunqiAgent 产品化冲刺 · B18 交付报告 — 伙伴感上线门槛回归与 P2 长尾决策固化（P-6 / P-7）

- **任务编号**：B18（对应 `docs/PRODUCT-GAPS.md` 缺口 `P-6` 上线门槛与 `P-7` P2 长尾决策）
- **分支与起点**：`feat/v3.0`（起点 `d3c5525`，仅本地 commit，**未执行 `git push`**）
- **日期**：2026-12-15（Asia/Shanghai）
- **工具链**：`rustc 1.90.0`（遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地提交，**未执行 `git push`**；
  - ✅ 全程零触碰宿主机 `~/.yunqiagent/` 与生产服务（核验 `~/.yunqiagent/config.toml` 为 `size=384 mtime=2026-12-05 14:40:53.290408636 +0800`，未发生任何变动）；
  - ✅ 零凭据进入代码、提交与报告（OOC 测试仅使用合成假凭证样本）；
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零变动），零额外 DB 迁移（保持 `001`–`029`）。

---

## 一、改前现状与先红后绿实测（Baseline → Red → Green）

### 1. 改前现状基线（`feat/v3.0@d3c5525`）

改动前先运行现有评测单元测试与 CLI 离线评测入口：

```text
$ cargo test --locked -p yq-life --lib -- eval --nocapture
running 2 tests
test eval::tests::partner_sense_eval_suite_passes_100_percent ... ok
test eval::tests::builtin_behavior_quality_suite_passes_100_percent ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 135 filtered out; finished in 0.00s

$ cargo run --locked --quiet -p yq-cli -- state eval-report
{
  "suite_name": "yunqiagent-2.0-behavior-quality",
  "total_cases": 14,
  "passed_cases": 14,
  "pass_rate": 1.0,
  ...
}
```

改前存在三处明确缺口：
1. `evaluate_partner_suite` 仅含 7 项基础伙伴感用例，缺少「上线门槛版」专用套件及针对**真实多天会话回放（含压缩检查点延续）**、**跨天召回与防复读冷却矩阵**、**6 场景打扰克制矩阵与群聊时机门控**、**全 8 类 FaultKind Anti-OOC 零泄漏与提示注入防线**的系统性回归；`yunqiagent state eval-report` 也不支持 `--suite <builtin|partner|release-gate>` 分套件离线运行；
2. `README.md` 与 `SPEC.md` 虽已标注 `yq-mcp`（GAP-12），但未对全部四项 P2 长尾（MCP / Hub 实时心跳 / 检查点自动对账 / `zhparser`）给出统一的「3.0.x 纳入」vs「3.1 路线」固化表，且 `SPEC.md` §2/§6 仍保留未加注的 `zhparser` / `chinese_zh` 原始表述；
3. 新增上线门槛版打扰克制矩阵后，实测直接暴露出 `crates/yq-life/src/interruptibility.rs` 两处真实生产克制漏洞（见下文）。

### 2. 先红实测（Red Phase）

先编写守门测试 `crates/yq-cli/tests/v3_partner_gate_and_p2_b18_guard.rs`（3 项），在不改任何生产代码与文档前运行，**3/3 真实红灯**：

```text
$ cargo test --locked -p yq-cli --test v3_partner_gate_and_p2_b18_guard --no-fail-fast -- --nocapture
running 3 tests
test readme_and_spec_solidify_all_four_p2_long_tail_decisions ... FAILED
  README.md 必须固化 P2 长尾决策与上线门槛版伙伴感评测口径，缺少 `P2 长尾`
test release_criteria_references_partner_release_gate_suite_and_p2_decisions ... FAILED
  docs/release-criteria.md 必须引用上线门槛版伙伴感评测套件与 P2 路线结论，缺少 `evaluate_partner_release_gate_suite`
test cli_state_eval_report_supports_partner_release_gate_suite_offline ... FAILED
  error: unexpected argument '--suite' found
test result: FAILED. 0 passed; 3 failed; 0 ignored
```

随后实现上线门槛版评测套件首次运行时，新用例 **`partner_gate_interruptibility_restraint_matrix` 真实捕获到现有 `crates/yq-life/src/interruptibility.rs` 的两处生产级打扰克制缺陷**：
- **缺陷 1（聊后心流被打断）**：活跃时段（`-0.10`）下距上次对话仅 1 分钟（`<3m` 低优惩罚 `+0.35`），最终 `cost = 0.20 - 0.10 + 0.35 = 0.45`，恰好命中 `Urgency::Low` 的 `cost <= 0.45` 放行边界，导致刚聊完 1 分钟仍发出低优先级推送；
- **缺陷 2（日柔上限未拦住普通主动分享）**：活跃白天（`-0.10`）+ 闲置 30 分钟（`-0.08`）+ 达到日柔上限（`+0.45`），最终 `cost = 0.47 < 0.60`（`Urgency::Normal` 阈值），导致当日已满额仍继续发送普通优先级分享。

---

## 二、核心改动与交付物

### 1. `evaluate_partner_suite` 扩展出「上线门槛版」并修复实测暴露的打扰克制缺陷（P-6）

| 文件 | 变更摘要 |
| --- | --- |
| [`crates/yq-life/src/eval.rs`](crates/yq-life/src/eval.rs) | ① 新增常量 `PARTNER_RELEASE_GATE_SUITE_NAME = "yunqiagent-partner-release-gate"` 与 `PARTNER_RELEASE_GATE_REQUIRED_CATEGORIES`（`partner_replay`、`partner_cross_day_recall`、`partner_interruptibility`、`partner_ooc_guard`）；<br>② 新增公开函数 `evaluate_partner_release_gate_suite() -> EvalReport` 与门槛判定函数 `partner_release_gate_passed(&EvalReport) -> bool`（要求总数 ≥15、100% 通过且四大核心维度各 ≥2 项通过）；<br>③ 扩展 `partner_eval_cases()`（同步进入 `evaluate_partner_suite()` 与 `evaluate_builtin_suite()`），在原 7 项基础上新增 **8 项上线门槛版用例**（共 15 项伙伴感 / 22 项全量）：<br>- **真实会话回放（`partner_replay` ×2）**：`partner_gate_real_session_replay_multi_turn`（3 天多轮会话回放：连发防抖聚合、双轨路由分流、代码块产物保护、口语去格式化与气泡拆分、跨天未竟之事回调、默契演进与 `StaticPrefix` SHA256 零漂移）、`partner_gate_real_session_replay_compaction_continuity`（长会话两阶段压缩回放：Stage 1 `[OBS_MASKED]` 观测遮罩、防注入记忆外溢、Stage 2 Epoch 摘要、检查点跨重启重建与固定区零漂移，纯内存零触盘）；<br>- **跨天召回（`partner_cross_day_recall` ×2）**：`partner_gate_cross_day_anchor_recall_and_cooldown`（跨天 +26h 未竟之事回调、人物关系精准回忆、提及冷却窗 `24*(1+n)h` 抑制、已解决静默与老梗 3 次上限）、`partner_gate_cross_day_memory_rerank_and_conflict`（跨天忌口记忆压过近期噪音、近重复抑制、预算裁剪与冲突自动 supersede / `verified=true` 硬保护）；<br>- **打扰克制（`partner_interruptibility` ×2）**：`partner_gate_interruptibility_restraint_matrix`（6 场景打扰克制矩阵：勿扰窗延后、睡眠谷底克制、聊后 1 分钟心流保护、日柔上限拦截、白天放行、Critical 定时提醒穿透）、`partner_gate_group_timing_and_share_restraint`（群聊水群/低精力/退避窗静默、明确任务强唤醒、终端必回与过期/ExploreOnly 分享门禁拦截）；<br>- **OOC 拦截（`partner_ooc_guard` ×2）**：`partner_gate_ooc_fault_interception_and_zero_leak`（全 8 类 `FaultKind` × 3 套人格 `default`/`hutao`/`calm_engineer` 零密钥/路径/数据库 URL/状态码/堆栈泄漏与闭集诊断码核验）、`partner_gate_ooc_injection_and_persona_boundary_guard`（`PersonaStore` 越狱/注入/控制字符拦截、内置 `boundaries` 防删除与原子回滚、锚点/默契抽取防注入及 `<untrusted>` 外部隔离）；<br>④ 新增单元测试 `partner_release_gate_suite_covers_all_four_pillars_and_catches_regressions`（含失败回退与缺维度负向校验）。 |
| [`crates/yq-life/src/interruptibility.rs`](crates/yq-life/src/interruptibility.rs) | 修复上线门槛版实测暴露的两处打扰克制权重缺陷：聊后 `<3m` 低优惩罚 `+0.35 → +0.45`（确保活跃时段也必延后不打断心流）、达到日柔上限惩罚 `+0.45 → +0.62`（确保活跃白天亦拦住 `Low`/`Normal` 分享，同时保留 `High` 重要事件与 `Critical` 闹钟穿透），并补充对应单测断言。 |
| [`crates/yq-cli/src/state.rs`](crates/yq-cli/src/state.rs) | 为 `yunqiagent state eval-report` 新增 `--suite <builtin\|partner\|release-gate>` 参数（默认 `builtin` 保持 100% 向后兼容；不传 `--persist` 时完全离线运行无需数据库）。 |
| [`crates/yq-cli/tests/v3_partner_gate_and_p2_b18_guard.rs`](crates/yq-cli/tests/v3_partner_gate_and_p2_b18_guard.rs) | 新增 B18 自动化守门测试（3 项）：验证 `state eval-report --suite release-gate` 与 `--suite partner` 离线 15/15 全绿且覆盖四大核心维度，守门 `README.md` / `SPEC.md` / `docs/release-criteria.md` 对四项 P2 长尾结论与上线门槛版套件的口径一致。 |

### 2. P2 长尾四项路线决策固化（P-7，同步写入 `README.md` / `SPEC.md` / `docs/release-criteria.md`）

| P2 长尾项 | 正式结论 | 3.0.0 / 3.0.x 实际落地与边界 | 3.1 路线与准入条件 | 固化与依据文档 |
| --- | --- | --- | --- | --- |
| **MCP 客户端**（`yq-mcp` / GAP-12） | **3.1 路线**（明确不纳入 3.0.x） | 工作区不含 `crates/yq-mcp`，主程序不加载 `mcp_servers.toml`，守住 `StaticPrefix` KV-cache 100% 零漂移与安全隔离边界 | 与 `yq-plugin`（GAP-09）统一在 3.1 扩展运行时交付，满足 `stdio` + `Streamable HTTP`、动态区注入零污染、`[remote_auth]` 授权与全平台进程树回收 | [`README.md`](README.md)、[`SPEC.md`](SPEC.md) §12/§16/§18、[`docs/mcp-roadmap.md`](docs/mcp-roadmap.md) |
| **Hub 实时心跳**（`yq-hub` / GAP-13 / HUB-01） | **3.0.x 纳入** | 3.0.0 已闭环 `Hub::boot()` 60s 后台执行器心跳与 `yunqiagent hub capacity --live` 只读实时探活（含快照新鲜/过旧区分）；3.0.x 补齐 OpenCode/Hermes 真实上游二进制验收及可选任务级并发唯一索引纵深防御（执行器级唯一约束已实证禁止） | 3.1 按需演进多节点跨机集群容量联邦调度 | [`README.md`](README.md)、[`SPEC.md`](SPEC.md) §18、[`V3-B8-REPORT.md`](V3-B8-REPORT.md) |
| **检查点自动对账**（`checkpoint` / GAP-14 / CKP-01） | **3.0.x 纳入「人工确认对账」；「全自动重放对账」归入 3.1 路线** | 3.0.0 / 3.0.x 已闭环 `checkpoint inspect`（撕裂末行修复）+ `checkpoint reconcile --confirm`（CAS 乐观锁 + 凭据脱敏审计）与 `/stop` 在途排空 LIFO 回滚；**严守 `never_auto_replay_side_effects` 绝不自动重放未决外部副作用** | 3.1 引入幂等令牌协议并逐一实证执行器 `replay_capability = proven` 后，方对声明幂等的工具/任务开放受限自动对账 | [`README.md`](README.md)、[`SPEC.md`](SPEC.md) §18、[`V3-B9-REPORT.md`](V3-B9-REPORT.md) |
| **`zhparser` 中文分词**（GAP-16） | **3.1 路线**（可选自建镜像优化，不纳入 3.0.x 默认依赖） | 3.0.0 / 3.0.x 坚持官方零定制 `pgvector` 镜像 + 四路 RRF 混合检索（HNSW 向量路 + `'simple'` FTS + 时间衰减 + Rust CJK bigram 500 行热窗）；3.0.x 纳入检索 P99 索引与 `rec` CTE 优化 | 3.1 面向拒绝向量模型且愿意自维护 `amd64`/`aarch64` 定制 PG 镜像的场景提供可选 `zhparser` 增强文档与加法迁移 | [`README.md`](README.md)、[`SPEC.md`](SPEC.md) §2/§6/§18、[`docs/chinese-retrieval-eval.md`](docs/chinese-retrieval-eval.md) |

同步更新 [`docs/release-criteria.md`](docs/release-criteria.md)（`A0.4`、`P-6`、`P-7`）与 [`docs/capability-gaps.md`](docs/capability-gaps.md)（§六），并保持未真机/真渠道验收的 A 类阻塞项（`P-1.1`~`P-1.4`、`P-2.4`、`P-3.2`、`P-4.3`、`P-5.3`）诚实为 `[ ]`。

---

## 三、改后专项与 CLI 实测（Green）

```text
$ cargo test --locked -p yq-life --lib -- eval interruptibility --nocapture
running 5 tests
test interruptibility::tests::suppresses_or_defers_low_urgency_during_learned_sleep_hours ... ok
test interruptibility::tests::critical_reminder_bypasses_quiet_hours_while_excessive_shares_are_restrained ... ok
test eval::tests::builtin_behavior_quality_suite_passes_100_percent ... ok
test eval::tests::partner_release_gate_suite_covers_all_four_pillars_and_catches_regressions ... ok
test eval::tests::partner_sense_eval_suite_passes_100_percent ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 133 filtered out; finished in 0.01s

$ cargo test --locked -p yq-cli --test v3_partner_gate_and_p2_b18_guard --no-fail-fast -- --nocapture
running 3 tests
test release_criteria_references_partner_release_gate_suite_and_p2_decisions ... ok
test readme_and_spec_solidify_all_four_p2_long_tail_decisions ... ok
test cli_state_eval_report_supports_partner_release_gate_suite_offline ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s

$ cargo run --locked --quiet -p yq-cli -- state eval-report --suite release-gate
suite_name = "yunqiagent-partner-release-gate"
total_cases = 15, passed_cases = 15, pass_rate = 1.0
  - partner_replay:           2 / 2 passed
  - partner_cross_day_recall: 2 / 2 passed
  - partner_interruptibility: 2 / 2 passed
  - partner_ooc_guard:        2 / 2 passed
  - foundational partner:     7 / 7 passed (memory/interaction/persona/proactivity/kv_cache)
```

---

## 四、三道收尾门禁实测结果

| 门禁命令 | 退出码 | 实测数字 / 结论 |
| --- | --- | --- |
| `cargo --locked fmt --check` | `0` | 通过（0 格式差异） |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | 通过（0 errors / 0 warnings，覆盖全部 19 个 crate 与测试目标） |
| `cargo test --workspace --locked --no-fail-fast` | `0` | **66 个测试套件：1340 passed / 0 failed / 41 ignored（total 1381）**，较 B17（1336 passed）净增 4 项自动化测试（含 `v3_partner_gate_and_p2_b18_guard` 3/3 全绿与 `eval` 上线门槛负向守门单测），全套历史守门回归零退化 |
