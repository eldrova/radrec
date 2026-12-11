//! Places one capture stream on the pipeline timeline.
//!
//! Every capture packet carries the timeline position of its first frame
//! (derived from its QPC timestamp). The aligner turns the packet stream into
//! frames written at absolute timeline positions in a [`TimelineRing`].
//!
//! The rule that shapes everything here: **timing is never corrected by
//! cutting or repeating audible audio.** A few milliseconds of offset cannot
//! be heard; a splice in the middle of a sound can.
//!
//! * **Drift and timestamp steps.** While the stream is continuous, the
//!   difference between where the timestamps say the audio belongs and
//!   where it is being written is removed by a PI controller that steers a
//!   [`Resampler`] ratio within `±max_correction_ppm`. At the default
//!   500 ppm limit the pitch change is under 0.9 cents (the audibility
//!   threshold is about 5 cents) and the ratio moves smoothly, so the
//!   correction is inaudible. This covers clock drift and also steps in the
//!   timestamps themselves: on this machine the endpoint's timestamps step
//!   back 1.00 ms about every 210 s while its device position stays
//!   continuous, which is a correction of the timestamps, not lost audio.
//! * **Real discontinuities.** The caller says when the capture really lost
//!   data ([`Continuity::Discontinuity`]: the engine's flag, a jump of the
//!   device position, a jump of synthetic timestamps). The stream is then
//!   re-anchored at the packet's timestamp. Positions skipped over are
//!   never written, so the mixer reads them as silence of exactly the right
//!   length, with a 2 ms fade on each side. If the new position lies
//!   *before* the end of what was written, the new audio is crossfaded into
//!   the old over up to 10 ms instead of cutting it off.
//! * **Timestamps that cannot be right.** An error beyond
//!   `resync_threshold` with no sign of a discontinuity would take too long
//!   to slew, so it re-anchors in the same clean way.
//! * **Following another stream.** Process-loopback timestamps carry no
//!   clock information (they advance at exactly the nominal rate), but the
//!   frames are the same ones the endpoint plays. Such a stream is given the
//!   ratio of the endpoint's aligner ([`SourceAligner::set_external_rate`])
//!   and is then placed purely by counting frames from its anchor.

use super::resample::{HALF, Resampler};
use super::ring::TimelineRing;

/// Tuning of the aligner. The defaults are what the pipeline uses.
#[derive(Debug, Clone, Copy)]
pub struct AlignerConfig {
    /// Frames per second of the timeline.
    pub sample_rate: f64,
    /// Timestamp error, in frames, beyond which a stream that shows no
    /// discontinuity is re-anchored instead of slewed. Measured on this
    /// machine: endpoint timestamps jitter by about 0.15 ms, occasionally
    /// 0.75 ms, and step by 1.00 ms every few minutes, all with continuous
    /// audio, so all of that must be slewed. The default is 10 ms, which
    /// the controller would need 20 s to remove at its rate limit.
    pub resync_threshold: f64,
    /// Time constant of the error low-pass filter, in seconds.
    pub filter_seconds: f64,
    /// Proportional gain: ppm of correction per frame of filtered error.
    pub kp: f64,
    /// Integral gain: ppm per frame of filtered error per second.
    pub ki: f64,
    /// Hard limit on the correction, in ppm.
    pub max_correction_ppm: f64,
}

impl Default for AlignerConfig {
    fn default() -> Self {
        // Closed loop: s^2 + 0.048*kp*s + 0.048*ki = 0 (0.048 = frames per
        // second per ppm at 48 kHz). kp = 4, ki = 0.2 gives a natural
        // frequency near 0.1 rad/s with damping about 1: a 10 s settling
        // time, slow enough that timestamp jitter barely moves the ratio.
        // A 1 ms timestamp step asks for at most 4 * 48 = 192 ppm.
        Self {
            sample_rate: 48_000.0,
            resync_threshold: 480.0,
            filter_seconds: 1.0,
            kp: 4.0,
            ki: 0.2,
            max_correction_ppm: 500.0,
        }
    }
}

/// Input to [`SourceAligner::push`]: one capture packet.
#[derive(Debug, Clone, Copy)]
pub enum PacketData<'a> {
    /// Interleaved stereo float samples.
    Samples(&'a [f32]),
    /// This many frames of silence (the capture flagged the packet silent).
    Silence(usize),
}

