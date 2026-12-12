//! Well-known locations: config, logs, default output and screenshots folders.
#![expect(unsafe_code, reason = "SHGetKnownFolderPath FFI")]

use std::path::PathBuf;

use anyhow::Context as _;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Pictures, FOLDERID_RoamingAppData, FOLDERID_Videos,
    KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;

pub const APP_DIR: &str = "RadREC";
pub const PRODUCT_NAME: &str = "RadREC";
/// The default screenshots folder's name, inside the Pictures library.
pub const SCREENSHOTS_DIR: &str = "RadREC Screenshots";

fn known_folder(id: &GUID) -> anyhow::Result<PathBuf> {
    // SAFETY: `id` is a valid KNOWNFOLDERID; no token (current user). On success the returned
    // buffer is a NUL-terminated wide string that we own and must free with CoTaskMemFree, which
    // happens below after copying it.
    let pwstr = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .context("SHGetKnownFolderPath")?;
    // SAFETY: `pwstr` is a valid NUL-terminated string returned by the shell (see above).
    let text = unsafe { pwstr.to_string() };
    // SAFETY: the buffer was allocated by the shell with CoTaskMemAlloc and is not used afterwards.
    unsafe { CoTaskMemFree(Some(pwstr.0.cast_const().cast())) };
    Ok(PathBuf::from(
        text.context("known folder path is not valid UTF-16")?,
    ))
}

/// `RC_DATA_DIR` (only in a `diagnostics` build): when set, the settings file, the logs and the
/// default output folder live in that folder instead of the user's profile, and autostart is
/// left alone. For tests of the real application that must not touch the user's settings or
/// Videos library.
pub fn test_data_dir() -> Option<PathBuf> {
    #[cfg(feature = "diagnostics")]
    {
        std::env::var_os("RC_DATA_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        None
    }
}

/// `%APPDATA%\RadREC\config.toml`
pub fn config_file() -> anyhow::Result<PathBuf> {
    if let Some(dir) = test_data_dir() {
        return Ok(dir.join("config.toml"));
    }
    Ok(known_folder(&FOLDERID_RoamingAppData)?
        .join(APP_DIR)
        .join("config.toml"))
}

/// `%LOCALAPPDATA%\RadREC\logs`
pub fn log_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = test_data_dir() {
        return Ok(dir.join("logs"));
    }
    Ok(known_folder(&FOLDERID_LocalAppData)?
        .join(APP_DIR)
        .join("logs"))
}

/// `<Videos library>\RadREC`
pub fn default_output_folder() -> anyhow::Result<PathBuf> {
    if let Some(dir) = test_data_dir() {
        return Ok(dir.join("output"));
    }
    Ok(known_folder(&FOLDERID_Videos)?.join(PRODUCT_NAME))
}

/// `<Pictures library>\RadREC Screenshots`
pub fn default_screenshots_folder() -> anyhow::Result<PathBuf> {
    if let Some(dir) = test_data_dir() {
        return Ok(dir.join("screenshots"));
    }
    Ok(known_folder(&FOLDERID_Pictures)?.join(SCREENSHOTS_DIR))
}

/// The folders a fresh configuration starts with.
pub fn default_folders() -> anyhow::Result<crate::config::DefaultFolders> {
    Ok(crate::config::DefaultFolders {
        output: default_output_folder()?,
        screenshots: default_screenshots_folder()?,
    })
}
