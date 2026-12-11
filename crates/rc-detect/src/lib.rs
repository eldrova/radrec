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
//!    chat, editors, shell) and a helper-name filter veto. An unmistakable
//!    helper name (`CrashReportClient`, `REDprelauncher`, `BlizzardError`)
//!    always vetoes; a word that games also use ("crash", "server",
//!    "editor") only loses against a plainly named executable of the same
//!    install, so `Crashlands.exe` or `Observer.exe` are still games.
//! 2. Strong evidence: the executable is inside a store's install folder
//!    (Steam, Battle.net, Epic, GOG, Ubisoft, EA, Riot, Xbox) and it has a
//!    main window. Held for [`HOLD_STRONG`](decide::HOLD_STRONG).
//! 3. Behaviour, for everything else: a window covering the monitor it is
//!    on (or exclusive fullscreen), judged over
//!    [`HOLD_BEHAVIOUR`](decide::HOLD_BEHAVIOUR), with no video-decode use,
//!    no video file named in the window title, and either
//!    - mean 3D GPU use of at least
//!      [`GPU_3D_THRESHOLD`](decide::GPU_3D_THRESHOLD) percent, or
//!    - at least [`GPU_3D_LIGHT_THRESHOLD`](decide::GPU_3D_LIGHT_THRESHOLD)
//!      percent while it is the foreground window and its process tree is
//!      playing sound, or while the shell reports exclusive fullscreen.
//!
//!    The GPU window grows with the poll interval
//!    ([`gpu_window`](decide::gpu_window)), so the rule works at every
//!    interval the config accepts.
//! 4. Once chosen, a game stays chosen while it runs (alt-tab and minimise
//!    do not matter). It is replaced only by another process of the same
//!    game taking the foreground as it appears (launcher hand-over), or by
//!    a different game collecting [`SWITCH_HOLD`](decide::SWITCH_HOLD) of
//!    foreground time. Within one install, the process that plays the
//!    sound is not replaced by a silent one.
//! 5. When the game's process is gone the state is [`State::Desktop`] at
//!    the next poll. For [`REENTRY_GRACE`](decide::REENTRY_GRACE) a process
//!    of the same install that appeared after the exit (a restart, a
//!    launcher handing over) becomes the game without the hold. Windows of
//!    the install that merely stood beside the game (a launcher left open,
//!    a crash dialog, a console) never inherit it.
//! 6. Among several ready candidates the one most recently in the
//!    foreground wins, and the reason says so.
//!
//! The audio process is one process whose tree a process-loopback capture
//! records: the game itself whenever its own tree plays; otherwise, while
//! a related process plays, the in-folder parent shared with it or that
//! process.
//!
//! # Measured on the target machine
//!
//! Mean `GPU Engine` use per process on the RX 9070 XT at 2560x1440
//! (`fake_game` and `ffplay` under another name, see `examples/`):
//!
//! | Window covering the monitor | 3D % | Video % |
//! |---|---|---|
//! | shader load, uncapped (vsync, 320 Hz) | 9.0-10.0 | 0 |
//! | same load capped at 60 fps | 1.9-2.2 | 0 |
//! | same load capped at 30 fps | 1.0-1.1 | 0 |
//! | a third of the load at 60 fps | 0.9-1.0 | 0 |
//! | an eighth of the load at 60 fps | 0.5 | 0 |
//! | H.264 1440p60, software decode | 1.3-2.0 | 0 |
//! | H.264 1440p30, software decode | 1.0 | 0 |
//! | H.264 1080p24, software decode | 0.5-0.6 | 0 |
//! | H.264 1440p60, D3D11VA decode | 1.8-3.2 | 11-14 |
//!
//! (Windowed at 1280x720 the 60 fps load reads 0.7 %.) The numbers of a
//! frame-capped light game and of a video being presented overlap, so the
//! GPU alone cannot tell them apart below 5 %. The light threshold of
//! 1.5 % keeps 24/30 fps video out and needs the foreground and sound on
//! top. A software-decoded 60 fps video (2.0 %) is only told apart by the
//! file name players put in their window title. Known limits: an unknown
//! player (not on the blocklist) that software-decodes 60 fps video
//! fullscreen with sound and does not name the file in its title passes as
//! a game (its own sound is then what is recorded), and a game below 1.5 %
//! is only found through a store folder or the always-list.
//!
//! # The Windows known-games list
//!
//! `HKCU\System\GameConfigStore` is still read, but on the target Windows
//! build none of its entries carries an executable path, so it matches
//! nothing and [`Evidence::KnownGame`] is never produced there. No
//! decision relies on it; the per-poll check is skipped while the list is
//! empty.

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
pub use worker::{Detector, RESTART_DELAY};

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
