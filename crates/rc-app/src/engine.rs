//! The boundary between the shell (tray, hotkeys, settings) and the recording engine.
//!
//! The shell drives the engine through [`Engine`]; the engine reports back through [`EventSink`],
//! from any thread. Events are queued on a channel and the sink's notifier wakes the UI thread
//! (the shell passes a notifier that posts a window message), so the UI never polls.
//!
//! [`start`] is the single place where the shell creates the engine. It currently returns
//! [`StubEngine`], which logs every call and fabricates plausible events.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Whose audio is being captured, which also tells the user what the engine thinks is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSource {
    /// No game detected: all system audio.
    Desktop,
    /// A game was detected: only this process's audio. `name` is shown to the user.
    Game { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineState {
    pub replay: ReplayState,
    pub recording: RecordingState,
    pub source: AudioSource,
}

impl EngineState {
    pub const fn initial() -> Self {
        Self {
            replay: ReplayState::Starting,
            recording: RecordingState::Idle,
            source: AudioSource::Desktop,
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

/// Creates the engine. This is where the real pipeline will be wired in.
pub fn start(settings: EngineSettings, events: EventSink) -> anyhow::Result<Box<dyn Engine>> {
    Ok(Box::new(StubEngine::spawn(settings, events)?))
}

enum StubCommand {
    SaveClip,
    ToggleRecording,
    Apply(EngineSettings),
    Shutdown,
}

/// Engine stand-in: one worker thread that blocks on a channel (no CPU while idle), logs every
/// command and answers with fabricated events.
///
/// Environment knobs for testing the shell: `RC_STUB_GAME=<name>` pretends that game is running;
/// `RC_STUB_FAIL_CLIPS=1` makes every clip save fail with an error event;
/// `RC_STUB_ENGINE_ERROR=1` reports an engine start failure.
#[derive(Debug)]
pub struct StubEngine {
    tx: Sender<StubCommand>,
    worker: Option<thread::JoinHandle<()>>,
}

impl StubEngine {
    fn spawn(settings: EngineSettings, events: EventSink) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("stub-engine".into())
            .spawn(move || stub_worker(settings, &events, &rx))?;
        Ok(Self {
            tx,
            worker: Some(worker),
        })
    }

    fn send(&self, cmd: StubCommand) {
        if self.tx.send(cmd).is_err() {
            tracing::error!("stub engine worker has exited");
        }
    }
}

impl Engine for StubEngine {
    fn save_clip(&mut self) {
        tracing::info!("engine: save_clip");
        self.send(StubCommand::SaveClip);
    }

    fn toggle_recording(&mut self) {
        tracing::info!("engine: toggle_recording");
        self.send(StubCommand::ToggleRecording);
    }

    fn apply_settings(&mut self, settings: &EngineSettings) {
        tracing::info!(?settings, "engine: apply_settings");
        self.send(StubCommand::Apply(settings.clone()));
    }

    fn shutdown(mut self: Box<Self>) {
        tracing::info!("engine: shutdown");
        self.send(StubCommand::Shutdown);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("stub engine worker panicked");
        }
    }
}

fn stub_worker(mut settings: EngineSettings, events: &EventSink, rx: &Receiver<StubCommand>) {
    let source = std::env::var("RC_STUB_GAME")
        .ok()
        .filter(|s| !s.is_empty())
        .map_or(AudioSource::Desktop, |name| AudioSource::Game { name });
    let fail_clips = std::env::var_os("RC_STUB_FAIL_CLIPS").is_some();
    let mut state = EngineState {
        source,
        ..EngineState::initial()
    };
    events.send(EngineEvent::StateChanged(state.clone()));
    if std::env::var_os("RC_STUB_ENGINE_ERROR").is_some() {
        state.replay = ReplayState::Stopped;
        events.send(EngineEvent::StateChanged(state.clone()));
        events.send(EngineEvent::Error {
            message: "Kodlayıcı başlatılamadı (deneme hatası).".into(),
            severity: ErrorSeverity::Engine,
        });
    } else {
        state.replay = ReplayState::Running;
        events.send(EngineEvent::StateChanged(state.clone()));
    }
    let mut recording_started: Option<SystemTime> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            StubCommand::SaveClip if fail_clips => {
                events.send(EngineEvent::Error {
                    message: "Klip kaydedilemedi: disk dolu (deneme hatası).".into(),
                    severity: ErrorSeverity::Operation,
                });
            }
            StubCommand::SaveClip => {
                let path = settings
                    .clips_folder
                    .join(format!("Klip_{}.mp4", unix_seconds()));
                events.send(EngineEvent::ClipSaved {
                    path,
                    duration: settings.replay_length,
                });
            }
            StubCommand::ToggleRecording => match recording_started.take() {
                None => {
                    recording_started = Some(SystemTime::now());
                    state.recording = RecordingState::Recording;
                    events.send(EngineEvent::StateChanged(state.clone()));
                }
                Some(started) => {
                    state.recording = RecordingState::Idle;
                    events.send(EngineEvent::StateChanged(state.clone()));
                    let path = settings
                        .recordings_folder
                        .join(format!("Kayit_{}.mp4", unix_seconds()));
                    let duration = started.elapsed().unwrap_or_default();
                    events.send(EngineEvent::RecordingFinished { path, duration });
                }
            },
            StubCommand::Apply(new) => settings = new,
            StubCommand::Shutdown => break,
        }
    }
    if let Some(started) = recording_started {
        let path = settings
            .recordings_folder
            .join(format!("Kayit_{}.mp4", unix_seconds()));
        let duration = started.elapsed().unwrap_or_default();
        events.send(EngineEvent::RecordingFinished { path, duration });
    }
    tracing::info!("stub engine stopped");
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn stub_engine_reports_through_sink() {
        let notified = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notified);
        let (sink, rx) = EventSink::new(move || {
            n.fetch_add(1, Ordering::SeqCst);
        });
        let cfg = Config::with_defaults(PathBuf::from(r"C:\Videos\RC"));
        let mut engine = start(EngineSettings::from(&cfg), sink).unwrap();
        engine.save_clip();
        engine.toggle_recording();
        engine.toggle_recording();
        engine.shutdown();

        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(notified.load(Ordering::SeqCst), events.len());
        assert!(
            matches!(&events[1], EngineEvent::StateChanged(s) if s.replay == ReplayState::Running)
        );
        assert!(events.iter().any(|e| matches!(e,
            EngineEvent::ClipSaved { path, duration }
                if path.starts_with(r"C:\Videos\RC\Klipler") && *duration == Duration::from_secs(60))));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, EngineEvent::RecordingFinished { .. }))
        );
    }
}
