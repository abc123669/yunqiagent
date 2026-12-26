//! 共享脱敏：把日志、事件与诊断里的凭据统一抹掉。
//!
//! 之前 `yq-hub`（写 `hub_task_events`）、`yq-worker`（写执行事件）和
//! `yq-llm`（拼用户可见的诊断）各自维护一份同源实现，三份已经分叉：
//! hub / worker 的版本不认 URL 里内嵌的凭据（`https://user:pass@host`、
//! `?api_key=…`），worker 还不认分隔符后空一格的值（`api_key= hunter2`），
//! 而 hub / worker 正是凭据落库的入口。这里收成一份，三处共用，
//! 避免再靠人工同步。
//!
//! 两个入口：
//!   · [`redact_secrets`] —— 纯文本，按空白切词后逐个判断；
//!   · [`redact_json_body`] —— 先按 JSON 解析，敏感字段整字段替换，
//!     其余字符串递归走文本脱敏，解析失败时退回纯文本。
//!
//! 检查点文件、工具证据（`[TOOL_TRACE]` 与 `op_audit`）和控制台诊断
//! 也调用这里，不再另写一套规则。

/// 键名是否属于敏感字段（调用方负责先剥掉引号/括号等包裹字符）。
pub fn sensitive_key(key: &str) -> bool {
    sensitive_key_bytes(key.as_bytes())
}

/// 认证方案词：凭据在它后面那个词里。
fn is_scheme_word(word: &str) -> bool {
    matches!(
        word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric())
            .to_ascii_lowercase()
            .as_str(),
        "bearer" | "basic" | "digest" | "token" | "qqbot" | "apikey"
    )
}

/// 去掉词元两端的非标识符字符（引号、括号、逗号、冒号等），用于比较键名。
fn trim_token_punct(word: &str) -> &str {
    word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
}

/// 常见的凭据前缀形态。
fn has_secret_prefix(word: &str) -> bool {
    let word = trim_token_punct(word);
    (word.starts_with("sk-") && word.len() >= 24)
        || (word.starts_with("ghp_") && word.len() >= 24)
        || (word.starts_with("github_pat_") && word.len() >= 32)
        || ((word.starts_with("xoxb-") || word.starts_with("xoxp-")) && word.len() >= 24)
        || (word.starts_with("AIza") && word.len() >= 30)
        || (word.starts_with("eyJ") && word.len() >= 32)
}

/// 按 Unicode 空白切词，同时给出每个词在原文里的字节区间。
fn word_spans(input: &str) -> (Vec<&str>, Vec<(usize, usize)>) {
    let mut words = Vec::new();
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (offset, ch) in input.char_indices() {
        if ch.is_whitespace() {
            if let Some(begin) = start.take() {
                words.push(&input[begin..offset]);
                spans.push((begin, offset));
            }
        } else if start.is_none() {
            start = Some(offset);
        }
    }
    if let Some(begin) = start {
        words.push(&input[begin..]);
        spans.push((begin, input.len()));
    }
    (words, spans)
}

/// Telegram bot credentials can be part of a path, including in file URLs
/// and proxy logs that contain no scheme or hostname. Preserve the method.
fn mask_bot_paths(input: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    for (start, _) in input.match_indices("/bot") {
        let rest = &input[start + 4..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let after = &rest[digits..];
        if digits == 0
            || !(after.starts_with(':')
                || after
                    .get(..3)
                    .is_some_and(|s| s.eq_ignore_ascii_case("%3a")))
        {
            continue;
        }
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '\\'))
            .unwrap_or(after.len());
        out.push_str(&input[copied..start + 4]);
        out.push_str("[REDACTED]");
        copied = start + 4 + digits + end;
    }
    if copied == 0 {
        return std::borrow::Cow::Borrowed(input);
    }
    out.push_str(&input[copied..]);
    std::borrow::Cow::Owned(out)
}

fn is_cookie(name: &str) -> bool {
    bytes_eq_normalized(name.as_bytes(), "cookie")
        || bytes_eq_normalized(name.as_bytes(), "set_cookie")
}

