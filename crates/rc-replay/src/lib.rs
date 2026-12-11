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
//! # Ending a clip at a chosen instant
//!
//! Audio reaches the buffer later than the video of the same instant (the
//! audio stage runs about 150 ms behind), so a snapshot taken the moment a
//! key is pressed has video up to the press and audio that stops short of
//! it. The buffer does not wait. The caller does: it polls
//! [`ReplayBuffer::ends`] until both tracks have reached the instant it
//! wants the clip to end at, then calls [`ReplayBuffer::snapshot_until`],
//! which leaves out the video that arrived in the meantime. The result ends
//! at the same instant on both tracks.
//!
//! # Timeline breaks
//!
//! The pipeline keeps one continuous timeline (see `rc-core`), but an
//! encoder or pipeline rebuild can restart it or make it jump. A clip must
//! never span such a break, so the buffer empties **both** tracks and starts
//! again when it sees one:
//!
//! * a video key frame whose `pts` is not after the previous video packet
//!   (the timeline restarted); the buffer restarts from that key frame;
//! * a video packet more than [`MAX_GAP`] after the previous one (a jump);
//!   the buffer restarts from it if it is a key frame, otherwise from the
//!   next key frame;
//! * an audio packet more than [`MAX_GAP`] before the previous one (the
//!   timeline restarted and audio noticed first). The video is kept only if
//!   the new audio position lies inside the span of the video held, which
//!   means the video had already restarted.
//!
//! Each break is counted in [`ReplayStats::discontinuities`]. Everything
//! else that does not fit is dropped and counted in
//! [`ReplayStats::rejected_packets`] without disturbing what is held: video
//! that is not a key frame and does not advance, and audio that steps back
//! by less than [`MAX_GAP`] (an overlap after an audio stage restart).
//! Holes are kept as they are: a missing video frame (the encoder dropped
//! one under load) makes the frame before it last longer, and a hole in the
//! audio is the muxer's to fill with silence.
//!
//! # Byte cap
//!
//! The byte cap is a safety net. When it is exceeded the oldest group of
//! pictures is evicted even if that makes the buffer shorter than the
//! configured duration. If a single group of pictures alone exceeds the cap
//! (the encoder stopped emitting key frames), the video is discarded and the
//! buffer restarts at the next key frame.
//!
//! # Logging
//!
//! Nothing is logged while the buffer lock is held, and each kind of message
//! is written at most once a second with a count of what was left out.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rc_core::{AudioTrackConfig, Packet, Track, VideoTrackConfig, rescale};

/// The longest step between two consecutive video packets that still counts
/// as one timeline. A missing frame or a stall of the pipeline stays below
/// it and is kept as a longer frame; anything above it is a break (see the
/// crate docs), so a clip never holds a frame frozen for longer than this.
/// Audio that steps back by more than this is a restart of the timeline.
pub const MAX_GAP: Duration = Duration::from_secs(5);

/// Errors returned by the replay buffer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A clip was requested before the buffer received a video key frame, or
    /// it holds no video before the requested end.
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
/// `video` starts with a key frame and ends with the newest complete frame
/// (or the last frame before the requested end). `audio` starts early enough
/// to cover the first video frame after encoder delay and decoder pre-roll
/// and contains no packet that starts after the end of the video. `audio`
/// can be empty if no audio was pushed, and it stops short of the video if
/// the audio had not caught up when the snapshot was taken (see
/// [`ReplayBuffer::ends`]).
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

/// How far each track of the buffer reaches. See [`ReplayBuffer::ends`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayEnds {
    /// End of the newest video frame held, in the video timescale. `None`
    /// while the buffer holds no video (it may be waiting for a key frame).
    pub video: Option<i64>,
    /// Timeline position, in audio samples from the epoch, up to which sound
    /// has arrived: the end of the newest audio packet minus the encoder
    /// delay. `None` while the buffer holds no audio.
    pub audio: Option<i64>,
}

