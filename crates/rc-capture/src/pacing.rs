//! Which slot is next, when it is due and whether it looks for a new
//! picture. Pure arithmetic on QPC ticks, so the catch-up rules can be
//! tested without a clock or a GPU.

use rc_core::{Epoch, TICKS_PER_SECOND};

use crate::clock::slot_due;

/// What a slot does about its picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotWork {
    /// Take the newest captured frame, if there is one, and convert it.
    Capture,
    /// Hand out the previous picture again without looking for a new one.
    Repeat,
}

/// The first slot due at or after `now`: the smallest index whose due time
/// is not in the past. Slot 0 for any `now` before the epoch.
pub(crate) fn first_slot_at_or_after(epoch: Epoch, now: i64, fps: u32) -> u64 {
    slots_until(epoch, now, fps)
}

/// The first slot due strictly after `now`.
pub(crate) fn first_slot_after(epoch: Epoch, now: i64, fps: u32) -> u64 {
    slots_until(epoch, now.saturating_add(1), fps)
}

/// The smallest `n` with `slot_due(n) >= instant`. `slot_due(n)` is
/// `epoch + floor(n * TICKS / fps)`, and `floor(x) >= d` for an integer `d`
/// exactly when `x >= d`, so `n` is `ceil(d * fps / TICKS)`.
fn slots_until(epoch: Epoch, instant: i64, fps: u32) -> u64 {
    let elapsed = i128::from(instant) - i128::from(epoch.qpc_ticks);
    if elapsed <= 0 {
        return 0;
    }
    let ticks = i128::from(TICKS_PER_SECOND);
    let slots = (elapsed * i128::from(fps) + ticks - 1) / ticks;
    u64::try_from(slots).unwrap_or(u64::MAX)
}

/// The slot counter of one capture and the rule that decides which slots
/// look for a new picture.
///
/// A slot is skipped (handed out as a repeat) only when both hold:
///
/// * the following slot is already due, so the caller comes straight back
///   for it and this slot is not the newest one; and
/// * a slot looked for a picture less than one slot length ago.
///
/// The first condition makes a caller that fell behind catch up without GPU
/// work while the slot that brings it level always gets the newest picture.
/// The second bounds the picture's age in real time however far behind the
/// caller is: a caller that needs longer than a slot for every call gets a
/// new picture in every slot (a lower frame rate, not a frozen picture),
/// and a burst of overdue slots handed out microseconds apart costs one
/// capture, not one per slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pacer {
    epoch: Epoch,
    fps: u32,
    next_index: u64,
    /// QPC time of the slot that last looked for a picture.
    last_capture: i64,
}

impl Pacer {
    /// A pacer whose first slot is `first_index`. `now` stands in for the
    /// last capture, which `captured` then keeps up to date.
    pub(crate) fn new(epoch: Epoch, fps: u32, first_index: u64, now: i64) -> Self {
        Self {
            epoch,
            fps,
            next_index: first_index,
            last_capture: now,
        }
    }

    /// The index the next slot will have.
    pub(crate) fn next_index(&self) -> u64 {
        self.next_index
    }

    /// Moves the counter to the first slot due at or after `now`, never
    /// backwards.
    pub(crate) fn skip_to(&mut self, now: i64) {
        self.next_index = self
            .next_index
            .max(first_slot_at_or_after(self.epoch, now, self.fps));
    }

    /// When the next slot is due.
    pub(crate) fn due(&self) -> i64 {
        slot_due(self.epoch, self.next_index, self.fps)
    }

    /// When the slot after the next one is due.
    fn following_due(&self) -> i64 {
        slot_due(self.epoch, self.next_index.saturating_add(1), self.fps)
    }

    /// The first slot boundary after `now` that is not before the next
    /// slot's due time: where a call that cannot produce a slot waits to.
    pub(crate) fn retry_due(&self, now: i64) -> i64 {
        let boundary = slot_due(
            self.epoch,
            first_slot_after(self.epoch, now, self.fps),
            self.fps,
        );
        boundary.max(self.due())
    }

    /// What the next slot does when it is delivered at `now`.
    pub(crate) fn work(&self, now: i64) -> SlotWork {
        let following = self.following_due();
        if now < following {
            // The newest slot: nothing else is due yet.
            return SlotWork::Capture;
        }
        let slot_length = following - self.due();
        if now.saturating_sub(self.last_capture) >= slot_length {
            SlotWork::Capture
        } else {
            SlotWork::Repeat
        }
    }

    /// Records that a slot looked for a picture at `now`.
    pub(crate) fn captured(&mut self, now: i64) {
        self.last_capture = now;
    }

