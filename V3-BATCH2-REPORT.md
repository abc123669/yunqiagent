# YunqiAgent 3.0 发布冲刺 · 第二批（P0 必修项）实证验收报告

- **执行日期**：2026-12-15
- **分支与基线**：`feat/v3.0`（从 `b44c360` 建分支，仅本地提交，未执行 `git push`）
- **工具链**：`rustc 1.90.0`（严格遵循 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅修改本仓库代码/文档/配置，未触碰 `~/.yunqiagent/`，未触碰生产服务
  - ✅ 零新增外部依赖（`Cargo.lock` 仅同步 19 个工作区 crate 版本 `0.1.0 → 3.0.0`）
  - ✅ 全部改动按项拆分为 3 个独立本地 commit（+ 本验收报告 commit），未 push

---

## 总览

| 序号 | P0 项目 | 对应提交 | 改前状态 | 改后结果 |
|---|---|---|---|---|
| 1 | **P0-① fmt 门禁** | `8daa769` | `cargo --locked fmt --check` 退出码 `1`（20 个文件有差异） | `cargo --locked fmt --check` 退出码 `0`；`clippy -D warnings` 0 警告；全量测试 `1199 passed / 0 failed / 33 ignored` |
| 2 | **P0-② 版本号与发布流水线** | `d071fb1` | `Cargo.toml` / `Cargo.lock` / 二进制 `--version` 均为 `0.1.0`；`release-packs.yml` 仅匹配 `v2.*`/`v*-first-usable` 且硬编码 `--prerelease`；无 `CHANGELOG.md` | 工作区 19 个 crate 与 `Cargo.lock` 全升 `3.0.0`；`--version` 均输出 `3.0.0`；工作流支持 `v3.*` 并按 tag 自动判断 `--prerelease`；同步打包脚本与文档并新增 `CHANGELOG.md` |
| 3 | **P0-④ gateway 安全加固** | `597db7c` | 3 项安全单测红灯实证失败（`EXIT=101`）：`0.0.0.0`+空 token 不拒启、同会话并发无 `409`、慢速 HTTP 无限挂起 | 全部 fail-closed 拦截 + 会话并发锁（HTTP `409` / WS `busy`）+ HTTP 读超时（`408`）+ 1 MiB 请求体上限（`413`）+ 错误脱敏；`gateway::tests` 6/6 全绿，最终全量测试 **`1203 passed / 0 failed / 33 ignored`** |

---

## 一、P0-① fmt 门禁（提交 `8daa769`）

### 1. 改动文件（20 个 Rust 源文件，纯 `rustfmt` 格式排版，零逻辑变更）

- `crates/yq-actor/src/{dramatic_memory,lib,presence,relationship}.rs`
- `crates/yq-cli/src/{agent,desktop,gateway,main,partner_runtime,remote_auth}.rs`
- `crates/yq-core/src/compaction.rs`
- `crates/yq-core/tests/compaction_invariants_and_bench.rs`
- `crates/yq-db/src/lib.rs`
- `crates/yq-life/src/{eval,interruptibility,lib,share}.rs`
- `crates/yq-llm/src/assemble.rs`
- `crates/yq-memory/src/{lifecycle,rerank}.rs`

### 2. 改前实证

```text
$ cargo --locked fmt --check -- --files-with-diff; echo "EXIT=$?"
/home/yunqi/yunqiagent-main/crates/yq-actor/src/dramatic_memory.rs
/home/yunqi/yunqiagent-main/crates/yq-actor/src/lib.rs
...（共 20 个文件）...
/home/yunqi/yunqiagent-main/crates/yq-memory/src/rerank.rs
EXIT=1
```

### 3. 改后实证

```text
$ cargo fmt --all && cargo --locked fmt --check; echo "FMT_EXIT=$?"
FMT_EXIT=0
# 20 files changed, 2651 insertions(+), 2368 deletions(-)

$ cargo clippy --locked --workspace --all-targets -- -D warnings; echo "CLIPPY_EXIT=$?"
Finished `dev` profile [unoptimized + debuginfo] target(s) in 8.69s
CLIPPY_EXIT=0

$ cargo test --workspace --locked --no-fail-fast
TEST_EXIT=0
TOTAL: 1199 passed; 0 failed; 33 ignored; sum=1232
```

---

## 二、P0-② 版本号与发布流水线（提交 `d071fb1`）

### 1. 改动文件（7 个文件）

