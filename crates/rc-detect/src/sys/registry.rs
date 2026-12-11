//! Minimal read-only registry access.

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::core::{HSTRING, PWSTR};

/// Registry root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hive {
    CurrentUser,
    LocalMachine,
}

impl Hive {
    fn key(self) -> HKEY {
        match self {
            Hive::CurrentUser => HKEY_CURRENT_USER,
            Hive::LocalMachine => HKEY_LOCAL_MACHINE,
        }
    }
}

/// A string value (`REG_SZ` or `REG_EXPAND_SZ`, expanded), or `None` when
/// the key or value is missing or has another type.
pub(crate) fn read_string(hive: Hive, subkey: &str, value: &str) -> Option<String> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut bytes = 0u32;
    // SAFETY: both strings are valid NUL-terminated HSTRINGs that outlive the
    // call; a null data pointer with a valid size pointer asks for the size.
    let status = unsafe {
        RegGetValueW(
            hive.key(),
            &subkey,
            &value,
            flags,
            None,
            None,
            Some(&raw mut bytes),
        )
    };
    if status != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut buffer = vec![0u16; usize::try_from(bytes).ok()?.div_ceil(2) + 1];
    let mut size = u32::try_from(buffer.len() * 2).ok()?;
    // SAFETY: `buffer` holds `size` bytes and is writable for the call.
    let status = unsafe {
        RegGetValueW(
            hive.key(),
            &subkey,
            &value,
            flags,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(buffer.get(..end)?))
}

/// Owned registry key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by RegOpenKeyExW and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// Names of the direct subkeys of a key (empty when it does not exist).
pub(crate) fn subkey_names(hive: Hive, subkey: &str) -> Vec<String> {
    let mut raw = HKEY::default();
    let path = HSTRING::from(subkey);
    // SAFETY: `path` is a valid NUL-terminated string and `raw` a valid out
    // pointer for the duration of the call.
    let status = unsafe {
        RegOpenKeyExW(
            hive.key(),
            &path,
            None,
            KEY_READ | KEY_WOW64_64KEY,
            &raw mut raw,
        )
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let key = Key(raw);
    let mut names = Vec::new();
    let mut buffer = [0u16; 256];
    for index in 0u32.. {
        let mut len = u32::try_from(buffer.len()).unwrap_or(0);
        // SAFETY: `buffer` is writable for `len` UTF-16 units; the other
        // optional outputs are not requested.
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(PWSTR(buffer.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        let len = usize::try_from(len).unwrap_or(0);
        if let Some(name) = buffer.get(..len) {
            names.push(String::from_utf16_lossy(name));
        }
    }
    names
}
