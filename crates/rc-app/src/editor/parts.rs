//! The parts of a file that the editor keeps: one or more selections that a saved copy holds
//! one after the other. No window, no decoder: everything here is unit-tested.

use std::time::Duration;

use super::model::{Frames, Selection};

/// How long a part added in free room is until its end is moved.
const NEW_PART: Duration = Duration::from_secs(5);

/// The parts of the file that are kept: one or more selections in the order of the file that
/// never overlap. The grips move one of them, the active part, if one is selected. A saved copy
/// holds all of them, one after the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts {
    /// Never empty.
    list: Vec<Selection>,
    /// The selected part. A click on nothing selects none.
    active: Option<usize>,
}

/// What [`Parts::add_at`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// A new part in the free room at the playhead.
    Part,
    /// A new part in the nearest free room behind the playhead, which is in a part itself or
    /// where no part can start.
    Behind,
    /// Nothing: no key frame is free from the playhead on.
    NoRoom,
}

/// What [`Parts::start_here`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The start of a part is at the playhead now, or as near as a key frame is.
    Moved,
    /// The playhead was out of every part's reach: see [`Added`].
    Added(Added),
}

/// What [`Parts::end_here`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The end of a part is at the playhead now.
    Moved,
    /// Nothing: no part starts before the playhead.
    NothingBefore,
}

impl Parts {
    /// One part: the whole file.
    pub fn whole(frames: &Frames) -> Self {
        Self {
            list: vec![frames.all()],
            active: Some(0),
        }
    }

