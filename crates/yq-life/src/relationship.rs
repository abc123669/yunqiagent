//! 关系远近 —— 主动分享也要知道「跟谁说话」
//!
//! ## 补的是什么缺口
//!
//! 自主分享已经按人设（称呼 / 语气 / 禁忌词）来写（`crate::persona`），但那只回答
//! 「怎么称呼」，没回答「有多熟」：对一个刚认识两天的人和对一个聊了半年的老朋友，
//! 同样一句「你又熬夜了」的重量完全不同。本模块把**关系远近**做成确定性判据，
//! 交给 planner 的 user 消息，起草 share 时按它调整分寸。
//!
//! ## 判据（写死、可单测、不叫模型自己猜）
//!
//! 两个维度各给一档，**取更不熟的那一档**（保守：宁可客气，不可自来熟）：
//!
//! | 维度 | 陌生 | 认识 | 熟 | 老朋友 |
//! |---|---|---|---|---|
//! | 累计用户发言（句） | < 20 | < 100 | < 400 | ≥ 400 |
//! | 认识天数（天） | < 1 | < 7 | < 30 | ≥ 30 |
//!
//! 为什么取更不熟：熟络是需要时间与互动共同撑起来的。三天聊了五百句，是热络的
//! 一阵子，不是老朋友；认识两个月只说过五句，是「认识」，不是「熟」。
//!
//! ## 边界
//!
//! · 只统计可确认归属于主人的用户发言（不把群友或未知历史算成用户，
//!   助手的回复、工具调用都不算）。
//! · 计数有上限（[`TURN_WINDOW`] 条），到顶就按「400+」渲染，不谎报精确值。
//! · 统计失败只是少一行提示，绝不阻塞唤醒 —— 关系是提示，不是门禁。

use chrono::{DateTime, Utc};

/// 应用侧计数的窗口上限：最多数这么多条用户发言。
///
/// 为什么不在 SQL 里 `COUNT(*)`：本仓库的列选择纪律禁止把聚合表达式作为结果集
/// 返回列（aarch64 pgvector 返回路径的 SIGSEGV 缺陷，见 `crate::store` 模块头），
/// 所以计数由应用侧累加，并用 `LIMIT` 把开销钉死。
pub const TURN_WINDOW: usize = 400;

/// 关系阶段（越靠后越熟）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// 陌生：刚开始用，或者只在试
    Stranger,
    /// 认识：有过稳定的来回，但还谈不上熟
    Acquaintance,
    /// 熟：日常会聊，接得住旧话题
    Familiar,
    /// 老朋友：长期、高频
    Close,
}

impl Stage {
    /// 稳定的英文标识（日志与测试用；进 prompt 的是中文）。
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Stranger => "stranger",
            Stage::Acquaintance => "acquaintance",
            Stage::Familiar => "familiar",
            Stage::Close => "close",
        }
    }

    /// 按累计用户发言数判定。
    pub fn from_turns(turns: i64) -> Self {
        match turns {
            t if t < 20 => Stage::Stranger,
            t if t < 100 => Stage::Acquaintance,
            t if t < 400 => Stage::Familiar,
            _ => Stage::Close,
        }
    }

    /// 按认识天数判定。
    pub fn from_days(days: i64) -> Self {
        match days {
            d if d < 1 => Stage::Stranger,
            d if d < 7 => Stage::Acquaintance,
            d if d < 30 => Stage::Familiar,
            _ => Stage::Close,
        }
    }

    /// 两个维度取**更不熟**的那一档（见模块头的理由）。
    pub fn from_stats(turns: i64, days: i64) -> Self {
        Self::from_turns(turns).min(Self::from_days(days))
    }
}

/// 一次关系测算的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relationship {
    /// 所处阶段
    pub stage: Stage,
    /// 认识天数（首次用户发言至今，向下取整；同一天内为 0）
    pub days_known: i64,
    /// 数到的用户发言条数（最多 [`TURN_WINDOW`] 条）
    pub user_turns: usize,
    /// 是否数到了窗口上限（渲染成「400+」，不谎报精确值）
    pub turns_capped: bool,
}

