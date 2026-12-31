//! M5 black-box regression tests for `yq-plugin`.

use std::path::PathBuf;
use std::time::Duration;

use yq_plugin::manifest::PermissionDecl;
use yq_plugin::process::{ProcessError, ProcessPlugin, RpcRequest};
use yq_plugin::{Capability, CapabilitySet, PluginRegistry, PluginState};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn capability_check_path_rejects_empty_dot_root_and_traversals() {
    // Even if a manifest declares "", ".", or root "/", CapabilitySet must not allow arbitrary paths.
    let bad_caps = CapabilitySet::from_decl(&PermissionDecl {
        file_paths: vec!["".into(), ".".into(), "/".into()],
        network_domains: vec![],
        commands: vec![],
    });
    assert!(bad_caps.is_empty());

    let allowed_root = std::env::temp_dir().join("yq-plugin-cap-allowed");
    let allowed_str = allowed_root.to_string_lossy().into_owned();
    let caps = CapabilitySet::from_decl(&PermissionDecl {
        file_paths: vec![allowed_str],
        network_domains: vec![],
        commands: vec![],
    });

    for rejected in ["", ".", "relative/file.txt", "../escape.txt"] {
        assert!(
            caps.check(&Capability::FilePath(rejected.into())).is_err(),
            "expected {rejected:?} to be rejected"
        );
    }

    let escaped = format!("{}/../../etc/passwd", allowed_root.to_string_lossy());
    assert!(caps.check(&Capability::FilePath(escaped)).is_err());

    let inside = allowed_root.join("sub").join("ok.txt");
    assert!(
        caps.check(&Capability::FilePath(inside.to_string_lossy().into_owned()))
            .is_ok()
    );
}

#[test]
fn plugin_registry_scan_reloads_modified_manifests_and_prunes_removed() {
    let root = TempDirGuard::new("yq-plugin-reg-scan");
    let plugin_dir = root.path().join("alpha_tool");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let manifest_path = plugin_dir.join("plugin.toml");

    let write_manifest = |version: &str, tool: &str| {
        std::fs::write(
            &manifest_path,
            format!(
                "name = \"alpha_tool\"\nversion = \"{version}\"\nkind = \"process\"\ncommand = [\"echo\"]\n\n[[tools]]\nname = \"{tool}\"\ndescription = \"d\"\n"
            ),
        )
        .unwrap();
    };

    write_manifest("0.1.0", "first_tool");
    let mut reg = PluginRegistry::new(root.path());
    assert_eq!(reg.scan(), 1);
    assert!(reg.mark_loaded("alpha_tool"));
    assert_eq!(reg.get("alpha_tool").unwrap().state, PluginState::Loaded);

    // Unchanged scan finds 0 changes and preserves Loaded state
    assert_eq!(reg.scan(), 0);
    assert_eq!(reg.get("alpha_tool").unwrap().state, PluginState::Loaded);

    // Modified manifest reloads and resets state back to Discovered
    write_manifest("0.2.0", "second_tool");
    assert_eq!(reg.scan(), 1);
    let updated = reg.get("alpha_tool").unwrap();
    assert_eq!(updated.manifest.version, "0.2.0");
    assert_eq!(updated.state, PluginState::Discovered);
    assert_eq!(updated.tool_names(), vec!["second_tool"]);

    // Removed plugin directory is pruned from registry
    std::fs::remove_dir_all(&plugin_dir).unwrap();
    assert_eq!(reg.scan(), 0);
    assert!(reg.get("alpha_tool").is_none());
    assert!(reg.is_empty());
}

#[tokio::test]
async fn process_plugin_enforces_rpc_id_matching_and_timeout() {
    #[cfg(not(windows))]
    let mismatch_cmd = [
        "sh",
        "-c",
        r#"read -r _line; echo '{"jsonrpc":"2.0","id":999,"result":"wrong"}'"#,
    ]
    .map(str::to_owned);
    #[cfg(windows)]
    let mismatch_cmd = [
        "powershell.exe",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$null = [Console]::ReadLine(); \
         [Console]::WriteLine((@{jsonrpc='2.0';id=999;result='wrong'} | ConvertTo-Json -Compress))",
    ]
    .map(str::to_owned);

    let mut plugin = ProcessPlugin::spawn("bad_id", &mismatch_cmd).await.unwrap();
    let err = plugin.call(RpcRequest::describe(1)).await.unwrap_err();
    assert!(
        matches!(
            err,
            ProcessError::IdMismatch {
                expected: 1,
                got: 999
            }
        ),
        "unexpected error: {err:?}"
    );
    let _ = plugin.shutdown().await;

    #[cfg(not(windows))]
    let hang_cmd = ["sh", "-c", "sleep 5"].map(str::to_owned);
    #[cfg(windows)]
    let hang_cmd = ["cmd", "/C", "ping -n 6 127.0.0.1 >nul"].map(str::to_owned);

    let mut hanging = ProcessPlugin::spawn("hang", &hang_cmd).await.unwrap();
    let err = hanging
        .call_with_timeout(RpcRequest::describe(1), Duration::from_millis(120))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProcessError::Timeout(_)),
        "expected Timeout, got {err:?}"
    );
    let _ = hanging.shutdown().await;
}

