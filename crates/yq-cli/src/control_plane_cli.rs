use super::*;

/// Start the Worker control plane only on an explicit Tailnet interface.
pub(super) async fn cmd_master(bind: Option<SocketAddr>, local_only: bool) -> Result<()> {
    let bind = bind.context(
        "请用 --bind 100.x.y.z:7428 或设置 YQ_MASTER_BIND；Master 不会绑定公网/通配接口",
    )?;
    let pool = pool().await?;
    yq_db::run_migrations(&pool)
        .await
        .context("分布式 Master schema migration failed")?;
    let store = yq_master::MasterStore::new(pool);
    if local_only {
        yq_master::ws::serve_local(store, bind).await?
    } else {
        yq_master::ws::serve_tailnet(store, bind).await?
    }
    Ok(())
}

/// Provision a unique Worker token. Only a 0600 file path is printed; the
/// plaintext token is never returned to shell output or written to Postgres.
pub(super) async fn cmd_provision_worker(display_name: &str) -> Result<()> {
    anyhow::ensure!(
        !display_name.trim().is_empty() && display_name.len() <= 120,
        "Worker name is empty or too long"
    );
    let pool = pool().await?;
    yq_db::run_migrations(&pool)
        .await
        .context("distributed Master schema migration failed")?;
    let worker_id = Uuid::new_v4();
    let mut token = yq_master::MasterStore::new(pool)
        .provision_worker(worker_id, display_name.trim())
        .await?;
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("无法解析当前用户 home 目录")?;
    let directory = std::path::PathBuf::from(home)
        .join(".yunqiagent")
        .join("worker-tokens");
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let token_path = directory.join(format!("{worker_id}.token"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&token_path)?;
    use std::io::Write as _;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    zeroize::Zeroize::zeroize(&mut token);
    println!("Worker ID: {worker_id}");
    println!(
        "Credential file (copy only to this Worker): {}",
        token_path.display()
    );
    Ok(())
}

pub(super) async fn cmd_workers() -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for worker in store.list_workers().await? {
        let executors = worker
            .executors
            .iter()
            .map(|e| {
                format!(
                    "{} {} [{}; local-auth={}]",
                    e.executor_id, e.version, e.health_state, e.local_auth_available
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}\t{}\t{}\t{}\t{}\tworkspaces={}",
            worker.worker_id,
            worker.display_name,
            worker.operating_system,
            worker.status,
            executors,
            worker.workspaces.join(",")
        );
    }
    Ok(())
}

pub(super) async fn cmd_distributed_tasks(limit: i64) -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for task in store.list_tasks(limit).await? {
        println!(
            "{}\t{}\t{}\t{}\tattempts={}\t{}",
            task.task_id,
            task.status,
            task.executor_id.as_deref().unwrap_or("unassigned"),
            task.worker_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unassigned".into()),
            task.attempts,
            task.goal.chars().take(120).collect::<String>()
        );
        if let Some(summary) = task.result_summary {
            println!(
                "  result: {}",
                summary.chars().take(500).collect::<String>()
            );
        }
    }
    Ok(())
}

pub(super) async fn cmd_task_events(task_id: &str, limit: i64) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id must be a UUID")?;
    let events = yq_master::MasterStore::new(pool().await?)
        .list_task_events(task_id, limit)
        .await?;
    for event in events {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "event_id": event.event_id,
                "task_id": event.task_id,
                "worker_id": event.worker_id,
                "executor_id": event.executor_id,
                "attempt_id": event.attempt_id,
                "lease_epoch": event.lease_epoch,
                "worker_seq": event.worker_seq,
                "occurred_at": event.occurred_at,
                "event_type": event.event_type,
                "data": event.data,
            }))?
        );
    }
    Ok(())
}

pub(super) async fn cmd_provider_list() -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for provider in store.list_providers().await? {
        let workers = provider
            .eligible_workers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "{}\t{}\t{}\t{}\tpriority={}\tworkers={}",
            provider.provider_id,
            provider.protocol,
            provider.health_state,
            provider.supported_executors.join(","),
            provider.priority,
            if workers.is_empty() { "all" } else { &workers }
        );
        if let Some(note) = provider.health_note {
            println!(
                "  health_note: {}",
                note.chars().take(500).collect::<String>()
            );
        }
    }
    Ok(())
}

