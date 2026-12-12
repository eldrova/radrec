//! A stand-in "game" that presents through Direct3D 9, 11 or 12, windowed
//! fullscreen or exclusive fullscreen, for checking which presentation
//! paths the recorder's capture sees.
//!
//! ```text
//! present_api --api d3d9|d3d11|d3d11-blt|d3d12 [--display N] [--seconds N]
//!             [--exclusive] [--vsync 0|1] [--no-activate] [--topmost]
//! ```
//!
//! The window is a borderless popup that covers the monitor `\\.\DISPLAYN`
//! (default 2). `--exclusive` asks for exclusive fullscreen: a non-windowed
//! Direct3D 9 device, or `IDXGISwapChain::SetFullscreenState(TRUE)`.
//! `d3d11` uses a flip-model swap chain, `d3d11-blt` the old blit model
//! (`DXGI_SWAP_EFFECT_DISCARD`). `--topmost` keeps the window above the
//! taskbar without taking the focus (see `present_game`).
//!
//! The picture is the one `present_game` draws: a background whose colour
//! steps every frame and a white bar that crosses the window every two
//! seconds. Once a second it prints `present_api t=<s> fps=<n>
//! foreground=<bool>` and at the end `present_api frames=<n> seconds=<s>
//! fps=<mean>`.

#![expect(unsafe_code, reason = "test window: Win32 window and Direct3D FFI")]

use std::time::Instant;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D9::{
    D3D_SDK_VERSION, D3DADAPTER_DEFAULT, D3DCLEAR_TARGET, D3DCREATE_HARDWARE_VERTEXPROCESSING,
    D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8, D3DPRESENT_INTERVAL_IMMEDIATE, D3DPRESENT_INTERVAL_ONE,
    D3DPRESENT_PARAMETERS, D3DRECT, D3DSWAPEFFECT_DISCARD, Direct3DCreate9, IDirect3DDevice9,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_FENCE_FLAG_NONE,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_STATE_PRESENT,
    D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12CreateDevice, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12DescriptorHeap, ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_DISCARD, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIFactory2, IDXGISwapChain1,
    IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, HWND_TOPMOST,
    IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
    TranslateMessage, WINDOW_EX_STYLE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_EX_NOACTIVATE, WS_POPUP,
};
use windows::core::{BOOL, Interface, w};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// `D3DERR_DEVICELOST` and `D3DERR_DEVICENOTRESET` (d3d9.h), which the
/// `windows` crate does not carry.
const D3DERR_DEVICELOST: windows::core::HRESULT =
    windows::core::HRESULT(0x8876_0868_u32.cast_signed());
const D3DERR_DEVICENOTRESET: windows::core::HRESULT =
    windows::core::HRESULT(0x8876_0869_u32.cast_signed());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Api {
    D3d9,
    D3d11,
    D3d11Blt,
    D3d12,
}

#[derive(Debug)]
struct Opts {
    api: Api,
    display: u32,
    seconds: f64,
    exclusive: bool,
    vsync: u32,
    no_activate: bool,
    topmost: bool,
}

fn parse() -> Res<Opts> {
    let mut o = Opts {
        api: Api::D3d11,
        display: 2,
        seconds: 8.0,
        exclusive: false,
        vsync: 1,
        no_activate: false,
        topmost: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--api" => {
                o.api = match value()?.as_str() {
                    "d3d9" => Api::D3d9,
                    "d3d11" => Api::D3d11,
                    "d3d11-blt" => Api::D3d11Blt,
                    "d3d12" => Api::D3d12,
                    other => return Err(format!("unknown api {other}").into()),
                }
            }
            "--display" => o.display = value()?.parse()?,
            "--seconds" => o.seconds = value()?.parse()?,
            "--vsync" => o.vsync = value()?.parse()?,
            "--exclusive" => o.exclusive = true,
            "--no-activate" => o.no_activate = true,
            "--topmost" => o.topmost = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(o)
}

fn main() {
    let result = parse().and_then(|o| {
        if o.display == 1 {
            return Err("refusing to go fullscreen on the primary monitor".into());
        }
        run(&o)
    });
    if let Err(error) = result {
        eprintln!("present_api: {error}");
        std::process::exit(1);
    }
}

