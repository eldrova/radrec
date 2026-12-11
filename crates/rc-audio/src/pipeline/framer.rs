//! Turns 1024-frame PCM blocks into packets stamped with their timeline
//! position, and keeps doing so when the encoder fails.
//!
//! A packet's `pts` is the timeline position of the first sample of the
//! block it encodes, never a count of packets emitted: a block the encoder
//! rejects leaves a hole in the `pts` sequence instead of moving every
//! later packet 1024 samples early. After a failure the encoder is
//! recreated and the blocks it had accepted but not yet emitted are fed
//! again, so normally no hole appears at all.

use std::collections::VecDeque;

use crate::error::Error;

/// A block encoder: `encode` takes one block and passes zero or more
/// finished frames to `emit`. Frames come out in input order, one per
/// block, possibly some calls late.
pub(super) trait BlockEncoder {
    fn encode(&mut self, pcm: &[i16], emit: &mut dyn FnMut(&[u8])) -> Result<(), Error>;
    fn drain(&mut self, emit: &mut dyn FnMut(&[u8])) -> Result<(), Error>;
}

/// Blocks the encoder may hold before their packets come out. The Media
/// Foundation AAC encoder holds two; more than this means it stopped
/// producing and is treated as a failure.
const MAX_OWED: usize = 8;
/// Blocks to wait before trying to create an encoder again after creation
/// failed: 47 blocks is one second.
const RETRY_BLOCKS: u32 = 47;

/// Counters for diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FramerStats {
    /// Encoder calls that failed.
    pub(super) errors: u64,
    /// Times a new encoder replaced a failed one.
    pub(super) restarts: u64,
    /// Blocks that never became a packet (holes in the `pts` sequence).
    pub(super) dropped_blocks: u64,
}

/// See the module documentation.
pub(super) struct Framer<E, F> {
    encoder: Option<E>,
    make: F,
    /// Timeline positions of the blocks fed to the encoder whose packets
    /// have not come out yet, oldest first.
    owed: VecDeque<i64>,
    /// The samples of the same blocks, kept to feed a replacement encoder.
    blocks: VecDeque<Vec<i16>>,
    /// Sample buffers for reuse, so steady state does not allocate.
    spare: Vec<Vec<i16>>,
    retry_in: u32,
    stats: FramerStats,
}

/// Matches one encoder output frame to the oldest owed block.
fn deliver(
    owed: &mut VecDeque<i64>,
    blocks: &mut VecDeque<Vec<i16>>,
    spare: &mut Vec<Vec<i16>>,
    data: &[u8],
    sink: &mut dyn FnMut(i64, &[u8]),
) {
    let Some(pos) = owed.pop_front() else {
        tracing::warn!("encoder emitted a frame nothing was owed for; dropped");
        return;
    };
    if let Some(buf) = blocks.pop_front() {
        spare.push(buf);
    }
    sink(pos, data);
}

impl<E: BlockEncoder, F: FnMut() -> Result<E, Error>> Framer<E, F> {
    pub(super) fn new(encoder: E, make: F) -> Self {
        Self {
            encoder: Some(encoder),
            make,
            owed: VecDeque::with_capacity(MAX_OWED + 2),
            blocks: VecDeque::with_capacity(MAX_OWED + 2),
            spare: Vec::with_capacity(MAX_OWED + 2),
            retry_in: 0,
            stats: FramerStats::default(),
        }
    }

    pub(super) fn stats(&self) -> FramerStats {
        self.stats
    }

    /// The encoder, while one is available.
    pub(super) fn encoder(&self) -> Option<&E> {
        self.encoder.as_ref()
    }

