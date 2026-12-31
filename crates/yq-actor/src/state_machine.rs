//! 二、外部状态机与动态舞台指令。
//!
//! 独立于模型维护情绪、精力、亲密度与当前生活活动，每轮转为紧凑的
//! `【舞台调度】` 注入动态区尾部，防止长对话退化为客服腔，同时不改动 KV-cache 固定区。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use yq_core::Persona;

/// 外部扮演状态机快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ActorState {
    pub session_key: String,
    /// 情绪效价：-1.0（低落/疲惫）.. 1.0（明快/雀跃）
    pub mood_valence: f32,
    /// 唤醒度：0.0（慵懒安静）.. 1.0（积极健谈）
    pub mood_arousal: f32,
    /// 精力值：0..100
    pub energy: i16,
    /// 关系亲密度：0..100
    pub intimacy: i16,
    /// 当前后台/生活循环活动摘要（可选）
    pub current_activity: String,
    pub last_interaction_at: DateTime<Utc>,
    pub silence_until: Option<DateTime<Utc>>,
}

impl ActorState {
    pub fn initial(session_key: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self {
            session_key: session_key.into(),
            mood_valence: 0.25,
            mood_arousal: 0.55,
            energy: 80,
            intimacy: 20,
            current_activity: String::new(),
            last_interaction_at: now,
            silence_until: None,
        }
    }
}

/// 确定性状态机推进：不消耗任何模型配额。
///
/// - 距上次互动越久（>= 30 分钟），精力自然恢复；
/// - 深夜时段（23:00..=05:59）温和降低唤醒度，呈松弛夜聊感；
/// - 根据用户消息长度与情绪词微调 valence 与亲密度。
pub fn advance_state(
    prev: &ActorState,
    user_text: &str,
    now: DateTime<Utc>,
    local_hour: u32,
    life_activity: Option<&str>,
) -> ActorState {
    let mut next = prev.clone();
    let elapsed_mins = (now - prev.last_interaction_at).num_minutes().max(0);

    // 精力回血或消耗
    let recovery = (elapsed_mins / 15).clamp(0, 30) as i16;
    let cost = if user_text.chars().count() > 80 { 4 } else { 2 };
    next.energy = prev
        .energy
        .saturating_add(recovery)
        .saturating_sub(cost)
        .clamp(15, 100);

    // 深夜时段降低唤醒度，模拟真实作息节律
    let prev_arousal = if prev.mood_arousal.is_finite() {
        prev.mood_arousal
    } else {
        0.55
    };
    let base_arousal = if local_hour >= 23 || local_hour <= 5 {
        (prev_arousal - 0.12).max(0.20)
    } else {
        (prev_arousal + 0.03).min(0.85)
    };
    next.mood_arousal = if base_arousal.is_finite() {
        base_arousal.clamp(0.0, 1.0)
    } else {
        0.55
    };

    // 轻量情绪词微调
    let delta_v = sentiment_hint(user_text);
    let raw_valence = prev.mood_valence * 0.85 + delta_v;
    next.mood_valence = if raw_valence.is_finite() {
        raw_valence.clamp(-1.0, 1.0)
    } else {
        0.0
    };

    // 有效互动缓慢积累亲密度
    if user_text.trim().chars().count() >= 3 {
        next.intimacy = prev.intimacy.saturating_add(1).clamp(0, 100);
    }

    if let Some(act) = life_activity.map(str::trim).filter(|s| !s.is_empty()) {
        next.current_activity = act.chars().take(120).collect();
    }
    next.last_interaction_at = now;
    next
}

fn sentiment_hint(text: &str) -> f32 {
    let lower = text.to_ascii_lowercase();
    let pos = ["哈哈", "太好了", "开心", "赞", "谢谢", "nice", "good", "棒"]
        .iter()
        .filter(|w| lower.contains(**w))
        .count() as f32;
    let neg = ["烦", "累", "崩溃", "难受", "生气", "bug", "报错", "失败"]
        .iter()
        .filter(|w| lower.contains(**w))
        .count() as f32;
    (pos * 0.12 - neg * 0.10).clamp(-0.35, 0.35)
}

