# YunqiAgent 3.0.0 · B20 交付报告 — 全仓库硬编码审计与低风险配置收口

- **任务编号**：B20（3.0.0 树莓派上线后「可维护性收尾」批次：全仓库硬编码审计 + 低风险纯增量收口）
- **基线提交**：`feat/v3.0` @ `5a8f80c`
- **日期**：2026-12-16
- **红线核验**：
  - 全程未触碰生产配置 `~/.yunqiagent/config.toml`（任务前后 `stat` 核验均为 `size=384 mtime=2026-12-05 14:40:53.290408636 +0800`）；
  - 全程未触碰生产数据库容器 `yunqiagent-pg`、任何宿主机在线服务及树莓派运行中二进制；
  - 严守禁止红线：未改协议字段名/语义、未改数据库 schema、未改外部 API 契约、未做大范围重构；所有高风险与中风险项严格「只记录不实施」；
  - 仅在本地 `feat/v3.0` 提交，**绝未 push**。

---

## 一、审计条数统计与风险分级

全仓库扫描覆盖 `crates/` 全部 19 个 crate（含源码、examples 与全部单测/集成测试）、`scripts/` 全部 15 个脚本、`systemd/` 全部 6 个文件、`.github/workflows/` 全部 3 个工作流以及根目录运维编排文件（`docker-compose.yml`、`.env.example`、`verify_phase1.sh`、`packaging/`）。完整逐条清单见 `docs/HARDCODE-AUDIT.md`。

| 风险等级（按改动与兼容性风险） | 审计条数 | B20 已收口 | 待专门批次 / 后续排期 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| **高风险**（`HR-01` ~ `HR-04`） | 4 | 0 | **4** | 涉及 DB schema/索引迁移、跨模块时区统一、线上渠道端点或人设输出变更，仅建档不实施 |
| **中风险**（`MR-01` ~ `MR-13`） | 13 | 0 | **13** | 涉及安全边界/网络策略、跨平台备份回滚、认知循环/路由、systemd 模板与守门测试联动，仅建档不实施 |
| **低风险**（`HC-01` ~ `HC-12` + `LR-01` ~ `LR-12`） | 24 | **12** | **12** | 本批对收益最高、改动面最干净的 12 组（`HC-01` ~ `HC-12`）完成纯增量收口；其余 12 组（`LR-01` ~ `LR-12`）完整建档留后续按需微批次收口 |
| **边界项 / 建议观察**（`SG-01` ~ `SG-12`） | 12 | 0 | **12（建议观察）** | 拿不准是否应暴露配置或当前默认基线合理的条目，已注明理由不强改 |
| **合计** | **53** | **12** | **41** | 另已审查并明确排除协议号/枚举/加密常数/SQL 方言/隔离测试安全红线等合理常量 |

---

## 二、已修 vs 待专门批次对照表

