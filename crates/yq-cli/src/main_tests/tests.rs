#[test]
fn stored_images_are_bounded_by_count_bytes_and_window() {
    let img = |n: usize| Message::user_with_images("图", vec!["x".repeat(n)]);
    // 张数上限：6 张只留最近 4 张。
    let mut h: Vec<Message> = (0..6)
        .flat_map(|_| vec![img(10), Message::assistant("好")])
        .collect();
    bound_stored_images(&mut h, 80);
    let with: Vec<usize> = h
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.images.is_empty())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(with, vec![4, 6, 8, 10], "{with:?}");
    assert_eq!(h[0].content, "图", "只清图片，不动文字");

    // 字节上限：每张 5 MiB，最多留最近 2 张（合计不超过 12 MiB）。
    let five = 5 * 1024 * 1024;
    let mut h: Vec<Message> = (0..4).map(|_| img(five)).collect();
    bound_stored_images(&mut h, 80);
    let with: Vec<usize> = h
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.images.is_empty())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(with, vec![2, 3], "{with:?}");

    // 滚动窗口之外的图片丢掉，即使窗口内一张都没有。
    let mut h: Vec<Message> = vec![img(10)];
    h.extend((0..10).map(|_| Message::assistant("旧")));
    bound_stored_images(&mut h, 4);
    assert!(h[0].images.is_empty());
}
use super::*;

#[test]
fn hub_task_note_falls_back_to_goal_and_truncates_by_chars() {
    let long_goal = "跑一轮回归".repeat(20);
    let note = hub_task_note(None, &long_goal);
    assert!(note.ends_with('…'));
    assert_eq!(note.chars().count(), 61);
    assert!(note.starts_with("跑一轮回归"));

    assert_eq!(hub_task_note(Some("   "), "短目标"), "短目标");
}

#[test]
fn hub_task_note_prefers_error_and_redacts_secrets() {
    let note = hub_task_note(
        Some("executor failed\napi_key: abc123\nretry later"),
        "不该出现的目标",
    );
    assert!(!note.contains("abc123"), "凭据不能被打印: {note}");
    assert!(!note.contains('\n'), "说明必须是单行: {note}");
    assert!(note.starts_with("executor failed"));
    assert!(note.contains("retry later"));
}

#[test]
fn parse_interval_minutes() {
    assert_eq!(
        parse_interval("30m"),
        Some(std::time::Duration::from_secs(1800))
    );
}

#[test]
fn parse_interval_hours() {
    assert_eq!(
        parse_interval("2h"),
        Some(std::time::Duration::from_secs(7200))
    );
}

#[test]
fn parse_interval_zero_disables() {
    assert_eq!(parse_interval("0m"), None);
}

#[test]
fn parse_interval_seconds_fallback() {
    assert_eq!(
        parse_interval("45s"),
        Some(std::time::Duration::from_secs(45))
    );
    assert_eq!(
        parse_interval("12"),
        Some(std::time::Duration::from_secs(12))
    );
}

// ---------- ReplInput：段落累积逻辑（本次事故的核心验收） ----------

/// 用一串固定行构造 Pipe 模式读取器（不碰真实 stdin，离线可测）。
fn pipe(lines: &[&str]) -> ReplInput<std::vec::IntoIter<io::Result<String>>> {
    let rows: Vec<io::Result<String>> = lines.iter().map(|l| Ok(l.to_string())).collect();
    ReplInput::new(rows.into_iter(), InputMode::Pipe)
}

/// 同上，TTY 模式。
fn tty(lines: &[&str]) -> ReplInput<std::vec::IntoIter<io::Result<String>>> {
    let rows: Vec<io::Result<String>> = lines.iter().map(|l| Ok(l.to_string())).collect();
    ReplInput::new(rows.into_iter(), InputMode::Tty)
}

/// 把读取器读干，按顺序收集全部结果。
fn drain(r: &mut ReplInput<std::vec::IntoIter<io::Result<String>>>) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        match r.next_message() {
            Ok(NextInput::Message(m)) => out.push(format!("MSG:{m}")),
            Ok(NextInput::Quit) => {
                out.push("QUIT".into());
                break;
            }
            Ok(NextInput::Eof) => {
                out.push("EOF".into());
                break;
            }
            Err(e) => {
                out.push(format!("ERR:{e}"));
                break;
            }
        }
    }
    out
}

