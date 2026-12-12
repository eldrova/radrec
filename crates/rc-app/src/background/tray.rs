//! Notification-area icon: the RadREC logo, the logo with a green badge while recording, or a
//! generated icon in error;
//! tooltip, balloon, re-creation after Explorer restarts, and re-adding whenever an update shows that the shell no longer has the icon.
#![expect(unsafe_code, reason = "Shell_NotifyIcon and GDI FFI")]

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFY_ICON_DATA_FLAGS, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICONINFO, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW,
    SM_CXSMICON,
};
use windows::core::PCWSTR;

use crate::icon_art;

pub const TRAY_ID: u32 = 1;

/// An HICON destroyed on drop.
#[derive(Debug)]
struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        // SAFETY: the icon was created by CreateIconIndirect or loaded by LoadImageW without
        // LR_SHARED, so this process owns it; it is destroyed once.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// An HBITMAP deleted on drop.
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        // SAFETY: the bitmap was created here and is deleted once (after CreateIconIndirect copied it).
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

fn create_icon(size: u32) -> anyhow::Result<OwnedIcon> {
    let rgba = icon_art::render_rgba(size);
    let side = i32::try_from(size)?;
    let header = BITMAPINFOHEADER {
        biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>())?,
        biWidth: side,
        biHeight: -side, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let info = BITMAPINFO {
        bmiHeader: header,
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `info` describes a 32-bpp top-down DIB; on success `bits` points to
    // size*size*4 writable bytes owned by the bitmap.
    let color = OwnedBitmap(unsafe {
        CreateDIBSection(
            None,
            &raw const info,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )
    }?);
    anyhow::ensure!(!bits.is_null(), "CreateDIBSection returned no pixels");
    // SAFETY: `bits` is valid for exactly rgba.len() bytes (see above) and does not overlap `rgba`.
    let dst = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), rgba.len()) };
    for (d, s) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(rgba.as_chunks::<4>().0)
    {
        let [r, g, b, a] = *s;
        *d = [b, g, r, a];
    }
    // The AND mask is ignored for 32-bpp colour bitmaps with alpha, but must exist.
    // SAFETY: creates a monochrome bitmap with no initial data.
    let mask = OwnedBitmap(unsafe { CreateBitmap(side, side, 1, 1, None) });
    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask.0,
        hbmColor: color.0,
    };
    // SAFETY: both bitmaps are valid; CreateIconIndirect copies them, so dropping them after is fine.
    let icon = unsafe { CreateIconIndirect(&raw const icon_info) }?;
    Ok(OwnedIcon(icon))
}

/// An icon resource of this executable (see `build.rs`).
#[derive(Debug, Clone, Copy)]
enum EmbeddedIcon {
    /// The logo.
    Logo,
    /// The logo with a green "live" badge: a recording is running.
    Recording,
}

impl EmbeddedIcon {
    /// The resource id `build.rs` gives the icon.
    const fn resource_id(self) -> usize {
        match self {
            Self::Logo => 1,
            Self::Recording => 2,
        }
    }
}

/// An embedded icon at `size` pixels. Each `.ico` holds the common tray sizes, so Windows rarely
/// has to scale.
fn embedded_icon(which: EmbeddedIcon, size: u32) -> anyhow::Result<OwnedIcon> {
    let side = i32::try_from(size)?;
    // SAFETY: no name: the handle of this process's own executable, which stays loaded.
    let module = unsafe { GetModuleHandleW(None) }?;
    // MAKEINTRESOURCE(id): a resource id travels in the low word of the name pointer.
    let id = PCWSTR(std::ptr::without_provenance(which.resource_id()));
    // SAFETY: `module` is this executable and `id` names one of its icon resources; without
    // LR_SHARED the returned icon is ours to destroy, which OwnedIcon does.
    let handle = unsafe {
        LoadImageW(
            Some(module.into()),
            id,
            IMAGE_ICON,
            side,
            side,
            LR_DEFAULTCOLOR,
        )
    }?;
    Ok(OwnedIcon(HICON(handle.0)))
}

fn small_icon_size() -> u32 {
    // SAFETY: both functions take only integer arguments and return an integer; no pointers.
    let px = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) };
    u32::try_from(px).ok().filter(|&p| p > 0).unwrap_or(16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Running,
    Recording,
    Error,
}

