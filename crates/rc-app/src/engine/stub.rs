//! Engine stand-in for tests of the shell: no capture, no encoder, fabricated events.
//!
//! Selected with `RC_ENGINE=stub` (see [`super::start`]); only part of a build with the
//! `diagnostics` feature.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    AudioSource, Engine, EngineEvent, EngineSettings, EngineState, ErrorSeverity, EventSink,
    RecordingState, ReplayState,
};

enum StubCommand {
    SaveClip,
    ToggleRecording,
    Screenshot,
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
    tx: SyncSender<StubCommand>,
    worker: Option<thread::JoinHandle<()>>,
}

impl StubEngine {
    pub fn spawn(settings: EngineSettings, events: EventSink) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(64);
        let worker = thread::Builder::new()
            .name("stub-engine".into())
            .spawn(move || stub_worker(settings, &events, &rx))?;
        Ok(Self {
            tx,
            worker: Some(worker),
        })
    }

    fn send(&self, cmd: StubCommand) {
        if self.tx.try_send(cmd).is_err() {
            tracing::error!("stub engine worker has exited or is not taking commands");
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

    fn save_screenshot(&mut self) {
        tracing::info!("engine: save_screenshot");
        self.send(StubCommand::Screenshot);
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
            message: "The encoder could not be started (test fault).".into(),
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
                    message: "Clip not saved: disk full (test fault).".into(),
                    severity: ErrorSeverity::Operation,
                });
            }
            StubCommand::SaveClip => {
                let path = settings
                    .clips_folder
                    .join(format!("Clip_{}.mp4", unix_seconds()));
                events.send(EngineEvent::ClipCaptured {
                    duration: settings.replay_length,
                });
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
                    finish_recording(&settings, events, started);
                }
            },
            StubCommand::Screenshot => {
                let path = settings
                    .screenshots_folder
                    .join(format!("Screenshot_{}.png", unix_seconds()));
                events.send(EngineEvent::ScreenshotSaved { path });
            }
            StubCommand::Apply(new) => settings = new,
            StubCommand::Shutdown => break,
        }
    }
    if let Some(started) = recording_started {
        finish_recording(&settings, events, started);
    }
    tracing::info!("stub engine stopped");
}

fn finish_recording(settings: &EngineSettings, events: &EventSink, started: SystemTime) {
    let path = settings
        .recordings_folder
        .join(format!("Recording_{}.mp4", unix_seconds()));
    let duration = started.elapsed().unwrap_or_default();
    events.send(EngineEvent::RecordingFinished { path, duration });
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DefaultFolders};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn stub_engine_reports_through_sink() {
        let notified = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&notified);
        let (sink, rx) = EventSink::new(move || {
            n.fetch_add(1, Ordering::SeqCst);
        });
        let cfg = Config::with_defaults(DefaultFolders::under(Path::new(r"C:\RC")));
        let mut engine: Box<dyn Engine> =
            Box::new(StubEngine::spawn(EngineSettings::from(&cfg), sink).unwrap());
        engine.save_clip();
        engine.toggle_recording();
        engine.toggle_recording();
        engine.save_screenshot();
        engine.shutdown();

        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(notified.load(Ordering::SeqCst), events.len());
        assert!(
            matches!(&events[1], EngineEvent::StateChanged(s) if s.replay == ReplayState::Running)
        );
        assert!(events.iter().any(|e| matches!(e,
            EngineEvent::ClipSaved { path, duration }
                if path.starts_with(r"C:\RC\Videos\Clips") && *duration == Duration::from_secs(60))));
        assert!(events.iter().any(|e| matches!(e,
            EngineEvent::ScreenshotSaved { path } if path.starts_with(r"C:\RC\Screenshots"))));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, EngineEvent::RecordingFinished { .. }))
        );
    }
}
