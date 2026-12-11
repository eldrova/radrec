//! Win32 sampling: processes, windows, foreground, paths, GPU and audio.
//!
//! Cost per poll: one toolhelp snapshot, one `EnumWindows`, a few cheap
//! per-window queries, and `OpenProcess` only for a process whose path is
//! not cached yet. GPU counters and audio sessions are read only when the
//! decision engine says it needs them.

pub(crate) mod audio;
#[cfg(test)]
mod cost;
pub(crate) mod gpu;
pub(crate) mod registry;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetThreadTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

use crate::Error;
use crate::decide::WindowObs;

/// Smallest window (either side) considered at all.
const MIN_SIDE: i32 = 64;

/// A process from the toolhelp snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawProcess {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: Arc<str>,
}

/// A running program with a visible top-level window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    pub pid: u32,
    pub exe_name: String,
    /// Full path, when Windows lets this process read it.
    pub exe_path: Option<PathBuf>,
    pub title: String,
}

/// Closes a kernel handle on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by the API that created it and
        // is closed exactly once here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Every process: pid, parent pid and executable file name.
pub(crate) fn processes(out: &mut Vec<RawProcess>) -> Result<(), Error> {
    out.clear();
    let snapshot =
        // SAFETY: a process snapshot takes no pointers; the handle is owned below.
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|source| {
            Error::Win32 {
                context: "CreateToolhelp32Snapshot",
                source,
            }
        })?;
    let snapshot = OwnedHandle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `entry` is a valid PROCESSENTRY32W with dwSize set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &raw mut entry) }.is_ok();
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = entry
            .szExeFile
            .get(..len)
            .map(String::from_utf16_lossy)
            .unwrap_or_default();
        out.push(RawProcess {
            pid: entry.th32ProcessID,
            parent_pid: entry.th32ParentProcessID,
            exe_name: name.into(),
        });
        // SAFETY: the snapshot handle is open and `entry` keeps its dwSize.
        more = unsafe { Process32NextW(snapshot.0, &raw mut entry) }.is_ok();
    }
    Ok(())
}

/// Full Win32 path of a process's executable, if it can be read without
/// elevation (`PROCESS_QUERY_LIMITED_INFORMATION`).
pub(crate) fn process_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 || pid == 4 {
        return None;
    }
    // SAFETY: OpenProcess takes no pointers; the handle is owned below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let handle = OwnedHandle(handle);
    let mut buffer = [0u16; 1024];
    let mut len = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `buffer` is writable for `len` UTF-16 units.
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    let len = usize::try_from(len).ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(buffer.get(..len)?)))
}

/// The main window of each process that has one (the one covering the
/// monitor, else the largest), from visible, uncloaked, unowned, non-tool
/// top-level windows.
pub(crate) fn main_windows() -> HashMap<u32, WindowObs> {
    let mut handles: Vec<HWND> = Vec::with_capacity(256);
    // SAFETY: the callback only pushes into the Vec passed through LPARAM,
    // which outlives the synchronous EnumWindows call.
    let _ = unsafe {
        EnumWindows(
            Some(collect_window),
            LPARAM(std::ptr::from_mut(&mut handles) as isize),
        )
    };
    let mut out: HashMap<u32, WindowObs> = HashMap::new();
    for hwnd in handles {
        let Some((pid, window)) = describe_window(hwnd) else {
            continue;
        };
        let better = out.get(&pid).is_none_or(|old| {
            (window.covers_monitor, !window.minimized, area(&window))
                > (old.covers_monitor, !old.minimized, area(old))
        });
        if better {
            out.insert(pid, window);
        }
    }
    out
}

fn area(w: &WindowObs) -> i64 {
    i64::from(w.width) * i64::from(w.height)
}

