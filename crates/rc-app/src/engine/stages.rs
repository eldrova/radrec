//! The video thread and the game detector as the controller keeps them: started, watched and
//! replaced, without ever being waited for.
//!
//! Neither stage sends its state through the channel. The controller reads it, on every tick
//! and whenever it is nudged, from what the stage shares ([`VideoHandle::status`],
//! `Detector::current`). A message that is dropped or arrives late therefore cannot leave the
//! controller with a wrong picture.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use rc_capture::{UpdateWatch, qpc_ticks};
use rc_detect::{Detector, DetectorConfig};

use super::policy::{self, Backoff};
use super::real::{Msg, nudge, reap};
use super::router::Router;
use super::screenshots::{ShotJob, ShotSender};
use super::timeline::{Timeline, ticks_to_duration};
#[cfg(feature = "diagnostics")]
use super::video::VideoFault;
use super::video::{VideoExit, VideoHandle, VideoSettings, VideoStats};

/// A video thread that has encoded this long is no longer considered to be crash-looping.
const VIDEO_HEALTHY_AFTER: Duration = Duration::from_secs(30);

/// How the video stage is doing, as of the last [`VideoStage::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoView {
    /// Frames are being encoded.
    pub up: bool,
    /// Consecutive failed attempts of the thread to build its stage.
    pub failures: u32,
    /// Consecutive panics of the video thread.
    pub panics: u32,
    /// The thread has shown no sign of life for [`policy::VIDEO_STALL`].
    pub stalled: bool,
}

pub struct VideoStage {
    handle: VideoHandle,
    timeline: Timeline,
    router: Arc<Router>,
    results: SyncSender<Msg>,
    settings: VideoSettings,
    /// What [`VideoStage::watch_updates`] last asked for; a new thread is told too.
    watch: UpdateWatch,
    /// The first slot no video thread of this engine has encoded; see [`VideoHandle::spawn`].
    next_slot: Arc<AtomicU64>,
    /// Video threads started so far.
    threads: u64,
    /// Since when frames are being encoded.
    up_since: Option<Instant>,
    panics: Backoff,
    /// When to start a new thread after the current one ended.
    respawn_at: Option<Instant>,
    /// No stall is reported before this instant.
    grace_until: Option<Instant>,
}

fn spawn_video(
    timeline: Timeline,
    settings: VideoSettings,
    router: &Arc<Router>,
    next_slot: &Arc<AtomicU64>,
    results: &SyncSender<Msg>,
) -> std::io::Result<VideoHandle> {
    let results = results.clone();
    VideoHandle::spawn(
        timeline,
        settings,
        Arc::clone(router),
        Arc::clone(next_slot),
        move || nudge(&results),
    )
}

impl VideoStage {
    pub fn start(
        timeline: Timeline,
        settings: VideoSettings,
        router: Arc<Router>,
        results: SyncSender<Msg>,
    ) -> std::io::Result<Self> {
        let next_slot = Arc::new(AtomicU64::new(0));
        let handle = spawn_video(timeline, settings, &router, &next_slot, &results)?;
        Ok(Self {
            handle,
            timeline,
            router,
            results,
            settings,
            watch: UpdateWatch::Off,
            next_slot,
            threads: 1,
            up_since: None,
            panics: Backoff::new(),
            respawn_at: None,
            grace_until: None,
        })
    }

    pub fn set(&mut self, settings: VideoSettings) {
        self.settings = settings;
        self.handle.set(settings);
    }

    /// See [`VideoHandle::watch_updates`]; cheap, may be called on every tick.
    pub fn watch_updates(&mut self, watch: UpdateWatch) {
        if watch != self.watch {
            self.watch = watch;
            self.handle.watch_updates(watch);
        }
    }

    /// See [`VideoHandle::screenshot`].
    pub fn screenshot(&self, job: ShotJob, writer: ShotSender) -> bool {
        self.handle.screenshot(job, writer)
    }