impl Relationship {
    /// 由「首次用户发言时间 + 窗口内的用户发言条数」组装；从未说过话时返回 `None`。
    ///
    /// `turns` 是应用侧数出来的条数（已按 [`TURN_WINDOW`] 截断），
    /// `capped` 表示是否撞到了这个上限。
    pub fn from_stats(
        first_seen: Option<DateTime<Utc>>,
        turns: usize,
        capped: bool,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        let first_seen = first_seen?;
        // 未来时间（时钟回拨 / 测试构造）按 0 天处理，不出现负数天数
        let days_known = (now - first_seen).num_seconds().max(0) / 86_400;
        let turns = turns.min(TURN_WINDOW);
        Some(Self {
            stage: Stage::from_stats(turns as i64, days_known),
            days_known,
            user_turns: turns,
            turns_capped: capped && turns >= TURN_WINDOW,
        })
    }

    /// 低频往来和单日长聊都不代表长期熟络。按可证实的活跃日数收紧语气，
    /// 久未互动时先克制，不向用户暗示他有维系关系的义务。
    pub fn from_history(
        first_seen: Option<DateTime<Utc>>,
        turns: &[DateTime<Utc>],
        now: DateTime<Utc>,
    ) -> Option<Self> {
        let mut result =
            Self::from_stats(first_seen, turns.len(), turns.len() >= TURN_WINDOW, now)?;
        let last = turns.iter().filter(|at| **at <= now).max()?;
        let days = turns
            .iter()
            .filter(|at| **at <= now)
            .map(|at| crate::scheduler::local_day(*at))
            .collect::<std::collections::BTreeSet<_>>();
        let cap = match days.len() {
            0 | 1 => Stage::Stranger,
            _ if now.signed_duration_since(*last) >= chrono::Duration::days(30) => {
                Stage::Acquaintance
            }
            2..=5 => Stage::Acquaintance,
            6..=13 => Stage::Familiar,
            _ => Stage::Close,
        };
        result.stage = result.stage.min(cap);
        Some(result)
    }

