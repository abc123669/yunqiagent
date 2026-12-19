// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 运行中动态插入收件箱。
//!
//! 会话忙时到达的用户消息不再被「会话正忙」拒绝，而是投递进本会话的
//! 插入收件箱；正在运行的 Agent 回合在下一个决策点（模型调用前 /
//! 工具组执行后）消费它，作为 user 消息进入本轮对话历史。
//!
//! 设计要点：
//!   · **有界**：容量固定，满了丢弃最早的一条并计数告警，绝不无界增长；
//!   · **不排队**：投递即返回，不阻塞消息路径，立刻给用户回执；
//!   · **不中断**：与 `/stop` 无关，插入不触发回滚，也不打断当前步骤。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 默认收件箱容量（条）。
pub const DEFAULT_INSERT_INBOX_CAPACITY: usize = 16;

/// 一次投递的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InsertPush {
    /// 本次是否因队列已满而丢弃了一条更早的消息。
    pub dropped_now: bool,
    /// 累计被丢弃的条数（含本次）。
    pub dropped_total: usize,
}

/// 每会话一份的插入收件箱。
///
/// 消息路径（会话忙时）负责 `push`，运行中的回合循环负责 `drain`。
/// 队列有界：满时丢弃**最早**的一条，让最新的指令优先被模型看到。
#[derive(Debug)]
pub struct InsertInbox {
    queue: Mutex<VecDeque<String>>,
    capacity: usize,
    dropped: AtomicUsize,
}

impl Default for InsertInbox {
    fn default() -> Self {
        Self::new()
    }
}

impl InsertInbox {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity: DEFAULT_INSERT_INBOX_CAPACITY.max(1),
            dropped: AtomicUsize::new(0),
        }
    }

    /// 指定容量（测试用）。
    #[cfg(test)]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            dropped: AtomicUsize::new(0),
        }
    }

    /// 投递一条用户消息。
    ///
    /// 队列满时丢弃最早的一条并累加丢弃计数（调用方据此告警）；
    /// 绝不因为用户连发而无界增长。
    pub fn push(&self, text: impl Into<String>) -> InsertPush {
        let text = text.into();
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut dropped_now = false;
        if queue.len() >= self.capacity {
            if queue.pop_front().is_some() {
                dropped_now = true;
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }
        queue.push_back(text);
        drop(queue);
        InsertPush {
            dropped_now,
            dropped_total: self.dropped.load(Ordering::SeqCst),
        }
    }

    /// 原子取出全部待处理消息（按投递顺序）。
    pub fn drain(&self) -> Vec<String> {
        let mut queue = match self.queue.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        if queue.is_empty() {
            return Vec::new();
        }
        queue.drain(..).collect()
    }

    /// 当前待处理条数（测试与诊断用）。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        match self.queue.lock() {
            Ok(q) => q.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 累计被丢弃的条数（告警口径，测试与诊断用）。
    #[cfg(test)]
    pub fn dropped_total(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_preserves_insertion_order() {
        let inbox = InsertInbox::with_capacity(4);
        inbox.push("第一");
        inbox.push("第二");
        inbox.push("第三");
        assert_eq!(inbox.len(), 3);
        assert_eq!(inbox.drain(), vec!["第一", "第二", "第三"]);
    }

    #[test]
    fn drain_is_empty_after_consumed() {
        let inbox = InsertInbox::with_capacity(4);
        inbox.push("一条");
        assert_eq!(inbox.drain().len(), 1);
        assert!(inbox.is_empty());
        assert!(inbox.drain().is_empty(), "消费后再次取应为空");
    }

    #[test]
    fn inbox_is_bounded_and_drops_oldest_on_overflow() {
        let inbox = InsertInbox::with_capacity(3);
        for i in 0..5 {
            let push = inbox.push(format!("m{i}"));
            if i < 3 {
                assert!(!push.dropped_now, "未超容不应丢弃");
            }
        }
        assert_eq!(inbox.len(), 3, "收件箱必须有界，不能无界增长");
        assert_eq!(inbox.dropped_total(), 2, "超容 2 条必须计数告警");
        // 保留最新的 3 条，最早的两条被丢弃
        assert_eq!(inbox.drain(), vec!["m2", "m3", "m4"]);
        assert_eq!(inbox.dropped_total(), 2, "丢弃计数不因消费而清零");
    }

    #[test]
    fn overflow_reports_dropped_now_only_for_the_offending_push() {
        let inbox = InsertInbox::with_capacity(2);
        assert!(!inbox.push("a").dropped_now);
        assert!(!inbox.push("b").dropped_now);
        let third = inbox.push("c");
        assert!(third.dropped_now, "第三条必须报告丢弃");
        assert_eq!(third.dropped_total, 1);
        let fourth = inbox.push("d");
        assert!(fourth.dropped_now);
        assert_eq!(fourth.dropped_total, 2);
        assert_eq!(inbox.len(), 2);
    }

    #[test]
    fn capacity_is_at_least_one() {
        // 容量传 0 也不允许把收件箱变成「什么都存不下」的死信。
        let inbox = InsertInbox::with_capacity(0);
        inbox.push("唯一一条");
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox.drain(), vec!["唯一一条"]);
    }

    #[test]
    fn default_capacity_is_bounded_and_sane() {
        assert!(DEFAULT_INSERT_INBOX_CAPACITY >= 4, "容量过小会误丢正常插话");
        assert!(DEFAULT_INSERT_INBOX_CAPACITY <= 256, "容量过大失去有界意义");
    }
}
