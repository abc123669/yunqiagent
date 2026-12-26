// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 全局消息并发闸门 —— 进程级信号量。
//!
//! ## 为什么需要
//!
//! serve 路径此前对每条消息 `tokio::spawn` 一个任务处理，**没有并发上限**。
//! 洪峰时（例如群机器人被大量触发、或多个群同时发消息）会同时拉起
//! 任意多个 Agent 任务，而每个任务都可能：
//!
//! - 跑一整轮 LLM（单轮重试预算最高 120 次，单次 HTTP 超时按配置）
//! - 调工具、写数据库
//!
//! 于是并发任务数**只受 tokio 线程池与系统资源限制**，既可能把内存打爆，
//! 也会把上游网关打爆。
//!
//! ## 关键取舍：`try_acquire` 而**不是**排队
//!
//! 用 `acquire().await` 排队看似温和，实则把洪峰**转成内存积压**：
//! 任务照样全被 spawn 出来、排在信号量上，每个都占着会话的 Agent 实例、
//! 历史快照和守卫。更糟的是排在后面的 `/stop` 语义会错乱
//! （用户以为停了，其实还在队列里排着）。
//!
//! 所以这里用 `try_acquire` **快速拒绝**：拿不到许可就立刻回一句
//! 「当前任务过多，请稍后再试」，任务根本不会被 spawn。
//! 这与本项目「任何旁路都不许阻塞主流程」的纪律一致。
//!
//! ## 作用域：**进程级共享**，不是每会话一个
//!
//! 闸门的意义在于限制**整个进程**同时在跑多少个重任务。若每会话各有一把
//! 闸门，总并发仍然是「会话数 × 每会话上限」，等于没限。
//! 因此用 `OnceLock<Arc<Semaphore>>` 做进程级单例。

use std::sync::{Arc, OnceLock};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 全局并发默认上限（同时在跑的消息处理任务数）。
///
/// 4 是保守值：单轮 LLM 往返 + 工具执行的时间尺度在秒级，
/// 4 个并发足以让多个群正常对话，同时把内存与上游压力封顶。
/// 可通过 `[runtime].max_concurrent_messages` 或 `YQ_MAX_CONCURRENT_MESSAGES` 覆盖。
pub const DEFAULT_MAX_CONCURRENT_MESSAGES: usize = 4;

struct GateState {
    sem: Arc<Semaphore>,
    capacity: usize,
}

static GATE: OnceLock<GateState> = OnceLock::new();

fn env_or_default_limit() -> usize {
    std::env::var("YQ_MAX_CONCURRENT_MESSAGES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENT_MESSAGES)
}

/// 在服务启动阶段显式初始化进程级并发闸门上限（幂等；若已初始化则保留原值）。
pub fn init_gate(limit: usize) -> usize {
    let cap = limit.max(1);
    let state = GATE.get_or_init(|| GateState {
        sem: Arc::new(Semaphore::new(cap)),
        capacity: cap,
    });
    state.capacity
}

/// 进程级共享的信号量（`OnceLock` 保证全进程只建一次）。
fn gate_state() -> &'static GateState {
    GATE.get_or_init(|| {
        let cap = env_or_default_limit();
        GateState {
            sem: Arc::new(Semaphore::new(cap)),
            capacity: cap,
        }
    })
}

fn gate() -> &'static Arc<Semaphore> {
    &gate_state().sem
}

/// 当前生效的全局消息并发上限。
#[cfg(test)]
pub fn max_concurrent_messages() -> usize {
    gate_state().capacity
}

/// 尝试拿一个全局许可（**不排队**）。
///
/// - `Some(permit)`：拿到了许可。permit 必须随整个处理任务存活
///   （`OwnedSemaphorePermit` move 进 spawn 的闭包），任务结束时自动释放。
/// - `None`：闸门已满，立刻拒绝。
pub fn try_acquire_message_permit() -> Option<OwnedSemaphorePermit> {
    gate().clone().try_acquire_owned().ok()
}

/// 等待一个全局许可（**有界**）。
///
/// 与 [`try_acquire_message_permit`] 的快速拒绝不同，这个是等待。
/// 只用于「绝不能丢消息」的场景：用户（尤其本人）的消息常常是**强制截停**
/// 或**改变项目方向**，被闸门丢掉或长时间延后都可能是事故。
/// 超时返回 `None`，调用方必须照旧放行，不得丢弃消息。
pub async fn acquire_message_permit(timeout: std::time::Duration) -> Option<OwnedSemaphorePermit> {
    match tokio::time::timeout(timeout, gate().clone().acquire_owned()).await {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(_)) => None,
        Err(_) => None,
    }
}

