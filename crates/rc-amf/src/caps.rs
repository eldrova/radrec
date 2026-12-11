//! What the AV1 hardware encoder on this GPU and driver can do.

use windows::Win32::Graphics::Direct3D11::ID3D11Device;

use crate::error::Error;
use crate::ffi::objects::PropertyDescription;
use crate::ffi::ptr::AmfPtr;
use crate::ffi::sys::{CapsVtbl, IoCapsVtbl};
use crate::ffi::variant::PropertyValue;
use crate::props::{self, Prop};
use crate::runtime::AmfRuntime;

/// `AMF_ACCELERATION_TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceleration {
    NotSupported,
    /// Dedicated hardware (the VCN block).
    Hardware,
    /// GPU shaders.
    Gpu,
    Software,
    Unknown(i32),
}

impl Acceleration {
    const fn from_raw(raw: i32) -> Self {
        match raw {
            -1 => Self::NotSupported,
            0 => Self::Hardware,
            1 => Self::Gpu,
            2 => Self::Software,
            other => Self::Unknown(other),
        }
    }
}

/// Limits of the encoder's input or output side (`AMFIOCaps`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IoCapabilities {
    pub min_width: i32,
    pub max_width: i32,
    pub min_height: i32,
    pub max_height: i32,
    pub vertical_alignment: i32,
    /// `AMF_SURFACE_FORMAT` values with their "native" (no conversion) flag.
    /// NV12 is 1, P010 is 10, BGRA is 3.
    pub formats: Vec<(i32, bool)>,
    /// `AMF_MEMORY_TYPE` values with their "native" flag. DX11 is 3.
    pub memory_types: Vec<(i32, bool)>,
}

impl IoCapabilities {
    fn read(io: &AmfPtr<IoCapsVtbl>) -> Self {
        let (min_width, max_width) = io.width_range();
        let (min_height, max_height) = io.height_range();
        Self {
            min_width,
            max_width,
            min_height,
            max_height,
            vertical_alignment: io.vertical_alignment(),
            formats: io.formats(),
            memory_types: io.memory_types(),
        }
    }
}

/// Capabilities of `AMFVideoEncoderHW_AV1` (`AMFCaps`). A field is `None`
/// when the driver does not report that capability.
#[derive(Debug, Clone, PartialEq)]
pub struct Av1Capabilities {
    pub acceleration: Acceleration,
    /// `Av1CapNumOfHwInstances`: independent hardware encoder instances.
    pub hw_instances: Option<i64>,
    /// `AV1BFrames`.
    pub b_frames: Option<bool>,
    /// `Av1PreAnalysis`: the pre-analysis module is available.
    pub pre_analysis: Option<bool>,
    /// `Av1CapMaxThroughput`, in 16x16 macroblocks per second.
    pub max_throughput: Option<i64>,
    /// `Av1CapRequestedThroughput`: throughput already in use system-wide.
    pub requested_throughput: Option<i64>,
    /// `Av1MaxBitrate`, bits per second.
    pub max_bitrate: Option<i64>,
    /// `Av1MaxProfile` (`AMF_VIDEO_ENCODER_AV1_PROFILE_ENUM`; 1 is Main).
    pub max_profile: Option<i64>,
    /// `Av1MaxLevel` (`AMF_VIDEO_ENCODER_AV1_LEVEL_ENUM`; 13 is 5.1).
    pub max_level: Option<i64>,
    pub max_temporal_layers: Option<i64>,
    pub max_ltr_frames: Option<i64>,
    pub tile_output: Option<bool>,
    pub smart_access_video: Option<bool>,
    pub width_alignment: Option<i64>,
    pub height_alignment: Option<i64>,
    /// `Av1CapColorConversion` (`AMF_ACCELERATION_TYPE`).
    pub color_conversion: Option<Acceleration>,
    pub input: IoCapabilities,
    pub output: IoCapabilities,
    /// Every property the capability object holds, as reported.
    pub properties: Vec<(String, PropertyValue)>,
}

