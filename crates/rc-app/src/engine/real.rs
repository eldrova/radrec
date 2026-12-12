// ohmyrust:allow CLONE_DENSITY reason="each clone hands an owned sender or the shared name list to a worker thread once, when the engine starts; none is on a per-frame path"
//! The real engine as the shell sees it: a handle whose methods return at once, and behind it
//! a supervisor thread that keeps a [`Controller`] running.
//!
//! # Threads
//!
//! * The **supervisor / controller** thread (`rc-engine`) waits on one bounded channel that
//!   carries the shell's commands and reports from the workers, plus a slow tick for health
//!   checks. It never touches the disk and never waits for another thread without a limit.
//! * The **video thread** (`rc-video`, [`super::video`]) and the **audio thread** (`rc-audio`,
//!   inside the audio crate) hand packets to the [`super::router::Router`] and never wait for
//!   anybody.
//! * The **clip writer** (`rc-clip`, [`super::clips`]) writes clips one after the other; each
//!   recording has its own thread (`rc-recording`, [`super::recording`]). All disk I/O is
//!   theirs.
//!
//! # What outlives a controller
//!
//! A controller that panics, or that cannot start, is replaced after a pause. The [`Host`]
//! belongs to the supervisor and outlives it: the channel, the clip writer, the count of jobs
//! still running and what the user has already been told. A clip or recording that was being
//! written when the controller died is therefore still reported when it is done, commands
//! that arrive during the pause are answered with an error instead of vanishing, and the
//! user hears once, not every ten seconds, that the engine has stopped.
//!
//! # Deliberate responses to failures
//!
//! | Failure | Response |
//! |---|---|
//! | Audio pipeline cannot start, or its start hangs | Video-only; retried with back-off on a helper thread; a hung start is given up on |
//! | Audio produces no packets for 2 s, or reports a fault | Its packets are refused from that moment, it is dropped on a reaper thread and a new one is started with back-off; recordings continue (the hole is silence) |
//! | Game audio capture fails, or the game exits | The audio crate falls back to system audio; shown in the state and logged |
//! | Video stage breaks (device lost, encoder error) | The video thread rebuilds it; state shows "starting", then an error after repeated failures |
//! | New encoder has a different sequence header | Replay buffer emptied, running recording moved to a new file |
//! | Video thread panics | A new video thread continues at the present slot, with back-off |
//! | Video thread serves no slot for 5 s | Reported as an engine error (a thread cannot be killed safely) |
//! | The machine slept, or everything stood still for more than 5 s | Replay buffer emptied, the recording ends with the last frame before the pause and the user is told; the replay buffer runs again by itself |
//! | Recording queue full / write error | What was written is finished; the user is told which it was |
//! | Disk space runs low while recording | The recording is stopped cleanly; the user is told |
//! | Detector thread stops polling | Replaced |
//! | Controller panics or cannot start | See above |

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_capture::qpc_ticks;

use super::audio;
use super::clips::{self, ClipWriter};
#[cfg(feature = "diagnostics")]
use super::controller::EngineStats;
use super::controller::{Controller, End};
#[cfg(feature = "diagnostics")]
use super::diag::{DebugCommand, DebugOptions, Faults};
use super::policy::{self, Backoff, LocalTime};
use super::recording::{self, Continued, StopCause};
use super::screenshots::{self, ScreenshotWriter};
use super::{
    AudioCapture, Engine, EngineEvent, EngineSettings, EngineState, ErrorSeverity, EventSink,
    ReplayState, sys,
};

/// Messages that may wait for the controller. Commands from the shell that do not fit are
/// dropped and logged; that takes a controller that has not run for a long time.
const QUEUE: usize = 256;
/// Longest wait, at shutdown, for clips and recordings that are still being written.
pub const JOBS_WAIT: Duration = Duration::from_secs(20);
/// Longest [`RealEngine::shutdown`] waits for the engine thread: the jobs, then the stages.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// A controller that ran this long before failing was working: the next failure is a new one.
const HEALTHY_RUN: Duration = Duration::from_secs(60);

