// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-plugin —— yunqiagent 插件宿主（3.0.0 **实验性独立库组件**）
//!
//! > **3.0.0 发布策略（GAP-09）**：本 crate 在 3.0.0 中作为实验性独立库保留，
//! > **尚未接入 `yunqiagent` 主运行时**（`yq-cli` / `yq-core` 未依赖本 crate，
//! > `plugins/` 目录不会被自动加载）。完整的插件运行时热插拔与动态区工具注入
//! > 计划在 **3.1** 统一落地。
//! >
//! > **工具链分裂说明**：工作区根 `rust-toolchain.toml` 锁定 `rustc 1.90.0`
//! > （规避新版 LLVM 在 arm64 树莓派上的已知段错误）；默认特性（外部进程轨）
//! > 完全兼容 `1.90.0`。可选 `--features wasm` 依赖 `wasmtime 51`，要求
//! > `rustc >= 1.97`，默认关闭并仅在 CI 独立步骤用 `1.97.0` 验证。
//!
//! 双轨设计（SPEC 第十一节）：
//!
//! | 轨道 | 运行方式 | 安全等级 | 默认 |
//! |---|---|---|---|
//! | **WASM 轨** | wasmtime + WASI 沙箱 | 高（能力校验 + 沙箱） | 关闭（`--features wasm`，需 `rustc >= 1.97`） |
//! | **外部进程轨** | stdio / JSON-RPC | 低（进程级权限，文档明确警告） | **开启**（实验性库 API） |
//!
//! 模块：
//!   · `manifest`    plugin.toml 清单解析
//!   · `capability`  能力声明与越权校验
//!   · `registry`    插件注册表（加载 / 卸载 / 热插拔状态机）
//!   · `process`     外部进程轨（stdio JSON-RPC）
//!   · `wasm`        WASM 轨（feature = "wasm"）
//!
//! **热插拔（库层能力，待 3.1 接入主运行时）**：插件目录 `plugins/`，支持运行时加载/卸载，
//! 卸载时完整撤销副作用，插件变化时重新解析依赖，不重启 agent。

pub mod capability;
pub mod manifest;
pub mod process;
pub mod registry;

#[cfg(feature = "wasm")]
pub mod wasm;

/// 3.0.0 运行时接入状态标识：实验性独立库组件（未接入 `yunqiagent` 主运行时）。
pub const RUNTIME_STATUS: &str = "experimental-standalone";

/// 当前版本是否已接入 `yunqiagent` 主运行时（3.0.0 为 `false`，规划在 3.1 接入）。
pub const IS_RUNTIME_WIRED: bool = false;

/// 返回当前版本的运行时接入状态标识。
pub const fn runtime_status() -> &'static str {
    RUNTIME_STATUS
}

/// 返回当前版本是否已接入 `yunqiagent` 主运行时。
pub const fn is_runtime_wired() -> bool {
    IS_RUNTIME_WIRED
}

pub use capability::{Capability, CapabilityError, CapabilitySet};
pub use manifest::{PluginManifest, ToolSpec};
pub use process::{ProcessPlugin, RpcRequest, RpcResponse};
pub use registry::{PluginRegistry, PluginState};

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn v3_experimental_standalone_status_is_explicit() {
        assert_eq!(runtime_status(), "experimental-standalone");
        assert!(!is_runtime_wired());
    }
}