    pub fn list(&self) -> &[Selection] {
        &self.list
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn active_index(&self) -> Option<usize> {
        self.active
    }

    /// The part the grips move, if one is selected.
    pub fn active(&self) -> Option<Selection> {
        self.list.get(self.active?).copied()
    }

    /// Selects no part: nothing has grips until a part is picked again.
    pub fn deselect(&mut self) {
        self.active = None;
    }

    pub fn is_whole(&self, frames: &Frames) -> bool {
        self.list == [frames.all()]
    }

    /// How long all parts play together.
    pub fn span(&self, frames: &Frames) -> Duration {
        self.list.iter().map(|p| frames.span(*p)).sum()
    }

    /// Size of a copy of all parts.
    pub fn estimate_bytes(&self, frames: &Frames) -> u64 {
        self.list
            .iter()
            .fold(0u64, |sum, p| sum.saturating_add(frames.estimate_bytes(*p)))
    }

    /// The frames the active part may use: from the frame after the part in front of it to
    /// the frame before the part behind it.
    pub fn room(&self, frames: &Frames) -> Option<(usize, usize)> {
        let active = self.active?;
        let low = active
            .checked_sub(1)
            .and_then(|i| self.list.get(i))
            .map_or(0, |p| p.last + 1);
        let high = self
            .list
            .get(active + 1)
            .map_or(frames.last_index(), |p| p.first.saturating_sub(1));
        Some((low, high))
    }

    /// The active part to change, with its room.
    fn active_mut(&mut self, frames: &Frames) -> Option<(&mut Selection, usize, usize)> {
        let (low, high) = self.room(frames)?;
        let part = self.list.get_mut(self.active?)?;
        Some((part, low, high))
    }

    /// Starts the active part on `first`, if that is a key frame in its room. A start behind
    /// the part's end takes the end along: the part is then as long as a new one, so a grip
    /// is never stuck at the other one. Returns whether the part changed.
    pub fn set_first(&mut self, frames: &Frames, first: usize) -> bool {
        let Some((part, low, high)) = self.active_mut(frames) else {
            return false;
        };
        if first < low || first > high || first == part.first || !frames.is_key(first) {
            return false;
        }
        part.first = first;
        if part.last < first {
            part.last = new_last(frames, first, high);
        }
        true
    }

    /// Starts the active part on the free key frame nearest to `t`: one that is in no other
    /// part. Between its neighbours the part is made longer or shorter; a place on the other
    /// side of another part moves it there, as long as a new part. So the left grip puts a
    /// part anywhere that is free. Returns whether the part changed.
    pub fn start_near(&mut self, frames: &Frames, t: Duration) -> bool {
        let Some(active) = self.active.filter(|&i| i < self.list.len()) else {
            return false;
        };
        let Some(first) = self.free_key_near(frames, t) else {
            return false;
        };
        if self
            .room(frames)
            .is_some_and(|(low, high)| (low..=high).contains(&first))
        {
            return self.set_first(frames, first);
        }
        let part = self.list.remove(active);
        let gap = self.list.partition_point(|p| p.last < first);
        let room = self
            .gap(frames, gap)
            .filter(|(low, high)| (*low..=*high).contains(&first));
        let Some((_, high)) = room else {
            self.list.insert(active, part);
            return false;
        };
        let last = new_last(frames, first, high);
        self.list.insert(gap, Selection { first, last });
        self.active = Some(gap);
        true
    }

    /// The part other than the active one that holds `frame`.
    fn other_holding(&self, frame: usize) -> Option<Selection> {
        self.list
            .iter()
            .enumerate()
            .find(|(i, p)| Some(*i) != self.active && p.holds(frame))
            .map(|(_, p)| *p)
    }

    /// The key frame nearest to `t` that is in no part other than the active one.
    fn free_key_near(&self, frames: &Frames, t: Duration) -> Option<usize> {
        let nearest = frames.snap_start_in(t, 0, frames.last_index());
        let Some(holder) = self.other_holding(nearest) else {
            return Some(nearest);
        };
        // The first free key frame on each side of the part that is in the way.
        let before_part = |p: Selection| {
            let frame = p.first.checked_sub(1)?;
            Some(frames.key_at_or_before(frame)).filter(|&k| k <= frame)
        };
        let mut before = before_part(holder);
        while let Some(part) = before.and_then(|k| self.other_holding(k)) {
            before = before_part(part);
        }
        let mut after = frames.key_at_or_after(holder.last + 1);
        while let Some(part) = after.and_then(|k| self.other_holding(k)) {
            after = frames.key_at_or_after(part.last + 1);
        }
        match (before, after) {
            (Some(b), Some(a)) => {
                let nearer_before =
                    t.saturating_sub(frames.start(b)) <= frames.start(a).saturating_sub(t);
                Some(if nearer_before { b } else { a })
            }
            (one, other) => one.or(other),
        }
    }

    /// Ends the active part on `last`, or as near to it as its room allows. An end in front
    /// of the part's start takes the start along, to the key frame at or before that end.
    /// Returns whether the part changed.
    pub fn set_last(&mut self, frames: &Frames, last: usize) -> bool {
        let Some((part, low, high)) = self.active_mut(frames) else {
            return false;
        };
        let was = *part;
        let last = last.max(low).min(high);
        let first = frames.key_at_or_before(last);
        if last >= part.first {
            part.last = last;
        } else if first >= low {
            *part = Selection { first, last };
        } else {
            // No key frame in the room in front of the start.
            part.last = part.first;
        }
        *part != was
    }

    /// Selects the part that holds `frame`, or none if the frame is in no part. Returns
    /// whether the selection changed.
    pub fn select_at(&mut self, frame: usize) -> bool {
        let was = self.active;
        self.active = self.list.iter().position(|p| p.holds(frame));
        self.active != was
    }

    /// Keeps another part, which becomes the active one. In free room it starts on the key
    /// frame at or before the playhead (the next one, if that is not free) and is
    /// [`NEW_PART`] long, or as long as the room is. With the playhead in a part, or where no
    /// part can start, it goes into the nearest free room behind the playhead: no part is
    /// ever cut by another one. A file that is still kept whole is not a choice yet, so there
    /// the new part takes its place.
    pub fn add_at(&mut self, frames: &Frames, playhead: usize) -> Added {
        let playhead = playhead.min(frames.last_index());
        let whole = self.is_whole(frames);
        if whole {
            self.list.clear();
        }
        // The gap the playhead is in, or the one in front of the part that holds it.
        let here = self.list.partition_point(|p| p.last < playhead);
        let holder = self.list.get(here).is_some_and(|p| p.holds(playhead));
        let at_playhead = || {
            let (low, high) = self.gap(frames, here).filter(|_| !holder)?;
            let before = frames.key_at_or_before(playhead);
            let first = if before >= low {
                before
            } else {
                frames.key_at_or_after(playhead).filter(|&k| k <= high)?
            };
            Some((here, first, high))
        };
        let behind = || {
            (here + 1..=self.list.len()).find_map(|gap| {
                let (low, high) = self.gap(frames, gap)?;
                let first = frames.key_at_or_after(low).filter(|&k| k <= high)?;
                Some((gap, first, high))
            })
        };
        let (added, spot) = match at_playhead() {
            Some(spot) => (Added::Part, Some(spot)),
            None => (Added::Behind, behind()),
        };
        let Some((gap, first, high)) = spot else {
            if whole {
                *self = Self::whole(frames);
            }
            return Added::NoRoom;
        };
        let last = new_last(frames, first, high);
        self.list.insert(gap, Selection { first, last });
        self.active = Some(gap);
        added
    }

    /// The free frames between part `gap - 1` and part `gap` (gap 0 is in front of the first
    /// part, the last gap behind the last one), if there are any.
    fn gap(&self, frames: &Frames, gap: usize) -> Option<(usize, usize)> {
        let low = gap
            .checked_sub(1)
            .and_then(|i| self.list.get(i))
            .map_or(0, |p| p.last + 1);
        let high = match self.list.get(gap) {
            Some(part) => part.first.checked_sub(1)?,
            None => frames.last_index(),
        };
        (low <= high).then_some((low, high))
    }

    /// Makes the part that holds `frame` the active one. Returns whether there is such a part.
    fn activate_holder(&mut self, frame: usize) -> bool {
        let holder = self.list.iter().position(|p| p.holds(frame));
        if holder.is_some() {
            self.active = holder;
        }
        holder.is_some()
    }

    /// "Start here": the part under the playhead starts at the playhead (on the key frame
    /// nearest to it) and becomes the active one. In free room the active part is started
    /// earlier if the playhead is in front of it with no part between; anywhere else, and
    /// while no part is selected, a new part starts there, so no part is ever emptied by a
    /// start behind its end.
    pub fn start_here(&mut self, frames: &Frames, playhead: usize) -> Started {
        let playhead = playhead.min(frames.last_index());
        let in_part = self.activate_holder(playhead);
        let in_front = self
            .room(frames)
            .zip(self.active())
            .is_some_and(|((low, _), part)| (low..part.first).contains(&playhead));
        if in_part || in_front {
            self.start_near(frames, frames.start(playhead));
            return Started::Moved;
        }
        Started::Added(self.add_at(frames, playhead))
    }

    /// "End here": the part under the playhead ends on it; in free room the part in front of
    /// the playhead is made longer up to it. That part becomes the active one.
    pub fn end_here(&mut self, frames: &Frames, playhead: usize) -> Ended {
        let playhead = playhead.min(frames.last_index());
        if !self.activate_holder(playhead) {
            // The part in front of the playhead, which is in none.
            let behind = self.list.partition_point(|p| p.last < playhead);
            let Some(front) = behind.checked_sub(1) else {
                return Ended::NothingBefore;
            };
            self.active = Some(front);
        }
        self.set_last(frames, playhead);
        Ended::Moved
    }

    /// Drops the active part; the one after it (or the last one) becomes active. The only
    /// part stays, and so does every part while none is selected. Returns whether a part was
    /// dropped.
    pub fn remove_active(&mut self) -> bool {
        let Some(active) = self.active.filter(|&i| i < self.list.len()) else {
            return false;
        };
        if self.list.len() < 2 {
            return false;
        }
        self.list.remove(active);
        self.active = Some(active.min(self.list.len().saturating_sub(1)));
        true
    }
}

/// The last frame of a new part that starts on `first`: [`NEW_PART`] later, or at `high` if
/// its room ends before that.
fn new_last(frames: &Frames, first: usize, high: usize) -> usize {
    // The last frame that starts before the part is `NEW_PART` long.
    let end = frames.start(first) + NEW_PART;
    let last = if end >= frames.duration() {
        frames.last_index()
    } else {
        frames.frame_at(end).saturating_sub(1)
    };
    last.min(high).max(first)
}

#[cfg(test)]
mod tests {
    use super::super::model::tests::{index, ms};
    use super::*;