pub enum Msg {
    SaveClip {
        press_qpc: i64,
        time: LocalTime,
    },
    ToggleRecording {
        press_qpc: i64,
        time: LocalTime,
    },
    Screenshot {
        time: LocalTime,
    },
    Apply(EngineSettings),
    /// Something the controller reads from shared state has changed (a stage's status, the
    /// detected game, the shutdown flag): look now rather than at the next tick.
    Nudge,
    AudioStarted(audio::Started),
    /// A recording's file exists and the router feeds it.
    RecordingReady {
        id: u64,
        audio: recording::Audio,
    },
    /// A recording stopped without being asked to; its file is being finished.
    RecordingEnded {
        id: u64,
        cause: StopCause,
    },
    RecordingDone(recording::Done),
    ClipDone(clips::Done),
    ScreenshotDone(screenshots::Done),
    /// A recording that an earlier run left unfinished has been repaired.
    Recovered {
        path: PathBuf,
        duration: Duration,
    },
    #[cfg(feature = "diagnostics")]
    Debug(DebugCommand),
    #[cfg(feature = "diagnostics")]
    Stats(SyncSender<EngineStats>),
}

/// A number no earlier controller, audio pipeline or recording of this process has used.
pub fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Sends from a worker thread, which may wait for room. A send only fails when the engine is
/// gone, and then nobody needs the message.
pub fn tell(tx: &SyncSender<Msg>, msg: Msg) {
    if tx.send(msg).is_err() {
        tracing::debug!("the engine has ended; a worker's report is dropped");
    }
}

/// Wakes the controller from a thread that must not wait. A full queue means it is about to
/// look anyway.
pub fn nudge(tx: &SyncSender<Msg>) {
    if let Err(TrySendError::Disconnected(_)) = tx.try_send(Msg::Nudge) {
        tracing::debug!("the engine has ended; nobody to wake");
    }
}

/// Drops `value` on its own thread, for objects whose drop joins a thread that may be stuck.
pub fn reap<T: Send + 'static>(name: &str, value: T) {
    reap_then(name, value, || {});
}

pub fn reap_then<T: Send + 'static>(name: &str, value: T, then: impl FnOnce() + Send + 'static) {
    let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
        drop(value);
        then();
    });
    if let Err(error) = spawned {
        // The value was moved into the closure and is dropped with it, on this thread.
        tracing::warn!(%error, "reaper thread could not be started");
    }
}

/// Output paths promised to jobs that have not finished, so two of them started in the same
/// second do not pick the same name.
#[derive(Debug, Clone, Default)]
pub struct Names(Arc<Mutex<HashSet<PathBuf>>>);

impl Names {
    /// A path in `dir` that no file and no running job has: `<stem>.mp4`. Looks at the disk:
    /// for worker threads only.
    pub fn reserve(&self, dir: &Path, stem: &str) -> PathBuf {
        self.reserve_as(dir, stem, "mp4")
    }

    /// As [`Self::reserve`], with another extension.
    pub fn reserve_as(&self, dir: &Path, stem: &str, extension: &str) -> PathBuf {
        let mut taken = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let path = policy::unique_path(dir, stem, extension, |candidate| {
            taken.contains(candidate)
                || candidate.exists()
                || rc_mux::clip_part_path(candidate).exists()
        });
        taken.insert(path.clone());
        path
    }

    pub fn release(&self, path: &Path) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
    }
}

/// What the supervisor owns and every controller borrows; see the module documentation.
pub struct Host {
    pub tx: SyncSender<Msg>,
    pub events: EventSink,
    pub shutdown: Arc<AtomicBool>,
    pub clips: ClipWriter,
    pub shots: ScreenshotWriter,
    pub names: Names,
    /// Clips and recordings handed to a worker that has not reported yet.
    pub jobs: usize,
    /// Clips the controller has been asked for and has not cut yet.
    pub pending_clips: usize,
    /// Recordings that ended because their stream did and were continued in a new file.
    pub continued: HashSet<u64>,
    /// The engine-level error the user has been shown and not yet seen resolved.
    engine_error: Option<String>,
    #[cfg(feature = "diagnostics")]
    pub debug: DebugOptions,
    #[cfg(feature = "diagnostics")]
    pub faults: Arc<Faults>,
}

