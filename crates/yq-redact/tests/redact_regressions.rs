//! M1 black-box regression tests for `yq-redact`.

use yq_redact::redact_secrets;

#[test]
fn redacts_url_credentials_and_trailing_kv_secrets_in_same_token() {
    let cases = [
        (
            "https://user:pass123@api.example.com/v1,api_key=sk-abcdefghijklmnopqrstuvwxyz12",
            &["pass123", "sk-abcdefghijklmnopqrstuvwxyz12"][..],
            "api.example.com",
        ),
        (
            "https://api.example.com/v1?api_key=firstSecret99&page=2,token=secondSecret88",
            &["firstSecret99", "secondSecret88"][..],
            "page=2",
        ),
        (
            r#"{"url":"https://user:pass99@api.example.com/v1?page=2","Authorization":"Bearer tok_secret_value_123"}"#,
            &["pass99", "tok_secret_value_123"][..],
            "https://[REDACTED]@api.example.com/v1?page=2",
        ),
    ];

    for (input, secrets, preserved) in cases {
        let out = redact_secrets(input);
        for s in secrets {
            assert!(!out.contains(s), "leaked secret {s:?} in {out:?}");
        }
        assert!(out.contains("[REDACTED]"), "missing marker in {out:?}");
        assert!(
            out.contains(preserved),
            "expected {preserved:?} preserved in {out:?}"
        );
    }
}

#[test]
fn redacts_punctuation_wrapped_bare_secrets_without_touching_normal_tokens() {
    let jwt = "eyJabcdefgh12.ijklmnopqr34.stuvwxyz5678";
    let hex = "0123456789abcdef0123456789abcdef";
    let b64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcd";
    let prefixed = "sk-1234567890abcdefghijklmnop";

    for (input, secret, expected) in [
        (format!("\"{jwt}\","), jwt, "\"[REDACTED]\","),
        (format!("[{hex}]"), hex, "[[REDACTED]]"),
        (format!("({b64});"), b64, "([REDACTED]);"),
        (format!("\"{prefixed}\","), prefixed, "\"[REDACTED]\","),
    ] {
        let out = redact_secrets(&input);
        assert!(!out.contains(secret), "leaked {secret:?} in {out:?}");
        assert_eq!(out, expected);
    }

    let safe = "model \"gpt-4o\", uuid [3f2504e0-4f89-11d3-9a0c-0305e82c3301]; done";
    assert_eq!(redact_secrets(safe), safe);
}
