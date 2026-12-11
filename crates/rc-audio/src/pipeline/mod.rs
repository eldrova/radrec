//! The audio pipeline: an endpoint and a process-loopback capture, timeline
//! alignment, crossfading mixer and AAC encoder, all on one MMCSS "Pro
//! Audio" thread.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use rc_core::{AudioCodec, AudioTrackConfig, Epoch, Packet};

use crate::aac::{BITRATE, ENCODER_DELAY, FRAME_SAMPLES};
use crate::error::Error;
use crate::sys::ProcessWatch;

mod engine;
mod framer;
mod helpers;
mod insert;
mod slot;
mod types;

use engine::{Setup, audio_thread};

pub use types::{
    AudioFault, AudioSource, AudioStats, AudioStatus, Fallback, PcmTap, PipelineOptions,
    SourceStats, SystemCapture,
};

const RATE: u32 = rc_core::AUDIO_SAMPLE_RATE;
const BLOCK: i64 = 1024;
/// Crossfade length: 30 ms.
const FADE_FRAMES: i64 = 1_440;
/// A game capture is faded in this far ahead of "now": 10 ms.
const FADE_IN_MARGIN_FRAMES: i64 = 480;
/// Packets a new game capture must have delivered before it is faded in.
const GAME_START_PACKETS: u64 = 3;
/// Longest wait for those packets. Process loopback delivers packets even
/// for a silent process, so a capture that stays empty is broken.
const GAME_START_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a game capture that has not been faded in yet is kept after
/// the request went back to system audio. Requests that flip faster than
/// a capture can start would otherwise start a new one every time.
const GAME_LINGER: Duration = Duration::from_millis(500);
/// A game capture is started this long after an endpoint packet was read,
/// QPC ticks: 2.5 ms. That moment in the engine's period puts the capture's
/// audio 15.5 ms before its timestamps, the middle of the range it can be
/// in, where the endpoint packet it belongs to is unambiguous (see
/// [`slot::PROCESS_STAMP_OFFSET_FRAMES`]).
const GAME_START_PHASE_TICKS: i64 = 25_000;
/// A pass that gets to starting the capture later than this after that
/// moment leaves it to the next pass: 1.5 ms.
const GAME_START_SLACK_TICKS: i64 = 15_000;
/// How long a prepared game capture waits for an endpoint packet to time
/// its start by. Without one (no output device) it starts anyway.
const GAME_PREPARE_TIMEOUT: Duration = Duration::from_millis(300);
/// Ring capacity: 2^15 frames = 683 ms, well above the mix latency.
const RING_LOG2: u32 = 15;
/// Waits before retrying to open the system capture: at once, then backing
/// off to once a second while there is no usable device.
const SYSTEM_RETRY_MS: [u64; 7] = [0, 20, 50, 100, 250, 500, 1_000];
/// How often to check the default render endpoint without having been
/// notified of a change (a safety net; changes are normally notified).
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// How soon to try again when the new default endpoint cannot be opened
/// yet.
const DEVICE_RECHECK: Duration = Duration::from_millis(50);
/// Longest wait for capture events before the loop runs anyway.
const WAIT_MS: u32 = 10;
/// Default distance of the mixer behind real time, ms.
const DEFAULT_LATENCY_MS: u32 = 150;
/// Most frames mixed in one pass of the loop: 100 ms. When the mixer is
/// behind (the thread was held up), it catches up in slices this long and
/// reads the captures in between: the process-loopback capture loses data
/// if it is not read for about 30 ms.
const MIX_SLICE_FRAMES: i64 = 4_800;
/// The most the mixer catches up by producing silence: 10 s. Beyond that
/// (the machine slept) the timeline jumps and the application is told; see
/// [`AudioFault::TimelineDiscontinuity`].
const MAX_CATCH_UP_FRAMES: i64 = 480_000;
/// Blocks the encoder holds back, plus the one being filled: the packet
/// containing a frame is delivered at most this many blocks after the
/// frame is mixed.
const ENCODER_HOLD_BLOCKS: i64 = 3;

#[derive(Debug)]
struct Shared {
    status: AudioStatus,
    stats: AudioStats,
    fault: Option<AudioFault>,
}

enum Command {
    Source {
        source: AudioSource,
        /// The process opened when the request was made (game sources).
        watch: Option<ProcessWatch>,
    },
}

/// The running audio pipeline. Dropping it stops capture, flushes the
/// encoder (the last packets are delivered before `drop` returns) and joins
/// the thread.
pub struct AudioPipeline {
    commands: Sender<Command>,
    shared: Arc<Mutex<Shared>>,
    delivered: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    config: AudioTrackConfig,
    latency_frames: i64,
}

impl std::fmt::Debug for AudioPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPipeline")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

type PacketSink = Box<dyn FnMut(Packet) + Send>;

/// Opens the process a game source names, at the moment it is requested.
/// The open handle keeps the id from being reused, so the capture started
/// later on the audio thread is of this process or of none.
fn open_watch(source: AudioSource) -> Option<ProcessWatch> {
    let AudioSource::Game { pid } = source else {
        return None;
    };
    match ProcessWatch::open(pid) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(pid, "cannot open the game process: {e}");
            None
        }
    }
}

