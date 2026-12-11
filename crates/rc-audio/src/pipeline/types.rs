//! Public types of the audio pipeline.

use super::slot::Placement;
use crate::dsp::align::AlignStats;
use crate::loopback::{CaptureTarget, LoopbackMode};
use crate::sys::current_pid;

/// What the recording should contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioSource {
    /// Everything on the machine except this process.
    System,
    /// Only this process and its descendants.
    Game { pid: u32 },
}

/// Why the pipeline is recording system audio although a game was
/// requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// The game's loopback capture could not be started.
    GameCaptureFailed { pid: u32 },
    /// The game's loopback capture failed while running.
    GameCaptureLost { pid: u32 },
    /// The game process exited.
    GameExited { pid: u32 },
}

/// Something the application has to know about and cannot be told through
/// [`AudioStatus`]. Read it with [`AudioPipeline::fault`]; a change of it
/// also increments [`AudioStatus::generation`].
///
/// [`AudioPipeline::fault`]: super::AudioPipeline::fault
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioFault {
    /// The audio thread stopped because of a bug. No more packets come.
    ThreadPanicked,
    /// The packet callback panicked. It is not called again; the pipeline
    /// keeps running so that it can be dropped normally.
    SinkPanicked,
    /// The clock moved further ahead than the pipeline fills with silence
    /// (the machine slept, or the thread was stopped for many seconds).
    /// The stream is no longer gapless: nothing was produced for the
    /// positions `at_frame..resume_frame`, and packets continue from
    /// `resume_frame` with correct timestamps. Restart the pipeline with a
    /// new epoch. Stays set once it happened.
    TimelineDiscontinuity { at_frame: i64, resume_frame: i64 },
    /// The AAC encoder failed and could not be recreated. No packets are
    /// produced while this lasts; it clears when a new encoder works.
    EncoderUnavailable,
}

/// What the pipeline is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStatus {
    /// The source last passed to [`AudioPipeline::set_source`].
    pub requested: AudioSource,
    /// The source the encoder is hearing (or fading to).
    pub active: AudioSource,
    /// Set while `requested` is a game but `active` is the system because
    /// the game capture failed or the game exited.
    pub fallback: Option<Fallback>,
    /// Incremented on every change of `active`, `fallback` or
    /// [`AudioPipeline::fault`](super::AudioPipeline::fault).
    pub generation: u64,
}

/// Per-capture diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SourceStats {
    pub align: AlignStats,
    pub silent_packets: u64,
    pub discontinuity_flags: u64,
    pub timestamp_error_flags: u64,
    /// Times the reported device position did not continue from the
    /// previous packet.
    pub device_position_jumps: u64,
    /// Time between a packet's QPC timestamp and when we read it, ms.
    pub read_latency_ms_last: f64,
    pub read_latency_ms_min: f64,
    pub read_latency_ms_max: f64,
    /// Smallest read latency over the last complete block of 1000 packets
    /// (10 s). Scheduling delay only ever adds latency, so this tracks the
    /// true offset between the packet timestamps and QPC; a trend in it
    /// would reveal timestamps drifting away from real time.
    pub read_latency_ms_window_min: f64,
    /// Capture (re)starts.
    pub starts: u64,
    /// Packets that could not be placed (a timestamp flagged as wrong
    /// before the stream had an anchor).
    pub dropped_packets: u64,
    /// How long after the timeline position it was written at the last
    /// packet was read, ms. Negative for the endpoint capture, whose
    /// packets arrive before they are played.
    pub read_after_position_ms: f64,
    /// How far ahead of its timestamps the stream is placed, ms (process
    /// loopback only: its timestamps advance at the nominal rate, its
    /// audio at the device's).
    pub stamp_lead_ms: f64,
    /// Frames of silence that process loopback inserted into the stream
    /// and the pipeline took out again (30 ms about every 27 minutes).
    pub removed_frames: u64,
    /// Times such an insertion had to be skipped with a crossfade because
    /// it was found late and the stream had no digital silence to drop it
    /// from.
    pub forced_skips: u64,
}

