//! Agent 适配器：实现 `yq_distributed::executor::AgentExecutor`。
//!
//! 语义与 `yq-worker/src/runner.rs` 对齐（复制逻辑 + 适配 trait），但完全
//! 独立编译于本 crate —— runner.rs 的切换由 lead 后续处理，此处不动它。

pub mod codex;
pub mod dsh;
pub mod opencode;

pub use codex::CodexAdapter;
pub use dsh::DshHeadlessAdapter;
pub use opencode::OpenCodeAdapter;

/// 脱敏（对齐 runner.rs `redact_secrets` 语义的精简等价实现）：
/// Bearer/敏感键/令牌形态词 → `[REDACTED]`。写库前统一过一遍。
pub fn redact_secrets(input: &str) -> String {
    let words: Vec<&str> = input.split_whitespace().collect();
    let mut output = Vec::with_capacity(words.len());
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        let normalized = trim_word(word).to_ascii_lowercase();
        if normalized == "bearer" {
            output.push("[REDACTED]".to_string());
            index = (index + 2).min(words.len());
            continue;
        }
        if looks_like_secret(word) {
            output.push("[REDACTED]".to_string());
            index += 1;
            continue;
        }
        if let Some((key, value)) = word.split_once('=').or_else(|| word.split_once(':')) {
            if is_sensitive_key(key) {
                let sep = if word.contains('=') { '=' } else { ':' };
                output.push(format!("{key}{sep}[REDACTED]"));
                index += 1;
                continue;
            }
            let _ = value;
        }
        if is_sensitive_key(&normalized) {
            output.push("[REDACTED]".to_string());
            index += if matches!(normalized.as_str(), "authorization" | "auth") {
                3
            } else {
                2
            };
            index = index.min(words.len());
            continue;
        }
        output.push(word.to_string());
        index += 1;
    }
    output.join(" ")
}

fn trim_word(word: &str) -> &str {
    word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
}

fn looks_like_secret(word: &str) -> bool {
    let word = trim_word(word);
    (word.starts_with("sk-") && word.len() >= 24)
        || (word.starts_with("ghp_") && word.len() >= 24)
        || (word.starts_with("github_pat_") && word.len() >= 32)
        || ((word.starts_with("xoxb-") || word.starts_with("xoxp-")) && word.len() >= 24)
        || (word.starts_with("AIza") && word.len() >= 30)
        || (word.starts_with("eyJ") && word.len() >= 32)
}

fn is_sensitive_key(key: &str) -> bool {
    let key = trim_word(key).to_ascii_lowercase();
    matches!(
        key.as_str(),
        "key"
            | "api_key"
            | "apikey"
            | "api-key"
            | "x_api_key"
            | "x-api-key"
            | "authorization"
            | "auth"
            | "auth_token"
            | "token"
            | "access_token"
            | "refresh_token"
            | "client_secret"
            | "secret"
            | "password"
            | "credential"
            | "credentials"
    ) || key.ends_with("_api_key")
        || key.ends_with("_token")
        || key.ends_with("_secret")
}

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
}
