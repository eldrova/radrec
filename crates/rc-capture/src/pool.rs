//! The pool of NV12 output textures and the shared handle handed to the encoder.

use std::ops::Deref;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_TEX2D_RTV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11RenderTargetView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
};

use crate::{Context, Error};

/// One pooled NV12 texture with the two render-target views that address its
/// planes. Lives as long as the pool or any handle refers to it.
#[derive(Debug)]
pub(crate) struct PoolSlot {
    texture: ID3D11Texture2D,
    // Stored as one-element arrays because that is the shape
    // `OMSetRenderTargets` takes; no per-frame AddRef/Release.
    luma: [Option<ID3D11RenderTargetView>; 1],
    chroma: [Option<ID3D11RenderTargetView>; 1],
}

impl PoolSlot {
    pub(crate) fn luma_target(&self) -> &[Option<ID3D11RenderTargetView>; 1] {
        &self.luma
    }

    pub(crate) fn chroma_target(&self) -> &[Option<ID3D11RenderTargetView>; 1] {
        &self.chroma
    }
}

/// A shared handle to a pooled NV12 output texture.
///
/// The texture is `DXGI_FORMAT_NV12`, exactly the output size, a standalone
/// texture (one mip, array size 1) created with
/// `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`.
///
/// Cloning is one atomic increment. The texture goes back to the pool for
/// reuse only when the last clone has been dropped, on whatever thread that
/// happens, so the encoder can hold a clone until the hardware is done with
/// the frame. Handles stay valid after the [`crate::MonitorCapture`] that
/// produced them is dropped.
#[derive(Debug, Clone)]
pub struct SharedTexture(Arc<PoolSlot>);

impl SharedTexture {
    /// True when both handles refer to the same texture (a repeated frame).
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn slot(&self) -> &PoolSlot {
        &self.0
    }
}

impl Deref for SharedTexture {
    type Target = ID3D11Texture2D;

    fn deref(&self) -> &ID3D11Texture2D {
        &self.0.texture
    }
}

/// Grows on demand up to a cap and never allocates when a free texture exists.
///
/// The pool keeps one `Arc` per texture for itself. A texture is free exactly
/// when that is the only reference: handles can only be cloned from an
/// existing handle, so a count of one can never rise behind the pool's back,
/// and no lock or drop hook is needed to "return" a texture. Uniqueness is
/// established with `Arc::get_mut`, the standard library's own proof of
/// exclusive access: it synchronises with the drop of the last other handle
/// on whatever thread that happened, which a bare `Arc::strong_count` (a
/// relaxed load) does not.
#[derive(Debug)]
pub(crate) struct TexturePool {
    device: ID3D11Device,
    width: u32,
    height: u32,
    slots: Vec<Arc<PoolSlot>>,
    capacity: usize,
}

impl TexturePool {
    pub(crate) fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        initial: usize,
        capacity: usize,
    ) -> Result<Self, Error> {
        let mut pool = Self {
            device: device.clone(),
            width,
            height,
            slots: Vec::with_capacity(capacity),
            capacity,
        };
        for _ in 0..initial.min(capacity) {
            let slot = pool.create_slot()?;
            pool.slots.push(Arc::new(slot));
        }
        Ok(pool)
    }

    /// A texture nobody else holds, creating one if all are in use.
    /// `Ok(None)` when the pool is at its cap and every texture is held.
    pub(crate) fn acquire(&mut self) -> Result<Option<SharedTexture>, Error> {
        for slot in &mut self.slots {
            // `Some` proves no handle to this texture exists anywhere.
            if Arc::get_mut(slot).is_some() {
                return Ok(Some(SharedTexture(Arc::clone(slot))));
            }
        }
        if self.slots.len() >= self.capacity {
            return Ok(None);
        }
        let slot = Arc::new(self.create_slot()?);
        let handle = SharedTexture(Arc::clone(&slot));
        self.slots.push(slot);
        tracing::debug!(textures = self.slots.len(), "NV12 pool grew");
        Ok(Some(handle))
    }

    /// Number of textures created so far.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    fn create_slot(&self) -> Result<PoolSlot, Error> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.width,
            Height: self.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0).cast_unsigned(),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and the out-pointer refer to live locals.
        unsafe {
            self.device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
        }
        .context("CreateTexture2D(NV12 output)")?;
        let texture = texture.ok_or(Error::Windows {
            context: "CreateTexture2D(NV12 output) returned no texture",
            source: windows::core::Error::empty(),
        })?;
        let luma = self.plane_view(&texture, DXGI_FORMAT_R8_UNORM)?;
        let chroma = self.plane_view(&texture, DXGI_FORMAT_R8G8_UNORM)?;
        Ok(PoolSlot {
            texture,
            luma: [Some(luma)],
            chroma: [Some(chroma)],
        })
    }

    /// A render-target view of one NV12 plane: the view format selects the
    /// plane (R8 is luma, R8G8 is the interleaved chroma plane).
    fn plane_view(
        &self,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11RenderTargetView, Error> {
        let desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: `desc` and the out-pointer refer to live locals; `texture`
        // is a live texture created on `self.device`.
        unsafe {
            self.device
                .CreateRenderTargetView(texture, Some(&raw const desc), Some(&raw mut view))
        }
        .context("CreateRenderTargetView(NV12 plane)")?;
        view.ok_or(Error::Windows {
            context: "CreateRenderTargetView(NV12 plane) returned no view",
            source: windows::core::Error::empty(),
        })
    }
}
