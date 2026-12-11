//! Cross-process plumbing between the background process, the settings process and a second
//! launch: single-instance mutexes, the background window's class name and one registered window
//! message that carries a [`Command`].
#![expect(unsafe_code, reason = "Win32 mutex and window message FFI")]

use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM,
    WPARAM,
};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, FindWindowW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PostMessageW, RegisterWindowMessageW, SW_RESTORE, SetForegroundWindow,
    ShowWindow,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

/// Window class of the background process's hidden top-level window.
pub const BACKGROUND_CLASS: PCWSTR = w!("RecordAndClip.Background");
/// Title of the settings window (used to find and focus an open one).
pub const SETTINGS_TITLE: &str = "Record and Clip — Ayarlar";

/// How long one [`Command::SuspendHotkeys`] keeps the hotkeys off. The settings process repeats
/// the command every [`SUSPEND_RENEW`] while it captures, so the hotkeys come back by themselves
/// if it exits, dies or hangs without sending [`Command::ResumeHotkeys`].
pub const SUSPEND_LEASE: Duration = Duration::from_secs(3);
pub const SUSPEND_RENEW: Duration = Duration::from_secs(1);

const BACKGROUND_MUTEX: &str = "Local\\RecordAndClip.Background";
const SETTINGS_MUTEX: &str = "Local\\RecordAndClip.Settings";

/// Commands sent to the background process as `wParam` of the registered command message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Open (or focus) the settings window.
    OpenSettings,
    /// Re-read the config file and apply it.
    ReloadConfig,
    /// Unregister hotkeys for [`SUSPEND_LEASE`] while the settings window captures a new
    /// combination. They come back on `ResumeHotkeys`, or when the lease runs out unrenewed.
    SuspendHotkeys,
    ResumeHotkeys,
    /// Exit cleanly.
    Quit,
}

impl Command {
    const ALL: [Self; 5] = [
        Self::OpenSettings,
        Self::ReloadConfig,
        Self::SuspendHotkeys,
        Self::ResumeHotkeys,
        Self::Quit,
    ];

    pub fn code(self) -> usize {
        match self {
            Self::OpenSettings => 1,
            Self::ReloadConfig => 2,
            Self::SuspendHotkeys => 3,
            Self::ResumeHotkeys => 4,
            Self::Quit => 5,
        }
    }

    pub fn from_code(code: usize) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code)
    }
}

/// The registered message id for [`Command`]s (same value in every process of the session).
pub fn command_message() -> u32 {
    // SAFETY: plain call with a static NUL-terminated string.
    unsafe { RegisterWindowMessageW(w!("RecordAndClip.Command.v1")) }
}

/// The background process's window, if one is running in this session.
pub fn find_background() -> Option<HWND> {
    // SAFETY: plain call with a static class name; a null title matches any window of the class.
    unsafe { FindWindowW(BACKGROUND_CLASS, PCWSTR::null()) }.ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    NoBackground,
}

/// Posts a command to the background process.
pub fn send(command: Command) -> anyhow::Result<Delivery> {
    let Some(hwnd) = find_background() else {
        return Ok(Delivery::NoBackground);
    };
    if command == Command::OpenSettings {
        // Let the background process bring the settings window to the front: we were started by
        // the user, so we hold the foreground right and may pass it on.
        let mut pid = 0u32;
        // SAFETY: `hwnd` came from FindWindowW; GetWindowThreadProcessId tolerates stale handles.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        // SAFETY: plain call; failure only means focus may not move, which is harmless.
        let _ = unsafe { AllowSetForegroundWindow(pid) };
    }
    // SAFETY: posting to a window of another process is allowed; wParam/lParam are plain integers.
    unsafe {
        PostMessageW(
            Some(hwnd),
            command_message(),
            WPARAM(command.code()),
            LPARAM(0),
        )
    }?;
    if command == Command::SuspendHotkeys {
        // Repeated every second while a hotkey is being captured.
        tracing::debug!(?command, "command sent to background process");
    } else {
        tracing::info!(?command, "command sent to background process");
    }
    Ok(Delivery::Sent)
}

struct FindByPid {
    pid: u32,
    found: Option<HWND>,
}

// SAFETY: only passed to EnumWindows by `focus_process_window`, which calls it synchronously with
// a top-level window handle and the `lparam` given there.
unsafe extern "system" fn find_by_pid(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the address of the `FindByPid` owned by `focus_process_window`, which
    // outlives the synchronous EnumWindows call that invokes this callback.
    let search = unsafe { &mut *(lparam.0 as *mut FindByPid) };
    let mut pid = 0u32;
    // SAFETY: `hwnd` is supplied by EnumWindows; `pid` is a live local the call writes to.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    // SAFETY: `hwnd` is supplied by EnumWindows; the call only reads the window's state.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    if pid == search.pid && visible {
        search.found = Some(hwnd);
        return false.into();
    }
    true.into()
}

/// Brings a window to the front, restoring it if minimised.
pub fn focus_window(hwnd: HWND) {
    // SAFETY: plain calls on a window handle; stale handles make them fail harmlessly.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Focuses the first visible top-level window of process `pid`. Returns whether one was found.
pub fn focus_process_window(pid: u32) -> bool {
    let mut search = FindByPid { pid, found: None };
    // SAFETY: the callback only dereferences `search`, which lives until EnumWindows returns.
    let _ = unsafe { EnumWindows(Some(find_by_pid), LPARAM(&raw mut search as isize)) };
    search.found.inspect(|&h| focus_window(h)).is_some()
}

/// Focuses the open settings window, if any. Returns whether one was found.
pub fn focus_settings_window() -> bool {
    // SAFETY: plain call; the title is a valid NUL-terminated string for the call.
    match unsafe { FindWindowW(PCWSTR::null(), &HSTRING::from(SETTINGS_TITLE)) } {
        Ok(hwnd) => {
            focus_window(hwnd);
            true
        }
        Err(_) => false,
    }
}

pub fn current_pid() -> u32 {
    // SAFETY: GetCurrentProcessId takes no arguments and cannot fail.
    unsafe { GetCurrentProcessId() }
}

/// Owns a named mutex for the lifetime of a process mode.
#[derive(Debug)]
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateMutexW and is closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instance {
    Background,
    Settings,
}

/// Takes the single-instance mutex for `which`. `None` means another instance holds it (one
/// started by hand as administrator shows up as access denied).
pub fn acquire(which: Instance) -> anyhow::Result<Option<InstanceGuard>> {
    let name = match which {
        Instance::Background => BACKGROUND_MUTEX,
        Instance::Settings => SETTINGS_MUTEX,
    };
    // SAFETY: plain call; the name is a valid NUL-terminated string for the duration of the call.
    match unsafe { CreateMutexW(None, false, &HSTRING::from(name)) } {
        Ok(handle) => {
            // SAFETY: reads the calling thread's last-error value set by CreateMutexW.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                // SAFETY: we own this handle and do not use it again.
                let _ = unsafe { CloseHandle(handle) };
                Ok(None)
            } else {
                Ok(Some(InstanceGuard(handle)))
            }
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_codes_round_trip() {
        for c in Command::ALL {
            assert_eq!(Command::from_code(c.code()), Some(c));
        }
        assert_eq!(Command::from_code(0), None);
        assert_eq!(Command::from_code(99), None);
    }
}
