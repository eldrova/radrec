//! Test source for lip-sync and clip-end measurements (not part of the product).
//!
//! Shows a small black window that flashes white at the instant a click is played on the
//! default output device, and prints when both really happened on the `QueryPerformanceCounter`
//! clock (100 ns ticks, the clock of the engine's timeline):
//!
//! ```text
//! PID <pid>
//! WINDOW x=<px> y=<px> w=<px> h=<px>          physical pixels of the flashing area
//! REFRESH period_us=<n>                       the compositor's refresh period
//! CLICK n=<k> frame=<sample> qpc=<ticks>      click k was at the device at qpc (IAudioClock)
//! FLASH n=<k> target_qpc= paint_qpc= composed_qpc=
//! DARK n=<k> composed_qpc=
//! ```
//!
//! Click `k`'s time is known only after it played, so flash `k` is aimed at the time predicted
//! from click `k-1` (the click period is exact in samples; device and QPC clocks drift by
//! microseconds per second). The flash is on screen between `paint_qpc` and one refresh after
//! `composed_qpc` (`DwmFlush` returns once the compositor has presented); `tools/av_measure.py`
//! uses `composed_qpc`.
//!
//! ```text
//! av_source [--seconds 20] [--first 1.0] [--period 0.7073] [--flash-ms 150] [--lead-ms 3]
//!           [--freq 440] [--tone-db -60] [--click-db -18] [--rect X,Y,W,H]
//! ```
//!
//! The period is deliberately not a multiple of a video frame, so successive flashes fall on
//! different phases of the recorder's 60 Hz grid. Put `av_source.exe` on the recorder's
//! always-game list to measure the game audio path.
#![expect(
    unsafe_code,
    reason = "Win32 window, GDI and DWM test harness; WASAPI calls in the shared tone module"
)]

#[path = "../../rc-audio/examples/common/tone.rs"]
mod tone;

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use anyhow::{Context as _, bail};
use rc_capture::qpc_ticks;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GdiFlush, GetDC, PAINTSTRUCT,
    ReleaseDC,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowRect, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE,
    ShowWindow, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;

const WHITE: COLORREF = COLORREF(0x00FF_FFFF);
const BLACK: COLORREF = COLORREF(0);
const TICKS_PER_SECOND: f64 = 1e7;

/// What the window shows right now, for repaints.
static BRIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shade {
    Dark,
    Bright,
}

impl Shade {
    fn color(self) -> COLORREF {
        match self {
            Self::Dark => BLACK,
            Self::Bright => WHITE,
        }
    }

