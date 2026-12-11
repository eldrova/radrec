//! The real engine: a controller thread that owns the video thread, the audio pipeline, the
//! game detector and the packet router, and turns shell commands into work for them.
//!
//! # Ownership and threads
//!
//! * The **controller** (`rc-engine`) blocks on one channel that carries shell commands,
//!   detector decisions and reports from every other thread, plus a slow tick for health
//!   checks. It never does long I/O itself.
//! * The **video thread** (`rc-video`, see [`super::video`]) and the **audio thread**
//!   (`rc-audio`, inside the audio crate) push packets into the shared [`Router`].
//! * **Workers** (`rc-clip`, `rc-rec-finish`) do all waiting and file writing.
//!
//! The controller runs inside `catch_unwind`: if it panics, everything it owned is dropped
//! (which stops the threads), the user is told, and a fresh pipeline is started after a pause.
//!
//! # Deliberate responses to failures
//!
//! | Failure | Response |
//! |---|---|
//! | Audio pipeline cannot start (no output device) | Video-only; retried with back-off |
//! | Audio produces no packets for 2 s (thread died or hung) | Dropped on a reaper thread, restarted on a later anchor so timestamps continue; a running recording moves to a new file |
//! | Game audio capture fails, or the game exits | The audio crate falls back to system audio; shown in the state and logged |
//! | Video stage breaks (device lost, encoder error) | The video thread rebuilds it; state shows "starting", then an error after repeated failures |
//! | New encoder has a different sequence header | Replay buffer emptied, running recording moved to a new file |
//! | Video thread panics | A new video thread is started with back-off |
//! | Video thread serves no slot for 5 s | Reported as an engine error (a thread cannot be killed safely) |
//! | Recording queue full / writer stopped | What was written is finished; the user is told |
//! | Disk space runs low while recording | The recording is stopped cleanly; the user is told |
//! | Detector thread stops polling | Restarted |

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_audio::{AudioPipeline, AudioStats, AudioStatus, PipelineOptions};
use rc_capture::{CursorCapture, epoch_now, qpc_ticks};
use rc_detect::{Detector, DetectorConfig};
use rc_mux::{RecordingOptions, RecordingStats, RecordingSummary, RecordingWriter};
use rc_replay::ReplayStats;

use super::jobs::{self, ClipError, ClipJob};
use super::policy::{self, AudioFlow, Backoff, Cut, LocalTime, ProgressWatch};
use super::router::{
    AudioContinuity, RecordingFailure, Router, RouterEvent, RouterStats, TrackChange,
};
use super::timeline::{AudioAnchor, Timeline, ticks_to_duration};
use super::video::{
    VideoCommand, VideoEvent, VideoExit, VideoFault, VideoHandle, VideoSettings, VideoStats,
};
use super::{
    AudioCapture, AudioSource, Engine, EngineEvent, EngineSettings, EngineState, ErrorSeverity,
    EventSink, RecordingState, ReplayState, sys,
};

/// How often the controller checks on the other threads when nothing else wakes it.
const TICK: Duration = Duration::from_millis(200);
/// How often free disk space is checked while recording.
const DISK_CHECK: Duration = Duration::from_secs(5);
/// A detector that completes no poll for this long is restarted (its longest interval is 5 s).
const DETECTOR_STALL: Duration = Duration::from_secs(30);
/// Consecutive failures after which a stage that keeps retrying is shown as stopped.
const FAILURES_SHOWN_AS_STOPPED: u32 = 3;
/// A video thread that has encoded this long is no longer considered to be crash-looping.
const VIDEO_HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// Longest wait for the audio and detector threads to end at shutdown.
const SHUTDOWN_JOIN: Duration = Duration::from_secs(2);

/// Knobs for the diagnostics mode; the defaults are what the application uses.
#[derive(Debug, Clone, Default)]
pub struct DebugOptions {
    /// Overrides the recording writer's queue limits (to provoke "disk too slow").
    pub recording: Option<RecordingOptions>,
}

/// Faults the diagnostics mode can inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    Video(VideoFault),
    /// Panic on the audio thread; the watchdog must notice and restart the pipeline.
    AudioPanic,
    /// Panic on the controller thread; the supervisor must start a fresh pipeline.
    ControllerPanic,
    /// Behave as if the recordings volume had this many bytes free (`None`: ask Windows again).
    PretendFreeSpace(Option<u64>),
}

/// A point-in-time view of the whole engine, for the diagnostics mode.
#[derive(Debug, Clone)]
pub struct EngineStats {
    pub uptime: Duration,
    pub state: EngineState,
    pub video: VideoStats,
    /// Video threads started so far (1 unless one panicked).
    pub video_threads: u64,
    pub router: RouterStats,
    pub replay: ReplayStats,
    pub audio: Option<(AudioStatus, AudioStats)>,
    /// Audio pipelines started so far (1 unless one died).
    pub audio_starts: u64,
    pub recording: Option<RecordingStats>,
}

