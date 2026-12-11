//! In-memory replay buffer of encoded packets and clip extraction.
//!
//! [`ReplayBuffer`] keeps the most recent video and audio [`Packet`]s of the
//! running pipeline. It is fed from the encoder and audio threads with
//! [`ReplayBuffer::push`] and cut with [`ReplayBuffer::snapshot`], which copies
//! only the packet references (payloads are shared `Arc<[u8]>`) and returns
//! immediately; muxing and disk I/O happen on the caller's side.
//!
//! # Retention rule
//!
//! "Now" is the end of the newest video frame. A clip of the last `N` seconds
//! starts at the newest video key frame whose `pts` is at or before
//! `now - N`, so the clip is at least `N` seconds long whenever the buffer
//! holds that much; otherwise it starts at the oldest retained key frame.
//! The buffer therefore keeps exactly the group of pictures that contains
//! `now - N` plus everything after it, and always evicts whole groups of
//! pictures, so the retained video starts on a key frame.
//!
//! Audio is kept from the packet that a decoder needs to reproduce the sound
//! at the first retained video frame: the timeline position of that frame
//! plus the encoder delay, minus one packet of decoder pre-roll (see
//! [`ReplayConfig`] and the timeline contract in `rc-core`).
//!
//! # Byte cap
//!
//! The byte cap is a safety net. When it is exceeded the oldest group of
//! pictures is evicted even if that makes the buffer shorter than the
//! configured duration. If a single group of pictures alone exceeds the cap
//! (the encoder stopped emitting key frames), the video is discarded and the
//! buffer restarts at the next key frame.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rc_core::{AudioTrackConfig, Packet, Track, VideoTrackConfig, rescale};

/// Errors returned by the replay buffer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A clip was requested before the buffer received a video key frame.
    #[error("the replay buffer holds no video yet")]
    Empty,
    /// The configuration cannot describe a timeline.
    #[error("invalid replay buffer configuration: {0}")]
    InvalidConfig(&'static str),
}

/// Timing parameters and limits of a [`ReplayBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayConfig {
    /// Video timescale (units per second of video `pts`).
    pub video_timescale: u32,
    /// Audio sample rate (units per second of audio `pts`).
    pub audio_sample_rate: u32,
    /// [`AudioTrackConfig::encoder_delay`]: decoded audio lags packet
    /// timestamps by this many samples.
    pub audio_encoder_delay: u32,
    /// Samples of decoder pre-roll kept in front of the first needed audio
    /// sample. One AAC frame (1024) is enough for AAC-LC.
    pub audio_preroll: u32,
    /// How much the user wants to be able to save ("the last N seconds").
    pub duration: Duration,
    /// Upper bound on the payload bytes held, as a safety net.
    pub max_bytes: u64,
}

impl ReplayConfig {
    /// Builds a configuration from the track configs of the pipeline.
    #[must_use]
    pub fn new(
        video: &VideoTrackConfig,
        audio: &AudioTrackConfig,
        duration: Duration,
        max_bytes: u64,
    ) -> Self {
        Self {
            video_timescale: video.timescale,
            audio_sample_rate: audio.sample_rate,
            audio_encoder_delay: audio.encoder_delay,
            audio_preroll: audio.samples_per_frame,
            duration,
            max_bytes,
        }
    }
}

/// The packets of one clip, oldest first.
///
/// `video` starts with a key frame and ends with the newest complete frame.
/// `audio` starts early enough to cover the first video frame after encoder
/// delay and decoder pre-roll and contains no packet that starts after the
/// end of the video. `audio` can be empty if no audio was pushed.
#[derive(Debug, Clone, Default)]
pub struct ReplayClip {
    pub video: Vec<Packet>,
    pub audio: Vec<Packet>,
}

