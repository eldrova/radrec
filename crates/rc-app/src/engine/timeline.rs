//! The engine's clock: one epoch for both tracks, and conversions between `QueryPerformanceCounter`
//! time and packet timestamps.
//!
//! # Lip-sync compensation
//!
//! The picture in a video frame is older than the frame's timestamp: the capture stage serves
//! slot `n` at `epoch + n / 60` with a picture the compositor drew some time before that.
//! Audio has no such lag: sample `k` is what the output device played at `epoch + k / 48000`
//! (measured: within 2.5 ms). Left alone, sound would lead the picture.
//!
//! [`VIDEO_CONTENT_LAG`] is the mean of that lag as measured end to end on the target machine
//! (a window flash and a click generated at the same instant, recorded through the whole
//! engine and measured in the saved file; see `examples/av_source.rs` and
//! `tools/rc_measure.py`). On a screen that updates all the time, which is what a game is,
//! something that appears on screen is first in the frame served 12 to 29 ms later: the
//! capture stage copies the first screen update after a slot and serves that copy at the
//! next slot. The mean, relative to the audio, was 18.2 ms on the 300 Hz primary monitor
//! (22 pairs) and 19.5 ms on the 144 Hz second monitor (110 pairs).
//!
//! The engine removes the mean by starting the audio timeline that much *earlier* than the
//! video timeline: both tracks then stamp what happened at clock time `t` with
//! `t - epoch + VIDEO_CONTENT_LAG`, which [`Timeline::stamp`] computes. What remains is the
//! sampling error of a 60 fps recording, within about ±9 ms.
//!
//! The lag depends on the screen. On a screen that is mostly still, a change is copied at
//! once and served at the very next slot, 2 to 19 ms later, so the constant overcompensates
//! there: measured over eleven minutes, the mean moved from -0.3 ms to between -5 and -9 ms
//! when the rest of the screen stopped updating (sound that much after the picture, the
//! direction that is hard to notice). The constant is tuned for the moving screen.

use std::time::Duration;

use rc_core::{AUDIO_SAMPLE_RATE, Epoch, TICKS_PER_SECOND, VideoTrackConfig};

/// How much older, on average, the picture in a frame is than the frame's timestamp says.
///
/// Measured: see the module documentation. Changing the capture tuning changes it.
pub const VIDEO_CONTENT_LAG: Duration = Duration::from_millis(19);

/// Video timestamps: 60 000 units per second, one frame is 1000.
pub const VIDEO_TIMESCALE: u32 = VideoTrackConfig::TIMESCALE_60FPS;
/// One frame in [`VIDEO_TIMESCALE`] units (`VideoTrackConfig::FRAME_DURATION_60FPS`).
pub const FRAME_PTS: i64 = 1_000;

/// The pipeline's time base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeline {
    /// The video epoch: frame `n` is due at `epoch + n / 60`.
    epoch: Epoch,
    lag_ticks: i64,
}

impl Timeline {
    /// A timeline whose video epoch is `epoch`, with the measured content lag.
    pub fn new(epoch: Epoch) -> Self {
        Self::with_lag(epoch, VIDEO_CONTENT_LAG)
    }

    pub fn with_lag(epoch: Epoch, lag: Duration) -> Self {
        Self {
            epoch,
            lag_ticks: duration_to_ticks(lag),
        }
    }

    /// The epoch to hand to the capture stage.
    pub fn video_epoch(&self) -> Epoch {
        self.epoch
    }

    /// The epoch to hand to the audio stage: earlier than the video epoch by the content lag.
    pub fn audio_epoch(&self) -> Epoch {
        Epoch {
            qpc_ticks: self.epoch.qpc_ticks - self.lag_ticks,
        }
    }

    /// Timeline position, in 100 ns ticks, of what happened (was on screen, was audible) at the
    /// QPC instant `qpc_ticks`.
    pub fn stamp(&self, qpc_ticks: i64) -> i64 {
        qpc_ticks - self.epoch.qpc_ticks + self.lag_ticks
    }

    /// The `pts` of the video frame that shows timeline position `stamp`.
    pub fn video_frame_pts(stamp: i64) -> i64 {
        ticks_to_units(stamp, VIDEO_TIMESCALE).div_euclid(FRAME_PTS) * FRAME_PTS
    }
}

/// Converts 100 ns ticks to a track timescale, rounding down.
pub fn ticks_to_units(ticks: i64, timescale: u32) -> i64 {
    let scaled = i128::from(ticks) * i128::from(timescale);
    i64::try_from(scaled.div_euclid(i128::from(TICKS_PER_SECOND))).unwrap_or(i64::MAX)
}

/// Converts a video `pts` to the audio sample position of the same instant.
pub fn video_to_audio(video_pts: i64) -> i64 {
    rc_core::rescale(video_pts, VIDEO_TIMESCALE, AUDIO_SAMPLE_RATE).unwrap_or(i64::MAX)
}

pub fn duration_to_ticks(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX)
}

