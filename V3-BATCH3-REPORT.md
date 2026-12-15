# YunqiAgent 3.0 发布冲刺 · 第三批（真库集成测试 P0-③ / GAP-03）实证验收报告

- **执行日期**：2026-12-15
- **分支与基线**：`feat/v3.0`（起点 `69f3209`，仅本地提交，未执行 `git push`）
- **工具链**：`rustc 1.90.0`（严格遵循 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 零触碰生产库（`yunqiagent-pg` 全程保持 `Up 3 days`，未连接、未读写）
  - ✅ 零触碰 `~/.yunqiagent/`（提醒本地通知落盘用例均使用临时目录并清理）
  - ✅ 零凭据落盘/入库/入报告（随机一次性口令仅存 `/dev/shm` 受限文件，跑完已随测试容器彻底销毁）
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零改动）

---

## 一、隔离测试环境信息（不含凭据）

| 项目 | 实测配置 |
|---|---|
| 容器镜像 | `docker.m.daocloud.io/pgvector/pgvector:pg16`（独立一次性容器 `yq-v3-batch3-testpg`） |
| 监听端口 | `127.0.0.1:55439 -> 5432/tcp`（纯回环隔离端口，与生产 `5432` 完全隔离） |
| PostgreSQL 版本 | `PostgreSQL 16.15 (Debian 16.15-1.pgdg12+2) on x86_64-pc-linux-gnu` |
| pgvector 扩展 | `vector 0.8.7` |
| 连接约定 | 遵循仓库统一环境变量 `YQ_TEST_DATABASE_URL`（用户名 `yq_test`，口令随机生成于内存临时文件） |
| 数据库隔离策略 | **每条真库用例独立新建并销毁专属空库**（`CREATE DATABASE`），杜绝跨用例状态污染 |
| 清理结果 | 测试完成后已执行 `docker rm -f yq-v3-batch3-testpg` 及临时文件删除，确认 `yunqiagent-pg` 未受影响 |

---

## 二、既有 32 条真库用例实测结果

在 `feat/v3.0@69f3209` 上，对工作区全部 33 条 `#[ignore]` 用例中的 **32 条真库用例**逐一分配独立空库执行（`--locked -- --ignored --exact <name> --nocapture --test-threads=1`），结果 **32 / 32 全部通过（0 失败）**，总耗时 `3m9s`。

### 汇总统计

| Crate / 目标 | 用例数 | 通过 | 失败 | 备注 |
|---|---:|---:|---:|---|
| `yq-cli` (`bin yunqiagent`) | 4 | 4 | 0 | `hub_integration_tests`（3）+ `state::tests`（1） |
| `yq-db` (`tests/upgrade_db.rs`) | 1 | 1 | 0 | `011 → 029` 全量迁移升级与旧预约不围栏验证通过 |
| `yq-hub` (`lib`) | 3 | 3 | 0 | `routing` / `store` / `Hub::boot`（不含 1 条 `opencode serve` 实机用例） |
| `yq-hub` (`capacity_claim_db` / `terminal_state_db`) | 5 | 5 | 0 | 并发容量闸门（4）+ 并发终态围栏（1） |
| `yq-life` (`lib`) | 8 | 8 | 0 | `cognition`（3）+ `store`（1）+ `notify/share/replay/backoff`（4） |
| `yq-life` (`stage3_soak`) | 1 | 1 | 0 | 默认 12s 驻留冒烟：`elapsed_ms=13085 observations=2 model_calls=0` |
| `yq-master` (`lib` + `provider_failover_db` + `steer_commands_db`) | 5 | 5 | 0 | Worker 授权（1）+ 故障切换围栏（2）+ steer 投递窗口（2） |
| `yq-memory` (`lib` + `scoped_memory_db`) | 4 | 4 | 0 | `embedding` 索引（1）+ 作用域隔离/提案审批（3） |
| `yq-usage` (`db_real`) | 1 | 1 | 0 | 010 迁移与双写去重 |
| **合计** | **32** | **32** | **0** | **既有真库用例通过率 100%（32/32）** |

### 实测命令输出摘录

