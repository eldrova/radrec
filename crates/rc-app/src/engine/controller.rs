// ohmyrust:allow CLONE_DENSITY reason="each clone hands an owned sender, path or state to another thread, a few times per user command; none is on a per-frame path"
//! The controller: owns the stages of one engine run (video thread, audio pipeline, game
//! detector, packet router) and turns the shell's commands into work for them.
//!
//! It runs on the supervisor's thread ([`super::real`]) and follows three rules:
//!
//! * **It never touches the disk.** Clips are written by the clip writer, a recording is made,
//!   minded and finished by its own thread.
//! * **It never waits for another thread without a limit.** Stages are started and dropped on
//!   helper threads, and their state is read from what they share, not awaited.
//! * **What it is told through the channel is a hint; what it acts on is shared state.** A
//!   nudge that is lost costs at most one tick.
//!
//! # Clips
//!
//! A clip ends at the key press, but the packets of that instant arrive a little later (the
//! encoder holds frames back, the audio mixer runs behind real time). The controller keeps the
//! request, looks every few milliseconds whether both tracks have reached the press, and then
//! takes the snapshot itself: copying packet references, no I/O. If a track does not get there
//! within what the stages promise ([`policy::clip_wait`]) the clip is cut anyway.
//!
//! # Holes in time
//!
//! When this thread itself did not run for seconds (the machine slept), what its watchdogs
//! measured across the pause proves nothing, and they start over. The video thread and the
//! router deal with the hole in the streams (see [`super::router`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use rc_audio::{AudioFault, AudioStats, AudioStatus};
use rc_capture::{CursorCapture, epoch_now, qpc_ticks};
use rc_detect::DetectorConfig;
use rc_mux::{RecordingOptions, RecordingStats};
use rc_replay::ReplayStats;

use super::audio::AudioStage;
use super::clips::{self, ClipError, ClipJob};
#[cfg(feature = "diagnostics")]
use super::diag::{self, DebugCommand};
use super::policy::{self, Cut, LocalTime};
use super::real::{Host, JOBS_WAIT, Msg, next_id, reap_then};
use super::recording::{self, Continued, Stop, StopCause};
use super::router::{Ended, ReplaySize, Router, RouterStats};
use super::screenshots::ShotJob;
use super::sight::Sight;
use super::stages::{DetectorStage, VideoStage, VideoView};
use super::timeline::{Timeline, ticks_to_duration};
#[cfg(feature = "diagnostics")]
use super::video::VideoFault;
use super::video::{VideoSettings, VideoStats};
use super::{
    AudioSource, EngineEvent, EngineSettings, EngineState, Picture, RecordingState, ReplayState,
    sys,
};
use crate::file_name;

/// How often the controller checks on the stages when nothing else wakes it.
const TICK: Duration = Duration::from_millis(200);
/// How often it looks whether a clip can be cut, while one is waiting.
const CLIP_POLL: Duration = Duration::from_millis(5);
/// Consecutive failures after which a stage that keeps retrying is shown as stopped.
const FAILURES_SHOWN_AS_STOPPED: u32 = 3;
/// Longest wait for the video thread to end at shutdown.
const VIDEO_STOP_WAIT: Duration = Duration::from_secs(3);
/// Longest wait for the audio and detector threads to end at shutdown.
const STAGES_STOP_WAIT: Duration = Duration::from_secs(2);
/// How often the engine's counters go to the log.
const HEALTH_LOG: Duration = Duration::from_secs(300);

/// A point-in-time view of the whole engine, for the log and the diagnostics mode.
#[derive(Debug, Clone)]
pub struct EngineStats {
    pub uptime: Duration,
    pub state: EngineState,
    pub video: VideoStats,
    /// Video threads started so far (1 unless one panicked).
    pub video_threads: u64,
    pub router: RouterStats,
    pub replay: ReplayStats,
    pub audio: Option<(AudioStatus, AudioStats, Option<AudioFault>)>,
    /// Audio pipelines started so far (1 unless one was replaced).
    pub audio_starts: u64,
    /// Audio pipeline starts that never returned.
    pub audio_abandoned: u32,
    pub recording: Option<RecordingStats>,
    /// Clips and recordings being written.
    pub jobs: usize,
}

/// Why a controller's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Shutdown,
    /// It could not be started; the supervisor retries.
    Failed,
}

