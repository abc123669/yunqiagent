// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 「上次聊到哪儿」—— 把上一场会话留下的归档摘要，变成本轮动态区里的一行线索。
//!
//! ## 它补的是什么缺口
//!
//! 能力清单的判断标准第一条是：**用户隔一天回来，它记不记得。**
//! 记忆检索是按这一轮的输入去匹配的，所以「嗨」「在吗」这种开场白什么都检索
//! 不到；会话归档（`session_summary`）写进了库，却要等用户自己提起旧事才被
//! 翻出来。结果就是每次重开终端都像第一次见面。
//!
//! 这里补的是**确定性**的一步：新会话开场时，把最近一份归档摘出来，按「隔了
//! 多久」渲染成一行提示，交给调用方塞进动态区尾部。模型接不接、怎么接由它
//! 自己决定，这里只保证线索到得了眼前。
//!
//! ## 边界
//!
//! · 只做提示，不改模型输出，不调额外模型，不碰固定区（前缀缓存照旧命中）。
//! · **刚关掉又打开不算「好久不见」**：间隔小于 [`MIN_GAP_MINUTES`] 直接不提示，
//!   否则每开一次终端都要被念一句「上次你…」，比不记得更烦人。
//! · 太旧的归档也不提：[`MAX_AGE_DAYS`] 之外的记忆已经不可靠，宁可不提。
//! · 时钟回拨（归档时间在未来）一律当作不可信，不提示 —— 不猜。

use chrono::{DateTime, Duration, Utc};

/// 小于这个间隔不提示：刚关掉终端又打开，不算「隔了一阵子」。
pub const MIN_GAP_MINUTES: i64 = 30;

/// 超过这个天数的归档不再提：太旧的记忆容易张冠李戴。
pub const MAX_AGE_DAYS: i64 = 30;

/// 归档正文进提示时的字符预算（归档本身已按 420 字符写过，这里再兜一次底）。
pub const SUMMARY_CHAR_BUDGET: usize = 400;

/// 把「上一场会话的归档」渲染成一行动态区提示。
///
/// 返回 `None` 的几种情况都是**刻意的**：没有正文、刚聊完、归档太旧、
/// 时钟不一致。调用方拿到 `None` 就什么都不加，prompt 与旧行为逐字相同。
///
/// 输出形如：
/// ```text
/// 【上次会话】昨天留下的归档：会话归档（共 12 条消息） | 起：用户: 帮我看下 wasmtime…
/// （这轮如果自然接得上，可以顺口提一句上次聊到哪儿；接不上就别硬提。）
/// ```
pub fn welcome_back_hint(
    now: DateTime<Utc>,
    archived_at: DateTime<Utc>,
    summary: &str,
) -> Option<String> {
    let body = one_line(summary, SUMMARY_CHAR_BUDGET);
    if body.is_empty() {
        return None;
    }

    let gap = now.signed_duration_since(archived_at);
    if gap < Duration::zero() {
        // 归档时间在未来 —— 时钟回拨或数据异常，不拿它当「上次」。
        return None;
    }
    if gap.num_minutes() < MIN_GAP_MINUTES {
        return None;
    }
    if gap.num_days() > MAX_AGE_DAYS {
        return None;
    }

    Some(format!(
        "【上次会话】{}留下的归档：{}\n\
（这轮如果自然接得上，可以顺口提一句上次聊到哪儿；接不上就别硬提。）",
        when_text(gap),
        body
    ))
}

/// 间隔的人话：半小时前 / N 小时前 / 昨天 / N 天前。
fn when_text(gap: Duration) -> String {
    let minutes = gap.num_minutes();
    if minutes < 60 {
        return "半小时前".to_string();
    }
    let hours = gap.num_hours();
    if hours < 24 {
        return format!("{hours} 小时前");
    }
    let days = gap.num_days();
    if days <= 1 {
        return "昨天".to_string();
    }
    format!("{days} 天前")
}

