//! GPU decoding for the compressor: every frame of a file as an NV12 Direct3D texture.
//!
//! The Source Reader decodes on the GPU into the decoder's own texture array. Each frame is
//! copied (on the GPU) into a standalone NV12 texture from a small pool, which is what the
//! encoder takes; nothing is converted or scaled and no pixel reaches system memory.
#![expect(unsafe_code, reason = "Media Foundation and D3D11 FFI")]

use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use rc_capture::GraphicsDevice;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSourceReader, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFMediaType_Video, MFVideoFormat_NV12,
};
use windows::core::Interface;

use crate::editor::mf;

/// The most textures the pool makes. The encoder holds one for every frame inside it: the
/// lookahead, the B-frame delay and its input queue.
const POOL_CAPACITY: usize = 64;

/// A standalone NV12 texture of the pool.
#[derive(Debug)]
pub struct Texture(ID3D11Texture2D);

impl Deref for Texture {
    type Target = ID3D11Texture2D;

    fn deref(&self) -> &ID3D11Texture2D {
        &self.0
    }
}

/// One decoded frame. The texture goes back to the pool when the last handle is dropped.
#[derive(Debug)]
pub struct Frame {
    /// Presentation time in the file.
    pub time: Duration,
    pub texture: Arc<Texture>,
}

/// Decodes the video of one file, frame by frame, in presentation order.
#[derive(Debug)]
pub struct Decoder {
    reader: IMFSourceReader,
    graphics: GraphicsDevice,
    // Media Foundation holds the device through it.
    _manager: IMFDXGIDeviceManager,
    pool: Vec<Arc<Texture>>,
    width: u32,
    height: u32,
}

impl Decoder {
    /// Opens `path`, whose video must be `width` x `height`. The calling thread must have
    /// Media Foundation started ([`mf::MfThread`]).
    pub fn open(
        path: &Path,
        graphics: &GraphicsDevice,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: both out pointers are live locals.
        unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut manager) }
            .context("MFCreateDXGIDeviceManager")?;
        let manager: IMFDXGIDeviceManager = manager.context("no DXGI device manager")?;
        // SAFETY: hands the live device (multithread protected by `GraphicsDevice`) to the
        // manager with the token it gave.
        unsafe { manager.ResetDevice(graphics.device(), token) }.context("ResetDevice")?;

        let mut attributes = None;
        // SAFETY: the out pointer is a live local.
        unsafe { MFCreateAttributes(&raw mut attributes, 2) }?;
        let attributes: IMFAttributes = attributes.context("no attributes")?;
        // SAFETY: plain attribute setters on a live store.
        unsafe {
            attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        let reader = mf::open(path, Some(&attributes))?;
        let video = mf::stream(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
        // SAFETY: plain calls on the live reader and a new media type.
        let size = unsafe {
            reader.SetStreamSelection(mf::stream(MF_SOURCE_READER_ALL_STREAMS), false)?;
            reader
                .SetStreamSelection(video, true)
                .context("the file has no video")?;
            let nv12 = MFCreateMediaType()?;
            nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            reader
                .SetCurrentMediaType(video, None, &nv12)
                .context("the video cannot be decoded")?;
            reader
                .GetCurrentMediaType(video)?
                .GetUINT64(&MF_MT_FRAME_SIZE)?
        };
        let decoded = (size >> 32, size & 0xFFFF_FFFF);
        if decoded != (u64::from(width), u64::from(height)) {
            bail!(
                "the decoder gives {}x{} pictures, the file says {width}x{height}",
                decoded.0,
                decoded.1
            );
        }
        Ok(Self {
            reader,
            graphics: graphics.clone(),
            _manager: manager,
            pool: Vec::new(),
            width,
            height,
        })
    }

    /// A texture nobody holds, made if the pool may still grow. `None`: every texture is held
    /// (by the encoder); try again once it has let go of one.
    fn free_texture(&mut self) -> anyhow::Result<Option<Arc<Texture>>> {
        for texture in &mut self.pool {
            // `Some` proves no other handle to this texture exists.
            if Arc::get_mut(texture).is_some() {
                return Ok(Some(Arc::clone(texture)));
            }
        }
        if self.pool.len() >= POOL_CAPACITY {
            return Ok(None);
        }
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
            // What the recorder's own frames have: the encoder is known to take these.
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0).cast_unsigned(),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and the out pointer are live locals; no initial data.
        unsafe {
            self.graphics
                .device()
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
        }
        .context("creating an NV12 texture")?;
        let texture = Arc::new(Texture(texture.context("no texture")?));
        self.pool.push(Arc::clone(&texture));
        Ok(Some(texture))
    }

    /// Decodes the next frame, unless every pool texture is held.
    pub fn next(&mut self) -> anyhow::Result<Next> {
        let Some(target) = self.free_texture()? else {
            return Ok(Next::PoolFull);
        };
        let video = mf::stream(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
        let Some((time, sample, _changed)) = mf::read(&self.reader, video)? else {
            return Ok(Next::End);
        };
        // SAFETY: plain COM calls on the live sample. `GetResource` writes an owned interface
        // pointer of the type asked for into the live local, which `from_raw` takes over. The
        // copy reads the decoder's array slice and writes the pool texture, both NV12 on this
        // device; the box is inside both (checked against the source's size).
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buffer
                .cast()
                .context("the video was not decoded on the graphics card")?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &raw mut raw)?;
            if raw.is_null() {
                bail!("the decoder gave no texture");
            }
            let decoded = ID3D11Texture2D::from_raw(raw);
            let subresource = dxgi.GetSubresourceIndex()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            decoded.GetDesc(&raw mut desc);
            if desc.Format != DXGI_FORMAT_NV12
                || desc.Width < self.width
                || desc.Height < self.height
            {
                bail!(
                    "unexpected decoder output: format {}, {}x{}",
                    desc.Format.0,
                    desc.Width,
                    desc.Height
                );
            }
            let whole = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.width,
                bottom: self.height,
                back: 1,
            };
            self.graphics.context().CopySubresourceRegion(
                &**target,
                0,
                0,
                0,
                0,
                &decoded,
                subresource,
                Some(&raw const whole),
            );
        }
        Ok(Next::Frame(Frame {
            time,
            texture: target,
        }))
    }
}

/// What [`Decoder::next`] found.
#[derive(Debug)]
pub enum Next {
    Frame(Frame),
    /// Every pool texture is still held; nothing was decoded.
    PoolFull,
    End,
}
