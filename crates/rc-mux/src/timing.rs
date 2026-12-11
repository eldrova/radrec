//! Audio/video alignment shared by both writers.
//!
//! Timeline contract (see `rc-core`): video `pts` and audio timeline samples
//! count from the same epoch, and the sound at timeline sample `k` is found
//! at decoded audio position `k + encoder_delay`, where decoded position `p`
//! belongs to the packet with `pts <= p < end_pts`.
//!
//! The first video frame is presented at time zero. Its sound is at decoded
//! position `target = rescale(first_video_pts) + encoder_delay`.
//!
//! # What is stored, and why
//!
//! The audio media of a file starts with the packet that contains `target`,
//! and the audio edit list starts the presentation `target - first_pts`
//! samples into it (0 to one frame minus one sample). Readers that honour
//! edit lists (ffmpeg, browsers) are therefore sample-accurate. Readers that
//! ignore them and play the media from its first sample (the Media
//! Foundation MPEG-4 source does, for non-fragmented files) play the audio
//! late by that same amount: less than one audio frame, 21.3 ms at 48 kHz.
//! That is the smallest error a packet-granular start allows. No packet is
//! stored before the one containing `target`: a decoder pre-roll packet
//! would make the edit-list-honouring readers' first 21 ms marginally
//! cleaner and push every other reader a further frame out of sync.
//!
//! The audio media never starts *after* `target`, and never has a hole. If
//! the first packet comes later than `target`, or packets are missing in the
//! middle, the hole is filled with real silent AAC frames
//! ([`crate::aac::silent_frame`]) instead of an empty edit or a jump in
//! decode time, which the edit-list-ignoring readers would skip, playing
//! everything after it early by the length of the hole. A hole in the middle
//! is filled with the nearest whole number of frames, so the audio after it
//! is at most half a frame off (the audio stage restarts on arbitrary sample
//! positions, not on the packet grid).

use rc_core::{AudioTrackConfig, Packet, rescale};

use crate::Error;
use crate::mp4::Edit;

/// The longest hole filled with silent frames. A longer one cannot belong to
/// one continuous recording; the packet after it is dropped.
pub(crate) const MAX_FILL_SECONDS: u64 = 3_600;

/// The span of decoded audio positions a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioWindow {
    /// Decoded position that plays together with the first video frame; the
    /// first decoded position the file needs.
    pub target: i64,
    /// Decoded position that plays together with the end of the video;
    /// packets starting at or after it are not needed.
    pub end: Option<i64>,
}

impl AudioWindow {
    pub(crate) fn new(
        video_start_pts: i64,
        video_timescale: u32,
        audio: &AudioTrackConfig,
    ) -> Result<Self, Error> {
        let start = rescale(video_start_pts, video_timescale, audio.sample_rate)
            .ok_or(Error::Overflow("timestamp"))?;
        Ok(Self {
            target: start + i64::from(audio.encoder_delay),
            end: None,
        })
    }

    pub(crate) fn with_end(
        mut self,
        video_end_pts: i64,
        video_timescale: u32,
        audio: &AudioTrackConfig,
    ) -> Result<Self, Error> {
        let end = rescale(video_end_pts, video_timescale, audio.sample_rate)
            .ok_or(Error::Overflow("timestamp"))?;
        self.end = Some(end + i64::from(audio.encoder_delay));
        Ok(self)
    }

    /// Whether the file needs `p` at the start (ignores the end): it ends
    /// after the first needed position.
    pub(crate) fn needed_at_start(&self, p: &Packet, samples_per_frame: u32) -> bool {
        p.pts + i64::from(packet_samples(p, samples_per_frame)) > self.target
    }

    /// Whether `p` starts before the end of the video.
    pub(crate) fn before_end(&self, p: &Packet) -> bool {
        self.end.is_none_or(|end| p.pts < end)
    }
}

/// Samples in an audio packet: its duration, or the frame size if unset.
pub(crate) fn packet_samples(p: &Packet, samples_per_frame: u32) -> u32 {
    if p.duration > 0 {
        p.duration
    } else {
        samples_per_frame
    }
}

/// How many silent frames to store in front of a first packet at
/// `first_pts` so that the audio media starts at or before `target` (on the
/// first packet's frame grid). Zero if the packet already does.
pub(crate) fn lead_in_frames(target: i64, first_pts: i64, samples_per_frame: u32) -> u64 {
    let frame = i64::from(samples_per_frame.max(1));
    let missing = first_pts - target;
    if missing <= 0 {
        return 0;
    }
    u64::try_from((missing + frame - 1) / frame).unwrap_or(0)
}

/// How many silent frames fill the hole between the end of the previous
/// packet (`expected`) and a packet at `pts`: the nearest whole number.
pub(crate) fn hole_frames(expected: i64, pts: i64, samples_per_frame: u32) -> u64 {
    let frame = i64::from(samples_per_frame.max(1));
    let hole = pts - expected;
    if hole <= 0 {
        return 0;
    }
    u64::try_from((hole + frame / 2) / frame).unwrap_or(0)
}

