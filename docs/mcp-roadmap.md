# GAP-12 架构决策与 3.1 路线图：`yq-mcp`（MCP 客户端）

- **决策条目**：`GAP-12`（对应 `SPEC.md` §12、`V3-GAP-REPORT.md` GAP-12）
- **决策日期**：2026-12-15
- **决策结论**：**不纳入 YunqiAgent 3.0.0 / 3.0.x，正式归入 3.1 路线图**，与 `yq-plugin`（GAP-09）运行时热插拔在 **3.1 统一扩展运行时**中一并设计与交付。
- **当前版本（3.0.0）状态**：工作区保持 19 个 crate，不包含 `crates/yq-mcp`；主程序不读取、不加载 `mcp_servers.toml`；默认配置模板不包含 `[mcp]` 配置段。

---

## 一、方案对比与评估依据

在 3.0.0 发布马拉松（B11）期间，团队对照 `SPEC.md` §4（KV-cache 固定前缀硬约束）、§11（插件系统）、§12（MCP 客户端）与既有安全/运维台账，对以下两条路径做了评估：

| 评估维度 | 方案 A：3.0.x 新建 `crates/yq-mcp` 并接入 | 方案 B（采纳）：明确不纳入 3.0.x，归入 3.1 路线图 |
| --- | --- | --- |
| **与 GAP-09（`yq-plugin`）协同** | `yq-plugin` 已在 B7 锁定延后至 3.1；若仅建 `yq-mcp` 不接线会新增第二个孤立库，强行接线则与 3.1 插件动态工具架构割裂 | `yq-plugin` 运行时热插拔与 `yq-mcp` 客户端在 3.1 共享同一套动态工具注入、权限校验与生命周期框架 |
| **KV-cache 固定区约束（SPEC §4）** | 当前 `ToolRegistry` 依赖 `&'static str` 固定工具定义，且 OpenAI/Anthropic/DeepSeek 原生 `ChatRequest.tools` 位于 Provider 前缀缓存内；动态 MCP 工具直塞 `tools` 会击穿 >95% 前缀缓存命中率 | 3.0.0/3.0.x 保持 100% 确定性固定前缀；3.1 统一设计「固定元工具 / 动态区目录注入 + 连续 10 轮 `SHA256` 零漂移守门」 |
| **安全与隔离边界** | 外部 stdio MCP server 具备宿主同级 OS 权限，绕过 `WorkspaceBoundary` 与 `shell_guard`；动态发现工具无法直接映射 `[remote_auth]` 静态只读/写确认清单 | 避免在 3.0.0 封版窗口引入未完整审计的外部进程/网络工具执行面；3.1 同步补齐 MCP 信任白名单与工具级读写策略 |
| **跨平台进程树回收（DIST-03）** | Windows 侧 Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`，在主程序拉起 stdio MCP 子进程会扩大 Windows 孤儿进程风险 | 不扩大 3.0.0 实验性 Windows 边界，待 3.1 统一补齐进程树回收封装后再开放外部 stdio 工具宿主 |
| **MCP 协议演进与锁文件稳定性** | MCP HTTP 传输规范正从旧版 HTTP+SSE（`2024-11-05`）转向 **Streamable HTTP**（`2025-03-26+`），封版期仓促落地最小子集易导致 3.0.x 破坏性变更，并引发 `Cargo.lock` 依赖变动 | 3.0.0 保持 19 crate 与零新增依赖，3.1 直接面向稳定的 `stdio` + `Streamable HTTP` 规范一次到位 |

> 注：`crates/yq-worker/src/runner.rs` 中出现的 `"mcp_tool_call"` 仅用于解析外部受管执行器（如 Claude Code / Codex）自身事件流中的工具调用事件名，不代表 `yunqiagent` 自身实现了 MCP 客户端。

---

## 二、3.0.0 / 3.0.x 诚实边界声明

1. **无 `crates/yq-mcp`**：工作区根 `Cargo.toml` 成员保持 19 个 crate，不包含 `crates/yq-mcp`。
2. **不加载 `mcp_servers.toml`**：`yunqiagent` 在 3.0.0 / 3.0.x 启动及运行期间不会读取 `~/.yunqiagent/mcp_servers.toml`，也不会自动连接外部 MCP server。
3. **CLI 配置诚实性**：`yunqiagent config --init` 与 `yunqiagent config` 不输出虚假的 `[mcp]` 配置段或误导性加载提示（由 `crates/yq-cli/tests/v3_mcp_gap12_guard.rs` 自动化守门）。
4. **文档全量对齐**：`SPEC.md`（§12 / §16 / §18）、`README.md`、`Cargo.toml`、`CHANGELOG.md`、`packaging/RELEASE-NOTES.md`、`packaging/PACK-README.md`、`docs/first-usable.md`、`docs/rd-status.md` 与 `docs/upgrade-ledger.md` 均统一标注 GAP-12 决策。

---

## 三、3.1 `yq-mcp` 路线图与技术准入条件

3.1 交付 `crates/yq-mcp`（仅客户端，不实现 server 端）并与 `yq-plugin` 统一接入运行时时，须同时满足以下五项硬性准入条件：

1. **双传输层协议完整实现**：
   - **`stdio` 传输**：JSON-RPC 2.0 行协议客户端，复用全平台进程组 / Windows Job Object 进程树回收，具备启动超时、单次调用超时与异常退出自动清理；
   - **`Streamable HTTP` 传输**：遵循最新 MCP Streamable HTTP 规范（支持会话标识、流式响应、超时与 SSRF/地址白名单校验）。
2. **统一配置与凭据脱敏**：
   - 配置文件位于 `<config_dir>/mcp_servers.toml`，路径解析严格复用 `yq-distributed::paths`（统一 `HOME` → `USERPROFILE` 回退顺序）；
   - 默认无启用 server（opt-in），禁止将明文密钥写入配置或日志，认证头/token 走环境变量引用并全程经过 `yq-redact` 脱敏。
3. **动态区注入与 KV-cache 固定区零污染（SPEC §4）**：
   - MCP server 动态发现的工具清单严禁写入 `StaticPrefix` 或动态改写固定原生工具数组；
   - 通过 3.1 统一动态扩展路由（固定元工具或动态区目录注入）暴露给模型，并配端到端回归测试断言：连接/断开/增删 MCP 工具前后，连续 10 轮 `StaticPrefix::sha256()` 保持 **100% 字节恒定**。
4. **安全、授权与审计闭环**：
   - 与 `[remote_auth]` 深度集成：默认将未显式声明只读且未经操作员白名单放行的 MCP 工具归类为需确认写操作（群聊永不提权）；
   - 与 `WorkspaceBoundary`（明确告知外部进程独立于本地路径围栏）、`op_audit` 与 `correlation_id`（GAP-07）打通全链路可观测审计。
5. **端到端离线自动化测试**：
   - 使用本地 mock stdio MCP server 与回环 mock HTTP MCP server 跑通 `initialize` → `tools/list` → `tools/call` → 断连/超时降级 → 动态区注入零污染全流程单测，不依赖外网服务。
