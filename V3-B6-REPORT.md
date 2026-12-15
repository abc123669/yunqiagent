# YunqiAgent 3.0 发布马拉松 · B6（GAP-07 / ERR-01 统一错误分类与 Correlation ID）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `6e1f478`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地提交，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务
  - ✅ 零凭据入提交与报告
  - ✅ 零新增外部 crate 依赖（`Cargo.toml` 与 `Cargo.lock` 零改动）

---

## 一、改动清单

### 1. 统一错误分类、严重度与请求级 `CorrelationId` 约定（底层共享契约）

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-distributed/src/diagnostic.rs` | 修改 | 保留既有 `OperationDiagnostic` / `Recovery` 100% 兼容；新增 6 类统一错误枚举 `ErrorCategory`（`Transient` / `Permanent` / `Auth` / `PolicyDenied` / `RateLimited` / `ContextOverflow`）、`ErrorSeverity`（`Info` / `Warn` / `Error` / `Critical`）、`ClassifyError` Trait、结构化回执 `ErrorReceipt`、兜底文本分类器 `classify_error_text`，以及请求级 `CorrelationId`（`X-Correlation-Id` / `YQ_CORRELATION_ID` 约定、ASCII 安全字符集校验、拒绝 CRLF 注入与凭据形态、合法透传/缺失自动生成 UUIDv4） |
| `crates/yq-distributed/src/lib.rs` | 修改 | 根模块重导出 `CORRELATION_ID_ENV`、`CORRELATION_ID_HEADER`、`ClassifyError`、`CorrelationId`、`ErrorCategory`、`ErrorReceipt`、`ErrorSeverity`、`OperationDiagnostic`、`Recovery`、`classify_error_text` |
| `crates/yq-distributed/src/confine.rs` | 修改 | 为 `ConfineError` 实现 `ClassifyError`（统一映射 `PolicyDenied`） |
| `crates/yq-distributed/src/executor.rs` | 修改 | 为 `ExecutorError` 实现 `ClassifyError`（`AuthenticationRequired` → `Auth`、`ApprovalUnavailable` → `PolicyDenied`、`Timeout` → `Transient`、`StartFailed`/`ProcessFailed` 按内容细分、其余 → `Permanent`） |
| `crates/yq-core/src/error.rs` | 修改 | 重导出上述统一类型；新增基于 `tokio::task_local!` 的跨异步调用链作用域传播 `with_correlation_id` / `current_correlation_id` / `current_or_new_correlation_id`；为 `ToolError`、`CoreError`、`PersonaError` 实现 `ClassifyError` 及 `classify_io_error` |
| `crates/yq-core/src/lib.rs` | 修改 | 重导出统一错误分类与 `correlation_id` 作用域 API |

### 2. 全工作区错误映射与跨通道 `correlation_id` 串联

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-db/src/lib.rs` | 修改 | 新增 `classify_sqlx_error_category`（覆盖 `PoolTimedOut`/`Io` 与 PG SQLSTATE `28000`/`28P01`、`42501`、`08*`/`53*`/`40001`/`40P01`/`57P01-03`）、`DbError::category_name()`、`is_transient()` 与经 `yq_redact::redact_secrets` 脱敏的 `redacted_message()` |
| `crates/yq-llm/src/client.rs` | 修改 | 为 `ProviderFailureClass`、`FailureSignal`、`LlmError` 实现 `ClassifyError`（完整覆盖 6 类）；`LlmClient` 发请求时自动从当前作用域透传 `X-Correlation-Id` 请求头，重试告警日志携带 `correlation_id` 与 `error_category`，保留既有响应体脱敏 |
| `crates/yq-master/src/lib.rs` | 修改 | 为 `MasterError` 实现 `ClassifyError`（`UnauthenticatedWorker`/`WorkerIdentityMismatch` → `Auth`，`ReplayNotProven`/`ReconciliationRequired`/`InventoryMismatch`/`ProviderIncompatible` → `PolicyDenied`，`StaleLease` → `Transient`，`Database` 按 `sqlx::Error` 细化，其余 → `Permanent`） |
| `crates/yq-hub/src/store.rs` | 修改 | 为 `StoreError` 实现 `ClassifyError`（复用 `yq_db::classify_sqlx_error_category`） |
| `crates/yq-hub/src/manager.rs` & `crates/yq-hub/src/lib.rs` | 修改 | `SubmitRequest` 新增 `correlation_id: Option<String>`；`insert_submission` 持久化 `payload.correlation_id`（优先透传合法入站 ID，缺省自动生成 UUIDv4）；新增 `task_correlation_id`；`supervise` / `run_task` / `fail_claimed` / `absorb_adapter_events` / `drain_remaining_adapter_events` / `retry_task_with` 全链路透传同一 `correlation_id` 到每条 `hub_task_events`、`hub_tasks.result` 与重试任务；失败事件统一写入 `error_category` / `error_severity` / `error_code` 并对嵌套 JSON 字符串递归执行 `yq-redact` 脱敏 |
| `crates/yq-core/src/tools/delegate.rs` | 修改 | `DelegateRequest` 新增 `correlation_id: Option<String>`；`DelegateTool::execute` 自动读取 `current_correlation_id()` 透传至下游 Hub 委派回调 |
| `crates/yq-cli/src/diagnostics.rs` | **新增** | CLI 统一诊断中枢：`classify_anyhow_error`（沿异常链强类型 downcast 优先，再文本兜底）、`classify_db_error` / `classify_sqlx_error`、`build_redacted_receipt` / `build_anyhow_receipt`（强制 `yq_redact::redact_secrets`）、`format_repl_error_receipt`、`format_qq_error_receipt`、`gateway_http_status_for_chat_error` 与 `gateway_error_json` |
| `crates/yq-cli/src/agent.rs` | 修改 | `AgentReply` 新增 `correlation_id: String`；`Agent::respond_with_context` 继承当前作用域（或自动生成）`correlation_id`，包裹 `with_correlation_id` 与 `tracing::info_span!("agent_turn", correlation_id = %...)`，自动串联 LLM 与工具执行 |
| `crates/yq-cli/src/gateway.rs` | 修改 | HTTP 入口解析并回传 `X-Correlation-Id` 响应头与 JSON `correlation_id` 字段；WebSocket 握手、错误帧、`hello`/`pong`/`chat_reply`/`session_sync` 均透传同一 `correlation_id`；全部错误路径（400/401/403/404/408/409/413/422/429/431/500/502/503）输出统一 `error_category` / `error_severity` / `error_code` / `retryable` / `recovery` / `correlation_id` 且全量过 `yq-redact`；`execute_gateway_chat` 绑定 `with_correlation_id` 作用域 |
| `crates/yq-cli/src/main.rs` & `crates/yq-cli/src/life_cli.rs` | 修改 | REPL 每回合生成 `correlation_id` 并进入 `with_correlation_id` + `repl_turn` span，失败走 `format_repl_error_receipt` 输出脱敏回执与 `cid`；`hub submit` 新增 `--correlation-id`（含 `YQ_CORRELATION_ID` 环境变量）并在文本/JSON 回显；`delegate_submit_request` 与 `life_cli` 自动透传当前作用域 `correlation_id` 到 Hub；OneBot / 官方 QQ 路径同步接入 `with_correlation_id`、结构化日志与 `format_qq_error_receipt` |
| `docs/upgrade-ledger.md` | 修改 | 将 `ERR-01` 状态从「待办」更新为「已实现（B6 闭环）」并登记实现口径 |

