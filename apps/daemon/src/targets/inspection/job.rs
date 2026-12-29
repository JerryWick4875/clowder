//! A process cannot run until Windows has assigned it to this private job.
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::WAIT_TIMEOUT,
    System::{JobObjects::*, Threading::*},
};

const START: &str = "无法创建受控的 Windows Job，拒绝启动。";
const STOP: &str = "未能确认 OpenCode 进程树已清空。";

pub(super) struct Job {
    handle: OwnedHandle,
    process: OwnedHandle,
    pub pid: u32,
}

impl Job {
    pub fn spawn(exe: &str, args: &str, work: &str, env: &[u16]) -> Result<Self, &'static str> {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
        let mut command = wide(&format!("\"{exe}\" {args}"));
        let binary = wide(exe);
        let directory = wide(work);
        if !env.ends_with(&[0, 0]) {
            return Err(START);
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let mut size = 0;
        // SAFETY: an unnamed job with default security is non-inheritable.
        // The sizing call takes a null attribute list and a writable size.
        let handle = unsafe {
            let raw = CreateJobObjectW(null(), null());
            if raw.is_null() {
                return Err(START);
            }
            let handle = OwnedHandle::from_raw_handle(raw);
            if SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(START);
            }
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            handle
        };
        if size == 0 {
            return Err(START);
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        let raw = handle.as_raw_handle();
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = list;
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: storage is aligned, and the attribute value and startup
        // buffers outlive CreateProcessW. No handles are inherited, including
        // the job and the parent's standard streams. No fallback spawn.
        unsafe {
            if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
                return Err(START);
            }
            let assigned = UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                (&raw const raw).cast(),
                size_of_val(&raw),
                null_mut(),
                null(),
            );
            let created = assigned != 0
                && CreateProcessW(
                    binary.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                    env.as_ptr().cast(),
                    directory.as_ptr(),
                    &startup.StartupInfo,
                    &mut child,
                ) != 0;
            DeleteProcThreadAttributeList(list);
            if assigned == 0 {
                return Err(START);
            }
            if !created {
                return Err("无法在专有 Job 中启动 OpenCode，请核对程序和目录权限。");
            }
            drop(OwnedHandle::from_raw_handle(child.hThread));
            Ok(Self {
                handle,
                process: OwnedHandle::from_raw_handle(child.hProcess),
                pid: child.dwProcessId,
            })
        }
    }
    pub fn running(&self) -> bool {
        // SAFETY: borrowed process handle remains open until the wait returns.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }
    fn active(&self) -> Option<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: writable fixed-size accounting structure and a live job.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        };
        (ok != 0).then_some(info.ActiveProcesses)
    }
    pub fn shutdown(&self) -> Result<(), &'static str> {
        // There is no verified graceful shutdown API for serve. Give an
        // exiting root a bounded grace period, then stop the whole job.
        // SAFETY: both handles are owned by self; close is also the fallback
        // for cancellation, panics and abrupt daemon exit.
        unsafe {
            WaitForSingleObject(self.process.as_raw_handle(), 200);
            if self.active() != Some(0) && TerminateJobObject(self.handle.as_raw_handle(), 1) == 0 {
                return Err(STOP);
            }
        }
        let end = Instant::now() + Duration::from_secs(3);
        while self.active() != Some(0) {
            if Instant::now() >= end {
                return Err(STOP);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn aborting_startup_closes_only_the_owned_tree() {
    const TEST: &str = "targets::inspection::job::aborting_startup_closes_only_the_owned_tree";
    let exe = std::env::current_exe().unwrap();
    if let Ok(level) = std::env::var("TEST_JOB_DEPTH") {
        if level == "1" {
            let mut child = std::process::Command::new(exe)
                .args(["--exact", TEST])
                .env("TEST_JOB_DEPTH", "2")
                .spawn()
                .unwrap();
            child.wait().unwrap();
        } else {
            std::fs::write("ready.tmp", std::process::id().to_string()).unwrap();
            std::fs::rename("ready.tmp", "ready").unwrap();
            std::thread::sleep(Duration::from_secs(15));
        }
        return;
    }
    let env: Vec<_> = "TEST_JOB_DEPTH=1\0\0".encode_utf16().collect();
    let cwd = tempfile::tempdir().unwrap();
    let job = Job::spawn(
        exe.to_str().unwrap(),
        &format!("--exact {TEST}"),
        cwd.path().to_str().unwrap(),
        &env,
    )
    .unwrap();
    // Windows can add a console host to the job. Wait for the actual
    // grandchild and check its membership instead of guessing from a count.
    let deadline = Instant::now() + Duration::from_secs(5);
    let ready = cwd.path().join("ready");
    while !ready.exists() {
        assert!(job.running() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = std::fs::read_to_string(ready).unwrap().parse().unwrap();
    let root = job.process.try_clone().unwrap();
    // SAFETY: query/wait access only. Take ownership once and verify the
    // reported grandchild is a live member of the same private job.
    let descendant = unsafe {
        let raw = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        assert!(!raw.is_null());
        let child = OwnedHandle::from_raw_handle(raw);
        let mut member = 0;
        assert_ne!(
            IsProcessInJob(raw, job.handle.as_raw_handle(), &mut member),
            0
        );
        assert_ne!(member, 0);
        assert_eq!(WaitForSingleObject(raw, 0), WAIT_TIMEOUT);
        child
    };
    assert_ne!(job.pid, pid);
    assert!(job.running());
    drop(job);
    for handle in [root, descendant] {
        // SAFETY: the process handle is still owned by this test.
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 3000) },
            0
        );
    }
}