enum Msg {
    SaveClip {
        press_qpc: i64,
        time: LocalTime,
    },
    ToggleRecording {
        press_qpc: i64,
        time: LocalTime,
    },
    Apply(EngineSettings),
    Shutdown,
    Debug(DebugCommand),
    Stats(SyncSender<EngineStats>),
    Detected(rc_detect::State),
    Video {
        generation: u64,
        event: VideoEvent,
    },
    Router(RouterEvent),
    ClipDone {
        path: PathBuf,
        result: Option<Result<rc_mux::ClipSummary, ClipError>>,
    },
    RecordingDone {
        path: PathBuf,
        result: Option<Result<RecordingSummary, rc_mux::Error>>,
    },
}

/// Handle to the running engine.
#[derive(Debug)]
pub struct RealEngine {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl RealEngine {
    pub fn spawn(
        settings: EngineSettings,
        events: EventSink,
        debug: DebugOptions,
    ) -> anyhow::Result<Self> {
        sys::keep_com_alive();
        let (tx, rx) = mpsc::channel();
        let controller_tx = tx.clone();
        let thread = thread::Builder::new()
            .name("rc-engine".into())
            .spawn(move || supervise(&rx, &controller_tx, &events, settings, &debug))?;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_err() {
            tracing::error!("the engine thread has ended");
        }
    }

    /// Injects a fault (diagnostics mode).
    pub fn debug(&self, command: DebugCommand) {
        self.send(Msg::Debug(command));
    }

