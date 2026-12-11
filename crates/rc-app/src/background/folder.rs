//! "Open the recordings folder", done so that it can only ever open a folder.
//!
//! The folder is a string from the settings file. Handing it to the shell's "open" verb would
//! run whatever it names (a program, a script, a shortcut). Instead Explorer itself, taken from
//! the Windows directory, is started with the path as its argument, and only after checking that
//! the path is an existing directory.
//!
//! All of it runs on a short-lived thread: touching the folder can take long (a sleeping disk, an
//! unreachable network share) and the message loop must not wait for that.
#![expect(unsafe_code, reason = "GetSystemWindowsDirectoryW FFI")]

use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

/// `<Windows directory>\explorer.exe`, without consulting `PATH` or the environment.
fn explorer() -> anyhow::Result<PathBuf> {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` is a live, writable buffer whose length the slice carries; the function
    // writes at most that many characters and returns how many it wrote.
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) };
    let dir = buf
        .get(..usize::try_from(len)?)
        .filter(|d| !d.is_empty())
        .context("GetSystemWindowsDirectoryW failed")?;
    Ok(PathBuf::from(String::from_utf16(dir)?).join("explorer.exe"))
}

/// Whether `folder` may be handed to Explorer: a full path to something that is a directory.
fn is_openable(folder: &Path) -> bool {
    folder.is_absolute() && folder.is_dir()
}

fn open_now(folder: &Path) -> anyhow::Result<()> {
    // The folder normally exists; right after a first start it may not, and creating the
    // configured recordings folder is harmless.
    if let Err(error) = std::fs::create_dir_all(folder) {
        tracing::warn!(folder = %folder.display(), %error, "cannot create output folder");
    }
    anyhow::ensure!(
        is_openable(folder),
        "{} is not an existing folder",
        folder.display()
    );
    // Quoted by hand: Explorer splits its command line at commas unless the path is quoted. A
    // Windows path cannot contain a quote, so the quoting cannot be broken out of.
    std::process::Command::new(explorer()?)
        .raw_arg(format!("\"{}\"", folder.display()))
        .spawn()
        .context("starting explorer.exe")?;
    Ok(())
}

/// Opens `folder` in Explorer from a worker thread and returns at once. `on_failure` is called
/// on that thread if the folder could not be opened.
pub fn open(folder: PathBuf, on_failure: impl FnOnce() + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("rc-open-folder".into())
        .spawn(move || {
            if let Err(error) = open_now(&folder) {
                tracing::error!(error = format!("{error:#}"), "opening output folder failed");
                on_failure();
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "folder thread could not be started");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_comes_from_the_windows_directory() {
        let path = explorer().unwrap();
        assert!(path.is_absolute());
        assert!(path.ends_with("explorer.exe"));
        assert!(path.is_file(), "{}", path.display());
    }

    #[test]
    fn only_an_existing_directory_is_opened() {
        let dir = std::env::temp_dir().join(format!("rc-app-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("program.cmd");
        std::fs::write(&file, b"@echo off\r\n").unwrap();

        assert!(is_openable(&dir));
        assert!(!is_openable(&file), "a file must never be opened");
        assert!(!is_openable(&dir.join("missing")));
        assert!(!is_openable(Path::new("relative")));
        assert!(!is_openable(Path::new("calc.exe")));
        // Nothing is created or started for a path that is a file.
        assert!(open_now(&file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