/// 管道单行：整块就是一条消息（与 TTY 单行结果一致）。
#[test]
fn pipe_single_line_message() {
    let mut r = pipe(&["你好"]);
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "你好"));
    assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
}

/// 管道多行 + 空行提交：多行合成**一条**消息 —— 事故场景的最小复现。
#[test]
fn pipe_multiline_committed_by_blank_line() {
    let mut r = pipe(&["第一行", "第二行", "", "第二条消息"]);
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第一行\n第二行"));
    // 第二条消息直到 EOF 才提交
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第二条消息"));
    assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
}

/// 整体 trim：首尾空白去掉，块内部换行和缩进原样保留。
#[test]
fn pipe_trims_block_edges_only() {
    let mut r = pipe(&["  缩进行", "    保留缩进", "  "]);
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "缩进行\n    保留缩进"));
}

/// 连续空行只提交一次，且绝不产生空消息。
#[test]
fn pipe_consecutive_blank_lines_never_produce_empty_message() {
    assert_eq!(
        drain(&mut pipe(&["", "   ", "内容", "", "", "尾巴", "", ""])),
        vec!["MSG:内容", "MSG:尾巴", "EOF"]
    );
    // 全是空行：一次消息都没有，直接 EOF
    assert_eq!(drain(&mut pipe(&["", "  ", ""])), vec!["EOF"]);
    // 完全空输入：EOF
    assert_eq!(drain(&mut pipe(&[])), vec!["EOF"]);
}

/// exit：先提交非空累积块，再退出（顺序是硬约束）。
#[test]
fn pipe_exit_commits_block_then_quits() {
    assert_eq!(
        drain(&mut pipe(&["任务第一行", "任务第二行", "exit"])),
        vec!["MSG:任务第一行\n任务第二行", "QUIT"]
    );
    // 累积块为空时直接退出，不产生空消息
    assert_eq!(drain(&mut pipe(&["exit"])), vec!["QUIT"]);
    // quit 同义
    assert_eq!(drain(&mut pipe(&["quit"])), vec!["QUIT"]);
    // exit 前的空行先提交掉，退出不吞掉已提交内容
    assert_eq!(
        drain(&mut pipe(&["已提交", "", "exit"])),
        vec!["MSG:已提交", "QUIT"]
    );
}

/// 只有整行（trim 后）等于 exit / quit 才算退出；正文里出现不误判。
#[test]
fn pipe_only_bare_exit_line_quits() {
    assert_eq!(
        drain(&mut pipe(&["echo exit && true", ""])),
        vec!["MSG:echo exit && true", "EOF"]
    );
    assert_eq!(
        drain(&mut pipe(&["say quit to exit"])),
        vec!["MSG:say quit to exit", "EOF"]
    );
    // 首尾空白不影响判定：trim 后仍是裸 quit
    assert_eq!(drain(&mut pipe(&["  quit  "])), vec!["QUIT"]);
}

/// EOF：先把累积块交出去，然后才退出（防止最后一段任务书被吞）。
#[test]
fn pipe_eof_commits_block_then_ends() {
    assert_eq!(
        drain(&mut pipe(&["没有空行结尾的任务书", "第二行"])),
        vec!["MSG:没有空行结尾的任务书\n第二行", "EOF"]
    );
}

/// 读取错误原样向上传（交给 cmd_repl 打印退出）。
#[test]
fn pipe_propagates_read_error() {
    let rows: Vec<io::Result<String>> =
        vec![Err(io::Error::new(io::ErrorKind::InvalidData, "坏了"))];
    let mut r = ReplInput::new(rows.into_iter(), InputMode::Pipe);
    assert!(r.next_message().is_err());
}

/// TTY 单行即发：历史行为不变（多行输入不会被攒起来）。
#[test]
fn tty_single_line_immediately() {
    let mut r = tty(&["第一行", "第二行"]);
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第一行"));
    assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第二行"));
    assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
}

/// TTY 空行仍被忽略（不产生空消息），trim 规则不变。
#[test]
fn tty_blank_lines_still_ignored() {
    assert_eq!(
        drain(&mut tty(&["", "  ", "  你好  ", ""])),
        vec!["MSG:你好", "EOF"]
    );
}

