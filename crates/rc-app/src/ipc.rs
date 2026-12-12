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
    AllowSetForegroundWindow, FindWindowExW, FindWindowW, GetWindowThreadProcessId, IsIconic,
    PostMessageW, RegisterWindowMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Window class of the background process's hidden top-level window.
pub const BACKGROUND_CLASS: PCWSTR = w!("RecordAndClip.Background");
/// Title of the settings window (used to find and focus an open one).
pub const SETTINGS_TITLE: &str = "Record and Clip — Settings";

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

/// The settings window of process `pid`, found by its title and checked against the process.
/// (The process's first visible top-level window is not necessarily it: the toolkit keeps a
/// visible 16x16 helper window, which can come first in the z-order.)
pub fn settings_window_of(pid: u32) -> Option<HWND> {
    let title = HSTRING::from(SETTINGS_TITLE);
    let mut after = None;
    // Bounded: only windows with exactly this title are visited.
    for _ in 0..16 {
        // SAFETY: `after` is None or a window handle FindWindowExW returned; the title is a
        // NUL-terminated HSTRING that outlives the call and a null class matches any class.
        let hwnd = unsafe { FindWindowExW(None, after, PCWSTR::null(), &title) }.ok()?;
        let mut owner = 0u32;
        // SAFETY: `hwnd` was just returned by FindWindowExW and `owner` is a live local the
        // call writes to; a window that vanished meanwhile leaves it at 0.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut owner)) };
        if owner == pid {
            return Some(hwnd);
        }
        after = Some(hwnd);
    }
    None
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

/// Focuses the settings window of process `pid`. Returns whether it was found.
pub fn focus_settings_window_of(pid: u32) -> bool {
    settings_window_of(pid)
        .inspect(|&h| focus_window(h))
        .is_some()
}

/// Asks the settings window of process `pid` to close, as its close button does (unsaved
/// changes still bring up its question). Does not wait. Returns whether it was found.
pub fn close_settings_window_of(pid: u32) -> bool {
    let Some(hwnd) = settings_window_of(pid) else {
        return false;
    };
    // SAFETY: posting a message without pointers to a window of another process is allowed; a
    // window that closed meanwhile only makes the call fail.
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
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
