//! RadREC: tray application, hotkeys, settings and pipeline wiring.
//!
//! One executable, two modes:
//! - default: background process (Win32 message loop, tray, hotkeys, engine), no GUI toolkit;
//! - `--settings`: short-lived settings window process (eframe/egui);
//! - `--welcome`: the same process showing the first-start window instead (the background process
//!   opens it once, when there is no settings file yet);
//! - `--edit [<file> | --latest-clip]`: short-lived trim editor process (eframe/egui), any
//!   number at once;
//! - `--compress [<file> | --latest-clip]`: short-lived compressor process (eframe/egui), any
//!   number at once.
//!
//! `--quit` asks a running background process to exit.
//!
//! In a build with the `diagnostics` feature, `--headless` runs the real engine without tray,
//! hotkeys or settings file, driven by a script or standard input (see `headless.rs`). It
//! exists for measurements and fault injection and is not part of the build the user runs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod background;
mod compress;
mod config;
mod crash;
mod editor;
mod engine;
mod feedback;
mod file_name;
#[cfg(feature = "diagnostics")]
mod headless;
mod hotkey;
mod icon_art;
mod ipc;
mod logging;
mod notice;
mod paths;
mod settings;
mod sound;
mod startup;

/// `variable=X,Y` (read only in a `diagnostics` build) is where a window's top-left corner goes
/// (desktop pixels). Only for tests, which must keep their windows off the monitor the user is
/// working on.
fn test_position<T: std::str::FromStr>(variable: &str) -> Option<(T, T)> {
    #[cfg(feature = "diagnostics")]
    {
        let text = std::env::var(variable).ok()?;
        let (x, y) = text.split_once(',')?;
        Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = variable;
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Background,
    Settings,
    Welcome,
    Edit,
    Compress,
    Quit,
    #[cfg(feature = "diagnostics")]
    Headless,
}

fn parse_mode(args: impl IntoIterator<Item = String>) -> Mode {
    let mut mode = Mode::Background;
    for arg in args {
        match arg.as_str() {
            "--settings" => mode = Mode::Settings,
            "--welcome" => mode = Mode::Welcome,
            // What follows `--edit` is the editor's (a file name could look like a switch).
            "--edit" => return Mode::Edit,
            // Likewise for the compressor.
            "--compress" => return Mode::Compress,
            "--quit" => mode = Mode::Quit,
            #[cfg(feature = "diagnostics")]
            "--headless" => mode = Mode::Headless,
            _ => {}
        }
    }
    mode
}

fn main() -> anyhow::Result<()> {
    let mode = parse_mode(std::env::args().skip(1));
    #[cfg(feature = "diagnostics")]
    if mode == Mode::Headless {
        // Logs next to its output, not in the user's log folder.
        return headless::run(std::env::args().skip(1));
    }
    let result = match mode {
        Mode::Background => startup::background(),
        Mode::Settings => startup::settings(),
        Mode::Welcome => startup::welcome(),
        Mode::Edit => startup::editor(editor::parse_args(std::env::args().skip(1))),
        Mode::Compress => startup::compressor(compress::parse_args(std::env::args().skip(1))),
        Mode::Quit => startup::quit(),
        #[cfg(feature = "diagnostics")]
        Mode::Headless => Ok(()), // returned above
    };
    if let Err(e) = &result {
        tracing::error!(error = format!("{e:#}"), ?mode, "fatal error");
        if matches!(
            mode,
            Mode::Background | Mode::Settings | Mode::Welcome | Mode::Edit | Mode::Compress
        ) {
            startup::show_fatal_error(e);
        }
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
        assert_eq!(m(&["--welcome"]), Mode::Welcome);
        assert_eq!(m(&["--quit"]), Mode::Quit);
        assert_eq!(m(&["--edit"]), Mode::Edit);
        assert_eq!(m(&["--edit", "--quit"]), Mode::Edit);
        assert_eq!(m(&["--compress", "--quit"]), Mode::Compress);
        #[cfg(feature = "diagnostics")]
        assert_eq!(m(&["--headless", "--out", "x"]), Mode::Headless);
        // The build the user runs has no headless mode: the switch means nothing there.
        #[cfg(not(feature = "diagnostics"))]
        assert_eq!(m(&["--headless", "--out", "x"]), Mode::Background);
    }
}