impl Host {
    pub fn shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub fn operation_error(&self, message: impl Into<String>) {
        self.events.send(EngineEvent::Error {
            message: message.into(),
            severity: ErrorSeverity::Operation,
        });
    }

    /// Reports an engine-level error once; repeats of the same message are not sent again
    /// until [`Host::engine_recovered`].
    pub fn engine_error(&mut self, message: &str) {
        if self.engine_error.as_deref() != Some(message) {
            self.engine_error = Some(message.to_owned());
            self.events.send(EngineEvent::Error {
                message: message.to_owned(),
                severity: ErrorSeverity::Engine,
            });
        }
    }

    pub fn engine_recovered(&mut self) {
        self.engine_error = None;
    }

    pub fn clip_done(&mut self, done: clips::Done) {
        self.jobs = self.jobs.saturating_sub(1);
        match done.result {
            Ok((path, summary)) => {
                self.events.send(EngineEvent::ClipSaved {
                    path,
                    duration: summary.duration,
                });
            }
            Err(error) => {
                tracing::error!(%error, "clip could not be saved");
                self.operation_error(error.user_message());
            }
        }
    }

    pub fn screenshot_done(&self, done: screenshots::Done) {
        match done.result {
            Ok(path) => {
                self.events.send(EngineEvent::ScreenshotSaved { path });
            }
            Err(message) => self.operation_error(message),
        }
    }

    pub fn recording_done(&mut self, done: recording::Done) {
        self.jobs = self.jobs.saturating_sub(1);
        let continued = if self.continued.remove(&done.id) {
            Continued::InNewFile
        } else {
            Continued::No
        };
        let message = recording::user_message(&done, continued);
        tracing::info!(
            id = done.id,
            cause = ?done.cause,
            outcome = ?done.outcome,
            ?continued,
            "recording done"
        );
        if let recording::Outcome::Finished(Ok(summary)) = done.outcome {
            self.events.send(EngineEvent::RecordingFinished {
                path: summary.path,
                duration: summary.duration,
            });
        }
        if let Some(message) = message {
            self.operation_error(message);
        }
    }

    pub fn recovered(&self, path: PathBuf, duration: Duration) {
        self.events
            .send(EngineEvent::RecordingFinished { path, duration });
    }

    /// Handles a message while no controller is running.
    fn while_down(&mut self, msg: Msg, settings: &mut EngineSettings) {
        match msg {
            Msg::SaveClip { .. } => {
                self.operation_error("Clip not saved: the recording engine is restarting.");
            }
            Msg::ToggleRecording { .. } => {
                self.operation_error("Recording not started: the recording engine is restarting.");
            }
            Msg::Screenshot { .. } => {
                self.operation_error("Screenshot not saved: the recording engine is restarting.");
            }
            Msg::Apply(new) => *settings = new,
            Msg::ClipDone(done) => self.clip_done(done),
            Msg::ScreenshotDone(done) => self.screenshot_done(done),
            Msg::RecordingDone(done) => self.recording_done(done),
            Msg::Recovered { path, duration } => self.recovered(path, duration),
            // A pipeline that finished starting for a controller that is gone.
            Msg::AudioStarted(started) => started.discard(),
            Msg::Nudge | Msg::RecordingReady { .. } | Msg::RecordingEnded { .. } => {}
            #[cfg(feature = "diagnostics")]
            Msg::Debug(_) | Msg::Stats(_) => {}
        }
    }

    /// Waits, bounded, for the workers that are still writing, and reports what they saved.
    pub fn finish_jobs(&mut self, rx: &Receiver<Msg>, settings: &mut EngineSettings) {
        let deadline = Instant::now() + JOBS_WAIT;
        while self.jobs > 0 {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(msg) => self.while_down(msg, settings),
                Err(_) => {
                    tracing::error!(
                        jobs = self.jobs,
                        "clips or recordings were still being written when the engine stopped"
                    );
                    return;
                }
            }
        }
    }
}

