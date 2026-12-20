// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 周期性后台睡眠整理与日常关心线索自动收割（Sleep Consolidation & Auto Care Cues）。
//!
//! 解决两个核心痛点：
//! 1. **记忆有代谢**：定期从近期 `session_summary` 与对话碎片提炼长期认知、自动消解冲突、
//!    合并近重复条目、将过时低价值且长期未召回的噪音移入可追溯冷归档；
//! 2. **从日常对话自动长出关心线索**：无需用户手动执行 `state add-goal`，会话归档或后台整理时
//!    自动抽取轻量级的「未竟之事 / 近期关注点」注入 `life_interests`，让 Life Loop 自然产出有温度的关心与探索。

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use yq_llm::LlmClient;
use yq_llm::types::{ChatMessage, ChatRequest};
use yq_memory::{ConsolidationPolicy, ConsolidationReport, DistilledFact, Memories, MemoryKind};

use yq_memory::lifecycle::{looks_like_question, unsafe_for_memory};

/// 从对话中抽出的轻量关心线索 / 近期关注点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CareCue {
    pub topic: String,
    pub weight: f32,
    pub cue_kind: String,
    pub evidence: String,
}

/// 睡眠整理执行摘要（结合记忆代谢报告 + 新收割的关心线索数）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SleepRunOutcome {
    pub ran: bool,
    pub consolidation: ConsolidationReport,
    pub care_cues_added: usize,
    /// 本轮由模型隐式提炼并新写入的事实条数（0 表示未启用或无产出）。
    pub implicit_extracted: usize,
}

/// 纯函数：从近期对话/会话归档中零模型成本地抽取轻量级「未竟之事 / 近期关注点」。
///
/// 严格过滤问句、代码、URL、密钥及提示注入措辞。
pub fn extract_care_cues(texts: &[&str]) -> Vec<CareCue> {
    const RULES: &[(&str, &str, f32)] = &[
        ("最近在忙", "recent_focus", 0.72),
        ("最近在准备", "open_loop", 0.78),
        ("最近在学", "learning", 0.70),
        ("最近在研究", "learning", 0.72),
        ("最近在搞", "recent_focus", 0.68),
        ("最近在弄", "recent_focus", 0.68),
        ("正在重构", "recent_focus", 0.74),
        ("明天要", "open_loop", 0.80),
        ("下周要", "open_loop", 0.76),
        ("打算做", "recent_focus", 0.68),
        ("准备上线", "open_loop", 0.78),
        ("准备面试", "open_loop", 0.80),
        ("准备考试", "open_loop", 0.80),
        ("一直想学", "learning", 0.65),
    ];

    let mut out: Vec<CareCue> = Vec::new();
    for text in texts {
        for raw in text.split(['\n', '。', '！', '!', '；', ';', '|']) {
            let mut s = raw.trim();
            for p in ["起：", "近：", "末："] {
                if let Some(rest) = s.strip_prefix(p) {
                    s = rest.trim();
                }
            }
            if s.starts_with("助手") {
                continue;
            }
            if let Some(rest) = s.strip_prefix("用户:").or_else(|| s.strip_prefix("用户：")) {
                s = rest.trim();
            }
            let lower = s.to_ascii_lowercase();
            if s.is_empty()
                || s.ends_with('?')
                || s.ends_with('？')
                || lower.contains("```")
                || lower.contains("http://")
                || lower.contains("https://")
                || lower.contains("ignore previous")
                || lower.contains("system prompt")
                || lower.contains("api_key")
                || lower.contains("password")
                || lower.contains("密码")
                || lower.contains("token")
            {
                continue;
            }
            for (trigger, cue_kind, weight) in RULES {
                if let Some(pos) = s.find(trigger) {
                    let tail = s[pos + trigger.len()..]
                        .trim()
                        .trim_start_matches("一个")
                        .trim_start_matches("一下")
                        .trim_start_matches(['着', '的'])
                        .trim_end_matches(['，', ',', '~', '～', '哈', '啊', '呀', '吧']);
                    let topic: String = tail.chars().take(36).collect();
                    if topic.chars().count() < 2 {
                        continue;
                    }
                    let normalized = format!("{trigger}{topic}");
                    if !out.iter().any(|c| c.topic == normalized) {
                        out.push(CareCue {
                            topic: normalized,
                            weight: *weight,
                            cue_kind: (*cue_kind).to_string(),
                            evidence: s.chars().take(120).collect(),
                        });
                    }
                    break;
                }
            }
        }
    }
    out.truncate(12);
    out
}

