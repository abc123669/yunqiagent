//! Feishu's commit points. No draft bytes are persisted. A single mutation
//! may begin per inbound turn, even if a model repeats a call after a timeout.
use crate::{continuity, followup_metrics};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::atomic::{AtomicI64, Ordering};
use uuid::Uuid;
use yq_core::tools::todo::TodoItem;

pub struct Turn {
    pool: PgPool,
    session: Uuid,
    row: i64,
    version: AtomicI64,
}
impl Turn {
    pub async fn begin(
        pool: &PgPool,
        id: Uuid,
        version: i64,
        todos: &[TodoItem],
        message: &str,
        private: bool,
        refs: Value,
    ) -> Result<(Self, Option<String>)> {
        let mut tx = pool.begin().await?;
        let revision = continuity::persist(&mut tx, id, "feishu", version, todos).await?;
        let previous = sqlx::query_as::<_, (String, Option<Value>)>(
            "SELECT role,tool_calls FROM sessions WHERE session_id=$1
            AND role IN ('assistant','pending','delivery') ORDER BY id DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let source = sqlx::query_scalar(
            "INSERT INTO sessions(session_id,role,content) VALUES ($1,'user',$2) RETURNING id",
        )
        .bind(id)
        .bind(message)
        .fetch_one(&mut *tx)
        .await?;
        if private {
            followup_metrics::open(&mut tx, id, source, message).await?;
        }
        let row=sqlx::query_scalar("INSERT INTO sessions(session_id,role,tool_calls)
            SELECT $1,'pending',$2::jsonb||jsonb_build_object('inbox',(
                SELECT max(seq) FROM feishu_inbox WHERE session_id=$1 AND outcome='processing')) RETURNING id")
            .bind(id).bind(&refs).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok((
            Self {
                pool: pool.clone(),
                session: id,
                row,
                version: AtomicI64::new(revision),
            },
            previous.and_then(|(role, value)| handoff(&role, &value?)),
        ))
    }

    pub fn version(&self) -> i64 {
        self.version.load(Ordering::Acquire)
    }

    pub async fn confirmed_index(&self) -> Result<Option<usize>> {
        // The latest two rows are the current user message and our empty
        // outbound slot. The offer must be the row immediately preceding both.
        let offer=sqlx::query_scalar::<_,Value>("SELECT tool_calls->'offer' FROM sessions
            WHERE session_id=$1 AND id=(SELECT id FROM sessions WHERE session_id=$1 AND id<$2 ORDER BY id DESC OFFSET 1 LIMIT 1)
            AND role='assistant' AND tool_calls->>'delivery'='accepted' AND tool_calls->'offer' IS NOT NULL
            AND (tool_calls->>'inbox')::bigint=(SELECT max(seq) FROM feishu_inbox WHERE session_id=$1 AND
                seq<(SELECT max(seq) FROM feishu_inbox WHERE session_id=$1 AND outcome='processing'))
            AND created_at BETWEEN now()-interval '10 minutes' AND now()")
            .bind(self.session).bind(self.row).fetch_optional(&self.pool).await?;
        Ok(offer
            .filter(|o| o["revision"].as_i64() == Some(self.version() - 1))
            .and_then(|o| o["index"].as_u64())
            .and_then(|v| usize::try_from(v).ok()))
    }

    pub async fn complete_reminder_id(&self, args: &mut Value, user: &str) -> Result<bool> {
        use crate::presence::contains;
        match args["action"].as_str() {
            Some("reschedule" | "cancel") => {
                let candidates=sqlx::query_as::<_,(Uuid,String)>("SELECT r.id,r.content FROM life_reminders r JOIN companion_peers p
                    ON r.session_key='feishu:'||p.chat_id WHERE p.session_id=$1 AND r.status='pending' ORDER BY r.due_at LIMIT 51")
                    .bind(self.session).fetch_all(&self.pool).await?;
                let mut matches = candidates.iter().filter(|(key, body)| {
                    user.contains(key.to_string().as_str())
                        || user.contains(body.as_str())
                        || (candidates.len() == 1
                            && contains(
                                user,
                                &[
                                    "这个",
                                    "那个",
                                    "刚才",
                                    "这条",
                                    "上个",
                                    "上条",
                                    "上一个",
                                    "上一条",
                                    "该提醒",
                                ],
                            ))
                });
                let Some((key, _)) = matches.next() else {
                    return Ok(false);
                };
                if matches.next().is_some() || candidates.len() > 50 {
                    return Ok(false);
                }
                args["id"] = json!(key);
                Ok(true)
            }
            Some("add") => Ok(args["content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && user.contains(s.trim()))),
            _ => Ok(true),
        }
    }

    pub async fn guard(&self, code: &str) -> Result<()> {
        sqlx::query(
            "UPDATE sessions SET tool_calls=tool_calls||jsonb_build_object('guard',$3::text)
            WHERE session_id=$1 AND id=$2 AND role='pending'",
        )
        .bind(self.session)
        .bind(self.row)
        .bind(code)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn effect_state(&self) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT tool_calls#>>'{effect,state}' FROM sessions WHERE id=$1 AND session_id=$2",
        )
        .bind(self.row)
        .bind(self.session)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn reserve(&self, tool: &str, op: &str) -> Result<()> {
        let n = sqlx::query(
            "UPDATE sessions s SET tool_calls=tool_calls||$4::jsonb
            FROM conversation_state c WHERE s.session_id=$1 AND s.id=$2 AND s.role='pending'
              AND c.session_id=s.session_id AND c.revision=$3 AND NOT(s.tool_calls ? 'effect')
              AND NOT EXISTS(SELECT 1 FROM feishu_inbox WHERE session_id=$1 AND outcome='queued')",
        )
        .bind(self.session)
        .bind(self.row)
        .bind(self.version())
        .bind(json!({"effect":{"tool":tool,"op":op,"state":"review"}}))
        .execute(&self.pool)
        .await?
        .rows_affected();
        ensure!(n == 1, "会话有新消息或操作已开始，不重复执行");
        Ok(())
    }

    pub async fn effect(&self, success: bool, interrupted: bool, todos: &[TodoItem]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let revision =
            continuity::persist(&mut tx, self.session, "feishu", self.version(), todos).await?;
        let state = if interrupted {
            "review"
        } else if success {
            "done"
        } else {
            "failed"
        };
        let n=sqlx::query("UPDATE sessions SET tool_calls=jsonb_set(tool_calls,'{effect,state}',to_jsonb($3::text))
            WHERE session_id=$1 AND id=$2 AND role='pending' AND tool_calls#>>'{effect,state}'='review'")
            .bind(self.session).bind(self.row).bind(state).execute(&mut *tx).await?.rows_affected();
        ensure!(n == 1, "操作回执写入冲突");
        tx.commit().await?;
        self.version.store(revision, Ordering::Release);
        Ok(())
    }

    pub async fn acknowledge(&self, prefix: &str, state: &str) -> Result<(Vec<TodoItem>, Value)> {
        let mut tx = self.pool.begin().await?;
        let (revision, todos) = sqlx::query_as::<_, (i64, Value)>(
            "UPDATE conversation_state SET revision=revision+1,updated_at=now()
            WHERE session_id=$1 AND revision=$2 RETURNING revision,todos",
        )
        .bind(self.session)
        .bind(self.version())
        .fetch_one(&mut *tx)
        .await?;
        let evidence:Value=sqlx::query_scalar("UPDATE sessions SET role=CASE WHEN $3='' THEN 'delivery' ELSE 'assistant' END,
            content=nullif($3,''),tool_calls=tool_calls||jsonb_build_object('delivery',$4::text)
            WHERE session_id=$1 AND id=$2 AND (role='pending' OR (role='assistant' AND tool_calls->>'delivery'='partial'
            AND left($3,char_length(content))=content)) RETURNING tool_calls")
            .bind(self.session).bind(self.row).bind(prefix).bind(state).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        self.version.store(revision, Ordering::Release);
        Ok((serde_json::from_value(todos)?, evidence))
    }
}
fn handoff(role: &str, evidence: &Value) -> Option<String> {
    let delivery = evidence["delivery"].as_str().unwrap_or_default();
    let mut notes = Vec::new();
    if role == "pending" || delivery == "unconfirmed" {
        notes.push(
            "上轮投递未确认。只有历史中的已确认文字可当作发过的部分，不要补写草稿或重发。"
                .to_string(),
        );
    } else if matches!(delivery, "timeout" | "empty" | "error") {
        notes.push(
            "上次只发出了失败说明，没有生成可用答复。没有成功的工具回执就不能声称执行过任何操作。"
                .to_string(),
        );
    } else if delivery == "partial" {
        notes.push("上轮只有历史中的前半段已发出，未发部分已作废。".to_string());
    } else if delivery == "superseded" {
        notes.push("上轮草稿未发出，直接接用户的改口。".to_string());
    }
    if let Some(e) = evidence.get("effect") {
        let status = match e["state"].as_str() {
            Some("done") => "已执行成功",
            Some("failed") => "执行失败",
            _ => "结果不明，必须先核对",
        };
        let tool = match e["tool"].as_str() {
            Some("todo") => "清单",
            _ => "提醒",
        };
        notes.push(format!(
            "上轮{tool}操作 {} {status}。改口不会自动撤销它，照实说明，不能重复执行。",
            e["op"].as_str().unwrap_or_default()
        ));
    }
    (!notes.is_empty()).then(|| notes.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_trace_does_not_imply_delivery() {
        let note = handoff(
            "delivery",
            &json!({"delivery":"superseded","effect":{"tool":"todo","op":"write","state":"done"}}),
        )
        .unwrap();
        assert!(note.contains("未发出") && note.contains("已执行成功"));
        let pending = handoff(
            "pending",
            &json!({"effect":{"tool":"remind","op":"add","state":"review"}}),
        )
        .unwrap();
        assert!(pending.contains("先核对") && pending.contains("未确认"));
        assert!(handoff("assistant", &json!({"delivery":"accepted"})).is_none());
    }
}