    fn sel(first: usize, last: usize) -> Selection {
        Selection { first, last }
    }

    #[test]
    fn a_part_is_never_cut_by_a_new_one() {
        let f = Frames::new(&index(3600, 60)).unwrap();
        // A file that is still kept whole: the new part takes its place.
        let mut parts = Parts::whole(&f);
        assert!(parts.is_whole(&f));
        assert_eq!(parts.add_at(&f, 1830), Added::Part);
        assert_eq!(parts.list(), [sel(1800, 2099)]);
        assert!(!parts.is_whole(&f));
        // Asked for again without moving the playhead, which is in that part now: the next
        // part goes behind it.
        assert_eq!(parts.add_at(&f, 1800), Added::Behind);
        assert_eq!(parts.list(), [sel(1800, 2099), sel(2100, 2399)]);
        assert_eq!(parts.active_index(), Some(1));
        // On the last frame of a part, where the playhead is after its end was set.
        let mut parts = Parts::whole(&f);
        assert!(parts.set_first(&f, 600));
        assert!(parts.set_last(&f, 1210));
        assert_eq!(parts.add_at(&f, 1210), Added::Behind);
        assert_eq!(parts.list(), [sel(600, 1210), sel(1260, 1559)]);
        // Behind the playhead means behind: the room in front of the first part is not used,
        // and a part between two others is not longer than the room.
        assert!(parts.set_first(&f, 1500));
        assert_eq!(parts.add_at(&f, 700), Added::Behind);
        assert_eq!(
            parts.list(),
            [sel(600, 1210), sel(1260, 1499), sel(1500, 1559)]
        );
        // The start was moved but the end never touched: the part runs to the end of the
        // file and nothing is free behind the playhead. Nothing is added, nothing is cut.
        let mut parts = Parts::whole(&f);
        assert!(parts.set_first(&f, 600));
        assert_eq!(parts.add_at(&f, 1830), Added::NoRoom);
        assert_eq!(parts.list(), [sel(600, 3599)]);
    }

