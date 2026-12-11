//! Copies an NV12 texture to system memory. Diagnostics and tests only:
//! nothing in the capture path calls this.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::device::GraphicsDevice;
use crate::{Context, Error};

/// An NV12 picture in system memory, without row padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12Image {
    pub width: u32,
    pub height: u32,
    /// `width * height` luma samples, row by row.
    pub y: Vec<u8>,
    /// `height / 2` rows of `width / 2` interleaved Cb, Cr pairs
    /// (`width` bytes per row).
    pub uv: Vec<u8>,
}

/// Reads an NV12 texture back from the GPU. Blocks until the GPU has finished
/// rendering to it; allocates. Not for use on the frame path.
///
/// # Errors
///
/// [`Error::UnexpectedTexture`] when the texture is not NV12 with even dimensions, or
/// the failing Direct3D call.
pub fn read_nv12(graphics: &GraphicsDevice, texture: &ID3D11Texture2D) -> Result<Nv12Image, Error> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the out-pointer refers to a live local.
    unsafe { texture.GetDesc(&raw mut desc) };
    if desc.Format != DXGI_FORMAT_NV12 {
        return Err(Error::UnexpectedTexture("texture is not NV12"));
    }
    if desc.Width == 0
        || desc.Height == 0
        || !desc.Width.is_multiple_of(2)
        || !desc.Height.is_multiple_of(2)
    {
        return Err(Error::UnexpectedTexture(
            "NV12 dimensions must be even and non-zero",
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
    let mut staging = None;
    // SAFETY: the descriptor and out-pointer refer to live locals.
    unsafe {
        graphics
            .device()
            .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
    }
    .context("CreateTexture2D(NV12 staging)")?;
    let staging = staging.ok_or(Error::UnexpectedTexture("no staging texture"))?;

    let context = graphics.context();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: both textures are live, on this device, and have identical
    // size and format; `mapped` is a live local.
    unsafe {
        context.CopyResource(&staging, texture);
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
    }
    .context("Map(NV12 staging)")?;

    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let pitch = mapped.RowPitch as usize;
    let image = if mapped.pData.is_null() || pitch < width {
        Err(Error::UnexpectedTexture(
            "mapping has no data or a short row pitch",
        ))
    } else {
        // SAFETY: a mapped NV12 staging texture exposes `height` luma rows
        // followed by `height / 2` interleaved chroma rows, each `pitch`
        // bytes apart, so `pitch * height * 3 / 2` bytes are readable until
        // `Unmap`. The slice is dropped before the texture is unmapped.
        let data = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * height * 3 / 2)
        };
        let mut y = Vec::with_capacity(width * height);
        let mut uv = Vec::with_capacity(width * height / 2);
        let (luma_rows, chroma_rows) = data.split_at(pitch * height);
        for row in luma_rows.chunks_exact(pitch) {
            y.extend_from_slice(row.get(..width).unwrap_or_default());
        }
        for row in chroma_rows.chunks_exact(pitch) {
            uv.extend_from_slice(row.get(..width).unwrap_or_default());
        }
        Ok(Nv12Image {
            width: desc.Width,
            height: desc.Height,
            y,
            uv,
        })
    };
    // SAFETY: the texture was mapped above and no borrow of its memory is
    // still alive.
    unsafe { context.Unmap(&staging, 0) };
    image
}
