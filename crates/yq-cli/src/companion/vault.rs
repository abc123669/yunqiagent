//! Minimum-necessary transfer, not a database dump or executable backup.
//! Only verifiable personal fragments are eligible. No chats from others,
//! model replies, tool traces, credentials, jobs, reminders or grants.
mod envelope;
mod restore;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::path::PathBuf;

const SCHEMA: &str = "yunqi.companion/1";
const MAX_ROWS: usize = 100_000;

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// 生成独立随机密钥文件，禁止覆盖。务必与密文分开保管
    Key { out: PathBuf },
    /// 加密导出可核对的经历、偏好、已确认联系、旅程与步骤，不导出任何授权
    Seal {
        out: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },
    /// 仅恢复本人手帐到停用的空库；旅程暂停、所有机器与执行授权留空
    Restore {
        file: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        confirm: String,
    },
    /// 离线校验密钥、密文和格式，只输出计数与本文件确认码
    Inspect {
        file: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    schema: String,
    created_at: DateTime<Utc>,
    records: Vec<Record>,
    preferences: Vec<Vote>,
    links: Vec<(i64, i64)>,
    paths: Vec<Journey>,
    steps: Vec<Step>,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct Record {
    turn_no: i64,
    noticed_at: DateTime<Utc>,
    origin: String,
    group_tag: String,
    quote: String,
    topic: String,
    facet: String,
    lane: String,
    state: String,
    target: Option<String>,
    offered_at: Option<DateTime<Utc>>,
}
#[derive(Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct Vote {
    turn_no: i64,
    noticed_at: DateTime<Utc>,
    origin: String,
    group_tag: String,
    quote: String,
}
#[derive(Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct Journey {
    id: i64,
    topic: String,
    purpose: String,
    status: String,
    cadence_hours: i32,
    attention: i16,
    planning_epoch: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}
#[derive(Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct Step {
    id: i64,
    path_id: i64,
    title: String,
    after_id: Option<i64>,
    due_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    settled_at: Option<DateTime<Utc>>,
    status: String,
    confirmed_epoch: i64,
    done_when: Option<String>,
}

impl Snapshot {
    fn check(&self) -> Result<()> {
        ensure!(self.schema == SCHEMA, "不支持的手帐版本");
        ensure!(
            self.records.len()
                + self.preferences.len()
                + self.links.len()
                + self.paths.len()
                + self.steps.len()
                <= MAX_ROWS,
            "数量超过上限，不会静默截断。请改用离线全库备份"
        );
        let mut prev = 0;
        for e in &self.records {
            ensure!(
                e.turn_no > prev && crate::continuity::portable_text(&e.quote),
                "手帐中存在不可转移的片段"
            );
            prev = e.turn_no;
        }
        prev = 0;
        for v in &self.preferences {
            ensure!(
                v.turn_no > prev && crate::continuity::portable_vote(&v.quote).is_some(),
                "偏好不再适用"
            );
            prev = v.turn_no;
        }
        for p in &self.paths {
            ensure!(yq_companion::topic(&p.topic)? == p.topic, "无效的旅程话题");
            yq_companion::line(&p.purpose, 360)?;
        }
        for s in &self.steps {
            yq_companion::line(&s.title, 360)?;
            if let Some(done) = &s.done_when {
                yq_companion::line(done, 180)?;
            }
        }
        Ok(())
    }

    fn manifest(&self) -> Value {
        json!({"schema":self.schema,"created_at":self.created_at,"records":self.records.len(),
            "preferences":self.preferences.len(),"links":self.links.len(),"paths":self.paths.len(),
            "steps":self.steps.len(),"execution_authority":false,
            "excludes":"静音和隐藏内容、整段会话、模型回答、密钥与配置、通知、任务、草稿、接力点及历史授权"})
    }
}

