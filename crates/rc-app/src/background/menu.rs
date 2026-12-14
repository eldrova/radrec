//! The tray icon's context menu.
#![expect(unsafe_code, reason = "Win32 menu FFI")]

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, HMENU, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};
use windows::core::{HSTRING, PCWSTR, w};

pub const SAVE_CLIP: usize = 1;
pub const TOGGLE_RECORDING: usize = 2;
pub const OPEN_FOLDER: usize = 3;
pub const SETTINGS: usize = 4;
pub const QUIT: usize = 5;
pub const EDIT_LAST_CLIP: usize = 6;
pub const OPEN_EDITOR: usize = 7;
pub const SCREENSHOT: usize = 8;
pub const OPEN_SCREENSHOTS: usize = 9;
pub const OPEN_COMPRESSOR: usize = 10;
pub const COMPRESS_LAST_CLIP: usize = 11;

/// The texts that depend on the current state.
#[derive(Debug)]
pub struct MenuModel {
    pub status_lines: Vec<String>,
    pub save_clip: String,
    pub toggle_recording: String,
    pub screenshot: String,
}

/// Shows the menu at (`x`, `y`) and blocks, running a nested message loop, until the user picks
/// an entry or dismisses it. Returns the chosen id, or 0 for none.
pub fn show(hwnd: HWND, x: i32, y: i32, model: &MenuModel) -> anyhow::Result<usize> {
    // SAFETY: CreatePopupMenu takes no arguments; the menu it returns is destroyed below.
    let menu: HMENU = unsafe { CreatePopupMenu() }?;
    let result = fill_and_track(menu, hwnd, x, y, model);
    // SAFETY: `menu` was created above and is not used after this call.
    let _ = unsafe { DestroyMenu(menu) };
    result
}

fn fill_and_track(
    menu: HMENU,
    hwnd: HWND,
    x: i32,
    y: i32,
    model: &MenuModel,
) -> anyhow::Result<usize> {
    // SAFETY: `menu` is a live menu owned by the caller and `hwnd` is our own window on this
    // thread; every string is NUL-terminated and outlives the call it is passed to (AppendMenuW
    // copies it).
    unsafe {
        for line in &model.status_lines {
            AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                &HSTRING::from(line.as_str()),
            )?;
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        AppendMenuW(
            menu,
            MF_STRING,
            SAVE_CLIP,
            &HSTRING::from(model.save_clip.as_str()),
        )?;
        AppendMenuW(
            menu,
            MF_STRING,
            TOGGLE_RECORDING,
            &HSTRING::from(model.toggle_recording.as_str()),
        )?;
        AppendMenuW(
            menu,
            MF_STRING,
            SCREENSHOT,
            &HSTRING::from(model.screenshot.as_str()),
        )?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        AppendMenuW(menu, MF_STRING, OPEN_EDITOR, w!("Open editor"))?;
        AppendMenuW(
            menu,
            MF_STRING,
            EDIT_LAST_CLIP,
            w!("Edit last clip on editor"),
        )?;
        AppendMenuW(menu, MF_STRING, OPEN_COMPRESSOR, w!("Open compressor"))?;
        AppendMenuW(
            menu,
            MF_STRING,
            COMPRESS_LAST_CLIP,
            w!("Compress last clip"),
        )?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        AppendMenuW(menu, MF_STRING, OPEN_FOLDER, w!("Open videos folder"))?;
        AppendMenuW(
            menu,
            MF_STRING,
            OPEN_SCREENSHOTS,
            w!("Open screenshots folder"),
        )?;
        AppendMenuW(menu, MF_STRING, SETTINGS, w!("Settings…"))?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        AppendMenuW(menu, MF_STRING, QUIT, w!("Quit"))?;
        SetMenuDefaultItem(menu, u32::try_from(SETTINGS)?, 0)?;
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            x,
            y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        Ok(usize::try_from(cmd.0).unwrap_or(0))
    }
}
