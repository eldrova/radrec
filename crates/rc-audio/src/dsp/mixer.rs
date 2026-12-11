//! Crossfading between the system and game streams.
//!
//! Both streams are aligned to the same timeline, so a switch is a gain ramp
//! at a chosen timeline position. The ramp is **linear** (constant
//! amplitude sum), not equal-power: the game's sound is present in both
//! streams (system capture includes the game), sample-aligned, so the two
//! copies are correlated and add in amplitude. A linear fade keeps the game
//! at exactly its level through the switch; an equal-power fade would bump
//! it by 3 dB mid-fade. Uncorrelated content being faded out dips by at most
//! 6 dB at the midpoint, which is inaudible over tens of milliseconds.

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
            let num = pos - self.start;
            let den = self.end - self.start;
            #[expect(
                clippy::cast_precision_loss,
                reason = "ramp lengths are a few thousand frames"
            )]
            let t = num as f32 / den as f32;
            self.from + (self.to - self.from) * t
        }
    }

    /// Starts a ramp from the gain at `pos` to `target` over `len` frames.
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

/// Mixes the system and game streams with a crossfade.
#[derive(Debug, Clone)]
pub struct Mixer {
    game: GainRamp,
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
            game: GainRamp::constant(0.0),
        }
    }

    /// Crossfades to the game stream (`game = 1.0`) or the system stream
    /// (`0.0`) starting at `pos`.
    pub fn fade_game(&mut self, pos: i64, game_gain: f32, len: i64) {
        self.game.retarget(pos, game_gain, len);
    }

    #[must_use]
    pub fn game_ramp(&self) -> GainRamp {
        self.game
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
    fn correlated_content_keeps_its_level_through_a_fade() {
        // The game signal is in both streams; the system stream also has
        // other audio. Mid-fade, the game part must stay at full level.
        let mut m = Mixer::new();
        m.fade_game(0, 1.0, 1000);
        let game = 0.3f32;
        let other = 0.2f32;
        for pos in [0i64, 250, 500, 750, 1000] {
            let out = m.mix(pos, Some([game + other, game]), Some([game, game]));
            let g = m.game_ramp().at(pos);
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
