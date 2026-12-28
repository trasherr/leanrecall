//! OS integration: idle time, session lock, AC power, foreground window and
//! low-priority execution. On Windows this uses Win32 / WinRT directly; other
//! platforms get harmless stubs so the workspace still compiles for tests.

/// Information about the foreground window.
#[derive(Debug, Clone, Default)]
pub struct ForegroundInfo {
    /// Executable base name, e.g. `Code.exe`.
    pub app: String,
    /// Window title.
    pub title: String,
    /// Window rectangle in screen pixels: `(left, top, right, bottom)`.
    pub rect: Option<(i32, i32, i32, i32)>,
}

impl ForegroundInfo {
    /// Center point of the window rectangle, used to pick the active monitor.
    pub fn center(&self) -> Option<(i32, i32)> {
        let (l, t, r, b) = self.rect?;
        if r <= l || b <= t {
            return None;
        }
        Some((l + (r - l) / 2, t + (b - t) / 2))
    }
}

#[cfg(windows)]
mod imp {
    use super::ForegroundInfo;
    use std::path::Path;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, RECT};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
        WTSINFOEXW, WTS_SESSIONSTATE_LOCK, WTSSessionInfoEx,
    };
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, QueryFullProcessImageNameW, SetPriorityClass,
        BELOW_NORMAL_PRIORITY_CLASS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId,
    };

    pub fn idle_ms() -> u64 {
        unsafe {
            let mut li = LASTINPUTINFO {
                cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            if GetLastInputInfo(&mut li).as_bool() {
                GetTickCount().wrapping_sub(li.dwTime) as u64
            } else {
                0
            }
        }
    }

    pub fn session_locked() -> bool {
        // WTSINFOEXW.SessionFlags reports WTS_SESSIONSTATE_LOCK (0) or
        // WTS_SESSIONSTATE_UNLOCK (1). Anything unexpected is treated as unlocked
        // so a WTS failure never silently stops capture forever.
        unsafe {
            let mut buf = PWSTR::null();
            let mut bytes = 0u32;
            if WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buf,
                &mut bytes,
            )
            .is_err()
                || buf.0.is_null()
                || (bytes as usize) < std::mem::size_of::<WTSINFOEXW>()
            {
                if !buf.0.is_null() {
                    WTSFreeMemory(buf.0 as *mut core::ffi::c_void);
                }
                return false;
            }
            let info = &*(buf.0 as *const WTSINFOEXW);
            let locked = info.Level == 1
                && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
            WTSFreeMemory(buf.0 as *mut core::ffi::c_void);
            locked
        }
    }

    pub fn on_ac_power() -> bool {
        unsafe {
            let mut status = SYSTEM_POWER_STATUS::default();
            if GetSystemPowerStatus(&mut status).is_ok() {
                // ACLineStatus: 0 = battery, 1 = AC, 255 = unknown (assume AC).
                status.ACLineStatus != 0
            } else {
                true
            }
        }
    }

    pub fn foreground_info() -> ForegroundInfo {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return ForegroundInfo::default();
            }

            let len = GetWindowTextLengthW(hwnd);
            let title = if len > 0 {
                let mut buf = vec![0u16; len as usize + 1];
                let n = GetWindowTextW(hwnd, &mut buf);
                String::from_utf16_lossy(&buf[..n.max(0) as usize])
            } else {
                String::new()
            };

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let app = if pid != 0 {
                match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    Ok(handle) => {
                        let mut buf = [0u16; 1024];
                        let mut size = buf.len() as u32;
                        let ok = QueryFullProcessImageNameW(
                            handle,
                            PROCESS_NAME_WIN32,
                            PWSTR(buf.as_mut_ptr()),
                            &mut size,
                        )
                        .is_ok();
                        let _ = CloseHandle(handle);
                        if ok {
                            let full = String::from_utf16_lossy(&buf[..size as usize]);
                            Path::new(&full)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .map(|s| s.to_string())
                                .unwrap_or(full)
                        } else {
                            String::new()
                        }
                    }
                    Err(_) => String::new(),
                }
            } else {
                String::new()
            };

            let mut rect = RECT::default();
            let rect = if GetWindowRect(hwnd, &mut rect).is_ok()
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                Some((rect.left, rect.top, rect.right, rect.bottom))
            } else {
                None
            };

            ForegroundInfo { app, title, rect }
        }
    }

    /// Lower the current process priority to below-normal (used by workers so
    /// idle-time inference never competes with the user's foreground app).
    pub fn lower_priority() {
        unsafe {
            let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
        }
    }

    /// Put the current process in a job object that kills child processes when
    /// this process exits (even on a crash). Workers use this so the inference
    /// server can never be left orphaned.
    pub fn kill_children_on_exit() {
        unsafe {
            let Ok(job) = CreateJobObjectW(None, PWSTR::null()) else { return };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_ok();
            let assigned = configured && AssignProcessToJobObject(job, GetCurrentProcess()).is_ok();
            if assigned {
                // Keep the job handle open for the lifetime of the process. Win32
                // handles are not RAII in the windows crate, so simply never
                // closing it means the kernel closes it on exit, which terminates
                // any child processes still assigned to the job.
            } else {
                let _ = CloseHandle(job);
            }
        }
    }

    pub fn hide_console_window(command: &mut std::process::Command) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    pub fn exe_suffix() -> &'static str {
        ".exe"
    }
}

#[cfg(not(windows))]
mod imp {
    use super::ForegroundInfo;

    pub fn idle_ms() -> u64 {
        0
    }
    pub fn session_locked() -> bool {
        false
    }
    pub fn on_ac_power() -> bool {
        true
    }
    pub fn foreground_info() -> ForegroundInfo {
        ForegroundInfo::default()
    }
    pub fn lower_priority() {}
    pub fn kill_children_on_exit() {}
    pub fn hide_console_window(_command: &mut std::process::Command) {}
    pub fn exe_suffix() -> &'static str {
        ""
    }
}

pub use imp::{
    foreground_info, hide_console_window, idle_ms, kill_children_on_exit, lower_priority,
    on_ac_power, session_locked,
};

#[cfg(windows)]
pub use imp::exe_suffix;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_center_is_sane() {
        let fg = ForegroundInfo {
            app: "Code.exe".into(),
            title: "main.rs".into(),
            rect: Some((100, 50, 900, 650)),
        };
        assert_eq!(fg.center(), Some((500, 350)));
        let bad = ForegroundInfo { rect: Some((10, 10, 5, 5)), ..Default::default() };
        assert_eq!(bad.center(), None);
    }

    #[test]
    fn platform_calls_do_not_panic() {
        let _ = idle_ms();
        let _ = on_ac_power();
        let _ = session_locked();
        let fg = foreground_info();
        assert!(!fg.title.contains('\0'));
    }
}
