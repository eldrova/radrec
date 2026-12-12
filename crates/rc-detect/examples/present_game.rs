//! A stand-in "game" that presents the way old and non-Direct3D-11 games do,
//! for checking what the recorder's capture sees: a window that animates
//! with OpenGL (WGL, double buffered, `SwapBuffers`) the way SDL2 does it.
//!
//! ```text
//! present_game [--display N] [--seconds N] [--vsync 0|1] [--load N] [--fps N]
//!              [--no-activate] [--windowed] [--inset N] [--topmost]
//!              [--exclusive] [--hide-at A+B]... [--windowed-first S]
//!              [--client W,H] [--core] [--show-first] [--legacy] [--static]
//! ```
//!
//! Without `--windowed` the window is a borderless popup that covers the
//! whole monitor `\\.\DISPLAYN` (default: 2), which is what SDL2's "desktop
//! fullscreen" is. `--inset N` makes it N pixels smaller on the right and
//! bottom edge. `--exclusive` additionally calls `ChangeDisplaySettingsEx`
//! with `CDS_FULLSCREEN` for the monitor's current mode, like SDL2's
//! exclusive fullscreen. `--hide-at A+B` hides the window A seconds after
//! the start for B seconds. `--windowed-first S` starts as an ordinary
//! resizable window and turns it into the fullscreen popup after S seconds,
//! the way SDL2's `SDL_SetWindowFullscreen` does, which is how a game that
//! applies its saved display settings after start-up gets there (on this
//! machine's driver that, not a window created fullscreen, is what makes
//! OpenGL present past the compositor). `--client W,H` is the client size of the ordinary window
//! (default 1280,720). `--load N` draws N blended fullscreen quads per
//! frame as GPU load. `--fps` caps the frame rate by sleeping.
//!
//! The picture: a background whose colour steps every frame, and a white
//! bar that crosses the window once every two seconds, so any two frames
//! differ. `--static` keeps presenting the first picture every frame, like
//! a paused game. Once a second and on exit it prints the frame rate:
//! `present_game t=<s> fps=<n> foreground=<bool>` and
//! `present_game frames=<n> seconds=<s> fps=<mean>`.

#![expect(unsafe_code, reason = "test window: Win32 window and WGL FFI")]

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, CDS_TYPE, ChangeDisplaySettingsExW, ClientToScreen, DEVMODEW,
    ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetDC, GetMonitorInfoW, HDC,
    HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, GL_BLEND, GL_COLOR_BUFFER_BIT, GL_ONE_MINUS_SRC_ALPHA, GL_QUADS,
    GL_RENDERER, GL_SCISSOR_TEST, GL_SRC_ALPHA, GL_VERSION, HGLRC, PFD_DOUBLEBUFFER,
    PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR,
    SetPixelFormat, SwapBuffers, glBegin, glBlendFunc, glClear, glClearColor, glColor4f, glDisable,
    glEnable, glEnd, glGetString, glScissor, glVertex2f, glViewport, wglCreateContext,
    wglDeleteContext, wglGetProcAddress, wglMakeCurrent,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_BYTEALIGNCLIENT, CS_OWNDC, CreateWindowExW, DefWindowProcW,
    DispatchMessageW, GW_HWNDPREV, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST,
    IDC_ARROW, IsWindowVisible, LoadCursorW, MINMAXINFO, MSG, PM_REMOVE, PeekMessageW,
    PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW, SetWindowPos, ShowWindow,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROY, WM_GETMINMAXINFO, WM_QUIT,
    WNDCLASSW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_MINIMIZEBOX,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, s, w};

/// The styles SDL2 gives every window, which OpenGL drivers expect.
const CLIP: WINDOW_STYLE = WINDOW_STYLE(WS_CLIPCHILDREN.0 | WS_CLIPSIBLINGS.0);

#[derive(Debug)]
struct Opts {
    display: u32,
    seconds: f64,
    vsync: i32,
    load: u32,
    fps: Option<u32>,
    no_activate: bool,
    windowed: bool,
    inset: i32,
    topmost: bool,
    exclusive: bool,
    hide_at: Vec<(f64, f64)>,
    windowed_first: Option<f64>,
    client: (i32, i32),
    core: bool,
    show_first: bool,
    legacy: bool,
    still: bool,
}

