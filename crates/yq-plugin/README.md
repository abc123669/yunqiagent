# `yq-plugin`（3.0.0 实验性独立库组件）

> **3.0.0 发布策略（GAP-09）**：在 YunqiAgent **3.0.0** 中，`yq-plugin` 是**实验性独立库组件**，**尚未接入 `yunqiagent` 主运行时**（`yq-cli` 与 `yq-core` 均未依赖本 crate，运行 `yunqiagent` 时不会扫描或加载 `plugins/` 目录）。运行时热插拔接入计划于 **3.1** 与 `yq-mcp` 路线图一并交付。

## 为什么 3.0.0 不强行接入运行时

1. **安全边界未闭环**：外部进程轨子进程拥有宿主同级 OS 权限，接入主运行时前需要与 `[hub].interactive_workspace`、`[remote_auth]`、全平台进程树回收（含 Windows Job Object）及动态区工具注册/KV-cache 固定区零污染守门统一审计。
2. **WASM 工具链分裂**：仓库根目录 `rust-toolchain.toml` 锁定 **`rustc 1.90.0`**（避免新版 LLVM 在 aarch64 树莓派上段错误），而可选 `--features wasm` 依赖 `wasmtime 51`（要求 **`rustc >= 1.97`**）。保持默认 `default = []` 且独立隔离，可确保 3.0.0 全架构主构建在 `1.90.0` 下稳定可复现。

## 当前已提供的库能力

- `manifest`：`plugin.toml` 清单解析与基础字段校验；
- `capability`：纯函数式路径/域名/命令能力白名单校验；
- `registry`：保序（`BTreeMap`）插件发现、状态机与工具清单汇总；
- `process`：外部进程轨（stdio JSON-RPC 2.0 行协议，默认启用）；
- `wasm`：WASM/WASI 沙箱轨（可选 `--features wasm`，默认关闭）。

## 构建与测试

```bash
# 1. 默认外部进程轨（遵循根目录 rust-toolchain.toml 的 1.90.0）
cargo test --locked -p yq-plugin

# 2. 可选 WASM 轨（需 rustc >= 1.97，与 .github/workflows/ci.yml 独立步骤一致）
RUSTUP_TOOLCHAIN=1.97.0 cargo test --locked -p yq-plugin --features wasm
```

## 3.1 运行时接入路线

1. 将插件暴露工具严格注入 Prompt **动态区**，配 KV-cache 固定区 SHA256 零污染回归测试；
2. 提供 CLI 管理入口（`plugin list` / `plugin reload` / `plugin inspect`）与显式启用开关（默认关闭）；
3. 结合 `remote_auth` 与工作区边界收敛外部进程轨风险，并在工具链升级窗口评估统一 `wasm` 特性 MSRV。
