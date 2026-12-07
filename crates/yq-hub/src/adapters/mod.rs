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
                // 值可能不在同一个词里：`password: hunter2`、`"api_key": "…"`、
                // `x-api-key: …` 都是「键+分隔符」一个词、值在下一个词。只跳过
                // 当前词会把密钥原样留在输出里（事件表/诊断里就是明文凭据），
                // 所以这里必须把分隔符后空着的那个词一并吞掉；若下一个词
                // 是 `Bearer` / `Basic` 这类认证方案词，令牌还在再下一个词。
                index += if value.is_empty() {
                    match words
                        .get(index + 1)
                        .map(|next| trim_word(next).to_ascii_lowercase())
                    {
                        Some(scheme) if matches!(scheme.as_str(), "bearer" | "basic") => 3,
                        _ => 2,
                    }
                } else {
                    1
                };
                index = index.min(words.len());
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
