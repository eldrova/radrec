//! The crate's error type and AMF result codes.

use core::fmt;
use core::time::Duration;

use windows::core::HRESULT;

/// An `AMF_RESULT` code returned by the AMF runtime.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AmfResult(pub i32);

impl AmfResult {
    /// The header's name for this code, or `"AMF_<unknown>"`.
    #[must_use]
    pub fn name(self) -> &'static str {
        usize::try_from(self.0)
            .ok()
            .and_then(|index| RESULT_NAMES.get(index).copied())
            .unwrap_or("AMF_<unknown>")
    }
}

impl fmt::Display for AmfResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}

impl fmt::Debug for AmfResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// `AMF_RESULT` in declaration order (Result.h); the enum counts up from 0.
const RESULT_NAMES: [&str; 46] = [
    "AMF_OK",
    "AMF_FAIL",
    "AMF_UNEXPECTED",
    "AMF_ACCESS_DENIED",
    "AMF_INVALID_ARG",
    "AMF_OUT_OF_RANGE",
    "AMF_OUT_OF_MEMORY",
    "AMF_INVALID_POINTER",
    "AMF_NO_INTERFACE",
    "AMF_NOT_IMPLEMENTED",
    "AMF_NOT_SUPPORTED",
    "AMF_NOT_FOUND",
    "AMF_ALREADY_INITIALIZED",
    "AMF_NOT_INITIALIZED",
    "AMF_INVALID_FORMAT",
    "AMF_WRONG_STATE",
    "AMF_FILE_NOT_OPEN",
    "AMF_NO_DEVICE",
    "AMF_DIRECTX_FAILED",
    "AMF_OPENCL_FAILED",
    "AMF_GLX_FAILED",
    "AMF_XV_FAILED",
    "AMF_ALSA_FAILED",
    "AMF_EOF",
    "AMF_REPEAT",
    "AMF_INPUT_FULL",
    "AMF_RESOLUTION_CHANGED",
    "AMF_RESOLUTION_UPDATED",
    "AMF_INVALID_DATA_TYPE",
    "AMF_INVALID_RESOLUTION",
    "AMF_CODEC_NOT_SUPPORTED",
    "AMF_SURFACE_FORMAT_NOT_SUPPORTED",
    "AMF_SURFACE_MUST_BE_SHARED",
    "AMF_DECODER_NOT_PRESENT",
    "AMF_DECODER_SURFACE_ALLOCATION_FAILED",
    "AMF_DECODER_NO_FREE_SURFACES",
    "AMF_ENCODER_NOT_PRESENT",
    "AMF_DEM_ERROR",
    "AMF_DEM_PROPERTY_READONLY",
    "AMF_DEM_REMOTE_DISPLAY_CREATE_FAILED",
    "AMF_DEM_START_ENCODING_FAILED",
    "AMF_DEM_QUERY_OUTPUT_FAILED",
    "AMF_TAN_CLIPPING_WAS_REQUIRED",
    "AMF_TAN_UNSUPPORTED_VERSION",
    "AMF_NEED_MORE_INPUT",
    "AMF_VULKAN_FAILED",
];

