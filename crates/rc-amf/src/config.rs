//! Encoder configuration: every knob a quality sweep needs, and its mapping
//! to AMF properties.

use core::time::Duration;

use rc_core::{ColorInfo, ColorRange, OutputFormat};

use crate::error::Error;
use crate::ffi::variant::PropertyValue;
use crate::props::{self, Prop};

/// Frames per second as a fraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    pub num: u32,
    pub den: u32,
}

/// `AMF_VIDEO_ENCODER_AV1_USAGE_ENUM`: the preset AMF starts from. Every
/// setting in [`Av1EncoderConfig`] is applied on top of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    Transcoding,
    LowLatency,
    UltraLowLatency,
    Webcam,
    HighQuality,
    LowLatencyHighQuality,
}

/// `AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_ENUM`: speed against quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPreset {
    Speed,
    Balanced,
    Quality,
    HighQuality,
}

/// `AMF_VIDEO_ENCODER_AV1_ENCODING_LATENCY_MODE_ENUM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyMode {
    /// No latency requirement; the encoder balances speed and power.
    None,
    PowerSavingRealTime,
    RealTime,
    LowestLatency,
}

/// `AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE_ENUM`: when the sequence
/// header is repeated in-band.
///
/// Only [`KeyFrameAligned`](Self::KeyFrameAligned) is accepted. A packet is
/// a sync point only if it carries the sequence header (see the crate
/// documentation), so every key frame has to carry one;
/// [`Av1EncoderConfig::validate`] rejects the other two modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderInsertion {
    /// Rejected. *Measured*: only the first frame of the stream carries the
    /// header, so no later key frame is reported as a sync point.
    None,
    /// Rejected: the mode promises a header per GOP, not per key frame.
    /// (*Measured* on the RX 9070 XT it does put one on forced key frames
    /// too, but nothing guarantees that.)
    GopAligned,
    /// With every key frame, including forced ones.
    KeyFrameAligned,
}

/// `AMF_VIDEO_ENCODER_AV1_AQ_MODE_ENUM`: the encoder's own adaptive
/// quantisation. It works without pre-analysis and with every rate control
/// method, constant QP included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AqMode {
    None,
    /// Content adaptive quantisation.
    Caq,
}

/// `AMF_PA_TAQ_MODE_ENUM`: temporal adaptive quantisation (needs lookahead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporalAq {
    None,
    /// Documented as suited to non-gaming content.
    Mode1,
    /// Documented as suited to gaming content.
    Mode2,
}

/// `AMF_PA_PAQ_MODE_ENUM`: perceptual adaptive quantisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerceptualAq {
    None,
    Caq,
}

/// `AMF_PA_CAQ_STRENGTH_ENUM`: strength of [`PerceptualAq::Caq`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaqStrength {
    Low,
    Medium,
    High,
}

/// Rate control method and its parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Constant quantiser. Q indexes are AV1 `base_q_idx` values, 1..=255,
    /// lower is better quality.
    Cqp {
        q_intra: u8,
        q_inter: u8,
        /// Used for B-frames only.
        q_inter_b: u8,
    },
    /// Peak-constrained VBR, bits per second.
    Vbr { target_bps: u64, peak_bps: u64 },
    /// Quality-defined VBR: holds `quality_level` (1..=51) while staying
    /// under `peak_bps`. A higher level spends more bits (measured on the
    /// RX 9070 XT; the opposite of a QP). Needs pre-analysis: without it
    /// `Init` fails.
    Qvbr { quality_level: u8, peak_bps: u64 },
    /// AMF's "high quality" VBR. Needs pre-analysis: without it `Init`
    /// fails. Measured at 105 fps for 1440p on the RX 9070 XT at the Quality
    /// preset, against 180 fps for the other methods.
    HighQualityVbr { target_bps: u64, peak_bps: u64 },
}

