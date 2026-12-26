//! Source-scoped erasure. Matching is deliberately explainable and uses no
//! external classifier. A generation, never the forgotten string, survives.
use anyhow::Result;
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::collections::BTreeSet;
use uuid::Uuid;
use yq_core::tools::todo::TodoItem;

type Tx<'a> = Transaction<'a, Postgres>;

/// Call after locking conversation_state, before reading the committed rows.
/// A worker which leaves this transaction must keep the OLD epoch, never refresh
/// it when committing a result computed on a previous snapshot.
pub async fn stamp(tx: &mut Tx<'_>, scope: &str, advance: bool) -> Result<i64> {
    let epoch: i64 = sqlx::query_scalar(
        "INSERT INTO conversation_epochs(scope,epoch) VALUES($1,$2)
        ON CONFLICT(scope) DO UPDATE SET epoch=conversation_epochs.epoch+$2,
        changed=CASE WHEN $2>0 THEN now() ELSE conversation_epochs.changed END RETURNING epoch",
    )
    .bind(scope)
    .bind(i64::from(advance))
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "SELECT set_config('yunqi.source_scope',$1,true),set_config('yunqi.source_epoch',$2,true)",
    )
    .bind(scope)
    .bind(epoch.to_string())
    .execute(&mut **tx)
    .await?;
    Ok(epoch)
}

fn normalized(t: &str) -> String {
    t.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '\u{200b}'
                        | '\u{feff}'
                        | '\u{200d}'
                        | '·'
                        | '「'
                        | '」'
                        | '“'
                        | '”'
                        | '『'
                        | '』'
                )
        })
        .map(|c| {
            if ('！'..='～').contains(&c) {
                char::from_u32(c as u32 - 0xfee0).unwrap_or(c)
            } else {
                c
            }
        })
        .flat_map(char::to_lowercase)
        .collect()
}
#[derive(Default)]
struct Targets(BTreeSet<String>);
impl Targets {
    fn new(text: &str) -> Self {
        Self(
            text.split(" || ")
                .map(normalized)
                .filter(|v| v.chars().count() >= 2)
                .collect(),
        )
    }
    fn hits(&self, text: &str) -> bool {
        let t = normalized(text);
        self.0.iter().any(|v| t.contains(v))
    }
    fn aliases(&mut self, text: &str) {
        // Only user-authored, explicit equivalences within a single statement.
        // A word occurring somewhere else in the turn is not an alias.
        for sentence in text.split(['。', '！', '？', '；', ';', '\n']) {
            for marker in [
                "也叫",
                "又叫",
                "别名是",
                "别名为",
                "也称",
                "外号是",
                "简称为",
                "简称",
                "代号是",
                "英文名是",
                "又名",
                "昵称是",
                "曾用名是",
                "绰号是",
                "小名叫",
                "别名：",
                "别名:",
            ] {
                let Some((head, tail)) = sentence.split_once(marker) else {
                    continue;
                };
                let left = head
                    .trim_end_matches(['，', ',', '（', '(', ' '])
                    .rsplit(['，', ',', '叫', '是', '为', '：', ':', '、', ' '])
                    .next()
                    .unwrap_or_default();
                let right = tail
                    .trim_start_matches(['：', ':', ' ', '“', '「'])
                    .split(['，', ',', '）', ')', '、', '”', '」'])
                    .next()
                    .unwrap_or_default();
                let alias = if self.hits(left) {
                    right
                } else if self.hits(right) {
                    left
                } else {
                    continue;
                };
                let token = normalized(alias);
                if (2..=30).contains(&token.chars().count())
                    && !crate::presence::contains(
                        &token,
                        &[
                            "我的", "这个", "那个", "项目", "名字", "以后", "我们", "叫做", "一直",
                            "以前", "原来", "别名",
                        ],
                    )
                {
                    self.0.insert(token);
                }
            }
        }
    }
    fn residual(&self, s: &str) -> Option<String> {
        if !self.hits(s) {
            return Some(s.to_owned());
        }
        let kept = s
            .split_inclusive(['。', '；', ';', '，', ',', '！', '？', '\n'])
            .filter(|v| !self.hits(v))
            .collect::<String>();
        let kept = kept.trim().trim_end_matches(['，', ',', '；', ';']);
        (!kept.is_empty() && !self.hits(kept)).then(|| kept.to_owned())
    }
}

fn linked(meta: &Value, field: &str, ids: &BTreeSet<i64>) -> bool {
    meta[field].as_array().is_some_and(|list| {
        list.iter()
            .filter_map(Value::as_i64)
            .any(|id| ids.contains(&id))
    })
}

#[derive(Default)]
pub struct Count {
    pub memories: usize,
    pub lines: usize,
    pub tasks: usize,
    pub reminders: usize,
    pub watches: usize,
}
type Entry = (i64, String, String, Value);