    fn current() -> Self {
        if BRIGHT.load(Ordering::Relaxed) {
            Self::Bright
        } else {
            Self::Dark
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Options {
    seconds: f64,
    first: f64,
    period: f64,
    flash: Duration,
    lead: Duration,
    freq: f64,
    tone_db: f64,
    click_db: f64,
    rect: (i32, i32, i32, i32),
}

fn parse_options() -> anyhow::Result<Options> {
    let mut o = Options {
        seconds: 20.0,
        first: 1.0,
        period: 0.7073,
        flash: Duration::from_millis(150),
        lead: Duration::from_millis(3),
        freq: 440.0,
        tone_db: -60.0,
        click_db: -18.0,
        rect: (64, 64, 320, 240),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => o.seconds = value()?.parse()?,
            "--first" => o.first = value()?.parse()?,
            "--period" => o.period = value()?.parse()?,
            "--flash-ms" => o.flash = Duration::from_millis(value()?.parse()?),
            "--lead-ms" => o.lead = Duration::try_from_secs_f64(value()?.parse::<f64>()? / 1e3)?,
            "--freq" => o.freq = value()?.parse()?,
            "--tone-db" => o.tone_db = value()?.parse()?,
            "--click-db" => o.click_db = value()?.parse()?,
            "--rect" => {
                let text = value()?;
                let parts: Vec<i32> = text
                    .split(',')
                    .map(str::parse)
                    .collect::<Result<_, _>>()
                    .with_context(|| format!("--rect X,Y,W,H: {text}"))?;
                let [x, y, w, h] = parts[..] else {
                    bail!("--rect X,Y,W,H: {text}");
                };
                o.rect = (x, y, w, h);
            }
            other => bail!("unknown argument {other}"),
        }
    }
    if o.flash.as_secs_f64() >= o.period * 0.8 {
        bail!("the flash must be shorter than the click period");
    }
    Ok(o)
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn fill(hwnd: HWND, dc: windows::Win32::Graphics::Gdi::HDC, color: COLORREF) {
    // SAFETY: `hwnd` and `dc` are live for the duration of the call; the brush is deleted
    // before returning; `rect` is a live local.
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &raw mut rect);
        let brush = CreateSolidBrush(color);
        FillRect(dc, &raw const rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// Paints the whole window in `color` now, from any thread, and returns when the compositor
/// has presented: `(paint_qpc, composed_qpc)`.
fn show(hwnd: HWND, shade: Shade) -> (i64, i64) {
    BRIGHT.store(shade == Shade::Bright, Ordering::Relaxed);
    // SAFETY: drawing on a window of this process through its own DC, released below.
    unsafe {
        let dc = GetDC(Some(hwnd));
        fill(hwnd, dc, shade.color());
        let _ = GdiFlush();
        ReleaseDC(Some(hwnd), dc);
    }
    let painted = qpc_ticks();
    // SAFETY: plain call; it waits for the compositor's next present.
    let _ = unsafe { DwmFlush() };
    (painted, qpc_ticks())
}

fn sleep_until(target_qpc: i64) {
    loop {
        let left = target_qpc - qpc_ticks();
        if left <= 0 {
            return;
        }
        // Sleep to within 1.5 ms, then spin: the flash should not be late by a timer tick.
        if left > 20_000 {
            std::thread::sleep(Duration::from_micros(
                u64::try_from((left - 15_000) / 10).unwrap_or(0),
            ));
        } else {
            std::hint::spin_loop();
        }
    }
}

fn ticks(seconds: f64) -> i64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a few seconds of 100 ns ticks, far inside i64"
    )]
    let t = (seconds * TICKS_PER_SECOND).round() as i64;
    t
}

/// Flashes for click `k` at the time predicted from click `k-1`.
fn flash_loop(hwnd: HWND, clicks: &Receiver<(u64, tone::Click)>, o: &Options) {
    while let Ok((index, click)) = clicks.recv() {
        let target = click.qpc + ticks(o.period);
        // A report that arrives late (the audio thread reports in batches) is not flashed.
        if target - ticks(o.lead.as_secs_f64()) < qpc_ticks() {
            continue;
        }
        sleep_until(target - ticks(o.lead.as_secs_f64()));
        let (painted, composed) = show(hwnd, Shade::Bright);
        say(&format!(
            "FLASH n={} target_qpc={target} paint_qpc={painted} composed_qpc={composed}",
            index + 1
        ));
        std::thread::sleep(o.flash);
        let (_, composed) = show(hwnd, Shade::Dark);
        say(&format!("DARK n={} composed_qpc={composed}", index + 1));
    }
}

// SAFETY: only Windows calls this, as the window procedure of the window this example creates,
// on the thread that created it and with that window's handle.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: standard paint on the window's own thread.
            unsafe {
                let dc = BeginPaint(hwnd, &raw mut ps);
                fill(hwnd, dc, Shade::current().color());
                let _ = EndPaint(hwnd, &raw const ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            // SAFETY: destroying this thread's own window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: plain call on the window's thread.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default processing with the arguments Windows passed in.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_window(o: &Options) -> anyhow::Result<HWND> {
    let (x, y, width, height) = o.rect;
    // SAFETY: registering a class with a valid window procedure and creating one window of
    // it; shown without taking the focus from whatever the user is doing.
    unsafe {
        // Physical pixels, so the printed rectangle is where the flash is in the recording.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("RecordAndClip.AvSource"),
            ..Default::default()
        };
        anyhow::ensure!(
            RegisterClassW(&raw const class) != 0,
            "RegisterClassW failed"
        );
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("av_source"),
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
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &raw mut rect)?;
        say(&format!(
            "WINDOW x={} y={} w={} h={}",
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top
        ));
        let mut timing = DWM_TIMING_INFO {
            cbSize: u32::try_from(size_of::<DWM_TIMING_INFO>())?,
            ..Default::default()
        };
        if DwmGetCompositionTimingInfo(HWND::default(), &raw mut timing).is_ok() {
            // qpcRefreshPeriod is in QPC counts, which are 100 ns on every current machine.
            say(&format!(
                "REFRESH period_us={}",
                timing.qpcRefreshPeriod / 10
            ));
        }
        Ok(hwnd)
    }
}

fn main() -> anyhow::Result<()> {
    let o = parse_options()?;
    say(&format!("PID {}", std::process::id()));
    let hwnd = create_window(&o)?;
    let _ = show(hwnd, Shade::Dark);
    let hwnd_value = hwnd.0 as isize;

    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let audio = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("av-source-audio".into())
            .spawn(move || {
                let config = tone::ToneConfig {
                    freq: o.freq,
                    db: o.tone_db,
                    seconds: o.seconds,
                    clicks: Some((o.first, o.period)),
                    click_db: o.click_db,
                    noise: false,
                    noise_db: None,
                    silent_for: 0.0,
                };
                let mut index = 0_u64;
                let played = tone::play(config, &stop, |click| {
                    say(&format!(
                        "CLICK n={index} frame={} qpc={}",
                        click.frame, click.qpc
                    ));
                    let _ = tx.send((index, click));
                    index += 1;
                });
                if let Err(error) = played {
                    say(&format!("ERROR audio: {error}"));
                }
                let target = HWND(hwnd_value as *mut core::ffi::c_void);
                // SAFETY: posting to this process's window; a stale handle only makes it fail.
                let _ = unsafe { PostMessageW(Some(target), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            })?
    };
    let flasher = std::thread::Builder::new()
        .name("av-source-flash".into())
        .spawn(move || {
            let target = HWND(hwnd_value as *mut core::ffi::c_void);
            flash_loop(target, &rx, &o);
        })?;

    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the window.
    unsafe {
        while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&raw const msg);
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = audio.join();
    let _ = flasher.join();
    say("END");
    Ok(())
}
