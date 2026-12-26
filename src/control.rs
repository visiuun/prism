//! Pause / resume / cancel plumbing shared by FFmpeg children and image workers.
//!
//! Pausing suspends every registered OS process, so even a frame that is
//! mid-encode stops instantly instead of at the next checkpoint.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(handle: *mut core::ffi::c_void) -> i32;
    fn NtResumeProcess(handle: *mut core::ffi::c_void) -> i32;
}

#[cfg(windows)]
pub fn signal_pid(pid: u32, suspend: bool) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SUSPEND_RESUME, false, pid) {
            if suspend {
                NtSuspendProcess(h.0);
            } else {
                NtResumeProcess(h.0);
            }
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
pub fn signal_pid(pid: u32, suspend: bool) {
    let sig = if suspend { "-STOP" } else { "-CONT" };
    let _ = std::process::Command::new("kill").arg(sig).arg(pid.to_string()).status();
}

#[cfg(windows)]
pub fn kill_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
pub fn kill_pid(pid: u32) {
    let _ = std::process::Command::new("kill").arg("-KILL").arg(pid.to_string()).status();
}

/// A Windows job object holding the image workers. Whatever they spawn (cjxl,
/// FFmpeg for HEIC) joins it too, so pause and cancel reach grandchildren, and
/// everything dies with Prism.
#[cfg(windows)]
struct JobObject(windows::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for JobObject {}
#[cfg(windows)]
unsafe impl Sync for JobObject {}

#[cfg(windows)]
impl JobObject {
    fn new() -> Option<Self> {
        use windows::Win32::System::JobObjects::*;
        unsafe {
            let h = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            Some(Self(h))
        }
    }

    fn assign(&self, process: windows::Win32::Foundation::HANDLE) {
        unsafe {
            let _ = windows::Win32::System::JobObjects::AssignProcessToJobObject(self.0, process);
        }
    }

    fn pids(&self) -> Vec<u32> {
        use windows::Win32::System::JobObjects::*;
        const N: usize = 1024;
        #[repr(C)]
        struct List {
            assigned: u32,
            listed: u32,
            ids: [usize; N],
        }
        let mut list = List {
            assigned: 0,
            listed: 0,
            ids: [0; N],
        };
        unsafe {
            if QueryInformationJobObject(
                Some(self.0),
                JobObjectBasicProcessIdList,
                &mut list as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<List>() as u32,
                None,
            )
            .is_ok()
            {
                return list.ids[..(list.listed as usize).min(N)].iter().map(|&p| p as u32).collect();
            }
        }
        Vec::new()
    }
}

#[cfg(windows)]
impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct Inner {
    paused: bool,
    pids: HashSet<u32>,
}

#[derive(Default)]
pub struct Control {
    cancelled: AtomicBool,
    inner: Mutex<Inner>,
    resumed: Condvar,
    #[cfg(windows)]
    job: std::sync::OnceLock<Option<JobObject>>,
}

impl Control {
    pub fn new() -> Self {
        Self::default()
    }

    /// Put a freshly spawned worker into the job object and track it.
    pub fn adopt(&self, child: &std::process::Child) {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if let Some(job) = self.job.get_or_init(JobObject::new) {
                job.assign(windows::Win32::Foundation::HANDLE(child.as_raw_handle()));
            }
        }
        self.register(child.id());
    }

    /// Every process we control: registered children plus everything in the job.
    fn all_pids(&self, g: &Inner) -> HashSet<u32> {
        #[allow(unused_mut)]
        let mut all = g.pids.clone();
        #[cfg(windows)]
        if let Some(Some(job)) = self.job.get() {
            all.extend(job.pids());
        }
        all
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn paused(&self) -> bool {
        self.inner.lock().unwrap().paused
    }

    /// Block while paused; returns early on cancel.
    pub fn wait_running(&self) {
        let mut g = self.inner.lock().unwrap();
        while g.paused && !self.cancelled() {
            g = self.resumed.wait_timeout(g, Duration::from_millis(250)).unwrap().0;
        }
    }

    /// Track a child process; it is suspended straight away if we are paused.
    pub fn register(&self, pid: u32) {
        let mut g = self.inner.lock().unwrap();
        g.pids.insert(pid);
        if g.paused {
            signal_pid(pid, true);
        }
        if self.cancelled() {
            kill_pid(pid);
        }
    }

    pub fn unregister(&self, pid: u32) {
        self.inner.lock().unwrap().pids.remove(&pid);
    }

    pub fn pause(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.paused || self.cancelled() {
            return;
        }
        g.paused = true;
        for pid in self.all_pids(&g) {
            signal_pid(pid, true);
        }
    }

    pub fn resume(&self) {
        let mut g = self.inner.lock().unwrap();
        if !g.paused {
            return;
        }
        g.paused = false;
        for pid in self.all_pids(&g) {
            signal_pid(pid, false);
        }
        self.resumed.notify_all();
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.resume();
        let pids = {
            let g = self.inner.lock().unwrap();
            self.all_pids(&g)
        };
        for pid in pids {
            kill_pid(pid);
        }
        self.resumed.notify_all();
    }
}
