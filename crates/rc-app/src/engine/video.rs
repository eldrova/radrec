//! The video thread: owns the Direct3D device, the monitor capture and the AV1 encoder, and
//! turns one captured frame per 60 Hz slot into packets for the [`Router`].
//!
//! ```text
//! loop:  next_frame ─▶ submit(texture, slot, keep-alive) ─▶ poll… ─▶ router.video(packet)
//! ```
//!
//! # Failure handling
//!
//! * **Encoder overloaded**: one frame is dropped. Packet timestamps come from the slot number,
//!   so the next packet is simply two frames after the previous one, and the muxers and the
//!   replay buffer honour timestamps rather than counting frames.
//! * **Any other encoder error, or the capture reporting a lost device**: the encoder is
//!   dropped, a new device and encoder are built and the capture is moved to the new device,
//!   with back-off, for as long as it takes. The slot clock is never reset; slots whose time
//!   has passed are skipped, not encoded.
//! * **A different sequence header after a rebuild**: the router empties the replay buffer and
//!   closes running recordings (see [`TrackChange::Replaced`]); the controller is told.
//! * **A panic**: caught at the thread boundary and reported; the controller starts a new
//!   video thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rc_amf::{AmfRuntime, Av1Encoder, EncoderStats, FrameType};
use rc_capture::{CaptureConfig, CursorCapture, Fault, GraphicsDevice, MonitorCapture, qpc_ticks};
use rc_core::OutputFormat;

use super::gpu_priority;
use super::policy::{self, Backoff, FrameAction};
use super::quality;
use super::router::{Router, TrackChange};
use super::timeline::{FRAME_PTS, Timeline};
use crate::config::Quality;

/// The settings the video stage is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSettings {
    pub cursor: CursorCapture,
    pub quality: Quality,
}

/// Failures the diagnostics mode can inject to exercise the recovery paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFault {
    /// Passed to the capture stage (`DeviceLost`, `ItemClosed`, `SessionFailure`).
    Capture(Fault),
    /// Behave as if the encoder returned a fatal error.
    Encoder,
    /// Panic on the video thread.
    Panic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCommand {
    /// Restart the capture session with this cursor setting (the encoder keeps running).
    SetCursor(CursorCapture),
    /// Replace the encoder with one for this quality level (device and capture keep running).
    SetQuality(Quality),
    Fault(VideoFault),
}

/// What the video thread tells the controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEvent {
    /// Frames are being encoded. `stream` says whether what follows continues what was
    /// buffered and recorded before.
    Up { stream: TrackChange },
    /// The stage broke and is being rebuilt; `failures` counts consecutive failed attempts.
    Down { reason: String, failures: u32 },
    /// The thread has ended.
    Exited(VideoExit),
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
    /// Slots not encoded because they were delivered too late (see `policy::frame_action`) or
    /// a second time by a restarted capture.
    pub skipped_late: u64,
    /// Times the device and encoder were rebuilt after a failure.
    pub rebuilds: u64,
    /// Worst lateness of an encoded slot, in microseconds, not counting the first two seconds
    /// after each (re)start.
    pub max_lateness_us: u64,
    /// Input textures the encoder holds right now.
    pub encoder_holds: u64,
    pub pool_textures: usize,
    pub capture: rc_capture::Stats,
    pub encoder: EncoderStats,
    pub gpu: Option<gpu_priority::Outcome>,
}

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    force_key: AtomicBool,
    /// QPC time of the thread's last sign of life.
    alive_at: AtomicI64,
    submitted: AtomicU64,
    overloaded: AtomicU64,
    skipped_late: AtomicU64,
    rebuilds: AtomicU64,
    stats: Mutex<VideoStats>,
}

