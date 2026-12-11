//! Crossfading between the system and game streams.
//!
//! Both streams are aligned to the same timeline, so a switch is a gain ramp
//! at a chosen timeline position. The ramp is **linear** (constant
//! amplitude sum), not equal-power: the game's sound is present in both
//! streams (system capture includes the game), aligned to within a
//! millisecond or two, so the two copies are correlated and add in
//! amplitude. A linear fade keeps the game at its level through the switch;
//! an equal-power fade would bump it by 3 dB mid-fade. Uncorrelated content
//! being faded out dips by at most 6 dB at the midpoint, which is inaudible
//! over tens of milliseconds.
//!
//! Fades are requested at "now" while the mixer runs a fixed latency behind,
//! so several requests can be pending at positions the mixer has not reached
//! yet. The gain is therefore a short queue of breakpoints
//! ([`GainEnvelope`]): a new fade replaces only what was scheduled from its
//! own start position on and never changes the gain of earlier positions,
//! which makes any sequence and spacing of requests click-free.

use super::ring::Frame;

/// A gain that is constant except for one linear ramp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainRamp {
    start: i64,
    end: i64,
    from: f32,
    to: f32,
}

impl GainRamp {
    #[must_use]
    pub fn constant(gain: f32) -> Self {
        Self {
            start: 0,
            end: 0,
            from: gain,
            to: gain,
        }
    }

    /// Gain at timeline position `pos`.
    #[must_use]
    pub fn at(&self, pos: i64) -> f32 {
        if pos <= self.start {
            self.from
        } else if pos >= self.end {
            self.to
        } else {
            lerp((self.start, self.from), (self.end, self.to), pos)
        }
    }

    /// Starts a ramp from the gain at `pos` to `target` over `len` frames.
    ///
    /// This forgets the previous ramp, so it is only correct when no
    /// position before `pos` will be evaluated again. A mixer that runs
    /// behind the positions it schedules fades at needs [`GainEnvelope`].
    pub fn retarget(&mut self, pos: i64, target: f32, len: i64) {
        let from = self.at(pos);
        *self = Self {
            start: pos,
            end: pos + len.max(1),
            from,
            to: target,
        };
    }

    /// The gain the ramp ends at.
    #[must_use]
    pub fn target(&self) -> f32 {
        self.to
    }

    /// Whether the gain is constant from `pos` on.
    #[must_use]
    pub fn settled_at(&self, pos: i64) -> bool {
        pos >= self.end
    }

    /// First position of the current ramp.
    #[must_use]
    pub fn start(&self) -> i64 {
        self.start
    }
}

fn lerp(a: (i64, f32), b: (i64, f32), pos: i64) -> f32 {
    if a.1 == b.1 {
        // Also the segment from "always" (`i64::MIN`) to the first fade.
        return a.1;
    }
    let num = pos.saturating_sub(a.0);
    let den = b.0.saturating_sub(a.0).max(1);
    #[expect(
        clippy::cast_precision_loss,
        reason = "ramp lengths are a few thousand frames"
    )]
    let t = num as f32 / den as f32;
    a.1 + (b.1 - a.1) * t
}

/// Breakpoints an envelope holds without allocating. Each pending fade
/// takes two, and a fade is pending for the mix latency (150 ms), so this
/// covers a source change every 5 ms.
const ENVELOPE_CAPACITY: usize = 64;

/// A piecewise-linear gain over timeline positions: constant up to the
/// first breakpoint, linear between breakpoints, constant after the last.
#[derive(Debug, Clone, PartialEq)]
pub struct GainEnvelope {
    /// Sorted by position, never empty.
    points: Vec<(i64, f32)>,
}

impl GainEnvelope {
    #[must_use]
    pub fn constant(gain: f32) -> Self {
        let mut points = Vec::with_capacity(ENVELOPE_CAPACITY);
        points.push((i64::MIN, gain));
        Self { points }
    }

    /// Gain at timeline position `pos`.
    #[must_use]
    pub fn at(&self, pos: i64) -> f32 {
        let mut prev: Option<(i64, f32)> = None;
        for &p in &self.points {
            if pos < p.0 {
                return match prev {
                    Some(a) => lerp(a, p, pos),
                    None => p.1,
                };
            }
            prev = Some(p);
        }
        prev.map_or(0.0, |p| p.1)
    }

