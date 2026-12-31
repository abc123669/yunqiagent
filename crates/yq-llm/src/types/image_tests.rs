use super::*;

/// 没有图片的消息，序列化产物与旧版逐字节相同（`content` 是字符串）。
#[test]
fn message_without_images_serializes_exactly_as_before() {
    let msg = ChatMessage::user("你好");
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"role": "user", "content": "你好"}),
        "空 images 不得改变请求体形态"
    );
    // 工具调用与配对 ID 的省略规则也不能变。
    let calls = ChatMessage::assistant_with_calls(
        "",
        vec![ChatToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCallPayload {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        }],
    );
    let value = serde_json::to_value(&calls).unwrap();
    assert_eq!(value["role"], "assistant");
    assert!(value.get("tool_call_id").is_none());
    assert!(value.get("reasoning_content").is_none());
    assert_eq!(value["tool_calls"][0]["id"], "c1");
}

/// 带图时 `content` 变成 OpenAI 的多模态数组：一段文字 + 每张图一段。
#[test]
fn message_with_images_uses_the_multimodal_array() {
    let msg =
        ChatMessage::user_with_images("看看这张", vec!["data:image/jpeg;base64,AAAA".to_string()]);
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(value["role"], "user");
    let parts = value["content"].as_array().expect("应是数组");
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0],
        serde_json::json!({"type": "text", "text": "看看这张"})
    );
    assert_eq!(
        parts[1],
        serde_json::json!({
            "type": "image_url",
            "image_url": {"url": "data:image/jpeg;base64,AAAA"}
        })
    );
}

/// 只发图（正文为空）时不留一个空的 text 段：有的网关会因此 400。
#[test]
fn image_only_message_has_no_empty_text_part() {
    let msg = ChatMessage::user_with_images("", vec!["data:image/png;base64,BBBB".to_string()]);
    let value = serde_json::to_value(&msg).unwrap();
    let parts = value["content"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["type"], "image_url");
}

/// 响应里的消息不带图；反序列化不能因为多/少字段就失败。
#[test]
fn responses_deserialize_without_images() {
    let msg: ChatMessage = serde_json::from_str(r#"{"role":"assistant","content":"好"}"#).unwrap();
    assert_eq!(msg.content, "好");
    assert!(msg.images.is_empty());
    // 推理模型的 content 为 null 时仍容忍。
    let msg: ChatMessage = serde_json::from_str(r#"{"role":"assistant","content":null}"#).unwrap();
    assert_eq!(msg.content, "");
}
