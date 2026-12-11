//! Record and Clip: tray application, hotkeys, settings and pipeline wiring.
//!
//! One executable, two modes:
//! - default: background process (Win32 message loop, tray, hotkeys, engine), no GUI toolkit;
//! - `--settings`: short-lived settings window process (eframe/egui).
//!
//! `--quit` asks a running background process to exit.
//!
//! `--headless` runs the real engine without tray, hotkeys or settings file, driven by a script
//! or standard input (see [`headless`]). It exists for measurements and fault injection.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod background;
mod config;
mod crash;
mod engine;
mod feedback;
mod headless;
mod hotkey;
mod icon_art;
mod ipc;
mod logging;
mod notice;
mod paths;
mod settings;
mod sound;

use anyhow::Context as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Background,
    Settings,
    Quit,
    Headless,
}

fn parse_mode(args: impl IntoIterator<Item = String>) -> Mode {
    let mut mode = Mode::Background;
    for arg in args {
        match arg.as_str() {
            "--settings" => mode = Mode::Settings,
            "--quit" => mode = Mode::Quit,
            "--headless" => mode = Mode::Headless,
            _ => {}
        }
    }
    mode
}

fn main() -> anyhow::Result<()> {
    let mode = parse_mode(std::env::args().skip(1));
    if mode == Mode::Headless {
        // Logs next to its output, not in the user's log folder.
        return headless::run(std::env::args().skip(1));
    }
    let log_name = match mode {
        Mode::Background | Mode::Headless => "background",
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
        Mode::Headless => Ok(()), // returned above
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
        assert_eq!(m(&["--headless", "--out", "x"]), Mode::Headless);
    }
}