/// TTY 的 exit / quit / EOF 语义不变。
#[test]
fn tty_exit_quit_eof_unchanged() {
    assert_eq!(drain(&mut tty(&["exit"])), vec!["QUIT"]);
    assert_eq!(drain(&mut tty(&["quit"])), vec!["QUIT"]);
    // exit 之前的普通行照常提交
    assert_eq!(
        drain(&mut tty(&["一句话", "exit"])),
        vec!["MSG:一句话", "QUIT"]
    );
    assert_eq!(drain(&mut tty(&[])), vec!["EOF"]);
}

// ── REPL 续会话：sessions 行 → 消息映射 ──

#[test]
fn history_rows_keep_only_user_and_assistant() {
    let rows: Vec<HistoryRow> = vec![
        ("user".to_string(), "上次说到哪了".to_string(), None),
        ("assistant".to_string(), "说到部署".to_string(), None),
        ("tool".to_string(), "工具原始输出".to_string(), None),
        (
            "assistant".to_string(),
            "跑完了".to_string(),
            Some(serde_json::json!({"tool_trace": "[TOOL_TRACE] bash(ls)✓"})),
        ),
    ];

    let messages = messages_from_history_rows(rows);
    assert_eq!(messages.len(), 3, "tool 行不重建，交给 Agent 自己维护");
    assert_eq!(messages[0].content, "上次说到哪了");
    assert_eq!(messages[1].content, "说到部署");
    assert_eq!(
        messages[2].content, "跑完了\n[TOOL_TRACE] bash(ls)✓",
        "助手消息要带工具证据（与桌面桥同一口径）"
    );
}

#[test]
fn history_rows_without_evidence_keep_content_as_is() {
    let rows: Vec<HistoryRow> = vec![(
        "assistant".to_string(),
        "没有工具证据的回答".to_string(),
        Some(serde_json::json!({"tool_trace": "   "})),
    )];
    let messages = messages_from_history_rows(rows);
    assert_eq!(messages[0].content, "没有工具证据的回答");
}

// ── 执行器的必需环境变量（真机部署踩过的坑）──

#[test]
fn codex_executor_requires_provider_key() {
    assert_eq!(
        executor_required_env("codex-cli"),
        Some("YUNQIAGENT_PROVIDER_KEY")
    );
    assert_eq!(
        executor_required_env("Codex"),
        Some("YUNQIAGENT_PROVIDER_KEY")
    );
    assert_eq!(executor_required_env("opencode"), None);
    assert_eq!(executor_required_env("hermes"), None);
}

// ── 迁移自检：库版本与内嵌版本对得上对不上 ──

#[test]
fn migration_state_line_reports_latest_and_lagging() {
    assert_eq!(
        migration_state_line(Some((Some(23), 23)), Some(23)),
        "数据库版本: 23 / 23（已是最新），成功记录 23 条"
    );
    assert_eq!(
        migration_state_line(Some((Some(11), 11)), Some(23)),
        "数据库版本: 11 / 23（落后，本次应补齐），成功记录 11 条"
    );
    assert_eq!(
        migration_state_line(Some((Some(24), 24)), Some(23)),
        "数据库版本: 24 / 23（库比二进制新：这台机器跑的是旧二进制），成功记录 24 条"
    );
    assert_eq!(
        migration_state_line(Some((None, 0)), Some(23)),
        "数据库版本: 空库（本次迁移前没有任何记录）"
    );
    assert_eq!(
        migration_state_line(Some((Some(3), 3)), None),
        "数据库版本: 3（二进制没有内嵌迁移，异常），成功记录 3 条"
    );
}

#[test]
fn embedded_migration_summary_counts_the_static_list() {
    let line = embedded_migration_summary();
    let expected = yq_db::MIGRATOR.iter().count();
    assert!(line.contains(&format!("内嵌迁移: {expected} 个")), "{line}");
    // 迁移清单是编译期静态嵌入的：一份可部署的二进制不该是 0 个。
    assert!(expected >= 23, "{line}");
}

// ── REPL 斜杠命令路由（此前 REPL 完全没有命令处理）──