fn parse() -> Opts {
    let mut o = Opts {
        display: 2,
        seconds: 10.0,
        vsync: 1,
        load: 0,
        fps: None,
        no_activate: false,
        windowed: false,
        inset: 0,
        topmost: false,
        exclusive: false,
        hide_at: Vec::new(),
        windowed_first: None,
        client: (1280, 720),
        core: false,
        show_first: false,
        legacy: false,
        still: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = || it.next().unwrap_or_default();
        match a.as_str() {
            "--display" => o.display = next().parse().unwrap_or(2),
            "--seconds" => o.seconds = next().parse().unwrap_or(10.0),
            "--vsync" => o.vsync = next().parse().unwrap_or(1),
            "--load" => o.load = next().parse().unwrap_or(0),
            "--fps" => o.fps = next().parse().ok(),
            "--no-activate" => o.no_activate = true,
            "--windowed" => o.windowed = true,
            "--inset" => o.inset = next().parse().unwrap_or(0),
            "--topmost" => o.topmost = true,
            "--exclusive" => o.exclusive = true,
            "--windowed-first" => o.windowed_first = next().parse().ok(),
            "--core" => o.core = true,
            "--legacy" => o.legacy = true,
            "--static" => o.still = true,
            "--show-first" => o.show_first = true,
            "--client" => {
                let v = next();
                if let Some((w, h)) = v.split_once(',')
                    && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
                {
                    o.client = (w, h);
                }
            }
            "--hide-at" => {
                let v = next();
                if let Some((a, b)) = v.split_once('+')
                    && let (Ok(a), Ok(b)) = (a.parse(), b.parse())
                {
                    o.hide_at.push((a, b));
                }
            }
            other => {
                eprintln!("present_game: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    o
}

fn main() {
    let o = parse();
    if o.display == 1 && !o.windowed {
        eprintln!("present_game: refusing to go fullscreen on the primary monitor");
        std::process::exit(2);
    }
    println!("present_game pid {}", std::process::id());
    if let Err(e) = run(&o) {
        eprintln!("present_game: {e}");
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
    if msg == WM_GETMINMAXINFO {
        // Like SDL2: the window may be larger than the monitor, which a
        // framed window with a monitor-sized client area is.
        // SAFETY: for this message `lparam` points at a MINMAXINFO that
        // Windows owns for the duration of the call.
        let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
        info.ptMaxTrackSize.x = 16384;
        info.ptMaxTrackSize.y = 16384;
        return LRESULT(0);
    }
    // SAFETY: forwards the unmodified message to the default procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The device name and rectangle of the monitor `\\.\DISPLAY<number>`.
fn display(number: u32) -> Option<([u16; 32], RECT)> {
    // SAFETY: only `display` passes this to EnumDisplayMonitors, with an
    // LPARAM holding a `&mut Vec` that outlives the call.
    unsafe extern "system" fn each(
        monitor: HMONITOR,
        _dc: HDC,
        _clip: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec` passed by `display`.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<([u16; 32], RECT)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0);
        // SAFETY: `info` is a MONITORINFOEXW with cbSize set, passed as the
        // MONITORINFO it starts with.
        let ok = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) };
        if ok.as_bool() {
            found.push((info.szDevice, info.monitorInfo.rcMonitor));
        }
        BOOL(1)
    }
    let mut found: Vec<([u16; 32], RECT)> = Vec::new();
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
    found.into_iter().find(|(name, _)| {
        let len = name.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(name.get(..len).unwrap_or_default()).eq_ignore_ascii_case(&wanted)
    })
}

/// How many visible, uncloaked windows above `hwnd` overlap it: anything
/// above a fullscreen window makes the compositor copy it instead of
/// flipping it to the screen. Counts only; names nothing.
fn occluders(hwnd: HWND) -> u32 {
    let mut ours = RECT::default();
    // SAFETY: `hwnd` is live and the out-pointer a valid local.
    if unsafe { GetWindowRect(hwnd, &raw mut ours) }.is_err() {
        return 0;
    }
    let mut count = 0;
    // SAFETY: walking the z-order with handles Windows returns; a handle
    // that dies meanwhile only makes the calls on it fail.
    unsafe {
        let mut above = GetWindow(hwnd, GW_HWNDPREV).ok();
        while let Some(other) = above {
            let mut rect = RECT::default();
            let mut cloaked = 0_u32;
            let _ = DwmGetWindowAttribute(other, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
            if IsWindowVisible(other).as_bool()
                && cloaked == 0
                && GetWindowRect(other, &raw mut rect).is_ok()
                && rect.left < ours.right
                && rect.right > ours.left
                && rect.top < ours.bottom
                && rect.bottom > ours.top
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                count += 1;
                if std::env::var_os("PRESENT_GAME_OCCLUDERS").is_some() {
                    let mut class = [0_u16; 64];
                    let len = GetClassNameW(other, &mut class);
                    let len = usize::try_from(len).unwrap_or(0);
                    println!(
                        "present_game occluder class={} rect={},{},{},{} exstyle={:#x}",
                        String::from_utf16_lossy(class.get(..len).unwrap_or_default()),
                        rect.left,
                        rect.top,
                        rect.right,
                        rect.bottom,
                        GetWindowLongW(other, GWL_EXSTYLE)
                    );
                }
            }
            above = GetWindow(other, GW_HWNDPREV).ok();
        }
    }
    count
}

/// Puts the display's own mode back when dropped.
struct ExclusiveMode {
    device: [u16; 32],
}

impl ExclusiveMode {
    fn enter(device: [u16; 32]) -> Option<Self> {
        let mut mode = DEVMODEW {
            dmSize: u16::try_from(std::mem::size_of::<DEVMODEW>()).unwrap_or(0),
            ..Default::default()
        };
        // SAFETY: `device` is a NUL-terminated display name and `mode` a
        // DEVMODEW with dmSize set.
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(device.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &raw mut mode,
            )
        };
        if !ok.as_bool() {
            return None;
        }
        // SAFETY: as above; the mode is the display's current one, so
        // nothing changes on screen, but the display is marked as taken over
        // by a fullscreen application the way SDL2 does it.
        let result = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(device.as_ptr()),
                Some(&raw const mode),
                None,
                CDS_FULLSCREEN,
                None,
            )
        };
        println!("present_game exclusive mode result={}", result.0);
        Some(Self { device })
    }
}

impl Drop for ExclusiveMode {
    fn drop(&mut self) {
        // SAFETY: a null mode with no flags restores the registry mode.
        let _ = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(self.device.as_ptr()), None, None, CDS_TYPE(0), None)
        };
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "test window arithmetic on small numbers"
)]
fn run(o: &Opts) -> windows::core::Result<()> {
    let fail = || windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
    // SAFETY: process-wide DPI setting, called once before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let (device, monitor) = display(o.display).ok_or_else(|| {
        eprintln!("present_game: no monitor \\\\.\\DISPLAY{}", o.display);
        fail()
    })?;
    // `--legacy`: a framed window whose client area is exactly the monitor,
    // made fullscreen before its first frame.
    let (windowed_first, client) = if o.legacy {
        (
            Some(0.0),
            (monitor.right - monitor.left, monitor.bottom - monitor.top),
        )
    } else {
        (o.windowed_first, o.client)
    };
    let _mode = (o.exclusive && !o.windowed)
        .then(|| ExclusiveMode::enter(device))
        .flatten();
    let full = (
        monitor.left,
        monitor.top,
        monitor.right - monitor.left - o.inset,
        monitor.bottom - monitor.top - o.inset,
    );
    let (style, x, y, width, height) = if o.windowed || windowed_first.is_some() {
        // The outer rectangle whose client area has the wanted size,
        // centred on the monitor like SDL2 does it.
        let mut outer = RECT {
            left: 0,
            top: 0,
            right: client.0,
            bottom: client.1,
        };
        // SAFETY: the out-pointer is a valid local.
        let _ = unsafe {
            AdjustWindowRectEx(
                &raw mut outer,
                WS_OVERLAPPEDWINDOW,
                false,
                WINDOW_EX_STYLE(0),
            )
        };
        (
            WS_OVERLAPPEDWINDOW | CLIP,
            monitor.left + (full.2 - client.0) / 2 + outer.left,
            monitor.top + (full.3 - client.1) / 2 + outer.top,
            outer.right - outer.left,
            outer.bottom - outer.top,
        )
    } else {
        (
            WS_POPUP | WS_MINIMIZEBOX | CLIP,
            full.0,
            full.1,
            full.2,
            full.3,
        )
    };
    let ex_style = if o.no_activate {
        WS_EX_NOACTIVATE
    } else {
        WINDOW_EX_STYLE(0)
    };
    // SAFETY: plain Win32 calls with static strings and a valid WNDCLASSW.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_OWNDC | CS_BYTEALIGNCLIENT,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("rc_detect_present_game"),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        CreateWindowExW(
            ex_style,
            w!("rc_detect_present_game"),
            w!("Present Game"),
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
    let show = if o.no_activate {
        SW_SHOWNOACTIVATE
    } else {
        SW_SHOW
    };
    if style.contains(WS_OVERLAPPEDWINDOW) {
        // The frame's thickness depends on the monitor's scaling, which
        // AdjustWindowRectEx does not know: correct the window so that the
        // client area has exactly the wanted size and sits centred, as an
        // SDL2 window does.
        let mut actual = RECT::default();
        let mut origin = windows::Win32::Foundation::POINT::default();
        // SAFETY: `hwnd` is this thread's live window; the out-pointers are
        // valid locals.
        unsafe {
            let _ = GetClientRect(hwnd, &raw mut actual);
            let _ = ClientToScreen(hwnd, &raw mut origin);
            let want_x = monitor.left + (full.2 - client.0) / 2;
            let want_y = monitor.top + (full.3 - client.1) / 2;
            let _ = SetWindowPos(
                hwnd,
                None,
                x + want_x - origin.x,
                y + want_y - origin.y,
                width + client.0 - actual.right,
                height + client.1 - actual.bottom,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            let _ = GetClientRect(hwnd, &raw mut actual);
            origin = windows::Win32::Foundation::POINT::default();
            let _ = ClientToScreen(hwnd, &raw mut origin);
        }
        println!(
            "present_game windowed client {}x{} at {},{}",
            actual.right, actual.bottom, origin.x, origin.y
        );
    }

    let format = PIXELFORMATDESCRIPTOR {
        nSize: u16::try_from(std::mem::size_of::<PIXELFORMATDESCRIPTOR>()).unwrap_or(0),
        nVersion: 1,
        dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
        iPixelType: PFD_TYPE_RGBA,
        cColorBits: 32,
        cDepthBits: 24,
        cStencilBits: 8,
        iLayerType: u8::try_from(PFD_MAIN_PLANE.0).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `hwnd` is this thread's live window with CS_OWNDC, so its DC
    // stays valid for the window's life; the descriptor is a valid local;
    // the context is made current on the thread that uses it.
    let (dc, context) = unsafe {
        let dc = GetDC(Some(hwnd));
        let index = ChoosePixelFormat(dc, &raw const format);
        if index == 0 {
            return Err(fail());
        }
        SetPixelFormat(dc, index, &raw const format)?;
        if o.show_first {
            let _ = ShowWindow(hwnd, show);
        }
        let mut context = wglCreateContext(dc)?;
        wglMakeCurrent(dc, context)?;
        if o.core {
            // WGL_CONTEXT_MAJOR_VERSION_ARB 3, MINOR 3, PROFILE_MASK core.
            let attributes = [0x2091, 3, 0x2092, 3, 0x9126, 1, 0];
            let create = wglGetProcAddress(s!("wglCreateContextAttribsARB")).ok_or_else(fail)?;
            // SAFETY: the driver returned this pointer for
            // wglCreateContextAttribsARB, whose signature this is.
            let create: unsafe extern "system" fn(HDC, HGLRC, *const i32) -> HGLRC =
                std::mem::transmute(create);
            let core = create(dc, HGLRC::default(), attributes.as_ptr());
            if core.is_invalid() {
                return Err(fail());
            }
            wglMakeCurrent(dc, core)?;
            let _ = wglDeleteContext(context);
            context = core;
        }
        (dc, context)
    };
    // SAFETY: a context is current; glGetString returns static
    // NUL-terminated strings (or null); the extension function has the
    // documented `BOOL wglSwapIntervalEXT(int)` signature.
    unsafe {
        let text = |name| {
            let p = glGetString(name);
            if p.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(p.cast())
                    .to_string_lossy()
                    .into_owned()
            }
        };
        println!(
            "present_game renderer={:?} version={:?}",
            text(GL_RENDERER),
            text(GL_VERSION)
        );
        match wglGetProcAddress(s!("wglSwapIntervalEXT")) {
            Some(f) => {
                // SAFETY: the driver returned this pointer for
                // wglSwapIntervalEXT, whose signature this is.
                let swap_interval: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
                let ok = swap_interval(o.vsync);
                println!("present_game swap interval {} set={ok}", o.vsync);
            }
            None => println!("present_game: no wglSwapIntervalEXT"),
        }
        let _ = ShowWindow(hwnd, show);
        if o.topmost {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    let started = Instant::now();
    let cap = o
        .fps
        .map(|f| Duration::from_secs_f64(1.0 / f64::from(f.max(1))));
    let mut frames = 0_u64;
    let mut second = 1_u64;
    let mut second_frames = 0_u64;
    let mut hidden = false;
    let mut go_fullscreen = windowed_first.filter(|_| !o.windowed);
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
            // SAFETY: no arguments; returns a handle value only compared.
            let foreground = unsafe { GetForegroundWindow() } == hwnd;
            if o.topmost {
                // The shell puts its taskbar back on top now and then;
                // without the foreground, staying above it takes this.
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
            let above = occluders(hwnd);
            println!(
                "present_game t={second} fps={second_frames} foreground={foreground} occluded_by={above}"
            );
            second += 1;
            second_frames = 0;
        }
        if go_fullscreen.is_some_and(|after| elapsed >= after) {
            go_fullscreen = None;
            // SAFETY: `hwnd` is this thread's live window. The same two
            // calls SDL2 makes to put an existing window into fullscreen.
            unsafe {
                SetWindowLongW(
                    hwnd,
                    GWL_STYLE,
                    (WS_POPUP | WS_VISIBLE | WS_MINIMIZEBOX | CLIP)
                        .0
                        .cast_signed(),
                );
                let _ = SetWindowPos(
                    hwnd,
                    Some(if o.topmost {
                        HWND_TOPMOST
                    } else {
                        HWND_NOTOPMOST
                    }),
                    full.0,
                    full.1,
                    full.2,
                    full.3,
                    SWP_NOCOPYBITS | SWP_NOACTIVATE,
                );
            }
            println!("present_game fullscreen at t={elapsed:.2}");
        }
        let hide = o
            .hide_at
            .iter()
            .any(|(at, length)| elapsed >= *at && elapsed < at + length);
        if hide != hidden {
            hidden = hide;
            // SAFETY: `hwnd` is this thread's live window.
            let _ = unsafe { ShowWindow(hwnd, if hide { SW_HIDE } else { show }) };
        }
        if hidden {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let frame_start = Instant::now();
        let mut client = RECT::default();
        // SAFETY: `hwnd` is live and the out-pointer a valid local; the GL
        // calls run on the thread whose context is current.
        unsafe {
            let _ = GetClientRect(hwnd, &raw mut client);
            let (w, h) = (client.right.max(1), client.bottom.max(1));
            glViewport(0, 0, w, h);
            glDisable(GL_SCISSOR_TEST);
            let step = if o.still {
                0.0
            } else {
                (frames % 64) as f32 / 64.0
            };
            glClearColor(0.1 + 0.3 * step, 0.25, 0.45 - 0.3 * step, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            if o.load > 0 && !o.core {
                glEnable(GL_BLEND);
                glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
                glBegin(GL_QUADS);
                for i in 0..o.load {
                    let shade = (i % 7) as f32 / 7.0;
                    glColor4f(shade, 0.3, 1.0 - shade, 0.02);
                    glVertex2f(-1.0, -1.0);
                    glVertex2f(1.0, -1.0);
                    glVertex2f(1.0, 1.0);
                    glVertex2f(-1.0, 1.0);
                }
                glEnd();
                glDisable(GL_BLEND);
            }
            // The bar: one crossing every two seconds, by the clock.
            let bar_width = w / 20;
            let shown = if o.still { 0.5 } else { elapsed };
            let position = ((shown % 2.0) / 2.0 * f64::from(w - bar_width)) as i32;
            glEnable(GL_SCISSOR_TEST);
            glScissor(position, 0, bar_width, h);
            glClearColor(1.0, 1.0, 1.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            let _ = SwapBuffers(dc);
        }
        frames += 1;
        second_frames += 1;
        if let Some(cap) = cap {
            std::thread::sleep(cap.saturating_sub(frame_start.elapsed()));
        }
    }
    // SAFETY: releases the context this thread made current.
    unsafe {
        let _ = wglMakeCurrent(dc, HGLRC::default());
        let _ = wglDeleteContext(context);
    }
    let seconds = started.elapsed().as_secs_f64();
    let fps = frames as f64 / seconds.max(1e-9);
    println!("present_game frames={frames} seconds={seconds:.2} fps={fps:.1}");
    Ok(())
}
