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
//! Each capture is placed on the pipeline timeline by its QPC timestamps
//! ([`dsp::align`]), into a ring indexed by timeline position
//! ([`dsp::ring`]). Process-loopback timestamps need correcting first
//! ([`dsp::stamp`], [`dsp::xcorr`]): they run at the nominal rate rather
//! than the device clock, and start with a per-capture offset, so the game
//! stream borrows the device drift learned from the endpoint stream and is
//! aligned to it by cross-correlation. A mixer running 150 ms behind real
//! time reads both rings at the same position and crossfades between them
//! ([`dsp::mixer`]), so a switch never loses sync, and positions no capture
//! wrote are silence of exactly the right length. The mixed stream goes to
//! the Media Foundation AAC-LC encoder ([`aac`]).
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
    AudioPipeline, AudioSource, AudioStats, AudioStatus, Fallback, PcmTap, PipelineOptions,
    SourceStats, SystemCapture,
};
