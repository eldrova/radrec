//! A ring of stereo frames addressed by absolute timeline position.

/// One stereo frame, left then right.
pub type Frame = [f32; 2];

/// Stores the most recent `capacity` frames of one source, each tagged with
/// the timeline position it was written for.
///
/// A position that was never written, or has since been overwritten by a
/// position `capacity` frames later, reads as `None`: the mixer treats it as
/// silence. That makes gap filling implicit: a capture gap is simply a run of
/// positions nobody wrote.
#[derive(Debug)]
pub struct TimelineRing {
    frames: Box<[Frame]>,
    tags: Box<[i64]>,
    mask: i64,
}

impl TimelineRing {
    /// Creates a ring holding `2^log2_capacity` frames.
    #[must_use]
    pub fn new(log2_capacity: u32) -> Self {
        let len = 1usize << log2_capacity;
        Self {
            frames: vec![[0.0; 2]; len].into_boxed_slice(),
            tags: vec![i64::MIN; len].into_boxed_slice(),
            mask: (1i64 << log2_capacity) - 1,
        }
    }

    fn slot(&self, pos: i64) -> Option<usize> {
        usize::try_from(pos & self.mask).ok()
    }

    /// Stores `frame` at timeline position `pos`. Negative positions (before
    /// the epoch) are discarded.
    pub fn write(&mut self, pos: i64, frame: Frame) {
        if pos < 0 {
            return;
        }
        if let Some(i) = self.slot(pos)
            && let (Some(f), Some(t)) = (self.frames.get_mut(i), self.tags.get_mut(i))
        {
            *f = frame;
            *t = pos;
        }
    }

    /// The frame written for `pos`, if it is still held.
    #[must_use]
    pub fn read(&self, pos: i64) -> Option<Frame> {
        let i = self.slot(pos)?;
        if *self.tags.get(i)? == pos {
            self.frames.get(i).copied()
        } else {
            None
        }
    }

    /// Forgets everything.
    pub fn clear(&mut self) {
        self.tags.fill(i64::MIN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwritten_positions_read_as_none() {
        let mut r = TimelineRing::new(4);
        r.write(3, [1.0, 2.0]);
        assert_eq!(r.read(3), Some([1.0, 2.0]));
        assert_eq!(r.read(2), None);
        assert_eq!(r.read(3 + 16), None);
    }

    #[test]
    fn wraps_and_overwrites() {
        let mut r = TimelineRing::new(2);
        for p in 0..10i16 {
            r.write(i64::from(p), [f32::from(p), 0.0]);
        }
        assert_eq!(r.read(5), None);
        assert_eq!(r.read(6), Some([6.0, 0.0]));
        assert_eq!(r.read(9), Some([9.0, 0.0]));
    }

    #[test]
    fn negative_positions_are_dropped() {
        let mut r = TimelineRing::new(2);
        r.write(-1, [1.0, 1.0]);
        assert_eq!(r.read(-1), None);
        assert_eq!(r.read(3), None);
    }

    #[test]
    fn clear_forgets() {
        let mut r = TimelineRing::new(2);
        r.write(1, [1.0, 1.0]);
        r.clear();
        assert_eq!(r.read(1), None);
    }
}
