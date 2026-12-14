//! How each mode starts, and the one message box for a start that failed.
//!
//! The single-instance check comes before the log file is opened: a second launch only passes
//! its request on to the instance that is already running and must not write to, or rotate, that
//! instance's log.
#![expect(unsafe_code, reason = "MessageBoxW FFI")]

use std::path::Path;

use anyhow::Context as _;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
use windows::core::HSTRING;

use crate::ipc::{self, Command, Instance};
use crate::{logging, paths};

/// Logging is best effort: the application must still run without a writable log folder.
fn init_logging(name: &str) {
    let _ = paths::log_dir().and_then(|dir| logging::init(&dir, name));
}

pub fn background() -> anyhow::Result<()> {
    let Some(_instance) = ipc::acquire(Instance::Background)? else {
        // Already running: a second start means "show me the settings".
        ipc::send(Command::OpenSettings)?;
        return Ok(());
    };
    init_logging("background");
    let exe = std::env::current_exe().context("locating own executable")?;
    crate::background::run(exe)
}

pub fn settings() -> anyhow::Result<()> {
    let Some(_instance) = ipc::acquire(Instance::Settings)? else {
        ipc::focus_settings_window();
        return Ok(());
    };
    init_logging("settings");
    crate::settings::run()
}

/// The first-start window. It runs in the settings process's place (same lock), so the settings
/// window cannot open beside it; a click on the tray icon brings it to the front instead.
pub fn welcome() -> anyhow::Result<()> {
    let Some(_instance) = ipc::acquire(Instance::Settings)? else {
        ipc::focus_settings_window();
        return Ok(());
    };
    init_logging("settings");
    crate::settings::welcome::run()
}

/// No single-instance lock: several editors may be open at once, and none of them touches the
/// recorder's state.
pub fn editor(open: crate::editor::Open) -> anyhow::Result<()> {
    init_logging("editor");
    crate::editor::run(open)
}

/// Like the editor: no single-instance lock, nothing shared with the recorder.
pub fn compressor(open: crate::compress::Open) -> anyhow::Result<()> {
    init_logging("compressor");
    crate::compress::run(open)
}

pub fn quit() -> anyhow::Result<()> {
    init_logging("control");
    crate::background::request_quit()
}

fn fatal_error_text(error: &anyhow::Error, log_dir: Option<&Path>) -> String {
    let mut text = format!("{} could not start.\n\n{error:#}", paths::PRODUCT_NAME);
    if let Some(dir) = log_dir {
        text.push_str("\n\nDetails are in the log folder:\n");
        text.push_str(&dir.display().to_string());
    }
    text
}

/// Tells the user that the application could not start. Without this a failed start is
/// invisible: there is no console and the tray icon never appears.
pub fn show_fatal_error(error: &anyhow::Error) {
    if paths::test_data_dir().is_some() {
        // A test run must not put a dialog on the monitor the user is working on.
        tracing::warn!("RC_DATA_DIR is set: the start-up error dialog is not shown");
        return;
    }
    let text = fatal_error_text(error, paths::log_dir().ok().as_deref());
    // SAFETY: both strings are NUL-terminated HSTRINGs that outlive the call; there is no owner
    // window. The call returns when the user closes the box.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(paths::PRODUCT_NAME),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_text_names_the_cause_and_the_log_folder() {
        let error = anyhow::anyhow!("AMF could not be loaded").context("starting engine");
        let text = fatal_error_text(&error, Some(Path::new(r"C:\Logs\RadREC")));
        assert!(text.starts_with("RadREC could not start."));
        assert!(text.contains("starting engine: AMF could not be loaded"));
        assert!(text.ends_with(r"C:\Logs\RadREC"));
        assert!(!fatal_error_text(&error, None).contains("log folder"));
    }
}
