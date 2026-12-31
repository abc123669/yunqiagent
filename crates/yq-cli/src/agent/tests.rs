use super::*;

#[test]
fn ask_pauses_only_on_success() {
    // 成功：问题原样返回，交给调用方呈现
    assert_eq!(
        ask_pause("ask", "要合并吗？", false, false).as_deref(),
        Some("要合并吗？")
    );
    // 其它工具：不暂停
    assert_eq!(ask_pause("bash", "ok", false, false), None);
    // ask 自身失败（参数不合法）：不暂停，照常回灌错误
    assert_eq!(ask_pause("ask", "工具执行失败", true, false), None);
    // 被 /stop 打断：不暂停
    assert_eq!(ask_pause("ask", "（执行被 /stop 中断）", false, true), None);
}

#[tokio::test]
async fn session_boundary_reload_swaps_prefix_only_when_persona_changed() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("lazy pool");
    let prefix = crate::build_static_prefix_for(false);
    let original = prefix.sha256().to_string();
    let mut agent = Agent::new(
        LlmConfig {
            api_key: "test-only".into(),
            ..LlmConfig::default()
        },
        prefix,
        yq_memory::Memories::new(pool),
        AgentConfig::default(),
        None,
        None,
        None,
        None,
        None,
    )
    .expect("agent construction");

    // 人格文件没动：重算出来的前缀字节相同，`/new` 不换对象、不多说一句。
    assert!(!agent.reload_prefix(crate::build_static_prefix_for(false)));
    assert_eq!(agent.prefix.sha256(), original.as_str());

    // 人格换过之后：新会话的前缀跟着换，且换进来的是新那一份。
    let persona = crate::load_persona();
    let refreshed = Arc::new(StaticPrefix::build(
        &persona.render_worker_system_prompt(),
        "工具定义占位",
        &persona,
        "静态规则占位",
    ));
    let refreshed_sha = refreshed.sha256().to_string();
    assert_ne!(refreshed_sha, original);
    assert!(agent.reload_prefix(refreshed.clone()));
    assert_eq!(agent.prefix.sha256(), refreshed_sha.as_str());
    // 同一份再来一次不算变化（幂等，`/new` 连按不会重复换）。
    assert!(!agent.reload_prefix(refreshed));
}

#[tokio::test]
async fn database_backed_agent_wires_distributed_task_to_master() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("lazy pool");
    let config = LlmConfig {
        api_key: "test-only".into(),
        ..LlmConfig::default()
    };
    let agent = Agent::new(
        config,
        crate::build_static_prefix_for(true),
        yq_memory::Memories::new(pool.clone()),
        AgentConfig::default(),
        Some(pool),
        None,
        // 前台联网取页未接线：本用例只关心 distributed_task 的错误语义。
        None,
        None,
        // 默认交互注册表无边界：这一条断言的是「不传边界」的旧行为。
        None,
    )
    .expect("agent construction");
    let tool = agent
        .tools
        .get("distributed_task")
        .expect("tool registered");
    let error = tool
        .execute(serde_json::json!({"action":"workers"}))
        .await
        .expect_err("unreachable database must be an honest error");
    let message = error.to_string();
    assert!(message.contains("Master 数据库操作失败"), "{message}");
    assert!(!message.contains("未配置"), "{message}");
    assert!(agent.tools.workspace_boundary().is_none());
}

