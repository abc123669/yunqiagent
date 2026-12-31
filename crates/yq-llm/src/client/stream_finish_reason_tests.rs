//! 缺陷 1：流式路径必须把 provider 的 `finish_reason` 交给调用方。
//!
//! 此前 `ev.is_final()` 分支不带 finish_reason 就 return，终止片丢失该信息，
//! agent 侧 `is_truncated` 在流式恒 false —— `length` 截断的半截工具调用
//! 被误判「格式错误」回灌重试提示，连撞 MAX_MALFORMED_ROUNDS。
use super::fallback_tests::{MockHttpServer, test_request};
use super::*;
use crate::config::LlmConfig;

/// 用 mock server 跑一条流，收集全部 TokenChunk。
///
/// 按 `\n` 切成 chunk 下发：这样**每个网络 chunk 都止于换行**，
/// 与真实 SSE 的碎片化程度无关，只测 finish_reason 的透传。
async fn collect_stream(body: &str) -> Vec<TokenChunk> {
    let chunks: Vec<String> = body.split_inclusive('\n').map(str::to_string).collect();
    let server = MockHttpServer::start_chunked(
        200,
        "text/event-stream",
        if chunks.is_empty() {
            vec![body.to_string()]
        } else {
            chunks
        },
        Duration::ZERO,
        None,
    );
    let client = LlmClient::new(LlmConfig {
        base_url: server.base_url.clone(),
        api_key: "test-key".into(),
        ..LlmConfig::default()
    })
    .unwrap();
    let mut rx = client
        .complete_stream(test_request())
        .await
        .expect("流应建立");
    let mut out = Vec::new();
    while let Some(chunk) = rx.recv().await {
        let is_final = chunk.is_final;
        out.push(chunk);
        if is_final {
            break;
        }
    }
    out
}

fn terminal(chunks: &[TokenChunk]) -> &TokenChunk {
    chunks.last().expect("必须有终止片")
}

#[tokio::test]
async fn length_finish_reason_survives_the_stream() {
    // 2026-10-11 事故的流式场景：max_tokens 腰斩工具调用。
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"前文\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"/a\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let chunks = collect_stream(body).await;
    let last = terminal(&chunks);
    assert!(last.is_final);
    assert!(last.error.is_none(), "{:?}", last.error);
    assert_eq!(
        last.finish_reason.as_deref(),
        Some("length"),
        "截断信号必须在终止片上可见"
    );
    // 半截参数原样带出，由上层按 finish_reason=length 判定截断而非格式错误
    assert_eq!(last.tool_calls[0].function.arguments, "{\"path\":\"/a");
}

#[tokio::test]
async fn tool_calls_and_stop_finish_reasons_survive_the_stream() {
    for (reason, body) in [
        (
            "tool_calls",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ),
        (
            "stop",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"正文\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ),
        (
            "content_filter",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        ),
    ] {
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert_eq!(last.finish_reason.as_deref(), Some(reason), "{reason}");
        assert!(last.error.is_none(), "{reason}: {:?}", last.error);
    }
}

#[tokio::test]
async fn done_only_stream_leaves_finish_reason_none() {
    // provider 只用 [DONE] 收尾（从不发 finish 片段）：None 表示「不知道」，
    // 绝不能伪造成 "stop" —— 否则截断永远不可见。
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"abc\"},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n",
    );
    let chunks = collect_stream(body).await;
    let last = terminal(&chunks);
    assert!(last.is_final);
    assert!(last.error.is_none());
    assert_eq!(
        last.finish_reason, None,
        "[DONE] 路径不该凭空造 finish_reason"
    );
}

#[tokio::test]
async fn delta_chunks_never_carry_finish_reason() {
    // 非终止片的 finish_reason 必须是 None（构造点填 None）。
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
    );
    let chunks = collect_stream(body).await;
    for chunk in &chunks[..chunks.len() - 1] {
        assert!(!chunk.is_final);
        assert_eq!(chunk.finish_reason, None);
    }
    assert_eq!(terminal(&chunks).finish_reason.as_deref(), Some("length"));
}

#[tokio::test]
async fn eof_terminal_keeps_none_finish_reason() {
    // 无 [DONE]、无 finish 片段，但 usage 终态收尾（成功路径）：finish_reason None。
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n",
    );
    let chunks = collect_stream(body).await;
    let last = terminal(&chunks);
    assert!(last.is_final);
    assert!(last.error.is_none(), "{:?}", last.error);
    assert!(last.usage.is_some());
    assert_eq!(last.finish_reason, None);
}

#[tokio::test]
async fn usage_terminal_event_after_finish_reason_is_not_lost() {
    // finish_reason 片先到、usage 片后到（部分网关形态）：
    // is_final 分支立即返回，usage 也随之带出。
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"z\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3}}\n\n",
    );
    let chunks = collect_stream(body).await;
    let last = terminal(&chunks);
    assert_eq!(last.finish_reason.as_deref(), Some("length"));
    assert_eq!(last.usage.as_ref().map(|u| u.completion_tokens), Some(3));
}
