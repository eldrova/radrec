//! Where encoded packets go: always into the replay buffer, and into every recording that
//! wants them.
//!
//! # One lock, and the real-time threads never wait for it
//!
//! The replay buffer, the stream descriptions and the recording writers live behind a single
//! mutex (the `Sink`). The controller and the worker threads take it the ordinary way, for
//! work that is bounded but not always short: copying the references of a ten-minute clip, or
//! shrinking the replay buffer, which frees gigabytes.
//!
//! The video and audio threads run at raised priority and must never wait behind a
//! normal-priority thread that the scheduler may have taken off its processor while it holds
//! the lock. They do not lock at all: each owns a [`Feed`], which *tries* the lock. When the
//! lock is free (nearly always) the packet goes straight in. When it is not, the packet waits
//! in the feed's own queue and goes in, in order, with the next one. The queue is bounded; if
//! the lock stays taken for seconds (which would be a bug elsewhere) the queued packets are
//! dropped and counted, and the stream is restarted cleanly at the next key frame instead of
//! being handed on with a hole in it.
//!
//! Nothing on the packet path touches the disk: [`RecordingWriter::push`] hands the packet to
//! the writer's own thread through a bounded queue without blocking.
//!
//! # How a recording's thread hears about its recording
//!
//! Through a [`RecordingLink`], a handful of atomics: the first frame, "everything up to the
//! cut has been handed over", and "the recording cannot go on, and why". No channel leads out
//! of the packet path, so nothing there can block or allocate to report.
//!
//! # Holes in the timeline
//!
//! When video stops for longer than [`policy::TIMELINE_GAP`] (the machine slept, the process
//! was frozen) the router ends every recording at the last frame before the hole and empties
//! the replay buffer, before the first packet from after the hole is stored anywhere. The
//! video thread says so itself when it wakes up ([`Router::gap`]); the same is done when a
//! video packet arrives whose timestamp shows the hole.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Duration;

use rc_core::{AUDIO_SAMPLE_RATE, AudioTrackConfig, Packet, Track, VideoTrackConfig};
use rc_mux::{RecordingStats, RecordingWriter};
use rc_replay::{ReplayBuffer, ReplayClip, ReplayConfig, ReplayStats};

use super::filter::{AudioFlow, RecordingFilter, Verdict};
use super::policy::{self, Cut};
use super::timeline::{VIDEO_TIMESCALE, video_to_audio};

/// Why the packet path stopped feeding a recording before the user stopped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The writer's queue is full: the disk is slower than the stream.
    QueueFull,
    /// The writer stopped by itself: a write failed.
    WriterStopped,
    /// The writer refused a packet because the video timeline broke.
    Discontinuity,
    /// The stream description changed (a different encoder output): a file holds one stream.
    StreamReplaced,
    /// The timeline has a hole longer than [`policy::TIMELINE_GAP`].
    Gap,
    /// Packets were dropped before they reached the router (see [`Feed`]).
    PacketsLost,
}

impl Ended {
    const ALL: [Self; 6] = [
        Self::QueueFull,
        Self::WriterStopped,
        Self::Discontinuity,
        Self::StreamReplaced,
        Self::Gap,
        Self::PacketsLost,
    ];

    const fn code(self) -> u8 {
        match self {
            Self::QueueFull => 1,
            Self::WriterStopped => 2,
            Self::Discontinuity => 3,
            Self::StreamReplaced => 4,
            Self::Gap => 5,
            Self::PacketsLost => 6,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|ended| ended.code() == code)
    }

    /// Whether the writer itself can take no more packets. Otherwise the recording was ended
    /// at its last frame and still takes the audio that belongs to that frame.
    pub const fn writer_is_done(self) -> bool {
        matches!(
            self,
            Self::QueueFull | Self::WriterStopped | Self::Discontinuity
        )
    }
}

const NO_PTS: i64 = i64::MIN;

