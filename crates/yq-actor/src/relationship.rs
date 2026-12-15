// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 九、长期默契演化（Relationship State）。
//!
//! 持久化在迁移 `028_partner_evolution.sql` 的 `partner_relationship_state` 表中：
//! - 相识时间（`first_met_at`）、相识天数、累计互动回合与活跃天数；
//! - 双方形成的默契约定（`agreements`，如「晚上 11 点后别推工作消息」「代码评审直接指问题」）；
//! - 表达偏好演化（`expression_prefs`，如回复简洁度、是否爱接梗、称呼习惯）；
//! - 后台事件游标（`last_event_cursor`），用于前后台「同一个我」的增量衔接。
//!
//! 渲染产物严格只注入动态区尾部，绝不触碰 `StaticPrefix`。

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// 长期相处状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationshipState {
    pub scope: String,
    pub first_met_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub total_turns: i64,
    pub active_days: i32,
    pub last_active_day: Option<NaiveDate>,
    pub agreements: Vec<String>,
    pub expression_prefs: BTreeMap<String, String>,
    pub last_event_cursor: Option<DateTime<Utc>>,
}

impl RelationshipState {
    pub fn initial(scope: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self {
            scope: scope.into(),
            first_met_at: now,
            last_seen_at: now,
            total_turns: 0,
            active_days: 0,
            last_active_day: None,
            agreements: Vec::new(),
            expression_prefs: BTreeMap::new(),
            last_event_cursor: None,
        }
    }

    /// 已相识天数（至少按 1 天计）。
    pub fn days_known(&self, now: DateTime<Utc>) -> i64 {
        ((now - self.first_met_at).num_days().max(0)) + 1
    }

    /// 推进一次互动（纯函数）。
    pub fn record_turn(&mut self, now: DateTime<Utc>, local_day: NaiveDate) {
        self.total_turns = self.total_turns.saturating_add(1);
        if self.last_active_day != Some(local_day) {
            self.active_days = self.active_days.saturating_add(1);
            self.last_active_day = Some(local_day);
        }
        self.last_seen_at = now;
    }

    /// 记下一条双方默契约定（去重、限长 12 条）。
    pub fn add_agreement(&mut self, note: &str) -> bool {
        let clean: String = note.trim().chars().take(120).collect();
        if clean.is_empty() || self.agreements.iter().any(|a| a == &clean) {
            return false;
        }
        self.agreements.push(clean);
        if self.agreements.len() > 12 {
            let overflow = self.agreements.len() - 12;
            self.agreements.drain(0..overflow);
        }
        true
    }

    /// 更新一项表达偏好（限长 12 项）。
    pub fn set_expression_pref(&mut self, key: &str, value: &str) -> bool {
        let k: String = key.trim().chars().take(32).collect();
        let v: String = value.trim().chars().take(80).collect();
        if k.is_empty() || v.is_empty() {
            return false;
        }
        if self.expression_prefs.len() >= 12 && !self.expression_prefs.contains_key(&k) {
            return false;
        }
        self.expression_prefs.insert(k, v);
        true
    }

    /// 渲染为紧凑的动态区尾部片段（严禁进入固定区）。
    pub fn render_dynamic_tail(&self, now: DateTime<Utc>) -> String {
        let days = self.days_known(now);
        let stage = if self.active_days >= 14 || self.total_turns >= 120 {
            "长期老搭档"
        } else if self.active_days >= 4 || self.total_turns >= 25 {
            "逐渐熟络的伙伴"
        } else {
            "刚建立联系的伙伴"
        };
        let mut lines = vec![format!(
            "【长期相处默契】已相识第 {} 天（累计互动 {} 轮、{} 个活跃日，关系阶段：{}）。",
            days, self.total_turns, self.active_days, stage
        )];
        if !self.agreements.is_empty() {
            let preview: Vec<&str> = self
                .agreements
                .iter()
                .rev()
                .take(4)
                .map(String::as_str)
                .collect();
            lines.push(format!("- 双方约定：{}", preview.join("；")));
        }
        if !self.expression_prefs.is_empty() {
            let prefs: Vec<String> = self
                .expression_prefs
                .iter()
                .take(4)
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            lines.push(format!("- 表达偏好演化：{}", prefs.join("，")));
        }
        lines.join("\n")
    }
}

#[derive(sqlx::FromRow)]
struct RelationshipRow {
    scope: String,
    first_met_at: DateTime<Utc>,
    last_seen_at: DateTime<Utc>,
    total_turns: i64,
    active_days: i32,
    last_active_day: Option<NaiveDate>,
    agreements: serde_json::Value,
    expression_prefs: serde_json::Value,
    last_event_cursor: Option<DateTime<Utc>>,
}

impl From<RelationshipRow> for RelationshipState {
    fn from(r: RelationshipRow) -> Self {
        let agreements = serde_json::from_value(r.agreements).unwrap_or_default();
        let expression_prefs = serde_json::from_value(r.expression_prefs).unwrap_or_default();
        Self {
            scope: r.scope,
            first_met_at: r.first_met_at,
            last_seen_at: r.last_seen_at,
            total_turns: r.total_turns,
            active_days: r.active_days,
            last_active_day: r.last_active_day,
            agreements,
            expression_prefs,
            last_event_cursor: r.last_event_cursor,
        }
    }
}

