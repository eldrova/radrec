//! Compares what different capture methods see of a monitor, polled sixty
//! times a second the way the recorder polls: how many frames each delivers
//! and in how many of them the picture really changed.
//!
//! ```text
//! capture_methods --method wgc-monitor|wgc-window [--display N]
//!                 [--seconds N] [--window-class NAME | --window-title TEXT]
//!                 [--overlay layered|opaque] [--overlay-size N] [--overlay-at S]
//!                 [--buffers N] [--renew-ms N]
//! ```
//!
//! * `wgc-monitor`: Windows.Graphics.Capture of the monitor (what the
//!   recorder uses).
//! * `wgc-window`: Windows.Graphics.Capture of one window, found by class
//!   (default `rc_detect_present_game`) or title.
//! * `--overlay` additionally opens a small topmost window of this process
//!   in the monitor's top-left corner (one pixel unless `--overlay-size`),
//!   to see whether another window on top makes the game present through
//!   the compositor again. `layered` is an almost transparent click-through
//!   window, which the game's window is not clipped by; `opaque` is an
//!   ordinary black one, which takes that corner out of the game window's
//!   visible region. `--overlay-at S` opens it S seconds into the run
//!   (default 0); from then on it is put back on top every slot, so a
//!   test window that keeps raising itself cannot stay above it.
//!
//! `--renew-ms N` replaces a `wgc-monitor` session that has delivered
//! nothing for N milliseconds, as the recorder's watchdog does, and prints
//! the signature of the first picture each replacement delivers, to tell
//! whether it is current or the one from before the silence.
//!
//! Every frame's dirty rectangles are reported as well (`dirty:` per second:
//! frames whose rectangles cover at least half the picture, less, none).
//!
//! "Changed" is judged from one row of pixels in the middle of the picture
//! (read back to memory, this probe only): the `present_game` test window
//! moves a white bar and steps its background every frame.

#![expect(
    unsafe_code,
    reason = "probe: DXGI, Direct3D 11 and WinRT interop are FFI"
)]

use std::error::Error;
use std::time::{Duration, Instant};

use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, FindWindowW, HWND_TOPMOST, LWA_ALPHA, MSG,
    PM_REMOVE, PeekMessageW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetLayeredWindowAttributes, SetWindowPos, ShowWindow, WINDOW_STYLE, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{HSTRING, IInspectable, Interface, PCWSTR, w};

type Res<T> = Result<T, Box<dyn Error>>;

/// The static control style that fills the window with black.
const SS_BLACKRECT: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    WgcMonitor,
    WgcWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlay {
    Layered,
    Opaque,
}

struct Options {
    method: Method,
    display: u32,
    seconds: u64,
    class: String,
    title: Option<String>,
    overlay: Option<Overlay>,
    overlay_size: i32,
    overlay_at: f64,
    buffers: i32,
    renew_ms: Option<u64>,
}

fn parse() -> Res<Options> {
    let mut o = Options {
        method: Method::WgcMonitor,
        display: 2,
        seconds: 5,
        class: "rc_detect_present_game".into(),
        title: None,
        overlay: None,
        overlay_size: 1,
        overlay_at: 0.0,
        renew_ms: None,
        buffers: 2,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--method" => {
                o.method = match value()?.as_str() {
                    "wgc-monitor" => Method::WgcMonitor,
                    "wgc-window" => Method::WgcWindow,
                    other => return Err(format!("unknown method {other}").into()),
                }
            }
            "--display" => o.display = value()?.parse()?,
            "--seconds" => o.seconds = value()?.parse()?,
            "--window-class" => o.class = value()?,
            "--window-title" => o.title = Some(value()?),
            "--overlay" => {
                o.overlay = Some(match value()?.as_str() {
                    "layered" => Overlay::Layered,
                    "opaque" => Overlay::Opaque,
                    other => return Err(format!("unknown overlay {other}").into()),
                })
            }
            "--overlay-size" => o.overlay_size = value()?.parse()?,
            "--overlay-at" => o.overlay_at = value()?.parse()?,
            "--renew-ms" => o.renew_ms = Some(value()?.parse()?),
            "--buffers" => o.buffers = value()?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(o)
}

