//! Win32 helpers for the settings process: its own window handle, the folder picker, the
//! hotkey availability probe and starting the editor.
#![expect(
    unsafe_code,
    reason = "COM file dialog, RegisterHotKey and AllowSetForegroundWindow FFI"
)]

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_HOTKEY_ALREADY_REGISTERED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows::core::HSTRING;

use crate::hotkey::Hotkey;
use crate::ipc;

/// Our own settings window: the owner of the modal folder dialog and the window whose key
/// messages the hotkey capture reads. `None` until the toolkit has created it.
pub fn own_window() -> Option<HWND> {
    // By title and checked against this process: a window with our title that belongs to
    // another process is not ours to touch.
    ipc::settings_window_of(std::process::id())
}

/// Starts an empty RadREC Editor in its own process (it shows its Open button). The editor
/// runs on its own: closing the settings window leaves it open.
pub fn open_editor() -> anyhow::Result<()> {
    open_tool("--edit")
}

/// Starts an empty RadREC Compressor in its own process, like [`open_editor`].
pub fn open_compressor() -> anyhow::Result<()> {
    open_tool("--compress")
}

fn open_tool(mode: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    // SAFETY: AllowSetForegroundWindow takes only a process id (here "any", u32::MAX); it passes
    // our foreground right to the process started below so its window comes to the front.
    let _ = unsafe { AllowSetForegroundWindow(u32::MAX) };
    let child = std::process::Command::new(exe).arg(mode).spawn()?;
    tracing::info!(pid = child.id(), mode, "tool process started from settings");
    Ok(())
}

/// Shows the system folder picker. `Ok(None)` if the user cancelled.
pub fn pick_folder(start: &Path) -> anyhow::Result<Option<PathBuf>> {
    // SAFETY: COM calls on the UI thread. winit already initialised OLE (STA) on this thread, so
    // CoInitializeEx returns S_FALSE or RPC_E_CHANGED_MODE, both fine to ignore. All interfaces
    // are released by the `windows` smart pointers; the returned path buffer is freed below.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(&HSTRING::from("Choose the output folder"))?;
        if start.is_dir()
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(start.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&item);
        }
        if let Err(e) = dialog.Show(own_window()) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(e.into());
        }
        let item = dialog.GetResult()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = pwstr.to_string();
        CoTaskMemFree(Some(pwstr.0.cast_const().cast()));
        Ok(Some(PathBuf::from(text?)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Free,
    TakenByAnotherProgram,
    Unknown,
}

/// Tries to register the combination for a moment to see whether another program owns it.
/// Only meaningful while the background process has its own hotkeys suspended.
pub fn probe_hotkey(hotkey: Hotkey) -> Availability {
    const PROBE_ID: i32 = 0x7F00;
    let modifiers = HOT_KEY_MODIFIERS(hotkey.modifiers.win32_bits()) | MOD_NOREPEAT;
    // SAFETY: thread-level registration (no window) that is removed immediately below.
    match unsafe { RegisterHotKey(None, PROBE_ID, modifiers, u32::from(hotkey.key.vk())) } {
        Ok(()) => {
            // SAFETY: removes the registration made just above on this thread.
            let _ = unsafe { UnregisterHotKey(None, PROBE_ID) };
            Availability::Free
        }
        Err(e) if e.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() => {
            Availability::TakenByAnotherProgram
        }
        Err(e) => {
            tracing::warn!(error = %e, %hotkey, "hotkey probe failed");
            Availability::Unknown
        }
    }
}
