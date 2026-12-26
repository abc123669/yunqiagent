// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 分享门禁：候选 → **确定性**管道 → Sent | Defer | Discard。
//!
//! 纪律（任务书）：门禁是 **Rust 算的**，不信模型自评。规则顺序即优先级：
//!   1. mode：paused / explore_only → 全丢（mode_blocked）；alerts_only → 只放
//!      novelty ≥ alert_threshold 的（低价值 discard: low_value）；
//!   2. 人设禁忌词：文案里出现人格里明令禁止的词 → discard 'persona_taboo'；
//!   3. 过期：created_at + ttl < now → discard 'expired'；
//!   4. 勿扰窗：命中 quiet_hours → defer（到窗口结束；用户硬设置优先于
//!      learned——生效值由调用方按 origin 合成后传入，这里只吃最终值）；
//!      注意勿扰不发不等于丢弃——defer 保留候选，出窗后重议（不强行推送，
//!      也不永久吞掉）；若 defer 会直接把候选拖过期则 discard 'expired'；
//!   5. 日配额：shares_sent ≥ cap → defer 到次日零点（配额是"今日"语义）；
//!   6. 主题去重：与近期已发候选 bigram 相似度 ≥ 阈值 → discard 'duplicate'
//!      并 dup_of 指向被模仿的那条。
//!
//! 纯函数零 IO：`gate()` 吃快照吐裁决，全部规则可单测（本 crate 测试主体）。
//!
//! bigram 切分**复制自 yq-memory `src/search.rs`**（`bigrams`/`is_cjk`，
//! 复制而非依赖：yq-life 不应引入 yq-memory crate 依赖面；来源注释见函数处，
//! 若上游算法演进，此处按注释同步——相似度阈值语义两边保持一致 ≥0.85 判重）。

use std::collections::BTreeSet;

use chrono::{DateTime, Duration as ChronoDuration, Utc};

use crate::types::{DiscardReason, LifeMode, QuietHours};

/// 门禁输入快照（由调用方从 store 组装；全确定性）。
#[derive(Debug, Clone)]
pub struct GateSnapshot {
    /// 生效模式
    pub mode: LifeMode,
    /// alerts_only 放行线的 novelty 阈值
    pub alert_threshold: f32,
    /// 生效勿扰窗（user_set > learned > config 合成后的最终值）
    pub quiet: Option<QuietHours>,
    /// 当前时刻的本地分钟数（与 scheduler 同源）
    pub minute_of_day: u32,
    /// 本地"当前时间"（过期判断用 created_at 比较，统一 UTC 时刻）
    pub now: DateTime<Utc>,
    /// 候选过期时限
    pub ttl: ChronoDuration,
    /// 当日已发数 / 日配额
    pub shares_sent: i32,
    pub daily_share_cap: i32,
    /// 去重基准：近期已发送候选（文本 + id + 创建时刻）
    pub recent_sent: Vec<RecentShare>,
    /// 人格里的禁忌词（空表 = 不做这一层拦截，旧行为逐字不变）
    pub forbidden_words: Vec<String>,
    /// 相似度判重阈值
    pub dedup_threshold: f64,
}

/// 去重基准条目。
#[derive(Debug, Clone, PartialEq)]
pub struct RecentShare {
    pub id: i64,
    pub text: String,
    pub sent_at: DateTime<Utc>,
}

impl GateSnapshot {
    /// 全放行骨架（单测逐项打开拒绝面）。
    pub fn permissive() -> Self {
        Self {
            mode: LifeMode::Full,
            alert_threshold: 0.7,
            quiet: None,
            minute_of_day: 720,
            now: Utc::now(),
            ttl: ChronoDuration::hours(36),
            shares_sent: 0,
            daily_share_cap: 1,
            recent_sent: Vec::new(),
            forbidden_words: Vec::new(),
            dedup_threshold: 0.85,
        }
    }
}

/// 被评估的候选（store 读出的行裁剪成门禁需要的面）。
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateFacts {
    pub id: i64,
    pub draft_text: String,
    pub novelty: Option<f32>,
    pub created_at: DateTime<Utc>,
}

