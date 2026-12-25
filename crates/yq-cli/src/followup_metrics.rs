//! Only operator-scoped numeric observations are eligible. No chat text goes
//! to a planner. An open interest is a pointer to a user row, not a task.
use crate::presence::contains;
use anyhow::{Result, ensure};
use chrono::{DateTime, Local, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub async fn configure(
    pool: &PgPool,
    chat: &str,
    subject: &str,
    predicate: &str,
    options: Option<(&str, &str, f64)>,
) -> Result<()> {
    ensure!(
        chat.starts_with("oc_") && !chat.contains(char::is_whitespace),
        "需要精确的飞书私聊 chat_id"
    );
    let id = crate::api_session_id(&crate::feishu::session_label(chat));
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM companion_watches WHERE session_id=$1 AND subject=$2 AND predicate=$3",
    )
    .bind(id)
    .bind(subject)
    .bind(predicate)
    .execute(&mut *tx)
    .await?;
    if let Some((topic, unit, minimum)) = options {
        ensure!(
            minimum.is_finite()
                && minimum > 0.
                && (2..=60).contains(&topic.chars().count())
                && (1..=16).contains(&unit.chars().count())
                && !topic.contains(char::is_control)
                && !unit.contains(char::is_control),
            "检查主题、单位和有意义的最小差值"
        );
        let created = sqlx::query(
            "INSERT INTO companion_watches(session_id,subject,predicate,topic,unit,min_change)
            SELECT $1,$2,$3,$4,$5,$6 FROM companion_peers WHERE session_id=$1 AND private",
        )
        .bind(id)
        .bind(subject)
        .bind(predicate)
        .bind(topic)
        .bind(unit)
        .bind(minimum)
        .execute(&mut *tx)
        .await?;
        ensure!(
            created.rows_affected() == 1,
            "先让已授权用户在对应飞书私聊中发一条消息"
        );
    }
    tx.commit().await?;
    Ok(())
}

fn related(topic: &str, text: &str) -> bool {
    let t = text.to_lowercase().replace(char::is_whitespace, "");
    let k = topic.to_lowercase().replace(char::is_whitespace, "");
    if t.contains(&k) {
        return true;
    }
    let grams = yq_memory::search::bigrams(&k);
    let hits = grams.iter().filter(|g| t.contains(g.as_str())).count();
    hits >= 2 && 2 * hits >= grams.len()
}

pub fn unfinished(t: &str) -> bool {
    contains(
        t,
        &[
            "哪天",
            "有空",
            "找时间",
            "以后",
            "回头",
            "改天",
            "还得",
            "想想办法",
            "想弄清",
            "还没搞定",
            "再研究",
            "再看看",
            "之后再",
            "迟早得",
            "待解决",
            "得再想",
            "还想",
            "值得关注",
            "等结果",
            "有进展",
            "想知道",
        ],
    ) && !contains(
        t,
        &[
            "不用跟",
            "别管",
            "不想",
            "解决了",
            "别提醒",
            "不关注",
            "忘记",
            "不要",
            "如果",
            "比如",
            "举例",
        ],
    )
}