/// B-frame settings (RDNA 4 / VCN 5 only; see `Av1Capabilities::b_frames`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BFrames {
    /// `Av1BPicturesPattern`: B-frames between two reference frames. 0 turns
    /// B-frames off.
    pub pattern: u8,
    /// `Av1MaxConsecutiveBPictures`: the upper bound the encoder allocates
    /// for. `None` lets AMF derive it (the pattern, or 3 with adaptive
    /// mini-GOP).
    pub max_consecutive: Option<u8>,
    /// `Av1AdaptiveMiniGop`: let pre-analysis pick the B-frame count per
    /// mini-GOP. Needs pre-analysis with a lookahead of at least 1.
    pub adaptive_mini_gop: bool,
}

impl BFrames {
    /// No B-frames.
    pub const OFF: Self = Self {
        pattern: 0,
        max_consecutive: None,
        adaptive_mini_gop: false,
    };

    /// `true` if any B-frame feature is requested.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.pattern > 0 || self.adaptive_mini_gop
    }
}

/// Pre-analysis settings. Pre-analysis runs on the GPU's 3D/compute engine,
/// so unlike the encoder block itself it competes with the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreAnalysis {
    /// `PALookAheadBufferDepth`, 0..=41 frames. Adds that many frames of
    /// output delay.
    pub lookahead_depth: u8,
    pub temporal_aq: TemporalAq,
    pub perceptual_aq: PerceptualAq,
    pub caq_strength: CaqStrength,
    /// `PASceneChangeDetectionEnable`. May insert key frames outside the GOP
    /// cadence; they are reported as sync points like any other key frame.
    pub scene_change_detection: bool,
    /// `PAHighMotionQualityBoostMode` = auto. Needs lookahead.
    pub high_motion_quality_boost: bool,
}

impl Default for PreAnalysis {
    /// Pre-analysis switched on with nothing else: no lookahead, no adaptive
    /// quantisation, AMF's default scene change detection.
    fn default() -> Self {
        Self {
            lookahead_depth: 0,
            temporal_aq: TemporalAq::None,
            perceptual_aq: PerceptualAq::None,
            caq_strength: CaqStrength::Medium,
            scene_change_detection: true,
            high_motion_quality_boost: false,
        }
    }
}

/// Configuration of [`crate::Av1Encoder`].
///
/// [`Default`] is the conservative configuration: the hardware encoder block
/// alone (no pre-analysis, no B-frames), constant QP, the Quality preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub frame_rate: FrameRate,
    /// Distance between automatic key frames, in frames. 0 means only the
    /// first frame is a key frame.
    pub gop_length: u32,
    pub usage: Usage,
    pub quality_preset: QualityPreset,
    pub rate_control: RateControl,
    pub b_frames: BFrames,
    /// `None` keeps pre-analysis off.
    pub pre_analysis: Option<PreAnalysis>,
    pub aq_mode: AqMode,
    /// `Av1ScreenContentTools`: allows palette mode.
    pub screen_content_tools: bool,
    /// `Av1PaletteMode`: only effective with `screen_content_tools`.
    pub palette_mode: bool,
    /// `Av1HighMotionQualityBoost`.
    pub high_motion_quality_boost: bool,
    /// `Av1MaxNumRefFrames`.
    pub max_reference_frames: u8,
    pub latency_mode: LatencyMode,
    pub header_insertion: HeaderInsertion,
    /// `Av1FillerData`: pad the stream to hold a constant bitrate.
    pub filler_data: bool,
    /// Colour description signalled in the sequence header. The encoder does
    /// no colour conversion: the NV12 input must already be in this space.
    pub color: ColorInfo,
    /// How long [`crate::Av1Encoder::submit`] may wait on `AMF_INPUT_FULL`
    /// before it gives up with [`Error::Overloaded`].
    pub input_full_timeout: Duration,
}