impl AudioPipeline {
    /// Starts capturing system audio, aligned to `epoch`. Every AAC frame is
    /// passed to `on_packet` on the audio thread; keep it short.
    pub fn start(epoch: Epoch, on_packet: PacketSink) -> Result<Self, Error> {
        Self::start_with(epoch, PipelineOptions::default(), on_packet)
    }

    /// [`AudioPipeline::start`] with options.
    ///
    /// Fails only if the audio thread or the AAC encoder cannot be set up.
    /// A missing render endpoint is not an error: the stream is silence
    /// until a device appears.
    pub fn start_with(
        epoch: Epoch,
        options: PipelineOptions,
        on_packet: PacketSink,
    ) -> Result<Self, Error> {
        let initial = options.initial_source.unwrap_or(AudioSource::System);
        let initial_watch = open_watch(initial);
        let latency_ms = i64::from(options.latency_ms.unwrap_or(DEFAULT_LATENCY_MS));
        let latency_frames = latency_ms * i64::from(RATE) / 1000;
        let shared = Arc::new(Mutex::new(Shared {
            status: AudioStatus {
                requested: initial,
                active: AudioSource::System,
                fallback: None,
                generation: 0,
            },
            stats: AudioStats::default(),
            fault: None,
        }));
        let delivered = Arc::new(AtomicI64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let thread = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            let setup = Setup {
                epoch,
                options,
                initial,
                initial_watch,
                latency_frames,
                on_packet,
                shared,
                delivered: Arc::clone(&delivered),
            };
            std::thread::Builder::new()
                .name("rc-audio".into())
                .spawn(move || audio_thread(setup, &cmd_rx, &stop, &ready_tx))
                .map_err(Error::ThreadStart)?
        };
        let asc: Vec<u8> = match ready_rx.recv() {
            Ok(Ok(asc)) => asc,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(Error::ThreadExited);
            }
        };
        let config = AudioTrackConfig {
            sample_rate: RATE,
            channels: rc_core::AUDIO_CHANNELS,
            samples_per_frame: u32::try_from(FRAME_SAMPLES).unwrap_or(1024),
            encoder_delay: ENCODER_DELAY,
            bitrate: BITRATE,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::from(asc.as_slice()),
            },
        };
        Ok(Self {
            commands: cmd_tx,
            shared,
            delivered,
            stop,
            thread: Some(thread),
            config,
            latency_frames,
        })
    }

    /// Switches the recorded source with a short crossfade.
    ///
    /// For a game source the process is opened here, so the capture is of
    /// the process that has this id now, even if the id is reused before
    /// the audio thread acts. If it cannot be opened (no such process), the
    /// pipeline stays on system audio and reports
    /// [`Fallback::GameCaptureFailed`].
    pub fn set_source(&self, source: AudioSource) {
        let watch = open_watch(source);
        if let Ok(mut s) = self.shared.lock() {
            s.status.requested = source;
        }
        if self
            .commands
            .send(Command::Source { source, watch })
            .is_err()
        {
            tracing::warn!(?source, "audio thread has exited; source change ignored");
        }
    }

    /// The track description for the muxer.
    #[must_use]
    pub fn track_config(&self) -> AudioTrackConfig {
        self.config.clone()
    }

    /// What is being captured right now.
    #[must_use]
    pub fn status(&self) -> AudioStatus {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
    }

    /// Running diagnostics.
    #[must_use]
    pub fn stats(&self) -> AudioStats {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats
    }

    /// A condition the application must react to, if there is one.
    #[must_use]
    pub fn fault(&self) -> Option<AudioFault> {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fault
    }

    /// How far the mixer runs behind real time, in frames (150 ms unless
    /// [`PipelineOptions::latency_ms`] says otherwise). The sound of
    /// instant `t` is mixed at `t` plus this.
    #[must_use]
    pub fn mix_latency_frames(&self) -> u32 {
        u32::try_from(self.latency_frames).unwrap_or(0)
    }

    /// Upper bound, in frames, on how long after an instant the packet
    /// containing its sound has been handed to the callback: the mix
    /// latency, the encoder's look-ahead and one pass of the audio loop.
    /// To cut a clip ending at timeline position `p`, wait until
    /// [`AudioPipeline::delivered_frames`] reaches `p`; that takes at most
    /// this long after `p` was "now".
    #[must_use]
    pub fn delivery_latency_frames(&self) -> u32 {
        let loop_pass = i64::from(WAIT_MS) * i64::from(RATE) / 1000 * 2;
        u32::try_from(self.latency_frames + ENCODER_HOLD_BLOCKS * BLOCK + loop_pass).unwrap_or(0)
    }

    /// The newest timeline position delivered so far: the end `pts` of the
    /// last packet handed to the callback, in frames since the epoch.
    #[must_use]
    pub fn delivered_frames(&self) -> i64 {
        self.delivered.load(Ordering::Acquire)
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_bound_covers_latency_encoder_and_loop() {
        // 150 ms + three blocks + two loop passes.
        assert_eq!(
            i64::from(DEFAULT_LATENCY_MS) * 48 + ENCODER_HOLD_BLOCKS * BLOCK + 960,
            11_232
        );
    }
}
