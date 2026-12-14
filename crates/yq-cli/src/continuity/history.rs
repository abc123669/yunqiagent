//! Local prompt replay is a projection, never an edit to the transcript.
//! A reply can quote a fact it learned in a different session. Carry the
//! host's ordinal dependencies through follow-ups and compaction; neither
//! the assistant's wording nor a timestamp is a reliable attribution.
use super::{Turn, enabled, ledger, signals};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;
use yq_core::message::Message;

const MAX_SOURCES: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    user: i64,
    turns: Vec<i64>,
}

impl Turn {
    pub(crate) fn stamp(&self, user: i64, mut evidence: Value) -> Value {
        if self.origin.is_some() && !self.untracked && self.sources.len() <= MAX_SOURCES {
            evidence["companion_v1"] = json!({"user":user, "turns":self.sources});
        }
        evidence
    }
}

/// One complete exchange, or one compressed segment. Losing a dependency
/// invalidates the segment, not the original conversation or a later fresh turn.
struct Segment {
    len: usize,
    sources: BTreeSet<i64>,
}

#[derive(Default)]
pub(crate) struct Window {
    messages: Vec<Message>,
    segments: Vec<Segment>,
}

type Row = (i64, String, String, Option<Value>, Vec<i64>);

impl Window {
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn push(&mut self, messages: Vec<Message>, sources: BTreeSet<i64>) {
        self.segments.push(Segment {
            len: messages.len(),
            sources,
        });
        self.messages.extend(messages);
    }

    pub fn append(&mut self, turn: &Turn, user: String, assistant: Message) {
        if !turn.untracked {
            self.push(vec![Message::user(user), assistant], turn.sources.clone());
        }
    }

    pub fn compact(&mut self, messages: Vec<Message>) {
        let refs = self.sources();
        self.clear();
        self.push(messages, refs);
    }

    fn sources(&self) -> BTreeSet<i64> {
        self.segments
            .iter()
            .flat_map(|s| s.sources.iter().copied())
            .collect()
    }

