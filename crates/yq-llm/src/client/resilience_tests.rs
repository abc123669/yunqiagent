//! 重试/退避/`Retry-After` 的纯函数覆盖：决策表 + 边界 + 封顶。
use super::*;

fn st(code: u16) -> LlmError {
    LlmError::Status {
        status: code,
        body: String::new(),
    }
}

#[test]
fn transient_status_codes_are_retryable() {
    for code in [408u16, 429, 500, 502, 503, 504, 529] {
        assert!(
            FailureSignal::of(&st(code)).is_retryable(),
            "{code} 应可同档重试"
        );
        assert!(is_retryable_status(code));
    }
}

#[test]
fn permanent_status_codes_are_not_retryable() {
    // 404 / 400 / 401 / 403：重放必然同样失败
    for code in [400u16, 401, 403, 404, 405, 413, 422] {
        assert!(
            !FailureSignal::of(&st(code)).is_retryable(),
            "{code} 不应重试"
        );
    }
    // 501 是「服务端明确没实现」；其余 5xx 也走白名单外
    assert!(!FailureSignal::of(&st(501)).is_retryable());
    assert!(!FailureSignal::of(&st(505)).is_retryable());
    assert!(!FailureSignal::of(&st(507)).is_retryable());
}

#[test]
fn no_retry_but_fallback_worthy_is_a_real_combination() {
    // 404 / 505：同档不重放，但换档正是解法 —— 两个维度必须独立
    for code in [404u16, 505] {
        let e = st(code);
        assert!(!FailureSignal::of(&e).is_retryable(), "{code} 同档不该重试");
        assert!(e.is_fallback_worthy(), "{code} 该降级");
    }
}

#[test]
fn transport_signals_classify_retryability() {
    assert!(FailureSignal::Connect.is_retryable());
    assert!(FailureSignal::Timeout.is_retryable());
    assert!(FailureSignal::Request.is_retryable());
    // is_body 对应的内容级错误绝不重试
    assert!(!FailureSignal::Body.is_retryable());
    assert!(!FailureSignal::Decode.is_retryable());
    assert!(!FailureSignal::Other.is_retryable());
}

#[test]
fn non_http_errors_map_to_non_retryable_other() {
    assert_eq!(
        FailureSignal::of(&LlmError::Parse("x".into())),
        FailureSignal::Provider(ProviderFailureClass::MalformedResponse)
    );
    assert!(!FailureSignal::of(&LlmError::Parse("x".into())).is_retryable());
    assert!(!FailureSignal::of(&LlmError::Config("x".into())).is_retryable());
    assert!(!FailureSignal::of(&LlmError::StreamClosed).is_retryable());
}

#[test]
fn backoff_sequence_is_1s_2s_4s() {
    assert_eq!(backoff_delay(1), Duration::from_secs(1));
    assert_eq!(backoff_delay(2), Duration::from_secs(2));
    assert_eq!(backoff_delay(3), Duration::from_secs(4));
    assert_eq!(backoff_delay(4), Duration::from_secs(8));
    assert_eq!(backoff_delay(5), Duration::from_secs(16));
}

#[test]
fn backoff_is_capped_and_never_panics_on_huge_attempt() {
    assert_eq!(backoff_delay(6), BACKOFF_CAP);
    assert_eq!(backoff_delay(64), BACKOFF_CAP);
    assert_eq!(backoff_delay(u32::MAX), BACKOFF_CAP);
    assert_eq!(backoff_delay(0), BACKOFF_CAP); // 异常入参兜到上限，不 panic
    // 2026-11-09 修正后抖动结果必须夹到 BACKOFF_CAP，不再允许 1.25x 突破上限
    assert!(jittered_delay(u32::MAX, 12345) <= BACKOFF_CAP);
    assert!(jittered_delay(u32::MAX, 0) <= BACKOFF_CAP);
}

#[test]
fn jitter_stays_within_25_percent_and_hits_both_ends() {
    for attempt in 1..=5u32 {
        let base = backoff_delay(attempt);
        let lo = base.mul_f64(0.75);
        let hi = base.mul_f64(1.25);
        // 抖动窗口宽度 = hi - lo；seed 取 0 与 width 恰命中两端
        let micros = base.as_micros() as u64;
        let width = (micros as f64 * 0.5).round() as u64;
        assert_eq!(jittered_delay(attempt, 0), lo, "抖动下界应为 0.75x");
        assert_eq!(jittered_delay(attempt, width), hi, "抖动上界应为 1.25x");
        // 扫遍窗口内取样的种子，结果必须始终落在 [lo, hi]
        for seed in (0..=width).step_by(((width / 97).max(1)) as usize) {
            let d = jittered_delay(attempt, seed);
            assert!(
                d >= lo && d <= hi,
                "attempt={attempt} seed={seed} → {d:?} 越界 [{lo:?},{hi:?}]"
            );
        }
    }
}