    /// Asks the controller for its statistics; `None` if it does not answer in time.
    pub fn stats(&self, timeout: Duration) -> Option<EngineStats> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Msg::Stats(tx));
        rx.recv_timeout(timeout).ok()
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.send(Msg::Shutdown);
            if thread.join().is_err() {
                tracing::error!("the engine thread could not be joined");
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

/// Runs controllers until one ends by being shut down. A controller that panics is replaced by
/// a fresh one (new epoch, empty replay buffer) after a pause.
fn supervise(
    rx: &Receiver<Msg>,
    tx: &Sender<Msg>,
    events: &EventSink,
    mut settings: EngineSettings,
    debug: &DebugOptions,
) {
    let mut crashes = Backoff::new();
    loop {
        let started = Instant::now();
        let run = catch_unwind(AssertUnwindSafe(|| {
            match Controller::start(tx, events, &mut settings, debug) {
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
            // The panic hook logged it, and unwinding dropped the controller, which stopped
            // its threads; a recording in progress is finished by its writer thread.
            Err(_) => tracing::error!("the engine controller panicked; restarting the engine"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            crashes.succeed();
        }
        let delay = crashes.fail();
        events.send(EngineEvent::StateChanged(EngineState {
            replay: ReplayState::Stopped,
            audio: AudioCapture::Unavailable,
            ..EngineState::initial()
        }));
        events.send(EngineEvent::Error {
            message: "Kayıt motoru beklenmedik biçimde durdu; yeniden başlatılıyor.".into(),
            severity: ErrorSeverity::Engine,
        });
        // Wait, but leave at once when the shell shuts the engine down.
        let until = Instant::now() + delay;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Msg::Apply(new)) => settings = new,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
    tracing::info!("engine stopped");
}

/// A number no earlier controller, video thread or recording of this process has used: reports
/// from the threads of a controller that panicked must not be taken for the new one's.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Why a controller's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Shutdown,
    /// It could not be started; the supervisor retries.
    Failed,
}

struct AudioStage {
    pipeline: Option<AudioPipeline>,
    /// Pipelines started so far.
    starts: u64,
    watch: ProgressWatch,
    backoff: Backoff,
    retry_at: Option<Instant>,
    last_status: Option<AudioStatus>,
    inject_panic: Arc<AtomicBool>,
}

struct VideoStage {
    handle: VideoHandle,
    generation: u64,
    /// Frames are being encoded.
    up: bool,
    /// Since when, to tell a healthy thread from one that panics again at once.
    up_since: Option<Instant>,
    /// The thread has shown no sign of life for [`policy::VIDEO_STALL`].
    stalled: bool,
    /// Consecutive failed attempts reported by the video thread.
    failures: u32,
    restart: Backoff,
    /// When to start a new thread after the current one ended.
    respawn_at: Option<Instant>,
}

struct DetectorStage {
    detector: Option<Detector>,
    watch: ProgressWatch,
    retry_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct Recording {
    id: u64,
    path: PathBuf,
}

struct Controller<'a> {
    tx: &'a Sender<Msg>,
    events: &'a EventSink,
    settings: &'a mut EngineSettings,
    debug: &'a DebugOptions,
    started: Instant,
    timeline: Timeline,
    router: Arc<Router>,
    video: VideoStage,
    audio: AudioStage,
    detector: DetectorStage,
    detected: rc_detect::State,
    state: EngineState,
    sent_state: Option<EngineState>,
    /// The engine-level error the user has been shown and not yet seen resolved.
    engine_error: Option<String>,
    recording: Option<Recording>,
    /// Video threads started by this controller.
    video_threads: u64,
    /// Output paths promised to jobs that have not finished.
    reserved: HashSet<PathBuf>,
    jobs: Vec<JoinHandle<()>>,
    last_disk_check: Instant,
    /// Diagnostics: the free space to assume instead of asking Windows.
    pretend_free_space: Option<u64>,
}

fn video_settings(settings: &EngineSettings) -> VideoSettings {
    VideoSettings {
        cursor: if settings.capture_cursor {
            CursorCapture::Shown
        } else {
            CursorCapture::Hidden
        },
        quality: settings.quality,
    }
}

fn detector_config(settings: &EngineSettings) -> DetectorConfig {
    DetectorConfig {
        always_game: settings.always_game.clone(),
        never_game: settings.never_game.clone(),
        ..DetectorConfig::default()
    }
}

fn spawn_video(
    timeline: Timeline,
    settings: VideoSettings,
    router: &Arc<Router>,
    tx: &Sender<Msg>,
    generation: u64,
) -> std::io::Result<VideoHandle> {
    let tx = tx.clone();
    VideoHandle::spawn(timeline, settings, Arc::clone(router), move |event| {
        // A send only fails when the controller is gone, and then nobody needs the event.
        let _ = tx.send(Msg::Video { generation, event });
    })
}

impl<'a> Controller<'a> {
    fn start(
        tx: &'a Sender<Msg>,
        events: &'a EventSink,
        settings: &'a mut EngineSettings,
        debug: &'a DebugOptions,
    ) -> anyhow::Result<Self> {
        let timeline = Timeline::new(epoch_now());
        // The measurement tools map file time back to the clock with these.
        tracing::info!(
            epoch_qpc = timeline.video_epoch().qpc_ticks,
            lag_ticks = timeline.stamp(timeline.video_epoch().qpc_ticks),
            "engine timeline"
        );
        let router_tx = tx.clone();
        let router = Arc::new(Router::new(settings.replay_length, move |event| {
            let _ = router_tx.send(Msg::Router(event));
        })?);
        let generation = next_id();
        let handle = spawn_video(timeline, video_settings(settings), &router, tx, generation)?;
        let now = Instant::now();
        let mut controller = Self {
            tx,
            events,
            settings,
            debug,
            started: now,
            timeline,
            router,
            video: VideoStage {
                handle,
                generation,
                up: false,
                up_since: None,
                stalled: false,
                failures: 0,
                restart: Backoff::new(),
                respawn_at: None,
            },
            audio: AudioStage {
                pipeline: None,
                starts: 0,
                watch: ProgressWatch::new(0, Duration::ZERO),
                backoff: Backoff::new(),
                retry_at: None,
                last_status: None,
                inject_panic: Arc::new(AtomicBool::new(false)),
            },
            detector: DetectorStage {
                detector: None,
                watch: ProgressWatch::new(0, Duration::ZERO),
                retry_at: None,
            },
            detected: rc_detect::State::Desktop,
            state: EngineState::initial(),
            sent_state: None,
            engine_error: None,
            recording: None,
            video_threads: 1,
            reserved: HashSet::new(),
            jobs: Vec::new(),
            last_disk_check: now,
            pretend_free_space: None,
        };
        controller.start_audio();
        controller.start_detector();
        controller.publish();
        Ok(controller)
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn run(&mut self, rx: &Receiver<Msg>) -> End {
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                    self.shutdown(rx);
                    return End::Shutdown;
                }
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.tick();
            self.publish();
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::SaveClip { press_qpc, time } => self.save_clip(press_qpc, time),
            Msg::ToggleRecording { press_qpc, time } => match self.recording.take() {
                Some(recording) => self.stop_recording(&recording, press_qpc),
                None => self.start_recording(time),
            },
            Msg::Apply(settings) => self.apply(settings),
            Msg::Debug(command) => self.inject(command),
            Msg::Stats(reply) => {
                let _ = reply.try_send(self.stats());
            }
            Msg::Detected(state) => self.on_detected(state),
            Msg::Video { generation, event } => {
                if generation == self.video.generation {
                    self.on_video(event);
                }
            }
            Msg::Router(event) => self.on_router(event),
            Msg::ClipDone { path, result } => self.on_clip_done(&path, result),
            Msg::RecordingDone { path, result } => self.on_recording_done(&path, result),
            // Handled by `run`.
            Msg::Shutdown => {}
        }
    }

    // ----- reporting --------------------------------------------------------------------------

    /// Sends the state if it differs from what the shell last saw.
    fn publish(&mut self) {
        self.state.replay = if self.video.stalled {
            ReplayState::Stopped
        } else if self.video.up {
            ReplayState::Running
        } else if self.video.failures >= FAILURES_SHOWN_AS_STOPPED {
            ReplayState::Stopped
        } else {
            ReplayState::Starting
        };
        self.state.recording = if self.recording.is_some() {
            RecordingState::Recording
        } else {
            RecordingState::Idle
        };
        self.state.source = match &self.detected {
            rc_detect::State::Desktop => AudioSource::Desktop,
            rc_detect::State::Game(game) => AudioSource::Game {
                name: game.name.clone(),
            },
        };
        self.state.audio = policy::audio_capture(self.audio.last_status);
        if self.sent_state.as_ref() != Some(&self.state) {
            self.sent_state = Some(self.state.clone());
            self.events
                .send(EngineEvent::StateChanged(self.state.clone()));
        }
    }

    fn operation_error(&self, message: impl Into<String>) {
        self.events.send(EngineEvent::Error {
            message: message.into(),
            severity: ErrorSeverity::Operation,
        });
    }

    /// Reports an engine-level error once; repeats of the same message are not sent again.
    fn engine_error(&mut self, message: &str) {
        if self.engine_error.as_deref() != Some(message) {
            self.engine_error = Some(message.to_owned());
            self.events.send(EngineEvent::Error {
                message: message.to_owned(),
                severity: ErrorSeverity::Engine,
            });
        }
    }

    fn game_name(&self) -> Option<&str> {
        match &self.detected {
            rc_detect::State::Desktop => None,
            rc_detect::State::Game(game) => Some(&game.name),
        }
    }

    /// A path in `dir` that no file and no running job has, reserved until its job reports.
    fn reserve_path(&mut self, dir: &std::path::Path, time: LocalTime) -> PathBuf {
        let stem = policy::file_stem(self.game_name(), time);
        let path = policy::unique_path(dir, &stem, |candidate| {
            self.reserved.contains(candidate) || candidate.exists()
        });
        self.reserved.insert(path.clone());
        path
    }

    // ----- clips ------------------------------------------------------------------------------

    fn save_clip(&mut self, press_qpc: i64, time: LocalTime) {
        if self.router.tracks().video.is_none() {
            self.operation_error("Klip kaydedilemedi: görüntü kaydı henüz başlamadı.");
            return;
        }
        let dir = self.settings.clips_folder.clone();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::error!(dir = %dir.display(), %error, "clip folder cannot be created");
            self.operation_error(format!(
                "Klip kaydedilemedi: klasör oluşturulamadı ({}).",
                dir.display()
            ));
            return;
        }
        let path = self.reserve_path(&dir, time);
        let job = ClipJob {
            press_qpc,
            replay_length: self.settings.replay_length,
            path: path.clone(),
            timeline: self.timeline,
            router: Arc::clone(&self.router),
        };
        let tx = self.tx.clone();
        let done_path = path.clone();
        let spawned = jobs::spawn(
            "rc-clip",
            move || jobs::save_clip(&job),
            move |result| {
                let _ = tx.send(Msg::ClipDone {
                    path: done_path,
                    result,
                });
            },
        );
        match spawned {
            Ok(handle) => self.jobs.push(handle),
            Err(error) => {
                tracing::error!(%error, "clip worker could not be started");
                self.reserved.remove(&path);
                self.operation_error("Klip kaydedilemedi: iş parçacığı başlatılamadı.");
            }
        }
    }

    fn on_clip_done(
        &mut self,
        path: &PathBuf,
        result: Option<Result<rc_mux::ClipSummary, ClipError>>,
    ) {
        self.reserved.remove(path);
        match result {
            Some(Ok(summary)) => {
                self.events.send(EngineEvent::ClipSaved {
                    path: path.clone(),
                    duration: summary.duration,
                });
            }
            Some(Err(error)) => {
                tracing::error!(path = %path.display(), %error, "clip could not be saved");
                self.operation_error(error.user_message());
            }
            None => {
                tracing::error!(path = %path.display(), "the clip worker panicked");
                self.operation_error("Klip kaydedilemedi: beklenmeyen bir hata oluştu.");
            }
        }
    }

    // ----- recordings -------------------------------------------------------------------------

    fn start_recording(&mut self, time: LocalTime) {
        let tracks = self.router.tracks();
        let Some(video) = tracks.video else {
            self.operation_error("Kayıt başlatılamadı: görüntü kaydı henüz başlamadı.");
            return;
        };
        let dir = self.settings.recordings_folder.clone();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::error!(dir = %dir.display(), %error, "recording folder cannot be created");
            self.operation_error(format!(
                "Kayıt başlatılamadı: klasör oluşturulamadı ({}).",
                dir.display()
            ));
            return;
        }
        let free = self.free_space(&dir);
        if !policy::can_start_recording(free) {
            tracing::error!(?free, "not enough free space to start a recording");
            self.operation_error("Kayıt başlatılamadı: diskte yeterli boş yer yok.");
            return;
        }
        // Without a running audio stage the file is video only; when audio comes back the
        // recording moves to a new file that has it.
        let audio = tracks
            .audio
            .filter(|_| self.router.audio_flow() == AudioFlow::Running);
        let path = self.reserve_path(&dir, time);
        let options = self.debug.recording.clone().unwrap_or_default();
        let writer = match RecordingWriter::create(&path, video, audio, options) {
            Ok(writer) => writer,
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "recording file cannot be created");
                self.reserved.remove(&path);
                self.operation_error(format!(
                    "Kayıt başlatılamadı: dosya oluşturulamadı ({error})."
                ));
                return;
            }
        };
        let id = next_id();
        self.router.add_recording(id, writer);
        // The file begins on the key frame this asks for.
        self.video.handle.force_key_frame();
        tracing::info!(id, path = %path.display(), "recording started");
        self.recording = Some(Recording { id, path });
        self.last_disk_check = Instant::now();
    }

