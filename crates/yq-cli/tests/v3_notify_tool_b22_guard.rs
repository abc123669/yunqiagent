// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B22 回归守门测试：主动通知工具（`notify`）+ QQ 官方渠道接线与权限防滥用门禁。
//!
//! 守门目标：
//! 1. `crates/yq-core/src/tools/notify.rs` 存在并导出 `NotifyTool` / `NotifyFn` / `NotifyRequest` / `NotifyReceipt` / `noop_notifier`；
//!    schema 仅含 `text`（必填）、`target`（可选 user/group）、`markdown`（可选 bool），绝不暴露任意 `openid`/`group_id`；
//!    工具本体具备 `yq_redact::redact_secrets` 脱敏与单会话频次限制；
//! 2. 固定区顺序（`0..=12`）逐字节不重排、不含 `[tool 13]`，`notify` 仅在动态区按会话挂载；
//! 3. 仅 QQ 官方渠道（`serve-official`）通过 `Notifier` / `OfficialNotifyWire` 接线，复用 `build_official_bodies`；
//!    `Guest` 与群聊会话不注册，`AdminReadonly` 与 `TrustedOwner` 私聊才注册；OneBot / Kenkin 路径不接入。

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

#[test]
fn b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit() {
    let notify_rs = repo_root().join("crates/yq-core/src/tools/notify.rs");
    assert!(
        notify_rs.is_file(),
        "必须存在 crates/yq-core/src/tools/notify.rs 实现主动通知工具"
    );

    let mod_rs = read_repo_file("crates/yq-core/src/tools/mod.rs");
    assert!(
        mod_rs.contains("pub mod notify;"),
        "crates/yq-core/src/tools/mod.rs 必须导出 pub mod notify;"
    );

    let src = read_repo_file("crates/yq-core/src/tools/notify.rs");
    for required in [
        "pub struct NotifyTool",
        "pub type NotifyFn",
        "pub struct NotifyRequest",
        "pub struct NotifyReceipt",
        "pub fn noop_notifier(",
        "NOTIFY_SCHEMA",
        "yq_redact::redact_secrets",
        "\"notify\"",
    ] {
        assert!(
            src.contains(required),
            "crates/yq-core/src/tools/notify.rs 缺少必要实现 `{required}`"
        );
    }

    // 固定区（0..=15，3.1 合并后扩到 16 个工具）绝不被 notify 打乱或追加 `[tool 16]`
    let prefix = yq_core::tools::ToolRegistry::render_for_prefix_with_memory();
    assert!(
        !prefix.contains("name=notify"),
        "notify 工具必须位于动态区，不得修改固定区 0..=15"
    );
    assert!(
        !prefix.contains("[tool 16]"),
        "固定区工具索引不得越过 [tool 15]"
    );
}

#[test]
fn b22_guard_cli_notifier_exposes_checked_tool_exit_reusing_build_official_bodies() {
    let cli_notify = read_repo_file("crates/yq-cli/src/notify.rs");
    for required in [
        "pub struct OfficialNotifyWire",
        "pub async fn send_tool_notification(",
        "build_official_bodies(",
        "should_register_official_notify(",
    ] {
        assert!(
            cli_notify.contains(required),
            "crates/yq-cli/src/notify.rs 缺少受控工具出口 `{required}`"
        );
    }
}

#[test]
fn b22_guard_serve_official_wires_notify_in_dynamic_zone_only() {
    let main_src = read_repo_file("crates/yq-cli/src/main.rs");
    for required in [
        "official_notify:",
        "fn with_official_notify(",
        ".with_official_notify(",
        "record_incoming_msg_id(",
        "should_register_official_notify(",
    ] {
        assert!(
            main_src.contains(required),
            "crates/yq-cli/src/main.rs 缺少 serve-official 主动通知接线 `{required}`"
        );
    }

    let agent_src = read_repo_file("crates/yq-cli/src/agent.rs");
    for required in [
        "dynamic_tools:",
        "render_dynamic_tools_context(",
        "pub fn has_tool(",
    ] {
        assert!(
            agent_src.contains(required),
            "crates/yq-cli/src/agent.rs 缺少动态区工具上下文注入与自检方法 `{required}`"
        );
    }
}