impl ReplayClip {
    /// Duration of the video in the clip, from its first frame to the end of
    /// its last frame, given the video timescale.
    #[must_use]
    pub fn video_duration(&self, video_timescale: u32) -> Duration {
        match (self.video.first(), self.video.last()) {
            (Some(first), Some(last)) => {
                ticks_to_duration(last.end_pts() - first.pts, video_timescale)
            }
            _ => Duration::ZERO,
        }
    }
}

/// A point-in-time view of the buffer for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayStats {
    /// Span of the retained video, from the oldest key frame to the end of
    /// the newest frame.
    pub duration_held: Duration,
    pub video_packets: usize,
    pub audio_packets: usize,
    pub video_bytes: u64,
    pub audio_bytes: u64,
    /// Packets rejected because their timestamps went backwards, or video
    /// packets dropped while waiting for a key frame.
    pub rejected_packets: u64,
    /// The configured "last N seconds".
    pub duration_setting: Duration,
    pub max_bytes: u64,
}

impl ReplayStats {
    #[must_use]
    pub fn bytes_held(&self) -> u64 {
        self.video_bytes + self.audio_bytes
    }
}

/// A thread-safe, time- and size-bounded buffer of the most recent packets.
#[derive(Debug)]
pub struct ReplayBuffer {
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy)]
struct KeyFrame {
    /// Sequence number of the key frame among all video packets ever kept.
    seq: u64,
    pts: i64,
}

#[derive(Debug)]
struct Inner {
    video_timescale: u32,
    audio_sample_rate: u32,
    /// Encoder delay minus pre-roll: audio is needed from the timeline
    /// position of the first frame plus this many samples.
    audio_lead: i64,
    /// Encoder delay: decoded position of a timeline sample.
    audio_delay: i64,
    duration: Duration,
    duration_ticks: i64,
    max_bytes: u64,

    video: VecDeque<Packet>,
    /// Sequence number of `video[0]`.
    video_front_seq: u64,
    keyframes: VecDeque<KeyFrame>,
    audio: VecDeque<Packet>,
    video_bytes: u64,
    audio_bytes: u64,
    last_video_pts: Option<i64>,
    last_audio_pts: Option<i64>,
    rejected: u64,
}

/// Extra audio retained (beyond the configured duration) while no video is
/// present, so that video arriving late still finds its audio.
const AUDIO_ONLY_SLACK: Duration = Duration::from_secs(5);