/// 脱敏文本：按空白切词，逐词判定。
///
/// 判定按词元走，**输出时保留原文空白**：事件表和诊断里存的是 agent 的
/// 多行输出，整段 `split_whitespace` + `join(" ")` 会把换行、缩进压成单个
/// 空格，多行日志、分步输出和堆栈帧在排查时糊成一行，看不出结构。
/// 这里只替换命中的词元区间，其余字节原样搬运。
pub fn redact_secrets(input: &str) -> String {
    let masked = mask_bot_paths(input);
    let input = masked.as_ref();
    let (words, spans) = word_spans(input);
    let mut output = String::with_capacity(input.len());
    // 已经原样搬运到 output 的原文前缀长度。
    let mut cursor = 0usize;
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        // 命中时替换成什么；None 表示这个词原样保留。
        let mut replacement: Option<String> = None;
        let mut next = index + 1;
        let mut cookie = false;
        if let Some(redacted) = redact_url_credentials(word) {
            // URL 里的凭据不是空格分隔的键值（`https://user:pass@host`、
            // `https://host/v1?api_key=…`），必须在键值分支之前处理。
            replacement = Some(redacted);
        } else {
            // 同一个词里可能同时有冒号和等号：api_key:abc=def、紧凑 JSON
            // {"api_key":"abc=def"}。若总是先按等号切，键会变成 api_key:abc，
            // 敏感键判断失败，等号后面的凭据原文留下。改为从左到右找第一个
            // 左侧是敏感键的冒号或等号，并跳过 URL 方案里的 ://。
            let (key, value) = split_sensitive_assignment(word).unwrap_or(("", ""));
            // 键可能带引号或包裹字符：`{"api_key": "…"}` 的键是 `"api_key"`。
            if !key.is_empty() && sensitive_key(trim_token_punct(key)) {
                replacement = Some("[REDACTED]".to_string());
                cookie = is_cookie(key);
                next = if value.is_empty() {
                    // 值在下一个词里。方案词（Bearer/Basic/Digest/Token）后面还有令牌。
                    consume_secret_value(&words, index + 1)
                } else if is_scheme_word(value) && leading_quote(value).is_none() {
                    // Authorization:Basic <base64>：方案词粘在键后面。
                    consume_secret_value(&words, index + 1)
                } else if let Some(quote) = leading_quote(value) {
                    if quoted_fragment_closed(value, quote, true) {
                        index + 1
                    } else {
                        consume_quoted_tail(&words, index + 1, quote)
                    }
                } else {
                    index + 1
                };
            } else {
                let normalized = trim_token_punct(word).to_ascii_lowercase();
                // 没有分隔符的 password hunter2：键本身是敏感词。
                // Basic setup 等普通短语应保留。
                // password : hunter2 这种分隔符单独成词时，跳过分隔符再吞值。
                let separated = words
                    .get(index + 1)
                    .is_some_and(|following| is_separator_token(following));
                // 裸词 key 在普通句子里很常见（sort key ascending），只有后面紧跟
                // 分隔符（key : value）或它本身是 key=value 时才当凭据键。
                // JSON 字段名 key 仍由 sensitive_key 在结构化脱敏里整字段替换。
                let standalone_sensitive = (sensitive_key(&normalized)
                    && (normalized != "key" || separated))
                    || matches!(normalized.as_str(), "bearer" | "qqbot");
                if standalone_sensitive {
                    cookie = is_cookie(&normalized);
                    replacement = Some("[REDACTED]".to_string());
                    let mut value_at = index + 1;
                    if separated {
                        value_at += 1;
                    }
                    next = consume_secret_value(&words, value_at);
                } else if has_secret_prefix(word) || looks_like_bare_secret(word) {
                    replacement = Some("[REDACTED]".to_string());
                }
            }
        }
        next = next.min(words.len()).max(index + 1);
        // A Cookie header can hold multiple unrelated names separated by
        // semicolons. Never carry this rule into another log line.
        if cookie {
            // Cookie header values may themselves contain spaces and quotes.
            // Only a literal header consumes the line, never a JSON key.
            let header = word.split_once(':').is_some_and(|(k, _)| is_cookie(k));
            if header {
                next = index + 1;
            }
            while next < words.len()
                && (header || words[next - 1].ends_with(';') || words[next].starts_with(';'))
                && !input[spans[next - 1].1..spans[next].0].contains(['\n', '\r'])
            {
                next += 1;
            }
        }

        match replacement {
            Some(text) => {
                // 命中的词元（含被一起吞掉的多词值）整体换成一个占位符，
                // 前后空白由后续的原文搬运保留。
                output.push_str(&input[cursor..spans[index].0]);
                output.push_str(&text);
                cursor = spans[next - 1].1;
                index = next;
            }
            None => {
                output.push_str(&input[cursor..spans[index].1]);
                cursor = spans[index].1;
                index += 1;
            }
        }
    }
    output.push_str(&input[cursor..]);
    output
}

