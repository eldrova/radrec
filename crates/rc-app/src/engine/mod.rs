//! The boundary between the shell (tray, hotkeys, settings) and the recording engine.
//!
//! The shell drives the engine through [`Engine`]; the engine reports back through [`EventSink`],
//! from any thread. Events are queued on a channel and the sink's notifier wakes the UI thread
//! (the shell passes a notifier that posts a window message), so the UI never polls.
//!
//! [`start`] is the single place where the shell creates the engine: the real pipeline
//! ([`real::RealEngine`]). A build with the `diagnostics` feature can ask for a stand-in that
//! captures nothing instead (`RC_ENGINE=stub`), to test the shell without a GPU.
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
//!                 clip writer and recording threads ◀────────────┘ (all disk I/O)
//! ```
//!
//! * [`timeline`]: the shared epoch and the conversion between clock time and packet time.
//! * [`quality`]: the one place that maps the user's quality level to encoder settings.
//! * [`policy`], [`filter`]: pure decisions (file names, cuts, back-off, thresholds, which
//!   packets a recording takes), unit-tested.
//! * [`router`]: where encoded packets go; the only state shared with the real-time threads.
//! * [`video`]: the capture and encode thread, including device-loss recovery; [`phases`]
//!   times its loop.
//! * [`audio`], [`stages`]: starting, watching and restarting the audio pipeline, the video
//!   thread and the game detector.
//! * [`clips`], [`recording`], [`screenshots`]: everything that touches the disk, on their own
//!   threads.
//! * [`controller`]: owns the stages and turns the shell's commands into work for them.
//! * [`real`]: the handle the shell holds, and the supervisor that keeps a controller running.

pub mod audio;
pub mod clips;
pub mod controller;
#[cfg(feature = "diagnostics")]
pub mod diag;
pub mod filter;
pub mod gpu_priority;
pub mod phases;
pub mod policy;
pub mod quality;
pub mod real;
pub mod recording;
pub mod router;
pub mod screenshots;
pub mod sight;
pub mod stages;
#[cfg(feature = "diagnostics")]
pub mod stub;
pub mod sys;
pub mod timeline;
pub mod video;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::Duration;

use crate::config::{Config, Quality};

/// The part of the configuration the engine needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSettings {
    pub replay_length: Duration,
    /// Bytes; see [`policy::replay_byte_cap`].
    pub replay_memory_limit: u64,
    pub clips_folder: PathBuf,
    pub recordings_folder: PathBuf,
    pub screenshots_folder: PathBuf,
    pub video_folders: policy::GameFolders,
    pub screenshot_folders: policy::GameFolders,
    pub capture_cursor: bool,
    pub quality: Quality,
    /// See [`crate::file_name`].
    pub file_name_format: String,
    pub always_game: Vec<String>,
    pub never_game: Vec<String>,
}

impl From<&Config> for EngineSettings {
    fn from(c: &Config) -> Self {
        Self {
            replay_length: Duration::from_secs(u64::from(c.replay_seconds)),
            replay_memory_limit: c.replay_memory_limit(),
            clips_folder: c.clips_folder(),
            recordings_folder: c.recordings_folder(),
            screenshots_folder: c.screenshots_folder.clone(),
            video_folders: if c.game_folders_videos {
                policy::GameFolders::PerGame
            } else {
                policy::GameFolders::Off
            },
            screenshot_folders: if c.game_folders_screenshots {
                policy::GameFolders::PerGame
            } else {
                policy::GameFolders::Off
            },
            capture_cursor: c.capture_cursor,
            quality: c.quality,
            file_name_format: c.file_name_format.clone(),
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
    /// Save the picture on screen as a PNG at the captured resolution.
    fn save_screenshot(&mut self);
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

/// Whether the recorded picture shows the detected game (see [`sight`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Picture {
    /// The game's picture is recorded, or no game is in front.
    #[default]
    Seen,
    /// The game is in front and rendering, but the screen capture does not receive its
    /// picture: recordings show a frozen image (the sound is fine).
    GameHidden,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineState {
    pub replay: ReplayState,
    pub recording: RecordingState,
    pub source: AudioSource,
    pub audio: AudioCapture,
    pub picture: Picture,
}

impl EngineState {
    pub const fn initial() -> Self {
        Self {
            replay: ReplayState::Starting,
            recording: RecordingState::Idle,
            source: AudioSource::Desktop,
            audio: AudioCapture::System,
            picture: Picture::Seen,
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
    /// A clip was cut from the replay buffer and handed to the writer; it is safe in memory
    /// and [`EngineEvent::ClipSaved`] (or an error) follows once it is on disk. Sent so the
    /// user hears at once that the press was taken, without waiting for the disk.
    ClipCaptured {
        duration: Duration,
    },
    ClipSaved {
        path: PathBuf,
        duration: Duration,
    },
    RecordingFinished {
        path: PathBuf,
        duration: Duration,
    },
    ScreenshotSaved {
        path: PathBuf,
    },
    /// `message` is user-facing; details belong in the log.
    Error {
        message: String,
        severity: ErrorSeverity,
    },
}

/// Most events that may wait for the UI thread. It drains them as soon as it is woken, so this
/// is only reached when the UI thread hangs; the events that do not fit are then dropped (and
/// logged) rather than kept without bound.
const EVENT_QUEUE: usize = 256;

/// Cloneable, thread-safe handle the engine uses to report events.
#[derive(Clone)]
pub struct EventSink {
    tx: SyncSender<EngineEvent>,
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
        let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE);
        (
            Self {
                tx,
                notify: Arc::new(notify),
            },
            rx,
        )
    }

    /// Queues an event and wakes the UI thread. Never blocks. Returns `false` if the shell has
    /// gone away.
    pub fn send(&self, event: EngineEvent) -> bool {
        match self.tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(event)) => {
                tracing::error!(
                    ?event,
                    "the shell is not taking events; this one is dropped"
                );
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
        (self.notify)();
        true
    }
}

/// Creates the engine.
pub fn start(settings: EngineSettings, events: EventSink) -> anyhow::Result<Box<dyn Engine>> {
    #[cfg(feature = "diagnostics")]
    if std::env::var("RC_ENGINE").is_ok_and(|v| v.eq_ignore_ascii_case("stub")) {
        tracing::warn!("RC_ENGINE=stub: nothing is captured, events are fabricated");
        return Ok(Box::new(stub::StubEngine::spawn(settings, events)?));
    }
    Ok(Box::new(real::RealEngine::spawn(settings, events)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_that_does_not_drain_never_blocks_the_engine() {
        let (sink, events) = EventSink::new(|| {});
        let event = || EngineEvent::Error {
            message: "x".into(),
            severity: ErrorSeverity::Operation,
        };
        for _ in 0..EVENT_QUEUE + 10 {
            assert!(sink.send(event()), "the shell is still there");
        }
        assert_eq!(events.try_iter().count(), EVENT_QUEUE);
        drop(events);
        assert!(!sink.send(event()));
    }
}
