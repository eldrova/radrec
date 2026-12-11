//! A small window that stands in for "something on screen that animates":
//! a Direct3D 11 flip-model swap chain on its own device, like a game.
//!
//! ```text
//! test_pattern [--seconds N] [--size WxH] [--pos X,Y | --at-cursor]
//!              [--present vsync|uncapped] [--fps N] [--load ITERATIONS]
//!              [--flat] [--click-through]
//! ```
//!
//! * `--present vsync` (default) redraws once per display refresh: the
//!   steady high-refresh source for the capture cadence measurements.
//! * `--present uncapped --load N` renders as fast as the GPU allows with a
//!   pixel shader that loops N times per pixel: a GPU-bound stand-in for a
//!   game whose frame rate shows what the recorder costs.
//! * `--present uncapped --fps N` presents N times a second without waiting
//!   for the display: a stand-in for a game running at an arbitrary rate
//!   under variable refresh.
//! * `--flat --at-cursor --click-through` shows a flat colour under the mouse
//!   pointer for the cursor-capture check.
//!
//! Prints the frame rate once a second and a summary at the end.

#![expect(unsafe_code, reason = "Win32 windowing and Direct3D 11 are FFI")]

use std::error::Error;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer,
    ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCSTR, s, w};

const SHADER: &str = r"
cbuffer Params : register(b0)
{
    uint frame;
    uint iterations;
    float2 size;
    uint flat;
    uint3 pad;
};