/// 门禁裁决。
#[derive(Debug, Clone, PartialEq)]
pub enum ShareVerdict {
    /// 放行发送
    Sent,
    /// 推迟到某时刻重议（勿扰/配额）
    Defer { until: DateTime<Utc> },
    /// 永久丢弃（原因落库）
    Discard {
        reason: DiscardReason,
        dup_of: Option<i64>,
    },
}

/// 当日 0 点（UTC 粗粒度即可——配额重置语义"次日"，跨时区部署下偏保守：
/// 提前重置最多差一天窗口内几小时，不会超发，因为 cap 判定用 shares_sent）。
pub fn next_local_midnight(now: DateTime<Utc>, minute_of_day: u32) -> DateTime<Utc> {
    let mins_to_midnight = 1440i64 - (minute_of_day % 1440) as i64;
    now + ChronoDuration::minutes(mins_to_midnight.max(1))
}

/// 勿扰窗结束时刻（now 起算，基于 minute_of_day 差的分钟数换算）。
pub fn quiet_end_from(now: DateTime<Utc>, quiet: QuietHours, minute_of_day: u32) -> DateTime<Utc> {
    let left = quiet.minutes_left(minute_of_day);
    now + ChronoDuration::minutes(left.max(1) as i64)
}

/// 主题去重：与任一 recent 候选相似度 ≥ threshold 即 dup（返回最早命中项）。
/// 相似度 = bigram 集合的 Jaccard（交集/并集）。Jaccard 对"短句改几个字仍判重"
/// 稳；阈值语义与 yq-memory 子串路一致（≥0.85 视为同主题）。
pub fn duplicate_check(candidate: &str, recent: &[RecentShare], threshold: f64) -> Option<i64> {
    let cand: BTreeSet<String> = bigrams(candidate).into_iter().collect();
    if cand.is_empty() {
        return None;
    }
    for r in recent {
        let other: BTreeSet<String> = bigrams(&r.text).into_iter().collect();
        if other.is_empty() {
            continue;
        }
        let inter = cand.intersection(&other).count() as f64;
        let union = cand.union(&other).count() as f64;
        if union > 0.0 && inter / union >= threshold {
            return Some(r.id);
        }
    }
    None
}

/// 门禁主干（纯函数）。**顺序即优先级**，见模块头。
pub fn gate(c: &CandidateFacts, s: &GateSnapshot) -> ShareVerdict {
    // 1. mode 分级
    match s.mode {
        LifeMode::Paused | LifeMode::ExploreOnly => {
            return ShareVerdict::Discard {
                reason: DiscardReason::ModeBlocked,
                dup_of: None,
            };
        }
        LifeMode::AlertsOnly => {
            let low = match c.novelty {
                Some(n) => n < s.alert_threshold,
                None => true, // alerts_only 下模型没给 novelty → 保守丢弃
            };
            if low {
                return ShareVerdict::Discard {
                    reason: DiscardReason::LowValue,
                    dup_of: None,
                };
            }
        }
        LifeMode::Full => {}
    }

    // 2. 人设禁忌词：文案里出现用户明令禁止的词 → 直接丢弃（不靠模型自觉）
    if s.forbidden_words
        .iter()
        .any(|word| !word.is_empty() && c.draft_text.contains(word.as_str()))
    {
        return ShareVerdict::Discard {
            reason: DiscardReason::PersonaTaboo,
            dup_of: None,
        };
    }

    // 3. 过期
    if c.created_at + s.ttl <= s.now {
        return ShareVerdict::Discard {
            reason: DiscardReason::Expired,
            dup_of: None,
        };
    }

    // 4. 勿扰窗 → defer 到窗尾（用户硬设置的生效值已由调用方合成传入）
    if let Some(q) = s.quiet {
        if q.contains(s.minute_of_day) {
            let until = quiet_end_from(s.now, q, s.minute_of_day);
            // defer 直接把候选拖过期 → 与其挂着不如 discard expired
            if c.created_at + s.ttl <= until {
                return ShareVerdict::Discard {
                    reason: DiscardReason::Expired,
                    dup_of: None,
                };
            }
            return ShareVerdict::Defer { until };
        }
    }

    // 5. 日配额 → defer 到次日
    if s.shares_sent >= s.daily_share_cap {
        let until = next_local_midnight(s.now, s.minute_of_day);
        if c.created_at + s.ttl <= until {
            return ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                dup_of: None,
            };
        }
        return ShareVerdict::Defer { until };
    }

    // 6. 主题去重（对近期已发比较；dup_of 指向被模仿条目）
    if let Some(dup_of) = duplicate_check(&c.draft_text, &s.recent_sent, s.dedup_threshold) {
        return ShareVerdict::Discard {
            reason: DiscardReason::Duplicate,
            dup_of: Some(dup_of),
        };
    }

    ShareVerdict::Sent
}

