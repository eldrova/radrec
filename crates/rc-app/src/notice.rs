//! A small, brief on-screen notice ("Clip saved") for when a confirmation sound would be
//! recorded (see [`crate::feedback`]).
//!
//! The window is topmost, never takes focus, lets clicks through and is excluded from screen
//! capture with `WDA_EXCLUDEFROMCAPTURE`, so it is visible to the user and absent from the
//! video. If the exclusion cannot be set the notice is not shown at all: a missing notice is
//! harmless, one burnt into a recording is not.
//!
//! It is also not shown while something fills the primary monitor (a full-screen game that game
//! detection did not recognise, a film, a presentation): a topmost window appearing over that
//! is exactly the disturbance this application must not cause.
//!
//! Each notice lives on its own short-lived thread with its own message loop, so it works the
//! same from the tray process and from the diagnostics mode, and an idle process has no window
//! and no timer.
#![expect(unsafe_code, reason = "Win32 window, GDI and message loop FFI")]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DT_CENTER,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, FillRect,
    InvalidateRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE, GetClassNameW,
    GetClientRect, GetForegroundWindow, GetMessageW, GetShellWindow, GetSystemMetrics,
    GetWindowLongW, GetWindowRect, GetWindowTextW, HTTRANSPARENT, LWA_ALPHA, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetLayeredWindowAttributes, SetTimer,
    SetWindowDisplayAffinity, SetWindowTextW, ShowWindow, SystemParametersInfoW,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

const CLASS: PCWSTR = w!("RadREC.Notice");
/// How long a notice stays on screen.
const VISIBLE_MS: u32 = 1600;
/// How long the recording time stays on screen, counting on once a second.
const CLOCK_VISIBLE_MS: u32 = 3000;
/// Timer of the window: closes it.
const CLOSE_TIMER: usize = 1;
/// Timer of the recording time: one more second.
const TICK_TIMER: usize = 2;
/// Size and margin in 96-dpi pixels.
const WIDTH: i32 = 220;
const HEIGHT: i32 = 44;
const MARGIN: i32 = 24;
const CORNER: i32 = 12;
const OPACITY: u8 = 235;
/// The settings window's surface colour (#18181C) and text; COLORREF is 0x00BBGGRR.
const BACKGROUND: COLORREF = COLORREF(0x001C_1818);
const TEXT: COLORREF = COLORREF(0x00F0_EDED);
/// The logo's crimson (#FA1F2D), as a strip along the left edge.
const ACCENT: COLORREF = COLORREF(0x002D_1FFA);
/// Width of the accent strip in 96-dpi pixels.
const ACCENT_WIDTH: i32 = 5;

/// The notice on screen right now (window handle value), so a newer one can replace it.
static CURRENT: AtomicIsize = AtomicIsize::new(0);

/// Shows `text` near the top-right corner of the primary monitor for a moment. Returns at once.
pub fn show(text: &'static str) {
    spawn(text.to_owned(), None);
}

/// Shows how long the running recording is, counting on for a few seconds, so the user sees
/// that it still runs. Unlike [`show`] it also appears over a full-screen window: the user asked
/// to be reminded, and a long recording is mostly a game.
pub fn show_recording_time(elapsed: Duration) {
    // The timer that calls this may be a hair early: 29:59.99 is 30:00.
    let seconds = (elapsed + Duration::from_millis(500)).as_secs();
    spawn(recording_text(seconds), Some(seconds));
}

fn recording_text(seconds: u64) -> String {
    format!(
        "Recording  {}",
        crate::feedback::clock_text(Duration::from_secs(seconds))
    )
}

fn spawn(text: String, clock: Option<u64>) {
    let spawned = std::thread::Builder::new()
        .name("rc-notice".into())
        .spawn(move || {
            if let Err(error) = run(&text, clock) {
                tracing::warn!(%error, "notice could not be shown");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "notice thread could not be started");
    }
}

fn scale(value: i32, dpi: u32) -> i32 {
    let scaled = i64::from(value) * i64::from(dpi) / 96;
    i32::try_from(scaled).unwrap_or(value)
}

/// Top-left corner of a notice of `width` in the work area `(left, top, right)`.
fn position(work_right: i32, work_top: i32, width: i32, margin: i32) -> (i32, i32) {
    (work_right - width - margin, work_top + margin)
}

/// `RC_NOTICE_CAPTURABLE=1` (only in a `diagnostics` build) leaves the window capturable. Only
/// for the measurement that proves the exclusion is what keeps the notice out of recordings.
fn test_capturable() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        std::env::var_os("RC_NOTICE_CAPTURABLE").is_some()
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        false
    }
}