    /// Schedules a linear ramp from the gain the envelope has at `pos` to
    /// `target`, `len` frames long. Whatever was scheduled from `pos` on is
    /// replaced; the gain of every earlier position stays exactly as it was.
    pub fn ramp_to(&mut self, pos: i64, target: f32, len: i64) {
        let from = self.at(pos);
        self.points.retain(|p| p.0 < pos);
        self.points.push((pos, from));
        self.points.push((pos + len.max(1), target));
    }

    /// The gain after the last scheduled ramp.
    #[must_use]
    pub fn target(&self) -> f32 {
        self.points.last().map_or(0.0, |p| p.1)
    }

    /// Whether the gain is constant from `pos` on.
    #[must_use]
    pub fn settled_at(&self, pos: i64) -> bool {
        self.points.last().is_none_or(|p| pos >= p.0)
    }

    /// Whether the gain is `gain` at `pos` and stays there.
    #[must_use]
    pub fn holds_from(&self, pos: i64, gain: f32) -> bool {
        self.settled_at(pos) && self.target() == gain
    }

    /// Forgets breakpoints that no position from `pos` on depends on. Call
    /// it with the mixer position so the queue stays short.
    pub fn discard_before(&mut self, pos: i64) {
        // Keep the last breakpoint at or before `pos`: it is the left end
        // of the segment `pos` lies in.
        let keep_from = self.points.iter().rposition(|p| p.0 <= pos).unwrap_or(0);
        if keep_from > 0 {
            self.points.drain(..keep_from);
        }
    }

    /// Number of breakpoints held (diagnostics and tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// Never true: an envelope always has at least one breakpoint.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// Mixes the system and game streams with a crossfade.
#[derive(Debug, Clone)]
pub struct Mixer {
    game: GainEnvelope,
    /// The most recently requested fade, for [`Mixer::game_ramp`].
    last: GainRamp,
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mixer {
    /// Starts on the system stream.
    #[must_use]
    pub fn new() -> Self {
        Self {
            game: GainEnvelope::constant(0.0),
            last: GainRamp::constant(0.0),
        }
    }

    /// Crossfades to the game stream (`game = 1.0`) or the system stream
    /// (`0.0`) starting at `pos`. Fades already scheduled before `pos`
    /// still play out up to `pos`.
    pub fn fade_game(&mut self, pos: i64, game_gain: f32, len: i64) {
        let from = self.game.at(pos);
        self.game.ramp_to(pos, game_gain, len);
        self.last = GainRamp {
            start: pos,
            end: pos + len.max(1),
            from,
            to: game_gain,
        };
    }

    /// The most recently requested fade on its own. Positions before its
    /// start may belong to earlier fades; use [`Mixer::game_gain_at`] for
    /// the gain the mixer applies.
    #[must_use]
    pub fn game_ramp(&self) -> GainRamp {
        self.last
    }

    /// The game gain applied at `pos`.
    #[must_use]
    pub fn game_gain_at(&self, pos: i64) -> f32 {
        self.game.at(pos)
    }

    /// The whole scheduled game gain.
    #[must_use]
    pub fn game_envelope(&self) -> &GainEnvelope {
        &self.game
    }

    /// Tells the mixer that no position before `pos` will be mixed again.
    pub fn discard_before(&mut self, pos: i64) {
        self.game.discard_before(pos);
    }

    /// The mixed frame at `pos`. Missing frames are silence.
    #[must_use]
    pub fn mix(&self, pos: i64, system: Option<Frame>, game: Option<Frame>) -> Frame {
        let g = self.game.at(pos);
        let s = system.unwrap_or([0.0; 2]);
        let m = game.unwrap_or([0.0; 2]);
        [s[0] * (1.0 - g) + m[0] * g, s[1] * (1.0 - g) + m[1] * g]
    }
}

/// Converts a float sample to 16-bit PCM with rounding and clipping.
#[must_use]
pub fn to_i16(x: f32) -> i16 {
    let v = (x * 32_767.0).round().clamp(-32_768.0, 32_767.0);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped to the i16 range just above"
    )]
    let s = v as i16;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mix latency and fade length of the pipeline, in frames.
    const LATENCY: i64 = 7_200;
    const FADE: i64 = 1_440;

    #[test]
    fn ramp_is_linear_and_settles() {
        let mut r = GainRamp::constant(0.0);
        r.retarget(100, 1.0, 100);
        assert!((r.at(100) - 0.0).abs() < 1e-6);
        assert!((r.at(150) - 0.5).abs() < 1e-6);
        assert!((r.at(200) - 1.0).abs() < 1e-6);
        assert!(!r.settled_at(199));
        assert!(r.settled_at(200));
    }

