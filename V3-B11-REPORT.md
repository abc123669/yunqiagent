# YunqiAgent 3.0 发布马拉松 · B11（GAP-12 `yq-mcp` 决策）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `7a65dce`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务（`config --init` / `config` 诚实性校验均在独立临时 `HOME` 中完成并清理）
  - ✅ 零凭据入提交与报告
  - ✅ 零新增外部 crate 依赖（工作区保持 19 crates，`Cargo.lock` 零改动）

---

## 一、GAP-12 决策结论与评估依据

### 1. 决策结论

**不纳入 YunqiAgent 3.0.0 / 3.0.x，正式将 `yq-mcp`（MCP Client，仅客户端）归入 3.1 路线图**，与 `yq-plugin`（GAP-09）运行时热插拔统一在 **3.1 扩展运行时**中一并设计与交付。

### 2. 方案评估矩阵（完整记录见 [docs/mcp-roadmap.md](docs/mcp-roadmap.md)）

| 评估维度 | 方案 A：3.0.x 新建 `crates/yq-mcp` 并接入 | 方案 B（采纳）：不纳入 3.0.x，正式归入 3.1 路线图 |
| --- | --- | --- |
| **与 GAP-09（`yq-plugin`）协同** | B7 已将 `yq-plugin` 锁定为 3.0.0 实验性独立库并延后至 3.1；单独建 `yq-mcp` 若不接线会新增第二个孤立库，强行接线则与 3.1 插件运行时割裂 | 与 `yq-plugin` 在 3.1 共享统一动态工具路由、权限策略与生命周期宿主 |
| **KV-cache 固定区约束（SPEC §4）** | 当前 `ToolRegistry` 依赖 `&'static str` 编译期工具定义；OpenAI/Anthropic/DeepSeek 原生 `ChatRequest.tools` 处于 Provider 前缀缓存区，动态增删 MCP 工具直塞 `tools` 会击穿 >95% 前缀缓存命中率 | 3.0.0 / 3.0.x 维持 100% 确定性固定前缀；3.1 统一实现动态区工具注入 / 固定元工具路由 + 连续 10 轮 `SHA256` 零漂移回归守门 |
| **安全与权限边界** | 外部 stdio MCP server 进程拥有宿主同级 OS 权限，绕过 `WorkspaceBoundary` 与 `shell_guard`；动态工具列表无法直接映射 `[remote_auth]` 静态只读/写确认清单 | 不在 3.0.0 封版窗口引入未审计的外部进程/网络工具面；3.1 补齐 MCP 信任白名单与工具级读写确认策略 |
| **跨平台进程树回收（DIST-03）** | Windows 侧 Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`，在主程序拉起 stdio MCP server 会扩大 Windows 孤儿进程风险 | 不扩大 3.0.0 实验性 Windows 边界，待 3.1 补齐统一进程树封装后再开放外部 stdio 宿主 |
| **协议演进与封版稳定性** | MCP HTTP 传输正由旧版 HTTP+SSE（`2024-11-05`）演进至 **Streamable HTTP**（`2025-03-26+`），封版期匆忙落地最小子集易导致 3.0.x 破坏性变更并改动 `Cargo.lock` | 3.0.0 保持 19 crate 与 `Cargo.lock` 零抖动，3.1 面向稳定的 `stdio` + `Streamable HTTP` 一次到位 |

> 注：`crates/yq-worker/src/runner.rs` 中出现的 `"mcp_tool_call"` 仅用于解析外部受管执行器（如 Claude Code / Codex）自身输出的事件流，不代表 `yunqiagent` 内置 MCP 客户端。

---

## 二、改动清单

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `docs/mcp-roadmap.md` | **新增** | GAP-12 正式架构决策记录（ADR）与 3.1 路线图：记录方案 A/B 对比、3.0.0 / 3.0.x 诚实边界及 3.1 五项技术准入条件（`stdio` + `Streamable HTTP`、`mcp_servers.toml` 路径与脱敏、动态区注入 + KV-cache `SHA256` 零污染、`[remote_auth]` / `WorkspaceBoundary` / `DIST-03` 安全闭环、离线端到端 mock 测试） |
| `SPEC.md` | 修改 | 在 `## 十二、MCP 集成（仅客户端）` 顶部新增「3.0.0 / 3.0.x 实现状态（GAP-12 决策声明）」（与 §11 GAP-09 体例对齐），并在 `## 十六、Cargo Workspace` 与 `## 十八、开发阶段` 同步标注 `yq-mcp` 归属 3.1 路线图、3.0.0 不加载 `mcp_servers.toml` |
| `README.md` | 修改 | 细化诚实边界与进度勾选表中的 GAP-12 说明，明确 3.0.0 / 3.0.x 不含 `crates/yq-mcp` 且不加载 `mcp_servers.toml`，并链接至 `docs/mcp-roadmap.md` |
| `Cargo.toml` | 修改 | 更新顶部预留成员注释，明确标注 `yq-plugin`（3.0.0 实验性独立库）与 `yq-mcp`（GAP-12 决策：不纳入 3.0.x，归入 3.1 路线图）；工作区 19 个成员与 `Cargo.lock` 保持不变 |
| `CHANGELOG.md` | 修改 | 在 `Known Boundaries` 中补齐 `GAP-12` 索引，明确 `yq-mcp` 不纳入 3.0.0 / 3.0.x、不加载 `mcp_servers.toml`，指引至 `docs/mcp-roadmap.md` |
| `packaging/RELEASE-NOTES.md` | 修改 | 在诚实边界与扩展说明中补齐 `yq-mcp`（GAP-12）不纳入 3.0.0 / 3.0.x、归入 3.1 路线图声明 |
| `packaging/PACK-README.md` | 修改 | 在 `3.0.0 诚实边界` 段落新增 `GAP-12` 条目，明确发布包不含 MCP 客户端且不读取 `mcp_servers.toml` |
| `docs/first-usable.md` | 修改 | 在 `## 不在范围内` 新增 `MCP 客户端（yq-mcp，GAP-12）` 条目，与 `GAP-09`/`GAP-10` 并列 |
| `docs/rd-status.md` | 修改 | 在「已知风险与未验收边界」中更新 GAP-12 正式决策口径与 `docs/mcp-roadmap.md` 引用 |
| `docs/upgrade-ledger.md` | 修改 | 在「3.0.0 保持未关闭的诚实边界」登记 GAP-12 正式决策与 3.1 准入条件 |
| `crates/yq-cli/tests/v3_mcp_gap12_guard.rs` | **新增** | 4 项自动化守门测试：校验工作区无半成品 `crates/yq-mcp` 与 `Cargo.toml`/`SPEC.md` 声明、全套文档一致性、`docs/mcp-roadmap.md` 准入条件覆盖，以及隔离 `HOME` 下真实 `yunqiagent config --init` / `config` 不输出虚假 `[mcp]` / `mcp_servers.toml` |

