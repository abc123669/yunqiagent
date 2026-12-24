//! Feishu contact is opt-in and based on current, operator-authorized observations.
//! Unscoped planner drafts must never enter this path.
use crate::feishu::{FeishuApi, session_label};
use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;
use yq_life::{config::LifeConfig, scheduler, store::LifeStore, types::LifeMode};

pub async fn control(pool: &PgPool, id: Uuid, text: &str) -> Result<Option<String>> {
    let text = text.trim().trim_end_matches(['。', '！', '!']);
    if text == "/主动 依据" {
        let row=sqlx::query_as::<_,(String,String,i64)>("SELECT v.subject,v.predicate,v.observed_revision
            FROM companion_contacts a JOIN verified_experiences v USING(event_id)
            JOIN agent_goal_checks c ON c.goal_id=v.goal_id AND c.enabled AND c.memory_session=$2
            JOIN companion_consent p ON p.session_id=a.session_id AND p.enabled AND p.since<=a.attempted_at
            WHERE a.session_id=$1 AND a.outcome='accepted' ORDER BY a.local_day DESC LIMIT 1")
            .bind(id).bind(format!("feishu:{id}")).fetch_optional(pool).await?;
        return Ok(Some(match row {
            Some((subject, predicate, revision)) => yq_redact::redact_secrets(&format!(
                "上次核验的记录为 {subject} / {predicate}，当时观测版本 {revision}。"
            )),
            None => "当前没有可查的主动联系依据。".into(),
        }));
    }
    let enabled = match text {
        "/主动 开" => Some(true),
        "/主动 关" => Some(false),
        "解决了" | "不用管了" | "解决了，不用管了" | "这件事不用跟进了" | "/主动 撤销" => {
            None
        }
        _ if text.starts_with("/忘记 ") || text.starts_with("/更正 ") => None,
        _ => return Ok(None),
    };
    if let Some(enabled) = enabled {
        sqlx::query(
            "INSERT INTO companion_consent(session_id,enabled) VALUES ($1,$2)
            ON CONFLICT(session_id) DO UPDATE SET enabled=$2,since=now()",
        )
        .bind(id)
        .bind(enabled)
        .execute(pool)
        .await?;
        return Ok(Some(if enabled {
            "已允许本私聊接收新核验结果，每天最多一次。服务端也需启用 Life。".into()
        } else {
            "已关闭主动联系。已设定的提醒不受影响。".into()
        }));
    }
    sqlx::query("UPDATE companion_consent SET since=now() WHERE session_id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok((text == "/主动 撤销").then(|| "已撤销当前待发跟进，保留后续新结果的设置。".into()))
}

fn within_window(cfg: &LifeConfig, now: DateTime<Utc>) -> bool {
    let minute = scheduler::local_minute_of_day(now);
    cfg.enabled
        && cfg.caps.shares > 0
        && (7 * 60..22 * 60).contains(&minute)
        && !cfg
            .quiet_minutes()
            .is_some_and(|window| window.contains(minute))
}

async fn available(pool: &PgPool, cfg: &LifeConfig, now: DateTime<Utc>) -> Result<bool> {
    if !within_window(cfg, now) || crate::gate::foreground_busy() {
        return Ok(false);
    }
    let store = LifeStore::new(pool.clone());
    let rhythm = store.all_rhythm().await?;
    let budget = store.budget_for_day(scheduler::local_day(now)).await?;
    Ok(yq_life::effective_mode(&rhythm, cfg) == LifeMode::Full
        && !yq_life::effective_quiet(&rhythm, cfg)
            .is_some_and(|q| q.contains(scheduler::local_minute_of_day(now)))
        && budget.shares_sent < budget.cap_shares.unwrap_or(cfg.caps.shares).min(1))
}

// Keep the original consent epoch, fact, expected value and authorisation live until send.
async fn candidate(
    pool: &PgPool,
    ids: &[Uuid],
    ttl: i64,
    recheck: Option<Uuid>,
) -> Result<Option<(Uuid, Uuid, String)>> {
    Ok(sqlx::query_as("SELECT p.session_id,e.id,g.title FROM companion_consent p
        JOIN agent_goal_checks c ON c.memory_session='feishu:'||p.session_id::text AND c.enabled
        JOIN agent_goals g ON g.id=c.goal_id AND g.status='completed' AND g.created_at>=p.since
        JOIN cognitive_events e ON e.goal_id=g.id AND e.status='completed' AND e.result_code='VERIFIED_GOAL'
        JOIN verified_experiences v ON v.event_id=e.id AND v.goal_id=g.id AND v.expires_at>now()
        JOIN world_facts w ON (w.subject,w.predicate)=(c.subject,c.predicate)
            AND w.revision=v.observed_revision AND w.revision=e.fact_revision AND w.value=c.expected AND w.evidence='observed'
        WHERE p.enabled AND p.session_id=ANY($1) AND e.finished_at>=p.since
          AND e.finished_at>=now()-make_interval(hours=>$2)
          AND NOT EXISTS(SELECT FROM companion_contacts a WHERE a.event_id=e.id AND a.event_id IS DISTINCT FROM $3)
        ORDER BY e.finished_at DESC,e.id LIMIT 1")
        .bind(ids).bind(ttl.clamp(1,72) as i32).bind(recheck).fetch_optional(pool).await?)
}

pub async fn tick(
    pool: &PgPool,
    cfg: &LifeConfig,
    api: &FeishuApi,
    allowed: &BTreeSet<String>,
) -> Result<()> {
    let now = Utc::now();
    if !available(pool, cfg, now).await? {
        return Ok(());
    }
    let targets: Vec<_> = allowed
        .iter()
        .filter(|key| key.starts_with("oc_"))
        .map(|chat| (crate::api_session_id(&session_label(chat)), chat))
        .collect();
    let ids: Vec<_> = targets.iter().map(|(id, _)| *id).collect();
    let Some((id, event, title)) = candidate(pool, &ids, cfg.share_ttl_hours, None).await? else {
        return Ok(());
    };
    let Some((_, chat)) = targets.iter().find(|(key, _)| *key == id) else {
        return Ok(());
    };
    let day = scheduler::local_day(now);
    let claimed = sqlx::query(
        "INSERT INTO companion_contacts(local_day,event_id,session_id,outcome)
        VALUES($1,$2,$3,'review') ON CONFLICT DO NOTHING",
    )
    .bind(day)
    .bind(event)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    if claimed == 0 {
        return Ok(());
    }
    let message = yq_redact::redact_secrets(&format!(
        "「{title}」有了核验结果。最新观测已符合约定条件，你可以发 /主动 依据 查看记录。"
    ));
    api.check_credentials().await?;
    let current = candidate(pool, &[id], cfg.share_ttl_hours, Some(event)).await?;
    let live = crate::config::AppConfig::load().life_cfg();
    let status = if current != Some((id, event, title))
        || !available(pool, &live, Utc::now()).await?
        || crate::gate::foreground_busy()
        || scheduler::local_day(Utc::now()) != day
    {
        "withdrawn"
    } else {
        api.send_text(chat, &message).await?;
        "accepted"
    };
    sqlx::query("UPDATE companion_contacts SET outcome=$2 WHERE event_id=$1")
        .bind(event)
        .bind(status)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, Timelike};
    #[test]
    fn contact_requires_enablement_budget_and_daytime() {
        let mut cfg = LifeConfig::default();
        let noon = Local::now().with_hour(12).unwrap().with_timezone(&Utc);
        assert!(!within_window(&cfg, noon));
        cfg.enabled = true;
        assert!(within_window(&cfg, noon));
        for hour in [0, 6, 22, 23] {
            assert!(!within_window(
                &cfg,
                Local::now().with_hour(hour).unwrap().with_timezone(&Utc)
            ));
        }
        cfg.caps.shares = 0;
        assert!(!within_window(&cfg, noon));
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn homecoming_contacts_require_consent_evidence_and_final_recheck() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        assert!(
            !LifeStore::new(pool.clone())
                .has_planning_work()
                .await
                .unwrap()
        );
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let goal = Uuid::new_v4();
        let event = Uuid::new_v4();
        assert!(candidate(&pool, &[id], 24, None).await.unwrap().is_none());
        control(&pool, id, "/主动 开").await.unwrap();
        sqlx::query("INSERT INTO agent_goals(id,title,completion_condition,priority,status) VALUES($1,'装订样本','入库',1,'completed')")
            .bind(goal).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO agent_goal_checks(goal_id,subject,predicate,expected,memory_session) VALUES($1,'sample','ready','true',$2)")
            .bind(goal).bind(format!("feishu:{id}")).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO world_facts(subject,predicate,revision,value,evidence,source) VALUES('sample','ready',1,'true','inferred','fixture')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO cognitive_events(id,source,goal_id,fact_revision,priority,status,result_code,finished_at) VALUES($1,'world_fact',$2,1,1,'completed','VERIFIED_GOAL',now())")
            .bind(event).bind(goal).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO verified_experiences(event_id,goal_id,subject,predicate,observed_revision,model,strategy) VALUES($1,$2,'sample','ready',1,'fixture','authorized_fact_match')")
            .bind(event).bind(goal).execute(&pool).await.unwrap();
        assert!(candidate(&pool, &[id], 24, None).await.unwrap().is_none());
        sqlx::query("UPDATE world_facts SET evidence='observed' WHERE subject='sample'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            candidate(&pool, &[other], 24, None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            candidate(&pool, &[id], 24, None).await.unwrap().unwrap().1,
            event
        );
        sqlx::query("INSERT INTO companion_contacts VALUES(current_date,$1,$2,'review',now())")
            .bind(event)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(candidate(&pool, &[id], 24, None).await.unwrap().is_none());
        assert!(
            candidate(&pool, &[id], 24, Some(event))
                .await
                .unwrap()
                .is_some()
        );
        control(&pool, id, "解决了，不用管了").await.unwrap();
        assert!(
            candidate(&pool, &[id], 24, Some(event))
                .await
                .unwrap()
                .is_none()
        );
        control(&pool, id, "/主动 关").await.unwrap();
        assert!(candidate(&pool, &[id], 24, None).await.unwrap().is_none());
    }
}