    #[test]
    fn with_no_part_selected_nothing_moves_until_one_is_picked() {
        let f = Frames::new(&index(3600, 60)).unwrap();
        let mut parts = Parts::whole(&f);
        assert_eq!(parts.add_at(&f, 600), Added::Part);
        assert_eq!(parts.add_at(&f, 3000), Added::Part);
        let kept = [sel(600, 899), sel(3000, 3299)];
        // A click in no part.
        assert!(parts.select_at(1500));
        assert_eq!(parts.active(), None);
        assert_eq!(parts.room(&f), None);
        assert!(!parts.select_at(2000), "still none");
        // Nothing has grips, nothing is removed.
        assert!(!parts.start_near(&f, ms(20_000)));
        assert!(!parts.set_first(&f, 1200));
        assert!(!parts.set_last(&f, 1200));
        assert!(!parts.remove_active());
        assert_eq!(parts.list(), kept);
        // A click in a part selects it again.
        assert!(parts.select_at(3100));
        assert_eq!(parts.active(), Some(sel(3000, 3299)));
        parts.deselect();
        // The buttons work by the playhead and select what they change. Start here in free
        // room is a new part, also right in front of another one.
        assert_eq!(parts.start_here(&f, 2400), Started::Added(Added::Part));
        assert_eq!(parts.active(), Some(sel(2400, 2699)));
        parts.deselect();
        assert_eq!(parts.end_here(&f, 2500), Ended::Moved);
        assert_eq!(parts.active(), Some(sel(2400, 2500)));
        parts.deselect();
        assert_eq!(parts.start_here(&f, 700), Started::Moved);
        assert_eq!(parts.active(), Some(sel(720, 899)));
        parts.deselect();
        assert_eq!(parts.add_at(&f, 0), Added::Part);
        assert_eq!(parts.active(), Some(sel(0, 299)));
        assert_eq!(parts.len(), 4);
    }