pub async fn open(
    tx: &mut Transaction<'_, Postgres>,
    session: Uuid,
    source: i64,
    text: &str,
) -> Result<()> {
    if !unfinished(text) {
        return Ok(());
    }
    let watches=sqlx::query_as::<_,(Uuid,String,i64)>("SELECT m.id,m.topic,w.revision FROM companion_watches m
        JOIN companion_consent p ON p.session_id=m.session_id AND p.enabled
        JOIN world_facts w USING(subject,predicate)
        WHERE m.session_id=$1 AND w.evidence='observed' AND jsonb_typeof(w.value)='number'
        AND EXISTS(SELECT 1 FROM world_fact_history h WHERE (h.subject,h.predicate,h.revision)=(w.subject,w.predicate,w.revision)
                   AND h.value=w.value AND h.source=w.source AND h.evidence='observed')")
        .bind(session).fetch_all(&mut **tx).await?;
    for (watch, topic, baseline) in watches {
        if related(&topic, text) {
            sqlx::query("INSERT INTO companion_threads(watch_id,source_id,baseline) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
                .bind(watch).bind(source).bind(baseline).execute(&mut **tx).await?;
        }
    }
    Ok(())
}

pub async fn refresh(
    tx: &mut Transaction<'_, Postgres>,
    subject: &str,
    predicate: &str,
) -> Result<()> {
    // Pin this revision only. Superseding facts (including uncertain ones) invalidate it.
    sqlx::query(
        "UPDATE companion_threads t SET status='open',ready=NULL FROM companion_watches m
        WHERE t.watch_id=m.id AND m.subject=$1 AND m.predicate=$2 AND t.status='ready'",
    )
    .bind(subject)
    .bind(predicate)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE companion_threads t SET status='ready',ready=w.revision
        FROM companion_watches m JOIN companion_consent p ON p.session_id=m.session_id AND p.enabled
        JOIN world_facts w USING(subject,predicate) JOIN world_fact_history b USING(subject,predicate)
        WHERE t.watch_id=m.id AND t.status='open' AND t.baseline=b.revision AND w.revision>b.revision
        AND w.subject=$1 AND w.predicate=$2 AND w.recorded_at>=t.opened AND t.opened>=p.since
        AND b.evidence='observed' AND w.evidence='observed' AND w.source=b.source
        AND CASE WHEN jsonb_typeof(w.value)='number' AND jsonb_typeof(b.value)='number'
            THEN abs((w.value::text)::numeric-(b.value::text)::numeric)>=m.min_change::numeric ELSE false END")
        .bind(subject).bind(predicate).execute(&mut **tx).await?;
    Ok(())
}

pub async fn close(pool: &PgPool, id: Uuid, ready_only: bool) -> Result<()> {
    sqlx::query("UPDATE companion_threads t SET status='withdrawn' FROM companion_watches m WHERE m.id=t.watch_id
        AND m.session_id=$1 AND (t.status='ready' OR (t.status='open' AND NOT $2))")
        .bind(id).bind(ready_only).execute(pool).await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow, PartialEq)]
pub struct Finding {
    pub session_id: Uuid,
    pub id: Uuid,
    pub revision: i64,
    pub topic: String,
    pub unit: String,
    pub prior: String,
    pub current: String,
    pub origin: String,
    pub recorded_at: DateTime<Utc>,
    pub baseline: i64,
}
impl Finding {
    pub fn message(&self) -> String {
        yq_redact::redact_secrets(&format!(
            "你之前提到的{}，{}这次测到 {} {}，上次是 {} {}。这是两次测量的差别，还看不出是不是稳定变化。",
            self.topic,
            self.recorded_at.with_timezone(&Local).format("%H:%M"),
            self.current,
            self.unit,
            self.prior,
            self.unit
        ))
    }
    pub fn evidence(&self) -> String {
        yq_redact::redact_secrets(&format!(
            "来自你授权的「{}」记录，{}，{}第 {} 和第 {} 次记录分别是 {} {}、{} {}。我只能确认这两次读数，原因还没有证据。",
            self.origin,
            self.recorded_at
                .with_timezone(&Local)
                .format("%m月%d日 %H:%M"),
            self.topic,
            self.baseline,
            self.revision,
            self.prior,
            self.unit,
            self.current,
            self.unit
        ))
    }
}

pub async fn last(pool: &PgPool, id: Uuid) -> Result<Option<Finding>> {
    Ok(sqlx::query_as("SELECT m.session_id,t.id,t.ready AS revision,m.topic,m.unit,b.value::text AS prior,w.value::text AS current,w.source AS origin,w.recorded_at,t.baseline
        FROM companion_contacts c JOIN companion_threads t ON t.id=c.event_id AND t.status='accepted'
        JOIN companion_watches m ON m.id=t.watch_id AND m.session_id=c.session_id
        JOIN world_fact_history b ON (b.subject,b.predicate,b.revision)=(m.subject,m.predicate,t.baseline)
        JOIN world_fact_history w ON (w.subject,w.predicate,w.revision)=(m.subject,m.predicate,t.ready)
        JOIN companion_consent p ON p.session_id=m.session_id AND p.enabled AND p.since<=c.attempted_at
        WHERE c.session_id=$1 AND c.outcome='accepted' ORDER BY c.local_day DESC LIMIT 1")
        .bind(id).fetch_optional(pool).await?)
}

pub async fn candidate(
    pool: &PgPool,
    ids: &[Uuid],
    ttl: i64,
    own: Option<Uuid>,
) -> Result<Option<Finding>> {
    Ok(sqlx::query_as("SELECT m.session_id,t.id,w.revision,m.topic,m.unit,b.value::text AS prior,w.value::text AS current,w.source AS origin,w.recorded_at,t.baseline
        FROM companion_threads t JOIN companion_watches m ON m.id=t.watch_id
        JOIN companion_consent p ON p.session_id=m.session_id AND p.enabled AND p.since<=t.opened
        JOIN sessions s ON s.session_id=p.session_id AND s.id=t.source_id AND s.role='user'
        JOIN world_fact_history b ON (b.subject,b.predicate,b.revision)=(m.subject,m.predicate,t.baseline)
        JOIN world_facts w ON (w.subject,w.predicate,w.revision)=(m.subject,m.predicate,t.ready)
        JOIN world_fact_history h ON (h.subject,h.predicate,h.revision)=(w.subject,w.predicate,t.ready)
        WHERE t.status='ready' AND m.session_id=ANY($1) AND t.opened>=m.registered_at
          AND w.recorded_at BETWEEN GREATEST(t.opened,now()-make_interval(hours=>$2)) AND now()
          AND w.source=b.source AND w.source=h.source AND w.evidence='observed' AND b.evidence='observed'
          AND h.evidence='observed' AND h.value=w.value AND b.revision<w.revision
          AND CASE WHEN jsonb_typeof(w.value)='number' AND jsonb_typeof(b.value)='number'
              THEN abs((w.value::text)::numeric-(b.value::text)::numeric)>=m.min_change::numeric ELSE false END
          AND NOT EXISTS(SELECT 1 FROM companion_contacts a WHERE a.event_id=t.id AND a.event_id IS DISTINCT FROM $3)
          AND NOT EXISTS(SELECT 1 FROM sessions x WHERE x.session_id=m.session_id AND x.id>t.source_id
               AND x.role IN ('user','assistant') AND x.created_at>=w.recorded_at
               AND strpos(x.content,w.value::text)>0 AND (strpos(x.content,m.topic)>0 OR strpos(x.content,m.unit)>0))
        ORDER BY w.recorded_at DESC,t.id LIMIT 1")
        .bind(ids).bind(ttl.clamp(1,72) as i32).bind(own).fetch_optional(pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_watch_requires_a_topic_and_a_future_concern() {
        assert!(related("底片冲洗", "这卷底片的冲洗时间哪天得研究下"));
        assert!(!related("底片冲洗", "冲了个澡就睡了"));
        assert!(!unfinished("这卷底片颜色还行"));
        assert!(unfinished("有空看一下显影液温度"));
    }
}
