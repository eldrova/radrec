//! MP4 writers for clips (moov first) and crash-safe long recordings.
//!
//! * [`write_clip`] / [`write_clip_file`]: everything is in memory (a replay
//!   buffer snapshot), so the file is a conventional fast-start MP4:
//!   `ftyp`, `moov`, `mdat`, no fragments.
//! * [`RecordingWriter`]: recordings of unknown length. The file is a
//!   fragmented MP4 while recording (crash-safe: every fragment is complete
//!   on disk once written) and becomes a regular MP4 with a full index when
//!   finished cleanly. See [`recording`](RecordingWriter) for the layout.
//! * [`recover`]: turns a recording that was never finished (crash, power
//!   cut, full disk) into a regular MP4, and [`inspect_recording`] tells such
//!   a file from a finished one. [`sweep_partial_clips`] deals with clips a
//!   killed process left half written.
//! * [`read_index`] / [`trim_file`]: copy one part of a finished clip or
//!   recording, or several parts joined, into a new fast-start file without
//!   re-encoding.
//! * [`VideoReplacement`]: write a finished file again with a new encode of
//!   its video and its audio track untouched.
//!
//! # Tracks
//!
//! Track 1 is AV1 (`av01` with `av1C` built from the sequence header, `colr`
//! `nclx` from [`ColorInfo`](rc_core::ColorInfo), sync samples from
//! [`Packet::sync`](rc_core::Packet)). Temporal delimiter OBUs are removed
//! from samples; OBUs without a size field get one. There are no composition
//! offsets: AV1 samples are stored in presentation order.
//!
//! Track 2 (optional) is AAC-LC (`mp4a` with `esds`).
//!
//! # Timing
//!
//! The first video frame is presented at time zero. A frame the encoder
//! dropped leaves no sample; the frame before it lasts until the next one.
//!
//! The audio track starts with the packet that contains the sound of the
//! first video frame (timeline position of the frame plus `encoder_delay`),
//! and its edit list starts the presentation at exactly that sample, so
//! readers that honour edit lists are sample-accurate. Readers that ignore
//! them (Media Foundation, and so the built-in Windows players) play the
//! audio late by the part of that first packet that lies before the frame:
//! under one audio frame (21.3 ms at 48 kHz), 10.7 ms on average.
//!
//! Where audio is missing (it starts after the video, or the audio stage
//! was restarted in the middle) the hole is filled with silent AAC frames,
//! so no reader can collapse it and shift the sound that follows. The audio
//! edit ends with the video.
//!
//! # Ending at a chosen instant
//!
//! Audio reaches the writers about 150 ms after the video of the same
//! instant. The writers do not wait for it: a clip or recording contains the
//! audio it was given, and the audio track is simply shorter than the video
//! if it was cut off early. To end both tracks at the same instant the
//! caller waits until audio up to that instant has been pushed, then takes
//! the snapshot (`rc-replay`: `snapshot_until`) or calls
//! [`RecordingWriter::finish_at`], which leave out the video that arrived
//! in the meantime.

mod aac;
mod av1;
mod boxes;
mod clip;
mod edit;
mod h264;
mod mp4;
mod recording;
mod recovery;
mod timing;

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::time::Duration;

use rc_core::{Track, VideoCodec, VideoTrackConfig};

pub use clip::{ClipAudio, ClipSummary, clip_part_path, write_clip, write_clip_file};
pub use edit::{
    Flow, FrameInfo, H264Video, MediaIndex, ReplaceSummary, TrimRange, TrimSummary,
    VideoReplacement, read_index, trim_file,
};
pub use recording::{
    FinishOptions, MAX_GAP, RecordingEnd, RecordingOptions, RecordingState, RecordingStats,
    RecordingSummary, RecordingWriter,
};
pub use recovery::{
    PartialClips, RecordingFile, RecoveredRecording, Recovery, inspect_recording, recover,
    sweep_partial_clips,
};