/// 有温度的分享口吻改写（纯函数，零模型成本）：
/// 把后台探索产出的生硬摘要/新闻腔改写成熟人自然随口分享的口吻，
/// 如果与用户近期关注项目或偏好有词面重合，顺势关联起来。
pub fn rewrite_warm_share(
    raw_draft: &str,
    recent_interests: &[String],
    user_address: &str,
) -> String {
    let mut cleaned = raw_draft.trim().to_string();
    if cleaned.is_empty() {
        return cleaned;
    }

    // 剥离生硬的播报/摘要/新闻头与 Markdown 列表符号
    const STIFF_PREFIXES: &[&str] = &[
        "【摘要】",
        "【资讯】",
        "【新闻】",
        "【探索发现】",
        "【分享】",
        "[摘要]",
        "[资讯]",
        "新闻速报：",
        "资讯速递：",
        "本次探索发现：",
        "探索摘要：",
        "摘要：",
        "### ",
        "## ",
        "# ",
        "- ",
    ];
    loop {
        let next = STIFF_PREFIXES
            .iter()
            .find_map(|p| cleaned.trim_start().strip_prefix(p))
            .map(|rest| rest.trim_start().to_string());
        if let Some(updated) = next {
            cleaned = updated;
        } else {
            cleaned = cleaned.trim_start().to_string();
            break;
        }
    }
    cleaned = cleaned.replace("**", "").replace("__", "");

    // 如果本来就已经是自然熟人口吻，不再重复加前缀
    const NATURAL_OPENERS: &[&str] = &[
        "刚顺手",
        "刚才",
        "对了",
        "话说",
        "突然看到",
        "顺手翻到",
        "想到你",
        "你之前",
    ];
    if NATURAL_OPENERS.iter().any(|op| cleaned.starts_with(op)) {
        return cleaned;
    }

    // 找一条与分享正文最相关的用户近期兴趣/项目，做自然关联
    let draft_grams: BTreeSet<String> = bigrams(&cleaned).into_iter().collect();
    let matched_topic = recent_interests
        .iter()
        .filter_map(|topic| {
            let t_grams: BTreeSet<String> = bigrams(topic).into_iter().collect();
            if t_grams.is_empty() {
                return None;
            }
            let hits = draft_grams.intersection(&t_grams).count();
            if hits >= 2 {
                Some((hits, topic.trim()))
            } else {
                None
            }
        })
        .max_by_key(|(hits, _)| *hits)
        .map(|(_, topic)| topic);

    let addr = user_address.trim();
    let callout = if addr.is_empty() || addr == "用户" || addr == "你" {
        String::new()
    } else {
        format!("{addr}，")
    };

    if let Some(topic) = matched_topic {
        let short_topic: String = topic.chars().take(24).collect();
        format!("{callout}刚顺手翻到个和你最近关注的「{short_topic}」挺沾边的：{cleaned}")
    } else {
        format!("{callout}刚顺手看到个挺有意思的，随手发你瞄一眼：{cleaned}")
    }
}

// ───────────────────────────── bigram（复制自 yq-memory/src/search.rs） ─────────────────────────────

/// 判断是否 CJK（含扩展 A/B、兼容表意文字、日文假名）。
/// 【来源】yq-memory `src/search.rs::is_cjk`（复制注明，不依赖该 crate）。
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // 平假名 / 片假名
        | 0x3400..=0x4DBF // CJK 扩展 A
        | 0x4E00..=0x9FFF // CJK 基本区
        | 0xF900..=0xFAFF // CJK 兼容表意文字
        | 0x20000..=0x2A6DF // CJK 扩展 B
    )
}

