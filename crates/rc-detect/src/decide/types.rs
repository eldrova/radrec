//! The types the decision engine consumes and reports.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::library::Source;
use crate::rules::BlockCategory;

use super::{HOLD_BEHAVIOUR, HOLD_STRONG};

/// Which rule made a process the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Evidence {
    /// On the user's always-a-game list.
    UserList,
    /// Inside a store's install folder.
    Library(Source),
    /// In Windows' own known-games list. Dormant on the target machine:
    /// its Windows build records no executable paths there, so this is
    /// never produced (see [`crate::library::Library::known_game_exes`]).
    KnownGame,
    /// Covers its monitor and keeps the 3D engine busy (a light load only
    /// counts in the foreground with sound, or in exclusive fullscreen).
    Behaviour,
}

impl Evidence {
    pub(super) fn rank(self) -> u8 {
        match self {
            Evidence::UserList => 0,
            Evidence::Library(_) => 1,
            Evidence::KnownGame => 2,
            Evidence::Behaviour => 3,
        }
    }

    pub(super) fn hold(self) -> Duration {
        match self {
            Evidence::UserList => Duration::ZERO,
            Evidence::Library(_) | Evidence::KnownGame => HOLD_STRONG,
            Evidence::Behaviour => HOLD_BEHAVIOUR,
        }
    }

    pub(super) fn same_kind(self, other: Evidence) -> bool {
        self.rank() == other.rank()
    }
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Evidence::UserList => f.write_str("always-list"),
            Evidence::Library(s) => write!(f, "{s} library"),
            Evidence::KnownGame => f.write_str("Windows known game"),
            Evidence::Behaviour => f.write_str("fullscreen + GPU"),
        }
    }
}

/// Why a process can never be the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Veto {
    /// On the user's never-a-game list (the matching entry).
    UserNever(String),
    /// On the built-in blocklist.
    Builtin(BlockCategory),
    /// The file name marks a helper (the marker found). Unmistakable names
    /// always veto; a word that games also use only when a plainly named
    /// executable of the same install is (or just was) a candidate.
    Helper(&'static str),
    /// Lives in the Windows directory.
    System,
    /// The detector's own process.
    SelfProcess,
}

impl fmt::Display for Veto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Veto::UserNever(e) => write!(f, "never-list ({e})"),
            Veto::Builtin(c) => write!(f, "blocklist: {}", c.label()),
            Veto::Helper(m) => write!(f, "helper name (\"{m}\")"),
            Veto::System => f.write_str("Windows system program"),
            Veto::SelfProcess => f.write_str("this program"),
        }
    }
}

/// A library entry matched by a process's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryHit {
    pub name: String,
    pub source: Source,
    pub root: PathBuf,
}

/// A process's main window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowObs {
    pub title: String,
    pub width: i32,
    pub height: i32,
    /// The window rectangle contains the rectangle of the monitor the
    /// window is on (not necessarily the primary one).
    pub covers_monitor: bool,
    /// Iconic. `width` and `height` are then the 160x28 placeholder
    /// Windows reports, not the restored size.
    pub minimized: bool,
}

/// Whether a process has an audio session on a render device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioState {
    /// Currently playing.
    Active,
    /// Opened a stream at some point; silent now.
    Inactive,
}

/// GPU engine use of one process over the last poll, in percent.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct GpuObs {
    pub three_d: f32,
    pub video: f32,
}

/// One process as seen in one poll.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcessObs {
    pub pid: u32,
    pub parent_pid: u32,
    /// Shared with the sampler's process list, so a poll does not copy
    /// a few hundred names.
    pub exe_name: Arc<str>,
    pub exe_path: Option<PathBuf>,
    pub window: Option<WindowObs>,
    pub gpu: Option<GpuObs>,
    pub library: Option<LibraryHit>,
    pub known_game: bool,
    pub audio: Option<AudioState>,
}

/// Everything sampled in one poll.
#[derive(Debug, Clone, Default)]
pub(crate) struct Observation {
    /// Monotonic time since the detector started.
    pub now: Duration,
    pub processes: Vec<ProcessObs>,
    pub foreground_pid: Option<u32>,
    /// `SHQueryUserNotificationState` reported exclusive fullscreen D3D; it
    /// is attributed to the foreground process.
    pub exclusive_fullscreen: bool,
    /// Audio sessions were enumerated this poll (otherwise `audio` fields
    /// are unknown, not absent).
    pub audio_sampled: bool,
    /// The detector's own process id.
    pub self_pid: u32,
}

/// Whether [`Engine::step`] should build the candidate table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Report {
    Candidates,
    StateOnly,
}

/// What the sampler should collect before the next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Needs {
    pub gpu: bool,
    pub audio: bool,
}

/// One row of the candidate table: every signal the decision used for one
/// process.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
    pub exe_path: Option<PathBuf>,
    pub title: Option<String>,
    pub library: Option<LibraryHit>,
    pub known_game: bool,
    pub covers_monitor: bool,
    pub minimized: bool,
    pub foreground: bool,
    /// Mean 3D engine use over the recent samples, when sampled.
    pub gpu_3d: Option<f32>,
    /// Mean video-codec engine use over the recent samples, when sampled.
    pub gpu_video: Option<f32>,
    pub audio: Option<AudioState>,
    pub veto: Option<Veto>,
    pub evidence: Option<Evidence>,
    /// Short verdict: `ACTIVE`, `ready`, `waiting ...`, `vetoed`, ...
    pub status: String,
}
