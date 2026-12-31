//! 缺陷 4：流式 buffer 必须有字节上限，超限报错终止而非攒满内存。
use super::fallback_tests::{MockHttpServer, test_request};
use super::*;
use crate::config::LlmConfig;
use std::time::Instant;

/// 跑一条「狂发不含换行数据」的流，返回终止片。
async fn flood_terminal_chunk(max_buffer: usize, max_line: usize) -> TokenChunk {
    let server = MockHttpServer::start_bytes(
        200,
        "text/event-stream",
        vec![vec![b'k'; 256]; 60], // 15KiB 全无换行
        Duration::ZERO,
        None,
    );
    let client = LlmClient::new(LlmConfig {
        base_url: server.base_url.clone(),
        api_key: "test-key".into(),
        timeout_secs: 30,
        ..LlmConfig::default()
    })
    .unwrap();
    let cfg = client.snapshot().unwrap();
    let mut budget = RequestBudget::new(2);
    let resp = client
        .send_with_retry(&cfg, &test_request(), true, &mut budget)
        .await
        .expect("流应建立");
    // 注入小上限：idle timeout 设得很长，确保报错只可能来自字节上限。
    let mut rx = LlmClient::spawn_stream_reader_with_limits(
        resp,
        "flood-model".into(),
        Duration::from_secs(30),
        max_buffer,
        max_line,
    );
    let mut last = None;
    while let Some(chunk) = rx.recv().await {
        let done = chunk.is_final;
        last = Some(chunk);
        if done {
            break;
        }
    }
    last.expect("必须发出终止片，调用方不能永久等待")
}

#[tokio::test]
async fn newline_free_flood_terminates_with_an_error_chunk() {
    let started = Instant::now();
    let chunk = flood_terminal_chunk(4096, 2048).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "必须立刻触顶报错，不能等 30s idle timeout：{:?}",
        started.elapsed()
    );
    let error = chunk.error.expect("无换行洪水必须报错");
    assert_eq!(
        chunk.error_class,
        Some(ProviderFailureClass::MalformedResponse)
    );
    assert!(error.contains("limit"), "错误信息应说明是上限问题: {error}");
}

#[tokio::test]
async fn production_limits_are_ordered_and_far_below_memory() {
    // 常量本身也要有锁：单行上限必须小于总 buffer，否则 LineOverflow 永不可达。
    assert!(MAX_STREAM_LINE_BYTES < MAX_STREAM_BUFFER_BYTES);
    assert_eq!(MAX_STREAM_BUFFER_BYTES, 32 * 1024 * 1024);
    assert_eq!(MAX_STREAM_LINE_BYTES, 16 * 1024 * 1024);
}

#[tokio::test]
async fn normal_stream_under_production_limits_is_untouched() {
    // 正常流（每事件都带换行）在生产上限下必须一路绿灯。
    // 2026-11-09 收尾：fixture 两处笔误修正 ——
    //   · 原文少一个 `]`（`"}}}}}}"` → `"tok0"}}}`，非法 JSON），parse 直接失败，
    //     根本测不到上限；补成合法事件体。
    //   · 按已验收语义「无 [DONE]/finish/usage 终态的流 = 未完成」（见
    //     `truncated_sse_stream_is_reported_as_incomplete`），正常流必须带
    //     终止标记；补 `data: [DONE]` 与真实 provider 形态一致。
    let mut events: Vec<Vec<u8>> = (0..400)
        .map(|i| {
            format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n")
                .into_bytes()
        })
        .collect();
    events.push(b"data: [DONE]\n\n".to_vec());
    let server =
        MockHttpServer::start_bytes(200, "text/event-stream", events, Duration::ZERO, None);
    let client = LlmClient::new(LlmConfig {
        base_url: server.base_url.clone(),
        api_key: "test-key".into(),
        ..LlmConfig::default()
    })
    .unwrap();
    let text = client
        .stream_to_string(test_request(), |_| {})
        .await
        .unwrap();
    assert!(text.contains("tok399"), "{text}");
}
