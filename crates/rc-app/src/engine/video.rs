//! The video thread: owns the Direct3D device, the monitor capture and the AV1 encoder, and
//! turns one captured frame per 60 Hz slot into packets for the [`Router`].
//!
//! ```text
//! loop:  next_frame ─▶ submit(texture, slot, keep-alive) ─▶ poll… ─▶ feed.packet(packet)
//! ```
//!
//! The thread runs at raised priority and waits for nothing but the slot timer and the
//! encoder: packets go to the router through a [`Feed`], which never blocks; settings and the
//! key-frame request are read from atomics; statistics are published with a `try_lock`.
//! Where each pass of the loop spends its time is measured ([`super::phases`]).
//!
//! # Slots
//!
//! Slot `n` is due `n / 60` s after the engine's epoch and becomes the frame with
//! `pts = n * 1000`. A capture that starts at any time after the epoch (the first one, one
//! rebuilt after a failure, one started by a new video thread after a panic) begins with the
//! slot that is due next, never with slot 0: the slots that passed are simply not part of the
//! stream.
//!
//! # Failure handling
//!
//! * **Encoder overloaded**: one frame is dropped. Packet timestamps come from the slot number,
//!   so the next packet is simply two frames after the previous one, and the muxers and the
//!   replay buffer honour timestamps rather than counting frames.
//! * **Any other encoder error, or the capture reporting a lost device**: the encoder is
//!   dropped, a new device and encoder are built and the capture is moved to the new device,
//!   with back-off, for as long as it takes. Slots whose time has passed are skipped, not
//!   encoded.
//! * **The loop stood still for longer than [`policy::TIMELINE_GAP`]** (the machine slept, the
//!   process was frozen): the router is told ([`Router::gap`]), the capture is started again
//!   at the present and the stage is rebuilt. Nothing is encoded for the slots in between.
//! * **A different sequence header after a rebuild**: the router empties the replay buffer and
//!   ends running recordings (see [`TrackChange::Replaced`]).
//! * **A key frame was asked for and the encoder broke before taking it**: the request is a
//!   counter in the router that this thread compares with what it has served, so it is still
//!   there for the next encoder, or the next video thread.
//! * **A panic**: caught at the thread boundary and reported; the controller starts a new
//!   video thread, which continues at the present slot.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rc_amf::{AmfRuntime, Av1Encoder, EncoderStats, FrameType};
use rc_capture::{
    CaptureConfig, CursorCapture, FirstSlot, GraphicsDevice, MonitorCapture, qpc_ticks,
};
use rc_core::{OutputFormat, TICKS_PER_SECOND};

use super::gpu_priority;
use super::phases::{self, Pass, PassTicks, Phase, PhaseClock, PhaseStats};
use super::policy::{self, Backoff, FrameAction};
use super::quality;
use super::router::{Feed, Router, TrackChange};
use super::timeline::{FRAME_PTS, Timeline, duration_to_ticks};
use crate::config::Quality;

/// The settings the video stage is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSettings {
    pub cursor: CursorCapture,
    pub quality: Quality,
}

impl VideoSettings {
    /// One number for an atomic: the quality level's position, and a bit for the cursor.
    fn pack(self) -> u32 {
        let quality = Quality::ALL
            .iter()
            .position(|quality| *quality == self.quality)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0);
        let cursor = u32::from(self.cursor == CursorCapture::Shown);
        quality << 1 | cursor
    }

    fn unpack(packed: u32) -> Self {
        let quality = usize::try_from(packed >> 1)
            .ok()
            .and_then(|index| Quality::ALL.get(index).copied())
            .unwrap_or_default();
        Self {
            cursor: if packed & 1 == 1 {
                CursorCapture::Shown
            } else {
                CursorCapture::Hidden
            },
            quality,
        }
    }
}

/// Failures the diagnostics mode can inject to exercise the recovery paths.
#[cfg(feature = "diagnostics")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFault {
    /// Passed to the capture stage (`DeviceLost`, `ItemClosed`, `SessionFailure`).
    Capture(rc_capture::Fault),
    /// Behave as if the encoder returned a fatal error.
    Encoder,
    /// Panic on the video thread.
    Panic,
    /// Stand still for this long, as the thread does while the machine sleeps.
    Freeze(Duration),
}

/// What the controller reads to know how the video stage is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStatus {
    /// Frames are being encoded.
    pub up: bool,
    /// Consecutive failed attempts to (re)build the stage.
    pub failures: u32,
    /// Set when the thread has ended.
    pub exit: Option<VideoExit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoExit {
    /// Asked to stop.
    Stopped,
    /// Panicked; the panic hook has logged where.
    Panicked,
}

