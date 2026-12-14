//! The settings of the H.264 encoder and the AMF properties they become.

use std::time::Duration;

use rc_core::{ColorInfo, ColorRange};

use crate::config::{FrameRate, Required, Setting, color_profile};
use crate::error::Error;
use crate::ffi::variant::PropertyValue;
use crate::props;

/// Settings of an [`H264Encoder`]: High profile, 8-bit 4:2:0, the Quality
/// preset, peak-constrained VBR, no B-frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub frame_rate: FrameRate,
    /// Average bit rate in bits per second.
    pub target_bitrate: u64,
    /// The rate the stream's buffer drains at, in bits per second: the highest bit rate over
    /// a long stretch.
    pub peak_bitrate: u64,
    /// Size of the stream's buffer (VBV) in bits, and the most one frame may hold. After a
    /// quiet stretch the encoder may spend all of it at once, so one second is meant to hold
    /// at most `peak_bitrate + buffer_bits` bits. The hardware does not keep to that exactly:
    /// measured, a second held up to a third more than `peak_bitrate`.
    pub buffer_bits: u64,
    /// Frames from one IDR picture to the next. Each carries SPS and PPS.
    pub idr_period: u32,
    /// Written into the stream's VUI.
    pub color: ColorInfo,
    /// How long `submit` retries on `AMF_INPUT_FULL` before it reports
    /// [`Error::Overloaded`].
    pub input_full_timeout: Duration,
    /// Width and height of the input textures when they are not `width` x
    /// `height`: the encoder scales every frame. `None`: the input has the
    /// encoded size.
    pub scale_from: Option<(u32, u32)>,
}

