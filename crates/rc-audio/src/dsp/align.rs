//! Places one capture stream on the pipeline timeline.
//!
//! Every capture packet carries the timeline position of its first frame
//! (derived from its QPC timestamp). The aligner turns the packet stream into
//! frames written at absolute timeline positions in a [`TimelineRing`]:
//!
//! * **Start / gaps.** The first packet, and any packet whose timestamp is
//!   more than `resync_threshold` away from where the running stream predicts
//!   it, or that is flagged as a discontinuity, re-anchors the stream at its
//!   own timestamp. Positions skipped over are never written, so the mixer
//!   reads them as silence of exactly the right length.
//! * **Drift.** Between re-anchors the stream is continuous, and the small
//!   difference between the device clock and QPC is removed by a PI
//!   controller that steers a [`Resampler`] ratio within
//!   `±max_correction_ppm`. At the default 500 ppm limit the pitch change is
//!   under 0.9 cents (the audibility threshold is about 5 cents) and the
//!   ratio moves smoothly, so the correction is inaudible; sample
//!   insertion/deletion would instead put a phase step into every tone at
//!   each correction.

use super::resample::{HALF, Resampler};
use super::ring::TimelineRing;

/// Tuning of the aligner. The defaults are what the pipeline uses.
#[derive(Debug, Clone, Copy)]
pub struct AlignerConfig {
    /// Frames per second of the timeline.
    pub sample_rate: f64,
    /// Timestamp error, in frames, beyond which the stream is re-anchored
    /// instead of slewed. Measured: endpoint-loopback timestamps jitter by
    /// about 0.15 ms and process-loopback ones not at all, while lost data
    /// shows up as a timestamp jump of the lost time (10 to 130 ms seen).
    /// Those jumps must become gaps immediately, so the default is 1 ms.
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
        Self {
            sample_rate: 48_000.0,
            resync_threshold: 48.0,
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

/// Whether the capture flagged a break before this packet.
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
    /// Frames re-written by backward re-anchors.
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
}

/// Length of the fades at segment boundaries: 2 ms. A segment starts or
/// ends where the capture lost data; fading the edges turns the hard step
/// into an inaudible 2 ms ramp.
pub const EDGE_FADE_FRAMES: u32 = 96;

/// See the module documentation.
#[derive(Debug)]
pub struct SourceAligner {
    cfg: AlignerConfig,
    resampler: Resampler,
    lock: Option<Lock>,
    /// Integral term, ppm. Survives re-anchors: it is a property of the
    /// device clock, not of the current segment.
    integral: f64,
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
            stats: AlignStats::default(),
        }
    }

    /// Takes over the learned clock drift (integral term) of `other`, so a
    /// restarted capture of the same device starts out corrected.
    pub fn inherit_drift(&mut self, other: &SourceAligner) {
        self.integral = other.integral;
        self.stats.correction_ppm =
            (-self.integral).clamp(-self.cfg.max_correction_ppm, self.cfg.max_correction_ppm);
    }

    #[must_use]
    pub fn stats(&self) -> AlignStats {
        self.stats
    }

    /// Timeline position one past the last frame written, if anchored.
    #[must_use]
    pub fn write_pos(&self) -> Option<i64> {
        self.lock.as_ref().map(|l| l.next_out)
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
        let frames = data.frames();
        self.stats.packets += 1;
        self.stats.input_frames += u64::try_from(frames).unwrap_or(0);

        let step = self.step();
        let predicted = self.lock.as_ref().map(|l| {
            i64_to_f64(l.next_out) + (to_f64(l.pushed) - self.resampler.next_input_pos()) / step
        });
        match predicted {
            Some(pred)
                if continuity == Continuity::Continuous
                    && (t0 - pred).abs() <= self.cfg.resync_threshold =>
            {
                self.track(t0 - pred, frames);
            }
            Some(pred) => {
                self.flush(ring);
                self.fade_out_tail(ring);
                let err = t0 - pred;
                if err > 0.0 {
                    self.stats.gap_frames += f64_to_u64(err);
                } else {
                    self.stats.overlap_frames += f64_to_u64(-err);
                }
                self.anchor(t0);
            }
            None => self.anchor(t0),
        }

        match data {
            PacketData::Samples(s) => self.resampler.push_interleaved(s),
            PacketData::Silence(n) => self.resampler.push_silence(n),
        }
        self.emit(ring);
        if let Some(l) = self.lock.as_mut() {
            l.pushed += u64::try_from(frames).unwrap_or(0);
            let span = t0 - l.anchor_t;
            if span > 0.0 {
                // Frames before this packet over the time they took.
                let before = to_f64(l.pushed) - to_f64(u64::try_from(frames).unwrap_or(0));
                self.stats.measured_rate_ppm = (before / span - 1.0) * 1e6;
            }
        }
    }

    fn track(&mut self, err: f64, frames: usize) {
        let dt = to_f64(u64::try_from(frames).unwrap_or(0)) / self.cfg.sample_rate;
        let alpha = (dt / self.cfg.filter_seconds).min(1.0);
        let Some(l) = self.lock.as_mut() else {
            return;
        };
        l.err_filt += alpha * (err - l.err_filt);
        let max = self.cfg.max_correction_ppm;
        self.integral = (self.integral + self.cfg.ki * l.err_filt * dt).clamp(-max, max);
        // Positive error: the packet belongs later than we would put it, so
        // slow down (consume less input per output frame).
        self.stats.correction_ppm = (-(self.cfg.kp * l.err_filt + self.integral)).clamp(-max, max);
        self.stats.last_error = err;
        self.stats.filtered_error = l.err_filt;
    }

    fn anchor(&mut self, t0: f64) {
        self.stats.resyncs += 1;
        self.resampler.reset();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "timeline positions are far inside i64 range"
        )]
        let next_out = t0.round() as i64;
        self.lock = Some(Lock {
            next_out,
            pushed: 0,
            anchor_t: t0,
            err_filt: 0.0,
            emitted: 0,
        });
        self.stats.correction_ppm =
            (-self.integral).clamp(-self.cfg.max_correction_ppm, self.cfg.max_correction_ppm);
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
        self.resampler.process(step, |f| {
            let f = if emitted < EDGE_FADE_FRAMES {
                let g = edge_gain(emitted);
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

    /// Fades out the last frames of the segment that just ended. They are
    /// still ahead of the mixer, which runs well behind real time.
    fn fade_out_tail(&self, ring: &mut TimelineRing) {
        let Some(l) = self.lock.as_ref() else {
            return;
        };
        for i in 0..EDGE_FADE_FRAMES {
            let pos = l.next_out - 1 - i64::from(i);
            if let Some(f) = ring.read(pos) {
                let g = edge_gain(i);
                ring.write(pos, [f[0] * g, f[1] * g]);
            }
        }
    }
}

/// Gain of the `i`-th frame from a segment edge (0 at the edge).
fn edge_gain(i: u32) -> f32 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "i is below EDGE_FADE_FRAMES (96), exact in f32"
    )]
    let g = i as f32 / EDGE_FADE_FRAMES as f32;
    g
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
mod tests {
    use super::*;

