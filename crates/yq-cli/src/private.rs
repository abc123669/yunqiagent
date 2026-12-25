//! Private, interactive commands. These never enter the model or transcript.
//! The ingress supplies the verified chat type, not the user or tool arguments.
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;
use yq_memory::Memories;
pub fn applies(text: &str) -> bool {
    ["/关联", "/跨端", "/留图", "/图册", "/删图", "/看图"]
        .iter()
        .any(|s| text.trim().starts_with(s))
}

pub async fn link(pool: &PgPool, id: Uuid, channel: &str, text: &str) -> Result<String> {
    anyhow::ensure!(matches!(channel, "tg" | "feishu"), "仅限受信私聊");
    let words = text.split_whitespace().collect::<Vec<_>>();
    let mut tx = pool.begin().await?;
    // Rare human actions only. Do not lock during retrieval or network I/O.
    sqlx::query("LOCK TABLE context_links IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM context_links WHERE expires_at<=now()")
        .execute(&mut *tx)
        .await?;
    let busy: bool =
        sqlx::query_scalar("SELECT exists(SELECT FROM context_links WHERE owner=$1 OR peer=$1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let reply = match words.as_slice() {
        ["/关联", "撤销"] => {
            sqlx::query("DELETE FROM context_links WHERE owner=$1 OR peer=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            "邀请及关联已撤销。未删除平台已经显示的消息。".into()
        }
        ["/关联", "发起", kind @ ("记忆" | "原话")] if !busy => {
            let code = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO context_links(code,owner,owner_channel,kind) VALUES($1,$2,$3,$4)",
            )
            .bind(code)
            .bind(id)
            .bind(channel)
            .bind(kind)
            .execute(&mut *tx)
            .await?;
            format!(
                "仅在自己的另一个已授权私聊输入 /关联 接受 {code}\n10 分钟有效，最终确认后双向只读{kind}。"
            )
        }
        ["/关联", "接受", code] if !busy => {
            let Ok(code) = Uuid::parse_str(code) else {
                return Ok("无效邀请。".into());
            };
            let confirm = Uuid::new_v4();
            let kind:Option<String>=sqlx::query_scalar("UPDATE context_links SET peer=$2,peer_channel=$3,confirmation=$4
                WHERE code=$1 AND owner<>$2 AND owner_channel<>$3 AND peer IS NULL AND expires_at>now() RETURNING kind")
                .bind(code).bind(id).bind(channel).bind(confirm).fetch_optional(&mut *tx).await?;
            let Some(kind) = kind else {
                return Ok("邀请无效、已接收或不属于另一个通道。".into());
            };
            format!(
                "同意双向只读{kind}时，请回到原私聊输入 /关联 确认 {confirm}\n不要把确认码交给其他人。"
            )
        }
        ["/关联", "确认", code] => {
            let Ok(code) = Uuid::parse_str(code) else {
                return Ok("无效确认码。".into());
            };
            let n=sqlx::query("UPDATE context_links SET accepted=true,confirmation=NULL,expires_at=now()+interval '30 days'
                WHERE owner=$1 AND owner_channel=$2 AND confirmation=$3 AND NOT accepted AND expires_at>now()")
                .bind(id).bind(channel).bind(code).execute(&mut *tx).await?.rows_affected();
            if n == 1 {
                "已关联 30 天。用 /跨端 关键词 临时查看，随时可 /关联 撤销。".into()
            } else {
                "未能确认，未新增授权。".into()
            }
        }
        ["/关联"] => {
            let state: Option<(bool, String)> =
                sqlx::query_as("SELECT accepted,kind FROM context_links WHERE owner=$1 OR peer=$1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            match state {
                Some((true, k)) => format!("已关联，双向只读{k}。"),
                Some(_) => "有待确认的关联。".into(),
                None => "当前没有关联。".into(),
            }
        }
        _ if busy => "已有邀请或关联，如需变更请先 /关联 撤销。".into(),
        _ => {
            "在自己的私聊中输入 /关联 发起 记忆 或 /关联 发起 原话。只读，通过双端确认生效。".into()
        }
    };
    tx.commit().await?;
    Ok(reply)
}

async fn grant(
    pool: &PgPool,
    id: Uuid,
    channel: &str,
) -> Result<Option<(Uuid, Uuid, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT code,CASE WHEN owner=$1 THEN peer ELSE owner END,
         CASE WHEN owner=$1 THEN peer_channel ELSE owner_channel END,kind
         FROM context_links WHERE accepted AND expires_at>now() AND
         ((owner=$1 AND owner_channel=$2) OR (peer=$1 AND peer_channel=$2))",
    )
    .bind(id)
    .bind(channel)
    .fetch_optional(pool)
    .await?)
}
pub async fn shared(pool: &PgPool, id: Uuid, channel: &str, query: &str) -> Result<String> {
    let Some(binding) = grant(pool, id, channel).await? else {
        return Ok("没有有效的跨端授权。".into());
    };
    let (_, other, ref peer_channel, ref kind) = binding;
    if !(2..=100).contains(&query.chars().count()) {
        return Ok("用法 /跨端 关键词（2–100 字）".into());
    }
    let scope = format!("{peer_channel}:{other}");
    let content = if kind == "记忆" {
        let lines:Vec<String>=sqlx::query_scalar("SELECT left(content,420) FROM memories
          WHERE scope=$1 AND kind='user' AND meta->>'verification'='confirmed' AND meta->>'source'='user'
          AND (expires_at IS NULL OR expires_at>now()) AND strpos(content,$2)>0 ORDER BY updated_at DESC LIMIT 5")
          .bind(format!("conversation:{scope}")).bind(query).fetch_all(pool).await?;
        lines.join("\n")
    } else {
        let repo = Memories::new(pool.clone()).for_conversation(&scope);
        let mut rows = repo.quotes(query, "", 8).await?;
        rows.retain(|m| m.role == "user");
        yq_memory::quotes::render_quotes(&rows, 1600)
    };
    if grant(pool, id, channel).await?.as_ref() != Some(&binding) {
        return Ok("跨端权限已失效。".into());
    }
    Ok(if content.is_empty() {
        "授权范围内没有找到对应原文。".into()
    } else {
        yq_redact::redact_secrets(&format!("来自另一端的{kind}，本次临时查看。\n{content}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ticket(reply: &str) -> &str {
        reply
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap()
    }
    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_two_private_endpoints_must_prove_access_then_may_revoke() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        crate::continuity::memory_command(&pool, a, "feishu", "/记住 北岭相册放在橱顶")
            .await
            .unwrap();
        assert!(link(&pool, a, "api", "/关联 发起 记忆").await.is_err());
        let code = link(&pool, a, "feishu", "/关联 发起 记忆").await.unwrap();
        let accept = link(&pool, b, "tg", &format!("/关联 接受 {}", ticket(&code)))
            .await
            .unwrap();
        assert!(grant(&pool, b, "tg").await.unwrap().is_none());
        let confirm = format!("/关联 确认 {}", ticket(&accept));
        link(&pool, stranger, "feishu", &confirm).await.unwrap();
        assert!(grant(&pool, b, "tg").await.unwrap().is_none());
        link(&pool, a, "feishu", &confirm).await.unwrap();
        assert!(
            shared(&pool, b, "tg", "相册")
                .await
                .unwrap()
                .contains("橱顶")
        );
        assert!(
            !shared(&pool, stranger, "tg", "相册")
                .await
                .unwrap()
                .contains("橱顶")
        );
        crate::continuity::memory_command(&pool, a, "feishu", "/忘记 北岭相册")
            .await
            .unwrap();
        assert!(
            !shared(&pool, b, "tg", "相册")
                .await
                .unwrap()
                .contains("橱顶")
        );
        link(&pool, b, "tg", "/关联 撤销").await.unwrap();
        assert!(grant(&pool, a, "feishu").await.unwrap().is_none());
        link(&pool, a, "feishu", &confirm).await.unwrap();
        assert!(grant(&pool, b, "tg").await.unwrap().is_none());
    }
}
