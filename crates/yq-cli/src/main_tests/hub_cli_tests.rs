use super::*;

#[test]
fn hub_submit_request_maps_cli_args() {
    // 参数 → SubmitRequest 的纯映射：workspace 缺省 "."，source 标 cli。
    let req = hub_submit_request(
        "把 README 翻译成中文".into(),
        "codex-cli".into(),
        None,
        None,
        None,
    );
    assert_eq!(req.goal, "把 README 翻译成中文");
    assert_eq!(req.executor, "codex-cli");
    assert_eq!(req.workspace, ".");
    assert!(req.model.is_none());
    assert!(req.idempotency_key.is_none());
    assert_eq!(req.source, "cli");
    assert!(req.timeout_seconds.is_none());
}

/// 离线 SessionStore：惰性池 + 本地前缀，不联网。
fn offline_session_store() -> SessionStore {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池");
    SessionStore::new(
        yq_llm::LlmConfig {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            ..yq_llm::LlmConfig::default()
        },
        build_static_prefix(),
        Memories::new(pool.clone()),
        pool,
        4,
        None,
    )
}

fn interactive_cfg(raw: &str) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.hub.interactive_workspace = raw.to_string();
    cfg
}

#[test]
fn interactive_boundary_stays_off_when_unset() {
    // 空串（含纯空白）= 关闭，默认交互入口与从前完全一致。
    assert!(
        interactive_boundary(&interactive_cfg(""))
            .unwrap()
            .is_none()
    );
    assert!(
        interactive_boundary(&interactive_cfg("   "))
            .unwrap()
            .is_none()
    );
}

#[test]
fn interactive_boundary_rejects_filesystem_root_and_missing_dir() {
    // 配置了却不可用时必须报错，不能静默退回无边界。
    assert!(interactive_boundary(&interactive_cfg("/")).is_err());
    let missing =
        std::env::temp_dir().join(format!("yq-interactive-missing-{}", std::process::id()));
    assert!(!missing.exists());
    assert!(interactive_boundary(&interactive_cfg(missing.to_str().unwrap())).is_err());
}

