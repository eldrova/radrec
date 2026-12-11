//! Tests of the configuration's validation and its mapping to AMF
//! properties.

use super::*;

fn value_of(settings: &[Setting], prop: Prop) -> Option<PropertyValue> {
    settings
        .iter()
        .find(|setting| setting.prop == prop)
        .map(|setting| setting.value.clone())
}

#[test]
fn default_is_the_conservative_configuration() {
    let config = Av1EncoderConfig::default();
    config.validate().expect("default must validate");
    assert_eq!((config.width, config.height), (2560, 1440));
    assert_eq!(config.frame_rate, FrameRate { num: 60, den: 1 });
    assert_eq!(config.gop_length, 120);
    assert_eq!(config.quality_preset, QualityPreset::Quality);
    assert!(matches!(config.rate_control, RateControl::Cqp { .. }));
    assert!(config.pre_analysis.is_none());
    assert!(!config.b_frames.enabled());
    assert_eq!(config.latency_mode, LatencyMode::None);
    assert_eq!(config.header_insertion, HeaderInsertion::KeyFrameAligned);
    assert!(!config.filler_data);
    assert_eq!(config.color, ColorInfo::BT709_LIMITED);
}

#[test]
fn default_settings_map_to_the_av1_header_values() {
    let settings = Av1EncoderConfig::default().settings();
    let int = |prop| match value_of(&settings, prop) {
        Some(PropertyValue::Int64(value)) => Some(value),
        _ => None,
    };
    let boolean = |prop| match value_of(&settings, prop) {
        Some(PropertyValue::Bool(value)) => Some(value),
        _ => None,
    };
    // Usage is first: it resets everything set before it.
    assert_eq!(settings.first().map(|s| s.prop), Some(props::AV1_USAGE));
    assert_eq!(int(props::AV1_USAGE), Some(0));
    assert_eq!(int(props::AV1_QUALITY_PRESET), Some(30));
    assert_eq!(int(props::AV1_RATE_CONTROL_METHOD), Some(0));
    assert_eq!(int(props::AV1_Q_INDEX_INTRA), Some(80));
    assert_eq!(int(props::AV1_GOP_SIZE), Some(120));
    assert_eq!(int(props::AV1_HEADER_INSERTION_MODE), Some(2));
    assert_eq!(int(props::AV1_ENCODING_LATENCY_MODE), Some(0));
    assert_eq!(int(props::AV1_QUERY_TIMEOUT), Some(0));
    assert_eq!(boolean(props::AV1_PRE_ANALYSIS_ENABLE), Some(false));
    assert_eq!(boolean(props::AV1_FILLER_DATA), Some(false));
    assert_eq!(int(props::AV1_B_PIC_PATTERN), Some(0));
    // BT.709 limited: profile 709, transfer 1, primaries 1, studio range.
    assert_eq!(int(props::AV1_OUTPUT_COLOR_PROFILE), Some(1));
    assert_eq!(int(props::AV1_OUTPUT_TRANSFER_CHARACTERISTIC), Some(1));
    assert_eq!(int(props::AV1_OUTPUT_COLOR_PRIMARIES), Some(1));
    assert_eq!(boolean(props::AV1_OUTPUT_FULL_RANGE_COLOR), Some(false));
    assert_eq!(
        value_of(&settings, props::AV1_FRAMESIZE),
        Some(PropertyValue::Size {
            width: 2560,
            height: 1440
        })
    );
    assert_eq!(
        value_of(&settings, props::AV1_FRAMERATE),
        Some(PropertyValue::Rate { num: 60, den: 1 })
    );
    // No pre-analysis property is touched when pre-analysis is off.
    assert!(value_of(&settings, props::PA_LOOKAHEAD_BUFFER_DEPTH).is_none());
}

#[test]
fn rate_control_enum_values_are_the_av1_ones() {
    let method = |rate_control| {
        let config = Av1EncoderConfig {
            rate_control,
            pre_analysis: Some(PreAnalysis::default()),
            ..Av1EncoderConfig::default()
        };
        value_of(&config.settings(), props::AV1_RATE_CONTROL_METHOD)
    };
    let vbr = RateControl::Vbr {
        target_bps: 20_000_000,
        peak_bps: 40_000_000,
    };
    let qvbr = RateControl::Qvbr {
        quality_level: 23,
        peak_bps: 40_000_000,
    };
    let hqvbr = RateControl::HighQualityVbr {
        target_bps: 20_000_000,
        peak_bps: 40_000_000,
    };
    assert_eq!(method(vbr), Some(PropertyValue::Int64(2)));
    assert_eq!(method(qvbr), Some(PropertyValue::Int64(4)));
    assert_eq!(method(hqvbr), Some(PropertyValue::Int64(5)));
}