/// Counters for diagnostics, refreshed once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoStats {
    /// Frames the encoder accepted.
    pub submitted: u64,
    /// Frames dropped because the encoder could not take them in time.
    pub overloaded: u64,
    /// Slots not encoded because they were delivered too late (see `policy::frame_action`).
    pub skipped_late: u64,
    /// Times the device and encoder were rebuilt after a failure.
    pub rebuilds: u64,
    /// Times the stage was restarted after standing still for longer than the timeline
    /// tolerates.
    pub gaps: u64,
    /// Worst lateness of an encoded slot, in microseconds.
    pub max_lateness_us: u64,
    /// Input textures the encoder holds right now.
    pub encoder_holds: u64,
    pub pool_textures: usize,
    pub phases: PhaseStats,
    pub capture: rc_capture::Stats,
    pub encoder: EncoderStats,
    pub gpu: Option<gpu_priority::Outcome>,
}

const EXIT_STOPPED: u8 = 1;
const EXIT_PANICKED: u8 = 2;

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    /// The settings the controller wants, packed ([`VideoSettings::pack`]).
    wanted: AtomicU32,
    /// QPC time of the thread's last sign of life.
    alive_at: AtomicI64,
    up: AtomicBool,
    failures: AtomicU32,
    /// 0 while the thread runs.
    exit: AtomicU8,
    submitted: AtomicU64,
    overloaded: AtomicU64,
    skipped_late: AtomicU64,
    rebuilds: AtomicU64,
    gaps: AtomicU64,
    stats: Mutex<VideoStats>,
}

impl Shared {
    fn touch(&self) {
        self.alive_at.store(qpc_ticks(), Ordering::Release);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn wanted(&self) -> VideoSettings {
        VideoSettings::unpack(self.wanted.load(Ordering::Acquire))
    }
}

/// The running video thread. Dropping the handle asks the thread to stop and does not wait
/// for it: a thread that is stuck in a driver call must not take its owner with it.
#[derive(Debug)]
pub struct VideoHandle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    #[cfg(feature = "diagnostics")]
    faults: std::sync::mpsc::SyncSender<VideoFault>,
}

impl VideoHandle {
    /// Starts the video thread.
    ///
    /// `next_slot` is the first slot index this timeline has not encoded yet; it is shared
    /// with every video thread of the engine so a new one never repeats a slot. `on_change`
    /// is called on the video thread whenever [`VideoHandle::status`] changes and must only
    /// wake somebody up.
    pub fn spawn(
        timeline: Timeline,
        settings: VideoSettings,
        router: Arc<Router>,
        next_slot: Arc<AtomicU64>,
        on_change: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            wanted: AtomicU32::new(settings.pack()),
            alive_at: AtomicI64::new(qpc_ticks()),
            up: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            exit: AtomicU8::new(0),
            submitted: AtomicU64::new(0),
            overloaded: AtomicU64::new(0),
            skipped_late: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
            stats: Mutex::new(VideoStats::default()),
        });
        #[cfg(feature = "diagnostics")]
        let (faults, fault_receiver) = std::sync::mpsc::sync_channel(8);
        let thread_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rc-video".into())
            .spawn(move || {
                let mut worker = Worker {
                    timeline,
                    feed: Feed::video(Arc::clone(&router)),
                    router,
                    shared: thread_shared,
                    next_slot,
                    on_change: Box::new(on_change),
                    key_served: 0,
                    phases: PhaseClock::default(),
                    #[cfg(feature = "diagnostics")]
                    faults: fault_receiver,
                };
                // The panic hook logs the panic itself; here it only must not vanish.
                let exit = match catch_unwind(AssertUnwindSafe(|| worker.run())) {
                    Ok(()) => EXIT_STOPPED,
                    Err(_) => EXIT_PANICKED,
                };
                worker.shared.up.store(false, Ordering::Release);
                worker.shared.exit.store(exit, Ordering::Release);
                (worker.on_change)();
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
            #[cfg(feature = "diagnostics")]
            faults,
        })
    }

    /// Changes the cursor setting (the capture session is restarted, the encoder keeps
    /// running) or the quality level (the encoder is replaced, device and capture keep
    /// running). Takes effect on the next frame, or when the stage is next up.
    pub fn set(&self, settings: VideoSettings) {
        self.shared.wanted.store(settings.pack(), Ordering::Release);
    }

    #[cfg(feature = "diagnostics")]
    pub fn inject(&self, fault: VideoFault) {
        if self.faults.try_send(fault).is_err() {
            tracing::warn!(?fault, "the video thread takes no faults right now");
        }
    }

    pub fn status(&self) -> VideoStatus {
        VideoStatus {
            up: self.shared.up.load(Ordering::Acquire),
            failures: self.shared.failures.load(Ordering::Acquire),
            exit: match self.shared.exit.load(Ordering::Acquire) {
                0 => None,
                EXIT_PANICKED => Some(VideoExit::Panicked),
                _ => Some(VideoExit::Stopped),
            },
        }
    }

    /// QPC time of the thread's last sign of life.
    pub fn alive_at(&self) -> i64 {
        self.shared.alive_at.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> VideoStats {
        let mut stats = *self
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.submitted = self.shared.submitted.load(Ordering::Relaxed);
        stats.overloaded = self.shared.overloaded.load(Ordering::Relaxed);
        stats.skipped_late = self.shared.skipped_late.load(Ordering::Relaxed);
        stats.rebuilds = self.shared.rebuilds.load(Ordering::Relaxed);
        stats.gaps = self.shared.gaps.load(Ordering::Relaxed);
        stats
    }

    /// Asks the thread to stop; it drains the encoder into the router first.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
    }

    /// Waits up to `timeout` for the thread to end after [`VideoHandle::stop`]. Returns
    /// whether it did.
    pub fn wait(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.shared.exit.load(Ordering::Acquire) == 0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // The thread has passed its last statement that matters; joining is immediate.
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the video thread could not be joined");
        }
        true
    }
}

