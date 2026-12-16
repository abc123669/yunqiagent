// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! B21 回归守门测试：QQ 官方网关富文本直发（API v2 `msg_type=2`）+ 系统消息格式统一。
//!
//! 守门目标：
//! 1. `yq-qqofficial::api::SendMessageBody` 支持 `msg_type=2` + `markdown.content`（主动推送与被动回复），
//!    且既有 `text()` / `reply()` 的序列化保持向后兼容；
//! 2. `yq-qq` 提供面向 QQ 官方的 Markdown 表格适配、富文本判定与语法安全分片（单片超限时降级纯文本）；
//! 3. `yq-cli` 新增 `[qq_official]` / `[qqofficial]` 的 `markdown = true` 开关并真正贯穿全部 QQ 官方发送路径；
//! 4. 全部系统消息（`yq-qq::commands` 与 `yq-cli` 系统提示）遵循 `✦ ◆ ◇ · ─` 原创结构化风格且零 emoji。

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

fn contains_forbidden_emoji(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '✨' | '⚠' | '✅' | '❌' | '🔒' | '🔁' | '🎉' | '🚀' | '💡' | '📌' | '\u{FE0F}'
        )
    })
}

#[test]
fn b21_guard_send_message_body_supports_markdown_msg_type_2() {
    let api_src = read_repo_file("crates/yq-qqofficial/src/api.rs");
    for required in [
        "pub msg_type: Option<u8>",
        "pub markdown: Option<MarkdownBody>",
        "pub fn markdown(",
        "pub fn reply_markdown(",
    ] {
        assert!(
            api_src.contains(required),
            "crates/yq-qqofficial/src/api.rs 缺少 Markdown 直发支持 `{required}`"
        );
    }

    // 旧构造函数的 JSON 序列化不得携带 msg_type/markdown
    let text_json = serde_json::to_value(yq_qqofficial::api::SendMessageBody::text("你好"))
        .expect("serialize text body");
    assert_eq!(text_json, serde_json::json!({ "content": "你好" }));

    let reply_json =
        serde_json::to_value(yq_qqofficial::api::SendMessageBody::reply("回复", "m1", 3))
            .expect("serialize reply body");
    assert_eq!(
        reply_json,
        serde_json::json!({ "content": "回复", "msg_id": "m1", "msg_seq": 3 })
    );

    // 新构造函数：主动 & 被动 Markdown 直发均序列化为 msg_type=2 + markdown.content 原文
    let raw_md = "## 标题\n**加粗** 与 [文档](https://bot.qq.com)";
    let active_md = serde_json::to_value(yq_qqofficial::api::SendMessageBody::markdown(raw_md))
        .expect("serialize active markdown");
    assert_eq!(
        active_md,
        serde_json::json!({
            "msg_type": 2,
            "markdown": { "content": raw_md }
        })
    );

    let passive_md = serde_json::to_value(yq_qqofficial::api::SendMessageBody::reply_markdown(
        raw_md, "msg-7", 9,
    ))
    .expect("serialize passive markdown");
    assert_eq!(
        passive_md,
        serde_json::json!({
            "msg_type": 2,
            "markdown": { "content": raw_md },
            "msg_id": "msg-7",
            "msg_seq": 9
        })
    );
}

#[test]
fn b21_guard_qq_markdown_direct_send_and_syntax_safe_chunking() {
    let md_src = read_repo_file("crates/yq-qq/src/markdown.rs");
    for required in ["pub fn adapt_markdown_for_qq(", "pub fn needs_markdown("] {
        assert!(
            md_src.contains(required),
            "crates/yq-qq/src/markdown.rs 缺少 QQ 富文本适配函数 `{required}`"
        );
    }

    let fmt_src = read_repo_file("crates/yq-qq/src/format.rs");
    for required in [
        "pub struct PreparedOfficialMessage",
        "pub fn split_markdown_safe(",
        "pub fn prepare_official_message(",
    ] {
        assert!(
            fmt_src.contains(required),
            "crates/yq-qq/src/format.rs 缺少语法安全分片能力 `{required}`"
        );
    }

    let main_src = read_repo_file("crates/yq-cli/src/main.rs");
    assert!(
        main_src.contains("build_official_bodies("),
        "crates/yq-cli/src/main.rs 必须通过统一 QQ 官方发送构造函数接入 Markdown 直发"
    );

    // 运行时验证：表格适配 + 其余 Markdown 原文保留 + 开关关闭回退旧纯文本路径
    let sample = "## 概览\n**核心结论**\n\n| 模块 | 说明 |\n|---|---|\n| auth | 令牌 |\n\n- 项 1";
    let rich = yq_qq::prepare_official_message(sample, yq_qq::QQ_OFFICIAL_MAX_CHARS, true);
    assert!(rich.is_markdown);
    assert_eq!(rich.chunks.len(), 1);
    assert!(rich.chunks[0].contains("## 概览"));
    assert!(rich.chunks[0].contains("**核心结论**"));
    assert!(!rich.chunks[0].contains('|'));
    assert!(rich.chunks[0].contains("· auth（说明：令牌）"));

    let plain = yq_qq::prepare_official_message(sample, yq_qq::QQ_OFFICIAL_MAX_CHARS, false);
    assert!(!plain.is_markdown);
    assert!(!plain.chunks[0].contains("**"));
    assert!(!plain.chunks[0].contains("##"));
}