/// What a recording's own thread and the packet path share. See the module documentation.
#[derive(Debug)]
pub struct RecordingLink {
    first_video_pts: AtomicI64,
    drained: AtomicBool,
    ended: AtomicU8,
    end_pts: AtomicI64,
}

impl RecordingLink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            first_video_pts: AtomicI64::new(NO_PTS),
            drained: AtomicBool::new(false),
            ended: AtomicU8::new(0),
            end_pts: AtomicI64::new(NO_PTS),
        })
    }

    /// `pts` of the key frame the file starts with, once it has been handed to the writer.
    pub fn first_video_pts(&self) -> Option<i64> {
        Some(self.first_video_pts.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Whether the writer has been handed everything up to the recording's cut.
    pub fn drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }

    /// Why the packet path ended the recording, if it did.
    pub fn ended(&self) -> Option<Ended> {
        Ended::from_code(self.ended.load(Ordering::Acquire))
    }

    /// Where the packet path ended the recording (video timescale), when it chose the end.
    pub fn end_pts(&self) -> Option<i64> {
        Some(self.end_pts.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Records the first reason only: what happens to a recording after it has ended is a
    /// consequence, not a cause.
    fn end(&self, why: Ended) {
        let _first =
            self.ended
                .compare_exchange(0, why.code(), Ordering::AcqRel, Ordering::Acquire);
    }
}

/// What changed when the video stage announced its track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackChange {
    /// The first track of this engine, or the same stream description as before: buffered
    /// video and running recordings continue.
    Continues,
    /// A different sequence header. The replay buffer was emptied and the recordings were
    /// ended: packets of two different streams cannot share a file.
    Replaced,
}

/// The stream descriptions the muxers need.
#[derive(Debug, Clone, Default)]
pub struct Tracks {
    pub video: Option<VideoTrackConfig>,
    pub audio: Option<AudioTrackConfig>,
}

/// A replay buffer snapshot with the track descriptions that belong to it.
#[derive(Debug)]
pub struct Snapshot {
    pub clip: ReplayClip,
    pub video: VideoTrackConfig,
    pub audio: Option<AudioTrackConfig>,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("the video stage has not produced a stream yet")]
    NoVideoTrack,
    #[error(transparent)]
    Replay(#[from] rc_replay::Error),
}

/// A recording the router would not take: the streams it was created for are no longer the
/// ones being produced. The writer comes back so its (empty) file can be dealt with.
#[derive(Debug)]
pub struct StaleTracks(pub Box<RecordingWriter>);

struct ActiveRecording {
    id: u64,
    writer: RecordingWriter,
    filter: RecordingFilter,
    link: Arc<RecordingLink>,
}

/// Totals since the engine started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouterStats {
    pub video_packets: u64,
    pub video_bytes: u64,
    pub key_frames: u64,
    pub audio_packets: u64,
    pub audio_bytes: u64,
    pub recordings: usize,
    /// Times a real-time thread found the lock taken and queued its packet instead.
    pub deferred: u64,
    /// Packets dropped because a feed's queue overflowed.
    pub lost_packets: u64,
    /// Audio packets from a pipeline that is no longer the current one.
    pub stale_audio: u64,
    /// Holes in the timeline (see the module documentation).
    pub gaps: u64,
}

/// Everything behind the lock.
struct Sink {
    replay: ReplayBuffer,
    tracks: Tracks,
    /// The audio pipeline whose packets are accepted; 0 is none.
    audio_source: u64,
    recordings: Vec<ActiveRecording>,
    /// `pts` of the newest video packet of the current stream.
    last_video_pts: Option<i64>,
}

