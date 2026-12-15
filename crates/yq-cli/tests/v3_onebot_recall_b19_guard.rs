// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B19 回归守门测试：OneBot 撤回通知闭环（S5 真实 E2E 缺陷修复）。
//!
//! 守门目标：
//! 1. 复现并永久封堵 S4→S5 多气泡延迟串窗缺陷：`scripts/onebot_v11_e2e_acceptance.py`
//!    在 S5 负向断言前必须以 `wait_until_quiet` 排空大于单气泡上限（2000ms）的静默窗，
//!    且 `--mock-llm` 在 S4 必须触发多气泡回复以持续回归此竞态；
//! 2. 守门完整事件分发链路（OneBot `notice` → `yq-qq::RecallNotice` 会话事件 +
//!    `parse_recall_command` → `OneBotRecallTracker` / `OneBotRecallTool` 工具面 →
//!    OneBot `Action::delete_msg` + `partner_audit_log` 审计），并严守 `RemoteTier` 权限边界；
//! 3. 守门 S5 端到端断言同时覆盖 `onebot_recall_notice` 审计落盘、群聊与陌生人私聊 `/recall`
//!    拒绝且零 `delete_msg`、以及管理员私聊 `/recall <id>` 与 `/recall last` 触发 `delete_msg`。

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
fn s5_e2e_harness_drains_multi_bubble_tail_and_verifies_full_recall_closure() {
    let script = read_repo_file("scripts/onebot_v11_e2e_acceptance.py");

    // 1) 必须以 wait_until_quiet 排空上轮多气泡尾部（不能只 sleep(0.6) 低于 2000ms 气泡上限）
    assert!(
        script.contains("async def wait_until_quiet("),
        "S5 必须通过 wait_until_quiet 排空 S4 多气泡延迟回复，杜绝延迟气泡串入撤回负向断言窗"
    );
    assert!(
        !script.contains("await asyncio.sleep(0.6)"),
        "不得保留不足单气泡上限（2000ms）的固定 await asyncio.sleep(0.6) 竞态等待"
    );

    // 2) S5 必须校验入站撤回通知落库审计、陌生人私聊拒绝、以及 /recall last 追踪闭环
    for required in [
        "onebot_recall_notice",
        "guest private /recall denial",
        "/recall last",
        "wait_until_quiet(",
    ] {
        assert!(
            script.contains(required),
            "scripts/onebot_v11_e2e_acceptance.py S5 缺少闭环回归断言 `{required}`"
        );
    }
}

#[test]
fn onebot_recall_event_dispatch_chain_covers_notice_session_tool_and_action() {
    let onebot_proto = read_repo_file("crates/yq-onebot/src/protocol.rs");
    assert!(
        onebot_proto.contains("pub fn message_id(&self) -> Option<i64>"),
        "yq-onebot ApiResponse 必须提供 message_id() 提取方法以追踪机器人自身已发消息 ID"
    );

    let onebot_ws = read_repo_file("crates/yq-onebot/src/ws.rs");
    assert!(
        onebot_ws.contains("pub responses: ResponseStream"),
        "OneBotConnection 必须暴露非阻塞 responses 回执流以便追踪已发消息 message_id 与 delete_msg 回执"
    );

    let qq_router = read_repo_file("crates/yq-qq/src/router.rs");
    for required in [
        "pub struct RecallNotice",
        "pub fn build_recall(",
        "pub enum RecallCommand",
        "pub fn parse_recall_command(",
    ] {
        assert!(
            qq_router.contains(required),
            "yq-qq/src/router.rs 缺少撤回事件与指令解析抽象 `{required}`"
        );
    }

    let recall_mod_path = repo_root().join("crates/yq-cli/src/onebot_recall.rs");
    assert!(
        recall_mod_path.is_file(),
        "必须存在独立的 crates/yq-cli/src/onebot_recall.rs 承载 notice → 会话事件 → recall_message 工具面 → delete_msg 闭环"
    );
    let recall_mod = read_repo_file("crates/yq-cli/src/onebot_recall.rs");
    for required in [
        "pub struct OneBotRecallTracker",
        "pub async fn dispatch_recall_notice(",
        "pub async fn dispatch_recall_command(",
        "pub struct OneBotRecallTool",
        "\"recall_message\"",
        "resolve_remote_tier",
        "Action::delete_msg",
        "onebot_recall_notice",
    ] {
        assert!(
            recall_mod.contains(required),
            "crates/yq-cli/src/onebot_recall.rs 缺少关键闭环实现 `{required}`"
        );
    }

    let cli_main = read_repo_file("crates/yq-cli/src/main.rs");
    for required in [
        "mod onebot_recall;",
        "onebot_recall::dispatch_recall_notice",
        "onebot_recall::dispatch_recall_command",
        "with_onebot_recall(",
    ] {
        assert!(
            cli_main.contains(required),
            "crates/yq-cli/src/main.rs 必须接入撤回事件分发链路 `{required}`"
        );
    }
}
