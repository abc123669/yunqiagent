//! 子进程归属：让工具启动的外部进程跑在自己的进程组里，收尾时整组结束。
//!
//! # 为什么（SEC-05 第二片）
//!
//! `bash` 工具改造前只 `kill_on_drop` 直接子进程。模型跑
//! `pytest -q &`、`npm run dev &` 或者一条自己 `&` 出去的编译器时，超时之后
//! 死掉的只有 `bash`，真正干活的那批进程继续写工作区、继续占端口，下一次
//! 任务进来就撞「地址已占用」或者读到半截文件。
//!
//! 做法：启动时让 `bash` 成为新进程组的组长（`process_group(0)`），超时时
//! 对整组 `SIGKILL`（`kill(-pgid)`）。子进程再派生的 shell / 编译器都继承
//! 同一个进程组，一次收干净。
//!
//! # 边界
//!
//! - 只在**超时**这条路径上收组。命令正常结束时不动后台进程：`nohup` 一个
//!   开发服务器是有意的，杀了才是意外行为。
//! - 非 Unix 平台没有进程组语义，退化为只杀直接子进程（原有行为）。
//! - 这不是安全沙箱：可见的仍是同一个 OS 帐号、同一个文件系统视图。

use tokio::process::Command;

/// 让 `command` 的子进程成为新进程组的组长（Unix）。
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

/// 杀掉 `pid` 所在的整个进程组；非 Unix 平台是空操作。
///
/// `pid` 必须是 [`contain`] 启动的子进程：它同时是进程组 id。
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
