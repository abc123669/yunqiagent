//! Restore one verified owner capsule into a clean database. IDs are mapped,
//! not replayed. No stored SQL, external jobs, authority or auto-resume.
use super::{Record, Snapshot};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Default)]
struct Mapping {
    session: BTreeMap<String, Uuid>,
    episode: BTreeMap<i64, i64>,
    path: BTreeMap<i64, i64>,
    step: BTreeMap<i64, i64>,
}

struct Fragment<'a> {
    group: &'a str,
    at: DateTime<Utc>,
    origin: &'a str,
    text: &'a str,
}

impl Mapping {
    async fn source(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        import: Uuid,
        f: Fragment<'_>,
    ) -> Result<i64> {
        ensure!(
            f.group.len() == 32 && f.group.bytes().all(|c| c.is_ascii_hexdigit()),
            "来源分组格式错误"
        );
        ensure!(
            matches!(f.origin, "repl" | "desktop" | "tui" | "onebot" | "official"),
            "入口无效"
        );
        let sid = *self
            .session
            .entry(f.group.to_owned())
            .or_insert_with(Uuid::new_v4);
        Ok(sqlx::query_scalar(
            "INSERT INTO sessions(session_id,role,content,created_at,companion_origin,companion_import)
             VALUES($1,'user',$2,$3,$4,$5) RETURNING id")
            .bind(sid).bind(f.text).bind(f.at).bind(f.origin).bind(import)
            .fetch_one(&mut **tx).await?)
    }
}

fn validate_record(e: &Record) -> Result<Vec<String>> {
    use yq_memory::continuity::Kind;
    let (parsed, _) = crate::continuity::portable_events(&e.quote)
        .into_iter()
        .find(|(_, fragment)| *fragment == e.quote)
        .context("原话不再符合可信片段规则")?;
    let (lane, state) = match parsed.kind {
        Kind::Named => ("alias", "named"),
        Kind::Decided => ("choice", "decided"),
        Kind::Withdrawn => ("choice", "withdrawn"),
        Kind::Open => ("loop", "open"),
        Kind::Done => ("loop", "done"),
        Kind::Cancelled => ("loop", "cancelled"),
        Kind::Episode => ("episode", "recalled"),
    };
    ensure!(
        e.lane == lane && e.state == state && e.target == parsed.target,
        "证据与事件类型不符"
    );
    if lane != "episode" {
        ensure!(
            crate::continuity::portable_topic(&e.topic).as_ref() == Some(&e.topic),
            "异常话题"
        );
    }
    if !e.facet.is_empty() {
        ensure!(
            e.facet.chars().count() <= 80
                && e.facet
                    .chars()
                    .all(|c| c.is_alphanumeric() || " .-_/+#".contains(c)),
            "异常属性"
        );
    }
    ensure!(
        parsed.facet.is_empty() || parsed.facet == e.facet,
        "属性与原话不符"
    );
    Ok(parsed.terms)
}

pub(super) async fn apply(pool: &PgPool, data: &Snapshot, hash: &str) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("LOCK TABLE companion_imports, sessions, companion_events, companion_paths,
            companion_muted,companion_tuning, memories, agent_goals, distributed_tasks,
            distributed_workers,hub_tasks,life_reminders,world_facts IN SHARE ROW EXCLUSIVE MODE NOWAIT")
        .execute(&mut *tx).await.context("恢复只适用于停止服务的空库")?;
    let occupied: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM companion_imports) OR
            EXISTS(SELECT FROM sessions) OR EXISTS(SELECT FROM companion_events) OR
            EXISTS(SELECT FROM companion_tuning) OR EXISTS(SELECT FROM companion_paths) OR
            EXISTS(SELECT FROM companion_muted) OR EXISTS(SELECT FROM memories) OR
            EXISTS(SELECT FROM distributed_tasks) OR EXISTS(SELECT FROM distributed_workers) OR
            EXISTS(SELECT FROM hub_tasks) OR EXISTS(SELECT FROM agent_goals) OR
            EXISTS(SELECT FROM life_reminders) OR EXISTS(SELECT FROM world_facts)",
    )
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !occupied,
        "目标已有个人内容或工作记录；拒绝覆盖、合并或重复恢复"
    );
    let import = Uuid::new_v4();
    sqlx::query("INSERT INTO companion_imports(id,digest,format,recorded_at) VALUES($1,$2,$3,$4)")
        .bind(import)
        .bind(hash)
        .bind(&data.schema)
        .bind(data.created_at)
        .execute(&mut *tx)
        .await?;
    let mut map = Mapping::default();
    for e in &data.records {
        let terms = validate_record(e)?;
        let source = map
            .source(
                &mut tx,
                import,
                Fragment {
                    group: &e.group_tag,
                    at: e.noticed_at,
                    origin: &e.origin,
                    text: &e.quote,
                },
            )
            .await?;
        let no: i64 = sqlx::query_scalar(
            "INSERT INTO companion_events(turn_no,noticed_at,origin,source_id,source_hash,
                topic,facet,lane,state,target,terms,char_start,char_count)
            SELECT nextval('companion_turn_order'),$2,companion_origin,id,
                md5(session_id::text || ':' || content),$3,$4,$5,$6,$7,$8,1,char_length(content)
            FROM sessions WHERE id=$1 RETURNING turn_no",
        )
        .bind(source)
        .bind(e.noticed_at)
        .bind(&e.topic)
        .bind(&e.facet)
        .bind(&e.lane)
        .bind(&e.state)
        .bind(&e.target)
        .bind(terms)
        .fetch_one(&mut *tx)
        .await?;
        if e.lane == "episode" {
            map.episode.insert(e.turn_no, no);
        } else {
            sqlx::query(
                "INSERT INTO companion_heads(topic,lane,facet,turn_no,cues,offered_at)
             VALUES($1,$2,$3,$4,ARRAY[left($1,2)],$5)
             ON CONFLICT (topic,lane,facet) DO UPDATE SET
                turn_no=excluded.turn_no,offered_at=excluded.offered_at",
            )
            .bind(&e.topic)
            .bind(&e.lane)
            .bind(&e.facet)
            .bind(no)
            .bind(e.offered_at)
            .execute(&mut *tx)
            .await?;
        }
    }
    // Do not resurface previously declined connections just because this
    // machine is new. Fresh memories may still connect to old ones.
    sqlx::query("DELETE FROM companion_unfold WHERE turn_no IN
        (SELECT e.turn_no FROM companion_events e JOIN sessions s ON s.id=e.source_id WHERE s.companion_import=$1)")
        .bind(import).execute(&mut *tx).await?;
    for (a, b) in &data.links {
        let left = map.episode.get(a).context("联系缺少早期记录")?;
        let right = map.episode.get(b).context("联系缺少后续记录")?;
        sqlx::query(
            "INSERT INTO companion_bridges(earlier,later,state,decided_at)
               VALUES($1,$2,'kept',now())",
        )
        .bind(left)
        .bind(right)
        .execute(&mut *tx)
        .await?;
    }
    for v in &data.preferences {
        let signal = crate::continuity::portable_vote(&v.quote).context("偏好缺少依据")?;
        let source = map
            .source(
                &mut tx,
                import,
                Fragment {
                    group: &v.group_tag,
                    at: v.noticed_at,
                    origin: &v.origin,
                    text: &v.quote,
                },
            )
            .await?;
        sqlx::query(
            "INSERT INTO companion_tuning(turn_no,noticed_at,source_id,source_hash,origin,scope,axis,mode,value)
             SELECT nextval('companion_turn_order'),$2,id,md5(session_id::text || ':' || content),
                  companion_origin,$3,$4,$5,$6 FROM sessions WHERE id=$1")
            .bind(source).bind(v.noticed_at).bind(signal.scope).bind(signal.axis).bind(signal.mode).bind(signal.value)
            .execute(&mut *tx).await?;
    }
    for p in &data.paths {
        ensure!(
            p.planning_epoch >= 0 && matches!(p.status.as_str(), "active" | "paused" | "done"),
            "异常旅程"
        );
        let status = if p.status == "done" { "done" } else { "paused" };
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO companion_paths(topic,purpose,cadence_hours,
            attention,planning_epoch,status,created_at,updated_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
        )
        .bind(&p.topic)
        .bind(&p.purpose)
        .bind(p.cadence_hours)
        .bind(p.attention)
        .bind(p.planning_epoch)
        .bind(status)
        .bind(p.created_at)
        .bind(p.updated_at)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(map.path.insert(p.id, id).is_none(), "旅程编号重复");
        sqlx::query(
            "INSERT INTO companion_path_log(path_id,actor,action,version)
                VALUES($1,'owner','restored',1)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    for s in &data.steps {
        let path = map.path.get(&s.path_id).context("缺少步骤对应的旅程")?;
        let after = s
            .after_id
            .map(|id| map.step.get(&id).copied().context("缺少相应的前置步骤"))
            .transpose()?;
        let step: i64 = sqlx::query_scalar(
            "INSERT INTO companion_steps(path_id,title,after_id,due_at,
              created_at,settled_at,status,done_when) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
        )
        .bind(path)
        .bind(&s.title)
        .bind(after)
        .bind(s.due_at)
        .bind(s.created_at)
        .bind(s.settled_at)
        .bind(&s.status)
        .bind(&s.done_when)
        .fetch_one(&mut *tx)
        .await?;
        // The insertion trigger stamps today's epoch. Put the original
        // checkpoint back so an obsolete step stays quarantined on restore.
        let n = sqlx::query(
            "UPDATE companion_steps SET confirmed_epoch=$2
                     WHERE id=$1 AND $2 BETWEEN 0 AND confirmed_epoch",
        )
        .bind(step)
        .bind(s.confirmed_epoch)
        .execute(&mut *tx)
        .await?;
        ensure!(
            n.rows_affected() == 1 && map.step.insert(s.id, step).is_none(),
            "步骤版本或编号不符"
        );
    }
    tx.commit().await?;
    Ok(())
}
