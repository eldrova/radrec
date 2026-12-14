//! Win32 helpers for the editor process: its priority, the file picker, "Show in folder",
//! opening a file in the player and finding the newest clip.
#![expect(
    unsafe_code,
    reason = "COM file dialog, shell and process priority FFI"
)]

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
};
use windows::Win32::UI::Shell::Common::{COMDLG_FILTERSPEC, ITEMIDLIST};
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SHOpenFolderAndSelectItems, SHParseDisplayName, SIGDN_FILESYSPATH,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

/// The editor yields to everything else on the machine, the game and the recorder first.
pub fn lower_priority() {
    // SAFETY: changes the priority class of our own process through its pseudo handle.
    let lowered = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
    if let Err(error) = lowered {
        tracing::warn!(%error, "process priority not lowered");
    }
}

/// Shows the system file picker for an .mp4, starting in `start`. `Ok(None)` if cancelled.
pub fn pick_video(
    owner: Option<HWND>,
    start: &Path,
    title: &str,
) -> anyhow::Result<Option<PathBuf>> {
    // SAFETY: COM calls on the UI thread, which winit initialised for OLE (STA), so
    // CoInitializeEx returns S_FALSE or RPC_E_CHANGED_MODE, both fine to ignore. Interfaces are
    // released by the `windows` smart pointers; the returned path buffer is freed below. The
    // filter strings are static.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("MP4 video (*.mp4)"),
            pszSpec: w!("*.mp4"),
        }])?;
        if start.is_dir()
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(start.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&item);
        }
        if let Err(e) = dialog.Show(owner) {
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

/// Opens Explorer on the file's folder with the file selected.
pub fn show_in_folder(file: &Path) {
    on_shell_thread(file, "show in folder", reveal);
}

/// Opens the file in its default program (the media player).
pub fn open_in_player(file: &Path) {
    on_shell_thread(file, "open in player", |file| {
        // SAFETY: plain call; the strings are NUL-terminated and live through it.
        let result = unsafe {
            let name = HSTRING::from(file.as_os_str());
            ShellExecuteW(None, w!("open"), &name, None, None, SW_SHOWNORMAL)
        };
        // Not a real handle: values up to 32 are error codes.
        anyhow::ensure!(result.0.addr() > 32, "error {}", result.0.addr());
        Ok(())
    });
}

/// Runs a shell call on a short-lived thread with COM (the shell can be slow) and returns at
/// once; a failure is only logged.
fn on_shell_thread(file: &Path, what: &'static str, call: fn(&Path) -> anyhow::Result<()>) {
    let file = file.to_owned();
    let spawned = std::thread::Builder::new()
        .name("rc-editor-shell".into())
        .spawn(move || {
            // SAFETY: COM is initialised for this new thread and uninitialised at its end.
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
            if let Err(error) = call(&file) {
                tracing::warn!(%error, file = %file.display(), "{what} failed");
            }
            if com {
                // SAFETY: pairs with the successful CoInitializeEx above, on the same thread.
                unsafe { CoUninitialize() };
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "{what}: thread not started");
    }
}

fn reveal(file: &Path) -> anyhow::Result<()> {
    // SAFETY: called on a thread with COM. The item list from SHParseDisplayName is ours and
    // freed with CoTaskMemFree after use.
    unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let result = SHParseDisplayName(
            &HSTRING::from(file.as_os_str()),
            None,
            &raw mut pidl,
            0,
            None,
        )
        .and_then(|()| SHOpenFolderAndSelectItems(pidl, None, 0));
        if !pidl.is_null() {
            CoTaskMemFree(Some(pidl.cast_const().cast()));
        }
        Ok(result?)
    }
}

/// The most recently written .mp4 in `dir` or one folder below it (`Clips\<game>\`), of the
/// files `wanted` accepts.
pub fn newest_video_where(dir: &Path, wanted: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let mut consider = |path: PathBuf, modified: SystemTime| {
        if best.as_ref().is_none_or(|(t, _)| modified > *t) {
            best = Some((modified, path));
        }
    };
    let mut folders = vec![dir.to_owned()];
    if let Ok(entries) = std::fs::read_dir(dir) {
        folders.extend(
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path()),
        );
    }
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_mp4 = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
            if !is_mp4 || !wanted(&path) {
                continue;
            }
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
                && let Ok(modified) = meta.modified()
            {
                consider(path, modified);
            }
        }
    }
    best.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_video_is_found_one_folder_deep() {
        let newest_video = |dir: &Path| newest_video_where(dir, |_| true);
        let dir = std::env::temp_dir().join(format!("rc-editor-newest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Game")).unwrap();
        assert_eq!(newest_video(&dir), None);
        std::fs::write(dir.join("old.mp4"), b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(dir.join("Game").join("new.MP4"), b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(dir.join("Game").join("newest.txt"), b"x").unwrap();
        assert_eq!(newest_video(&dir), Some(dir.join("Game").join("new.MP4")));
        assert_eq!(newest_video(&dir.join("missing")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