pub async fn scrub(
    tx: &mut Tx<'_>,
    scope: &str,
    id: Uuid,
    needle: &str,
    corrected: Option<i64>,
    replacement: Option<&str>,
    todos: &mut Vec<TodoItem>,
) -> Result<Count> {
    let mut targets = Targets::new(needle);
    anyhow::ensure!(!targets.0.is_empty(), "片段太短，请提供至少两个有效字符");
    // Receipts can quote another source. Invalidate all derived excerpts in this scope.
    sqlx::query("UPDATE action_receipts SET evidence='' WHERE session_id=$1 AND evidence<>''")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let mut count = Count::default();
    let lines = sqlx::query_as::<_, Entry>(
        "SELECT id,role,COALESCE(content,''),COALESCE(tool_calls,'{}') FROM sessions
        WHERE session_id=$1 ORDER BY id FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    let memories=sqlx::query_as::<_,Entry>("SELECT id,kind,content,COALESCE(meta,'{}') FROM memories WHERE scope=$1 ORDER BY id FOR UPDATE")
        .bind(scope).fetch_all(&mut **tx).await?;
    let revisions = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT r.revision_id,r.memory_id,r.content FROM memory_revisions r
        JOIN memories m ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at) WHERE m.scope=$1",
    )
    .bind(scope)
    .fetch_all(&mut **tx)
    .await?;
    for _ in 0..3 {
        let before = targets.0.len();
        for (_, role, content, _) in &lines {
            if role == "user" {
                targets.aliases(content);
            }
        }
        for (_, _, text, meta) in &memories {
            if meta["source"] == "user" {
                targets.aliases(text);
            }
        }
        for (_, _, text) in &revisions {
            targets.aliases(text);
        }
        if before == targets.0.len() {
            break;
        }
    }
    let mut affected_mem = BTreeSet::new();
    let mut affected_lines = BTreeSet::new();
    for (row, role, text, meta) in &lines {
        if targets.hits(text) || targets.hits(&meta.to_string()) {
            affected_lines.insert(*row);
        }
        if role == "user" && targets.hits(text) {
            let keep = targets.residual(text).unwrap_or_default();
            sqlx::query("DELETE FROM companion_threads t USING companion_watches w
                WHERE t.source_id=$1 AND w.id=t.watch_id AND w.session_id=$2 AND strpos(lower($3),lower(w.topic))=0")
                .bind(row).bind(id).bind(keep).execute(&mut **tx).await?;
        }
    }
    for (row, kind, text, meta) in &memories {
        if targets.hits(text)
            || targets.hits(&meta.to_string())
            || kind == "session_summary"
            || linked(meta, "source_ids", &affected_lines)
        {
            affected_mem.insert(*row);
        }
    }
    for (_, memory, text) in &revisions {
        if targets.hits(text) {
            affected_mem.insert(*memory);
        }
    }
    // Walk recorded dependencies transitively. User statements are never
    // discarded merely because the assistant used a now-forgotten source.
    loop {
        let start = affected_lines.len() + affected_mem.len();
        let mut paired = false;
        for (row, role, _, meta) in &lines {
            if role == "user" {
                paired = affected_lines.contains(row);
                continue;
            }
            if paired
                || linked(meta, "source_ids", &affected_lines)
                || linked(meta, "memory_ids", &affected_mem)
            {
                affected_lines.insert(*row);
            }
        }
        for (row, _, _, meta) in &memories {
            if linked(meta, "source_ids", &affected_lines)
                || linked(meta, "memory_ids", &affected_mem)
            {
                affected_mem.insert(*row);
            }
        }
        if start == affected_lines.len() + affected_mem.len() {
            break;
        }
    }
    for (row, role, text, _) in &lines {
        if !affected_lines.contains(row) {
            continue;
        }
        if role == "user"
            && let Some(kept) = targets.residual(text)
            // A correction can restate all remaining clauses. Retire the
            // old citation in that case, but keep independent material.
            && !replacement.is_some_and(|new| new.contains(&kept))
        {
            sqlx::query(
                "UPDATE sessions SET content=$3,tool_calls=NULL WHERE session_id=$1 AND id=$2",
            )
            .bind(id)
            .bind(row)
            .bind(kept)
            .execute(&mut **tx)
            .await?;
        } else {
            sqlx::query("DELETE FROM sessions WHERE session_id=$1 AND id=$2")
                .bind(id)
                .bind(row)
                .execute(&mut **tx)
                .await?;
        }
        count.lines += 1;
    }
    let changed: Vec<_> = affected_mem.iter().copied().collect();
    sqlx::query("DELETE FROM memory_conflicts WHERE old_memory_id=ANY($1)")
        .bind(&changed)
        .execute(&mut **tx)
        .await?;
    for (row, kind, text, meta) in &memories {
        if Some(*row) == corrected || !affected_mem.contains(row) {
            continue;
        }
        let via_source = linked(meta, "source_ids", &affected_lines)
            || linked(meta, "memory_ids", &affected_mem)
            || targets.hits(&meta.to_string());
        let matched = targets.hits(text);
        if !matched && !via_source && kind != "session_summary" {
            continue;
        } // old revision only
        if matched
            && kind != "session_summary"
            && !via_source
            && meta["source"] == "user"
            && let Some(rest) = targets.residual(text)
        {
            sqlx::query("UPDATE memories SET content=$3,updated_at=now() WHERE scope=$1 AND id=$2")
                .bind(scope)
                .bind(row)
                .bind(rest)
                .execute(&mut **tx)
                .await?;
        } else {
            sqlx::query("DELETE FROM memories WHERE scope=$1 AND id=$2")
                .bind(scope)
                .bind(row)
                .execute(&mut **tx)
                .await?;
        }
        count.memories += 1;
    }
    if corrected.is_none() {
        // Includes any revision created by a partial redaction in this transaction.
        let rows=sqlx::query_as::<_,(i64,String,Value)>("SELECT r.revision_id,r.content,COALESCE(r.meta,'{}') FROM memory_revisions r
            JOIN memories m ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at) WHERE m.scope=$1")
            .bind(scope).fetch_all(&mut **tx).await?;
        for (row, text, meta) in rows {
            if targets.hits(&text)
                || targets.hits(&meta.to_string())
                || linked(&meta, "source_ids", &affected_lines)
            {
                sqlx::query("DELETE FROM memory_revisions WHERE revision_id=$1")
                    .bind(row)
                    .execute(&mut **tx)
                    .await?;
            }
        }
    }
    let proposals = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT p.proposal_id,p.memory_id,p.proposed_content FROM memory_change_proposals p
        JOIN memories m ON (m.id,m.created_at)=(p.memory_id,p.memory_created_at) WHERE m.scope=$1",
    )
    .bind(scope)
    .fetch_all(&mut **tx)
    .await?;
    for (row, memory, text) in proposals {
        if affected_mem.contains(&memory) || targets.hits(&text) {
            sqlx::query("DELETE FROM memory_change_proposals WHERE proposal_id=$1")
                .bind(row)
                .execute(&mut **tx)
                .await?;
        }
    }
    let original = todos.len();
    todos.retain(|t| !targets.hits(&t.text));
    count.tasks = original - todos.len();
    sqlx::query("UPDATE conversation_state SET todos=$2 WHERE session_id=$1")
        .bind(id)
        .bind(serde_json::to_value(todos)?)
        .execute(&mut **tx)
        .await?;
    for (key, topic) in sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,topic FROM companion_watches WHERE session_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?
    {
        if targets.hits(&topic) {
            sqlx::query("DELETE FROM companion_watches WHERE id=$1")
                .bind(key)
                .execute(&mut **tx)
                .await?;
            count.watches += 1;
        }
    }
    // Disable only legacy checks tied to this identity and the erased subject.
    for (goal,key) in sqlx::query_as::<_,(Uuid,String)>("SELECT c.goal_id,concat_ws(' ',c.subject,c.predicate,g.title,g.completion_condition)
        FROM agent_goal_checks c JOIN agent_goals g ON c.goal_id=g.id
        WHERE c.memory_session=$1 AND c.enabled AND $2=concat('conversation:',c.memory_session) FOR UPDATE OF c")
        .bind(format!("feishu:{id}")).bind(scope).fetch_all(&mut **tx).await?{
        if targets.hits(&key){
            sqlx::query("UPDATE agent_goal_checks SET enabled=false WHERE goal_id=$1")
                .bind(goal).execute(&mut **tx).await?;
        }
    }
    if corrected.is_none() {
        let reminders=sqlx::query_as::<_,(Uuid,String)>("SELECT r.id,r.content FROM life_reminders r JOIN companion_peers p
            ON r.session_key='feishu:'||p.chat_id WHERE p.session_id=$1 AND p.private FOR UPDATE OF r")
            .bind(id).fetch_all(&mut **tx).await?;
        for (key, text) in reminders {
            if targets.hits(&text) {
                sqlx::query("UPDATE life_reminders SET content='[已按本人要求清除]',status=CASE WHEN status='pending' THEN 'cancelled' ELSE status END WHERE id=$1")
                    .bind(key).execute(&mut **tx).await?;
                count.reminders += 1;
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_unrelated_clause_and_literal_punctuation() {
        let mut t = Targets::new("旧 名");
        t.aliases("猫叫旧名，也叫小卷。周日约了理发。");
        assert!(t.hits("小卷") && t.hits("旧\u{200b}名"));
        assert_eq!(
            t.residual("猫叫旧名，也叫小卷。周日约了理发。").unwrap(),
            "周日约了理发。"
        );
        assert!(!t.hits("周日约了理发"));
        assert!(!Targets::new("山%_").hits("山猫"));
    }
}
