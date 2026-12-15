// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 四、动态表达学习与风格注入。
//!
//! 从历史对话中零成本抽取自然口语表达/黑话/短句习惯，按当前语境 bigram 相似度
//! 选出 Top 2~3 条作为 `【近期顺口表达参考】` 注入动态区尾部，脱离静态提示词僵硬感。

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ExpressionSample {
    pub id: i64,
    pub scope: String,
    pub phrase: String,
    pub scene_tag: String,
    pub example: String,
    pub weight: f32,
    pub hit_count: i32,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// 零模型开销抽取候选口语表达：只提取简短、自然、无代码/无注入风险的表达片段。
pub fn extract_candidate_expressions(text: &str) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains("```")
        || trimmed.contains("<tool_call>")
        || trimmed.contains("http://")
        || trimmed.contains("https://")
    {
        return out;
    }

    let scene = if trimmed.contains('?') || trimmed.contains('？') {
        "question"
    } else if ["累", "烦", "崩溃", "困"]
        .iter()
        .any(|w| trimmed.contains(w))
    {
        "comfort"
    } else {
        "casual"
    };

    for seg in trimmed.split(['\n', '。', '！', '？', '!', '?']) {
        let s = seg.trim();
        let chars = s.chars().count();
        if (3..=24).contains(&chars)
            && !s.chars().any(|c| c.is_control())
            && !out.iter().any(|(p, _)| p == s)
        {
            out.push((s.to_string(), scene));
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

fn bigrams(s: &str) -> BTreeSet<(char, char)> {
    let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut set = BTreeSet::new();
    for pair in chars.windows(2) {
        set.insert((pair[0], pair[1]));
    }
    set
}

fn bigram_similarity(a: &str, b: &str) -> f64 {
    let ba = bigrams(a);
    let bb = bigrams(b);
    if ba.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let inter = ba.intersection(&bb).count() as f64;
    let union = ba.union(&bb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// 按当前输入语境选出最贴切的 1~3 条风格样本。
pub fn select_style_samples<'a>(
    input: &str,
    samples: &'a [ExpressionSample],
    limit: usize,
) -> Vec<&'a ExpressionSample> {
    let mut scored: Vec<(f64, &'a ExpressionSample)> = samples
        .iter()
        .map(|s| {
            let sim = bigram_similarity(input, &format!("{} {}", s.phrase, s.example));
            let score = f64::from(s.weight.max(0.0)) * (1.0 + 3.0 * sim);
            (score, s)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    scored
        .into_iter()
        .take(limit.clamp(1, 5))
        .map(|(_, s)| s)
        .collect()
}

/// 渲染为动态区注入片段；无样本时返回 `None`。
pub fn render_style_hint(selected: &[&ExpressionSample]) -> Option<String> {
    if selected.is_empty() {
        return None;
    }
    let mut out = String::from("【近期顺口表达参考】");
    for s in selected {
        out.push_str(&format!("\n- [{}] {}", s.scene_tag, s.phrase));
        if !s.example.is_empty() {
            out.push_str(&format!("（例：{}）", s.example));
        }
    }
    Some(out)
}

pub async fn upsert_expression(
    pool: &PgPool,
    scope: &str,
    phrase: &str,
    scene_tag: &str,
    example: &str,
) -> Result<(), sqlx::Error> {
    let phrase = phrase.trim();
    if phrase.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO actor_expressions (scope, phrase, scene_tag, example, weight, hit_count, last_used_at)
         VALUES ($1, $2, $3, $4, 1.0, 1, now())
         ON CONFLICT (scope, lower(phrase)) DO UPDATE SET
            weight = LEAST(10.0, actor_expressions.weight + 0.2),
            hit_count = actor_expressions.hit_count + 1,
            last_used_at = now()",
    )
    .bind(scope)
    .bind(phrase)
    .bind(scene_tag)
    .bind(example)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn fetch_expressions(
    pool: &PgPool,
    scope: &str,
    limit: i64,
) -> Result<Vec<ExpressionSample>, sqlx::Error> {
    sqlx::query_as::<_, ExpressionSample>(
        "SELECT id, scope, phrase, scene_tag, example, weight, hit_count, last_used_at
         FROM actor_expressions
         WHERE scope = $1 OR scope = ''
         ORDER BY weight DESC, hit_count DESC, id DESC
         LIMIT $2",
    )
    .bind(scope)
    .bind(limit.clamp(1, 50))
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_selects_matching_style_samples() {
        let extracted = extract_candidate_expressions("哎呀今天真困。不过代码居然一把过了！");
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].1, "comfort");

        let s1 = ExpressionSample {
            id: 1,
            scope: "qq:1".into(),
            phrase: "先别急，喝口水歇会儿".into(),
            scene_tag: "comfort".into(),
            example: "".into(),
            weight: 1.5,
            hit_count: 3,
            last_used_at: None,
        };
        let s2 = ExpressionSample {
            id: 2,
            scope: "qq:1".into(),
            phrase: "走着，咱们看看怎么回事".into(),
            scene_tag: "casual".into(),
            example: "".into(),
            weight: 1.2,
            hit_count: 1,
            last_used_at: None,
        };
        let pool_samples = [s1, s2];
        let picked = select_style_samples("好困啊先喝口水", &pool_samples, 1);
        assert_eq!(picked[0].id, 1);
        let hint = render_style_hint(&picked).unwrap();
        assert!(hint.contains("【近期顺口表达参考】"));
    }
}
