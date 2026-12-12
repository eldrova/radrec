//! One Windows.Graphics.Capture session on the captured monitor.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureDirtyRegionMode, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11ShaderResourceView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::capture::{Border, CaptureConfig, CursorCapture};
use crate::clock::qpc_ticks;
use crate::device::{GraphicsDevice, captured_monitor, monitor_name};
use crate::{Context, Error};

/// Asks Windows for permission to capture without the yellow border. Needed
/// once per process before `IsBorderRequired` can be turned off; an
/// unpackaged desktop application is granted it without a prompt.
///
/// `join` blocks the calling thread without pumping messages. That is safe
/// on any thread, a single-threaded apartment included: the completion
/// handler `join` installs is agile and is called on the thread that
/// completes the operation, and for an unpackaged process the operation
/// completes without the caller's message loop (measured from an STA thread
/// that does not pump: `start` returns in the usual 50 ms, access granted).
pub(crate) fn request_borderless_access() {
    let status = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .and_then(|operation| operation.join());
    match status {
        Ok(status) => tracing::debug!(status = status.0, "borderless capture access"),
        Err(error) => tracing::warn!(%error, "borderless capture access request failed"),
    }
}

/// A running capture session with a free-threaded, polled frame pool.
#[derive(Debug)]
pub(crate) struct Session {
    monitor: MonitorHandle,
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed: Arc<AtomicBool>,
    closed_token: i64,
    /// The size the frame pool's buffers currently have.
    size: SizeInt32,
    buffers: i32,
    views: ViewCache,
    /// QPC time a frame last came out of the pool, or the session started.
    last_frame_at: i64,
    /// Fault injection: frames are no longer taken from the pool.
    muted: bool,
}

/// An `HMONITOR` value kept only for comparison, never dereferenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MonitorHandle(usize);

impl From<HMONITOR> for MonitorHandle {
    fn from(monitor: HMONITOR) -> Self {
        Self(monitor.0.addr())
    }
}