/// Handle to the running engine.
#[derive(Debug)]
pub struct RealEngine {
    tx: SyncSender<Msg>,
    shutdown: Arc<AtomicBool>,
    /// Closed by the engine thread when it ends.
    ended: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

/// What only a diagnostics build passes to the engine.
#[derive(Debug, Default)]
struct Extras {
    #[cfg(feature = "diagnostics")]
    debug: DebugOptions,
}

impl RealEngine {
    pub fn spawn(settings: EngineSettings, events: EventSink) -> anyhow::Result<Self> {
        Self::start(settings, events, Extras::default())
    }

    #[cfg(feature = "diagnostics")]
    pub fn spawn_with(
        settings: EngineSettings,
        events: EventSink,
        debug: DebugOptions,
    ) -> anyhow::Result<Self> {
        Self::start(settings, events, Extras { debug })
    }

    fn start(settings: EngineSettings, events: EventSink, extras: Extras) -> anyhow::Result<Self> {
        #[cfg(not(feature = "diagnostics"))]
        let Extras {} = extras;
        sys::keep_com_alive();
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let shutdown = Arc::new(AtomicBool::new(false));
        let names = Names::default();
        let host = Host {
            tx: tx.clone(),
            events,
            shutdown: Arc::clone(&shutdown),
            clips: ClipWriter::spawn(tx.clone(), names.clone())?,
            shots: ScreenshotWriter::spawn(tx.clone(), names.clone())?,
            names,
            jobs: 0,
            pending_clips: 0,
            continued: HashSet::new(),
            engine_error: None,
            #[cfg(feature = "diagnostics")]
            debug: extras.debug,
            #[cfg(feature = "diagnostics")]
            faults: Arc::new(Faults::default()),
        };
        let (ended_tx, ended) = mpsc::sync_channel::<()>(1);
        let thread = thread::Builder::new()
            .name("rc-engine".into())
            .spawn(move || {
                supervise(&rx, host, settings);
                drop(ended_tx);
            })?;
        Ok(Self {
            tx,
            shutdown,
            ended,
            thread: Some(thread),
        })
    }

    /// Hands a command to the engine without waiting.
    fn send(&self, msg: Msg) {
        match self.tx.try_send(msg) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::error!("the engine is not taking commands; this one is dropped");
            }
            Err(TrySendError::Disconnected(_)) => tracing::error!("the engine thread has ended"),
        }
    }

    /// Injects a fault (diagnostics mode).
    #[cfg(feature = "diagnostics")]
    pub fn debug(&self, command: DebugCommand) {
        self.send(Msg::Debug(command));
    }

    /// Asks the controller for its statistics; `None` if it does not answer in time.
    #[cfg(feature = "diagnostics")]
    pub fn stats(&self, timeout: Duration) -> Option<EngineStats> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Msg::Stats(tx));
        rx.recv_timeout(timeout).ok()
    }

    /// Stops the engine and waits, bounded, for its thread: a stage that hangs must not keep
    /// the application from quitting.
    fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shutdown.store(true, Ordering::Release);
        nudge(&self.tx);
        match self.ended.recv_timeout(STOP_WAIT) {
            // The sender is dropped, never used: "disconnected" is the engine thread ending.
            Err(RecvTimeoutError::Disconnected) | Ok(()) => {
                if thread.join().is_err() {
                    tracing::error!("the engine thread could not be joined");
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                tracing::error!(
                    waited = ?STOP_WAIT,
                    "the engine thread did not stop in time; leaving it behind"
                );
            }
        }
    }
}

impl Engine for RealEngine {
    fn save_clip(&mut self) {
        // The clip ends at this instant, so it is read here, on the caller's thread, before
        // anything can delay the request.
        let press_qpc = qpc_ticks();
        tracing::info!("engine: save_clip");
        self.send(Msg::SaveClip {
            press_qpc,
            time: sys::local_time(),
        });
    }

    fn toggle_recording(&mut self) {
        let press_qpc = qpc_ticks();
        tracing::info!("engine: toggle_recording");
        self.send(Msg::ToggleRecording {
            press_qpc,
            time: sys::local_time(),
        });
    }