/// Whether a window with this rectangle covers a primary monitor of `width` x `height` (which
/// always has its top-left corner at the desktop origin).
fn covers_primary(window: &RECT, width: i32, height: i32) -> bool {
    window.left <= 0 && window.top <= 0 && window.right >= width && window.bottom >= height
}

/// Whether the foreground window is a borderless window filling the primary monitor. The
/// desktop itself and ordinary (captioned) windows, maximised or not, do not count.
fn foreground_fills_primary() -> bool {
    // SAFETY: GetForegroundWindow and GetShellWindow take no arguments and return a handle or
    // null; the handle is only passed to query functions that tolerate a stale handle.
    let (foreground, shell) = unsafe { (GetForegroundWindow(), GetShellWindow()) };
    if foreground.is_invalid() || foreground == shell {
        return false;
    }
    let mut class = [0u16; 64];
    let mut rect = RECT::default();
    // SAFETY: `class` and `rect` are live, writable locals of the sizes passed; a stale
    // `foreground` handle makes each call fail, which is handled as "not full screen".
    let (class_len, style, size) = unsafe {
        let class_len = GetClassNameW(foreground, &mut class);
        if GetWindowRect(foreground, &raw mut rect).is_err() {
            return false;
        }
        (
            class_len,
            GetWindowLongW(foreground, GWL_STYLE),
            (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)),
        )
    };
    let class = class
        .get(..usize::try_from(class_len).unwrap_or(0))
        .map(String::from_utf16_lossy)
        .unwrap_or_default();
    // The desktop's icon layer is a full-monitor window too.
    if class == "WorkerW" || class == "Progman" {
        return false;
    }
    let captioned = style.cast_unsigned() & WS_CAPTION.0 == WS_CAPTION.0;
    !captioned && covers_primary(&rect, size.0, size.1)
}

/// Whether the shell reports, or the foreground window shows, that something fills the primary
/// monitor right now.
fn fullscreen_in_front() -> bool {
    // SAFETY: SHQueryUserNotificationState takes no input and returns its state by value.
    let state = unsafe { SHQueryUserNotificationState() };
    let busy = matches!(
        state,
        Ok(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
    );
    busy || foreground_fills_primary()
}

fn register_class() -> bool {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| {
        // SAFETY: registering a class with a valid window procedure and a static name.
        unsafe {
            let Ok(instance) = GetModuleHandleW(None) else {
                return false;
            };
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassW(&raw const class) != 0
        }
    })
}