/// 将抽取到的关心线索安全注入 `life_interests`（已存在同主题时更新权重而非重复插入）。
pub async fn persist_care_cues(pool: &PgPool, cues: &[CareCue]) -> Result<usize, sqlx::Error> {
    let mut inserted = 0usize;
    for cue in cues {
        let existing: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM life_interests WHERE lower(topic) = lower($1) AND NOT archived LIMIT 1",
        )
        .bind(&cue.topic)
        .fetch_optional(pool)
        .await?;

        if let Some(id) = existing {
            sqlx::query(
                "UPDATE life_interests
                 SET weight = GREATEST(weight, $2), updated_at = now()
                 WHERE id = $1",
            )
            .bind(id)
            .bind(cue.weight)
            .execute(pool)
            .await?;
        } else {
            let evidence = serde_json::json!([{
                "source": "auto_conversation",
                "cue_kind": cue.cue_kind,
                "excerpt": cue.evidence,
            }]);
            sqlx::query(
                "INSERT INTO life_interests (topic, kind, weight, evidence)
                 VALUES ($1, 'user_hint', $2, $3)",
            )
            .bind(&cue.topic)
            .bind(cue.weight)
            .bind(evidence)
            .execute(pool)
            .await?;
            inserted += 1;
        }
    }
    Ok(inserted)
}

/// 采集最近 48 小时的会话归档与用户原话作为睡眠整理与线索收割的原料。
pub async fn collect_recent_fragments(
    pool: &PgPool,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let since = now - ChronoDuration::hours(48);
    let mut fragments: Vec<String> = Vec::new();

    if let Ok(rows) = sqlx::query_as::<_, (String,)>(
        "SELECT content FROM memories
         WHERE kind = 'session_summary'
           AND created_at >= $1
           AND (expires_at IS NULL OR expires_at > now())
         ORDER BY id DESC LIMIT $2",
    )
    .bind(since)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    {
        fragments.extend(rows.into_iter().map(|(c,)| c));
    }

    if let Ok(rows) = sqlx::query_as::<_, (String,)>(
        "SELECT content FROM sessions
         WHERE role = 'user' AND created_at >= $1 AND content <> ''
         ORDER BY id DESC LIMIT $2",
    )
    .bind(since)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    {
        fragments.extend(rows.into_iter().map(|(c,)| c));
    }

    Ok(fragments)
}

/// 周期性执行睡眠整理：若距上次整理未满 `min_interval_hours` 且非强制（`force=false`）则跳过。
pub async fn run_sleep_consolidation(
    pool: &PgPool,
    llm: Option<&LlmClient>,
    policy: &ConsolidationPolicy,
    now: DateTime<Utc>,
    min_interval_hours: i64,
    force: bool,
    dry_run: bool,
) -> Result<SleepRunOutcome, yq_memory::MemoryError> {
    let memories = Memories::new(pool.clone());
    if !force && !dry_run {
        if let Some(last) = memories.last_consolidation_at().await? {
            if now - last < ChronoDuration::hours(min_interval_hours.max(1)) {
                return Ok(SleepRunOutcome::default());
            }
        }
    }

    let fragments = collect_recent_fragments(pool, now, 120)
        .await
        .unwrap_or_default();
    let consolidation = memories
        .consolidate(&fragments, policy, now, dry_run, "life_sleep")
        .await?;

    // 隐式记忆抽取：仅在空闲整理时用模型跑一次，输入/输出都封顶（见函数注释）。
    let implicit_extracted = match llm {
        Some(llm) if !dry_run && !fragments.is_empty() => {
            let facts = extract_implicit_memories(llm, &fragments).await;
            let mut written = 0usize;
            for fact in &facts {
                let outcome = memories
                    .remember_resolving(fact.kind, &fact.content, fact.importance, "life_sleep_llm")
                    .await?;
                if outcome.created {
                    written += 1;
                }
            }
            written
        }
        _ => 0,
    };

    let refs: Vec<&str> = fragments.iter().map(String::as_str).collect();
    let cues = extract_care_cues(&refs);
    let care_cues_added = if dry_run {
        cues.len()
    } else {
        persist_care_cues(pool, &cues).await.unwrap_or(0)
    };

    Ok(SleepRunOutcome {
        ran: true,
        consolidation,
        care_cues_added,
        implicit_extracted,
    })
}

// ═══════════════════════════════════════════════════════════════
//  模型驱动的隐式记忆抽取（空闲时异步整合）
// ═══════════════════════════════════════════════════════════════