    #[test]
    fn the_start_grip_puts_a_part_anywhere_that_is_free() {
        let f = Frames::new(&index(3600, 60)).unwrap();
        let mut parts = Parts::whole(&f);
        assert_eq!(parts.add_at(&f, 600), Added::Part);
        assert_eq!(parts.add_at(&f, 3000), Added::Part);
        assert!(parts.select_at(700));
        assert_eq!(parts.list(), [sel(600, 899), sel(3000, 3299)]);
        // Dragged far behind its own end: the part is there, as long as a new one.
        assert!(parts.start_near(&f, ms(30_200)));
        assert_eq!(parts.active(), Some(sel(1800, 2099)));
        // Then its end is set.
        assert!(parts.set_last(&f, 2400));
        assert_eq!(parts.active(), Some(sel(1800, 2400)));
        // Onto the part behind: the free key frame nearest to the pointer, in front of it.
        assert!(parts.start_near(&f, ms(52_000)));
        assert_eq!(parts.active(), Some(sel(2940, 2999)));
        // Past it: the part is behind that one now.
        assert!(parts.start_near(&f, ms(58_000)));
        assert_eq!(parts.list(), [sel(3000, 3299), sel(3480, 3599)]);
        assert_eq!(parts.active_index(), Some(1));
        // And back to the front of the file.
        assert!(parts.start_near(&f, ms(10_000)));
        assert_eq!(parts.list(), [sel(600, 899), sel(3000, 3299)]);
        assert_eq!(parts.active_index(), Some(0));
        // The end grip dragged in front of the start: the start goes to the key frame there.
        assert!(parts.set_last(&f, 400));
        assert_eq!(parts.active(), Some(sel(360, 400)));
        // The end grip never goes into another part or out of the file.
        assert!(parts.select_at(3100));
        assert!(parts.set_last(&f, 0));
        assert_eq!(parts.active(), Some(sel(3000, 3000)));
        assert_eq!(parts.list()[0], sel(360, 400));
        assert!(parts.set_last(&f, 9999));
        assert_eq!(parts.active(), Some(sel(3000, 3599)));
        // Nothing free on one side: the other side. In its own room the end stays.
        assert!(parts.select_at(380));
        assert!(parts.set_first(&f, 0));
        assert!(parts.select_at(3100));
        assert!(parts.start_near(&f, ms(2_000)));
        assert_eq!(parts.list(), [sel(0, 400), sel(420, 3599)]);
        // A file with a key frame every five seconds: the start moves in those steps.
        let sparse = Frames::new(&index(1800, 300)).unwrap();
        let mut parts = Parts::whole(&sparse);
        assert_eq!(parts.add_at(&sparse, 400), Added::Part);
        assert_eq!(parts.active(), Some(sel(300, 599)));
        assert!(parts.start_near(&sparse, ms(16_000)));
        assert_eq!(parts.active(), Some(sel(900, 1199)));
    }

    #[test]
    fn start_here_and_end_here_never_empty_a_part() {
        let f = Frames::new(&index(3600, 60)).unwrap();
        // The first clip, with the keys alone: 10 s to 20 s of the whole file.
        let mut parts = Parts::whole(&f);
        assert_eq!(parts.start_here(&f, 600), Started::Moved);
        assert_eq!(parts.end_here(&f, 1199), Ended::Moved);
        assert_eq!(parts.list(), [sel(600, 1199)]);
        // "Start here" behind it: a second clip, and the first one stays as it is.
        assert_eq!(parts.start_here(&f, 2410), Started::Added(Added::Part));
        assert_eq!(parts.list(), [sel(600, 1199), sel(2400, 2699)]);
        assert_eq!(parts.active_index(), Some(1));
        // "End here" behind the new clip makes it longer, in front of it the first one.
        assert_eq!(parts.end_here(&f, 3000), Ended::Moved);
        assert_eq!(parts.active(), Some(sel(2400, 3000)));
        assert_eq!(parts.end_here(&f, 1500), Ended::Moved);
        assert_eq!(parts.active_index(), Some(0));
        assert_eq!(parts.list(), [sel(600, 1500), sel(2400, 3000)]);
        // Inside a clip: that clip, also when it was not the active one.
        assert_eq!(parts.end_here(&f, 2800), Ended::Moved);
        assert_eq!(parts.start_here(&f, 900), Started::Moved);
        assert_eq!(parts.list(), [sel(900, 1500), sel(2400, 2800)]);
        assert_eq!(parts.active_index(), Some(0));
        // In front of the active clip with nothing between: it starts earlier.
        assert_eq!(parts.start_here(&f, 300), Started::Moved);
        assert_eq!(parts.active(), Some(sel(300, 1500)));
        // Between the clips while the first one is active: a third clip, up to the second.
        assert_eq!(parts.start_here(&f, 2200), Started::Added(Added::Part));
        assert_eq!(
            parts.list(),
            [sel(300, 1500), sel(2160, 2399), sel(2400, 2800)]
        );
        // Nothing in front of the playhead to end.
        assert_eq!(parts.end_here(&f, 100), Ended::NothingBefore);
        assert_eq!(parts.list()[0], sel(300, 1500));
    }