async fn collect(pool: &PgPool) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let cap = MAX_ROWS as i64 + 1;
    // A missing or muted latest source excludes its entire lane, otherwise
    // restoring only an earlier row would silently reverse a correction.
    let records = sqlx::query_as::<_, Record>(
        "WITH eligible AS MATERIALIZED (
           SELECT s.* FROM companion_sources s
           WHERE NOT EXISTS(SELECT FROM companion_quiet_topics m WHERE
             strpos(lower(s.topic),m.topic)>0 OR strpos(lower(s.target),m.topic)>0 OR
             strpos(lower(s.facet),m.topic)>0 OR strpos(lower(s.quote),m.topic)>0)
           AND NOT EXISTS(SELECT FROM companion_veiled v WHERE v.turn_no=s.turn_no)
         ), present AS MATERIALIZED (
             SELECT h.* FROM companion_heads h JOIN eligible cur ON cur.turn_no=h.turn_no
         )
         SELECT e.turn_no,e.noticed_at,e.origin,md5(e.session_id::text) AS group_tag,e.quote,
                e.topic,e.facet,e.lane,e.state,e.target,
                CASE WHEN e.turn_no=h.turn_no THEN h.offered_at END AS offered_at
         FROM eligible e LEFT JOIN present h USING(topic,lane,facet)
         WHERE e.lane='episode' OR h.turn_no IS NOT NULL AND e.turn_no<=h.turn_no
         ORDER BY e.turn_no LIMIT $1",
    )
    .bind(cap)
    .fetch_all(&mut *tx)
    .await?;
    // Select one correction per UTC day BEFORE verifying sources, as on the
    // live desk. A missing last vote must not revive an earlier same-day vote
    // when a fresh machine rebuilds the profile from this file.
    let preferences = sqlx::query_as::<_, Vote>(
        "WITH anchors AS MATERIALIZED (
           SELECT DISTINCT ON (scope,axis) * FROM companion_tuning WHERE mode<>'correction'
           ORDER BY scope,axis,turn_no DESC
         ), daily AS (
           SELECT DISTINCT ON (scope,axis,(noticed_at AT TIME ZONE 'UTC')::date) *
           FROM companion_tuning WHERE mode='correction' AND noticed_at>=now()-interval '120 days'
           ORDER BY scope,axis,(noticed_at AT TIME ZONE 'UTC')::date,turn_no DESC
         ), recent AS (
           SELECT * FROM anchors
           UNION ALL
           SELECT d.* FROM daily d LEFT JOIN anchors a USING(scope,axis)
           WHERE a.turn_no IS NULL OR d.turn_no>a.turn_no
         )
         SELECT t.turn_no,t.noticed_at,t.origin,md5(s.session_id::text) AS group_tag,s.content AS quote
         FROM recent t JOIN sessions s ON s.id=t.source_id AND s.role='user'
          AND s.companion_origin=t.origin AND md5(s.session_id::text || ':' || s.content)=t.source_hash
         WHERE NOT EXISTS(SELECT FROM companion_quiet_topics m WHERE
           strpos(lower(t.scope),m.topic)>0 OR strpos(lower(s.content),m.topic)>0)
         ORDER BY t.turn_no LIMIT $1",
    )
    .bind(cap)
    .fetch_all(&mut *tx)
    .await?;
    let links = sqlx::query_as(
        "SELECT earlier,later FROM companion_threads WHERE state='kept' ORDER BY id LIMIT $1",
    )
    .bind(cap)
    .fetch_all(&mut *tx)
    .await?;
    // If one of its steps contains muted material, omit the whole journey,
    // never silently change a dependency or turn a paused plan into a new one.
    let paths = sqlx::query_as::<_, Journey>(
        "SELECT p.* FROM companion_paths p WHERE NOT EXISTS(
           SELECT FROM companion_quiet_topics m WHERE strpos(lower(p.topic),m.topic)>0
           OR strpos(lower(p.purpose),m.topic)>0 OR EXISTS(
             SELECT FROM companion_steps s WHERE s.path_id=p.id AND
              (strpos(lower(s.title),m.topic)>0 OR strpos(lower(s.done_when),m.topic)>0)))
         ORDER BY p.id LIMIT $1",
    )
    .bind(cap)
    .fetch_all(&mut *tx)
    .await?;
    let ids = paths.iter().map(|p| p.id).collect::<Vec<_>>();
    let steps = sqlx::query_as::<_, Step>(
        "SELECT * FROM companion_steps WHERE path_id=ANY($1) ORDER BY id LIMIT $2",
    )
    .bind(ids)
    .bind(cap)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let snapshot = Snapshot {
        schema: SCHEMA.into(),
        created_at: Utc::now(),
        records,
        preferences,
        links,
        paths,
        steps,
    };
    snapshot.check()?;
    Ok(snapshot)
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn offline(action: &Action) -> Result<Option<Value>> {
    match action {
        Action::Key { out } => {
            envelope::generate(out)?;
            Ok(Some(
                json!({"key_created":true,"warning":"密钥与密文请分开保管；不上传、不提交到版本库。"}),
            ))
        }
        Action::Inspect { file, key } => {
            let (snapshot, hash) = envelope::open(file, key)?;
            let mut details = snapshot.manifest();
            details["sha256"] = json!(hash);
            details["confirm"] = json!(&hash[..16]);
            Ok(Some(details))
        }
        Action::Seal { .. } | Action::Restore { .. } => Ok(None),
    }
}

pub async fn run(pool: &PgPool, action: Action) -> Result<Value> {
    match action {
        Action::Restore { file, key, confirm } => {
            let (snapshot, hash) = envelope::open(&file, &key)?;
            ensure!(
                hash.starts_with(&confirm) && confirm.len() == 16,
                "请先检查文件并核对确认码"
            );
            restore::apply(pool, &snapshot, &hash).await?;
            let mut details = snapshot.manifest();
            details["restored"] = json!(true);
            details["note"] = json!("未结束的旅程现为暂停；按需手动恢复。未恢复任何旧授权。");
            Ok(details)
        }
        Action::Seal { out, key } => {
            let snapshot = collect(pool).await?;
            envelope::seal(&out, &key, &snapshot)?;
            Ok(snapshot.manifest())
        }
        local => Ok(offline(&local)?.expect("offline action")),
    }
}