impl H264EncoderConfig {
    /// Checks what AMF would reject or silently change.
    pub fn validate(&self) -> Result<(), Error> {
        let invalid = |message| Err(Error::InvalidConfig(message));
        if self.width == 0
            || self.height == 0
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return invalid("width and height must be even and non-zero (NV12)");
        }
        if i32::try_from(self.width).is_err() || i32::try_from(self.height).is_err() {
            return invalid("width or height is out of range");
        }
        if self.frame_rate.num == 0 || self.frame_rate.den == 0 {
            return invalid("frame rate must be a positive fraction");
        }
        if self.target_bitrate == 0 || self.peak_bitrate < self.target_bitrate {
            return invalid("the peak bit rate must be at least the target, which must not be 0");
        }
        if i64::try_from(self.peak_bitrate).is_err() {
            return invalid("bit rate is out of range");
        }
        if self.buffer_bits == 0 || i64::try_from(self.buffer_bits).is_err() {
            return invalid("the buffer size must not be 0 and must be in range");
        }
        if self.idr_period == 0 {
            return invalid("the IDR period must not be 0");
        }
        if let Some((width, height)) = self.scale_from
            && (width == 0
                || height == 0
                || !width.is_multiple_of(2)
                || !height.is_multiple_of(2)
                || i32::try_from(width).is_err()
                || i32::try_from(height).is_err())
        {
            return invalid("the size to scale from must be even, non-zero and in range");
        }
        Ok(())
    }

    /// The lowest of the levels 4.2, 5.1 and 5.2 that holds the picture at its frame rate
    /// (frame size and macroblocks per second, ITU-T H.264 table A-1). 1920x1080 at 60 fps is
    /// level 4.2, 2560x1440 at 60 fps is level 5.1.
    pub(super) fn level(&self) -> i64 {
        let macroblocks = u64::from(self.width.div_ceil(16)) * u64::from(self.height.div_ceil(16));
        let per_second = (macroblocks * u64::from(self.frame_rate.num))
            .div_ceil(u64::from(self.frame_rate.den.max(1)));
        if macroblocks <= 8_704 && per_second <= 522_240 {
            props::h264::LEVEL_4_2
        } else if macroblocks <= 36_864 && per_second <= 983_040 {
            props::h264::LEVEL_5_1
        } else {
            props::h264::LEVEL_5_2
        }
    }

    /// Width and height of the textures `submit` takes.
    #[must_use]
    pub fn input_size(&self) -> (u32, u32) {
        self.scale_from.unwrap_or((self.width, self.height))
    }

    /// The input size, if the encoder has to scale it.
    pub(super) fn scaling(&self) -> Option<(u32, u32)> {
        self.scale_from
            .filter(|size| *size != (self.width, self.height))
    }

    /// Presentation time of frame `frame_index` in AMF's 100 ns units.
    pub(super) fn pts_100ns(&self, frame_index: u64) -> i64 {
        let ticks = u128::from(frame_index)
            * u128::from(rc_core::TICKS_PER_SECOND.unsigned_abs())
            * u128::from(self.frame_rate.den);
        let num = u128::from(self.frame_rate.num.max(1));
        i64::try_from((ticks + num / 2) / num).unwrap_or(i64::MAX)
    }

    /// Units per second of packet timestamps: one frame lasts
    /// [`Self::frame_duration`] of them. 60 000 for 60 fps.
    #[must_use]
    pub fn timescale(&self) -> u32 {
        self.frame_rate.num.saturating_mul(1000)
    }

    /// Packet duration in [`Self::timescale`] units. 1000 for 60 fps.
    #[must_use]
    pub fn frame_duration(&self) -> u32 {
        self.frame_rate.den.saturating_mul(1000)
    }

    /// The properties to set on the component before `Init`, in order.
    /// `Usage` comes first because setting it resets all the others.
    pub(super) fn settings(&self) -> Vec<Setting> {
        use PropertyValue::{Bool, Int64};
        let mut out = Vec::with_capacity(32);
        let mut set = |prop, value, required| {
            out.push(Setting {
                prop,
                value,
                required,
            });
        };
        let bits = |bps: u64| Int64(i64::try_from(bps).unwrap_or(i64::MAX));

        set(
            props::H264_USAGE,
            Int64(props::h264::USAGE_TRANSCODING),
            Required::Yes,
        );
        set(
            props::H264_FRAMESIZE,
            PropertyValue::Size {
                width: i32::try_from(self.width).unwrap_or(i32::MAX),
                height: i32::try_from(self.height).unwrap_or(i32::MAX),
            },
            Required::Yes,
        );
        set(
            props::H264_FRAMERATE,
            PropertyValue::Rate {
                num: self.frame_rate.num,
                den: self.frame_rate.den,
            },
            Required::Yes,
        );
        set(
            props::H264_PROFILE,
            Int64(props::h264::PROFILE_HIGH),
            Required::Yes,
        );
        set(props::H264_PROFILE_LEVEL, Int64(self.level()), Required::No);
        set(
            props::H264_QUALITY_PRESET,
            Int64(props::h264::QUALITY_PRESET_QUALITY),
            Required::Yes,
        );
        // poll() must never block: QueryOutput returns at once.
        set(props::H264_QUERY_TIMEOUT, Int64(0), Required::Yes);
        set(props::H264_LOWLATENCY_MODE, Bool(false), Required::No);
        set(props::H264_PRE_ANALYSIS_ENABLE, Bool(false), Required::No);
        set(
            props::H264_CABAC_ENABLE,
            Int64(props::h264::CODING_CABAC),
            Required::No,
        );
        set(props::H264_DE_BLOCKING_FILTER, Bool(true), Required::No);

        set(
            props::H264_RATE_CONTROL_METHOD,
            Int64(props::h264::RATE_CONTROL_PEAK_CONSTRAINED_VBR),
            Required::Yes,
        );
        set(
            props::H264_TARGET_BITRATE,
            bits(self.target_bitrate),
            Required::Yes,
        );
        set(
            props::H264_PEAK_BITRATE,
            bits(self.peak_bitrate),
            Required::Yes,
        );
        set(
            props::H264_VBV_BUFFER_SIZE,
            bits(self.buffer_bits),
            Required::Yes,
        );
        // The encoder alone lets a key frame after a quiet stretch be several times the
        // buffer (measured: 9 Mbit with a buffer of 3 Mbit), so no frame may be larger than it.
        set(
            props::H264_MAX_AU_SIZE,
            bits(self.buffer_bits),
            Required::No,
        );
        set(props::H264_ENFORCE_HRD, Bool(true), Required::Yes);
        set(props::H264_FILLER_DATA_ENABLE, Bool(false), Required::Yes);
        // Every frame is encoded: the file keeps the source's frame count.
        set(
            props::H264_RATE_CONTROL_SKIP_FRAME,
            Bool(false),
            Required::Yes,
        );
        // No variance-based adaptive quantisation. It moves bits from texture to flat areas,
        // and the service encodes the copy again with an adaptive quantiser of its own.
        // Measured 2026-12-13 on two 1440p clips of a racing game scaled to 1080p, the same
        // encoder at the same bit rate: off 95.1 against on 92.8 VMAF (1st percentile 86.9
        // against 83.5, PSNR-Y +0.7 dB), and 90.7 against 87.2 (77.9 against 73.3, +1.1 dB)
        // on the harder clip; after a second encode at 10 Mbit/s, as X makes one, 85.8
        // against 84.4 and 77.1 against 75.0. Pre-analysis (with or without temporal or
        // perceptual AQ) measured the same as this; B-frames and high-quality VBR worse; the
        // High Quality preset, the high-quality usage and the motion boost changed nothing.
        set(props::H264_ENABLE_VBAQ, Bool(false), Required::No);

        // Presentation order out, `pts == dts`.
        set(props::H264_B_PIC_PATTERN, Int64(0), Required::No);
        let period = Int64(i64::from(self.idr_period));
        set(props::H264_IDR_PERIOD, period.clone(), Required::Yes);
        set(props::H264_HEADER_INSERTION_SPACING, period, Required::Yes);

        if let Some(profile) = color_profile(self.color) {
            set(
                props::H264_OUTPUT_COLOR_PROFILE,
                Int64(profile),
                Required::Yes,
            );
        }
        set(
            props::H264_OUTPUT_TRANSFER_CHARACTERISTIC,
            Int64(i64::from(self.color.transfer)),
            Required::Yes,
        );
        set(
            props::H264_OUTPUT_COLOR_PRIMARIES,
            Int64(i64::from(self.color.primaries)),
            Required::Yes,
        );
        set(
            props::H264_OUTPUT_FULL_RANGE_COLOR,
            Bool(self.color.range == ColorRange::Full),
            Required::Yes,
        );
        out
    }
}
