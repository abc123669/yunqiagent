// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 安全红线回归守卫：**全局并发闸门绝不允许丢弃入站消息**。
//!
//! 背景：闸门满时原来直接 `return` 并回一句「服务繁忙」，用户的消息根本没进
//! 模型。而本人（管理员）发的往往是**强制截停**或**改变项目方向**，丢一条就
//! 是事故。现在改为「等许可，超时也放行」。
//!
//! 用源码守卫把这条红线钉住，避免以后有人手滑改回快速拒绝
//! （同类做法见 `v3_notify_tool_b22_guard.rs`）。

#[test]
fn gate_never_drops_incoming_messages() {
    let src = include_str!("../src/main.rs");

    assert!(
        !src.contains("OVERLOAD_TEXT"),
        "OVERLOAD_TEXT 这类系统回执必须保持移除：用户明确要求不要系统消息"
    );
    assert!(
        !src.contains("快速拒绝消息"),
        "不得恢复「闸门满就快速拒绝消息」的丢消息分支"
    );

    let waiters = src.matches("acquire_message_permit").count();
    assert!(
        waiters >= 2,
        "OneBot 与官方两条入站路径都必须走「等待放行」，实得 {waiters} 处调用"
    );

    // 两条路径都应有「等待超时也放行」的兜底日志，确保不会静默丢
    let overflow_guards = src.matches("闸门等待超时：仍放行消息").count();
    assert!(
        overflow_guards >= 2,
        "两条路径都必须有超时兜底放行，实得 {overflow_guards} 处"
    );
}