#[test]
fn interactive_boundary_opens_existing_directory() {
    let root = std::env::temp_dir().join(format!("yq-interactive-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let boundary = interactive_boundary(&interactive_cfg(root.to_str().unwrap()))
        .expect("已存在目录应能收边")
        .expect("配置非空应返回边界");
    assert_eq!(
        boundary.root(),
        std::fs::canonicalize(&root).unwrap(),
        "边界根应是规范化后的真实目录"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn submit_workspace_is_untouched_without_boundary() {
    let request = hub_submit_request("g".into(), "codex-cli".into(), None, None, None);
    let kept = confine_submit_workspace(request, None).unwrap();
    assert_eq!(kept.workspace, ".", "边界关闭时原样透传");
}

#[test]
fn submit_workspace_is_confined_when_boundary_is_on() {
    let root = std::env::temp_dir().join(format!("yq-hub-ws-{}", std::process::id()));
    let inside = root.join("proj");
    std::fs::create_dir_all(&inside).unwrap();
    let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();

    let ok = confine_submit_workspace(
        hub_submit_request(
            "g".into(),
            "codex-cli".into(),
            Some(inside.to_str().unwrap().into()),
            None,
            None,
        ),
        Some(&boundary),
    )
    .expect("边界内目录应通过");
    assert_eq!(
        ok.workspace,
        std::fs::canonicalize(&inside).unwrap().to_string_lossy()
    );

    // 越界（含 `..` 与绝对路径）直接拒绝，不让适配器在边界外启动。
    for escape in [
        root.join("..")
            .join("outside")
            .to_str()
            .unwrap()
            .to_string(),
        "/etc".to_string(),
    ] {
        let rejected = confine_submit_workspace(
            hub_submit_request(
                "g".into(),
                "codex-cli".into(),
                Some(escape.clone()),
                None,
                None,
            ),
            Some(&boundary),
        );
        assert!(rejected.is_err(), "workspace {escape} 应被拒绝");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn trusted_private_session_carries_the_interactive_boundary() {
    // 授权私聊是操作员本人入口：配置了边界就要真的进 read/write/edit/bash。
    let root = std::env::temp_dir().join(format!("yq-trusted-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();
    let mut store = offline_session_store()
        .with_trusted_private_session(Some("qqc2c:owner".into()))
        .with_interactive_boundary(Some(boundary));
    let trusted = store.agent_for("qqc2c:owner").expect("受信会话构造");
    assert!(
        trusted.workspace_boundary().is_some(),
        "受信私聊应拿到底层边界"
    );
    let remote = store.agent_for("group:999").expect("非受信会话构造");
    assert!(
        remote.workspace_boundary().is_none(),
        "非受信会话本来就没有文件系统工具"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn default_hub_submit_enqueues_without_starting() {
    use yq_hub::HubStore;
    let store = Arc::new(yq_hub::store::InMemoryStore::new());
    let manager = yq_hub::Manager::new(Arc::clone(&store) as Arc<dyn yq_hub::HubStore>);
    let request = hub_submit_request(
        "do not start".into(),
        "codex-cli".into(),
        Some("/tmp".into()),
        None,
        Some(format!("enqueue-only-{}", Uuid::new_v4())),
    );
    let task_id = submit_hub_request(&manager, request, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        store.task_status(task_id).await.unwrap(),
        Some(yq_hub::TaskStatus::Queued)
    );
    let executions = store
        .list_executions_in_states(&[
            "starting",
            "running",
            "orphaned",
            "recovered_unknown",
            "succeeded",
            "failed",
            "cancelled",
            "settled",
        ])
        .await
        .unwrap();
    assert!(
        executions.iter().all(|row| row.task_id != task_id),
        "default submit must not write an execution row"
    );
}

#[test]
fn hub_submit_request_passes_optional_fields() {
    let req = hub_submit_request(
        "goal".into(),
        "opencode".into(),
        Some("/tmp/ws".into()),
        Some("gpt-5".into()),
        Some("key-1".into()),
    );
    assert_eq!(req.workspace, "/tmp/ws");
    assert_eq!(req.model.as_deref(), Some("gpt-5"));
    assert_eq!(req.idempotency_key.as_deref(), Some("key-1"));
}

#[test]
fn hub_capabilities_summary_only_lists_true_items() {
    let caps = serde_json::json!({
        "structured_output": true,
        "session_resume": true,
        "cancel": true,
        "pause": false,
    });
    let text = hub_capabilities_summary(&caps);
    assert!(text.contains("结构化"));
    assert!(text.contains("续会话"));
    assert!(text.contains("可取消"));
    assert!(!text.contains("暂停"));
    // 全 false：诚实显示无已证实能力
    assert_eq!(
        hub_capabilities_summary(&serde_json::json!({})),
        "（无已证实能力）"
    );
}

// ---------- delegate 真委派接线（纯函数可离线验证） ----------

#[test]
fn delegate_submit_request_merges_context_into_goal() {
    let req = delegate_submit_request(
        yq_core::tools::delegate::DelegateRequest {
            goal: "把 README 翻译成中文".into(),
            context: Some("仓库在 /srv/yunqi".into()),
        },
        "/workspace",
    );
    assert!(req.goal.contains("把 README 翻译成中文"));
    assert!(req.goal.contains("背景：仓库在 /srv/yunqi"));
    assert_eq!(req.workspace, "/workspace");
    assert_eq!(req.executor, "auto");
    assert_eq!(req.source, "companion_delegate");
    assert!(req.idempotency_key.is_none());
    assert!(req.timeout_seconds.is_none());
}

#[test]
fn delegate_submit_request_without_context_keeps_goal_verbatim() {
    // 空/None context 不得往 goal 里注入"背景："尾巴（污染执行器输入）。
    for ctx in [None, Some("   ".into()), Some("".into())] {
        let req = delegate_submit_request(
            yq_core::tools::delegate::DelegateRequest {
                goal: "跑测试".into(),
                context: ctx.clone(),
            },
            ".",
        );
        assert_eq!(req.goal, "跑测试", "context={ctx:?} 应保持 goal 原样");
    }
}

#[test]
fn hub_default_workspace_falls_back_to_current_dir() {
    let mut cfg = AppConfig::default();
    assert_eq!(hub_default_workspace(&cfg), ".");
    cfg.hub.default_workspace = "  /srv/ws  ".into();
    assert_eq!(hub_default_workspace(&cfg), "/srv/ws");
}

#[tokio::test]
async fn delegator_none_when_hub_disabled_some_when_enabled() {
    // 缺省关闭 → None（delegate 诚实占位失败）；enabled=true → Some（真提交）。
    // 只构造闭包不发 IO；惰性池需要 tokio 上下文（与既有 hub_boot 测试同纪律）。
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池构造不应失败");
    let cfg = AppConfig::default();
    assert!(delegator_for(&cfg, &pool).is_none());
    let mut on = AppConfig::default();
    on.hub.enabled = true;
    assert!(delegator_for(&on, &pool).is_some());
}

#[tokio::test]
async fn hub_boot_skipped_when_disabled() {
    // enabled=false：boot 协程绝不产生任何 DB IO（惰性池构造需要 tokio 上下文，
    // 与既有 maintenance_tests 同一纪律；不 panic 即通过）。
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池构造不应失败");
    let cfg = AppConfig::default();
    assert!(!cfg.hub.enabled);
    spawn_hub_boot(pool, &cfg); // 必须直接 return，不产生任何 DB IO
}

#[tokio::test]
async fn hub_boot_failure_only_warns_never_panics() {
    // enabled=true + 坏库：boot 协程必须吞掉错误（只 warn），
    // 主流程不受影响。断言方式：spawn 后让出多次，任务正常结束不 panic。
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池构造不应失败");
    let mut cfg = AppConfig::default();
    cfg.hub.enabled = true;
    spawn_hub_boot(pool, &cfg);
    // 给 spawn 的 boot 协程充分执行机会（迁移失败应在数秒内返回）。
    for _ in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    // 不 panic 即通过（boot 协程内所有错误路径都是 tracing::warn）。
}