impl ReplayEnds {
    /// Whether both tracks have reached `instant` (video timescale), so a
    /// [`ReplayBuffer::snapshot_until`] that ends there is complete.
    /// `audio_instant` is the same instant in audio samples. A track the
    /// buffer holds nothing of has not reached anything.
    #[must_use]
    pub fn reached(&self, instant: i64, audio_instant: i64) -> bool {
        self.video.is_some_and(|end| end >= instant)
            && self.audio.is_some_and(|end| end >= audio_instant)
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
    /// Packets dropped without disturbing the buffer: video dropped while
    /// waiting for a key frame, video that is not a key frame and whose
    /// timestamp did not increase, and audio that overlaps what is held.
    pub rejected_packets: u64,
    /// Times the buffer was emptied because the timeline restarted or
    /// jumped (see the crate docs). [`ReplayBuffer::clear`] is not counted.
    pub discontinuities: u64,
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
    /// Origin of the log limiters' clock.
    created: Instant,
    rejected_log: LogLimiter,
    break_log: LogLimiter,
    cap_log: LogLimiter,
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
    /// [`MAX_GAP`] in the video timescale and in audio samples.
    max_video_gap: i64,
    max_audio_gap: i64,

    video: VecDeque<Packet>,
    /// Sequence number of `video[0]`.
    video_front_seq: u64,
    keyframes: VecDeque<KeyFrame>,
    audio: VecDeque<Packet>,
    video_bytes: u64,
    audio_bytes: u64,
    /// `pts` of the newest video packet of the current timeline, kept or
    /// dropped while waiting for a key frame.
    last_video_pts: Option<i64>,
    last_audio_pts: Option<i64>,
    rejected: u64,
    discontinuities: u64,
}

/// Extra audio retained (beyond the configured duration) while no video is
/// present, so that video arriving late still finds its audio.
const AUDIO_ONLY_SLACK: Duration = Duration::from_secs(5);

/// Shortest time between two log lines of one kind.
const LOG_INTERVAL_MS: u64 = 1_000;

/// What happened to a packet, reported after the lock is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Kept,
    /// Dropped; the buffer is unchanged.
    Rejected,
    /// The buffer was emptied: the timeline restarted at this packet.
    Restarted {
        previous: i64,
    },
    /// The buffer was emptied: the timeline jumped forward to this packet.
    Jumped {
        previous: i64,
    },
}

/// Lets one message through per [`LOG_INTERVAL_MS`] and counts the rest.
#[derive(Debug, Default)]
struct LogLimiter {
    /// Time of the last message in milliseconds since `created`, plus one
    /// (zero means "never").
    last: AtomicU64,
    skipped: AtomicU64,
}