#[derive(Debug)]
pub struct Tray {
    hwnd: HWND,
    callback_message: u32,
    icons: [OwnedIcon; 3],
    state: TrayState,
    tip: String,
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], text: &str) {
    let mut units: Vec<u16> = text.encode_utf16().take(N - 1).collect();
    // Do not leave half a surrogate pair at the cut.
    if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
        units.pop();
    }
    for (d, s) in dst
        .iter_mut()
        .zip(units.iter().chain(std::iter::repeat(&0)))
    {
        *d = *s;
    }
}

impl Tray {
    pub fn new(hwnd: HWND, callback_message: u32) -> anyhow::Result<Self> {
        let size = small_icon_size();
        Ok(Self {
            hwnd,
            callback_message,
            icons: [
                embedded_icon(EmbeddedIcon::Logo, size)?,
                embedded_icon(EmbeddedIcon::Recording, size)?,
                create_icon(size)?,
            ],
            state: TrayState::Running,
            tip: crate::paths::PRODUCT_NAME.to_owned(),
        })
    }

    fn icon(&self) -> HICON {
        let i = match self.state {
            TrayState::Running => 0,
            TrayState::Recording => 1,
            TrayState::Error => 2,
        };
        self.icons.get(i).map_or_else(HICON::default, |o| o.0)
    }

    fn data(&self, flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: flags,
            uCallbackMessage: self.callback_message,
            hIcon: self.icon(),
            ..Default::default()
        };
        copy_wide(&mut nid.szTip, &self.tip);
        nid
    }

    /// Adds the icon. Also used after `TaskbarCreated`, when Explorer has forgotten it.
    pub fn add(&self) -> bool {
        let mut nid = self.data(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        // SAFETY: `nid` is fully initialised with a correct cbSize and our own window.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) }.as_bool();
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `nid` is fully initialised with a correct cbSize and our own window.
        let versioned = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &raw const nid) }.as_bool();
        if added && versioned {
            tracing::info!("tray icon added");
        } else {
            tracing::warn!(
                added,
                versioned,
                "tray icon could not be added (Explorer not ready?)"
            );
        }
        added
    }

    /// Re-adds the icon after Explorer restarted. Deleting first makes this idempotent, which also
    /// lets a test simulate the broadcast while the icon still exists.
    pub fn recreate(&self) -> bool {
        self.remove();
        self.add()
    }

    pub fn remove(&self) {
        let nid = self.data(NOTIFY_ICON_DATA_FLAGS(0));
        // SAFETY: `nid` is fully initialised with a correct cbSize and our own window.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const nid) };
    }

    pub fn update(&mut self, state: TrayState, tip: &str) {
        if self.state == state && self.tip == tip {
            return;
        }
        self.state = state;
        tip.clone_into(&mut self.tip);
        tracing::info!(?state, tip = tip.replace('\n', " | "), "tray icon updated");
        self.refresh();
    }

    /// Sends the icon and tooltip to the shell again. If the shell does not know the icon any
    /// more (it restarted and the `TaskbarCreated` broadcast did not reach us, or the icon could
    /// not be added at start-up because the task bar was not there yet), it is added again.
    /// Also called after a display change.
    pub fn refresh(&self) {
        let nid = self.data(NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        // SAFETY: `nid` is fully initialised with a correct cbSize and our own window.
        let modified = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const nid) }.as_bool();
        if !modified {
            tracing::warn!("tray icon was gone; adding it again");
            self.add();
        }
    }

    /// Shows a balloon/notification. Secondary channel only: Windows hides these during
    /// full-screen games, so the icon and tooltip carry the state too.
    pub fn notify(&self, title: &str, text: &str) {
        let mut nid = self.data(NIF_INFO);
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        nid.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
        // SAFETY: `nid` is fully initialised with a correct cbSize and our own window.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const nid) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_is_truncated_and_terminated() {
        let mut buf = [0xFFFFu16; 8];
        copy_wide(&mut buf, "abcdefghijkl");
        assert_eq!(String::from_utf16_lossy(&buf[..7]), "abcdefg");
        assert_eq!(buf[7], 0);
        // An emoji is a surrogate pair; cutting between halves must drop the lone high half.
        let mut buf = [0xFFFFu16; 3];
        copy_wide(&mut buf, "a\u{1F600}");
        assert_eq!(buf, [u16::from(b'a'), 0, 0]);
    }
}