impl Shared {
    fn touch(&self) {
        self.alive_at.store(qpc_ticks(), Ordering::Release);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// The running video thread.
#[derive(Debug)]
pub struct VideoHandle {
    shared: Arc<Shared>,
    commands: Sender<VideoCommand>,
    thread: Option<JoinHandle<()>>,
}

impl VideoHandle {
    /// Starts the video thread. `on_event` is called on that thread and must only queue.
    pub fn spawn(
        timeline: Timeline,
        settings: VideoSettings,
        router: Arc<Router>,
        on_event: impl Fn(VideoEvent) + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            force_key: AtomicBool::new(false),
            alive_at: AtomicI64::new(qpc_ticks()),
            submitted: AtomicU64::new(0),
            overloaded: AtomicU64::new(0),
            skipped_late: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
            stats: Mutex::new(VideoStats::default()),
        });
        let (commands, receiver) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rc-video".into())
            .spawn(move || {
                let worker = Worker {
                    timeline,
                    settings,
                    router,
                    shared: thread_shared,
                    commands: receiver,
                    on_event: Box::new(on_event),
                };
                // The panic hook logs the panic itself; here it only must not vanish.
                let exit = match catch_unwind(AssertUnwindSafe(|| worker.run())) {
                    Ok(()) => VideoExit::Stopped,
                    Err(_) => VideoExit::Panicked,
                };
                (worker.on_event)(VideoEvent::Exited(exit));
            })?;
        Ok(Self {
            shared,
            commands,
            thread: Some(thread),
        })
    }

    /// Asks for a key frame on the next frame the encoder accepts.
    pub fn force_key_frame(&self) {
        self.shared.force_key.store(true, Ordering::Release);
    }

    pub fn send(&self, command: VideoCommand) {
        if self.commands.send(command).is_err() {
            tracing::warn!(?command, "the video thread has ended; command dropped");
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
        stats
    }

    /// Stops the thread and waits for it. The encoder is drained into the router first.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the video thread could not be joined");
        }
    }
}

impl Drop for VideoHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Worker {
    timeline: Timeline,
    settings: VideoSettings,
    router: Arc<Router>,
    shared: Arc<Shared>,
    commands: Receiver<VideoCommand>,
    on_event: Box<dyn Fn(VideoEvent) + Send>,
}

/// Why the frame loop ended.
enum LoopEnd {
    Stop,
    /// The stage must be rebuilt from the device up.
    Broken(anyhow::Error),
}

/// Slots after a (re)start whose lateness is not counted (two seconds).
const SETTLING_SLOTS: u32 = 120;

/// A stage that has run this long without breaking is considered healthy again.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

