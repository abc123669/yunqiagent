//! An explicit, one-way copy of selected plans. No migrator, inherited
//! execution context, source writes, temporary dumps or background services.
use crate::clean_target;
use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, Connection, PgConnection, Postgres, Transaction, postgres::PgConnectOptions,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;
use yq_db::lineage;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// 在本机列出至多 50 个未完目标的编号和标题。省略时只做统计
    #[arg(long, conflicts_with = "goal")]
    list: bool,
    /// 用上一页返回的 next_after 继续查看
    #[arg(long, requires = "list")]
    after: Option<Uuid>,
    /// 明确选择旧目标，含其全部未完前置目标，每项一次，最多 32 项。默认只预览
    #[arg(long)]
    goal: Vec<Uuid>,
    /// 逐项核对这次预览后才可使用。只写独立的、已初始化的 3.0 试用库
    #[arg(long, requires = "goal")]
    confirm: Option<String>,
    /// 输出 JSON，不自动执行预览中的任何选项
    #[arg(long)]
    json: bool,
}

const WARNING: &str = "旧库仍负责原任务和全部提醒，在途结果须另行核实。只复制选中目标的标题、完成条件、优先级和依赖；换新编号并暂停。不迁移结果、授权、委托、任务、聊天、记忆、配置或凭据。";
// A goal being 'active' says nothing about outstanding work elsewhere.
// Never follow a reference into task payloads or infer a successful outcome.
const OPEN: &str = "
    g.status IN ('active','paused') AND g.outcome IS NULL AND isfinite(g.updated_at)
    AND NOT EXISTS(SELECT FROM public.agent_goal_checks c
        WHERE c.goal_id=g.id AND c.distributed_task_id IS NOT NULL)
    AND NOT EXISTS(SELECT FROM public.cognitive_events e
        WHERE e.goal_id=g.id AND e.status NOT IN ('completed','quiet','cancelled'))
    AND NOT EXISTS(SELECT FROM public.cognitive_task_delegations d
        WHERE d.source_goal_id=g.id AND (d.distributed_task_id IS NOT NULL OR d.status NOT IN ('rejected','expired')))
    AND NOT EXISTS(SELECT FROM public.cognitive_goal_proposals p
        WHERE p.source_goal_id=g.id AND p.status NOT IN ('approved','rejected'))";
type Tx<'a> = Transaction<'a, Postgres>;
type Edge = (Uuid, Uuid);

#[derive(Serialize, sqlx::FromRow)]
struct Goal {
    id: Uuid,
    title: String,
    completion_condition: String,
    priority: i16,
    status: String,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Database {
    name: String,
    port: i32,
    oid: i64,
    ledger: i64,
    role: String,
    started: DateTime<Utc>,
}

async fn identity(tx: &mut Tx<'_>) -> Result<Database> {
    Ok(sqlx::query_as(
        "SELECT d.datname AS name,inet_server_port() AS port,d.oid::bigint,
                'public._sqlx_migrations'::regclass::oid::bigint AS ledger,
                current_user AS role,pg_postmaster_start_time() AS started
         FROM pg_catalog.pg_database d WHERE d.datname=current_database()",
    )
    .fetch_one(&mut **tx)
    .await?)
}

// Never fall back to DATABASE_URL, .env, pgpass, a remote host or a hidden
// target override. A name is a guard against mistakes, not proof of isolation.
async fn connect(var: &str, suffix: &str) -> Result<PgConnection> {
    let raw = std::env::var(var).map_err(|_| anyhow::anyhow!("请在受保护的环境中设置 {var}"))?;
    let url = url::Url::parse(&raw).map_err(|_| anyhow::anyhow!("{var} 格式错误"))?;
    let name = url.path().strip_prefix('/').unwrap_or_default();
    ensure!(
        matches!(url.scheme(), "postgres" | "postgresql")
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some()
            && !url.username().is_empty()
            && url.password().is_some_and(|p| !p.is_empty())
            && matches!(
                url.query(),
                None | Some("sslmode=disable" | "sslmode=require" | "sslmode=verify-full")
            )
            && url.fragment().is_none()
            && name.ends_with(suffix)
            && name.len() <= 63
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && std::env::var_os("PGOPTIONS").is_none(),
        "{var} 只接受 127.0.0.1 显式端口、独立账号和密码、以 {suffix} 结尾的专用库，不能带覆盖参数"
    );
    let options = raw.parse::<PgConnectOptions>()?.disable_statement_logging();
    let mut conn =
        tokio::time::timeout(Duration::from_secs(6), PgConnection::connect_with(&options))
            .await
            .map_err(|_| anyhow::anyhow!("{var} 连接超时"))??;
    sqlx::query("SET statement_timeout='5s'")
        .execute(&mut conn)
        .await?;
    let direct: bool = sqlx::query_scalar(
        "SELECT current_database()=$1 AND inet_server_addr()=inet '127.0.0.1'
             AND inet_server_port()=$2 AND current_schema()='public'",
    )
    .bind(name)
    .bind(i32::from(options.get_port()))
    .fetch_one(&mut conn)
    .await?;
    ensure!(direct, "连接不是所选的本机 public 专用库");
    Ok(conn)
}

async fn read_only(conn: &mut PgConnection) -> Result<Tx<'_>> {
    let mut tx = conn.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL row_security=off")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn check_source(tx: &mut Tx<'_>) -> Result<()> {
    let reader: bool = sqlx::query_scalar(
        "SELECT NOT rolsuper AND NOT rolbypassrls AND current_setting('default_transaction_read_only')='on'
         FROM pg_catalog.pg_roles WHERE rolname=current_user"
    ).fetch_one(&mut **tx).await?;
    ensure!(reader, "请用默认只读的专用非特权账号连接 main 恢复副本");
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_class c WHERE relnamespace='public'::regnamespace
         AND relname IN ('_sqlx_migrations','life_reminders','agent_goals','agent_goal_dependencies',
                         'agent_goal_checks','agent_goal_delegation_policies','cognitive_events',
                         'cognitive_task_delegations','cognitive_goal_proposals')
         AND relkind='r' AND relpersistence='p' AND NOT relrowsecurity AND NOT relhassubclass
         AND NOT has_table_privilege(c.oid,'INSERT,UPDATE,DELETE,TRUNCATE')
         AND NOT has_any_column_privilege(c.oid,'INSERT,UPDATE')"
    ).fetch_one(&mut **tx).await?;
    ensure!(tables == 9, "源表结构、行级策略或只读权限不匹配");
    let report = lineage::inspect_snapshot(tx).await?;
    ensure!(
        report.state == lineage::State::MainRepeat,
        "需要恰好止于 main #158 的独立恢复库：{report}"
    );
    let hash: String = sqlx::query_scalar(
        "SELECT encode(checksum,'hex') FROM public._sqlx_migrations WHERE version=29",
    )
    .fetch_one(&mut **tx)
    .await?;
    ensure!(hash == lineage::MAIN_158_SHA384, "只支持原始 #158 SQL 字节");
    Ok(())
}