#[test]
fn timestamps_for_60_fps() {
    let config = Av1EncoderConfig::default();
    assert_eq!(
        config.timescale(),
        rc_core::VideoTrackConfig::TIMESCALE_60FPS
    );
    assert_eq!(
        config.frame_duration(),
        rc_core::VideoTrackConfig::FRAME_DURATION_60FPS
    );
    assert_eq!(config.frame_duration_100ns(), 166_667);
    assert_eq!(config.pts_100ns(60), 10_000_000);
    assert_eq!(config.pts_100ns(3), 500_000);
}

#[test]
fn only_key_frame_aligned_header_insertion_is_accepted() {
    let rejection = |header_insertion| {
        let config = Av1EncoderConfig {
            header_insertion,
            ..Av1EncoderConfig::default()
        };
        match config.validate() {
            Err(Error::InvalidConfig(message)) => Some(message),
            _ => None,
        }
    };
    assert_eq!(rejection(HeaderInsertion::KeyFrameAligned), None);
    // Each rejected mode is named, with the mode to use instead.
    let none = rejection(HeaderInsertion::None).expect("None must be rejected");
    assert!(none.contains("header_insertion must be KeyFrameAligned"));
    assert!(none.contains("None"));
    let gop = rejection(HeaderInsertion::GopAligned).expect("GopAligned must be rejected");
    assert!(gop.contains("header_insertion must be KeyFrameAligned"));
    assert!(gop.contains("GopAligned"));
    // The rejected modes still map to the header's values, should one ever
    // be allowed again.
    assert_eq!(HeaderInsertion::None.raw(), 0);
    assert_eq!(HeaderInsertion::GopAligned.raw(), 1);
    assert_eq!(HeaderInsertion::KeyFrameAligned.raw(), 2);
}

#[test]
fn invalid_combinations_are_rejected() {
    let rejected =
        |config: Av1EncoderConfig| matches!(config.validate(), Err(Error::InvalidConfig(_)));
    let lookahead = |depth| {
        Some(PreAnalysis {
            lookahead_depth: depth,
            ..PreAnalysis::default()
        })
    };

    assert!(rejected(Av1EncoderConfig {
        width: 2561,
        ..Av1EncoderConfig::default()
    }));
    assert!(rejected(Av1EncoderConfig {
        rate_control: RateControl::Qvbr {
            quality_level: 23,
            peak_bps: 30_000_000
        },
        ..Av1EncoderConfig::default()
    }));
    assert!(rejected(Av1EncoderConfig {
        b_frames: BFrames {
            pattern: 0,
            max_consecutive: None,
            adaptive_mini_gop: true
        },
        pre_analysis: lookahead(0),
        ..Av1EncoderConfig::default()
    }));
    assert!(rejected(Av1EncoderConfig {
        pre_analysis: Some(PreAnalysis {
            temporal_aq: TemporalAq::Mode2,
            ..PreAnalysis::default()
        }),
        ..Av1EncoderConfig::default()
    }));
    assert!(rejected(Av1EncoderConfig {
        pre_analysis: lookahead(42),
        ..Av1EncoderConfig::default()
    }));
    assert!(rejected(Av1EncoderConfig {
        b_frames: BFrames {
            pattern: 3,
            max_consecutive: Some(1),
            adaptive_mini_gop: false
        },
        ..Av1EncoderConfig::default()
    }));

    assert!(rejected(Av1EncoderConfig {
        header_insertion: HeaderInsertion::None,
        ..Av1EncoderConfig::default()
    }));

    // The combinations the hardware tests exercise must pass.
    let adaptive = Av1EncoderConfig {
        b_frames: BFrames {
            pattern: 0,
            max_consecutive: Some(3),
            adaptive_mini_gop: true,
        },
        pre_analysis: lookahead(11),
        ..Av1EncoderConfig::default()
    };
    adaptive
        .validate()
        .expect("adaptive mini-GOP with lookahead");
    let b_only = Av1EncoderConfig {
        b_frames: BFrames {
            pattern: 2,
            max_consecutive: None,
            adaptive_mini_gop: false,
        },
        ..Av1EncoderConfig::default()
    };
    b_only.validate().expect("B-frames without pre-analysis");
    let caq_with_cqp = Av1EncoderConfig {
        aq_mode: AqMode::Caq,
        ..Av1EncoderConfig::default()
    };
    caq_with_cqp.validate().expect("CAQ with constant QP");
}