// SAFETY: only `main_windows` passes this to EnumWindows, with an LPARAM
// holding a `&mut Vec<HWND>` that outlives the call.
unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Vec<HWND>` passed by `main_windows`,
    // valid for the whole EnumWindows call and not aliased meanwhile.
    let handles = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    handles.push(hwnd);
    BOOL(1)
}

fn describe_window(hwnd: HWND) -> Option<(u32, WindowObs)> {
    // SAFETY: every call in this block takes a window handle from
    // EnumWindows (a stale handle only makes the calls fail) and writes only
    // to locals sized as the API requires.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()) {
            return None;
        }
        let ex_style = u32::from_ne_bytes(GetWindowLongW(hwnd, GWL_EXSTYLE).to_ne_bytes());
        if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            std::ptr::from_mut(&mut cloaked).cast(),
            u32::try_from(std::mem::size_of::<u32>()).ok()?,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        if pid == 0 {
            return None;
        }
        let minimized = IsIconic(hwnd).as_bool();
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &raw mut rect).ok()?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if !minimized && (width < MIN_SIDE || height < MIN_SIDE) {
            return None;
        }
        let mut covers_monitor = false;
        if !minimized {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).ok()?,
                ..Default::default()
            };
            // The monitor the window is on (the one holding most of it),
            // which is not the primary one for a game on a second screen.
            if GetMonitorInfoW(monitor, &raw mut info).as_bool() {
                covers_monitor = covers(&rect, &info.rcMonitor);
            }
        }
        let mut title = [0u16; 256];
        let len = usize::try_from(GetWindowTextW(hwnd, &mut title)).unwrap_or(0);
        let title = title
            .get(..len)
            .map(String::from_utf16_lossy)
            .unwrap_or_default();
        Some((
            pid,
            WindowObs {
                title,
                width,
                height,
                covers_monitor,
                minimized,
            },
        ))
    }
}

/// Whether a window rectangle contains a monitor rectangle. Both are in
/// virtual-screen coordinates, so a monitor right of the primary starts at
/// the primary's width, and one left of it at a negative x.
fn covers(window: &RECT, monitor: &RECT) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Process owning the foreground window.
pub(crate) fn foreground_pid() -> Option<u32> {
    // SAFETY: no pointers except the local out value.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        (pid != 0).then_some(pid)
    }
}

/// Whether the shell reports an exclusive-fullscreen Direct3D app.
pub(crate) fn exclusive_fullscreen() -> bool {
    // SAFETY: the function writes only its own out value.
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// The shell's user-notification state (`SHQueryUserNotificationState`) as
/// a label, for diagnostics.
#[must_use]
pub fn shell_notification_state() -> &'static str {
    // SAFETY: the function writes only its own out value.
    match unsafe { SHQueryUserNotificationState() }.map(|s| s.0) {
        Ok(1) => "QUNS_NOT_PRESENT (screen saver, locked or fast user switching)",
        Ok(2) => "QUNS_BUSY (a fullscreen application is running)",
        Ok(3) => "QUNS_RUNNING_D3D_FULL_SCREEN (exclusive fullscreen Direct3D)",
        Ok(4) => "QUNS_PRESENTATION_MODE",
        Ok(5) => "QUNS_ACCEPTS_NOTIFICATIONS (normal desktop)",
        Ok(6) => "QUNS_QUIET_TIME",
        Ok(7) => "QUNS_APP (a Windows Store app is fullscreen)",
        Ok(_) => "unknown",
        Err(_) => "unavailable",
    }
}

/// CPU time (kernel + user) the calling thread has used.
pub(crate) fn thread_cpu_time() -> Duration {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the pseudo-handle of the current thread needs no closing and
    // all four out pointers are valid locals.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok.is_err() {
        return Duration::ZERO;
    }
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)).saturating_mul(100))
}

/// CPU cycles the calling thread has used.
pub(crate) fn thread_cycles() -> u64 {
    let mut cycles = 0u64;
    // SAFETY: the current-thread pseudo-handle needs no closing; `cycles` is
    // a valid out pointer.
    let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &raw mut cycles) };
    if ok.is_err() { 0 } else { cycles }
}

/// Keeps COM initialised (MTA) on the current thread while alive.
pub(crate) struct ComGuard {
    initialised: bool,
}

impl ComGuard {
    pub(crate) fn new() -> Self {
        // SAFETY: called on the detector's own thread before any COM use;
        // balanced by CoUninitialize in Drop when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            initialised: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialised {
            // SAFETY: balances the successful CoInitializeEx in `new`; every
            // COM object of this thread is dropped before the guard.
            unsafe { CoUninitialize() };
        }
    }
}

/// Lists running programs with a visible top-level window, for a settings
/// UI's "add this running program" picker. Sorted by file name.
pub fn list_windowed_apps() -> Result<Vec<RunningApp>, Error> {
    let mut procs = Vec::new();
    processes(&mut procs)?;
    let names: HashMap<u32, Arc<str>> = procs.into_iter().map(|p| (p.pid, p.exe_name)).collect();
    let self_pid = std::process::id();
    let mut apps: Vec<RunningApp> = main_windows()
        .into_iter()
        .filter(|(pid, w)| *pid != self_pid && !w.title.trim().is_empty())
        .filter_map(|(pid, w)| {
            Some(RunningApp {
                pid,
                exe_name: names.get(&pid)?.to_string(),
                exe_path: process_path(pid),
                title: w.title,
            })
        })
        .collect();
    apps.sort_by(|a, b| {
        a.exe_name
            .to_lowercase()
            .cmp(&b.exe_name.to_lowercase())
            .then(a.pid.cmp(&b.pid))
    });
    Ok(apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    /// The target machine: a 2560x1440 primary and a 2048x1152 monitor to
    /// its right. Coverage is judged per monitor.
    #[test]
    fn coverage_is_per_monitor() {
        let primary = rect(0, 0, 2560, 1440);
        let second = rect(2560, 0, 2048, 1152);
        // Fullscreen on the second monitor: covers it, though it is
        // smaller than the primary and nowhere near the origin.
        let game = rect(2560, 0, 2048, 1152);
        assert!(covers(&game, &second));
        assert!(!covers(&game, &primary));
        // Borderless windows often overhang by a pixel or the frame width.
        assert!(covers(&rect(2552, -8, 2064, 1168), &second));
        // Maximised with the taskbar visible, or a window on that screen.
        assert!(!covers(&rect(2560, 0, 2048, 1104), &second));
        assert!(!covers(&rect(2660, 100, 1280, 720), &second));
        // A primary-sized window placed on the primary does not cover the
        // second monitor, and a monitor left of the primary works too.
        assert!(covers(&rect(0, 0, 2560, 1440), &primary));
        assert!(!covers(&rect(0, 0, 2560, 1440), &second));
        assert!(covers(
            &rect(-1920, 0, 1920, 1080),
            &rect(-1920, 0, 1920, 1080)
        ));
        // Spanning both monitors covers each of them.
        let span = rect(0, 0, 4608, 1440);
        assert!(covers(&span, &primary) && covers(&span, &second));
    }
}