    #[cfg(feature = "diagnostics")]
    pub fn inject(&self, fault: VideoFault) {
        self.handle.inject(fault);
    }

    pub fn stats(&self) -> VideoStats {
        self.handle.stats()
    }

    pub fn threads(&self) -> u64 {
        self.threads
    }

    /// The controller was not looking for a while: what it sees now proves no stall.
    pub fn rearm(&mut self) {
        self.grace_until = Some(Instant::now() + policy::VIDEO_STALL);
    }

    /// Looks at the thread, and replaces it when it has ended by panicking.
    pub fn tick(&mut self) -> VideoView {
        let status = self.handle.status();
        let now = Instant::now();
        if let Some(exit) = status.exit {
            self.up_since = None;
            if exit == VideoExit::Panicked && self.respawn_at.is_none() {
                let delay = self.panics.fail();
                tracing::error!(?delay, "the video thread panicked; starting a new one");
                self.respawn_at = Some(now + delay);
            }
            if self.respawn_at.is_some_and(|at| now >= at) {
                // The new thread continues at the present slot (`next_slot`), and finds the
                // key frame requests the old one did not serve in the router.
                match spawn_video(
                    self.timeline,
                    self.settings,
                    &self.router,
                    &self.next_slot,
                    &self.results,
                ) {
                    Ok(handle) => {
                        handle.watch_updates(self.watch);
                        self.handle = handle;
                        self.threads += 1;
                        self.respawn_at = None;
                    }
                    Err(error) => {
                        tracing::error!(%error, "a new video thread could not be started");
                        self.respawn_at = Some(now + self.panics.fail());
                    }
                }
            }
            return VideoView {
                panics: self.panics.failures(),
                ..VideoView::default()
            };
        }
        if status.up {
            let since = *self.up_since.get_or_insert(now);
            // A thread that has encoded for a while is healthy: forget earlier panics.
            if now.duration_since(since) >= VIDEO_HEALTHY_AFTER {
                self.panics.succeed();
            }
        } else {
            self.up_since = None;
        }
        let silent = ticks_to_duration(qpc_ticks().saturating_sub(self.handle.alive_at()));
        let in_grace = self.grace_until.is_some_and(|until| now < until);
        VideoView {
            up: status.up,
            failures: status.failures,
            panics: self.panics.failures(),
            stalled: silent > policy::VIDEO_STALL && !in_grace,
        }
    }

    /// Asks the thread to stop and waits up to `timeout`. Returns whether it stopped.
    pub fn stop(&mut self, timeout: Duration) -> bool {
        self.respawn_at = None;
        self.handle.stop();
        self.handle.wait(timeout)
    }
}

/// A detector that completes no poll for this long is replaced (its longest interval is 5 s).
const DETECTOR_STALL: Duration = Duration::from_secs(30);
/// The first poll follows a scan of the installed games, which may take a while.
const DETECTOR_FIRST_POLL: Duration = Duration::from_secs(120);
/// After this many replacements in a row the detector stays off (system audio is recorded)
/// rather than leave one more stuck thread behind each time.
const MAX_DETECTOR_REPLACEMENTS: u32 = 5;
const DETECTOR_RETRY: Duration = Duration::from_secs(10);

/// Dropping the stage lets go of its detector on a reaper thread (its drop joins a thread).
pub struct DetectorStage {
    detector: Option<Detector>,
    results: SyncSender<Msg>,
    started: Instant,
    retry_at: Option<Instant>,
    /// Replacements since a detector last ran well.
    replacements: u32,
    /// What the library reported when last looked at, to log changes once.
    seen_restarts: u64,
    seen_callback_panics: u64,
    grace_until: Option<Instant>,
}

impl DetectorStage {
    pub fn new(results: SyncSender<Msg>) -> Self {
        Self {
            detector: None,
            results,
            started: Instant::now(),
            retry_at: None,
            replacements: 0,
            seen_restarts: 0,
            seen_callback_panics: 0,
            grace_until: None,
        }
    }

