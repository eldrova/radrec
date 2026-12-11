//! List of running programs for "add from running programs" in the settings window.
//!
//! Stand-in until the detection crate provides its own list (which can rank likely games first).
//! For now: unique executable names from a process snapshot, minus obvious system processes.
#![expect(unsafe_code, reason = "ToolHelp snapshot FFI")]

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

const SYSTEM: &[&str] = &[
    "system",
    "registry",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "svchost.exe",
    "fontdrvhost.exe",
    "dwm.exe",
    "explorer.exe",
    "conhost.exe",
    "dllhost.exe",
    "sihost.exe",
    "taskhostw.exe",
    "runtimebroker.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "textinputhost.exe",
    "ctfmon.exe",
    "audiodg.exe",
    "spoolsv.exe",
    "wudfhost.exe",
    "memory compression",
    "recordandclip.exe",
];

/// Executable names (lower case, sorted, unique) of running processes.
pub fn running_programs() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: snapshot handle is closed below; PROCESSENTRY32W has its dwSize set before use as
    // the API requires.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return names;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0),
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &raw mut entry).is_ok();
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(entry.szExeFile.get(..len).unwrap_or_default())
                .to_lowercase();
            if name.ends_with(".exe") && !SYSTEM.contains(&name.as_str()) {
                names.push(name);
            }
            more = Process32NextW(snapshot, &raw mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    names.sort();
    names.dedup();
    names
}