impl Drop for VideoHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Worker {
    timeline: Timeline,
    router: Arc<Router>,
    feed: Feed,
    shared: Arc<Shared>,
    next_slot: Arc<AtomicU64>,
    on_change: Box<dyn Fn() + Send>,
    /// The value of [`Router::key_requests`] for which a forced key frame was last submitted.
    key_served: u64,
    phases: PhaseClock,
    #[cfg(feature = "diagnostics")]
    faults: std::sync::mpsc::Receiver<VideoFault>,
}

/// Why the frame loop ended.
enum LoopEnd {
    Stop,
    /// The loop stood still for this long: restart at the present.
    Gap(Duration),
    /// The stage must be rebuilt from the device up.
    Broken(anyhow::Error),
}

/// A stage that has run this long without breaking is considered healthy again.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

impl Worker {
    fn run(&mut self) {
        let mut backoff = Backoff::new();
        let mut capture: Option<MonitorCapture> = None;
        let mut runtime: Option<AmfRuntime> = None;
        let mut first = true;
        while !self.shared.stopping() {
            self.shared.touch();
            let mut settings = self.shared.wanted();
            let built = self.build(&mut runtime, &mut capture, settings);
            let (graphics, encoder) = match built {
                Ok(stage) => stage,
                Err(error) => {
                    tracing::error!(error = format!("{error:#}"), "video stage could not start");
                    let delay = backoff.fail();
                    self.down(backoff.failures());
                    self.pause(delay);
                    continue;
                }
            };
            if !first {
                self.shared.rebuilds.fetch_add(1, Ordering::Relaxed);
            }
            first = false;
            let (Some(capture_ref), Some(runtime_ref)) = (capture.as_mut(), runtime.as_ref())
            else {
                continue;
            };
            // Nothing of the previous encoder may follow the announcement of the new one.
            self.feed.flush_blocking();
            let stream = self.router.set_video_track(encoder.video_track_config());
            if stream == TrackChange::Replaced {
                tracing::warn!(
                    "the new encoder's sequence header differs: replay buffer emptied, \
                     recordings ended"
                );
            }
            self.up();

            let started = Instant::now();
            let end = self.frames(runtime_ref, &graphics, capture_ref, encoder, &mut settings);
            match end {
                LoopEnd::Stop => return,
                LoopEnd::Gap(stood_still) => {
                    tracing::warn!(
                        ?stood_still,
                        "the video thread stood still (sleep, or a frozen process); \
                         restarting at the present"
                    );
                    self.shared.gaps.fetch_add(1, Ordering::Relaxed);
                    self.feed.flush_blocking();
                    self.router.gap();
                    // A new capture begins with the slot that is due next.
                    capture = None;
                    self.down(0);
                }
                LoopEnd::Broken(error) => {
                    tracing::error!(
                        error = format!("{error:#}"),
                        "video stage failed; rebuilding"
                    );
                    if started.elapsed() >= HEALTHY_AFTER {
                        backoff.succeed();
                    }
                    // Rebuild at once after a healthy run; wait when it keeps breaking.
                    let healthy = backoff.failures() == 0;
                    let delay = backoff.fail();
                    let delay = if healthy { Duration::ZERO } else { delay };
                    self.down(backoff.failures());
                    self.pause(delay);
                }
            }
        }
    }

