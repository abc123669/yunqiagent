// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 跨平台子进程树归属：让 shell 命令在独立进程组（Unix）或 Win32 Job Object（Windows）里跑，
//! 超时、显式 kill 或句柄 Drop 时整棵进程树原子回收，不留孤儿后代。
//!
//! 为什么需要：`bash` 工具和备份命令经常再派生 shell / 编译器 / 测试进程。
//! 只杀直接子进程时，那批后代仍在继续读写工作区——工具已经报了「超时」，
//! 目录却还在变。口径与 `yq-worker/src/process_tree.rs` 一致：
//! - Unix：`process_group(0)` 启动，回收时 `libc::kill(-pgid, SIGKILL)`；
//! - Windows：`CREATE_SUSPENDED` 启动后挂进带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的
//!   Win32 Job Object，再恢复主线程；`kill()` / `Drop` 触发 `TerminateJobObject` 与关闭句柄，
//!   由内核原子终止整棵进程树（零额外 crate 依赖，直接走 `kernel32` FFI）。

use std::io;

use tokio::process::{Child, Command};

/// 跨平台进程树句柄：持有子进程及其全部后代的生命周期归属。
///
/// 调用 [`ProcessTree::kill`] 或直接 `Drop` 都会终止整棵进程树（幂等）。
#[derive(Debug)]
pub(crate) struct ProcessTree {
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(not(any(unix, windows)))]
    _unsupported: (),
}

impl ProcessTree {
    /// 立即终止整棵进程树并释放归属句柄（多次调用安全幂等）。
    pub(crate) fn kill(&mut self) {
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid.take() {
                // SAFETY: pgid 由 spawn_contained() 通过 process_group(0) 创建，
                // 仅包含该子进程及其后代。
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                windows::terminate_job(&job);
                drop(job);
            }
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill();
    }
}

/// 在受控进程树里启动 `command`，返回 `(Child, ProcessTree)`。
///
/// - Unix：通过 `process_group(0)` 建立独立进程组；
/// - Windows：以 `CREATE_SUSPENDED` 启动，挂进带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
///   的匿名 Job Object 后再恢复主线程，杜绝启动瞬间逃逸的后代。
pub(crate) fn spawn_contained(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        command.kill_on_drop(true);
        command.as_std_mut().process_group(0);
        let child = command.spawn()?;
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 0)
            .ok_or_else(|| io::Error::other("contained child has no valid process group"))?;
        Ok((child, ProcessTree { pgid: Some(pgid) }))
    }
    #[cfg(windows)]
    {
        let (child, job) = windows::spawn(command)?;
        Ok((child, ProcessTree { job: Some(job) }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = command;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process tree containment is unavailable on this platform",
        ))
    }
}

/// 让 `command` 的子进程成为新进程组的组长（Unix）。
///
/// 保留此向后兼容入口供既有调用方（如 `ops.rs`）使用；需要完整跨平台进程树
/// （含 Windows Job Object）的新调用方应使用 [`spawn_contained`]。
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