float4 vs_main(uint id : SV_VertexID) : SV_Position
{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float4 ps_main(float4 pos : SV_Position) : SV_Target
{
    if (flat != 0)
    {
        return float4(0.20, 0.30, 0.45, 1.0);
    }
    float2 uv = pos.xy / size;
    float v = uv.x * 7.0 + uv.y * 3.0;
    for (uint i = 0; i < iterations; i++)
    {
        v = sin(v * 1.7 + float(i) * 0.01) * 2.3 + cos(v);
    }
    // A bar that sweeps the window every 128 frames over a slowly cycling
    // background: every frame differs from the one before.
    float bar = float(frame % 128) / 128.0;
    float on = step(abs(uv.x - bar), 0.02);
    float3 base = float3(float(frame % 256) / 255.0, uv.y, 0.5 + 0.001 * v);
    return float4(lerp(base, float3(1.0, 1.0, 1.0), on), 1.0);
}
";

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    frame: u32,
    iterations: u32,
    size: [f32; 2],
    flat: u32,
    pad: [u32; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentMode {
    Vsync,
    Uncapped,
}

#[derive(Debug)]
struct Options {
    seconds: u64,
    width: u16,
    height: u16,
    position: Option<(i32, i32)>,
    at_cursor: bool,
    present: PresentMode,
    iterations: u32,
    /// Frame rate limit; 0 means none.
    fps_limit: u32,
    flat: bool,
    click_through: bool,
}

fn parse_options() -> Result<Options, Box<dyn Error>> {
    let mut options = Options {
        seconds: 10,
        width: 480,
        height: 270,
        position: None,
        at_cursor: false,
        present: PresentMode::Vsync,
        iterations: 0,
        fps_limit: 0,
        flat: false,
        click_through: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => options.seconds = value()?.parse()?,
            "--size" => {
                let text = value()?;
                let (w, h) = text.split_once('x').ok_or("--size wants WxH")?;
                options.width = w.parse()?;
                options.height = h.parse()?;
            }
            "--pos" => {
                let text = value()?;
                let (x, y) = text.split_once(',').ok_or("--pos wants X,Y")?;
                options.position = Some((x.parse()?, y.parse()?));
            }
            "--at-cursor" => options.at_cursor = true,
            "--present" => {
                options.present = match value()?.as_str() {
                    "vsync" => PresentMode::Vsync,
                    "uncapped" => PresentMode::Uncapped,
                    other => return Err(format!("unknown present mode {other}").into()),
                };
            }
            "--load" => options.iterations = value()?.parse()?,
            "--fps" => options.fps_limit = value()?.parse()?,
            "--flat" => options.flat = true,
            "--click-through" => options.click_through = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(options)
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwarding the arguments the system passed in, unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn create_window(options: &Options) -> Result<HWND, Box<dyn Error>> {
    let (width, height) = (i32::from(options.width), i32::from(options.height));
    let (x, y) = if options.at_cursor {
        let mut cursor = POINT::default();
        // SAFETY: the out-pointer refers to a live local.
        unsafe { GetCursorPos(&raw mut cursor) }?;
        (cursor.x - width / 2, cursor.y - height / 2)
    } else {
        options.position.unwrap_or((40, 40))
    };
    let mut style = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    if options.click_through {
        style |= WS_EX_LAYERED | WS_EX_TRANSPARENT;
    }
    // SAFETY: the class structure and strings are live for the calls; the
    // window procedure is a valid `extern "system"` function.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: u32::try_from(size_of::<WNDCLASSEXW>())?,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("rc-capture-test-pattern"),
            ..Default::default()
        };
        if RegisterClassExW(&raw const class) == 0 {
            return Err(windows::core::Error::from_thread().into());
        }
        let hwnd = CreateWindowExW(
            style,
            w!("rc-capture-test-pattern"),
            w!("rc-capture test pattern"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

struct Renderer {
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    target: [Option<ID3D11RenderTargetView>; 1],
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    params: [Option<ID3D11Buffer>; 1],
    viewport: D3D11_VIEWPORT,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, Box<dyn Error>> {
    let mut code = None;
    let mut messages: Option<ID3DBlob> = None;
    // SAFETY: the source pointer/length describe a live static string, the
    // names are NUL-terminated literals and the out-pointers are live locals.
    let result = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("test_pattern.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &raw mut code,
            Some(&raw mut messages),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(code),
        _ => {
            let text = messages.map_or_else(String::new, |blob| {
                String::from_utf8_lossy(blob_bytes(&blob)).into_owned()
            });
            Err(format!("shader compilation failed: {text}").into())
        }
    }
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a blob owns `GetBufferSize()` readable bytes at
    // `GetBufferPointer()` for as long as it lives.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
}

fn create_renderer(hwnd: HWND, options: &Options) -> Result<Renderer, Box<dyn Error>> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: the out-pointers refer to live locals.
    unsafe {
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
        )
    }?;
    let device = device.ok_or("no device")?;
    let context = context.ok_or("no context")?;

    let flags = match options.present {
        PresentMode::Vsync => 0,
        PresentMode::Uncapped => DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0.cast_unsigned(),
    };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: u32::from(options.width),
        Height: u32::from(options.height),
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
        Flags: flags,
        ..Default::default()
    };
    let vertex_code = compile(s!("vs_main"), s!("vs_5_0"))?;
    let pixel_code = compile(s!("ps_main"), s!("ps_5_0"))?;
    let buffer_desc = D3D11_BUFFER_DESC {
        ByteWidth: u32::try_from(size_of::<Params>())?,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0.cast_unsigned(),
        ..Default::default()
    };
    let mut target = None;
    let mut vertex = None;
    let mut pixel = None;
    let mut params = None;
    // SAFETY: descriptors, bytecode slices and out-pointers are live locals;
    // `hwnd` is a window created by this thread.
    let swap_chain = unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
        let swap_chain =
            factory.CreateSwapChainForHwnd(&device, hwnd, &raw const desc, None, None)?;
        let back_buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
        device.CreateRenderTargetView(&back_buffer, None, Some(&raw mut target))?;
        device.CreateVertexShader(blob_bytes(&vertex_code), None, Some(&raw mut vertex))?;
        device.CreatePixelShader(blob_bytes(&pixel_code), None, Some(&raw mut pixel))?;
        device.CreateBuffer(&raw const buffer_desc, None, Some(&raw mut params))?;
        swap_chain
    };
    Ok(Renderer {
        context,
        swap_chain,
        target: [target],
        vertex: vertex.ok_or("no vertex shader")?,
        pixel: pixel.ok_or("no pixel shader")?,
        params: [params],
        viewport: D3D11_VIEWPORT {
            Width: f32::from(options.width),
            Height: f32::from(options.height),
            MaxDepth: 1.0,
            ..Default::default()
        },
    })
}

impl Renderer {
    fn draw(&self, frame: u32, options: &Options) -> Result<(), Box<dyn Error>> {
        let params = Params {
            frame,
            iterations: options.iterations,
            size: [f32::from(options.width), f32::from(options.height)],
            flat: u32::from(options.flat),
            pad: [0; 3],
        };
        let (interval, flags) = match options.present {
            PresentMode::Vsync => (1, DXGI_PRESENT(0)),
            PresentMode::Uncapped => (0, DXGI_PRESENT_ALLOW_TEARING),
        };
        let [Some(buffer)] = &self.params else {
            return Err("no constant buffer".into());
        };
        // SAFETY: every bound object is a live object of this context's
        // device; `params` outlives `UpdateSubresource`, which copies it.
        unsafe {
            let context = &self.context;
            context.UpdateSubresource(buffer, 0, None, (&raw const params).cast(), 0, 0);
            // Flip-model presentation unbinds the back buffer every frame.
            context.OMSetRenderTargets(Some(&self.target), None);
            context.RSSetViewports(Some(&[self.viewport]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.pixel, None);
            context.PSSetConstantBuffers(0, Some(&self.params));
            context.Draw(3, 0);
            self.swap_chain.Present(interval, flags).ok()?;
        }
        Ok(())
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is a live local; standard message pump.
    unsafe {
        while PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
}

fn percentile(sorted: &[Duration], per_mille: usize) -> Duration {
    let index = (sorted.len().saturating_sub(1)) * per_mille / 1000;
    sorted.get(index).copied().unwrap_or_default()
}

fn main() -> Result<(), Box<dyn Error>> {
    let options = parse_options()?;
    let hwnd = create_window(&options)?;
    let renderer = create_renderer(hwnd, &options)?;

    let run_for = Duration::from_secs(options.seconds);
    let start = Instant::now();
    let mut frame_times =
        Vec::with_capacity(usize::try_from(options.seconds)?.saturating_mul(4000));
    let mut last = start;
    let mut second_start = start;
    let mut second_frames = 0_u32;
    let mut frame = 0_u32;
    while start.elapsed() < run_for {
        pump_messages();
        if options.fps_limit > 0 {
            // Frame n is due n / fps after the start. Sleep most of the
            // way, then spin: precise enough for a test source.
            let due =
                start + Duration::from_secs_f64(f64::from(frame) / f64::from(options.fps_limit));
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining > Duration::from_millis(2) {
                std::thread::sleep(remaining - Duration::from_millis(2));
            }
            while Instant::now() < due {
                std::hint::spin_loop();
            }
        }
        renderer.draw(frame, &options)?;
        frame = frame.wrapping_add(1);
        let now = Instant::now();
        frame_times.push(now - last);
        last = now;
        second_frames += 1;
        if now - second_start >= Duration::from_secs(1) {
            println!(
                "fps {:.1}",
                f64::from(second_frames) / (now - second_start).as_secs_f64()
            );
            second_start = now;
            second_frames = 0;
        }
    }
    // SAFETY: `hwnd` is the window this thread created.
    unsafe { DestroyWindow(hwnd) }?;

    // The first second includes start-up; leave it out of the summary.
    let mut elapsed = Duration::ZERO;
    let steady: Vec<Duration> = frame_times
        .iter()
        .copied()
        .skip_while(|time| {
            elapsed += *time;
            elapsed < Duration::from_secs(1)
        })
        .collect();
    let total: Duration = steady.iter().sum();
    let mut sorted = steady;
    sorted.sort();
    if !sorted.is_empty() && !total.is_zero() {
        let frames = u32::try_from(sorted.len())?;
        println!(
            "summary: {:.2} fps average over {:.1} s ({} frames) | frame time p50 {:.3} ms, p99 {:.3} ms, p99.9 {:.3} ms, max {:.3} ms",
            f64::from(frames) / total.as_secs_f64(),
            total.as_secs_f64(),
            frames,
            percentile(&sorted, 500).as_secs_f64() * 1e3,
            percentile(&sorted, 990).as_secs_f64() * 1e3,
            percentile(&sorted, 999).as_secs_f64() * 1e3,
            percentile(&sorted, 1000).as_secs_f64() * 1e3,
        );
    }
    Ok(())
}
