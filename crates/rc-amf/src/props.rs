//! AMF property names.
//!
//! Every AV1 encoder name and enum value is taken from `VideoEncoderAV1.h`,
//! every pre-analysis one from `PreAnalysis.h`. The H.264 and HEVC encoders
//! use different names *and different enum values* for the same concepts, so
//! nothing AV1 may be copied from `VideoEncoderVCE.h` or
//! `VideoEncoderHEVC.h`. The H.264 names and values, all prefixed `H264_`
//! or in [`h264`], are from `VideoEncoderVCE.h`.

use windows::core::PCWSTR;

/// A property name in both forms: readable for errors, wide for AMF.
#[derive(Clone, Copy)]
pub(crate) struct Prop {
    pub(crate) name: &'static str,
    pub(crate) wide: PCWSTR,
}

impl core::fmt::Debug for Prop {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name)
    }
}

impl PartialEq for Prop {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

macro_rules! props {
    ($($(#[$doc:meta])* $ident:ident = $name:literal;)*) => {
        $(
            $(#[$doc])*
            pub(crate) const $ident: Prop = Prop {
                name: $name,
                wide: windows::core::w!($name),
            };
        )*
    };
}

/// `AMFVideoEncoder_AV1`: the component id of the hardware AV1 encoder.
pub(crate) const ENCODER_AV1_ID: PCWSTR = windows::core::w!("AMFVideoEncoderHW_AV1");

props! {
    // Static properties (set before Init).
    AV1_USAGE = "Av1Usage";
    AV1_FRAMESIZE = "Av1FrameSize";
    AV1_COLOR_BIT_DEPTH = "Av1ColorBitDepth";
    AV1_PROFILE = "Av1Profile";
    AV1_QUALITY_PRESET = "Av1QualityPreset";
    AV1_ENCODING_LATENCY_MODE = "Av1EncodingLatencyMode";
    AV1_QUERY_TIMEOUT = "Av1QueryTimeout";
    AV1_SCREEN_CONTENT_TOOLS = "Av1ScreenContentTools";
    AV1_RATE_CONTROL_METHOD = "Av1RateControlMethod";
    AV1_QVBR_QUALITY_LEVEL = "Av1QvbrQualityLevel";
    AV1_PRE_ANALYSIS_ENABLE = "Av1EnablePreAnalysis";
    AV1_HIGH_MOTION_QUALITY_BOOST = "Av1HighMotionQualityBoost";
    AV1_AQ_MODE = "Av1AQMode";
    AV1_MAX_NUM_REFRAMES = "Av1MaxNumRefFrames";
    AV1_EXTRA_DATA = "Av1ExtraData";

    // Dynamic properties.
    AV1_PALETTE_MODE = "Av1PaletteMode";
    AV1_FRAMERATE = "Av1FrameRate";
    AV1_ENFORCE_HRD = "Av1EnforceHRD";
    AV1_FILLER_DATA = "Av1FillerData";
    AV1_TARGET_BITRATE = "Av1TargetBitrate";
    AV1_PEAK_BITRATE = "Av1PeakBitrate";
    AV1_Q_INDEX_INTRA = "Av1QIndex_Intra";
    AV1_Q_INDEX_INTER = "Av1QIndex_Inter";
    AV1_Q_INDEX_INTER_B = "Av1QIndex_Inter_B";
    AV1_RATE_CONTROL_SKIP_FRAME = "Av1RateControlSkipFrameEnable";
    AV1_GOP_SIZE = "Av1GOPSize";
    AV1_HEADER_INSERTION_MODE = "Av1HeaderInsertionMode";

    // Colour signalling.
    AV1_OUTPUT_COLOR_PROFILE = "Av1OutputColorProfile";
    AV1_OUTPUT_TRANSFER_CHARACTERISTIC = "Av1OutputColorTransferChar";
    AV1_OUTPUT_COLOR_PRIMARIES = "Av1OutputColorPrimaries";
    /// `AMF_VIDEO_ENCODER_AV1_OUTPUT_FULL_RANGE_COLOR`.
    AV1_OUTPUT_FULL_RANGE_COLOR = "Av1NominalRange";

    // B-frames (VCN 5).
    AV1_MAX_CONSECUTIVE_BPICTURES = "Av1MaxConsecutiveBPictures";
    AV1_B_PIC_PATTERN = "Av1BPicturesPattern";
    AV1_ADAPTIVE_MINIGOP = "Av1AdaptiveMiniGop";

    // Per-frame input property and per-buffer output property.
    AV1_FORCE_FRAME_TYPE = "Av1ForceFrameType";
    AV1_OUTPUT_FRAME_TYPE = "Av1OutputFrameType";

    // Capabilities (on AMFCaps).
    AV1_CAP_NUM_OF_HW_INSTANCES = "Av1CapNumOfHwInstances";
    AV1_CAP_MAX_THROUGHPUT = "Av1CapMaxThroughput";
    AV1_CAP_REQUESTED_THROUGHPUT = "Av1CapRequestedThroughput";
    AV1_CAP_COLOR_CONVERSION = "Av1CapColorConversion";
    AV1_CAP_PRE_ANALYSIS = "Av1PreAnalysis";
    AV1_CAP_MAX_BITRATE = "Av1MaxBitrate";
    AV1_CAP_MAX_PROFILE = "Av1MaxProfile";
    AV1_CAP_MAX_LEVEL = "Av1MaxLevel";
    AV1_CAP_MAX_NUM_TEMPORAL_LAYERS = "Av1CapMaxNumTemporalLayers";
    AV1_CAP_MAX_NUM_LTR_FRAMES = "Av1CapMaxNumLTRFrames";
    AV1_CAP_SUPPORT_TILE_OUTPUT = "AV1SupportTileOutput";
    AV1_CAP_BFRAMES = "AV1BFrames";
    AV1_CAP_SUPPORT_SMART_ACCESS_VIDEO = "Av1EncoderSupportSmartAccessVideo";
    AV1_CAP_WIDTH_ALIGNMENT_FACTOR = "Av1WidthAlignmentFactor";
    AV1_CAP_HEIGHT_ALIGNMENT_FACTOR = "Av1HeightAlignmentFactor";

    // Pre-analysis (PreAnalysis.h), set on the encoder component.
    PA_SCENE_CHANGE_DETECTION_ENABLE = "PASceneChangeDetectionEnable";
    PA_LOOKAHEAD_BUFFER_DEPTH = "PALookAheadBufferDepth";
    PA_PAQ_MODE = "PAPerceptualAQMode";
    PA_TAQ_MODE = "PATemporalAQMode";
    PA_HIGH_MOTION_QUALITY_BOOST_MODE = "PAHighMotionQualityBoostMode";
    PA_CAQ_STRENGTH = "PACAQStrength";

    /// This crate's own per-surface property. AMF copies the properties of an
    /// input surface to the output buffer it produces, which carries the
    /// frame index through the encoder exactly.
    FRAME_INDEX = "RcAmfFrameIndex";
}

// Enum values, all from VideoEncoderAV1.h.

/// `AMF_VIDEO_ENCODER_AV1_PROFILE_MAIN`.
pub(crate) const AV1_PROFILE_MAIN: i64 = 1;
/// `AMF_COLOR_BIT_DEPTH_8` (ColorSpace.h).
pub(crate) const COLOR_BIT_DEPTH_8: i64 = 8;
/// `AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY`.
pub(crate) const AV1_FORCE_FRAME_TYPE_KEY: i64 = 1;
/// `AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_KEY`.
pub(crate) const AV1_OUTPUT_FRAME_TYPE_KEY: i64 = 0;

/// `AMFVideoEncoderVCE_AVC`: the component id of the hardware H.264 encoder.
pub(crate) const ENCODER_H264_ID: PCWSTR = windows::core::w!("AMFVideoEncoderVCE_AVC");

props! {
    // Static properties (set before Init).
    H264_USAGE = "Usage";
    H264_FRAMESIZE = "FrameSize";
    H264_PROFILE = "Profile";
    H264_PROFILE_LEVEL = "ProfileLevel";
    H264_QUALITY_PRESET = "QualityPreset";
    H264_QUERY_TIMEOUT = "QueryTimeout";
    H264_RATE_CONTROL_METHOD = "RateControlMethod";
    H264_PRE_ANALYSIS_ENABLE = "EnablePreAnalysis";
    H264_LOWLATENCY_MODE = "LowLatencyInternal";
    H264_CABAC_ENABLE = "CABACEnable";

    // Dynamic properties.
    H264_FRAMERATE = "FrameRate";
    H264_ENFORCE_HRD = "EnforceHRD";
    H264_FILLER_DATA_ENABLE = "FillerDataEnable";
    H264_ENABLE_VBAQ = "EnableVBAQ";
    H264_VBV_BUFFER_SIZE = "VBVBufferSize";
    H264_MAX_AU_SIZE = "MaxAUSize";
    H264_TARGET_BITRATE = "TargetBitrate";
    H264_PEAK_BITRATE = "PeakBitrate";
    H264_RATE_CONTROL_SKIP_FRAME = "RateControlSkipFrameEnable";
    H264_HEADER_INSERTION_SPACING = "HeaderInsertionSpacing";
    H264_B_PIC_PATTERN = "BPicturesPattern";
    H264_DE_BLOCKING_FILTER = "DeBlockingFilter";
    H264_IDR_PERIOD = "IDRPeriod";

    // Colour signalling.
    H264_OUTPUT_COLOR_PROFILE = "OutColorProfile";
    H264_OUTPUT_TRANSFER_CHARACTERISTIC = "OutColorTransferChar";
    H264_OUTPUT_COLOR_PRIMARIES = "OutColorPrimaries";
    /// `AMF_VIDEO_ENCODER_OUTPUT_FULL_RANGE_COLOR`.
    H264_OUTPUT_FULL_RANGE_COLOR = "FullRangeColor";

    // Per-buffer output property.
    H264_OUTPUT_DATA_TYPE = "OutputDataType";
}

/// `AMFVideoConverter`: the component id of AMF's scaler and colour
/// converter. Used only to scale the input of the H.264 encoder.
pub(crate) const VIDEO_CONVERTER_ID: PCWSTR = windows::core::w!("AMFVideoConverter");

props! {
    // `VideoConverter.h`; all set before Init.
    CONVERTER_OUTPUT_FORMAT = "OutputFormat";
    CONVERTER_MEMORY_TYPE = "MemoryType";
    CONVERTER_OUTPUT_SIZE = "OutputSize";
    CONVERTER_SCALE = "ScaleType";
}

/// `AMF_VIDEO_CONVERTER_SCALE_BICUBIC`.
pub(crate) const CONVERTER_SCALE_BICUBIC: i64 = 1;

/// Enum values of the H.264 encoder, all from `VideoEncoderVCE.h`.
pub(crate) mod h264 {
    /// `AMF_VIDEO_ENCODER_USAGE_TRANSCODING`.
    pub(crate) const USAGE_TRANSCODING: i64 = 0;
    /// `AMF_VIDEO_ENCODER_PROFILE_HIGH`.
    pub(crate) const PROFILE_HIGH: i64 = 100;
    /// `AMF_H264_LEVEL__4_2`: enough for 1920x1080 at 60 fps.
    pub(crate) const LEVEL_4_2: i64 = 42;
    /// `AMF_H264_LEVEL__5_1`: enough for 2560x1440 at 60 fps.
    pub(crate) const LEVEL_5_1: i64 = 51;
    /// `AMF_H264_LEVEL__5_2`: the highest level there is a use for here.
    pub(crate) const LEVEL_5_2: i64 = 52;
    /// `AMF_VIDEO_ENCODER_QUALITY_PRESET_QUALITY`.
    pub(crate) const QUALITY_PRESET_QUALITY: i64 = 2;
    /// `AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR`.
    pub(crate) const RATE_CONTROL_PEAK_CONSTRAINED_VBR: i64 = 2;
    /// `AMF_VIDEO_ENCODER_CABAC`.
    pub(crate) const CODING_CABAC: i64 = 1;
    /// `AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR`.
    pub(crate) const OUTPUT_DATA_TYPE_IDR: i64 = 0;
}

/// `AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_ENUM`.
pub(crate) mod rate_control {
    pub(crate) const CONSTANT_QP: i64 = 0;
    pub(crate) const PEAK_CONSTRAINED_VBR: i64 = 2;
    pub(crate) const QUALITY_VBR: i64 = 4;
    pub(crate) const HIGH_QUALITY_VBR: i64 = 5;
}
