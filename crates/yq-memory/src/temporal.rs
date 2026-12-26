//! Extractive drill-down and user-confirmed, source-backed temporal relations.
use super::{Memories, MemoryError};
use chrono::{DateTime, Utc};

impl Memories {
    /// Empty → months, month → days, day → source turns. The same keyword
    /// filter applies at each depth; all labels are derived from live sources.
    pub async fn catalog(&self, period: &str, topic: &str) -> Result<String, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(String::new());
        };
        let fmt = match period.len() {
            0 => "YYYY-MM",
            7 => "YYYY-MM-DD",
            10 => "YYYY-MM-DD HH24:MI",
            _ => return Ok("日期格式用 YYYY-MM 或 YYYY-MM-DD。".into()),
        };
        let rows:Vec<(String,i64,i64,String,i64,String)>=sqlx::query_as(
            "WITH buckets AS (
              SELECT to_char((created_at AT TIME ZONE 'UTC') + make_interval(secs=>$5::float8),$2) AS bucket, count(*) AS n,min(id) AS first_id,max(id) AS last_id
              FROM sessions WHERE session_id=$1 AND role='user'
                AND ($3='' OR starts_with(to_char((created_at AT TIME ZONE 'UTC') + make_interval(secs=>$5::float8),'YYYY-MM-DD'),$3))
                AND ($4='' OR strpos(content,$4)>0)
              GROUP BY 1 ORDER BY bucket DESC LIMIT 12
            )
            SELECT bucket,n,first_id,left(a.content,65),last_id,left(b.content,65)
            FROM buckets JOIN sessions a ON a.id=first_id JOIN sessions b ON b.id=last_id
            ORDER BY bucket DESC")
            .bind(id).bind(fmt).bind(period).bind(topic).bind(chrono::Local::now().offset().local_minus_utc() as f64).fetch_all(&self.pool).await?;
        let mut out = String::new();
        for (time, n, first, a, last, b) in rows {
            out.push_str(&format!("{time} 本地 · {n} 条 · #{first} {a}"));
            if last != first {
                out.push_str(&format!(" … #{last} {b}"));
            }
            out.push('\n');
        }
        Ok(out)
    }

    pub async fn relationships(&self, query: &str) -> Result<String, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(String::new());
        };
        type Edge = (
            String,
            String,
            String,
            String,
            i64,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
        );
        let rows:Vec<Edge>=sqlx::query_as(
          "SELECT e.subject,e.predicate,e.object,e.state,e.source_id,e.observed,e.ended
           FROM context_edges e JOIN sessions s ON e.source_id=s.id AND e.session_id=s.session_id
           WHERE e.session_id=$1 AND ($2='' OR strpos($2,e.subject)>0 OR strpos($2,e.object)>0 OR strpos(e.subject,$2)>0)
           ORDER BY e.observed DESC,e.source_id DESC LIMIT 10")
           .bind(id).bind(query).fetch_all(&self.pool).await?;
        let mut out = String::new();
        for (subject, relation, object, state, source, time, end) in rows.into_iter().rev() {
            let period = match end {
                Some(t) => format!(
                    "到 {} 已失效",
                    t.with_timezone(&chrono::Local).format("%Y-%m-%d")
                ),
                None if state == "计划" => "仅计划，无完成证据".into(),
                None if state == "取消" => "已取消".into(),
                None => "最近一次本人确认".into(),
            };
            out.push_str(&format!(
                "[#{source} {} · {state} · {period}] {subject} / {relation} / {object}\n",
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M %:z")
            ));
        }
        Ok(out)
    }

    /// This write is available only to direct commands. An assistant cannot
    /// synthesize a user observation or shift a fact to a different date.
    pub async fn record_relation(
        &self,
        source: i64,
        subject: &str,
        predicate: &str,
        object: &str,
        state: &str,
    ) -> Result<bool, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(false);
        };
        if !matches!(state, "计划" | "发生" | "变更" | "取消")
            || [subject, predicate, object]
                .iter()
                .any(|v| !(1..=48).contains(&v.chars().count()))
        {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("{id}:{subject}:{predicate}"))
            .execute(&mut *tx)
            .await?;
        let inserted=sqlx::query("INSERT INTO context_edges(session_id,source_id,subject,predicate,object,state,observed,ended)
             SELECT $1,id,$3,$4,$5,$6,created_at,(SELECT min(e.observed) FROM context_edges e
                 WHERE e.session_id=$1 AND e.subject=$3 AND e.predicate=$4 AND e.state<>'计划'
                    AND (e.observed,e.source_id)>(s.created_at,s.id))
             FROM sessions s WHERE s.session_id=$1 AND s.id=$2 AND role='user' AND strpos(content,$3)>0 AND strpos(content,$5)>0
             ON CONFLICT DO NOTHING")
            .bind(id).bind(source).bind(subject).bind(predicate).bind(object).bind(state).execute(&mut *tx).await?.rows_affected();
        if inserted == 1 && state != "计划" {
            sqlx::query("UPDATE context_edges e SET ended=new.observed FROM context_edges new
              WHERE new.session_id=$1 AND new.source_id=$2 AND new.predicate=$3 AND new.subject=$4
                AND e.session_id=new.session_id AND e.subject=new.subject AND e.predicate=new.predicate
                AND (e.observed,e.source_id)<(new.observed,new.source_id) AND (e.ended IS NULL OR e.ended>new.observed)")
                .bind(id).bind(source).bind(predicate).bind(subject).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(inserted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_timeline_distinguishes_intent_and_revoked_evidence() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let id = Uuid::new_v4();
        let repo = Memories::new(pool.clone()).for_conversation(&format!("feishu:{id}"));
        let other =
            Memories::new(pool.clone()).for_conversation(&format!("feishu:{}", Uuid::new_v4()));
        let mut ids = Vec::new();
        for (day, content) in [
            ("2026-04-01", "工作站现用银盘"),
            ("2026-05-06", "工作站打算换成蓝盘"),
            ("2026-05-14", "工作站已换成新盘"),
        ] {
            ids.push(sqlx::query_scalar::<_,i64>("INSERT INTO sessions(session_id,role,content,created_at) VALUES($1,'user',$2,$3::text::timestamptz) RETURNING id")
                .bind(id).bind(content).bind(format!("{day}T00:00:00Z")).fetch_one(&pool).await.unwrap());
        }
        assert!(
            repo.record_relation(ids[0], "工作站", "硬盘", "银盘", "发生")
                .await
                .unwrap()
        );
        assert!(
            repo.record_relation(ids[1], "工作站", "硬盘", "蓝盘", "计划")
                .await
                .unwrap()
        );
        let stage = repo.relationships("工作站").await.unwrap();
        assert!(stage.contains("仅计划") && !stage.contains("已失效"));
        assert!(
            !other
                .record_relation(ids[2], "工作站", "硬盘", "新盘", "变更")
                .await
                .unwrap()
        );
        assert!(
            !repo
                .record_relation(ids[2], "工作站", "硬盘", "虚构盘", "变更")
                .await
                .unwrap()
        );
        assert!(
            repo.record_relation(ids[2], "工作站", "硬盘", "新盘", "变更")
                .await
                .unwrap()
        );
        let changes = repo.relationships("工作站现在怎样").await.unwrap();
        assert_eq!(changes.matches("已失效").count(), 2);
        assert_eq!(changes.matches("最近一次本人确认").count(), 1);
        assert_eq!(repo.catalog("", "工作站").await.unwrap().lines().count(), 2);
        assert_eq!(
            repo.catalog("2026-05", "工作站")
                .await
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert!(
            repo.catalog("2026-05-14", "")
                .await
                .unwrap()
                .contains("新盘")
        );
        sqlx::query("DELETE FROM sessions WHERE id=$1")
            .bind(ids[2])
            .execute(&pool)
            .await
            .unwrap();
        assert!(repo.catalog("2026-05-14", "").await.unwrap().is_empty());
        assert!(
            !repo
                .relationships("工作站")
                .await
                .unwrap()
                .contains("最近一次本人确认")
        );
        assert!(other.catalog("", "").await.unwrap().is_empty());
    }
}