    /// Ends `recording` at the QPC instant `at_qpc` and finishes its file on a worker.
    fn stop_recording(&mut self, recording: &Recording, at_qpc: i64) {
        let cut = Cut::at(self.timeline.stamp(at_qpc));
        self.router.stop_recording(recording.id, cut);
        tracing::info!(id = recording.id, ?cut, "recording stopping");
        self.finish_recording(recording, jobs::RECORDING_TAIL_WAIT);
    }

    fn finish_recording(&mut self, recording: &Recording, wait: Duration) {
        let router = Arc::clone(&self.router);
        let tx = self.tx.clone();
        let id = recording.id;
        let work_path = recording.path.clone();
        let done_path = recording.path.clone();
        let spawned = jobs::spawn(
            "rc-rec-finish",
            move || jobs::finish_recording(&router, id, &work_path, wait),
            move |result| {
                let _ = tx.send(Msg::RecordingDone {
                    path: done_path,
                    result,
                });
            },
        );
        match spawned {
            Ok(handle) => self.jobs.push(handle),
            Err(error) => {
                // Dropping the writer makes its own thread finish the file.
                tracing::error!(%error, "recording finisher could not be started");
                drop(self.router.take_recording(id));
                self.reserved.remove(&recording.path);
            }
        }
    }

