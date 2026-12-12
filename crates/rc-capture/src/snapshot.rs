//! A still of the captured picture, at the monitor's own resolution, taken
//! only when asked for (see [`MonitorCapture::snapshot`]).
//!
//! The capture already holds the newest captured frame, untouched BGRA8, until
//! its successor has been converted. A snapshot is one `CopyResource` of that
//! frame into a staging texture plus an event query, issued on the video
//! thread: no extra capture, no conversion, nothing on the slots that do not
//! ask for one. Reading the copy back to system memory is left to whichever
//! thread holds the [`Snapshot`], and never waits for the GPU while holding
//! the device: [`Snapshot::read`] returns `None` until the copy is done.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::core::BOOL;

#[cfg(doc)]
use crate::MonitorCapture;
use crate::device::GraphicsDevice;
use crate::{Context, Error, missing};

/// A copy of one captured frame on its way to system memory.
#[derive(Debug)]
pub struct Snapshot {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    /// Signalled once the GPU has executed the copy.
    copied: ID3D11Query,
    width: u32,
    height: u32,
}

/// A picture in system memory: `height` rows of `width` BGRA pixels, no
/// padding. Alpha carries nothing (the desktop is opaque).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Snapshot {
    /// Queues a copy of `source` (a captured BGRA8 frame). The caller must
    /// keep the frame away from the compositor until the copy has executed.
    pub(crate) fn copy(graphics: &GraphicsDevice, source: &ID3D11Texture2D) -> Result<Self, Error> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the out-pointer refers to a live local.
        unsafe { source.GetDesc(&raw mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM || desc.Width == 0 || desc.Height == 0 {
            return Err(Error::UnexpectedTexture(
                "captured texture is not a non-empty B8G8R8A8_UNORM picture",
            ));
        }
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            ..desc
        };
        let device = graphics.device();
        let mut staging = None;
        let mut copied = None;
        let query_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        // SAFETY: the descriptors and out-pointers refer to live locals.
        unsafe {
            device
                .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
                .context("CreateTexture2D(BGRA staging)")?;
            device
                .CreateQuery(&raw const query_desc, Some(&raw mut copied))
                .context("CreateQuery(snapshot)")?;
        }
        let staging = staging.ok_or_else(|| missing("CreateTexture2D(BGRA staging)"))?;
        let copied = copied.ok_or_else(|| missing("CreateQuery(snapshot)"))?;
        let context = graphics.context().clone();
        // SAFETY: both textures are live objects of this device with the same
        // size, format and a single subresource; the query is of this device.
        // With multithread protection on, each call is atomic with respect to
        // the other users of the immediate context, and neither depends on or
        // changes pipeline state.
        unsafe {
            context.CopyResource(&staging, source);
            context.End(&copied);
        }
        Ok(Self {
            context,
            staging,
            copied,
            width: desc.Width,
            height: desc.Height,
        })
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether the GPU has executed the copy. Never waits, never flushes.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let mut done = BOOL::default();
        let size = u32::try_from(size_of::<BOOL>()).unwrap_or(4);
        // SAFETY: `done` is a live, writable BOOL of `size` bytes, the result
        // type of an event query.
        let result = unsafe {
            self.context.GetData(
                &self.copied,
                Some((&raw mut done).cast()),
                size,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0.cast_unsigned(),
            )
        };
        // A failing call means the device is gone; `read` reports that.
        result.is_err() || done.as_bool()
    }

    /// The copied picture, or `None` while the GPU has not executed the copy
    /// yet: call again later. Allocates the picture; for a worker thread.
    ///
    /// # Errors
    ///
    /// The failing Direct3D call (the device was removed, for example).
    pub fn read(&self) -> Result<Option<BgraImage>, Error> {
        if !self.is_ready() {
            return Ok(None);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the staging texture is a live CPU-readable texture of this
        // context's device; `mapped` is a live local. DO_NOT_WAIT keeps the
        // call from waiting for the GPU while it holds the device.
        let map = unsafe {
            self.context.Map(
                &self.staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0.cast_unsigned(),
                Some(&raw mut mapped),
            )
        };
        match map {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(None),
            Err(source) => {
                return Err(Error::Windows {
                    context: "Map(BGRA staging)",
                    source,
                });
            }
        }
        let row = self.width as usize * 4;
        let height = self.height as usize;
        let pitch = mapped.RowPitch as usize;
        let image = if mapped.pData.is_null() || pitch < row {
            Err(Error::UnexpectedTexture(
                "mapping has no data or a short row pitch",
            ))
        } else {
            // SAFETY: a mapped staging texture exposes `height` rows `pitch`
            // bytes apart, the last one at least `row` bytes long, until
            // `Unmap`. The slice is dropped before the texture is unmapped.
            let data = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (height - 1) + row)
            };
            let mut pixels = Vec::with_capacity(row * height);
            for line in data.chunks(pitch) {
                pixels.extend_from_slice(line.get(..row).unwrap_or_default());
            }
            Ok(BgraImage {
                width: self.width,
                height: self.height,
                pixels,
            })
        };
        // SAFETY: the texture was mapped above and no borrow of its memory is
        // still alive.
        unsafe { self.context.Unmap(&self.staging, 0) };
        image.map(Some)
    }
}