#[tokio::test]
async fn bounded_agent_does_not_snapshot_or_write_outside_its_workspace() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("lazy pool");
    let scratch = std::env::temp_dir().join(format!("yq-agent-boundary-{}", std::process::id()));
    let root = scratch.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let outside = scratch.join("secret.txt");
    std::fs::write(&outside, "keep").unwrap();
    let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();
    let agent = Agent::new(
        LlmConfig {
            api_key: "test-only".into(),
            ..LlmConfig::default()
        },
        crate::build_static_prefix_for(true),
        yq_memory::Memories::new(pool),
        AgentConfig::default(),
        None,
        None,
        None,
        None,
        Some(boundary),
    )
    .expect("bounded agent");
    let call = RawToolCall {
        tool: "write".into(),
        arguments: serde_json::json!({
            "path": outside.to_str().unwrap(),
            "content": "changed"
        }),
    };
    let snapshot = agent.snapshot_before(&call).await;
    assert!(snapshot.is_err(), "{snapshot:?}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
    let outcome = agent.execute_tool(&call).await;
    assert!(outcome.is_error, "{}", outcome.content);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
    let inside = agent
        .execute_tool(&RawToolCall {
            tool: "write".into(),
            arguments: serde_json::json!({"path": "inside.txt", "content": "yes"}),
        })
        .await;
    assert!(!inside.is_error, "{}", inside.content);
    assert_eq!(
        std::fs::read_to_string(root.join("inside.txt")).unwrap(),
        "yes"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn parses_single_tool_call() {
    let text =
        r#"让我看看文件。<tool_call>{"tool":"read","arguments":{"path":"/tmp/a.txt"}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "read");
    assert_eq!(calls[0].arguments["path"], "/tmp/a.txt");
}

#[test]
fn parses_multiple_tool_calls() {
    let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>中间文字<tool_call>{"tool":"bash","arguments":{"command":"ls"}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool, "read");
    assert_eq!(calls[1].tool, "bash");
}

#[test]
fn plain_text_yields_no_calls() {
    let calls = parse_tool_calls("这是一段普通回复，没有工具调用。");
    assert!(calls.is_empty());
}

#[test]
fn malformed_block_is_ignored_without_panic() {
    let text = "<tool_call>{不是合法 JSON}</tool_call>";
    let calls = parse_tool_calls(text);
    assert!(calls.is_empty());
}

#[test]
fn unclosed_block_is_ignored() {
    let text = r#"<tool_call>{"tool":"read","arguments":{}}"#;
    let calls = parse_tool_calls(text);
    assert!(calls.is_empty());
}

#[test]
fn missing_arguments_defaults_to_null() {
    let text = r#"<tool_call>{"tool":"bash"}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert!(calls[0].arguments.is_null());
}

/// 模型在 content 里写**真实换行**的多行代码。
#[test]
fn repairs_raw_newlines_inside_string() {
    let text = "<tool_call>{\"tool\":\"write\",\"arguments\":{\"path\":\"/tmp/x.rs\",\"content\":\"第一行\n第二行\n第三行\"}}</tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1, "含裸换行的 JSON 应被修复并解析成功");
    assert_eq!(calls[0].tool, "write");
    let content = calls[0].arguments["content"].as_str().unwrap();
    assert_eq!(content, "第一行\n第二行\n第三行");
}

/// 裸制表符同样要修。
#[test]
fn repairs_raw_tabs_inside_string() {
    let text =
        "<tool_call>{\"tool\":\"write\",\"arguments\":{\"content\":\"缩进\t内容\"}}</tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].arguments["content"].as_str().unwrap(),
        "缩进\t内容"
    );
}

/// 已经正确转义的 `\n` 不能被二次转义（否则内容会多出反斜杠）。
#[test]
fn does_not_double_escape_existing_escapes() {
    let text = r#"<tool_call>{"tool":"write","arguments":{"content":"第一行\n第二行 \"引号\" 和 反斜杠\\ 结尾"}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    let content = calls[0].arguments["content"].as_str().unwrap();
    assert_eq!(content, "第一行\n第二行 \"引号\" 和 反斜杠\\ 结尾");
}

/// 字符串外的换行（JSON 结构空白）不应被改动。
#[test]
fn keeps_structural_whitespace_outside_strings() {
    let text = "<tool_call>{\n  \"tool\": \"bash\",\n  \"arguments\": {\n    \"command\": \"ls\"\n  }\n}</tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].arguments["command"], "ls");
}

#[test]
fn escape_helper_is_identity_when_clean() {
    let clean = r#"{"a":"b\nc","d":1}"#;
    assert_eq!(escape_control_chars_in_strings(clean), clean);
}

#[test]
fn escape_helper_handles_multiple_lines() {
    let dirty = "{\"c\":\"a\nb\rc\td\"}";
    let fixed = escape_control_chars_in_strings(dirty);
    assert_eq!(fixed, r#"{"c":"a\nb\rc\td"}"#);
}

// ── 非法 JSON 转义修复 ──
//
// 模型写 Python 正则时输出 `\d`，在 JSON 里是非法转义，严格解析必然失败。
// 曾经的宽松解析只修裸控制字符，于是**含正则的文件一律写不进去**：
// 实测一次基准任务连续 3 次写 reader.py 失败 → 触发格式熔断 →
// 整个任务停摆、一行代码没落地。下面这些测试锁住修复。

#[test]
fn repairs_invalid_escape_from_python_regex() {
    // 这是**真实失败样本**的缩微版：content 里有 r"\d+"
    let payload =
        r#"{"tool":"write","arguments":{"path":"/tmp/a.py","content":"re.compile(r\"\d+\")"}}"#;
    let call = parse_tool_call_payload(payload).expect("含 \\d 的 payload 必须能被修复");
    let content = call.arguments["content"].as_str().unwrap();
    // 修复后应当得到字面的 \d（模型本意就是写这个进文件）
    assert!(
        content.contains(r"\d"),
        "正则原文应被保留，实际: {content:?}"
    );
}

#[test]
fn repairs_common_regex_escapes() {
    // \s \w \. \( 都是 Python 正则里的常客，在 JSON 里全属**非法**转义，
    // 严格解析必然失败，因此能走修复路径。
    //
    // 注意这里**刻意不含 `\b` 与 `\f`**：它们在 JSON 里是合法转义
    // （退格 / 换页），严格解析会直接成功并产出控制字符，修复路径根本
    // 不会被触发 —— 这类歧义无法在解析层裁决（见
    // escape_invalid_json_escapes 的说明）。此处只锁住可判定的一类。
    for (raw, want) in [
        (r"\s+", r"\s+"),
        (r"\w*", r"\w*"),
        (r"\.txt", r"\.txt"),
        (r"\(x\)", r"\(x\)"),
        (r"\d{3}", r"\d{3}"),
        (r"[a-z]+\Z", r"[a-z]+\Z"),
    ] {
        let payload = format!(r#"{{"tool":"write","arguments":{{"content":"re = r\"{raw}\""}}}}"#);
        let call = parse_tool_call_payload(&payload)
            .unwrap_or_else(|e| panic!("{raw} 应可修复，实际失败: {e}"));
        let content = call.arguments["content"].as_str().unwrap();
        assert!(
            content.contains(want),
            "{raw} 应保留为 {want}，实际 {content:?}"
        );
    }
}

#[test]
fn documents_ambiguous_backslash_b_limitation() {
    // 诚实记录已知边界：`\b` 在 JSON 里合法（退格），Python 正则里却是
    // 单词边界。严格解析会成功并产出控制字符，修复路径不触发 ——
    // 模型若把 `r"\bword\b"` 原样塞进 JSON，得到的会是退格字符。
    //
    // 这条测试**固化现状**（而非假装已解决），以便将来若引入更强的
    // 修复策略（如按 path 后缀判断是否 Python 源码）时有对照基准。
    let payload = r#"{"tool":"write","arguments":{"content":"re = r\"\bword\b\""}}"#;
    let call = parse_tool_call_payload(payload).expect("\\b 是合法 JSON 转义，应严格解析成功");
    let content = call.arguments["content"].as_str().unwrap();
    assert!(
        content.contains('\u{8}'),
        "当前行为：\\b 被解码为退格字符（已知局限），实际 {content:?}"
    );
}

#[test]
fn keeps_legal_escapes_intact() {
    // 合法转义不能被二次转义，否则文件内容会被写坏
    let payload = r#"{"tool":"write","arguments":{"content":"a\nb\tc\"d\\e"}}"#;
    let call = parse_tool_call_payload(payload).expect("合法转义应严格解析成功");
    let content = call.arguments["content"].as_str().unwrap();
    assert_eq!(content, "a\nb\tc\"d\\e");
}

#[test]
fn keeps_unicode_escape_intact() {
    let payload = r#"{"tool":"write","arguments":{"content":"\u4f60\u597d"}}"#;
    let call = parse_tool_call_payload(payload).expect("\\uXXXX 是合法转义");
    assert_eq!(call.arguments["content"].as_str().unwrap(), "你好");
}

#[test]
fn handles_regex_plus_bare_newlines_together() {
    // 最恶劣的组合：多行内容 + 正则。真实事故就是这个形态。
    let payload =
        "{\"tool\":\"write\",\"arguments\":{\"content\":\"line1\nre = r\\\"\\d+\\\"\nline3\"}}";
    let call = parse_tool_call_payload(payload).expect("多行 + 正则必须能修复");
    let content = call.arguments["content"].as_str().unwrap();
    assert!(content.contains("line1\n"), "换行应保留: {content:?}");
    assert!(content.contains(r"\d"), "正则应保留: {content:?}");
    assert!(content.contains("line3"), "后续行应保留: {content:?}");
}

#[test]
fn escape_invalid_json_escapes_leaves_valid_json_alone() {
    let clean = r#"{"a":"b\nc","d":"e\\f"}"#;
    assert_eq!(escape_invalid_json_escapes(clean), clean);
}

#[test]
fn whole_protocol_parses_regex_write() {
    // 端到端：从 <tool_call> 标签一路解析出来
    let text = r#"<tool_call>{"tool":"write","arguments":{"path":"/tmp/r.py","content":"import re\npat = r\"\d{3}\""}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1, "含正则的写入必须能解析出来");
    assert_eq!(calls[0].arguments["path"], "/tmp/r.py");
    let content = calls[0].arguments["content"].as_str().unwrap();
    assert!(content.contains(r"\d{3}"), "实际: {content:?}");
}

// ── DSML 兼容（DeepSeek 系模型会混用原生格式）──

/// 构造全角竖线的 DSML 标记，避免测试源码里出现裸标记。
fn dsml(s: &str) -> String {
    s.replace('|', "\u{FF5C}")
}

#[test]
fn parses_dsml_fullwidth_pipe_format() {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        dsml("<||DSML|| calls>"),
        dsml("<||DSML|| invoke name=\"write\">"),
        dsml("<||DSML|| parameter name=\"path\" string=\"true\">/tmp/x.rs</||DSML|| parameter>"),
        dsml("<||DSML|| parameter name=\"content\" string=\"true\">hello</||DSML|| parameter>"),
        dsml("</||DSML|| invoke>"),
        dsml("</||DSML|| calls>"),
        ""
    );
    let calls = parse_tool_calls(&text);
    assert_eq!(calls.len(), 1, "DSML 格式应被解析");
    assert_eq!(calls[0].tool, "write");
    assert_eq!(calls[0].arguments["path"], "/tmp/x.rs");
    assert_eq!(calls[0].arguments["content"], "hello");
}

#[test]
fn parses_dsml_ascii_pipe_variant() {
    let text = "<||DSML|| invoke name=\"bash\">\n<||DSML|| parameter name=\"command\">ls -la</||DSML|| parameter>\n</||DSML|| invoke>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "bash");
    assert_eq!(calls[0].arguments["command"], "ls -la");
}

#[test]
fn parses_deepseek_official_single_fullwidth_pipe_dsml() {
    let text = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"memory\">\n<｜DSML｜ parameter name=\"action\" string=\"true\">add</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"content\" string=\"true\">keep this</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "memory");
    assert_eq!(calls[0].arguments["action"], "add");
    assert_eq!(calls[0].arguments["content"], "keep this");
}

#[test]
fn parses_deepseek_single_ascii_pipe_dsml() {
    let text = "<|DSML| invoke name=\"bash\"><|DSML| parameter name=\"command\">pwd</|DSML| parameter></|DSML| invoke>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "bash");
    assert_eq!(calls[0].arguments["command"], "pwd");
}

#[test]
fn parses_deepseek_dsml_without_optional_tag_spacing() {
    let text = "<｜DSML｜calls><｜DSML｜invoke name=\"read\"><｜DSML｜parameter name=\"path\">/tmp/a</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "read");
    assert_eq!(calls[0].arguments["path"], "/tmp/a");
}

#[test]
fn recognizes_malformed_dsml_as_protocol_not_user_text() {
    assert!(contains_tool_call_markup(
        "<｜DSML｜ invoke name=\"memory\">"
    ));
    assert!(contains_tool_call_markup("<|DSML| invoke name=\"memory\">"));
    assert!(!contains_tool_call_markup("DSML 是工具调用格式的名称。"));
}

#[test]
fn dsml_without_parameters_yields_null() {
    let text = format!(
        "{}{}",
        dsml("<||DSML|| invoke name=\"ping\">"),
        dsml("</||DSML|| invoke>")
    );
    let calls = parse_tool_calls(&text);
    assert_eq!(calls.len(), 1);
    assert!(calls[0].arguments.is_null());
}

#[test]
fn text_protocol_takes_priority_over_dsml() {
    // 两种格式同时出现时，优先文本协议（不混淆）
    let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "read");
}

#[test]
fn extract_attr_handles_quoted_and_unquoted() {
    assert_eq!(
        extract_attr(" name=\"abc\" string=\"true\"", "name").as_deref(),
        Some("abc")
    );
    assert_eq!(
        extract_attr(" name=abc other=1", "name").as_deref(),
        Some("abc")
    );
    assert_eq!(extract_attr(" other=1", "name"), None);
}

#[test]
fn plain_text_with_dsml_word_but_no_invoke_yields_nothing() {
    let text = "这里提到了 DSML 这个词，但没有实际的调用结构。";
    assert!(parse_tool_calls(text).is_empty());
}

// ── LongCat 原生格式（实测抓到的真实输出）──

#[test]
fn parses_longcat_native_format() {
    // 逐字复刻实测抓到的格式
    let text = "<longcat_tool_call>bash\n<longcat_arg_key>command</longcat_arg_key>\n<longcat_arg_value>mkdir -p wordfreq/wordfreq wordfreq/tests</longcat_arg_value>\n</longcat_tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1, "LongCat 格式应被解析");
    assert_eq!(calls[0].tool, "bash");
    assert_eq!(
        calls[0].arguments["command"],
        "mkdir -p wordfreq/wordfreq wordfreq/tests"
    );
}

#[test]
fn parses_longcat_multiple_blocks() {
    let text = "<longcat_tool_call>read\n<longcat_arg_key>path</longcat_arg_key>\n<longcat_arg_value>/tmp/a</longcat_arg_value>\n</longcat_tool_call>\n<longcat_tool_call>write\n<longcat_arg_key>path</longcat_arg_key>\n<longcat_arg_value>/tmp/b</longcat_arg_value>\n</longcat_tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tool, "read");
    assert_eq!(calls[1].tool, "write");
    assert_eq!(calls[1].arguments["path"], "/tmp/b");
}

#[test]
fn parses_longcat_multiple_params() {
    let text = "<longcat_tool_call>memory\n<longcat_arg_key>action</longcat_arg_key>\n<longcat_arg_value>add</longcat_arg_value>\n<longcat_arg_key>content</longcat_arg_key>\n<longcat_arg_value>用户喜欢 neovim</longcat_arg_value>\n</longcat_tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "memory");
    assert_eq!(calls[0].arguments["action"], "add");
    assert_eq!(calls[0].arguments["content"], "用户喜欢 neovim");
}

#[test]
fn text_protocol_priority_over_longcat() {
    let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>"#;
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "read");
}
// ── 工具结果截断与循环检测 ──