    #[test]
    fn a_part_is_added_in_free_room_at_the_playhead() {
        // A minute, a key frame every second.
        let f = Frames::new(&index(3600, 60)).unwrap();
        let mut parts = Parts::whole(&f);
        // Keep the first ten seconds: the rest is free.
        assert!(parts.set_last(&f, 599));
        // At 30.5 s: from the key frame at 30 s, five seconds long.
        assert_eq!(parts.add_at(&f, 1830), Added::Part);
        assert_eq!(parts.list(), [sel(0, 599), sel(1800, 2099)]);
        assert_eq!(parts.active(), Some(sel(1800, 2099)));
        // Between the two, in front of the second: sorted in, and no longer than the room.
        assert_eq!(parts.add_at(&f, 1650), Added::Part);
        assert_eq!(
            parts.list(),
            [sel(0, 599), sel(1620, 1799), sel(1800, 2099)]
        );
        assert_eq!(parts.active_index(), Some(1));
        // Right behind a part that ends just before a key frame: that key frame is free.
        assert_eq!(parts.add_at(&f, 610), Added::Part);
        assert_eq!(parts.list()[1], sel(600, 899));
        // The key frame before the playhead is in the part in front: the next one.
        let mut tight = Parts::whole(&f);
        assert!(tight.set_last(&f, 610));
        assert_eq!(tight.add_at(&f, 3000), Added::Part);
        assert!(tight.set_first(&f, 720));
        assert_eq!(tight.list(), [sel(0, 610), sel(720, 3299)]);
        assert_eq!(tight.add_at(&f, 630), Added::Part);
        assert_eq!(tight.list()[1], sel(660, 719));
        // No key frame in a room of less than a second: the next free room behind it.
        assert!(tight.remove_active());
        assert!(tight.set_first(&f, 660));
        assert_eq!(tight.add_at(&f, 630), Added::Behind);
        assert_eq!(tight.list(), [sel(0, 610), sel(660, 3299), sel(3300, 3599)]);
        // The last frames of the file: as long as there is file.
        assert!(tight.remove_active());
        assert_eq!(tight.add_at(&f, 3599), Added::Part);
        assert_eq!(tight.active(), Some(sel(3540, 3599)));
        // Nothing free behind the playhead.
        assert!(tight.set_first(&f, 3300));
        assert_eq!(tight.add_at(&f, 630), Added::NoRoom);
        assert_eq!(tight.len(), 3);
    }

    #[test]
    fn the_active_part_stays_between_its_neighbours() {
        let f = Frames::new(&index(3600, 60)).unwrap();
        let mut parts = Parts::whole(&f);
        assert!(parts.set_last(&f, 599));
        assert_eq!(parts.add_at(&f, 1800), Added::Part);
        assert_eq!(parts.add_at(&f, 3000), Added::Part);
        assert!(parts.select_at(1900));
        assert!(!parts.select_at(1900), "it already is");
        assert_eq!(parts.room(&f), Some((600, 2999)));
        // The start: a key frame, not before the part in front, not after the end.
        assert!(!parts.set_first(&f, 540));
        assert!(!parts.set_first(&f, 601));
        assert!(parts.set_first(&f, 600));
        assert!(
            !parts.start_near(&f, ms(1_000)),
            "pulled far to the left: it is there"
        );
        assert_eq!(parts.active().unwrap().first, 600);
        assert!(parts.start_near(&f, ms(50_000)), "pulled far to the right");
        assert_eq!(parts.active(), Some(sel(2940, 2999)));
        // The end: any frame, not into the part behind, not into the part in front.
        assert!(!parts.set_last(&f, 5000), "it is there");
        assert_eq!(parts.active().unwrap().last, 2999);
        assert!(parts.set_last(&f, 0));
        assert_eq!(parts.active(), Some(sel(600, 600)));
        assert_eq!(
            parts.span(&f),
            ms(10_000) + f.span(sel(600, 600)) + ms(5_000)
        );

        // Dropping the active part: the one behind it becomes active.
        assert!(parts.remove_active());
        assert_eq!(parts.list(), [sel(0, 599), sel(3000, 3299)]);
        assert_eq!(parts.active_index(), Some(1));
        assert!(parts.remove_active());
        assert_eq!(parts.active(), Some(sel(0, 599)));
        assert!(!parts.remove_active(), "the only part stays");
        assert_eq!(parts.room(&f), Some((0, 3599)));
    }
}
