// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Owns executor descendants for the lifetime of a Worker operation.
use std::io;
use tokio::process::{Child, Command};

#[cfg(unix)]
pub(crate) struct ProcessTree(i32);

#[cfg(unix)]
pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
    use std::os::unix::process::CommandExt;
    command.kill_on_drop(true);
    command.as_std_mut().process_group(0);
    let child = command.spawn()?;
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| io::Error::other("executor has no process group"))?;
    Ok((child, ProcessTree(group)))
}

#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        // SAFETY: the group belongs to the process started by spawn above.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        mem::size_of,
        os::windows::io::{FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
        },
    };

    // OwnedHandle owns the Job handle. Closing it terminates every process in the Job.
    pub(crate) type ProcessTree = OwnedHandle;

    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
        // SAFETY: null parameters request an unnamed, non-inheritable Job.
        let raw_job = unsafe { CreateJobObjectW(null(), null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw_job is a newly opened, uniquely owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits points to an initialized structure of the specified size/class.
        if unsafe {
            SetInformationJobObject(
                raw_job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Start suspended so the executable cannot create descendants before containment.
        let child = command
            .kill_on_drop(true)
            .creation_flags(CREATE_SUSPENDED)
            .spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("suspended executor has no process handle"))?;
        // SAFETY: the Job and child handles remain alive across the call.
        if unsafe { AssignProcessToJobObject(raw_job, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("suspended executor has no PID"))?;
        resume_main_thread(pid)?;
        Ok((child, job))
    }

    fn resume_main_thread(pid: u32) -> io::Result<()> {
        // SAFETY: a system thread snapshot does not modify processes.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: snapshot was created uniquely above.
        let _snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut thread = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: thread points to a writable structure with dwSize initialized.
        let mut found = unsafe { Thread32First(snapshot, &mut thread) };
        while found != 0 {
            if thread.th32OwnerProcessID == pid {
                // SAFETY: use the thread of the child we just started suspended.
                let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread.th32ThreadID) };
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: handle is uniquely owned by this function.
                let _thread = unsafe { OwnedHandle::from_raw_handle(handle) };
                // SAFETY: handle remains valid and permits resume.
                if unsafe { ResumeThread(handle) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            thread.dwSize = size_of::<THREADENTRY32>() as u32;
            // SAFETY: same snapshot and writable structure as Thread32First.
            found = unsafe { Thread32Next(snapshot, &mut thread) };
        }
        Err(io::Error::other("suspended executor thread was not found"))
    }
}

#[cfg(windows)]
pub(crate) use windows::spawn;

#[cfg(not(any(windows, unix)))]
pub(crate) fn spawn(_: &mut Command) -> io::Result<(Child, ())> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "executor process containment is unavailable",
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    #[tokio::test]
    async fn windows_job_terminates_an_executor_and_its_descendant() {
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$p=Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 45' -WindowStyle Hidden -PassThru; [Console]::WriteLine($p.Id); Start-Sleep -Seconds 45"])
            .stdout(std::process::Stdio::piped());
        let (mut root, tree) = spawn(&mut command).expect("contained process should start");
        let mut output = BufReader::new(root.stdout.take().unwrap()).lines();
        let descendant =
            tokio::time::timeout(std::time::Duration::from_secs(8), output.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap();
        // SAFETY: PROCESS_SYNCHRONIZE permits waiting on the freshly launched test descendant.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, descendant) };
        assert!(!handle.is_null());
        // SAFETY: ownership of the handle returned by OpenProcess is unique.
        let _handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        assert!(
            root.try_wait().unwrap().is_none(),
            "root must still be running before closing the job"
        );
        drop(tree);
        // SAFETY: the owned handle remains valid during the bounded wait.
        assert_eq!(unsafe { WaitForSingleObject(handle, 5_000) }, WAIT_OBJECT_0);
        tokio::time::timeout(std::time::Duration::from_secs(5), root.wait())
            .await
            .expect("root must terminate with its job")
            .unwrap();
    }
}