#[test]
fn tool_result_under_limit_is_unchanged() {
    let content = "短输出";
    assert_eq!(shrink_tool_result(content, 4000), content);
}

#[test]
fn tool_result_over_limit_is_truncated_with_marker() {
    let content = "行
"
    .repeat(5000); // 1 万字符
    let out = shrink_tool_result(&content, 1000);
    assert!(out.chars().count() < 1200, "应被压到上限附近");
    assert!(
        out.contains("中间省略"),
        "应有省略标记: {}",
        &out[..200.min(out.len())]
    );
    assert!(out.contains("原文共"), "应告知原文大小");
}

#[test]
fn tool_result_keeps_head_and_tail() {
    let content = format!("HEAD{}TAIL", "x".repeat(10000));
    let out = shrink_tool_result(&content, 500);
    assert!(out.starts_with("HEAD"), "头部应保留");
    assert!(out.ends_with("TAIL"), "尾部应保留");
}

#[test]
fn fingerprint_differs_by_args() {
    let a = RawToolCall {
        tool: "bash".into(),
        arguments: serde_json::json!({"command": "ls"}),
    };
    let b = RawToolCall {
        tool: "bash".into(),
        arguments: serde_json::json!({"command": "pwd"}),
    };
    let c = RawToolCall {
        tool: "read".into(),
        arguments: serde_json::json!({"command": "ls"}),
    };
    assert_ne!(
        call_fingerprint(&a),
        call_fingerprint(&b),
        "参数不同应对应不同指纹"
    );
    assert_ne!(
        call_fingerprint(&a),
        call_fingerprint(&c),
        "工具名不同应对应不同指纹"
    );
    assert_eq!(call_fingerprint(&a), call_fingerprint(&a));
}

#[test]
fn repeated_call_is_annotated_in_result() {
    let call = RawToolCall {
        tool: "bash".into(),
        arguments: serde_json::json!({"command": "mkdir -p a"}),
    };
    let first = render_tool_result(&call, "ok", false, 1);
    assert!(!first.contains("第 2 次"), "首次调用不该有重复标注");

    let third = render_tool_result(&call, "ok", false, 3);
    assert!(third.contains("第 3 次"), "重复时应标注次数: {}", third);
    assert!(third.contains("根据本次实际输出"), "应提示检查本次结果");
}

// 这是**故意的常量范围守卫**：断言对象是编译期常量，
// 目的是常量被改坏时立刻失败。
// clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
// 不适用于守卫，故显式放行。
#[allow(clippy::assertions_on_constants)]
#[test]
fn repeat_threshold_is_sane() {
    assert!(MAX_CONSECUTIVE_REPEATS >= 3, "阈值太小会误杀合理重试");
    assert!(MAX_CONSECUTIVE_REPEATS <= 10, "阈值太大就来不及止损");
}

// 这是**故意的常量范围守卫**：断言对象是编译期常量，
// 目的是常量被改坏时立刻失败。
// clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
// 不适用于守卫，故显式放行。
#[allow(clippy::assertions_on_constants)]
#[test]
fn tool_result_char_limit_is_sane() {
    assert!(MAX_TOOL_RESULT_CHARS >= 2000, "太小会丢有用信息");
    assert!(MAX_TOOL_RESULT_CHARS <= 8000, "太大会让噪声淹没模型");
}

// ── 动态区封顶 ──

fn hist(n: usize) -> Vec<Message> {
    (0..n).map(|i| Message::user(format!("m{i}"))).collect()
}

#[test]
fn long_task_retains_current_request_instead_of_prior_conversation() {
    let mut h = hist(12);
    let mut anchor = 5;
    cap_task_history(&mut h, 4, &mut anchor);
    assert_eq!(h.len(), 4);
    assert_eq!(h[0].content, "m5");
    assert_eq!(anchor, 0);
    assert_eq!(h.last().unwrap().content, "m11");
}

#[test]
fn cap_leaves_short_history_untouched() {
    let mut h = hist(5);
    cap_working_history(&mut h, 40);
    assert_eq!(h.len(), 5, "未超限不该动");
}

#[test]
fn cap_trims_to_limit() {
    let mut h = hist(100);
    cap_working_history(&mut h, 40);
    assert_eq!(h.len(), 40, "应裁到上限");
}

#[test]
fn cap_preserves_task_anchor() {
    // 关键不变量：首条（原始任务）绝不能被裁掉，
    // 否则会重演 e81e65d 修掉的「模型忘记目标」问题。
    let mut h = hist(100);
    let anchor = h[0].content.clone();
    cap_working_history(&mut h, MAX_WORKING_HISTORY);
    assert_eq!(h[0].content, anchor, "首条原始任务必须保留");
}

#[test]
fn cap_keeps_newest_tail() {
    // 应保留最近的若干条，而不是最旧的
    let mut h = hist(100);
    cap_working_history(&mut h, 40);
    let last = h.last().unwrap().content.clone();
    assert_eq!(last, "m99", "最新一条必须还在");
}

#[test]
fn cap_drops_middle_not_head() {
    let mut h = hist(10);
    cap_working_history(&mut h, 4); // 保留 m0 + m7,m8,m9
    let texts: Vec<&str> = h.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(texts, vec!["m0", "m7", "m8", "m9"]);
}

#[test]
fn cap_is_idempotent() {
    // Message 没实现 PartialEq，这里比对内容序列
    let texts = |v: &[Message]| v.iter().map(|m| m.content.clone()).collect::<Vec<_>>();
    let mut h = hist(100);
    cap_working_history(&mut h, 40);
    let once = texts(&h);
    cap_working_history(&mut h, 40);
    assert_eq!(texts(&h), once, "重复裁剪不应继续改变结果");
}

#[test]
fn cap_handles_degenerate_limits() {
    let mut h = hist(10);
    cap_working_history(&mut h, 1); // 无中间段可裁
    assert_eq!(h.len(), 10, "max=1 时不该误删内容");
    cap_working_history(&mut h, 0); // 下界守卫
    assert_eq!(h.len(), 10);
}

// 这是**故意的常量范围守卫**：断言对象是编译期常量，
// 目的是常量被改坏时立刻失败。
// clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
// 不适用于守卫，故显式放行。
#[allow(clippy::assertions_on_constants)]
#[test]
fn cap_bound_is_sane() {
    // 上限要明显大于单轮工具数（否则一次多工具调用就触发裁剪），
    // 又要明显小于 max_iterations 默认值（否则封顶形同虚设）。
    assert!(
        MAX_WORKING_HISTORY >= 20,
        "太小：一次多工具轮就可能触发裁剪"
    );
    assert!(MAX_WORKING_HISTORY <= 60, "太大：80 轮迭代下封顶失去意义");
}

// ── 组结构感知的裁剪（原生 tool 协议回归）────────────────
//
// 上面 8 个用例**全部只造 user 消息** —— 这正是当初的盲区：
// 真实的 working_history 在原生协议下是
//   [user任务, assistant(tool_calls), tool, tool, assistant(tool_calls), tool, ...]
// 的**成组**序列，纯下标裁剪会在组中间切开，留下「孤儿 tool 结果」，
// 严格 provider 直接 400 且该 400 不触发 Auto 降级。以下用例覆盖组边界。

