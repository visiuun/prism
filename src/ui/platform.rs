//! Windows integration: taskbar progress, dark caption, keep-awake, flash, shutdown.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskbarState {
    None,
    Indeterminate,
    Normal,
    Error,
    Paused,
}

#[cfg(windows)]
mod imp {
    use super::TaskbarState;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    use windows::Win32::UI::Shell::{
        ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TBPFLAG, TaskbarList,
    };

    pub struct Taskbar {
        list: Option<ITaskbarList3>,
        hwnd: isize,
        last: Option<(TaskbarState, u64)>,
    }

    impl Taskbar {
        pub fn new(hwnd: isize) -> Self {
            let list = unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                    .ok()
                    .filter(|l| l.HrInit().is_ok())
            };
            Self { list, hwnd, last: None }
        }

        pub fn set(&mut self, state: TaskbarState, permille: u64) {
            if self.last == Some((state, permille)) || self.hwnd == 0 {
                return;
            }
            self.last = Some((state, permille));
            let Some(list) = &self.list else { return };
            let flag: TBPFLAG = match state {
                TaskbarState::None => TBPF_NOPROGRESS,
                TaskbarState::Indeterminate => TBPF_INDETERMINATE,
                TaskbarState::Normal => TBPF_NORMAL,
                TaskbarState::Error => TBPF_ERROR,
                TaskbarState::Paused => TBPF_PAUSED,
            };
            let hwnd = HWND(self.hwnd as *mut _);
            unsafe {
                let _ = list.SetProgressState(hwnd, flag);
                if matches!(state, TaskbarState::Normal | TaskbarState::Paused | TaskbarState::Error) {
                    let _ = list.SetProgressValue(hwnd, permille, 1000);
                }
            }
        }
    }

    pub fn style_window(hwnd: isize) {
        use windows::Win32::Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        };
        let h = HWND(hwnd as *mut _);
        unsafe {
            let dark: i32 = 1;
            let black: u32 = 0x0000_0000;
            let border: u32 = 0x0020_1C1C;
            let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            let _ = DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR, &black as *const _ as *const _, 4);
            let _ = DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
        }
    }

    pub fn keep_awake(on: bool) {
        use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
        unsafe {
            SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS });
        }
    }

    pub fn flash(hwnd: isize) {
        use windows::Win32::UI::WindowsAndMessaging::FlashWindow;
        unsafe {
            let _ = FlashWindow(HWND(hwnd as *mut _), true);
        }
    }

    pub fn set_app_id() {
        use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        use windows::core::w;
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(w!("visiuun.prism.4"));
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::TaskbarState;
    pub struct Taskbar;
    impl Taskbar {
        pub fn new(_: isize) -> Self {
            Taskbar
        }
        pub fn set(&mut self, _: TaskbarState, _: u64) {}
    }
    pub fn style_window(_: isize) {}
    pub fn keep_awake(_: bool) {}
    pub fn flash(_: isize) {}
    pub fn set_app_id() {}
}

pub use imp::*;

/// Schedule a shutdown in `seconds`. Returns false if the OS refused.
pub fn schedule_shutdown(seconds: u32) -> bool {
    let mut cmd = if cfg!(windows) {
        let mut c = crate::util::command("shutdown");
        c.args(["/s", "/t", &seconds.to_string()]);
        c
    } else {
        let mut c = crate::util::command("shutdown");
        c.args(["-h", "+1"]);
        c
    };
    crate::util::run_capture(&mut cmd, std::time::Duration::from_secs(10))
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn abort_shutdown() {
    let mut cmd = crate::util::command("shutdown");
    if cfg!(windows) {
        cmd.arg("/a");
    } else {
        cmd.arg("-c");
    }
    let _ = crate::util::run_capture(&mut cmd, std::time::Duration::from_secs(10));
}