/// The recording the user has running.
struct Current {
    id: u64,
    /// The way to tell its thread to stop. Dropping it stops the recording too.
    stop: SyncSender<Stop>,
    /// The file exists and whether it has an audio track; `None` until its thread says so.
    ready: Option<recording::Audio>,
    /// It continues an earlier file: shown as recording from the start.
    continuation: bool,
}

/// A clip that has been asked for and waits for its last packets.
struct PendingClip {
    cut: Cut,
    /// When the key was pressed.
    press: Instant,
    /// When the clip is cut even if a track has not reached the press.
    deadline: Instant,
    dir: PathBuf,
    stem: String,
    replay_length: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipCut {
    WhenComplete,
    Now,
}

pub struct Controller<'a> {
    host: &'a mut Host,
    settings: &'a mut EngineSettings,
    started: Instant,
    timeline: Timeline,
    router: Arc<Router>,
    video: VideoStage,
    video_view: VideoView,
    audio: AudioStage,
    detector: DetectorStage,
    detected: rc_detect::State,
    /// Whether the detected game's picture reaches the capture.
    sight: Sight,
    picture: Picture,
    /// The state the shell was last sent (once `sent`).
    state: EngineState,
    sent: bool,
    recording: Option<Current>,
    pending_clips: Vec<PendingClip>,
    last_tick: Instant,
    last_health_log: Instant,
}