/// Everything that can go wrong in this crate.
///
/// For the per-frame calls the caller needs one distinction above all:
/// [`Error::is_overloaded`] means the encoder is healthy but cannot keep up
/// (drop or repeat a frame and carry on); any other error from
/// [`crate::Av1Encoder::submit`] or [`crate::Av1Encoder::poll`] means the
/// encoder is broken or was misused and must be torn down. Of those,
/// [`Error::is_device_lost`] says the Direct3D device has to be rebuilt as
/// well.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `amfrt64.dll` could not be loaded (no AMD driver installed).
    #[error("failed to load amfrt64.dll")]
    LoadLibrary(#[source] windows::core::Error),

    /// `amfrt64.dll` lacks one of the two entry points.
    #[error("amfrt64.dll does not export {0}")]
    MissingExport(&'static str),

    /// An AMF call returned a failure code.
    #[error("AMF call {call} failed: {result}")]
    Amf {
        call: &'static str,
        result: AmfResult,
    },

    /// The runtime rejected a property the configuration asked for.
    #[error("AMF rejected property {name} = {value}: {result}")]
    Property {
        name: &'static str,
        value: String,
        result: AmfResult,
    },

    /// The configuration is inconsistent; nothing was sent to AMF.
    #[error("invalid encoder configuration: {0}")]
    InvalidConfig(&'static str),

    /// The texture passed to `submit` cannot be encoded as given.
    #[error("input texture rejected: {0}")]
    InvalidTexture(&'static str),

    /// The encoder did not accept the frame within the configured time: it is
    /// running slower than frames arrive. The frame was not encoded and its
    /// keep-alive guard has been dropped. The encoder remains usable.
    #[error(
        "encoder overloaded: frame {frame_index} not accepted after {waited:?} \
         of AMF_INPUT_FULL"
    )]
    Overloaded { frame_index: u64, waited: Duration },

    /// The encoder holds frames, refuses new ones and has produced no output
    /// for seconds: it is stuck, not slow. Tear it down.
    #[error(
        "encoder stalled: no output for {silent_for:?} with {frames_inside} frames inside \
         and input refused"
    )]
    Stalled {
        silent_for: Duration,
        frames_inside: u64,
    },

    /// `submit` had to stop draining output because the caller is not calling
    /// `poll`: the internal packet queue is at its limit.
    #[error("{pending} encoded packets are waiting; call poll() until it returns None")]
    OutputBacklog { pending: usize },

    /// Frame indexes must be strictly increasing.
    #[error("frame index {got} is not greater than the previous index {previous}")]
    FrameIndexNotIncreasing { previous: u64, got: u64 },

    /// `submit` after `finish`, or `finish` twice.
    #[error("the encoder has been finished and accepts no more calls to {0}")]
    Finished(&'static str),

    /// The encoder did not reach end of stream in time during `finish`.
    /// The `received` packets it did give are not lost: they are returned by
    /// [`crate::Av1Encoder::poll`].
    #[error(
        "encoder did not finish draining within {waited:?} \
         ({received} packets received, still available through poll())"
    )]
    DrainTimeout { waited: Duration, received: usize },

    /// AMF returned output this crate cannot interpret.
    #[error("unexpected encoder output: {0}")]
    UnexpectedOutput(&'static str),

    /// A Direct3D call made on the caller's device failed.
    #[error("Direct3D call failed")]
    Direct3D(#[from] windows::core::Error),

    /// The encoder failed and its Direct3D device turned out to be removed
    /// (driver crash, reset or update, adapter gone). A new encoder on the
    /// same device will fail too: rebuild the device first.
    ///
    /// The device is asked whenever a call fails in a way that could come
    /// from it; `cause` is that failure.
    #[error(
        "the Direct3D device was removed ({reason}: {}); rebuild the device and the encoder",
        .reason.message()
    )]
    DeviceLost {
        /// `ID3D11Device::GetDeviceRemovedReason`, for example
        /// `DXGI_ERROR_DEVICE_REMOVED` or `DXGI_ERROR_DEVICE_HUNG`.
        reason: HRESULT,
        /// What the encoder reported.
        #[source]
        cause: Box<Error>,
    },
}

impl Error {
    /// `true` when the encoder is healthy but could not take the frame in
    /// time. See [`Error::Overloaded`].
    #[must_use]
    pub fn is_overloaded(&self) -> bool {
        matches!(self, Self::Overloaded { .. })
    }

