//! Takes back out the silence that process loopback inserts into a stream.
//!
//! Process loopback hands out 480 frames every 10.000 ms of the system
//! clock, but the frames are produced at the pace of the audio device, and
//! on this machine the device runs 18 to 24 ppm slower. The capture starts
//! about 26 ms behind what the engine has produced and eats into that
//! reserve at that rate. When it is used up, Windows puts 30 ms of digital
//! silence (exactly 1440 frames, starting anywhere inside a packet) into
//! the stream and carries on where the audio left off: nothing is lost, the
//! timestamps and flags show nothing, and what the listener hears is not
//! affected. Measured: 1413 s after the capture started, and it must
//! recur every 30 ms / 18.5 ppm = 27 minutes.
//!
//! Left in, each insertion would be a 30 ms dropout in the recording and
//! would leave all later audio 30 ms late. So a run of exactly 1440 zero
//! frames with audio right before and right after it is removed, which
//! makes the stream seamless again. Runs of any other length pass through
//! untouched: they are the game being silent.
//!
//! An insertion that falls into digital silence cannot be seen. The caller
//! notices that later from the timestamps (the stream is then further ahead
//! of them than a capture can be) and asks for 1440 frames to be dropped
//! from the next stretch of digital silence ([`InsertionGate::owe`]),
//! where no one can hear it.

use crate::dsp::align::PacketData;

/// Length of the silence Windows inserts: 30 ms.
pub(super) const INSERT_FRAMES: u32 = 1_440;

/// Whether a run of exactly [`INSERT_FRAMES`] zeros may be removed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Permit {
    /// The capture's reserve is about used up: an insertion is due.
    Due,
    /// An insertion cannot happen now; such a run is the game's own.
    NotDue,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub(super) struct InsertionGate {
    /// Zero frames withheld until it is known how long their run is.
    held: u32,
    /// A non-zero frame has been seen since the stream started.
    heard: bool,
    /// Inside a zero run longer than an insertion.
    passing: bool,
    /// Frames still to drop from digital silence.
    owed: u32,
}

fn is_zero(frame: &[f32; 2]) -> bool {
    frame[0] == 0.0 && frame[1] == 0.0
}

fn push_zeros(out: &mut Vec<f32>, frames: u32) {
    let n = usize::try_from(frames).unwrap_or(0) * 2;
    out.resize(out.len() + n, 0.0);
}

impl InsertionGate {
    /// Frames consumed from the capture and not yet passed on or dropped.
    pub(super) fn held(&self) -> u32 {
        self.held
    }

    /// Frames still to be dropped from digital silence.
    pub(super) fn owed(&self) -> u32 {
        self.owed
    }

    /// Asks for `frames` to be dropped from the next digital silence that
    /// is longer than an insertion.
    pub(super) fn owe(&mut self, frames: u32) {
        self.owed = frames;
    }

    /// Gives up on dropping from silence; returns what was still owed.
    pub(super) fn take_owed(&mut self) -> u32 {
        std::mem::take(&mut self.owed)
    }

    /// Ends the current run: returns the zero frames that were withheld,
    /// for the caller to pass on. For the end of a segment.
    pub(super) fn take_held(&mut self) -> u32 {
        self.passing = false;
        std::mem::take(&mut self.held)
    }

    /// Forgets the stream.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Copies one packet to `out` (which is cleared first) without the
    /// inserted silence. Zero frames whose run is not yet decided are
    /// withheld and come out with a later packet. Returns the number of
    /// frames removed for good.
    pub(super) fn filter(
        &mut self,
        data: PacketData<'_>,
        permit: Permit,
        out: &mut Vec<f32>,
    ) -> u32 {
        out.clear();
        let mut removed = 0u32;
        match data {
            PacketData::Silence(n) => {
                removed += self.zeros(u32::try_from(n).unwrap_or(u32::MAX), out);
            }
            PacketData::Samples(s) => {
                let frames = s.as_chunks::<2>().0;
                for run in frames.chunk_by(|a, b| is_zero(a) == is_zero(b)) {
                    if run.first().is_some_and(is_zero) {
                        removed += self.zeros(u32::try_from(run.len()).unwrap_or(u32::MAX), out);
                    } else {
                        removed += self.audio(run, permit, out);
                    }
                }
            }
        }
        removed
    }