    fn on_recording_done(
        &mut self,
        path: &PathBuf,
        result: Option<Result<RecordingSummary, rc_mux::Error>>,
    ) {
        self.reserved.remove(path);
        match result {
            Some(Ok(summary)) => {
                self.events.send(EngineEvent::RecordingFinished {
                    path: summary.path,
                    duration: summary.duration,
                });
            }
            // Stopped before its first frame arrived: there is no file and nothing to report.
            Some(Err(rc_mux::Error::NoVideo)) => {
                tracing::info!(path = %path.display(), "recording ended before its first frame");
            }
            Some(Err(error)) => {
                tracing::error!(path = %path.display(), %error, "recording could not be finished");
                self.operation_error(format!(
                    "Kayıt düzgün tamamlanamadı ({error}). Dosyanın yazılan bölümü oynatılabilir."
                ));
            }
            None => {
                tracing::error!(path = %path.display(), "the recording finisher panicked");
                self.operation_error("Kayıt tamamlanırken beklenmeyen bir hata oluştu.");
            }
        }
    }

    fn on_router(&mut self, event: RouterEvent) {
        match event {
            RouterEvent::RecordingStarted {
                id,
                first_video_pts,
            } => {
                tracing::info!(id, first_video_pts, "recording: first frame written");
            }
            RouterEvent::RecordingFailed { id, failure } => {
                tracing::error!(id, ?failure, "recording cannot continue");
                let Some(recording) = self.recording.take_if(|r| r.id == id) else {
                    return;
                };
                self.finish_recording(&recording, Duration::ZERO);
                self.operation_error(match failure {
                    RecordingFailure::QueueFull => {
                        "Disk kayda yetişemedi: kayıt durduruldu, yazılan bölüm kaydedildi."
                    }
                    RecordingFailure::WriterStopped => {
                        "Kayıt dosyasına yazılamadı (disk dolmuş olabilir): kayıt durduruldu."
                    }
                });
            }
        }
    }

    /// Finishes recordings whose stream ended under them and, if the user's recording was one
    /// of them, continues it in a new file.
    fn roll_closed_recordings(&mut self, message: &str) {
        for id in self.router.closed_recordings() {
            // A recording the user already stopped is only waiting for its last packets; its
            // finisher sees it as drained now. The current one continues in a new file.
            if let Some(recording) = self.recording.take_if(|r| r.id == id) {
                self.finish_recording(&recording, Duration::ZERO);
                self.start_recording(sys::local_time());
                if self.recording.is_some() {
                    self.operation_error(message);
                }
            }
        }
    }