pub fn ticks_to_duration(ticks: i64) -> Duration {
    Duration::from_nanos(u64::try_from(ticks).unwrap_or(0).saturating_mul(100))
}

/// Where a restarted audio pipeline is anchored.
///
/// `rc-audio` produces its stream from sample 0 at the epoch it is given, so starting it long
/// after the engine's epoch would make it synthesise everything in between. A restart therefore
/// gets a later epoch and its packets are shifted back onto the engine's timeline by
/// `pts_offset` samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioAnchor {
    pub epoch: Epoch,
    /// Added to every packet `pts` of the pipeline started at `epoch`.
    pub pts_offset: i64,
}

/// One anchor step: 64 ms, which is exactly 640 000 ticks, 3072 samples and 3 AAC frames, so a
/// shifted pipeline stays on the same sample and packet grid as the original one.
const ANCHOR_STEP_TICKS: i64 = 640_000;
const ANCHOR_STEP_SAMPLES: i64 = 3_072;

impl AudioAnchor {
    /// The anchor for a pipeline started at `now_ticks`: the latest step at or before it.
    pub fn at(timeline: &Timeline, now_ticks: i64) -> Self {
        let base = timeline.audio_epoch().qpc_ticks;
        let steps = (now_ticks - base).div_euclid(ANCHOR_STEP_TICKS).max(0);
        Self {
            epoch: Epoch {
                qpc_ticks: base + steps * ANCHOR_STEP_TICKS,
            },
            pts_offset: steps * ANCHOR_STEP_SAMPLES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: Epoch = Epoch {
        qpc_ticks: 1_000_000,
    };

    #[test]
    fn audio_epoch_leads_by_the_lag() {
        let t = Timeline::with_lag(E, Duration::from_millis(9));
        assert_eq!(t.video_epoch(), E);
        assert_eq!(t.audio_epoch().qpc_ticks, 1_000_000 - 90_000);
        // Something that happens one second after the epoch is stamped 1.009 s on both tracks.
        assert_eq!(t.stamp(E.qpc_ticks + TICKS_PER_SECOND), 10_090_000);
        // Audio agrees: its own epoch plus the same stamp is the same instant.
        assert_eq!(
            t.audio_epoch().qpc_ticks + t.stamp(E.qpc_ticks + TICKS_PER_SECOND),
            E.qpc_ticks + TICKS_PER_SECOND
        );
    }

    #[test]
    fn frame_pts_is_the_frame_on_screen() {
        // 1.0 s is exactly frame 60; just before it is frame 59.
        assert_eq!(Timeline::video_frame_pts(10_000_000), 60_000);
        assert_eq!(Timeline::video_frame_pts(9_999_999), 59_000);
        assert_eq!(Timeline::video_frame_pts(0), 0);
        assert_eq!(Timeline::video_frame_pts(-1), -1_000);
    }

    #[test]
    fn unit_conversions() {
        assert_eq!(FRAME_PTS, i64::from(VideoTrackConfig::FRAME_DURATION_60FPS));
        assert_eq!(ticks_to_units(10_000_000, VIDEO_TIMESCALE), 60_000);
        assert_eq!(ticks_to_units(10_000_000, AUDIO_SAMPLE_RATE), 48_000);
        assert_eq!(video_to_audio(60_000), 48_000);
        assert_eq!(duration_to_ticks(Duration::from_millis(1)), 10_000);
        assert_eq!(ticks_to_duration(10_000), Duration::from_millis(1));
        assert_eq!(ticks_to_duration(-5), Duration::ZERO);
    }

    #[test]
    fn restart_anchor_stays_on_the_packet_grid() {
        let t = Timeline::with_lag(E, Duration::ZERO);
        let first = AudioAnchor::at(&t, E.qpc_ticks + 100);
        assert_eq!(first.pts_offset, 0);
        assert_eq!(first.epoch, E);

        // Ten minutes and a bit later.
        let now = E.qpc_ticks + 600 * TICKS_PER_SECOND + 123_456;
        let later = AudioAnchor::at(&t, now);
        assert_eq!(later.pts_offset % 1024, 0, "whole AAC frames");
        assert!(later.epoch.qpc_ticks <= now);
        assert!(now - later.epoch.qpc_ticks < ANCHOR_STEP_TICKS);
        // Sample 0 of the restarted pipeline lands exactly where the original stream had it.
        let offset_ticks = later.epoch.qpc_ticks - E.qpc_ticks;
        assert_eq!(
            later.pts_offset,
            offset_ticks * i64::from(AUDIO_SAMPLE_RATE) / TICKS_PER_SECOND
        );
        assert_eq!(
            offset_ticks * i64::from(AUDIO_SAMPLE_RATE) % TICKS_PER_SECOND,
            0
        );

        // A clock that reads before the epoch (cannot happen, but must not go negative).
        assert_eq!(AudioAnchor::at(&t, E.qpc_ticks - 5).pts_offset, 0);
    }
}
