//! Monitor capture for RadREC: a strictly constant 60 fps stream of
//! NV12 Direct3D 11 textures that never leaves the GPU.
//!
//! # Pipeline
//!
//! 1. [`GraphicsDevice`] owns the D3D11 device on the adapter that drives the
//!    primary monitor. The encoder shares it.
//! 2. [`MonitorCapture`] runs a Windows.Graphics.Capture session on the
//!    primary monitor with a free-threaded frame pool that is *polled*: no
//!    callback thread, no message pump. The pool has two buffers and one is
//!    always held, so the compositor copies the screen at most once per
//!    output frame (see [`Tuning`]).
//! 3. [`MonitorCapture::next_frame`] sleeps on a high-resolution waitable
//!    timer until the next output slot is due (slot `n` is due at
//!    `epoch + n / fps`, recomputed from `QueryPerformanceCounter` every
//!    time), takes the captured frame, converts it to NV12 in two draw
//!    calls and returns a pooled texture handle. When nothing new was
//!    captured the previous handle is returned again and no GPU work is done.
//!    A caller that falls behind gets the overdue slots at once, as repeats
//!    where that costs no picture; one that stays slower than the slot rate
//!    gets a new picture with every call.
//!
//! 4. On request, [`MonitorCapture::snapshot`] copies the captured BGRA
//!    picture behind the newest slot, at the monitor's resolution, into a
//!    [`Snapshot`] that another thread reads back. Nothing is done for it on
//!    any other slot.
//!
//! The picture in slot `n` is the screen as it was at the first update after
//! slot `n - 1` was served, so video runs about half a frame to one frame
//! behind its timestamp (8 to 10 ms measured at 300 Hz), constantly.
//!
//! # Colour
//!
//! The desktop is SDR BGRA8. Output is BT.709, limited range (Y 16..=235,
//! C 16..=240), computed on the gamma-encoded values. Chroma is 4:2:0 with
//! **left siting** (horizontally co-sited with even luma columns, vertically
//! centred between the two luma rows: `chroma_sample_position` "vertical" in
//! AV1 terms, `chroma_loc` left in FFmpeg terms), filtered with a `[1 2 1]/4`
//! horizontal and `[1 1]/2` vertical kernel.
//!
//! # Sharing the device with the encoder
//!
//! The conversion is recorded on a deferred context and replayed on the
//! immediate context with a single `ExecuteCommandList(restore = TRUE)` call.
//! With multithread protection on, that call is atomic with respect to every
//! other user of the immediate context, does not depend on whatever pipeline
//! state they left behind, and leaves their state untouched.
//!
//! # Outages
//!
//! Display mode changes, the secure desktop, monitor sleep and a closed
//! capture item never stop the slot clock: the last good frame (or black) is
//! repeated and the session is rebuilt in the background of the same thread.
//! A session that delivers nothing for 20 seconds is replaced as well: that
//! is what a session that died silently looks like, and also a screen that
//! does not change, for which the replacement is invisible.
//! The one outage that cannot be hidden is device removal, because the
//! encoder's device dies with it: `next_frame` returns [`Error::DeviceLost`],
//! once per slot and never faster, until the application calls
//! [`MonitorCapture::replace_device`] with a new [`GraphicsDevice`], after
//! which the slot sequence continues.
//!
//! # The captured monitor
//!
//! Always the primary monitor, except that the environment variable
//! [`MONITOR_OVERRIDE`] can point tests at another one.

#![expect(
    unsafe_code,
    reason = "Direct3D 11, DXGI, WinRT interop and kernel timer calls are all FFI"
)]

mod capture;
mod clock;
mod convert;
mod device;
mod pacing;
mod pool;
mod priority;
mod readback;
mod session;
mod snapshot;

pub use capture::{
    Border, CaptureConfig, CursorCapture, Fault, FirstSlot, Frame, GpuTiming, MonitorCapture,
    PacingThread, SlotInfo, Stats, Tuning, UpdateWatch,
};
pub use clock::{epoch_now, qpc_ticks};
pub use device::{GraphicsDevice, MONITOR_OVERRIDE, captured_monitor};
pub use pool::SharedTexture;
pub use readback::{Nv12Image, read_nv12};
pub use snapshot::{BgraImage, Snapshot};

use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};

/// Everything that can go wrong in this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A Windows API call failed. `context` names the call.
    #[error("{context}: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    /// The Direct3D device was removed or reset (driver restart, GPU hang).
    /// Every texture handed out so far is dead. Create a new
    /// [`GraphicsDevice`], rebuild the encoder on it and call
    /// [`MonitorCapture::replace_device`].
    #[error("the Direct3D device was removed or reset")]
    DeviceLost,
    /// No DXGI adapter has an output attached to the primary monitor.
    #[error("no graphics adapter drives the primary monitor")]
    NoPrimaryAdapter,
    /// The built-in HLSL failed to compile (a bug in this crate).
    #[error("shader compilation failed: {0}")]
    ShaderCompile(String),
    /// The requested output format cannot be produced.
    #[error("unsupported output format {width}x{height} at {fps} fps: {reason}")]
    UnsupportedFormat {
        width: u32,
        height: u32,
        fps: u32,
        reason: &'static str,
    },
    /// A texture (captured, pooled or read back) was not what this crate expects.
    #[error("unexpected texture: {0}")]
    UnexpectedTexture(&'static str),
}

impl Error {
    /// True when the error means the Direct3D device itself is gone.
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        match self {
            Self::DeviceLost => true,
            Self::Windows { source, .. } => is_device_lost_code(source.code()),
            _ => false,
        }
    }
}

pub(crate) fn is_device_lost_code(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_DEVICE_HUNG
        || code == DXGI_ERROR_DRIVER_INTERNAL_ERROR
}

/// A call that reported success but did not return what it creates.
pub(crate) fn missing(context: &'static str) -> Error {
    Error::Windows {
        context,
        source: windows::core::Error::empty(),
    }
}

/// Attaches the name of the failing call to a `windows` crate result.
pub(crate) trait Context<T> {
    fn context(self, context: &'static str) -> Result<T, Error>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, context: &'static str) -> Result<T, Error> {
        self.map_err(|source| Error::Windows { context, source })
    }
}