/// The adapter and output of `\\.\DISPLAY<number>`.
fn find_output(number: u32) -> Res<(IDXGIAdapter1, IDXGIOutput)> {
    let wanted = format!("\\\\.\\DISPLAY{number}");
    // SAFETY: plain DXGI enumeration; every result is an owned COM pointer.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut i = 0;
            while let Ok(output) = adapter.EnumOutputs(i) {
                let desc = output.GetDesc()?;
                let len = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(desc.DeviceName.get(..len).unwrap_or_default());
                if name.eq_ignore_ascii_case(&wanted) {
                    return Ok((adapter, output));
                }
                i += 1;
            }
            a += 1;
        }
    }
    Err(format!("no output {wanted}").into())
}

struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

fn create_device(adapter: &IDXGIAdapter1) -> Res<Device> {
    let mut device = None;
    let mut context = None;
    // SAFETY: the out-pointers refer to live locals.
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&raw mut device),
            None,
            Some(&raw mut context),
        )?;
    }
    Ok(Device {
        device: device.ok_or("no device")?,
        context: context.ok_or("no context")?,
    })
}

/// One row of a captured texture, read back to memory.
struct RowReader {
    staging: Option<(ID3D11Texture2D, u32)>,
}

impl RowReader {
    /// A signature of the middle row: where the white bar starts and the
    /// colour of the row's first pixel.
    fn signature(&mut self, gpu: &Device, texture: &ID3D11Texture2D) -> Res<(u32, u32)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the out-pointer refers to a live local.
        unsafe { texture.GetDesc(&raw mut desc) };
        if self.staging.as_ref().is_none_or(|(_, w)| *w != desc.Width) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
                ..Default::default()
            };
            let mut staging = None;
            // SAFETY: valid description and out-pointer.
            unsafe {
                gpu.device.CreateTexture2D(
                    &raw const staging_desc,
                    None,
                    Some(&raw mut staging),
                )?;
            }
            self.staging = Some((staging.ok_or("no staging texture")?, desc.Width));
        }
        let (staging, width) = self.staging.as_ref().ok_or("no staging texture")?;
        let row = desc.Height / 2;
        let source = D3D11_BOX {
            left: 0,
            top: row,
            front: 0,
            right: *width,
            bottom: row + 1,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are live and on this device; the box lies
        // inside the source; the mapping is read within its one row of
        // `width * 4` bytes and released before returning.
        unsafe {
            gpu.context.CopySubresourceRegion(
                staging,
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&raw const source),
            );
            gpu.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))?;
            let bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), *width as usize * 4);
            let pixels = bytes.as_chunks::<4>().0;
            let first = pixels
                .first()
                .map_or(0, |p| u32::from_le_bytes(*p) & 0x00ff_ffff);
            let bar = pixels
                .iter()
                .position(|p| p.iter().take(3).all(|&c| c > 240))
                .map_or(u32::MAX, |x| u32::try_from(x).unwrap_or(u32::MAX));
            gpu.context.Unmap(staging, 0);
            Ok((bar, first))
        }
    }
}

struct Wgc {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    held: Option<windows::Graphics::Capture::Direct3D11CaptureFrame>,
    area: f64,
    /// What reading the dirty regions cost since the last report: calls, total, worst.
    dirty_cost: (u32, Duration, Duration),
}

/// The share of the picture the dirty rectangles of `frame` cover (their
/// summed area over the picture's, at most 1), or `None` when the system
/// reports none.
fn dirty_share(
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    area: f64,
) -> Option<f64> {
    let regions = frame.DirtyRegions().ok()?;
    let mut sum = 0.0;
    for rect in regions {
        sum += f64::from(rect.Width) * f64::from(rect.Height);
    }
    Some((sum / area.max(1.0)).min(1.0))
}

