// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 子进程归属：让 shell 命令在独立进程组里跑，超时收尾时整组回收。
//!
//! 为什么需要：`bash` 工具执行的命令经常再派生 shell / 编译器 / 测试进程。
//! 只杀直接子进程时，那批后代仍在继续读写工作区——工具已经报了「超时」，
//! 目录却还在变。口径与 `yq-worker/src/process_tree.rs`、
//! `yq-hub/src/adapters/process.rs` 一致：启动时让子进程当新进程组的组长，
//! 收尾时对整组 `SIGKILL`。

use tokio::process::Command;

/// 让 `command` 的子进程成为新进程组的组长（Unix）。
///
/// 子进程再派生的 shell / 编译器都继承同一个进程组，所以对组发一次信号
/// 就能连同后代一起收掉。非 Unix 平台没有进程组语义，保持原样
/// （由调用方的 `kill_on_drop` 只收直接子进程）。
pub(crate) fn contain(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// 杀掉 `pid` 所在的整个进程组。
///
/// `pid` 必须是 [`contain`] 启动的子进程：它同时是进程组 id。
/// 非 Unix 平台退化为空操作。
pub(crate) fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: 负 pid 表示「该进程组」；进程组由 contain() 在 spawn 前建立，
        // 组长就是这个子进程，因此该组只包含它和它的后代。
        if let Ok(pid) = i32::try_from(pid) {
            if pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// 进程是否还活着。
///
/// `kill(pid, 0)` 对僵尸进程也成功。容器里 PID 1 若不回收孤儿，
/// 组杀已经生效但孙进程仍是僵尸，回归测试会误报「还在跑」，
/// 因此 Linux 上把 `Z` / `X` 状态算作已退出。
#[cfg(all(test, unix))]
pub(crate) fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(end) = stat.rfind(')') else {
            return false;
        };
        let state = stat[end + 1..].trim_start().chars().next();
        !matches!(state, Some('Z' | 'X') | None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: 信号 0 只做存在性检查，不投递任何信号。
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}