pub struct Router {
    sink: Mutex<Sink>,
    /// Number of entries in `Sink::recordings`, for the statistics.
    recording_count: AtomicUsize,
    /// Incremented whenever something needs a key frame; see [`Router::key_requests`].
    key_requests: AtomicU64,
    newest_video_pts: AtomicI64,
    newest_audio_end: AtomicI64,
    audio_running: AtomicBool,
    video_packets: AtomicU64,
    video_bytes: AtomicU64,
    key_frames: AtomicU64,
    audio_packets: AtomicU64,
    audio_bytes: AtomicU64,
    deferred: AtomicU64,
    lost_packets: AtomicU64,
    stale_audio: AtomicU64,
    gaps: AtomicU64,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// The replay buffer's timing parameters. They are fixed by the output format, so the buffer
/// can exist before (and outlive) the audio and video stages.
fn replay_config(replay_length: Duration) -> ReplayConfig {
    ReplayConfig {
        video_timescale: VIDEO_TIMESCALE,
        audio_sample_rate: AUDIO_SAMPLE_RATE,
        audio_encoder_delay: 0,
        audio_preroll: 1024,
        duration: policy::replay_retention(replay_length),
        max_bytes: policy::replay_byte_cap(replay_length),
    }
}

fn len_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

impl Router {
    pub fn new(replay_length: Duration) -> Result<Self, rc_replay::Error> {
        Ok(Self {
            sink: Mutex::new(Sink {
                replay: ReplayBuffer::new(&replay_config(replay_length))?,
                tracks: Tracks::default(),
                audio_source: 0,
                recordings: Vec::with_capacity(4),
                last_video_pts: None,
            }),
            recording_count: AtomicUsize::new(0),
            key_requests: AtomicU64::new(0),
            newest_video_pts: AtomicI64::new(NO_PTS),
            newest_audio_end: AtomicI64::new(NO_PTS),
            audio_running: AtomicBool::new(false),
            video_packets: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            key_frames: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            deferred: AtomicU64::new(0),
            lost_packets: AtomicU64::new(0),
            stale_audio: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
        })
    }

    /// The ordinary lock, for every thread but the video and audio threads (they use a
    /// [`Feed`]).
    fn lock(&self) -> MutexGuard<'_, Sink> {
        // Every critical section leaves the data consistent before anything that could panic,
        // so a poisoned lock still guards valid data.
        self.sink.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ----- the packet path (under the lock, reached through a `Feed`) --------------------------

    fn apply(&self, sink: &mut Sink, source: u64, item: Item) {
        match item {
            Item::Packet(packet) if packet.track == Track::Video => self.video(sink, packet),
            Item::Packet(packet) if source == sink.audio_source => self.audio(sink, packet),
            Item::Packet(_) => {
                self.stale_audio.fetch_add(1, Ordering::Relaxed);
            }
            Item::KeyRequested(pts) => {
                for recording in &mut sink.recordings {
                    recording.filter.key_requested(pts);
                }
            }
        }
    }

    fn video(&self, sink: &mut Sink, packet: Packet) {
        self.video_packets.fetch_add(1, Ordering::Relaxed);
        self.video_bytes
            .fetch_add(len_u64(packet.data.len()), Ordering::Relaxed);
        if packet.is_sync() {
            self.key_frames.fetch_add(1, Ordering::Relaxed);
        }
        if sink
            .last_video_pts
            .is_some_and(|last| packet.pts.saturating_sub(last) > policy::TIMELINE_GAP_PTS)
        {
            self.end_for_gap(sink);
        }
        sink.last_video_pts = Some(packet.pts);
        let flow = self.audio_flow();
        for recording in &mut sink.recordings {
            let was_started = recording.filter.first_video_pts().is_some();
            if recording.filter.video(packet.pts, packet.sync) == Verdict::Push {
                if !was_started {
                    recording
                        .link
                        .first_video_pts
                        .store(packet.pts, Ordering::Release);
                }
                push(recording, packet.clone());
            }
            note_drained(recording, flow);
        }
        self.newest_video_pts
            .fetch_max(packet.pts, Ordering::AcqRel);
        sink.replay.push(packet);
    }

