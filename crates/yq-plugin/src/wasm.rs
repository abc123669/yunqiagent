//! WASM 轨 —— 通过 wasmtime + WASI 沙箱运行插件（`--features wasm` 启用）
//!
//! 与外部进程轨的区别：
//!   · 插件运行在**内存沙箱**内，能力由 WASI `preopens` 精确授予（默认无文件/网络权限）
//!   · 不产生子进程，卸载即丢弃实例，副作用天然干净
//!
//! 调用约定（插件侧 ABI）：
//!   · 插件导出函数 `handle(len: i32) -> i32`，接收宿主写入的请求长度
//!   · 宿主把 JSON-RPC 请求写进 WASI 的 stdin（`--dir` 之外的临时管道）
//!   · 插件把 JSON 响应写到 stdout
//!
//! 简化说明：为保持实现可移植与可读，本实现采用 **stdin/stdout + 一次性调用**
//! 模型（每次调用创建新实例），而非长驻实例。对插件工具而言语义等价，
//! 且彻底避免跨调用的状态泄漏。
//!
//! 安全：仅授予清单 `permissions.file_paths` 中声明的目录为 WASI preopen，
//! 未声明则插件**完全无法访问文件系统**。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use wasmtime::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use crate::capability::{CapabilitySet, confine_path, confine_preopen_dir};
use crate::manifest::PluginManifest;
use crate::process::{RpcRequest, RpcResponse};

const EPOCH_TICK_MS: u64 = 50;
const MAX_WASM_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_WASM_TABLE_ELEMENTS: usize = 10_000;

struct WasmState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

struct ActiveCallGuard {
    active_calls: Arc<AtomicUsize>,
}

impl Drop for ActiveCallGuard {
    fn drop(&mut self) {
        self.active_calls.fetch_sub(1, Ordering::AcqRel);
    }
}

/// WASM 插件错误。
#[derive(Debug, thiserror::Error)]
pub enum WasmError {
    /// 引擎/模块加载失败
    #[error("WASM 模块加载失败: {0}")]
    Module(String),
    /// 实例化失败
    #[error("WASM 实例化失败: {0}")]
    Instantiate(String),
    /// 调用失败
    #[error("WASM 调用失败: {0}")]
    Call(String),
    /// 超时
    #[error("WASM 调用超时（{0} 秒）")]
    Timeout(u64),
}

/// WASM 插件实例（每次调用新建，避免状态泄漏）。
pub struct WasmPlugin {
    /// 插件名
    name: String,
    /// 编译好的引擎（可复用）
    engine: Engine,
    /// 编译好的模块
    module: Module,
    /// 权限集合（决定 preopen 哪些目录）
    capabilities: CapabilitySet,
    /// 技能允许的目录（用于 WASI preopen）
    allowed_dirs: Vec<PathBuf>,
    /// 当前活跃调用计数（驱动按需 epoch ticker）
    active_calls: Arc<AtomicUsize>,
    /// ticker 任务是否在运行
    ticker_running: Arc<AtomicBool>,
}

impl WasmPlugin {
    /// 从清单加载 WASM 插件。
    pub fn from_manifest(
        manifest: &PluginManifest,
        base_dir: &std::path::Path,
    ) -> Result<Self, WasmError> {
        let wasm_rel = manifest
            .wasm_path
            .as_deref()
            .ok_or_else(|| WasmError::Module("清单缺少 wasm_path".to_string()))?;
        let wasm_file = confine_path(base_dir, Path::new(wasm_rel))
            .map_err(|e| WasmError::Module(format!("wasm_path 非法或越界: {}", e)))?;

        let mut allowed_dirs = Vec::with_capacity(manifest.permissions.file_paths.len());
        for raw_dir in &manifest.permissions.file_paths {
            let confined = confine_preopen_dir(base_dir, raw_dir)
                .map_err(|e| WasmError::Module(format!("file_paths 权限受限: {}", e)))?;
            allowed_dirs.push(confined);
        }

        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)
            .map_err(|e| WasmError::Module(format!("初始化 WASM 引擎失败: {}", e)))?;
        let module = Module::from_file(&engine, &wasm_file)
            .map_err(|e| WasmError::Module(format!("{}: {}", wasm_file.display(), e)))?;