| B20 已修（低风险纯增量收口，12 组） | 待专门批次 / 后续排期（41 项） |
| :--- | :--- |
| **HC-01 (`yq-llm` + `yq-cli`)**：`LlmConfig` 新增 `connect_timeout_secs` / `max_attempts` / `backoff_base_ms` / `max_retry_delay_secs` / `max_vision_images` / `vision_detail`（全 `#[serde(default)]` + env 覆盖）；修复 `assemble.rs` `.take(4)` 并同步 `AppConfig.vision.{max_images, detail}` | **高风险 · HR-01 (`yq-memory` + `yq-db`)**：向量维度 `DIMENSIONS = 1024` 与 `001_init.sql` `vector(1024)` / HNSW 索引强绑定（需 schema 迁移与历史重算） |
| **HC-02 (`yq-db` + `yq-cli`)**：新增 `DbPoolConfig` + `connect_with_config` 与 `YQ_DB_*` env 覆盖；`DatabaseConfig` 新增池字段及 `distributed_max_connections`（`YQ_DISTRIBUTED_DB_MAX_CONNECTIONS`），接线 `pool()` / `shared.rs` / `agent.rs` | **高风险 · HR-02 (`yq-qqofficial`)**：`API_BASE` / `TOKEN_URL` 硬编码且 `sandbox = true` 在 `OfficialApi::new` 中被忽略（需 QQ 渠道专项回归） |
| **HC-03 (`yq-cli`)**：新增 `[runtime].max_concurrent_messages`（`YQ_MAX_CONCURRENT_MESSAGES`）与 `gate::init_gate`；`YQ_DEBUG_RAW` 移除写死 `/tmp/`，改用 `YQ_DEBUG_RAW_DIR` → `std::env::temp_dir()` | **高风险 · HR-03 (`yq-qq`)**：通用净化器 `sanitize.rs:109` 硬编码胡桃人设「本堂主」（需与 Persona/Anti-OOC 专项联动） |
| **HC-04 (`yq-cli`)**：`GatewayConfig` 新增 `http_read_timeout_secs` / `max_http_header_bytes` / `max_http_body_bytes` / `ws_broadcast_capacity` / `outbox_poll_secs` / `outbox_batch_size` 并全链路接线 `gateway.rs`（解决 1 MiB 写死与 8 MiB 图片冲突） | **高风险 · HR-04 (`yq-life` / `yq-usage` / `yq-heartbeat`)**：跨模块 `Local` / `Utc` / PG 会话时区混用（需统一 `AppConfig.timezone` 与日界线语义专项） |
| **HC-05 (`yq-cli`)**：新增 `[sysmon]` 配置段（`SysmonConfig`）接线 `MemoryMonitorConfig` 与 `RestartGuardConfig`；修正 `sysmon.rs:204` 打印 `(boots, boots)` 笔误 | **中风险 · MR-01 (`yq-master` / `yq-worker`)**：强制 Tailscale CIDR + `ws://` 明文阻断 WireGuard / 内网 / TLS 部署 |
| **HC-06 (`yq-life`)**：`LifeConfig` 标量区（位于 `caps`/`quiet_hours` 之前）新增 `fail_backoff_after`（`YQ_LIFE_FAIL_BACKOFF_AFTER`）、`seed_urls`、`poll_interval_secs`、`outbox_stale_secs`、`outbox_local_batch`、`consolidation_interval_hours`、`alert_threshold`、`delegation_timeout_secs` 并接线 `lib.rs` | **中风险 · MR-02 (`yq-cli`)**：`KenkinConfig` 默认 `ws_url` 指向第三方私人域名 `chat.kenkin.top:65533`（改默认需迁移告知） |
| **HC-07 (`yq-heartbeat` + `yq-cli`)**：`HeartbeatConfig` 新增 `max_message_chars` / `max_items` / `prefix` 与 `YQ_HOME` / `YUNQI_CONFIG_DIR` 支持；新增 `compose_reminder_with` 与 `[heartbeat]` 段并接线 `cmd_serve` | **中风险 · MR-03 (`yq-core` / `yq-cli`)**：备份与 `/stop` 回滚写死 Linux `bash` + `nice` + `ionice` + `tar` + `zstd`（macOS/Windows 失败） |
| **HC-08 (`yq-usage` + `yq-cli`)**：`codex_quota_probe()` 支持 `YQ_CODEX_BIN` / `YQ_CODEX_PROBE_TIMEOUT_SECS`；`UsageConfig` 新增 `codex_bin` / `codex_probe_timeout_secs` 并接线 `usage_cli.rs` | **中风险 · MR-04 ~ MR-08**：`yq-qqofficial` `ReconnectPolicy` 与 `!max_retries == 0` 运算符优先级 Bug；`yq-life` `cognition` 30s/256 token 上限；`yq-memory` `.no_proxy()` 与单会话 `OnceLock`；`yq-worker` 验收工具白名单；`yq-distributed` 围栏宽限 |
| **HC-09 (`yq-tui` + `yq-cli`)**：`AppState` 新增 `assistant_name` 与 `run_tui_with_name`，`cmd_tui` 传入生效的 `persona.name`，消除界面写死「云栖」 | **中风险 · MR-09 ~ MR-13**：`yq-actor` `TASK_KEYWORDS` 绑定中文/Rust；`yq-core` 公开导出的胡桃 `SYSTEM_PROMPT`；`yq-usage` 缓存读写分费率迁移；`systemd` worker/gateway unit 模板与守门测试联动；测试/压测脚本环境依赖清理 |
| **HC-10 (`yq-core`)**：`FetchTool::with_max_body_bytes` / `with_max_cache_entries` 提升为 `pub fn`；`ops.rs:422` 超时文案改为按 `config.window.as_secs()` 动态渲染 | **其余低风险待排期 · LR-01 ~ LR-12（12 项）**：`yq-master` `[master]` 段、`yq-distributed` `EventSpool`、`yq-worker` 重连/透传 env、`yq-hub` `RoutePolicy`/适配器、`yq-plugin` 超时/WASM 上限、`yq-memory` RRF/检索超参、`yq-db` `AuditConfig`、`yq-actor` `[actor]` 段、`yq-onebot/qq` 分片/shard、`yq-cli` Agent/Serve 细项、`yq-core` Bash/Search、`yq-life` planner/outbox 细项 |
| **HC-11 (`yq-worker`)**：修复 Windows `default_git_path` `r"C:\\..."` 双反斜杠 Bug 并支持 `YQ_WORKER_GIT_PATH` + `/opt/homebrew/bin/git`；`WorkerConfig` / `VerificationPolicy` 新增 `worktree_timeout_secs`（统一 15s/30s 错配）、`default_task_timeout_secs`、`claude_max_turns`、`hermes_max_turns`、`codex_sandbox_mode`、`command_timeout_secs`、`max_output_bytes`；`hermes_local_credentials_present` 尊重 `HERMES_HOME`；`capture_snapshot` 改用 `executor_id` | **边界项 / 建议观察 · SG-01 ~ SG-12（12 项）**：默认本地 LLM 占位、中文固定区文案、脱敏规则追加白名单、压缩 500 条保护、CST 缩写歧义、有界内存护栏、Windows `tasklist` 本地化等 |
| **HC-12 (运维与发布脚本)**：`docker-compose.yml` 修复 `healthcheck` 跟随 `$$POSTGRES_USER`/`$$POSTGRES_DB` 并参数化镜像/容器名/端口/卷；`quickstart.{sh,ps1}` 参数化 PG 项；`package-first-usable.sh` 与 `release-packs.yml` 默认版本自动读取 `Cargo.toml`；`verify_phase1.sh` 清除 `/mnt/kingston-data`、`127.0.0.1:10810`、`192.168.0.99` | — |