async fn inventory(tx: &mut Tx<'_>) -> Result<Value> {
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status,count(*) FROM public.agent_goals GROUP BY status ORDER BY status",
    )
    .fetch_all(&mut **tx)
    .await?;
    ensure!(
        counts
            .iter()
            .all(|(s, _)| matches!(s.as_str(), "active" | "paused" | "completed" | "failed")),
        "旧目标状态未知"
    );
    let rows: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT status,channel,repeat_rule,count(*) FROM public.life_reminders
         GROUP BY status,channel,repeat_rule ORDER BY 1,2,3",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut reminders = Vec::new();
    for (status, channel, rule, count) in rows {
        ensure!(
            matches!(
                status.as_str(),
                "pending" | "delivering" | "delivered" | "cancelled"
            ) && matches!(channel.as_str(), "local" | "qq" | "both")
                && matches!(rule.as_deref(), None | Some("daily" | "weekdays")),
            "旧提醒状态或规则未知"
        );
        reminders.push(json!({"status":status,"channel":channel,"rule":rule.as_deref().unwrap_or("once"),"count":count}));
    }
    let (checks, policies): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM public.agent_goal_checks WHERE enabled),
                (SELECT count(*) FROM public.agent_goal_delegation_policies WHERE enabled)",
    )
    .fetch_one(&mut **tx)
    .await?;
    let open: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM public.agent_goals g WHERE {OPEN}"
    ))
    .fetch_one(&mut **tx)
    .await?;
    Ok(
        json!({"goal_counts":counts.into_iter().collect::<BTreeMap<_,_>>(),"preliminary_candidates":open,
              "reminders":reminders,"enabled_checks":checks,"enabled_delegation_policies":policies}),
    )
}

fn readable(s: &str) -> bool {
    !s.trim().is_empty()
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        && yq_redact::redact_secrets(s) == s
}

async fn list(tx: &mut Tx<'_>, after: Option<Uuid>, report: &mut Value) -> Result<()> {
    let mut rows: Vec<(Uuid, String, Vec<Uuid>)> = sqlx::query_as(&format!(
        "SELECT id,title,ARRAY(SELECT dependency_id FROM public.agent_goal_dependencies
            WHERE goal_id=g.id ORDER BY dependency_id LIMIT 33)
         FROM public.agent_goals g WHERE {OPEN} AND ($1::uuid IS NULL OR id>$1) ORDER BY id LIMIT 51"
    ))
    .bind(after)
    .fetch_all(&mut **tx)
    .await?;
    report["next_after"] = json!((rows.len() > 50).then(|| rows[49].0));
    rows.truncate(50);
    report["candidates"] = Value::Array(
        rows.into_iter()
            .map(|(id, title, deps)| {
                json!({"id":id,"title":readable(&title).then_some(title),
                "prerequisites":(deps.len()<32).then_some(deps)})
            })
            .collect(),
    );
    Ok(())
}