/// 标识符字节：与 trim_token_punct 保留的字符一致。
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn normalized_byte(b: u8) -> u8 {
    let b = b.to_ascii_lowercase();
    if b == b'-' { b'_' } else { b }
}

fn bytes_eq_normalized(candidate: &[u8], expected: &str) -> bool {
    let expected = expected.as_bytes();
    candidate.len() == expected.len()
        && candidate
            .iter()
            .zip(expected)
            .all(|(a, b)| normalized_byte(*a) == normalized_byte(*b))
}

fn bytes_ends_with_normalized(candidate: &[u8], suffix: &str) -> bool {
    let suffix = suffix.as_bytes();
    candidate.len() >= suffix.len()
        && candidate[candidate.len() - suffix.len()..]
            .iter()
            .zip(suffix)
            .all(|(a, b)| normalized_byte(*a) == normalized_byte(*b))
}

/// 与 sensitive_key 相同的判断，但不为候选键分配新字符串。
/// 候选已经是去掉两端包裹字符之后的字节。
fn sensitive_key_bytes(candidate: &[u8]) -> bool {
    if candidate.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "key",
        "api_key",
        "apikey",
        "authorization",
        "auth",
        "access_token",
        "refresh_token",
        "auth_token",
        "token",
        "password",
        "passwd",
        "secret",
        "client_secret",
        "credential",
        "credentials",
        "x_api_key",
        "cookie",
        "set_cookie",
        "privatekey",
        "passphrase",
    ];
    EXACT.iter().any(|key| bytes_eq_normalized(candidate, key))
        || bytes_ends_with_normalized(candidate, "_key")
        || bytes_ends_with_normalized(candidate, "_cookie")
        || bytes_ends_with_normalized(candidate, "_passphrase")
        || bytes_ends_with_normalized(candidate, "_token")
        || bytes_ends_with_normalized(candidate, "_secret")
        || bytes_ends_with_normalized(candidate, "_password")
        || bytes_ends_with_normalized(candidate, "_passwd")
}

/// 在一个空白分隔的词里定位敏感键赋值。
///
/// 从左到右扫描冒号和等号，返回第一处左侧标识符串属于敏感键的切分。
/// :// 只在左侧不是敏感键时当作 URL 方案跳过，因此 password://hunter2 仍按
/// 冒号键值脱敏，而 https://example.com 不会被当成键。
///
/// 键取的是**紧邻分隔符的那一段标识符**，不是整段前缀。紧凑 JSON 与
/// 结构化转储里敏感键常常不是词里的第一个键
/// （`{"model":"gpt","api_key":"…"}`、`map[api_key:…]`、
/// `headers={"x-api-key":"…"}`），把整段前缀当键名会永远对不上。
/// 每遇到一个分隔符只比较一次定长标识符串，扫描保持线性。
fn split_sensitive_assignment(word: &str) -> Option<(&str, &str)> {
    let bytes = word.as_bytes();
    let mut run: Option<(usize, usize)> = None;
    let mut prev_ident = false;
    let mut index = 0;
    while index < bytes.len() {
        let ch = bytes[index];
        if ch == b':' || ch == b'=' {
            let candidate: &[u8] = match run {
                Some((start, end)) => &bytes[start..end],
                None => &[],
            };
            let mut left_sensitive = sensitive_key_bytes(candidate);
            // PR #11 把键收成紧邻分隔符的标识符后，点号或斜杠后面的裸 key
            // （primary.key=value、/var/key=abc）也会命中敏感键 key，整个词
            // 被换成 [REDACTED]。裸 key 只有在它本身就是这个键时才算凭据。
            // password/token/secret 这类更具体的键不受影响。
            if left_sensitive && bytes_eq_normalized(candidate, "key") {
                if let Some((start, _)) = run {
                    if start > 0 && matches!(bytes[start - 1], b'.' | b'/' | b'\\') {
                        left_sensitive = false;
                    }
                }
            }
            let scheme_sep = ch == b':'
                && bytes.get(index + 1) == Some(&b'/')
                && bytes.get(index + 2) == Some(&b'/');
            if scheme_sep && !left_sensitive {
                // URL 方案不是键值，跳过 :// 并重新开始一个新的标识符串。
                index += 3;
                run = None;
                prev_ident = false;
                continue;
            }
            if left_sensitive {
                let (start, end) = run.unwrap_or((index, index));
                return Some((&word[start..end], &word[index + 1..]));
            }
            // 键名之后、分隔符之前可能还有收尾的引号/括号，
            // 例如 `{"api_key":`，它们不清掉已扫到的标识符串。
            prev_ident = false;
        } else if is_ident_byte(ch) {
            run = Some(match run {
                Some((start, _)) if prev_ident => (start, index + 1),
                _ => (index, index + 1),
            });
            prev_ident = true;
        } else {
            prev_ident = false;
        }
        index += 1;
    }
    None
}