/// `clock`: the notice is the recording time, at this many seconds (see [`show_recording_time`]).
fn run(text: &str, mut clock: Option<u64>) -> windows::core::Result<()> {
    if !register_class() {
        return Err(windows::core::Error::from_thread());
    }
    // SAFETY: plain calls; `work` is a live local of the type SPI_GETWORKAREA fills.
    let (dpi, work) = unsafe {
        let mut work = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        (GetDpiForSystem(), work)
    };
    let (width, height) = (scale(WIDTH, dpi), scale(HEIGHT, dpi));
    let (x, y) = match crate::test_position("RC_NOTICE_AT") {
        Some(at) => at,
        None if clock.is_none() && fullscreen_in_front() => {
            tracing::info!(text, "notice not shown: a full-screen window is in front");
            return Ok(());
        }
        // Computed for every notice, so a changed resolution or task bar is picked up.
        None => position(work.right, work.top, width, scale(MARGIN, dpi)),
    };
    // SAFETY: creating a window of the class registered above; the strings outlive the call.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            CLASS,
            &HSTRING::from(text),
            WS_POPUP,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )?
    };
    let capturable = test_capturable();
    // SAFETY: `hwnd` is this thread's live window.
    let excluded = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    if let Err(error) = excluded
        && !capturable
    {
        // SAFETY: destroying the window created above, on its own thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    if capturable {
        tracing::warn!("RC_NOTICE_CAPTURABLE is set: the notice will appear in recordings");
        // SAFETY: as above; WDA_NONE restores the default.
        let _ = unsafe {
            SetWindowDisplayAffinity(hwnd, windows::Win32::UI::WindowsAndMessaging::WDA_NONE)
        };
    }
    // SAFETY: `hwnd` is this thread's live window; the region is owned by the window once set.
    unsafe {
        SetLayeredWindowAttributes(hwnd, COLORREF(0), OPACITY, LWA_ALPHA)?;
        let corner = scale(CORNER, dpi);
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, corner, corner);
        SetWindowRgn(hwnd, Some(region), false);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if clock.is_some() {
            SetTimer(Some(hwnd), CLOSE_TIMER, CLOCK_VISIBLE_MS, None);
            SetTimer(Some(hwnd), TICK_TIMER, 1000, None);
        } else {
            SetTimer(Some(hwnd), CLOSE_TIMER, VISIBLE_MS, None);
        }
    }
    // A newer notice replaces an older one that is still up.
    let previous = CURRENT.swap(hwnd.0 as isize, Ordering::AcqRel);
    if previous != 0 {
        // SAFETY: posting to a window of this process; a stale handle only makes it fail.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(previous as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the window; it ends with the
    // WM_QUIT posted when the window is destroyed.
    unsafe {
        while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
            if let (WM_TIMER, TICK_TIMER, Some(seconds)) = (msg.message, msg.wParam.0, &mut clock) {
                *seconds += 1;
                let _ = SetWindowTextW(hwnd, &HSTRING::from(recording_text(*seconds)));
                let _ = InvalidateRect(Some(hwnd), None, false);
                continue;
            }
            DispatchMessageW(&raw const msg);
        }
    }
    let _ = CURRENT.compare_exchange(hwnd.0 as isize, 0, Ordering::AcqRel, Ordering::Acquire);
    Ok(())
}

// SAFETY: only ever called by Windows as the window procedure of the class registered in
// `register_class`, on the thread that created the window, with that window's handle.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        // Clicks go to whatever is underneath.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_TIMER | WM_CLOSE => {
            // SAFETY: destroying this thread's own window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: plain call on the window's thread; ends the loop in `run`.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default processing with the arguments Windows passed in.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint(hwnd: HWND) {
    let mut text = [0u16; 64];
    // SAFETY: GDI calls on this thread's window between BeginPaint and EndPaint; every object
    // created here is deselected and deleted before returning; the buffers are live locals.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &raw mut ps);
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &raw mut rect);
        let brush = CreateSolidBrush(BACKGROUND);
        FillRect(dc, &raw const rect, brush);
        let _ = DeleteObject(brush.into());

        let dpi = GetDpiForSystem();
        // The window's rounded region clips the strip's outer corners.
        let strip = RECT {
            right: rect.left + scale(ACCENT_WIDTH, dpi),
            ..rect
        };
        let brush = CreateSolidBrush(ACCENT);
        FillRect(dc, &raw const strip, brush);
        let _ = DeleteObject(brush.into());
        rect.left = strip.right;
        let font = CreateFontW(
            -scale(15, dpi),
            0,
            0,
            0,
            FW_SEMIBOLD.0.cast_signed(),
            0,
            0,
            0,
            Default::default(),
            Default::default(),
            Default::default(),
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let previous = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, TEXT);
        let len = usize::try_from(GetWindowTextW(hwnd, &mut text)).unwrap_or(0);
        if let Some(text) = text.get_mut(..len) {
            DrawTextW(
                dc,
                text,
                &raw mut rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
        let _ = EndPaint(hwnd, &raw const ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry() {
        assert_eq!(scale(220, 96), 220);
        assert_eq!(scale(220, 144), 330);
        // Top-right corner of a 2560-wide work area.
        assert_eq!(position(2560, 0, 220, 24), (2316, 24));
    }

    #[test]
    fn only_a_window_over_the_whole_primary_monitor_counts_as_full_screen() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        assert!(covers_primary(&rect(0, 0, 2560, 1440), 2560, 1440));
        // Borderless windows are often a few pixels larger than the monitor.
        assert!(covers_primary(&rect(-8, -8, 2568, 1448), 2560, 1440));
        // Maximised above a visible task bar.
        assert!(!covers_primary(&rect(-8, -8, 2568, 1400), 2560, 1440));
        // Full screen on the second monitor.
        assert!(!covers_primary(&rect(2560, 0, 4608, 1152), 2560, 1440));
        assert!(!covers_primary(&rect(100, 100, 900, 700), 2560, 1440));
    }
}
