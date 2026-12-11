//! Elevation checks. A non-elevated process receives no hotkeys and no raw input while a window
//! of an elevated process has focus (User Interface Privilege Isolation). We cannot fix that
//! without running elevated, so we detect it and tell the user, and offer an opt-in elevated
//! log-on task (see `autostart.rs`).
//!
//! Detection follows foreground changes with an out-of-context WinEvent hook
//! (`EVENT_SYSTEM_FOREGROUND`, `WINEVENT_OUTOFCONTEXT`): the system calls us back on our own
//! message loop; nothing is loaded into other processes.
#![expect(unsafe_code, reason = "token and WinEvent FFI")]

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetWindowThreadProcessId, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};
use windows::core::PWSTR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elevation {
    Elevated,
    NotElevated,
    /// The token could not be opened; from a non-elevated caller this means the process runs at a
    /// higher integrity level (or is protected), which blocks hotkeys the same way.
    Inaccessible,
}

fn token_elevation(process: HANDLE) -> Elevation {
    let mut token = HANDLE::default();
    // SAFETY: `process` is a valid process handle with query rights; `token` receives a handle
    // that we close below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.is_err() {
        return Elevation::Inaccessible;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    let size = u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(0);
    // SAFETY: `elevation` is writable for `size` bytes, the documented size for TokenElevation.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size,
            &raw mut len,
        )
    };
    // SAFETY: closing the token handle we opened above, once.
    let _ = unsafe { CloseHandle(token) };
    match ok {
        Ok(()) if elevation.TokenIsElevated != 0 => Elevation::Elevated,
        Ok(()) => Elevation::NotElevated,
        Err(_) => Elevation::Inaccessible,
    }
}

pub fn current_process() -> Elevation {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    token_elevation(unsafe { GetCurrentProcess() })
}

/// If the foreground window belongs to a process more privileged than us, returns its executable
/// file name. Call only when this process is not elevated.
pub fn privileged_foreground() -> Option<String> {
    // SAFETY: plain calls; a null or stale window handle just yields pid 0.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: as above.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 || pid == crate::ipc::current_pid() {
        return None;
    }
    // SAFETY: plain call; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let elevation = token_elevation(process);
    let name = image_name(process);
    // SAFETY: closing the handle opened above, once.
    let _ = unsafe { CloseHandle(process) };
    match elevation {
        Elevation::NotElevated => None,
        Elevation::Elevated | Elevation::Inaccessible => {
            Some(name.unwrap_or_else(|| format!("PID {pid}")))
        }
    }
}

fn image_name(process: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is writable for `len` characters; on success `len` is the number written.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    let full = String::from_utf16_lossy(buf.get(..usize::try_from(len).ok()?)?);
    full.rsplit('\\').next().map(str::to_owned)
}

/// Out-of-context foreground-change hook; unhooked on drop.
#[derive(Debug)]
pub struct ForegroundHook(HWINEVENTHOOK);

impl ForegroundHook {
    /// `callback` runs on this thread from the message loop for every foreground change.
    pub fn install(
        callback: unsafe extern "system" fn(HWINEVENTHOOK, u32, HWND, i32, i32, u32, u32),
    ) -> Option<Self> {
        // SAFETY: out-of-context hook (no module, no injection); `callback` is a valid
        // `extern "system"` function for the program's lifetime.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(callback),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        (!hook.is_invalid()).then_some(Self(hook))
    }
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        // SAFETY: unhooking the hook we installed, once.
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}