// SAFETY: only Windows calls this, as the window procedure registered in
// `run`, with valid message arguments.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        // SAFETY: called on the window's own thread.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // SAFETY: forwards the unmodified message to the default procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The monitor handle and rectangle of `\\.\DISPLAY<number>`.
fn display(number: u32) -> Option<(HMONITOR, RECT)> {
    // SAFETY: only `display` passes this to EnumDisplayMonitors, with an
    // LPARAM holding a `&mut Vec` that outlives the call.
    unsafe extern "system" fn each(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec` passed by `display`.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, String, RECT)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
        // SAFETY: `info` is a MONITORINFOEXW with cbSize set.
        if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(info.szDevice.get(..len).unwrap_or_default());
            found.push((monitor, name, info.monitorInfo.rcMonitor));
        }
        BOOL(1)
    }
    let mut found: Vec<(HMONITOR, String, RECT)> = Vec::new();
    // SAFETY: the callback only uses the Vec, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(each),
            LPARAM(std::ptr::from_mut(&mut found) as isize),
        )
    };
    let wanted = format!("\\\\.\\DISPLAY{number}");
    found
        .into_iter()
        .find(|(_, name, _)| name.eq_ignore_ascii_case(&wanted))
        .map(|(monitor, _, rect)| (monitor, rect))
}

/// The DXGI adapter that drives `monitor`.
fn adapter_for(monitor: HMONITOR) -> Res<(IDXGIFactory2, IDXGIAdapter1)> {
    // SAFETY: plain DXGI enumeration; every result is an owned COM pointer.
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut i = 0;
            while let Ok(output) = adapter.EnumOutputs(i) {
                if output.GetDesc()?.Monitor == monitor {
                    return Ok((factory, adapter));
                }
                i += 1;
            }
            a += 1;
        }
    }
    Err("no adapter drives that monitor".into())
}

/// The bar's rectangle at `elapsed` seconds in a `width` x `height` picture.
#[expect(
    clippy::cast_possible_truncation,
    reason = "test picture arithmetic on small numbers"
)]
fn bar(elapsed: f64, width: u32, height: u32) -> RECT {
    let bar_width = width / 20;
    let x = ((elapsed % 2.0) / 2.0 * f64::from(width - bar_width)) as i32;
    RECT {
        left: x,
        top: 0,
        right: x + bar_width.cast_signed(),
        bottom: height.cast_signed(),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "test picture arithmetic on small numbers"
)]
fn background(frame: u64) -> [f32; 4] {
    let step = (frame % 64) as f32 / 64.0;
    [0.1 + 0.3 * step, 0.25, 0.45 - 0.3 * step, 1.0]
}

enum Renderer {
    D3d9 {
        device: IDirect3DDevice9,
        params: D3DPRESENT_PARAMETERS,
        lost: u64,
    },
    D3d11 {
        device: ID3D11Device,
        context: ID3D11DeviceContext1,
        swap_chain: IDXGISwapChain1,
    },
    D3d12(Box<D3d12>),
}

struct D3d12 {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    swap_chain: IDXGISwapChain3,
    heap: ID3D12DescriptorHeap,
    rtv_size: usize,
    buffers: Vec<ID3D12Resource>,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fence_value: u64,
    event: HANDLE,
}

const BUFFERS: u32 = 2;

/// The DXGI presentation model of a swap chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Model {
    Flip,
    Blit,
}

fn swap_chain_desc(width: u32, height: u32, model: Model) -> DXGI_SWAP_CHAIN_DESC1 {
    let blt = model == Model::Blit;
    DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: if blt { 1 } else { BUFFERS },
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: if blt {
            DXGI_SWAP_EFFECT_DISCARD
        } else {
            DXGI_SWAP_EFFECT_FLIP_DISCARD
        },
        AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
        Flags: 0,
        Stereo: BOOL(0),
    }
}

/// Goes exclusive fullscreen on the output the window is on and resizes
/// the buffers to the mode.
fn go_exclusive(swap_chain: &IDXGISwapChain1) -> Res<()> {
    // SAFETY: plain DXGI calls on a live swap chain.
    unsafe {
        let result = swap_chain.SetFullscreenState(true, None);
        println!("present_api SetFullscreenState(TRUE): {result:?}");
        result?;
        swap_chain.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        let mut state = BOOL(0);
        swap_chain.GetFullscreenState(Some(&raw mut state), None)?;
        println!("present_api fullscreen state {}", state.as_bool());
    }
    Ok(())
}

impl Renderer {
    fn new(o: &Opts, hwnd: HWND, monitor: HMONITOR, width: u32, height: u32) -> Res<Self> {
        match o.api {
            Api::D3d9 => Self::d3d9(o, hwnd, monitor, width, height),
            Api::D3d11 | Api::D3d11Blt => Self::d3d11(o, hwnd, monitor, width, height),
            Api::D3d12 => Self::d3d12(o, hwnd, monitor, width, height),
        }
    }

    fn d3d9(o: &Opts, hwnd: HWND, monitor: HMONITOR, width: u32, height: u32) -> Res<Self> {
        // SAFETY: plain Direct3D 9 calls; the parameters are a valid local
        // and the window lives for the device's life.
        unsafe {
            let d3d = Direct3DCreate9(D3D_SDK_VERSION).ok_or("Direct3DCreate9 failed")?;
            let adapter = (0..d3d.GetAdapterCount())
                .find(|&a| d3d.GetAdapterMonitor(a) == monitor)
                .unwrap_or(D3DADAPTER_DEFAULT);
            let mut mode = Default::default();
            d3d.GetAdapterDisplayMode(adapter, &raw mut mode)?;
            let mut params = D3DPRESENT_PARAMETERS {
                BackBufferWidth: width,
                BackBufferHeight: height,
                BackBufferFormat: D3DFMT_X8R8G8B8,
                BackBufferCount: 1,
                SwapEffect: D3DSWAPEFFECT_DISCARD,
                hDeviceWindow: hwnd,
                Windowed: BOOL::from(!o.exclusive),
                FullScreen_RefreshRateInHz: if o.exclusive { mode.RefreshRate } else { 0 },
                PresentationInterval: if o.vsync == 0 {
                    D3DPRESENT_INTERVAL_IMMEDIATE.cast_unsigned()
                } else {
                    D3DPRESENT_INTERVAL_ONE.cast_unsigned()
                },
                ..Default::default()
            };
            let mut device = None;
            let result = d3d.CreateDevice(
                adapter,
                D3DDEVTYPE_HAL,
                hwnd,
                D3DCREATE_HARDWARE_VERTEXPROCESSING.cast_unsigned(),
                &raw mut params,
                &raw mut device,
            );
            println!(
                "present_api d3d9 adapter {adapter} mode {}x{}@{} CreateDevice: {result:?}",
                mode.Width, mode.Height, mode.RefreshRate
            );
            result?;
            Ok(Self::D3d9 {
                device: device.ok_or("no device")?,
                params,
                lost: 0,
            })
        }
    }

    fn d3d11(o: &Opts, hwnd: HWND, monitor: HMONITOR, width: u32, height: u32) -> Res<Self> {
        let (factory, adapter) = adapter_for(monitor)?;
        let mut device = None;
        let mut context = None;
        // SAFETY: the out-pointers refer to live locals; the window lives
        // for the swap chain's life.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )?;
            let device: ID3D11Device = device.ok_or("no device")?;
            let context: ID3D11DeviceContext = context.ok_or("no context")?;
            let desc = swap_chain_desc(
                width,
                height,
                if o.api == Api::D3d11Blt {
                    Model::Blit
                } else {
                    Model::Flip
                },
            );
            let swap_chain =
                factory.CreateSwapChainForHwnd(&device, hwnd, &raw const desc, None, None)?;
            if o.exclusive {
                go_exclusive(&swap_chain)?;
            }
            Ok(Self::D3d11 {
                device,
                context: context.cast()?,
                swap_chain,
            })
        }
    }

    fn d3d12(o: &Opts, hwnd: HWND, monitor: HMONITOR, width: u32, height: u32) -> Res<Self> {
        let (factory, adapter) = adapter_for(monitor)?;
        // SAFETY: plain Direct3D 12 and DXGI calls with valid descriptions
        // and out-pointers; the window lives for the swap chain's life.
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &raw mut device)?;
            let device = device.ok_or("no device")?;
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
            let desc = swap_chain_desc(width, height, Model::Flip);
            let swap_chain =
                factory.CreateSwapChainForHwnd(&queue, hwnd, &raw const desc, None, None)?;
            if o.exclusive {
                go_exclusive(&swap_chain)?;
            }
            let swap_chain: IDXGISwapChain3 = swap_chain.cast()?;
            let heap: ID3D12DescriptorHeap =
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: BUFFERS,
                    ..Default::default()
                })?;
            let rtv_size =
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            let start = heap.GetCPUDescriptorHandleForHeapStart();
            let mut buffers = Vec::new();
            for i in 0..BUFFERS {
                let buffer: ID3D12Resource = swap_chain.GetBuffer(i)?;
                let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: start.ptr + i as usize * rtv_size,
                };
                device.CreateRenderTargetView(&buffer, None, handle);
                buffers.push(buffer);
            }
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Self::D3d12(Box::new(D3d12 {
                device,
                queue,
                swap_chain,
                heap,
                rtv_size,
                buffers,
                allocator,
                list,
                fence,
                fence_value: 0,
                event,
            })))
        }
    }

    /// Draws and presents one frame.
    fn frame(&mut self, vsync: u32, elapsed: f64, frame: u64, width: u32, height: u32) -> Res<()> {
        let color = background(frame);
        let bar = bar(elapsed, width, height);
        match self {
            Self::D3d9 {
                device,
                params,
                lost,
            } => {
                // SAFETY: plain Direct3D 9 calls on a live device with
                // valid local arguments.
                unsafe {
                    match device.TestCooperativeLevel() {
                        Ok(()) => {}
                        Err(error) if error.code() == D3DERR_DEVICENOTRESET => {
                            device.Reset(params)?;
                            println!("present_api d3d9 device reset");
                        }
                        Err(error) if error.code() == D3DERR_DEVICELOST => {
                            *lost += 1;
                            if *lost % 100 == 1 {
                                println!("present_api d3d9 device lost");
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            return Ok(());
                        }
                        Err(error) => return Err(error.into()),
                    }
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "colour channels in 0..=1"
                    )]
                    let argb = color
                        .iter()
                        .take(3)
                        .fold(0xff_u32, |acc, c| (acc << 8) | (c * 255.0) as u32);
                    device.Clear(
                        0,
                        std::ptr::null(),
                        D3DCLEAR_TARGET.cast_unsigned(),
                        argb,
                        1.0,
                        0,
                    )?;
                    let rect = D3DRECT {
                        x1: bar.left,
                        y1: bar.top,
                        x2: bar.right,
                        y2: bar.bottom,
                    };
                    device.Clear(
                        1,
                        &raw const rect,
                        D3DCLEAR_TARGET.cast_unsigned(),
                        0xffff_ffff,
                        1.0,
                        0,
                    )?;
                    if let Err(error) = device.Present(
                        std::ptr::null(),
                        std::ptr::null(),
                        HWND::default(),
                        std::ptr::null(),
                    ) && error.code() != D3DERR_DEVICELOST
                    {
                        return Err(error.into());
                    }
                }
            }
            Self::D3d11 {
                device,
                context,
                swap_chain,
            } => {
                // SAFETY: plain Direct3D 11 calls on live objects.
                unsafe {
                    let buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
                    let mut view: Option<ID3D11RenderTargetView> = None;
                    device.CreateRenderTargetView(&buffer, None, Some(&raw mut view))?;
                    let view = view.ok_or("no view")?;
                    context.ClearRenderTargetView(&view, &color);
                    context.ClearView(&view, &[1.0, 1.0, 1.0, 1.0], Some(&[bar]));
                    swap_chain.Present(vsync, DXGI_PRESENT(0)).ok()?;
                }
            }
            Self::D3d12(d) => d.frame(vsync, &color, bar)?,
        }
        Ok(())
    }
}

impl D3d12 {
    fn frame(&mut self, vsync: u32, color: &[f32; 4], bar: RECT) -> Res<()> {
        let transition = |resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after| {
            D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        // SAFETY: a borrowed copy for the call; the
                        // ManuallyDrop never releases it.
                        pResource: unsafe { std::mem::transmute_copy(resource) },
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: before,
                        StateAfter: after,
                    }),
                },
                ..Default::default()
            }
        };
        // SAFETY: plain Direct3D 12 calls on live objects; the previous
        // frame is waited for before its allocator is reset.
        unsafe {
            if self.fence.GetCompletedValue() < self.fence_value {
                self.fence
                    .SetEventOnCompletion(self.fence_value, self.event)?;
                WaitForSingleObject(self.event, INFINITE);
            }
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            let index = self.swap_chain.GetCurrentBackBufferIndex() as usize;
            let buffer = self.buffers.get(index).ok_or("no buffer")?;
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.heap.GetCPUDescriptorHandleForHeapStart().ptr + index * self.rtv_size,
            };
            self.list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )]);
            self.list.ClearRenderTargetView(handle, color, None);
            self.list
                .ClearRenderTargetView(handle, &[1.0, 1.0, 1.0, 1.0], Some(&[bar]));
            self.list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PRESENT,
            )]);
            self.list.Close()?;
            let lists = [Some(self.list.cast::<ID3D12CommandList>()?)];
            self.queue.ExecuteCommandLists(&lists);
            self.swap_chain.Present(vsync, DXGI_PRESENT(0)).ok()?;
            self.fence_value += 1;
            self.queue.Signal(&self.fence, self.fence_value)?;
        }
        let _ = &self.device;
        Ok(())
    }
}

#[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
fn run(o: &Opts) -> Res<()> {
    // SAFETY: process-wide DPI setting, called once before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let (monitor, rect) = display(o.display).ok_or("no such monitor")?;
    let width = u32::try_from(rect.right - rect.left)?;
    let height = u32::try_from(rect.bottom - rect.top)?;
    let ex_style = if o.no_activate {
        WS_EX_NOACTIVATE
    } else {
        WINDOW_EX_STYLE(0)
    };
    // SAFETY: plain Win32 calls with static strings and a valid WNDCLASSW.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("rc_detect_present_api"),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        let hwnd = CreateWindowExW(
            ex_style,
            w!("rc_detect_present_api"),
            w!("Present API"),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let _ = ShowWindow(
            hwnd,
            if o.no_activate {
                SW_SHOWNOACTIVATE
            } else {
                SW_SHOW
            },
        );
        hwnd
    };
    let raise = || {
        if o.topmost {
            // SAFETY: `hwnd` is this thread's live window.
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
    };
    raise();
    let mut renderer = Renderer::new(o, hwnd, monitor, width, height)?;
    let started = Instant::now();
    let (mut frames, mut second, mut second_frames) = (0_u64, 1_u64, 0_u64);
    let mut msg = MSG::default();
    'frames: loop {
        // SAFETY: standard message pump on the window's thread.
        unsafe {
            while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'frames;
                }
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        if elapsed >= o.seconds {
            break;
        }
        if elapsed >= second as f64 {
            raise();
            // SAFETY: no arguments; the handle is only compared.
            let foreground = unsafe { GetForegroundWindow() } == hwnd;
            println!("present_api t={second} fps={second_frames} foreground={foreground}");
            second += 1;
            second_frames = 0;
        }
        renderer.frame(o.vsync, elapsed, frames, width, height)?;
        frames += 1;
        second_frames += 1;
    }
    if let Renderer::D3d11 { swap_chain, .. } = &renderer {
        // SAFETY: leaving exclusive fullscreen before the swap chain goes.
        let _ = unsafe { swap_chain.SetFullscreenState(false, None) };
    }
    if let Renderer::D3d12(d) = &renderer {
        // SAFETY: leaving exclusive fullscreen before the swap chain goes; a
        // swap chain that is not fullscreen ignores the call.
        let _ = unsafe { d.swap_chain.SetFullscreenState(false, None) };
    }
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "present_api frames={frames} seconds={seconds:.2} fps={:.1}",
        frames as f64 / seconds.max(1e-9)
    );
    Ok(())
}
