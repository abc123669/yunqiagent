//! Acknowledging transports share commit points. No draft bytes are persisted. A single mutation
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
    channel: &'static str,
    pub source: i64,
    pub last_receipt: Option<String>,
    version: AtomicI64,
}
impl Turn {
    #[allow(clippy::too_many_arguments)]
    pub async fn begin(
        pool: &PgPool,
        channel: &'static str,
        id: Uuid,
        version: i64,
        todos: &[TodoItem],
        message: &str,
        private: bool,
        refs: Value,
    ) -> Result<(Self, Option<String>)> {
        let mut tx = pool.begin().await?;
        let revision = continuity::persist(&mut tx, id, channel, version, todos).await?;
        let previous = sqlx::query_as::<_, (String, Option<Value>)>(
            "SELECT role,tool_calls FROM sessions WHERE session_id=$1
            AND role IN ('assistant','pending','delivery') ORDER BY id DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let source = sqlx::query_scalar(
            "INSERT INTO sessions(session_id,role,content,source_epoch) VALUES ($1,'user',$2,coalesce((SELECT epoch FROM conversation_epochs WHERE scope='conversation:'||$3::text||':'||$1::uuid::text),0)) RETURNING id",
        )
        .bind(id)
        .bind(message).bind(channel)
        .fetch_one(&mut *tx)
        .await?;
        if private && channel == "feishu" {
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
                channel,
                row,
                source,
                last_receipt: previous
                    .as_ref()
                    .and_then(|(role, e)| receipt_question(message, role, e.as_ref()?)),
                version: AtomicI64::new(revision),
            },
            previous.and_then(|(role, value)| handoff(&role, &value?)),
        ))
    }

    pub fn version(&self) -> i64 {
        self.version.load(Ordering::Acquire)
    }

    pub async fn confirmed_index(&self) -> Result<Option<usize>> {
        // A single aside is admissible only if every intervening row is
        // accounted for: one incoming question, one delivered answer, no
        // action, command, other proposal, extra inbox item or revision drift.
        let rows = sqlx::query_as::<_, (String, String, Value)>(
            "SELECT role,coalesce(content,''),coalesce(tool_calls,'{}')
            FROM sessions WHERE session_id=$1 AND id<$2
            AND created_at BETWEEN now()-interval '10 minutes' AND now() ORDER BY id DESC LIMIT 8",
        )
        .bind(self.session)
        .bind(self.source)
        .fetch_all(&self.pool)
        .await?;
        let Some((pos, (_, _, e))) = rows
            .iter()
            .enumerate()
            .find(|(_, (_, _, v))| v["offer"].is_object())
        else {
            return Ok(None);
        };
        if !matches!(pos, 0 | 2) || rows[pos].0 != "assistant" || e["delivery"] != "accepted" {
            return Ok(None);
        }
        if pos == 2 {
            let (role, answer, meta) = &rows[0];
            let (side, q, _) = &rows[1];
            if side != "user"
                || role != "assistant"
                || meta["delivery"] != "accepted"
                || !meta["effect"].is_null()
                || !crate::handoff::neutral_question(q, answer)
                || rows
                    .iter()
                    .skip(pos + 1)
                    .any(|(_, _, v)| v["offer"].is_object())
            {
                return Ok(None);
            }
        }
        if self.channel == "feishu" {
            let Some(seq) = e["inbox"].as_i64() else {
                return Ok(None);
            };
            let intervening: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM feishu_inbox WHERE session_id=$1 AND seq>$2 AND
             seq<(SELECT max(seq) FROM feishu_inbox WHERE session_id=$1 AND outcome='processing')",
            )
            .bind(self.session)
            .bind(seq)
            .fetch_one(&self.pool)
            .await?;
            if intervening != pos as i64 / 2 {
                return Ok(None);
            }
        } else if pos != 0 {
            return Ok(None);
        }
        let offer = &e["offer"];
        if offer["revision"].as_i64() != Some(self.version() - 1 - pos as i64) {
            return Ok(None);
        }
        Ok(offer["index"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok()))
    }

    pub async fn complete_reminder_id(&self, args: &mut Value, user: &str) -> Result<bool> {
        use crate::presence::contains;
        match args["action"].as_str() {
            Some("reschedule" | "cancel") => {
                let candidates=sqlx::query_as::<_,(Uuid,String)>("SELECT r.id,r.content FROM life_reminders r JOIN conversation_state p
                    ON r.session_key=p.reminder_key WHERE p.session_id=$1 AND r.status='pending' ORDER BY r.due_at LIMIT 51")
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
                .is_some_and(|s| crate::confirm::reminder_supported(user, s))),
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
            continuity::persist(&mut tx, self.session, self.channel, self.version(), todos).await?;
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
        let (_revision, todos) = sqlx::query_as::<_, (i64, Value)>(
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
        // A partial prefix extension also invalidates cached source views.
        let revision =
            sqlx::query_scalar("SELECT revision FROM conversation_state WHERE session_id=$1")
                .bind(self.session)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        self.version.store(revision, Ordering::Release);
        Ok((serde_json::from_value(todos)?, evidence))
    }
}
/// State questions after interrupted work are answered from the ledger.
fn receipt_question(q: &str, role: &str, ev: &Value) -> Option<String> {
    use crate::presence::contains;
    let t = q.trim();
    if contains(
        t,
        &[
            "说到哪",
            "聊到哪",
            "写到哪",
            "讲到哪",
            "接着说",
            "接着聊",
            "读到哪",
        ],
    ) {
        // Resume from the acknowledged prefix. Only progress inquiries use receipts alone.
        return None;
    }
    if t.chars().count() > 60
        || t.starts_with('请')
        || !contains(
            t,
            &[
                "发",
                "发送",
                "送达",
                "联系",
                "转交",
                "生成",
                "执行",
                "完成",
                "处理",
                "进度",
                "改好",
                "写",
                "做好",
                "做了",
                "做完",
                "结果呢",
                "到哪了",
                "回复",
                "设好",
                "提交",
            ],
        )
        || !contains(
            t,
            &[
                "了吗",
                "过吗",
                "了没",
                "没有",
                "没",
                "发了",
                "给谁",
                "发出去",
                "执行到",
                "进度",
                "完成吗",
                "成功吗",
                "怎么样了",
                "做好了吗",
                "送达",
                "结果呢",
                "完成了",
                "做了什么",
                "处理完",
                "执行了",
                "做完",
                "交了吗",
                "处理成",
                "做到了",
                "到哪了",
            ],
        )
        || !contains(
            t,
            &[
                "你",
                "刚才",
                "之前",
                "刚刚",
                "上次",
                "发出去",
                "做完",
                "送达",
                "执行到",
                "进度",
                "处理完",
                "结果呢",
            ],
        )
        || contains(
            t,
            &[
                "我刚才",
                "我上次",
                "我之前",
                "假如",
                "比如",
                "如果",
                "帮我",
                "先",
                "改成",
                "换成",
                "再做",
                "现在发",
                "上周",
                "昨天",
                "引用",
                "你觉得",
                "分析",
                "举例",
                "为什么",
                "怎么做",
            ],
        )
    {
        return None;
    }
    let delivery = ev["delivery"].as_str().unwrap_or_default();
    if !matches!(
        delivery,
        "error" | "timeout" | "empty" | "superseded" | "unconfirmed" | "partial" | "receipt_error"
    ) && role != "pending"
    {
        return None;
    }
    let transport = match delivery {
        "partial" => "上次只确认发出了一部分，后面的内容没有确认。",
        "unconfirmed" | "receipt_error" => "上一条的回执没拿到，我没有自动重发。",
        "superseded" => "上一份回复在你改口后停下了，没有发出。",
        "error" | "timeout" | "empty" => "上次我只发出了失败提示，没有生成可用的正文。",
        _ => "上次处理被打断了，发送结果还得核对。",
    };
    let action = match ev["effect"]["state"].as_str() {
        Some("done") => {
            if ev["effect"]["tool"] == "remind" {
                "提醒操作已经成功。"
            } else {
                "清单已经更新。"
            }
        }
        Some("failed") => "操作没有成功。",
        Some(_) => "操作是否完成还不确定，先核对再决定是否重试。",
        None if contains(t, &["发", "转交", "联系", "送达"]) => "我也没有另外联系别人。",
        _ => "没有成功执行操作的记录。",
    };
    Some(format!("{transport}{action}"))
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
    fn an_interrupted_response_is_never_a_written_draft() {
        let ev = json!({"delivery":"error"});
        let answer = receipt_question("上次你有把申请发走了吗？", "assistant", &ev).unwrap();
        assert!(answer.contains("没有生成") && answer.contains("没有另外联系"));
        assert!(receipt_question("我上次给你发了照片吗？", "assistant", &ev).is_none());
        assert!(receipt_question("今天你觉得怎么样？", "assistant", &ev).is_none());
        assert!(
            receipt_question(
                "刚才说到哪了？",
                "assistant",
                &json!({"delivery":"partial"})
            )
            .is_none()
        );
    }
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
