//! The one place that decides what a quality level means for the encoder.
//!
//! Only the q indexes below differ between the levels.
//!
//! Ultra and Extreme (2026-12-13) put the picture first. They were chosen against 20 s of
//! raw (uncompressed) frames of the same benchmark, the truth rather than a reference: each
//! takes about twice the bits of the level below it, spacing 16/16 like the others (8/8 measured
//! the same at equal rate). Ultra VMAF 98.7 mean / 95.0 1st percentile, PSNR-Y 43.9 dB; Extreme
//! 99.7 / 97.5, 46.4 dB. See `estimate.rs` in the settings for what each costs on disk and in
//! memory.
//!
//! **There is no level above Extreme.** A RAW level existed for a day: first q 1 (the lowest
//! the encoder takes, 574 Mbit/s on the benchmark), then q 8 (about 210 Mbit/s there). A
//! constant q is constant quality, not a constant bit rate: in Forza Horizon 6 q 8 made 660 to
//! 700 Mbit/s (up to 804 in one second), which dav1d (VLC's AV1 decoder) decodes at 35 fps and
//! the GPU's D3D11VA decoder at 56 to 60, so the clips froze in every player although no frame
//! was lost in recording. The owner had it removed. Decoding speed follows the bit rate, not q:
//! about 60 fps in dav1d at 220 to 300 Mbit/s, about 60 fps in D3D11VA at 530 to 700. Extreme
//! itself reached 298 Mbit/s (345 in one second) on that Forza scene: 58 fps in dav1d, 117 in
//! D3D11VA. A level that must always play needs a bit-rate ceiling, not a lower q.
//!
//! The three original levels were chosen on 2026-12-12 by
//! the rule in `tools/quality/rc_quality.py` from one 55 s reference of Cyberpunk 2077's built-in
//! benchmark (2560x1440, ray tracing, FSR 4 Quality), spacing 16/16 between frame types:
//! High 20.7 Mbit/s, VMAF 96.6 mean / 90.9 1st percentile; Medium 12.5 Mbit/s, 92.3 / 84.2;
//! Low 8.8 Mbit/s, 88.3 / 78.0. The tool encodes with the settings below (its `SHIPPING_FLAGS`),
//! so a change here must be made there too. Everything else is fixed by measurements made with the encoder
//! on the target machine:
//!
//! * **Quality preset**: 173 fps unpaced in this mode, almost three times real time. The High
//!   Quality preset is below real time.
//! * **Constant QP**: constant quality whatever the content, and no rate-control state to carry
//!   across an encoder rebuild.
//! * **Two B-frames, fixed pattern**: 1 to 4 frames of output delay. The adaptive mini-GOP needs
//!   pre-analysis.
//! * **No pre-analysis**: it runs on the 3D engine, which is the engine the game renders on.
//! * **GOP 60**: a key frame every second bounds how much earlier than "the last N seconds" a
//!   clip can start and how much a damaged recording can lose, and it is the grid the editor's
//!   lossless trim can start on. Measured on 2026-12-12 on two scenes of Forza Horizon 6 against
//!   GOP 120: 0.7 % more bitrate at equal VMAF (GOP 30: 2.5 %), same encoder speed.

use rc_amf::{Av1EncoderConfig, BFrames, QualityPreset, RateControl};

use crate::config::Quality;

/// AV1 `base_q_idx` values (1..=255, lower is better) for intra, inter and B frames.
const fn q_indexes(quality: Quality) -> (u8, u8, u8) {
    match quality {
        Quality::Low => (128, 144, 160),
        Quality::Medium => (112, 128, 144),
        Quality::High => (88, 104, 120),
        Quality::Ultra => (48, 64, 80),
        Quality::Extreme => (16, 32, 48),
    }
}

/// Key-frame distance in frames (one second).
pub const GOP_LENGTH: u32 = 60;

/// Q indexes that replace those of every level, for the rest of the process.
#[cfg(feature = "diagnostics")]
static Q_OVERRIDE: std::sync::OnceLock<(u8, u8, u8)> = std::sync::OnceLock::new();

/// Makes every quality level encode with these q indexes (intra, inter, B) from now on. The
/// headless mode's `--q-index` uses it to record the near-lossless reference the quality
/// levels are tuned against; everything but the q indexes stays what the application uses.
/// Only the first call counts.
#[cfg(feature = "diagnostics")]
pub fn override_q_indexes(q_indexes: (u8, u8, u8)) {
    if Q_OVERRIDE.set(q_indexes).is_err() {
        tracing::warn!("the q indexes were overridden before; the first override stays");
    }
}

/// The encoder configuration for a quality level.
pub fn encoder_config(quality: Quality) -> Av1EncoderConfig {
    let q_indexes = q_indexes(quality);
    #[cfg(feature = "diagnostics")]
    let q_indexes = Q_OVERRIDE.get().copied().unwrap_or(q_indexes);
    config_with(q_indexes)
}

/// The application's encoder configuration with the given q indexes for intra, inter and B
/// frames.
fn config_with((q_intra, q_inter, q_inter_b): (u8, u8, u8)) -> Av1EncoderConfig {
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
        pre_analysis: None,
        gop_length: GOP_LENGTH,
        // 2560x1440 at 60 fps, BT.709 limited range, in-band headers on every key frame.
        ..Av1EncoderConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_level_is_a_valid_configuration() {
        for quality in Quality::ALL {
            let config = encoder_config(quality);
            config.validate().unwrap();
            assert!(config.pre_analysis.is_none());
            assert_eq!(config.b_frames.pattern, 2);
            assert_eq!(config.gop_length, 60);
            assert_eq!((config.width, config.height), (2560, 1440));
        }
    }

    #[test]
    fn only_the_q_indexes_differ_between_configurations() {
        let reference = config_with((8, 8, 8));
        reference.validate().unwrap();
        assert_eq!(
            reference.rate_control,
            RateControl::Cqp {
                q_intra: 8,
                q_inter: 8,
                q_inter_b: 8
            }
        );
        let level = encoder_config(Quality::High);
        assert_eq!(
            Av1EncoderConfig {
                rate_control: level.rate_control,
                ..reference
            },
            level
        );
    }

    #[test]
    fn higher_quality_means_lower_q_index() {
        let q = |quality| q_indexes(quality).1;
        for pair in Quality::ALL.windows(2) {
            assert!(q(pair[1]) < q(pair[0]), "{pair:?}");
        }
        for quality in Quality::ALL {
            let (intra, inter, b) = q_indexes(quality);
            assert!(intra <= inter && inter <= b);
        }
    }
}
