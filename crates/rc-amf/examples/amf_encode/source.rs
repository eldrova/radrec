//! Input frames as NV12 textures: either preloaded and cycled (no per-frame
//! work besides the encode, for throughput measurements) or streamed from a
//! raw file or standard input through a texture pool (for encoding real
//! footage).

use std::error::Error;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

use crate::pattern::Pattern;

/// Most textures the streaming pool will create before it concludes the
/// encoder is not giving any back.
const POOL_LIMIT: usize = 192;

/// Whether input textures get `D3D11_BIND_SHADER_RESOURCE` (the capture
/// crate always sets it; leaving it out reproduces AMF issue #631).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderResource {
    Yes,
    No,
}

/// Shared between the tool and every keep-alive guard it hands out.
#[derive(Default)]
pub struct GuardStats {
    /// Index of the most recently submitted frame.
    pub last_submitted: AtomicU64,
    pub live: AtomicI64,
    pub max_live: AtomicI64,
    pub released: AtomicU64,
    /// Sum and maximum of "frames submitted after this one before AMF
    /// released it".
    pub lag_frames_sum: AtomicU64,
    pub lag_frames_max: AtomicU64,
    pub lag_micros_max: AtomicU64,
    /// The thread that creates guards, which is the one that drives the
    /// encoder.
    pub encoder_thread: OnceLock<ThreadId>,
    /// Guards dropped on [`Self::encoder_thread`] and on any other thread.
    pub dropped_on_encoder_thread: AtomicU64,
    pub dropped_elsewhere: AtomicU64,
}

/// Returns a pooled texture to the free list when the last guard using it
/// is dropped.
struct Slot {
    index: usize,
    free: Arc<Mutex<Vec<usize>>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.index);
    }
}

/// The keep-alive guard passed to `Av1Encoder::submit`.
pub struct KeepAlive {
    stats: Arc<GuardStats>,
    frame_index: u64,
    submitted_at: Instant,
    _slot: Option<Arc<Slot>>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        let stats = &self.stats;
        let counter = if stats.encoder_thread.get() == Some(&thread::current().id()) {
            &stats.dropped_on_encoder_thread
        } else {
            &stats.dropped_elsewhere
        };
        counter.fetch_add(1, Ordering::AcqRel);
        stats.live.fetch_sub(1, Ordering::AcqRel);
        stats.released.fetch_add(1, Ordering::AcqRel);
        let lag = stats
            .last_submitted
            .load(Ordering::Acquire)
            .saturating_sub(self.frame_index);
        stats.lag_frames_sum.fetch_add(lag, Ordering::AcqRel);
        stats.lag_frames_max.fetch_max(lag, Ordering::AcqRel);
        let micros = u64::try_from(self.submitted_at.elapsed().as_micros()).unwrap_or(u64::MAX);
        stats.lag_micros_max.fetch_max(micros, Ordering::AcqRel);
    }
}

/// A frame ready to submit.
pub struct Frame {
    pub texture: ID3D11Texture2D,
    slot: Option<Arc<Slot>>,
}

impl Frame {
    /// A new guard for one submission of this frame. A repeated frame gets
    /// one guard per submission; the pooled texture is free again when all
    /// of them are gone.
    pub fn guard(&self, stats: &Arc<GuardStats>, frame_index: u64) -> Box<KeepAlive> {
        stats.encoder_thread.get_or_init(|| thread::current().id());
        let live = stats.live.fetch_add(1, Ordering::AcqRel) + 1;
        stats.max_live.fetch_max(live, Ordering::AcqRel);
        Box::new(KeepAlive {
            stats: Arc::clone(stats),
            frame_index,
            submitted_at: Instant::now(),
            _slot: self.slot.clone(),
        })
    }
}

/// What a texture is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextureKind {
    /// CPU-writable staging texture for uploads.
    Staging,
    /// Encoder input.
    Input(ShaderResource),
}

fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    kind: TextureKind,
) -> Result<ID3D11Texture2D, Box<dyn Error>> {
    let staging = kind == TextureKind::Staging;
    let bind = match kind {
        TextureKind::Staging => 0,
        TextureKind::Input(ShaderResource::Yes) => {
            D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0
        }
        TextureKind::Input(ShaderResource::No) => D3D11_BIND_RENDER_TARGET.0,
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: u32::try_from(bind)?,
        CPUAccessFlags: if staging {
            u32::try_from(D3D11_CPU_ACCESS_WRITE.0)?
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `desc` is a fully initialised descriptor and `texture` a valid
    // out-pointer; no initial data is passed.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| "CreateTexture2D returned no texture".into())
}

/// Copies tightly packed NV12 into textures through one staging texture.
struct Uploader {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    width: usize,
    height: usize,
}

impl Uploader {
    fn upload(&self, nv12: &[u8], target: &ID3D11Texture2D) -> Result<(), Box<dyn Error>> {
        let (width, height) = (self.width, self.height);
        let rows = height + height / 2;
        if nv12.len() < width * rows {
            return Err("NV12 frame is shorter than width * height * 3 / 2".into());
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the staging texture was created with CPU write access;
        // `mapped` is a valid out-pointer.
        unsafe {
            self.context
                .Map(&self.staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
        }?;
        let pitch = mapped.RowPitch as usize;
        if pitch < width || mapped.pData.is_null() {
            // SAFETY: the texture was mapped just above.
            unsafe { self.context.Unmap(&self.staging, 0) };
            return Err("unexpected staging texture mapping".into());
        }
        // SAFETY: a mapped NV12 staging texture is `height` luma rows
        // followed directly by `height / 2` interleaved chroma rows, each
        // `RowPitch` bytes apart, so `rows * pitch` bytes are writable (the
        // last row needs only `width` of them, which the length accounts
        // for). Nothing else accesses the mapping until `Unmap`.
        let destination = unsafe {
            core::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), (rows - 1) * pitch + width)
        };
        for (source_row, destination_row) in
            nv12.chunks_exact(width).zip(destination.chunks_mut(pitch))
        {
            if let Some(target_row) = destination_row.get_mut(..width) {
                target_row.copy_from_slice(source_row);
            }
        }
        // SAFETY: both textures are live, have identical descriptions apart
        // from usage and bind flags, and the staging texture is unmapped
        // before it is used as a copy source.
        unsafe {
            self.context.Unmap(&self.staging, 0);
            self.context.CopyResource(target, &self.staging);
        }
        Ok(())
    }
}

/// Where frames come from.
enum Mode {
    /// Textures filled once and cycled forwards then backwards, so motion
    /// stays continuous however long the run is.
    Preloaded { textures: Vec<ID3D11Texture2D> },
    /// Frames read one by one from a raw NV12 file into pooled textures.
    Streaming {
        reader: Box<dyn Read>,
        uploader: Uploader,
        pool: Vec<ID3D11Texture2D>,
        free: Arc<Mutex<Vec<usize>>>,
        buffer: Vec<u8>,
        shader_resource: ShaderResource,
    },
}

pub struct Source {
    device: ID3D11Device,
    width: u32,
    height: u32,
    mode: Mode,
    /// Each distinct frame is delivered this many times in a row.
    repeat: u64,
    current: Option<Frame>,
}

/// What to build a [`Source`] from.
pub struct SourceOptions<'a> {
    pub width: u32,
    pub height: u32,
    /// Raw NV12 file, `-` for standard input, or `None` for the synthetic
    /// pattern.
    pub input: Option<&'a Path>,
    /// Load this many frames up front and cycle them. `None` streams the
    /// file (the synthetic pattern is always preloaded).
    pub preload: Option<usize>,
    pub repeat: u64,
    pub shader_resource: ShaderResource,
}

/// Opens the raw input: the file, or standard input for `-` (a decoder's
/// output piped in, so footage need not be stored raw).
fn open_input(path: &Path, frame_len: usize) -> Result<Box<dyn Read>, Box<dyn Error>> {
    if path.as_os_str() == "-" {
        Ok(Box::new(std::io::stdin().lock()))
    } else {
        Ok(Box::new(BufReader::with_capacity(
            frame_len,
            File::open(path)?,
        )))
    }
}

impl Source {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        options: &SourceOptions<'_>,
    ) -> Result<Self, Box<dyn Error>> {
        let (width, height) = (options.width, options.height);
        let uploader = Uploader {
            context: context.clone(),
            staging: create_texture(device, width, height, TextureKind::Staging)?,
            width: width as usize,
            height: height as usize,
        };
        let frame_len = uploader.width * uploader.height * 3 / 2;
        let mut buffer = vec![0u8; frame_len];

        let mode = match (options.input, options.preload) {
            (None, preload) => {
                let count = preload.unwrap_or(120).max(1);
                let pattern = Pattern::new(uploader.width, uploader.height);
                debug_assert_eq!(pattern.frame_len(), frame_len);
                let mut textures = Vec::with_capacity(count);
                for index in 0..count {
                    pattern.render(index, &mut buffer);
                    let texture = create_texture(
                        device,
                        width,
                        height,
                        TextureKind::Input(options.shader_resource),
                    )?;
                    uploader.upload(&buffer, &texture)?;
                    textures.push(texture);
                }
                Mode::Preloaded { textures }
            }
            (Some(path), Some(count)) => {
                let mut reader = open_input(path, frame_len)?;
                let mut textures = Vec::new();
                while textures.len() < count.max(1) && reader.read_exact(&mut buffer).is_ok() {
                    let texture = create_texture(
                        device,
                        width,
                        height,
                        TextureKind::Input(options.shader_resource),
                    )?;
                    uploader.upload(&buffer, &texture)?;
                    textures.push(texture);
                }
                if textures.is_empty() {
                    return Err("input file holds less than one frame".into());
                }
                Mode::Preloaded { textures }
            }
            (Some(path), None) => Mode::Streaming {
                reader: open_input(path, frame_len)?,
                uploader,
                pool: Vec::new(),
                free: Arc::default(),
                buffer,
                shader_resource: options.shader_resource,
            },
        };
        Ok(Self {
            device: device.clone(),
            width,
            height,
            mode,
            repeat: options.repeat.max(1),
            current: None,
        })
    }

    /// Distinct frames available without reading further, if bounded.
    pub fn preloaded_frames(&self) -> Option<usize> {
        match &self.mode {
            Mode::Preloaded { textures } => Some(textures.len()),
            Mode::Streaming { .. } => None,
        }
    }

    /// Textures created so far by the streaming pool.
    pub fn pool_size(&self) -> usize {
        match &self.mode {
            Mode::Preloaded { textures } => textures.len(),
            Mode::Streaming { pool, .. } => pool.len(),
        }
    }

    /// The texture for output frame `frame_index`, or `None` at the end of
    /// the input file.
    pub fn frame(&mut self, frame_index: u64) -> Result<Option<&Frame>, Box<dyn Error>> {
        let fresh = frame_index.is_multiple_of(self.repeat) || self.current.is_none();
        if fresh {
            let distinct = usize::try_from(frame_index / self.repeat)?;
            // Drop the previous frame's slot reference first so its texture
            // can be reused as soon as the encoder lets go of it.
            self.current = None;
            self.current = match &mut self.mode {
                Mode::Preloaded { textures } => {
                    // 0, 1, .., n-1, n-2, .., 1, 0, 1, ..: forwards then back.
                    let count = textures.len();
                    let period = (2 * count).saturating_sub(2).max(1);
                    let phase = distinct % period;
                    let index = if phase < count { phase } else { period - phase };
                    textures.get(index).map(|texture| Frame {
                        texture: texture.clone(),
                        slot: None,
                    })
                }
                Mode::Streaming {
                    reader,
                    uploader,
                    pool,
                    free,
                    buffer,
                    shader_resource,
                } => {
                    if reader.read_exact(buffer).is_err() {
                        None
                    } else {
                        let recycled = free.lock().unwrap_or_else(PoisonError::into_inner).pop();
                        let index = match recycled {
                            Some(index) => index,
                            None if pool.len() < POOL_LIMIT => {
                                pool.push(create_texture(
                                    &self.device,
                                    self.width,
                                    self.height,
                                    TextureKind::Input(*shader_resource),
                                )?);
                                pool.len() - 1
                            }
                            None => {
                                return Err(format!(
                                    "the encoder holds all {POOL_LIMIT} pooled textures"
                                )
                                .into());
                            }
                        };
                        let texture = pool.get(index).ok_or("pool index out of range")?.clone();
                        uploader.upload(buffer, &texture)?;
                        Some(Frame {
                            texture,
                            slot: Some(Arc::new(Slot {
                                index,
                                free: Arc::clone(free),
                            })),
                        })
                    }
                }
            };
        }
        Ok(self.current.as_ref())
    }
}
