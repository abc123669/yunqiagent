use super::*;

fn delta(index: u32, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> StreamToolCall {
    StreamToolCall {
        index,
        id: id.map(str::to_string),
        call_type: Some("function".to_string()),
        function: Some(StreamFunctionCall {
            name: name.map(str::to_string),
            arguments: args.map(str::to_string),
        }),
    }
}

#[test]
fn aggregates_incremental_arguments_by_index() {
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, Some("call_1"), Some("read"), Some(""))]);
    acc.push_delta(&[delta(0, None, None, Some("{\"path\":"))]);
    acc.push_delta(&[delta(0, None, None, Some("\"/tmp/x\"}"))]);
    acc.push_delta(&[delta(
        1,
        Some("call_2"),
        Some("bash"),
        Some("{\"cmd\":\"ls\"}"),
    )]);

    let calls = acc.finish();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].function.name, "read");
    assert_eq!(calls[0].function.arguments, "{\"path\":\"/tmp/x\"}");
    assert_eq!(calls[1].id, "call_2");
    assert_eq!(calls[1].function.arguments, "{\"cmd\":\"ls\"}");
}

#[test]
fn preserves_first_appearance_order_across_interleaved_indexes() {
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(1, Some("b"), Some("bash"), Some("{}"))]);
    acc.push_delta(&[delta(0, Some("a"), Some("read"), Some("{}"))]);
    let calls = acc.finish();
    assert_eq!(calls[0].id, "b");
    assert_eq!(calls[1].id, "a");
}

#[test]
fn empty_accumulator_finishes_empty() {
    let acc = ToolCallAccumulator::default();
    assert!(acc.is_empty());
    assert!(acc.finish().is_empty());
}

// ── 缺陷 5：缺失 id 的占位兜底 ─────────────────────────────

#[test]
fn missing_ids_get_non_empty_placeholders() {
    // 有的网关全程不下发 tool_calls[].id → 此前静默产出 id:""，
    // 下游 role=tool 结果消息无法配对，整轮工具循环空转。
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, None, Some("read"), Some("{\"path\":\"/a\"}"))]);
    acc.push_delta(&[delta(1, None, Some("bash"), Some("{\"cmd\":\"ls\"}"))]);

    let calls = acc.finish();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].id.is_empty(), "占位 id 不能为空");
    assert!(!calls[1].id.is_empty(), "占位 id 不能为空");
    assert_eq!(calls[0].id, "call_0");
    assert_eq!(calls[1].id, "call_1");
    // 参数原样保留
    assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
}

#[test]
fn empty_string_id_also_gets_placeholder() {
    // provider 下发 `"id":""` 与没下发等价。
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(3, Some(""), Some("read"), Some("{}"))]);
    let calls = acc.finish();
    assert_eq!(calls[0].id, "call_3");
}

#[test]
fn provided_ids_are_never_replaced() {
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, Some("call_real_9"), Some("read"), Some("{}"))]);
    let calls = acc.finish();
    assert_eq!(calls[0].id, "call_real_9");
}

// ── 缺陷 5：同 index 复用（多顶层对象拼接）的拆分 ──────────

#[test]
fn splits_two_objects_merged_under_one_index() {
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(
        0,
        Some("call_x"),
        Some("read"),
        Some("{\"path\":\"/a\"}"),
    )]);
    // 同一 index 上第二个完整调用（网关没换新 index）
    acc.push_delta(&[delta(0, None, None, Some("{\"path\":\"/b\"}"))]);

    let calls = acc.finish();
    assert_eq!(calls.len(), 2, "应拆成两个独立调用");
    assert_eq!(calls[0].id, "call_x");
    assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
    assert!(!calls[1].id.is_empty());
    assert_eq!(calls[1].function.arguments, "{\"path\":\"/b\"}");
    assert_eq!(calls[1].function.name, "read", "拆分保留函数名");
    // 两段参数各自必须是合法 JSON
    for call in &calls {
        assert!(serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok());
    }
}

#[test]
fn does_not_split_truncated_arguments() {
    // finish_reason=length 的真截断（括号没闭合）绝不能被拆成两个坏调用。
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, Some("c"), Some("read"), Some("{\"path\":\"/a"))]);
    let calls = acc.finish();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.arguments, "{\"path\":\"/a");
}

#[test]
fn does_not_split_object_with_braces_inside_strings() {
    // 字符串里带 { } 的合法参数不得被误拆。
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(
        0,
        Some("c"),
        Some("write"),
        Some("{\"content\":\"a{b}c{d}\",\"path\":\"/x\"}"),
    )]);
    let calls = acc.finish();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].function.arguments,
        "{\"content\":\"a{b}c{d}\",\"path\":\"/x\"}"
    );
}

#[test]
fn does_not_split_nested_single_object() {
    // 合法 JSON 一律 Clean（哪怕内部有很多对象）。
    let json = "{\"a\":{\"b\":{\"c\":1}},\"d\":[{\"e\":2},{\"f\":3}]}";
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, Some("c"), Some("x"), Some(json))]);
    let calls = acc.finish();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.arguments, json);
}

#[test]
fn split_respects_escaped_quotes_inside_strings() {
    // 第一个对象的字符串值里带转义引号 + 花括号：`{"p":"{\"}"}`。
    // 扫描器若在字符串里认 `}` 或把转义引号当结束符，切出来的片段就不是合法 JSON。
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, Some("c"), Some("read"), Some("{\"p\":\"\\\"}\"}"))]);
    acc.push_delta(&[delta(0, None, None, Some("{\"q\":1}"))]);

    let calls = acc.finish();
    assert_eq!(calls.len(), 2, "两个完整对象应各成一调用");
    assert_eq!(calls[0].function.arguments, "{\"p\":\"\\\"}\"}");
    assert_eq!(calls[1].function.arguments, "{\"q\":1}");
    for call in &calls {
        assert!(serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok());
    }
}

#[test]
fn split_ids_are_unique() {
    let mut acc = ToolCallAccumulator::default();
    acc.push_delta(&[delta(0, None, Some("read"), Some("{\"a\":1}"))]);
    acc.push_delta(&[delta(0, None, None, Some("{\"b\":2}"))]);
    acc.push_delta(&[delta(0, None, None, Some("{\"c\":3}"))]);
    let calls = acc.finish();
    assert_eq!(calls.len(), 3);
    let ids: std::collections::HashSet<&str> = calls.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids.len(), 3, "拆分出的 id 必须互不相同，否则配对会串号");
    for call in &calls {
        assert!(
            serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok(),
            "{}",
            call.function.arguments
        );
    }
}

#[test]
fn non_object_residue_is_left_alone() {
    // 片段之间夹了非空白文本 → 形态不可信，宁可不拆。
    assert!(matches!(
        split_merged_tool_arguments("{\"a\":1}garbage{\"b\":2}"),
        Split::Suspicious
    ));
    // 单个完整对象 + 尾巴垃圾（截断态）→ 不拆
    assert!(matches!(
        split_merged_tool_arguments("{\"a\":1}{\"b\":2"),
        Split::Suspicious
    ));
    // 合法 JSON → Clean
    assert!(matches!(
        split_merged_tool_arguments("{\"a\":1}"),
        Split::Clean
    ));
    // 空串 → Clean（provider 可能只发了名字没发参数）
    assert!(matches!(split_merged_tool_arguments(""), Split::Clean));
    // 空白分隔的两个对象 → 可拆
    assert!(matches!(
        split_merged_tool_arguments("{\"a\":1}  {\"b\":2}"),
        Split::Objects(_)
    ));
}