    /// Frames are being encoded.
    fn up(&self) {
        self.shared.up.store(true, Ordering::Release);
        self.shared.failures.store(0, Ordering::Release);
        (self.on_change)();
    }

    /// The stage is not running, after `failures` attempts in a row.
    fn down(&self, failures: u32) {
        self.shared.up.store(false, Ordering::Release);
        self.shared.failures.store(failures, Ordering::Release);
        (self.on_change)();
    }

    /// Sleeps in short steps so a stop request and the liveness stamp are not held up.
    fn pause(&self, duration: Duration) {
        let until = Instant::now() + duration;
        while !self.shared.stopping() {
            self.shared.touch();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    /// QPC time at which slot `index` is due.
    fn slot_due(&self, index: u64) -> i64 {
        let offset = i128::from(index) * i128::from(TICKS_PER_SECOND) / 60;
        self.timeline
            .video_epoch()
            .qpc_ticks
            .saturating_add(i64::try_from(offset).unwrap_or(i64::MAX))
    }

    /// Builds a device and an encoder on it, and starts the capture or moves it to the device.
    fn build(
        &mut self,
        runtime: &mut Option<AmfRuntime>,
        capture: &mut Option<MonitorCapture>,
        settings: VideoSettings,
    ) -> anyhow::Result<(GraphicsDevice, Av1Encoder)> {
        let runtime = match runtime {
            Some(runtime) => runtime,
            None => runtime.insert(AmfRuntime::load().context("loading the AMF runtime")?),
        };
        let graphics = GraphicsDevice::new().context("creating the Direct3D device")?;
        let gpu = gpu_priority::apply(&graphics);
        let config = quality::encoder_config(settings.quality);
        let encoder = Av1Encoder::new(runtime, graphics.device(), &config)
            .context("creating the AV1 encoder")?;
        if !encoder.ignored_settings().is_empty() {
            tracing::warn!(settings = ?encoder.ignored_settings(), "encoder ignored optional settings");
        }
        // A capture that fell further behind than the timeline tolerates while the stage was
        // down would hand out thousands of slots whose time has passed: start a new one at the
        // present instead. So is one whose cursor setting is not the wanted one.
        let behind = capture.as_ref().is_some_and(|capture| {
            qpc_ticks().saturating_sub(self.slot_due(capture.next_index()))
                > duration_to_ticks(policy::TIMELINE_GAP)
        });
        if behind {
            self.shared.gaps.fetch_add(1, Ordering::Relaxed);
            self.feed.flush_blocking();
            self.router.gap();
            *capture = None;
        }
        match capture {
            Some(capture) if capture.config().cursor == settings.cursor => capture
                .replace_device(&graphics)
                .context("moving the capture to the new device")?,
            _ => {
                let config = CaptureConfig::new(OutputFormat::QHD_60, settings.cursor);
                *capture = Some(
                    MonitorCapture::start_at(
                        &graphics,
                        config,
                        self.timeline.video_epoch(),
                        FirstSlot::Upcoming,
                    )
                    .context("starting the monitor capture")?,
                );
            }
        }
        if let Ok(mut stats) = self.shared.stats.try_lock() {
            stats.gpu = Some(gpu);
        }
        tracing::info!(quality = ?settings.quality, cursor = ?settings.cursor, "video stage running");
        Ok((graphics, encoder))
    }

    /// The per-frame loop. Returns when asked to stop or when the stage must be rebuilt.
    fn frames(
        &mut self,
        runtime: &AmfRuntime,
        graphics: &GraphicsDevice,
        capture: &mut MonitorCapture,
        mut encoder: Av1Encoder,
        settings: &mut VideoSettings,
    ) -> LoopEnd {
        let mut max_lateness = Duration::ZERO;
        loop {
            let called = qpc_ticks();
            let frame = match capture.next_frame() {
                Ok(frame) => frame,
                Err(error) => return LoopEnd::Broken(anyhow::Error::new(error)),
            };
            let served = qpc_ticks();
            let lateness = capture.last_slot().lateness;
            self.shared.alive_at.store(served, Ordering::Release);
            if self.shared.stopping() {
                self.drain(&mut encoder);
                self.feed.flush_blocking();
                return LoopEnd::Stop;
            }

            #[cfg(feature = "diagnostics")]
            if let Err(error) = self.inject(capture) {
                return LoopEnd::Broken(error);
            }
            let wanted = self.shared.wanted();
            if wanted != *settings
                && let Err(error) =
                    self.reconfigure(wanted, runtime, graphics, capture, &mut encoder, settings)
            {
                return LoopEnd::Broken(error);
            }
            let controlled = qpc_ticks();

            match policy::frame_action(lateness) {
                FrameAction::Restart => {
                    // What the encoder still holds is from before the pause: it belongs to
                    // the stream that ends here.
                    self.drain(&mut encoder);
                    return LoopEnd::Gap(lateness);
                }
                FrameAction::Skip => {
                    let skipped = self.shared.skipped_late.fetch_add(1, Ordering::Relaxed) + 1;
                    if policy::should_log(skipped, 3600) {
                        tracing::warn!(
                            slot = frame.index,
                            ?lateness,
                            skipped,
                            "late slots are skipped, not encoded"
                        );
                    }
                }
                FrameAction::Encode if frame.index < self.next_slot.load(Ordering::Acquire) => {
                    // An earlier capture or video thread already encoded this slot; time must
                    // not run backwards for the stream.
                    self.shared.skipped_late.fetch_add(1, Ordering::Relaxed);
                }
                FrameAction::Encode => {
                    max_lateness = max_lateness.max(lateness);
                    if let Err(error) = self.submit(&mut encoder, &frame) {
                        return LoopEnd::Broken(error);
                    }
                }
            }
            let submitted = qpc_ticks();

            let mut routing = 0_i64;
            loop {
                match encoder.poll() {
                    Ok(Some(packet)) => {
                        let before = qpc_ticks();
                        self.feed.packet(packet);
                        routing += qpc_ticks() - before;
                    }
                    Ok(None) => break,
                    Err(error) => return LoopEnd::Broken(anyhow::Error::new(error)),
                }
            }
            let before = qpc_ticks();
            self.feed.flush();
            let polled = qpc_ticks();
            routing += polled - before;

            if frame.index.is_multiple_of(60) {
                self.publish(capture, &encoder, &mut max_lateness);
            }
            let done = qpc_ticks();

            // The wake-up is late by `lateness`; the share of it that is the wait's own is
            // counted from the call when the thread arrived late itself.
            let woke = self
                .slot_due(frame.index)
                .saturating_add(duration_to_ticks(lateness));
            let mut pass: PassTicks = [0; phases::PHASES];
            for (phase, ticks) in [
                (
                    Phase::Wait,
                    woke - woke.min(called.max(self.slot_due(frame.index))),
                ),
                (Phase::Capture, served - woke),
                (Phase::Control, controlled - served),
                (Phase::Submit, submitted - controlled),
                (Phase::Poll, polled - submitted - routing),
                (Phase::Route, routing),
                (Phase::Publish, done - polled),
            ] {
                if let Some(slot) = pass.get_mut(phase as usize) {
                    *slot = ticks;
                }
            }
            if let Pass::Slow {
                log: true,
                unreported,
            } = self.phases.record(done, &pass)
            {
                phases::warn(frame.index, &pass, unreported);
            }
        }
    }

    /// Hands one frame to the encoder, as a key frame when one has been asked for.
    ///
    /// An error means the stage must be rebuilt; an overloaded encoder is not an error.
    fn submit(
        &mut self,
        encoder: &mut Av1Encoder,
        frame: &rc_capture::Frame,
    ) -> anyhow::Result<()> {
        let requests = self.router.key_requests();
        let frame_type = if requests == self.key_served {
            FrameType::Auto
        } else {
            FrameType::ForceKey
        };
        // The clone keeps the pooled texture out of circulation until AMF has read it.
        let keep_alive = Box::new(frame.texture.clone());
        match encoder.submit(&frame.texture, frame.index, frame_type, keep_alive) {
            Ok(()) => {
                self.next_slot
                    .store(frame.index.saturating_add(1), Ordering::Release);
                self.shared.submitted.fetch_add(1, Ordering::Relaxed);
                if frame_type == FrameType::ForceKey {
                    // Only now is the request served: had the encoder refused or broken, the
                    // difference would still be there for the next frame or the next encoder.
                    self.key_served = requests;
                    let pts = i64::try_from(frame.index)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(FRAME_PTS);
                    self.feed.key_requested(pts);
                }
                Ok(())
            }
            Err(error) if error.is_overloaded() => {
                let dropped = self.shared.overloaded.fetch_add(1, Ordering::Relaxed) + 1;
                if policy::should_log(dropped, 600) {
                    tracing::warn!(slot = frame.index, dropped, %error, "encoder overloaded; frame dropped");
                }
                Ok(())
            }
            Err(error) => Err(anyhow::Error::new(error)),
        }
    }

    /// Applies changed settings. An error means the stage must be rebuilt.
    fn reconfigure(
        &mut self,
        wanted: VideoSettings,
        runtime: &AmfRuntime,
        graphics: &GraphicsDevice,
        capture: &mut MonitorCapture,
        encoder: &mut Av1Encoder,
        settings: &mut VideoSettings,
    ) -> anyhow::Result<()> {
        if wanted.cursor != settings.cursor {
            settings.cursor = wanted.cursor;
            // The cursor setting belongs to the capture session. A new capture on the same
            // device continues the old one's slot sequence; the slots that pass while it
            // starts are skipped as late.
            let config = CaptureConfig::new(OutputFormat::QHD_60, wanted.cursor);
            let first = FirstSlot::Index(capture.next_index());
            *capture =
                MonitorCapture::start_at(graphics, config, self.timeline.video_epoch(), first)
                    .context("restarting the capture for the cursor setting")?;
            tracing::info!(cursor = ?wanted.cursor, "capture restarted with the new cursor setting");
        }
        if wanted.quality != settings.quality {
            settings.quality = wanted.quality;
            // Finish the old stream so no frame it holds is lost, then start the new one on
            // the same device. Its first frame is a key frame.
            self.drain(encoder);
            self.feed.flush_blocking();
            let config = quality::encoder_config(wanted.quality);
            *encoder = Av1Encoder::new(runtime, graphics.device(), &config)
                .context("creating the encoder for the new quality level")?;
            let stream = self.router.set_video_track(encoder.video_track_config());
            tracing::info!(
                quality = ?wanted.quality,
                ?stream,
                "encoder replaced for the new quality level"
            );
        }
        Ok(())
    }

    #[cfg(feature = "diagnostics")]
    fn inject(&mut self, capture: &mut MonitorCapture) -> anyhow::Result<()> {
        while let Ok(fault) = self.faults.try_recv() {
            tracing::warn!(?fault, "injecting a video fault");
            match fault {
                VideoFault::Capture(fault) => capture.inject_fault(fault),
                VideoFault::Encoder => anyhow::bail!("injected encoder failure"),
                VideoFault::Panic => super::diag::injected_panic("the video thread"),
                VideoFault::Freeze(length) => thread::sleep(length),
            }
        }
        Ok(())
    }

    /// Ends the encoder's stream and routes the packets of the frames it still held.
    fn drain(&mut self, encoder: &mut Av1Encoder) {
        match encoder.finish() {
            Ok(packets) => {
                for packet in packets {
                    self.feed.packet(packet);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the encoder did not drain cleanly");
                // What it had handed over before failing is still queued inside it.
                while let Ok(Some(packet)) = encoder.poll() {
                    self.feed.packet(packet);
                }
            }
        }
    }

    /// Refreshes the published statistics, unless somebody is reading them right now.
    fn publish(&self, capture: &MonitorCapture, encoder: &Av1Encoder, max_lateness: &mut Duration) {
        let Ok(mut stats) = self.shared.stats.try_lock() else {
            return;
        };
        let surfaces = encoder.surface_counts();
        stats.capture = capture.stats();
        stats.encoder = encoder.stats();
        stats.pool_textures = capture.pool_textures();
        stats.encoder_holds = surfaces.outstanding();
        stats.phases = self.phases.stats();
        stats.max_lateness_us = stats
            .max_lateness_us
            .max(u64::try_from(max_lateness.as_micros()).unwrap_or(u64::MAX));
        *max_lateness = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_the_atomic() {
        for quality in Quality::ALL {
            for cursor in [CursorCapture::Shown, CursorCapture::Hidden] {
                let settings = VideoSettings { cursor, quality };
                assert_eq!(VideoSettings::unpack(settings.pack()), settings);
            }
        }
        // A number no setting packs to still gives usable settings.
        assert_eq!(VideoSettings::unpack(u32::MAX).quality, Quality::default());
    }
}