#[test]
fn repl_routes_every_known_command() {
    assert_eq!(classify_repl_input("/new"), ReplIntent::ResetHistory);
    assert_eq!(classify_repl_input("/help"), ReplIntent::Help);
    assert_eq!(classify_repl_input("/model"), ReplIntent::ShowModel);
    assert_eq!(
        classify_repl_input("/model gpt-4o"),
        ReplIntent::SetModel("gpt-4o".to_string())
    );
    assert_eq!(classify_repl_input("/usage"), ReplIntent::Usage);
    assert_eq!(classify_repl_input("/compress"), ReplIntent::Compress);
    assert_eq!(
        classify_repl_input("/nope"),
        ReplIntent::Unknown("nope".to_string())
    );
}

#[test]
fn repl_does_not_send_commands_to_the_model() {
    // 关键回归：这些曾经全都被当普通消息发给 LLM，模型会即兴编造
    // 帮助文本或模型名。任何以 / 开头的已知命令都不得 PassThrough。
    for cmd in ["/new", "/help", "/model", "/usage", "/compress", "/verbose"] {
        assert_ne!(
            classify_repl_input(cmd),
            ReplIntent::PassThrough,
            "{cmd} 被漏成普通消息了"
        );
    }
}

#[test]
fn repl_leaves_ordinary_text_alone() {
    // 正文里出现斜杠不能被误判成命令
    for text in [
        "帮我看看 /tmp 目录",
        "访问 https://example.com 行吗",
        "cd /var/log 然后 tail",
        "你好啊",
    ] {
        assert_eq!(
            classify_repl_input(text),
            ReplIntent::PassThrough,
            "{text} 被误判成命令"
        );
    }
}

#[test]
fn repl_is_case_insensitive_like_serve() {
    assert_eq!(classify_repl_input("/NEW"), ReplIntent::ResetHistory);
    assert_eq!(classify_repl_input("/Help"), ReplIntent::Help);
    assert_eq!(classify_repl_input("/MODEL"), ReplIntent::ShowModel);
}

#[test]
fn repl_verbose_is_refused_explicitly_not_passed_through() {
    // /verbose 在 REPL 无意义，但必须明确回绝，不能喂给模型
    for text in ["/verbose", "/verbose on", "/verbose off"] {
        assert_eq!(classify_repl_input(text), ReplIntent::VerboseUnsupported);
    }
}

#[test]
fn session_summary_strips_tool_trace_and_respects_budget() {
    assert!(build_session_summary(&[], 200).is_none());
    let history = vec![
        Message::user("帮我看看 2.0 进度"),
        Message::assistant("已核对完成。[TOOL_TRACE]\nread: secret internal trace"),
        Message::user("好的，继续推进"),
        Message::assistant("收到，已安排下一步。"),
    ];
    let summary = build_session_summary(&history, 160).expect("非空历史应产出摘要");
    assert!(summary.contains("会话归档（共 4 条消息）"));
    assert!(summary.contains("帮我看看 2.0 进度"));
    assert!(!summary.contains("[TOOL_TRACE]"));
    assert!(!summary.contains("secret internal trace"));
    assert!(summary.chars().count() <= 160);
}

#[test]
fn session_summary_samples_middle_turns_not_just_edges() {
    // 长会话：开场与结尾都记得之外，中间轮次的关键结论也要有机会留下，
    // 而不是只保留「首、次末、末」三条。
    let mut history = Vec::new();
    for i in 0..20 {
        history.push(Message::user(format!("第 {i} 轮用户发言")));
        history.push(Message::assistant(format!("第 {i} 轮助手结论")));
    }
    let summary = build_session_summary(&history, 420).expect("长历史应产出摘要");
    assert!(summary.contains("会话归档（共 40 条消息）"));
    assert!(summary.contains("第 0 轮用户发言"), "开场要点应保留");
    assert!(summary.contains("第 19 轮助手结论"), "结尾要点应保留");
    // 中间采样点必须落在会话中段，而不是紧贴首尾。
    let middle = ["第 3 轮", "第 7 轮", "第 11 轮", "第 15 轮"];
    assert!(
        middle.iter().any(|m| summary.contains(m)),
        "中段轮次应被采样到，实际：{summary}"
    );
    assert!(summary.chars().count() <= 420);
}

