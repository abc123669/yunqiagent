//! Consent-bound studio. Only a narrow projection can leave the database.
//! Untrusted drafts are never put in a prompt, fed to tools or added to a
//! plan until an explicit review of that exact payload and current version.
pub mod tickets;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeSet;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A ticket cannot be silently repurposed by changing the system task,
/// endpoint, model or approved response budget after it was issued.
pub fn route(endpoint: &str, model: &str, limit: u32, instructions: &str) -> String {
    digest(format!("studio/v2\0{endpoint}\0{model}\0{limit}\0{instructions}").as_bytes())
}

#[derive(Debug, sqlx::FromRow, Serialize)]
pub struct Brief {
    #[serde(skip)]
    pub path_id: i64,
    #[serde(skip)]
    pub version: i64,
    #[serde(skip)]
    pub basis: String,
    pub topic: String,
    pub purpose: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
}

impl Brief {
    pub fn seal(&self, route: &str) -> Result<String> {
        let bytes = serde_json::to_vec(&(self.path_id, self.version, &self.basis, route, self))?;
        Ok(digest(&bytes)[..16].to_string())
    }
    pub fn input(&self) -> Result<String> {
        for s in [Some(&self.topic), Some(&self.purpose), self.next.as_ref()]
            .into_iter()
            .flatten()
        {
            safe(s, 360)?;
        }
        Ok(serde_json::to_string(self)?)
    }
}

