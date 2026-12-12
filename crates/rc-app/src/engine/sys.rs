//! The few operating-system facts the engine needs directly: free disk space, local time, a
//! COM apartment that outlives the engine's threads and background priority for a thread.
#![expect(
    unsafe_code,
    reason = "Win32 disk-space, clock, COM and thread priority FFI"
)]

use std::path::Path;
use std::sync::Once;

use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};
use windows::core::HSTRING;

use super::policy::LocalTime;

/// Keeps COM initialised for the rest of the process's life.
///
/// The capture, audio and detector threads each initialise COM and uninitialise it when they
/// end. If they are all gone at once (the engine is restarted after a failure), COM shuts
/// down and unloads the Windows Runtime classes, while the `windows` crate still holds their
/// activation factories in a process-wide cache; the next capture start then calls through a
/// dangling pointer and the process dies of an access violation (seen when restarting the
/// engine after an injected controller panic). One reference on the multithreaded apartment
/// that is never released prevents the shutdown.
pub fn keep_com_alive() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: plain call; the returned cookie is deliberately never released.
        match unsafe { CoIncrementMTAUsage() } {
            Ok(_cookie) => tracing::debug!("COM is kept initialised for the process"),
            Err(error) => tracing::error!(%error, "CoIncrementMTAUsage failed"),
        }
    });
}

/// Puts the calling thread into background mode for the rest of its life: lowest CPU
/// priority, and low disk and memory priority, so its work waits for everything a game does.
pub fn background_priority() {
    // SAFETY: GetCurrentThread returns a pseudo handle that needs no closing; background mode
    // may only be entered for the calling thread, which is what that handle names.
    let entered = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    if let Err(error) = entered {
        tracing::warn!(%error, "the thread could not enter background mode");
    }
}

/// Bytes the current user may still write to the volume that holds `dir`.
///
/// `dir` must exist. Returns `None` when Windows cannot tell (the caller then proceeds as if
/// there were room: refusing to record over a failed query would be worse than trying).
pub fn free_space(dir: &Path) -> Option<u64> {
    let wide = HSTRING::from(dir.as_os_str());
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated string that outlives the call and `available` is a
    // live local; the two unused out-pointers are optional.
    let result = unsafe { GetDiskFreeSpaceExW(&wide, Some(&raw mut available), None, None) };
    match result {
        Ok(()) => Some(available),
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "free disk space could not be read");
            None
        }
    }
}

/// The current local wall-clock time, for file names.
pub fn local_time() -> LocalTime {
    // SAFETY: no arguments; returns a plain structure by value.
    let t = unsafe { GetLocalTime() };
    LocalTime {
        year: t.wYear,
        month: t.wMonth,
        day: t.wDay,
        hour: t.wHour,
        minute: t.wMinute,
        second: t.wSecond,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temp_volume_has_a_free_space_figure() {
        assert!(free_space(&std::env::temp_dir()).is_some());
        assert!(free_space(Path::new(r"Z:\no\such\folder\anywhere")).is_none());
    }

    #[test]
    fn local_time_is_plausible() {
        let t = local_time();
        assert!(t.year >= 2024 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day));
        assert!(t.hour < 24 && t.minute < 60 && t.second < 61);
    }
}