#[test]
fn session_summary_keeps_every_turn_when_short() {
    let history = vec![
        Message::user("一"),
        Message::assistant("二"),
        Message::user("三"),
    ];
    let summary = build_session_summary(&history, 200).expect("短历史应产出摘要");
    assert!(summary.contains("一起") || summary.contains("起：用户: 一"));
    for text in ["一", "二", "三"] {
        assert!(summary.contains(text), "三条以内应逐条保留：{summary}");
    }
}

#[test]
fn session_summary_leads_with_unfinished_todos() {
    // 清单里没做完的条目要排在归档**最前面**：开场线索只截前 400 字符。
    let pending = vec!["重跑真库用例".to_string(), "写发布说明".to_string()];
    let prefix = unfinished_todos_prefix(&pending, 4, 160).expect("有未收尾就该有前缀");
    assert!(prefix.starts_with("未收尾：重跑真库用例；写发布说明"));
    assert!(prefix.contains("另有 2 条"), "超出预览的要报总数：{prefix}");
    assert!(prefix.chars().count() <= 160);

    // 空清单不加任何字样：归档正文与旧行为逐字相同。
    assert!(unfinished_todos_prefix(&[], 0, 160).is_none());

    // 预算不够时不硬塞：宁可不提，也不生成一条被截成半句的线索。
    assert!(unfinished_todos_prefix(&pending, 2, 8).is_none());

    // 前缀与摘要合起来仍要落在开场线索的 400 字符预算内：
    // 有前缀时摘要预算降到 240（与 `archive_session_summary` 同一口径）。
    let long = "字".repeat(120);
    let history = vec![Message::user(long.clone()), Message::assistant(long)];
    let prefix = unfinished_todos_prefix(&pending, 2, 160).unwrap();
    let summary = build_session_summary(&history, 240).expect("非空历史应产出摘要");
    let merged = format!("{prefix} {summary}");
    assert!(merged.chars().count() <= 400, "归档总长应留在 400 以内");
    assert!(merged.starts_with("未收尾："), "未收尾必须在前：{merged}");
}

// ══════════════════════════════════════════════════════════
//  R18 / R20 / R21 / R19（serve 会话隔离与资源上限）
// ══════════════════════════════════════════════════════════

/// 离线可构造的 LlmConfig（不联网：LlmClient::new 只做校验与建连接池）。
fn test_llm_config() -> yq_llm::LlmConfig {
    yq_llm::LlmConfig {
        base_url: "http://127.0.0.1:9/v1".to_string(),
        api_key: "test-key".to_string(),
        model: "test-model".to_string(),
        ..yq_llm::LlmConfig::default()
    }
}

/// 惰性连接池：`connect_lazy` 不做任何 I/O，直到第一条查询才连。
/// Agent 构造与 `Memories` 注入只需要池对象本身，测试里从不查询。
fn lazy_pool() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池构造不应失败")
}

fn test_store(max: usize) -> SessionStore {
    let pool = lazy_pool();
    SessionStore::new(
        test_llm_config(),
        build_static_prefix(),
        Memories::new(pool.clone()),
        pool,
        max,
        // 测试态不接委派：delegate 保持诚实占位失败
        None,
    )
}

// ---------- R20：LRU 上限 ----------

#[test]
fn session_table_evicts_oldest_beyond_capacity() {
    let active = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
    let mut t: SessionTable<u32> = SessionTable::new(3, active);
    for i in 0..3 {
        t.insert(&format!("s{i}"), i);
    }
    assert_eq!(t.len(), 3);
    // 第 4 个进来：最久未用的 s0 被逐出
    t.insert("s3", 3);
    assert_eq!(t.len(), 3, "超限必须回落到上限");
    assert!(t.get("s0").is_none(), "最旧的 s0 应被逐出");
    for k in ["s1", "s2", "s3"] {
        assert!(t.get(k).is_some(), "{k} 不该被逐出");
    }
}

#[test]
fn session_table_touch_protects_from_eviction() {
    let active = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
    let mut t: SessionTable<u32> = SessionTable::new(3, active);
    for i in 0..3 {
        t.insert(&format!("s{i}"), i);
    }
    // 触碰 s0 → 它变成最近使用，最旧者变成 s1
    assert!(t.touch("s0"));
    t.insert("s3", 3);
    assert!(t.get("s0").is_some(), "刚用过的会话不该被逐出");
    assert!(t.get("s1").is_none(), "应逐出真正的最旧会话 s1");
}