fn validate_graph(ids: &[Uuid], edges: &[Edge]) -> Result<()> {
    let mut remaining: BTreeSet<_> = ids.iter().copied().collect();
    for (goal, prerequisite) in edges {
        ensure!(
            remaining.contains(goal) && remaining.contains(prerequisite),
            "选择不完整；请核对前置目标 {prerequisite}。不带入未选中或已结束的依赖，也不会剪掉依赖"
        );
    }
    while !remaining.is_empty() {
        let next = remaining
            .iter()
            .copied()
            .find(|id| !edges.iter().any(|(g, p)| g == id && remaining.contains(p)));
        let Some(id) = next else {
            bail!("目标依赖成环，不能复制");
        };
        remaining.remove(&id);
    }
    Ok(())
}

async fn selection(tx: &mut Tx<'_>, ids: &[Uuid]) -> Result<(Vec<Goal>, Vec<Edge>)> {
    let goals: Vec<Goal> = sqlx::query_as(&format!(
        "SELECT id,title,completion_condition,priority,status,updated_at FROM public.agent_goals g
         WHERE id=ANY($1) AND {OPEN} ORDER BY id LIMIT 33"
    ))
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    ensure!(
        goals.iter().map(|g| g.id).eq(ids.iter().copied()),
        "目标不存在、已结束、结果存疑或仍关联任务、核验、待审提议。请先在旧库核实"
    );
    ensure!(
        goals.iter().all(|g| readable(&g.title)
            && readable(&g.completion_condition)
            && (0..=100).contains(&g.priority)),
        "目标含疑似凭据、不可见字符、空值或异常优先级，未复制"
    );
    let edges: Vec<Edge> = sqlx::query_as(
        "SELECT goal_id,dependency_id FROM public.agent_goal_dependencies
         WHERE goal_id=ANY($1) ORDER BY 1,2 LIMIT 1025",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    ensure!(edges.len() <= 1024, "依赖超出范围，未复制");
    validate_graph(ids, &edges)?;
    Ok((goals, edges))
}

async fn write(tx: &mut Tx<'_>, goals: &[Goal], edges: &[Edge]) -> Result<BTreeMap<Uuid, Uuid>> {
    let mut mapping = BTreeMap::new();
    for g in goals {
        let id = Uuid::new_v4();
        let result = sqlx::query(
            "INSERT INTO public.agent_goals(id,title,completion_condition,priority,status)
             VALUES($1,$2,$3,$4,'paused')",
        )
        .bind(id)
        .bind(&g.title)
        .bind(&g.completion_condition)
        .bind(g.priority)
        .execute(&mut **tx)
        .await?;
        ensure!(result.rows_affected() == 1, "目标写入不完整");
        mapping.insert(g.id, id);
    }
    for (goal, prerequisite) in edges {
        let result = sqlx::query(
            "INSERT INTO public.agent_goal_dependencies(goal_id,dependency_id) VALUES($1,$2)",
        )
        .bind(mapping[goal])
        .bind(mapping[prerequisite])
        .execute(&mut **tx)
        .await?;
        ensure!(result.rows_affected() == 1, "依赖写入不完整");
    }
    Ok(mapping)
}

async fn transfer(mut args: Args) -> Result<Value> {
    args.goal.sort_unstable();
    ensure!(
        args.goal.len() <= 32 && !args.goal.windows(2).any(|w| w[0] == w[1]),
        "最多选择 32 个不同的目标"
    );
    let mut source = connect("YQ_MAIN_RESTORE_URL", "_restore").await?;
    let mut old = read_only(&mut source).await?;
    check_source(&mut old).await?;
    let from = identity(&mut old).await?;
    let mut report = json!({"source":from.name,"read_only":true,"kept_on_main":inventory(&mut old).await?, "notice":WARNING});
    if args.goal.is_empty() {
        if args.list {
            list(&mut old, args.after, &mut report).await?;
        }
        old.rollback().await?;
        return Ok(report);
    }
    let (goals, edges) = selection(&mut old, &args.goal).await?;
    old.rollback().await?;
    let mut target = connect("YQ_COMPANION_TRIAL_URL", "_trial").await?;
    let mut new = if args.confirm.is_some() {
        let mut tx = target.begin().await?;
        clean_target::lock_empty(&mut tx).await?;
        tx
    } else {
        let mut tx = read_only(&mut target).await?;
        clean_target::verify_empty(&mut tx).await?;
        tx
    };
    let extra_writes: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_trigger
            WHERE tgrelid IN ('public.agent_goals'::regclass,'public.agent_goal_dependencies'::regclass)
              AND NOT tgisinternal AND tgtype & 4 <> 0)
             OR EXISTS(SELECT FROM pg_catalog.pg_rewrite
            WHERE ev_class IN ('public.agent_goals'::regclass,'public.agent_goal_dependencies'::regclass))"
    ).fetch_one(&mut *new).await?;
    ensure!(!extra_writes, "目标有额外写入规则，请使用新建的标准 3.0 库");
    let to = identity(&mut new).await?;
    report["target"] = json!(to.name);
    report["target_status"] = json!("paused");
    let bytes = serde_json::to_vec(&("carry-goals/1", &from, &to, &report, &goals, &edges))?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    let code = &digest[..24];
    if let Some(confirm) = args.confirm {
        ensure!(
            confirm == code,
            "预览确认码不符或数据、目标、数据库实例已变，请重新核对"
        );
        let mapping = write(&mut new, &goals, &edges).await?;
        new.commit()
            .await
            .map_err(|_| anyhow::anyhow!("提交结果未确认，请先核实目标库，不要自动重试"))?;
        report["read_only"] = json!(false);
        report["old_to_new"] = json!(mapping);
        report["dependencies_copied"] = json!(edges.len());
    } else {
        new.rollback().await?;
        report["goals"] = json!(goals);
        report["dependencies"] = json!(edges);
        report["confirm"] = json!(code);
    }
    Ok(report)
}