---

## 三、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@7a65dce`）

- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：通过（退出码 `0`）
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：通过（退出码 `0`，0 errors / 0 warnings）
- `cargo test --workspace --locked --no-fail-fast`：通过（退出码 `0`，**58 targets，1276 passed / 0 failed / 41 ignored，total 1317**）
- 现状文档核查：`SPEC.md` §12 / §16 / §18、`Cargo.toml#L11`、`packaging/RELEASE-NOTES.md`、`packaging/PACK-README.md` 与 `docs/first-usable.md` 尚未统一标注 GAP-12 决策，且缺少 `docs/mcp-roadmap.md` 与自动化守门测试。

### 2. 新测试在旧实现下的真实红灯（3/4 失败）

在不改任何文档与清单前，先运行 `v3_mcp_gap12_guard`，3 项文档/清单守门测试全部真实失败（红灯），1 项运行时配置诚实性测试通过：

```text
$ cargo test --locked -p yq-cli --test v3_mcp_gap12_guard --no-fail-fast -- --nocapture
running 4 tests

thread 'mcp_roadmap_adr_documents_decision_and_v3_1_prerequisites' panicked at crates/yq-cli/tests/v3_mcp_gap12_guard.rs:155:5:
GAP-12 正式决策与 3.1 路线图文档必须存在: /home/yunqi/yunqiagent-main/docs/mcp-roadmap.md

thread 'spec_and_cargo_toml_explicitly_defer_yq_mcp_to_v3_1_roadmap' panicked at crates/yq-cli/tests/v3_mcp_gap12_guard.rs:72:5:
Cargo.toml 中 yq-mcp 注释必须明确标注 GAP-12 与 3.1 路线图，实际行：
#    yq-mcp       MCP client（仅客户端）

thread 'readme_release_and_status_docs_align_on_gap12_mcp_v3_1_roadmap' panicked at crates/yq-cli/tests/v3_mcp_gap12_guard.rs:125:9:
README.md 缺少 GAP-12 MCP 3.1 路线图口径关键项 `mcp_servers.toml`

test mcp_roadmap_adr_documents_decision_and_v3_1_prerequisites ... FAILED
test spec_and_cargo_toml_explicitly_defer_yq_mcp_to_v3_1_roadmap ... FAILED
test readme_release_and_status_docs_align_on_gap12_mcp_v3_1_roadmap ... FAILED
test runtime_config_template_does_not_claim_unwired_mcp_support ... ok

test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

### 3. 改后专项绿灯（4/4 通过）

```text
$ cargo test --locked -p yq-cli --test v3_mcp_gap12_guard --no-fail-fast -- --nocapture
running 4 tests
test mcp_roadmap_adr_documents_decision_and_v3_1_prerequisites ... ok
test spec_and_cargo_toml_explicitly_defer_yq_mcp_to_v3_1_roadmap ... ok
test readme_release_and_status_docs_align_on_gap12_mcp_v3_1_roadmap ... ok
test runtime_config_template_does_not_claim_unwired_mcp_support ... ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

---

## 四、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**59 targets，1280 passed / 0 failed / 41 ignored（total 1321）**，相对改前基线净增 **+4 passed**、0 退化 |

---

## 五、遗留阻塞与 3.1 后续事项

1. **GAP-12 本身已按验收标准正式收口**（选择「不纳入 3.0.0 / 3.0.x，明确标为 3.1 路线图」并完成全仓库文档统一与自动化守门，无遗留 3.0.0 阻塞）。
2. **3.1 实施前置依赖**（已记录于 `docs/mcp-roadmap.md`）：
   - 需与 `yq-plugin`（GAP-09）统一设计 3.1 动态工具注入与固定元工具路由，守住 SPEC §4 固定前缀 `SHA256` 零漂移；
   - 需补齐 `DIST-03` 全平台进程树回收封装（含 Windows Job Object 覆盖主程序子进程）及 MCP 工具与 `[remote_auth]` 分级确认策略联动；
   - 实现 `stdio` + `Streamable HTTP` 双传输层及本地离线 mock 端到端测试。
3. **41 条 `#[ignore]` 用例**：与基线一致（40 条隔离 PostgreSQL+pgvector 真库用例 + 1 条本机 `opencode serve` 实机用例），本次不触碰生产库与线上服务，维持原有 ignored 状态。