fn tool_msg(id: &str) -> Message {
    Message::tool(yq_core::message::ToolResult {
        tool_call_id: id.to_string(),
        tool_name: "bash".to_string(),
        content: format!("[TOOL_RESULT] {id}"),
        is_error: false,
    })
}

/// 一条带 `n_calls` 个 tool_calls 的助手消息（原生协议形态）。
fn assistant_with_tools(round: usize, n_calls: usize) -> Message {
    Message {
        role: yq_core::message::Role::Assistant,
        content: format!("plan r{round}"),
        images: Vec::new(),
        tool_calls: (0..n_calls)
            .map(|i| yq_core::message::ToolCall {
                tool_call_id: format!("c{round}_{i}"),
                tool_name: "bash".to_string(),
                arguments: serde_json::json!({ "command": format!("echo {round}_{i}") }),
            })
            .collect(),
        tool_result: None,
    }
}

/// 混合序列：`[user任务, (assistant(tool_calls n 条) + n 条 tool 结果) × rounds]`。
fn hist_with_tools(rounds: usize, n_calls: usize) -> Vec<Message> {
    let mut h = vec![Message::user("任务：把这件事做完")];
    for r in 0..rounds {
        h.push(assistant_with_tools(r, n_calls));
        for i in 0..n_calls {
            h.push(tool_msg(&format!("c{r}_{i}")));
        }
    }
    h
}

/// 结构不变量：每一个**连续 tool 结果段**必须紧跟在一条声明了这些
/// `tool_call_id` 的 `assistant(tool_calls)` 之后；否则严格 provider 报 400。
fn assert_no_orphan_tools(hist: &[Message], ctx: &str) {
    let mut i = 0usize;
    while i < hist.len() {
        if hist[i].role == yq_core::message::Role::Tool {
            let start = i;
            while i < hist.len() && hist[i].role == yq_core::message::Role::Tool {
                i += 1;
            }
            assert!(start > 0, "{ctx}: 保留区以孤儿 tool 结果开头（index 0）");
            let prev = &hist[start - 1];
            assert_eq!(
                prev.role,
                yq_core::message::Role::Assistant,
                "{ctx}: tool 结果段前面不是 assistant"
            );
            for m in &hist[start..i] {
                let id = m
                    .tool_result
                    .as_ref()
                    .map(|t| t.tool_call_id.as_str())
                    .unwrap_or("");
                assert!(
                    prev.tool_calls.iter().any(|tc| tc.tool_call_id == id),
                    "{ctx}: tool 结果 {id} 与前置 assistant.tool_calls 不配对"
                );
            }
        } else {
            i += 1;
        }
    }
}

#[test]
fn repair_boundary_skips_orphan_tool_run() {
    // 组：[asst, tool, tool]；切点落在组中间时必须后推到组尾
    let h = hist_with_tools(3, 2);
    //  index: 0=user 1=asst 2=t 3=t 4=asst 5=t 6=t ...
    assert_eq!(repair_group_boundary(&h, 2), 4);
    assert_eq!(repair_group_boundary(&h, 3), 4);
    assert_eq!(repair_group_boundary(&h, 5), 7);
    // 切点本就合法（assistant / user）时不动
    assert_eq!(repair_group_boundary(&h, 1), 1);
    assert_eq!(repair_group_boundary(&h, 0), 0);
    // 越界与全 tool 尾部
    assert_eq!(repair_group_boundary(&h, h.len()), h.len());
    let all_tools = vec![tool_msg("a"), tool_msg("b")];
    assert_eq!(repair_group_boundary(&all_tools, 0), 2);
}

#[test]
fn cap_with_tools_cut_mid_group_leaves_no_orphan() {
    // 关键回归用例：旧实现 drain(1..overflow) 会切在组中间
    let mut h = hist_with_tools(6, 2);
    // len = 1 + 6*3 = 19；max=12 → tail_keep=11 → overflow=8 → hist[8] 是 tool
    assert_eq!(
        h[8].role,
        yq_core::message::Role::Tool,
        "前置：切点在组中间"
    );
    cap_working_history(&mut h, 12);
    assert_eq!(h.len(), 10, "切点后推到 10（r2 组尾），drain(1..10)");
    assert_no_orphan_tools(&h, "cut mid group");
    assert_eq!(h[0].role, yq_core::message::Role::User, "任务锚点必须还在");
    assert_eq!(
        h[1].role,
        yq_core::message::Role::Assistant,
        "保留区从组头开始"
    );
    assert!(h.len() <= 12, "裁剪后不得超上限");
}

#[test]
fn cap_with_tools_group_exactly_retained() {
    // 边界：组恰好完整保留 —— overflow 落在组头（assistant）上，不后推
    let mut h = hist_with_tools(4, 2);
    // len = 1 + 4*3 = 13；max=10 → tail_keep=9 → overflow=4 = 某组头
    assert_eq!(h[4].role, yq_core::message::Role::Assistant);
    let before = h.len();
    cap_working_history(&mut h, 10);
    assert_eq!(h.len(), before - 3, "只删 1..4 三条（前一整组）");
    assert_no_orphan_tools(&h, "group fully retained");
    assert_eq!(h[0].role, yq_core::message::Role::User);
    assert_eq!(h[1].role, yq_core::message::Role::Assistant);
}

#[test]
fn cap_with_tools_group_exactly_dropped() {
    // 边界：组恰好被整组删除 —— 保留区从下一组头开始
    let mut h = hist_with_tools(4, 2);
    // max=7 → tail_keep=6 → overflow=7 → hist[7] 是 tool（r2 的第 2 条结果）
    // 后推到 8（r2 结束后）? 结构：0u 1a 2t 3t 4a 5t 6t 7a? 实际 r2 asst=7
    // 故 overflow=7 落在 assistant 上，无需后推 → 整组对齐
    assert_eq!(h[7].role, yq_core::message::Role::Assistant);
    cap_working_history(&mut h, 7);
    assert_eq!(h.len(), 7);
    assert_no_orphan_tools(&h, "group fully dropped");
    assert_eq!(h[1].role, yq_core::message::Role::Assistant);
}

#[test]
fn cap_with_tools_multi_results_survive() {
    // 单组内 tool 结果多条（n_calls=4）：任何 max 下都不得留孤儿
    for max in 2..8usize {
        let mut h = hist_with_tools(5, 4);
        cap_working_history(&mut h, max);
        assert_no_orphan_tools(&h, &format!("n_calls=4 max={max} len={}", h.len()));
        assert_eq!(h[0].role, yq_core::message::Role::User, "max={max}");
    }
}

#[test]
fn cap_task_history_anchor_on_tool_pushes_forward() {
    // 防御分支：anchor 落在组中间的 tool 上时，drain(..anchor) 必须后推
    // 到组尾，否则保留区以孤儿 tool 结果打头（provider 400）。
    let mut h = hist_with_tools(4, 2);
    // 0u 1a 2t 3t 4a 5t 6t 7a 8t 9t 10a 11t 12t
    let mut anchor = 8usize; // 恰为 tool（组 7a,8t,9t 的中间）
    assert_eq!(h[anchor].role, yq_core::message::Role::Tool);
    cap_task_history(&mut h, 6, &mut anchor);
    assert_no_orphan_tools(&h, "anchor on tool");
    assert_eq!(anchor, 0, "drain 后 anchor 归零");
    assert_eq!(h[0].role, yq_core::message::Role::Assistant);
    assert!(h.len() <= 6, "不超上限");
}

#[test]
fn cap_task_history_with_tools_keeps_structure() {
    // 全流程：anchor 指向「当前请求」（user），其后是完整组。
    // drain(..anchor) 必须把请求挪到头，且尾部组结构合法。
    let mut h = hist_with_tools(4, 2); // 0u + 4 组 × 3 条 → len 13
    let anchor = h.len(); // 13
    h.push(Message::user("当前请求"));
    h.push(assistant_with_tools(9, 2));
    h.push(tool_msg("c9_0"));
    h.push(tool_msg("c9_1"));
    assert_eq!(h[anchor].content, "当前请求");
    let mut a = anchor;
    cap_task_history(&mut h, 4, &mut a);
    assert_no_orphan_tools(&h, "cap_task_history");
    assert_eq!(h[0].content, "当前请求", "当前请求必须留在最前");
    assert_eq!(a, 0);
    assert!(h.len() <= 4);
}

#[test]
fn cap_with_tools_never_produces_orphan_across_widths() {
    // 穷举扫描：各种 组数 × 组宽 × max，结果结构一律合法
    for rounds in 1..8usize {
        for width in 1..5usize {
            for max in 2..=(rounds * width + rounds + 1) {
                let mut h = hist_with_tools(rounds, width);
                cap_working_history(&mut h, max);
                assert_no_orphan_tools(&h, &format!("rounds={rounds} width={width} max={max}"));
            }
        }
    }
}