impl Session {
    /// Starts capturing the target monitor (the primary one unless a test
    /// overrides it, see [`crate::MONITOR_OVERRIDE`]).
    pub(crate) fn start(graphics: &GraphicsDevice, config: &CaptureConfig) -> Result<Self, Error> {
        let monitor = captured_monitor();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("GraphicsCaptureItem interop factory")?;
        // SAFETY: `monitor` is a handle value just returned by the system; an
        // invalid one makes the call fail, it is never dereferenced here.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }
            .context("IGraphicsCaptureItemInterop::CreateForMonitor")?;
        let size = item.Size().context("GraphicsCaptureItem::Size")?;

        let device = winrt_device(graphics)?;

        // One buffer is always held by the capture (see `Gpu::held`), so
        // fewer than two would never deliver a second frame.
        let buffers = i32::try_from(config.tuning.frame_pool_buffers.clamp(2, 8)).unwrap_or(2);
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            buffers,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession")?;

        // Optional properties: each exists from some Windows build on, so a
        // failure is logged and capture goes on without it.
        let cursor = matches!(config.cursor, CursorCapture::Shown);
        if let Err(error) = session.SetIsCursorCaptureEnabled(cursor) {
            tracing::warn!(%error, "IsCursorCaptureEnabled could not be set");
        }
        let border = matches!(config.tuning.border, Border::Shown);
        if let Err(error) = session.SetIsBorderRequired(border) {
            tracing::warn!(%error, "IsBorderRequired could not be set");
        }
        let interval = TimeSpan {
            duration: i64::try_from(config.tuning.min_update_interval.as_nanos() / 100)
                .unwrap_or(i64::MAX),
        };
        if let Err(error) = session.SetMinUpdateInterval(interval) {
            tracing::warn!(%error, "MinUpdateInterval could not be set");
        }
        // The default, stated so that `changed_most` can rely on it: frames
        // carry the whole picture and only report which part changed.
        if let Err(error) = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly) {
            tracing::warn!(%error, "DirtyRegionMode could not be set");
        }

        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let closed_token = item
            .Closed(
                &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                    flag.store(true, Ordering::Release);
                    Ok(())
                }),
            )
            .context("GraphicsCaptureItem::Closed")?;

        session.StartCapture().context("StartCapture")?;
        tracing::info!(
            monitor = %monitor_name(monitor),
            width = size.Width,
            height = size.Height,
            buffers,
            min_update_interval_us = config.tuning.min_update_interval.as_micros(),
            "capture session started"
        );
        Ok(Self {
            monitor: monitor.into(),
            item,
            frame_pool,
            session,
            closed,
            closed_token,
            size,
            buffers,
            views: ViewCache::default(),
            last_frame_at: qpc_ticks(),
            muted: false,
        })
    }

    /// True once the capture item reported that it closed (monitor removed).
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Makes the session behave as if its item had closed (fault injection).
    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// True while the session's monitor is still the one to capture.
    pub(crate) fn monitor_is_target(&self) -> bool {
        self.monitor == captured_monitor().into()
    }

    /// Makes the session behave as if it had silently stopped delivering
    /// frames (fault injection).
    pub(crate) fn mute(&mut self) {
        self.muted = true;
    }

    /// How long, in QPC ticks at `now`, the session has delivered nothing.
    pub(crate) fn silent_for(&self, now: i64) -> i64 {
        now.saturating_sub(self.last_frame_at)
    }

    /// Starts the silence count again from `now`.
    pub(crate) fn restart_silence(&mut self, now: i64) {
        self.last_frame_at = now;
    }

    /// Takes every frame waiting in the pool at `now` (QPC ticks) and
    /// returns the newest together with the number taken; the older ones are
    /// closed at once so their buffers go straight back to the compositor.
    pub(crate) fn take_newest(
        &mut self,
        now: i64,
    ) -> Result<(Option<Direct3D11CaptureFrame>, u32), Error> {
        if self.muted {
            return Ok((None, 0));
        }
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        let mut taken = 0_u32;
        // Bounded: closing a frame frees a buffer the compositor may refill
        // while this loop runs.
        for _ in 0..self.buffers + 2 {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    taken += 1;
                    if let Some(older) = newest.replace(frame) {
                        close_frame(&older);
                    }
                }
                // "No frame waiting" is a null result with a success code.
                Err(error) if error.code() == S_OK => break,
                Err(source) => {
                    if let Some(frame) = &newest {
                        close_frame(frame);
                    }
                    return Err(Error::Windows {
                        context: "Direct3D11CaptureFramePool::TryGetNextFrame",
                        source,
                    });
                }
            }
        }
        if taken > 0 {
            self.last_frame_at = now;
        }
        Ok((newest, taken))
    }

    /// Whether `frame` changed at least half of the picture: the summed area
    /// of its dirty rectangles (they do not overlap) against the pool's
    /// size. A frame whose rectangles cannot be read counts as changed, so
    /// a failure here can never make a picture look stuck.
    pub(crate) fn changed_most(&self, frame: &Direct3D11CaptureFrame) -> bool {
        let Ok(regions) = frame.DirtyRegions() else {
            return true;
        };
        let mut changed = 0_i64;
        for rect in regions {
            changed += i64::from(rect.Width.max(0)) * i64::from(rect.Height.max(0));
        }
        let whole = i64::from(self.size.Width.max(1)) * i64::from(self.size.Height.max(1));
        changed.saturating_mul(2) >= whole
    }

    /// True when the captured content no longer has the size of the pool's
    /// buffers (display mode change).
    pub(crate) fn needs_resize(&self, content: SizeInt32) -> bool {
        content != self.size && content.Width > 0 && content.Height > 0
    }

    /// Recreates the frame pool for content of a new size. The frame that
    /// revealed the change must be discarded.
    pub(crate) fn resize(
        &mut self,
        graphics: &GraphicsDevice,
        content: SizeInt32,
    ) -> Result<(), Error> {
        self.views.clear();
        self.frame_pool
            .Recreate(
                &winrt_device(graphics)?,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                self.buffers,
                content,
            )
            .context("Direct3D11CaptureFramePool::Recreate")?;
        tracing::info!(
            from_width = self.size.Width,
            from_height = self.size.Height,
            width = content.Width,
            height = content.Height,
            "captured surface changed size; frame pool recreated"
        );
        self.size = content;
        Ok(())
    }

    /// The shader resource view of a frame's texture and the texture's real
    /// size (read from its description, not from the frame's `ContentSize`).
    pub(crate) fn view(
        &mut self,
        graphics: &GraphicsDevice,
        frame: &Direct3D11CaptureFrame,
    ) -> Result<&SourceView, Error> {
        let texture = frame_texture(frame)?;
        self.views.get_or_create(graphics, &texture)
    }
}