pub fn foreground_busy() -> bool {
    let state = gate_state();
    state.sem.available_permits() < state.capacity
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试串行锁。
    ///
    /// 闸门是**进程级**单例，而 Rust 的测试默认并行跑 —— 多个测试同时
    /// 抢同一把信号量会互相干扰（ flaky）。这里用一把测试专用锁把
    /// 「碰闸门」的测试串起来。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 闸门必须是**进程级**共享的：两次调用拿到的是同一个信号量。
    #[test]
    fn gate_is_process_level_singleton() {
        let _guard = lock();
        let a = gate();
        let b = gate();
        assert!(std::sync::Arc::ptr_eq(a, b), "闸门必须是进程级单例");
    }

    /// `try_acquire` 必须**快速拒绝**而不是排队：
    /// 拿满许可后再取，应当立刻拿到 `None`（而不是挂起等待）。
    #[tokio::test]
    async fn try_acquire_rejects_instead_of_queueing() {
        let _guard = lock();
        // 拿满全部许可
        let mut permits = Vec::new();
        for _ in 0..max_concurrent_messages() {
            let permit = try_acquire_message_permit().expect("前 N 次应拿到许可");
            permits.push(permit);
        }
        // 第 N+1 次必须立刻失败（不排队、不等待）
        let rejected = try_acquire_message_permit();
        assert!(rejected.is_none(), "闸门满时必须快速拒绝");
        // 释放一个后又能拿到
        drop(permits.pop());
        let again = try_acquire_message_permit();
        assert!(again.is_some(), "释放后必须能再拿到许可");
    }

    /// 许可必须随持有者存活 —— 提前 drop 才会释放。
    ///
    /// 闸门容量是 N（>1），所以不能只拿 1 个就期望被拒：必须先拿满，
    /// 确认第 N+1 次拒绝，再 drop 一个验证许可能重新被获取。
    #[tokio::test]
    async fn permit_is_released_only_on_drop() {
        let _guard = lock();
        let mut permits = Vec::new();
        for _ in 0..max_concurrent_messages() {
            permits.push(try_acquire_message_permit().expect("前 N 次应拿到许可"));
        }
        // 拿满后：其它请求拿不到
        assert!(try_acquire_message_permit().is_none(), "闸门满时必须拒绝");
        // drop 掉最后一个许可后必须能再拿到 —— 证明许可是随 drop 释放的
        drop(permits.pop());
        assert!(
            try_acquire_message_permit().is_some(),
            "drop 后许可应被释放"
        );
    }

    /// 闸门满时，等待版必须等到许可释放后拿到——这是「本人消息绝不丢弃」
    /// 的机制保障（快速版才是拿来拒新的轻量任务的）。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn acquire_waits_then_succeeds_when_permit_released() {
        let _guard = lock();
        let cap = max_concurrent_messages();
        let mut permits = Vec::new();
        for _ in 0..cap {
            permits.push(try_acquire_message_permit().expect("拿满全部许可"));
        }
        // 满了：快速版拿不到
        assert!(try_acquire_message_permit().is_none());

        // 等待版在另一个任务里等，期间确实拿不到
        let waiter =
            tokio::spawn(
                async move { acquire_message_permit(std::time::Duration::from_secs(5)).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiter.is_finished(), "许可未释放时等待任务应挂起");

        drop(permits.pop()); // 释放一个
        let got = waiter.await.expect("等待任务不应 panic");
        assert!(got.is_some(), "释放后等待版必须拿到许可");

        // 仍然满（permits 剩 cap-1 + got 1）→ 短超时应返回 None
        assert!(
            acquire_message_permit(std::time::Duration::from_millis(100))
                .await
                .is_none(),
            "没有许可时等待版应超时返回 None（调用方据此放行）"
        );
    }

    /// 闸门容量必须是一个合理的正数（太小会误伤正常运营）。
    #[test]
    fn gate_capacity_is_sane() {
        assert!(DEFAULT_MAX_CONCURRENT_MESSAGES >= 1, "闸门不能为 0");
        assert!(
            DEFAULT_MAX_CONCURRENT_MESSAGES <= 64,
            "闸门过大失去意义：{DEFAULT_MAX_CONCURRENT_MESSAGES}"
        );
    }
}