/// 脱敏 URL 里内嵌的凭据：
///
///   · userinfo：`https://user:pass@host` → `https://[REDACTED]@host`；
///   · 查询串里的敏感参数：`?api_key=…&page=2` → `?api_key=[REDACTED]&page=2`。
///
/// 只在 `@` 位于第一个路径/查询/片段分隔符之前时才算 userinfo，
/// 因此 `https://host/@user` 这类路径里的 `@` 不受影响。返回 `None`
/// 表示这个词不是带凭据的 URL，交给后续分支处理。
fn redact_url_credentials(word: &str) -> Option<String> {
    let scheme_end = word.find("://")?;
    let prefix = &word[..scheme_end + 3];
    let mut rest = word[scheme_end + 3..].to_string();
    let mut changed = false;

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if let Some(at) = rest[..authority_end].find('@') {
        rest.replace_range(..=at, "[REDACTED]@");
        changed = true;
    }

    if let Some(query_start) = rest.find('?') {
        let (head, query_and_fragment) = rest.split_at(query_start + 1);
        let (query, fragment) = split_fragment(query_and_fragment);
        let (redacted_query, query_changed) = redact_param_list(query);
        let (redacted_fragment, fragment_changed) = redact_param_list(fragment);
        changed |= query_changed || fragment_changed;
        rest = if query_and_fragment.contains('#') {
            format!("{head}{redacted_query}#{redacted_fragment}")
        } else {
            format!("{head}{redacted_query}")
        };
    } else if let Some(fragment_start) = rest.find('#') {
        let (head, fragment) = rest.split_at(fragment_start + 1);
        let (redacted_fragment, fragment_changed) = redact_param_list(fragment);
        changed |= fragment_changed;
        rest = format!("{head}{redacted_fragment}");
    }

    changed.then(|| format!("{prefix}{rest}"))
}

fn split_fragment(query_and_fragment: &str) -> (&str, &str) {
    match query_and_fragment.split_once('#') {
        Some((query, fragment)) => (query, fragment),
        None => (query_and_fragment, ""),
    }
}

fn redact_param_list(params: &str) -> (String, bool) {
    let mut changed = false;
    let redacted = params
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if sensitive_key(trim_token_punct(key)) => {
                changed = true;
                format!("{key}=[REDACTED]")
            }
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    (redacted, changed)
}

fn is_separator_token(word: &str) -> bool {
    matches!(word.trim(), ":" | "=" | ":=")
}

#[derive(Clone, Copy)]
struct Quote {
    delimiter: char,
    escapes: usize,
}

fn leading_quote(fragment: &str) -> Option<Quote> {
    let trimmed = fragment.trim_start_matches([':', '=', ',', ' ']);
    let escapes = trimmed.bytes().take_while(|b| *b == b'\\').count();
    match trimmed[escapes..].chars().next() {
        Some(delimiter @ ('"' | '\'')) => Some(Quote { delimiter, escapes }),
        _ => None,
    }
}