impl PacketData<'_> {
    #[must_use]
    pub fn frames(&self) -> usize {
        match self {
            PacketData::Samples(s) => s.len() / 2,
            PacketData::Silence(n) => *n,
        }
    }
}

/// Whether the capture lost data before this packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuity {
    Continuous,
    Discontinuity,
}

/// Counters describing one source's alignment, for diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AlignStats {
    pub packets: u64,
    pub input_frames: u64,
    /// Times the stream was re-anchored (including the first packet).
    pub resyncs: u64,
    /// Frames of silence inserted by forward re-anchors.
    pub gap_frames: u64,
    /// Frames re-written by backward re-anchors (crossfaded splices).
    pub overlap_frames: u64,
    /// Last raw timestamp error, frames (positive: packet later than
    /// predicted).
    pub last_error: f64,
    /// Low-pass filtered timestamp error, frames.
    pub filtered_error: f64,
    /// Correction currently applied, ppm (positive: the stream is being
    /// sped up, i.e. the device clock runs fast relative to QPC).
    pub correction_ppm: f64,
    /// Device clock rate relative to QPC since the last re-anchor, in ppm,
    /// measured as input frames against timestamp span.
    pub measured_rate_ppm: f64,
    /// Timeline position one past the last frame written.
    pub write_pos: i64,
}

#[derive(Debug)]
struct Lock {
    /// Timeline position of the next output frame.
    next_out: i64,
    /// Input frames pushed since the anchor.
    pushed: u64,
    anchor_t: f64,
    err_filt: f64,
    /// Output frames since the anchor (for the fade-in).
    emitted: u32,
    /// Length of the crossfade into audio already in the ring, if the
    /// segment started inside it; 0 for a plain fade-in.
    blend: u32,
}

/// Length of the fades at segment boundaries: 2 ms. A segment starts or
/// ends where the capture lost data; fading the edges turns the hard step
/// into an inaudible 2 ms ramp.
pub const EDGE_FADE_FRAMES: u32 = 96;

/// Longest crossfade of a segment that starts inside audio already
/// written: 10 ms.
pub const SPLICE_FADE_FRAMES: u32 = 480;

/// See the module documentation.
#[derive(Debug)]
pub struct SourceAligner {
    cfg: AlignerConfig,
    resampler: Resampler,
    lock: Option<Lock>,
    /// Integral term, ppm. Survives re-anchors: it is a property of the
    /// device clock, not of the current segment.
    integral: f64,
    /// Correction dictated from outside, ppm; the controller is idle.
    external_ppm: Option<f64>,
    stats: AlignStats,
}

fn to_f64(v: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "frame counts stay far below 2^52"
    )]
    let f = v as f64;
    f
}

impl SourceAligner {
    #[must_use]
    pub fn new(cfg: AlignerConfig) -> Self {
        Self {
            cfg,
            resampler: Resampler::new(),
            lock: None,
            integral: 0.0,
            external_ppm: None,
            stats: AlignStats::default(),
        }
    }

    /// Takes over the learned clock drift (integral term) of `other`, so a
    /// restarted capture of the same device starts out corrected.
    pub fn inherit_drift(&mut self, other: &SourceAligner) {
        self.integral = other.integral;
        self.external_ppm = other.external_ppm;
        self.stats.correction_ppm = self.resting_ppm();
    }

    /// Makes the stream follow a correction decided elsewhere (the ratio of
    /// the stream whose clock it shares) instead of its own timestamps, or
    /// returns it to its own controller with `None`. While following, a
    /// continuous packet is appended where the previous one ended whatever
    /// its timestamp says; timestamps only place the anchor and the far
    /// side of a discontinuity.
    pub fn set_external_rate(&mut self, ppm: Option<f64>) {
        let max = self.cfg.max_correction_ppm;
        self.external_ppm = ppm.map(|p| p.clamp(-max, max));
        if let Some(p) = self.external_ppm {
            self.stats.correction_ppm = p;
        }
    }

    #[must_use]
    pub fn stats(&self) -> AlignStats {
        self.stats
    }

    /// The learned clock drift: the correction the controller rests at
    /// when the timestamp error is zero, in ppm. Unlike
    /// [`AlignStats::correction_ppm`] it does not contain the transient
    /// part that removes a momentary error.
    #[must_use]
    pub fn drift_ppm(&self) -> f64 {
        self.resting_ppm()
    }

    /// Timeline position one past the last frame written, if anchored.
    #[must_use]
    pub fn write_pos(&self) -> Option<i64> {
        self.lock.as_ref().map(|l| l.next_out)
    }