    fn free_space(&self, dir: &std::path::Path) -> Option<u64> {
        self.pretend_free_space.or_else(|| sys::free_space(dir))
    }

    fn check_disk(&mut self) {
        if self.recording.is_none() || self.last_disk_check.elapsed() < DISK_CHECK {
            return;
        }
        self.last_disk_check = Instant::now();
        let free = self.free_space(&self.settings.recordings_folder);
        if policy::must_stop_recording(free)
            && let Some(recording) = self.recording.take()
        {
            tracing::error!(?free, "disk space is low; stopping the recording");
            self.stop_recording(&recording, qpc_ticks());
            self.operation_error("Diskte yer azaldı: kayıt durduruldu ve kaydedildi.");
        }
    }

    // ----- video ------------------------------------------------------------------------------

    fn on_video(&mut self, event: VideoEvent) {
        match event {
            VideoEvent::Up { stream } => {
                self.video.up = true;
                self.video.up_since.get_or_insert_with(Instant::now);
                self.video.failures = 0;
                self.engine_error = None;
                if stream == TrackChange::Replaced {
                    self.roll_closed_recordings(
                        "Görüntü kodlayıcı yeniden başlatıldı: kayıt yeni bir dosyada sürüyor.",
                    );
                }
            }
            VideoEvent::Down { reason, failures } => {
                tracing::warn!(%reason, failures, "video stage is down");
                self.video.up = false;
                self.video.up_since = None;
                self.video.failures = failures;
                if failures >= FAILURES_SHOWN_AS_STOPPED {
                    self.engine_error(
                        "Ekran kaydı başlatılamıyor; yeniden deneniyor. Ekran kartı sürücüsünü \
                         denetleyin (ayrıntı günlük dosyasında).",
                    );
                }
            }
            VideoEvent::Exited(VideoExit::Stopped) => {
                self.video.up = false;
                self.video.up_since = None;
            }
            VideoEvent::Exited(VideoExit::Panicked) => {
                self.video.up = false;
                self.video.up_since = None;
                let delay = self.video.restart.fail();
                self.video.failures = self.video.restart.failures();
                tracing::error!(?delay, "the video thread panicked; starting a new one");
                self.video.respawn_at = Some(Instant::now() + delay);
                if self.video.failures >= FAILURES_SHOWN_AS_STOPPED {
                    self.engine_error(
                        "Ekran kaydı beklenmedik biçimde duruyor; yeniden deneniyor \
                         (ayrıntı günlük dosyasında).",
                    );
                }
            }
        }
    }

    fn check_video(&mut self) {
        if let Some(at) = self.video.respawn_at
            && Instant::now() >= at
        {
            self.video.respawn_at = None;
            let generation = next_id();
            match spawn_video(
                self.timeline,
                video_settings(self.settings),
                &self.router,
                self.tx,
                generation,
            ) {
                Ok(handle) => {
                    // The old handle's thread has ended; replacing it joins at once.
                    self.video.handle = handle;
                    self.video.generation = generation;
                    self.video_threads += 1;
                    // A recording that was still waiting for its key frame asks again.
                    if self.router.wants_key_frame() {
                        self.video.handle.force_key_frame();
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "a new video thread could not be started");
                    self.video.respawn_at = Some(Instant::now() + self.video.restart.fail());
                }
            }
            return;
        }
        // A thread that has encoded for a while is healthy: forget earlier panics.
        if self
            .video
            .up_since
            .is_some_and(|since| since.elapsed() >= VIDEO_HEALTHY_AFTER)
        {
            self.video.restart.succeed();
        }
        let silent = ticks_to_duration(qpc_ticks() - self.video.handle.alive_at());
        self.video.stalled = self.video.respawn_at.is_none() && silent > policy::VIDEO_STALL;
        if self.video.stalled {
            self.engine_error("Ekran kaydı yanıt vermiyor. Sürerse uygulamayı yeniden başlatın.");
        }
    }

    // ----- audio ------------------------------------------------------------------------------

    fn wanted_source(&self) -> rc_audio::AudioSource {
        match &self.detected {
            rc_detect::State::Desktop => rc_audio::AudioSource::System,
            rc_detect::State::Game(game) => rc_audio::AudioSource::Game {
                pid: game.audio_pid,
            },
        }
    }

