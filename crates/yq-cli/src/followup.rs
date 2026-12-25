//! Feishu contact is opt-in and based on current, operator-authorized observations.
//! Unscoped planner drafts must never enter this path.
use crate::feishu::{FeishuApi, session_label};
use crate::followup_metrics as metrics;
use crate::presence::contains;
use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;
use yq_life::{config::LifeConfig, scheduler, store::LifeStore, types::LifeMode};

pub async fn control(pool: &PgPool, id: Uuid, text: &str) -> Result<Option<String>> {
    let text = text.trim().trim_end_matches(['。', '！', '!']);
    // A targeted erase is handled inside erasure::scrub. Renewing consent here
    // would invalidate unrelated interests even on an unsuccessful edit.
    if text.starts_with("/忘记 ")
        || text.starts_with("/更正 ")
        || crate::continuity::natural_forget(text).is_some()
    {
        return Ok(None);
    }
    let question = text.trim_end_matches(['?', '？']);
    if matches!(
        question,
        "/主动 依据"
            | "你怎么知道的"
            | "你是怎么知道的"
            | "怎么知道的"
            | "这个数据哪来的"
            | "有依据吗"
            | "在哪看到的"
    ) {
        if let Some(reading) = metrics::last(pool, id).await? {
            return Ok(Some(reading.evidence()));
        }
        if question!="/主动 依据" && !sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM companion_contacts WHERE session_id=$1 AND outcome='accepted')").bind(id).fetch_one(pool).await? {return Ok(None);}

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
    let busy = contains(
        text,
        &[
            "我在忙",
            "我正忙",
            "正忙着",
            "现在忙",
            "忙着呢",
            "在开会",
            "先别打扰",
            "勿扰",
            "晚点再说",
            "别打扰",
            "先不聊",
            "先去忙",
            "忙一会",
            "忙呢",
        ],
    );
    let resolved = !text.contains(['?', '？'])
        && !contains(
            text,
            &[
                "没解决",
                "未解决",
                "还没",
                "不是",
                "怎么",
                "如果",
                "假设",
                "他说",
                "听说",
                "不知道",
                "会不会",
            ],
        )
        && contains(
            text,
            &[
                "已解决",
                "解决了",
                "搞定了",
                "修好了",
                "不用跟进",
                "不再需要",
                "不用管",
                "先搁置",
                "别再提",
                "已经好了",
                "先放下",
                "已经知道",
                "我知道结果了",
                "看过结果",
                "已经看到了",
            ],
        );
    let enabled = match text {
        "/主动 开" => Some(true),
        "/主动 关" | "关闭主动联系" | "别再主动联系我" | "撤回主动联系授权" => {
            Some(false)
        }
        "解决了" | "不用管了" | "解决了，不用管了" | "这件事不用跟进了" | "/主动 撤销" => {
            None
        }
        _ if busy || resolved => None,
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
        metrics::close(pool, id, false).await?;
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
    metrics::close(pool, id, false).await?;
    Ok((text == "/主动 撤销").then(|| "已撤销当前待发跟进，保留后续新结果的设置。".into()))
}

/// A malformed file must not silently discard DND and fall back to an environment enable.
fn live_config() -> LifeConfig {
    use crate::config::AppConfig;
    let path = AppConfig::default_path();
    let cfg = match std::fs::read_to_string(path) {
        Ok(data) => match toml::from_str::<AppConfig>(&data) {
            Ok(app) => app,
            Err(_) => return LifeConfig::default(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => AppConfig::from_env(),
        Err(_) => return LifeConfig::default(),
    };
    if cfg.life.as_ref().is_some_and(|c| {
        LifeMode::parse(&c.mode).is_none() || c.quiet_hours.is_some() && c.quiet_minutes().is_none()
    }) {
        return LifeConfig::default();
    }
    cfg.life_cfg()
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
    if !cfg.enabled {
        return Ok(());
    }
    let now = Utc::now();
    let targets: Vec<_> = allowed
        .iter()
        .filter(|t| t.starts_with("oc_"))
        .map(|chat| (crate::api_session_id(&session_label(chat)), chat))
        .collect();
    let bound: Vec<_> = targets.iter().map(|t| t.0).collect();
    let ids = api.contactable(pool, &bound).await?;
    if ids.is_empty() {
        return Ok(());
    }
    let live = live_config();
    // A quiet interval invalidates an already prepared opportunity. Do not
    // accumulate a backlog to drain on the first minute after quiet hours.
    if !within_window(&live, now) || !within_window(cfg, now) {
        for id in ids {
            metrics::close(pool, id, true).await?;
        }
        return Ok(());
    }
    let rhythm = LifeStore::new(pool.clone()).all_rhythm().await?;
    if yq_life::effective_quiet(&rhythm, &live)
        .is_some_and(|w| w.contains(scheduler::local_minute_of_day(now)))
        || yq_life::effective_mode(&rhythm, &live) != LifeMode::Full
    {
        for id in ids {
            metrics::close(pool, id, true).await?;
        }
        return Ok(());
    }
    if !available(pool, &live, now).await? {
        return Ok(());
    }
    let ttl = cfg.share_ttl_hours.min(live.share_ttl_hours);
    let reading = metrics::candidate(pool, &ids, ttl, None).await?;
    let (id, event, message) = if let Some(found) = &reading {
        (found.session_id, found.id, found.message())
    } else if let Some((id, event, title)) = candidate(pool, &ids, ttl, None).await? {
        (
            id,
            event,
            yq_redact::redact_secrets(&format!(
                "「{title}」有了核验结果。最新观测已符合约定条件，你可以发 /主动 依据 查看记录。"
            )),
        )
    } else {
        return Ok(());
    };
    let Some((_, chat)) = targets.iter().find(|t| t.0 == id) else {
        return Ok(());
    };
    api.check_credentials().await?;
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
    let live = live_config();
    let current = if reading.is_some() {
        metrics::candidate(pool, &[id], ttl, Some(event)).await? == reading
    } else {
        candidate(pool,&[id],ttl,Some(event)).await?.is_some_and(|(owner,key,title)|
            owner==id && key==event && message==yq_redact::redact_secrets(&format!("「{title}」有了核验结果。最新观测已符合约定条件，你可以发 /主动 依据 查看记录。")))
    };
    if !current
        || !available(pool, &live, Utc::now()).await?
        || api.contactable(pool, &[id]).await?.is_empty()
        || crate::gate::foreground_busy()
        || scheduler::local_day(Utc::now()) != day
    {
        sqlx::query("UPDATE companion_contacts SET outcome='withdrawn' WHERE event_id=$1")
            .bind(event)
            .execute(pool)
            .await?;
        metrics::close(pool, id, true).await?;
        return Ok(());
    }
    // A lost acknowledgment leaves the daily fence in review, never retried blindly.
    api.send_text_keyed(chat, &message, event).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE companion_contacts SET outcome='accepted' WHERE event_id=$1")
        .bind(event)
        .execute(&mut *tx)
        .await?;
    let valid = sqlx::query(
        "UPDATE companion_threads SET status='accepted' WHERE id=$1 AND status='ready'",
    )
    .bind(event)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if reading.is_none() || valid == 1 {
        sqlx::query("INSERT INTO conversation_state(session_id,channel) VALUES($1,'feishu')
            ON CONFLICT(session_id) DO UPDATE SET revision=conversation_state.revision+1,updated_at=now()")
            .bind(id).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO sessions(session_id,role,content,tool_calls)
            VALUES($1,'assistant',$2,jsonb_build_object('delivery','accepted','contact',$3::text))",
        )
        .bind(id)
        .bind(&message)
        .bind(event.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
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