/// Pipeline diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioStats {
    /// Frames handed to the encoder (the stream length).
    pub frames_out: i64,
    /// QPC time since the epoch, in frames, when `frames_out` was last
    /// advanced. `frames_out` trails it by the mix latency.
    pub qpc_frames: f64,
    pub packets_out: u64,
    pub source_switches: u64,
    pub system: SourceStats,
    pub game: SourceStats,
    /// Frames the mixer took with no data from the stream it was playing
    /// (gaps filled with silence).
    pub silent_mix_frames_system: u64,
    pub silent_mix_frames_game: u64,
    /// Times the system capture was re-opened on a new default device.
    pub device_changes: u64,
    /// Always 0: the game stream is no longer aligned by cross-correlation.
    pub calibrations: u64,
    /// Always 0; see `calibrations`.
    pub last_calibration_lag_ms: f64,
    /// Always 0; see `calibrations`.
    pub last_calibration_rho: f32,
    /// Where the current game capture was anchored relative to its first
    /// packet's timestamp, ms (about -15.5; between -20.5 and -10.5).
    pub game_offset_ms: f64,
    /// Resampling correction the game stream takes over from the system
    /// stream, ppm.
    pub game_rate_ppm: f64,
    /// Times the timeline jumped instead of being filled with silence; see
    /// [`AudioFault::TimelineDiscontinuity`].
    pub timeline_breaks: u64,
    /// Encoder calls that failed.
    pub encoder_errors: u64,
    /// Times a new encoder replaced a failed one.
    pub encoder_restarts: u64,
    /// 1024-frame blocks that never became a packet (holes in `pts`).
    pub dropped_blocks: u64,
    /// End of the newest packet handed to the callback, frames. Same as
    /// [`AudioPipeline::delivered_frames`](super::AudioPipeline::delivered_frames).
    pub delivered_frames: i64,
}

/// How the system stream is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SystemCapture {
    /// Loopback of the default render endpoint, re-opened when the default
    /// device changes. The default: Application Loopback in exclude mode
    /// drops about 40 ms of audio every time any other stream starts or
    /// stops (measured), which endpoint loopback does not.
    #[default]
    DefaultEndpoint,
    /// Application Loopback, exclude-tree on this process. Kept for
    /// comparison measurements.
    ExcludeSelf,
}

impl SystemCapture {
    pub(super) fn target(self) -> CaptureTarget {
        match self {
            SystemCapture::DefaultEndpoint => CaptureTarget::DefaultRenderEndpoint,
            SystemCapture::ExcludeSelf => CaptureTarget::Process {
                pid: current_pid(),
                mode: LoopbackMode::ExcludeTree,
            },
        }
    }

    pub(super) fn placement(self) -> Placement {
        match self {
            SystemCapture::DefaultEndpoint => Placement::Stamped,
            SystemCapture::ExcludeSelf => Placement::Counted,
        }
    }
}

/// A per-encoder-frame tap on the PCM fed to the encoder (diagnostics).
pub type PcmTap = Box<dyn FnMut(&[i16]) + Send>;

/// Optional settings for [`AudioPipeline::start_with`].
#[derive(Default)]
pub struct PipelineOptions {
    /// Receives each 1024-frame block of interleaved 16-bit PCM exactly as
    /// the encoder gets it.
    pub pcm_tap: Option<PcmTap>,
    /// How far behind real time the mixer runs, in ms. Default 150.
    pub latency_ms: Option<u32>,
    /// Source to start with. Default [`AudioSource::System`].
    pub initial_source: Option<AudioSource>,
    /// How to capture the system stream.
    pub system_capture: SystemCapture,
}

impl std::fmt::Debug for PipelineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineOptions")
            .field("pcm_tap", &self.pcm_tap.is_some())
            .field("latency_ms", &self.latency_ms)
            .field("initial_source", &self.initial_source)
            .field("system_capture", &self.system_capture)
            .finish()
    }
}