    /// Timeline position (fractional) at which the first frame of the next
    /// packet will be written if the stream continues, if anchored.
    #[must_use]
    pub fn predicted_pos(&self) -> Option<f64> {
        let step = self.step();
        self.lock.as_ref().map(|l| {
            i64_to_f64(l.next_out) + (to_f64(l.pushed) - self.resampler.next_input_pos()) / step
        })
    }

    fn resting_ppm(&self) -> f64 {
        let max = self.cfg.max_correction_ppm;
        self.external_ppm.unwrap_or(-self.integral).clamp(-max, max)
    }

    fn step(&self) -> f64 {
        1.0 + self.stats.correction_ppm * 1e-6
    }

    /// Feeds one packet whose first frame belongs at timeline position `t0`
    /// (fractional frames since the epoch).
    pub fn push(
        &mut self,
        t0: f64,
        data: PacketData<'_>,
        continuity: Continuity,
        ring: &mut TimelineRing,
    ) {
        let predicted = self.predicted_pos();
        match predicted {
            Some(pred)
                if continuity == Continuity::Continuous
                    && (self.external_ppm.is_some()
                        || (t0 - pred).abs() <= self.cfg.resync_threshold) =>
            {
                self.track(t0 - pred, data.frames());
            }
            Some(pred) => self.reanchor(t0, pred, ring),
            None => self.anchor(t0, 0),
        }
        self.append(t0, data, ring);
    }

    /// Ends the stream: what is still in the resampler's look-ahead is
    /// written, the last 2 ms fade out, and the next packet anchors a new
    /// stream wherever its timestamp says, with no relation to this one.
    /// The learned clock drift is kept. For a capture that is replaced by
    /// one of something else (another process).
    pub fn end_segment(&mut self, ring: &mut TimelineRing) {
        if self.lock.is_some() {
            self.flush(ring);
            if let Some(end) = self.write_pos() {
                Self::fade_out_before(end, ring);
            }
        }
        self.lock = None;
        self.resampler.reset();
    }

    /// Feeds one packet whose timestamp is unusable (the capture flagged it
    /// as wrong): it is appended where the previous packet ended and the
    /// controller does not see it. Returns false, writing nothing, if the
    /// stream has no anchor yet.
    pub fn push_untimed(&mut self, data: PacketData<'_>, ring: &mut TimelineRing) -> bool {
        let Some(pred) = self.predicted_pos() else {
            return false;
        };
        self.append(pred, data, ring);
        true
    }

    fn append(&mut self, t0: f64, data: PacketData<'_>, ring: &mut TimelineRing) {
        let frames = data.frames();
        self.stats.packets += 1;
        self.stats.input_frames += u64::try_from(frames).unwrap_or(0);
        match data {
            PacketData::Samples(s) => self.resampler.push_interleaved(s),
            PacketData::Silence(n) => self.resampler.push_silence(n),
        }
        self.emit(ring);
        if let Some(l) = self.lock.as_mut() {
            let span = t0 - l.anchor_t;
            if span > 0.0 {
                // Frames before this packet over the time they took.
                self.stats.measured_rate_ppm = (to_f64(l.pushed) / span - 1.0) * 1e6;
            }
            l.pushed += u64::try_from(frames).unwrap_or(0);
        }
    }

    fn track(&mut self, err: f64, frames: usize) {
        let dt = to_f64(u64::try_from(frames).unwrap_or(0)) / self.cfg.sample_rate;
        let alpha = (dt / self.cfg.filter_seconds).min(1.0);
        let Some(l) = self.lock.as_mut() else {
            return;
        };
        self.stats.last_error = err;
        if let Some(ppm) = self.external_ppm {
            // Following: the timestamps are not a clock. Keep the error
            // for diagnostics only.
            l.err_filt += alpha * (err - l.err_filt);
            self.stats.filtered_error = l.err_filt;
            self.stats.correction_ppm = ppm;
            return;
        }
        l.err_filt += alpha * (err - l.err_filt);
        let max = self.cfg.max_correction_ppm;
        self.integral = (self.integral + self.cfg.ki * l.err_filt * dt).clamp(-max, max);
        // Positive error: the packet belongs later than we would put it, so
        // slow down (consume less input per output frame).
        self.stats.correction_ppm = (-(self.cfg.kp * l.err_filt + self.integral)).clamp(-max, max);
        self.stats.filtered_error = l.err_filt;
    }

