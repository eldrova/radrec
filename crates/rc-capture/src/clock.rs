//! The QPC clock in 100 ns ticks and the slot timer built on it.

use std::sync::OnceLock;
use std::time::Duration;

use rc_core::{Epoch, TICKS_PER_SECOND};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::{Context, Error};

fn qpc_frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut frequency = 0_i64;
        // SAFETY: the pointer refers to a live local. The call cannot fail on
        // Windows XP or later; a failure would leave 0, replaced below.
        let _ = unsafe { QueryPerformanceFrequency(&raw mut frequency) };
        frequency.max(1)
    })
}

/// The current `QueryPerformanceCounter` reading in 100 ns ticks
/// (`counter * 10_000_000 / frequency`): the clock of [`Epoch`], of WASAPI's
/// QPC positions and of Windows.Graphics.Capture's `SystemRelativeTime`.
#[must_use]
pub fn qpc_ticks() -> i64 {
    let mut counter = 0_i64;
    // SAFETY: the pointer refers to a live local. The call cannot fail on
    // Windows XP or later.
    let _ = unsafe { QueryPerformanceCounter(&raw mut counter) };
    counter_to_ticks(counter, qpc_frequency())
}

/// An [`Epoch`] at the current instant.
#[must_use]
pub fn epoch_now() -> Epoch {
    Epoch {
        qpc_ticks: qpc_ticks(),
    }
}

fn counter_to_ticks(counter: i64, frequency: i64) -> i64 {
    if frequency == TICKS_PER_SECOND {
        // Every Windows 10+ machine: QPC already counts 100 ns units.
        return counter;
    }
    // Split to stay exact without overflowing: the remainder term is below
    // `frequency * 10^7`, which fits i64 for any realistic frequency.
    let whole = counter / frequency;
    let rest = counter % frequency;
    whole * TICKS_PER_SECOND + rest * TICKS_PER_SECOND / frequency
}

/// When output slot `index` is due, in QPC ticks.
///
/// Computed from the index every time, so rounding never accumulates: slot
/// `n * fps` is due exactly `n` seconds after the epoch.
pub(crate) fn slot_due(epoch: Epoch, index: u64, fps: u32) -> i64 {
    let offset = u128::from(index) * u128::from(TICKS_PER_SECOND.unsigned_abs()) / u128::from(fps);
    epoch
        .qpc_ticks
        .saturating_add(i64::try_from(offset).unwrap_or(i64::MAX))
}

/// Converts a tick count that may be negative to a `Duration`, clamping at 0.
pub(crate) fn ticks_to_duration(ticks: i64) -> Duration {
    Duration::from_nanos(u64::try_from(ticks).unwrap_or(0).saturating_mul(100))
}

/// Blocks the calling thread until a QPC instant.
///
/// Uses a high-resolution waitable timer (Windows 10 1803+), which does not
/// depend on the global timer resolution and costs nothing between waits.
#[derive(Debug)]
pub(crate) struct SlotTimer {
    handle: HANDLE,
}

// SAFETY: a waitable timer handle is a process-wide kernel object reference;
// it may be used and closed from any thread, and `SlotTimer` is only used
// through `&mut` or by value.
unsafe impl Send for SlotTimer {}

impl SlotTimer {
    pub(crate) fn new() -> Result<Self, Error> {
        Self::with_flags(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)
    }

    fn with_flags(flags: u32) -> Result<Self, Error> {
        let access = TIMER_ALL_ACCESS.0;
        // SAFETY: no pointers are passed (anonymous timer, default security).
        let created = unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), flags, access) };
        let handle = created.context("CreateWaitableTimerExW")?;
        Ok(Self { handle })
    }

    /// Sleeps until `due` (QPC ticks) and returns the QPC time it woke at.
    /// Returns immediately when `due` has passed.
    pub(crate) fn wait_until(&self, due: i64) -> i64 {
        loop {
            let now = qpc_ticks();
            let remaining = due - now;
            if remaining <= 0 {
                return now;
            }
            // A negative due time is relative, in 100 ns units.
            let relative = -remaining;
            // Bound the wait so a timer that somehow never fires cannot hang
            // the pipeline: the loop re-checks the clock either way.
            let timeout_ms = u32::try_from(remaining / 10_000 + 100).unwrap_or(u32::MAX - 1);
            let due_time = &raw const relative;
            // SAFETY: `self.handle` is a live timer handle owned by `self`
            // and `due_time` points at `relative`, which outlives the call.
            let armed = unsafe { SetWaitableTimer(self.handle, due_time, 0, None, None, false) };
            let waited = match armed {
                // SAFETY: `self.handle` is a live, waitable handle.
                Ok(()) => (unsafe { WaitForSingleObject(self.handle, timeout_ms) }) != WAIT_FAILED,
                Err(_) => false,
            };
            if !waited {
                // The timer is unusable; fall back to the scheduler's sleep
                // so the caller still makes progress.
                std::thread::sleep(ticks_to_duration(remaining));
            }
        }
    }
}

