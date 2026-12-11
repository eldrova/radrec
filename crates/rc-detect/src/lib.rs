//! Detects whether a game is running and which process owns its audio.
//!
//! The recorder records only the game's sound while a game runs and all
//! system sound otherwise, so a wrong answer is audible in every clip. The
//! detector therefore prefers strong evidence and lets the user correct it.
//!
//! # How a process becomes the game
//!
//! A [`Detector`] polls on its own thread (once a second by default) and
//! feeds a pure decision function (`decide`, unit-tested without Win32):
//!
//! 1. The user's never-list vetoes; the always-list wins over everything
//!    else. Then a built-in blocklist (browsers, video players, launchers,
//!    chat, editors, shell) and a helper-name filter (crash reporters,
//!    anti-cheat, launchers, updaters, web views inside game folders) veto.
//! 2. Strong evidence: the executable is inside a store's install folder
//!    (Steam, Battle.net, Epic, GOG, Ubisoft, EA, Riot, Xbox) or in Windows'
//!    known-games list, and it has a main window. Held for
//!    [`HOLD_STRONG`](decide::HOLD_STRONG).
//! 3. Behaviour, for everything else: a window covering its monitor (or
//!    exclusive fullscreen) with mean 3D GPU use of at least
//!    [`GPU_3D_THRESHOLD`](decide::GPU_3D_THRESHOLD) percent over
//!    [`HOLD_BEHAVIOUR`](decide::HOLD_BEHAVIOUR), and no video-decode use.
//! 4. Once chosen, a game stays chosen while it runs (alt-tab and minimise
//!    do not matter). It is replaced only by another process of the same
//!    game taking the foreground (launcher hand-over), or by a different
//!    game holding the foreground for [`SWITCH_HOLD`](decide::SWITCH_HOLD).
//!    After it exits the state stays for [`EXIT_GRACE`](decide::EXIT_GRACE)
//!    so a hand-over to a new process does not flap.
//! 5. Among several ready candidates the one most recently in the
//!    foreground wins, and the reason says so.
//!
//! The audio process is chosen from the audio sessions that exist: the game
//! itself when its process tree renders sound, a common in-folder parent
//! when a sibling process renders it, or that sibling.

#![expect(
    unsafe_code,
    reason = "Win32 FFI: toolhelp, windows, PDH, registry and audio sessions"
)]

mod config;
pub mod decide;
pub mod library;
mod rules;
mod sys;
mod worker;

use std::path::PathBuf;

pub use config::{DetectorConfig, MAX_POLL_INTERVAL, MIN_POLL_INTERVAL};
pub use decide::{AudioState, Candidate, Evidence, LibraryHit, Veto, WindowObs};
pub use library::{Library, LibraryGame, Source, scan_library};
pub use rules::BlockCategory;
pub use sys::{RunningApp, list_windowed_apps, shell_notification_state};
pub use worker::Detector;

/// What the recorder should do with audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// No game: record all system audio.
    Desktop,
    /// A game runs: record only its audio.
    Game(Game),
}

impl State {
    /// Whether two states ask the audio stage for the same thing (same game
    /// process and audio process). Reason text does not count.
    #[must_use]
    pub fn same_target(&self, other: &State) -> bool {
        match (self, other) {
            (State::Desktop, State::Desktop) => true,
            (State::Game(a), State::Game(b)) => a.pid == b.pid && a.audio_pid == b.audio_pid,
            _ => false,
        }
    }
}

/// The running game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    /// The game's main process (the one with its window).
    pub pid: u32,
    /// Full path of the main executable (just the file name when Windows
    /// would not give the path).
    pub exe_path: PathBuf,
    /// The store's title when known, otherwise the window title, otherwise
    /// the file name.
    pub name: String,
    /// Hand this to process-loopback capture with "include process tree".
    /// Usually `pid`; a parent or sibling when that is where the sound is.
    pub audio_pid: u32,
    /// The rule that chose it.
    pub evidence: Evidence,
    /// Human-readable explanation for the UI and the log.
    pub reason: String,
}

/// Errors from starting or talking to the detector.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not start the detector thread: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("{context}: {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("the detector thread has stopped")]
    Stopped,
    #[error("the detector did not answer in time")]
    Timeout,
}