pub(super) async fn cmd_provider_upsert(path: std::path::PathBuf) -> Result<()> {
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("无法读取 Provider 文件 {}", path.display()))?;
    let profile: yq_distributed::ProviderProfile = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        serde_json::from_str(&text).context("Provider JSON 格式无效")?
    } else {
        toml::from_str(&text).context("Provider TOML 格式无效")?
    };
    let provider_id = profile.provider_id.clone();
    yq_master::MasterStore::new(pool().await?)
        .upsert_provider(&profile)
        .await?;
    println!("Provider 已保存且兼容性重置为 unknown: {provider_id}");
    Ok(())
}

pub(super) async fn cmd_provider_verify(
    provider_id: &str,
    executor: &str,
    method: &str,
    notes: &str,
) -> Result<()> {
    yq_master::MasterStore::new(pool().await?)
        .verify_provider_for_executor(provider_id, executor, method, notes)
        .await?;
    println!("Provider 协议兼容性已标记为已验证: {provider_id} / {executor}");
    Ok(())
}

pub(super) async fn cmd_provider_health(
    provider_id: &str,
    state: &str,
    observation: &str,
) -> Result<()> {
    yq_master::MasterStore::new(pool().await?)
        .update_provider_health(provider_id, state, observation)
        .await?;
    println!("Provider health recorded: {provider_id} -> {state}");
    Ok(())
}

pub(super) async fn cmd_cancel_task(task_id: &str) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id must be a UUID")?;
    let cancelled = yq_master::MasterStore::new(pool().await?)
        .request_cancel(task_id)
        .await?;
    println!(
        "{}",
        if cancelled {
            format!("Cancellation recorded for task {task_id}")
        } else {
            format!("Task {task_id} was not found or is already terminal")
        }
    );
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stable named CLI inputs are converted directly to a validated TaskRequest."
)]

pub(super) async fn cmd_enqueue_task(
    goal: String,
    workspace_id: String,
    workdir: String,
    preferred_executor: Option<String>,
    preferred_provider: Option<String>,
    preferred_model: Option<String>,
    required_files: Vec<String>,
    dependencies: Vec<String>,
    timeout_seconds: u64,
    idempotency_key: Option<String>,
) -> Result<()> {
    let depends_on = dependencies
        .iter()
        .map(|id| Uuid::parse_str(id).context("--depends-on must contain UUIDs"))
        .collect::<Result<Vec<_>>>()?;
    let request = yq_distributed::TaskRequest {
        task_id: Uuid::new_v4(),
        idempotency_key: idempotency_key.unwrap_or_else(|| Uuid::new_v4().to_string()),
        goal,
        depends_on,
        dependency_context: Vec::new(),
        workspace_id: Some(workspace_id),
        workdir,
        preferred_executor,
        preferred_provider,
        preferred_model,
        timeout_seconds: Some(timeout_seconds.clamp(1, 86_400)),
        verification: Some(yq_distributed::VerificationSpec {
            required_files,
            ..Default::default()
        }),
        resume_snapshot: None,
        created_at: chrono::Utc::now(),
    };
    let store = yq_master::MasterStore::new(pool().await?);
    let task_id = store.enqueue(&request).await?;
    println!("Task ID: {task_id}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════
//  hub 子命令 —— Unified Agent Hub（本机直管路径）接线
//  仅消费 yq-hub 公共接口；Hub 本体逻辑不在 CLI 内实现。
// ═══════════════════════════════════════════════════════════════

// 仅为在 PgStore 具体类型上调用 HubStore trait 方法；不引入其他语义。

/// CLI 参数 → [`yq_hub::SubmitRequest`]（纯函数，可单测）。
///
/// `workspace` 缺省 `"."`（当前目录）；`source` 标 `"cli"` 便于与
/// serve 内提交的任务区分来源。
pub(super) fn hub_submit_request(
    goal: String,
    executor: String,
    workspace: Option<String>,
    model: Option<String>,
    idempotency_key: Option<String>,
) -> yq_hub::SubmitRequest {
    yq_hub::SubmitRequest {
        goal,
        workspace: workspace.unwrap_or_else(|| ".".to_string()),
        executor,
        model,
        timeout_seconds: None,
        idempotency_key,
        source: "cli".into(),
    }
}

/// `hub submit` 的 workspace 收进 `[hub].interactive_workspace`（纯函数，可单测）。
///
/// 边界关闭（`None`）时原样返回，操作员显式指定的目录不受影响——与从前一致。
/// 打开时 workspace 必须是边界内**已存在**的目录，结果改写成规范化绝对路径，
/// 越界或不存在直接报错，不让适配器在边界外启动。
pub(super) fn confine_submit_workspace(
    mut request: yq_hub::SubmitRequest,
    boundary: Option<&yq_core::tools::WorkspaceBoundary>,
) -> Result<yq_hub::SubmitRequest> {
    let Some(boundary) = boundary else {
        return Ok(request);
    };
    request.workspace = confine_workspace(boundary, &request.workspace, "hub submit 的 workspace")?;
    Ok(request)
}

/// 把 `workspace` 收进 `[hub].interactive_workspace` 边界（纯函数，可单测）。
///
/// `hub submit` 与 `hub retry` 共用同一份检查：边界关闭时调用方根本不调用它，
/// 打开时越界或目录不存在都直接报错，不悄悄退回无边界。
pub(super) fn confine_workspace(
    boundary: &yq_core::tools::WorkspaceBoundary,
    workspace: &str,
    what: &str,
) -> Result<String> {
    let confined = yq_core::tools::unattended_workspace(
        boundary.root(),
        std::path::Path::new(workspace.trim()),
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "{what}（{workspace}）越出 [hub].interactive_workspace（{}）：{error}",
            boundary.root().display()
        )
    })?;
    Ok(confined.to_string_lossy().into_owned())
}

