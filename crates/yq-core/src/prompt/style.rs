// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 语气自适应 —— 「读空气」里可以确定的那一半
//!
//! ## 它补的是什么缺口
//!
//! 清单里「语气自适应」那一条写的是：「用户连续几句很短，助手仍然长篇；
//! 没有『读空气』的实现」。让模型自己判断「该不该短」并不可靠——它每轮都
//! 只看得到当前这一句；但**用户最近几条有多短**是确定的事实，可以在这里
//! 算出来，再作为一行提示放进动态区。
//!
//! ## 边界
//!
//! · 只做提示，不改模型输出，也不调用任何额外模型。
//! · 只进**动态区**（与「现在」同一类），固定区字节不变，前缀缓存照旧命中。
//! · 判据写死在代码里，宁可少提示也不误判：少于两条、或短句不足两条、
//!   或短句不到一半，都不提示。
//! · 调用方负责剔除工具结果（文本协议里工具结果也用 user 角色承载）。

/// 「短句」的字符上限。中文里十来个字大概就是一句短话。
pub const SHORT_MESSAGE_CHARS: usize = 12;

/// 连续短句时注入的一行提示。
pub const BREVITY_HINT: &str = "【回复风格】用户最近几轮说话很短，回复也压短：先给结论，1~3 句就够；需要展开时先问一句再展开。";

/// 根据最近几条用户发言判断要不要压短回复。
///
/// `recent_user_texts` 按时间正序或倒序均可（只看长度分布，不看顺序），
/// 但调用方只应传**用户自己说的话**，不要把工具结果、系统提示混进来。
pub fn brevity_hint(recent_user_texts: &[&str]) -> Option<&'static str> {
    let texts: Vec<&str> = recent_user_texts
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if texts.len() < 2 {
        return None;
    }
    let short = texts
        .iter()
        .filter(|t| t.chars().count() <= SHORT_MESSAGE_CHARS)
        .count();
    // 至少要两条短句，且短句不少于一半
    if short < 2 || short * 2 < texts.len() {
        return None;
    }
    Some(BREVITY_HINT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_short_messages_get_a_hint() {
        let hint = brevity_hint(&["在吗", "看下这个", "快点"]);
        assert_eq!(hint, Some(BREVITY_HINT));
    }

    #[test]
    fn one_short_message_is_not_enough() {
        assert_eq!(brevity_hint(&["在吗"]), None);
    }

    #[test]
    fn long_messages_do_not_trigger() {
        let long = "帮我把这个仓库的发布流程从头到尾梳理一遍，包括打包矩阵、签名、升级台账和回滚步骤，越细越好";
        assert_eq!(brevity_hint(&[long, long, long]), None);
    }

    #[test]
    fn minority_of_short_messages_does_not_trigger() {
        let long =
            "这次改动我想先确认一下边界：只动 CLI 入口，不碰核心工具注册表，也不改数据库迁移";
        assert_eq!(brevity_hint(&[long, "嗯", long]), None);
    }

    #[test]
    fn half_short_is_enough_when_at_least_two() {
        let long = "把这次巡检的结论写成一份可以贴给朋友看的说明，附上每一项的验证方式";
        assert_eq!(brevity_hint(&[long, "行", "好的"]), Some(BREVITY_HINT));
    }

    #[test]
    fn blank_entries_are_ignored() {
        assert_eq!(brevity_hint(&["  ", "", "嗯"]), None);
    }

    #[test]
    fn hint_wording_is_stable() {
        assert!(BREVITY_HINT.starts_with("【回复风格】"));
        assert!(BREVITY_HINT.contains("1~3 句"));
    }
}