- `Cargo.toml`：`[workspace.package].version` 由 `"0.1.0"` 升至 `"3.0.0"`（工作区全部 19 个成员 crate 均通过 `version.workspace = true` 继承）
- `Cargo.lock`：经 `cargo check --workspace` 同步，全部 19 个 `yq-*` crate 版本由 `0.1.0` 更新为 `3.0.0`（零外部依赖变动、零冲突）
- `.github/workflows/release-packs.yml`：
  - `on.push.tags` 新增 `"v3.*"`（兼容保留 `"v2.*"` 与 `"v*-first-usable"`）
  - `workflow_dispatch` 新增可选参数 `inputs.version`（默认 `"3.0.0"`），默认 `PACK_VERSION` 升至 `3.0.0`
  - 去掉硬编码 `--prerelease`，改为按 tag 自动判断：含 `-` 预发布后缀（如 `v3.0.0-rc.1`、`v0.1.0-first-usable`）自动附加 `--prerelease`，正式版本 tag（如 `v3.0.0`、`v3.1.0`）直接发布为正式 Release
- `scripts/package-first-usable.sh`：默认版本改为 `3.0.0`，更新 `BUILD.txt` 说明与 `gateway` 帮助项校验
- `packaging/PACK-README.md`、`packaging/RELEASE-NOTES.md`：版本号、多架构资产命名与核心更新同步至 `3.0.0`，保留 DIST-04 硬件浸泡与 `yq-plugin` 诚实边界说明
- `CHANGELOG.md`（新增）：按 Keep a Changelog 规范记录 `3.0.0` 相对 `0.1.0` 的主要能力、发布流水线变更、安全加固与已知边界

### 2. 改前实证

```text
$ grep -n 'version' Cargo.toml | head -n 1
40:version      = "0.1.0"

$ awk '/^name = "yq-/{n=$0; getline; print n, $0}' Cargo.lock
name = "yq-actor" version = "0.1.0"
...（全部 19 个 yq-* crate 均为 0.1.0）...
name = "yq-worker" version = "0.1.0"

$ cargo run --locked -q -p yq-cli -- --version && cargo run --locked -q -p yq-worker -- --version
yunqiagent 0.1.0
yunqiagent-worker 0.1.0

$ grep -nE "tags:|v2\.|PACK_VERSION|--prerelease" .github/workflows/release-packs.yml
28:    tags:
30:      - "v2.*"
92:          PACK_VERSION: ${{ github.ref_type == 'tag' && github.ref_name || '0.1.0-first-usable' }}
143:            --prerelease \

$ ls -la CHANGELOG*
ls: 无法访问 'CHANGELOG*': 没有那个文件或目录
```

### 3. 改后实证

```text
$ cargo check --workspace && cargo check --workspace --locked
Finished `dev` profile [unoptimized + debuginfo] target(s) in 9.46s
Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.26s
# git diff Cargo.lock 仅包含 19 处 "-version = 0.1.0 / +version = 3.0.0"

$ cargo run --locked -q -p yq-cli -- --version && cargo run --locked -q -p yq-worker -- --version
yunqiagent 3.0.0
yunqiagent-worker 3.0.0

$ bash -n scripts/package-first-usable.sh && python3 -c 'import yaml; d = yaml.safe_load(open(".github/workflows/release-packs.yml")); print("YAML OK; push tags:", d[True]["push"]["tags"])'
YAML OK; push tags: ['v3.*', 'v2.*', 'v*-first-usable']

$ for tag in v3.0.0 v3.0.0-rc.1 v3.1.0 v0.1.0-first-usable; do
    if [[ "$tag" == *-* ]]; then mode="prerelease"; else mode="stable"; fi
    echo "$tag => $mode"
  done
v3.0.0 => stable
v3.0.0-rc.1 => prerelease
v3.1.0 => stable
v0.1.0-first-usable => prerelease
```

---

## 三、P0-④ gateway 安全加固（提交 `597db7c`）

### 1. 改动文件与加固点

