//! MP4 writers for clips (moov first) and crash-safe long recordings.
//!
//! * [`write_clip`] / [`write_clip_file`]: everything is in memory (a replay
//!   buffer snapshot), so the file is a conventional fast-start MP4:
//!   `ftyp`, `moov`, `mdat`, no fragments.
//! * [`RecordingWriter`]: recordings of unknown length. The file is a
//!   fragmented MP4 while recording (crash-safe: every fragment is complete
//!   on disk once written) and becomes a regular MP4 with a full index when
//!   finished cleanly. See [`recording`](RecordingWriter) for the layout.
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
//! The first video frame is presented at time zero. The audio track's edit
//! list starts at the decoded audio sample that sounds with that frame
//! (timeline position of the frame plus `encoder_delay`), so encoder priming
//! and the lead-in of the first packets are skipped sample-accurately; one
//! extra AAC packet before that point is stored as decoder pre-roll. The
//! audio edit ends with the video.

mod aac;
mod av1;
mod boxes;
mod clip;
mod mp4;
mod recording;
mod timing;

use std::time::Duration;

use rc_core::{Track, VideoCodec, VideoTrackConfig};

pub use clip::{ClipAudio, ClipSummary, write_clip, write_clip_file};
pub use recording::{
    RecordingOptions, RecordingState, RecordingStats, RecordingSummary, RecordingWriter,
};

/// Errors from the MP4 writers.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid AV1 data: {0}")]
    Av1(&'static str),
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

fn ticks_to_duration(ticks: u64, timescale: u32) -> Duration {
    if timescale == 0 {
        return Duration::ZERO;
    }
    let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(timescale);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}