    fn audio(&self, sink: &mut Sink, packet: Packet) {
        self.audio_packets.fetch_add(1, Ordering::Relaxed);
        self.audio_bytes
            .fetch_add(len_u64(packet.data.len()), Ordering::Relaxed);
        let flow = self.audio_flow();
        for recording in &mut sink.recordings {
            if recording.filter.audio(packet.pts, packet.end_pts()) == Verdict::Push {
                push(recording, packet.clone());
            }
            note_drained(recording, flow);
        }
        self.newest_audio_end
            .fetch_max(packet.end_pts(), Ordering::AcqRel);
        sink.replay.push(packet);
    }

    /// A feed dropped packets of `track`. Video cannot continue across a missing packet, so
    /// that stream starts again at the next key frame; a hole in the audio is something the
    /// muxers fill with silence.
    fn packets_lost(&self, sink: &mut Sink, track: Track) {
        if track == Track::Video {
            self.end_recordings(sink, Ended::PacketsLost);
            sink.replay.clear();
            sink.last_video_pts = None;
            self.key_requests.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn end_for_gap(&self, sink: &mut Sink) {
        self.end_recordings(sink, Ended::Gap);
        sink.replay.clear();
        sink.last_video_pts = None;
        self.gaps.fetch_add(1, Ordering::Relaxed);
        // The buffer starts again on a key frame: ask for one rather than wait for the
        // encoder's next scheduled one.
        self.key_requests.fetch_add(1, Ordering::AcqRel);
    }

    /// Ends every recording at the newest video frame: it takes no more video, and audio only
    /// up to the end of that frame. A recording without any video is simply closed.
    fn end_recordings(&self, sink: &mut Sink, why: Ended) {
        let flow = self.audio_flow();
        let last = sink.last_video_pts;
        for recording in &mut sink.recordings {
            if recording.link.ended().is_some() {
                continue;
            }
            match last {
                Some(last_video_pts) if recording.filter.first_video_pts().is_some() => {
                    let cut = Cut {
                        last_video_pts,
                        audio_end: video_to_audio(last_video_pts + super::timeline::FRAME_PTS),
                    };
                    recording.filter.end_at_last_frame(cut);
                    recording
                        .link
                        .end_pts
                        .store(cut.end_pts(), Ordering::Release);
                }
                _ => recording.filter.close(),
            }
            recording.link.end(why);
            note_drained(recording, flow);
        }
    }

    // ----- key frames -------------------------------------------------------------------------

    /// A counter that goes up whenever something needs a key frame: a recording was added, the
    /// replay buffer was emptied, a writer lost its place in the stream.
    ///
    /// The video thread compares it with the value it last served and forces a key frame on
    /// the next frame the encoder accepts when they differ. A request is therefore never lost:
    /// it stays visible, to this video thread or to the one that replaces it, until a forced
    /// frame has really been submitted.
    pub fn key_requests(&self) -> u64 {
        self.key_requests.load(Ordering::Acquire)
    }

    pub fn request_key_frame(&self) {
        self.key_requests.fetch_add(1, Ordering::AcqRel);
    }

    // ----- stream descriptions ----------------------------------------------------------------

    /// Announces the video stream that follows. Called on the video thread before the first
    /// packet of a new encoder, after its feed has been flushed.
    pub fn set_video_track(&self, track: VideoTrackConfig) -> TrackChange {
        let mut sink = self.lock();
        let change = match &sink.tracks.video {
            Some(current) if *current != track => TrackChange::Replaced,
            _ => TrackChange::Continues,
        };
        if change == TrackChange::Replaced {
            self.end_recordings(&mut sink, Ended::StreamReplaced);
            sink.replay.clear();
            sink.last_video_pts = None;
        }
        sink.tracks.video = Some(track);
        change
    }

    /// Announces the audio stream of a (re)started audio pipeline. From now on only packets
    /// fed with this `source` number are accepted, so a pipeline that was given up on and
    /// wakes up later cannot mix its packets into the stream.
    ///
    /// A restart leaves a hole in the audio, which the replay buffer keeps and the muxers
    /// fill with silence: recordings continue. Only a different stream description (which the
    /// fixed output format rules out) ends them.
    pub fn set_audio_track(&self, track: AudioTrackConfig, source: u64) {
        let mut sink = self.lock();
        if sink
            .tracks
            .audio
            .as_ref()
            .is_some_and(|current| *current != track)
        {
            tracing::error!("the audio stream description changed; emptying the replay buffer");
            self.end_recordings(&mut sink, Ended::StreamReplaced);
            sink.replay.clear();
            sink.last_video_pts = None;
            self.key_requests.fetch_add(1, Ordering::AcqRel);
        }
        if track.encoder_delay != 0 || track.samples_per_frame != 1024 {
            tracing::warn!(
                encoder_delay = track.encoder_delay,
                samples_per_frame = track.samples_per_frame,
                "audio framing differs from what the replay buffer assumes"
            );
        }
        sink.tracks.audio = Some(track);
        sink.audio_source = source;
    }

    /// Says whether the audio stage is delivering packets. When it is not, nothing waits for
    /// audio, and no pipeline's packets are accepted.
    pub fn set_audio_flow(&self, flow: AudioFlow) {
        let mut sink = self.lock();
        self.audio_running
            .store(flow == AudioFlow::Running, Ordering::Release);
        if flow == AudioFlow::Stopped {
            sink.audio_source = 0;
        }
        for recording in &mut sink.recordings {
            note_drained(recording, flow);
        }
    }

    pub fn audio_flow(&self) -> AudioFlow {
        if self.audio_running.load(Ordering::Acquire) {
            AudioFlow::Running
        } else {
            AudioFlow::Stopped
        }
    }

    pub fn tracks(&self) -> Tracks {
        self.lock().tracks.clone()
    }

    // ----- holes ------------------------------------------------------------------------------

    /// The video stage stood still for longer than [`policy::TIMELINE_GAP`] and is about to
    /// continue at the present. Called on the video thread while it restarts its capture, after
    /// its feed has been flushed.
    pub fn gap(&self) {
        let mut sink = self.lock();
        self.end_for_gap(&mut sink);
    }

    // ----- replay buffer ----------------------------------------------------------------------

    pub fn set_replay_length(&self, replay_length: Duration) {
        let config = replay_config(replay_length);
        let sink = self.lock();
        sink.replay.set_max_bytes(config.max_bytes);
        // Shrinking frees what no longer fits, here, on the caller's thread. The real-time
        // threads queue their packets meanwhile (see `Feed`).
        sink.replay.set_duration(config.duration);
    }

    /// Copies the references of the `last` of video that ends at `cut`, and its audio. No I/O.
    pub fn snapshot(&self, last: Duration, cut: Cut) -> Result<Snapshot, SnapshotError> {
        let sink = self.lock();
        let video = sink
            .tracks
            .video
            .clone()
            .ok_or(SnapshotError::NoVideoTrack)?;
        let clip = sink.replay.snapshot_until(last, cut.end_pts())?;
        Ok(Snapshot {
            clip,
            video,
            audio: sink.tracks.audio.clone(),
        })
    }

    pub fn replay_stats(&self) -> ReplayStats {
        self.lock().replay.stats()
    }

    /// `pts` of the newest video packet received.
    pub fn newest_video_pts(&self) -> Option<i64> {
        Some(self.newest_video_pts.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Sample position up to which audio has been received.
    pub fn newest_audio_end(&self) -> Option<i64> {
        Some(self.newest_audio_end.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Whether both tracks have reached `cut` (audio only counts while it is running). Reads
    /// atomics only, so it can be polled.
    pub fn reached(&self, cut: Cut) -> bool {
        let audio = match self.audio_flow() {
            AudioFlow::Running => Some(self.newest_audio_end().unwrap_or(NO_PTS)),
            AudioFlow::Stopped => None,
        };
        cut.reached(self.newest_video_pts(), audio)
    }

    // ----- recordings -------------------------------------------------------------------------

    /// Adds a recording whose writer was created for the streams `video` and `audio`. It takes
    /// audio at once and video from the next forced key frame, which this asks for.
    ///
    /// # Errors
    /// [`StaleTracks`], with the writer, when the streams have changed since the caller read
    /// [`Router::tracks`].
    pub fn add_recording(
        &self,
        id: u64,
        writer: RecordingWriter,
        link: &Arc<RecordingLink>,
        video: &VideoTrackConfig,
        audio: Option<&AudioTrackConfig>,
    ) -> Result<(), StaleTracks> {
        let mut sink = self.lock();
        let same_video = sink.tracks.video.as_ref() == Some(video);
        let same_audio = audio.is_none_or(|audio| sink.tracks.audio.as_ref() == Some(audio));
        if !same_video || !same_audio {
            return Err(StaleTracks(Box::new(writer)));
        }
        sink.recordings.push(ActiveRecording {
            id,
            writer,
            filter: RecordingFilter::new(),
            link: Arc::clone(link),
        });
        self.recording_count
            .store(sink.recordings.len(), Ordering::Release);
        self.key_requests.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Ends a recording at `cut`. Packets up to the cut are still accepted as they arrive.
    pub fn stop_recording(&self, id: u64, cut: Cut) {
        let flow = self.audio_flow();
        let mut sink = self.lock();
        if let Some(recording) = sink.recordings.iter_mut().find(|r| r.id == id) {
            recording.filter.stop(cut);
            note_drained(recording, flow);
        }
    }

    /// Removes a recording and returns its writer, to be finished on the caller's thread.
    pub fn take_recording(&self, id: u64) -> Option<RecordingWriter> {
        let mut sink = self.lock();
        let index = sink.recordings.iter().position(|r| r.id == id)?;
        let recording = sink.recordings.swap_remove(index);
        self.recording_count
            .store(sink.recordings.len(), Ordering::Release);
        Some(recording.writer)
    }

    pub fn recording_stats(&self, id: u64) -> Option<RecordingStats> {
        self.lock()
            .recordings
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.writer.stats())
    }

    /// Holds the lock for `length`, as a thread would that the scheduler took off its
    /// processor in the middle of a snapshot. For the diagnostics mode.
    #[cfg(feature = "diagnostics")]
    pub fn hold(&self, length: Duration) {
        let _sink = self.lock();
        std::thread::sleep(length);
    }

    pub fn stats(&self) -> RouterStats {
        RouterStats {
            video_packets: self.video_packets.load(Ordering::Relaxed),
            video_bytes: self.video_bytes.load(Ordering::Relaxed),
            key_frames: self.key_frames.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            audio_bytes: self.audio_bytes.load(Ordering::Relaxed),
            recordings: self.recording_count.load(Ordering::Relaxed),
            deferred: self.deferred.load(Ordering::Relaxed),
            lost_packets: self.lost_packets.load(Ordering::Relaxed),
            stale_audio: self.stale_audio.load(Ordering::Relaxed),
            gaps: self.gaps.load(Ordering::Relaxed),
        }
    }
}

/// Hands a packet to a recording's writer; a writer that cannot take it ends the recording,
/// with the reason the writer gave.
fn push(recording: &mut ActiveRecording, packet: Packet) {
    let why = match recording.writer.push(packet) {
        Ok(()) => return,
        Err(rc_mux::Error::QueueFull) => Ended::QueueFull,
        Err(rc_mux::Error::Discontinuity) => Ended::Discontinuity,
        Err(_) => Ended::WriterStopped,
    };
    recording.filter.close();
    recording.link.end(why);
}

fn note_drained(recording: &ActiveRecording, flow: AudioFlow) {
    if recording.filter.drained(flow) {
        recording.link.drained.store(true, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------------------------
// The real-time threads' side
// ---------------------------------------------------------------------------------------------

/// What a real-time thread hands to the router.
#[derive(Debug)]
enum Item {
    Packet(Packet),
    /// The encoder took a forced key frame on the frame with this `pts`: recordings waiting
    /// to start begin there.
    KeyRequested(i64),
}

/// Most items a feed holds while the lock is taken: more than eight seconds of video. A lock
/// held that long is a bug, and the stream is restarted rather than delayed further.
const FEED_CAPACITY: usize = 512;

/// One real-time thread's way into the router; see the module documentation.
///
/// Every method returns at once. None blocks, and none allocates: the queue is allocated when
/// the feed is created.
#[derive(Debug)]
pub struct Feed {
    router: Arc<Router>,
    track: Track,
    /// For an audio feed, the number its pipeline was announced with.
    source: u64,
    pending: VecDeque<Item>,
    /// Packets were dropped and the router has not been told yet.
    lost: bool,
}

impl Feed {
    /// The video thread's feed.
    pub fn video(router: Arc<Router>) -> Self {
        Self::new(router, Track::Video, 0)
    }

    /// The feed of the audio pipeline that will be announced as `source`
    /// ([`Router::set_audio_track`]); until then its packets are dropped.
    pub fn audio(router: Arc<Router>, source: u64) -> Self {
        Self::new(router, Track::Audio, source)
    }

    fn new(router: Arc<Router>, track: Track, source: u64) -> Self {
        Self {
            router,
            track,
            source,
            pending: VecDeque::with_capacity(FEED_CAPACITY),
            lost: false,
        }
    }

    pub fn packet(&mut self, packet: Packet) {
        self.push(Item::Packet(packet));
    }

    /// See [`Item::KeyRequested`].
    pub fn key_requested(&mut self, pts: i64) {
        self.push(Item::KeyRequested(pts));
    }

    fn push(&mut self, item: Item) {
        let router = Arc::clone(&self.router);
        match router.sink.try_lock() {
            Ok(mut sink) => {
                self.drain(&mut sink);
                router.apply(&mut sink, self.source, item);
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let mut sink = poisoned.into_inner();
                self.drain(&mut sink);
                router.apply(&mut sink, self.source, item);
            }
            Err(TryLockError::WouldBlock) => {
                router.deferred.fetch_add(1, Ordering::Relaxed);
                if self.pending.len() >= FEED_CAPACITY {
                    let dropped = len_u64(self.pending.len()).saturating_add(1);
                    router.lost_packets.fetch_add(dropped, Ordering::Relaxed);
                    self.pending.clear();
                    self.lost = true;
                } else {
                    self.pending.push_back(item);
                }
            }
        }
    }

    /// Hands over what is queued if the lock is free now. Call it when no packet is due for a
    /// while, so a queued packet does not wait for the next one.
    pub fn flush(&mut self) {
        if self.pending.is_empty() && !self.lost {
            return;
        }
        let router = Arc::clone(&self.router);
        match router.sink.try_lock() {
            Ok(mut sink) => self.drain(&mut sink),
            Err(TryLockError::Poisoned(poisoned)) => self.drain(&mut poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
    }

    /// Hands over what is queued, waiting for the lock. Only for moments when the thread is
    /// not producing frames anyway: before a stream is announced, and when it stops.
    pub fn flush_blocking(&mut self) {
        let router = Arc::clone(&self.router);
        let mut sink = router.lock();
        self.drain(&mut sink);
    }

    fn drain(&mut self, sink: &mut Sink) {
        if std::mem::take(&mut self.lost) {
            self.router.packets_lost(sink, self.track);
        }
        while let Some(item) = self.pending.pop_front() {
            self.router.apply(sink, self.source, item);
        }
    }

    /// Items waiting for the lock.
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests;
