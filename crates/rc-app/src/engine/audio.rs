//! The audio stage as the controller keeps it: starting the pipeline, noticing that it has
//! died or hung, and replacing it.
//!
//! # Nothing here waits for the audio system
//!
//! Starting a pipeline waits for the audio thread to set itself up, and that can hang for as
//! long as the Windows audio service does. It therefore happens on a helper thread
//! (`rc-audio-start`) that reports with a message. A start that has not reported after
//! [`START_TIMEOUT`] is given up on, and after [`MAX_ABANDONED_STARTS`] of those the stage
//! stays off rather than leave one more stuck thread behind every minute. Dropping a pipeline
//! joins its thread, so that happens on a reaper thread too.
//!
//! # One pipeline at a time, as far as the router is concerned
//!
//! Every pipeline feeds the router under its own number, and the router takes packets only
//! from the number it was last told ([`Router::set_audio_track`]). A pipeline that was given
//! up on is refused from that instant, before it is even dropped: if its thread was only
//! blocked and wakes up later, its backlog goes nowhere.
//!
//! # Restarts
//!
//! A pipeline is replaced when it has produced no packet for [`policy::AUDIO_STALL`] or
//! reports a fault that it cannot recover from. Every replacement goes through the back-off,
//! which is only reset once a pipeline has run well for [`HEALTHY_AFTER`]: a pipeline that
//! starts and then never produces anything is retried at growing intervals, up to ten
//! seconds, not every two. Recordings go on through a restart; the hole is silence in the
//! file.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::{Duration, Instant};

use rc_audio::{AudioFault, AudioPipeline, AudioStats, AudioStatus, Fallback, PipelineOptions};
use rc_capture::qpc_ticks;
use rc_core::AUDIO_SAMPLE_RATE;

use super::AudioCapture;
#[cfg(feature = "diagnostics")]
use super::diag::Faults;
use super::filter::AudioFlow;
use super::policy::{self, Backoff, ProgressWatch};
use super::real::{Host, Msg, next_id, reap, tell};
use super::router::{Feed, Router};
use super::timeline::{AudioAnchor, Timeline};

/// A start that takes longer than this is given up on.
pub const START_TIMEOUT: Duration = Duration::from_secs(60);
/// After this many starts that never returned, no more are attempted.
pub const MAX_ABANDONED_STARTS: u32 = 5;
/// A pipeline that has delivered packets for this long is considered healthy.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);

/// The report of a helper thread that started (or failed to start) a pipeline.
pub struct Started {
    /// The controller that asked.
    pub controller: u64,
    /// The number the pipeline's packets carry.
    pub source: u64,
    result: Result<AudioPipeline, rc_audio::Error>,
}

impl Started {
    /// Lets go of a pipeline nobody is waiting for any more.
    pub fn discard(self) {
        if let Ok(pipeline) = self.result {
            reap("rc-audio-reaper", pipeline);
        }
    }
}

struct Running {
    pipeline: AudioPipeline,
    since: Instant,
    watch: ProgressWatch,
    /// The source the pipeline was last asked for.
    asked: rc_audio::AudioSource,
}

/// Dropping the stage lets go of its pipeline on a reaper thread.
pub struct AudioStage {
    controller: u64,
    timeline: Timeline,
    router: Arc<Router>,
    results: SyncSender<Msg>,
    running: Option<Running>,
    /// The start in progress: its source number and when it began.
    starting: Option<(u64, Instant)>,
    abandoned: u32,
    /// Pipelines started so far.
    starts: u64,
    backoff: Backoff,
    retry_at: Option<Instant>,
    last_status: Option<AudioStatus>,
    #[cfg(feature = "diagnostics")]
    faults: Arc<Faults>,
}

fn frames_to_duration(frames: u32) -> Duration {
    Duration::from_micros(u64::from(frames) * 1_000_000 / u64::from(AUDIO_SAMPLE_RATE))
}

impl AudioStage {
    pub fn new(controller: u64, timeline: Timeline, router: Arc<Router>, host: &Host) -> Self {
        Self {
            controller,
            timeline,
            router,
            results: host.tx.clone(),
            running: None,
            starting: None,
            abandoned: 0,
            starts: 0,
            backoff: Backoff::new(),
            retry_at: None,
            last_status: None,
            #[cfg(feature = "diagnostics")]
            faults: Arc::clone(&host.faults),
        }
    }