---

## 三、先红后绿对照（Red → Green）

### 3.1 修复前真实失败输出（Red）

#### (A) B20 集成守门测试（`cargo test --locked -p yq-cli --test v3_hardcode_audit_b20_guard -- --nocapture`）
```text
running 4 tests
thread 'b20_hc09_to_hc11_source_contracts_remove_hardcoded_bugs' panicked at crates/yq-cli/tests/v3_hardcode_audit_b20_guard.rs:230:5:
yq-tui AppState 必须支持可配置 assistant_name

thread 'b20_hc12_ops_and_scripts_remove_machine_specific_hardcoding' panicked at crates/yq-cli/tests/v3_hardcode_audit_b20_guard.rs:48:5:
docker-compose.yml healthcheck 不得写死 -U yunqi -d yunqiagent

thread 'b20_hc01_to_hc08_llm_and_life_configs_are_backward_compatible_and_effective' panicked at crates/yq-cli/tests/v3_hardcode_audit_b20_guard.rs:153:9:
LlmConfig 新增字段未生效或丢失: connect_timeout_secs = 12

test b20_hc09_to_hc11_source_contracts_remove_hardcoded_bugs ... FAILED
test b20_hc12_ops_and_scripts_remove_machine_specific_hardcoding ... FAILED
test b20_hc01_to_hc08_llm_and_life_configs_are_backward_compatible_and_effective ... FAILED
test b20_audit_doc_exists_and_categorizes_all_risk_levels ... ok

test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

#### (B) `yq-cli` 与 `yq-worker` 单元配置测试（Red）
```text
# cargo test --locked -p yq-cli --bin yunqiagent config::tests::b20
thread 'config::tests::b20_legacy_config_compat_and_new_sections_roundtrip' panicked at crates/yq-cli/src/config.rs:828:13:
AppConfig 未保留新配置字段: max_connections = 32
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 345 filtered out; finished in 0.01s

# cargo test --locked -p yq-worker config::tests::b20
thread 'config::tests::b20_worker_config_legacy_compat_and_new_fields_parse' panicked at crates/yq-worker/src/config.rs:388:39:
带 B20 新字段的 worker.toml 必须解析通过: TomlError { message: "unknown field `worktree_timeout_secs`, ..." }
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 28 filtered out; finished in 0.00s
```

#### (C) 全量回归门禁捕获并闭环的意外边界
首次跑全工作区测试时，`life_cli::tests::default_app_config_keeps_existing_toml_byte_identical`（断言默认 `AppConfig::to_toml_string()` 不含 `"life"` 子串）命中了新增字段名 `max_lifetime_secs` 中的 `"life"`。通过为 `DatabaseConfig.max_lifetime_secs` 添加 `#[serde(skip_serializing_if = "is_default_db_max_lifetime_secs")]`（默认 1800 时不污染默认模板，显式设置非默认值时正常序列化并往返解析），在不改动任何既有回归测试的前提下通过全部门禁。

### 3.2 修复后真实通过输出（Green）