/// hub_executors.capabilities JSON → 中文一行摘要（true 项才列出）。
pub(super) fn hub_capabilities_summary(caps: &serde_json::Value) -> String {
    const LABELS: &[(&str, &str)] = &[
        ("structured_output", "结构化"),
        ("session_resume", "续会话"),
        ("steer_running_session", "可引导"),
        ("pause", "暂停"),
        ("cancel", "可取消"),
        ("custom_model_provider", "自定义Provider"),
        ("custom_api_base_url", "自定义BaseURL"),
        ("non_interactive", "非交互"),
        ("worktree_isolation", "worktree隔离"),
        ("approval_events", "审批事件"),
    ];
    let parts: Vec<&str> = LABELS
        .iter()
        .filter(|(key, _)| {
            caps.get(*key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .map(|(_, label)| *label)
        .collect();
    if parts.is_empty() {
        "（无已证实能力）".to_string()
    } else {
        parts.join("+")
    }
}

pub(super) async fn cmd_hub(action: HubAction) -> Result<()> {
    let pool = pool().await?;
    cmd_hub_on(&pool, action).await
}

/// `hub` 子命令的共用入口：先跑一次迁移（幂等），再分派。
///
/// 以前只有 `scan` / `submit` / `retry` 各自跑迁移，`executors` / `tasks` /
/// `events` / `cancel` 不跑 —— 在还没建过表的新库上，这四个子命令会直接抛
/// SQL「relation "hub_tasks" does not exist」，而不是给出人能读懂的提示。
/// 迁移文件嵌在二进制里、重复执行无副作用，所以统一提到入口跑一次。
pub(super) async fn cmd_hub_on(pool: &sqlx::PgPool, action: HubAction) -> Result<()> {
    yq_db::run_migrations(pool)
        .await
        .context("hub 需要 008_agent_hub 迁移表")?;
    match action {
        HubAction::Scan { json } => cmd_hub_scan(pool, json).await,
        HubAction::Executors { json } => cmd_hub_executors(pool, json).await,
        HubAction::Capacity { json } => cmd_hub_capacity(pool, json).await,
        HubAction::Submit {
            goal,
            goal_stdin,
            executor,
            workspace,
            model,
            idempotency_key,
            wait,
            json,
        } => {
            let goal = if goal_stdin {
                use std::io::Read as _;
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input)?;
                input.trim_end_matches(['\r', '\n']).to_string()
            } else {
                goal.context("--goal 与 --goal-stdin 必须二选一")?
            };
            if goal.trim().is_empty() {
                anyhow::bail!("任务目标不能为空");
            }
            let request = hub_submit_request(goal, executor, workspace, model, idempotency_key);
            // `[hub].interactive_workspace` 非空时，workspace 也收进这条边界。
            let boundary = interactive_boundary(&AppConfig::load())?;
            cmd_hub_submit(
                pool,
                confine_submit_workspace(request, boundary.as_ref())?,
                wait,
                json,
            )
            .await
        }
        HubAction::Tasks { limit, json } => cmd_hub_tasks(pool, limit, json).await,
        HubAction::Events {
            task_id,
            after,
            limit,
        } => cmd_hub_events(pool, &task_id, after, limit).await,
        HubAction::Cancel { task_id } => cmd_hub_cancel(pool, &task_id).await,
        HubAction::Retry {
            task_id,
            process_dead_confirmed,
            json,
        } => cmd_hub_retry(pool, &task_id, json, process_dead_confirmed).await,
    }
}

/// `hub scan`：PATH 探测 + upsert 入库 + 中文表格输出。
pub(super) async fn cmd_hub_scan(pool: &sqlx::PgPool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let found = yq_hub::registry::scan_executors(hub.store.as_ref())
        .await
        .context("执行器扫描失败")?;
    if json_output {
        println!("{}", serde_json::to_string(&found)?);
        return Ok(());
    }
    println!(
        "已探测执行器（本轮新登记 {} 个；探测不到不注册，禁猜）：",
        found.len()
    );
    println!("{:<14} {:<12} {:<10} 能力摘要", "名称", "类型", "版本");
    println!("{}", "-".repeat(72));
    if found.is_empty() {
        println!("（探测全空：PATH 中没有 codex/claude/hermes/opencode）");
    }
    for row in &found {
        println!(
            "{:<14} {:<12} {:<10} {}",
            row.name,
            row.kind,
            row.version,
            hub_capabilities_summary(&row.capabilities)
        );
    }
    Ok(())
}

pub(super) async fn cmd_hub_executors(pool: &sqlx::PgPool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let rows = yq_hub::registry::list_executors(hub.store.as_ref()).await?;
    if json_output {
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    for row in rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.name, row.version, row.enabled, row.path
        );
    }
    Ok(())
}

/// `hub capacity`：执行器的并发上限与实时占用（只读快照）。
///
/// 数据源是 [`yq_hub::Manager::capacity_snapshot`]：`hub_executors` 的注册行 +
/// 路由策略的并发上限 + 当前 `starting` / `running` 执行行。它不改任何状态，
/// 也不参与领取决策（真正派发仍走 `claim_unstarted_queued_within_capacity`
/// 那个事务）。
pub(super) async fn cmd_hub_capacity(pool: &sqlx::PgPool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let (rows, unassigned) = hub.manager.capacity_snapshot().await?;
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "executors": rows,
                "unassigned_auto_claims": unassigned,
            })
        );
        return Ok(());
    }
    println!(
        "{:<14} {:<7} {:<6} {:<7} {:<6} {:<6} {:<6} {:<12} {:<21} 路径",
        "名称", "类型", "启用", "可路由", "上限", "活跃", "可用", "版本", "探测(UTC)"
    );
    println!("{}", "-".repeat(118));
    for row in &rows {
        let limit = row.limit.map_or_else(|| "-".to_string(), |v| v.to_string());
        let free = row.free.map_or_else(|| "-".to_string(), |v| v.to_string());
        println!(
            "{:<14} {:<7} {:<6} {:<7} {:<6} {:<6} {:<6} {:<12} {:<21} {}",
            row.name,
            row.kind,
            if row.enabled { "是" } else { "否" },
            if row.routable { "是" } else { "否" },
            limit,
            row.active,
            free,
            row.version,
            row.registered_at.format("%Y-%m-%d %H:%M:%S"),
            row.path,
        );
    }
    if rows.is_empty() {
        println!("（注册表为空：先跑 `hub scan`；探测不到不会注册）");
    }
    println!();
    println!("未回填执行器的 auto 领取: {unassigned}（已占的并发位，尚未落到具体执行器）");
    println!(
        "上限来自路由策略常量（hub_executors 没有并发列）；只统计 starting / running 执行行。"
    );
    println!(
        "版本 / 探测(UTC) / 路径 是 `hub scan` 时的快照，注册表不会自己失效：探测时间过旧或路径已失效时，可用位要按过时信息看待。"
    );
    Ok(())
}