    pub async fn load(pool: &PgPool, session: Uuid) -> Self {
        if !enabled() {
            return Self::default();
        }
        // Keep the original local-owner boundary. A deleted parent, a clipped
        // pair at the 40-row edge or an out-of-order answer is never attached
        // to a different user request just because the session UUID matches.
        let rows = sqlx::query_as::<_, Row>(
            "WITH recent AS MATERIALIZED (
                SELECT id,role,content,tool_calls,companion_origin,companion_import
                FROM sessions WHERE session_id=$1 ORDER BY id DESC LIMIT 40
             ), boundary AS (
                SELECT COALESCE(max(r.id),0) AS last_unsafe FROM recent r
                WHERE r.companion_import IS NOT NULL
                OR (r.role='user' AND COALESCE(r.companion_origin,'') NOT IN ('repl','desktop','tui'))
                OR EXISTS (SELECT FROM companion_events e JOIN companion_veiled v USING(turn_no)
                           WHERE e.source_id=r.id)
                OR EXISTS (SELECT FROM companion_quiet_topics q
                           WHERE strpos(lower(r.content),q.topic)>0
                              OR strpos(lower(r.tool_calls->>'tool_trace'),q.topic)>0)
             )
             SELECT r.id,r.role,COALESCE(r.content,''),r.tool_calls,
                    ARRAY(SELECT turn_no FROM companion_events WHERE source_id=r.id)
             FROM recent r,boundary b WHERE r.id>b.last_unsafe ORDER BY r.id",
        ).bind(session).fetch_all(pool).await;
        match rows {
            Ok(rows) => Self::from_rows(rows),
            Err(_) => {
                tracing::warn!("无法核对本机续聊记录，按新会话继续");
                Self::default()
            }
        }
    }

    fn from_rows(rows: Vec<Row>) -> Self {
        let mut result = Self::default();
        let mut parent = None;
        for (id, role, text, data, events) in rows {
            if role == "user" {
                parent = Some((id, text, events));
                continue;
            }
            let Some((user, input, direct)) = parent.take() else {
                continue;
            };
            if role != "assistant" {
                continue;
            }
            // Pre-stamp answers may have seen *any* timeline version, even
            // when the user's question contains no names. Don't infer proof
            // from text or replay an old request alone as if it were pending.
            let Some(tag) = data
                .as_ref()
                .and_then(|v| v.get("companion_v1"))
                .and_then(|v| Stamp::deserialize(v).ok())
            else {
                continue;
            };
            if tag.user != user
                || tag.turns.len() > MAX_SOURCES
                || tag.turns.iter().any(|n| *n <= 0)
                || !direct.iter().all(|n| tag.turns.contains(n))
            {
                continue;
            }
            let messages = crate::messages_from_history_rows(vec![
                ("user".into(), input, None),
                (role, text, data),
            ]);
            result.push(messages, tag.turns.into_iter().collect());
        }
        result
    }

    /// Recheck after input, not just when a terminal opens. The user can
    /// change their mind from another surface while the prompt is waiting.
    pub async fn refresh(&mut self, pool: &PgPool, mut turn: Option<&mut Turn>) {
        if self.messages.is_empty() || !enabled() {
            return;
        }
        let check = async {
            let quiet;
            let (muted, pending) = if let Some(t) = turn.as_deref() {
                if t.skip_legacy || t.untracked {
                    return None;
                }
                (&t.quiet_topics[..], &t.pending[..])
            } else {
                quiet = sqlx::query_scalar::<_, String>(
                    "SELECT topic FROM companion_quiet_topics LIMIT 257",
                )
                .fetch_all(pool)
                .await
                .ok()?;
                if quiet.len() > 256 {
                    return None;
                }
                (&quiet[..], &[][..])
            };
            let ids = self.sources();
            let reusable = if ids.is_empty() {
                ids
            } else {
                ledger::reusable_turns(pool, &ids.into_iter().collect::<Vec<_>>(), pending)
                    .await
                    .ok()?
            };
            self.retain(&reusable, muted);
            Some(())
        };
        if !matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), check).await,
            Ok(Some(()))
        ) {
            self.clear();
            return;
        }
        if let Some(t) = turn.take() {
            let prior = self.sources();
            if prior.union(&t.sources).count() > MAX_SOURCES {
                // Never silently truncate dependency lists. Start a fresh
                // projection before the request that would exceed the bound.
                self.clear();
            } else {
                t.sources.extend(prior);
            }
        }
    }

    fn retain(&mut self, reusable: &BTreeSet<i64>, muted: &[String]) {
        let mut old = std::mem::take(&mut self.messages).into_iter();
        self.segments.retain(|s| {
            let frame = old.by_ref().take(s.len);
            if !s.sources.is_subset(reusable) {
                frame.for_each(drop);
                return false;
            }
            let at = self.messages.len();
            self.messages.extend(frame);
            if !muted.is_empty()
                && self.messages[at..].iter().any(|m| {
                    let text = signals::normalized(&m.content);
                    muted.iter().any(|q| text.contains(q))
                })
            {
                self.messages.truncate(at);
                return false;
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(stamp: Value) -> Window {
        Window::from_rows(vec![
            (1, "user".into(), "输入".into(), None, vec![42]),
            (
                2,
                "assistant".into(),
                "回答".into(),
                Some(json!({
                    "companion_v1": stamp,
                    "tool_trace": "[TOOL_TRACE] read(a)✓"
                })),
                vec![],
            ),
        ])
    }

    #[test]
    fn only_host_bound_pairs_with_all_direct_ordinals_replay() {
        for tag in [
            json!(null),
            json!({"user":9,"turns":[42]}),
            json!({"user":1,"turns":[]}),
            json!({"user":1,"turns":[42,-1]}),
            json!({"user":1,"turns":[42],"other":0}),
            json!({"user":1,"turns":vec![42; MAX_SOURCES+1]}),
        ] {
            assert!(pair(tag).messages().is_empty());
        }
        let rows = pair(json!({"user":1,"turns":[42,45]}));
        assert_eq!(rows.messages().len(), 2);
        assert_eq!(rows.messages()[1].content, "回答\n[TOOL_TRACE] read(a)✓");
        assert_eq!(rows.sources(), BTreeSet::from([42, 45]));
    }

    #[test]
    fn compaction_does_not_reset_dependencies_or_drop_a_new_exchange() {
        let mut w = pair(json!({"user":1,"turns":[42]}));
        w.compact(vec![Message::assistant("摘要含旧证据")]);
        w.push(vec![Message::user("另一条")], BTreeSet::from([55]));
        w.retain(&BTreeSet::from([55]), &[]);
        assert_eq!(w.messages().len(), 1);
        assert_eq!(w.messages()[0].content, "另一条");
        assert_eq!(w.sources(), BTreeSet::from([55]));
    }

    #[test]
    fn active_mute_discards_whole_exchange_not_just_named_message() {
        let mut w = Window::default();
        w.append(
            &Turn::default(),
            "题目 Azure   Sky".into(),
            Message::assistant("不应回放"),
        );
        w.append(
            &Turn::default(),
            "新消息".into(),
            Message::assistant("可回放"),
        );
        w.retain(&BTreeSet::new(), &["azure sky".into()]);
        assert_eq!(w.messages().len(), 2);
        assert_eq!(w.messages()[1].content, "可回放");
    }
}
