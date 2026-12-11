//! Audio/video alignment shared by both writers.
//!
//! Timeline contract (see `rc-core`): video `pts` and audio timeline samples
//! count from the same epoch, and the sound at timeline sample `k` is found
//! at decoded audio position `k + encoder_delay`, where decoded position `p`
//! belongs to the packet with `pts <= p < end_pts`.
//!
//! The first video frame is presented at time zero. Its sound is at decoded
//! position `target = rescale(first_video_pts) + encoder_delay`; the audio
//! edit list starts the audio presentation exactly there, so the encoder
//! priming and whatever part of the first packets lies before the first
//! frame are skipped sample-accurately. One extra packet before `target` is
//! kept as decoder pre-roll.

use rc_core::{AudioTrackConfig, Packet, rescale};

use crate::Error;
use crate::mp4::Edit;

/// The span of decoded audio positions a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioWindow {
    /// First decoded position kept (pre-roll included).
    pub from: i64,
    /// Decoded position that plays together with the first video frame.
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
        let target = start + i64::from(audio.encoder_delay);
        Ok(Self {
            from: target - i64::from(audio.samples_per_frame),
            target,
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

    /// Whether the file needs `p` at the start (ignores the end).
    pub(crate) fn needed_at_start(&self, p: &Packet) -> bool {
        p.end_pts() > self.from
    }

    /// Whether `p` starts before the end of the video.
    pub(crate) fn before_end(&self, p: &Packet) -> bool {
        self.end.is_none_or(|end| p.pts < end)
    }
}

/// Edit list of the audio track for a file whose first audio sample has
/// decoded position `first_audio_pts` and whose audio media lasts
/// `media_duration` samples, so that decoded position `target` plays at
/// time zero and nothing plays past `video_duration` (movie timescale).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_skip_priming_and_lead_in() {
        // First frame at sample 528 000, delay 1024, first packet at 527 360.
        let e = audio_edits(529_024, 527_360, 48_000 * 20, 600_000, 48_000, 60_000).unwrap();
        assert_eq!(
            e,
            vec![Edit {
                duration: 600_000,
                media_time: 1_664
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
    fn late_audio_gets_an_empty_edit() {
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
}