/// `hub submit` 的入队动作。默认只 [`yq_hub::manager::Manager::enqueue_task`]；
/// `--wait` 才对这一条尚未开始的 queued 任务调用
/// [`yq_hub::manager::Manager::drive_unstarted_task`]。
pub(super) async fn submit_hub_request(
    manager: &yq_hub::Manager,
    request: yq_hub::SubmitRequest,
    wait: bool,
) -> Result<Uuid, yq_hub::store::StoreError> {
    let task_id = manager.enqueue_task(request).await?;
    if wait {
        manager.drive_unstarted_task(task_id).await?;
    }
    Ok(task_id)
}

/// 执行器在本机启动时**必需**的环境变量（名字里含左侧关键字即命中）。
///
/// 只登记「缺了必然白跑一次」的那些：codex CLI 走网关 provider 时，
/// `~/.codex/config.toml` 里写的是 `env_key = "YUNQIAGENT_PROVIDER_KEY"`，
/// 变量不在，codex 会在真正干活之前就失败退出。
pub(super) const EXECUTOR_REQUIRED_ENV: &[(&str, &str)] = &[("codex", "YUNQIAGENT_PROVIDER_KEY")];

/// 某个执行器在本机启动时需要的环境变量（纯函数，便于单测）。
pub(super) fn executor_required_env(executor: &str) -> Option<&'static str> {
    let name = executor.to_ascii_lowercase();
    EXECUTOR_REQUIRED_ENV
        .iter()
        .find(|(keyword, _)| name.contains(keyword))
        .map(|(_, key)| *key)
}