#[tokio::test(flavor = "current_thread")]
async fn session_table_never_evicts_sessions_with_running_tasks() {
    // R20 验收之二：活跃会话不被逐出（有运行中任务时跳过，下轮再试）
    let store = Arc::new(tokio::sync::Mutex::new(test_store(2)));
    {
        let mut s = store.lock().await;
        // 先建 2 个会话并让 s0 处于「有运行中任务」状态
        let a0 = s.agent_for("s0").unwrap();
        let _a1 = s.agent_for("s1").unwrap();
        let guard = s.begin_active("s0").unwrap();
        assert!(s.begin_active("s0").is_none());
        assert!(s.begin_active("independent").is_some());
        // 第三个会话进来触发裁剪：唯一候选 s0/s1 里 s1 最旧先走
        let _a2 = s.agent_for("s2").unwrap();
        assert!(
            s.agent_ref("s1").is_none() || s.agent_ref("s0").is_none(),
            "超限必须有会话被逐出"
        );
        // 再塞满让候选只剩 s0（活跃）：它必须活下来
        let _a3 = s.agent_for("s3").unwrap();
        assert!(
            s.agent_ref("s0").is_some(),
            "有运行中任务的会话绝不能被逐出（否则任务状态被丢）"
        );
        // 守卫解除后（模拟任务结束）才允许被逐出
        drop(guard);
        let _a4 = s.agent_for("s4").unwrap();
        drop(a0);
    }
}

#[test]
fn active_guard_decrements_on_drop() {
    let counts = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
    {
        let _g = ActiveGuard::try_acquire(counts.clone(), "s0").unwrap();
        assert!(counts.lock().unwrap().counts.contains_key("s0"));
    }
    assert!(
        counts.lock().unwrap().counts.is_empty(),
        "Drop 后计数必须归零，避免会话永久受保护泄漏"
    );
}

const _: () = assert!(MAX_TRACKED_SESSIONS >= 16 && MAX_TRACKED_SESSIONS <= 10_000);

// ---------- R18：每会话一个 Agent ----------

