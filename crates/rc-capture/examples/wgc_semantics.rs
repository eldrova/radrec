//! Establishes how Windows.Graphics.Capture behaves in the situations the
//! pacing design relies on, with fully controlled content: a small window of
//! our own, captured as a *window* (so nothing else on the desktop matters),
//! that presents a new flat colour only when the experiment says so.
//!
//! 1. Idle: with nothing presented, do frames arrive?
//! 2. One update: does exactly one frame arrive, with the new colour?
//! 3. Starved pool: updates happen while every buffer is in use; when a
//!    buffer is finally returned and nothing changes any more, is the latest
//!    state still delivered, or is it lost until the next change?
//! 4. Throttle: two updates inside one `MinUpdateInterval`, then nothing;
//!    is the second one delivered when the interval expires?
//!
//! Prints one line per experiment and exits non-zero if the capture could
//! not be set up.

#![expect(
    unsafe_code,
    reason = "Win32 windowing, Direct3D 11 and WinRT interop are FFI"
)]

use std::error::Error;
use std::time::{Duration, Instant};

use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Interface, w};

const SIZE: i32 = 200;

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwarding the arguments the system passed in, unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct Stage {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    target: Option<ID3D11RenderTargetView>,
    staging: ID3D11Texture2D,
}

impl Stage {
    fn new() -> Result<Self, Box<dyn Error>> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: SIZE.cast_unsigned(),
            Height: SIZE.cast_unsigned(),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
            ..Default::default()
        };
        let mut target = None;
        let mut staging = None;
        // SAFETY: descriptors, strings and out-pointers are live locals; the
        // window procedure is a valid `extern "system"` function.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSEXW {
                cbSize: u32::try_from(size_of::<WNDCLASSEXW>())?,
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("rc-capture-wgc-semantics"),
                ..Default::default()
            };
            if RegisterClassExW(&raw const class) == 0 {
                return Err(windows::core::Error::from_thread().into());
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("rc-capture-wgc-semantics"),
                w!("rc-capture WGC semantics"),
                WS_POPUP,
                60,
                60,
                SIZE,
                SIZE,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )?;
            let device = device.ok_or("no device")?;
            let context = context.ok_or("no context")?;
            let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
            let swap_chain =
                factory.CreateSwapChainForHwnd(&device, hwnd, &raw const desc, None, None)?;
            let back_buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
            device.CreateRenderTargetView(&back_buffer, None, Some(&raw mut target))?;
            device.CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))?;
            Ok(Self {
                hwnd,
                device,
                context,
                swap_chain,
                target,
                staging: staging.ok_or("no staging texture")?,
            })
        }
    }

    /// Shows a new flat grey level in the window.
    fn present(&self, level: u8) -> Result<(), Box<dyn Error>> {
        let value = f32::from(level) / 255.0;
        // SAFETY: the view belongs to this device's swap chain back buffer.
        unsafe {
            self.context
                .ClearRenderTargetView(self.target.as_ref(), &[value, value, value, 1.0]);
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    /// The grey level at the centre of a captured frame.
    fn level_of(&self, frame: &Direct3D11CaptureFrame) -> Result<u8, Box<dyn Error>> {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let centre = (SIZE / 2).cast_unsigned();
        let region = D3D11_BOX {
            left: centre,
            top: centre,
            front: 0,
            right: centre + 1,
            bottom: centre + 1,
            back: 1,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are live objects of this device; the box lies
        // inside the captured texture; the mapped pointer addresses the one
        // BGRA pixel of the 1x1 staging texture until `Unmap`.
        unsafe {
            let texture: ID3D11Texture2D = access.GetInterface()?;
            self.context.CopySubresourceRegion(
                &self.staging,
                0,
                0,
                0,
                0,
                &texture,
                0,
                Some(&raw const region),
            );
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))?;
            let level = if mapped.pData.is_null() {
                0
            } else {
                // Green channel of the BGRA pixel.
                *mapped.pData.cast::<u8>().add(1)
            };
            self.context.Unmap(&self.staging, 0);
            Ok(level)
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // SAFETY: `hwnd` is the window this thread created.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

fn pump_for(duration: Duration) {
    let end = Instant::now() + duration;
    let mut message = MSG::default();
    while Instant::now() < end {
        // SAFETY: `message` is a live local; standard message pump.
        unsafe {
            while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&raw const message);
                DispatchMessageW(&raw const message);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Capture {
    fn start(stage: &Stage, buffers: i32, interval: Duration) -> Result<Self, Box<dyn Error>> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: `hwnd` is a live top-level window owned by this thread.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(stage.hwnd) }?;
        let dxgi: IDXGIDevice = stage.device.cast()?;
        // SAFETY: `dxgi` is a live DXGI device; the result is an owned object.
        let wrapped = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?;
        let device: IDirect3DDevice = wrapped.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            buffers,
            item.Size()?,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        let _ = session.SetIsBorderRequired(false);
        session.SetMinUpdateInterval(TimeSpan {
            duration: i64::try_from(interval.as_nanos() / 100)?,
        })?;
        session.StartCapture()?;
        Ok(Self { pool, session })
    }

    fn take(&self) -> Option<Direct3D11CaptureFrame> {
        self.pool.TryGetNextFrame().ok()
    }

    /// Takes and closes every waiting frame; returns their grey levels.
    fn drain(&self, stage: &Stage) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut levels = Vec::new();
        while let Some(frame) = self.take() {
            levels.push(stage.level_of(&frame)?);
            frame.Close()?;
        }
        Ok(levels)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let stage = Stage::new()?;
    stage.present(10)?;
    pump_for(Duration::from_millis(300));

    // Experiments 1-3 use the production settings: two buffers, 1 ms interval.
    let capture = Capture::start(&stage, 2, Duration::from_millis(1))?;
    pump_for(Duration::from_millis(500));
    let initial = capture.drain(&stage)?;
    println!(
        "start: {} frame(s) delivered without any change, levels {initial:?}",
        initial.len()
    );

    pump_for(Duration::from_secs(2));
    let idle = capture.drain(&stage)?;
    println!("1 idle 2 s: {} frame(s) arrived (expected 0)", idle.len());

    stage.present(50)?;
    pump_for(Duration::from_millis(500));
    let single = capture.drain(&stage)?;
    println!("2 one update to level 50: frames with levels {single:?} (expected [50])");

    // 3: hold one frame, let the other buffer fill, then change twice more
    // while no buffer is free.
    stage.present(100)?;
    pump_for(Duration::from_millis(200));
    let held = capture.take().ok_or("no frame to hold")?;
    let held_level = stage.level_of(&held)?;
    stage.present(110)?;
    pump_for(Duration::from_millis(200)); // fills the second buffer
    stage.present(120)?;
    pump_for(Duration::from_millis(50));
    stage.present(130)?; // the final state, presented while the pool is starved
    pump_for(Duration::from_millis(500));
    let queued = capture.take().ok_or("no queued frame")?;
    let queued_level = stage.level_of(&queued)?;
    let extra = capture.take().is_some();
    // Return one buffer and change nothing: is level 130 delivered?
    held.Close()?;
    pump_for(Duration::from_millis(1000));
    let after_release = capture.drain(&stage)?;
    queued.Close()?;
    pump_for(Duration::from_millis(1000));
    let after_second_release = capture.drain(&stage)?;
    println!(
        "3 starved pool: held level {held_level}, queued level {queued_level}, third frame while starved: {extra}; after returning one buffer with no further change: {after_release:?}; after returning the other: {after_second_release:?} (final state is 130)"
    );
    drop(capture);

    // 4: throttling by MinUpdateInterval with buffers to spare.
    pump_for(Duration::from_millis(300));
    let capture = Capture::start(&stage, 4, Duration::from_millis(400))?;
    pump_for(Duration::from_millis(1000));
    let _ = capture.drain(&stage)?;
    stage.present(200)?;
    pump_for(Duration::from_millis(50));
    stage.present(210)?; // 50 ms after the previous update, then nothing
    pump_for(Duration::from_millis(150));
    let early = capture.drain(&stage)?;
    pump_for(Duration::from_millis(1500));
    let late = capture.drain(&stage)?;
    println!(
        "4 throttle 400 ms: within 200 ms of two updates (200 then 210): {early:?}; in the following 1.5 s with no change: {late:?} (final state is 210)"
    );
    Ok(())
}