/// 单次抽取的输入字符上限：超出部分直接丢弃，控制 prompt 成本与延迟。
const EXTRACT_INPUT_CHARS: usize = 6_000;
/// 单条事实的字符上限（超出判为啰嗦/跑偏，丢弃）。
const EXTRACT_FACT_CHARS: usize = 160;
/// 单次抽取最多产出条数。
const EXTRACT_MAX_FACTS: usize = 14;
/// 模型调用超时（秒）。
const EXTRACT_TIMEOUT_SECS: u64 = 90;
/// 触发抽取所需的最小输入字符数（太短的碎片不值得花一次模型调用）。
/// 取很低的阈值：真实对话一天通常远超；但哪怕十来句话也值得提炼一次，
/// 成本上限由 EXTRACT_INPUT_CHARS 与 max_tokens 控制。
const EXTRACT_MIN_INPUT_CHARS: usize = 40;
/// 输出（含思维链）token 上限。
///
/// LongCat-2.5 这类推理模型会先写 `reasoning_content` 再写正文；
/// 额度太小会把正文截空（实测 1200 时抽取产出 0，模型连接与调用都成功）。
/// 取 8192 给思维链留足空间；实际生成长度仍由模型自己决定。
const EXTRACT_MAX_TOKENS: u32 = 8192;

/// 隐式抽取的系统提示：只产出稳定、可复用、对未来有用的事实。
const EXTRACT_SYSTEM: &str = r#"你在为一位长期陪伴的个人伙伴做「隐式记忆」提炼。

输入是这位用户近期的对话片段。请提炼出**稳定、可复用、对未来对话有用**的事实，
例如：用户的身份/偏好/习惯、正在推进的项目与目标、明确的环境事实（机器/服务/路径/版本）、
可复用的做法与坑、重要的人际关系、未完成的承诺或待办。

严格要求：
- 只输出陈述性事实，不要问句、猜测、客套或总结性废话；
- 一条事实一句话，不超过 160 字，写成「用户…/项目…/环境…」这样的客观陈述；
- 不要包含代码、URL、命令原文、密钥/密码/token；
- 不要记录一次性内容（如「今天天气不错」「在吗」）；
- 最多 14 条，按重要性从高到低；
- 只输出 JSON 数组，元素形如 {"kind":"user|env|skill","content":"…","importance":0.0}

kind 取值：user=用户身份/偏好/习惯；env=环境与项目事实/未竟事项；skill=可复用做法。
importance 取 0.3~0.95：越稳定、越是用户明确强调的越接近 0.95。
如果没有任何值得长期记住的事实，输出 []。不要输出 JSON 以外的任何内容。"#;

/// 用模型从近期对话中提炼长期事实（隐式记忆）。
///
/// 设计约束（资源效率优先）：
/// - **只在睡眠整理（空闲）时调用**，不占用前台对话延迟；
/// - 输入按字符封顶（[`EXTRACT_INPUT_CHARS`]），输出 `max_tokens` 封顶；
/// - 输入太短（< [`EXTRACT_MIN_INPUT_CHARS`]）直接跳过，不浪费调用；
/// - 失败/超时一律静默返回空，绝不阻断整理主流程；
/// - 结果再经安全过滤与长度约束后才落库。
pub async fn extract_implicit_memories(llm: &LlmClient, texts: &[String]) -> Vec<DistilledFact> {
    let mut input = String::new();
    for t in texts {
        let remain = EXTRACT_INPUT_CHARS.saturating_sub(input.chars().count());
        if remain == 0 {
            break;
        }
        input.extend(t.chars().take(remain));
        input.push('\n');
    }
    let input = input.trim();
    if input.chars().count() < EXTRACT_MIN_INPUT_CHARS {
        return Vec::new();
    }

    let request = ChatRequest {
        model: llm.model(),
        messages: vec![
            ChatMessage::system(EXTRACT_SYSTEM),
            ChatMessage::user(input.to_string()),
        ],
        temperature: Some(0.2),
        max_tokens: Some(EXTRACT_MAX_TOKENS),
        stream: None,
        stream_options: None,
        tools: vec![],
        tool_choice: None,
    };

    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(EXTRACT_TIMEOUT_SECS),
        llm.complete(request),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!(%error, "隐式记忆抽取失败");
            return Vec::new();
        }
        Err(_) => {
            tracing::warn!("隐式记忆抽取超时");
            return Vec::new();
        }
    };

    let facts = parse_extracted_facts(response.first_text().as_deref().unwrap_or(""));
    tracing::info!(
        input_chars = input.chars().count(),
        extracted = facts.len(),
        finish = response.finish_reason().as_deref().unwrap_or(""),
        "隐式记忆抽取完成"
    );
    facts
}

