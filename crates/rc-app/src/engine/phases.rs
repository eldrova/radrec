//! Where the video thread's time goes, frame by frame.
//!
//! Every pass of the frame loop is split into [`Phase`]s by reading the clock between them (a
//! handful of `QueryPerformanceCounter` calls, tens of nanoseconds each). The normal path only
//! compares numbers. When a phase takes longer than 30 ms it is counted, and a warning that
//! names every phase's share of that pass is logged, at most once a second. That is how a
//! stall that shows up once in an hour of recording is pinned to waiting, capturing, the
//! encoder or the router instead of being guessed at.

use rc_core::TICKS_PER_SECOND;

/// The parts of one pass of the frame loop, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Woken later than asked: from the slot's due time (or from the call, if the thread was
    /// already late itself) to the wake-up. The scheduler's and the timer's share.
    Wait,
    /// From the wake-up to the frame being handed back: taking the captured picture and
    /// converting it.
    Capture,
    /// Settings changes (a capture restart or a new encoder; expected to be slow when one
    /// happens) and, in a diagnostics build, injected faults.
    Control,
    /// `Av1Encoder::submit`.
    Submit,
    /// `Av1Encoder::poll`, which also copies the packet out of the encoder.
    Poll,
    /// Handing packets to the router.
    Route,
    /// Publishing statistics.
    Publish,
}

pub const PHASES: usize = 7;

impl Phase {
    pub const ALL: [Self; PHASES] = [
        Self::Wait,
        Self::Capture,
        Self::Control,
        Self::Submit,
        Self::Poll,
        Self::Route,
        Self::Publish,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::Capture => "capture",
            Self::Control => "control",
            Self::Submit => "submit",
            Self::Poll => "poll",
            Self::Route => "route",
            Self::Publish => "publish",
        }
    }
}

/// A phase that takes longer than this is reported: 30 ms, nearly two frame intervals.
const SLOW_TICKS: i64 = TICKS_PER_SECOND * 30 / 1000;
/// Shortest time between two warnings.
const WARN_EVERY_TICKS: i64 = TICKS_PER_SECOND;

/// Totals since the video thread started, indexed like [`Phase::ALL`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhaseStats {
    /// The longest each phase ever took, in microseconds.
    pub max_us: [u32; PHASES],
    /// How often each phase took longer than 30 ms.
    pub slow: [u32; PHASES],
}

/// The clock readings of one pass, in 100 ns ticks per phase.
pub type PassTicks = [i64; PHASES];

#[derive(Debug, Default)]
pub struct PhaseClock {
    stats: PhaseStats,
    last_warning: Option<i64>,
    /// Slow passes not logged since the last warning.
    unreported: u32,
}

/// What [`PhaseClock::record`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    Normal,
    /// At least one phase was slow; `log` says whether this one is due a warning.
    Slow {
        log: bool,
        unreported: u32,
    },
}

fn micros(ticks: i64) -> u32 {
    u32::try_from(ticks.max(0) / 10).unwrap_or(u32::MAX)
}

impl PhaseClock {
    pub fn stats(&self) -> PhaseStats {
        self.stats
    }

    /// Takes the phase times of one pass that ended at `now` (ticks).
    pub fn record(&mut self, now: i64, pass: &PassTicks) -> Pass {
        let mut slow = false;
        for ((max, count), ticks) in self
            .stats
            .max_us
            .iter_mut()
            .zip(self.stats.slow.iter_mut())
            .zip(pass)
        {
            *max = (*max).max(micros(*ticks));
            if *ticks > SLOW_TICKS {
                *count = count.saturating_add(1);
                slow = true;
            }
        }
        if !slow {
            return Pass::Normal;
        }
        let due = self
            .last_warning
            .is_none_or(|last| now.saturating_sub(last) >= WARN_EVERY_TICKS);
        if due {
            self.last_warning = Some(now);
            Pass::Slow {
                log: true,
                unreported: std::mem::take(&mut self.unreported),
            }
        } else {
            self.unreported = self.unreported.saturating_add(1);
            Pass::Slow {
                log: false,
                unreported: self.unreported,
            }
        }
    }
}

/// Logs one slow pass. Only called when [`PhaseClock::record`] says a warning is due.
pub fn warn(slot: u64, pass: &PassTicks, unreported: u32) {
    let ms = |phase: Phase| {
        let ticks = pass.get(phase as usize).copied().unwrap_or(0);
        f64::from(micros(ticks)) / 1000.0
    };
    let slowest = Phase::ALL
        .into_iter()
        .max_by_key(|phase| pass.get(*phase as usize).copied().unwrap_or(0))
        .map_or("?", Phase::name);
    tracing::warn!(
        slot,
        slowest,
        wait_ms = ms(Phase::Wait),
        capture_ms = ms(Phase::Capture),
        control_ms = ms(Phase::Control),
        submit_ms = ms(Phase::Submit),
        poll_ms = ms(Phase::Poll),
        route_ms = ms(Phase::Route),
        publish_ms = ms(Phase::Publish),
        unreported,
        "video: a phase of the frame loop took longer than 30 ms"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;

    fn pass(phase: Phase, ticks: i64) -> PassTicks {
        let mut pass = [MS / 10; PHASES];
        pass[phase as usize] = ticks;
        pass
    }

    #[test]
    fn the_normal_path_only_keeps_maxima() {
        let mut clock = PhaseClock::default();
        assert_eq!(clock.record(0, &pass(Phase::Submit, 2 * MS)), Pass::Normal);
        assert_eq!(clock.record(MS, &pass(Phase::Submit, MS)), Pass::Normal);
        // Exactly the limit is not slow.
        assert_eq!(clock.record(MS, &pass(Phase::Wait, 30 * MS)), Pass::Normal);
        let stats = clock.stats();
        assert_eq!(stats.max_us[Phase::Submit as usize], 2000);
        assert_eq!(stats.max_us[Phase::Wait as usize], 30_000);
        assert_eq!(stats.max_us[Phase::Poll as usize], 100);
        assert_eq!(stats.slow, [0; PHASES]);
    }

    #[test]
    fn a_slow_phase_is_counted_and_reported_at_most_once_a_second() {
        let mut clock = PhaseClock::default();
        let slow = pass(Phase::Poll, 150 * MS);
        assert_eq!(
            clock.record(10 * MS, &slow),
            Pass::Slow {
                log: true,
                unreported: 0
            }
        );
        // The slots that were missed meanwhile arrive in a burst, each late.
        for n in 1..=3 {
            assert_eq!(
                clock.record((10 + n) * MS, &pass(Phase::Wait, 100 * MS)),
                Pass::Slow {
                    log: false,
                    unreported: u32::try_from(n).unwrap()
                }
            );
        }
        assert_eq!(
            clock.record(1010 * MS, &slow),
            Pass::Slow {
                log: true,
                unreported: 3
            }
        );
        let stats = clock.stats();
        assert_eq!(stats.slow[Phase::Poll as usize], 2);
        assert_eq!(stats.slow[Phase::Wait as usize], 3);
        assert_eq!(stats.max_us[Phase::Poll as usize], 150_000);
    }

    #[test]
    fn phases_are_indexed_in_order() {
        for (index, phase) in Phase::ALL.into_iter().enumerate() {
            assert_eq!(phase as usize, index);
            assert!(!phase.name().is_empty());
        }
        assert_eq!(SLOW_TICKS, 300_000);
        assert_eq!(micros(-5), 0);
    }
}
