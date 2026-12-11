//! The boundary between the shell (tray, hotkeys, settings) and the recording engine.
//!
//! The shell drives the engine through [`Engine`]; the engine reports back through [`EventSink`],
//! from any thread. Events are queued on a channel and the sink's notifier wakes the UI thread
//! (the shell passes a notifier that posts a window message), so the UI never polls.
//!
//! [`start`] is the single place where the shell creates the engine: the real pipeline
//! ([`real::RealEngine`]), or [`stub::StubEngine`] when `RC_ENGINE=stub` is set.
//!
//! # The real engine in one picture
//!
//! ```text
//!  shell ──commands──▶ controller thread ──▶ detector (rc-detect thread)
//!                        │   ▲                  │ game / desktop
//!                        │   └── messages ──────┘
//!                        ├──▶ audio pipeline (rc-audio thread) ──┐
//!                        └──▶ video thread: capture → AV1 ───────┤ packets
//!                                                                ▼
//!                                        router: replay buffer + recording writers
//!                                                                │
//!                        clip / finish worker threads ◀──────────┘ (all disk I/O)
//! ```
//!
//! * [`timeline`]: the shared epoch and the conversion between clock time and packet time.
//! * [`quality`]: the one place that maps the user's quality level to encoder settings.
//! * [`policy`]: pure decisions (file names, trimming, back-off, thresholds), unit-tested.
//! * [`router`]: where encoded packets go; the only state shared with the real-time threads.
//! * [`video`]: the capture and encode thread, including device-loss recovery.
//! * [`jobs`]: clip saving and recording finishing, on worker threads.
//! * [`real`]: the controller that owns everything and talks to the shell.

pub mod gpu_priority;
pub mod jobs;
pub mod policy;
pub mod quality;
pub mod real;
pub mod router;
pub mod stub;
pub mod sys;
pub mod timeline;
pub mod video;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use crate::config::{Config, Quality};

/// The part of the configuration the engine needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSettings {
    pub replay_length: Duration,
    pub clips_folder: PathBuf,
    pub recordings_folder: PathBuf,
    pub capture_cursor: bool,
    pub quality: Quality,
    pub always_game: Vec<String>,
    pub never_game: Vec<String>,
}

impl From<&Config> for EngineSettings {
    fn from(c: &Config) -> Self {
        Self {
            replay_length: Duration::from_secs(u64::from(c.replay_seconds)),
            clips_folder: c.clips_folder(),
            recordings_folder: c.recordings_folder(),
            capture_cursor: c.capture_cursor,
            quality: c.quality,
            always_game: c.always_game.clone(),
            never_game: c.never_game.clone(),
        }
    }
}

/// Commands from the shell. All methods return immediately; results arrive as [`EngineEvent`]s.
pub trait Engine {
    /// Save the last `replay_length` of the replay buffer as a clip.
    fn save_clip(&mut self);
    /// Start a recording if none is running, otherwise stop it.
    fn toggle_recording(&mut self);
    /// Apply changed settings without restarting the process.
    fn apply_settings(&mut self, settings: &EngineSettings);
    /// Stop everything, finishing any recording in progress, and wait for engine threads to end.
    fn shutdown(self: Box<Self>);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayState {
    Starting,
    Running,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingState {
    Idle,
    Recording,
}

/// What the game detector decided, which also tells the user what the engine thinks is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSource {
    /// No game detected: all system audio.
    Desktop,
    /// A game was detected: only this process's audio. `name` is shown to the user.
    Game { name: String },
}

/// Why system audio is recorded although a game is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFallback {
    /// The game's audio could not be captured, or its capture stopped working.
    CaptureFailed,
    /// The game's audio process exited while the game is still detected.
    ProcessExited,
}

/// What the audio stage is recording right now. It follows [`AudioSource`] with a short delay
/// and can differ from it when capturing the game's audio fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCapture {
    /// All system audio (the default output device).
    System,
    /// Only the detected game's process tree.
    Game,
    /// A game is detected, but all system audio is recorded instead.
    SystemFallback(AudioFallback),
    /// The audio stage is not running; recordings are video only until it comes back.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineState {
    pub replay: ReplayState,
    pub recording: RecordingState,
    pub source: AudioSource,
    pub audio: AudioCapture,
}

impl EngineState {
    pub const fn initial() -> Self {
        Self {
            replay: ReplayState::Starting,
            recording: RecordingState::Idle,
            source: AudioSource::Desktop,
            audio: AudioCapture::System,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSeverity {
    /// One operation failed (e.g. a clip could not be written); the engine keeps running.
    Operation,
    /// The engine cannot record until something changes (e.g. the encoder failed to start).
    Engine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    StateChanged(EngineState),
    ClipSaved {
        path: PathBuf,
        duration: Duration,
    },
    RecordingFinished {
        path: PathBuf,
        duration: Duration,
    },
    /// `message` is user-facing (Turkish); details belong in the log.
    Error {
        message: String,
        severity: ErrorSeverity,
    },
}

/// Cloneable, thread-safe handle the engine uses to report events.
#[derive(Clone)]
pub struct EventSink {
    tx: Sender<EngineEvent>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSink").finish_non_exhaustive()
    }
}

impl EventSink {
    /// Creates a sink and the receiver the UI thread drains. `notify` is called after every event
    /// is queued; it must be cheap and callable from any thread.
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> (Self, Receiver<EngineEvent>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                tx,
                notify: Arc::new(notify),
            },
            rx,
        )
    }

    /// Queues an event and wakes the UI thread. Returns `false` if the shell has gone away.
    pub fn send(&self, event: EngineEvent) -> bool {
        let delivered = self.tx.send(event).is_ok();
        if delivered {
            (self.notify)();
        }
        delivered
    }
}

/// Creates the engine: the real pipeline, or the stub when `RC_ENGINE=stub` is set (for testing
/// the shell without a GPU, see [`stub::StubEngine`]).
pub fn start(settings: EngineSettings, events: EventSink) -> anyhow::Result<Box<dyn Engine>> {
    if std::env::var("RC_ENGINE").is_ok_and(|v| v.eq_ignore_ascii_case("stub")) {
        tracing::warn!("RC_ENGINE=stub: nothing is captured, events are fabricated");
        return Ok(Box::new(stub::StubEngine::spawn(settings, events)?));
    }
    Ok(Box::new(real::RealEngine::spawn(
        settings,
        events,
        real::DebugOptions::default(),
    )?))
}