fn display(r: &Value) {
    let main = &r["kept_on_main"];
    let counts = &main["goal_counts"];
    let count = |s: &str| counts[s].as_u64().unwrap_or_default();
    println!("main 隔离副本 {} · 只读", r["source"]);
    println!(
        "进行中 {}，暂停 {}，已完成 {}，失败 {}。初筛候选 {}，仍需核对正文和依赖。",
        count("active"),
        count("paused"),
        count("completed"),
        count("failed"),
        main["preliminary_candidates"]
    );
    println!(
        "留在旧库：{} 项核验授权、{} 项委托策略（仅统计启用中）。",
        main["enabled_checks"], main["enabled_delegation_policies"]
    );
    for row in main["reminders"].as_array().into_iter().flatten() {
        let rule = match row["rule"].as_str() {
            Some("daily") => "每天",
            Some("weekdays") => "工作日",
            _ => "一次",
        };
        let state = match row["status"].as_str() {
            Some("delivering") => "在途，结果未知",
            Some("pending") => "待投递",
            Some("delivered") => "旧库标记已投递",
            _ => "已取消",
        };
        println!(
            "  {rule} · {} · {state}：{} 条",
            row["channel"], row["count"]
        );
    }
    println!("{WARNING}");
    if let Some(map) = r["old_to_new"].as_object() {
        println!(
            "已写入 {}，{} 项全部暂停，保留 {} 条依赖。旧编号 → 新编号：",
            r["target"],
            map.len(),
            r["dependencies_copied"]
        );
        for (old, new) in map {
            println!("  {old} → {new}");
        }
    } else if let Some(goals) = r["goals"].as_array() {
        println!(
            "预览 → {} · 尚未写入。下列旧内容仅供核对，不代表授权：",
            r["target"]
        );
        for g in goals {
            println!(
                "  {} · {} · 优先级 {} · 原状态 {}\n    完成条件：{}",
                g["id"], g["title"], g["priority"], g["status"], g["completion_condition"]
            );
        }
        for edge in r["dependencies"].as_array().into_iter().flatten() {
            println!("  {} 依赖 {}", edge[0], edge[1]);
        }
        println!(
            "仅当逐项核对无误时，在原命令末尾加 --confirm {}",
            r["confirm"]
        );
    } else if let Some(rows) = r["candidates"].as_array() {
        for row in rows {
            println!(
                "  {} · {} · 前置 {}",
                row["id"], row["title"], row["prerequisites"]
            );
        }
        if !r["next_after"].is_null() {
            println!("下一页：--list --after {}", r["next_after"]);
        }
        println!(
            "每个目标及前置项都要用 --goal 编号 显式选择。null 表示内容不可展示或前置项过多。"
        );
    } else {
        println!("仅在私人终端用 --list 查看旧标题和编号。");
    }
}

pub async fn run(args: Args) -> Result<()> {
    let json = args.json;
    let report = transfer(args).await.map_err(|e| {
        if e.is::<sqlx::Error>() {
            anyhow::anyhow!("数据库核对或写入失败，请检查独立连接、读写权限、数据结构和锁状态")
        } else {
            e
        }
    })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        display(&report);
    }
    Ok(())
}
