// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 情绪与关系远近 —— 「读空气」里剩下的两维
//!
//! ## 它补的是什么缺口
//!
//! 能力清单第 12 条写着「语气自适应（句长 + 场合）」已完成，剩「情绪与关系
//! 远近仍不感知」。句长与场合是确定事实；情绪与关系看起来要「理解」，但要判
//! 断的东西并不玄：**用户这轮用了哪些字**、**是不是连着几轮都在同一个坎上**、
//! **你们是初识还是熟人**，都能用写死的判据算出来，再作为一行提示放进动态区。
//!
//! ## 边界
//!
//! · 只做提示，不改模型输出，不调额外模型，不碰固定区（前缀缓存照旧命中）。
//! · 判据写死且**保守**：把一句普通的「好的」读成不耐烦，比漏判更伤；宁可
//!   少提示，也不误判。
//! · 只看**用户自己说的话**——调用方负责剔除工具结果与系统消息，这里不再猜。
//! · 只认中文口语里比较硬的标记；「麻烦你」这类礼貌用语里的「烦」不算。

/// 「烦躁 / 着急」的强信号词：出现任意一个就提示。
///
/// 刻意避开「烦」「急」这类会出现在礼貌用语里的单字（「麻烦你」「不着急」），
/// 只收不太可能被别的意思借用的组合。
pub const FRUSTRATION_MARKERS: &[&str] = &[
    "很烦",
    "好烦",
    "真烦",
    "烦死",
    "烦躁",
    "气死",
    "恼火",
    "火大",
    "无语",
    "离谱",
    "搞什么",
    "什么鬼",
    "又来了",
    "怎么又",
    "还是不行",
    "又不行",
    "怎么还",
    "说了多少遍",
    "讲过多少遍",
    "崩溃",
    "救命",
    "急死",
    "来不及",
    "赶时间",
    "快点",
    "赶紧",
];

/// 连续几个感叹号才算「语气重」。
pub const EXCLAMATION_THRESHOLD: usize = 2;

/// 检测到烦躁 / 着急时注入的一行提示。
pub const FRUSTRATION_HINT: &str = "【情绪】用户这轮语气偏急或偏烦躁。先承认问题、给出确定的下一步；解释最多一句，不要辩解、不要开玩笑、不要用「别担心」「稍等」这类空话。";

/// 敬语标记：还在客气的阶段。
pub const POLITE_MARKERS: &[&str] = &["您", "请", "麻烦", "谢谢", "感谢", "辛苦"];

/// 口语标记：已经很熟的语气词。
pub const CASUAL_MARKERS: &[&str] = &["哈", "呀", "嘛", "呗", "啊", "emmm", "233", "卧槽", "草"];

/// 关系还在早期：用户用敬语时保持礼貌距离。
pub const FORMAL_DISTANCE_HINT: &str = "【关系】你们还在刚认识的阶段，用户用的是敬语。回复保持礼貌与距离：称「您」，别自来熟、别起昵称、别开过头的玩笑。";

/// 关系已经熟了：用户一直用口语时少一点客套。
pub const FAMILIAR_DISTANCE_HINT: &str = "【关系】你们已经很熟了，用户说话随意。回复可以更放松：少一点客套和「请问」，直接说事，语气词可以自然一点。";

/// 还在「刚认识」的轮次上限（含）。
pub const NEW_RELATION_TURNS: usize = 6;

/// 算「已经熟了」的轮次下限（含）。
pub const FAMILIAR_TURNS: usize = 20;

/// 是不是「烦躁 / 着急」的语气。
///
/// 判据：最新一句里出现任意一个强信号词，**或**至少两个连续感叹号。
/// 空输入一律返回 `false`。
pub fn looks_frustrated(latest: &str) -> bool {
    if latest.trim().is_empty() {
        return false;
    }
    if FRUSTRATION_MARKERS
        .iter()
        .any(|marker| latest.contains(marker))
    {
        return true;
    }
    latest.matches('!').count() >= EXCLAMATION_THRESHOLD
        || latest.matches('！').count() >= EXCLAMATION_THRESHOLD
}

