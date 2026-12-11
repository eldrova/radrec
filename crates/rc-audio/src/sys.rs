//! Small Windows helpers: QPC time, COM/MF lifetime guards, MMCSS, events
//! and process handles.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, OpenProcess,
    PROCESS_SYNCHRONIZE, SetEvent, WaitForSingleObject,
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
///
/// `CoUninitialize` must run on the thread that called `CoInitializeEx`, so
/// the guard cannot be sent to another thread: the raw-pointer marker makes
/// it `!Send` and `!Sync`.
#[derive(Debug)]
pub struct ComGuard(PhantomData<*const ()>);

impl ComGuard {
    pub fn new() -> Result<Self, Error> {
        // SAFETY: called on the thread that owns the guard; balanced by
        // CoUninitialize in Drop, which runs on the same thread because
        // the guard is `!Send` (see the type's marker field).
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ctx("CoInitializeEx")?;
        Ok(Self(PhantomData))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx in `new`, on the
        // same thread (the guard is `!Send`).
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
/// `!Send` (it holds a raw handle): the registration belongs to the thread
/// that made it and must be reverted there.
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

/// An auto-reset event with a flag, for waking the audio thread from
/// another thread (a COM notification callback).
#[derive(Debug)]
pub struct WakeSignal {
    flag: AtomicBool,
    event: Owned<HANDLE>,
}

// SAFETY: the only non-`Send`/`Sync` field is the event handle. A kernel
// event handle may be used from any thread at once (SetEvent and the wait
// functions are thread-safe), and it is closed only when the last owner
// drops the signal.
unsafe impl Send for WakeSignal {}
// SAFETY: as above; the flag is atomic.
unsafe impl Sync for WakeSignal {}

impl WakeSignal {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            flag: AtomicBool::new(false),
            event: create_event()?,
        })
    }

    /// Raises the flag and signals the event.
    pub fn raise(&self) {
        self.flag.store(true, Ordering::Release);
        // SAFETY: the handle is a valid event for the lifetime of `self`.
        if let Err(e) = unsafe { SetEvent(*self.event) } {
            tracing::warn!("SetEvent failed: {e}");
        }
    }

    /// Returns whether the flag was raised since the last call, and clears
    /// it.
    pub fn take(&self) -> bool {
        self.flag.swap(false, Ordering::AcqRel)
    }

    /// The event to wait on.
    #[must_use]
    pub fn event(&self) -> HANDLE {
        *self.event
    }
}

/// A handle to one process, signalled when it exits.
///
/// While the handle is open the system does not give the process id to
/// another process, so a watch opened when a capture is requested pins the
/// identity of the process the id meant at that moment.
#[derive(Debug)]
pub struct ProcessWatch {
    handle: Owned<HANDLE>,
    pid: u32,
}

// SAFETY: a process handle is a kernel handle; waiting on it and closing it
// are valid from any thread. The watch is created on the thread that
// requests a capture and moved, never shared, to the audio thread.
unsafe impl Send for ProcessWatch {}

impl ProcessWatch {
    /// Opens the process. Fails if no process has this id (it never
    /// existed or has exited and been cleaned up) or it may not be opened.
    pub fn open(pid: u32) -> Result<Self, Error> {
        // SAFETY: SYNCHRONIZE access only; the handle is owned and closed by
        // `Owned`.
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ctx("OpenProcess")?;
        Ok(Self {
            // SAFETY: `h` is a fresh, valid handle we own exclusively.
            handle: unsafe { Owned::new(h) },
            pid,
        })
    }

    /// The id the watch was opened with.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    #[must_use]
    pub fn has_exited(&self) -> bool {
        // SAFETY: the handle is valid for the lifetime of `self`.
        unsafe { WaitForSingleObject(*self.handle, 0) == WAIT_OBJECT_0 }
    }
}

/// This process's id.
#[must_use]
pub fn current_pid() -> u32 {
    std::process::id()
}