    /// What the pipeline reports, `None` while none is running.
    pub fn status(&self) -> Option<AudioStatus> {
        self.last_status
    }

    /// What the user is shown. `None` while the engine's first pipeline is still starting,
    /// which takes a few milliseconds and is nothing to report.
    pub fn capture(&self) -> Option<AudioCapture> {
        let first_start = self.starts == 0 && self.abandoned == 0 && self.backoff.failures() == 0;
        if first_start && self.running.is_none() {
            return None;
        }
        Some(policy::audio_capture(self.last_status))
    }

    pub fn starts(&self) -> u64 {
        self.starts
    }

    pub fn abandoned_starts(&self) -> u32 {
        self.abandoned
    }

    pub fn stats(&self) -> Option<(AudioStatus, AudioStats, Option<AudioFault>)> {
        self.running.as_ref().map(|running| {
            let pipeline = &running.pipeline;
            (pipeline.status(), pipeline.stats(), pipeline.fault())
        })
    }

    /// The pipeline's own bound on how far behind real time it delivers.
    pub fn delivery_latency(&self) -> Option<Duration> {
        self.running
            .as_ref()
            .map(|running| frames_to_duration(running.pipeline.delivery_latency_frames()))
    }

    /// The controller was not looking for a while (see [`ProgressWatch::rearm`]).
    pub fn rearm(&mut self, now: Duration) {
        if let Some(running) = &mut self.running {
            running.watch.rearm(now);
        }
    }

    /// Starts a pipeline on a helper thread.
    fn begin_start(&mut self, wanted: rc_audio::AudioSource) {
        let anchor = AudioAnchor::at(&self.timeline, qpc_ticks());
        let source = next_id();
        let offset = anchor.pts_offset;
        let mut feed = Feed::audio(Arc::clone(&self.router), source);
        let results = self.results.clone();
        let controller = self.controller;
        #[cfg(feature = "diagnostics")]
        let (faults, start_faults) = (Arc::clone(&self.faults), Arc::clone(&self.faults));
        let start = move || {
            #[cfg(feature = "diagnostics")]
            start_faults.before_audio_start();
            let options = PipelineOptions {
                initial_source: Some(wanted),
                ..PipelineOptions::default()
            };
            let result = AudioPipeline::start_with(
                anchor.epoch,
                options,
                // Runs on the audio thread for every packet: it must not wait for anything.
                // The router refuses the packets until it has been told about this pipeline.
                Box::new(move |mut packet| {
                    #[cfg(feature = "diagnostics")]
                    faults.on_audio_packet();
                    packet.pts += offset;
                    packet.dts += offset;
                    feed.packet(packet);
                }),
            );
            tell(
                &results,
                Msg::AudioStarted(Started {
                    controller,
                    source,
                    result,
                }),
            );
        };
        match thread::Builder::new()
            .name("rc-audio-start".into())
            .spawn(start)
        {
            Ok(_thread) => {
                tracing::debug!(source, pts_offset = offset, "audio pipeline starting");
                self.starting = Some((source, Instant::now()));
            }
            Err(error) => {
                let delay = self.backoff.fail();
                tracing::error!(%error, ?delay, "the audio start thread could not be started");
                self.retry_at = Some(Instant::now() + delay);
            }
        }
    }

    /// A helper thread reports.
    pub fn on_started(&mut self, started: Started, wanted: rc_audio::AudioSource, now: Duration) {
        let expected = self.starting.map(|(source, _)| source);
        if started.controller != self.controller || expected != Some(started.source) {
            tracing::warn!(
                source = started.source,
                "an audio pipeline finished starting after it was given up on; discarding it"
            );
            started.discard();
            return;
        }
        self.starting = None;
        match started.result {
            Ok(pipeline) => {
                self.starts += 1;
                tracing::info!(
                    starts = self.starts,
                    source = started.source,
                    "audio pipeline running"
                );
                self.router
                    .set_audio_track(pipeline.track_config(), started.source);
                self.router.set_audio_flow(AudioFlow::Running);
                self.last_status = Some(pipeline.status());
                self.running = Some(Running {
                    asked: pipeline.status().requested,
                    pipeline,
                    since: Instant::now(),
                    watch: ProgressWatch::new(0, now),
                });
                // The game may have changed while the pipeline was starting.
                self.follow(wanted);
            }
            Err(error) => {
                let delay = self.backoff.fail();
                tracing::error!(%error, ?delay, "audio pipeline could not start; recording video only");
                self.retry_at = Some(Instant::now() + delay);
            }
        }
    }

