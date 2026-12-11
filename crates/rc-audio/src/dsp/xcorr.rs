//! Measures the time offset between the game stream and the system stream
//! by cross-correlation.
//!
//! The game's sound is also part of the system stream (endpoint loopback
//! hears everything), so correlating the two finds how far the game
//! capture's timestamps are off. Process-loopback timestamps start with an
//! offset that differs from one capture to the next (16 to 22 ms measured)
//! and then advance at the nominal rate, so this is the only way to place
//! the game stream on the timeline to sub-millisecond accuracy, which a
//! click-free crossfade between the two streams needs.
//!
//! The search is two-stage to stay cheap on the audio thread: a coarse
//! search on 4x decimated signals over the whole lag range, then a
//! full-rate search around the coarse peak with parabolic interpolation.
//! The decimation filter must really remove everything above the new
//! Nyquist frequency: with aliased content left in, the coarse correlation
//! collapses whenever the true lag is not a multiple of 4 (seen on this
//! machine with a plain 4-sample average).

/// Decimation factor of the coarse search.
const DECIM: usize = 4;
/// Half-width, in full-rate frames, of the fine search around the coarse
/// peak.
const FINE_RADIUS: usize = 6;
/// The best correlation peak must beat every other local peak by this
/// ratio. Periodic content (a held note, a test sine) correlates equally
/// well at every period and would otherwise give an arbitrary offset.
const MAX_SECOND_PEAK_RATIO: f32 = 0.7;

/// One offset measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LagEstimate {
    /// `system[p + lag] ~ game[p]`: the game stream is `lag` frames early
    /// relative to the system stream. Fractional.
    pub lag: f64,
    /// Normalised correlation at the peak (0..1).
    pub rho: f32,
    /// RMS of the game window.
    pub game_rms: f32,
}

/// Anti-alias filter length.
const AA_TAPS: usize = 33;

/// Reusable scratch buffers for [`LagEstimator::estimate`].
#[derive(Debug)]
pub struct LagEstimator {
    gd: Vec<f32>,
    sd: Vec<f32>,
    coarse: Vec<f32>,
    /// Hann-windowed sinc low-pass, cutoff 0.1 cycles/sample (4.8 kHz at
    /// 48 kHz; the decimated Nyquist is 6 kHz).
    aa: [f32; AA_TAPS],
}

impl Default for LagEstimator {
    fn default() -> Self {
        let mut aa = [0.0f32; AA_TAPS];
        let mid = 16.0f64;
        let mut sum = 0.0f64;
        let mut taps = [0.0f64; AA_TAPS];
        for (i, t) in taps.iter_mut().enumerate() {
            let x = f64::from(u32::try_from(i).unwrap_or(0)) - mid;
            let fc = 0.1;
            let sinc = if x == 0.0 {
                2.0 * fc
            } else {
                (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
            };
            let w = 0.5 + 0.5 * (std::f64::consts::PI * x / (mid + 1.0)).cos();
            *t = sinc * w;
            sum += *t;
        }
        for (a, t) in aa.iter_mut().zip(taps) {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "normalised taps are below 1.0 in magnitude; f32 precision suffices"
            )]
            {
                *a = (t / sum) as f32;
            }
        }
        Self {
            gd: Vec::new(),
            sd: Vec::new(),
            coarse: Vec::new(),
            aa,
        }
    }
}

/// Low-pass filters `x` and keeps every `DECIM`-th sample. Both signals go
/// through the same filter, so its delay cancels in the correlation.
fn decimate(aa: &[f32; AA_TAPS], x: &[f32], out: &mut Vec<f32>) {
    out.clear();
    let half = AA_TAPS / 2;
    for m in 0..x.len() / DECIM {
        let centre = m * DECIM;
        let mut acc = 0.0f32;
        for (k, h) in aa.iter().enumerate() {
            if let Some(v) = (centre + k).checked_sub(half).and_then(|i| x.get(i)) {
                acc += h * v;
            }
        }
        out.push(acc);
    }
}

