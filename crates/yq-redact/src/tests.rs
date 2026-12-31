use super::*;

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
    let text = "model deepseek-chat path /tmp/x uuid 3f2504e0-4f89-11d3-9a0c-0305e82c3301 retrying";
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
