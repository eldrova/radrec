//! Things the probe does to or reads from the real screen: a temporary
//! display mode change, a GDI grab of the screen edges (to look for the
//! capture border) and the cursor position.

use std::collections::HashMap;
use std::error::Error;

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CDS_FULLSCREEN, CDS_TEST, CDS_TYPE,
    ChangeDisplaySettingsExW, CreateCompatibleBitmap, CreateCompatibleDC, DEVMODEW, DIB_RGB_COLORS,
    DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH, DeleteDC, DeleteObject,
    ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetDC, GetDIBits, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// Makes coordinates and screen grabs use physical pixels.
pub fn make_dpi_aware() {
    // SAFETY: no pointers; fails harmlessly if awareness was already set.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// The current mode of the primary display as (width, height, hertz).
pub fn current_mode() -> Result<(u32, u32, u32), Box<dyn Error>> {
    let mut mode = DEVMODEW {
        dmSize: u16::try_from(size_of::<DEVMODEW>())?,
        ..Default::default()
    };
    // SAFETY: `mode` is a live DEVMODEW with its size field set.
    if !unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &raw mut mode) }.as_bool() {
        return Err("EnumDisplaySettingsW failed".into());
    }
    Ok((mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency))
}

/// Switches the primary display to `width` x `height` temporarily
/// (`CDS_FULLSCREEN`: nothing is written to the registry, and Windows puts
/// the stored mode back by itself if this process dies).
pub fn set_temporary_mode(width: u32, height: u32) -> Result<(), Box<dyn Error>> {
    let mut mode = DEVMODEW {
        dmSize: u16::try_from(size_of::<DEVMODEW>())?,
        ..Default::default()
    };
    // SAFETY: `mode` is a live DEVMODEW with its size field set.
    if !unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &raw mut mode) }.as_bool() {
        return Err("EnumDisplaySettingsW failed".into());
    }
    mode.dmPelsWidth = width;
    mode.dmPelsHeight = height;
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
    for flags in [CDS_TEST, CDS_FULLSCREEN] {
        // SAFETY: `mode` outlives the call; no window or parameter pointers.
        let result =
            unsafe { ChangeDisplaySettingsExW(None, Some(&raw const mode), None, flags, None) };
        if result != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("the display refused {width}x{height}: code {}", result.0).into());
        }
    }
    Ok(())
}

/// Puts the display back to the mode stored in the registry.
pub fn restore_mode() {
    // SAFETY: null mode and zero flags mean "restore the stored mode".
    let _ = unsafe { ChangeDisplaySettingsExW(None, None, None, CDS_TYPE(0), None) };
}

/// The cursor position in physical screen pixels.
pub fn cursor_position() -> Result<(i32, i32), Box<dyn Error>> {
    let mut point = POINT::default();
    // SAFETY: the out-pointer refers to a live local.
    unsafe { GetCursorPos(&raw mut point) }?;
    Ok((point.x, point.y))
}

/// Grabs a strip of the composed screen with GDI and returns its BGRA bytes.
fn grab(x: i32, y: i32, width: i32, height: i32) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut pixels = vec![0_u8; usize::try_from(width)? * usize::try_from(height)? * 4];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())?,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: every GDI object created here is released before returning;
    // `pixels` holds width * height 32-bit pixels, which is what the bitmap
    // header describes, and `info` is a live local.
    let copied = unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(memory, bitmap.into());
        let blit = BitBlt(
            memory,
            0,
            0,
            width,
            height,
            Some(screen),
            x,
            y,
            SRCCOPY | CAPTUREBLT,
        );
        SelectObject(memory, previous);
        let lines = GetDIBits(
            memory,
            bitmap,
            0,
            u32::try_from(height)?,
            Some(pixels.as_mut_ptr().cast()),
            &raw mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        blit.is_ok() && lines == height
    };
    if copied {
        Ok(pixels)
    } else {
        Err("GDI screen grab failed".into())
    }
}

/// What the outermost pixels of the screen look like.
#[derive(Debug, Clone, Copy)]
pub struct EdgeReport {
    /// Share of each edge (top, bottom, left, right) covered by that edge's
    /// most common colour.
    pub dominant_share: [f64; 4],
    /// True when all four edges have the same most common colour.
    pub same_colour_all_round: bool,
}

/// Looks for the Windows capture border: a frame of one colour around the
/// whole screen. Grabs the outermost pixel row of each edge with GDI and
/// reports how uniform they are; only these figures leave this function.
pub fn screen_edges(width: u32, height: u32) -> Result<EdgeReport, Box<dyn Error>> {
    const THICKNESS: i32 = 1;
    let (w, h) = (i32::try_from(width)?, i32::try_from(height)?);
    let strips = [
        grab(0, 0, w, THICKNESS)?,
        grab(0, h - THICKNESS, w, THICKNESS)?,
        grab(0, 0, THICKNESS, h)?,
        grab(w - THICKNESS, 0, THICKNESS, h)?,
    ];
    let mut dominant_share = [0.0; 4];
    let mut colours = Vec::with_capacity(4);
    for (share, strip) in dominant_share.iter_mut().zip(&strips) {
        let mut counts: HashMap<[u8; 3], usize> = HashMap::new();
        for [b, g, r, _] in strip.as_chunks::<4>().0 {
            *counts.entry([*b, *g, *r]).or_default() += 1;
        }
        let (colour, count) = counts
            .into_iter()
            .max_by_key(|(_, count)| *count)
            .unwrap_or_default();
        *share = ratio(count, strip.len() / 4);
        colours.push(colour);
    }
    Ok(EdgeReport {
        dominant_share,
        same_colour_all_round: colours.windows(2).all(|pair| pair.first() == pair.get(1)),
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "pixel counts are far below 2^52"
)]
fn ratio(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}
