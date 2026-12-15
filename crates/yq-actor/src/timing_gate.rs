// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 三、心流系统与时机门控（Timing Gate）及连发聚合缓冲。
//!
//! 打破"一问一答"机械感：
//! - 明确任务或强制唤醒通道必回（`ForceWorker`）；
//! - 终端 REPL / 桌面桥接永不沉默；
//! - 群聊低价值水群或低精力退避期允许静默/潜水；
//! - 支持短时间连发消息聚合（BurstBuffer），避免每收到一条碎消息就抢答。

use std::collections::HashMap;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

use crate::router::RouteDecision;
use crate::state_machine::ActorState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    ImPrivate,
    ImGroup,
    TerminalRepl,
    Desktop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum TimingDecision {
    /// 命中明确任务或强制唤醒通道，绕过沉默策略直接执行
    ForceWorker,
    /// 立即回应
    ReplyNow,
    /// 延迟轻停顿后再回应（制造自然停顿感）
    ReplyDelayed { delay_ms: u64 },
    /// 当前适合潜水/退避，不回复
    StaySilent {
        backoff_secs: u64,
        reason: &'static str,
    },
}

#[derive(Debug, Clone)]
pub struct TimingInput<'a> {
    pub channel: ChannelKind,
    pub route: &'a RouteDecision,
    pub state: &'a ActorState,
    pub text: &'a str,
    pub mentioned_explicitly: bool,
    pub is_question: bool,
    pub now: DateTime<Utc>,
}

/// 确定性时机门控：只在 IM 群聊非任务水群场景下启用潜水/退避，保证可用性与自然度。
pub fn evaluate_timing(input: &TimingInput<'_>) -> TimingDecision {
    if input.route.bypass_timing_gate {
        return TimingDecision::ForceWorker;
    }

    // 终端与桌面用户主动发起对话绝不「已读不回」
    if matches!(
        input.channel,
        ChannelKind::TerminalRepl | ChannelKind::Desktop
    ) {
        return TimingDecision::ReplyNow;
    }

    // 若处于退避期，仅未点名也未提问的群聊消息继续静默
    if let Some(until) = input.state.silence_until
        && until > input.now
        && input.channel == ChannelKind::ImGroup
        && !input.mentioned_explicitly
        && !input.is_question
    {
        let remain = (until - input.now).num_seconds().max(5) as u64;
        return TimingDecision::StaySilent {
            backoff_secs: remain,
            reason: "in_backoff_window",
        };
    }

    let trimmed = input.text.trim();
    if input.channel == ChannelKind::ImGroup && !input.mentioned_explicitly {
        let filler = matches!(
            trimmed,
            "草" | "哈哈" | "哈哈哈" | "6" | "666" | "哦" | "嗯" | "好" | "?" | "？"
        );
        if filler || input.state.energy <= 20 {
            return TimingDecision::StaySilent {
                backoff_secs: 90,
                reason: if filler {
                    "group_filler_stay_quiet"
                } else {
                    "low_energy_lurk"
                },
            };
        }
    }

    if trimmed.chars().count() <= 12 && !input.is_question {
        TimingDecision::ReplyDelayed { delay_ms: 900 }
    } else {
        TimingDecision::ReplyNow
    }
}

/// 单会话连发消息聚合槽（纯内存，确定性）。
#[derive(Debug, Clone)]
pub struct BurstEntry {
    pub messages: Vec<String>,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
}

/// 按会话聚合短时间连续气泡，支持「新消息到来时重置等待并合并语境」。
#[derive(Debug, Default)]
pub struct BurstBuffer {
    window_ms: i64,
    pending: HashMap<String, BurstEntry>,
}

impl BurstBuffer {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms: window_ms.clamp(200, 10_000) as i64,
            pending: HashMap::new(),
        }
    }

    /// 推入一条新到达的消息；返回当前窗口内已累积的条数。
    pub fn push(&mut self, session_key: &str, text: &str, now: DateTime<Utc>) -> usize {
        let entry = self
            .pending
            .entry(session_key.to_string())
            .or_insert_with(|| BurstEntry {
                messages: Vec::new(),
                first_at: now,
                last_at: now,
            });
        entry.messages.push(text.trim().to_string());
        entry.last_at = now;
        entry.messages.len()
    }

    /// 判断距最后一条消息是否已超过静默聚合窗；若就绪则取出并合并为一个语境串。
    pub fn flush_if_ready(&mut self, session_key: &str, now: DateTime<Utc>) -> Option<String> {
        let ready = self
            .pending
            .get(session_key)
            .is_some_and(|e| (now - e.last_at) >= ChronoDuration::milliseconds(self.window_ms));
        if !ready {
            return None;
        }
        self.flush_now(session_key)
    }

    /// 强制立即取出当前会话累积的全部连发消息（用于任务指令强制唤醒时）。
    pub fn flush_now(&mut self, session_key: &str) -> Option<String> {
        let entry = self.pending.remove(session_key)?;
        let merged: Vec<String> = entry
            .messages
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if merged.is_empty() {
            None
        } else {
            Some(merged.join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::route_input;

    #[test]
    fn timing_gate_enforces_worker_and_group_silence() {
        let now = Utc::now();
        let state = ActorState::initial("group:1", now);

        // 明确任务强制唤醒
        let task_route = route_input("帮我查一下磁盘空间", false);
        assert_eq!(
            evaluate_timing(&TimingInput {
                channel: ChannelKind::ImGroup,
                route: &task_route,
                state: &state,
                text: "帮我查一下磁盘空间",
                mentioned_explicitly: false,
                is_question: false,
                now,
            }),
            TimingDecision::ForceWorker
        );

        // 群聊无点名水群允许静默
        let casual_route = route_input("666", false);
        assert!(matches!(
            evaluate_timing(&TimingInput {
                channel: ChannelKind::ImGroup,
                route: &casual_route,
                state: &state,
                text: "666",
                mentioned_explicitly: false,
                is_question: false,
                now,
            }),
            TimingDecision::StaySilent { .. }
        ));

        // 终端永不沉默也无需刻意延迟
        assert_eq!(
            evaluate_timing(&TimingInput {
                channel: ChannelKind::TerminalRepl,
                route: &casual_route,
                state: &state,
                text: "666",
                mentioned_explicitly: false,
                is_question: false,
                now,
            }),
            TimingDecision::ReplyNow
        );

        // 私聊简短非问句允许轻停顿
        assert_eq!(
            evaluate_timing(&TimingInput {
                channel: ChannelKind::ImPrivate,
                route: &casual_route,
                state: &state,
                text: "哈哈",
                mentioned_explicitly: false,
                is_question: false,
                now,
            }),
            TimingDecision::ReplyDelayed { delay_ms: 900 }
        );
    }

    #[test]
    fn burst_buffer_merges_rapid_messages_after_window() {
        let t0 = Utc::now();
        let mut buf = BurstBuffer::new(1500);
        assert_eq!(buf.push("s1", "等下", t0), 1);
        assert_eq!(
            buf.push("s1", "我补充一句", t0 + ChronoDuration::milliseconds(500)),
            2
        );
        assert!(
            buf.flush_if_ready("s1", t0 + ChronoDuration::milliseconds(1000))
                .is_none()
        );
        let merged = buf
            .flush_if_ready("s1", t0 + ChronoDuration::milliseconds(2100))
            .expect("超过静默窗口应合并放出");
        assert_eq!(merged, "等下\n我补充一句");
    }
}