- `crates/yq-cli/src/gateway.rs`：
  1. **非回环地址 + 空 token 强制 fail-closed**：
     - 新增 `validate_gateway_bind_auth(addr, auth_token)`：当 `!addr.ip().is_loopback() && auth_token.trim().is_empty()` 时返回 `Err` 拒绝启动；
     - 在 `run_gateway`（连库与绑定端口前）与 `serve_listener`（进入 accept 循环前）双重校验；
     - 在请求层新增 `check_request_auth` 纵深兜底（非回环 + 空 token 直接返回 `403 Forbidden`）。
  2. **同会话并发锁（`SessionLockRegistry` + RAII `SessionLockGuard`）**：
     - `execute_gateway_chat` 解析 `session_id` 后先通过 `state.session_locks.try_acquire(session_id)` 非阻塞加锁，拿不到立即返回 HTTP `409 Conflict`（`{"busy":true,"error":...}`）与 WS `chat_reply`（`"busy":true`），避免并发竞争写 `sessions` 与 `compaction_checkpoints`；
     - 不同 `session_id` 互不阻塞，且 `Drop` 自动释放锁（正常结束/报错/panic 均不泄漏）。
  3. **HTTP 读超时与请求体上限 + 错误脱敏**：
     - `handle_connection` / `handle_http` / `handle_websocket` 握手统一受总截止时间 `state.http_read_timeout`（默认 `15s`）约束，覆盖 `peek`、请求头循环与请求体循环，超时返回 `408 Request Timeout` 并关闭连接；
     - `Content-Length > 1 MiB` 返回 `413 Payload Too Large`（不再静默截断），非法 `Content-Length` 返回 `400 Bad Request`；
     - `/api/v1/memory/:id/restore`、JSON 解析与 WS 格式错误消息统一经过 `yq_redact::redact_secrets` 脱敏。

### 2. 改前基线与红灯实证（旧行为下测试真实失败）

原始基线仅有 2 条 gateway 单测（`2 passed; 0 failed`）。在不修改生产安全逻辑的前提下加入 3 条针对旧缺口的自动化测试，实测全部失败：

```text
$ cargo test --locked -p yq-cli gateway::tests; echo "RED_TEST_EXIT=$?"
running 5 tests
test gateway::tests::bearer_auth_accepts_header_or_query_and_rejects_mismatch ... ok
test gateway::tests::gateway_serves_http_health_auth_and_websocket_ping_pong ... ok
test gateway::tests::same_session_concurrent_chat_rejected_with_409 ... FAILED
test gateway::tests::non_loopback_with_empty_token_fails_closed ... FAILED
test gateway::tests::http_read_timeout_returns_408_for_slow_client ... FAILED

# 失败详情摘录：
# 1) non_loopback_with_empty_token_fails_closed:
#    非回环监听 + 空 token 必须 fail-closed 立即返回 Err，实际: Err(Elapsed(()))
# 2) same_session_concurrent_chat_rejected_with_409:
#    同一 session_id 并发对话必须有一条返回 409 Conflict，实际 r1/r2 均为 HTTP/1.1 500
# 3) http_read_timeout_returns_408_for_slow_client:
#    服务端必须在读超时内终止慢连接，不能无限挂起

test result: FAILED. 2 passed; 3 failed; 0 ignored; 0 measured; 312 filtered out
RED_TEST_EXIT=101
```

### 3. 改后绿灯实证（新行为下全部通过，含 413 守门测试）

```text
$ cargo test --locked -p yq-cli gateway::tests -- --nocapture
running 6 tests
test gateway::tests::bearer_auth_accepts_header_or_query_and_rejects_mismatch ... ok
test gateway::tests::non_loopback_with_empty_token_fails_closed ... ok
test gateway::tests::oversized_http_body_returns_413 ... ok
test gateway::tests::gateway_serves_http_health_auth_and_websocket_ping_pong ... ok
test gateway::tests::http_read_timeout_returns_408_for_slow_client ... ok
test gateway::tests::same_session_concurrent_chat_rejected_with_409 ... ok

test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 312 filtered out; finished in 0.45s
```

---

## 四、最终全工作区门禁复验（`feat/v3.0@597db7c`）

| 门禁命令 | 结果 | 实测输出摘要 |
|---|---|---|
| `cargo --locked fmt --check` | ✅ 通过（退出码 `0`） | 零 diff |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | ✅ 通过（退出码 `0`） | 0 errors、0 warnings（耗时 15.16s） |
| `cargo test --workspace --locked --no-fail-fast` | ✅ 通过（退出码 `0`） | **`1203 passed / 0 failed / 33 ignored`**（合计 1236 项，较基线净增 4 条 gateway 安全单测，零回归） |

### 提交记录（本地 `feat/v3.0`，未 push）

- `8daa769` `style: format 20 workspace Rust files to satisfy cargo fmt gate`
- `d071fb1` `chore(release): bump workspace to 3.0.0, update release pipeline for v3.*, add CHANGELOG.md`
- `597db7c` `fix(gateway): fail-closed non-loopback auth, per-session concurrency lock, HTTP read timeout & 413 guard`
- 下一提交：新增 `V3-BATCH2-REPORT.md`
