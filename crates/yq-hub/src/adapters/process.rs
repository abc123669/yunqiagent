// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 外部 agent 的进程归属：取消 / 超时要收掉整棵进程树，而不只是直接子进程。
//!
//! codex 与 dsh 都是「CLI 再派生 shell 命令」的形态：`codex exec` 里跑一次
//! `cargo test`，直接子进程被杀之后那批 shell / 编译 / 测试进程仍在继续，
//! 取消之后还在改工作区——用户看到的是「取消了，但目录仍被写」。
//! 做法对齐 `yq-worker/src/process_tree.rs`：启动时让子进程成为新进程组的
//! 组长，收尾时对整组 `SIGKILL`。

use tokio::process::Command;

/// 让 `command` 的子进程成为新进程组的组长（Unix）。
///
/// 子进程再派生的 shell / 编译器都继承同一个进程组，所以对组发信号能一次收干净。
/// 非 Unix 平台没有进程组语义，保持原样（只杀直接子进程）。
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
/// 非 Unix 平台退化为空操作，由调用方各自的 `child.kill()` 兜底。
pub(crate) fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: 负 pid 表示「该进程组」；进程组由 contain() 在 spawn 前建立，
        // 组长就是这个子进程，因此这个组只包含它和它的后代。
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    fn alive(pid: u32) -> bool {
        // kill(pid, 0) 对僵尸进程也成功。容器里 PID 1 若不回收孤儿，
        // 组杀已经生效但孙进程仍是僵尸，回归测试会误报还在跑。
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

    /// 回归：取消时杀的是整个进程组，agent 派生出来的孙进程不能留下。
    #[tokio::test]
    async fn kill_group_terminates_agent_descendants() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo $!; wait")
            .stdout(std::process::Stdio::piped());
        contain(&mut command);
        let mut child = command.spawn().expect("sh should start");
        let root = child.id().expect("sh has a pid");
        let stdout = child.stdout.take().expect("stdout piped");
        let mut line = String::new();
        let mut lines = BufReader::new(stdout);
        lines
            .read_line(&mut line)
            .await
            .expect("grandchild pid line");
        let grandchild: u32 = line.trim().parse().expect("numeric pid");
        assert!(alive(grandchild), "grandchild should be running first");

        kill_group(root);
        let _ = child.wait().await;
        let mut gone = false;
        for _ in 0..50 {
            if !alive(grandchild) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "grandchild {grandchild} survived the group kill");
    }
}