#### (A) 各 Crate 专项单测 + B20 守门测试（全部证明旧 config 兼容 + 新字段生效）
```text
# yq-llm
test config::tests::b20_llm_config_legacy_compat_and_retry_vision_fields_effective ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 124 filtered out; finished in 0.00s

# yq-db
test tests::b20_db_pool_config_defaults_and_env_overrides ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 28 filtered out; finished in 0.00s

# yq-life
test config::tests::b20_life_config_new_fields_parse_normalize_and_serialize ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 138 filtered out; finished in 0.00s

# yq-heartbeat
test tests::b20_heartbeat_respects_yq_home_and_custom_reminder_limits ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s

# yq-usage
test codex_quota::tests::b20_codex_probe_settings_defaults_and_env_override ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 30 filtered out; finished in 0.00s

# yq-tui
test app::tests::b20_custom_assistant_name_replaces_hardcoded_label ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s

# yq-worker
test config::tests::b20_worker_config_legacy_compat_and_new_fields_parse ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 28 filtered out; finished in 0.00s

# yq-cli unit (含老配置解析、新段往返、Gateway 自定义 max_http_body_bytes=2048 实测返回 413)
test gateway::tests::b20_custom_http_body_limit_takes_effect ... ok
test config::tests::b20_legacy_config_compat_and_new_sections_roundtrip ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 345 filtered out; finished in 0.00s

# yq-cli B20 guard
test b20_hc12_ops_and_scripts_remove_machine_specific_hardcoding ... ok
test b20_audit_doc_exists_and_categorizes_all_risk_levels ... ok
test b20_hc01_to_hc08_llm_and_life_configs_are_backward_compatible_and_effective ... ok
test b20_hc09_to_hc11_source_contracts_remove_hardcoded_bugs ... ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

#### (B) 脚本参数化冒烟（`quickstart.sh --print-only` + `bash -n`）
```text
$ bash -n scripts/quickstart.sh scripts/package-first-usable.sh verify_phase1.sh
(exit 0)

$ YQ_PG_CONTAINER=yq-b20-smoke-pg YQ_PG_IMAGE=registry.local/pgvector:pg17 POSTGRES_USER=custom_u POSTGRES_DB=custom_db bash scripts/quickstart.sh --print-only
docker run -d --name yq-b20-smoke-pg -e POSTGRES_USER=custom_u -e POSTGRES_PASSWORD=*** -e POSTGRES_DB=custom_db -p 127.0.0.1:5432:5432 -v yunqiagent-pgdata:/var/lib/postgresql/data registry.local/pgvector:pg17 postgres
docker exec yq-b20-smoke-pg pg_isready -U custom_u -d custom_db   # 轮询到就绪
export DATABASE_URL=postgres://custom_u:***@127.0.0.1:5432/custom_db
```

---

## 四、三道本地门禁数字（`--locked`）

| 门禁 | 命令 | 结果 |
| :--- | :--- | :--- |
| **1. 格式检查** | `cargo fmt --check` | **PASS**（exit 0，0 差异） |
| **2. 静态检查** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | **PASS**（exit 0，0 warnings / 0 errors，含 examples 与全部测试目标） |
| **3. 全量测试** | `cargo test --locked --workspace --no-fail-fast` | **PASS**（exit 0：**68 suites / 1362 passed / 0 failed / 41 ignored**；41 条 ignored 全部为既有需真 PostgreSQL 的 `#[ignore]` 用例，本批新增 0 条 ignored） |

---

## 五、交付物与变更文件清单

- **审计清单**：`docs/HARDCODE-AUDIT.md`
- **交付报告**：`V3-B20-REPORT.md`
- **新增守门测试**：`crates/yq-cli/tests/v3_hardcode_audit_b20_guard.rs`
- **低风险配置收口与测试文件**：
  - `crates/yq-llm/src/{config,client,assemble}.rs`
  - `crates/yq-db/src/lib.rs`
  - `crates/yq-life/src/{config,lib,scheduler}.rs`
  - `crates/yq-heartbeat/src/lib.rs`、`crates/yq-heartbeat/examples/perf_heartbeat_jitter.rs`
  - `crates/yq-usage/src/{codex_quota,usage}.rs`
  - `crates/yq-tui/src/{app,ui,lib}.rs`
  - `crates/yq-core/src/{ops.rs,tools/fetch.rs}`
  - `crates/yq-worker/src/{config,main,runner}.rs`
  - `crates/yq-cli/src/{config,gate,sysmon,gateway,shared,agent,usage_cli,main}.rs`
  - `docker-compose.yml`、`scripts/quickstart.sh`、`scripts/quickstart.ps1`、`scripts/package-first-usable.sh`、`.github/workflows/release-packs.yml`、`verify_phase1.sh`