    fn start(&mut self, config: DetectorConfig) {
        let results = self.results.clone();
        // The callback only wakes the controller, which then reads `Detector::current`.
        match Detector::start(config, Box::new(move |_state| nudge(&results))) {
            Ok(detector) => {
                self.detector = Some(detector);
                self.started = Instant::now();
                self.seen_restarts = 0;
                self.seen_callback_panics = 0;
                self.retry_at = None;
            }
            Err(error) => {
                tracing::error!(%error, "game detector could not start; recording system audio");
                self.retry_at = Some(Instant::now() + DETECTOR_RETRY);
            }
        }
    }

    fn replace(&mut self, why: &str) {
        self.replacements += 1;
        tracing::error!(
            why,
            replacements = self.replacements,
            "replacing the game detector"
        );
        if let Some(dead) = self.detector.take() {
            reap("rc-detect-reaper", dead);
        }
        if self.replacements >= MAX_DETECTOR_REPLACEMENTS {
            tracing::error!("game detection stays off: the detector keeps failing");
        }
        self.retry_at = Some(Instant::now() + DETECTOR_RETRY);
    }

    pub fn rearm(&mut self) {
        self.grace_until = Some(Instant::now() + DETECTOR_STALL);
    }

    /// Replaces the user's lists.
    pub fn update(&mut self, config: DetectorConfig) {
        // The detector takes commands through a bounded queue it empties at every poll; one
        // that has stopped polling would make this wait, so it is replaced instead.
        match &self.detector {
            Some(detector) if self.stall(detector).is_none() => detector.update_config(config),
            Some(_) => {
                self.replace("it does not take the new settings");
            }
            None => {}
        }
    }

    /// Why `detector` counts as dead, if it does.
    fn stall(&self, detector: &Detector) -> Option<&'static str> {
        if !detector.is_alive() {
            return Some("its thread has ended");
        }
        if self.grace_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        match detector.last_poll_age() {
            Some(age) if age > DETECTOR_STALL => Some("it stopped polling"),
            None if self.started.elapsed() > DETECTOR_FIRST_POLL => Some("it never polled"),
            _ => None,
        }
    }

    /// Checks the detector, (re)starts it when due, and returns its latest decision
    /// (`Desktop` while none is running).
    pub fn tick(&mut self, config: impl FnOnce() -> DetectorConfig) -> rc_detect::State {
        let Some(detector) = &self.detector else {
            if self.replacements < MAX_DETECTOR_REPLACEMENTS
                && self.retry_at.is_none_or(|at| Instant::now() >= at)
            {
                self.start(config());
            }
            return rc_detect::State::Desktop;
        };
        if let Some(why) = self.stall(detector) {
            self.replace(why);
            return rc_detect::State::Desktop;
        }
        let (restarts, callback_panics) = (detector.restarts(), detector.callback_panics());
        if restarts != self.seen_restarts || callback_panics != self.seen_callback_panics {
            tracing::warn!(
                restarts,
                callback_panics,
                "the game detector recovered from a failure of its own"
            );
            self.seen_restarts = restarts;
            self.seen_callback_panics = callback_panics;
        }
        if self.replacements > 0
            && self.started.elapsed() > DETECTOR_FIRST_POLL
            && detector.last_poll_age().is_some()
        {
            self.replacements = 0;
        }
        detector.current()
    }

    /// Takes the detector out, to be dropped where that may block.
    pub fn take(&mut self) -> Option<Detector> {
        self.replacements = MAX_DETECTOR_REPLACEMENTS;
        self.detector.take()
    }
}

impl Drop for DetectorStage {
    fn drop(&mut self) {
        if let Some(detector) = self.detector.take() {
            reap("rc-detect-reaper", detector);
        }
    }
}