    /// Records that the next slot was handed out.
    pub(crate) fn advance(&mut self) {
        self.next_index = self.next_index.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: u32 = 60;
    const EPOCH: Epoch = Epoch { qpc_ticks: 5_000 };
    const MS: i64 = 10_000;

    fn due(index: u64) -> i64 {
        slot_due(EPOCH, index, FPS)
    }

    #[test]
    fn first_slot_at_or_after_brackets_now() {
        // Before and at the epoch: slot 0.
        assert_eq!(first_slot_at_or_after(EPOCH, i64::MIN, FPS), 0);
        assert_eq!(first_slot_at_or_after(EPOCH, EPOCH.qpc_ticks - 1, FPS), 0);
        assert_eq!(first_slot_at_or_after(EPOCH, EPOCH.qpc_ticks, FPS), 0);
        assert_eq!(first_slot_at_or_after(EPOCH, EPOCH.qpc_ticks + 1, FPS), 1);
        // Exactly on, one tick before and one tick after every boundary of
        // three seconds (slot lengths alternate between 166 666 and 166 667
        // ticks) and of a second five days in.
        let five_days = 5 * 24 * 3600 * u64::from(FPS);
        for index in (1..=180).chain(five_days..=five_days + 60) {
            let at = due(index);
            assert_eq!(first_slot_at_or_after(EPOCH, at, FPS), index);
            assert_eq!(first_slot_at_or_after(EPOCH, at - 1, FPS), index);
            assert_eq!(first_slot_at_or_after(EPOCH, at + 1, FPS), index + 1);
            assert_eq!(first_slot_after(EPOCH, at, FPS), index + 1);
            assert_eq!(first_slot_after(EPOCH, at - 1, FPS), index);
        }
    }

    #[test]
    fn first_slot_holds_for_other_rates_and_any_instant() {
        for fps in [1, 24, 30, 59, 60, 144, 1000] {
            for now in (EPOCH.qpc_ticks..EPOCH.qpc_ticks + 400_000).step_by(997) {
                let index = first_slot_at_or_after(EPOCH, now, fps);
                assert!(slot_due(EPOCH, index, fps) >= now);
                assert!(index == 0 || slot_due(EPOCH, index - 1, fps) < now);
                let after = first_slot_after(EPOCH, now, fps);
                assert!(slot_due(EPOCH, after, fps) > now);
                assert!(after == 0 || slot_due(EPOCH, after - 1, fps) <= now);
            }
        }
    }

    #[test]
    fn a_slot_delivered_before_the_next_is_due_captures() {
        // Slot 1 is 166 666 ticks long, slot 2 is 166 667.
        for index in [1_u64, 2] {
            let mut pacer = Pacer::new(EPOCH, FPS, index, due(index));
            // A capture a moment ago must not matter for the newest slot.
            pacer.captured(due(index + 1) - 2);
            assert_eq!(pacer.work(due(index)), SlotWork::Capture);
            assert_eq!(pacer.work(due(index + 1) - 1), SlotWork::Capture);
            // Exactly on the boundary the following slot is due.
            assert_eq!(pacer.work(due(index + 1)), SlotWork::Repeat);
        }
    }

    #[test]
    fn the_truncated_slot_length_is_not_the_threshold() {
        // Slot 2 lasts 166 667 ticks. A delivery 166 666 ticks late is one
        // tick short of the following slot and must still capture; the old
        // test against the truncated length repeated it.
        let mut pacer = Pacer::new(EPOCH, FPS, 2, 0);
        assert_eq!(due(3) - due(2), 166_667);
        pacer.captured(due(2) + 166_665);
        assert_eq!(pacer.work(due(2) + 166_666), SlotWork::Capture);
        assert_eq!(pacer.work(due(2) + 166_667), SlotWork::Repeat);
    }

    #[test]
    fn a_late_slot_captures_once_a_slot_length_has_passed_since_the_last_capture() {
        let mut pacer = Pacer::new(EPOCH, FPS, 1, 0);
        let late = due(1) + 500 * MS;
        let length = due(2) - due(1);
        pacer.captured(late - length + 1);
        assert_eq!(pacer.work(late), SlotWork::Repeat);
        pacer.captured(late - length);
        assert_eq!(pacer.work(late), SlotWork::Capture);
        pacer.captured(late - 10 * length);
        assert_eq!(pacer.work(late), SlotWork::Capture);
    }

    /// Runs a caller that spends `busy(index)` ticks after every call and
    /// returns (index, delivered at, work) for each slot.
    fn simulate(
        first_call: i64,
        slots: usize,
        busy: impl Fn(u64) -> i64,
    ) -> Vec<(u64, i64, SlotWork)> {
        let mut pacer = Pacer::new(EPOCH, FPS, 0, EPOCH.qpc_ticks);
        let mut now = first_call;
        let mut log = Vec::with_capacity(slots);
        for _ in 0..slots {
            now = now.max(pacer.due());
            let work = pacer.work(now);
            if work == SlotWork::Capture {
                pacer.captured(now);
            }
            let index = pacer.next_index();
            pacer.advance();
            log.push((index, now, work));
            now += busy(index);
        }
        log
    }

    fn assert_every_index_once(log: &[(u64, i64, SlotWork)]) {
        for (position, (index, _, _)) in log.iter().enumerate() {
            assert_eq!(*index, position as u64);
        }
    }

    #[test]
    fn a_caller_that_keeps_up_captures_in_every_slot() {
        let log = simulate(EPOCH.qpc_ticks, 600, |_| 3 * MS);
        assert_every_index_once(&log);
        assert!(log.iter().all(|(_, _, work)| *work == SlotWork::Capture));
        // Delivered exactly on the grid.
        assert!(log.iter().all(|(index, at, _)| *at == due(*index)));
    }

    #[test]
    fn a_caller_slower_than_the_slot_rate_still_gets_a_picture_in_every_slot() {
        // 20 to 40 ms per call for ten seconds of calls: always behind, and
        // further behind with every call.
        let log = simulate(EPOCH.qpc_ticks, 330, |index| {
            (20 + i64::try_from(index * 7 % 21).unwrap()) * MS
        });
        assert_every_index_once(&log);
        assert!(log.iter().all(|(_, _, work)| *work == SlotWork::Capture));
        let (index, at, _) = log[log.len() - 1];
        assert!(at - due(index) > 1_000 * MS, "the caller is seconds behind");
    }

    #[test]
    fn a_stall_is_caught_up_with_one_capture_then_the_newest_slot_captures() {
        // On time for 10 slots, away for 200 ms after slot 9, then fast.
        let log = simulate(EPOCH.qpc_ticks, 40, |index| {
            if index == 9 { 200 * MS } else { MS / 100 }
        });
        assert_every_index_once(&log);
        // Slots 10..=21 were due when the caller came back (12 slots in
        // 200 ms): the first captures because the last capture is old, the
        // rest repeat, and slot 22, the first not yet due, captures.
        assert_eq!(log[10].2, SlotWork::Capture);
        for (index, at, work) in &log[11..=20] {
            assert_eq!(*work, SlotWork::Repeat, "slot {index}");
            assert!(*at < log[10].1 + MS);
        }
        // Slot 21 became due while the caller was away; the caller reaches
        // it before slot 22 is due, so it is the newest slot and captures.
        assert_eq!(log[21].2, SlotWork::Capture);
        assert!(
            log[22..]
                .iter()
                .all(|(_, _, work)| *work == SlotWork::Capture)
        );
        assert!(log[22..].iter().all(|(index, at, _)| *at == due(*index)));
    }

    #[test]
    fn a_long_backlog_costs_one_capture_per_slot_length_of_real_time() {
        // A capture rebuilt with an old epoch: 100 000 overdue slots handed
        // out one microsecond apart.
        let behind = due(100_000);
        let log = simulate(behind, 100_000, |_| 10);
        assert_every_index_once(&log);
        let captures: Vec<i64> = log
            .iter()
            .filter(|(_, _, work)| *work == SlotWork::Capture)
            .map(|(_, at, _)| *at)
            .collect();
        // 100 000 slots at 1 us each take 100 ms: one capture per slot
        // length of real time, about six in all, never two close together.
        assert!(
            (6..=8).contains(&captures.len()),
            "{} captures",
            captures.len()
        );
        assert!(captures.windows(2).all(|pair| pair[1] - pair[0] >= 166_666));
    }

    #[test]
    fn a_caller_that_stays_behind_but_calls_quickly_is_bounded_in_time_not_slots() {
        // 10 ms per call while 2 s behind: every other call is a slot
        // length after the last capture.
        let log = simulate(due(120), 100, |_| 10 * MS);
        let mut last = log[0].1;
        for (_, at, work) in &log[1..] {
            if *work == SlotWork::Capture {
                last = *at;
            }
            assert!(*at - last < 166_667 + 10 * MS);
        }
        let captures = log.iter().filter(|(_, _, work)| *work == SlotWork::Capture);
        assert_eq!(captures.count(), 50);
    }

    #[test]
    fn retry_due_is_the_next_boundary_and_never_now() {
        let pacer = Pacer::new(EPOCH, FPS, 30, 0);
        // The slot is not due yet: wait for it.
        assert_eq!(pacer.retry_due(due(30) - 5 * MS), due(30));
        // Exactly on a boundary: the next one, a whole slot away.
        assert_eq!(pacer.retry_due(due(30)), due(31));
        assert_eq!(pacer.retry_due(due(30) + 1), due(31));
        assert_eq!(pacer.retry_due(due(31) - 1), due(31));
        // Long after: still at most one slot ahead of `now`.
        let now = due(5_000) + 3 * MS;
        assert_eq!(pacer.retry_due(now), due(5_001));
        for now in (due(30)..due(40)).step_by(1_234) {
            let wake = pacer.retry_due(now);
            assert!(wake > now && wake - now <= 166_667);
        }
    }

    #[test]
    fn skip_to_never_goes_backwards() {
        let mut pacer = Pacer::new(EPOCH, FPS, 50, 0);
        pacer.skip_to(due(40));
        assert_eq!(pacer.next_index(), 50);
        pacer.skip_to(due(70) - 1);
        assert_eq!(pacer.next_index(), 70);
        pacer.skip_to(due(70) + 1);
        assert_eq!(pacer.next_index(), 71);
    }
}