    fn zeros(&mut self, n: u32, out: &mut Vec<f32>) -> u32 {
        if !self.heard || self.passing {
            // Ordinary digital silence: the place to drop what is owed.
            let dropped = n.min(self.owed);
            self.owed -= dropped;
            push_zeros(out, n - dropped);
            return dropped;
        }
        let total = self.held.saturating_add(n);
        if total <= INSERT_FRAMES {
            self.held = total;
            return 0;
        }
        // Longer than an insertion: the game is silent.
        self.held = 0;
        self.passing = true;
        let dropped = total.min(self.owed);
        self.owed -= dropped;
        push_zeros(out, total - dropped);
        dropped
    }

    fn audio(&mut self, frames: &[[f32; 2]], permit: Permit, out: &mut Vec<f32>) -> u32 {
        let mut removed = 0;
        if self.held > 0 {
            if self.held == INSERT_FRAMES && permit == Permit::Due {
                removed = INSERT_FRAMES;
                // An insertion that was thought to be hidden turned up.
                self.owed = self.owed.saturating_sub(INSERT_FRAMES);
            } else {
                push_zeros(out, self.held);
            }
            self.held = 0;
        }
        self.passing = false;
        self.heard = true;
        out.extend_from_slice(frames.as_flattened());
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `stream` (mono values, played on both channels) in packets of
    /// `packet` frames; returns the output and the frames removed.
    fn run(
        gate: &mut InsertionGate,
        stream: &[f32],
        packet: usize,
        permit: Permit,
    ) -> (Vec<f32>, u32) {
        let mut out = Vec::new();
        let mut removed = 0;
        let mut scratch = Vec::new();
        for chunk in stream.chunks(packet) {
            let stereo: Vec<f32> = chunk.iter().flat_map(|&v| [v, v]).collect();
            removed += gate.filter(PacketData::Samples(&stereo), permit, &mut scratch);
            out.extend(scratch.iter().step_by(2));
        }
        (out, removed)
    }

    /// `n` frames of a ramp that is never zero, continuing from `from`.
    #[expect(clippy::cast_precision_loss, reason = "values below 1000")]
    fn audio(from: usize, n: usize) -> Vec<f32> {
        (from..from + n)
            .map(|i| 0.001 + (i % 1000) as f32 * 1e-4)
            .collect()
    }

    fn with_zeros(before: usize, zeros: usize, after: usize) -> Vec<f32> {
        let mut s = audio(0, before);
        s.extend(std::iter::repeat_n(0.0, zeros));
        s.extend(audio(before, after));
        s
    }

    #[test]
    fn an_inserted_run_is_removed_and_the_audio_joins_up() {
        // As measured: 1440 zeros starting 64 frames into a packet.
        let stream = with_zeros(480 * 5 + 64, 1_440, 480 * 6 - 64);
        let mut gate = InsertionGate::default();
        let (out, removed) = run(&mut gate, &stream, 480, Permit::Due);
        assert_eq!(removed, 1_440);
        assert_eq!(out, audio(0, 480 * 11));
        assert_eq!(gate.held(), 0);
    }

    #[test]
    fn the_run_may_start_anywhere_and_packets_may_be_any_size() {
        for offset in [0usize, 1, 64, 479] {
            for packet in [480usize, 441, 96, 2_000] {
                let stream = with_zeros(960 + offset, 1_440, 3_000);
                let mut gate = InsertionGate::default();
                let (out, removed) = run(&mut gate, &stream, packet, Permit::Due);
                assert_eq!(removed, 1_440, "offset {offset} packet {packet}");
                assert_eq!(out, audio(0, 960 + offset + 3_000));
            }
        }
    }

    #[test]
    fn silence_of_any_other_length_is_left_alone() {
        for zeros in [1usize, 96, 480, 1_439, 1_441, 1_920, 2_880, 48_000] {
            let stream = with_zeros(1_000, zeros, 5_000);
            let mut gate = InsertionGate::default();
            let (out, removed) = run(&mut gate, &stream, 480, Permit::Due);
            assert_eq!(removed, 0, "{zeros} zeros");
            assert_eq!(out, stream, "{zeros} zeros");
        }
    }

    #[test]
    fn nothing_is_removed_when_no_insertion_is_due() {
        let stream = with_zeros(1_000, 1_440, 5_000);
        let mut gate = InsertionGate::default();
        let (out, removed) = run(&mut gate, &stream, 480, Permit::NotDue);
        assert_eq!(removed, 0);
        assert_eq!(out, stream);
    }

    #[test]
    fn a_stream_that_starts_silent_passes_through() {
        // 1440 zeros before the first sound are not "between audio".
        let mut stream = vec![0.0; 1_440];
        stream.extend(audio(0, 2_000));
        let mut gate = InsertionGate::default();
        let (out, removed) = run(&mut gate, &stream, 480, Permit::Due);
        assert_eq!(removed, 0);
        assert_eq!(out, stream);
    }

    #[test]
    fn silent_packets_count_as_zeros() {
        let mut gate = InsertionGate::default();
        let mut scratch = Vec::new();
        let a: Vec<f32> = audio(0, 480).iter().flat_map(|&v| [v, v]).collect();
        let mut out = Vec::new();
        let mut removed = 0;
        removed += gate.filter(PacketData::Samples(&a), Permit::Due, &mut scratch);
        out.extend_from_slice(&scratch);
        for _ in 0..3 {
            removed += gate.filter(PacketData::Silence(480), Permit::Due, &mut scratch);
            out.extend_from_slice(&scratch);
        }
        assert_eq!(gate.held(), 1_440);
        removed += gate.filter(PacketData::Samples(&a), Permit::Due, &mut scratch);
        out.extend_from_slice(&scratch);
        assert_eq!(removed, 1_440);
        assert_eq!(out.len(), 2 * 960);
    }

    #[test]
    fn owed_frames_come_out_of_long_silence_only() {
        // A hidden insertion: 1440 frames are dropped from the next
        // silence that is longer than an insertion, and from nothing else.
        let mut stream = audio(0, 1_000);
        stream.extend(std::iter::repeat_n(0.0, 700)); // short pause: kept
        stream.extend(audio(1_000, 1_000));
        stream.extend(std::iter::repeat_n(0.0, 5_000)); // long: 1440 go
        stream.extend(audio(2_000, 1_000));
        let mut gate = InsertionGate::default();
        gate.owe(INSERT_FRAMES);
        let (out, removed) = run(&mut gate, &stream, 480, Permit::NotDue);
        assert_eq!(removed, 1_440);
        assert_eq!(gate.owed(), 0);
        let mut expected = audio(0, 1_000);
        expected.extend(std::iter::repeat_n(0.0, 700));
        expected.extend(audio(1_000, 1_000));
        expected.extend(std::iter::repeat_n(0.0, 5_000 - 1_440));
        expected.extend(audio(2_000, 1_000));
        assert_eq!(out, expected);
    }

    #[test]
    fn owed_frames_are_dropped_at_once_inside_silence() {
        let mut gate = InsertionGate::default();
        let mut stream = audio(0, 500);
        stream.extend(std::iter::repeat_n(0.0, 4_000));
        let (out, _) = run(&mut gate, &stream, 480, Permit::NotDue);
        // The run is known to be long once it passes 1440 frames; what
        // came after the last full packet is still withheld.
        assert_eq!(out.len() + usize::try_from(gate.held()).unwrap(), 4_500);
        gate.owe(INSERT_FRAMES);
        let (out, removed) = run(&mut gate, &vec![0.0; 4_800], 480, Permit::NotDue);
        assert_eq!(removed, 1_440);
        assert_eq!(out.len(), 4_800 - 1_440);
    }

    #[test]
    fn take_held_returns_what_was_withheld() {
        let mut gate = InsertionGate::default();
        let stream = with_zeros(480, 200, 0);
        let (out, _) = run(&mut gate, &stream, 480, Permit::Due);
        assert_eq!(out.len(), 480);
        assert_eq!(gate.take_held(), 200);
        assert_eq!(gate.held(), 0);
    }
}