#[test]
fn attempts_are_capped_at_three() {
    assert_eq!(MAX_ATTEMPTS, 3);
    assert!(should_retry_attempt(1));
    assert!(should_retry_attempt(2));
    // 第 3 次尝试失败后封顶：不再重试
    assert!(!should_retry_attempt(3));
    assert!(!should_retry_attempt(4));
    assert!(!should_retry_attempt(u32::MAX));
}

#[test]
fn parse_retry_after_delta_seconds() {
    assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
    assert_eq!(parse_retry_after(" 42 "), Some(Duration::from_secs(42)));
    assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
    assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    assert_eq!(parse_retry_after("0.25"), Some(Duration::from_millis(250)));
}

#[test]
fn parse_retry_after_rejects_junk() {
    assert_eq!(parse_retry_after(""), None);
    assert_eq!(parse_retry_after("   "), None);
    assert_eq!(parse_retry_after("abc"), None);
    assert_eq!(parse_retry_after("-5"), None);
    assert_eq!(parse_retry_after("1.2.3"), None);
    assert_eq!(parse_retry_after("nan"), None);
    assert_eq!(parse_retry_after("inf"), None);
    // HTTP-date 形式不支持（需要日历解析 + 时钟对齐）
    assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    // 病态大值（超过一天）视为不可用，避免 Duration 撑爆/语义漂移
    assert_eq!(parse_retry_after("99999999999999999999999"), None);
    assert_eq!(parse_retry_after("86401"), None);
}

#[test]
fn retry_after_can_be_respected_up_to_the_cap() {
    // 服务端的权威窗口比我们的猜测优先
    let d = effective_delay(1, Some(Duration::from_secs(3)), 0);
    assert_eq!(d, Duration::from_secs(3));
    // 但绝不超过 30s
    let d = effective_delay(1, Some(Duration::from_secs(3600)), 0);
    assert_eq!(d, MAX_RETRY_DELAY);
    let d = effective_delay(1, Some(Duration::from_secs(3600)), 7);
    assert_eq!(d, MAX_RETRY_DELAY);
}

#[test]
fn effective_delay_falls_back_to_backoff() {
    // Retry-After 比退避小 → 用退避（含抖动，取两端验证）
    // attempt=2 基准 2s：抖动窗口宽度 = 2s × 0.5 = 1_000_000µs，seed 取 0 / width 命中两端
    let lo = effective_delay(2, Some(Duration::from_millis(100)), 0);
    let hi = effective_delay(2, Some(Duration::from_millis(100)), 1_000_000);
    assert_eq!(lo, Duration::from_secs(2).mul_f64(0.75));
    assert_eq!(hi, Duration::from_secs(2).mul_f64(1.25));
    // 无 Retry-After → 纯抖动退避
    assert_eq!(
        effective_delay(1, None, 0),
        Duration::from_secs(1).mul_f64(0.75)
    );
    assert!(effective_delay(1, None, 7) <= MAX_RETRY_DELAY);
}

#[test]
fn all_effective_delays_are_bounded() {
    // 任意 attempt / retry-after / seed 组合都不会让人等到地老天荒
    for attempt in [1u32, 2, 3, 9, u32::MAX] {
        for ra in [
            None,
            Some(Duration::ZERO),
            Some(Duration::from_secs(u64::MAX / 2)),
        ] {
            for seed in [0u64, 1, 999, u64::MAX] {
                let d = effective_delay(attempt, ra, seed);
                assert!(
                    d <= MAX_RETRY_DELAY,
                    "attempt={attempt} ra={ra:?} seed={seed} → {d:?}"
                );
            }
        }
    }
}

#[test]
fn jitter_seed_is_spread_out() {
    // 连续取样的抖动种子不应大面积相同（否则抖动形同虚设）
    let mut prev = jitter_seed();
    let mut same = 0usize;
    for _ in 0..16 {
        let s = jitter_seed();
        if s == prev {
            same += 1;
        }
        prev = s;
    }
    assert!(same < 16, "抖动源退化：连续种子全同");
}

/// 真连一个已关闭的本地端口，验证 reqwest 的错误确实被归成可重试的瞬时故障。
///
/// 之所以要这条：`FailureSignal::of_reqwest` 依赖 reqwest 的 `is_*` 语义，
/// 纯枚举测试测不到「库真的这么报」这件事。
#[tokio::test]
async fn real_connect_refusal_is_classified_retryable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    drop(listener); // 端口释放 → 连接必然被拒

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("client");
    let err = http
        .post(format!("http://{addr}/chat/completions"))
        .json(&serde_json::json!({"model": "x", "messages": []}))
        .send()
        .await
        .expect_err("端口已关闭，必然失败");

    let signal = FailureSignal::of_reqwest(&err);
    assert!(
        signal.is_retryable(),
        "连接被拒应判为瞬时故障可重试，实际 signal={signal:?} err={err}"
    );
    assert!(
        !err.is_body(),
        "连接失败不该被报成 body 错误（body 不重试）"
    );
    let e = LlmError::Http(err);
    assert!(e.is_fallback_worthy(), "传输错误同样值得降级");
}