impl LogLimiter {
    /// `Some(skipped since the last message)` if a message may be written.
    fn pass(&self, created: Instant) -> Option<u64> {
        let now = u64::try_from(created.elapsed().as_millis())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1);
        let last = self.last.load(Ordering::Relaxed);
        let due = last == 0 || now.saturating_sub(last) >= LOG_INTERVAL_MS;
        if due
            && self
                .last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            Some(self.skipped.swap(0, Ordering::Relaxed))
        } else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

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
            max_video_gap: duration_to_ticks(MAX_GAP, config.video_timescale),
            max_audio_gap: duration_to_ticks(MAX_GAP, config.audio_sample_rate),
            video: VecDeque::new(),
            video_front_seq: 0,
            keyframes: VecDeque::new(),
            audio: VecDeque::new(),
            video_bytes: 0,
            audio_bytes: 0,
            last_video_pts: None,
            last_audio_pts: None,
            rejected: 0,
            discontinuities: 0,
        };
        Ok(Self {
            inner: Mutex::new(inner),
            created: Instant::now(),
            rejected_log: LogLimiter::default(),
            break_log: LogLimiter::default(),
            cap_log: LogLimiter::default(),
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
    /// high-water mark, and never logs while holding the lock. A packet that
    /// breaks the timeline empties the buffer, and a packet that cannot be
    /// used is dropped; see the crate docs and [`ReplayStats`].
    pub fn push(&self, packet: Packet) {
        let (track, pts) = (packet.track, packet.pts);
        let (verdict, over_cap) = {
            let mut inner = self.lock();
            let verdict = inner.push(packet);
            (verdict, inner.evict())
        };
        self.report(track, pts, verdict);
        self.report_cap(over_cap);
    }

    fn report(&self, track: Track, pts: i64, verdict: Verdict) {
        match verdict {
            Verdict::Kept => {}
            Verdict::Rejected => {
                if let Some(skipped) = self.rejected_log.pass(self.created) {
                    tracing::warn!(?track, pts, skipped, "replay: packet dropped");
                }
            }
            Verdict::Restarted { previous } => {
                if let Some(skipped) = self.break_log.pass(self.created) {
                    tracing::warn!(
                        ?track,
                        pts,
                        previous,
                        skipped,
                        "replay: the timeline restarted; buffer emptied"
                    );
                }
            }
            Verdict::Jumped { previous } => {
                if let Some(skipped) = self.break_log.pass(self.created) {
                    tracing::warn!(
                        ?track,
                        pts,
                        previous,
                        skipped,
                        "replay: the timeline jumped forward; buffer emptied"
                    );
                }
            }
        }
    }

    fn report_cap(&self, over_cap: CapEviction) {
        if over_cap == CapEviction::DiscardedVideo
            && let Some(skipped) = self.cap_log.pass(self.created)
        {
            tracing::warn!(
                skipped,
                "replay: one group of pictures exceeds the byte cap; video discarded"
            );
        }
    }

    /// Changes the "last N seconds" setting while running. Shrinking evicts
    /// at once; growing takes effect as new packets arrive.
    pub fn set_duration(&self, duration: Duration) {
        let over_cap = {
            let mut inner = self.lock();
            inner.duration = duration;
            inner.duration_ticks = duration_to_ticks(duration, inner.video_timescale);
            inner.evict()
        };
        self.report_cap(over_cap);
    }

    /// Changes the byte cap while running.
    pub fn set_max_bytes(&self, max_bytes: u64) {
        let over_cap = {
            let mut inner = self.lock();
            inner.max_bytes = max_bytes;
            inner.evict()
        };
        self.report_cap(over_cap);
    }

    /// Drops everything and forgets the timeline: the next packets may carry
    /// any timestamps, and the next video packet kept will be a key frame.
    /// Call it when the pipeline is rebuilt with a new epoch or new track
    /// configurations.
    pub fn clear(&self) {
        self.lock().reset();
    }

    /// Snapshots a clip of the configured duration. See [`Self::snapshot_last`].
    ///
    /// # Errors
    /// [`Error::Empty`] if no video key frame has been received.
    pub fn snapshot(&self) -> Result<ReplayClip, Error> {
        let inner = self.lock();
        let ticks = inner.duration_ticks;
        inner.snapshot(ticks, None)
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
        inner.snapshot(ticks, None)
    }

    /// Snapshots a clip that ends at the instant `end` (video timescale) on
    /// both tracks: the video stops with the last frame that starts before
    /// `end`, the audio stops where that frame ends, and the clip reaches
    /// back `last` from there as in [`Self::snapshot_last`]. Frames that
    /// arrived after the instant are left out.
    ///
    /// Use it with [`Self::ends`]: wait until both tracks have reached the
    /// instant, then snapshot. If the audio has not reached it, the clip's
    /// audio is simply shorter than its video.
    ///
    /// # Errors
    /// [`Error::Empty`] if the buffer holds no video frame before `end`.
    pub fn snapshot_until(&self, last: Duration, end: i64) -> Result<ReplayClip, Error> {
        let inner = self.lock();
        let ticks = duration_to_ticks(last, inner.video_timescale);
        inner.snapshot(ticks, Some(end))
    }

    /// How far each track reaches right now.
    #[must_use]
    pub fn ends(&self) -> ReplayEnds {
        let inner = self.lock();
        ReplayEnds {
            video: inner.video.back().map(Packet::end_pts),
            audio: inner.audio.back().map(|p| p.end_pts() - inner.audio_delay),
        }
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
            discontinuities: inner.discontinuities,
            duration_setting: inner.duration,
            max_bytes: inner.max_bytes,
        }
    }
}

/// Whether eviction had to give up the video to respect the byte cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapEviction {
    Normal,
    DiscardedVideo,
}

impl Inner {
    fn push(&mut self, packet: Packet) -> Verdict {
        match packet.track {
            Track::Video => self.push_video(packet),
            Track::Audio => self.push_audio(packet),
        }
    }