fn safe(text: &str, max: usize) -> Result<String> {
    let s = super::line(text, max)?;
    let lower = s.to_lowercase();
    ensure!(
        !s.starts_with(['/', '!', '$', '@'])
            && !s.contains(['\\', '\u{0060}', '｜', '\u{2028}', '\u{2029}'])
            && ![
                "http:",
                "https:",
                "www.",
                "mailto:",
                "file:",
                "system:",
                "assistant:",
                "tool_call",
                "ghp_",
                "bearer ",
                "api_key",
                "密码",
                "密钥",
                "验证码",
                "下载运行",
                "执行命令",
                "调用工具"
            ]
            .iter()
            .any(|hint| lower.contains(hint)),
        "草稿含无法安全展示或转交的内容"
    );
    Ok(s)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedStep {
    pub title: String,
    pub done_when: String,
    pub after: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub title: String,
    pub paragraphs: Vec<String>,
    pub based_on: Vec<String>,
    pub question: Option<String>,
    pub steps: Vec<ProposedStep>,
}

impl Artifact {
    /// 'after' is a one-based earlier position, not a database identifier.
    /// A data label must exist in the exact brief. Citations constrain input
    /// provenance; they are not proof of semantic truth.
    pub fn parse(raw: &str, brief: &Brief) -> Result<Self> {
        ensure!(raw.len() <= 16384, "草稿超限");
        let mut item: Self =
            serde_json::from_str(raw).map_err(|_| anyhow::anyhow!("草稿结构无效"))?;
        item.title = safe(&item.title, 100)?;
        ensure!(
            (1..=8).contains(&item.paragraphs.len()) && (1..=6).contains(&item.steps.len()),
            "草稿长度无效"
        );
        for p in &mut item.paragraphs {
            *p = safe(p, 420)?;
        }
        let inputs = serde_json::to_value(brief)?;
        ensure!(
            item.based_on.iter().any(|x| x == "purpose")
                && item.based_on.iter().all(|key| inputs.get(key).is_some())
                && item.based_on.iter().collect::<BTreeSet<_>>().len() == item.based_on.len(),
            "缺少输入依据或引用了不存在的依据"
        );
        if let Some(q) = &mut item.question {
            *q = safe(q, 150)?;
        }
        let mut titles = BTreeSet::new();
        for (index, step) in item.steps.iter_mut().enumerate() {
            step.title = safe(&step.title, 180)?;
            step.done_when = safe(&step.done_when, 180)?;
            ensure!(
                !matches!(
                    step.done_when.as_str(),
                    "验收标准" | "可由本人验收的标准" | "完成条件"
                ) && step.title != step.done_when,
                "缺少具体的验收条件"
            );
            ensure!(
                titles.insert(step.title.to_lowercase())
                    && step
                        .after
                        .is_none_or(|parent| (1..=index).contains(&parent)),
                "步骤重复或依赖不是前置步骤"
            );
        }
        Ok(item)
    }
}

const BRIEF: &str = agenda_sql!(
    "SELECT * FROM companion_brief WHERE path_id=$1 AND path_id IN (SELECT id FROM visible)"
);
const DRAFT: &str = agenda_sql!("SELECT * FROM visible_drafts WHERE id=$1");

pub async fn preview(pool: &PgPool, id: i64) -> Result<Brief> {
    let b: Brief = sqlx::query_as(BRIEF)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .context("旅程不可见、暂休、决定已撤回或下一步需要复核")?;
    b.input()?;
    Ok(b)
}

pub struct Reservation {
    pub id: i64,
    pub brief: Brief,
}

pub(crate) async fn reserve_locked(
    tx: &mut Transaction<'_, Postgres>,
    brief: Brief,
    route: &str,
    origin: &str,
) -> Result<Reservation> {
    brief.input()?;
    sqlx::query(
        "UPDATE companion_drafts SET state='obsolete',payload=NULL
        WHERE path_id=$1 AND state IN ('reserved','ready') AND (basis<>$2 OR expires_at<=now()
          OR (state='reserved' AND started_at<now()-interval '3 minutes'))",
    )
    .bind(brief.path_id)
    .bind(&brief.basis)
    .execute(&mut **tx)
    .await?;
    let id = sqlx::query_scalar(
        "INSERT INTO companion_drafts(path_id,version,basis,route,state,origin)
        VALUES($1,$2,$3,$4,'reserved',$5) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(brief.path_id)
    .bind(brief.version)
    .bind(&brief.basis)
    .bind(route)
    .bind(origin)
    .fetch_optional(&mut **tx)
    .await?
    .context("这份依据已有草稿或正在准备")?;
    Ok(Reservation { id, brief })
}

pub async fn reserve(pool: &PgPool, id: i64, route: &str, seal: &str) -> Result<Reservation> {
    let mut tx = pool.begin().await?;
    crate::paths::lock(&mut tx, id, None).await?;
    let brief: Brief = sqlx::query_as(BRIEF)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("当前旅程暂时不能准备草稿")?;
    ensure!(
        brief.seal(route)? == seal,
        "依据或模型目的地有变，请重新预览"
    );
    let r = reserve_locked(&mut tx, brief, route, "manual").await?;
    tx.commit().await?;
    Ok(r)
}

pub async fn fail(pool: &PgPool, id: i64, tokens: Option<u32>) -> Result<()> {
    // Billable text may be invalid. Preserve provider-reported usage,
    // even if the owner dismissed the request while it was in flight.
    sqlx::query(
        "UPDATE companion_drafts SET tokens=COALESCE(tokens,$2),
        state=CASE WHEN state='reserved' THEN 'failed' ELSE state END WHERE id=$1",
    )
    .bind(id)
    .bind(tokens.map(i64::from))
    .execute(pool)
    .await?;
    Ok(())
}

/// The network operation never holds a DB lock. Revalidate again afterwards.
pub async fn publish(
    pool: &PgPool,
    r: Reservation,
    item: Artifact,
    tokens: Option<u32>,
) -> Result<()> {
    let value = serde_json::to_value(&item)?;
    let mut tx = pool.begin().await?;
    crate::paths::lock(&mut tx, r.brief.path_id, None).await?;
    let ok = sqlx::query(agenda_sql!(
        "UPDATE companion_drafts d SET state='ready',payload=$2,tokens=$3
         FROM companion_publishable b WHERE d.id=$1 AND b.id=d.id AND d.state='reserved'
           AND d.path_id IN (SELECT id FROM visible)"
    ))
    .bind(r.id)
    .bind(value)
    .bind(tokens.map(i64::from))
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !ok {
        sqlx::query(
            "UPDATE companion_drafts SET tokens=COALESCE(tokens,$2),
            state=CASE WHEN state='reserved' THEN 'obsolete' ELSE state END WHERE id=$1",
        )
        .bind(r.id)
        .bind(tokens.map(i64::from))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    ensure!(ok, "生成期间依据发生变化，已放弃草稿");
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Draft {
    pub id: i64,
    pub path_id: i64,
    pub version: i64,
    pub origin: String,
    pub topic: String,
    pub purpose: String,
    pub next: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub goal: Option<String>,
    pub started_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub tokens: Option<i64>,
    pub payload: serde_json::Value,
    #[sqlx(default)]
    pub review: String,
}

impl Draft {
    fn seal(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&(
            self.id,
            self.path_id,
            self.version,
            &self.payload,
        ))?)[..16]
            .to_string())
    }
}

pub async fn read(pool: &PgPool, id: i64) -> Result<Draft> {
    let mut d: Draft = sqlx::query_as(DRAFT)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .context("没有该草稿，或它已经不再适用")?;
    d.review = d.seal()?;
    Ok(d)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Summary {
    pub id: i64,
    pub path_id: i64,
    pub topic: String,
    pub title: String,
    pub origin: String,
    pub expires_at: DateTime<Utc>,
}

pub async fn list(pool: &PgPool) -> Result<Vec<Summary>> {
    Ok(sqlx::query_as(agenda_sql!(
        "SELECT id,path_id,topic,payload->>'title' AS title,origin,expires_at
        FROM visible_drafts ORDER BY started_at DESC,id DESC LIMIT 32"
    ))
    .fetch_all(pool)
    .await?)
}

pub async fn dismiss(pool: &PgPool, id: i64) -> Result<()> {
    let n = sqlx::query(
        "UPDATE companion_drafts SET state='dismissed',payload=NULL
        WHERE id=$1 AND state IN ('reserved','ready','obsolete','failed')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    ensure!(n.rows_affected() == 1, "没有可放弃的草稿");
    Ok(())
}

/// One version bump for the whole DAG; duplicate adoption, stale approvals
/// and any insertion failure cannot leave a partial plan.
pub async fn adopt(pool: &PgPool, id: i64, review: &str) -> Result<Vec<crate::paths::Step>> {
    let mut tx = pool.begin().await?;
    let path_id: i64 = sqlx::query_scalar("SELECT path_id FROM companion_drafts WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("没有该草稿")?;
    crate::paths::lock(&mut tx, path_id, None).await?;
    let d: Draft = sqlx::query_as(DRAFT)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("草稿已失效或已处理")?;
    ensure!(d.seal()? == review, "请核对这份草稿再采纳");
    let b: Brief = sqlx::query_as(BRIEF)
        .bind(path_id)
        .fetch_one(&mut *tx)
        .await?;
    let item = Artifact::parse(&d.payload.to_string(), &b)?;
    let adopted = sqlx::query(agenda_sql!(
        "UPDATE companion_drafts d SET state='adopted' FROM companion_brief b
        WHERE d.id=$1 AND d.state='ready' AND d.expires_at>clock_timestamp()
         AND d.id IN (SELECT id FROM visible_drafts)
         AND b.path_id=d.path_id AND b.basis=d.basis AND b.version=d.version RETURNING d.id"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    ensure!(adopted.is_some(), "草稿已过期或已变化");
    let mut results: Vec<crate::paths::Step> = Vec::new();
    let path = crate::paths::bump(&mut tx, path_id).await?;
    for s in item.steps {
        let parent = s.after.map(|n| results[n - 1].id);
        let step = sqlx::query_as::<_, crate::paths::Step>(
            "INSERT INTO companion_steps(path_id,title,after_id,draft_id,done_when)
             VALUES($1,$2,$3,$4,$5) RETURNING *",
        )
        .bind(path_id)
        .bind(s.title)
        .bind(parent)
        .bind(id)
        .bind(s.done_when)
        .fetch_one(&mut *tx)
        .await?;
        crate::paths::log(&mut tx, &path, "adopted_step", Some(step.id)).await?;
        results.push(step);
    }
    tx.commit().await?;
    Ok(results)
}