    /// `true` when the Direct3D device the encoder was created on has been
    /// removed, so the device must be rebuilt as well as the encoder. See
    /// [`Error::DeviceLost`].
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        matches!(self, Self::DeviceLost { .. })
    }

    /// The reason the device gave for its removal, if this is
    /// [`Error::DeviceLost`].
    #[must_use]
    pub fn device_removed_reason(&self) -> Option<HRESULT> {
        match self {
            Self::DeviceLost { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    /// Whether this failure could be the visible end of a removed device.
    /// The others say the encoder is merely busy, the call was misused or
    /// the runtime is missing, whatever state the device is in.
    fn may_come_from_the_device(&self) -> bool {
        match self {
            Self::Amf { .. }
            | Self::Property { .. }
            | Self::Stalled { .. }
            | Self::DrainTimeout { .. }
            | Self::UnexpectedOutput(_)
            | Self::Direct3D(_) => true,
            Self::LoadLibrary(_)
            | Self::MissingExport(_)
            | Self::InvalidConfig(_)
            | Self::InvalidTexture(_)
            | Self::Overloaded { .. }
            | Self::OutputBacklog { .. }
            | Self::FrameIndexNotIncreasing { .. }
            | Self::Finished(_)
            | Self::DeviceLost { .. } => false,
        }
    }

    /// Turns a failure into [`Error::DeviceLost`] if the device says it has
    /// been removed. `removed_reason` is only asked for failures that could
    /// come from the device, so the per-frame "overloaded" path costs
    /// nothing.
    pub(crate) fn or_device_lost(self, removed_reason: impl FnOnce() -> Option<HRESULT>) -> Self {
        if !self.may_come_from_the_device() {
            return self;
        }
        match removed_reason() {
            Some(reason) => Self::DeviceLost {
                reason,
                cause: Box::new(self),
            },
            None => self,
        }
    }

    pub(crate) fn amf(call: &'static str, result: i32) -> Self {
        Self::Amf {
            call,
            result: AmfResult(result),
        }
    }
}

/// Maps an `AMF_RESULT` to `Ok(())` or [`Error::Amf`].
pub(crate) fn check(call: &'static str, result: i32) -> Result<(), Error> {
    if result == crate::ffi::sys::AMF_OK {
        Ok(())
    } else {
        Err(Error::amf(call, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::sys;

    #[test]
    fn result_names_line_up_with_the_header() {
        assert_eq!(AmfResult(sys::AMF_OK).name(), "AMF_OK");
        assert_eq!(AmfResult(sys::AMF_NO_INTERFACE).name(), "AMF_NO_INTERFACE");
        assert_eq!(AmfResult(sys::AMF_NOT_FOUND).name(), "AMF_NOT_FOUND");
        assert_eq!(AmfResult(sys::AMF_EOF).name(), "AMF_EOF");
        assert_eq!(AmfResult(sys::AMF_REPEAT).name(), "AMF_REPEAT");
        assert_eq!(AmfResult(sys::AMF_INPUT_FULL).name(), "AMF_INPUT_FULL");
        assert_eq!(
            AmfResult(sys::AMF_NEED_MORE_INPUT).name(),
            "AMF_NEED_MORE_INPUT"
        );
        assert_eq!(AmfResult(45).name(), "AMF_VULKAN_FAILED");
        assert_eq!(AmfResult(46).name(), "AMF_<unknown>");
        assert_eq!(AmfResult(-1).name(), "AMF_<unknown>");
    }

    #[test]
    fn only_overloaded_is_overloaded() {
        let overloaded = Error::Overloaded {
            frame_index: 3,
            waited: Duration::from_millis(16),
        };
        assert!(overloaded.is_overloaded());
        assert!(!Error::amf("SubmitInput", 1).is_overloaded());
        assert!(!Error::OutputBacklog { pending: 9 }.is_overloaded());
        let stalled = Error::Stalled {
            silent_for: Duration::from_secs(3),
            frames_inside: 10,
        };
        assert!(!stalled.is_overloaded());
    }

    /// `DXGI_ERROR_DEVICE_REMOVED`; the cast reinterprets the documented
    /// bit pattern.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "an HRESULT is the signed reading of this 32-bit pattern"
    )]
    const DEVICE_REMOVED: HRESULT = HRESULT(0x887A_0005_u32 as i32);

    #[test]
    fn a_fatal_failure_on_a_removed_device_becomes_device_lost() {
        let error =
            Error::amf("AMFComponent::SubmitInput", 18).or_device_lost(|| Some(DEVICE_REMOVED));
        assert!(error.is_device_lost());
        assert!(!error.is_overloaded());
        assert_eq!(error.device_removed_reason(), Some(DEVICE_REMOVED));
        // The original failure stays reachable as the source.
        let cause = std::error::Error::source(&error).expect("cause");
        assert!(cause.to_string().contains("AMFComponent::SubmitInput"));
        assert!(error.to_string().contains("0x887A0005"));

        for fatal in [
            Error::Stalled {
                silent_for: Duration::from_secs(3),
                frames_inside: 4,
            },
            Error::DrainTimeout {
                waited: Duration::from_secs(3),
                received: 2,
            },
            Error::UnexpectedOutput("x"),
            Error::Direct3D(windows::core::Error::from_hresult(DEVICE_REMOVED)),
        ] {
            assert!(
                fatal
                    .or_device_lost(|| Some(DEVICE_REMOVED))
                    .is_device_lost()
            );
        }
    }

    #[test]
    fn a_healthy_device_leaves_the_failure_as_it_is() {
        let error = Error::amf("AMFComponent::QueryOutput", 1).or_device_lost(|| None);
        assert!(matches!(error, Error::Amf { .. }));
        assert!(!error.is_device_lost());
        assert_eq!(error.device_removed_reason(), None);
    }

    #[test]
    fn failures_that_cannot_come_from_the_device_do_not_ask_it() {
        let asked = core::cell::Cell::new(false);
        let ask = || {
            asked.set(true);
            Some(DEVICE_REMOVED)
        };
        let overloaded = Error::Overloaded {
            frame_index: 3,
            waited: Duration::from_millis(16),
        };
        assert!(overloaded.or_device_lost(ask).is_overloaded());
        for error in [
            Error::Finished("submit"),
            Error::InvalidTexture("format is not NV12"),
            Error::FrameIndexNotIncreasing {
                previous: 2,
                got: 2,
            },
            Error::OutputBacklog { pending: 256 },
            Error::InvalidConfig("x"),
        ] {
            assert!(!error.or_device_lost(ask).is_device_lost());
        }
        assert!(!asked.get());
        // An error that is already "device lost" is not wrapped again.
        let lost = Error::amf("x", 1).or_device_lost(|| Some(DEVICE_REMOVED));
        assert!(matches!(
            lost.or_device_lost(ask),
            Error::DeviceLost { cause, .. } if matches!(*cause, Error::Amf { .. })
        ));
    }
}