impl Av1Capabilities {
    /// Macroblocks per second needed for `width` x `height` at `fps`, the
    /// unit of [`Self::max_throughput`].
    #[must_use]
    pub fn throughput_for(width: u32, height: u32, fps: u32) -> u64 {
        u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16)) * u64::from(fps)
    }

    fn read(caps: &AmfPtr<CapsVtbl>) -> Self {
        let int = |prop: Prop| match caps.property_value(prop) {
            Some(PropertyValue::Int64(value)) => Some(value),
            _ => None,
        };
        let boolean = |prop: Prop| match caps.property_value(prop) {
            Some(PropertyValue::Bool(value)) => Some(value),
            Some(PropertyValue::Int64(value)) => Some(value != 0),
            _ => None,
        };
        Self {
            acceleration: Acceleration::from_raw(caps.acceleration_type()),
            hw_instances: int(props::AV1_CAP_NUM_OF_HW_INSTANCES),
            b_frames: boolean(props::AV1_CAP_BFRAMES),
            pre_analysis: boolean(props::AV1_CAP_PRE_ANALYSIS),
            max_throughput: int(props::AV1_CAP_MAX_THROUGHPUT),
            requested_throughput: int(props::AV1_CAP_REQUESTED_THROUGHPUT),
            max_bitrate: int(props::AV1_CAP_MAX_BITRATE),
            max_profile: int(props::AV1_CAP_MAX_PROFILE),
            max_level: int(props::AV1_CAP_MAX_LEVEL),
            max_temporal_layers: int(props::AV1_CAP_MAX_NUM_TEMPORAL_LAYERS),
            max_ltr_frames: int(props::AV1_CAP_MAX_NUM_LTR_FRAMES),
            tile_output: boolean(props::AV1_CAP_SUPPORT_TILE_OUTPUT),
            smart_access_video: boolean(props::AV1_CAP_SUPPORT_SMART_ACCESS_VIDEO),
            width_alignment: int(props::AV1_CAP_WIDTH_ALIGNMENT_FACTOR),
            height_alignment: int(props::AV1_CAP_HEIGHT_ALIGNMENT_FACTOR),
            color_conversion: int(props::AV1_CAP_COLOR_CONVERSION)
                .and_then(|raw| i32::try_from(raw).ok())
                .map(Acceleration::from_raw),
            input: caps
                .input_caps()
                .map(|io| IoCapabilities::read(&io))
                .unwrap_or_default(),
            output: caps
                .output_caps()
                .map(|io| IoCapabilities::read(&io))
                .unwrap_or_default(),
            properties: caps.properties(),
        }
    }
}

impl AmfRuntime {
    /// Queries the capabilities of the AV1 hardware encoder on `device`.
    ///
    /// Fails with [`Error::Amf`] if the adapter has no AV1 encoder.
    pub fn av1_capabilities(&self, device: &ID3D11Device) -> Result<Av1Capabilities, Error> {
        let context = self.create_context(device)?;
        let capabilities = self
            .create_av1_encoder(&context)
            .and_then(|component| component.caps())
            .map(|caps| Av1Capabilities::read(&caps));
        context.terminate();
        capabilities
    }

    /// Lists every property the AV1 encoder of this driver declares, with
    /// defaults, ranges and enum labels. This is the ground truth for which
    /// knobs exist on the installed driver.
    pub fn av1_property_descriptions(
        &self,
        device: &ID3D11Device,
    ) -> Result<Vec<PropertyDescription>, Error> {
        let context = self.create_context(device)?;
        let descriptions = self
            .create_av1_encoder(&context)
            .map(|component| component.property_descriptions());
        context.terminate();
        descriptions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throughput_of_1440p60_in_macroblocks() {
        // 160 x 90 macroblocks, 60 times a second.
        assert_eq!(Av1Capabilities::throughput_for(2560, 1440, 60), 864_000);
        // Partial macroblocks round up.
        assert_eq!(
            Av1Capabilities::throughput_for(1920, 1080, 60),
            120 * 68 * 60
        );
    }

    #[test]
    fn acceleration_values() {
        assert_eq!(Acceleration::from_raw(-1), Acceleration::NotSupported);
        assert_eq!(Acceleration::from_raw(0), Acceleration::Hardware);
        assert_eq!(Acceleration::from_raw(9), Acceleration::Unknown(9));
    }
}