    /// 渲染成 planner user 消息里的一行（单行、确定性、便于逐字比对）。
    ///
    /// 分寸按阶段给：陌生只讲礼貌，老朋友才允许调侃与翻旧话题。
    pub fn prompt_line(&self) -> String {
        let turns = if self.turns_capped {
            format!("{TURN_WINDOW}+ 句")
        } else {
            format!("{} 句", self.user_turns)
        };
        let how = match self.stage {
            Stage::Stranger => "分享说得客气些：不打听私事、不用玩笑和昵称、不替用户做决定",
            Stage::Acquaintance => "语气自然但别装熟：可以提之前聊过的事，不催不逼",
            Stage::Familiar => "可以随口一点、带一点玩笑，旧话题接得上就接",
            Stage::Close => "可以更直接、可以开玩笑，也可以拿过去聊过的事接着聊",
        };
        format!(
            "关系：第 {} 天、聊过 {}（{}）——{}",
            self.days_known,
            turns,
            self.stage.as_str(),
            how
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn rel(turns: usize, capped: bool, days: i64) -> Relationship {
        let now = Utc::now();
        Relationship::from_stats(Some(now - Duration::days(days)), turns, capped, now)
            .expect("给了首次发言时间就必须有结果")
    }

    #[test]
    fn a_burst_or_long_absence_does_not_justify_false_familiarity() {
        let now = Utc::now();
        let start = Some(now - Duration::days(70));
        let burst = vec![now; TURN_WINDOW];
        assert_eq!(
            Relationship::from_history(start, &burst, now)
                .unwrap()
                .stage,
            Stage::Stranger
        );
        let active: Vec<_> = (0..TURN_WINDOW)
            .map(|i| now - Duration::days((i % 20) as i64))
            .collect();
        assert_eq!(
            Relationship::from_history(start, &active, now)
                .unwrap()
                .stage,
            Stage::Close
        );
        assert_eq!(
            Relationship::from_history(start, &active, now + Duration::days(31))
                .unwrap()
                .stage,
            Stage::Acquaintance
        );
    }

    #[test]
    fn no_conversation_means_no_relationship() {
        assert!(Relationship::from_stats(None, 0, false, Utc::now()).is_none());
    }

    #[test]
    fn stage_ladders_match_the_table_in_the_module_doc() {
        assert_eq!(Stage::from_turns(0), Stage::Stranger);
        assert_eq!(Stage::from_turns(19), Stage::Stranger);
        assert_eq!(Stage::from_turns(20), Stage::Acquaintance);
        assert_eq!(Stage::from_turns(99), Stage::Acquaintance);
        assert_eq!(Stage::from_turns(100), Stage::Familiar);
        assert_eq!(Stage::from_turns(399), Stage::Familiar);
        assert_eq!(Stage::from_turns(400), Stage::Close);

        assert_eq!(Stage::from_days(0), Stage::Stranger);
        assert_eq!(Stage::from_days(1), Stage::Acquaintance);
        assert_eq!(Stage::from_days(7), Stage::Familiar);
        assert_eq!(Stage::from_days(30), Stage::Close);
    }

    #[test]
    fn the_less_familiar_axis_wins() {
        // 十天聊了五百句：热络的一阵子，不是老朋友
        assert_eq!(Stage::from_stats(500, 10), Stage::Familiar);
        // 三天聊了五百句：连「熟」都还不到 —— 时间这一维只给到「认识」
        assert_eq!(Stage::from_stats(500, 3), Stage::Acquaintance);
        // 认识两个月只说过五句：是「认识」，不是「熟」
        assert_eq!(Stage::from_stats(5, 60), Stage::Stranger);
        // 两个维度都够：老朋友
        assert_eq!(Stage::from_stats(500, 60), Stage::Close);
    }

    #[test]
    fn days_known_never_goes_negative() {
        // 首次发言在「未来」（时钟回拨）→ 按 0 天算，不出现 -3 天
        let now = Utc::now();
        let r = Relationship::from_stats(Some(now + Duration::days(3)), 5, false, now)
            .expect("给时间就有结果");
        assert_eq!(r.days_known, 0);
        assert!(r.prompt_line().contains("第 0 天"));
    }

    #[test]
    fn capped_counts_are_rendered_as_a_lower_bound() {
        let r = rel(TURN_WINDOW, true, 40);
        assert!(r.turns_capped);
        assert!(
            r.prompt_line().contains("400+ 句"),
            "撞到窗口上限时应渲染成「400+ 句」，而不是谎报精确值：{}",
            r.prompt_line()
        );
        // 没撞上限时不加号
        let r = rel(37, false, 40);
        assert!(r.prompt_line().contains("37 句"), "{}", r.prompt_line());
    }

    #[test]
    fn each_stage_gets_its_own_wording() {
        let stranger = rel(3, false, 0).prompt_line();
        let acquaintance = rel(30, false, 3).prompt_line();
        let familiar = rel(120, false, 10).prompt_line();
        let close = rel(600, false, 90).prompt_line();

        assert!(stranger.contains("客气") && stranger.contains("不打听私事"));
        assert!(acquaintance.contains("别装熟"));
        assert!(familiar.contains("玩笑"));
        assert!(close.contains("更直接"));
        // 四档措辞互不相同（防止复制粘贴时串档）
        let all = [stranger, acquaintance, familiar, close];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "不同阶段的措辞不应相同");
            }
        }
    }

    #[test]
    fn prompt_line_is_single_line() {
        let line = rel(120, false, 10).prompt_line();
        assert!(!line.contains('\n'), "prompt 行必须是单行：{line}");
    }
}