/// 缺环境变量时在 stderr 上把原因、取法和两条出路说清楚。
///
/// 只提示、不改行为：别的机器上 codex 可能自带登录态（`codex login`）而不走这个变量，
/// 直接拒绝提交会把那些用法一起挡掉。
pub(super) fn warn_missing_executor_env(executor: &str) {
    let Some(key) = executor_required_env(executor) else {
        return;
    };
    if std::env::var_os(key).is_some() {
        return;
    }
    eprintln!("⚠ 执行器 {executor} 在本机执行时需要环境变量 {key}，当前进程没有设置。");
    eprintln!("   serve 的 systemd drop-in 里配的 Environment= 不会继承给一次性 CLI，");
    eprintln!("   所以 serve 能跑、`hub submit --wait` 会在执行器内部报 missing env var。");
    eprintln!("   取法（在跑的 unit 上直接读，不必去翻 drop-in 文件）：");
    eprintln!("     systemctl show yunqiagent -p Environment | tr ' ' '\\n' | grep {key}");
    eprintln!("   要么 `export {key}=…` 后重跑这条命令，要么去掉 --wait 交给 serve 领取。");
}

/// `hub submit`：默认只把任务写成 `queued` 并立即返回。
///
/// 不在一次性进程里启动执行协程。执行由 serve（`[hub] enabled=true`）
/// 的常驻消费者领取；`--wait` 是本机验证的显式开关，只驱动这一条任务。
pub(super) async fn cmd_hub_submit(
    pool: &sqlx::PgPool,
    request: yq_hub::SubmitRequest,
    wait: bool,
    json_output: bool,
) -> Result<()> {
    // `--wait` 是在**这个一次性进程**里起执行器，环境变量只有你自己的；
    // serve 的 systemd drop-in 里的 `Environment=` 不会被继承。真机
    // 部署就是这么踩的：任务跑到 codex 内部才报 `Missing environment variable:
    // YUNQIAGENT_PROVIDER_KEY`，白等 20 秒。这里先提示（只提示，不拦）。
    if wait {
        warn_missing_executor_env(&request.executor);
    }
    let hub = yq_hub::Hub::new(pool.clone());
    let start = std::time::Instant::now();
    let task_id = submit_hub_request(&hub.manager, request, wait)
        .await
        .context("任务提交失败")?;
    let elapsed_ms = start.elapsed().as_millis();
    if !wait {
        let status = hub
            .store
            .task_status(task_id)
            .await
            .context("任务状态查询失败")?;
        if !json_output {
            println!("Task ID: {task_id}");
            println!("提交耗时: {elapsed_ms} ms（只入队，未启动执行）");
            match status {
                Some(status) => println!("状态: {}", status.as_str()),
                None => println!("状态: missing"),
            }
            if matches!(status, Some(yq_hub::TaskStatus::Queued)) {
                println!("尚未启动。serve 的 Hub 消费者只领取没有执行记录的 queued 任务。");
            } else {
                println!("这是已有任务的当前状态；本次提交没有启动执行。");
            }
            println!(
                "本机验证请显式加 --wait。running、orphaned、recovered_unknown 不会自动重放。"
            );
        } else {
            println!(
                "{}",
                serde_json::json!({
                    "task_id": task_id,
                    "elapsed_ms": elapsed_ms,
                    "terminal": status.is_some_and(yq_hub::TaskStatus::is_terminal),
                    "status": status.map(yq_hub::TaskStatus::as_str),
                    "started": false,
                })
            );
        }
        return Ok(());
    }
    if !json_output {
        println!("Task ID: {task_id}");
        println!("提交耗时: {elapsed_ms} ms（已入队；--wait 只领取这一条尚未开始的任务）");
    }
    // --wait：轮询到终态（仅用于本机验证；serve 内提交不需要）。
    // 满载时这里会一直等空位，直到领取成功、任务被取消、或任务进入其它终态。
    let mut waiting_notice_shown = false;
    loop {
        let status = hub
            .store
            .task_status(task_id)
            .await
            .context("任务状态查询失败")?;
        match status {
            Some(status) if status.is_terminal() => {
                if json_output {
                    let task = hub.store.get_task(task_id).await?;
                    let events = hub.store.events_after(task_id, 0, 10_000).await?;
                    println!(
                        "{}",
                        serde_json::json!({
                            "task_id": task_id,
                            "elapsed_ms": elapsed_ms,
                            "terminal": true,
                            "status": status.as_str(),
                            "task": task,
                            "events": events,
                        })
                    );
                } else {
                    println!("任务 {task_id} 终态: {}", status.as_str());
                }
                return Ok(());
            }
            Some(status) => {
                // 仍是 queued 且没有执行行：开头那一次领取可能因为满载没领到。
                // 这个进程里没有 serve 的常驻消费者，所以由 --wait 自己再试。
                // 别处已经写入执行行时不再领取，只等那一方把任务推到终态。
                if status == yq_hub::TaskStatus::Queued
                    && !hub
                        .store
                        .task_has_execution(task_id)
                        .await
                        .context("执行记录查询失败")?
                {
                    let claimed = hub
                        .manager
                        .drive_unstarted_task(task_id)
                        .await
                        .context("任务领取失败")?;
                    // 满载不是错误：任务留在队列里，这里继续等空位。
                    // 只提示一次，避免 200ms 一行把终端刷满。
                    if !claimed && !json_output && !waiting_notice_shown {
                        waiting_notice_shown = true;
                        eprintln!(
                            "并发位已满，正在等待空位：任务留在队列里，Ctrl-C 只退出等待，不会启动执行"
                        );
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await
            }
            None => {
                println!("⚠️ 任务 {task_id} 在库中不存在（不应发生）");
                return Ok(());
            }
        }
    }
}

/// `hub tasks`：最近任务状态表（按创建时间倒序）。
pub(super) async fn cmd_hub_tasks(
    pool: &sqlx::PgPool,
    limit: usize,
    json_output: bool,
) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let store = hub.store.as_ref();
    let mut all = Vec::new();
    // 遍历全部状态。这里原先手写六种，把 awaiting_approval / recovering /
    // needs_review 这三种「正需要人工看一眼」的任务静默漏掉了 —— 工作台
    // 恰恰在崩溃接管之后要先看见它们。
    for status in yq_hub::TaskStatus::ALL {
        all.extend(store.list_tasks_in_status(status).await?);
    }
    all.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    all.truncate(limit);
    if json_output {
        println!("{}", serde_json::to_string(&all)?);
        return Ok(());
    }
    println!(
        "{:<36} {:<17} {:<11} {:<15} 说明",
        "任务 ID", "状态", "执行器", "更新(UTC)"
    );
    println!("{}", "-".repeat(118));
    for task in &all {
        println!(
            "{:<36} {:<17} {:<11} {:<15} {}",
            task.id,
            task.status.as_str(),
            task.executor,
            task.updated_at.format("%m-%d %H:%M:%S"),
            hub_task_note(task.error.as_deref(), task.goal.as_str())
        );
    }
    if all.is_empty() {
        println!("（暂无任务）");
    }
    Ok(())
}

/// `hub tasks` 的「说明」列：有失败原因/备注就显示它，否则退回目标前缀。
///
/// 错误文本来自适配器与控制台，可能夹带凭据；落表前虽已脱敏，这里再过一遍
/// `yq-redact`，避免旧行或内存库里的原文直接打到终端。单行化后再截断，
/// 截断按字符数而不是字节，中文不会切坏。
pub(super) fn hub_task_note(error: Option<&str>, goal: &str) -> String {
    let raw = match error {
        Some(error) if !error.trim().is_empty() => error,
        _ => goal,
    };
    let single_line = yq_redact::redact_secrets(raw).replace(['\r', '\n'], " ");
    let mut out: String = single_line.chars().take(60).collect();
    if single_line.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// `hub events`：JSONL 输出（seq 游标，时间序）。
pub(super) async fn cmd_hub_events(
    pool: &sqlx::PgPool,
    task_id: &str,
    after: i64,
    limit: usize,
) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    let events = hub.manager.collect_events(task_id, after, limit).await?;
    for event in events {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "task_id": event.task_id,
                "seq": event.seq,
                "kind": event.kind,
                "data": event.data,
                "at": event.at,
            }))?
        );
    }
    Ok(())
}

