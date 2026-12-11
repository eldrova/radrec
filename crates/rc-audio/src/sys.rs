//! Small Windows helpers: QPC time, COM/MF lifetime guards, MMCSS, events
//! and process handles.

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, OpenProcess,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::core::{Owned, w};

use crate::error::{Context, Error};

/// The current `QueryPerformanceCounter` reading in 100 ns units, the unit
/// of [`rc_core::Epoch`] and WASAPI timestamps.
#[must_use]
pub fn qpc_now_ticks() -> i64 {
    let mut count = 0i64;
    let mut freq = 0i64;
    // SAFETY: both pointers are to live, writable i64 locals. The calls
    // cannot fail on Windows XP and later; on failure the values stay 0 and
    // we return 0.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq <= 0 {
        return 0;
    }
    let ticks = i128::from(count) * i128::from(rc_core::TICKS_PER_SECOND) / i128::from(freq);
    i64::try_from(ticks).unwrap_or(i64::MAX)
}

/// Converts a QPC time (100 ns) to a fractional timeline position in frames.
#[must_use]
pub fn ticks_to_frames(ticks_since_epoch: i64, sample_rate: u32) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "tick counts below 2^52 (14 years) are exact"
    )]
    let t = ticks_since_epoch as f64;
    t * f64::from(sample_rate) / 1e7
}

/// Keeps COM initialised (MTA) on this thread.
#[derive(Debug)]
pub struct ComGuard(());

impl ComGuard {
    pub fn new() -> Result<Self, Error> {
        // SAFETY: called on the thread that owns the guard; balanced by
        // CoUninitialize in Drop on the same thread (the guard is !Send
        // because it lives on that thread's stack and is never moved out).
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ctx("CoInitializeEx")?;
        Ok(Self(()))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx in `new`.
        unsafe { CoUninitialize() };
    }
}

/// Keeps Media Foundation started.
#[derive(Debug)]
pub struct MfGuard(());

impl MfGuard {
    pub fn new() -> Result<Self, Error> {
        // SAFETY: plain library initialisation, balanced by MFShutdown.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.ctx("MFStartup")?;
        Ok(Self(()))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful MFStartup in `new`.
        let _ = unsafe { MFShutdown() };
    }
}

/// Registers the current thread with MMCSS as "Pro Audio" until dropped.
#[derive(Debug)]
pub struct MmcssGuard(HANDLE);

impl MmcssGuard {
    /// Registers, or returns `None` (logged) if MMCSS refuses.
    #[must_use]
    pub fn register() -> Option<Self> {
        let mut index = 0u32;
        // SAFETY: the task name is a static wide string and `index` is a
        // live local.
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) } {
            Ok(h) => Some(Self(h)),
            Err(e) => {
                tracing::warn!("MMCSS registration failed: {e}");
                None
            }
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this
        // thread and is reverted exactly once.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// An auto-reset event.
pub fn create_event() -> Result<Owned<HANDLE>, Error> {
    // SAFETY: default security, unnamed event; the returned handle is owned
    // by `Owned`, which closes it.
    let h = unsafe { CreateEventW(None, false, false, None) }.ctx("CreateEventW")?;
    // SAFETY: `h` is a fresh, valid handle we own exclusively.
    Ok(unsafe { Owned::new(h) })
}

/// A handle that becomes signalled when a process exits.
#[derive(Debug)]
pub struct ProcessWatch(Owned<HANDLE>);

impl ProcessWatch {
    pub fn open(pid: u32) -> Result<Self, Error> {
        // SAFETY: SYNCHRONIZE access only; the handle is owned and closed by
        // `Owned`.
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ctx("OpenProcess")?;
        // SAFETY: `h` is a fresh, valid handle we own exclusively.
        Ok(Self(unsafe { Owned::new(h) }))
    }

    #[must_use]
    pub fn has_exited(&self) -> bool {
        // SAFETY: the handle is valid for the lifetime of `self`.
        unsafe { WaitForSingleObject(*self.0, 0) == WAIT_OBJECT_0 }
    }
}

/// This process's id.
#[must_use]
pub fn current_pid() -> u32 {
    std::process::id()
}