/// 杀掉 `pid` 所在的整个进程组（Unix 向后兼容入口）。
///
/// `pid` 必须是 [`contain`] 启动的子进程：它同时是进程组 id。
/// 非 Unix 平台退化为空操作（Windows 整树回收走 [`spawn_contained`] + [`ProcessTree`]）。
pub(crate) fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: 负 pid 表示「该进程组」；进程组由 contain() 在 spawn 前建立，
        // 组长就是这个子进程，因此该组只包含它和它的后代。
        if let Ok(pid) = i32::try_from(pid)
            && pid > 0
        {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// 进程是否还活着（测试用，支持 Unix 与 Windows）。
///
/// Unix：`kill(pid, 0)` 对僵尸进程也成功。容器里 PID 1 若不回收孤儿，
/// 组杀已经生效但孙进程仍是僵尸，回归测试会误报「还在跑」，
/// 因此 Linux 上把 `Z` / `X` 状态算作已退出。
/// Windows：通过 `OpenProcess(PROCESS_SYNCHRONIZE)` + `WaitForSingleObject(0)` 检查是否仍在运行。
#[cfg(all(test, any(unix, windows)))]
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
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: 信号 0 只做存在性检查，不投递任何信号。
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        windows::is_process_alive(pid)
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null;

    use tokio::process::{Child, Command};

    type Handle = *mut c_void;
    type Bool = i32;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    #[cfg(test)]
    const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
    #[cfg(test)]
    const WAIT_TIMEOUT: u32 = 258;

    // Win32 ABI 结构体（与 windows-sys 0.61 字节布局严格一致）；部分保留字段只做零初始化。
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> Bool;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> Bool;
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Thread32First(h_snapshot: Handle, lpte: *mut ThreadEntry32) -> Bool;
        fn Thread32Next(h_snapshot: Handle, lpte: *mut ThreadEntry32) -> Bool;
        fn OpenThread(dw_desired_access: u32, b_inherit_handle: Bool, dw_thread_id: u32) -> Handle;
        fn ResumeThread(h_thread: Handle) -> u32;
        #[cfg(test)]
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: Bool,
            dw_process_id: u32,
        ) -> Handle;
        #[cfg(test)]
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    }

    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, OwnedHandle)> {
        // SAFETY: 空参数请求一个匿名、不可继承的 Job Object。
        let raw_job = unsafe { CreateJobObjectW(null(), null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw_job 是刚创建且唯一归属本函数的内核句柄。
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
        let limits = JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation {
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: limits 是已初始化的 #[repr(C)] 结构体，尺寸与信息类精确匹配。
        if unsafe {
            SetInformationJobObject(
                raw_job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&limits as *const JobObjectExtendedLimitInformation).cast(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        // 先挂起启动，确保目标进程在纳入 Job 之前绝无机会派生逃逸后代。
        let child = command
            .kill_on_drop(true)
            .creation_flags(CREATE_SUSPENDED)
            .spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("suspended child has no process handle"))?;
        // SAFETY: job 与 child 句柄在调用期间均有效。
        if unsafe { AssignProcessToJobObject(raw_job, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("suspended child has no PID"))?;
        resume_main_thread(pid)?;
        Ok((child, job))
    }

    pub(super) fn terminate_job(job: &OwnedHandle) {
        // SAFETY: job 是由 CreateJobObjectW 创建的有效 Job Object 句柄。
        unsafe {
            let _ = TerminateJobObject(job.as_raw_handle(), 1);
        }
    }

    fn resume_main_thread(pid: u32) -> io::Result<()> {
        // SAFETY: 系统线程快照只读枚举线程，不修改任何进程状态。
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: snapshot 唯一归属本函数，离开作用域自动关闭句柄。
        let _snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut thread = ThreadEntry32 {
            dw_size: size_of::<ThreadEntry32>() as u32,
            ..Default::default()
        };
        // SAFETY: thread 为可写结构体且已填好 dw_size。
        let mut found = unsafe { Thread32First(snapshot, &mut thread) };
        while found != 0 {
            if thread.th32_owner_process_id == pid {
                // SAFETY: 仅恢复刚以 CREATE_SUSPENDED 启动的子进程主线程。
                let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread.th32_thread_id) };
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: handle 唯一归属本函数。
                let _thread = unsafe { OwnedHandle::from_raw_handle(handle) };
                // SAFETY: handle 有效且具备 THREAD_SUSPEND_RESUME 权限。
                if unsafe { ResumeThread(handle) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            thread.dw_size = size_of::<ThreadEntry32>() as u32;
            // SAFETY: 与 Thread32First 相同的有效快照和可写结构体。
            found = unsafe { Thread32Next(snapshot, &mut thread) };
        }
        Err(io::Error::other(
            "suspended child main thread was not found",
        ))
    }

    #[cfg(test)]
    pub(super) fn is_process_alive(pid: u32) -> bool {
        // SAFETY: PROCESS_SYNCHRONIZE 仅允许检查退出信号状态，不修改目标进程。
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: handle 唯一归属本函数。
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: owned 句柄有效；0ms 等待返回 WAIT_TIMEOUT 表示进程尚未退出。
        unsafe { WaitForSingleObject(owned.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_spawn_contained_kills_descendant_tree() {
        let mut command = Command::new("bash");
        command
            .args(["-c", "sleep 60 & echo $!; wait"])
            .stdout(Stdio::piped());
        let (mut root, mut tree) =
            spawn_contained(&mut command).expect("contained unix process should start");
        let mut lines = BufReader::new(root.stdout.take().expect("stdout")).lines();
        let descendant: u32 = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("read pid timeout")
            .expect("read pid io")
            .expect("pid line")
            .trim()
            .parse()
            .expect("numeric pid");

        assert!(alive(descendant), "descendant {descendant} should be alive");
        tree.kill();

        let mut gone = false;
        for _ in 0..100 {
            if !alive(descendant) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "descendant {descendant} survived ProcessTree::kill");
        tokio::time::timeout(Duration::from_secs(5), root.wait())
            .await
            .expect("root should exit after kill")
            .expect("wait root");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_spawn_contained_kills_descendant_tree() {
        let mut command = Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$p=Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 45' -WindowStyle Hidden -PassThru; [Console]::WriteLine($p.Id); [Console]::Out.Flush(); Start-Sleep -Seconds 45",
            ])
            .stdout(Stdio::piped());
        let (mut root, mut tree) =
            spawn_contained(&mut command).expect("contained windows process should start");
        let mut lines = BufReader::new(root.stdout.take().expect("stdout")).lines();
        let descendant: u32 = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("read pid timeout")
            .expect("read pid io")
            .expect("pid line")
            .trim()
            .parse()
            .expect("numeric pid");

        assert!(alive(descendant), "descendant {descendant} should be alive");
        assert!(
            root.try_wait().expect("try_wait").is_none(),
            "root must still be running before killing job"
        );

        tree.kill();

        let mut gone = false;
        for _ in 0..150 {
            if !alive(descendant) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "descendant {descendant} survived ProcessTree::kill");
        tokio::time::timeout(Duration::from_secs(5), root.wait())
            .await
            .expect("root should exit after job termination")
            .expect("wait root");
    }
}
