// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Agent 适配器：实现 `yq_distributed::executor::AgentExecutor`。
//!
//! 语义与 `yq-worker/src/runner.rs` 对齐（复制逻辑 + 适配 trait），但完全
//! 独立编译于本 crate —— runner.rs 的切换由 lead 后续处理，此处不动它。

pub mod agy;
pub mod codex;
pub mod dsh;
pub mod opencode;

mod process;

pub use agy::AntigravityAdapter;
pub use codex::CodexAdapter;
pub use dsh::DshHeadlessAdapter;
pub use opencode::OpenCodeAdapter;

/// 当前**真正可执行**的外部 Agent（有适配器接线）。
///
/// 这份清单是「可发现」与「可调用」一致的唯一定义：`hub_executors` 里可能
/// 登记了更多名字（例如探测到二进制就登记），但没有适配器的执行器委派必然
/// 在 start 阶段被拒。`delegate list` 据此如实标注，避免「列出来却派不了」。
pub const SUPPORTED_EXECUTORS: &[&str] =
    &["codex-cli", "opencode", "deepseek-harness", "antigravity"];

/// 该执行器名是否有可用适配器。
pub fn is_supported_executor(name: &str) -> bool {
    SUPPORTED_EXECUTORS.contains(&name)
}

/// 脱敏：与 `yq-worker` / `yq-llm` 共用同一份实现（`yq-redact`）。
/// 写库前统一过一遍，凭据不会进事件表。
pub use yq_redact::redact_secrets;

/// 诊断尾部：脱敏 + 压空白 + 截尾 2048 字符（对齐 sanitize_diagnostic）。
pub fn sanitize_diagnostic(input: &str) -> String {
    let redacted = redact_secrets(input);
    let compact = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    let start = chars.len().saturating_sub(2_048);
    chars[start..].iter().collect()
}

/// 摘要：脱敏 + 压空白 + 截头 12000 字符（对齐 sanitize_summary）。
pub fn sanitize_summary(input: &str) -> String {
    let safe = redact_secrets(input);
    let compact = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.chars().take(12_000).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_executors_are_exactly_the_adapter_backed_ones() {
        // 这份清单是「可发现 == 可调用」的定义，必须与 manager 的 adapter_for 保持一致。
        for name in ["codex-cli", "opencode", "deepseek-harness", "antigravity"] {
            assert!(is_supported_executor(name), "{name} 应有适配器");
        }
        assert!(
            !is_supported_executor("claude-code"),
            "claude-code 无适配器，不该出现在可委派清单"
        );
    }

    #[test]
    fn redaction_covers_bearer_tokens_and_kv_secrets() {
        // 与 runner.rs 分支顺序一致："Authorization:" 先命中 key: 分支，
        // 令牌值仍必须消失。
        let out = redact_secrets("Authorization: Bearer abc123");
        assert!(!out.contains("abc123"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
        assert_eq!(redact_secrets("Bearer abc123 extra"), "[REDACTED] extra");
        assert!(redact_secrets("api_key=sk-abcdefghijklmnopqrstuvwx").contains("[REDACTED]"));
        assert!(!redact_secrets("api_key=sk-abcdefghijklmnopqrstuvwx").contains("sk-abcdef"));
        assert_eq!(redact_secrets("plain workflow text"), "plain workflow text");
    }

    #[test]
    fn redaction_covers_key_followed_by_space_separated_value() {
        // 回归：`key:` 与值之间隔一个空格时，此前只跳过键词，值原样落进
        // 事件表。四种真实写法都必须让值消失。
        for (input, secret) in [
            ("password: hunter2", "hunter2"),
            ("token: s3cr3tvalue", "s3cr3tvalue"),
            ("x-api-key: abcdef123456", "abcdef123456"),
            (r#"{"api_key": "abcd1234efgh"}"#, "abcd1234efgh"),
            ("client_secret: plaintextsecret", "plaintextsecret"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
    }

    #[test]
    fn redaction_covers_scheme_word_before_space_separated_value() {
        // `Authorization: Basic <base64>` 的密码在 scheme 之后那个词里，
        // 只跳一个词同样会漏。
        let out = redact_secrets("Authorization: Basic dXNlcjpwYXNz");
        assert!(!out.contains("dXNlcjpwYXNz"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");

        let out = redact_secrets("Authorization: Bearer abc123");
        assert!(!out.contains("abc123"), "{out}");
    }

    #[test]
    fn redaction_keeps_words_after_an_inline_value() {
        // 值就在同一个词里（`api_key=…`）时只跳过该词，不吞后文。
        let out = redact_secrets("api_key=sk-abcdefghijklmnopqrstuvwx done");
        assert!(out.ends_with("done"), "{out}");
    }
}
