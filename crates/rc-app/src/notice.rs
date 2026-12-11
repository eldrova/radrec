//! A small, brief on-screen notice ("Klip kaydedildi") for when a confirmation sound would be
//! recorded (see [`crate::feedback`]).
//!
//! The window is topmost, never takes focus, lets clicks through and is excluded from screen
//! capture with `WDA_EXCLUDEFROMCAPTURE`, so it is visible to the user and absent from the
//! video. If the exclusion cannot be set the notice is not shown at all: a missing notice is
//! harmless, one burnt into a recording is not.
//!
//! Each notice lives on its own short-lived thread with its own message loop, so it works the
//! same from the tray process and from the diagnostics mode, and an idle process has no window
//! and no timer.
#![expect(unsafe_code, reason = "Win32 window, GDI and message loop FFI")]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DT_CENTER,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, FillRect,
    PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextW, HTTRANSPARENT, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SPI_GETWORKAREA, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, ShowWindow,
    SystemParametersInfoW, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_NCHITTEST, WM_PAINT,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

const CLASS: PCWSTR = w!("RecordAndClip.Notice");
/// How long a notice stays on screen.
const VISIBLE_MS: u32 = 1600;
/// Size and margin in 96-dpi pixels.
const WIDTH: i32 = 220;
const HEIGHT: i32 = 44;
const MARGIN: i32 = 24;
const CORNER: i32 = 12;
const OPACITY: u8 = 235;
const BACKGROUND: COLORREF = COLORREF(0x0020_2020);
const TEXT: COLORREF = COLORREF(0x00FF_FFFF);

/// The notice on screen right now (window handle value), so a newer one can replace it.
static CURRENT: AtomicIsize = AtomicIsize::new(0);

/// Shows `text` near the top-right corner of the primary monitor for a moment. Returns at once.
pub fn show(text: &'static str) {
    let spawned = std::thread::Builder::new()
        .name("rc-notice".into())
        .spawn(move || {
            if let Err(error) = run(text) {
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

/// `RC_NOTICE_AT=X,Y` puts the notice's top-left corner there (desktop pixels). Only for
/// tests, which must keep their windows off the monitor the user is working on.
fn test_position() -> Option<(i32, i32)> {
    let text = std::env::var("RC_NOTICE_AT").ok()?;
    let (x, y) = text.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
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

fn run(text: &str) -> windows::core::Result<()> {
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
    let (x, y) = test_position()
        .unwrap_or_else(|| position(work.right, work.top, width, scale(MARGIN, dpi)));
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
    // `RC_NOTICE_CAPTURABLE=1` leaves the window capturable. Only for the measurement that
    // proves the exclusion is what keeps the notice out of recordings.
    let capturable = std::env::var_os("RC_NOTICE_CAPTURABLE").is_some();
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
        SetTimer(Some(hwnd), 1, VISIBLE_MS, None);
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
            DispatchMessageW(&raw const msg);
        }
    }
    let _ = CURRENT.compare_exchange(hwnd.0 as isize, 0, Ordering::AcqRel, Ordering::Acquire);
    Ok(())
}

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
}