```text
=== [1/32] yq-cli::hub_integration_tests::hub_cli_commands_against_real_database (db=t01_cli_hub_cmds) ===
RESULT: PASS (finished in 2.10s)
...
=== [5/32] yq-db::upgrade_db::version_011_upgrades_and_keeps_legacy_reservations_unfenced (db=t05_db_upgrade) ===
RESULT: PASS (finished in 1.65s)
...
=== [22/32] yq-life::stage3_soak::stage3_resident_attention_soak (db=t22_life_soak) ===
RESULT: PASS
test stage3_resident_attention_soak ... stage3 soak: elapsed_ms=13085 observations=2 model_calls=0
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 14.68s
...
=== [32/32] yq-usage::db_real::migration_010_applies_and_dual_insert_collapses (db=t32_usage_db) ===
RESULT: PASS (finished in 2.20s)

================ SUMMARY ================
PASS=32 FAIL=0 TOTAL=32
```

---

## 三、新增迁移 024–029 真库集成测试清单（共 8 条）

| 序号 | 测试位置与名称 | 覆盖迁移与关键路径 | 结果 |
|---:|---|---|---|
| 1 | `crates/yq-db/tests/migrations_024_029_db.rs`<br>`migrations_024_029_apply_idempotently_and_enforce_schema_constraints` | **024–029**：`001..=023` 植入基线行 → 升级到 `029` → 重复 `run_migrations` 幂等 → **直接重放 024–029 原始 DDL SQL 幂等验证**；14 张新表存在性；默认值回填；`status/channel/epoch` CHECK 约束拒绝非法值；`partner_presence.hour_histogram` 默认 24 零数组；**`memory_recall_stats` 分区表组合外键与 `ON DELETE CASCADE`** | ✅ PASS (1.91s) |
| 2 | `crates/yq-db/tests/migrations_024_029_db.rs`<br>`compaction_checkpoints_upsert_cursor_and_incremental_reload` | **029**：`yq_db::compaction` 全路径（`latest_session_row_id`、`resolve_compaction_cursor` 过滤 `system` 行且与纯函数一致、`save_checkpoint` 同 epoch UPSERT 用 `GREATEST` 阻止游标回退、`load_latest_checkpoint` 多 epoch 取最新、`load_session_rows_after` 零重复零断档增量加载与 `after=0` 兜底） | ✅ PASS (1.57s) |
| 3 | `crates/yq-memory/tests/partner_lifecycle_db.rs`<br>`memory_lifecycle_recall_conflict_supersede_archive_and_restore` | **028 + 029**：`record_recall` 召回计数累加；`remember_resolving` 对未核实旧事实自动 `supersede`（降权 + `memory_revisions` + 可逆 `partner_audit_log`）；对操作员确认事实拒绝覆盖并入 `memory_conflicts`；`archive` → `list_archived` → `restore` / `restore_by_audit` 还原 `prior_importance` 并标记 `reverted_at`；`flush_compaction_facts` 防注入拦截、去重与审计 | ✅ PASS (1.59s) |
| 4 | `crates/yq-life/tests/migrations_024_028_life_db.rs`<br>`delegation_024_and_experience_quality_025_round_trip` | **024 + 025**：`allow_delegation` / `load_active_policy` / `persist_delegation` / 唯一部分索引去重（`DELEGATION_DUPLICATE`） / `approve_delegation` 原子创建 `distributed_tasks` / `reject_delegation` / `approve_goal_proposal` & `reject_goal_proposal` / `revoke_delegation`；`verified_experiences` 贝叶斯质量反馈 `record_feedback` + `list_experiences`；`persist_eval_run` 写 `cognitive_eval_runs` | ✅ PASS (1.60s) |
| 5 | `crates/yq-life/tests/migrations_024_028_life_db.rs`<br>`reminders_026_and_actor_partner_027_028_round_trip` | **026 + 027 + 028**：`life_reminders` 创建/列出/取消/到点投递（`status='delivered'`）；`actor_persona_state` 读写、`actor_expressions` 大小写无关唯一索引加权；`memory_anchors` 028 扩列（`due_at`/`follow_up`/`relation`/`mention_count`/`source`/`resolved_at`）合并更新、到期查询、冷却与关闭；`partner_relationship_state` 读写；`partner_presence` 作息画像、`partner_proactive_log` 决策留痕、`partner_outbox` `SKIP LOCKED` 并发领取、失败重试与超时改道（`rerouted_from`） | ✅ PASS (1.75s) |
| 6 | `crates/yq-cli/src/partner_runtime.rs`<br>`partner_runtime::tests::record_user_presence_updates_24h_histogram_and_counts_in_real_db` | **028**：`record_user_presence` 在真实 PG16 下 `ON CONFLICT DO UPDATE` 更新 `hour_histogram[$3]`（24 桶计数与 `load_circadian_profile` 聚合核验） | ✅ PASS (1.63s) |
| 7 | `crates/yq-cli/src/partner_runtime.rs`<br>`partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db` | **026 + 028 关联路径**：前后台「同一个我」`build_background_self_note` 聚合 `life_activities`、`life_reminders`、`hub_tasks` 三源真实数据（直接捕获并修复 3 处生产缺陷，见第四节） | ✅ PASS (1.50s) |
| 8 | `crates/yq-cli/src/partner_runtime.rs`<br>`partner_runtime::tests::persist_and_resume_compaction_checkpoint_round_trip_in_real_db` | **029**：五端统一入口 `agent::persist_compaction_checkpoint` + `agent::load_resumable_session_history` 跨重启重建（摘要 + 保留尾部 + 增量新轮次，已覆盖早期行不重复） | ✅ PASS (1.97s) |