/// 按最近几条用户发言判断要不要提示「用户有点烦」。
///
/// 只看**最新一条**：情绪是当下的事，翻旧账容易误判。`recent_user_texts`
/// 应只包含用户自己的话（调用方负责剔除工具结果）。
pub fn frustration_hint(recent_user_texts: &[&str]) -> Option<&'static str> {
    let latest = recent_user_texts
        .iter()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .next_back()?;
    if looks_frustrated(latest) {
        Some(FRUSTRATION_HINT)
    } else {
        None
    }
}

/// 按关系阶段判断要不要提示「该怎么称呼、该多客气」。
///
/// `session_turns` 是会话里已有的**用户轮次**（含本轮）。两个方向都要求标记
/// 一致（早期只出现敬语、熟了只出现口语），中间地带一律不提示。
pub fn distance_hint(session_turns: usize, recent_user_texts: &[&str]) -> Option<&'static str> {
    let mut polite = 0usize;
    let mut casual = 0usize;
    for text in recent_user_texts {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        polite += POLITE_MARKERS
            .iter()
            .filter(|marker| text.contains(*marker))
            .count();
        casual += CASUAL_MARKERS
            .iter()
            .filter(|marker| text.contains(*marker))
            .count();
    }

    if session_turns <= NEW_RELATION_TURNS && polite > 0 && casual == 0 {
        return Some(FORMAL_DISTANCE_HINT);
    }
    if session_turns >= FAMILIAR_TURNS && casual >= 2 && polite == 0 {
        return Some(FAMILIAR_DISTANCE_HINT);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frustrated_latest_message_gets_the_hint() {
        assert_eq!(
            frustration_hint(&["在吗", "这个又坏了，怎么又是我"]),
            Some(FRUSTRATION_HINT)
        );
        assert_eq!(
            frustration_hint(&["怎么还是不行，说了多少遍"]),
            Some(FRUSTRATION_HINT)
        );
    }

    #[test]
    fn polite_marker_does_not_look_like_frustration() {
        // 「麻烦」「不着急」里都带字，但都不是烦躁。
        assert_eq!(frustration_hint(&["麻烦你帮我看下这个配置"]), None);
        assert_eq!(frustration_hint(&["不着急，明天再看也行"]), None);
    }

    #[test]
    fn exclamation_marks_need_two() {
        assert_eq!(frustration_hint(&["好！"]), None);
        assert_eq!(frustration_hint(&["好！！"]), Some(FRUSTRATION_HINT));
        assert_eq!(frustration_hint(&["stop!!"]), Some(FRUSTRATION_HINT));
    }

    #[test]
    fn only_the_latest_message_decides() {
        // 上一轮很急，这一轮已经平静：不提示。
        assert_eq!(frustration_hint(&["气死了", "好的，我再试试"]), None);
    }

    #[test]
    fn blank_or_empty_input_never_hints() {
        assert_eq!(frustration_hint(&[]), None);
        assert_eq!(frustration_hint(&["   ", ""]), None);
    }

    #[test]
    fn early_polite_conversation_keeps_distance() {
        assert_eq!(
            distance_hint(3, &["请您帮我确认一下默认分支", "谢谢"]),
            Some(FORMAL_DISTANCE_HINT)
        );
    }

    #[test]
    fn early_but_mixed_tone_does_not_hint() {
        // 又用敬语又用口语，说明不是「刚认识的客气」，不提示。
        assert_eq!(distance_hint(2, &["您好呀", "麻烦看看哈"]), None);
    }

    #[test]
    fn familiar_conversation_drops_the_formality() {
        assert_eq!(
            distance_hint(24, &["这个咋样哈", "行呀", "那就这样呗"]),
            Some(FAMILIAR_DISTANCE_HINT)
        );
    }

    #[test]
    fn familiar_but_still_polite_stays_neutral() {
        assert_eq!(distance_hint(30, &["麻烦您看一下", "谢谢哈"]), None);
    }

    #[test]
    fn middle_ground_never_hints() {
        assert_eq!(distance_hint(10, &["您好", "谢谢"]), None);
        assert_eq!(distance_hint(10, &["哈", "呀"]), None);
    }

    #[test]
    fn hints_are_single_line_and_tagged() {
        for hint in [
            FRUSTRATION_HINT,
            FORMAL_DISTANCE_HINT,
            FAMILIAR_DISTANCE_HINT,
        ] {
            assert!(!hint.contains('\n'), "必须是一行，别撑长动态区");
            assert!(
                hint.starts_with("【"),
                "统一用【】标签，和场合/风格提示一致"
            );
        }
    }
}
