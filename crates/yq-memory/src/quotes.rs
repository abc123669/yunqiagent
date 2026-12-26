//! Evidence retrieval from committed turns. Query hints are never promoted to facts.
use super::{Memories, MemoryError};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct RecallPlan {
    pub question: String,
    pub hint: String,
    pub deep: bool,
    pub skip: bool,
    pub fact_budget: usize,
}
pub fn plan(question: &str, recent: &[&str]) -> RecallPlan {
    let q = question
        .trim()
        .trim_end_matches(['!', '！', '。', '~', '～', '，']);
    let skip = matches!(
        q,
        "晚安"
            | "早安"
            | "早"
            | "你好"
            | "嗨"
            | "谢谢"
            | "多谢"
            | "谢谢你"
            | "好"
            | "好的"
            | "嗯"
            | "嗯嗯"
            | "哈哈"
            | "再见"
            | "拜拜"
            | "收到"
            | "ok"
            | "OK"
            | "good night"
            | "hi"
    );
    let vague = [
        "以前",
        "之前",
        "上回",
        "当初",
        "那件",
        "原话",
        "曾经",
        "后来",
        "那个",
        "这件",
        "上次",
        "他送",
        "她送",
        "之后",
        "继续",
        "接着",
        "然后呢",
        "那时",
        "当时",
        "结果呢",
        "装好",
        "做完",
        "那块",
        "那张",
        "那台",
        "他给",
        "她给",
        "那次",
        "原来",
    ]
    .iter()
    .any(|s| q.contains(s));
    let deep = vague
        || [
            "记得",
            "以前",
            "之前",
            "说过",
            "哪次",
            "原话",
            "几月",
            "去年",
            "上个月",
            "约定",
            "还欠",
            "当初",
            "答应",
            "曾经",
            "什么时候",
            "最初",
            "最后",
            "改主意",
            "哪天",
        ]
        .iter()
        .any(|s| q.contains(s));
    let hint = if vague {
        recent
            .iter()
            .rev()
            .filter(|s| !s.starts_with('【') && s.chars().count() >= 4)
            .take(1)
            .map(|s| s.chars().take(96).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let engineering = [
        "错误", "日志", "编译", "构建", "部署", "测试", "分析", "代码",
    ]
    .iter()
    .any(|s| q.contains(s));
    RecallPlan {
        question: question.to_string(),
        hint,
        deep,
        skip,
        fact_budget: if skip {
            0
        } else if deep {
            1550
        } else if engineering {
            1150
        } else {
            650
        },
    }
}
fn grams(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let lower = text.to_lowercase();
    let chars: Vec<_> = lower.chars().take(400).collect();
    for pair in chars.windows(2) {
        if pair.iter().any(|c| !c.is_alphanumeric()) {
            continue;
        }
        let t = pair.iter().collect::<String>();
        if !matches!(
            t.as_str(),
            "后来"
                | "了吗"
                | "上次"
                | "记得"
                | "之前"
                | "前的"
                | "那件"
                | "那个"
                | "这个"
                | "什么"
                | "怎么"
                | "现在"
                | "时候"
                | "当时"
                | "哪次"
                | "我的"
                | "我说"
                | "说过"
                | "你说"
                | "后的"
                | "然后"
                | "还记"
                | "得我"
                | "我想"
                | "我有"
                | "可以"
                | "一下"
                | "接着"
                | "继续"
                | "还没"
                | "是什"
                | "上个"
                | "来的"
        ) && !terms.contains(&t)
        {
            terms.push(t)
        }
    }
    if ["送给", "送我", "送了", "给我"]
        .iter()
        .any(|s| lower.contains(s))
    {
        for verb in ["送我", "送给", "送了", "给我"] {
            if !terms.iter().any(|t| t == verb) {
                terms.push(verb.into());
            }
        }
    }
    terms.truncate(48);
    terms
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Quote {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub trace: Option<String>,
}
impl Quote {
    pub fn status(&self) -> &'static str {
        let s = &self.content;
        if self.role == "tool" {
            return "工具记录";
        }
        if self.role == "assistant" {
            return "助手陈述，非用户确认";
        }
        if s.ends_with(['?', '？']) {
            return "提问";
        }
        if ["放弃", "取消", "改成", "改为", "更正", "不再"]
            .iter()
            .any(|t| s.contains(t))
        {
            return "变更";
        }
        if ["没", "不算", "不要", "除外", "别", "禁止"]
            .iter()
            .any(|t| s.contains(t))
        {
            return "否定或条件";
        }
        if [
            "打算", "准备", "计划", "想要", "考虑", "预计", "将要", "可能", "想装",
        ]
        .iter()
        .any(|t| s.contains(t))
        {
            return "意向，不能证明完成";
        }
        if ["答应", "约定", "承诺", "到时候"]
            .iter()
            .any(|t| s.contains(t))
        {
            return "约定";
        }
        if ["已经", "装好了", "做完", "解决了", "完成了"]
            .iter()
            .any(|t| s.contains(t))
        {
            return "本人报告结果";
        }
        "本人原话"
    }
    pub fn render(&self, limit: usize) -> String {
        let mut text = self.content.chars().take(limit).collect::<String>();
        if self.content.chars().count() > limit {
            text.push('…');
        }
        let trace = self
            .trace
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(" [工具轨迹 {}]", s.chars().take(160).collect::<String>()))
            .unwrap_or_default();
        format!(
            "[#{} {} {} {}] {}{}",
            self.id,
            self.created_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M %:z"),
            self.role,
            self.status(),
            text,
            trace
        )
    }
}
fn score(q: &Quote, terms: &[String], hints: &[String]) -> i32 {
    let s = q.content.to_lowercase();
    let overlap = |v: &[String]| v.iter().filter(|t| s.contains(t.as_str())).count() as i32;
    let direct = overlap(terms);
    let context = overlap(hints);
    if direct + context == 0 {
        return 0;
    }
    // With an elliptical follow-up, overlap with the latest subject outranks
    // a generic completion verb shared by an unrelated project.
    if hints.len() >= 2 && context == 0 && direct < 2 {
        return 0;
    }
    let mut weight = direct * 9 + context * 7;
    if q.role == "user" {
        weight += 3;
    }
    if !hints.is_empty() && q.status() == "提问" {
        weight -= 1000
    }
    if q.role == "assistant" {
        weight -= 6;
    }
    if s.contains("改为") || s.contains("更正") {
        weight += 2
    }
    weight
}
pub fn rerank(rows: Vec<Quote>, question: &str, hint: &str, limit: usize) -> Vec<Quote> {
    let primary = grams(question);
    let secondary = grams(hint);
    let mut rows = rows
        .into_iter()
        .map(|q| (score(&q, &primary, &secondary), q))
        .filter(|r| r.0 > 0)
        .collect::<Vec<_>>();
    rows.sort_by_key(|(s, q)| std::cmp::Reverse((*s, q.created_at, q.id)));
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(|(_, q)| seen.insert((q.role.clone(), q.content.trim().to_lowercase())))
        .take(limit.min(20))
        .map(|(_, q)| q)
        .collect()
}
pub fn render_quotes(rows: &[Quote], max_chars: usize) -> String {
    let mut output = String::new();
    let mut used = 0;
    for row in rows {
        let line = row.render(380);
        let cost = line.chars().count() + 1;
        if used + cost > max_chars {
            continue;
        }
        used += cost;
        output.push_str(&line);
        if row.content.chars().count() > 380 {
            output.push_str("（长原文用 around 携带本条 id 和 query=0 分页核对）");
        }
        output.push('\n');
    }
    output
}

impl Memories {
    pub fn conversation_id(&self) -> Option<Uuid> {
        let key = self.scope.as_deref()?.strip_prefix("conversation:")?;
        let (channel, rest) = key.split_once(':')?;
        if !matches!(
            channel,
            "feishu" | "tg" | "api" | "repl" | "onebot" | "qqofficial" | "desktop" | "tui"
        ) {
            return None;
        }
        Uuid::parse_str(rest).ok()
    }

    pub async fn quotes(
        &self,
        question: &str,
        hint: &str,
        limit: usize,
    ) -> Result<Vec<Quote>, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(Vec::new());
        };
        let primary = grams(question);
        let mut terms = primary.clone();
        for t in grams(hint) {
            if !terms.contains(&t) {
                terms.push(t)
            }
        }
        if terms.is_empty() {
            return Ok(vec![]);
        }
        let mut rows=sqlx::query_as::<_,Quote>(
            "WITH hits AS MATERIALIZED (
               SELECT id,role,left(content,8192) AS content,created_at,left(tool_calls->>'tool_trace',320) AS trace,yq_context_terms(content) AS terms
               FROM sessions WHERE session_id=$1 AND role IN ('user','assistant','tool')
                 AND yq_context_terms(content) && $2::text[] AND content IS DISTINCT FROM NULLIF($3,'')
             )
             SELECT id,role,content,created_at,trace FROM hits
             ORDER BY (terms && $4::text[]) DESC,cardinality(ARRAY(SELECT unnest(terms) INTERSECT SELECT unnest($2::text[]))) DESC,
               created_at DESC,id DESC LIMIT 64")
            .bind(id).bind(&terms).bind(hint).bind(&primary).fetch_all(&self.pool).await?;
        // Cover the character pair at the index boundary, keeping only a
        // bounded excerpt around the first match. Never bring the entire
        // long source into the prompt or a different principal's query.
        let distant = sqlx::query_as::<_, Quote>(
            "SELECT s.id,s.role,
            substring(s.content FROM greatest(1,8191+hit.pos-100) FOR 640) content,
            s.created_at,left(s.tool_calls->>'tool_trace',320) AS trace
            FROM sessions s CROSS JOIN LATERAL (
                SELECT min(nullif(strpos(lower(substr(s.content,8192)),k),0)) AS pos
                FROM unnest($2::text[]) k
            ) hit WHERE s.session_id=$1 AND s.role IN ('user','assistant','tool')
              AND char_length(s.content)>8192 AND hit.pos IS NOT NULL
            ORDER BY s.id DESC LIMIT 12",
        )
        .bind(id)
        .bind(&terms)
        .fetch_all(&self.pool)
        .await?;
        for row in distant {
            if let Some(prev) = rows.iter_mut().find(|m| m.id == row.id) {
                if score(&row, &primary, &terms) >= score(prev, &primary, &terms) {
                    *prev = row;
                }
            } else {
                rows.push(row);
            }
        }
        // The rewrite seed is already in the live tail. Returning it as its
        // own best source can hide the original event and its neighbouring use.
        if !hint.is_empty() {
            rows.retain(|r| r.content.trim() != hint.trim());
        }
        let ranked = rerank(rows, question, hint, limit);
        if !ranked.is_empty() || hint.is_empty() {
            return Ok(ranked);
        }
        // Chinese compounds may share only a single informative character.
        // Restrict fallback to characters repeated across the question and hint,
        // and to the same session. Never grant a match on a pronoun alone.
        let mut chars = Vec::new();
        for ch in question.chars().take(120) {
            if ('\u{4e00}'..='\u{9fff}').contains(&ch) && hint.contains(ch)
                && !"的一了是我他她它这那里和后前次个什怎有无谁哪呀么你们说想不就能来为到看在要还知没上下去过吗啊把很子真多时得记当给送用最近".contains(ch)
                && !chars.contains(&ch.to_string()){
                chars.push(ch.to_string());
            }
        }
        chars.truncate(4);
        if chars.is_empty() {
            return Ok(vec![]);
        }
        let mut rows = sqlx::query_as::<_, Quote>(
            "SELECT id,role,left(content,8192) AS content,created_at,NULL::text AS trace
          FROM sessions WHERE session_id=$1 AND role='user' AND content<>$3
          AND EXISTS (SELECT FROM unnest($2::text[]) c WHERE strpos(content,c)>0)
          ORDER BY id DESC LIMIT 20",
        )
        .bind(id)
        .bind(chars)
        .bind(hint)
        .fetch_all(&self.pool)
        .await?;
        rows.retain(|q| q.status() != "提问");
        rows.truncate(limit.min(3));
        Ok(rows)
    }

    /// Deep links still resolve on the owning session and current raw row.
    /// The offset is in Unicode characters, not bytes.
    pub async fn page(&self, source: i64, offset: i32) -> Result<Option<String>, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(None);
        };
        if !(0..=10000000).contains(&offset) {
            return Ok(None);
        }
        let row=sqlx::query_as::<_,Quote>(
          "SELECT id,role,substring(content FROM $3 FOR 1201) AS content,created_at,
          left(tool_calls->>'tool_trace',240) AS trace FROM sessions
          WHERE session_id=$1 AND id=$2 AND role IN ('user','assistant','tool') AND char_length(content)>=$3")
          .bind(id).bind(source).bind(offset+1).fetch_optional(&self.pool).await?;
        Ok(row.map(|r| {
            let mut text = r.render(1200);
            if r.content.chars().count() > 1200 {
                text.push_str(&format!(
                    "\n后续原文 /原文 #{source} {}，或 memory around 传 id 和 query=\"{}\"。",
                    offset + 1200,
                    offset + 1200
                ));
            }
            text
        }))
    }

    pub async fn around(&self, source: i64) -> Result<Vec<Quote>, MemoryError> {
        let Some(id) = self.conversation_id() else {
            return Ok(Vec::new());
        };
        Ok(sqlx::query_as::<_,Quote>(
           "WITH anchor AS (SELECT id FROM sessions WHERE session_id=$1 AND id=$2 AND role IN ('user','assistant','tool')),
            nearby AS ((SELECT * FROM sessions WHERE session_id=$1 AND id<=(SELECT id FROM anchor)
               AND role IN ('user','assistant','tool') ORDER BY id DESC LIMIT 3)
               UNION ALL (SELECT * FROM sessions WHERE session_id=$1 AND id>(SELECT id FROM anchor)
               AND role IN ('user','assistant','tool') ORDER BY id LIMIT 2))
            SELECT id,role,left(content,8192) AS content,created_at,left(tool_calls->>'tool_trace',320) AS trace
            FROM nearby ORDER BY id").bind(id).bind(source).fetch_all(&self.pool).await?)
    }
}

pub fn timeline(rows: &[Quote]) -> String {
    // Recompute the hierarchy from source IDs, never summarize an earlier summary.
    let mut months = BTreeMap::new();
    for row in rows {
        let month = row
            .created_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m")
            .to_string();
        months.entry(month).or_insert_with(Vec::new).push(row);
    }
    let mut text = String::new();
    for (month, mut group) in months {
        group.sort_by_key(|r| (r.created_at, r.id));
        text.push_str(&format!("{} · {} 条记录\n", month, group.len()));
        for r in group {
            text.push_str(&r.render(180));
            text.push('\n');
        }
    }
    text
}

/// Preserve RRF order as a tie-breaker, prefer direct verified matches, never
/// inject a row just because it was written recently.
pub fn rank_facts(
    mut hits: Vec<crate::search::SearchHit>,
    question: &str,
) -> Vec<crate::search::SearchHit> {
    let tokens = grams(question);
    let mut seen = HashSet::new();
    hits.retain(|r| {
        r.vector_rank.is_some() || r.fulltext_rank.is_some() || r.substring_rank.is_some()
    });
    hits.sort_by_cached_key(|r| {
        let text = r.content.to_lowercase();
        let count = tokens
            .iter()
            .filter(|t| text.contains(t.as_str()))
            .count()
            .min(10) as i32;
        let score = count * 4
            + i32::from(r.fulltext_rank.is_some()) * 6
            + i32::from(r.vector_rank.is_some()) * 3
            - i32::from(r.unverified) * 3
            - i32::from(r.kind == "session_summary") * 2;
        std::cmp::Reverse(score)
    });
    hits.retain(|r| seen.insert(r.content.trim().to_lowercase()));
    hits
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_intent_and_rerank_leave_uncertainty_visible() {
        let example = plan("后来那台怎么样？", &["临时聊点别的", "沈姨借给我的相机"]);
        assert_eq!(example.question, "后来那台怎么样？");
        assert!(example.deep && example.hint.contains("相机"));
        assert!(plan("晚安！", &[]).skip);
        assert!(!plan("晚安之前说过几点出发？", &[]).skip);
        let row = |id, role: &str, text: &str| Quote {
            id,
            role: role.into(),
            content: text.into(),
            trace: None,
            created_at: Utc::now(),
        };
        let rows = vec![
            row(3, "assistant", "相机一定修好了"),
            row(2, "user", "小唐的相机换过镜头"),
            row(1, "user", "沈姨的相机打算下周送修"),
        ];
        let sorted = rerank(rows, "沈姨那台相机后来怎样？", "", 3);
        assert_eq!(sorted[0].id, 1);
        assert!(sorted[0].status().contains("意向"));
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_originals_survive_restart_and_obey_scope() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let first:i64=sqlx::query_scalar("INSERT INTO sessions(session_id,role,content,created_at) VALUES($1,'user','同事阿南给了我一块128GB硬盘，打算装服务器',now()-interval '94 days') RETURNING id")
           .bind(a).fetch_one(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions(session_id,role,content,tool_calls) VALUES
            ($1,'assistant','可以先验盘','{\"tool_trace\":\"disk-check:skipped\"}'),
            ($1,'user','阿西送的512GB硬盘已经装在笔记本里',NULL),
            ($2,'user','同事阿南的128GB硬盘确实已经装好',NULL)",
        )
        .bind(a)
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions(session_id,role,content)
           SELECT $1,'user','周末看球 '||n FROM generate_series(1,12000)n",
        )
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let pool = yq_db::connect(&url).await.unwrap();
        let repo = Memories::new(pool.clone()).for_conversation(&format!("feishu:{a}"));
        let query = plan("后来装好了吗？", &["刚说到阿南给的硬盘"]);
        let matches = repo.quotes(&query.question, &query.hint, 5).await.unwrap();
        assert_eq!(matches[0].id, first);
        assert!(matches[0].status().contains("意向"));
        assert!(!render_quotes(&matches, 1800).contains("确实"));
        assert!(
            repo.around(first)
                .await
                .unwrap()
                .iter()
                .any(|q| q.trace.is_some())
        );
        let peer = Memories::new(pool.clone()).for_conversation(&format!("feishu:{b}"));
        assert!(peer.around(first).await.unwrap().is_empty());
        let page:i64=sqlx::query_scalar("INSERT INTO sessions(session_id,role,content) VALUES($1,'user',repeat('长',1400)||'尾句') RETURNING id").bind(a).fetch_one(&pool).await.unwrap();
        assert!(!repo.page(page, 0).await.unwrap().unwrap().contains("尾句"));
        assert!(
            repo.page(page, 1200)
                .await
                .unwrap()
                .unwrap()
                .contains("尾句")
        );
        assert!(peer.page(page, 1200).await.unwrap().is_none());
        assert!(repo.page(page, -1).await.unwrap().is_none());
        assert!(
            Memories::new(pool.clone())
                .quotes("硬盘", "", 5)
                .await
                .unwrap()
                .is_empty()
        );
        let summary = repo
            .remember(super::super::MemoryKind::SessionSummary, "不应保留", 0.7)
            .await
            .unwrap();
        sqlx::query("DELETE FROM sessions WHERE id=$1")
            .bind(first)
            .execute(&pool)
            .await
            .unwrap();
        assert!(repo.around(first).await.unwrap().is_empty());
        assert!(repo.find_matches("不应保留").await.unwrap().is_empty());
        assert!(repo.history(summary.0).await.unwrap().is_empty());
    }

    #[test]
    fn context_ablation_same_pool_ranked_or_recent() {
        let scenarios = [
            (
                "镇上的缝纫机后来怎么样？",
                "去镇上那台缝纫机要先修踏板",
                "我给缝纫机买了条皮带",
            ),
            ("旧相簿送去哪里？", "旧相簿送去博物馆", "相簿放回客厅"),
            (
                "上次青石巷取景用什么镜头？",
                "在青石巷取景用了移轴镜头",
                "桥边取景忘了带镜头",
            ),
            ("橘子树浇水用量", "橘子树每次浇水半升", "给花园浇水"),
            ("云台项目负责人", "云台项目负责人是小许", "新项目负责人待定"),
            ("去年的青瓷碗", "去年的青瓷碗给了外婆", "青瓷碗没有库存"),
        ];
        let mut recent = 0;
        let mut ranked = 0;
        for (index, (question, desired, distractor)) in scenarios.iter().enumerate() {
            let row = |id, text: &str| Quote {
                id,
                role: "user".into(),
                content: text.to_string(),
                created_at: Utc::now(),
                trace: None,
            };
            let mut pool = vec![row(1, desired), row(2, distractor)];
            if index % 2 == 0 {
                pool.reverse()
            }
            recent += usize::from(pool[0].id == 1);
            let sorted = rerank(pool, question, "", 1);
            ranked += usize::from(sorted.first().is_some_and(|q| q.id == 1));
        }
        println!(
            "lexical ablation n={} original_order={recent} rerank={ranked}",
            scenarios.len()
        );
        assert!(ranked > recent);
    }
}
