//! The one place that decides what a quality level means for the encoder.
//!
//! The three levels are placeholders until they are tuned against real gameplay footage; only
//! the q indexes below differ between them. Everything else is fixed by measurements made with
//! the encoder on the target machine:
//!
//! * **Quality preset**: 173 fps unpaced in this mode, almost three times real time. The High
//!   Quality preset is below real time.
//! * **Constant QP**: constant quality whatever the content, and no rate-control state to carry
//!   across an encoder rebuild.
//! * **Two B-frames, fixed pattern**: 1 to 4 frames of output delay. The adaptive mini-GOP needs
//!   pre-analysis.
//! * **No pre-analysis**: it runs on the 3D engine, which is the engine the game renders on.
//! * **GOP 120**: a key frame every two seconds bounds how much earlier than "the last N
//!   seconds" a clip can start, and how much a damaged recording can lose.

use rc_amf::{Av1EncoderConfig, BFrames, QualityPreset, RateControl};

use crate::config::Quality;

/// AV1 `base_q_idx` values (1..=255, lower is better) for intra, inter and B frames.
const fn q_indexes(quality: Quality) -> (u8, u8, u8) {
    match quality {
        Quality::Low => (104, 120, 136),
        Quality::Medium => (80, 96, 112),
        Quality::High => (56, 72, 88),
    }
}

/// Key-frame distance in frames (two seconds).
pub const GOP_LENGTH: u32 = 120;

/// The encoder configuration for a quality level.
pub fn encoder_config(quality: Quality) -> Av1EncoderConfig {
    let (q_intra, q_inter, q_inter_b) = q_indexes(quality);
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
            assert_eq!(config.gop_length, 120);
            assert_eq!((config.width, config.height), (2560, 1440));
        }
    }

    #[test]
    fn higher_quality_means_lower_q_index() {
        let q = |quality| q_indexes(quality).1;
        assert!(q(Quality::High) < q(Quality::Medium));
        assert!(q(Quality::Medium) < q(Quality::Low));
        for quality in Quality::ALL {
            let (intra, inter, b) = q_indexes(quality);
            assert!(intra < inter && inter < b);
        }
    }
}