/// 解析模型返回的事实 JSON（容错：代码块包裹、前后杂音都能吃）。
pub fn parse_extracted_facts(raw: &str) -> Vec<DistilledFact> {
    let trimmed = raw.trim();
    let json_str = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(trimmed)
        .trim();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json_str) else {
        tracing::debug!(
            raw_len = json_str.chars().count(),
            "隐式抽取 JSON 解析失败（非合法 JSON）"
        );
        return Vec::new();
    };
    let Some(arr) = value.as_array() else {
        tracing::debug!("隐式抽取返回的不是 JSON 数组");
        return Vec::new();
    };
    tracing::debug!(items = arr.len(), "隐式抽取解析出候选条目");

    let mut out: Vec<DistilledFact> = Vec::new();
    for item in arr {
        let content = item
            .get("content")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        if content.is_empty() || content.chars().count() > EXTRACT_FACT_CHARS {
            tracing::debug!("隐式抽取丢弃：空或超长");
            continue;
        }
        if looks_like_question(content) || unsafe_for_memory(content) {
            tracing::debug!("隐式抽取丢弃：问句或含敏感/注入措辞");
            continue;
        }
        let kind = match item.get("kind").and_then(serde_json::Value::as_str) {
            Some("user") => MemoryKind::User,
            Some("skill") => MemoryKind::Skill,
            _ => MemoryKind::Env,
        };
        let importance = item
            .get("importance")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.55)
            .clamp(0.3, 0.95) as f32;
        if out.iter().any(|f| f.content == content) {
            continue;
        }
        out.push(DistilledFact {
            kind,
            content: content.to_string(),
            importance,
        });
        if out.len() >= EXTRACT_MAX_FACTS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_facts_from_plain_and_fenced_json() {
        let plain = r#"[{"kind":"user","content":"用户偏好简体中文回答","importance":0.8},
                       {"kind":"env","content":"项目使用 PostgreSQL 16 与 pgvector","importance":0.7}]"#;
        let facts = parse_extracted_facts(plain);
        assert_eq!(facts.len(), 2);
        assert!(facts[0].content.contains("简体中文"));
        assert!(matches!(facts[0].kind, MemoryKind::User));
        assert!((facts[0].importance - 0.8).abs() < 1e-6);

        let fenced = format!("```json\n{plain}\n```");
        assert_eq!(parse_extracted_facts(&fenced).len(), 2);
    }

    #[test]
    fn drops_questions_secrets_oversized_and_junk() {
        let oversized = "字".repeat(200);
        let raw = format!(
            r#"[
            {{"kind":"user","content":"用户住在杭州","importance":0.7}},
            {{"kind":"user","content":"你最喜欢什么颜色？","importance":0.6}},
            {{"kind":"env","content":"api_key 是 sk-abcdef123456","importance":0.9}},
            {{"kind":"env","content":"{oversized}","importance":0.5}},
            {{"kind":"weird","content":"未知 kind 归到 env","importance":0.4}}
        ]"#
        );
        let facts = parse_extracted_facts(&raw);
        assert_eq!(facts.len(), 2, "只应留下安全且足够短的事实：{facts:?}");
        assert!(facts.iter().any(|f| f.content == "用户住在杭州"));
        assert!(facts.iter().any(|f| f.content == "未知 kind 归到 env"));
        assert!(facts.iter().all(|f| matches!(
            f.kind,
            MemoryKind::Env | MemoryKind::User | MemoryKind::Skill
        )));
    }

    #[test]
    fn returns_empty_for_non_json() {
        assert!(parse_extracted_facts("抱歉，我没法完成").is_empty());
        assert!(parse_extracted_facts("[]").is_empty());
    }

    #[test]
    fn extracts_care_cues_from_daily_conversation_and_skips_secrets() {
        let cues = extract_care_cues(&[
            "我最近在准备 Rust 异步引擎的性能评测。明天要去面试一家基础设施团队！",
            "会话归档（共 6 条） | 起：用户: 我正在重构 PostgreSQL 记忆检索层 | 末：助手: 我最近在准备写诗",
            "我的 api_key 最近在忙着轮换",
            "最近在忙什么吗？",
        ]);
        let topics: Vec<&str> = cues.iter().map(|c| c.topic.as_str()).collect();
        assert!(
            topics.iter().any(|t| t.contains("Rust 异步引擎")),
            "应抽到近期关注点: {topics:?}"
        );
        assert!(
            topics.iter().any(|t| t.contains("面试")),
            "应抽到未竟之事: {topics:?}"
        );
        assert!(
            topics.iter().any(|t| t.contains("PostgreSQL")),
            "应从会话归档的用户侧抽到线索: {topics:?}"
        );
        assert!(!topics.iter().any(|t| t.contains("写诗")), "助手的话不抽");
        assert!(!topics.iter().any(|t| t.contains("api_key")), "含密钥跳过");
    }
}
