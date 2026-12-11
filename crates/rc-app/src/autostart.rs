//! Start with Windows: the per-user Run key (normal case) or a scheduled task with highest
//! privileges (opt-in, so hotkeys also work while an elevated game has focus).
//!
//! The Run key needs no rights and is kept in sync by the background process. The task needs an
//! administrator to create or delete, so it is only changed when the user changes the setting in
//! the settings window, through one UAC prompt for `schtasks.exe`.
#![expect(unsafe_code, reason = "registry and ShellExecuteEx FFI")]

use std::os::windows::process::CommandExt as _;
use std::path::Path;

use crate::config::Config;
use anyhow::Context as _;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, w};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE_NAME: &str = "Record and Clip";
pub const TASK_NAME: &str = "Record and Clip";

/// The command line stored for autostart.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Reads the current Run value, if present.
pub fn run_value() -> anyhow::Result<Option<String>> {
    let mut buf = vec![0u16; 1024];
    let mut bytes = u32::try_from(buf.len() * 2)?;
    // SAFETY: `buf` is writable for `bytes` bytes; RegGetValueW writes at most that many and
    // updates `bytes` with the number written. RRF_RT_REG_SZ guarantees NUL termination.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(VALUE_NAME),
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

fn set_run_value(command: &str) -> anyhow::Result<()> {
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer of exactly `len` bytes, valid for the call.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(VALUE_NAME),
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

fn delete_run_value() -> anyhow::Result<()> {
    // SAFETY: plain call with valid NUL-terminated strings.
    let status = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(VALUE_NAME),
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

/// What the Run key should be for a configuration.
pub fn desired_run_key(config: &Config) -> RunKey {
    if config.start_with_windows && !config.start_elevated {
        RunKey::Present
    } else {
        RunKey::Absent
    }
}

/// Makes the Run value match `desired`, writing only when it differs.
pub fn sync_run_key(desired: RunKey, exe: &Path) -> anyhow::Result<()> {
    let current = run_value()?;
    match desired {
        RunKey::Present => {
            let command = run_command(exe);
            if current.as_deref() != Some(command.as_str()) {
                set_run_value(&command)?;
                tracing::info!(%command, "autostart Run value written");
            }
        }
        RunKey::Absent => {
            if current.is_some() {
                delete_run_value()?;
                tracing::info!("autostart Run value removed");
            }
        }
    }
    Ok(())
}

/// Whether the elevated log-on task exists (querying needs no administrator rights).
pub fn elevated_task_exists() -> bool {
    std::process::Command::new("schtasks.exe")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Task Scheduler XML for an at-log-on task that runs `exe` with highest privileges.
///
/// Departures from `schtasks /Create` defaults that matter here: no 72-hour execution time limit,
/// runs on battery, and priority 4 (normal) instead of 7, which would lower the recorder's CPU and
/// I/O priority.
pub fn task_xml(exe: &Path, user: &str) -> String {
    let exe = xml_escape(&exe.display().to_string());
    let user = xml_escape(user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Record and Clip (yönetici olarak)</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{exe}</Command></Exec>
  </Actions>
</Task>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `DOMAIN\user` of the current user, for the task's trigger and principal.
fn current_user() -> anyhow::Result<String> {
    let user = std::env::var("USERNAME").context("USERNAME not set")?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskChange {
    Create,
    Delete,
}

/// Outcome of a change that needs a UAC prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevatedOutcome {
    Done,
    /// The user declined the UAC prompt.
    Declined,
}

/// Creates or deletes the elevated log-on task by running `schtasks.exe` elevated (one UAC prompt).
/// Blocks until `schtasks` finishes.
pub fn change_elevated_task(change: TaskChange, exe: &Path) -> anyhow::Result<ElevatedOutcome> {
    let mut _xml_file = None;
    let params = match change {
        TaskChange::Create => {
            let path =
                std::env::temp_dir().join(format!("RecordAndClip-task-{}.xml", std::process::id()));
            // UTF-16 LE with BOM, matching the XML declaration.
            let mut bytes = vec![0xFF, 0xFE];
            for u in task_xml(exe, &current_user()?).encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
            let params = format!("/Create /F /TN \"{TASK_NAME}\" /XML \"{}\"", path.display());
            _xml_file = Some(TempFile(path));
            params
        }
        TaskChange::Delete => format!("/Delete /F /TN \"{TASK_NAME}\""),
    };
    let params = HSTRING::from(params);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>())?,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: w!("schtasks.exe"),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` is fully initialised with a correct cbSize; the string pointers reference
    // `params` and static literals, which outlive the call.
    if let Err(e) = unsafe { ShellExecuteExW(&raw mut info) } {
        if e.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(ElevatedOutcome::Declined);
        }
        return Err(e).context("ShellExecuteExW(runas schtasks)");
    }
    anyhow::ensure!(!info.hProcess.is_invalid(), "schtasks did not start");
    let mut code = 1u32;
    // SAFETY: `hProcess` is a valid process handle we own (SEE_MASK_NOCLOSEPROCESS); it is
    // waited on, queried, and closed exactly once here.
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        let exit = GetExitCodeProcess(info.hProcess, &raw mut code);
        let _ = CloseHandle(info.hProcess);
        exit.context("GetExitCodeProcess")?;
    }
    anyhow::ensure!(code == 0, "schtasks exited with code {code}");
    tracing::info!(?change, "elevated log-on task changed");
    Ok(ElevatedOutcome::Done)
}

/// Deletes the file when dropped.
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn run_command_is_quoted() {
        let exe = PathBuf::from(r"C:\Program Files\Record and Clip\RecordAndClip.exe");
        assert_eq!(
            run_command(&exe),
            r#""C:\Program Files\Record and Clip\RecordAndClip.exe""#
        );
    }

    #[test]
    fn run_key_follows_settings() {
        let mut c = Config::with_defaults(PathBuf::from(r"C:\V"));
        for (with_windows, elevated, expected) in [
            (true, false, RunKey::Present),
            (true, true, RunKey::Absent),
            (false, false, RunKey::Absent),
            (false, true, RunKey::Absent),
        ] {
            c.start_with_windows = with_windows;
            c.start_elevated = elevated;
            assert_eq!(desired_run_key(&c), expected);
        }
    }

    #[test]
    fn task_xml_has_the_settings_that_matter() {
        let xml = task_xml(Path::new(r"D:\R&C\RecordAndClip.exe"), r"PC\Kullanıcı");
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Priority>4</Priority>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains(r"<Command>D:\R&amp;C\RecordAndClip.exe</Command>"));
        assert_eq!(xml.matches(r"<UserId>PC\Kullanıcı</UserId>").count(), 2);
    }
}