fn dot_at(a: &[f32], b: &[f32], offset: usize) -> f32 {
    b.get(offset..offset + a.len())
        .map_or(0.0, |b| a.iter().zip(b).map(|(x, y)| x * y).sum())
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

fn usize_to_f64(v: usize) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "small lag counts")]
    let f = v as f64;
    f
}

impl LagEstimator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Finds `lag` in `[-max_lag, max_lag]` maximising
    /// `sum game[n] * system[n + max_lag + lag]`.
    ///
    /// `system` must hold `game.len() + 2 * max_lag` frames, starting
    /// `max_lag` frames before `game`. With `hint`, only lags within
    /// `hint_radius` of it are searched (tracking mode). Returns `None` if
    /// the game window is too quiet or the correlation is too weak to
    /// trust (`min_rho`).
    pub fn estimate(
        &mut self,
        game: &[f32],
        system: &[f32],
        max_lag: usize,
        hint: Option<(f64, usize)>,
        min_rho: f32,
    ) -> Option<LagEstimate> {
        let n = game.len();
        if n < DECIM * 16 || system.len() < n + 2 * max_lag {
            return None;
        }
        let e_game = energy(game);
        #[expect(clippy::cast_precision_loss, reason = "window length")]
        let game_rms = (e_game / n as f32).sqrt();
        // -70 dBFS: nothing to align to.
        if game_rms < 3.2e-4 {
            return None;
        }

        // Search range in full-rate lag indices (0 ..= 2 * max_lag).
        let (lo, hi) = match hint {
            Some((centre, radius)) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "hint is within the lag range"
                )]
                let c = (centre.round() as i64).clamp(-(max_lag as i64), max_lag as i64);
                let c = usize::try_from(c + i64::try_from(max_lag).ok()?).ok()?;
                (c.saturating_sub(radius), (c + radius).min(2 * max_lag))
            }
            None => (0, 2 * max_lag),
        };

        // Coarse search on decimated signals.
        decimate(&self.aa, game, &mut self.gd);
        decimate(&self.aa, system, &mut self.sd);
        self.coarse.clear();
        let k0 = lo / DECIM;
        for k in k0..=hi / DECIM {
            self.coarse.push(dot_at(&self.gd, &self.sd, k));
        }
        let mut best_coarse = (k0, f32::NEG_INFINITY);
        for (i, &c) in self.coarse.iter().enumerate() {
            if c > best_coarse.1 {
                best_coarse = (k0 + i, c);
            }
        }
        // Highest other local maximum.
        let second = self
            .coarse
            .windows(3)
            .enumerate()
            .filter(|&(i, w)| {
                k0 + i + 1 != best_coarse.0 && matches!(w, [a, b, c] if b > a && b >= c)
            })
            .map(|(_, w)| w.get(1).copied().unwrap_or(0.0))
            .fold(0.0f32, f32::max);
        if best_coarse.1 <= 0.0 || second > MAX_SECOND_PEAK_RATIO * best_coarse.1 {
            return None;
        }

        // Fine search at full rate.
        let centre = best_coarse.0 * DECIM;
        let f_lo = centre.saturating_sub(FINE_RADIUS).max(lo);
        let f_hi = (centre + FINE_RADIUS).min(hi);
        let mut best = (f_lo, f32::NEG_INFINITY);
        for k in f_lo..=f_hi {
            let c = dot_at(game, system, k);
            if c > best.1 {
                best = (k, c);
            }
        }
        let (k, c) = best;
        if c <= 0.0 {
            return None;
        }
        let e_sys = energy(system.get(k..k + n)?);
        let rho = c / (e_game * e_sys).sqrt().max(f32::MIN_POSITIVE);
        if rho < min_rho {
            return None;
        }
        // Parabolic interpolation of the peak.
        let mut frac = 0.0f64;
        if k > 0 && k < 2 * max_lag {
            let cm = f64::from(dot_at(game, system, k - 1));
            let cp = f64::from(dot_at(game, system, k + 1));
            let c0 = f64::from(c);
            let den = cm - 2.0 * c0 + cp;
            if den < 0.0 {
                frac = (0.5 * (cm - cp) / den).clamp(-0.5, 0.5);
            }
        }
        Some(LagEstimate {
            lag: usize_to_f64(k) - usize_to_f64(max_lag) + frac,
            rho,
            game_rms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic broadband noise.
    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "24-bit LCG value and 2^24 are exact in f32"
                )]
                let v = (s >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
                v * 0.2
            })
            .collect()
    }

    /// First-differenced noise, as the pipeline feeds the estimator: most
    /// energy near Nyquist, the worst case for the decimation.
    fn blue(n: usize, seed: u32) -> Vec<f32> {
        noise(n + 1, seed).windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[test]
    fn finds_integer_lag_with_other_audio_mixed_in() {
        let max_lag = 1440;
        let src = blue(20_000, 1);
        let other = blue(20_000, 2);
        let w = 4096;
        let start = 5000;
        let game: Vec<f32> = src[start..start + w].to_vec();
        for true_lag in [-901i64, -662, -17, 0, 3, 1002] {
            // system[p + lag] = game[p] + other.
            let system: Vec<f32> = (0..w + 2 * max_lag)
                .map(|i| {
                    let p = i64::try_from(start + i).unwrap()
                        - i64::try_from(max_lag).unwrap()
                        - true_lag;
                    src[usize::try_from(p).unwrap()] + other[i]
                })
                .collect();
            let mut est = LagEstimator::new();
            let e = est.estimate(&game, &system, max_lag, None, 0.2).unwrap();
            assert!(
                (e.lag - f64::from(i32::try_from(true_lag).unwrap())).abs() < 0.3,
                "true {true_lag} got {}",
                e.lag
            );
            assert!(e.rho > 0.5);
        }
    }

    #[test]
    fn tracking_mode_respects_hint() {
        let max_lag = 1440;
        let src = noise(20_000, 3);
        let w = 4096;
        let start = 5000;
        let game: Vec<f32> = src[start..start + w].to_vec();
        let system: Vec<f32> = (0..w + 2 * max_lag)
            .map(|i| src[start + i - max_lag - 40])
            .collect();
        let mut est = LagEstimator::new();
        let e = est
            .estimate(&game, &system, max_lag, Some((38.0, 96)), 0.2)
            .unwrap();
        assert!((e.lag - 40.0).abs() < 0.3);
        // A hint far from the truth finds nothing trustworthy.
        assert!(
            est.estimate(&game, &system, max_lag, Some((-500.0, 96)), 0.2)
                .is_none()
        );
    }

    #[test]
    fn periodic_content_is_rejected_as_ambiguous() {
        let max_lag = 1440;
        let w = 4096;
        let sine = |i: usize| {
            let t = f64::from(u32::try_from(i).unwrap()) / 48_000.0;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "test sine is within [-0.1, 0.1], f32 rounding is fine"
            )]
            let v = (0.1 * (2.0 * std::f64::consts::PI * 731.0 * t).sin()) as f32;
            v
        };
        let game: Vec<f32> = (0..w).map(|i| sine(i + 3000)).collect();
        let system: Vec<f32> = (0..w + 2 * max_lag)
            .map(|i| sine(i + 3000 - max_lag + 100))
            .collect();
        let mut est = LagEstimator::new();
        assert!(est.estimate(&game, &system, max_lag, None, 0.2).is_none());
    }

    #[test]
    fn silence_and_unrelated_audio_are_rejected() {
        let max_lag = 1440;
        let w = 4096;
        let mut est = LagEstimator::new();
        let quiet = vec![0.0f32; w];
        let system = noise(w + 2 * max_lag, 4);
        assert!(est.estimate(&quiet, &system, max_lag, None, 0.2).is_none());
        let unrelated = noise(w, 5);
        assert!(
            est.estimate(&unrelated, &system, max_lag, None, 0.2)
                .is_none()
        );
    }
}