    /// Ends the current segment and starts a new one at `t0`; `pred` is
    /// where the stream would have continued.
    fn reanchor(&mut self, t0: f64, pred: f64, ring: &mut TimelineRing) {
        self.flush(ring);
        let err = t0 - pred;
        let old_end = self.lock.as_ref().map_or(0, |l| l.next_out);
        let new_start = round_i64(t0);
        if new_start < old_end {
            let overlap = u32::try_from(old_end - new_start).unwrap_or(u32::MAX);
            self.stats.overlap_frames += f64_to_u64(-err);
            if overlap >= EDGE_FADE_FRAMES {
                // The new segment starts inside audio already written:
                // blend into it rather than cutting it off at full level.
                self.anchor(t0, overlap.min(SPLICE_FADE_FRAMES));
            } else {
                // Too little overlap for a crossfade: end the old audio
                // where the new begins, with the same fades as a gap.
                for pos in new_start..old_end {
                    ring.write(pos, [0.0; 2]);
                }
                Self::fade_out_before(new_start, ring);
                self.anchor(t0, 0);
            }
        } else {
            Self::fade_out_before(old_end, ring);
            self.stats.gap_frames += f64_to_u64(err);
            self.anchor(t0, 0);
        }
    }

    fn anchor(&mut self, t0: f64, blend: u32) {
        self.stats.resyncs += 1;
        self.resampler.reset();
        let next_out = round_i64(t0);
        self.lock = Some(Lock {
            next_out,
            pushed: 0,
            anchor_t: t0,
            err_filt: 0.0,
            emitted: 0,
            blend,
        });
        self.stats.correction_ppm = self.resting_ppm();
        self.stats.last_error = 0.0;
        self.stats.filtered_error = 0.0;
        self.stats.write_pos = next_out;
    }

    /// Pushes the look-ahead's worth of silence so the tail of the current
    /// segment reaches the ring before a re-anchor.
    fn flush(&mut self, ring: &mut TimelineRing) {
        self.resampler.push_silence(HALF);
        self.emit(ring);
    }

    fn emit(&mut self, ring: &mut TimelineRing) {
        let step = self.step();
        let Some(l) = self.lock.as_mut() else {
            return;
        };
        let mut pos = l.next_out;
        let mut emitted = l.emitted;
        let blend = l.blend;
        self.resampler.process(step, |f| {
            let f = if emitted < blend {
                // Crossfade from what is already there (silence if
                // nothing is) to the new segment.
                let g = ramp_gain(emitted + 1, blend + 1);
                let old = ring.read(pos).unwrap_or([0.0; 2]);
                [old[0] * (1.0 - g) + f[0] * g, old[1] * (1.0 - g) + f[1] * g]
            } else if blend == 0 && emitted < EDGE_FADE_FRAMES {
                let g = ramp_gain(emitted, EDGE_FADE_FRAMES);
                [f[0] * g, f[1] * g]
            } else {
                f
            };
            ring.write(pos, f);
            pos += 1;
            emitted = emitted.saturating_add(1);
        });
        l.next_out = pos;
        l.emitted = emitted;
        self.stats.write_pos = pos;
    }

    /// Fades out the frames before `end`, where a segment stops. They are
    /// still ahead of the mixer, which runs well behind real time.
    fn fade_out_before(end: i64, ring: &mut TimelineRing) {
        for i in 0..EDGE_FADE_FRAMES {
            let pos = end - 1 - i64::from(i);
            if let Some(f) = ring.read(pos) {
                let g = ramp_gain(i, EDGE_FADE_FRAMES);
                ring.write(pos, [f[0] * g, f[1] * g]);
            }
        }
    }
}

/// `i / len` as a gain.
fn ramp_gain(i: u32, len: u32) -> f32 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "fade lengths are a few hundred frames, exact in f32"
    )]
    let g = i as f32 / len.max(1) as f32;
    g
}

fn round_i64(v: f64) -> i64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "timeline positions are far inside i64 range"
    )]
    let i = v.round() as i64;
    i
}

fn i64_to_f64(v: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "timeline positions stay far below 2^52"
    )]
    let f = v as f64;
    f
}

fn f64_to_u64(v: f64) -> u64 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "callers pass non-negative frame counts well inside u64"
    )]
    let u = v.round().max(0.0) as u64;
    u
}

#[cfg(test)]
mod tests;