impl Wgc {
    fn start(gpu: &Device, item: GraphicsCaptureItem, buffers: i32) -> Res<Self> {
        let dxgi: IDXGIDevice = gpu.device.cast()?;
        // SAFETY: `dxgi` is a live DXGI device.
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?;
        let device: IDirect3DDevice = inspectable.cast()?;
        let size = item.Size()?;
        println!("item size {}x{}", size.Width, size.Height);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            buffers,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);
        let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { duration: 10_000 });
        match session.DirtyRegionMode() {
            Ok(mode) => println!(
                "default dirty region mode {} (ReportOnly is {})",
                mode.0,
                GraphicsCaptureDirtyRegionMode::ReportOnly.0
            ),
            Err(error) => println!("dirty region mode unreadable: {error}"),
        }
        if let Err(error) = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly) {
            println!("dirty regions unavailable: {error}");
        }
        session.StartCapture()?;
        Ok(Self {
            _item: item,
            pool,
            session,
            held: None,
            area: f64::from(size.Width) * f64::from(size.Height),
            dirty_cost: (0, Duration::ZERO, Duration::ZERO),
        })
    }

    /// The newest frame waiting, like the recorder: the previous one stays
    /// held until this call. With it, the largest dirty share among the
    /// frames taken.
    fn poll(&mut self) -> Res<Option<(ID3D11Texture2D, u32, Option<f64>)>> {
        let mut newest = None;
        let mut taken = 0;
        let mut share: Option<f64> = None;
        for _ in 0..10 {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    taken += 1;
                    let asked = Instant::now();
                    let this = dirty_share(&frame, self.area);
                    let cost = asked.elapsed();
                    self.dirty_cost.0 += 1;
                    self.dirty_cost.1 += cost;
                    self.dirty_cost.2 = self.dirty_cost.2.max(cost);
                    if let Some(this) = this {
                        share = Some(share.map_or(this, |s| s.max(this)));
                    }
                    if let Some(old) = newest.replace(frame) {
                        let _: windows::core::Result<()> = old.Close();
                    }
                }
                Err(error) if error.code() == S_OK => break,
                Err(error) => return Err(error.into()),
            }
        }
        let Some(frame) = newest else {
            return Ok(None);
        };
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: plain COM call; the generic names the interface asked for.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        if let Some(old) = self.held.replace(frame) {
            let _ = old.Close();
        }
        Ok(Some((texture, taken, share)))
    }
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// A small topmost window in the corner of `rect` that takes no focus.
fn overlay(rect: RECT, kind: Overlay, size: i32) -> Res<HWND> {
    let style = match kind {
        Overlay::Layered => WS_EX_LAYERED | WS_EX_TRANSPARENT,
        Overlay::Opaque => Default::default(),
    };
    // SAFETY: plain Win32 calls with static strings; the window belongs to
    // this thread, which pumps no messages for it (a static control with a
    // black frame style paints itself when the system asks, and for the few
    // seconds of a probe run nothing else is needed).
    unsafe {
        let hwnd = CreateWindowExW(
            style | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("Static"),
            w!("rc overlay"),
            WS_POPUP | WINDOW_STYLE(SS_BLACKRECT),
            rect.left,
            rect.top,
            size,
            size,
            None,
            None,
            None,
            None,
        )?;
        if kind == Overlay::Layered {
            SetLayeredWindowAttributes(hwnd, Default::default(), 1, LWA_ALPHA)?;
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        Ok(hwnd)
    }
}

fn main() -> Res<()> {
    let o = parse()?;
    let (adapter, output) = find_output(o.display)?;
    let gpu = create_device(&adapter)?;
    // SAFETY: plain COM call on a live interface.
    let desc = unsafe { output.GetDesc() }?;
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let mut wgc = match o.method {
        Method::WgcMonitor => {
            // SAFETY: the monitor handle was just returned by DXGI.
            let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(desc.Monitor) }?;
            Wgc::start(&gpu, item, o.buffers)?
        }
        Method::WgcWindow => {
            let class = HSTRING::from(o.class.as_str());
            let title = o.title.as_deref().map(HSTRING::from);
            // SAFETY: both strings outlive the call.
            let hwnd = unsafe {
                match &title {
                    Some(title) => FindWindowW(PCWSTR::null(), title),
                    None => FindWindowW(&class, PCWSTR::null()),
                }
            }?;
            // SAFETY: `hwnd` was just found; a stale handle fails the call.
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }?;
            Wgc::start(&gpu, item, o.buffers)?
        }
    };
    let mut overlay_window = None;

    let mut reader = RowReader { staging: None };
    let started = Instant::now();
    let mut previous = None;
    let (mut delivered, mut changed, mut second) = (0_u32, 0_u32, 1_u64);
    let (mut total_delivered, mut total_changed) = (0_u32, 0_u32);
    let mut slot = 0_u32;
    let mut last_delivery = Instant::now();
    let mut report_next = true;
    // Delivered frames by the share of the picture their dirty rectangles
    // cover: at least half, less, none, not reported.
    let (mut wide, mut narrow, mut empty, mut unknown) = (0_u32, 0_u32, 0_u32, 0_u32);
    loop {
        let due = Duration::from_secs_f64(f64::from(slot) / 60.0);
        let now = started.elapsed();
        if now < due {
            std::thread::sleep(due - now);
        }
        slot += 1;
        if started.elapsed() >= Duration::from_secs(o.seconds) {
            break;
        }
        if let Some(kind) = o.overlay
            && overlay_window.is_none()
            && started.elapsed().as_secs_f64() >= o.overlay_at
        {
            overlay_window = Some(overlay(desc.DesktopCoordinates, kind, o.overlay_size)?);
            println!("overlay opened at t={:.2}", started.elapsed().as_secs_f64());
        }
        if let Some(hwnd) = overlay_window {
            let mut msg = MSG::default();
            // SAFETY: a plain message pump for this thread's window, so
            // that Windows never takes it for hung.
            unsafe {
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&raw const msg);
                }
            }
            // SAFETY: the window belongs to this thread.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            };
        }
        if let Some(limit) = o.renew_ms
            && o.method == Method::WgcMonitor
            && last_delivery.elapsed() >= Duration::from_millis(limit)
        {
            // SAFETY: the monitor handle was returned by DXGI and stays valid.
            let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(desc.Monitor) }?;
            let fresh = Wgc::start(&gpu, item, o.buffers)?;
            wgc = fresh;
            last_delivery = Instant::now();
            report_next = true;
            println!(
                "session renewed at t={:.2}",
                started.elapsed().as_secs_f64()
            );
        }
        let frame = wgc.poll()?;
        if let Some((texture, _count, share)) = frame {
            delivered += 1;
            match share {
                Some(share) if share >= 0.5 => wide += 1,
                Some(share) if share > 0.0 => narrow += 1,
                Some(_) => empty += 1,
                None => unknown += 1,
            }
            let signature = reader
                .signature(&gpu, &texture)
                .map_err(|error| format!("reading a row back: {error}"))?;
            if previous != Some(signature) {
                changed += 1;
                previous = Some(signature);
            }
            last_delivery = Instant::now();
            if std::mem::take(&mut report_next) {
                println!(
                    "first picture at t={:.2}: bar at x={} first pixel {:06x}",
                    started.elapsed().as_secs_f64(),
                    signature.0,
                    signature.1
                );
            }
        }
        if started.elapsed() >= Duration::from_secs(second) {
            let (calls, total, worst) =
                std::mem::replace(&mut wgc.dirty_cost, (0, Duration::ZERO, Duration::ZERO));
            println!(
                "t={second} delivered={delivered} changed={changed} dirty: wide={wide} narrow={narrow} empty={empty} unknown={unknown} read_us: calls={calls} total={} max={}",
                total.as_micros(),
                worst.as_micros()
            );
            (wide, narrow, empty, unknown) = (0, 0, 0, 0);
            total_delivered += delivered;
            total_changed += changed;
            (delivered, changed) = (0, 0);
            second += 1;
        }
    }
    println!(
        "{:?}: delivered {total_delivered} changed {total_changed} in {} s",
        o.method,
        second - 1
    );
    if let Some(hwnd) = overlay_window {
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
    }
    Ok(())
}