/// 压成一行并按字符预算裁剪（换行、制表符一律变空格，连续空白收成一个）。
fn one_line(text: &str, budget: usize) -> String {
    let joined: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= budget {
        return collapsed;
    }
    let mut clipped: String = collapsed.chars().take(budget.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    fn utc(text: &str) -> DateTime<Utc> {
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
            .expect("合法时间")
            .and_utc()
    }

    const SUMMARY: &str = "会话归档（共 12 条消息） | 起：用户: 帮我看下 wasmtime 升级";

    #[test]
    fn renders_hours_gap() {
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-13 07:00:00"),
            SUMMARY,
        )
        .expect("三小时前应提示");
        assert!(hint.contains("【上次会话】3 小时前留下的归档："), "{hint}");
        assert!(hint.contains(SUMMARY), "{hint}");
    }

    #[test]
    fn renders_yesterday() {
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-12 09:00:00"),
            SUMMARY,
        )
        .expect("昨天应提示");
        assert!(hint.contains("【上次会话】昨天留下的归档："), "{hint}");
    }

    #[test]
    fn renders_days_gap() {
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-09 10:00:00"),
            SUMMARY,
        )
        .expect("四天前应提示");
        assert!(hint.contains("【上次会话】4 天前留下的归档："), "{hint}");
    }

    #[test]
    fn skips_recent_sessions() {
        // 29 分钟前＝刚关掉又打开，不算「隔了一阵子」。
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:29:00"),
                utc("2026-12-13 10:00:00"),
                SUMMARY
            )
            .is_none()
        );
        // 30 分钟整刚好跨过门槛。
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:30:00"),
                utc("2026-12-13 10:00:00"),
                SUMMARY
            )
            .is_some()
        );
    }

    #[test]
    fn skips_too_old_archives() {
        // 30 天整还在窗口内，31 天就不提了。
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:00:00"),
                utc("2026-11-13 10:00:00"),
                SUMMARY
            )
            .is_some()
        );
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:00:00"),
                utc("2026-11-12 09:00:00"),
                SUMMARY
            )
            .is_none()
        );
    }

    #[test]
    fn skips_clock_skew() {
        // 归档时间在「现在」之后：时钟回拨或数据异常，不当作上次。
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:00:00"),
                utc("2026-12-13 11:00:00"),
                SUMMARY
            )
            .is_none()
        );
    }

    #[test]
    fn skips_empty_summary() {
        assert!(
            welcome_back_hint(
                utc("2026-12-13 10:00:00"),
                utc("2026-12-12 10:00:00"),
                "  \n\t "
            )
            .is_none()
        );
    }

    #[test]
    fn collapses_newlines_into_one_line() {
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-12 10:00:00"),
            "第一段\n第二段\t第三段",
        )
        .expect("非空归档应提示");
        assert!(hint.contains("第一段 第二段 第三段"), "{hint}");
        // 归档正文自身不跨行：提示只有两行（线索 + 分寸）。
        assert_eq!(hint.lines().count(), 2, "{hint}");
    }

    #[test]
    fn clips_long_summary() {
        let long = "记".repeat(SUMMARY_CHAR_BUDGET * 2);
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-12 10:00:00"),
            &long,
        )
        .expect("非空归档应提示");
        let body = hint
            .lines()
            .next()
            .expect("有首行")
            .split("留下的归档：")
            .nth(1)
            .expect("有正文");
        assert_eq!(body.chars().count(), SUMMARY_CHAR_BUDGET);
        assert!(body.ends_with('…'), "{body}");
    }

    #[test]
    fn mentions_permission_to_skip() {
        // 「别硬提」这一句是分寸所在：模型不该为了显得记性好而硬扯旧事。
        let hint = welcome_back_hint(
            utc("2026-12-13 10:00:00"),
            utc("2026-12-12 10:00:00"),
            SUMMARY,
        )
        .expect("应提示");
        assert!(hint.contains("别硬提"), "{hint}");
    }
}
