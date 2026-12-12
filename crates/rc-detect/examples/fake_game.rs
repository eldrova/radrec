//! A stand-in "game" (or video player) for exercising the detector without
//! launching real games: a D3D11 window with an adjustable pixel-shader
//! load, optionally a silent looping sound so it owns an audio session.
//!
//! ```text
//! fake_game [--windowed] [--load N] [--fps N] [--seconds N] [--title T]
//!           [--audio] [--minimize-after N] [--display N] [--at X,Y]
//!           [--size W,H] [--no-activate] [--animate]
//! fake_game --role launcher [--launcher-exits] [same options]
//!     spawns `--role game` (window, no sound) and `--role audio` (sound,
//!     no window) as siblings, like a launcher whose game plays sound from
//!     a helper process
//! fake_game --role audio --seconds N
//! ```
//!
//! `--load` is the pixel-shader loop count per pixel (default 64; 0 just
//! clears). `--fps` caps the frame rate (default: presents with vsync).
//! `--animate` draws a moving scene instead (a flight over textured ground
//! under clouds, with moving objects and a static bar like a game's
//! interface): something for an encoder to work on, which the still picture
//! of `--load` is not. `--load` is ignored then.
//! `--at` and `--size` place the window in desktop pixels, so tests can keep
//! it off the monitor the user is working on (`--at 2560,0 --size 2048,1152`
//! is "fullscreen" on a second monitor there); `--no-activate` shows the
//! window without taking the keyboard focus. On exit the window process
//! prints `fake_game frames=<n> seconds=<s> fps=<mean>`.
//! `--display N` opens the window on `\\.\DISPLAYN` (fullscreen covers that
//! monitor) instead of the primary monitor.

#![expect(
    unsafe_code,
    reason = "test window: Win32 window, D3D11 and PlaySound FFI"
)]

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SHADER_MACRO, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
    D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, D3D11CreateDeviceAndSwapChain, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGISwapChain,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_LOOP, SND_MEMORY, SND_PURGE};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetSystemMetrics,
    IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_MINIMIZE, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
    WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, HSTRING, PCSTR, PCWSTR, s, w};

#[derive(Clone)]
struct Opts {
    role: String,
    windowed: bool,
    load: u32,
    fps: Option<u32>,
    seconds: u64,
    title: String,
    audio: bool,
    minimize_after: Option<u64>,
    display: Option<u32>,
    launcher_exits: bool,
    at: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    no_activate: bool,
    animate: bool,
    passthrough: Vec<String>,
}