#[test]
fn b21_guard_config_supports_qqofficial_markdown_switch() {
    let cfg_src = read_repo_file("crates/yq-cli/src/config.rs");
    assert!(
        cfg_src.contains("pub markdown: bool"),
        "QqOfficialConfig 必须新增 markdown 开关字段"
    );
    assert!(
        cfg_src.contains("alias = \"qqofficial\""),
        "AppConfig.qq_official 必须兼容 [qqofficial] 别名与既有 [qq_official]"
    );
}

#[test]
fn b21_guard_system_messages_follow_structured_style_no_emoji() {
    let usage = yq_qq::format_usage("LongCat-2.5", 1000, 500, 5);
    assert!(
        usage.starts_with("✦ 本会话用量\n"),
        "/usage 必须以 `✦ 本会话用量` 开头，实际:\n{usage}"
    );
    assert!(
        usage.contains("◆ 模型：LongCat-2.5"),
        "/usage 必须含 `◆ 模型：...` 字段行，实际:\n{usage}"
    );
    assert!(
        usage.contains("· 输入 1000 tokens") && usage.contains("· 输出 500 tokens"),
        "/usage 必须含结构化 token 明细行，实际:\n{usage}"
    );
    assert!(
        usage.contains("· 合计 1500 tokens · 5 轮 · 平均每轮 300"),
        "/usage 必须含合计/轮次/平均明细行，实际:\n{usage}"
    );

    let reset = yq_qq::new_conversation_text(Some("LongCat-2.5"), Some("localgw"));
    assert!(
        reset.starts_with("✦ 会话已重置\n"),
        "/new 必须以 `✦ 会话已重置` 开头，实际:\n{reset}"
    );
    assert!(
        reset.contains("◆ 模型：LongCat-2.5") && reset.contains("◆ 提供方：localgw"),
        "/new 必须包含模型与提供方字段行，实际:\n{reset}"
    );
    assert!(
        reset.contains("◇ 历史已清空"),
        "/new 必须包含 `◇ ` 提示行，实际:\n{reset}"
    );

    let samples = [
        reset,
        yq_qq::model_text("LongCat-2.5", Some("localgw")),
        yq_qq::model_switched_text("deepseek-chat", Some("deepseek")),
        yq_qq::help_text(),
        yq_qq::help_text_full(),
        yq_qq::unknown_command_text("nope"),
        yq_qq::compress_empty_text(),
        yq_qq::compress_done_text(5, "要点摘要"),
        yq_qq::compress_failed_text("超时"),
        yq_qq::model_switch_failed_text("不存在"),
        yq_qq::verbose_state_text(true),
        yq_qq::verbose_state_text(false),
        yq_qq::verbose_on_text(),
        yq_qq::verbose_off_text(),
        usage,
    ];

    for msg in &samples {
        assert!(
            msg.starts_with("✦ "),
            "所有系统消息必须以 `✦ ` 事件标题行开头，实际:\n{msg}"
        );
        assert!(
            !contains_forbidden_emoji(msg),
            "系统消息严禁出现 emoji，实际:\n{msg}"
        );
    }

    assert!(
        yq_qq::COMPRESS_PLACEHOLDER.starts_with("◇ "),
        "COMPRESS_PLACEHOLDER 必须统一采用 `◇ ` 提示前缀，实际: {}",
        yq_qq::COMPRESS_PLACEHOLDER
    );
}