/// `hub cancel`：取消任务（queued 直落终态；本机运行中走 adapter kill）。
pub(super) async fn cmd_hub_cancel(pool: &sqlx::PgPool, task_id: &str) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    let cancelled = hub.manager.cancel_task(task_id).await?;
    println!(
        "{}",
        if cancelled {
            format!("已取消任务 {task_id}")
        } else {
            format!("任务 {task_id} 不在本机执行登记中，或已是终态（未找到/已完成）")
        }
    );
    Ok(())
}

/// `hub retry`：把一条已落终态的任务复制成新的 queued 任务（工作台恢复动作）。
///
/// 原任务一行都不改（失败原因与事件留作证据）；新任务默认只入队，
/// 由 serve 的常驻消费者或 `hub submit --wait` 领取。
pub(super) async fn cmd_hub_retry(
    pool: &sqlx::PgPool,
    task_id: &str,
    json_output: bool,
    process_dead_confirmed: bool,
) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    // SEC-05：重试同样收 `[hub].interactive_workspace`。原任务可能是在边界
    // 变更之前提交的，这里不重查就等于留了一条绕过口。
    let boundary = interactive_boundary(&AppConfig::load())?;
    let workspace = match hub.store.get_task(task_id).await.context("任务查询失败")? {
        None => anyhow::bail!("任务 {task_id} 不存在"),
        Some(task) => match boundary.as_ref() {
            None => None,
            Some(boundary) => Some(confine_workspace(
                boundary,
                &task.workspace,
                "hub retry 的 workspace",
            )?),
        },
    };
    let outcome = hub
        .manager
        .retry_task_with(
            task_id,
            yq_hub::RetryOptions {
                workspace,
                process_dead_confirmed,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let new_id = outcome.task_id;
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "task_id": new_id,
                "retry_of": task_id,
                "status": "queued",
                "started": false,
                "process_dead_confirmed": process_dead_confirmed,
                "replayed_recovered_unknown": outcome.replayed_recovered_unknown,
            })
        );
    } else {
        println!("重试任务: {task_id} → {new_id}");
        println!(
            "状态: queued（只入队，未启动；serve 的 Hub 消费者或 `hub submit --wait` 会领取）"
        );
        if outcome.replayed_recovered_unknown {
            println!(
                "重驱动: 原任务的 recovered_unknown 执行行保留在库里作证据；新任务 payload 记 retry_confirmed_process_dead=true。"
            );
        }
        println!("原任务保持原样：失败原因与事件都还在，`hub events --task-id {task_id}` 可复盘。");
    }
    Ok(())
}