    fn save_screenshot(&mut self) {
        tracing::info!("engine: save_screenshot");
        self.send(Msg::Screenshot {
            time: sys::local_time(),
        });
    }

    fn apply_settings(&mut self, settings: &EngineSettings) {
        tracing::info!(?settings, "engine: apply_settings");
        self.send(Msg::Apply(settings.clone()));
    }

    fn shutdown(mut self: Box<Self>) {
        tracing::info!("engine: shutdown");
        self.stop();
    }
}

impl Drop for RealEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stopped_state() -> EngineState {
    EngineState {
        replay: ReplayState::Stopped,
        audio: AudioCapture::Unavailable,
        ..EngineState::initial()
    }
}

/// Runs controllers until the shell shuts the engine down. A controller that panics or cannot
/// start is replaced by a fresh one (new epoch, empty replay buffer) after a pause.
fn supervise(rx: &Receiver<Msg>, mut host: Host, mut settings: EngineSettings) {
    // Once per process, and on the clip writer's thread: repair what an earlier run left.
    host.clips.recover(
        settings.clips_folder.clone(),
        settings.recordings_folder.clone(),
    );
    let mut failures = Backoff::new();
    // Whether the user has been told about the outage that is going on.
    let mut announced = false;
    'controllers: loop {
        let started = Instant::now();
        let run = catch_unwind(AssertUnwindSafe(|| {
            match Controller::start(&mut host, &mut settings) {
                Ok(mut controller) => controller.run(rx),
                Err(error) => {
                    tracing::error!(error = format!("{error:#}"), "the engine could not start");
                    End::Failed
                }
            }
        }));
        match run {
            Ok(End::Shutdown) => break,
            Ok(End::Failed) => {}
            // The panic hook logged it. Unwinding dropped the controller: its stages stop
            // without being waited for, and a recording in progress is finished by its own
            // thread, which reports to this channel.
            Err(_) => tracing::error!("the engine controller panicked; restarting the engine"),
        }
        if started.elapsed() > HEALTHY_RUN {
            failures.succeed();
            announced = false;
        }
        let delay = failures.fail();
        // What the controller had been asked for and did not get to.
        for _ in 0..std::mem::take(&mut host.pending_clips) {
            host.operation_error(clips::ClipError::EngineRestarted.user_message());
        }
        host.engine_recovered();
        host.events.send(EngineEvent::StateChanged(stopped_state()));
        if !announced {
            announced = true;
            host.events.send(EngineEvent::Error {
                message: "The recording engine stopped unexpectedly; restarting it.".into(),
                severity: ErrorSeverity::Engine,
            });
        }
        // Wait, but keep answering: results of jobs still running, commands, a shutdown.
        let until = Instant::now() + delay;
        loop {
            if host.shutting_down() {
                break 'controllers;
            }
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(msg) => host.while_down(msg, &mut settings),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break 'controllers,
            }
        }
    }
    host.finish_jobs(rx, &mut settings);
    host.events.send(EngineEvent::StateChanged(stopped_state()));
    tracing::info!("engine stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_promised_to_running_jobs_are_not_given_twice() {
        let dir = std::env::temp_dir().join(format!("rc-names-{}", std::process::id()));
        let names = Names::default();
        let first = names.reserve(&dir, "A");
        let second = names.reserve(&dir, "A");
        assert_eq!(first, dir.join("A.mp4"));
        assert_eq!(second, dir.join("A (2).mp4"));
        names.release(&first);
        assert_eq!(names.reserve(&dir, "A"), first);
    }

    #[test]
    fn a_value_is_reaped_on_another_thread() {
        struct Slow(SyncSender<thread::ThreadId>);
        impl Drop for Slow {
            fn drop(&mut self) {
                self.0.send(thread::current().id()).unwrap();
            }
        }
        let (tx, rx) = mpsc::sync_channel(1);
        reap("rc-test-reaper", Slow(tx));
        let dropped_on = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(dropped_on, thread::current().id());
    }
}