#[tokio::test(flavor = "current_thread")]
async fn each_session_gets_its_own_agent_instance() {
    // R18 核心：journal 与 todo 都是 Agent 实例字段，只有实例隔离
    // 才能让它们不跨会话串。这里验证不同 key 拿到不同实例、
    // 同 key 复用同一实例（LRU 命中）。
    let mut s = test_store(8);
    let a1 = s.agent_for("group:1").unwrap();
    let a2 = s.agent_for("group:2").unwrap();
    let a1_again = s.agent_for("group:1").unwrap();
    assert!(
        !Arc::ptr_eq(&a1, &a2),
        "不同会话必须各自一个 Agent，否则 OpJournal 跨会话误回滚"
    );
    assert!(
        Arc::ptr_eq(&a1, &a1_again),
        "同一会话应复用实例（todo 清单才能跨轮保持）"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn clearing_one_sessions_journal_leaves_the_other_untouched() {
    // 直接复现缺陷场景：甲 clear 之后，乙的 Agent 必须是另一份状态。
    let mut s = test_store(8);
    let jia = s.agent_for("private:1").unwrap();
    let yi = s.agent_for("private:2").unwrap();

    // 两个实例的用量计数互相独立（同为「实例字段不共享」的证据）
    let before_jia = jia.usage().rounds;
    let before_yi = yi.usage().rounds;
    jia.clear_journal();
    assert_eq!(jia.usage().rounds, before_jia);
    assert_eq!(yi.usage().rounds, before_yi);

    // 快照互不影响：clear 只作用于被调用实例
    let snap_yi = yi.journal_snapshot();
    assert!(snap_yi.is_empty());
    // 且两实例的 journal 是不同 Arc（不同 Agent 构造）→ 结构性隔离
    assert!(!Arc::ptr_eq(&jia, &yi));
}

// ---------- R21：停止指令识别 ----------

#[test]
fn stop_command_recognition_matches_official_and_onebot() {
    for text in [
        "/stop",
        "/STOP",
        "  /stop  ",
        "stop",
        "停止",
        "停止！",
        "停下",
    ] {
        assert!(is_stop_command(text), "`{text}` 应被识别为停止指令");
    }
}

#[test]
fn stop_command_does_not_fire_on_ordinary_messages() {
    // 关键反向守卫：含「停止」二字的正常问题不能被误当停止指令
    for text in [
        "帮我停止播放的音乐是什么",
        "停止条件是什么",
        "先别停止，继续说",
        "",
        "   ",
        "帮我把服务 stop 掉再重启", // 含英文单词但非整条指令：保守放行给模型
    ] {
        assert!(!is_stop_command(text), "`{text}` 不应触发停止");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_notice_without_agent_says_nothing_rolled_back() {
    // 会话从没发过普通消息（没有 Agent 实例）时 /stop 不得 panic
    let notice = stop_rollback_notice(None).await;
    assert!(notice.contains("已中断"), "实得: {notice}");
    assert!(notice.contains("没有需要回滚"), "实得: {notice}");
}

// ---------- R19：备份清理 ----------

#[tokio::test(flavor = "current_thread")]
async fn backup_cleanup_removes_only_expired_date_dirs() {
    // 用临时目录注入 BackupConfig，验证「启动即一次」实际调用的这条路径：
    // 过期日期目录被删、未过期目录保留。
    let root = std::env::temp_dir().join(format!("yq_r19_cleanup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let today = chrono::Local::now().date_naive();
    let old = today - chrono::Duration::days(30);
    let old_dir = root.join(old.format("%Y-%m-%d").to_string());
    let new_dir = root.join(today.format("%Y-%m-%d").to_string());
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    std::fs::write(old_dir.join("a.tar.zst"), "x").unwrap();
    std::fs::write(new_dir.join("b.tar.zst"), "x").unwrap();

    let config = yq_core::ops::BackupConfig {
        backup_dir: root.clone(),
        retention_days: 7,
        ..yq_core::ops::BackupConfig::default()
    };

    let removed = cleanup_backups_once(&config).await;
    assert_eq!(removed, 1, "只应清掉 1 个过期目录");
    assert!(!old_dir.exists(), "超过保留期的日期目录应被删除");
    assert!(new_dir.exists(), "保留期内的目录绝不能动");

    // 目录不存在时不得报错（只 warn/返回 0）
    let ghost = yq_core::ops::BackupConfig {
        backup_dir: root.join("nope"),
        retention_days: 7,
        ..yq_core::ops::BackupConfig::default()
    };
    assert_eq!(cleanup_backups_once(&ghost).await, 0);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn backup_cleanup_task_runs_on_startup() {
    // 「启动即一次」：任务 spawn 后第一个 tick 立即执行清理。
    // （真实 serve 里周期是 24h；此处周期给 1h，只验证首轮立即跑。）
    let root = std::env::temp_dir().join(format!("yq_r19_task_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let old = chrono::Local::now().date_naive() - chrono::Duration::days(400);
    let old_dir = root.join(old.format("%Y-%m-%d").to_string());
    std::fs::create_dir_all(&old_dir).unwrap();

    let config = yq_core::ops::BackupConfig {
        backup_dir: root.clone(),
        retention_days: 7,
        ..yq_core::ops::BackupConfig::default()
    };
    spawn_backup_cleanup_task_with(config, std::time::Duration::from_secs(3600));

    // 首轮 tick 立即就绪：等待后台任务跑完清理（1 秒内应完成）
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while old_dir.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!old_dir.exists(), "周期任务应在启动后立即执行一次清理");

    let _ = std::fs::remove_dir_all(&root);
}

// ---------- 杂项：会话键清洗 ----------

#[test]
fn session_key_sanitizing_is_filename_safe() {
    // 检查点 task_id 会进文件名：`group:123` 的冒号在 Windows 上非法
    assert_eq!(sanitize_session_key("group:123"), "group_123");
    assert_eq!(sanitize_session_key("c2c:AA_bb-1.2"), "c2c_AA_bb-1.2");
    assert!(!sanitize_session_key("a/b\\c:*?\"<>|").contains([':', '/', '\\']));
}