同时已将上述全部 8 条新增用例接入 `.github/workflows/db-tests.yml`（每条分配独立一次性数据库，YAML 语法校验通过，共 25 个步骤）。

---

## 四、发现并修复的真实缺陷（改前红灯 → 改后绿灯）

在为 `partner_runtime.rs` 补齐真库集成测试时，发现前后台「同一个我」核心函数 `build_background_self_note`（`crates/yq-cli/src/partner_runtime.rs#L83-L157`）中的 **全部 3 条 SQL 查询均与真实 PostgreSQL Schema 不匹配**；由于调用处使用 `if let Ok(rows)` 静默吞错，在线下纯单测阶段从未暴露，导致该函数在真实库中永远返回 `None`：

1. **`life_activities` 不存在 `created_at` 列**（`009_life_loop.sql` 实际时间列为 `started_at` / `finished_at`）→ SQL 报 `column "created_at" does not exist` 被静默吞掉；
2. **`life_reminders.status` 错查 `'sent'`**（`026_life_reminders.sql` CHECK 约束与 `reminders.rs` 写入的终态均为 `'delivered'`）→ 永远命中 0 行；
3. **`hub_tasks` 双重错误**（`008_agent_hub.sql` 中 `id` 为 `UUID` 而非 `TEXT`，成功终态为 `'succeeded'` 而非 `'completed'`）→ `query_as::<_, (String, String, String)>` 触发类型解码失败被静默吞掉，且状态过滤漏掉全部成功任务。

### 改前红灯实证（未修复实现，提交前）

```text
=== yq-cli::partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db (db=n07_cli_bg_note) ===
RESULT: FAIL (exit=101)
running 1 test
test partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db ...
thread 'partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db' panicked at crates/yq-cli/src/partner_runtime.rs:598:14:
三条后台活动均存在，应聚合出后台上下文
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 320 filtered out; finished in 1.70s
```

### 修复与改后绿灯实证（提交 `bd77eb8`）

修复三处查询（`COALESCE(finished_at, started_at)`、`status = 'delivered'`、`uuid::Uuid` + `status IN ('succeeded', 'failed')`）后重跑：

```text
=== yq-cli::partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db (db=n07_cli_bg_note) ===
RESULT: PASS
running 1 test
test partner_runtime::tests::build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 320 filtered out; finished in 1.50s
```

---

## 五、人为破坏实现红绿对照证据（028 / 029 新增用例有效性校验）