#[cfg(feature = "wasm")]
mod wasm_regressions {
    use super::*;
    use yq_plugin::PluginManifest;
    use yq_plugin::wasm::{WasmError, WasmPlugin};

    fn wasm_manifest(wasm_path: &str, file_paths: Vec<String>) -> PluginManifest {
        PluginManifest {
            name: "wasm_reg".to_string(),
            version: "0.1.0".to_string(),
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
    fn wasm_manifest_confines_wasm_path_and_file_paths() {
        let dir = TempDirGuard::new("yq-wasm-reg-confine");
        let outside = dir
            .path()
            .with_file_name(format!("yq-wasm-reg-outside-{}.wasm", std::process::id()));
        let wasm_bytes = wat::parse_str("(module (func (export \"_start\")))").unwrap();
        std::fs::write(&outside, &wasm_bytes).unwrap();
        std::fs::write(dir.path().join("ok.wasm"), &wasm_bytes).unwrap();

        let rel_escape = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        assert!(
            WasmPlugin::from_manifest(&wasm_manifest(&rel_escape, vec![]), dir.path()).is_err()
        );
        assert!(
            WasmPlugin::from_manifest(
                &wasm_manifest(&outside.to_string_lossy(), vec![]),
                dir.path()
            )
            .is_err()
        );

        for bad_dir in ["", ".", "/", "../outside"] {
            assert!(
                WasmPlugin::from_manifest(
                    &wasm_manifest("ok.wasm", vec![bad_dir.to_string()]),
                    dir.path()
                )
                .is_err(),
                "expected bad file_paths [{bad_dir:?}] to fail"
            );
        }

        let _ = std::fs::remove_file(&outside);
    }

    #[tokio::test]
    async fn wasm_propagates_preopen_error_and_enforces_epoch_timeout_and_memory_limit() {
        let dir = TempDirGuard::new("yq-wasm-reg-runtime");

        // 1. Missing preopen dir must fail instantiation rather than silently skipping
        std::fs::write(
            dir.path().join("noop.wasm"),
            wat::parse_str("(module (func (export \"_start\")))").unwrap(),
        )
        .unwrap();
        let preopen_plugin = WasmPlugin::from_manifest(
            &wasm_manifest("noop.wasm", vec!["missing_dir".to_string()]),
            dir.path(),
        )
        .unwrap();
        let err = preopen_plugin
            .call(RpcRequest::describe(1), 5)
            .await
            .unwrap_err();
        assert!(matches!(err, WasmError::Instantiate(_)), "got {err:?}");

        // 2. Infinite loop traps cleanly via epoch interruption
        std::fs::write(
            dir.path().join("loop.wasm"),
            wat::parse_str("(module (func (export \"_start\") (loop br 0)))").unwrap(),
        )
        .unwrap();
        let loop_plugin =
            WasmPlugin::from_manifest(&wasm_manifest("loop.wasm", vec![]), dir.path()).unwrap();
        let err = loop_plugin
            .call(RpcRequest::describe(1), 1)
            .await
            .unwrap_err();
        assert!(matches!(err, WasmError::Timeout(1)), "got {err:?}");

        // 3. Memory growth beyond StoreLimits (64 MiB) is rejected
        let mem_wat = r#"(module
          (memory (export "memory") 1)
          (func (export "_start")
            (if (i32.eq (memory.grow (i32.const 2048)) (i32.const -1))
              (then (unreachable)))))"#;
        std::fs::write(
            dir.path().join("mem.wasm"),
            wat::parse_str(mem_wat).unwrap(),
        )
        .unwrap();
        let mem_plugin =
            WasmPlugin::from_manifest(&wasm_manifest("mem.wasm", vec![]), dir.path()).unwrap();
        let err = mem_plugin
            .call(RpcRequest::describe(1), 5)
            .await
            .unwrap_err();
        assert!(matches!(err, WasmError::Call(_)), "got {err:?}");
    }
}
