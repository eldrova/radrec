//! Record and Clip: tray application, hotkeys, settings and pipeline wiring.
//!
//! One executable, two modes:
//! - default: background process (Win32 message loop, tray, hotkeys, engine), no GUI toolkit;
//! - `--settings`: short-lived settings window process (eframe/egui).
//!
//! `--quit` asks a running background process to exit.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod background;
mod config;
mod engine;
mod hotkey;
mod icon_art;
mod ipc;
mod logging;
mod paths;
mod running_programs;
mod settings;
mod sound;

use anyhow::Context as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Background,
    Settings,
    Quit,
}

fn parse_mode(args: impl IntoIterator<Item = String>) -> Mode {
    let mut mode = Mode::Background;
    for arg in args {
        match arg.as_str() {
            "--settings" => mode = Mode::Settings,
            "--quit" => mode = Mode::Quit,
            _ => {}
        }
    }
    mode
}

fn main() -> anyhow::Result<()> {
    let mode = parse_mode(std::env::args().skip(1));
    let log_name = match mode {
        Mode::Background => "background",
        Mode::Settings => "settings",
        Mode::Quit => "control",
    };
    // Logging is best effort: the application must still run without a writable log folder.
    let _ = paths::log_dir().and_then(|dir| logging::init(&dir, log_name));

    let result = match mode {
        Mode::Background => {
            let exe = std::env::current_exe().context("locating own executable")?;
            background::run(exe)
        }
        Mode::Settings => settings::run(),
        Mode::Quit => background::request_quit(),
    };
    if let Err(e) = &result {
        tracing::error!(error = format!("{e:#}"), ?mode, "fatal error");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        let m = |a: &[&str]| parse_mode(a.iter().map(ToString::to_string));
        assert_eq!(m(&[]), Mode::Background);
        assert_eq!(m(&["--settings"]), Mode::Settings);
        assert_eq!(m(&["--quit"]), Mode::Quit);
    }
}