---

## 二、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@6e1f478`）

- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：退出码 `0`
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：退出码 `0`
- `cargo test --workspace --locked --no-fail-fast`：退出码 `0`，**50 targets，1208 passed / 0 failed / 41 ignored（total 1249）**
- 现状代码核查：`yq-core::error`、`yq-db::DbError`、`yq-llm`、`yq-master`、`yq-hub`、`yq-cli` 各自维护独立错误枚举，无 6 类统一分类与 `ErrorSeverity`；Gateway HTTP/WS 与 REPL/Hub 均无 `correlation_id` 生成与透传。

### 2. 新测试在旧实现下的真实红灯

在不改动生产代码前提下，针对 Gateway HTTP/WS 关联 ID 透传与错误分类、Hub 任务与事件 `correlation_id` + `error_category` 写入两个运行态行为测试，均在旧实现下直接编译并运行失败（真实红灯）：

```text
$ cargo test --locked -p yq-cli gateway::tests::gateway_propagates_correlation_id_and_unified_error_category -- --nocapture
running 1 test
thread 'gateway::tests::gateway_propagates_correlation_id_and_unified_error_category' panicked at crates/yq-cli/src/gateway.rs:1252:9:
HTTP 响应头必须回传 X-Correlation-Id，实际:
HTTP/1.1 200 OK
Content-Type: application/json; charset=utf-8
Content-Length: 114
Connection: close

{"service":"yunqiagent-gateway","status":"ok","timestamp":"2026-12-15T04:04:38.182068605+00:00","version":"3.0.0"}
test gateway::tests::gateway_propagates_correlation_id_and_unified_error_category ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 321 filtered out; finished in 0.00s
```

```text
$ cargo test --locked -p yq-hub manager::tests::hub_task_and_events_carry_correlation_id_and_error_category -- --nocapture
running 1 test
thread 'manager::tests::hub_task_and_events_carry_correlation_id_and_error_category' panicked at crates/yq-hub/src/manager.rs:4519:14:
hub_tasks.payload 必须写入 correlation_id
test manager::tests::hub_task_and_events_carry_correlation_id_and_error_category ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 131 filtered out; finished in 0.02s
```

此外，在补齐 Hub 失败事件脱敏单测 `hub_propagates_explicit_correlation_id_through_retry_and_redacts_failure` 时，单测实际拦截了一处隐蔽缺陷：`ExecutorEvent::Failed` 采用 `#[serde(tag = "kind", content = "data")]` 嵌套序列化，凭据位于 `data.message` 而非顶层 `message`，促使在 `attach_event_context` 中补齐嵌套 JSON 递归脱敏 `redact_json_strings` 后转绿。

