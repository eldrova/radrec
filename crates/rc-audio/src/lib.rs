//! Per-process and system-wide WASAPI loopback capture, mixing and AAC
//! encoding.
//!
//! The recording contains only the game's audio while a game runs, and all
//! system audio otherwise. Two loopback captures make that possible:
//!
//! * **System**: loopback of the default render endpoint, running for the
//!   whole life of the pipeline and re-opened when the default device
//!   changes. (Application Loopback in exclude mode was the first plan, but
//!   on this machine it drops about 40 ms of audio whenever any other
//!   stream starts or stops; see [`SystemCapture`].) The recorder renders
//!   no audio, so the endpoint mix is exactly "everything else".
//! * **Game**: Application Loopback, include-tree on the game's PID: the
//!   game and its child processes. Started on [`AudioPipeline::set_source`].
//!
//! Each capture is placed on the pipeline timeline, into a ring indexed by
//! timeline position ([`dsp::ring`]), by [`dsp::align`]:
//!
//! * The endpoint stream follows its packets' presentation timestamps. The
//!   difference is removed by slewing a resampler, never by cutting audio;
//!   only a real loss of data (the engine says so, or the device position
//!   jumps) starts a new segment, after a gap of the lost length.
//! * Process-loopback timestamps are not a clock (they advance at exactly
//!   the nominal rate), but the frames are the endpoint's frames, packet
//!   for packet. The game stream is anchored once, on the endpoint packet
//!   that carries the same audio, and then placed by counting frames at the
//!   endpoint stream's resampling ratio. It cannot drift against the
//!   endpoint stream however long it runs, and nothing depends on what the
//!   audio sounds like. The capture is started at a fixed moment in the
//!   engine's 10 ms period, which makes that packet unambiguous, and the
//!   30 ms of silence Windows inserts into such a stream about every 25
//!   minutes are taken out again. (An earlier version aligned the two by
//!   cross-correlation; [`dsp::xcorr`] and [`dsp::stamp`] remain as tools
//!   but the pipeline no longer uses them.)
//!
//! A mixer running 150 ms behind real time reads both rings at the same
//! position and crossfades between them ([`dsp::mixer`]), so a switch never
//! loses sync, and positions no capture wrote are silence of exactly the
//! right length. The mixed stream goes to the Media Foundation AAC-LC
//! encoder ([`aac`]); every packet's `pts` is the timeline position of its
//! first sample.
//!
//! What the application has to watch: [`AudioPipeline::status`] (which
//! source is recorded and why), [`AudioPipeline::fault`] (conditions that
//! need a restart) and, for cutting clips, [`AudioPipeline::delivered_frames`]
//! with [`AudioPipeline::delivery_latency_frames`].
//!
//! Timeline rule (see `rc-core`): sample `k` of the stream is the sound
//! that was playing `k / 48000` s after the epoch.

#![expect(
    unsafe_code,
    reason = "WASAPI, Media Foundation and Win32 calls are FFI; each block is commented"
)]

pub mod aac;
pub mod adts;
pub mod dsp;
mod error;
pub mod loopback;
mod pipeline;
pub mod sys;
pub mod wav;

pub use error::Error;
pub use pipeline::{
    AudioFault, AudioPipeline, AudioSource, AudioStats, AudioStatus, Fallback, PcmTap,
    PipelineOptions, SourceStats, SystemCapture,
};