impl Drop for SlotTimer {
    fn drop(&mut self) {
        // SAFETY: the handle was created by `new`, is owned by `self` and is
        // closed exactly once, here.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_conversion_is_exact() {
        assert_eq!(counter_to_ticks(123_456_789, 10_000_000), 123_456_789);
        // 3 MHz counter: 3 counts are one microsecond, ten ticks.
        assert_eq!(counter_to_ticks(3, 3_000_000), 10);
        assert_eq!(counter_to_ticks(3_000_000 * 7 + 3, 3_000_000), 70_000_010);
        // Large readings (years of uptime) do not overflow.
        let years = 10 * 365 * 24 * 3600_i64;
        assert_eq!(
            counter_to_ticks(years * 2_500_000, 2_500_000),
            years * 10_000_000
        );
    }

    #[test]
    fn slots_do_not_drift() {
        let epoch = Epoch { qpc_ticks: 1_000 };
        assert_eq!(slot_due(epoch, 0, 60), 1_000);
        assert_eq!(slot_due(epoch, 1, 60), 1_000 + 166_666);
        assert_eq!(slot_due(epoch, 3, 60), 1_000 + 500_000);
        // One hour and one week in: exactly on the second.
        assert_eq!(slot_due(epoch, 60 * 3600, 60), 1_000 + 3600 * 10_000_000);
        let week = 7 * 24 * 3600_u64;
        assert_eq!(
            slot_due(epoch, 60 * week, 60),
            1_000 + i64::try_from(week).unwrap() * 10_000_000
        );
    }

    #[test]
    fn timer_wakes_close_to_the_due_time() {
        let timer = SlotTimer::new().unwrap();
        let due = qpc_ticks() + 50_000; // 5 ms
        let woke = timer.wait_until(due);
        assert!(woke >= due);
        // Generous bound: a loaded CI box may be slow, a broken timer would
        // be off by a whole scheduler quantum or more on every wait.
        assert!(woke - due < 100_000, "woke {} ticks late", woke - due);
        // A due time in the past returns at once.
        let before = qpc_ticks();
        let now = timer.wait_until(before - 1);
        assert!(now - before < 10_000);
    }

    /// Lateness percentiles (p50, p99, max) in microseconds of 180 waits on
    /// a 60 Hz grid.
    fn jitter(timer: &SlotTimer) -> (i64, i64, i64) {
        let epoch = Epoch {
            qpc_ticks: qpc_ticks(),
        };
        let mut late: Vec<i64> = (1..=180)
            .map(|slot| {
                let due = slot_due(epoch, slot, 60);
                (timer.wait_until(due) - due) / 10
            })
            .collect();
        late.sort_unstable();
        (
            late[late.len() / 2],
            late[late.len() * 99 / 100],
            late[late.len() - 1],
        )
    }

    /// The reason for the high-resolution timer: an ordinary waitable timer
    /// fires on the system clock tick (15.6 ms unless some process has
    /// raised the global timer resolution), which is a whole slot of jitter.
    #[test]
    fn high_resolution_timer_beats_the_ordinary_one() {
        let precise = jitter(&SlotTimer::new().unwrap());
        let ordinary = jitter(&SlotTimer::with_flags(0).unwrap());
        println!(
            "slot timer lateness in us (p50, p99, max): high-resolution {precise:?}, ordinary {ordinary:?}"
        );
        assert!(precise.0 < 1_000, "median lateness {} us", precise.0);
    }
}
