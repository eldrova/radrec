//! Variable-ratio fractional resampler used for drift correction.
//!
//! The ratio stays within a few hundred ppm of 1, so this is really a
//! slowly moving fractional delay. It uses a 32-tap Kaiser-windowed sinc
//! with 256 sub-sample phases (linearly interpolated between phases). The
//! passband is flat to about 20 kHz, so the slowly sweeping fractional phase
//! never shows up as a tremolo on high frequencies (which a linear or cubic
//! interpolator would cause), and there is never a discontinuity.

use super::ring::Frame;

/// Half the kernel length. The output for input position `p` reads inputs
/// `floor(p) - HALF + 1 ..= floor(p) + HALF`.
pub const HALF: usize = 16;
const HALF_F64: f64 = 16.0;
const HALF_I64: i64 = 16;
const TAPS: usize = 2 * HALF;
const PHASES: usize = 256;
const PHASES_F64: f64 = 256.0;
/// Cutoff as a fraction of Nyquist.
const CUTOFF: f64 = 0.92;
const KAISER_BETA: f64 = 8.0;

/// Largest input backlog the resampler keeps before it must be drained.
/// Capture packets are about 480 frames; this leaves a lot of headroom.
const INITIAL_CAPACITY: usize = 16_384;

/// Streaming resampler. Feed input with [`Resampler::push`], pull output
/// with [`Resampler::process`].
#[derive(Debug)]
pub struct Resampler {
    /// `PHASES + 1` rows of `TAPS` coefficients.
    table: Box<[f32]>,
    buf: Vec<Frame>,
    /// Position of the next output within `buf`.
    phase: f64,
    /// Absolute input index of `buf[0]`. Inputs are numbered from 0 since
    /// the last [`Resampler::reset`]; the zero padding in front is negative.
    base: i64,
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..50u32 {
        let kf = f64::from(k);
        term *= (half / kf) * (half / kf);
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

fn kernel(x: f64) -> f64 {
    // x is the distance in input samples from the output position.
    let half = HALF_F64;
    if x.abs() >= half {
        return 0.0;
    }
    let arg = CUTOFF * x;
    let sinc = if arg.abs() < 1e-9 {
        1.0
    } else {
        (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg)
    };
    let r = x / half;
    let window = bessel_i0(KAISER_BETA * (1.0 - r * r).max(0.0).sqrt()) / bessel_i0(KAISER_BETA);
    CUTOFF * sinc * window
}

fn build_table() -> Box<[f32]> {
    let mut table = vec![0.0f32; (PHASES + 1) * TAPS];
    for (ph, row) in table.as_chunks_mut::<TAPS>().0.iter_mut().enumerate() {
        let frac = f64::from(u32::try_from(ph).unwrap_or(0)) / PHASES_F64;
        // Tap t multiplies input floor(p) - HALF + 1 + t; its distance from p
        // is frac + HALF - 1 - t.
        let mut coeffs = [0.0f64; TAPS];
        let mut sum = 0.0;
        for (t, c) in coeffs.iter_mut().enumerate() {
            let t = f64::from(u32::try_from(t).unwrap_or(0));
            *c = kernel(frac + HALF_F64 - 1.0 - t);
            sum += *c;
        }
        for (dst, c) in row.iter_mut().zip(coeffs) {
            // Normalise each phase to unity DC gain.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "filter coefficients are within [-1, 1]; f32 precision is the intent"
            )]
            {
                *dst = (c / sum) as f32;
            }
        }
    }
    table.into_boxed_slice()
}

impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Resampler {
    #[must_use]
    pub fn new() -> Self {
        let mut r = Self {
            table: build_table(),
            buf: Vec::with_capacity(INITIAL_CAPACITY),
            phase: 0.0,
            base: 0,
        };
        r.reset();
        r
    }

    /// Drops all buffered input. The next pushed frame becomes input 0, and
    /// the next output is taken exactly at input 0.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf.resize(HALF - 1, [0.0; 2]);
        self.base = -(HALF_I64 - 1);
        self.phase = HALF_F64 - 1.0;
    }

    /// Appends interleaved stereo input.
    pub fn push_interleaved(&mut self, input: &[f32]) {
        self.buf.extend(input.as_chunks::<2>().0.iter().copied());
    }

    /// Appends `frames` frames of silence.
    pub fn push_silence(&mut self, frames: usize) {
        self.buf.resize(self.buf.len() + frames, [0.0; 2]);
    }

    /// Absolute input position (inputs counted since the last reset) of the
    /// next output frame.
    #[must_use]
    pub fn next_input_pos(&self) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "input counts stay far below 2^52 (that is 3000 years at 48 kHz)"
        )]
        let base = self.base as f64;
        base + self.phase
    }

    /// Emits every output frame whose kernel is fully covered by buffered
    /// input, advancing the input position by `step` per output frame.
    /// Returns the number of frames emitted.
    pub fn process(&mut self, step: f64, mut out: impl FnMut(Frame)) -> usize {
        let mut produced = 0;
        loop {
            let floor = self.phase.floor();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "phase is never negative and is bounded by the buffer length"
            )]
            let centre = floor as usize;
            let Some(first) = (centre + 1).checked_sub(HALF) else {
                break;
            };
            if centre + HALF >= self.buf.len() {
                break;
            }
            let frac_pos = (self.phase - floor) * PHASES_F64;
            let ph_floor = frac_pos.floor();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "frac_pos is in [0, PHASES)"
            )]
            let ph = (ph_floor as usize).min(PHASES - 1);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "interpolation weight in [0, 1]"
            )]
            let w = (frac_pos - ph_floor) as f32;
            let (Some(row0), Some(row1), Some(input)) = (
                self.table.get(ph * TAPS..(ph + 1) * TAPS),
                self.table.get((ph + 1) * TAPS..(ph + 2) * TAPS),
                self.buf.get(first..first + TAPS),
            ) else {
                break;
            };
            let mut acc = [0.0f32; 2];
            for ((c0, c1), x) in row0.iter().zip(row1).zip(input) {
                let c = c0 + (c1 - c0) * w;
                acc[0] += c * x[0];
                acc[1] += c * x[1];
            }
            out(acc);
            produced += 1;
            self.phase += step;
        }
        self.compact();
        produced
    }

    /// Discards input no future output can need.
    fn compact(&mut self) {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "phase is never negative and is bounded by the buffer length"
        )]
        let centre = self.phase.floor() as usize;
        let Some(drop) = (centre + 1).checked_sub(HALF) else {
            return;
        };
        let drop = drop.min(self.buf.len());
        if drop == 0 {
            return;
        }
        self.buf.drain(..drop);
        self.phase -= f64::from(u32::try_from(drop).unwrap_or(0));
        self.base += i64::try_from(drop).unwrap_or(0);
    }

    /// Frames buffered but not yet fully consumed (diagnostics).
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(n: usize, freq: f64, phase0: f64) -> Vec<f32> {
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = f64::from(u32::try_from(i).unwrap()) / 48_000.0;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "test sine is within [-0.5, 0.5], f32 rounding is fine"
            )]
            let s = (0.5 * (2.0 * std::f64::consts::PI * freq * t + phase0).sin()) as f32;
            v.push(s);
            v.push(-s);
        }
        v
    }

    #[test]
    fn unity_step_is_a_transparent_delay_free_copy_at_low_frequency() {
        let mut r = Resampler::new();
        let input = sine(4800, 1000.0, 0.0);
        r.push_interleaved(&input);
        let mut out = Vec::new();
        r.process(1.0, |f| out.push(f));
        // HALF frames of look-ahead are held back.
        assert_eq!(out.len(), 4800 - HALF);
        for (i, f) in out.iter().enumerate().skip(64) {
            let x = input[2 * i];
            assert!((f[0] - x).abs() < 2e-3, "frame {i}: {} vs {}", f[0], x);
            assert!((f[1] + x).abs() < 2e-3);
        }
    }

    #[test]
    fn next_input_pos_tracks_step() {
        let mut r = Resampler::new();
        assert!((r.next_input_pos() - 0.0).abs() < 1e-12);
        r.push_silence(1000);
        let n = r.process(1.001, |_| {});
        let expected = f64::from(u32::try_from(n).unwrap()) * 1.001;
        assert!((r.next_input_pos() - expected).abs() < 1e-9);
        assert!(r.buffered() < 64);
    }

    #[test]
    fn fractional_shift_preserves_a_high_tone() {
        // Input at 15 kHz, read at half-sample offset: amplitude must stay
        // within 0.2 dB (a linear interpolator would lose ~6 dB here).
        let mut r = Resampler::new();
        r.reset();
        r.push_interleaved(&sine(9600, 15_000.0, 0.0));
        let mut out = Vec::new();
        r.process(1.0, |_| {});
        // Re-run from a half-sample start position.
        let mut r = Resampler::new();
        r.phase += 0.5;
        r.push_interleaved(&sine(9600, 15_000.0, 0.0));
        r.process(1.0, |f| out.push(f[0]));
        let peak = out[200..out.len() - 200]
            .iter()
            .fold(0.0f32, |m, x| m.max(x.abs()));
        let db = 20.0 * (peak / 0.5).log10();
        assert!(db.abs() < 0.2, "15 kHz at half-sample phase: {db} dB");
    }

    #[test]
    fn varying_ratio_has_no_discontinuity() {
        let mut r = Resampler::new();
        let input = sine(48_000, 440.0, 0.3);
        let mut out = Vec::new();
        for (i, chunk) in input.chunks(960).enumerate() {
            r.push_interleaved(chunk);
            let step = if i % 2 == 0 { 1.0005 } else { 0.9995 };
            r.process(step, |f| out.push(f[0]));
        }
        // Max slope of a 0.5 amplitude 440 Hz sine is 0.5*2*pi*440/48000.
        let max_slope = 0.5 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
        for w in out.windows(2).skip(64) {
            assert!((w[1] - w[0]).abs() < max_slope * 1.05);
        }
    }
}