    #[test]
    fn retarget_mid_ramp_starts_from_current_gain() {
        let mut r = GainRamp::constant(0.0);
        r.retarget(0, 1.0, 100);
        r.retarget(25, 0.0, 100);
        assert!((r.at(25) - 0.25).abs() < 1e-6);
        assert!((r.at(75) - 0.125).abs() < 1e-6);
    }

    #[test]
    fn envelope_is_linear_and_settles() {
        let mut e = GainEnvelope::constant(0.0);
        e.ramp_to(100, 1.0, 100);
        assert!((e.at(-5) - 0.0).abs() < 1e-6);
        assert!((e.at(100) - 0.0).abs() < 1e-6);
        assert!((e.at(150) - 0.5).abs() < 1e-6);
        assert!((e.at(200) - 1.0).abs() < 1e-6);
        assert!((e.at(5_000) - 1.0).abs() < 1e-6);
        assert!(!e.settled_at(199));
        assert!(e.settled_at(200));
        assert!(e.holds_from(200, 1.0));
        assert!(!e.holds_from(200, 0.0));
    }

    #[test]
    fn envelope_retarget_mid_ramp_starts_from_current_gain() {
        let mut e = GainEnvelope::constant(0.0);
        e.ramp_to(0, 1.0, 100);
        e.ramp_to(25, 0.0, 100);
        assert!((e.at(10) - 0.10).abs() < 1e-6);
        assert!((e.at(25) - 0.25).abs() < 1e-6);
        assert!((e.at(75) - 0.125).abs() < 1e-6);
        assert!((e.at(125) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn discarding_keeps_the_gain_from_the_mixer_position_on() {
        let mut e = GainEnvelope::constant(0.0);
        e.ramp_to(100, 1.0, 100);
        e.ramp_to(400, 0.0, 100);
        let full = e.clone();
        e.discard_before(450);
        assert!(e.len() < full.len());
        for pos in 450..600 {
            assert!((e.at(pos) - full.at(pos)).abs() < 1e-6, "pos {pos}");
        }
        e.discard_before(10_000);
        assert_eq!(e.len(), 1);
        assert!((e.at(10_000) - 0.0).abs() < 1e-6);
    }

    /// Replays what the engine does: each request schedules a fade at "now"
    /// while the mixer reads `LATENCY` frames behind. Returns the gain the
    /// mixer applied at every output position.
    fn run_requests(start_gain: f32, requests: &[(i64, f32)], until: i64) -> Vec<(i64, f32)> {
        let mut m = Mixer::new();
        m.fade_game(-100_000, start_gain, 1);
        let mut out_pos = requests.first().map_or(0, |r| r.0) - LATENCY - 100;
        let mut trace = Vec::new();
        let mut mix_to = |m: &mut Mixer, now: i64, trace: &mut Vec<(i64, f32)>| {
            while out_pos < now - LATENCY {
                trace.push((out_pos, m.mix(out_pos, None, Some([1.0, 1.0]))[0]));
                out_pos += 1;
                m.discard_before(out_pos);
            }
        };
        for &(now, target) in requests {
            mix_to(&mut m, now, &mut trace);
            m.fade_game(now, target, FADE);
        }
        mix_to(&mut m, until + LATENCY, &mut trace);
        trace
    }

    fn gain_at(trace: &[(i64, f32)], pos: i64) -> f32 {
        trace.iter().find(|t| t.0 == pos).map_or(f32::NAN, |t| t.1)
    }

    fn largest_step(trace: &[(i64, f32)]) -> f32 {
        trace
            .windows(2)
            .map(|w| (w[1].1 - w[0].1).abs())
            .fold(0.0, f32::max)
    }

    /// The steepest a 30 ms fade may be, per frame.
    #[expect(clippy::cast_precision_loss, reason = "the fade length is 1440")]
    const MAX_SLOPE: f32 = 1.0 / FADE as f32 + 1e-6;

    #[test]
    fn two_changes_closer_than_the_mix_latency_do_not_step() {
        // Review finding: game -> system -> game 50 ms apart stepped the
        // gain by 1.0 and played 150 ms of the wrong source.
        let a = 100_000;
        for gap_ms in [1i64, 10, 29, 30, 50, 100, 149, 150, 151, 250] {
            let b = a + gap_ms * 48;
            let trace = run_requests(1.0, &[(a, 0.0), (b, 1.0)], b + FADE + 100);
            assert!(
                largest_step(&trace) <= MAX_SLOPE,
                "gap {gap_ms} ms: step {}",
                largest_step(&trace)
            );
            // Before the first request the game plays at full level.
            assert!((gain_at(&trace, a - 4_800) - 1.0).abs() < 1e-6);
            assert!((gain_at(&trace, a - 1) - 1.0).abs() < 1e-6);
            // The first fade runs untouched until the second request.
            let mid = a + (b - a).min(FADE) / 2;
            #[expect(clippy::cast_precision_loss, reason = "small test positions")]
            let expected = 1.0 - (mid - a) as f32 / FADE as f32;
            assert!(
                (gain_at(&trace, mid) - expected).abs() < 1e-4,
                "gap {gap_ms} ms"
            );
            // And the game is back at full level one fade after the second.
            assert!((gain_at(&trace, b + FADE) - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn system_to_game_to_system_within_the_latency_never_steps() {
        let a = 50_000;
        let b = a + 100 * 48;
        let trace = run_requests(0.0, &[(a, 1.0), (b, 0.0)], b + FADE + 100);
        assert!(largest_step(&trace) <= MAX_SLOPE);
        assert!((gain_at(&trace, a - 48) - 0.0).abs() < 1e-6);
        assert!((gain_at(&trace, a + FADE + 10) - 1.0).abs() < 1e-6);
        assert!((gain_at(&trace, b + FADE) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn rapid_toggling_follows_every_request_without_a_step() {
        // A toggle every 7 ms for a second, then one every 200 ms.
        let mut requests = Vec::new();
        let mut now = 20_000i64;
        let mut target = 0.0f32;
        for _ in 0..140 {
            requests.push((now, target));
            target = 1.0 - target;
            now += 7 * 48;
        }
        for _ in 0..6 {
            requests.push((now, target));
            target = 1.0 - target;
            now += 200 * 48;
        }
        let trace = run_requests(1.0, &requests, now);
        assert!(largest_step(&trace) <= MAX_SLOPE);
        assert!(trace.iter().all(|t| (-1e-6..=1.0 + 1e-6).contains(&t.1)));
        // After each of the slow requests the gain reaches its target.
        for r in &requests[140..] {
            assert!((gain_at(&trace, r.0 + FADE) - r.1).abs() < 1e-6);
        }
    }

    #[test]
    fn switching_again_mid_fade_reverses_from_the_gain_reached() {
        let a = 30_000;
        let b = a + FADE / 3;
        let trace = run_requests(0.0, &[(a, 1.0), (b, 0.0)], b + FADE + 100);
        assert!(largest_step(&trace) <= MAX_SLOPE);
        let peak = trace.iter().map(|t| t.1).fold(0.0, f32::max);
        assert!((peak - 1.0 / 3.0).abs() < 2e-3, "peak {peak}");
        assert!((gain_at(&trace, b) - peak).abs() < 2e-3);
    }

    #[test]
    fn envelope_stays_short_under_sustained_toggling() {
        let mut m = Mixer::new();
        let mut out_pos = 0i64;
        let mut target = 1.0f32;
        for step in 0..10_000i64 {
            let now = out_pos + LATENCY;
            if step % 3 == 0 {
                m.fade_game(now, target, FADE);
                target = 1.0 - target;
            }
            out_pos += 240;
            m.discard_before(out_pos);
            assert!(m.game_envelope().len() <= ENVELOPE_CAPACITY);
        }
    }

    #[test]
    fn correlated_content_keeps_its_level_through_a_fade() {
        // The game signal is in both streams; the system stream also has
        // other audio. Mid-fade, the game part must stay at full level.
        let mut m = Mixer::new();
        m.fade_game(0, 1.0, 1000);
        let game = 0.3f32;
        let other = 0.2f32;
        for pos in [0i64, 250, 500, 750, 1000] {
            let out = m.mix(pos, Some([game + other, game]), Some([game, game]));
            let g = m.game_gain_at(pos);
            assert!((out[1] - game).abs() < 1e-6);
            assert!((out[0] - (game + other * (1.0 - g))).abs() < 1e-6);
        }
    }

    #[test]
    fn missing_frames_are_silence() {
        let m = Mixer::new();
        assert_eq!(m.mix(5, None, None), [0.0, 0.0]);
    }

    #[test]
    fn i16_conversion_clips_and_rounds() {
        assert_eq!(to_i16(0.0), 0);
        assert_eq!(to_i16(1.0), 32_767);
        assert_eq!(to_i16(-2.0), -32_768);
        assert_eq!(to_i16(0.5 / 32_767.0 + 1e-6), 1);
    }
}
