//! The compressor's quality levels and its encoder configuration.
//!
//! The compressor encodes a finished file again, offline, with the same hardware encoder the
//! recorder uses. Chosen on 2026-12-13 on the hardest 10 s of a RAW clip of a driving game
//! (foliage, water, 380 Mbit/s), measured against that clip:
//!
//! * **The hardware encoder, not a software one.** Against the configuration below at equal
//!   VMAF (99.4 mean, 93.6 1st percentile), SVT-AV1 4.3 preset 6 needed more bits, preset 4
//!   2 % (mean) to 12 % (1st percentile) fewer at half the speed, and preset 2 a quarter fewer
//!   at an eighth of the speed (7.5 fps); rav1e (speed 6) ran below 1 fps. Near transparency
//!   the bits go into texture no encoder predicts, so the gap is small, and a software encoder
//!   would be this program's only C or assembly build dependency.
//! * **GOP 300** (five seconds): 3.2 % fewer bits than the recorder's 60 at equal quality (120:
//!   1.8 %; 600 is no better and has worse worst frames). The editor can therefore start a trim
//!   of a compressed file only every five seconds: trim first, then compress.
//! * **Pre-analysis with temporal AQ mode 2, lookahead 20**: 3.5 % fewer bits at equal VMAF mean,
//!   1st percentile and PSNR, at the same speed. Mode 1 gains more in the mean and loses in the
//!   worst frames; the lookahead depth (8, 20, 40) makes no difference. Pre-analysis runs on the
//!   3D engine, which the recorder must not use but an offline job may.
//! * **No difference at all**: more reference frames, the high-quality usage, lookahead or
//!   pre-analysis without AQ, the high-motion boost, screen content tools. Three B-frames and
//!   content-adaptive AQ move along the same curve. The High Quality preset gains 1.6 % and
//!   encodes six times slower.
//!
//! The levels, measured on the whole 49 s clip (1812 MB, 293 Mbit/s) against the clip itself,
//! spacing 16/16 like the recorder's levels (8/8 lies on the same curve):
//!
//! | Level | q | Size | VMAF mean / 1st percentile | PSNR-Y |
//! |---|---|---|---|---|
//! | (Highest, removed) | 16/32/48 | 602 MB (3.0x smaller) | 99.53 / 95.6 | 46.8 dB |
//! | Recommended | 32/48/64 | 411 MB (4.4x) | 99.23 / 94.1 | 45.0 dB |
//! | Smallest | 48/64/80 | 314 MB (5.8x) | 98.78 / 92.4 | 43.6 dB |
//!
//! (24/40/56: 488 MB, 99.41 / 94.9; 64/80/96: 254 MB, 98.20 / 90.7.) Every level took 52 s, the
//! clip's own length: decoding 293 Mbit/s is what bounds the speed. The audio track is copied.
//!
//! That clip was recorded at RAW, a level the recorder had for a day (see `engine/quality.rs`).
//! The recorder's highest level is now Extreme, which is 16/32/48 itself. On a 30 s clip of the
//! same game recorded at Extreme (252 MB, 66 Mbit/s), measured against that clip on 2026-12-13:
//! 16/32/48 would not get a tenth smaller, so nothing is saved; Recommended 178 MB (29 %
//! smaller), VMAF 99.49 / 95.6, 47.1 dB; Smallest 132 MB (47 % smaller), 99.24 / 94.3, 45.1 dB;
//! 46 s each. A level "Highest" at 16/32/48 could therefore do nothing for anything the recorder
//! makes, and the owner had it removed the same day: two levels are left.

use rc_amf::{Av1EncoderConfig, BFrames, PreAnalysis, QualityPreset, RateControl, TemporalAq};

/// How much picture quality the compressor keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Recommended,
    Smallest,
}

/// Key-frame distance of a compressed file, in frames.
pub const GOP_LENGTH: u32 = 300;
/// Frames the pre-analysis looks ahead.
pub const LOOKAHEAD: u8 = 20;

impl Level {
    pub const ALL: [Self; 2] = [Self::Recommended, Self::Smallest];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Recommended => "Recommended",
            Self::Smallest => "Smallest",
        }
    }

    /// The name used on a test's command line.
    #[cfg(any(test, feature = "diagnostics"))]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Recommended => "recommended",
            Self::Smallest => "smallest",
        }
    }

    #[cfg(any(test, feature = "diagnostics"))]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.name() == name)
    }

    pub const fn caption(self) -> &'static str {
        match self {
            Self::Recommended => {
                "Almost no loss. A clip recorded at Extreme gets about 30 % smaller."
            }
            Self::Smallest => {
                "Still very close to the original. A clip recorded at Extreme gets about half \
                 as large."
            }
        }
    }

    /// AV1 `base_q_idx` values for intra, inter and B frames.
    const fn q_indexes(self) -> (u8, u8, u8) {
        match self {
            Self::Recommended => (32, 48, 64),
            Self::Smallest => (48, 64, 80),
        }
    }
}

/// The encoder configuration of a level.
pub fn encoder_config(level: Level) -> Av1EncoderConfig {
    let (q_intra, q_inter, q_inter_b) = level.q_indexes();
    #[cfg(feature = "diagnostics")]
    let (q_intra, q_inter, q_inter_b) = q_override().unwrap_or((q_intra, q_inter, q_inter_b));
    Av1EncoderConfig {
        quality_preset: QualityPreset::Quality,
        rate_control: RateControl::Cqp {
            q_intra,
            q_inter,
            q_inter_b,
        },
        b_frames: BFrames {
            pattern: 2,
            max_consecutive: None,
            adaptive_mini_gop: false,
        },
        pre_analysis: Some(PreAnalysis {
            lookahead_depth: LOOKAHEAD,
            temporal_aq: TemporalAq::Mode2,
            ..PreAnalysis::default()
        }),
        gop_length: GOP_LENGTH,
        // An offline job waits for the encoder instead of dropping a frame.
        input_full_timeout: std::time::Duration::from_secs(1),
        // 2560x1440 at 60 fps, BT.709 limited range, in-band headers on every key frame.
        ..Av1EncoderConfig::default()
    }
}

/// `RC_COMPRESS_Q=intra,inter,b` replaces the level's q indexes, for measurements.
#[cfg(feature = "diagnostics")]
fn q_override() -> Option<(u8, u8, u8)> {
    let text = std::env::var("RC_COMPRESS_Q").ok()?;
    let mut parts = text.split(',').map(|p| p.trim().parse::<u8>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_level_is_a_valid_configuration() {
        for level in Level::ALL {
            let config = encoder_config(level);
            config.validate().unwrap();
            assert_eq!(config.gop_length, 300);
            assert_eq!(Level::from_name(level.name()), Some(level));
        }
        assert_eq!(Level::from_name("best"), None);
    }

    #[test]
    fn a_higher_level_has_lower_q_indexes() {
        for pair in Level::ALL.windows(2) {
            assert!(pair[0].q_indexes().1 < pair[1].q_indexes().1);
        }
    }
}
