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
use yq_memory::{ConsolidationPolicy, ConsolidationReport, Memories};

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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
