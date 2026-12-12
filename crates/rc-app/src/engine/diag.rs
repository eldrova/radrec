//! Fault injection for the diagnostics build (`--features diagnostics`): the switches the
//! headless mode uses to provoke the failures the engine claims to survive. None of this is
//! compiled into the build the user runs.
#![expect(unsafe_code, reason = "the injected access violation")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rc_mux::RecordingOptions;
use windows::Win32::System::Diagnostics::Debug::{SEM_NOGPFAULTERRORBOX, SetErrorMode};

use super::video::VideoFault;

/// Knobs for the diagnostics mode; the defaults are what the application uses.
#[derive(Debug, Clone, Default)]
pub struct DebugOptions {
    /// Overrides the recording writer's queue limits (to provoke "disk too slow").
    pub recording: Option<RecordingOptions>,
}

/// Faults the diagnostics mode can inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    Video(VideoFault),
    /// Panic in the audio thread's packet callback.
    AudioPanic,
    /// Hold the audio thread in its packet callback for this long (a hung audio device).
    AudioHang(Duration),
    /// Make the next start of the audio pipeline take this long (a hung audio service).
    AudioStartDelay(Duration),
    /// Panic on the controller thread; the supervisor must start a fresh pipeline.
    ControllerPanic,
    /// Stop the video thread, the audio thread and the controller together for this long, as
    /// they stop while the machine sleeps.
    Suspend(Duration),
    /// Hold the router's lock on a normal-priority thread for this long.
    HoldRouter(Duration),
    /// Behave as if the recordings volume had this many bytes free (`None`: ask Windows again).
    PretendFreeSpace(Option<u64>),
}

const NO_PRETENCE: u64 = u64::MAX;

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The injected faults that threads other than the controller act on.
#[derive(Debug)]
pub struct Faults {
    audio_panic: AtomicBool,
    audio_hang_ms: AtomicU64,
    audio_start_delay_ms: AtomicU64,
    free_space: AtomicU64,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            audio_panic: AtomicBool::new(false),
            audio_hang_ms: AtomicU64::new(0),
            audio_start_delay_ms: AtomicU64::new(0),
            free_space: AtomicU64::new(NO_PRETENCE),
        }
    }
}

impl Faults {
    pub fn panic_on_audio_thread(&self) {
        self.audio_panic.store(true, Ordering::Release);
    }

    pub fn hang_audio_thread(&self, length: Duration) {
        self.audio_hang_ms.store(millis(length), Ordering::Release);
    }

    pub fn delay_audio_start(&self, length: Duration) {
        self.audio_start_delay_ms
            .store(millis(length), Ordering::Release);
    }

    pub fn pretend_free_space(&self, bytes: Option<u64>) {
        self.free_space
            .store(bytes.unwrap_or(NO_PRETENCE), Ordering::Release);
    }

    /// Called for every packet on the audio thread.
    pub fn on_audio_packet(&self) {
        if self.audio_panic.swap(false, Ordering::AcqRel) {
            injected_panic("the audio thread");
        }
        let hang = self.audio_hang_ms.swap(0, Ordering::AcqRel);
        if hang > 0 {
            std::thread::sleep(Duration::from_millis(hang));
        }
    }

    /// Called on the thread that starts an audio pipeline, before it does.
    pub fn before_audio_start(&self) {
        let delay = self.audio_start_delay_ms.swap(0, Ordering::AcqRel);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
    }

    /// The free space to assume instead of asking Windows, if any.
    pub fn free_space(&self) -> Option<u64> {
        Some(self.free_space.load(Ordering::Acquire)).filter(|&bytes| bytes != NO_PRETENCE)
    }
}

/// Ends the process with an access violation, as a bug in a driver would: no unwinding, no
/// panic hook, only the crash filter ([`crate::crash`]).
pub fn injected_crash() {
    tracing::warn!("injecting an access violation; the process will die");
    // SAFETY: not sound, on purpose: the write to address 0 is the fault being injected. The
    // error mode only keeps Windows from showing a dialog about it.
    unsafe {
        SetErrorMode(SEM_NOGPFAULTERRORBOX);
        std::ptr::null_mut::<u32>().write_volatile(0xDEAD);
    }
}

#[expect(
    clippy::panic,
    reason = "fault injection for the diagnostics mode: proves a panicking thread is noticed and replaced"
)]
pub fn injected_panic(thread: &str) -> ! {
    // ohmyrust:allow PROD_PANIC_MACRO reason="fault injection; this module is only compiled with the diagnostics feature"
    panic!("injected panic on {thread}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_fire_once() {
        let faults = Faults::default();
        assert_eq!(faults.free_space(), None);
        faults.pretend_free_space(Some(0));
        assert_eq!(faults.free_space(), Some(0));
        faults.pretend_free_space(None);
        assert_eq!(faults.free_space(), None);

        faults.hang_audio_thread(Duration::from_millis(30));
        let started = std::time::Instant::now();
        faults.on_audio_packet();
        assert!(started.elapsed() >= Duration::from_millis(30));
        let started = std::time::Instant::now();
        faults.on_audio_packet();
        assert!(started.elapsed() < Duration::from_millis(30));

        faults.panic_on_audio_thread();
        assert!(std::panic::catch_unwind(|| faults.on_audio_packet()).is_err());
        faults.on_audio_packet();
    }
}