    /// Encodes the block whose first sample is at timeline position `pos`.
    /// Every packet that comes out goes to `sink` with the position of the
    /// block it encodes.
    pub(super) fn push(&mut self, pos: i64, pcm: &[i16], sink: &mut dyn FnMut(i64, &[u8])) {
        if self.encoder.is_none() {
            if self.retry_in > 0 {
                self.retry_in -= 1;
                self.stats.dropped_blocks += 1;
                return;
            }
            if !self.recreate() {
                self.stats.dropped_blocks += 1;
                return;
            }
        }
        let mut buf = self.spare.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(pcm);
        self.owed.push_back(pos);
        self.blocks.push_back(buf);

        let ok = match self.encoder.as_mut() {
            Some(enc) => {
                let (owed, blocks, spare) = (&mut self.owed, &mut self.blocks, &mut self.spare);
                let mut emit = |data: &[u8]| deliver(owed, blocks, spare, data, sink);
                match enc.encode(pcm, &mut emit) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::error!("AAC encode failed: {e}");
                        self.stats.errors += 1;
                        false
                    }
                }
            }
            None => false,
        };
        if ok && self.owed.len() <= MAX_OWED {
            return;
        }
        if ok {
            tracing::error!("AAC encoder stopped producing packets");
            self.stats.errors += 1;
        }
        // Replace the encoder and feed it everything the old one still
        // owed, the new block included.
        self.encoder = None;
        if self.recreate() && self.refeed(sink) {
            self.stats.restarts += 1;
            tracing::warn!("AAC encoder replaced after a failure");
            return;
        }
        self.encoder = None;
        self.retry_in = RETRY_BLOCKS;
        self.abandon_owed();
    }

    /// Flushes the encoder's look-ahead at end of stream.
    pub(super) fn finish(&mut self, sink: &mut dyn FnMut(i64, &[u8])) {
        if let Some(enc) = self.encoder.as_mut() {
            let (owed, blocks, spare) = (&mut self.owed, &mut self.blocks, &mut self.spare);
            let mut emit = |data: &[u8]| deliver(owed, blocks, spare, data, sink);
            if let Err(e) = enc.drain(&mut emit) {
                tracing::error!("AAC drain failed: {e}");
                self.stats.errors += 1;
            }
        }
        self.abandon_owed();
    }

    fn recreate(&mut self) -> bool {
        match (self.make)() {
            Ok(e) => {
                self.encoder = Some(e);
                true
            }
            Err(e) => {
                tracing::error!("cannot create an AAC encoder: {e}");
                self.stats.errors += 1;
                self.retry_in = RETRY_BLOCKS;
                false
            }
        }
    }

    /// Feeds every owed block to the (new) encoder. Returns false if it
    /// fails too.
    fn refeed(&mut self, sink: &mut dyn FnMut(i64, &[u8])) -> bool {
        let Some(enc) = self.encoder.as_mut() else {
            return false;
        };
        let mut old = std::mem::take(&mut self.blocks);
        let mut done = 0usize;
        let mut ok = true;
        for block in &old {
            let owed = &mut self.owed;
            let mut emit = |data: &[u8]| {
                if let Some(pos) = owed.pop_front() {
                    done += 1;
                    sink(pos, data);
                }
            };
            if let Err(e) = enc.encode(block, &mut emit) {
                tracing::error!("replacement AAC encoder failed: {e}");
                self.stats.errors += 1;
                ok = false;
                break;
            }
        }
        for _ in 0..done {
            if let Some(buf) = old.pop_front() {
                self.spare.push(buf);
            }
        }
        self.blocks = old;
        ok
    }

    fn abandon_owed(&mut self) {
        self.stats.dropped_blocks += u64::try_from(self.owed.len()).unwrap_or(0);
        self.owed.clear();
        self.spare.extend(self.blocks.drain(..));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// What the fake encoders of one test share.
    #[derive(Default)]
    struct Script {
        /// `encode` call numbers (counted across all encoders) that fail.
        fail_calls: Vec<u32>,
        /// `make` call numbers that fail.
        fail_makes: Vec<u32>,
        calls: u32,
        makes: u32,
    }

    /// Mimics the Media Foundation encoder: holds two blocks, and each
    /// frame is the first sample of the block it encodes.
    struct Fake {
        script: Rc<RefCell<Script>>,
        held: VecDeque<i16>,
    }

    impl BlockEncoder for Fake {
        fn encode(&mut self, pcm: &[i16], emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
            let mut s = self.script.borrow_mut();
            s.calls += 1;
            if s.fail_calls.contains(&s.calls) {
                return Err(Error::UnexpectedEncoderFormat("scripted failure"));
            }
            self.held.push_back(pcm[0]);
            if self.held.len() > 2 {
                let v = self.held.pop_front().unwrap();
                emit(&v.to_le_bytes());
            }
            Ok(())
        }

        fn drain(&mut self, emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
            while let Some(v) = self.held.pop_front() {
                emit(&v.to_le_bytes());
            }
            Ok(())
        }
    }

    type Out = Vec<(i64, i16)>;

    /// Feeds blocks 0..n (block `k` holds the value `k` and sits at
    /// position `k * 1024`) and returns `(pts, value)` of every packet.
    fn run(script: Script, n: i16) -> (Out, FramerStats) {
        let script = Rc::new(RefCell::new(script));
        let make = {
            let script = Rc::clone(&script);
            move || {
                let mut s = script.borrow_mut();
                s.makes += 1;
                if s.fail_makes.contains(&s.makes) {
                    return Err(Error::UnexpectedEncoderFormat("scripted make failure"));
                }
                drop(s);
                Ok(Fake {
                    script: Rc::clone(&script),
                    held: VecDeque::new(),
                })
            }
        };
        let first = Fake {
            script: Rc::clone(&script),
            held: VecDeque::new(),
        };
        let mut framer = Framer::new(first, make);
        let mut out: Out = Vec::new();
        let mut sink = |pts: i64, data: &[u8]| {
            out.push((pts, i16::from_le_bytes([data[0], data[1]])));
        };
        for k in 0..n {
            framer.push(i64::from(k) * 1024, &[k; 2048], &mut sink);
        }
        framer.finish(&mut sink);
        (out, framer.stats())
    }

    fn assert_pts_match_content(out: &Out) {
        for (pts, value) in out {
            assert_eq!(
                *pts,
                i64::from(*value) * 1024,
                "packet {value} has pts {pts}"
            );
        }
    }

    #[test]
    fn packets_carry_the_position_of_their_block() {
        let (out, stats) = run(Script::default(), 50);
        assert_eq!(out.len(), 50);
        assert_pts_match_content(&out);
        assert_eq!(stats, FramerStats::default());
    }

    #[test]
    fn an_encoder_error_does_not_shift_later_timestamps() {
        // Review finding: with packets numbered by a count of successes, a
        // failed block made everything after it 1024 samples early.
        let (out, stats) = run(
            Script {
                fail_calls: vec![10],
                ..Script::default()
            },
            50,
        );
        assert_pts_match_content(&out);
        // The encoder was replaced and nothing was lost: blocks 7 and 8
        // (held by the failed encoder) and 9 (the failed call) were fed to
        // the new one.
        assert_eq!(out.len(), 50);
        let pts: Vec<i64> = out.iter().map(|p| p.0).collect();
        let expected: Vec<i64> = (0..50).map(|k| k * 1024).collect();
        assert_eq!(pts, expected);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.restarts, 1);
        assert_eq!(stats.dropped_blocks, 0);
    }

    #[test]
    fn a_failure_that_cannot_be_repaired_leaves_a_hole_not_a_shift() {
        // The encode fails, and so does the first block fed to the
        // replacement: the three owed blocks are dropped.
        let (out, stats) = run(
            Script {
                fail_calls: vec![10, 11],
                ..Script::default()
            },
            120,
        );
        assert_pts_match_content(&out);
        assert_eq!(stats.dropped_blocks, 3 + u64::from(RETRY_BLOCKS));
        let pts: Vec<i64> = out.iter().map(|p| p.0).collect();
        assert!(pts.windows(2).all(|w| w[1] > w[0]));
        // Blocks 0..=6 came out of the first encoder; 7, 8 and 9 were lost
        // with it, and encoding resumes after the retry delay.
        assert!(pts.contains(&(6 * 1024)));
        assert!(!pts.contains(&(7 * 1024)));
        assert!(!pts.contains(&(9 * 1024)));
        let resumed = i64::from(RETRY_BLOCKS) + 10;
        assert!(pts.contains(&(resumed * 1024)));
        assert!(pts.contains(&(119 * 1024)));
    }

    #[test]
    fn encoding_resumes_when_an_encoder_can_be_created_again() {
        let (out, stats) = run(
            Script {
                fail_calls: vec![5],
                fail_makes: vec![1, 2],
                ..Script::default()
            },
            200,
        );
        assert_pts_match_content(&out);
        assert!(stats.dropped_blocks >= u64::from(2 * RETRY_BLOCKS));
        assert_eq!(out.last().map(|p| p.0), Some(199 * 1024));
    }
}