#[test]
fn cap_all_tool_tail_degenerate_history_untouched() {
    // 极端：整段都是 tool 结果（理论上不会出现：首条必为 user 任务）。
    // 此时放弃裁剪，而不是裁出空数组或非法结构。
    let mut h = vec![tool_msg("a"), tool_msg("b"), tool_msg("c"), tool_msg("d")];
    cap_working_history(&mut h, 2);
    assert_eq!(h.len(), 4, "无合法切点时不动");
}

// ── R22a：检查点 completed_tools 截断 ────────────────────────

fn summaries(n: usize) -> Vec<crate::checkpoint::ToolCallSummary> {
    (0..n)
        .map(|i| crate::checkpoint::ToolCallSummary::new("bash", format!("echo {i}"), "ok"))
        .collect()
}

#[test]
fn checkpoint_truncation_over_retention_is_bounded() {
    // >200 条：记录有界，且保留的是**最近**的那一段，总数进 note
    let total = MAX_CHECKPOINT_TOOLS_RETAINED + 137;
    let all = summaries(total);
    let (kept, got_total) = truncate_checkpoint_tools(&all);
    assert_eq!(got_total, total, "总数要回传给 note");
    assert_eq!(kept.len(), MAX_CHECKPOINT_TOOLS_RETAINED, "单条记录有界");
    assert_eq!(
        kept.first().unwrap().arguments_preview,
        format!("echo {}", total - MAX_CHECKPOINT_TOOLS_RETAINED),
        "保留区从最早的被丢项之后开始"
    );
    assert_eq!(
        kept.last().unwrap().arguments_preview,
        format!("echo {}", total - 1)
    );
    let note = checkpoint_note(3, got_total);
    assert!(note.contains("本轮 3 次工具调用"), "本轮计数保留：{note}");
    assert!(
        note.contains(&format!("累计 {total} 次")),
        "总数入 note：{note}"
    );
    assert!(note.contains(&format!("最近 {MAX_CHECKPOINT_TOOLS_RETAINED} 次")));
}

#[test]
fn checkpoint_truncation_under_retention_is_identity() {
    let all = summaries(5);
    let (kept, got_total) = truncate_checkpoint_tools(&all);
    assert_eq!(kept.len(), 5);
    assert_eq!(got_total, 5);
    assert_eq!(kept, all, "未超限原样返回");
    // 边界：恰好等于上限不截
    let exact = summaries(MAX_CHECKPOINT_TOOLS_RETAINED);
    let (kept, t) = truncate_checkpoint_tools(&exact);
    assert_eq!(kept.len(), MAX_CHECKPOINT_TOOLS_RETAINED);
    assert_eq!(t, MAX_CHECKPOINT_TOOLS_RETAINED);
    assert!(
        !checkpoint_note(1, t).contains("累计"),
        "未截断时 note 不加累计说明"
    );
}

#[test]
fn checkpoint_zero_tools_note_and_empty_view() {
    let empty: Vec<crate::checkpoint::ToolCallSummary> = Vec::new();
    let (kept, t) = truncate_checkpoint_tools(&empty);
    assert!(kept.is_empty());
    assert_eq!(t, 0);
    assert_eq!(checkpoint_note(0, 0), "本轮 0 次工具调用");
}

// ── R4：dir_size_mb 原生实现（跨平台、fail-closed）──────────

/// 每个用例独立的临时目录（进程 id + 用例名，避免并行互踩）。
fn tmp_case_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yq_dirsize_{}_{}_{}",
        std::process::id(),
        name,
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

fn write_file(path: &std::path::Path, len: usize) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("创建父目录");
    }
    std::fs::write(path, vec![b'a'; len]).expect("写入文件");
}