除第四节真实缺陷的自然红绿验证外，对新写的 028 / 029 仓储集成测试逐一注入语义破坏，证实测试在实现退化时必然红灯失败，恢复实现后全绿通过：

| 测试用例 | 人为破坏点（验证后已立即还原） | 破坏时红灯实测输出 | 恢复后绿灯结果 |
|---|---|---|---|
| `compaction_checkpoints_upsert_cursor_and_incremental_reload`（029） | `crates/yq-db/src/compaction.rs` 将 `GREATEST(..., EXCLUDED.last_session_row_id)` 改为直接覆写 `EXCLUDED.last_session_row_id` | `EXIT=101`: `assertion left == right failed: GREATEST 必须阻止 last_session_row_id 倒退 (left: 4, right: 6)` | ✅ PASS (1.57s) |
| `memory_lifecycle_recall_conflict_supersede_archive_and_restore`（028） | `crates/yq-memory/src/lifecycle.rs` 在 `restore()` 中跳过 `prior_importance` 还原 | `EXIT=101`: `恢复后必须还原原重要度 0.8，实际=0.24000001` | ✅ PASS (1.59s) |
| `reminders_026_and_actor_partner_027_028_round_trip`（028） | `crates/yq-life/src/outbox.rs` 在 `reroute_stale_outbox()` 插入改道消息时把 `rerouted_from` 置 `NULL` | `EXIT=101`: `called Result::unwrap() on an Err value: RowNotFound` | ✅ PASS (1.75s) |

### 全部 8 条新增用例最终绿灯输出

```text
NEW_8_SUMMARY: PASS=8 FAIL=0 TOTAL=8
YAML OK; steps: 25
```

---

## 六、全工作区门禁复验与提交记录

清理临时测试容器后执行全工作区静态与回归门禁：

| 门禁命令 | 结果 | 实测摘要 |
|---|---|---|
| `cargo --locked fmt --check` | ✅ 通过（`FMT_EXIT=0`） | 零 diff |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | ✅ 通过（`CLIPPY_EXIT=0`） | 0 errors、0 warnings（耗时 6.30s） |
| `cargo test --workspace --locked --no-fail-fast` | ✅ 通过（`TEST_EXIT=0`） | **`1203 passed / 0 failed / 41 ignored`**（合计 1244 项；41 ignored = 40 条真库用例 + 1 条 `opencode serve` 实机用例） |
| 真库集成测试总计（隔离 PG16 + pgvector 0.8.7） | ✅ 通过 | **40 / 40 通过（32 条既有 + 8 条新增 024–029，0 失败）** |

### 本地提交记录（分支 `feat/v3.0`，未 push）

- `bd77eb8` `fix(cli): fix partner_runtime background_self_note SQL schema mismatches & add real-DB tests`
- `be32306` `test(db,memory,life,ci): add real PostgreSQL integration coverage for migrations 024-029`
- 下一提交：新增 `V3-BATCH3-REPORT.md`

---

## 七、遗留阻塞与诚实边界

1. **`yq-hub::adapters::opencode::tests::live_health_round_trip`（1 条非 DB `#[ignore]` 用例）**：依赖本机运行真实 `opencode serve` 外部守护进程，不属于 PostgreSQL 真库用例范围，本轮未运行（归属 `GAP-13` / 外部执行器实机验收）。
2. **`yq-life::stage3_soak::stage3_resident_attention_soak`**：本轮在隔离真库上已跑通默认 `12s` 实测（`elapsed_ms=13085 observations=2 model_calls=0`），但 `2h / 6h / 24h` 长时间浸泡与双物理机 `DIST-04` 断连/掉电演练归属 `GAP-05` 独立长跑批次，本报告不将其宣称为已通过长时浸泡验收。
3. **PG16 vs PG17 镜像版本说明**：本机离线镜像仓库已有 `pgvector/pgvector:pg16`（实测 PG 16.15 + pgvector 0.8.7），`.github/workflows/db-tests.yml` 在 GitHub Actions 上运行于 `pgvector/pgvector:pg17`；本批全部 8 条新增用例已写入 `db-tests.yml`，合入后将自动在 CI 的 PG17 实例上复跑。