/// Errors from the MP4 writers.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid AV1 data: {0}")]
    Av1(&'static str),
    #[error("invalid H.264 data: {0}")]
    H264(&'static str),
    #[error("invalid AAC configuration: {0}")]
    Aac(&'static str),
    #[error("invalid track configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("there are no video packets")]
    NoVideo,
    #[error("the first video packet is not a key frame")]
    FirstNotKeyFrame,
    #[error("{0:?} timestamps do not increase")]
    NonMonotonic(Track),
    #[error("value does not fit its MP4 field: {0}")]
    Overflow(&'static str),
    #[error("the recording queue is full (disk too slow); the recording was stopped")]
    QueueFull,
    #[error("the recording writer has stopped")]
    Stopped,
    #[error("the recording writer thread panicked")]
    WriterPanicked,
    #[error("internal error: {0}")]
    Internal(&'static str),
    /// The video timeline restarted or jumped (see [`MAX_GAP`]): what follows
    /// cannot go into the same file. The recording accepts nothing more;
    /// finish it and start a new one.
    #[error("the video timeline restarted or jumped; this recording cannot continue")]
    Discontinuity,
    /// The clip was written completely and synced, but another program kept
    /// the temporary file open and it could not be given its final name.
    /// Nothing is lost: the whole clip is at `part`. Rename it later (or let
    /// [`sweep_partial_clips`] do it at the next start).
    #[error("the clip is complete at {} but could not be renamed to {}: {source}", part.display(), path.display())]
    ClipNotRenamed {
        /// Where the complete clip is now.
        part: PathBuf,
        /// The name it was meant to get.
        path: PathBuf,
        source: std::io::Error,
    },
    /// The recording's final index could not be written. The file is intact
    /// up to its last complete fragment and plays in most players as it is;
    /// [`recover`] finishes it once the cause (usually a full disk) is gone.
    #[error("the recording at {} could not be finalised: {source}", path.display())]
    Unfinalized {
        path: PathBuf,
        source: std::io::Error,
    },
    /// [`RecordingWriter::finish_with`] gave up waiting for the disk. The
    /// writer thread keeps going and finishes the file if the disk comes
    /// back; if it does not, [`recover`] finishes it later.
    #[error("the recording was not finished within the time allowed (the disk is not responding)")]
    FinishTimeout,
    /// [`recover`] was given a file this crate's recording writer did not
    /// write, or one too damaged to tell. The file was not changed.
    #[error("not a recording written by this application: {0}")]
    NotARecording(&'static str),
    /// [`read_index`] / [`trim_file`]: the recording is fragmented: it is
    /// still being written or was never finished (see [`recover`]).
    #[error("the recording is not finished yet")]
    Unfinished,
    /// [`read_index`] / [`trim_file`]: not a file of the kind this crate
    /// writes (one AV1 video track and an optional AAC-LC track).
    #[error("this file cannot be edited: {0}")]
    Unsupported(&'static str),
    /// [`read_index`] / [`trim_file`]: the file is cut short or its index is
    /// inconsistent.
    #[error("the file is damaged: {0}")]
    Damaged(&'static str),
    #[error("invalid trim range: {0}")]
    InvalidRange(&'static str),
    /// [`trim_file`]: the destination (or its `.part` file) is already there.
    /// Nothing was overwritten.
    #[error("{} already exists", .0.display())]
    Exists(PathBuf),
    /// [`trim_file`]: the progress callback asked to stop.
    #[error("cancelled")]
    Cancelled,
    /// [`VideoReplacement`]: the new video does not have one temporal unit
    /// for every frame of the source.
    #[error("the new video has {got} frames, the source has {expected}")]
    FrameCount { expected: usize, got: usize },
}

/// Validates the video config and parses its sequence header.
fn video_sequence_header(video: &VideoTrackConfig) -> Result<av1::SequenceHeader, Error> {
    if video.timescale == 0 || video.frame_duration == 0 {
        return Err(Error::InvalidConfig(
            "video timescale or frame duration is zero",
        ));
    }
    if video.width == 0 || video.height == 0 || video.width > 0xFFFF || video.height > 0xFFFF {
        return Err(Error::InvalidConfig("video dimensions out of range"));
    }
    let VideoCodec::Av1 { sequence_header } = &video.codec;
    let header = av1::SequenceHeader::parse(sequence_header)?;
    if header.max_width < video.width || header.max_height < video.height {
        tracing::warn!(
            header_width = header.max_width,
            header_height = header.max_height,
            "AV1 sequence header is smaller than the track dimensions"
        );
    }
    let config_colour = (
        video.color.primaries,
        video.color.transfer,
        video.color.matrix,
    );
    if header.color_description.is_some_and(|c| c != config_colour) {
        tracing::warn!("AV1 sequence header colour description differs from the track config");
    }
    Ok(header)
}

/// While a file opened with these options is open, others may read it but not
/// write, rename or delete it.
fn share_read_only(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options
}

fn ticks_to_duration(ticks: u64, timescale: u32) -> Duration {
    if timescale == 0 {
        return Duration::ZERO;
    }
    let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(timescale);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}