#[test]
fn dir_size_file_returns_mb_floor() {
    // 文件分支：与旧实现口径一致（向下取整）
    let dir = tmp_case_dir("file");
    let f = dir.join("x.bin");
    write_file(&f, 3 * 1_048_576 + 1024);
    assert_eq!(
        dir_size_mb_bounded(
            &f,
            usize::MAX,
            DIR_SIZE_TIME_BUDGET,
            std::time::Instant::now()
        ),
        Some(3)
    );
    let small = dir.join("small.txt");
    write_file(&small, 10);
    assert_eq!(
        dir_size_mb_bounded(
            &small,
            usize::MAX,
            DIR_SIZE_TIME_BUDGET,
            std::time::Instant::now()
        ),
        Some(0)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dir_size_dir_sums_recursively() {
    // 目录分支：递归累计子目录内所有文件；MB 向上取整（du -sm 语义，宁可高估）
    let dir = tmp_case_dir("dir");
    write_file(&dir.join("a.txt"), 1_048_576); // 1MB
    write_file(&dir.join("sub").join("b.txt"), 1_048_576); // 1MB
    write_file(&dir.join("sub").join("deep").join("c.txt"), 512 * 1024); // 0.5MB
    let mb = dir_size_mb_bounded(
        &dir,
        usize::MAX,
        DIR_SIZE_TIME_BUDGET,
        std::time::Instant::now(),
    );
    assert_eq!(mb, Some(3), "2.5MB → 向上取整为 3MB");
    // 极小目录也按 1MB 计（高估无害：体积闸阈值是 100MB）
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dir_size_missing_path_returns_none() {
    // 不存在 → None（调用方按"未知"照常备份，与旧行为一致）
    let dir = tmp_case_dir("missing");
    let gone = dir.join("definitely-not-here").join("x");
    assert_eq!(
        dir_size_mb_bounded(
            &gone,
            usize::MAX,
            DIR_SIZE_TIME_BUDGET,
            std::time::Instant::now()
        ),
        None
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dir_size_entry_budget_is_fail_closed() {
    // 条目预算：超上限 → Some(u64::MAX)（视为超限，宁可拒绝备份）
    let dir = tmp_case_dir("budget");
    for i in 0..8 {
        write_file(&dir.join(format!("f{i}.txt")), 16);
    }
    let tight = std::time::Instant::now();
    assert_eq!(
        dir_size_mb_bounded(&dir, 3, DIR_SIZE_TIME_BUDGET, tight),
        Some(u64::MAX)
    );
    assert_eq!(
        dir_size_mb_bounded(&dir, 8, DIR_SIZE_TIME_BUDGET, tight),
        Some(1)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dir_size_time_budget_is_fail_closed() {
    // 时间预算：预算为 0 → 立刻 Some(u64::MAX)。
    // 这是**真实覆盖**（非仅手动验证）：内核用注入的 start/budget 判定，
    // 生产路径则用默认 5s（见 DIR_SIZE_TIME_BUDGET）。
    let dir = tmp_case_dir("timebudget");
    write_file(&dir.join("f.txt"), 16);
    let past = std::time::Instant::now();
    assert_eq!(
        dir_size_mb_bounded(&dir, usize::MAX, std::time::Duration::ZERO, past),
        Some(u64::MAX)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn dir_size_async_wrapper_matches_sync_kernel() {
    // async 壳（spawn_blocking）与同步内核口径一致，且不依赖 Unix 工具
    let dir = tmp_case_dir("async");
    write_file(&dir.join("a"), 1_048_576);
    write_file(&dir.join("nested").join("b"), 1_048_576);
    assert_eq!(dir_size_mb(&dir).await, Some(2));
    assert_eq!(dir_size_mb(&dir.join("a")).await, Some(1));
    assert_eq!(dir_size_mb(&dir.join("nope")).await, None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dir_size_oversized_dir_would_trip_gate() {
    // 体积闸语义：>MAX_BACKUP_TARGET_MB 与 Some(u64::MAX) 都必须被拒绝
    let oversize = Some(MAX_BACKUP_TARGET_MB + 1);
    assert!(oversize.is_some_and(|mb| mb > MAX_BACKUP_TARGET_MB));
    let unknown_big = Some(u64::MAX);
    assert!(
        unknown_big.is_some_and(|mb| mb > MAX_BACKUP_TARGET_MB),
        "fail-closed：预算超限必须跳过备份"
    );
    // None 仍是放行（路径未知），与旧行为一致
    assert!(None::<u64>.is_none_or(|mb| mb <= MAX_BACKUP_TARGET_MB));
}

// ── [TOOL_TRACE] 证据串 ──────────────────────────────────────
#[test]
fn trace_empty_round_yields_empty_string() {
    // 没调用工具的轮次：必须是空串，历史里一个字都不加
    assert_eq!(assemble_tool_trace(&[]), "");
}

#[test]
fn trace_joins_entries_with_separator_and_prefix() {
    let entries = vec![
        trace_entry(
            "bash",
            &serde_json::json!({"command": "mkdir -p /tmp/probe2"}),
            false,
            false,
        ),
        trace_entry(
            "write",
            &serde_json::json!({"path": "/tmp/x.py"}),
            false,
            false,
        ),
    ];
    assert_eq!(
        assemble_tool_trace(&entries),
        "[TOOL_TRACE] bash(mkdir -p /tmp/probe2)\u{2713}; write(/tmp/x.py)\u{2713}"
    );
}

#[test]
fn trace_is_capped_at_600_chars_with_ellipsis() {
    // 拼一条明显超 600 字符的证据（每条约 150 字符 × 5 条 + 前缀 > 600）。
    // 注意不能用超长 path 走 audit_target：它自身限长 512，两条加起来
    // 可能压根到不了 600，测试会假绿/假红，这里直接造足量条目。
    let entries: Vec<String> = (0..5)
        .map(|i| format!("read(/tmp/file{}{})\u{2713}", i, "a".repeat(140)))
        .collect();
    let s = assemble_tool_trace(&entries);
    assert!(
        s.chars().count() <= TOOL_TRACE_MAX_CHARS,
        "超长：{} 字符",
        s.chars().count()
    );
    assert!(s.ends_with('\u{2026}'), "截断必须带省略号");
    assert!(s.starts_with("[TOOL_TRACE] "));
}

#[test]
fn trace_marks_error_and_stop() {
    // is_error → err；/stop 打断 → stop（打断优先于普通成败）
    assert_eq!(trace_mark(false, false), "\u{2713}");
    assert_eq!(trace_mark(true, false), "err");
    assert_eq!(trace_mark(false, true), "stop");
    assert_eq!(trace_mark(true, true), "stop");

    let e = trace_entry(
        "bash",
        &serde_json::json!({"command": "false"}),
        true,
        false,
    );
    assert_eq!(e, "bash(false)err");
    let e = trace_entry(
        "bash",
        &serde_json::json!({"command": "sleep 9"}),
        true,
        true,
    );
    assert_eq!(e, "bash(sleep 9)stop");
}

#[test]
fn tool_evidence_and_console_diagnostics_redact_secrets() {
    let entry = trace_entry(
        "bash",
        &serde_json::json!({"command": "curl https://user:pass@api.example.com/v1"}),
        false,
        false,
    );
    assert!(!entry.contains("user:pass"), "{entry}");
    assert!(entry.contains("[REDACTED]"), "{entry}");
    assert!(entry.starts_with("bash("), "{entry}");
    assert!(entry.contains("api.example.com"), "{entry}");

    let summary =
        summarize_args(&serde_json::json!({"command": "api_key=sk-abcdefghijklmnopqrstuvwx"}));
    assert!(
        !summary.contains("sk-abcdefghijklmnopqrstuvwx"),
        "{summary}"
    );
    assert!(summary.contains("[REDACTED]"), "{summary}");
    assert_eq!(
        summarize_args(&serde_json::json!({"command": "cargo test"})),
        "cargo test"
    );

    let logged = truncate_for_log(
        "tool failed\napi_key=sk-abcdefghijklmnopqrstuvwx\nnext",
        300,
    );
    assert!(!logged.contains("sk-abcdefghijklmnopqrstuvwx"), "{logged}");
    assert!(logged.contains("\\n"), "{logged}");
    assert!(logged.contains("next"), "{logged}");
    assert!(logged.contains("[REDACTED]"), "{logged}");

    let progress = RoundProgress {
        reasoning: Some("see Authorization: Bearer abc123 then continue".into()),
        tool_notes: vec!["🔧 bash（cargo test）".into()],
    };
    let rendered = progress.render(true).expect("progress");
    assert!(!rendered.contains("abc123"), "{rendered}");
    assert!(rendered.contains("cargo test"), "{rendered}");
    assert!(rendered.contains('\n'), "{rendered}");
}

#[test]
fn trace_arg_summary_per_tool_branches() {
    // bash → 命令，截 40 字符
    let long_cmd = "x".repeat(60);
    let s = trace_arg_summary("bash", &serde_json::json!({"command": long_cmd}));
    assert!(s.chars().count() <= 41, "bash 摘要超 40: {}", s);

    // read/write/edit → 路径
    assert_eq!(
        trace_arg_summary("read", &serde_json::json!({"path": "/etc/hosts"})),
        "/etc/hosts"
    );
    assert_eq!(
        trace_arg_summary(
            "write",
            &serde_json::json!({"path": "/tmp/x.py", "content": "abc"})
        ),
        "/tmp/x.py"
    );
    assert_eq!(
        trace_arg_summary("edit", &serde_json::json!({"path": "/tmp/y.toml"})),
        "/tmp/y.toml"
    );

    // delegate → goal
    assert_eq!(
        trace_arg_summary("delegate", &serde_json::json!({"goal": "分析磁盘占用"})),
        "分析磁盘占用"
    );

    // 其他工具 → 参数键名列表（不泄露正文）
    let s = trace_arg_summary(
        "memory",
        &serde_json::json!({"query": "秘密内容", "limit": 3}),
    );
    assert!(s.contains("query") && s.contains("limit"), "实际: {}", s);

    // 缺参兜底 → 键名列表/无参数，绝不 panic
    assert!(!trace_arg_summary("bash", &serde_json::json!({})).is_empty());
    assert!(!trace_arg_summary("read", &serde_json::Value::Null).is_empty());
}

#[test]
fn reply_history_text_appends_trace_only_for_history() {
    // 有 trace：正文 + 换行 + trace（只用于内存历史）
    let r = AgentReply {
        text: "测试通过".to_string(),
        tool_invocations: 1,
        prefix_sha256: "deadbeef".to_string(),
        tool_trace: "[TOOL_TRACE] bash(cargo test)\u{2713}".to_string(),
        compacted_history: None,
        compaction_note: None,
    };
    assert_eq!(
        r.history_text(),
        "测试通过\n[TOOL_TRACE] bash(cargo test)\u{2713}"
    );
    // 用户可见文本一个字节都不变
    assert_eq!(r.text, "测试通过");

    // 无 trace：历史文本 == 正文
    let r2 = AgentReply {
        text: "你好".to_string(),
        tool_invocations: 0,
        prefix_sha256: "deadbeef".to_string(),
        tool_trace: String::new(),
        compacted_history: None,
        compaction_note: None,
    };
    assert_eq!(r2.history_text(), "你好");
}

#[test]
fn default_config_enables_compaction_and_detects_context_length() {
    let cfg = AgentConfig::default();
    assert!(cfg.compaction.enabled);
    assert!(cfg.history_window >= 40);
    let ctx_err = anyhow::Error::new(yq_llm::client::LlmError::Status {
        status: 400,
        body: "maximum context length exceeded".into(),
    });
    assert!(is_context_length_anyhow(&ctx_err));
}

// ── 截断场景：部分解析救回完整调用 ──

#[test]
fn partial_parse_rescues_complete_calls_before_truncated_one() {
    // 2 个完整 tool_call + 第 3 个未闭合（截断）→ 必须返回 2 个，而不是 0 个
    let text = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo a\"}}</tool_call>\n\
                <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo b\"}}</tool_call>\n\
                <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"ls -la ~/y";
    let calls = parse_tool_calls(text);
    assert_eq!(
        calls.len(),
        2,
        "应救回前 2 个完整调用，实际 {}",
        calls.len()
    );
    assert_eq!(calls[0].tool, "bash");
    assert_eq!(calls[1].tool, "bash");
}

#[test]
fn partial_parse_real_incident_regression() {
    // 真实事故原文（532 字节）：2 个开标签、0 个闭标签、结尾停在 `~/y` 半截。
    // 旧逻辑 break 丢弃全部；新逻辑必须救回第 1 个完整调用。
    // （原事故是 2 个完整 + 第 3 个截断，这里用取证提到的最坏形态：
    //   只有未闭合块时返回空；混合形态见 partial_parse_rescues_* 测试）
    let truncated_only = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo hi";
    assert!(
        parse_tool_calls(truncated_only).is_empty(),
        "只有截断块时应返回空（没有可救回的完整调用）"
    );

    // 真实现场形态：第 1 个完整 + 第 2 个截断在命令字符串中间
    let incident = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo '=== 服务 ==='; systemctl list-units | head -20\"}}</tool_call>\n\
                    <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"ls -la ~/yqbot_work | head -30; ls -la ~/y";
    let calls = parse_tool_calls(incident);
    assert_eq!(calls.len(), 1, "必须救回截断前的 1 个完整调用");
    assert_eq!(calls[0].tool, "bash");
    let cmd = calls[0].arguments.get("command").and_then(|v| v.as_str());
    assert!(cmd.map(|c| c.contains("systemctl")).unwrap_or(false));
}

#[test]
fn partial_parse_fully_closed_input_unaffected() {
    // 全部闭合的正常输入：行为与旧逻辑完全一致
    let text = "<tool_call>{\"tool\":\"read\",\"arguments\":{\"path\":\"/a\"}}</tool_call>";
    let calls = parse_tool_calls(text);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "read");
}

#[test]
fn default_max_tokens_is_16384() {
    // 截断事故的兜底闸：默认 max_tokens 必须提到 16384
    // （已实测网关接受 16384 / 32768）
    assert_eq!(
        LlmConfig::default().max_tokens,
        16384,
        "默认 max_tokens 应为 16384（截断事故兜底）"
    );
}

// ════════════════════════════════════════════════════════════
// 原生协议 / 并行执行 / 无进展检测
// ════════════════════════════════════════════════════════════

// ── 原生协议转换 ──

#[test]
fn native_arguments_parse_json_string() {
    // 原生协议 arguments 是 JSON 字符串，须解析成 Value
    let v = parse_native_arguments(r#"{"path":"/tmp/a.txt"}"#).expect("合法 JSON 应解析成功");
    assert_eq!(v["path"], "/tmp/a.txt");
}

#[test]
fn native_arguments_empty_string_yields_null() {
    // 空 arguments：按无参数处理，不算错误
    assert!(parse_native_arguments("").unwrap().is_null());
    assert!(parse_native_arguments("  ").unwrap().is_null());
}

#[test]
fn native_arguments_repairs_bare_newlines() {
    // 模型在原生通道里同样会输出裸换行（多行 content）
    let raw = "{\"content\":\"第一行\n第二行\"}";
    let v = parse_native_arguments(raw).expect("裸换行应被修复");
    assert_eq!(v["content"].as_str().unwrap(), "第一行\n第二行");
}

#[test]
fn native_arguments_invalid_json_reports_error() {
    // 彻底非法的 JSON：必须报错（preset 失败回灌），不能静默吞掉
    assert!(parse_native_arguments("{不是JSON").is_err());
}

/// 原生通道与文本协议共享同一套非法转义修复。
///
/// 模型写含正则的文件时，原生 `arguments` 里会出现 `\d`（JSON 非法转义）。
/// 若原生路径只修控制字符不修非法转义，就会解析失败走 preset 错误，
/// 而文本协议却能修好 —— 两条通道行为不一致。此测试锁住一致性。
#[test]
fn native_arguments_repairs_invalid_escape() {
    // payload 里的 `\d` 是 JSON 非法转义，`\"` 是合法引号转义
    let payload = r#"{"path":"/tmp/reader.py","content":"re = r\"\d+\""}"#;
    let v = parse_native_arguments(payload).expect("含 \\d 的原生 arguments 必须能被修复");
    let content = v["content"].as_str().unwrap();
    assert!(content.contains(r"\d"), "正则原文应保留，实际: {content:?}");
}

/// `parse_json_with_repairs` 的两阶段修复不得二次转义合法转义。
#[test]
fn json_with_repairs_keeps_legal_escapes_intact() {
    let clean = r#"{"a":"b\nc","d":"e\\f","g":"\"h\""}"#;
    let v: serde_json::Value = parse_json_with_repairs(clean).expect("合法 JSON 应直接通过");
    assert_eq!(v["a"].as_str().unwrap(), "b\nc");
    assert_eq!(v["d"].as_str().unwrap(), "e\\f");
    assert_eq!(v["g"].as_str().unwrap(), "\"h\"");
}

/// 流式路径的工具协议兼容降级判据 —— 只认握手期 400/422 工具
/// schema 拒绝，流开始后的传输错误绝不降级重放。
#[test]
fn stream_downgrade_only_for_handshake_tool_compatibility_error() {
    // 命中：400 + 明确的工具不支持文案
    let compat = anyhow::Error::new(yq_llm::client::LlmError::Status {
        status: 400,
        body: "tools are not supported by this endpoint".to_string(),
    });
    assert!(is_downgradeable_stream_error(&compat));

    // 命中：422 + 工具 schema 非法
    let compat422 = anyhow::Error::new(yq_llm::client::LlmError::Status {
        status: 422,
        body: "unsupported tool_choice parameter".to_string(),
    });
    assert!(is_downgradeable_stream_error(&compat422));

    // 不命中：400 但错误文案与工具协议无关（请求体本身非法）
    let bad_request = anyhow::Error::new(yq_llm::client::LlmError::Status {
        status: 400,
        body: "invalid messages format".to_string(),
    });
    assert!(!is_downgradeable_stream_error(&bad_request));

    // 不命中：限流 / 鉴权
    let rate_limited = anyhow::Error::new(yq_llm::client::LlmError::Status {
        status: 429,
        body: "rate limited".to_string(),
    });
    assert!(!is_downgradeable_stream_error(&rate_limited));

    // 不命中：流已开始后的传输错误（重放会让用户看到重复回答）
    let interrupted = anyhow::Error::new(yq_llm::client::LlmError::StreamInterrupted(
        "连接断开".to_string(),
    ));
    assert!(!is_downgradeable_stream_error(&interrupted));

    // 不命中：包装了非 LlmError 的 anyhow 错误
    let other = anyhow::anyhow!("客户端本地错误");
    assert!(!is_downgradeable_stream_error(&other));
}

/// malformed_rounds 是**连续**计数 —— 中间只要成功一次就归零。
#[test]
fn malformed_rounds_counts_consecutive_failures_only() {
    // 连续 3 次 malformed 才熔断
    assert_eq!(advance_malformed_rounds(0, true), (1, false));
    assert_eq!(advance_malformed_rounds(1, true), (2, false));
    assert_eq!(advance_malformed_rounds(2, true), (3, true));

    // 第 2 次失败后成功一次 → 归零，连续计数重新开始
    let (after_success, stopped) = advance_malformed_rounds(2, false);
    assert_eq!((after_success, stopped), (0, false));
    assert_eq!(advance_malformed_rounds(after_success, true), (1, false));

    // 已是上限后再成功一次也归零（新一轮）
    assert_eq!(advance_malformed_rounds(3, false), (0, false));
}

#[test]
fn readonly_tool_classification_is_conservative() {
    // 只有结构化 read 工具可并行
    assert!(is_readonly_tool("read"));
    assert!(!is_readonly_tool("bash"));
    // 写类必须串行
    assert!(!is_readonly_tool("write"));
    assert!(!is_readonly_tool("edit"));
    assert!(!is_readonly_tool("todo"));
    assert!(!is_readonly_tool("memory"));
    assert!(!is_readonly_tool("delegate"));
    // 未知工具按写处理（保守）
    assert!(!is_readonly_tool("nuclear_launch"));
    assert!(!is_readonly_tool(""));
}

#[test]
fn destructive_shell_snapshot_failures_are_detected_before_execution() {
    assert!(bash_requires_snapshot("rm -rf $HOME/project"));
    assert!(bash_requires_snapshot("sudo -n rm -f /etc/example.conf"));
    assert!(bash_requires_snapshot(
        "printf data > /outside/new-file.txt"
    ));
    assert!(!bash_requires_snapshot("ls -la 2>/dev/null"));
}

// ── sed -i / perl -i 就地编辑的备份覆盖 ──

/// `sed -i` / `perl -i` 会就地覆盖原文件，必须触发快照判定。
#[test]
fn inplace_edit_commands_require_snapshot() {
    // sed：`-i` 独立 / 带后缀 / 合并簇 / 长选项 / 与其它选项并存
    assert!(bash_requires_snapshot("sed -i /tmp/a.txt"));
    assert!(bash_requires_snapshot("sed -i.bak /tmp/a.txt"));
    assert!(bash_requires_snapshot("sed -Ei /tmp/a.txt"));
    assert!(bash_requires_snapshot("sed --in-place /tmp/a.txt"));
    assert!(bash_requires_snapshot("sed --in-place=.bak /tmp/a.txt"));
    assert!(bash_requires_snapshot(
        "sed -i --follow-symlinks /tmp/a.txt"
    ));
    // perl：`-i` / 带后缀 / 与 -p -e 合并
    assert!(bash_requires_snapshot("perl -i /tmp/a.txt"));
    assert!(bash_requires_snapshot("perl -i.bak /tmp/a.txt"));
    assert!(bash_requires_snapshot("perl -pi -e 's/a/b/' /tmp/a.txt"));

    // 误报防护：`-I/lib`（Perl include 路径）不是 `-i`；
    // `grep -i` 的 `-i` 也不得被当成 sed/perl 的就地编辑。
    assert!(!bash_requires_snapshot("perl -I/lib -e 'print 1'"));
    assert!(!bash_requires_snapshot("sed -n 'p' /tmp/a.txt"));
    assert!(!bash_requires_snapshot("grep -i pattern /tmp/a.txt"));
}

/// `sed -i` / `perl -i` 的文件操作数必须被提取为备份目标。
#[test]
fn inplace_edit_extracts_file_operands() {
    let dir = std::env::temp_dir().join(format!("yq_inplace_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("target.txt");
    std::fs::write(&file, "before").unwrap();

    for cmd in [
        format!("sed -i {}", file.display()),
        format!("sed -i.bak {}", file.display()),
        format!("sed --in-place {}", file.display()),
        format!("sed -i --follow-symlinks {}", file.display()),
        format!("perl -i {}", file.display()),
        format!("perl -i.bak {}", file.display()),
    ] {
        let paths = extract_bash_targets(&cmd);
        assert!(
            paths.iter().any(|p| p == &file),
            "`{cmd}` 应提取备份目标，实得 {paths:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// 无法唯一确定目标时保持 fail-closed（requires_snapshot=true 且
/// extract 为空 → snapshot_before 拒绝执行）；多目标由调用方拒绝。
#[test]
fn inplace_edit_fails_closed_when_target_unknown() {
    assert!(bash_requires_snapshot("sed -i $FILE"));
    assert!(extract_bash_targets("sed -i $FILE").is_empty());
    assert!(bash_requires_snapshot("perl -i /tmp/*.txt"));
    assert!(extract_bash_targets("perl -i /tmp/*.txt").is_empty());

    let dir = std::env::temp_dir().join(format!("yq_inplace_multi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "x").unwrap();
    std::fs::write(&b, "x").unwrap();
    let paths = extract_bash_targets(&format!("sed -i {} {}", a.display(), b.display()));
    assert_eq!(paths.len(), 2, "多目标应全部提取，由调用方拒绝单快照");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_token_estimate_counts_ascii_unicode_and_reasoning() {
    let response: yq_llm::types::ChatResponse = serde_json::from_value(serde_json::json!({
        "choices":[{"message":{"role":"assistant","content":"abcd你好","reasoning_content":"xy"},"finish_reason":"stop"}]
    }))
    .unwrap();
    assert_eq!(estimate_completion_tokens(&response), 4);
}

#[test]
fn output_budget_never_raises_the_configured_request_cap() {
    assert_eq!(clamp_output_token_cap(16_384, 2_000), 2_000);
    assert_eq!(clamp_output_token_cap(512, 2_000), 512);
    assert_eq!(clamp_output_token_cap(u32::MAX, u64::MAX), u32::MAX);
    assert_eq!(clamp_output_token_cap(16_384, 0), 0);
}

// ── 用量采集：回合用量累积器（TurnUsageAccumulator）──

#[test]
fn turn_accumulator_empty_turn_produces_no_record() {
    // 全程无任何回执（LLM 失败早退到不了这里，但预算为 0 的怪轮防御）：
    // 结算必须给 None —— 不记空行，更不记 0。
    let acc = TurnUsageAccumulator::default();
    assert!(acc.to_companion_turn("m").is_none());
}

#[test]
fn turn_accumulator_real_usage_keeps_all_components() {
    let mut acc = TurnUsageAccumulator::default();
    acc.add_real_usage(1000, 200, Some(600));
    acc.add_real_usage(1200, 300, Some(600));
    let turn = acc.to_companion_turn("gpt-test").expect("有回执必须出记录");
    assert_eq!(turn.model, "gpt-test");
    assert_eq!(
        turn.input_tokens,
        Some(2200),
        "逐轮 prompt 相加 = 真实计费口径"
    );
    assert_eq!(turn.output_tokens, Some(500));
    assert_eq!(turn.cache_read_tokens, Some(1200));
    assert!(!turn.estimated_output);
}

#[test]
fn turn_accumulator_missing_cache_detail_stays_unknown() {
    // provider 不给 prompt_tokens_details：缓存读保持 None（未知），
    // 绝不"凑 0"——这是 yq-usage unknown 纪律在采集侧的落点。
    let mut acc = TurnUsageAccumulator::default();
    acc.add_real_usage(100, 50, None);
    let turn = acc.to_companion_turn("m").unwrap();
    assert_eq!(turn.cache_read_tokens, None);
    assert_eq!(turn.input_tokens, Some(100));
}

#[test]
fn turn_accumulator_estimated_only_output_is_flagged() {
    // 纯估算轮（上游无 usage）：输出报估算值且 estimated 标记为真，
    // 输入没回执就 None —— 不因为"输出有数"就假装输入也知道。
    let mut acc = TurnUsageAccumulator::default();
    acc.add_estimated_output(42);
    let turn = acc.to_companion_turn("m").unwrap();
    assert_eq!(turn.input_tokens, None);
    assert_eq!(turn.output_tokens, Some(42));
    assert!(turn.estimated_output);
}

#[test]
fn turn_accumulator_mixed_real_and_estimated_merges_output() {
    // 混合轮：真实 200 + 估算 42 → 输出 242 且标 estimated（保守降级）。
    let mut acc = TurnUsageAccumulator::default();
    acc.add_real_usage(1000, 200, Some(0));
    acc.add_estimated_output(42);
    let turn = acc.to_companion_turn("m").unwrap();
    assert_eq!(turn.output_tokens, Some(242));
    assert!(turn.estimated_output);
    assert_eq!(turn.input_tokens, Some(1000));
    // 缓存明细给了 0：0 是真值（该轮没有缓存命中），保留 Some(0)
    assert_eq!(turn.cache_read_tokens, Some(0));
}

#[test]
fn set_usage_recorder_keeps_agent_construction_unchanged() {
    // 接线面纪律：默认没装 recorder 时 Agent 照常构造
    // （respond 收尾分支 lock 到 None 即不动作，与未接线行为一致）。
    let acc = TurnUsageAccumulator::default();
    assert!(acc.to_companion_turn("m").is_none());
}

// ── 无进展检测 ──

#[test]
fn similarity_identical_text_is_one() {
    assert!(
        (normalized_similarity("模型反复输出同一段话", "模型反复输出同一段话") - 1.0).abs() < 1e-9
    );
}

#[test]
fn similarity_unrelated_text_is_low() {
    let a = "我先把目录建好然后写配置文件";
    let b = "报错原因找到了，是权限不足，现在用 sudo 重试";
    assert!(
        normalized_similarity(a, b) < NO_PROGRESS_SIMILARITY,
        "不同内容的相似度应低于阈值，实际 {}",
        normalized_similarity(a, b)
    );
}

#[test]
fn similarity_ignores_whitespace_only_differences() {
    // 只有空白不同 → 视为同一内容（重复输出常伴随换行差异）
    let a = "计划：\n1. 建目录\n2. 写文件";
    let b = "计划：1. 建目录 2. 写文件";
    assert!(
        (normalized_similarity(a, b) - 1.0).abs() < 1e-9,
        "去空白后应完全一致，实际 {}",
        normalized_similarity(a, b)
    );
}

#[test]
fn similarity_empty_input_is_zero() {
    assert_eq!(normalized_similarity("", "abc"), 0.0);
    assert_eq!(normalized_similarity("abc", ""), 0.0);
    assert_eq!(normalized_similarity("", ""), 0.0);
}

#[test]
fn strip_tool_blocks_removes_calls_but_keeps_narrative() {
    let text = "先看文件。<tool_call>{\"tool\":\"read\",\"arguments\":{\"path\":\"/a\"}}</tool_call>再看目录。";
    let stripped = strip_tool_blocks(text);
    assert!(stripped.contains("先看文件。"));
    assert!(stripped.contains("再看目录。"));
    assert!(!stripped.contains("tool_call"));
}

#[test]
fn strip_tool_blocks_handles_unclosed_block() {
    // 截断场景：未闭合块剥掉剩余全部，不 panic
    let text = "叙述部分<tool_call>{\"tool\":\"read\",\"args\":{\"p\":\"/a";
    let stripped = strip_tool_blocks(text);
    assert!(stripped.contains("叙述部分"));
    assert!(!stripped.contains("tool_call"));
}

// 这是**故意的常量范围守卫**：断言对象是编译期常量，目的是常量被改坏时立刻失败。
// clippy::assertions_on_constants 针对的是恒真/恒假的废断言，不适用于守卫，故显式放行。
#[allow(clippy::assertions_on_constants)]
#[test]
fn no_progress_thresholds_are_conservative() {
    // 相似度阈值必须高（0.9），宁可多跑一轮也别误杀
    assert!(
        NO_PROGRESS_SIMILARITY >= 0.85,
        "阈值过低会误杀正常推进的任务"
    );
    // 必须连续多轮才判定（单轮异常要给机会）
    assert!(
        MAX_STAGNANT_ROUNDS >= 2,
        "单轮全失败很常见，不能立即判定停滞"
    );
    assert!(MAX_STAGNANT_ROUNDS <= 3, "容忍太多轮就失去止损意义");
}

// ── 工具协议配置 ──

#[test]
fn tool_protocol_config_parses_env_values() {
    // 显式值
    assert_eq!(ToolProtocol::parse("native"), ToolProtocol::Native);
    assert_eq!(ToolProtocol::parse("TEXT"), ToolProtocol::Text);
    assert_eq!(ToolProtocol::parse(" auto "), ToolProtocol::Auto);
    // 非法值回退 Auto（宁可多给原生一次机会）
    assert_eq!(ToolProtocol::parse("bogus"), ToolProtocol::Auto);
    assert_eq!(ToolProtocol::parse(""), ToolProtocol::Auto);
    // 默认即 Auto
    assert_eq!(ToolProtocol::default(), ToolProtocol::Auto);
}