impl ReplayBuffer {
    /// Creates an empty buffer.
    ///
    /// # Errors
    /// [`Error::InvalidConfig`] if a timescale is zero.
    pub fn new(config: &ReplayConfig) -> Result<Self, Error> {
        if config.video_timescale == 0 {
            return Err(Error::InvalidConfig("video timescale is zero"));
        }
        if config.audio_sample_rate == 0 {
            return Err(Error::InvalidConfig("audio sample rate is zero"));
        }
        let audio_delay = i64::from(config.audio_encoder_delay);
        let inner = Inner {
            video_timescale: config.video_timescale,
            audio_sample_rate: config.audio_sample_rate,
            audio_lead: audio_delay - i64::from(config.audio_preroll),
            audio_delay,
            duration: config.duration,
            duration_ticks: duration_to_ticks(config.duration, config.video_timescale),
            max_bytes: config.max_bytes,
            video: VecDeque::new(),
            video_front_seq: 0,
            keyframes: VecDeque::new(),
            audio: VecDeque::new(),
            video_bytes: 0,
            audio_bytes: 0,
            last_video_pts: None,
            last_audio_pts: None,
            rejected: 0,
        };
        Ok(Self {
            inner: Mutex::new(inner),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Every mutation of `Inner` leaves it consistent before anything that
        // could panic, so a poisoned lock still guards valid data.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds one packet. Called from the encoder and audio threads.
    ///
    /// Amortised O(1); allocates only when a queue grows past its previous
    /// high-water mark. Packets whose timestamp does not increase, and video
    /// packets before the first key frame, are dropped and counted in
    /// [`ReplayStats::rejected_packets`].
    pub fn push(&self, packet: Packet) {
        let mut inner = self.lock();
        inner.push(packet);
    }

    /// Changes the "last N seconds" setting while running. Shrinking evicts
    /// at once; growing takes effect as new packets arrive.
    pub fn set_duration(&self, duration: Duration) {
        let mut inner = self.lock();
        inner.duration = duration;
        inner.duration_ticks = duration_to_ticks(duration, inner.video_timescale);
        inner.evict();
    }

    /// Changes the byte cap while running.
    pub fn set_max_bytes(&self, max_bytes: u64) {
        let mut inner = self.lock();
        inner.max_bytes = max_bytes;
        inner.evict();
    }

    /// Drops everything. The next video packet kept will be a key frame.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.clear_video();
        inner.audio.clear();
        inner.audio_bytes = 0;
    }

    /// Snapshots a clip of the configured duration. See [`Self::snapshot_last`].
    ///
    /// # Errors
    /// [`Error::Empty`] if no video key frame has been received.
    pub fn snapshot(&self) -> Result<ReplayClip, Error> {
        let inner = self.lock();
        let ticks = inner.duration_ticks;
        inner.snapshot(ticks)
    }

    /// Snapshots a clip of the last `last` of video: from the newest key
    /// frame at or before `now - last` (or the oldest key frame held) to the
    /// newest frame, plus the audio covering that span.
    ///
    /// Only packet references are copied under the lock.
    ///
    /// # Errors
    /// [`Error::Empty`] if no video key frame has been received.
    pub fn snapshot_last(&self, last: Duration) -> Result<ReplayClip, Error> {
        let inner = self.lock();
        let ticks = duration_to_ticks(last, inner.video_timescale);
        inner.snapshot(ticks)
    }

    /// Current statistics.
    #[must_use]
    pub fn stats(&self) -> ReplayStats {
        let inner = self.lock();
        let duration_held = match (inner.video.front(), inner.video.back()) {
            (Some(first), Some(last)) => {
                ticks_to_duration(last.end_pts() - first.pts, inner.video_timescale)
            }
            _ => Duration::ZERO,
        };
        ReplayStats {
            duration_held,
            video_packets: inner.video.len(),
            audio_packets: inner.audio.len(),
            video_bytes: inner.video_bytes,
            audio_bytes: inner.audio_bytes,
            rejected_packets: inner.rejected,
            duration_setting: inner.duration,
            max_bytes: inner.max_bytes,
        }
    }
}

impl Inner {
    fn push(&mut self, packet: Packet) {
        match packet.track {
            Track::Video => self.push_video(packet),
            Track::Audio => self.push_audio(packet),
        }
        self.evict();
    }

    fn push_video(&mut self, packet: Packet) {
        if self.last_video_pts.is_some_and(|last| packet.pts <= last) {
            self.rejected += 1;
            tracing::warn!(pts = packet.pts, "replay: video timestamp did not increase");
            return;
        }
        if self.video.is_empty() && !packet.is_sync() {
            self.rejected += 1;
            return;
        }
        self.last_video_pts = Some(packet.pts);
        if packet.is_sync() {
            let seq = self.video_front_seq + len_u64(self.video.len());
            self.keyframes.push_back(KeyFrame {
                seq,
                pts: packet.pts,
            });
        }
        self.video_bytes += len_u64(packet.data.len());
        self.video.push_back(packet);
    }

    fn push_audio(&mut self, packet: Packet) {
        if self.last_audio_pts.is_some_and(|last| packet.pts <= last) {
            self.rejected += 1;
            tracing::warn!(pts = packet.pts, "replay: audio timestamp did not increase");
            return;
        }
        self.last_audio_pts = Some(packet.pts);
        self.audio_bytes += len_u64(packet.data.len());
        self.audio.push_back(packet);
    }

    fn video_to_audio(&self, video_pts: i64) -> i64 {
        rescale(video_pts, self.video_timescale, self.audio_sample_rate).unwrap_or(video_pts)
    }

    fn evict(&mut self) {
        // Duration: drop the oldest group of pictures while the next key
        // frame is still at or before `now - N`.
        if let Some(newest_end) = self.video.back().map(Packet::end_pts) {
            let cut = newest_end.saturating_sub(self.duration_ticks);
            while self.keyframes.get(1).is_some_and(|k| k.pts <= cut) {
                self.drop_oldest_gop();
            }
        }

        // Byte cap.
        while self.video_bytes + self.audio_bytes > self.max_bytes {
            if self.keyframes.len() >= 2 {
                self.drop_oldest_gop();
            } else if !self.video.is_empty() {
                tracing::warn!(
                    max_bytes = self.max_bytes,
                    "replay: one group of pictures exceeds the byte cap; discarding video"
                );
                self.clear_video();
            } else if let Some(p) = self.audio.pop_front() {
                self.audio_bytes -= len_u64(p.data.len());
            } else {
                break;
            }
        }

        // Audio: keep from the packet needed by the oldest possible clip.
        let horizon = match self.video.front() {
            Some(front) => self.video_to_audio(front.pts) + self.audio_lead,
            None => match self.audio.back() {
                Some(newest) => {
                    let keep = duration_to_ticks(
                        self.duration.saturating_add(AUDIO_ONLY_SLACK),
                        self.audio_sample_rate,
                    );
                    newest.end_pts().saturating_sub(keep) + self.audio_lead - self.audio_delay
                }
                None => return,
            },
        };
        while self.audio.front().is_some_and(|p| p.end_pts() <= horizon) {
            if let Some(p) = self.audio.pop_front() {
                self.audio_bytes -= len_u64(p.data.len());
            }
        }
    }

    fn drop_oldest_gop(&mut self) {
        let Some(next) = self.keyframes.get(1).copied() else {
            return;
        };
        while self.video_front_seq < next.seq {
            match self.video.pop_front() {
                Some(p) => self.video_bytes -= len_u64(p.data.len()),
                None => break,
            }
            self.video_front_seq += 1;
        }
        self.video_front_seq = next.seq;
        self.keyframes.pop_front();
    }

    fn clear_video(&mut self) {
        self.video_front_seq += len_u64(self.video.len());
        self.video.clear();
        self.keyframes.clear();
        self.video_bytes = 0;
    }

    fn snapshot(&self, ticks: i64) -> Result<ReplayClip, Error> {
        let newest_end = self.video.back().map(Packet::end_pts).ok_or(Error::Empty)?;
        let cut = newest_end.saturating_sub(ticks);
        let after = self.keyframes.partition_point(|k| k.pts <= cut);
        let start = self
            .keyframes
            .get(after.saturating_sub(1))
            .copied()
            .ok_or(Error::Empty)?;
        let first = usize::try_from(start.seq - self.video_front_seq).map_err(|_| Error::Empty)?;
        let video: Vec<Packet> = self.video.range(first..).cloned().collect();

        let audio_from = self.video_to_audio(start.pts) + self.audio_lead;
        let audio_to = self.video_to_audio(newest_end) + self.audio_delay;
        let a_first = self.audio.partition_point(|p| p.end_pts() <= audio_from);
        let a_end = self.audio.partition_point(|p| p.pts < audio_to);
        let audio: Vec<Packet> = if a_first < a_end {
            self.audio.range(a_first..a_end).cloned().collect()
        } else {
            Vec::new()
        };
        Ok(ReplayClip { video, audio })
    }
}

fn len_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

fn duration_to_ticks(duration: Duration, timescale: u32) -> i64 {
    let ticks = duration.as_nanos() * u128::from(timescale) / 1_000_000_000;
    i64::try_from(ticks).unwrap_or(i64::MAX)
}

fn ticks_to_duration(ticks: i64, timescale: u32) -> Duration {
    if timescale == 0 || ticks <= 0 {
        return Duration::ZERO;
    }
    let nanos = i128::from(ticks) * 1_000_000_000 / i128::from(timescale);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