        let capabilities = CapabilitySet::from_decl(&manifest.permissions);

        Ok(Self {
            name: manifest.name.clone(),
            engine,
            module,
            capabilities,
            allowed_dirs,
            active_calls: Arc::new(AtomicUsize::new(0)),
            ticker_running: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 插件名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 权限集合。
    pub fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    fn ensure_epoch_ticker(&self) {
        if !self.ticker_running.swap(true, Ordering::AcqRel) {
            let engine = self.engine.clone();
            let active_calls = Arc::clone(&self.active_calls);
            let ticker_running = Arc::clone(&self.ticker_running);
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_millis(EPOCH_TICK_MS));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if active_calls.load(Ordering::Acquire) == 0 {
                        ticker_running.store(false, Ordering::Release);
                        if active_calls.load(Ordering::Acquire) > 0
                            && !ticker_running.swap(true, Ordering::AcqRel)
                        {
                            continue;
                        }
                        break;
                    }
                    engine.increment_epoch();
                }
            });
        }
    }

    /// 执行一次 JSON-RPC 调用。
    ///
    /// 每次调用创建全新的 `Store` 与实例，**不跨调用保留状态** ——
    /// 这从根本上杜绝了「卸载后副作用残留」的问题。
    pub async fn call(&self, req: RpcRequest, timeout_secs: u64) -> Result<RpcResponse, WasmError> {
        let engine = self.engine.clone();
        let module = self.module.clone();
        let allowed = self.allowed_dirs.clone();
        let payload = serde_json::to_vec(&req)
            .map_err(|e| WasmError::Call(format!("请求序列化失败: {}", e)))?;

        self.active_calls.fetch_add(1, Ordering::AcqRel);
        let guard = ActiveCallGuard {
            active_calls: Arc::clone(&self.active_calls),
        };
        self.ensure_epoch_ticker();

        let deadline_ticks = timeout_secs.saturating_mul(1000 / EPOCH_TICK_MS).max(1);

        let mut fut = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, WasmError> {
            let _guard = guard;
            // 构造 WASI（preview1）上下文：仅预开放通过宿主约束的目录，并传播任何错误。
            // v51 的 preopen 只收一个 `FsPerms`，不再分 DirPerms / FilePerms。
            let stdout = MemoryOutputPipe::new(1 << 20);
            let mut builder = WasiCtxBuilder::new();
            builder.inherit_stderr();
            builder.stdout(stdout.clone());
            for dir in &allowed {
                builder
                    .preopened_dir(dir, dir.to_string_lossy(), FsPerms::ReadWrite)
                    .map_err(|e| {
                        WasmError::Instantiate(format!(
                            "preopen 目录 {} 失败: {}",
                            dir.display(),
                            e
                        ))
                    })?;
            }
            builder.stdin(MemoryInputPipe::new(payload));

            let wasi: WasiP1Ctx = builder.build_p1();
            let limits = StoreLimitsBuilder::new()
                .memory_size(MAX_WASM_MEMORY_BYTES)
                .table_elements(MAX_WASM_TABLE_ELEMENTS)
                .instances(10)
                .tables(10)
                .memories(4)
                .build();
            let mut store = Store::new(&engine, WasmState { wasi, limits });
            store.limiter(|state| &mut state.limits);
            store.set_epoch_deadline(deadline_ticks);

            let mut linker: Linker<WasmState> = Linker::new(&engine);
            p1::add_to_linker_sync(&mut linker, |state: &mut WasmState| &mut state.wasi)
                .map_err(|e| WasmError::Instantiate(format!("WASI 链接失败: {}", e)))?;

            let instance = linker
                .instantiate(&mut store, &module)
                .map_err(|e| WasmError::Instantiate(e.to_string()))?;

            // 调用插件导出的 `_start`（WASI command 模型）
            let start = instance
                .get_typed_func::<(), ()>(&mut store, "_start")
                .map_err(|e| WasmError::Call(format!("未找到导出函数 _start: {}", e)))?;

            start
                .call(&mut store, ())
                .map_err(|e| WasmError::Call(format!("插件执行失败: {}", e)))?;

            // 取回 stdout 内容。旧实现这里恒返回空 Vec（任何一个插件都不可能
            // 解析成功）；MemoryOutputPipe 是 Arc 缓冲，实例跑完后仍可读出。
            Ok(stdout.contents().to_vec())
        });

        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), &mut fut).await {
            Ok(Ok(Ok(bytes))) => serde_json::from_slice::<RpcResponse>(&bytes)
                .map_err(|e| WasmError::Call(format!("响应解析失败: {}", e))),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(e)) => Err(WasmError::Call(format!("任务失败: {}", e))),
            Err(_) => {
                if timeout_secs == 0 {
                    self.engine.increment_epoch();
                }
                // 给阻塞线程一个短窗口让 epoch trap 生效并回收线程，防止泄漏 OS 线程。
                let _ = tokio::time::timeout(std::time::Duration::from_millis(250), fut).await;
                Err(WasmError::Timeout(timeout_secs))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::PermissionDecl;

    /// 真跑一个 WASI command 模块：从 stdin 收请求、把 JSON 响应写到 stdout。
    ///
    /// 这是 `--features wasm` 唯一的运行时护栏（默认关闭，主 workspace 测试
    /// 不覆盖）。它同时守住旧实现的一个硬伤：取回 stdout 的那段代码恒返回
    /// 空 Vec，任何插件都不可能被解析成功。
    #[tokio::test]
    async fn wasi_command_round_trips_json_over_stdio() {
        let json = r#"{"jsonrpc":"2.0","id":7,"result":{"echo":true}}"#;
        let dir = std::env::temp_dir().join(format!("yq-wasm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wat = format!(
            r#"(module
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) {json:?})
  (func (export "_start")
    (i32.store (i32.const 8) (i32.const 16))
    (i32.store (i32.const 12) (i32.const {len}))
    (drop (call $fd_write (i32.const 1) (i32.const 8) (i32.const 1) (i32.const 0)))))
"#,
            len = json.len()
        );
        let wasm_path = dir.join("plugin.wasm");
        std::fs::write(&wasm_path, wat::parse_str(&wat).unwrap()).unwrap();

        let manifest = PluginManifest {
            name: "wasi_echo".to_string(),
            version: "1.0.0".to_string(),
            author: String::new(),
            license: String::new(),
            description: String::new(),
            kind: "wasm".to_string(),
            command: None,
            wasm_path: Some("plugin.wasm".to_string()),
            permissions: PermissionDecl {
                file_paths: vec![],
                network_domains: vec![],
                commands: vec![],
            },
            tools: vec![],
        };
        let plugin = WasmPlugin::from_manifest(&manifest, &dir).unwrap();
        let response = plugin.call(RpcRequest::describe(7), 10).await.unwrap();
        assert_eq!(response.id, 7);
        assert_eq!(response.result, Some(serde_json::json!({"echo": true})));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn allowed_dirs_come_from_manifest_permissions() {
        #[cfg(windows)]
        let allowed_dir = r"C:\tmp\yq-wasm";
        #[cfg(not(windows))]
        let allowed_dir = "/tmp/yq-wasm";

        let manifest = PluginManifest {
            name: "wasm_plug".to_string(),
            version: "1.0.0".to_string(),
            author: String::new(),
            license: String::new(),
            description: String::new(),
            kind: "wasm".to_string(),
            command: None,
            wasm_path: Some("plugin.wasm".to_string()),
            permissions: PermissionDecl {
                file_paths: vec![allowed_dir.to_string()],
                network_domains: vec![],
                commands: vec![],
            },
            tools: vec![],
        };

        // 不实际加载 wasm 文件（避免测试依赖二进制产物），只验证权限传递逻辑
        let caps = CapabilitySet::from_decl(&manifest.permissions);
        let inside = std::path::Path::new(allowed_dir).join("x.txt");
        assert!(
            caps.check(&crate::capability::Capability::FilePath(
                inside.to_string_lossy().into_owned()
            ))
            .is_ok()
        );
        assert!(
            caps.check(&crate::capability::Capability::FilePath(
                "/etc/passwd".to_string()
            ))
            .is_err()
        );
    }

    fn base_manifest(wasm_path: &str, file_paths: Vec<String>) -> PluginManifest {
        PluginManifest {
            name: "wasm_test".to_string(),
            version: "1.0.0".to_string(),
            author: String::new(),
            license: String::new(),
            description: String::new(),
            kind: "wasm".to_string(),
            command: None,
            wasm_path: Some(wasm_path.to_string()),
            permissions: PermissionDecl {
                file_paths,
                network_domains: vec![],
                commands: vec![],
            },
            tools: vec![],
        }
    }

    #[test]
    fn rejects_wasm_path_traversal_and_absolute() {
        let dir = std::env::temp_dir().join(format!("yq-wasm-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.with_file_name(format!("yq-wasm-outside-{}.wasm", std::process::id()));
        let wat = "(module (func (export \"_start\")))";
        std::fs::write(&outside, wat::parse_str(wat).unwrap()).unwrap();

        let rel_escape = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        assert!(WasmPlugin::from_manifest(&base_manifest(&rel_escape, vec![]), &dir).is_err());
        assert!(
            WasmPlugin::from_manifest(&base_manifest(&outside.to_string_lossy(), vec![]), &dir)
                .is_err()
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_file_paths_in_manifest() {
        let dir = std::env::temp_dir().join(format!("yq-wasm-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wat = "(module (func (export \"_start\")))";
        std::fs::write(dir.join("plugin.wasm"), wat::parse_str(wat).unwrap()).unwrap();

        for bad in ["", ".", "/", "../outside"] {
            let res = WasmPlugin::from_manifest(
                &base_manifest("plugin.wasm", vec![bad.to_string()]),
                &dir,
            );
            assert!(res.is_err(), "file_paths=[{bad:?}] should be rejected");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn propagates_preopened_dir_error_when_dir_missing() {
        let dir = std::env::temp_dir().join(format!("yq-wasm-preopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wat = "(module (func (export \"_start\")))";
        std::fs::write(dir.join("plugin.wasm"), wat::parse_str(wat).unwrap()).unwrap();

        let plugin = WasmPlugin::from_manifest(
            &base_manifest("plugin.wasm", vec!["missing_subdir".to_string()]),
            &dir,
        )
        .unwrap();
        let err = plugin.call(RpcRequest::describe(1), 5).await.unwrap_err();
        assert!(matches!(err, WasmError::Instantiate(_)), "got {err:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn infinite_loop_times_out_via_epoch_interruption() {
        let dir = std::env::temp_dir().join(format!("yq-wasm-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wat = "(module (func (export \"_start\") (loop br 0)))";
        std::fs::write(dir.join("loop.wasm"), wat::parse_str(wat).unwrap()).unwrap();

        let plugin = WasmPlugin::from_manifest(&base_manifest("loop.wasm", vec![]), &dir).unwrap();
        let err = plugin.call(RpcRequest::describe(1), 1).await.unwrap_err();
        assert!(matches!(err, WasmError::Timeout(1)), "got {err:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn excessive_memory_growth_is_rejected_by_store_limits() {
        let dir = std::env::temp_dir().join(format!("yq-wasm-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 2048 pages = 128 MiB > 64 MiB StoreLimits cap
        let wat = r#"(module
  (memory (export "memory") 1)
  (func (export "_start")
    (if (i32.eq (memory.grow (i32.const 2048)) (i32.const -1))
      (then (unreachable)))))"#;
        std::fs::write(dir.join("mem.wasm"), wat::parse_str(wat).unwrap()).unwrap();

        let plugin = WasmPlugin::from_manifest(&base_manifest("mem.wasm", vec![]), &dir).unwrap();
        let err = plugin.call(RpcRequest::describe(1), 5).await.unwrap_err();
        assert!(matches!(err, WasmError::Call(_)), "got {err:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