impl Worker {
    fn run(&self) {
        let mut settings = self.settings;
        let mut backoff = Backoff::new();
        let mut capture: Option<MonitorCapture> = None;
        let mut runtime: Option<AmfRuntime> = None;
        let mut first = true;
        // The newest slot handed to an encoder. A capture that is started again serves a few
        // slots the previous one already served; time must not run backwards for the stream.
        let mut newest_slot: Option<u64> = None;
        while !self.shared.stopping() {
            self.shared.touch();
            let built = self.build(&mut runtime, &mut capture, settings);
            let (graphics, encoder) = match built {
                Ok(stage) => stage,
                Err(error) => {
                    tracing::error!(error = format!("{error:#}"), "video stage could not start");
                    let delay = backoff.fail();
                    self.event(VideoEvent::Down {
                        reason: format!("{error:#}"),
                        failures: backoff.failures(),
                    });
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
            let stream = self.router.set_video_track(encoder.video_track_config());
            if stream == TrackChange::Replaced {
                tracing::warn!(
                    "the new encoder's sequence header differs: replay buffer emptied, \
                     recordings closed"
                );
            }
            self.event(VideoEvent::Up { stream });

            let started = Instant::now();
            let end = self.frames(
                runtime_ref,
                &graphics,
                capture_ref,
                encoder,
                &mut settings,
                &mut newest_slot,
            );
            match end {
                LoopEnd::Stop => return,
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
                    self.event(VideoEvent::Down {
                        reason: format!("{error:#}"),
                        failures: backoff.failures(),
                    });
                    self.pause(delay);
                }
            }
        }
    }

    fn event(&self, event: VideoEvent) {
        (self.on_event)(event);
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

    /// Builds a device and an encoder on it, and starts the capture or moves it to the device.
    fn build(
        &self,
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
        match capture {
            // A capture whose cursor setting is not the wanted one (a restart for it failed)
            // is replaced rather than moved.
            Some(capture) if capture.config().cursor == settings.cursor => capture
                .replace_device(&graphics)
                .context("moving the capture to the new device")?,
            _ => {
                let config = CaptureConfig::new(OutputFormat::QHD_60, settings.cursor);
                *capture = Some(
                    MonitorCapture::start(&graphics, config, self.timeline.video_epoch())
                        .context("starting the monitor capture")?,
                );
            }
        }
        self.shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gpu = Some(gpu);
        tracing::info!(quality = ?settings.quality, cursor = ?settings.cursor, "video stage running");
        Ok((graphics, encoder))
    }

    /// The per-frame loop. Returns when asked to stop or when the stage must be rebuilt.
    fn frames(
        &self,
        runtime: &AmfRuntime,
        graphics: &GraphicsDevice,
        capture: &mut MonitorCapture,
        mut encoder: Av1Encoder,
        settings: &mut VideoSettings,
        newest_slot: &mut Option<u64>,
    ) -> LoopEnd {
        let mut force_pending = false;
        let mut max_lateness = Duration::ZERO;
        // The first slots after a (re)start are late by design (the stage started after the
        // epoch grid did); they are not counted in the lateness statistic.
        let mut settling = SETTLING_SLOTS;
        loop {
            let frame = match capture.next_frame() {
                Ok(frame) => frame,
                Err(error) => return LoopEnd::Broken(anyhow::Error::new(error)),
            };
            self.shared.touch();
            if self.shared.stopping() {
                self.drain(&mut encoder);
                return LoopEnd::Stop;
            }
            while let Ok(command) = self.commands.try_recv() {
                match self.command(command, runtime, graphics, capture, &mut encoder, settings) {
                    Ok(()) => {}
                    Err(error) => return LoopEnd::Broken(error),
                }
            }

            let lateness = capture.last_slot().lateness;
            if newest_slot.is_some_and(|newest| frame.index <= newest) {
                // Served again by a restarted capture; the stream already has this slot.
                self.shared.skipped_late.fetch_add(1, Ordering::Relaxed);
                settling = SETTLING_SLOTS;
            } else if policy::frame_action(lateness) == FrameAction::Skip {
                settling = SETTLING_SLOTS;
                let skipped = self.shared.skipped_late.fetch_add(1, Ordering::Relaxed) + 1;
                if policy::should_log(skipped, 3600) {
                    tracing::warn!(
                        slot = frame.index,
                        ?lateness,
                        skipped,
                        "late slots are skipped, not encoded"
                    );
                }
            } else {
                if settling == 0 {
                    max_lateness = max_lateness.max(lateness);
                }
                force_pending |= self.shared.force_key.swap(false, Ordering::AcqRel);
                let frame_type = if force_pending {
                    FrameType::ForceKey
                } else {
                    FrameType::Auto
                };
                // The clone keeps the pooled texture out of circulation until AMF has read it.
                let keep_alive = Box::new(frame.texture.clone());
                match encoder.submit(&frame.texture, frame.index, frame_type, keep_alive) {
                    Ok(()) => {
                        *newest_slot = Some(frame.index);
                        self.shared.submitted.fetch_add(1, Ordering::Relaxed);
                        if force_pending {
                            force_pending = false;
                            let pts = i64::try_from(frame.index)
                                .unwrap_or(i64::MAX)
                                .saturating_mul(FRAME_PTS);
                            self.router.key_frame_requested(pts);
                        }
                    }
                    Err(error) if error.is_overloaded() => {
                        // The frame is gone; a pending key-frame request moves to the next one.
                        let dropped = self.shared.overloaded.fetch_add(1, Ordering::Relaxed) + 1;
                        if policy::should_log(dropped, 600) {
                            tracing::warn!(slot = frame.index, dropped, %error, "encoder overloaded; frame dropped");
                        }
                    }
                    Err(error) => return LoopEnd::Broken(anyhow::Error::new(error)),
                }
            }

            loop {
                match encoder.poll() {
                    Ok(Some(packet)) => self.router.video(packet),
                    Ok(None) => break,
                    Err(error) => return LoopEnd::Broken(anyhow::Error::new(error)),
                }
            }

            settling = settling.saturating_sub(1);
            if frame.index.is_multiple_of(60) {
                self.publish(capture, &encoder, &mut max_lateness);
            }
        }
    }

    /// Applies one command. An error means the stage must be rebuilt.
    fn command(
        &self,
        command: VideoCommand,
        runtime: &AmfRuntime,
        graphics: &GraphicsDevice,
        capture: &mut MonitorCapture,
        encoder: &mut Av1Encoder,
        settings: &mut VideoSettings,
    ) -> anyhow::Result<()> {
        match command {
            VideoCommand::SetCursor(cursor) => {
                if cursor == settings.cursor {
                    return Ok(());
                }
                settings.cursor = cursor;
                // The cursor setting belongs to the capture session; a new capture on the same
                // device and epoch continues the slot sequence (the slots that passed while it
                // started are skipped as late).
                let config = CaptureConfig::new(OutputFormat::QHD_60, cursor);
                *capture = MonitorCapture::start(graphics, config, self.timeline.video_epoch())
                    .context("restarting the capture for the cursor setting")?;
                tracing::info!(?cursor, "capture restarted with the new cursor setting");
                Ok(())
            }
            VideoCommand::SetQuality(quality) => {
                if quality == settings.quality {
                    return Ok(());
                }
                settings.quality = quality;
                // Finish the old stream so no frame it holds is lost, then start the new one on
                // the same device. Its first frame is a key frame.
                self.drain(encoder);
                let config = quality::encoder_config(quality);
                *encoder = Av1Encoder::new(runtime, graphics.device(), &config)
                    .context("creating the encoder for the new quality level")?;
                let stream = self.router.set_video_track(encoder.video_track_config());
                tracing::info!(
                    ?quality,
                    ?stream,
                    "encoder replaced for the new quality level"
                );
                self.event(VideoEvent::Up { stream });
                Ok(())
            }
            VideoCommand::Fault(VideoFault::Capture(fault)) => {
                tracing::warn!(?fault, "injecting a capture fault");
                capture.inject_fault(fault);
                Ok(())
            }
            VideoCommand::Fault(VideoFault::Encoder) => {
                Err(anyhow::anyhow!("injected encoder failure"))
            }
            VideoCommand::Fault(VideoFault::Panic) => inject_panic(),
        }
    }

    /// Ends the encoder's stream and routes the packets of the frames it still held.
    fn drain(&self, encoder: &mut Av1Encoder) {
        match encoder.finish() {
            Ok(packets) => {
                for packet in packets {
                    self.router.video(packet);
                }
            }
            Err(error) => tracing::warn!(%error, "the encoder did not drain cleanly"),
        }
    }

    fn publish(&self, capture: &MonitorCapture, encoder: &Av1Encoder, max_lateness: &mut Duration) {
        let surfaces = encoder.surface_counts();
        let mut stats = self
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.capture = capture.stats();
        stats.encoder = encoder.stats();
        stats.pool_textures = capture.pool_textures();
        stats.encoder_holds = surfaces.outstanding();
        stats.max_lateness_us = stats
            .max_lateness_us
            .max(u64::try_from(max_lateness.as_micros()).unwrap_or(u64::MAX));
        *max_lateness = Duration::ZERO;
    }
}

#[expect(
    clippy::panic,
    reason = "fault injection for the diagnostics mode: proves a panic on this thread is caught and recovered from"
)]
fn inject_panic() -> ! {
    panic!("injected panic on the video thread");
}