fn pair(text: &str) -> Option<(i32, i32)> {
    let (a, b) = text.split_once(',')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn parse() -> Opts {
    let mut o = Opts {
        role: "game".into(),
        windowed: false,
        load: 64,
        fps: None,
        seconds: 60,
        title: "Fake Game".into(),
        audio: false,
        minimize_after: None,
        display: None,
        launcher_exits: false,
        at: None,
        size: None,
        no_activate: false,
        animate: false,
        passthrough: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = || it.next().unwrap_or_default();
        match a.as_str() {
            "--role" => o.role = next(),
            "--windowed" => {
                o.windowed = true;
                o.passthrough.push(a);
            }
            "--load" => {
                let v = next();
                o.load = v.parse().unwrap_or(64);
                o.passthrough.extend(["--load".into(), v]);
            }
            "--fps" => {
                let v = next();
                o.fps = v.parse().ok();
                o.passthrough.extend(["--fps".into(), v]);
            }
            "--seconds" => {
                let v = next();
                o.seconds = v.parse().unwrap_or(60);
                o.passthrough.extend(["--seconds".into(), v]);
            }
            "--title" => {
                let v = next();
                o.title.clone_from(&v);
                o.passthrough.extend(["--title".into(), v]);
            }
            "--audio" => o.audio = true,
            "--minimize-after" => {
                let v = next();
                o.minimize_after = v.parse().ok();
                o.passthrough.extend(["--minimize-after".into(), v]);
            }
            "--display" => {
                let v = next();
                o.display = v.parse().ok();
                o.passthrough.extend(["--display".into(), v]);
            }
            "--launcher-exits" => o.launcher_exits = true,
            "--no-activate" => {
                o.no_activate = true;
                o.passthrough.push("--no-activate".into());
            }
            "--animate" => {
                o.animate = true;
                o.passthrough.push("--animate".into());
            }
            "--at" => {
                let v = next();
                o.at = pair(&v);
                o.passthrough.extend(["--at".into(), v]);
            }
            "--size" => {
                let v = next();
                o.size = pair(&v);
                o.passthrough.extend(["--size".into(), v]);
            }
            other => {
                eprintln!("fake_game: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    o
}

fn main() {
    let o = parse();
    match o.role.as_str() {
        "launcher" => launcher(&o),
        "audio" => {
            let _sound = Sound::start();
            println!("fake_game audio pid {}", std::process::id());
            std::thread::sleep(Duration::from_secs(o.seconds));
        }
        _ => {
            let _sound = o.audio.then(Sound::start);
            println!("fake_game pid {}", std::process::id());
            if let Err(e) = run_window(&o) {
                eprintln!("fake_game: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn launcher(o: &Opts) {
    let exe = std::env::current_exe().unwrap_or_default();
    println!("fake_game launcher pid {}", std::process::id());
    let game = std::process::Command::new(&exe)
        .args(["--role", "game"])
        .args(&o.passthrough)
        .spawn();
    let audio = std::process::Command::new(&exe)
        .args(["--role", "audio", "--seconds", &o.seconds.to_string()])
        .spawn();
    match (&game, &audio) {
        (Ok(g), Ok(a)) => println!("  game pid {}, audio pid {}", g.id(), a.id()),
        _ => eprintln!(
            "fake_game: spawn failed: {:?} {:?}",
            game.as_ref().err(),
            audio.as_ref().err()
        ),
    }
    if o.launcher_exits {
        std::thread::sleep(Duration::from_secs(3));
        println!("  launcher exiting");
        return;
    }
    if let Ok(mut g) = game {
        let _ = g.wait();
    }
    if let Ok(mut a) = audio {
        let _ = a.wait();
    }
}

/// A silent looping WAV played with PlaySound; owns an audio session.
struct Sound {
    _wav: Vec<u8>,
}

impl Sound {
    fn start() -> Sound {
        let rate = 48_000u32;
        let data_len = rate * 4; // one second, 16-bit stereo
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend(b"RIFF");
        wav.extend((36 + data_len).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(2u16.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 4).to_le_bytes());
        wav.extend(4u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        // SAFETY: with SND_MEMORY the "name" is a pointer to a complete WAV
        // image, which `Sound` keeps alive until PlaySound is purged in Drop.
        let ok = unsafe {
            PlaySoundW(
                PCWSTR(wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_LOOP,
            )
        };
        if !ok.as_bool() {
            eprintln!("fake_game: PlaySound failed");
        }
        Sound { _wav: wav }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        // SAFETY: stops any sound of this process before the buffer is freed.
        let _ = unsafe { PlaySoundW(PCWSTR::null(), None, SND_PURGE) };
    }
}

// SAFETY: only Windows calls this, as the window procedure registered in
// `run_window`, with valid message arguments.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        // SAFETY: called on the window's own thread.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // SAFETY: forwards the unmodified message to the default procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The rectangle of the monitor named `\\.\DISPLAY<number>`.
fn display_rect(number: u32) -> Option<RECT> {
    // SAFETY: only `display_rect` passes this to EnumDisplayMonitors, with
    // an LPARAM holding a `&mut Vec<(String, RECT)>` that outlives the call.
    unsafe extern "system" fn each(
        monitor: HMONITOR,
        _dc: HDC,
        _clip: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec` passed by `display_rect`.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<(String, RECT)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0);
        // SAFETY: `info` is a MONITORINFOEXW with cbSize set, passed as
        // the MONITORINFO it starts with.
        let ok = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) };
        if ok.as_bool() {
            let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(info.szDevice.get(..len).unwrap_or_default());
            found.push((name, info.monitorInfo.rcMonitor));
        }
        BOOL(1)
    }
    let mut found: Vec<(String, RECT)> = Vec::new();
    // SAFETY: the callback only uses the Vec passed through LPARAM, which
    // outlives the synchronous enumeration.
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
        .find(|(name, _)| name.eq_ignore_ascii_case(&wanted))
        .map(|(_, rect)| rect)
}

const SHADER: &str = r"
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    float v = pos.x * 0.001;
    [loop] for (int i = 0; i < ITER; i++) { v = sin(v * 1.0001 + pos.y * 0.0001) + cos(v); }
    return float4(frac(v), 0.2, 0.4, 1);
}

// The moving scene of --animate.
cbuffer Scene : register(b0) { float time; float width; float height; float pad; };
float hash(float2 p) {
    p = frac(p * float2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return frac(p.x * p.y);
}
float noise(float2 p) {
    float2 i = floor(p);
    float2 f = frac(p);
    f = f * f * (3.0 - 2.0 * f);
    return lerp(lerp(hash(i), hash(i + float2(1, 0)), f.x),
                lerp(hash(i + float2(0, 1)), hash(i + float2(1, 1)), f.x), f.y);
}
float fbm(float2 p) {
    float v = 0.0;
    float a = 0.5;
    for (int i = 0; i < 6; i++) { v += a * noise(p); p = p * 2.03 + 17.0; a *= 0.5; }
    return v;
}
float inside(float2 p, float2 lo, float2 hi) {
    return step(lo.x, p.x) * step(p.x, hi.x) * step(lo.y, p.y) * step(p.y, hi.y);
}
float4 ps_anim(float4 pos : SV_Position) : SV_Target {
    float2 uv = (pos.xy - 0.5 * float2(width, height)) / height;
    // The camera flies forward over a plane, turning and nodding.
    float yaw = 0.6 * sin(time * 0.31);
    float3 dir = normalize(float3(uv.x, -uv.y - 0.15 + 0.12 * sin(time * 0.53), 1.0));
    dir = float3(cos(yaw) * dir.x + sin(yaw) * dir.z, dir.y, cos(yaw) * dir.z - sin(yaw) * dir.x);
    float3 eye = float3(3.0 * sin(time * 0.2), 1.0 + 0.2 * sin(time * 1.3), time * 4.0);
    float3 haze = float3(0.62, 0.72, 0.85);
    float3 colour;
    if (dir.y < -0.01) {
        float t = -eye.y / dir.y;
        float2 g = eye.xz + t * dir.xz;
        float2 tile = abs(frac(g * 0.5) - 0.5);
        float seam = smoothstep(0.47, 0.5, max(tile.x, tile.y));
        colour = lerp(float3(0.16, 0.30, 0.12), float3(0.55, 0.45, 0.30), fbm(g * 1.5));
        colour *= 1.0 + (noise(g * 24.0) - 0.5) * exp(-t * 0.12);
        colour = lerp(colour, float3(0.9, 0.9, 0.8), seam * 0.6);
        colour = lerp(colour, haze, 1.0 - exp(-t * 0.035));
    } else {
        float2 sky = dir.xz / (dir.y + 0.15) + float2(time * 0.05, 0.0);
        colour = lerp(float3(0.25, 0.45, 0.80), haze, saturate(1.0 - dir.y * 3.0));
        colour = lerp(colour, float3(1, 1, 1), 0.8 * smoothstep(0.45, 0.8, fbm(sky * 1.2)));
    }
    // Objects that move in front of the scene.
    for (int k = 0; k < 5; k++) {
        float n = float(k);
        float2 centre = float2(0.7 * sin(time * (0.7 + 0.23 * n) + n * 2.1),
                               0.35 * cos(time * (0.9 + 0.17 * n) + n));
        float3 paint = 0.5 + 0.5 * cos(float3(0.0, 2.1, 4.2) + n * 1.7);
        paint *= 0.6 + 0.4 * noise((uv - centre) * 80.0);
        colour = lerp(colour, paint, smoothstep(0.06, 0.055, length(uv - centre)));
    }
    // A bar in a frame that stays where it is, like a game's interface.
    float2 lo = float2(40.0, height - 70.0);
    float2 hi = float2(340.0, height - 50.0);
    colour = lerp(colour, float3(1, 1, 1), inside(pos.xy, lo - 2.0, hi + 2.0));
    colour = lerp(colour, float3(0.1, 0.1, 0.1), inside(pos.xy, lo, hi));
    float filled = lo.x + 300.0 * (0.5 + 0.5 * sin(time * 0.4));
    colour = lerp(colour, float3(0.9, 0.2, 0.15), inside(pos.xy, lo, float2(filled, hi.y)));
    return float4(colour, 1.0);
}
";

fn compile(entry: PCSTR, target: PCSTR, iterations: u32) -> windows::core::Result<ID3DBlob> {
    let iter = std::ffi::CString::new(iterations.to_string()).unwrap_or_default();
    let defines = [
        D3D_SHADER_MACRO {
            Name: s!("ITER"),
            Definition: PCSTR(iter.as_ptr().cast()),
        },
        D3D_SHADER_MACRO::default(),
    ];
    let mut code = None;
    let mut errors = None;
    // SAFETY: the source slice, the NUL-terminated define array and the
    // entry/target strings all outlive the call; outputs are valid locals.
    unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            PCSTR::null(),
            Some(defines.as_ptr()),
            None,
            entry,
            target,
            0,
            0,
            &raw mut code,
            Some(&raw mut errors),
        )?;
    }
    code.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns `GetBufferSize()` bytes at `GetBufferPointer()`
    // for as long as it is alive, which the returned borrow ties to.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
}

fn run_window(o: &Opts) -> windows::core::Result<()> {
    // SAFETY: process-wide DPI setting, called once before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // SAFETY: plain Win32 calls with static strings and a valid WNDCLASSW.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("rc_detect_fake_game"),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        let monitor = match o.display {
            Some(number) => display_rect(number).ok_or_else(|| {
                eprintln!("fake_game: no monitor \\\\.\\DISPLAY{number}");
                windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG)
            })?,
            None => RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN),
                bottom: GetSystemMetrics(SM_CYSCREEN),
            },
        };
        let (style, x, y, width, height) = if o.windowed {
            (
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                monitor.left + 100,
                monitor.top + 100,
                1280,
                720,
            )
        } else {
            (
                WS_POPUP | WS_VISIBLE,
                monitor.left,
                monitor.top,
                monitor.right - monitor.left,
                monitor.bottom - monitor.top,
            )
        };
        let (x, y) = o.at.unwrap_or((x, y));
        let (width, height) = o.size.unwrap_or((width, height));
        // Shown below without activation when asked, so the user's window keeps the focus.
        let (style, ex_style) = if o.no_activate {
            (style & !WS_VISIBLE, WS_EX_NOACTIVATE)
        } else {
            (style, WINDOW_EX_STYLE(0))
        };
        CreateWindowExW(
            ex_style,
            w!("rc_detect_fake_game"),
            &HSTRING::from(o.title.as_str()),
            style,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };
    if o.no_activate {
        // SAFETY: `hwnd` is this thread's live window.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    }

    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        OutputWindow: hwnd,
        Windowed: true.into(),
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        ..Default::default()
    };
    let mut swap: Option<IDXGISwapChain> = None;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: `desc` and the out pointers are valid locals for the call.
    unsafe {
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&raw const desc),
            Some(&raw mut swap),
            Some(&raw mut device),
            None,
            Some(&raw mut context),
        )?;
    }
    let fail = || windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
    let (swap, device, context) = (
        swap.ok_or_else(fail)?,
        device.ok_or_else(fail)?,
        context.ok_or_else(fail)?,
    );
    let vs_blob = compile(s!("vs"), s!("vs_5_0"), o.load)?;
    let ps_entry = if o.animate { s!("ps_anim") } else { s!("ps") };
    let ps_blob = compile(ps_entry, s!("ps_5_0"), o.load)?;
    let mut vs: Option<ID3D11VertexShader> = None;
    let mut ps: Option<ID3D11PixelShader> = None;
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    // The animated scene's constants: time, width, height, padding.
    let mut scene: Option<ID3D11Buffer> = None;
    let scene_desc = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0.cast_unsigned(),
        ..Default::default()
    };
    // SAFETY: bytecode slices come from live blobs; the descriptor and the out pointers
    // are locals.
    let (width, height) = unsafe {
        device.CreateBuffer(&raw const scene_desc, None, Some(&raw mut scene))?;
        device.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&raw mut vs))?;
        device.CreatePixelShader(blob_bytes(&ps_blob), None, Some(&raw mut ps))?;
        let back: ID3D11Texture2D = swap.GetBuffer(0)?;
        device.CreateRenderTargetView(&back, None, Some(&raw mut rtv))?;
        let mut d = Default::default();
        back.GetDesc(&raw mut d);
        (d.Width, d.Height)
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "window sizes are small integers"
    )]
    let viewport = D3D11_VIEWPORT {
        Width: width as f32,
        Height: height as f32,
        MaxDepth: 1.0,
        ..Default::default()
    };

    let started = Instant::now();
    let frame = o
        .fps
        .map(|f| Duration::from_secs_f64(1.0 / f64::from(f.max(1))));
    let mut minimized = false;
    let mut frames = 0_u64;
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
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_secs(o.seconds) {
            break;
        }
        if !minimized
            && o.minimize_after
                .is_some_and(|m| elapsed >= Duration::from_secs(m))
        {
            minimized = true;
            // SAFETY: `hwnd` is this thread's live window.
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        }
        let frame_start = Instant::now();
        // SAFETY: all objects are live and owned by this thread; `constants` is the 16 bytes
        // the scene buffer was created with.
        unsafe {
            context.OMSetRenderTargets(Some(&[rtv.clone()]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.ClearRenderTargetView(rtv.as_ref().ok_or_else(fail)?, &[0.1, 0.1, 0.1, 1.0]);
            if o.animate {
                let constants = [elapsed.as_secs_f32(), viewport.Width, viewport.Height, 0.0];
                let scene = scene.as_ref().ok_or_else(fail)?;
                context.UpdateSubresource(scene, 0, None, constants.as_ptr().cast(), 0, 0);
                context.PSSetConstantBuffers(0, Some(&[Some(scene.clone())]));
            }
            if o.load > 0 || o.animate {
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.VSSetShader(vs.as_ref(), None);
                context.PSSetShader(ps.as_ref(), None);
                context.Draw(3, 0);
            }
            let _ = swap.Present(u32::from(frame.is_none()), DXGI_PRESENT(0));
        }
        frames += 1;
        if let Some(frame) = frame {
            std::thread::sleep(frame.saturating_sub(frame_start.elapsed()));
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    #[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
    let fps = frames as f64 / seconds.max(1e-9);
    println!("fake_game frames={frames} seconds={seconds:.2} fps={fps:.1}");
    Ok(())
}