fn quoted_fragment_closed(fragment: &str, quote: Quote, mut skip_open: bool) -> bool {
    // In a JSON string containing another serialized object, the delimiter
    // itself is escaped. An embedded quote is escaped one level deeper.
    let mut escapes = 0;
    for ch in fragment.chars() {
        if ch == '\\' {
            escapes += 1;
            continue;
        }
        if ch == quote.delimiter && escapes % (2 * (quote.escapes + 1)) == quote.escapes {
            if !skip_open {
                return true;
            }
            skip_open = false;
        }
        escapes = 0;
    }
    false
}

fn consume_quoted_tail(words: &[&str], start: usize, quote: Quote) -> usize {
    let mut index = start;
    while index < words.len() {
        let closed = quoted_fragment_closed(words[index], quote, false);
        index += 1;
        if closed {
            break;
        }
    }
    index
}

fn consume_secret_value(words: &[&str], start: usize) -> usize {
    if start >= words.len() {
        return words.len();
    }
    let mut index = start;
    if is_scheme_word(words[index]) && leading_quote(words[index]).is_none() {
        index += 1;
        if index >= words.len() {
            return index;
        }
    }
    if let Some(quote) = leading_quote(words[index]) {
        if quoted_fragment_closed(words[index], quote, true) {
            return index + 1;
        }
        return consume_quoted_tail(words, index + 1, quote);
    }
    index + 1
}

/// 识别**没有**常见前缀、但形态像凭证的裸字符串。
///
/// 覆盖三类：JWT（`header.payload.signature`）、长十六进制串、长 base64url 串。
/// 刻意保守：只匹配无空格、无 `.`/`/`/`=` 的纯 token 形态，避免误伤模型名、
/// 路径或普通长单词。
fn looks_like_bare_secret(word: &str) -> bool {
    let is_b64url = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };

    // JWT：三段 base64url，各至少 8 字符。
    let parts: Vec<&str> = word.split('.').collect();
    if parts.len() == 3 && parts.iter().all(|p| p.len() >= 8 && is_b64url(p)) {
        return true;
    }

    // 长十六进制（32+）：常见 API key / hash 形态。
    if word.len() >= 32 && word.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }

    // 长 base64url（40+）：无 `.`/`/`/`=` 的高熵串。
    if word.len() >= 40 && is_b64url(word) {
        return true;
    }

    false
}

/// 脱敏 JSON 正文：敏感字段整字段替换，其余字符串递归文本脱敏。
/// 解析失败时退回 [`redact_secrets`]。
pub fn redact_json_body(body: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) {
        redact_value(&mut value);
        serde_json::to_string(&value).unwrap_or_else(|_| "[unparseable provider error]".into())
    } else {
        redact_secrets(body)
    }
}

