//! Learn presentation, never authority. Repeated requests on independent
//! days can form a soft, expiring tendency; one explicit default wins.
//! Only allowlisted text below is ever passed to the model by this module.
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, PartialEq)]
pub struct Signal {
    pub axis: &'static str,
    pub scope: String,
    pub mode: &'static str,
    pub value: i16,
}

#[derive(Debug)]
pub struct Pending {
    signal: Signal,
    no: i64,
    noticed: DateTime<Utc>,
    original: String,
}

/// Reserve order before generation. A slow provider must not undo a correction.
pub async fn begin(pool: &PgPool, signal: Signal, text: &str) -> Result<Pending, sqlx::Error> {
    let (no, noticed) = sqlx::query_as("SELECT nextval('companion_turn_order'),clock_timestamp()")
        .fetch_one(pool)
        .await?;
    Ok(Pending {
        signal,
        no,
        noticed,
        original: text.into(),
    })
}

pub async fn record(
    tx: &mut Transaction<'_, Postgres>,
    p: &Pending,
    id: i64,
) -> Result<bool, sqlx::Error> {
    let rows=sqlx::query(
        "INSERT INTO companion_tuning(turn_no,noticed_at,source_id,source_hash,origin,scope,axis,mode,value)
         SELECT $1,$2,id,md5(session_id::text || ':' || content),companion_origin,$3,$4,$5,$6
         FROM sessions WHERE id=$7 AND role='user' AND companion_origin IS NOT NULL AND content=$8
         ON CONFLICT DO NOTHING")
        .bind(p.no).bind(p.noticed).bind(&p.signal.scope).bind(p.signal.axis)
        .bind(p.signal.mode).bind(p.signal.value).bind(id).bind(&p.original).execute(&mut **tx).await?;
    Ok(rows.rows_affected() == 1)
}

#[derive(Debug, sqlx::FromRow)]
struct Observation {
    turn_no: i64,
    scope: String,
    axis: String,
    mode: String,
    value: i16,
    noticed_at: DateTime<Utc>,
    source_id: Option<i64>,
    session_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct Preference {
    pub scope: String,
    pub axis: String,
    pub explicit: bool,
    pub guidance: &'static str,
    pub sources: Vec<i64>,
    pub last_at: DateTime<Utc>,
}

pub(crate) fn guidance(axis: &str, value: i16) -> Option<&'static str> {
    Some(match (axis, value) {
        ("depth", -1) => "先给结论，保留必要理由，尽量简短。",
        ("depth", 1) => "适当展开，把理由和关键细节说清楚。",
        ("initiative", -1) => "聊心事时先听对方说，不急着给建议。",
        ("initiative", 1) => "在合适时主动提出具体建议，供对方选择。",
        ("teaching", -1) => "讲题时先给提示，让对方有机会自己推出来。",
        ("teaching", 1) => "讲题时把每一步的依据和推导讲完整。",
        ("feedback", -1) => "不同意时直说问题和理由，不要一味附和。",
        ("feedback", 1) => "指出问题时注意语气，先理解对方的难处。",
        ("questions", -1) => "不需要澄清时，不要每次都以提问收尾。",
        ("questions", 1) => "适合讨论时，可以问一个有帮助的追问。",
        _ => return None,
    })
}

/// Rows are newest first. Each UTC day gets at most one vote. Agreement
/// needs at least two days *and* two sessions; repetitions within one long
/// conversation cannot teach a permanent habit. Half-life: thirty days.
fn resolve(rows: &[Observation], now: DateTime<Utc>) -> Option<Preference> {
    let anchor = rows.iter().find(|r| r.mode != "correction");
    if let Some(r) = anchor
        && r.mode == "standing"
        && let Some(id) = r.source_id
    {
        return Some(Preference {
            scope: r.scope.clone(),
            axis: r.axis.clone(),
            explicit: true,
            guidance: guidance(&r.axis, r.value)?,
            sources: vec![id],
            last_at: r.noticed_at,
        });
    }
    let mut days = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    let mut sources = Vec::new();
    let (mut total, mut weighted) = (0.0, 0.0);
    let mut latest = None;
    for r in rows {
        if r.mode != "correction" || anchor.is_some_and(|a| a.turn_no >= r.turn_no) {
            continue;
        }
        let age = (now - r.noticed_at).num_seconds() as f64 / 86400.;
        if !(0.0..=120.0).contains(&age) || !days.insert(r.noticed_at.date_naive()) {
            continue;
        }
        let (Some(session), Some(source)) = (r.session_id, r.source_id) else {
            continue;
        };
        let w = 2.0_f64.powf(-age / 30.);
        weighted += f64::from(r.value) * w;
        total += w;
        sessions.insert(session);
        sources.push(source);
        latest.get_or_insert(r);
    }
    if sessions.len() < 2 || total < 0.8 || weighted.abs() / total < 0.60 {
        return None;
    }
    let r = latest?;
    // Immediately go neutral on contrary recent feedback, not after enough
    // future sessions to outweigh an old pattern.
    if weighted.signum() != f64::from(r.value) {
        return None;
    }
    Some(Preference {
        scope: r.scope.clone(),
        axis: r.axis.clone(),
        explicit: false,
        guidance: guidance(&r.axis, r.value)?,
        sources,
        last_at: r.noticed_at,
    })
}

pub async fn active(pool: &PgPool, query: Option<&str>) -> Result<Vec<Preference>, sqlx::Error> {
    let rows:Vec<Observation>=sqlx::query_as(
        "WITH recent AS MATERIALIZED (
          (SELECT DISTINCT ON (scope,axis) * FROM companion_tuning WHERE mode<>'correction'
            AND ($1::text IS NULL OR scope='' OR strpos($1,scope)>0)
            ORDER BY scope,axis,turn_no DESC)
          UNION ALL
          (SELECT DISTINCT ON (scope,axis,(noticed_at AT TIME ZONE 'UTC')::date) *
            FROM companion_tuning WHERE mode='correction' AND noticed_at>=now()-interval '120 days'
            AND ($1::text IS NULL OR scope='' OR strpos($1,scope)>0)
            ORDER BY scope,axis,(noticed_at AT TIME ZONE 'UTC')::date,turn_no DESC)
         )
         SELECT r.turn_no,r.scope,r.axis,r.mode,r.value,r.noticed_at,s.id AS source_id,s.session_id
         FROM recent r LEFT JOIN sessions s ON s.id=r.source_id AND s.role='user'
            AND s.companion_origin=r.origin AND md5(s.session_id::text || ':' || s.content)=r.source_hash
         WHERE NOT EXISTS(SELECT FROM companion_quiet_topics q WHERE strpos(lower(r.scope),q.topic)>0)
         ORDER BY r.turn_no DESC")
        .bind(query).fetch_all(pool).await?;
    let mut groups = BTreeMap::new();
    for r in rows {
        groups
            .entry((r.scope.clone(), r.axis.clone()))
            .or_insert_with(Vec::new)
            .push(r);
    }
    let now = Utc::now();
    let mut out = groups
        .values()
        .filter_map(|g| resolve(g, now))
        .collect::<Vec<_>>();
    out.sort_by_key(|p| std::cmp::Reverse((p.scope.chars().count(), p.explicit, p.last_at)));
    Ok(out)
}

/// Do not interpolate the user's scope, quotes, a model summary or identifiers.
pub fn hints(profile: &[Preference]) -> Option<String> {
    let mut text = "沟通偏好（只影响表达方式，以本轮要求为准，不改变权限或必要确认）：".to_string();
    let mut seen = BTreeSet::new();
    for p in profile {
        if seen.insert(&p.axis) {
            text.push_str(p.guidance);
        }
    }
    (!seen.is_empty()).then_some(text)
}

pub fn render(profile: &[Preference]) -> String {
    use std::fmt::Write;
    let mut text = String::from("我目前采用的沟通习惯");
    if profile.is_empty() {
        text.push_str("\n还没有足够依据采用固定偏好。");
    }
    for p in profile.iter().take(30) {
        let tag = if p.explicit {
            "你明确指定"
        } else {
            "多日反馈，暂时倾向"
        };
        let scope = if p.scope.is_empty() {
            "一般"
        } else {
            &p.scope
        };
        let _ = write!(
            text,
            "\n{scope} · {tag}（{} 条，最近 {}）：{}",
            p.sources.len(),
            p.last_at.format("%Y-%m-%d"),
            p.guidance
        );
    }
    text.push_str("\n可以直接说“以后回答简洁一点”“以后聊到数学时，先给提示”“恢复默认回答长度”。");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observation(day: i64, value: i16) -> Observation {
        Observation {
            turn_no: 500 - day,
            scope: "".into(),
            axis: "depth".into(),
            mode: "correction".into(),
            value,
            noticed_at: Utc::now() - chrono::Duration::days(day),
            source_id: Some(500 - day),
            session_id: Some(Uuid::new_v4()),
        }
    }
    #[test]
    fn learning_requires_independent_examples_and_adapts() {
        let mut r = vec![observation(1, -1), observation(5, -1)];
        assert!(!resolve(&r, Utc::now()).unwrap().explicit);
        r[1].session_id = r[0].session_id;
        assert!(resolve(&r, Utc::now()).is_none());
        r[1].session_id = Some(Uuid::new_v4());
        r.insert(0, observation(0, 1));
        assert!(resolve(&r, Utc::now()).is_none());
        assert!(resolve(&[observation(111, -1), observation(117, -1)], Utc::now()).is_none());
    }
    #[test]
    fn explicit_choice_is_stronger_than_sampling_but_cannot_resurrect() {
        let mut r = vec![
            observation(1, -1),
            observation(2, -1),
            observation(3, 1),
            observation(5, -1),
        ];
        r[2].mode = "standing".into();
        assert_eq!(
            resolve(&r, Utc::now()).unwrap().guidance,
            guidance("depth", 1).unwrap()
        );
        r[2].source_id = None;
        r[0].source_id = None;
        assert!(resolve(&r, Utc::now()).is_none());
    }
}
