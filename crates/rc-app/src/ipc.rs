//! Cross-process plumbing between the background process, the settings process and a second
//! launch: single-instance mutexes, the background window's class name and one registered window
//! message that carries a [`Command`].
#![expect(unsafe_code, reason = "Win32 mutex and window message FFI")]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM,
    WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowExW, FindWindowW, GetPropW, GetWindowThreadProcessId,
    IsIconic, PostMessageW, RegisterWindowMessageW, RemovePropW, SW_RESTORE, SetForegroundWindow,
    SetPropW, ShowWindow, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::engine::RecordingState;

/// Window class of the background process's hidden top-level window.
pub const BACKGROUND_CLASS: PCWSTR = w!("RadREC.Background");
/// Title of the settings window (used to find and focus an open one).
pub const SETTINGS_TITLE: &str = "RadREC — Settings";
/// The first-start window, shown by the settings process instead of the settings.
pub const WELCOME_TITLE: &str = "Welcome to RadREC";
/// The titles the settings process's window may have.
const SETTINGS_PROCESS_TITLES: [&str; 2] = [SETTINGS_TITLE, WELCOME_TITLE];

/// How long one [`Command::SuspendHotkeys`] keeps the hotkeys off. The settings process repeats
/// the command every [`SUSPEND_RENEW`] while it captures, so the hotkeys come back by themselves
/// if it exits, dies or hangs without sending [`Command::ResumeHotkeys`].
pub const SUSPEND_LEASE: Duration = Duration::from_secs(3);
pub const SUSPEND_RENEW: Duration = Duration::from_secs(1);

const BACKGROUND_MUTEX: &str = "Local\\RadREC.Background";
const SETTINGS_MUTEX: &str = "Local\\RadREC.Settings";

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
    /// The settings window's record button. Each does nothing if that is the state already.
    StartRecording,
    StopRecording,
}

impl Command {
    const ALL: [Self; 7] = [
        Self::OpenSettings,
        Self::ReloadConfig,
        Self::SuspendHotkeys,
        Self::ResumeHotkeys,
        Self::Quit,
        Self::StartRecording,
        Self::StopRecording,
    ];

    pub fn code(self) -> usize {
        match self {
            Self::OpenSettings => 1,
            Self::ReloadConfig => 2,
            Self::SuspendHotkeys => 3,
            Self::ResumeHotkeys => 4,
            Self::Quit => 5,
            Self::StartRecording => 6,
            Self::StopRecording => 7,
        }
    }

    pub fn from_code(code: usize) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code)
    }
}

/// The registered message id for [`Command`]s (same value in every process of the session).
pub fn command_message() -> u32 {
    // SAFETY: plain call with a static NUL-terminated string.
    unsafe { RegisterWindowMessageW(w!("RadREC.Command.v1")) }
}

/// The background process's window, if one is running in this session.
pub fn find_background() -> Option<HWND> {
    // SAFETY: plain call with a static class name; a null title matches any window of the class.
    unsafe { FindWindowW(BACKGROUND_CLASS, PCWSTR::null()) }.ok()
}

/// Property of the background window: when the running recording started, in Unix
/// milliseconds; absent while nothing is recorded. The settings window reads it.
const RECORDING_SINCE: PCWSTR = w!("RadREC.RecordingSince");

fn unix_millis() -> usize {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| usize::try_from(d.as_millis()).unwrap_or(0))
}

/// What the background process records, as it published it on its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recording {
    NoBackground,
    Idle,
    /// A recording has been running for this long.
    Running(Duration),
}

/// The background process tells the settings window that a recording started now, or ended.
pub fn publish_recording(background: HWND, state: RecordingState) {
    match state {
        RecordingState::Recording => {
            let since = HANDLE(std::ptr::without_provenance_mut(unix_millis()));
            // SAFETY: the caller's own window and a static name; the "handle" is a plain number
            // that is only ever read back as one.
            if let Err(e) = unsafe { SetPropW(background, RECORDING_SINCE, Some(since)) } {
                tracing::warn!(error = %e, "cannot publish the recording state");
            }
        }
        RecordingState::Idle => {
            // SAFETY: as above. An error only means the property was not there.
            let _ = unsafe { RemovePropW(background, RECORDING_SINCE) };
        }
    }
}

pub fn recording() -> Recording {
    let Some(hwnd) = find_background() else {
        return Recording::NoBackground;
    };
    // SAFETY: a window's properties may be read from another process; a stale handle gives null.
    let since = unsafe { GetPropW(hwnd, RECORDING_SINCE) }.0.addr();
    if since == 0 {
        return Recording::Idle;
    }
    let millis = unix_millis().saturating_sub(since);
    Recording::Running(Duration::from_millis(u64::try_from(millis).unwrap_or(0)))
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

/// The window of settings process `pid` (the settings or the first-start window), found by its
/// title and checked against the process. (The process's first visible top-level window is not
/// necessarily it: the toolkit keeps a visible 16x16 helper window, which can come first in the
/// z-order.)
pub fn settings_window_of(pid: u32) -> Option<HWND> {
    SETTINGS_PROCESS_TITLES
        .iter()
        .find_map(|title| window_of(pid, title))
}

fn window_of(pid: u32, title: &str) -> Option<HWND> {
    let title = HSTRING::from(title);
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

/// Focuses the open settings (or first-start) window, if any. Returns whether one was found.
pub fn focus_settings_window() -> bool {
    let found = SETTINGS_PROCESS_TITLES.iter().find_map(|title| {
        // SAFETY: plain call; the title is a valid NUL-terminated string for the call.
        unsafe { FindWindowW(PCWSTR::null(), &HSTRING::from(*title)) }.ok()
    });
    found.inspect(|&hwnd| focus_window(hwnd)).is_some()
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