    fn start_audio(&mut self) {
        let anchor = AudioAnchor::at(&self.timeline, qpc_ticks());
        let router = Arc::clone(&self.router);
        let inject = Arc::clone(&self.audio.inject_panic);
        let offset = anchor.pts_offset;
        // Packets are let through only once the router knows about the new stream and the
        // recordings that cannot take it are closed (the pipeline's thread may deliver its
        // first packet before `start_with` returns).
        let gate = Arc::new(AtomicBool::new(false));
        let open = Arc::clone(&gate);
        let options = PipelineOptions {
            initial_source: Some(self.wanted_source()),
            ..PipelineOptions::default()
        };
        let started = AudioPipeline::start_with(
            anchor.epoch,
            options,
            Box::new(move |mut packet| {
                if inject.swap(false, Ordering::Relaxed) {
                    inject_audio_panic();
                }
                if !open.load(Ordering::Acquire) {
                    return;
                }
                packet.pts += offset;
                packet.dts += offset;
                router.audio(packet);
            }),
        );
        match started {
            Ok(pipeline) => {
                // A recording that is running has either the previous pipeline's audio, which
                // this one does not continue, or no audio track at all: it cannot take this
                // stream and moves to a new file.
                let continuity = if self.audio.starts == 0 && self.recording.is_none() {
                    AudioContinuity::First
                } else {
                    AudioContinuity::Restarted
                };
                self.audio.starts += 1;
                tracing::info!(
                    starts = self.audio.starts,
                    pts_offset = offset,
                    "audio pipeline running"
                );
                self.router
                    .set_audio_track(pipeline.track_config(), continuity);
                self.router.set_audio_flow(AudioFlow::Running);
                gate.store(true, Ordering::Release);
                self.audio.last_status = Some(pipeline.status());
                self.audio.watch = ProgressWatch::new(0, self.now());
                self.audio.pipeline = Some(pipeline);
                self.audio.retry_at = None;
                if continuity == AudioContinuity::Restarted {
                    self.roll_closed_recordings(
                        "Ses kaydı yeniden başlatıldı: kayıt yeni bir dosyada sürüyor.",
                    );
                }
            }
            Err(error) => {
                let delay = self.audio.backoff.fail();
                tracing::error!(%error, ?delay, "audio pipeline could not start; recording video only");
                self.audio.retry_at = Some(Instant::now() + delay);
                self.audio.last_status = None;
                self.router.set_audio_flow(AudioFlow::Stopped);
            }
        }
    }

    fn check_audio(&mut self) {
        let Some(pipeline) = &self.audio.pipeline else {
            if self.audio.retry_at.is_none_or(|at| Instant::now() >= at) {
                self.start_audio();
            }
            return;
        };
        let now = self.now();
        let stalled = self.audio.watch.observe(pipeline.stats().packets_out, now);
        if stalled > policy::AUDIO_STALL {
            tracing::error!(
                ?stalled,
                "audio pipeline produces no packets; restarting it"
            );
            self.router.set_audio_flow(AudioFlow::Stopped);
            self.audio.last_status = None;
            if let Some(dead) = self.audio.pipeline.take() {
                // Dropping joins the audio thread, which may be stuck: not on this thread.
                reap("rc-audio-reaper", dead);
            }
            self.start_audio();
            return;
        }
        if stalled.is_zero() {
            self.audio.backoff.succeed();
        }
        let status = pipeline.status();
        if self.audio.last_status != Some(status) {
            match status.fallback {
                Some(fallback) => {
                    tracing::warn!(
                        ?status,
                        ?fallback,
                        "audio: recording system audio instead of the game"
                    );
                }
                None => tracing::info!(?status, "audio source"),
            }
            self.audio.last_status = Some(status);
        }
    }

    // ----- detection --------------------------------------------------------------------------

    fn start_detector(&mut self) {
        let tx = self.tx.clone();
        let started = Detector::start(
            detector_config(self.settings),
            Box::new(move |state| {
                let _ = tx.send(Msg::Detected(state));
            }),
        );
        match started {
            Ok(detector) => {
                self.detector.watch = ProgressWatch::new(detector.polls(), self.now());
                self.detector.detector = Some(detector);
                self.detector.retry_at = None;
            }
            Err(error) => {
                tracing::error!(%error, "game detector could not start; recording system audio");
                self.detector.retry_at = Some(Instant::now() + Duration::from_secs(10));
            }
        }
    }

    fn check_detector(&mut self) {
        let Some(detector) = &self.detector.detector else {
            if self.detector.retry_at.is_none_or(|at| Instant::now() >= at) {
                self.start_detector();
            }
            return;
        };
        let now = self.now();
        if self.detector.watch.observe(detector.polls(), now) > DETECTOR_STALL {
            tracing::error!("game detector stopped polling; restarting it");
            if let Some(dead) = self.detector.detector.take() {
                reap("rc-detect-reaper", dead);
            }
            self.on_detected(rc_detect::State::Desktop);
            self.start_detector();
        }
    }

    fn on_detected(&mut self, state: rc_detect::State) {
        match &state {
            rc_detect::State::Desktop => tracing::info!("no game: recording all system audio"),
            rc_detect::State::Game(game) => tracing::info!(
                name = %game.name,
                pid = game.pid,
                audio_pid = game.audio_pid,
                reason = %game.reason,
                "game detected: recording only its audio"
            ),
        }
        self.detected = state;
        if let Some(pipeline) = &self.audio.pipeline {
            pipeline.set_source(self.wanted_source());
        }
    }