fn redact_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, child) in fields.iter_mut() {
                if sensitive_key(key) {
                    *child = serde_json::Value::String("[REDACTED]".into());
                } else {
                    redact_value(child);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_value),
        serde_json::Value::String(text) => *text = redact_secrets(text),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_transport_secrets_without_consuming_the_next_log_line() {
        for sample in [
            "Authorization: QQBot FIXTURE_A",
            "Authorization:ApiKey FIXTURE_B",
            "QQBot FIXTURE_C",
            "Cookie: session=FIXTURE_D; csrf=FIXTURE_E; mode=FIXTURE_F",
            "Set-Cookie: id=FIXTURE_G; Expires=Wed",
            r#"Cookie: id="value FIXTURE_O"; another=FIXTURE_P"#,
            "private_key=FIXTURE_H",
            "passphrase: 'two FIXTURE_I words'",
            "MY_SIGNING_KEY=FIXTURE_J",
            r#"debug={\"passphrase\":\"first FIXTURE_K last\"}"#,
            r#"debug={\"passphrase\":\"first\\\" second FIXTURE_L last\"}"#,
            r#"private_key="a\" b FIXTURE_M""#,
            r#"{"Authorization":"QQBot FIXTURE_N"}"#,
        ] {
            let safe = redact_secrets(&format!("{sample}\n  status=503"));
            assert!(!safe.contains("FIXTURE_"), "{safe}");
            assert!(safe.ends_with("\n  status=503"), "{safe}");
            assert!(safe.contains("[REDACTED]"));
        }
        let safe = redact_json_body(
            r#"{"cookie":"FIXTURE_1","privateKey":"FIXTURE_2","signing-key":"FIXTURE_3","passphrase":"FIXTURE_4","status":403}"#,
        );
        assert!(!safe.contains("FIXTURE_") && safe.contains("403"));
    }

    #[test]
    fn bot_path_redaction_preserves_method_and_unrelated_text() {
        let line = "https://transport.invalid/bot123:FIXTURE_A/sendMessage?page=2 /file/bot456%3AFIXTURE_B/photo";
        let safe = redact_secrets(line);
        assert!(!safe.contains("FIXTURE_"));
        assert_eq!(
            safe,
            "https://transport.invalid/bot[REDACTED]/sendMessage?page=2 /file/bot[REDACTED]/photo"
        );
        for text in [
            "path=/botanical",
            "https://transport.invalid/bot123/status",
            "ABC null JSON",
        ] {
            assert_eq!(redact_secrets(text), text);
        }
    }

    #[test]
    fn redacts_url_embedded_credentials() {
        // 回归：hub / worker 此前完全不处理 URL 里的凭据，curl 回显、
        // 代理地址、带查询串的请求都会把密码写进事件表。
        let out = redact_secrets("curl https://user:pass@api.example.com/v1");
        assert!(!out.contains("pass"), "{out}");
        assert!(out.contains("api.example.com"), "{out}");

        let out = redact_secrets("https://api.example.com/v1?api_key=abcd1234&page=2");
        assert!(!out.contains("abcd1234"), "{out}");
        assert!(out.contains("page=2"), "{out}");

        // 路径里的 `@` 不是凭据，不能误伤。
        let out = redact_secrets("https://example.com/@user/profile");
        assert_eq!(out, "https://example.com/@user/profile");
    }

    #[test]
    fn redacts_space_separated_values_and_quoted_keys() {
        for (input, secret) in [
            ("password: hunter2", "hunter2"),
            ("token: s3cr3tvalue", "s3cr3tvalue"),
            ("x-api-key: abcdef123456", "abcdef123456"),
            (r#"{"api_key": "abcd1234efgh"}"#, "abcd1234efgh"),
            ("client_secret: plaintextsecret", "plaintextsecret"),
            ("password hunter2", "hunter2"),
            // 回归：worker 的 `key=` 分支此前无条件只跳一个词，
            // 分隔符后空一格的值会原样留下。
            ("api_key= hunter2", "hunter2"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
    }

    #[test]
    fn redacts_scheme_word_values() {
        assert!(!redact_secrets("Authorization: Basic dXNlcjpwYXNz").contains("dXNlcjpwYXNz"));
        assert!(!redact_secrets("Authorization: Bearer abc123").contains("abc123"));
        // 方案词和值挤在一起：`Authorization:Basic <token>`。
        assert!(!redact_secrets("Authorization:Basic dXNlcjpwYXNz").contains("dXNlcjpwYXNz"));
        assert_eq!(redact_secrets("Bearer abc123 extra"), "[REDACTED] extra");
    }

    #[test]
    fn keeps_words_after_inline_values() {
        let out = redact_secrets("api_key=sk-abcdefghijklmnopqrstuvwx done");
        assert!(out.ends_with("done"), "{out}");
        let out = redact_secrets("https://example.com/path?page=2 retrying");
        assert!(out.contains("https://example.com/path?page=2"), "{out}");
        assert!(out.ends_with("retrying"), "{out}");
    }

    #[test]
    fn does_not_over_redact_ordinary_words() {
        let text =
            "model deepseek-chat path /tmp/x uuid 3f2504e0-4f89-11d3-9a0c-0305e82c3301 retrying";
        assert_eq!(redact_secrets(text), text);
    }

    #[test]
    fn keeps_ordinary_prose_around_scheme_words() {
        // `Basic` 在普通英文里也会出现，单独出现时不能当认证方案词吞掉后文。
        let text = "Basic setup failed, retrying";
        assert_eq!(redact_secrets(text), text);
    }

    #[test]
    fn redacts_json_body_fields() {
        let out = redact_json_body(
            r#"{"api_key":"sk-proj-secretvalue","error":{"message":"Authorization: Bearer eyJsecretvalue"},"page":2}"#,
        );
        assert!(!out.contains("sk-proj-secretvalue"), "{out}");
        assert!(!out.contains("eyJsecretvalue"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
        assert!(out.contains("\"page\":2"), "{out}");
    }

    #[test]
    fn redacts_regressions_from_shared_module() {
        let quoted = r#""password": "correct horse battery staple""#;
        for (input, secret) in [
            ("key=SUPERSECRETVALUE", "SUPERSECRETVALUE"),
            ("key: SUPERSECRETVALUE", "SUPERSECRETVALUE"),
            ("key : SUPERSECRETVALUE", "SUPERSECRETVALUE"),
            ("password : hunter2", "hunter2"),
            ("password = hunter2", "hunter2"),
            (quoted, "horse"),
            ("Authorization: Token tokvalue", "tokvalue"),
            ("Authorization:Token tokvalue", "tokvalue"),
            ("https://auth.example/cb#token=abcd1234", "abcd1234"),
            ("https://h/p?page=2#access_token=abcd1234", "abcd1234"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
        }
        let json = redact_json_body(r#"{"key":"SUPERSECRETVALUE"}"#);
        assert!(!json.contains("SUPERSECRETVALUE"), "{json}");
        assert_eq!(redact_secrets("sort key ascending"), "sort key ascending");
    }

    #[test]
    fn redacts_colon_assignment_when_value_contains_equals() {
        // 回归：先按等号切词时，api_key:BASE64= 的键被切成 api_key:BASE64，
        // 敏感键对不上，base64 填充或值里的等号会把凭据原文留在诊断里。
        // 紧凑 JSON（serde_json::to_string 无空格）走纯文本脱敏时同样中招。
        for (input, secret) in [
            ("api_key:abc=defSECRET", "defSECRET"),
            ("password:foo=barSECRET", "barSECRET"),
            ("token:abc=defSECRET", "defSECRET"),
            ("secret:foo=barSECRET", "barSECRET"),
            ("X-Api-Key:abc=defSECRET", "defSECRET"),
            (r#"{"api_key":"abc=defSECRET"}"#, "defSECRET"),
            (r#"{"password":"foo=barSECRET"}"#, "barSECRET"),
            ("password:cGFzc3dvcmQ=", "cGFzc3dvcmQ="),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
        // URL 方案的 :// 不是键值分隔符。
        assert_eq!(
            redact_secrets("see https://example.com/path"),
            "see https://example.com/path"
        );
    }

    #[test]
    fn redacts_sensitive_key_after_other_keys_in_one_word() {
        // 回归：键取的是整个前缀（从词首第一个标识符算起）时，只有敏感键是
        // 词里第一个键才认得出。紧凑 JSON 与结构化转储里敏感键常常排在后面，
        // 这时凭据会原样留在事件表和诊断里。
        for (input, secret) in [
            (r#"{"a":1,"password":"hunter2"}"#, "hunter2"),
            (
                r#"{"model":"gpt","api_key":"sk-abc123SECRET","n":2}"#,
                "sk-abc123SECRET",
            ),
            (r#"{"a":{"api_key":"sk-nestedSECRET"}}"#, "sk-nestedSECRET"),
            ("map[api_key:hunter2]", "hunter2"),
            (r#"headers={"x-api-key":"abc=defSECRET"}"#, "defSECRET"),
            ("GET /v1?token=abcSECRET HTTP/1.1", "abcSECRET"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }

        // 不误伤：URL、路径、时间戳、主机端口、普通缩写里冒号/等号左侧的
        // 标识符串都不是敏感键。
        for input in [
            "https://example.com/path?page=2 retrying",
            "https://example.com/@user/profile",
            "GET /v1/items?page=2&limit=10",
            "2026-12-08T04:05:37Z started",
            "time 12:30:45 done",
            "http://localhost:8080/health",
            "file.rs:42 failed",
            "token_count=5",
            "api_key_id=7",
        ] {
            assert_eq!(redact_secrets(input), input);
        }
    }

    #[test]
    fn redacts_sensitive_key_before_double_slash_value() {
        // 回归：把所有 :// 都跳过时，password://hunter2 的冒号被当成 URL 方案，
        // 而 URL 凭据分支也不处理这种没有 userinfo 的写法，凭据原文留下。
        // 左侧已经是敏感键时，:// 里的冒号仍是键值分隔符。
        for (input, secret) in [
            ("password://hunter2", "hunter2"),
            ("api_key://abcSECRET", "abcSECRET"),
            ("token://abcSECRET", "abcSECRET"),
            ("secret://xyzSECRET", "xyzSECRET"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
        assert_eq!(
            redact_secrets("see https://example.com/path"),
            "see https://example.com/path"
        );
    }

    #[test]
    fn keeps_dotted_or_path_bare_key() {
        // 回归：PR #11 把键改成紧邻分隔符的标识符后，点号或斜杠后的裸 key
        // 被当成敏感键 key，整个词（包括同一段紧凑 JSON 里的其它字段）被抹掉。
        for input in [
            "primary.key=value",
            "sort.key=ascending",
            "foreign.key=users.id",
            r#"{"primary.key":"id","message":"visible-context","status":200}"#,
            "https://example.com/?primary.key=value",
            "https://example.com/path/key=abc",
            "/var/key=abc",
            r"C:\temp\key=abc",
        ] {
            assert_eq!(redact_secrets(input), input, "{input}");
        }
    }

    #[test]
    fn still_redacts_bare_key_when_it_is_the_key() {
        for (input, secret) in [
            ("key=abcSECRET", "abcSECRET"),
            (r#""key":"abcSECRET""#, "abcSECRET"),
            (r#"{"a":1,"key":"abcSECRET"}"#, "abcSECRET"),
            ("map[key:abcSECRET]", "abcSECRET"),
            (
                r#"{"model":"gpt","api_key":"sk-abcSECRET"}"#,
                "sk-abcSECRET",
            ),
            ("db.password=hunter2SECRET", "hunter2SECRET"),
            ("db.token=abcSECRET", "abcSECRET"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
    }

    #[test]
    fn redacts_password_suffix_keys_and_cli_flags() {
        // 回归：敏感键后缀只有 _api_key/_token/_secret，db_password、
        // OPENCODE_SERVER_PASSWORD、命令行 --password 会把口令原文留在诊断里。
        for (input, secret) in [
            ("db_password=hunter2SECRET", "hunter2SECRET"),
            ("DB_PASSWORD=hunter2SECRET", "hunter2SECRET"),
            ("OPENCODE_SERVER_PASSWORD=hunter2SECRET", "hunter2SECRET"),
            ("--password=hunter2SECRET", "hunter2SECRET"),
            ("--password hunter2SECRET", "hunter2SECRET"),
            ("--passwd=hunter2SECRET", "hunter2SECRET"),
            ("mysql_passwd=hunter2SECRET", "hunter2SECRET"),
        ] {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[REDACTED]"), "{input} -> {out}");
        }
        let json = redact_json_body(r#"{"db_password":"hunter2SECRET","ok":true}"#);
        assert!(!json.contains("hunter2SECRET"), "{json}");
        assert!(json.contains("[REDACTED]"), "{json}");
    }
    #[test]
    fn preserves_line_breaks_and_indentation() {
        // 回归：逐词 `split_whitespace` 再 `join(" ")` 会把 agent 的多行输出压成
        // 一行——事件表里的缩进、分步日志和堆栈帧糊在一起，排查时读不出结构。
        // 脱敏只该替换命中的词元，其余空白必须原样保留。
        let input = "step 1: build ok\n  password=hunter2SECRET\n\tapi_key=sk-abcSECRET\nstack:\n    at foo (bar.rs:42)\r\n";
        let out = redact_secrets(input);
        assert!(!out.contains("hunter2SECRET"), "{out}");
        assert!(!out.contains("sk-abcSECRET"), "{out}");
        assert_eq!(
            out,
            "step 1: build ok\n  [REDACTED]\n\t[REDACTED]\nstack:\n    at foo (bar.rs:42)\r\n"
        );
    }

    #[test]
    fn preserves_whitespace_around_multi_word_values() {
        // 值跨词被一起吞掉时，只该留下一个占位符，且两侧原有空白不丢。
        let out = redact_secrets("head  password : \"two words\"  tail");
        assert_eq!(out, "head  [REDACTED]  tail");
    }
}