/// The Direct3D texture behind a captured frame: a buffer of the frame pool,
/// owned by the compositor again once the frame is closed.
pub(crate) fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D, Error> {
    let surface = frame.Surface().context("Direct3D11CaptureFrame::Surface")?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("IDirect3DSurface as IDirect3DDxgiInterfaceAccess")?;
    // SAFETY: plain COM call on a live interface; the requested interface
    // type is the one the generic return value names.
    unsafe { access.GetInterface() }.context("IDirect3DDxgiInterfaceAccess::GetInterface")
}

/// The WinRT wrapper of the Direct3D device that the frame pool wants.
/// Created where needed rather than stored: it is not `Send`.
fn winrt_device(graphics: &GraphicsDevice) -> Result<IDirect3DDevice, Error> {
    let dxgi: IDXGIDevice = graphics
        .device()
        .cast()
        .context("ID3D11Device as IDXGIDevice")?;
    // SAFETY: `dxgi` is a live DXGI device; the result is an owned object.
    let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .context("CreateDirect3D11DeviceFromDXGIDevice")?;
    inspectable.cast().context("IDirect3DDevice")
}

impl Drop for Session {
    fn drop(&mut self) {
        // Best effort: the objects are released right after either way.
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// Returns a frame's buffer to the compositor. Failure only means the frame
/// was already closed, and dropping the object releases it regardless.
pub(crate) fn close_frame(frame: &Direct3D11CaptureFrame) {
    let _ = frame.Close();
}

/// A captured texture ready to be sampled.
#[derive(Debug)]
pub(crate) struct SourceView {
    /// Address of the texture's COM object, used as the cache key only. The
    /// view holds a reference to the texture, so the address cannot be reused
    /// by another object while this entry exists.
    key: usize,
    pub(crate) view: [Option<ID3D11ShaderResourceView>; 1],
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Shader resource views of the frame pool's buffers.
///
/// The pool cycles through a handful of textures, so a view is created once
/// per buffer instead of once per frame.
#[derive(Debug, Default)]
struct ViewCache {
    entries: [Option<SourceView>; ViewCache::SIZE],
    evict: usize,
}

impl ViewCache {
    const SIZE: usize = 12;

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn get_or_create(
        &mut self,
        graphics: &GraphicsDevice,
        texture: &ID3D11Texture2D,
    ) -> Result<&SourceView, Error> {
        let key = texture.as_raw().addr();
        let position = self
            .entries
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|entry| entry.key == key));
        let index = match position {
            Some(index) => index,
            None => {
                let created = create_view(graphics, texture, key)?;
                let index = self
                    .entries
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or(self.evict);
                self.evict = (index + 1) % Self::SIZE;
                if let Some(entry) = self.entries.get_mut(index) {
                    *entry = Some(created);
                }
                index
            }
        };
        self.entries
            .get(index)
            .and_then(Option::as_ref)
            .ok_or(Error::UnexpectedTexture("view cache index out of range"))
    }
}

fn create_view(
    graphics: &GraphicsDevice,
    texture: &ID3D11Texture2D,
    key: usize,
) -> Result<SourceView, Error> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the out-pointer refers to a live local.
    unsafe { texture.GetDesc(&raw mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err(Error::UnexpectedTexture(
            "captured texture is not B8G8R8A8_UNORM",
        ));
    }
    let mut view = None;
    // SAFETY: `texture` is a live texture of this device and the out-pointer
    // refers to a live local. A null descriptor views the whole texture in
    // its own format.
    unsafe {
        graphics
            .device()
            .CreateShaderResourceView(texture, None, Some(&raw mut view))
    }
    .context("CreateShaderResourceView(captured frame)")?;
    Ok(SourceView {
        key,
        view: [view],
        width: desc.Width,
        height: desc.Height,
    })
}
