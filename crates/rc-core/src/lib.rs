//! Shared data types for the Record and Clip pipeline.
//!
//! Every stage (capture, encode, audio, replay buffer, muxer) exchanges the
//! types defined here, so this crate is the contract between them. It has no
//! dependencies and contains no platform code.
//!
//! # Timeline contract
//!
//! The pipeline has one **epoch**: the instant the pipeline starts, taken from
//! `QueryPerformanceCounter`. Both tracks count time from that epoch.
//!
//! * Video is strictly constant frame rate. Frame `n` is presented at
//!   `n * frame_duration / timescale` seconds after the epoch, so its packet
//!   has `pts == n * frame_duration`.
//! * Audio is a gapless stream of samples. Sample `k` is the sound that was
//!   playing `k / sample_rate` seconds after the epoch. The audio stage is
//!   responsible for keeping that true (silence filling, drift correction).
//!
//! Because of this, a video `pts` and an audio `pts` that convert to the same
//! number of seconds describe the same instant, and no stage downstream of
//! capture needs a wall clock.

use std::sync::Arc;

/// Number of 100 ns ticks in a second. `QueryPerformanceCounter`-derived
/// timestamps from WASAPI and Windows.Graphics.Capture use this unit.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// The pipeline epoch: the instant both tracks count time from.
///
/// `qpc_ticks` is a `QueryPerformanceCounter` reading converted to 100 ns
/// units (`counter * 10_000_000 / frequency`), which is the same clock and
/// unit as WASAPI's `pu64QPCPosition` and Windows.Graphics.Capture's
/// `SystemRelativeTime`. The application reads it once at pipeline start and
/// hands the same value to the video and audio stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Epoch {
    pub qpc_ticks: i64,
}

/// Which elementary stream a packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    Video,
    Audio,
}

/// Whether a decoder can start decoding at this packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncPoint {
    /// Video: an AV1 key frame (shown, with a sequence header) — a clip may
    /// start here. Audio: every AAC frame is a sync sample.
    Yes,
    /// Depends on earlier packets.
    No,
}

/// One encoded access unit: an AV1 temporal unit or one AAC frame.
///
/// Cloning is cheap; the payload is shared.
#[derive(Debug, Clone)]
pub struct Packet {
    pub track: Track,
    /// Presentation time in the track's timescale, counted from the epoch.
    ///
    /// Audio: the index of the packet's first sample in the *encoded* stream
    /// (`frame_index * samples_per_frame`). The sound it carries is earlier by
    /// [`AudioTrackConfig::encoder_delay`] samples; see that field.
    pub pts: i64,
    /// Decode time in the track's timescale. Equal to `pts` for AV1 and AAC.
    pub dts: i64,
    /// Duration in the track's timescale.
    pub duration: u32,
    pub sync: SyncPoint,
    pub data: Arc<[u8]>,
}

impl Packet {
    /// Presentation time of the end of this packet, in the track's timescale.
    #[must_use]
    pub fn end_pts(&self) -> i64 {
        self.pts + i64::from(self.duration)
    }

    #[must_use]
    pub fn is_sync(&self) -> bool {
        self.sync == SyncPoint::Yes
    }
}

/// Colour description written into the container (`colr` box, type `nclx`)
/// and signalled in the bitstream. Values are ISO/IEC 23091-2 code points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorInfo {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub range: ColorRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    /// Studio range: luma 16..=235, chroma 16..=240.
    Limited,
    /// Full range: 0..=255.
    Full,
}

impl ColorInfo {
    /// BT.709 primaries, transfer and matrix, limited range: the only colour
    /// format this recorder produces (SDR).
    pub const BT709_LIMITED: Self = Self {
        primaries: 1,
        transfer: 1,
        matrix: 1,
        range: ColorRange::Limited,
    };
}

/// Codec-specific setup data for the video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoCodec {
    /// AV1, Main profile, 8-bit 4:2:0.
    Av1 {
        /// The sequence header OBU exactly as the encoder reports it
        /// (AMF `Av1ExtraData`). The muxer stores it as `configOBUs` in the
        /// `av1C` box and parses profile/level from it.
        sequence_header: Arc<[u8]>,
    },
}

/// Everything a muxer needs to describe the video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackConfig {
    pub width: u32,
    pub height: u32,
    /// Units per second for video `pts`/`dts`/`duration`.
    pub timescale: u32,
    /// Duration of one frame in `timescale` units. Every frame has it.
    pub frame_duration: u32,
    pub codec: VideoCodec,
    pub color: ColorInfo,
}

impl VideoTrackConfig {
    /// Timescale used for 60 fps video: one frame is 1000 units.
    pub const TIMESCALE_60FPS: u32 = 60_000;
    pub const FRAME_DURATION_60FPS: u32 = 1_000;
}

/// Codec-specific setup data for the audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCodec {
    /// AAC-LC. `audio_specific_config` is the MPEG-4 AudioSpecificConfig
    /// bytes, stored in the `esds` box.
    AacLc { audio_specific_config: Arc<[u8]> },
}

/// Everything a muxer needs to describe the audio track.
///
/// The audio timescale is always `sample_rate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// Samples per encoded frame (1024 for AAC-LC).
    pub samples_per_frame: u32,
    /// Encoder priming: the number of samples the decoded stream lags behind
    /// the packet timestamps. The sound at timeline sample `k` is found at
    /// decoded-stream position `k + encoder_delay`. Muxers must skip this many
    /// decoded samples with an edit list.
    pub encoder_delay: u32,
    /// Average bitrate in bits per second, for the `esds` box.
    pub bitrate: u32,
    pub codec: AudioCodec,
}

/// The fixed output format of this recorder: 2560x1440, 60 fps, SDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl OutputFormat {
    pub const QHD_60: Self = Self {
        width: 2560,
        height: 1440,
        fps: 60,
    };
}

/// Audio capture and mixing format used everywhere before the AAC encoder.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

/// Converts a time in one timescale to another, rounding to nearest.
///
/// Returns `None` if `from_scale` is zero or the result does not fit in `i64`.
#[must_use]
pub fn rescale(value: i64, from_scale: u32, to_scale: u32) -> Option<i64> {
    if from_scale == 0 {
        return None;
    }
    let from = i128::from(from_scale);
    let scaled = i128::from(value) * i128::from(to_scale);
    let half = from / 2;
    let rounded = if scaled >= 0 {
        (scaled + half) / from
    } else {
        (scaled - half) / from
    };
    i64::try_from(rounded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescale_video_frame_to_audio_samples() {
        // Frame 60 at 60 fps is exactly one second: 48 000 samples.
        let pts = 60 * i64::from(VideoTrackConfig::FRAME_DURATION_60FPS);
        assert_eq!(
            rescale(pts, VideoTrackConfig::TIMESCALE_60FPS, AUDIO_SAMPLE_RATE),
            Some(48_000)
        );
    }

    #[test]
    fn rescale_rounds_to_nearest_and_handles_negatives() {
        assert_eq!(rescale(1, 3, 1), Some(0));
        assert_eq!(rescale(2, 3, 1), Some(1));
        assert_eq!(rescale(-2, 3, 1), Some(-1));
        assert_eq!(rescale(5, 0, 1), None);
    }

    #[test]
    fn packet_end_pts() {
        let p = Packet {
            track: Track::Audio,
            pts: 2048,
            dts: 2048,
            duration: 1024,
            sync: SyncPoint::Yes,
            data: Arc::from(&[0u8; 4][..]),
        };
        assert_eq!(p.end_pts(), 3072);
        assert!(p.is_sync());
    }
}