/// 把文本切成词元（CJK 相邻双字 + ASCII 小写单词）。
/// 【来源】yq-memory `src/search.rs::bigrams`——逐行复制，改动仅去掉 Candidate
/// 依赖；语义变化需两边同步（去重阈值 0.85 依赖此切分）。
pub fn bigrams(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut ascii_word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for w in run.windows(2) {
                out.push(w.iter().collect());
            }
        }
        run.clear();
    }

    fn flush_ascii(word: &mut String, out: &mut Vec<String>) {
        if !word.is_empty() {
            out.push(word.clone());
            word.clear();
        }
    }

    for ch in s.chars() {
        if is_cjk(ch) {
            flush_ascii(&mut ascii_word, &mut out);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut out);
            ascii_word.extend(ch.to_lowercase());
        } else {
            flush_cjk(&mut cjk_run, &mut out);
            flush_ascii(&mut ascii_word, &mut out);
        }
    }
    flush_cjk(&mut cjk_run, &mut out);
    flush_ascii(&mut ascii_word, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn cand(text: &str) -> CandidateFacts {
        CandidateFacts {
            id: 100,
            draft_text: text.into(),
            novelty: Some(0.9),
            created_at: t(2026, 11, 10, 10, 0),
        }
    }

    fn snap() -> GateSnapshot {
        GateSnapshot {
            now: t(2026, 11, 10, 10, 0), // created_at 同刻 → 未过期
            ..GateSnapshot::permissive()
        }
    }

    // ── mode 分级 ──

    #[test]
    fn mode_paused_and_explore_only_block_all() {
        for m in [LifeMode::Paused, LifeMode::ExploreOnly] {
            let mut s = snap();
            s.mode = m;
            assert_eq!(
                gate(&cand("新发现！"), &s),
                ShareVerdict::Discard {
                    reason: DiscardReason::ModeBlocked,
                    dup_of: None
                },
                "mode={m:?}"
            );
        }
    }

    #[test]
    fn mode_alerts_only_filters_low_novelty() {
        let mut s = snap();
        s.mode = LifeMode::AlertsOnly;
        // 高 novelty 放行
        assert_eq!(gate(&cand("重大进展"), &s), ShareVerdict::Sent);
        // 低 novelty 丢弃
        let mut c = cand("琐碎日常");
        c.novelty = Some(0.3);
        assert_eq!(
            gate(&c, &s),
            ShareVerdict::Discard {
                reason: DiscardReason::LowValue,
                dup_of: None
            }
        );
        // novelty 缺失（模型没给分）→ 保守丢弃
        let mut c2 = cand("未知价值");
        c2.novelty = None;
        assert_eq!(
            gate(&c2, &s),
            ShareVerdict::Discard {
                reason: DiscardReason::LowValue,
                dup_of: None
            }
        );
    }

    // ── 过期 ──

    #[test]
    fn expired_discards() {
        let mut s = snap();
        s.ttl = ChronoDuration::hours(2);
        // created 10:00 + 2h <= now(10:00)? 否。把 now 推到 12:00 → 过期
        s.now = t(2026, 11, 10, 12, 0);
        assert_eq!(
            gate(&cand("陈旧发现"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                dup_of: None
            }
        );
        // 恰好 ttl 边界（<= 判过期）
        s.now = t(2026, 11, 10, 12, 0) + ChronoDuration::seconds(1);
        assert!(matches!(
            gate(&cand("更陈旧"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                ..
            }
        ));
    }

    // ── 勿扰 ──

    #[test]
    fn dnd_defers_to_window_end() {
        let mut s = snap();
        s.quiet = Some(QuietHours {
            start_min: 540,
            end_min: 660,
        }); // 09:00–11:00
        s.minute_of_day = 600; // 10:00 窗内
        let v = gate(&cand("窗内想说话"), &s);
        match v {
            ShareVerdict::Defer { until } => assert_eq!(until, t(2026, 11, 10, 11, 0)),
            other => panic!("应 defer，得到 {other:?}"),
        }
    }

    #[test]
    fn dnd_outside_window_proceeds() {
        let mut s = snap();
        s.quiet = Some(QuietHours {
            start_min: 1320,
            end_min: 420,
        }); // 22:00–07:00
        s.minute_of_day = 600; // 10:00 窗外
        assert_eq!(gate(&cand("出窗了"), &s), ShareVerdict::Sent);
    }

    #[test]
    fn dnd_defer_past_ttl_discards_expired() {
        let mut s = snap();
        s.ttl = ChronoDuration::hours(2); // 12:00 过期
        s.quiet = Some(QuietHours {
            start_min: 600,
            end_min: 840,
        }); // 窗到 14:00
        s.minute_of_day = 600; // defer 会拖到 14:00 > 过期线
        assert_eq!(
            gate(&cand("来不及了"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                dup_of: None
            }
        );
    }

    // ── 日配额 ──

    #[test]
    fn quota_default_one_defers_second_same_day() {
        let mut s = snap();
        s.shares_sent = 1; // cap=1 已满
        let v = gate(&cand("今天的第二条"), &s);
        match v {
            ShareVerdict::Defer { until } => {
                // 次日 00:00（当前分钟 720 → +720min）
                assert_eq!(until, t(2026, 11, 10, 10, 0) + ChronoDuration::minutes(720));
            }
            other => panic!("应 defer 到次日: {other:?}"),
        }
    }

    #[test]
    fn quota_zero_cap_defers_too() {
        let mut s = snap();
        s.daily_share_cap = 0;
        // ttl=36h，defer 到次日 00:00（14h）仍在期内 → Defer
        assert!(matches!(
            gate(&cand("配额关了"), &s),
            ShareVerdict::Defer { .. }
        ));
        // 但若 defer 会把候选拖过期 → discard expired（ttl 3h < 14h）
        s.ttl = ChronoDuration::hours(3);
        assert_eq!(
            gate(&cand("配额关了且快过期"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                dup_of: None
            }
        );
    }

    // ── 去重 ──

    #[test]
    fn duplicate_detected_points_dup_of() {
        let mut s = snap();
        s.recent_sent = vec![RecentShare {
            id: 7,
            text: "今天看到 pgvector 0.8 发布了新向量索引".into(),
            sent_at: t(2026, 11, 9, 10, 0),
        }];
        let v = gate(&cand("今天看到 pgvector 0.8 发布了新向量索引"), &s);
        assert_eq!(
            v,
            ShareVerdict::Discard {
                reason: DiscardReason::Duplicate,
                dup_of: Some(7)
            }
        );
    }

    #[test]
    fn near_duplicate_above_threshold() {
        let mut s = snap();
        s.recent_sent = vec![RecentShare {
            id: 7,
            text: "今天看到 pgvector 0.8 发布了新向量索引".into(),
            sent_at: t(2026, 11, 9, 10, 0),
        }];
        // 只改结尾两字：Jaccard 仍 ≥0.85 → dup
        let v = gate(&cand("今天看到 pgvector 0.8 发布了新向量索引啦"), &s);
        assert!(matches!(
            v,
            ShareVerdict::Discard {
                reason: DiscardReason::Duplicate,
                ..
            }
        ));
    }

    #[test]
    fn different_topic_not_duplicate() {
        let mut s = snap();
        s.recent_sent = vec![RecentShare {
            id: 7,
            text: "Rust 官方把 async trait  stabilized 了".into(),
            sent_at: t(2026, 11, 9, 10, 0),
        }];
        assert_eq!(
            gate(&cand("今天 pgvector 发布了 0.8 大版本"), &s),
            ShareVerdict::Sent
        );
    }

    #[test]
    fn empty_candidate_not_duplicate_not_panic() {
        let mut s = snap();
        s.recent_sent = vec![RecentShare {
            id: 1,
            text: "".into(),
            sent_at: t(2026, 1, 1, 0, 0),
        }];
        // 空文本 Jaccard 无法计算（bigram 空集）→ 不判重；正常走完管道。
        // 实际发送前 draft 非空由 planner 校验面兜住，门禁本身保守放行不 panic。
        assert_eq!(gate(&cand(""), &s), ShareVerdict::Sent);
    }

    // ── 规则优先级 ──

    #[test]
    fn precedence_mode_over_expired() {
        let mut s = snap();
        s.mode = LifeMode::ExploreOnly;
        s.now = t(2027, 1, 1, 0, 0); // 也过期
        assert!(matches!(
            gate(&cand("x"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::ModeBlocked,
                ..
            }
        ));
    }

    #[test]
    fn precedence_expired_over_dnd() {
        let mut s = snap();
        s.ttl = ChronoDuration::minutes(1); // 早已过期
        s.quiet = Some(QuietHours {
            start_min: 540,
            end_min: 660,
        });
        s.minute_of_day = 600;
        assert!(matches!(
            gate(&cand("x"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::Expired,
                ..
            }
        ));
    }

    // ── bigram 复制件行为对齐 ──

    #[test]
    fn bigram_cjk_and_ascii_splitting() {
        assert_eq!(bigrams("用户偏好"), ["用户", "户偏", "偏好"]);
        assert_eq!(bigrams("PG 主库"), ["pg", "主库"]);
        assert_eq!(bigrams("好"), ["好"]);
        assert!(bigrams("！！！").is_empty());
    }

    #[test]
    fn dedup_threshold_boundary() {
        // 相似度恰好计算：同文本 Jaccard=1.0 → dup；无交集 → None
        assert_eq!(
            duplicate_check(
                "完全一样",
                &[RecentShare {
                    id: 1,
                    text: "完全一样".into(),
                    sent_at: t(2026, 1, 1, 0, 0)
                }],
                0.85
            ),
            Some(1)
        );
        assert_eq!(
            duplicate_check(
                "甲乙丙",
                &[RecentShare {
                    id: 1,
                    text: "丁戊己".into(),
                    sent_at: t(2026, 1, 1, 0, 0)
                }],
                0.85
            ),
            None
        );
    }

    // ── 人设禁忌词 ──

    #[test]
    fn persona_taboo_discards_the_candidate() {
        let mut s = snap();
        s.forbidden_words = vec!["死".into(), "内卷".into()];
        assert_eq!(
            gate(&cand("今天这条真的累死人了"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::PersonaTaboo,
                dup_of: None
            }
        );
    }

    #[test]
    fn persona_taboo_runs_before_other_rules() {
        // 就算同时命中勿扰窗，禁忌词也先判丢弃（优先级写死在顺序里）
        let mut s = snap();
        s.forbidden_words = vec!["内卷".into()];
        s.quiet = Some(QuietHours {
            start_min: 0,
            end_min: 1439,
        });
        s.minute_of_day = 600;
        assert_eq!(
            gate(&cand("聊聊内卷"), &s),
            ShareVerdict::Discard {
                reason: DiscardReason::PersonaTaboo,
                dup_of: None
            }
        );
    }

    #[test]
    fn empty_forbidden_list_keeps_old_behavior() {
        let s = snap();
        assert_eq!(gate(&cand("随便说点什么"), &s), ShareVerdict::Sent);
        // 空串不该匹配任何文本
        let mut s = snap();
        s.forbidden_words = vec!["".into()];
        assert_eq!(gate(&cand("随便说点什么"), &s), ShareVerdict::Sent);
    }

    #[test]
    fn quiet_and_midnight_helpers() {
        let now = t(2026, 11, 10, 23, 30);
        assert_eq!(
            next_local_midnight(now, 1410),
            now + ChronoDuration::minutes(30)
        );
        let q = QuietHours {
            start_min: 1320,
            end_min: 420,
        };
        // 23:30 在 22:00–07:00 窗内 → 距窗尾 (1440-1410)+420 = 450 分钟
        assert_eq!(
            quiet_end_from(now, q, 1410),
            now + ChronoDuration::minutes(450)
        );
    }

    #[test]
    fn warm_share_rewrites_stiff_news_summary_and_links_user_interest() {
        let rewritten = rewrite_warm_share(
            "【资讯】**PostgreSQL 17 索引优化**发布新基准报告，查询延迟下降 30%。",
            &["最近在重构 PostgreSQL 记忆索引".to_string()],
            "阿云",
        );
        assert!(!rewritten.contains("【资讯】"));
        assert!(!rewritten.contains("**"));
        assert!(rewritten.contains("阿云"));
        assert!(rewritten.contains("PostgreSQL 记忆索引"));

        // 已经是自然口吻的不重复包裹
        let natural = "刚顺手看到一篇讲异步调度的文章，挺合你胃口。";
        assert_eq!(rewrite_warm_share(natural, &[], "阿云"), natural);
    }
}
