//! The video thread's side of [`super`]: the loop that builds the stage, runs it frame by
//! frame and rebuilds it when it breaks. See the parent module for what it does and why.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rc_amf::{AmfRuntime, Av1Encoder, FrameType};
use rc_capture::{CaptureConfig, FirstSlot, GraphicsDevice, MonitorCapture, qpc_ticks};
use rc_core::{OutputFormat, TICKS_PER_SECOND};

#[cfg(feature = "diagnostics")]
use super::VideoFault;
use super::{Shared, VideoSettings};
use crate::engine::gpu_priority;
use crate::engine::phases::{self, Pass, PassTicks, Phase, PhaseClock};
use crate::engine::policy::{self, Backoff, FrameAction};
use crate::engine::quality;
use crate::engine::router::{Feed, Router, TrackChange};
use crate::engine::timeline::{FRAME_PTS, Timeline, duration_to_ticks};

pub(super) struct Worker {
    pub(super) timeline: Timeline,
    pub(super) router: Arc<Router>,
    pub(super) feed: Feed,
    pub(super) shared: Arc<Shared>,
    pub(super) next_slot: Arc<AtomicU64>,
    pub(super) on_change: Box<dyn Fn() + Send>,
    /// The value of [`Router::key_requests`] for which a forced key frame was last submitted.
    pub(super) key_served: u64,
    pub(super) phases: PhaseClock,
    #[cfg(feature = "diagnostics")]
    pub(super) faults: std::sync::mpsc::Receiver<VideoFault>,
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
    pub(super) fn run(&mut self) {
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
            if self.shared.shot_wanted.load(Ordering::Acquire) {
                self.screenshot(capture);
            }
            capture.watch_updates(self.shared.watch());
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

    /// Takes the waiting screenshot request: one GPU copy of the picture this slot shows,
    /// handed to the screenshot writer, which does the rest on its own thread.
    fn screenshot(&self, capture: &mut MonitorCapture) {
        self.shared.shot_wanted.store(false, Ordering::Release);
        let taken = self
            .shared
            .shot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some((job, writer)) = taken else {
            return;
        };
        let picture = match capture.snapshot() {
            Ok(Some(snapshot)) => Ok(snapshot),
            Ok(None) => {
                Err("Screenshot not saved: there is no picture of the screen right now.".to_owned())
            }
            Err(error) => {
                tracing::error!(%error, "the screenshot copy could not be made");
                Err("Screenshot not saved (details in the log file).".to_owned())
            }
        };
        if !writer.deliver(job, picture) {
            tracing::warn!("the screenshot writer is busy; this screenshot is dropped");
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
            // A replaced stream has emptied the buffer already; a continuing one would mix the
            // old quality into the next clips for as long as the buffer is, so start it again.
            if stream == TrackChange::Continues {
                self.router.restart_replay();
            }
            tracing::info!(
                quality = ?wanted.quality,
                ?stream,
                "encoder replaced for the new quality level; replay buffer restarted"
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
                VideoFault::Panic => crate::engine::diag::injected_panic("the video thread"),
                VideoFault::Freeze(length) => thread::sleep(length),
                VideoFault::Crash => crate::engine::diag::injected_crash(),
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