fn replay_size(settings: &EngineSettings) -> ReplaySize {
    ReplaySize {
        length: settings.replay_length,
        memory_limit: settings.replay_memory_limit,
    }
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

impl<'a> Controller<'a> {
    pub fn start(host: &'a mut Host, settings: &'a mut EngineSettings) -> anyhow::Result<Self> {
        let timeline = Timeline::new(epoch_now());
        // The measurement tools map file time back to the clock with these.
        tracing::info!(
            epoch_qpc = timeline.video_epoch().qpc_ticks,
            lag_ticks = timeline.stamp(timeline.video_epoch().qpc_ticks),
            "engine timeline"
        );
        let router = Arc::new(Router::new(replay_size(settings))?);
        let video = VideoStage::start(
            timeline,
            video_settings(settings),
            Arc::clone(&router),
            host.tx.clone(),
        )?;
        let audio = AudioStage::new(next_id(), timeline, Arc::clone(&router), host);
        let detector = DetectorStage::new(host.tx.clone());
        let now = Instant::now();
        let mut controller = Self {
            host,
            settings,
            started: now,
            timeline,
            router,
            video,
            video_view: VideoView::default(),
            audio,
            detector,
            detected: rc_detect::State::Desktop,
            sight: Sight::default(),
            picture: Picture::Seen,
            state: EngineState::initial(),
            sent: false,
            recording: None,
            pending_clips: Vec::with_capacity(clips::QUEUE),
            last_tick: now,
            last_health_log: now,
        };
        controller.tick();
        controller.publish();
        Ok(controller)
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn run(&mut self, rx: &Receiver<Msg>) -> End {
        loop {
            let wait = if self.pending_clips.is_empty() {
                TICK
            } else {
                CLIP_POLL
            };
            let handled = match rx.recv_timeout(wait) {
                Ok(msg) => {
                    self.handle(msg);
                    true
                }
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => {
                    self.shutdown(rx);
                    return End::Shutdown;
                }
            };
            if self.host.shutting_down() {
                self.shutdown(rx);
                return End::Shutdown;
            }
            self.cut_clips(ClipCut::WhenComplete);
            if handled || self.last_tick.elapsed() >= TICK {
                self.tick();
            }
            self.publish();
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::SaveClip { press_qpc, time } => self.save_clip(press_qpc, time),
            Msg::ToggleRecording { press_qpc, time } => match self.recording.take() {
                Some(current) => Self::stop_recording(&current, press_qpc, StopCause::User),
                None => {
                    self.start_recording(time, Continued::No);
                }
            },
            Msg::Screenshot { time } => self.save_screenshot(time),
            Msg::Apply(settings) => self.apply(settings),
            // The tick that follows every message reads what changed.
            Msg::Nudge => {}
            Msg::AudioStarted(started) => {
                let wanted = self.wanted_source();
                self.audio.on_started(started, wanted, self.now());
            }
            Msg::RecordingReady { id, audio } => {
                if let Some(current) = self.recording.as_mut().filter(|r| r.id == id) {
                    current.ready = Some(audio);
                }
            }
            Msg::RecordingEnded { id, cause } => self.on_recording_ended(id, cause),
            Msg::RecordingDone(done) => {
                // A recording that could not begin, or whose thread failed, ends here.
                self.recording.take_if(|r| r.id == done.id);
                self.host.recording_done(done);
            }
            Msg::ClipDone(done) => self.host.clip_done(done),
            Msg::ScreenshotDone(done) => self.host.screenshot_done(done),
            Msg::Recovered { path, duration } => self.host.recovered(path, duration),
            #[cfg(feature = "diagnostics")]
            Msg::Debug(command) => self.inject(command),
            #[cfg(feature = "diagnostics")]
            Msg::Stats(reply) => {
                if reply.try_send(self.stats()).is_err() {
                    tracing::debug!("nobody is waiting for the statistics any more");
                }
            }
        }
    }

    // ----- reporting --------------------------------------------------------------------------

    /// Sends the state if it differs from what the shell last saw.
    fn publish(&mut self) {
        let view = self.video_view;
        let mut state = EngineState {
            source: match &self.detected {
                rc_detect::State::Desktop => AudioSource::Desktop,
                rc_detect::State::Game(game) => AudioSource::Game {
                    name: game.name.clone(),
                },
            },
            ..self.state
        };
        state.replay = if view.stalled {
            ReplayState::Stopped
        } else if view.up {
            ReplayState::Running
        } else if view.failures.max(view.panics) >= FAILURES_SHOWN_AS_STOPPED {
            ReplayState::Stopped
        } else {
            ReplayState::Starting
        };
        // A recording is shown once its file exists; one that continues an earlier file is
        // shown without a break.
        let recording = self
            .recording
            .as_ref()
            .is_some_and(|current| current.ready.is_some() || current.continuation);
        state.recording = if recording {
            RecordingState::Recording
        } else {
            RecordingState::Idle
        };
        if let Some(capture) = self.audio.capture() {
            state.audio = capture;
        }
        state.picture = self.picture;
        if !self.sent || state != self.state {
            self.sent = true;
            self.state = state.clone();
            self.host.events.send(EngineEvent::StateChanged(state));
        }
    }

    fn game_name(&self) -> Option<&str> {
        match &self.detected {
            rc_detect::State::Desktop => None,
            rc_detect::State::Game(game) => Some(&game.name),
        }
    }

    // ----- screenshots ------------------------------------------------------------------------

    /// Asks the video thread for a copy of the picture it shows next. The file is named and
    /// placed as a clip would be, in the screenshots folder.
    fn save_screenshot(&mut self, time: LocalTime) {
        if !self.video_view.up {
            self.host
                .operation_error("Screenshot not saved: screen capture is not running.");
            return;
        }
        let job = ShotJob {
            dir: policy::output_dir(
                &self.settings.screenshots_folder,
                self.settings.screenshot_folders,
                self.game_name(),
            ),
            stem: file_name::render(&self.settings.file_name_format, self.game_name(), time),
        };
        if !self.video.screenshot(job, self.host.shots.sender()) {
            self.host
                .operation_error("Screenshot not saved: the previous one is still being taken.");
        }
    }

    // ----- clips ------------------------------------------------------------------------------

    fn save_clip(&mut self, press_qpc: i64, time: LocalTime) {
        if self.router.newest_video_pts().is_none() {
            self.host
                .operation_error("Clip not saved: video capture has not started yet.");
            return;
        }
        if self.pending_clips.len() >= clips::QUEUE {
            self.host.operation_error(ClipError::Busy.user_message());
            return;
        }
        let now = Instant::now();
        let press = now
            .checked_sub(ticks_to_duration(qpc_ticks().saturating_sub(press_qpc)))
            .unwrap_or(now);
        self.pending_clips.push(PendingClip {
            cut: Cut::at(self.timeline.stamp(press_qpc)),
            press,
            deadline: press + policy::clip_wait(self.audio.delivery_latency()),
            dir: policy::output_dir(
                &self.settings.clips_folder,
                self.settings.video_folders,
                self.game_name(),
            ),
            stem: file_name::render(&self.settings.file_name_format, self.game_name(), time),
            replay_length: self.settings.replay_length,
        });
        self.host.pending_clips = self.pending_clips.len();
    }

    /// Cuts the clips whose last packets have arrived, or whose wait is over.
    fn cut_clips(&mut self, when: ClipCut) {
        if self.pending_clips.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut index = 0;
        while let Some(clip) = self.pending_clips.get(index) {
            if when == ClipCut::Now || now >= clip.deadline || self.router.reached(clip.cut) {
                let clip = self.pending_clips.remove(index);
                self.host.pending_clips = self.pending_clips.len();
                self.cut_clip(clip);
            } else {
                index += 1;
            }
        }
    }

    fn cut_clip(&mut self, clip: PendingClip) {
        let waited = clip.press.elapsed();
        if !self.router.reached(clip.cut) {
            tracing::warn!(
                ?waited,
                video = ?self.router.newest_video_pts(),
                audio = ?self.router.newest_audio_end(),
                cut = ?clip.cut,
                "clip: the tracks did not reach the press time; saving what there is"
            );
        }
        let submitted = match self.router.snapshot(clip.replay_length, clip.cut) {
            Ok(snapshot) => {
                let duration = snapshot.clip.video_duration(snapshot.video.timescale);
                self.host
                    .clips
                    .submit(ClipJob {
                        snapshot,
                        dir: clip.dir,
                        stem: clip.stem,
                        waited,
                    })
                    .map(|()| duration)
            }
            Err(error) => {
                tracing::error!(%error, "clip: nothing to save");
                Err(ClipError::NothingBuffered)
            }
        };
        match submitted {
            Ok(duration) => {
                self.host.jobs += 1;
                self.host
                    .events
                    .send(EngineEvent::ClipCaptured { duration });
            }
            Err(error) => {
                tracing::error!(%error, "clip could not be saved");
                self.host.operation_error(error.user_message());
            }
        }
    }

    // ----- recordings -------------------------------------------------------------------------

    fn recording_options(&self) -> RecordingOptions {
        #[cfg(feature = "diagnostics")]
        if let Some(options) = &self.host.debug.recording {
            return options.clone();
        }
        RecordingOptions::default()
    }

    /// Starts a recording's thread. Returns whether it could be started.
    fn start_recording(&mut self, time: LocalTime, continues: Continued) -> bool {
        let id = next_id();
        let (stop, stop_requests) = mpsc::sync_channel(1);
        let job = recording::Job {
            id,
            dir: policy::output_dir(
                &self.settings.recordings_folder,
                self.settings.video_folders,
                self.game_name(),
            ),
            stem: file_name::render(&self.settings.file_name_format, self.game_name(), time),
            timeline: self.timeline,
            router: Arc::clone(&self.router),
            options: self.recording_options(),
            names: self.host.names.clone(),
            results: self.host.tx.clone(),
            stop: stop_requests,
            #[cfg(feature = "diagnostics")]
            faults: Arc::clone(&self.host.faults),
        };
        match recording::spawn(job) {
            Ok(()) => {
                self.host.jobs += 1;
                self.recording = Some(Current {
                    id,
                    stop,
                    ready: None,
                    continuation: continues == Continued::InNewFile,
                });
                true
            }
            Err(error) => {
                tracing::error!(%error, "the recording thread could not be started");
                self.host
                    .operation_error("Recording not started: its thread could not be started.");
                false
            }
        }
    }

    /// Tells a recording's thread to end the file at the QPC instant `at_qpc`.
    fn stop_recording(current: &Current, at_qpc: i64, cause: StopCause) {
        // The only request this recording ever gets, so the one slot is free; a thread that
        // has already ended needs none.
        if current.stop.try_send(Stop { at_qpc, cause }).is_err() {
            tracing::debug!(id = current.id, "the recording had already ended");
        }
    }

    /// Ends the running recording and continues in a new file.
    fn roll_recording(&mut self, cause: StopCause) {
        if let Some(current) = self.recording.take() {
            Self::stop_recording(&current, qpc_ticks(), cause);
            if self.start_recording(sys::local_time(), Continued::InNewFile) {
                self.host.continued.insert(current.id);
            }
        }
    }

    /// A recording stopped by itself; its thread is finishing the file.
    fn on_recording_ended(&mut self, id: u64, cause: StopCause) {
        if self.recording.take_if(|r| r.id == id).is_none() {
            return;
        }
        // A new encoder stream cannot go into the old file, but the recording itself can go
        // on: in a new file. Every other end is final and reported as what it was.
        if cause == StopCause::Ended(Ended::StreamReplaced)
            && self.start_recording(sys::local_time(), Continued::InNewFile)
        {
            self.host.continued.insert(id);
        }
    }

    // ----- settings and health ----------------------------------------------------------------

    fn wanted_source(&self) -> rc_audio::AudioSource {
        match &self.detected {
            rc_detect::State::Desktop => rc_audio::AudioSource::System,
            rc_detect::State::Game(game) => rc_audio::AudioSource::Game {
                pid: game.audio_pid,
            },
        }
    }

    fn apply(&mut self, new: EngineSettings) {
        if replay_size(&new) != replay_size(self.settings) {
            self.router.set_replay_size(replay_size(&new));
        }
        if new.always_game != self.settings.always_game
            || new.never_game != self.settings.never_game
        {
            self.detector.update(detector_config(&new));
        }
        if video_settings(&new) != video_settings(self.settings) {
            self.video.set(video_settings(&new));
        }
        // Folders take effect with the next clip or recording.
        *self.settings = new;
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let away = now.duration_since(self.last_tick);
        self.last_tick = now;
        if away > policy::WATCHER_SUSPENDED {
            tracing::warn!(
                ?away,
                "the controller did not run for a while (sleep, or a frozen process); its \
                 watchdogs start over"
            );
            self.audio.rearm(self.now());
            self.video.rearm();
            self.detector.rearm();
        }

        self.video_view = self.video.tick();
        let view = self.video_view;
        if view.stalled {
            self.host.engine_error(
                "Screen capture is not responding. If this continues, restart the app.",
            );
        } else if view.up {
            self.host.engine_recovered();
        } else if view.panics >= FAILURES_SHOWN_AS_STOPPED {
            self.host.engine_error(
                "Screen capture keeps stopping unexpectedly; retrying (details in the log \
                 file).",
            );
        } else if view.failures >= FAILURES_SHOWN_AS_STOPPED {
            self.host.engine_error(
                "Screen capture cannot be started; retrying. Check the graphics driver (details \
                 in the log file).",
            );
        }

        let settings = &*self.settings;
        let detected = self.detector.tick(|| detector_config(settings));
        if detected != self.detected {
            match &detected {
                rc_detect::State::Desktop => tracing::info!("no game: recording all system audio"),
                rc_detect::State::Game(game) => tracing::info!(
                    name = %game.name,
                    pid = game.pid,
                    audio_pid = game.audio_pid,
                    reason = %game.reason,
                    "game detected: recording only its audio"
                ),
            }
            self.detected = detected;
        }

        let game = match &self.detected {
            rc_detect::State::Desktop => None,
            rc_detect::State::Game(game) => Some((game.pid, game.name.as_str())),
        };
        let video = &self.video;
        self.picture = self
            .sight
            .tick(game, || view.up.then(|| video.stats().capture), now);
        self.video.watch_updates(self.sight.watch());

        let wanted = self.wanted_source();
        self.audio.tick(wanted, self.now());
        // A file made while there was no audio has no audio track; now that there is audio,
        // the recording goes on in a file that has one.
        if self.audio.status().is_some()
            && self
                .recording
                .as_ref()
                .is_some_and(|current| current.ready == Some(recording::Audio::Absent))
        {
            self.roll_recording(StopCause::AudioArrived);
        }

        if self.last_health_log.elapsed() >= HEALTH_LOG {
            self.last_health_log = now;
            self.log_health();
        }
    }

    fn stats(&self) -> EngineStats {
        EngineStats {
            uptime: self.started.elapsed(),
            state: self.state.clone(),
            video: self.video.stats(),
            video_threads: self.video.threads(),
            router: self.router.stats(),
            replay: self.router.replay_stats(),
            audio: self.audio.stats(),
            audio_starts: self.audio.starts(),
            audio_abandoned: self.audio.abandoned_starts(),
            recording: self
                .recording
                .as_ref()
                .and_then(|r| self.router.recording_stats(r.id)),
            jobs: self.host.jobs,
        }
    }

    /// One line of counters, so a problem that happened hours ago can be found in the log.
    fn log_health(&self) {
        let stats = self.stats();
        let (video, router) = (&stats.video, &stats.router);
        let audio = stats.audio.as_ref();
        tracing::info!(
            uptime_s = stats.uptime.as_secs(),
            replay = ?stats.state.replay,
            audio = ?stats.state.audio,
            audio_fault = ?audio.and_then(|(_, _, fault)| *fault),
            audio_breaks = audio.map_or(0, |(_, counters, _)| counters.timeline_breaks),
            audio_encoder_errors = audio.map_or(0, |(_, counters, _)| counters.encoder_errors),
            recording_queued_bytes = stats.recording.map_or(0, |recording| recording.queued_bytes),
            submitted = video.submitted,
            overloaded = video.overloaded,
            skipped_late = video.skipped_late,
            rebuilds = video.rebuilds,
            video_gaps = video.gaps,
            max_late_us = video.max_lateness_us,
            slow_phases = ?video.phases.slow,
            max_phase_us = ?video.phases.max_us,
            deferred = router.deferred,
            lost_packets = router.lost_packets,
            stale_audio = router.stale_audio,
            gaps = router.gaps,
            replay_ms = stats.replay.duration_held.as_millis(),
            replay_bytes = stats.replay.bytes_held(),
            video_threads = stats.video_threads,
            audio_starts = stats.audio_starts,
            audio_abandoned = stats.audio_abandoned,
            jobs = stats.jobs,
            "engine health"
        );
    }

    #[cfg(feature = "diagnostics")]
    fn inject(&mut self, command: DebugCommand) {
        tracing::warn!(?command, "injecting a fault");
        let faults = &self.host.faults;
        match command {
            DebugCommand::Video(fault) => self.video.inject(fault),
            DebugCommand::AudioPanic => faults.panic_on_audio_thread(),
            DebugCommand::AudioHang(length) => faults.hang_audio_thread(length),
            DebugCommand::AudioStartDelay(length) => faults.delay_audio_start(length),
            DebugCommand::ControllerPanic => diag::injected_panic("the engine controller thread"),
            DebugCommand::Suspend(length) => {
                // All three stop within one frame of each other and wake together, as they do
                // around a sleep.
                self.video.inject(VideoFault::Freeze(length));
                faults.hang_audio_thread(length);
                std::thread::sleep(length);
            }
            DebugCommand::HoldRouter(length) => {
                let router = Arc::clone(&self.router);
                let held = std::thread::Builder::new()
                    .name("rc-diag-hold".into())
                    .spawn(move || router.hold(length));
                if let Err(error) = held {
                    tracing::error!(%error, "the lock-holding thread could not be started");
                }
            }
            DebugCommand::PretendFreeSpace(bytes) => faults.pretend_free_space(bytes),
        }
    }

    // ----- shutdown ---------------------------------------------------------------------------

    /// Finishes the recording in progress, lets running jobs complete, then stops the stages.
    /// Every wait in here has a limit.
    fn shutdown(&mut self, rx: &Receiver<Msg>) {
        if let Some(current) = self.recording.take() {
            Self::stop_recording(&current, qpc_ticks(), StopCause::Shutdown);
        }
        self.cut_clips(ClipCut::Now);
        // The stages keep running while the workers wait for their last packets and write.
        let deadline = Instant::now() + JOBS_WAIT;
        while self.host.jobs > 0 {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Msg::ClipDone(done)) => self.host.clip_done(done),
                Ok(Msg::RecordingDone(done)) => self.host.recording_done(done),
                Ok(Msg::Recovered { path, duration }) => self.host.recovered(path, duration),
                Ok(Msg::AudioStarted(started)) => started.discard(),
                Ok(_) => {}
                Err(_) => {
                    tracing::error!(
                        jobs = self.host.jobs,
                        "clips or recordings are still being written; not waiting any longer"
                    );
                    break;
                }
            }
        }
        if !self.video.stop(VIDEO_STOP_WAIT) {
            tracing::error!("the video thread did not stop in time; leaving it behind");
        }
        // Dropping either joins its thread, so one reaper thread does both; the sender is
        // dropped when they are gone, and "disconnected" is the good outcome.
        let (done, stopped) = mpsc::sync_channel::<()>(1);
        let stages = (self.audio.stop(), self.detector.take());
        reap_then("rc-stage-reaper", stages, move || drop(done));
        if stopped.recv_timeout(STAGES_STOP_WAIT) == Err(RecvTimeoutError::Timeout) {
            tracing::error!("the audio or detector thread did not stop in time; leaving it behind");
        }
    }
}