    /// Asks the running pipeline for `wanted` if that is not what it was last asked for.
    pub fn follow(&mut self, wanted: rc_audio::AudioSource) {
        if let Some(running) = &mut self.running
            && running.asked != wanted
        {
            running.asked = wanted;
            running.pipeline.set_source(wanted);
        }
    }

    /// Gives up on the running pipeline: its packets are refused from now on, it is dropped on
    /// a reaper thread, and a new one is started after the back-off.
    fn replace(&mut self, why: &str) {
        let delay = self.backoff.fail();
        tracing::error!(why, ?delay, "restarting the audio pipeline");
        self.router.set_audio_flow(AudioFlow::Stopped);
        self.last_status = None;
        if let Some(dead) = self.running.take() {
            reap("rc-audio-reaper", dead.pipeline);
        }
        self.retry_at = Some(Instant::now() + delay);
    }

    /// The periodic check. `now` is the controller's monotonic time.
    pub fn tick(&mut self, wanted: rc_audio::AudioSource, now: Duration) {
        if let Some(running) = &mut self.running {
            let stalled = running
                .watch
                .observe(running.pipeline.stats().packets_out, now);
            // A fault the pipeline cannot get out of by itself. (A failed encoder is recreated
            // by the pipeline; while that lasts no packets come, and the stall rule applies.)
            let broken = match running.pipeline.fault() {
                Some(AudioFault::ThreadPanicked) => Some("its thread panicked"),
                Some(AudioFault::SinkPanicked) => Some("its packet callback panicked"),
                Some(AudioFault::TimelineDiscontinuity { .. }) => {
                    Some("its timeline jumped (the machine slept, or the thread stood still)")
                }
                _ if stalled > policy::AUDIO_STALL => Some("it produces no packets"),
                _ => None,
            };
            if let Some(why) = broken {
                self.replace(why);
                return;
            }
            if stalled.is_zero() && running.since.elapsed() >= HEALTHY_AFTER {
                self.backoff.succeed();
            }
            let status = running.pipeline.status();
            if self.last_status != Some(status) {
                match status.fallback {
                    // The game's process ended (it is closing): expected, not a problem.
                    Some(fallback @ Fallback::GameExited { .. }) => tracing::info!(
                        ?status,
                        ?fallback,
                        "audio: the game's process ended; recording system audio"
                    ),
                    Some(fallback) => tracing::warn!(
                        ?status,
                        ?fallback,
                        "audio: recording system audio instead of the game"
                    ),
                    None => tracing::info!(?status, "audio source"),
                }
                self.last_status = Some(status);
            }
            self.follow(wanted);
            return;
        }
        if let Some((source, since)) = self.starting {
            if since.elapsed() > START_TIMEOUT {
                self.starting = None;
                self.abandoned += 1;
                let delay = self.backoff.fail();
                tracing::error!(
                    source,
                    abandoned = self.abandoned,
                    "the audio pipeline does not start (the audio service is not answering); \
                     giving up on this attempt"
                );
                if self.abandoned >= MAX_ABANDONED_STARTS {
                    tracing::error!("audio stays off: too many starts never returned");
                }
                self.retry_at = Some(Instant::now() + delay);
            }
            return;
        }
        if self.abandoned < MAX_ABANDONED_STARTS
            && self.retry_at.is_none_or(|at| Instant::now() >= at)
        {
            self.retry_at = None;
            self.begin_start(wanted);
        }
    }

    /// Stops the stage for good and returns its pipeline, to be dropped where that may block.
    pub fn stop(&mut self) -> Option<AudioPipeline> {
        self.router.set_audio_flow(AudioFlow::Stopped);
        self.last_status = None;
        self.starting = None;
        self.abandoned = MAX_ABANDONED_STARTS;
        self.running.take().map(|running| running.pipeline)
    }
}

impl Drop for AudioStage {
    fn drop(&mut self) {
        if let Some(pipeline) = self.stop() {
            reap("rc-audio-reaper", pipeline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delivery_bound_is_a_duration() {
        // 11 232 frames, the pipeline's own figure, is 234 ms.
        assert_eq!(frames_to_duration(11_232), Duration::from_millis(234));
        assert_eq!(frames_to_duration(0), Duration::ZERO);
    }
}