impl Default for Av1EncoderConfig {
    fn default() -> Self {
        let format = OutputFormat::QHD_60;
        Self {
            width: format.width,
            height: format.height,
            frame_rate: FrameRate {
                num: format.fps,
                den: 1,
            },
            gop_length: 120,
            usage: Usage::Transcoding,
            quality_preset: QualityPreset::Quality,
            // Placeholder quality: the real values come from VMAF sweeps.
            rate_control: RateControl::Cqp {
                q_intra: 80,
                q_inter: 96,
                q_inter_b: 112,
            },
            b_frames: BFrames::OFF,
            pre_analysis: None,
            aq_mode: AqMode::None,
            screen_content_tools: true,
            palette_mode: true,
            high_motion_quality_boost: false,
            max_reference_frames: 1,
            latency_mode: LatencyMode::None,
            header_insertion: HeaderInsertion::KeyFrameAligned,
            filler_data: false,
            color: ColorInfo::BT709_LIMITED,
            input_full_timeout: Duration::from_millis(16),
        }
    }
}

impl Usage {
    const fn raw(self) -> i64 {
        match self {
            Self::Transcoding => 0,
            Self::LowLatency => 1,
            Self::UltraLowLatency => 2,
            Self::Webcam => 3,
            Self::HighQuality => 4,
            Self::LowLatencyHighQuality => 5,
        }
    }
}

impl QualityPreset {
    const fn raw(self) -> i64 {
        match self {
            Self::HighQuality => 0,
            Self::Quality => 30,
            Self::Balanced => 70,
            Self::Speed => 100,
        }
    }
}

impl LatencyMode {
    const fn raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::PowerSavingRealTime => 1,
            Self::RealTime => 2,
            Self::LowestLatency => 3,
        }
    }
}

impl HeaderInsertion {
    const fn raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::GopAligned => 1,
            Self::KeyFrameAligned => 2,
        }
    }
}

impl AqMode {
    const fn raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Caq => 1,
        }
    }
}

impl TemporalAq {
    const fn raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Mode1 => 1,
            Self::Mode2 => 2,
        }
    }
}

impl PerceptualAq {
    const fn raw(self) -> i64 {
        match self {
            Self::None => 0,
            Self::Caq => 1,
        }
    }
}

impl CaqStrength {
    const fn raw(self) -> i64 {
        match self {
            Self::Low => 0,
            Self::Medium => 1,
            Self::High => 2,
        }
    }
}

/// `AMF_VIDEO_CONVERTER_COLOR_PROFILE_ENUM` for a matrix and range, where AMF
/// has one. The profile is how AMF names "matrix plus range" as one value.
pub(crate) fn color_profile(color: ColorInfo) -> Option<i64> {
    match (color.matrix, color.range) {
        (5 | 6, ColorRange::Limited) => Some(0),
        (1, ColorRange::Limited) => Some(1),
        (9, ColorRange::Limited) => Some(2),
        (5 | 6, ColorRange::Full) => Some(3),
        (1, ColorRange::Full) => Some(7),
        (9, ColorRange::Full) => Some(8),
        _ => None,
    }
}

/// One property to set, and whether the runtime may lack it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Setting {
    pub(crate) prop: Prop,
    pub(crate) value: PropertyValue,
    pub(crate) required: Required,
}

/// Whether a rejected property fails encoder creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Required {
    /// The caller asked for this; a rejection is an error.
    Yes,
    /// A defensive default the encoder already has, or a setting an older
    /// runtime may not know. A rejection is logged and ignored.
    No,
}