/// 将外部状态机翻译为紧凑的动态舞台调度指令（仅进动态区尾部）。
pub fn render_stage_direction(state: &ActorState, persona: &Persona) -> String {
    let mood_label = if state.mood_valence >= 0.4 {
        "明快轻松"
    } else if state.mood_valence <= -0.25 {
        "收敛体贴、少打趣"
    } else {
        "平和自然"
    };

    let energy_hint = if state.energy <= 35 {
        "精力偏低：句式更短更松弛，不必强行活跃"
    } else if state.mood_arousal >= 0.7 {
        "兴致较高：可带一点灵动接话，但别写成排比长段"
    } else {
        "节奏平稳：像日常顺手回消息一样自然简短"
    };

    let relation_hint = if state.intimacy >= 60 {
        format!("熟络老友感，可自然使用对{}的熟稔称呼", persona.address)
    } else if state.intimacy >= 30 {
        format!("已经比较熟悉，保持{}的口吻即可", persona.tone)
    } else {
        "初熟阶段，保留分寸感，不强行套近乎".to_string()
    };

    let mut out = format!(
        "【舞台调度】\n- 当前状态：情绪={}（{:.2}），精力={}/100，亲密度={}/100\n- 表演指令：{}\n- 关系尺度：{}",
        mood_label, state.mood_valence, state.energy, state.intimacy, energy_hint, relation_hint
    );
    if !state.current_activity.is_empty() {
        out.push_str(&format!("\n- 刚在做的事：{}", state.current_activity));
    }
    out
}

/// 从 PostgreSQL 读取会话状态；不存在时返回初始默认状态。
pub async fn load_state(pool: &PgPool, session_key: &str) -> Result<ActorState, sqlx::Error> {
    let row = sqlx::query_as::<_, ActorState>(
        "SELECT session_key, mood_valence, mood_arousal, energy, intimacy,
                current_activity, last_interaction_at, silence_until
         FROM actor_persona_state WHERE session_key = $1",
    )
    .bind(session_key)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or_else(|| ActorState::initial(session_key, Utc::now())))
}

/// 幂等落库最新状态。
pub async fn upsert_state(pool: &PgPool, state: &ActorState) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO actor_persona_state
            (session_key, mood_valence, mood_arousal, energy, intimacy, current_activity, last_interaction_at, silence_until, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())
         ON CONFLICT (session_key) DO UPDATE SET
            mood_valence = EXCLUDED.mood_valence,
            mood_arousal = EXCLUDED.mood_arousal,
            energy = EXCLUDED.energy,
            intimacy = EXCLUDED.intimacy,
            current_activity = EXCLUDED.current_activity,
            last_interaction_at = EXCLUDED.last_interaction_at,
            silence_until = EXCLUDED.silence_until,
            updated_at = now()",
    )
    .bind(&state.session_key)
    .bind(state.mood_valence)
    .bind(state.mood_arousal)
    .bind(state.energy)
    .bind(state.intimacy)
    .bind(&state.current_activity)
    .bind(state.last_interaction_at)
    .bind(state.silence_until)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[test]
    fn state_machine_advances_energy_night_arousal_and_stage_direction() {
        let t0 = Utc::now() - ChronoDuration::hours(2);
        let prev = ActorState {
            energy: 50,
            mood_arousal: 0.65,
            intimacy: 35,
            ..ActorState::initial("qq:1001", t0)
        };
        let next = advance_state(
            &prev,
            "哈哈今天终于搞定了！",
            Utc::now(),
            23,
            Some("刚整理完 2.0 进度"),
        );
        assert!(next.energy > 50, "2 小时未互动后精力应恢复");
        assert!(
            next.mood_arousal < prev.mood_arousal,
            "深夜唤醒度应柔和下降"
        );
        assert!(next.intimacy == 36);
        assert_eq!(next.current_activity, "刚整理完 2.0 进度");

        let stage = render_stage_direction(&next, &Persona::default());
        assert!(stage.contains("【舞台调度】"));
        assert!(stage.contains("刚整理完 2.0 进度"));
    }

    #[test]
    fn advance_state_saturates_i16_and_recovers_from_non_finite_mood() {
        let now = Utc::now();
        let prev = ActorState {
            mood_valence: f32::NAN,
            mood_arousal: f32::NAN,
            energy: i16::MAX,
            intimacy: i16::MAX,
            ..ActorState::initial("qq:corrupt", now - ChronoDuration::hours(5))
        };
        let next = advance_state(&prev, "哈哈太好了", now, 12, None);
        assert_eq!(next.energy, 100);
        assert_eq!(next.intimacy, 100);
        assert!(next.mood_valence.is_finite() && (-1.0..=1.0).contains(&next.mood_valence));
        assert_eq!(next.mood_valence, 0.0);
        assert!(next.mood_arousal.is_finite() && (0.0..=1.0).contains(&next.mood_arousal));

        let neg_prev = ActorState {
            mood_valence: f32::INFINITY,
            energy: i16::MIN,
            intimacy: i16::MIN,
            ..ActorState::initial("qq:corrupt-neg", now)
        };
        let neg_next = advance_state(&neg_prev, "hello", now, 12, None);
        assert_eq!(neg_next.energy, 15);
        assert_eq!(neg_next.intimacy, 0);
        assert_eq!(neg_next.mood_valence, 0.0);
    }
}
