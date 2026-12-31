//! M1 black-box regression tests for `yq-llm` streaming trailing usage.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yq_llm::{ChatMessage, ChatRequest, LlmClient, LlmConfig};

async fn spawn_sse_server(sse_body: &'static str) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse_body}"
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    addr
}

fn test_request() -> ChatRequest {
    ChatRequest {
        model: "test-model".to_string(),
        messages: vec![ChatMessage::user("hello")],
        temperature: None,
        max_tokens: None,
        stream: Some(true),
        stream_options: None,
        tools: Vec::new(),
        tool_choice: None,
    }
}

#[tokio::test]
async fn streaming_captures_trailing_openai_usage_after_finish_reason() {
    let sse = concat!(
        "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"1\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5,\"total_tokens\":17,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
        "data: [DONE]\n\n"
    );
    let addr = spawn_sse_server(sse).await;
    let cfg = LlmConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: "test-key".to_string(),
        model: "test-model".to_string(),
        timeout_secs: 5,
        ..LlmConfig::default()
    };
    let client = LlmClient::new(cfg).unwrap();
    let mut rx = client.complete_stream(test_request()).await.unwrap();

    let mut text = String::new();
    let mut final_chunk = None;
    while let Some(chunk) = rx.recv().await {
        text.push_str(&chunk.text);
        if chunk.is_final {
            final_chunk = Some(chunk);
        }
    }

    assert_eq!(text, "hello world");
    let final_chunk = final_chunk.expect("expected final TokenChunk");
    assert!(
        final_chunk.error.is_none(),
        "unexpected error: {:?}",
        final_chunk.error
    );
    assert_eq!(final_chunk.finish_reason.as_deref(), Some("stop"));
    let usage = final_chunk.usage.expect("trailing usage must be preserved");
    assert_eq!(usage.prompt_tokens, 12);
    assert_eq!(usage.completion_tokens, 5);
    assert_eq!(usage.total_tokens, 17);
    assert_eq!(
        usage
            .prompt_tokens_details
            .as_ref()
            .map(|d| d.cached_tokens),
        Some(4)
    );
}

#[tokio::test]
async fn streaming_captures_trailing_usage_even_on_clean_eof_without_done() {
    let sse = concat!(
        "data: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"2\",\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":2,\"total_tokens\":10}}\n\n"
    );
    let addr = spawn_sse_server(sse).await;
    let cfg = LlmConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: "test-key".to_string(),
        model: "test-model".to_string(),
        timeout_secs: 5,
        ..LlmConfig::default()
    };
    let client = LlmClient::new(cfg).unwrap();
    let mut rx = client.complete_stream(test_request()).await.unwrap();

    let mut text = String::new();
    let mut final_chunk = None;
    while let Some(chunk) = rx.recv().await {
        text.push_str(&chunk.text);
        if chunk.is_final {
            final_chunk = Some(chunk);
        }
    }

    assert_eq!(text, "ok");
    let final_chunk = final_chunk.expect("expected final TokenChunk");
    assert!(
        final_chunk.error.is_none(),
        "unexpected error: {:?}",
        final_chunk.error
    );
    assert_eq!(final_chunk.finish_reason.as_deref(), Some("stop"));
    let usage = final_chunk.usage.expect("trailing usage must be preserved");
    assert_eq!(usage.total_tokens, 10);
}