    // ----- settings, health, shutdown ---------------------------------------------------------

    fn apply(&mut self, new: EngineSettings) {
        if new.replay_length != self.settings.replay_length {
            self.router.set_replay_length(new.replay_length);
        }
        if (new.always_game != self.settings.always_game
            || new.never_game != self.settings.never_game)
            && let Some(detector) = &self.detector.detector
        {
            detector.update_config(detector_config(&new));
        }
        let (old_video, new_video) = (video_settings(self.settings), video_settings(&new));
        if new_video.cursor != old_video.cursor {
            self.video
                .handle
                .send(VideoCommand::SetCursor(new_video.cursor));
        }
        if new_video.quality != old_video.quality {
            self.video
                .handle
                .send(VideoCommand::SetQuality(new_video.quality));
        }
        // Folders take effect with the next clip or recording.
        *self.settings = new;
    }

    fn inject(&mut self, command: DebugCommand) {
        tracing::warn!(?command, "injecting a fault");
        match command {
            DebugCommand::Video(fault) => self.video.handle.send(VideoCommand::Fault(fault)),
            DebugCommand::AudioPanic => self.audio.inject_panic.store(true, Ordering::Relaxed),
            DebugCommand::ControllerPanic => inject_controller_panic(),
            DebugCommand::PretendFreeSpace(bytes) => self.pretend_free_space = bytes,
        }
    }

    fn tick(&mut self) {
        self.check_video();
        self.check_audio();
        self.check_detector();
        self.check_disk();
        self.jobs.retain(|job| !job.is_finished());
    }

    fn stats(&self) -> EngineStats {
        EngineStats {
            uptime: self.started.elapsed(),
            state: self.state.clone(),
            video: self.video.handle.stats(),
            video_threads: self.video_threads,
            router: self.router.stats(),
            replay: self.router.replay_stats(),
            audio: self
                .audio
                .pipeline
                .as_ref()
                .map(|p| (p.status(), p.stats())),
            audio_starts: self.audio.starts,
            recording: self
                .recording
                .as_ref()
                .and_then(|r| self.router.recording_stats(r.id)),
        }
    }

    /// Finishes the recording in progress, lets running jobs complete, then stops the stages.
    fn shutdown(&mut self, rx: &Receiver<Msg>) {
        if let Some(recording) = self.recording.take() {
            self.stop_recording(&recording, qpc_ticks());
        }
        // The stages keep running while jobs wait for their last packets and write.
        for job in self.jobs.drain(..) {
            if job.join().is_err() {
                tracing::error!("a worker could not be joined");
            }
        }
        // Their results are in the channel: tell the shell what was saved.
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, Msg::ClipDone { .. } | Msg::RecordingDone { .. }) {
                self.handle(msg);
            }
        }
        self.video.handle.stop();
        self.router.set_audio_flow(AudioFlow::Stopped);
        let (done_tx, done_rx) = mpsc::channel();
        if let Some(pipeline) = self.audio.pipeline.take() {
            let done = done_tx.clone();
            reap_then("rc-audio-reaper", pipeline, move || {
                let _ = done.send(());
            });
        }
        if let Some(detector) = self.detector.detector.take() {
            let done = done_tx.clone();
            reap_then("rc-detect-reaper", detector, move || {
                let _ = done.send(());
            });
        }
        drop(done_tx);
        let deadline = Instant::now() + SHUTDOWN_JOIN;
        while let Ok(()) = done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
        }
        self.video.up = false;
        self.video.failures = FAILURES_SHOWN_AS_STOPPED;
        self.audio.last_status = None;
        self.detected = rc_detect::State::Desktop;
        self.publish();
    }
}

/// Drops `value` on its own thread, for objects whose drop joins a thread that may be stuck.
fn reap<T: Send + 'static>(name: &str, value: T) {
    reap_then(name, value, || {});
}

fn reap_then<T: Send + 'static>(name: &str, value: T, then: impl FnOnce() + Send + 'static) {
    let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
        drop(value);
        then();
    });
    if let Err(error) = spawned {
        // The value was moved into the closure and is dropped with it, on this thread.
        tracing::warn!(%error, "reaper thread could not be started");
    }
}

#[expect(
    clippy::panic,
    reason = "fault injection for the diagnostics mode: proves a dead audio thread is noticed and replaced"
)]
fn inject_audio_panic() -> ! {
    panic!("injected panic on the audio thread");
}

#[expect(
    clippy::panic,
    reason = "fault injection for the diagnostics mode: proves the supervisor restarts the engine"
)]
fn inject_controller_panic() -> ! {
    panic!("injected panic on the engine controller thread");
}