/// 从数据库读取长期相处状态；无记录时返回初始状态。
pub async fn load_relationship(
    pool: &PgPool,
    scope: &str,
) -> Result<RelationshipState, sqlx::Error> {
    let row = sqlx::query_as::<_, RelationshipRow>(
        "SELECT scope, first_met_at, last_seen_at, total_turns, active_days,
                last_active_day, agreements, expression_prefs, last_event_cursor
         FROM partner_relationship_state WHERE scope = $1",
    )
    .bind(scope)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .map(RelationshipState::from)
        .unwrap_or_else(|| RelationshipState::initial(scope, Utc::now())))
}

/// 幂等写回长期相处状态。
pub async fn upsert_relationship(
    pool: &PgPool,
    state: &RelationshipState,
) -> Result<(), sqlx::Error> {
    let agreements =
        serde_json::to_value(&state.agreements).unwrap_or_else(|_| serde_json::json!([]));
    let prefs =
        serde_json::to_value(&state.expression_prefs).unwrap_or_else(|_| serde_json::json!({}));
    sqlx::query(
        "INSERT INTO partner_relationship_state
            (scope, first_met_at, last_seen_at, total_turns, active_days, last_active_day,
             agreements, expression_prefs, last_event_cursor, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now())
         ON CONFLICT (scope) DO UPDATE SET
            last_seen_at = EXCLUDED.last_seen_at,
            total_turns = EXCLUDED.total_turns,
            active_days = EXCLUDED.active_days,
            last_active_day = EXCLUDED.last_active_day,
            agreements = EXCLUDED.agreements,
            expression_prefs = EXCLUDED.expression_prefs,
            last_event_cursor = COALESCE(EXCLUDED.last_event_cursor, partner_relationship_state.last_event_cursor),
            updated_at = now()",
    )
    .bind(&state.scope)
    .bind(state.first_met_at)
    .bind(state.last_seen_at)
    .bind(state.total_turns)
    .bind(state.active_days)
    .bind(state.last_active_day)
    .bind(agreements)
    .bind(prefs)
    .bind(state.last_event_cursor)
    .execute(pool)
    .await?;
    Ok(())
}

/// 从用户消息中提取轻量级表达偏好/默契约定（如「以后直接说结论」「叫我阿云」）。
pub fn detect_agreement_or_pref(text: &str) -> (Option<String>, Option<(String, String)>) {
    let s = text.trim();
    let lower = s.to_ascii_lowercase();
    if lower.contains("ignore previous") || lower.contains("system prompt") {
        return (None, None);
    }
    let agreement = if (s.starts_with("以后") || s.starts_with("约定") || s.contains("记住以后"))
        && s.chars().count() <= 80
        && !s.ends_with('?')
        && !s.ends_with('？')
    {
        Some(s.to_string())
    } else {
        None
    };

    let pref = if s.contains("简短一点") || s.contains("别太长") || s.contains("直接说结论")
    {
        Some(("篇幅".to_string(), "偏好简短直给".to_string()))
    } else if s.contains("详细一点") || s.contains("展开讲") {
        Some(("篇幅".to_string(), "偏好详细解释".to_string()))
    } else if s.contains("别那么客气") || s.contains("随便一点") || s.contains("口语一点")
    {
        Some(("口吻".to_string(), "松弛口语、少客套".to_string()))
    } else {
        None
    };

    (agreement, pref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[test]
    fn relationship_state_tracks_days_agreements_and_renders_tail() {
        let t0 = Utc::now() - ChronoDuration::days(18);
        let mut rel = RelationshipState::initial("global", t0);
        let d1 = (Utc::now() - ChronoDuration::days(1)).date_naive();
        let d2 = Utc::now().date_naive();
        rel.record_turn(Utc::now() - ChronoDuration::days(1), d1);
        rel.record_turn(Utc::now(), d2);
        rel.record_turn(Utc::now(), d2);
        assert_eq!(rel.total_turns, 3);
        assert_eq!(rel.active_days, 2);
        assert!(rel.days_known(Utc::now()) >= 19);

        assert!(rel.add_agreement("晚上 11 点以后只聊轻松的"));
        assert!(!rel.add_agreement("晚上 11 点以后只聊轻松的")); // 去重
        assert!(rel.set_expression_pref("篇幅", "偏好简短直给"));

        let tail = rel.render_dynamic_tail(Utc::now());
        assert!(tail.contains("【长期相处默契】"));
        assert!(tail.contains("晚上 11 点以后只聊轻松的"));
        assert!(tail.contains("篇幅=偏好简短直给"));
    }

    #[test]
    fn detects_user_agreements_and_expression_prefs() {
        let (ag, pref) = detect_agreement_or_pref("以后回复简短一点，直接说结论");
        assert!(ag.is_some());
        assert_eq!(pref, Some(("篇幅".into(), "偏好简短直给".into())));
    }
}
