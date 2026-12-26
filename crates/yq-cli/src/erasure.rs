//! Source-scoped erasure. Matching is deliberately explainable and uses no
//! external classifier. A generation, never the forgotten string, survives.
use anyhow::Result;
use futures_util::TryStreamExt;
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
// A quoted fact may have an extra leading character (e.g. a verb) compared
// with a legacy noun-phrase clause. Require the whole remaining clause,
// sufficient length and one unique row. Never loosen a negation or a number.
pub async fn unique_clause(
    tx: &mut Tx<'_>,
    scope: &str,
    session: Uuid,
    needle: &str,
) -> Result<Option<String>> {
    let Some(head) = needle.chars().next() else {
        return Ok(None);
    };
    let short = &needle[head.len_utf8()..];
    if !('一'..='龥').contains(&head)
        || "不没无非别未否禁勿仅只限免从去已再原新".contains(head)
        || short.chars().count() < 7
        || short.contains(['，', '。', '；', ';', '|'])
    {
        return Ok(None);
    }
    // Do not infer a different object merely from a suffix. The owner
    // must also have used the complete expression in the original history.
    if !sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM sessions WHERE session_id=$1 AND role='user' AND (strpos(content,$2)>0 OR strpos(replace(content,'也',''),$2)>0))")
        .bind(session).bind(needle).fetch_one(&mut **tx).await? {return Ok(None);}
    let rows=sqlx::query_scalar::<_,String>("SELECT content FROM memories WHERE scope=$1 AND kind='user' AND strpos(content,$2)>0 LIMIT 2")
        .bind(scope).bind(short).fetch_all(&mut **tx).await?;
    Ok((rows.len() == 1
        && rows[0]
            .split(['。', '；', ';', '，', ',', '！', '？', '\n'])
            .any(|s| s.trim() == short))
    .then(|| short.to_owned()))
}
pub fn correct_clauses(text: &str, needle: &str, new: &str) -> String {
    let Some(other) = Targets::new(needle).residual(text) else {
        return new.to_string();
    };
    if other == text || new.contains(&other) {
        return new.to_owned();
    }
    format!("{other}；{new}")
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
        // Fast rejection only for characters invariant under normalized().
        if self.0.iter().all(|s| {
            s.chars()
                .find(|c| ('一'..='龥').contains(c))
                .is_some_and(|ch| !text.contains(ch))
        }) {
            return false;
        }
        let t = normalized(text);
        self.0.iter().any(|v| {
            t.contains(v)
                || (v.chars().count() >= 7
                    && !v.contains('也')
                    && t.contains('也')
                    && t.replace('也', "").contains(v))
        })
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
    // Official QQ stores short-lived rendered shards separately from source
    // rows. A split or paraphrase is not safely searchable by a forgotten
    // substring. Expire that principal's cache in this same transaction.
    // Never use the group target alone: the member tag is part of ownership.
    if scope == format!("conversation:qqofficial:{id}") {
        sqlx::query("DELETE FROM delivery_ledger d USING conversation_state c
            WHERE c.session_id=$1 AND c.channel='qqofficial' AND c.reminder_key=d.chat_key
            AND ((d.scene='c2c' AND d.chat_key='qqc2c:'||d.target)
              OR (d.scene='group' AND d.chat_key='qqgroup:'||d.target||':member:'||right(d.chat_key,12)
                  AND right(d.chat_key,12) ~ '^[0-9a-f]{12}$'))")
            .bind(id).execute(&mut **tx).await?;
    }
    // A handoff can paraphrase any source. Never reuse it across an epoch.
    sqlx::query("UPDATE sessions SET tool_calls=tool_calls-'compact' WHERE session_id=$1 AND role='assistant' AND tool_calls ? 'compact'")
        .bind(id).execute(&mut **tx).await?;
    // Receipts can quote another source. Invalidate all derived excerpts in this scope.
    sqlx::query("UPDATE action_receipts SET evidence='' WHERE session_id=$1 AND evidence<>''")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let mut count = Count::default();
    // conversation_state and conversation_epochs are already locked, in that
    // order. Writers of new source rows use that same state row. Stream text
    // without acquiring a lock on every unrelated line. Only matched content
    // and dependency IDs survive the scan.
    for _ in 0..3 {
        let before = targets.0.len();
        let mut candidates=sqlx::query_scalar::<_,String>("SELECT content FROM sessions WHERE session_id=$1 AND role='user'
            AND content ~ '(也叫|又叫|别名|也称|外号|简称|代号|英文名|又名|昵称|曾用名|绰号|小名)'
            UNION ALL SELECT content FROM memories WHERE scope=$2 AND meta->>'source'='user'
            UNION ALL SELECT r.content FROM memory_revisions r JOIN memories m
              ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at) WHERE m.scope=$2 AND r.meta->>'source'='user' AND r.meta->>'verification'='confirmed'")
            .bind(id).bind(scope).fetch(&mut **tx);
        while let Some(text) = candidates.try_next().await? {
            targets.aliases(&text);
        }
        if targets.0.len() == before {
            break;
        }
    }
    let mut affected_mem = BTreeSet::new();
    let mut affected_lines = BTreeSet::new();
    let mut lines = Vec::new();
    let mut links = Vec::new();
    let mut memories = Vec::new();
    if let Some(note) = sqlx::query_scalar::<_, String>(
        "SELECT note FROM image_consents WHERE session_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
        && targets.hits(&note)
    {
        sqlx::query("DELETE FROM image_consents WHERE session_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    let mut image_sources = BTreeSet::new();
    for (key, note, source) in sqlx::query_as::<_, (i64, String, Option<i64>)>(
        "SELECT id,note,source_id FROM context_images WHERE session_id=$1",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?
    {
        if targets.hits(&note) {
            if let Some(source) = source {
                image_sources.insert(source);
            }
            sqlx::query("DELETE FROM context_images WHERE id=$1 AND session_id=$2")
                .bind(key)
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
    }
    {
        let mut stream = sqlx::query_as::<_, Entry>(
            "SELECT id,role,coalesce(content,''),coalesce(tool_calls,'{}') FROM sessions
            WHERE session_id=$1 ORDER BY id",
        )
        .bind(id)
        .fetch(&mut **tx);
        let mut paired = false;
        while let Some((row, role, text, meta)) = stream.try_next().await? {
            let direct = image_sources.contains(&row)
                || targets.hits(&text)
                || (meta.as_object().is_none_or(|m| !m.is_empty())
                    && targets.hits(&meta.to_string()));
            if role == "user" {
                paired = direct;
            }
            if direct || paired {
                affected_lines.insert(row);
                if role == "user" && !image_sources.contains(&row) {
                    lines.push((row, text));
                }
            } else if role != "user"
                && (meta["source_ids"].as_array().is_some_and(|a| !a.is_empty())
                    || meta["memory_ids"].as_array().is_some_and(|a| !a.is_empty()))
            {
                links.push((row, meta));
            }
        }
    }
    {
        let mut stream = sqlx::query_as::<_, Entry>(
            "SELECT id,kind,content,COALESCE(meta,'{}') FROM memories WHERE scope=$1 ORDER BY id",
        )
        .bind(scope)
        .fetch(&mut **tx);
        while let Some((row, kind, text, meta)) = stream.try_next().await? {
            let hit = kind == "session_summary"
                || targets.hits(&text)
                || targets.hits(&meta.to_string())
                || linked(&meta, "source_ids", &affected_lines);
            if hit {
                affected_mem.insert(row);
            }
            if hit || meta["source_ids"].is_array() || meta["memory_ids"].is_array() {
                memories.push((row, kind, text, meta));
            }
        }
    }
    {
        let mut stream=sqlx::query_as::<_,(i64,String)>("SELECT r.memory_id,r.content FROM memory_revisions r
           JOIN memories m ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at) WHERE m.scope=$1")
            .bind(scope).fetch(&mut **tx);
        while let Some((memory, text)) = stream.try_next().await? {
            if targets.hits(&text) {
                affected_mem.insert(memory);
            }
        }
    }
    // A queued callback may still be held by a receiver. Claim uses a
    // conditional update, so a revoked entry cannot later be admitted.
    for (seq,payload) in sqlx::query_as::<_,(i64,Value)>("SELECT seq,payload FROM feishu_inbox WHERE session_id=$1 AND outcome='queued' AND payload IS NOT NULL FOR UPDATE")
        .bind(id).fetch_all(&mut **tx).await?{
        if targets.hits(&payload.to_string()){
            sqlx::query("UPDATE feishu_inbox SET payload=NULL,outcome='revoked',changed_at=now() WHERE seq=$1 AND session_id=$2 AND outcome='queued'")
                .bind(seq).bind(id).execute(&mut **tx).await?;
        }
    }
    for (key,body) in sqlx::query_as::<_,(i64,String)>("SELECT c.id,concat_ws(' ',c.new_content,c.reason) FROM memory_conflicts c JOIN memories m ON m.id=c.old_memory_id WHERE m.scope=$1")
        .bind(scope).fetch_all(&mut **tx).await?{
        if targets.hits(&body){sqlx::query("DELETE FROM memory_conflicts WHERE id=$1").bind(key).execute(&mut **tx).await?;}
    }
    // Walk recorded dependencies transitively. User statements are never
    // discarded merely because the assistant used a now-forgotten source.
    loop {
        let start = affected_lines.len() + affected_mem.len();
        for (row, meta) in &links {
            if linked(meta, "source_ids", &affected_lines)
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
    let mut remove = affected_lines.clone();
    for (row, text) in &lines {
        if let Some(kept) = targets.residual(text)
            && !replacement.is_some_and(|new| new.contains(&kept))
        {
            sqlx::query("DELETE FROM companion_threads t USING companion_watches w
                WHERE t.source_id=$1 AND w.id=t.watch_id AND w.session_id=$2 AND strpos(lower($3),lower(w.topic))=0")
                .bind(row).bind(id).bind(&kept).execute(&mut **tx).await?;
            sqlx::query("UPDATE sessions SET content=$3,tool_calls=NULL,source_epoch=NULL WHERE session_id=$1 AND id=$2")
                .bind(id).bind(row).bind(kept).execute(&mut **tx).await?;
            remove.remove(row);
        }
    }
    count.lines = affected_lines.len();
    for page in remove.into_iter().collect::<Vec<_>>().chunks(512) {
        sqlx::query("DELETE FROM sessions WHERE session_id=$1 AND id=ANY($2)")
            .bind(id)
            .bind(page)
            .execute(&mut **tx)
            .await?;
    }
    // Recompute end dates after a source was removed; a plan cannot close a fact.
    sqlx::query("WITH bounds AS (SELECT source_id,subject,predicate,
        min(observed) FILTER(WHERE state<>'计划') OVER(PARTITION BY subject,predicate ORDER BY observed,source_id ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) finish
        FROM context_edges WHERE session_id=$1)
        UPDATE context_edges e SET ended=b.finish FROM bounds b WHERE e.session_id=$1 AND
        (e.source_id,e.subject,e.predicate)=(b.source_id,b.subject,b.predicate) AND e.ended IS DISTINCT FROM b.finish")
        .bind(id).execute(&mut **tx).await?;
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
            && (meta["source"] == "user" || (kind == "user" && meta.get("source").is_none()))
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
    if replacement.is_none() {
        todos.retain(|t| !targets.hits(&t.text));
    }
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
        .bind(scope.trim_start_matches("conversation:")).bind(scope).fetch_all(&mut **tx).await?{
        if targets.hits(&key){
            sqlx::query("UPDATE agent_goal_checks SET enabled=false WHERE goal_id=$1")
                .bind(goal).execute(&mut **tx).await?;
        }
    }
    {
        let reminders=sqlx::query_as::<_,(Uuid,String)>("SELECT r.id,r.content FROM life_reminders r WHERE r.session_key IN
            (SELECT 'feishu:'||chat_id FROM companion_peers WHERE session_id=$1 AND private
             UNION SELECT reminder_key FROM conversation_state WHERE session_id=$1
             UNION SELECT channel||':'||session_id::text FROM conversation_state WHERE session_id=$1) FOR UPDATE OF r")
            .bind(id).fetch_all(&mut **tx).await?;
        for (key, text) in reminders {
            if targets.hits(&text) {
                if replacement.is_some() {
                    sqlx::query("UPDATE life_reminders SET status='review' WHERE id=$1 AND status='pending'").bind(key).execute(&mut **tx).await?;
                } else {
                    sqlx::query("UPDATE life_reminders SET content='[已按本人要求清除]',status=CASE WHEN status='pending' THEN 'cancelled' ELSE status END WHERE id=$1")
                        .bind(key).execute(&mut **tx).await?;
                }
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
    fn explicit_quoted_request_is_distinct_from_discussion() {
        use crate::continuity::natural_forget;
        assert_eq!(
            natural_forget("请忘掉「旧柜号是三号」这件事吧。今天还下雨吗？"),
            Some("旧柜号是三号")
        );
        for s in [
            "忘掉“旧柜号”是什么意思？",
            "忘掉“旧柜号”这条吗？",
            "请忘掉“旧柜号”，先不要动",
            "她说忘掉“旧柜号”",
            "如果我说忘掉“旧柜号”呢",
        ] {
            assert_eq!(natural_forget(s), None, "{s}");
        }
    }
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
