//! Private image retention is one-shot, explicit, time-bounded and local.
use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub enum View {
    Reply(String),
    Image(String, String),
}
pub async fn command(pool: &PgPool, id: Uuid, text: &str) -> Result<View> {
    let mut words = text.split_whitespace();
    let op = words.next().unwrap_or("");
    let arg = words.next().unwrap_or("");
    let note = words.collect::<Vec<_>>().join(" ");
    let reply = match op {
        "/留图" if arg == "取消" => {
            sqlx::query("DELETE FROM image_consents WHERE session_id=$1")
                .bind(id)
                .execute(pool)
                .await?;
            "已取消下一张图片的保存许可。".into()
        }
        "/留图" if arg == "说明" && (1..=180).contains(&note.chars().count()) => {
            let key: i64 = sqlx::query_scalar(
                "INSERT INTO context_images(session_id,note) VALUES($1,$2) RETURNING id",
            )
            .bind(id)
            .bind(&note)
            .fetch_one(pool)
            .await?;
            format!("已记下说明 #{key}，没有原图。")
        }
        "/留图" => {
            let Some(days) = arg.parse::<i32>().ok().filter(|d| (1..=7).contains(d)) else {
                return Ok(View::Reply(
                    "用法 /留图 1到7的天数 标题，或 /留图 说明 文字。".into(),
                ));
            };
            if !(1..=180).contains(&note.chars().count()) {
                return Ok(View::Reply("请给图片一个简短标题。".into()));
            }
            sqlx::query("INSERT INTO image_consents(session_id,days,note) VALUES($1,$2,$3)
              ON CONFLICT(session_id) DO UPDATE SET days=$2,note=$3,until_at=now()+interval '10 minutes'")
              .bind(id).bind(days).bind(note).execute(pool).await?;
            format!(
                "接下来 10 分钟内，只保存下一张处理成功的图片，原图保留 {days} 天。标题和聊天文字保留到删除。用 /图册 查看，用 /留图 取消 撤销许可。"
            )
        }
        "/图册" => {
            let rows:Vec<(i64,String,String)>=sqlx::query_as("SELECT id,note,CASE WHEN source_id IS NULL THEN '仅说明'
                WHEN expires_at<=now() OR body IS NULL THEN '原件已失效' ELSE '可回看原图' END
                FROM context_images WHERE session_id=$1 AND strpos(note,$2)>0 ORDER BY id DESC LIMIT 12")
                .bind(id).bind(arg).fetch_all(pool).await?;
            if rows.is_empty() {
                "当前没有匹配的图片资料。".into()
            } else {
                rows.into_iter()
                    .map(|(id, note, label)| format!("#{id} [{label}] {note}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "/看图" | "/删图" => {
            let Ok(key) = arg.trim_start_matches('#').parse::<i64>() else {
                return Ok(View::Reply("请用 /图册 查找编号。".into()));
            };
            if op == "/删图" {
                let mut tx = pool.begin().await?;
                let source: Option<Option<i64>> = sqlx::query_scalar(
                    "DELETE FROM context_images WHERE session_id=$1 AND id=$2 RETURNING source_id",
                )
                .bind(id)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
                if source.is_none() {
                    return Ok(View::Reply("没有这个编号。".into()));
                }
                if let Some(source) = source.flatten() {
                    sqlx::query("WITH events AS (SELECT id,max(id) FILTER(WHERE role='user') OVER (ORDER BY id) AS turn,
                        role='user' AND (id=$2 OR starts_with(content,$3)) AS hit FROM sessions WHERE session_id=$1)
                        DELETE FROM sessions WHERE session_id=$1 AND id IN
                        (SELECT id FROM events WHERE turn IN (SELECT turn FROM events WHERE hit))")
                      .bind(id).bind(source).bind(format!("【回看图片 #{key}】")).execute(&mut *tx).await?;
                }
                tx.commit().await?;
                "已删除本会话的图册记录、原图及对应上传和回看轮次。平台、备份和其他转述不在范围内。"
                    .into()
            } else {
                let row: Option<(String, Option<String>, Option<DateTime<Utc>>)> = sqlx::query_as(
                    "SELECT note,CASE WHEN expires_at>now() THEN body END,expires_at
                    FROM context_images WHERE session_id=$1 AND id=$2",
                )
                .bind(id)
                .bind(key)
                .fetch_optional(pool)
                .await?;
                match row {
                    None => "没有这个编号。".into(),
                    Some((title, None, None)) => format!("只有你提供的说明，没有看过原图。{title}"),
                    Some((title, None, Some(_))) => format!("原件已失效，只剩标题。{title}"),
                    Some((title, Some(data), _)) => {
                        return Ok(View::Image(
                            format!("【回看图片 #{key}】用户标题 {title}\n{note}"),
                            data,
                        ));
                    }
                }
            }
        }
        _ => "可用 /图册、/看图 编号、/留图 天数 标题、/删图 编号。".into(),
    };
    Ok(View::Reply(reply))
}

pub async fn retain(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    source: i64,
    body: &str,
) -> Result<bool> {
    if !body.starts_with("data:image/") || body.len() > 6 * 1024 * 1024 {
        return Ok(false);
    }
    let n=sqlx::query("WITH permit AS (DELETE FROM image_consents WHERE session_id=$1 AND until_at>now() RETURNING days,note)
        INSERT INTO context_images(session_id,source_id,note,body,expires_at)
        SELECT $1,$2,note,$3,now()+make_interval(days=>days) FROM permit")
        .bind(id).bind(source).bind(body).execute(&mut **tx).await?.rows_affected();
    Ok(n == 1)
}

pub async fn expire(pool: &PgPool) -> Result<()> {
    sqlx::query("DELETE FROM image_consents WHERE until_at<=now()")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE context_images SET body=NULL WHERE body IS NOT NULL AND expires_at<=now()")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM context_links WHERE expires_at<=now()")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_images_need_consent_and_expire_with_scope() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let source = sqlx::query_scalar(
            "INSERT INTO sessions(session_id,role,content) VALUES($1,'user','照片') RETURNING id",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
        let data = "data:image/png;base64,AA==";
        let mut tx = pool.begin().await.unwrap();
        assert!(!retain(&mut tx, a, source, data).await.unwrap());
        tx.commit().await.unwrap();
        command(&pool, a, "/留图 2 海边灯塔").await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        assert!(retain(&mut tx, a, source, data).await.unwrap());
        assert!(!retain(&mut tx, a, source, data).await.unwrap());
        tx.commit().await.unwrap();
        let key: i64 = sqlx::query_scalar("SELECT id FROM context_images WHERE session_id=$1")
            .bind(a)
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        let pool = yq_db::connect(&url).await.unwrap();
        let lookup = format!("/看图 #{key} 什么颜色");
        assert!(
            matches!(command(&pool,b,&lookup).await.unwrap(),View::Reply(reply) if !reply.contains("灯塔"))
        );
        assert!(matches!(command(&pool,a,&lookup).await.unwrap(),View::Image(_,img) if img==data));
        sqlx::query("UPDATE context_images SET expires_at=now()-interval '1 second' WHERE id=$1")
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            matches!(command(&pool,a,&lookup).await.unwrap(),View::Reply(s) if s.contains("失效"))
        );
        expire(&pool).await.unwrap();
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT body IS NULL FROM context_images WHERE id=$1")
                .bind(key)
                .fetch_one(&pool)
                .await
                .unwrap()
        );
        command(&pool, a, &format!("/删图 {key}")).await.unwrap();
        assert!(
            matches!(command(&pool,a,&lookup).await.unwrap(),View::Reply(s) if !s.contains("灯塔"))
        );
        command(&pool, a, "/留图 说明 码头的夜景").await.unwrap();
        assert!(
            matches!(command(&pool,a,"/图册").await.unwrap(),View::Reply(s) if s.contains("仅说明"))
        );
    }
}
