use rc_core::ColorInfo;

use super::*;
use crate::config::FrameRate;

fn config() -> H264EncoderConfig {
    H264EncoderConfig {
        width: 1920,
        height: 1080,
        frame_rate: FrameRate { num: 60, den: 1 },
        target_bitrate: 16_000_000,
        peak_bitrate: 22_000_000,
        buffer_bits: 3_000_000,
        idr_period: 120,
        color: ColorInfo::BT709_LIMITED,
        input_full_timeout: Duration::from_secs(1),
        scale_from: None,
    }
}

#[test]
fn the_input_size_is_the_encoded_size_unless_the_encoder_scales() {
    assert_eq!(config().input_size(), (1920, 1080));
    assert_eq!(config().scaling(), None);
    let same = H264EncoderConfig {
        scale_from: Some((1920, 1080)),
        ..config()
    };
    assert_eq!(same.scaling(), None);
    let scaled = H264EncoderConfig {
        scale_from: Some((2560, 1440)),
        ..config()
    };
    assert!(scaled.validate().is_ok());
    assert_eq!(scaled.input_size(), (2560, 1440));
    assert_eq!(scaled.scaling(), Some((2560, 1440)));
    for broken in [(2561, 1440), (0, 1440), (2560, 0)] {
        let config = H264EncoderConfig {
            scale_from: Some(broken),
            ..config()
        };
        assert!(config.validate().is_err(), "{broken:?}");
    }
}

/// The compressor moves the encoder to its worker thread.
#[test]
fn encoder_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<H264Encoder>();
}

#[test]
fn a_configuration_is_checked_before_amf_sees_it() {
    assert!(config().validate().is_ok());
    for broken in [
        H264EncoderConfig {
            width: 1921,
            ..config()
        },
        H264EncoderConfig {
            height: 0,
            ..config()
        },
        H264EncoderConfig {
            peak_bitrate: 15_000_000,
            ..config()
        },
        H264EncoderConfig {
            target_bitrate: 0,
            ..config()
        },
        H264EncoderConfig {
            buffer_bits: 0,
            ..config()
        },
        H264EncoderConfig {
            idr_period: 0,
            ..config()
        },
    ] {
        assert!(
            matches!(broken.validate(), Err(Error::InvalidConfig(_))),
            "{broken:?}"
        );
    }
}

#[test]
fn usage_is_set_first_and_frames_are_never_skipped() {
    let settings = config().settings();
    assert_eq!(settings[0].prop, props::H264_USAGE);
    let value = |prop| {
        settings
            .iter()
            .find(|s| s.prop == prop)
            .map(|s| s.value.clone())
    };
    assert_eq!(
        value(props::H264_RATE_CONTROL_SKIP_FRAME),
        Some(PropertyValue::Bool(false))
    );
    assert_eq!(
        value(props::H264_B_PIC_PATTERN),
        Some(PropertyValue::Int64(0))
    );
    // SPS and PPS with every IDR picture.
    assert_eq!(
        value(props::H264_HEADER_INSERTION_SPACING),
        value(props::H264_IDR_PERIOD)
    );
    assert_eq!(
        value(props::H264_PEAK_BITRATE),
        Some(PropertyValue::Int64(22_000_000))
    );
}

#[test]
fn timestamps_follow_the_frame_rate() {
    let c = config();
    assert_eq!((c.timescale(), c.frame_duration()), (60_000, 1000));
    assert_eq!(c.pts_100ns(60), 10_000_000);
    assert_eq!(c.pts_100ns(1), 166_667);
}

#[test]
fn an_idr_picture_is_found_by_its_slice() {
    let sps = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2A];
    let pps = [0, 0, 0, 1, 0x68, 0xEE];
    let idr = [0, 0, 1, 0x65, 0x88, 0x84];
    let inter = [0, 0, 0, 1, 0x41, 0x9A];
    assert!(has_idr_slice(&[&sps[..], &pps, &idr].concat()));
    assert!(!has_idr_slice(&inter));
    assert!(!has_idr_slice(&[&sps[..], &pps].concat()));
    assert!(!has_idr_slice(&[]));
}

#[test]
fn the_level_follows_the_picture() {
    let level = |width, height, fps| {
        H264EncoderConfig {
            width,
            height,
            frame_rate: FrameRate { num: fps, den: 1 },
            ..config()
        }
        .level()
    };
    assert_eq!(level(1280, 720, 60), props::h264::LEVEL_4_2);
    assert_eq!(level(1920, 1080, 60), props::h264::LEVEL_4_2);
    assert_eq!(level(2560, 1070, 60), props::h264::LEVEL_5_1);
    assert_eq!(level(2560, 1440, 60), props::h264::LEVEL_5_1);
    assert_eq!(level(3440, 1440, 60), props::h264::LEVEL_5_2);
    assert_eq!(level(3840, 2160, 30), props::h264::LEVEL_5_1);
    assert_eq!(level(3840, 2160, 60), props::h264::LEVEL_5_2);
}