    fn push_video(&mut self, packet: Packet) -> Verdict {
        let mut verdict = Verdict::Kept;
        if let Some(previous) = self.last_video_pts {
            if packet.pts <= previous {
                if !packet.is_sync() {
                    self.rejected += 1;
                    return Verdict::Rejected;
                }
                self.break_timeline();
                verdict = Verdict::Restarted { previous };
            } else if packet.pts - previous > self.max_video_gap {
                self.break_timeline();
                verdict = Verdict::Jumped { previous };
            }
        }
        // Also for packets dropped below, so the gap check always compares
        // consecutive packets.
        self.last_video_pts = Some(packet.pts);
        if self.video.is_empty() && !packet.is_sync() {
            self.rejected += 1;
            return match verdict {
                Verdict::Kept => Verdict::Rejected,
                broke => broke,
            };
        }
        if packet.is_sync() {
            let seq = self.video_front_seq + len_u64(self.video.len());
            self.keyframes.push_back(KeyFrame {
                seq,
                pts: packet.pts,
            });
        }
        self.video_bytes += len_u64(packet.data.len());
        self.video.push_back(packet);
        verdict
    }

    fn push_audio(&mut self, packet: Packet) -> Verdict {
        let mut verdict = Verdict::Kept;
        if let Some(previous) = self.last_audio_pts
            && packet.pts <= previous
        {
            if previous - packet.pts <= self.max_audio_gap {
                self.rejected += 1;
                return Verdict::Rejected;
            }
            // The timeline restarted. If the video held already belongs to
            // the new timeline (it restarted first and old audio trickled in
            // afterwards), only the audio is stale.
            let position = packet.pts - self.audio_delay;
            let video_is_current = match (self.video.front(), self.video.back()) {
                (Some(first), Some(last)) => {
                    self.video_to_audio(first.pts) - self.max_audio_gap <= position
                        && position <= self.video_to_audio(last.end_pts()) + self.max_audio_gap
                }
                _ => false,
            };
            if video_is_current {
                self.audio.clear();
                self.audio_bytes = 0;
                self.discontinuities += 1;
            } else {
                self.break_timeline();
            }
            verdict = Verdict::Restarted { previous };
        }
        self.last_audio_pts = Some(packet.pts);
        self.audio_bytes += len_u64(packet.data.len());
        self.audio.push_back(packet);
        verdict
    }

    fn video_to_audio(&self, video_pts: i64) -> i64 {
        rescale(video_pts, self.video_timescale, self.audio_sample_rate).unwrap_or(video_pts)
    }

    fn evict(&mut self) -> CapEviction {
        let mut result = CapEviction::Normal;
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
                self.clear_video();
                result = CapEviction::DiscardedVideo;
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
                None => return result,
            },
        };
        while self.audio.front().is_some_and(|p| p.end_pts() <= horizon) {
            if let Some(p) = self.audio.pop_front() {
                self.audio_bytes -= len_u64(p.data.len());
            }
        }
        result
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

    /// Empties both tracks and forgets the timeline.
    fn reset(&mut self) {
        self.clear_video();
        self.audio.clear();
        self.audio_bytes = 0;
        self.last_video_pts = None;
        self.last_audio_pts = None;
    }

    fn break_timeline(&mut self) {
        self.reset();
        self.discontinuities += 1;
    }

    /// A clip of `ticks` of video ending with the newest frame, or with the
    /// last frame that starts before `until`.
    fn snapshot(&self, ticks: i64, until: Option<i64>) -> Result<ReplayClip, Error> {
        let end_index = match until {
            Some(end) => self.video.partition_point(|p| p.pts < end),
            None => self.video.len(),
        };
        let last = end_index
            .checked_sub(1)
            .and_then(|i| self.video.get(i))
            .ok_or(Error::Empty)?;
        let newest_end = last.end_pts();
        // Never past the last frame, so the start is a key frame of the clip.
        let cut = newest_end.saturating_sub(ticks).min(last.pts);
        let after = self.keyframes.partition_point(|k| k.pts <= cut);
        let start = self
            .keyframes
            .get(after.saturating_sub(1))
            .copied()
            .ok_or(Error::Empty)?;
        let first = usize::try_from(start.seq - self.video_front_seq).map_err(|_| Error::Empty)?;
        if first >= end_index {
            return Err(Error::Empty);
        }
        let video: Vec<Packet> = self.video.range(first..end_index).cloned().collect();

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