### 3. 改后专项绿灯（15 项新增自动化测试 15/15 通过）

| Crate | 新增测试名 | 验证覆盖点 | 结果 |
| --- | --- | --- | --- |
| `yq-distributed` | `diagnostic::tests::error_category_roundtrip_codes_and_defaults` | 6 类 `ErrorCategory` 序列化、错误码、默认严重度、重试/恢复建议与 HTTP 状态码 | ✅ ok |
| `yq-distributed` | `diagnostic::tests::correlation_id_validates_propagates_and_rejects_injection_or_secrets` | `CorrelationId` 生成、合法透传、拒绝空串/超长/CRLF 注入/凭据形态 | ✅ ok |
| `yq-distributed` | `diagnostic::tests::classify_error_text_covers_all_six_categories` | 兜底文本分类器 6 类优先级与归类 | ✅ ok |
| `yq-core` | `error::tests::core_and_tool_errors_map_to_unified_categories` | `ToolError` / `CoreError` / `PersonaError` / `io::Error` 统一分类映射 | ✅ ok |
| `yq-core` | `error::tests::task_local_correlation_id_propagates_across_nested_awaits` | `with_correlation_id` 跨异步 yield 点透传与退出作用域清理 | ✅ ok |
| `yq-db` | `tests::db_error_classification_and_redaction` | `DbError` / `sqlx::Error` 分类与连接串口令脱敏 | ✅ ok |
| `yq-llm` | `client::resilience_tests::llm_error_maps_all_six_unified_categories` | `LlmError` / `ProviderFailureClass` 全部 6 类映射 | ✅ ok |
| `yq-llm` | `client::resilience_tests::llm_client_propagates_correlation_id_header_over_http_and_redacts_error_body` | 真实回环 HTTP 验证 `LlmClient` 透传 `X-Correlation-Id` 且 401 错误体脱敏 | ✅ ok |
| `yq-master` | `tests::master_error_maps_to_unified_categories` | `MasterError` 全变体映射（Auth / PolicyDenied / Transient / Permanent） | ✅ ok |
| `yq-hub` | `manager::tests::hub_task_and_events_carry_correlation_id_and_error_category` | Hub 成功与失败任务的 `payload` 与全量事件串联同一 `correlation_id` 及 `error_category` | ✅ ok |
| `yq-hub` | `manager::tests::hub_propagates_explicit_correlation_id_through_retry_and_redacts_failure` | 显式 `correlation_id` 经执行、失败事件嵌套脱敏、`retry_task_with` 重试任务全链路保留 + `StoreError` 映射 | ✅ ok |
| `yq-cli` | `diagnostics::tests::anyhow_error_chain_maps_all_six_categories_accurately` | `anyhow::Error` 异常链强类型 downcast 覆盖全部 6 类 | ✅ ok |
| `yq-cli` | `diagnostics::tests::repl_and_qq_error_receipts_preserve_correlation_id_and_redact_secrets` | REPL / QQ 错误回执保留 `correlation_id`、分类并彻底脱敏 `sk-...` 凭据 | ✅ ok |
| `yq-cli` | `gateway::tests::gateway_propagates_correlation_id_and_unified_error_category` | Gateway HTTP `/health`、401 Auth、400 非法 JSON 脱敏与 WS `/ws` 帧全串联同一 `correlation_id` | ✅ ok |
| `yq-cli` | `hub_cli_tests::repl_or_gateway_turn_correlation_id_propagates_through_delegate_to_hub_events` | **端到端链路**：REPL/Gateway 回合作用域 → `DelegateTool` → `delegate_submit_request` → Hub 任务与 `hub_task_events` 全程共享同一 `correlation_id` 与分类 | ✅ ok |

---

## 三、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**50 targets，1223 passed / 0 failed / 41 ignored（total 1264）**，相对改前基线净增 **+15 passed**、0 退化 |

---

## 四、遗留边界与后续说明

1. **41 条 `#[ignore]` 用例**：构成与 B5 一致（40 条依赖一次性隔离 PostgreSQL+pgvector 测试库 `YQ_TEST_DATABASE_URL`，1 条依赖本机运行 `opencode serve`），本次不触碰生产库与线上服务，维持原有 ignored 状态；B6 的新增行为全部可在无外部服务的离线工作区单测中 100% 稳定复现。
2. **远端分布式 Worker/Master 跨进程入站透传**：Master/Worker 既有协议已以 `task_id` / `attempt_id` 作为 `OperationDiagnostic.correlation_id` / `trace_id`，且本批已完成 `MasterError` 与 `ExecutorError` 的 6 类统一分类映射；若后续需在分布式 `TaskRequest` 线协议中额外携带上游 HTTP `X-Correlation-Id`，可在不破坏协议 v3 的前提下作为可选字段平滑扩展。