/// The most silent frames one fill may insert.
pub(crate) fn max_fill_frames(audio: &AudioTrackConfig) -> u64 {
    MAX_FILL_SECONDS * u64::from(audio.sample_rate) / u64::from(audio.samples_per_frame.max(1))
}

/// Edit list of the audio track for a file whose first audio sample has
/// decoded position `first_audio_pts` and whose audio media lasts
/// `media_duration` samples, so that decoded position `target` plays at
/// time zero and nothing plays past `video_duration` (movie timescale).
///
/// When the media starts after `target` (only when the hole could not be
/// filled with silence) the list starts with an empty edit.
///
/// Returns an empty list if no audio overlaps the video.
pub(crate) fn audio_edits(
    target: i64,
    first_audio_pts: i64,
    media_duration: u64,
    video_duration: u64,
    sample_rate: u32,
    movie_timescale: u32,
) -> Result<Vec<Edit>, Error> {
    let to_movie = |samples: i64| -> Result<u64, Error> {
        let v = rescale(samples, sample_rate, movie_timescale).ok_or(Error::Overflow("edit"))?;
        Ok(u64::try_from(v).unwrap_or(0))
    };
    let media = i64::try_from(media_duration).map_err(|_| Error::Overflow("audio duration"))?;
    let media_time = target - first_audio_pts;
    if media_time >= 0 {
        let available = media - media_time;
        if available <= 0 {
            return Ok(Vec::new());
        }
        let duration = to_movie(available)?.min(video_duration);
        if duration == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![Edit {
            duration,
            media_time,
        }])
    } else {
        // Audio starts after the first video frame: silence first.
        let gap = to_movie(-media_time)?;
        if gap >= video_duration {
            return Ok(Vec::new());
        }
        let duration = to_movie(media)?.min(video_duration - gap);
        Ok(vec![
            Edit {
                duration: gap,
                media_time: -1,
            },
            Edit {
                duration,
                media_time: 0,
            },
        ])
    }
}

/// Presentation duration of an edit list in the movie timescale.
pub(crate) fn presentation_duration(edits: &[Edit]) -> u64 {
    edits.iter().map(|e| e.duration).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_skip_priming_and_lead_in() {
        // First frame at sample 528 000, delay 1024, first packet at 528 384.
        let e = audio_edits(529_024, 528_384, 48_000 * 20, 600_000, 48_000, 60_000).unwrap();
        assert_eq!(
            e,
            vec![Edit {
                duration: 600_000,
                media_time: 640
            }]
        );
    }

    #[test]
    fn edits_clamp_to_available_audio() {
        let e = audio_edits(1024, 0, 48_000, 120_000, 48_000, 60_000).unwrap();
        // 46 976 samples after the target = 58 720 movie units.
        assert_eq!(e[0].duration, 58_720);
    }

    #[test]
    fn unfillable_late_audio_gets_an_empty_edit() {
        let e = audio_edits(1024, 1024 + 4800, 48_000, 120_000, 48_000, 60_000).unwrap();
        assert_eq!(
            e[0],
            Edit {
                duration: 6_000,
                media_time: -1
            }
        );
        assert_eq!(
            e[1],
            Edit {
                duration: 60_000,
                media_time: 0
            }
        );
    }

    #[test]
    fn no_overlap_means_no_audio() {
        assert!(
            audio_edits(100_000, 0, 1024, 60_000, 48_000, 60_000)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn lead_in_reaches_back_to_the_target_on_the_packet_grid() {
        assert_eq!(lead_in_frames(1000, 1000, 1024), 0);
        assert_eq!(lead_in_frames(1000, 900, 1024), 0);
        assert_eq!(lead_in_frames(1000, 1001, 1024), 1);
        assert_eq!(lead_in_frames(1000, 2024, 1024), 1);
        assert_eq!(lead_in_frames(1000, 2025, 1024), 2);
        // 2.485 s late at 48 kHz: 119 280 samples = 116.5 frames.
        let n = lead_in_frames(0, 119_280, 1024);
        assert_eq!(n, 117);
        let media_start = 119_280 - 117 * 1024;
        assert!((-1023..=0).contains(&media_start));
    }

    #[test]
    fn holes_are_filled_to_the_nearest_frame() {
        assert_eq!(hole_frames(5000, 5000, 1024), 0);
        assert_eq!(hole_frames(5000, 4000, 1024), 0);
        assert_eq!(hole_frames(5000, 5511, 1024), 0);
        assert_eq!(hole_frames(5000, 5512, 1024), 1);
        assert_eq!(hole_frames(5000, 5000 + 1024, 1024), 1);
        assert_eq!(hole_frames(5000, 5000 + 10 * 1024 + 511, 1024), 10);
        assert_eq!(hole_frames(5000, 5000 + 10 * 1024 + 512, 1024), 11);
    }
}