impl Av1EncoderConfig {
    /// Checks the configuration for combinations AMF documents as invalid,
    /// so they fail here with a clear message instead of being silently
    /// ignored or stalling the encoder.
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
            return invalid("frame rate numerator and denominator must be non-zero");
        }
        if self.max_reference_frames == 0 {
            return invalid("max_reference_frames must be at least 1");
        }
        if self.input_full_timeout > Duration::from_secs(1) {
            return invalid("input_full_timeout above one second defeats its purpose");
        }
        match self.header_insertion {
            HeaderInsertion::KeyFrameAligned => {}
            HeaderInsertion::None => {
                return invalid(
                    "header_insertion must be KeyFrameAligned: with None only the first key \
                     frame carries the sequence header, so no later packet is a sync point",
                );
            }
            HeaderInsertion::GopAligned => {
                return invalid(
                    "header_insertion must be KeyFrameAligned: GopAligned does not promise \
                     the sequence header on forced and scene-change key frames",
                );
            }
        }
        let lookahead = self.pre_analysis.map(|pa| pa.lookahead_depth);
        match self.rate_control {
            RateControl::Cqp {
                q_intra,
                q_inter,
                q_inter_b,
            } => {
                if q_intra == 0 || q_inter == 0 || q_inter_b == 0 {
                    return invalid("CQP q indexes must be in 1..=255");
                }
            }
            RateControl::Vbr {
                target_bps,
                peak_bps,
            }
            | RateControl::HighQualityVbr {
                target_bps,
                peak_bps,
            } => {
                if target_bps == 0 || peak_bps < target_bps {
                    return invalid("VBR needs 0 < target_bps <= peak_bps");
                }
                if matches!(self.rate_control, RateControl::HighQualityVbr { .. })
                    && lookahead.is_none()
                {
                    return invalid("high-quality VBR requires pre-analysis");
                }
            }
            RateControl::Qvbr {
                quality_level,
                peak_bps,
            } => {
                if !(1..=51).contains(&quality_level) {
                    return invalid("QVBR quality level must be in 1..=51");
                }
                if peak_bps == 0 {
                    return invalid("QVBR needs a non-zero peak bitrate");
                }
                if lookahead.is_none() {
                    return invalid("QVBR requires pre-analysis");
                }
            }
        }
        if self.b_frames.pattern > 127 || self.b_frames.max_consecutive.is_some_and(|n| n > 127) {
            return invalid("B-frame counts must be in 0..=127");
        }
        if self
            .b_frames
            .max_consecutive
            .is_some_and(|max| max < self.b_frames.pattern)
        {
            return invalid("max_consecutive B-frames is below the B-frame pattern");
        }
        if self.b_frames.adaptive_mini_gop && lookahead.is_none_or(|depth| depth == 0) {
            return invalid("adaptive mini-GOP requires pre-analysis with lookahead >= 1");
        }
        if let Some(pa) = self.pre_analysis {
            if pa.lookahead_depth > 41 {
                return invalid("pre-analysis lookahead depth must be in 0..=41");
            }
            if pa.temporal_aq != TemporalAq::None && pa.lookahead_depth == 0 {
                return invalid("temporal AQ requires lookahead >= 1");
            }
            if pa.high_motion_quality_boost && pa.lookahead_depth == 0 {
                return invalid("pre-analysis high-motion boost requires lookahead >= 1");
            }
        }
        Ok(())
    }

    /// Duration of one frame in AMF's 100 ns units, rounded to nearest.
    pub(crate) fn frame_duration_100ns(&self) -> i64 {
        self.pts_100ns(1)
    }

    /// Presentation time of frame `frame_index` in AMF's 100 ns units.
    pub(crate) fn pts_100ns(&self, frame_index: u64) -> i64 {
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
    /// `Av1Usage` comes first because setting it resets all the others.
    pub(crate) fn settings(&self) -> Vec<Setting> {
        use PropertyValue::{Bool, Int64};
        let mut out = Vec::with_capacity(48);
        let mut set = |prop, value, required| {
            out.push(Setting {
                prop,
                value,
                required,
            });
        };
        let bits = |bps: u64| Int64(i64::try_from(bps).unwrap_or(i64::MAX));

        set(props::AV1_USAGE, Int64(self.usage.raw()), Required::Yes);
        set(
            props::AV1_FRAMESIZE,
            PropertyValue::Size {
                width: i32::try_from(self.width).unwrap_or(i32::MAX),
                height: i32::try_from(self.height).unwrap_or(i32::MAX),
            },
            Required::Yes,
        );
        set(
            props::AV1_FRAMERATE,
            PropertyValue::Rate {
                num: self.frame_rate.num,
                den: self.frame_rate.den,
            },
            Required::Yes,
        );
        set(
            props::AV1_PROFILE,
            Int64(props::AV1_PROFILE_MAIN),
            Required::No,
        );
        set(
            props::AV1_COLOR_BIT_DEPTH,
            Int64(props::COLOR_BIT_DEPTH_8),
            Required::No,
        );
        set(
            props::AV1_QUALITY_PRESET,
            Int64(self.quality_preset.raw()),
            Required::Yes,
        );
        set(
            props::AV1_ENCODING_LATENCY_MODE,
            Int64(self.latency_mode.raw()),
            Required::Yes,
        );
        // poll() must never block: QueryOutput returns at once.
        set(props::AV1_QUERY_TIMEOUT, Int64(0), Required::Yes);

        set(
            props::AV1_SCREEN_CONTENT_TOOLS,
            Bool(self.screen_content_tools),
            Required::Yes,
        );
        set(
            props::AV1_PALETTE_MODE,
            Bool(self.screen_content_tools && self.palette_mode),
            Required::Yes,
        );
        set(
            props::AV1_MAX_NUM_REFRAMES,
            Int64(i64::from(self.max_reference_frames)),
            Required::Yes,
        );
        set(
            props::AV1_HIGH_MOTION_QUALITY_BOOST,
            Bool(self.high_motion_quality_boost),
            Required::Yes,
        );

        // Pre-analysis is switched explicitly both ways: several usages turn
        // it on by default.
        set(
            props::AV1_PRE_ANALYSIS_ENABLE,
            Bool(self.pre_analysis.is_some()),
            Required::Yes,
        );
        if let Some(pa) = self.pre_analysis {
            set(
                props::PA_LOOKAHEAD_BUFFER_DEPTH,
                Int64(i64::from(pa.lookahead_depth)),
                Required::Yes,
            );
            set(
                props::PA_TAQ_MODE,
                Int64(pa.temporal_aq.raw()),
                Required::Yes,
            );
            set(
                props::PA_PAQ_MODE,
                Int64(pa.perceptual_aq.raw()),
                Required::Yes,
            );
            if pa.perceptual_aq != PerceptualAq::None {
                set(
                    props::PA_CAQ_STRENGTH,
                    Int64(pa.caq_strength.raw()),
                    Required::Yes,
                );
            }
            set(
                props::PA_SCENE_CHANGE_DETECTION_ENABLE,
                Bool(pa.scene_change_detection),
                Required::Yes,
            );
            set(
                props::PA_HIGH_MOTION_QUALITY_BOOST_MODE,
                Int64(i64::from(pa.high_motion_quality_boost)),
                Required::Yes,
            );
        }

        match self.rate_control {
            RateControl::Cqp {
                q_intra,
                q_inter,
                q_inter_b,
            } => {
                set(
                    props::AV1_RATE_CONTROL_METHOD,
                    Int64(props::rate_control::CONSTANT_QP),
                    Required::Yes,
                );
                set(
                    props::AV1_Q_INDEX_INTRA,
                    Int64(i64::from(q_intra)),
                    Required::Yes,
                );
                set(
                    props::AV1_Q_INDEX_INTER,
                    Int64(i64::from(q_inter)),
                    Required::Yes,
                );
                // Only matters with B-frames; runtimes without AV1 B-frame
                // support do not know the property.
                let required = if self.b_frames.enabled() {
                    Required::Yes
                } else {
                    Required::No
                };
                set(
                    props::AV1_Q_INDEX_INTER_B,
                    Int64(i64::from(q_inter_b)),
                    required,
                );
            }
            RateControl::Vbr {
                target_bps,
                peak_bps,
            } => {
                set(
                    props::AV1_RATE_CONTROL_METHOD,
                    Int64(props::rate_control::PEAK_CONSTRAINED_VBR),
                    Required::Yes,
                );
                set(props::AV1_TARGET_BITRATE, bits(target_bps), Required::Yes);
                set(props::AV1_PEAK_BITRATE, bits(peak_bps), Required::Yes);
            }
            RateControl::HighQualityVbr {
                target_bps,
                peak_bps,
            } => {
                set(
                    props::AV1_RATE_CONTROL_METHOD,
                    Int64(props::rate_control::HIGH_QUALITY_VBR),
                    Required::Yes,
                );
                set(props::AV1_TARGET_BITRATE, bits(target_bps), Required::Yes);
                set(props::AV1_PEAK_BITRATE, bits(peak_bps), Required::Yes);
            }
            RateControl::Qvbr {
                quality_level,
                peak_bps,
            } => {
                set(
                    props::AV1_RATE_CONTROL_METHOD,
                    Int64(props::rate_control::QUALITY_VBR),
                    Required::Yes,
                );
                set(
                    props::AV1_QVBR_QUALITY_LEVEL,
                    Int64(i64::from(quality_level)),
                    Required::Yes,
                );
                // QVBR treats the bitrate as a ceiling; target and peak are
                // both set to it so neither is left at a usage default.
                set(props::AV1_TARGET_BITRATE, bits(peak_bps), Required::Yes);
                set(props::AV1_PEAK_BITRATE, bits(peak_bps), Required::Yes);
            }
        }
        set(props::AV1_AQ_MODE, Int64(self.aq_mode.raw()), Required::Yes);
        // A recorder has no decoder buffer to protect and must emit every
        // frame: no HRD enforcement, no rate-control frame skipping.
        set(props::AV1_ENFORCE_HRD, Bool(false), Required::No);
        set(
            props::AV1_RATE_CONTROL_SKIP_FRAME,
            Bool(false),
            Required::No,
        );
        set(
            props::AV1_FILLER_DATA,
            Bool(self.filler_data),
            Required::Yes,
        );

        set(
            props::AV1_GOP_SIZE,
            Int64(i64::from(self.gop_length)),
            Required::Yes,
        );
        set(
            props::AV1_HEADER_INSERTION_MODE,
            Int64(self.header_insertion.raw()),
            Required::Yes,
        );

        if self.b_frames.enabled() {
            if let Some(max) = self.b_frames.max_consecutive {
                set(
                    props::AV1_MAX_CONSECUTIVE_BPICTURES,
                    Int64(i64::from(max)),
                    Required::Yes,
                );
            }
            set(
                props::AV1_B_PIC_PATTERN,
                Int64(i64::from(self.b_frames.pattern)),
                Required::Yes,
            );
            set(
                props::AV1_ADAPTIVE_MINIGOP,
                Bool(self.b_frames.adaptive_mini_gop),
                Required::Yes,
            );
        } else {
            // Explicitly off, in case a usage preset enables them. Runtimes
            // without AV1 B-frame support do not know these properties.
            set(props::AV1_B_PIC_PATTERN, Int64(0), Required::No);
            set(props::AV1_ADAPTIVE_MINIGOP, Bool(false), Required::No);
        }

        // Colour signalling. The ISO/IEC 23091-2 code points in `ColorInfo`
        // are the values of AMF's primaries and transfer enums.
        if let Some(profile) = color_profile(self.color) {
            set(
                props::AV1_OUTPUT_COLOR_PROFILE,
                Int64(profile),
                Required::Yes,
            );
        }
        set(
            props::AV1_OUTPUT_TRANSFER_CHARACTERISTIC,
            Int64(i64::from(self.color.transfer)),
            Required::Yes,
        );
        set(
            props::AV1_OUTPUT_COLOR_PRIMARIES,
            Int64(i64::from(self.color.primaries)),
            Required::Yes,
        );
        set(
            props::AV1_OUTPUT_FULL_RANGE_COLOR,
            Bool(self.color.range == ColorRange::Full),
            Required::Yes,
        );
        out
    }
}

#[cfg(test)]
mod tests;