    /// Simulates a device whose clock runs `drift_ppm` fast relative to QPC,
    /// delivering 480-frame packets stamped with `jitter`-frame noise.
    /// Returns the aligner and the ring after `seconds`.
    fn simulate(
        cfg: AlignerConfig,
        drift_ppm: f64,
        seconds: u32,
        jitter: f64,
    ) -> (SourceAligner, TimelineRing, Vec<f64>) {
        let mut a = SourceAligner::new(cfg);
        let mut ring = TimelineRing::new(16);
        let packet = vec![0.25f32; 960];
        let mut errors = Vec::new();
        let packets = seconds * 100;
        let mut seed = 12345u32;
        for p in 0..packets {
            let device_frame = f64::from(p) * 480.0;
            let t0 = 1000.0 + device_frame / (1.0 + drift_ppm * 1e-6);
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (f64::from(seed >> 16) / 32768.0 - 1.0) * jitter;
            a.push(
                t0 + noise,
                PacketData::Samples(&packet),
                Continuity::Continuous,
                &mut ring,
            );
            errors.push(a.stats().filtered_error);
        }
        (a, ring, errors)
    }

    #[test]
    fn first_packet_anchors_at_its_timestamp() {
        let mut a = SourceAligner::new(AlignerConfig::default());
        let mut ring = TimelineRing::new(12);
        let data = [0.5f32; 960];
        a.push(
            100.4,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        assert_eq!(ring.read(99), None);
        assert!(ring.read(100).is_some());
        // Look-ahead holds back HALF frames.
        assert_eq!(
            a.write_pos(),
            Some(100 + 480 - i64::try_from(HALF).unwrap())
        );
    }

    #[test]
    fn converges_on_device_drift_and_stays_aligned() {
        for drift in [-120.0, -30.0, 0.0, 45.0, 150.0] {
            let (a, _, errors) = simulate(AlignerConfig::default(), drift, 120, 0.0);
            let st = a.stats();
            assert_eq!(st.resyncs, 1, "drift {drift}: unexpected re-anchor");
            assert!(
                (st.correction_ppm - drift).abs() < 2.0,
                "drift {drift}: correction {}",
                st.correction_ppm
            );
            // After settling the filtered error is well under a millisecond.
            let worst_late = errors[6000..].iter().fold(0.0f64, |m, e| m.max(e.abs()));
            assert!(worst_late < 2.0, "drift {drift}: late error {worst_late}");
            let worst = errors.iter().fold(0.0f64, |m, e| m.max(e.abs()));
            assert!(worst < 48.0, "drift {drift}: transient error {worst}");
        }
    }

    #[test]
    fn jitter_barely_moves_the_ratio() {
        // ±2 ms of timestamp noise (not seen on process loopback, whose
        // timestamps are exact, but the controller must tolerate it).
        let cfg = AlignerConfig {
            resync_threshold: 960.0,
            ..AlignerConfig::default()
        };
        let (a, _, _) = simulate(cfg, 40.0, 120, 96.0);
        let st = a.stats();
        assert_eq!(st.resyncs, 1);
        assert!(
            (st.correction_ppm - 40.0).abs() < 25.0,
            "{}",
            st.correction_ppm
        );
    }

    #[test]
    fn gap_is_filled_with_exact_silence_length() {
        let mut a = SourceAligner::new(AlignerConfig::default());
        let mut ring = TimelineRing::new(16);
        let data = [0.5f32; 960];
        a.push(
            0.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        a.push(
            480.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        // Source stalls for 100 ms, then resumes.
        a.push(
            960.0 + 4800.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        let st = a.stats();
        assert_eq!(st.resyncs, 2);
        assert_eq!(st.gap_frames, 4800);
        // Everything before the stall was flushed out.
        assert!(ring.read(959).is_some());
        assert_eq!(ring.read(960), None);
        assert_eq!(ring.read(960 + 4799), None);
        assert!(ring.read(960 + 4800).is_some());
        assert!((ring.read(960 + 4800 + 100).unwrap()[0] - 0.5).abs() < 1e-3);
        // Both edges of the gap are faded.
        assert!(ring.read(959).unwrap()[0].abs() < 0.01);
        assert!(ring.read(960 + 4800).unwrap()[0].abs() < 0.01);
        assert!((ring.read(960 - 48).unwrap()[0] - 0.25).abs() < 0.01);
    }

    #[test]
    fn small_timestamp_jump_becomes_a_gap_at_once() {
        // Measured engine behaviour: timestamps jump forward by the lost
        // time (here 13 ms) without a discontinuity flag.
        let mut a = SourceAligner::new(AlignerConfig::default());
        let mut ring = TimelineRing::new(16);
        let data = [0.5f32; 960];
        for i in 0..10u32 {
            a.push(
                f64::from(i) * 480.0,
                PacketData::Samples(&data),
                Continuity::Continuous,
                &mut ring,
            );
        }
        a.push(
            4800.0 + 624.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        let st = a.stats();
        assert_eq!(st.resyncs, 2);
        assert_eq!(st.gap_frames, 624);
        assert!(ring.read(4799).is_some());
        assert_eq!(ring.read(4800), None);
        assert!(ring.read(5424).is_some());
    }

    #[test]
    fn discontinuity_flag_reanchors() {
        let mut a = SourceAligner::new(AlignerConfig::default());
        let mut ring = TimelineRing::new(16);
        let data = [0.5f32; 960];
        a.push(
            0.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
        a.push(
            500.0,
            PacketData::Samples(&data),
            Continuity::Discontinuity,
            &mut ring,
        );
        assert_eq!(a.stats().resyncs, 2);
        assert_eq!(a.stats().gap_frames, 20);
    }

    #[test]
    fn silence_packets_write_zeros() {
        let mut a = SourceAligner::new(AlignerConfig::default());
        let mut ring = TimelineRing::new(12);
        a.push(
            0.0,
            PacketData::Silence(480),
            Continuity::Continuous,
            &mut ring,
        );
        assert_eq!(ring.read(10), Some([0.0, 0.0]));
    }
}
