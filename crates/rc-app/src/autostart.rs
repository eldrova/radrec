//! Start with Windows: one value in the per-user Run key. It needs no rights and nothing else is
//! ever installed (no scheduled task, no service).
//!
//! The value is brought in line with the setting and with where the executable is now, both when
//! the background process starts and when the settings window saves, so it cannot keep pointing
//! at an old location or disagree with the setting.
#![expect(unsafe_code, reason = "registry FFI")]

use std::path::Path;

use crate::config::Config;
use anyhow::Context as _;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::HSTRING;

/// A value under `HKEY_CURRENT_USER`.
#[derive(Debug, Clone, Copy)]
pub struct Location {
    pub key: &'static str,
    pub value: &'static str,
}

/// Where Windows looks for programs to start at log-on.
pub const RUN: Location = Location {
    key: r"Software\Microsoft\Windows\CurrentVersion\Run",
    value: "Record and Clip",
};

/// The command line stored for autostart.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Reads the value, if present.
fn read(at: Location) -> anyhow::Result<Option<String>> {
    let mut buf = vec![0u16; 1024];
    let mut bytes = u32::try_from(buf.len() * 2)?;
    // SAFETY: `buf` is writable for `bytes` bytes; RegGetValueW writes at most that many and
    // updates `bytes` with the number written. RRF_RT_REG_SZ guarantees NUL termination.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(at.key),
            &HSTRING::from(at.value),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut bytes),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    anyhow::ensure!(status == ERROR_SUCCESS, "RegGetValueW failed: {status:?}");
    let chars = usize::try_from(bytes)? / 2;
    let text = buf
        .get(..chars)
        .context("registry returned more data than the buffer")?;
    Ok(Some(
        String::from_utf16_lossy(text)
            .trim_end_matches('\0')
            .to_owned(),
    ))
}

fn write(at: Location, command: &str) -> anyhow::Result<()> {
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer of exactly the byte length passed, valid
    // for the call; the key and value names are NUL-terminated HSTRINGs that outlive it.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(at.key),
            &HSTRING::from(at.value),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            u32::try_from(wide.len() * 2)?,
        )
    };
    anyhow::ensure!(
        status == ERROR_SUCCESS,
        "RegSetKeyValueW failed: {status:?}"
    );
    Ok(())
}

fn delete(at: Location) -> anyhow::Result<()> {
    // SAFETY: the key and value names are NUL-terminated HSTRINGs that outlive the call, which
    // takes no other pointers.
    let status = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(at.key),
            &HSTRING::from(at.value),
        )
    };
    anyhow::ensure!(
        status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND,
        "RegDeleteKeyValueW failed: {status:?}"
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKey {
    Present,
    Absent,
}

/// What the Run value should be for a configuration.
pub fn desired_run_key(config: &Config) -> RunKey {
    if config.start_with_windows {
        RunKey::Present
    } else {
        RunKey::Absent
    }
}

/// Makes the value at `at` match `desired` and `exe`, writing only when it differs.
fn sync_at(at: Location, desired: RunKey, exe: &Path) -> anyhow::Result<()> {
    let current = read(at)?;
    match desired {
        RunKey::Present => {
            let command = run_command(exe);
            if current.as_deref() != Some(command.as_str()) {
                write(at, &command)?;
                tracing::info!(%command, was = ?current, "autostart Run value written");
            }
        }
        RunKey::Absent => {
            if current.is_some() {
                delete(at)?;
                tracing::info!("autostart Run value removed");
            }
        }
    }
    Ok(())
}

/// Makes the Run value match the configuration and the location of this executable. Does
/// nothing while test data is in use (`RC_DATA_DIR`, see [`crate::paths::test_data_dir`]), so a
/// test never registers itself to start with Windows.
pub fn sync(config: &Config, exe: &Path) -> anyhow::Result<()> {
    if crate::paths::test_data_dir().is_some() {
        tracing::warn!("RC_DATA_DIR is set: autostart is left as it is");
        return Ok(());
    }
    sync_at(RUN, desired_run_key(config), exe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows::Win32::System::Registry::RegDeleteTreeW;

    /// A key of its own, so the test never touches the real Run key.
    const TEST: Location = Location {
        key: r"Software\RecordAndClip.Test\Run",
        value: "Record and Clip",
    };

    struct RemoveTestKey;

    impl Drop for RemoveTestKey {
        fn drop(&mut self) {
            // SAFETY: both names are NUL-terminated HSTRINGs that outlive the calls.
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(TEST.key));
                let _ = RegDeleteTreeW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(r"Software\RecordAndClip.Test"),
                );
            }
        }
    }

    #[test]
    fn run_command_is_quoted() {
        let exe = PathBuf::from(r"C:\Program Files\Record and Clip\RecordAndClip.exe");
        assert_eq!(
            run_command(&exe),
            r#""C:\Program Files\Record and Clip\RecordAndClip.exe""#
        );
    }

    #[test]
    fn run_key_follows_the_setting() {
        let mut c = Config::with_defaults(PathBuf::from(r"C:\V"));
        c.start_with_windows = true;
        assert_eq!(desired_run_key(&c), RunKey::Present);
        c.start_with_windows = false;
        assert_eq!(desired_run_key(&c), RunKey::Absent);
    }

    #[test]
    fn the_value_follows_the_setting_and_the_executable() {
        let _cleanup = RemoveTestKey;
        let old = PathBuf::from(r"C:\Old place\RecordAndClip.exe");
        let new = PathBuf::from(r"D:\New place\RecordAndClip.exe");
        assert_eq!(read(TEST).unwrap(), None);

        // Absent and wanted: written.
        sync_at(TEST, RunKey::Present, &old).unwrap();
        assert_eq!(read(TEST).unwrap(), Some(run_command(&old)));
        // The executable moved: the value follows.
        sync_at(TEST, RunKey::Present, &new).unwrap();
        assert_eq!(read(TEST).unwrap(), Some(run_command(&new)));
        // Present but not wanted: removed; removing again is not an error.
        sync_at(TEST, RunKey::Absent, &new).unwrap();
        assert_eq!(read(TEST).unwrap(), None);
        sync_at(TEST, RunKey::Absent, &new).unwrap();
    }
}
