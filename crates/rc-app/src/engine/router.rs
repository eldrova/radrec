//! Where encoded packets go: always into the replay buffer, and into every recording that
//! wants them.
//!
//! This is the only state the real-time threads (video, audio) share with the rest of the
//! engine. Everything they do here is bounded and never touches the disk: the replay buffer
//! copies a reference under a short lock, and [`RecordingWriter::push`] hands the packet to the
//! writer's own thread through a bounded queue without blocking. The controller and the worker
//! threads take the same locks only to copy references or to move a writer in or out; they
//! never hold one across file I/O.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rc_core::{AUDIO_SAMPLE_RATE, AudioTrackConfig, Packet, VideoTrackConfig};
use rc_mux::{RecordingStats, RecordingWriter};
use rc_replay::{ReplayBuffer, ReplayClip, ReplayConfig, ReplayStats};

use super::policy::{self, AudioFlow, Cut, RecordingFilter, Verdict};
use super::timeline::VIDEO_TIMESCALE;

/// What the router tells the controller. Sent from real-time threads, so the receiver must
/// only queue it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterEvent {
    /// A recording's first frame was accepted (the forced key frame arrived).
    RecordingStarted { id: u64, first_video_pts: i64 },
    /// A recording can take no more packets; it must be taken out and finished.
    RecordingFailed { id: u64, failure: RecordingFailure },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingFailure {
    /// The writer's queue is full: the disk is slower than the stream.
    QueueFull,
    /// The writer stopped by itself (a write failed, for example the disk is full).
    WriterStopped,
}

/// What changed when the video stage announced its track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackChange {
    /// The first track of this engine, or the same stream description as before: buffered
    /// video and running recordings continue.
    Continues,
    /// A different sequence header. The replay buffer was emptied and the recordings were
    /// closed: packets of two different streams cannot share a file.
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

struct ActiveRecording {
    id: u64,
    writer: RecordingWriter,
    filter: RecordingFilter,
    failed: bool,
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
}

const NO_PTS: i64 = i64::MIN;

type EventFn = Box<dyn Fn(RouterEvent) + Send + Sync>;

pub struct Router {
    replay: ReplayBuffer,
    tracks: Mutex<Tracks>,
    recordings: Mutex<Vec<ActiveRecording>>,
    /// Number of entries in `recordings`, so the packet path skips the lock when there are none.
    recording_count: AtomicUsize,
    newest_video_pts: AtomicI64,
    newest_audio_end: AtomicI64,
    audio_running: AtomicBool,
    video_packets: AtomicU64,
    video_bytes: AtomicU64,
    key_frames: AtomicU64,
    audio_packets: AtomicU64,
    audio_bytes: AtomicU64,
    on_event: EventFn,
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section below leaves the data consistent before anything that could
    // panic, so a poisoned lock still guards valid data.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn len_u64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

impl Router {
    pub fn new(
        replay_length: Duration,
        on_event: impl Fn(RouterEvent) + Send + Sync + 'static,
    ) -> Result<Self, rc_replay::Error> {
        Ok(Self {
            replay: ReplayBuffer::new(&replay_config(replay_length))?,
            tracks: Mutex::new(Tracks::default()),
            recordings: Mutex::new(Vec::with_capacity(4)),
            recording_count: AtomicUsize::new(0),
            newest_video_pts: AtomicI64::new(NO_PTS),
            newest_audio_end: AtomicI64::new(NO_PTS),
            audio_running: AtomicBool::new(false),
            video_packets: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            key_frames: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            on_event: Box::new(on_event),
        })
    }

    // ----- the packet path (real-time threads) ------------------------------------------------

    /// Takes one video packet. Called on the video thread.
    pub fn video(&self, packet: Packet) {
        self.video_packets.fetch_add(1, Ordering::Relaxed);
        self.video_bytes
            .fetch_add(len_u64(packet.data.len()), Ordering::Relaxed);
        if packet.is_sync() {
            self.key_frames.fetch_add(1, Ordering::Relaxed);
        }
        if self.recording_count.load(Ordering::Acquire) > 0 {
            let mut recordings = lock(&self.recordings);
            for recording in recordings.iter_mut().filter(|r| !r.failed) {
                let was_started = recording.filter.first_video_pts().is_some();
                if recording.filter.video(packet.pts, packet.sync) == Verdict::Push {
                    if !was_started {
                        (self.on_event)(RouterEvent::RecordingStarted {
                            id: recording.id,
                            first_video_pts: packet.pts,
                        });
                    }
                    self.push(recording, packet.clone());
                }
            }
        }
        self.newest_video_pts
            .fetch_max(packet.pts, Ordering::AcqRel);
        self.replay.push(packet);
    }

    /// Takes one audio packet. Called on the audio thread.
    pub fn audio(&self, packet: Packet) {
        self.audio_packets.fetch_add(1, Ordering::Relaxed);
        self.audio_bytes
            .fetch_add(len_u64(packet.data.len()), Ordering::Relaxed);
        if self.recording_count.load(Ordering::Acquire) > 0 {
            let mut recordings = lock(&self.recordings);
            for recording in recordings.iter_mut().filter(|r| !r.failed) {
                if recording.filter.audio(packet.pts, packet.end_pts()) == Verdict::Push {
                    self.push(recording, packet.clone());
                }
            }
        }
        self.newest_audio_end
            .fetch_max(packet.end_pts(), Ordering::AcqRel);
        self.replay.push(packet);
    }

    fn push(&self, recording: &mut ActiveRecording, packet: Packet) {
        let failure = match recording.writer.push(packet) {
            Ok(()) => return,
            Err(rc_mux::Error::QueueFull) => RecordingFailure::QueueFull,
            Err(_) => RecordingFailure::WriterStopped,
        };
        recording.failed = true;
        (self.on_event)(RouterEvent::RecordingFailed {
            id: recording.id,
            failure,
        });
    }

    /// The encoder took a forced key frame on the frame with this `pts`: recordings waiting to
    /// start begin there. Called on the video thread.
    pub fn key_frame_requested(&self, pts: i64) {
        if self.recording_count.load(Ordering::Acquire) == 0 {
            return;
        }
        for recording in lock(&self.recordings).iter_mut() {
            recording.filter.key_requested(pts);
        }
    }

    /// Whether any recording still waits for its forced key frame to be requested.
    pub fn wants_key_frame(&self) -> bool {
        self.recording_count.load(Ordering::Acquire) > 0
            && lock(&self.recordings)
                .iter()
                .any(|r| r.filter == RecordingFilter::new())
    }

    // ----- stream descriptions ----------------------------------------------------------------

    /// Announces the video stream that follows. Called on the video thread before the first
    /// packet of a new encoder.
    pub fn set_video_track(&self, track: VideoTrackConfig) -> TrackChange {
        let mut tracks = lock(&self.tracks);
        let change = match &tracks.video {
            Some(current) if *current != track => TrackChange::Replaced,
            _ => TrackChange::Continues,
        };
        if change == TrackChange::Replaced {
            // Under the `tracks` lock, so a clip snapshot sees either the old stream with the
            // old description or the new one with the new description.
            self.replay.clear();
            self.close_recordings();
        }
        tracks.video = Some(track);
        change
    }

    /// Announces the audio stream of a (re)started audio pipeline. A restart leaves a hole in
    /// the audio timeline that a recording cannot represent, so running recordings are closed
    /// when `continuity` says the stream does not continue the previous one.
    pub fn set_audio_track(&self, track: AudioTrackConfig, continuity: AudioContinuity) {
        let mut tracks = lock(&self.tracks);
        if tracks
            .audio
            .as_ref()
            .is_some_and(|current| *current != track)
        {
            tracing::error!("the audio stream description changed; emptying the replay buffer");
            self.replay.clear();
        }
        if track.encoder_delay != 0 || track.samples_per_frame != 1024 {
            tracing::warn!(
                encoder_delay = track.encoder_delay,
                samples_per_frame = track.samples_per_frame,
                "audio framing differs from what the replay buffer assumes"
            );
        }
        tracks.audio = Some(track);
        if continuity == AudioContinuity::Restarted {
            self.close_recordings();
        }
    }

    pub fn set_audio_flow(&self, flow: AudioFlow) {
        self.audio_running
            .store(flow == AudioFlow::Running, Ordering::Release);
    }

    pub fn audio_flow(&self) -> AudioFlow {
        if self.audio_running.load(Ordering::Acquire) {
            AudioFlow::Running
        } else {
            AudioFlow::Stopped
        }
    }

    pub fn tracks(&self) -> Tracks {
        lock(&self.tracks).clone()
    }

    fn close_recordings(&self) {
        for recording in lock(&self.recordings).iter_mut() {
            recording.filter.close();
        }
    }

    // ----- replay buffer ----------------------------------------------------------------------

    pub fn set_replay_length(&self, replay_length: Duration) {
        let config = replay_config(replay_length);
        self.replay.set_max_bytes(config.max_bytes);
        self.replay.set_duration(config.duration);
    }

    /// Copies the references of the last `last` of video and its audio. Cheap; no I/O.
    pub fn snapshot(&self, last: Duration) -> Result<Snapshot, SnapshotError> {
        let tracks = lock(&self.tracks);
        let video = tracks.video.clone().ok_or(SnapshotError::NoVideoTrack)?;
        let clip = self.replay.snapshot_last(last)?;
        Ok(Snapshot {
            clip,
            video,
            audio: tracks.audio.clone(),
        })
    }

    pub fn replay_stats(&self) -> ReplayStats {
        self.replay.stats()
    }

    /// `pts` of the newest video packet received.
    pub fn newest_video_pts(&self) -> Option<i64> {
        Some(self.newest_video_pts.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Sample position up to which audio has been received.
    pub fn newest_audio_end(&self) -> Option<i64> {
        Some(self.newest_audio_end.load(Ordering::Acquire)).filter(|&pts| pts != NO_PTS)
    }

    /// Whether both tracks have reached `cut` (audio only counts while it is running).
    pub fn reached(&self, cut: Cut) -> bool {
        let audio = match self.audio_flow() {
            AudioFlow::Running => Some(self.newest_audio_end().unwrap_or(NO_PTS)),
            AudioFlow::Stopped => None,
        };
        cut.reached(self.newest_video_pts(), audio)
    }

    // ----- recordings -------------------------------------------------------------------------

    /// Adds a recording. It takes audio at once and video from the next forced key frame.
    pub fn add_recording(&self, id: u64, writer: RecordingWriter) {
        let mut recordings = lock(&self.recordings);
        recordings.push(ActiveRecording {
            id,
            writer,
            filter: RecordingFilter::new(),
            failed: false,
        });
        self.recording_count
            .store(recordings.len(), Ordering::Release);
    }

    /// Ends a recording at `cut`. Packets up to the cut are still accepted as they arrive.
    pub fn stop_recording(&self, id: u64, cut: Cut) {
        if let Some(recording) = lock(&self.recordings).iter_mut().find(|r| r.id == id) {
            recording.filter.stop(cut);
        }
    }

    /// Whether a stopped (or closed, or failed) recording has received everything it will get.
    pub fn recording_drained(&self, id: u64) -> bool {
        let flow = self.audio_flow();
        lock(&self.recordings)
            .iter()
            .find(|r| r.id == id)
            .is_none_or(|r| r.failed || r.filter.drained(flow))
    }

    /// Ids of recordings whose stream ended under them (see [`TrackChange::Replaced`]).
    pub fn closed_recordings(&self) -> Vec<u64> {
        lock(&self.recordings)
            .iter()
            .filter(|r| r.filter.is_closed())
            .map(|r| r.id)
            .collect()
    }

    /// Removes a recording and returns its writer, to be finished on a worker thread.
    pub fn take_recording(&self, id: u64) -> Option<RecordingWriter> {
        let mut recordings = lock(&self.recordings);
        let index = recordings.iter().position(|r| r.id == id)?;
        let recording = recordings.swap_remove(index);
        self.recording_count
            .store(recordings.len(), Ordering::Release);
        Some(recording.writer)
    }

    pub fn recording_stats(&self, id: u64) -> Option<RecordingStats> {
        lock(&self.recordings)
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.writer.stats())
    }

    pub fn stats(&self) -> RouterStats {
        RouterStats {
            video_packets: self.video_packets.load(Ordering::Relaxed),
            video_bytes: self.video_bytes.load(Ordering::Relaxed),
            key_frames: self.key_frames.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            audio_bytes: self.audio_bytes.load(Ordering::Relaxed),
            recordings: self.recording_count.load(Ordering::Relaxed),
        }
    }
}

/// Whether an announced audio stream continues the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioContinuity {
    /// The first pipeline of this engine, started while nothing was being recorded.
    First,
    /// A pipeline that running recordings cannot take: it follows one that died (there is a
    /// hole before its first packet), or they were started without an audio track.
    Restarted,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;

    use rc_core::{AudioCodec, ColorInfo, SyncPoint, Track, VideoCodec};

    use super::*;

    fn video_track(header: &[u8]) -> VideoTrackConfig {
        VideoTrackConfig {
            width: 2560,
            height: 1440,
            timescale: VIDEO_TIMESCALE,
            frame_duration: 1000,
            codec: VideoCodec::Av1 {
                sequence_header: Arc::from(header),
            },
            color: ColorInfo::BT709_LIMITED,
        }
    }

    fn audio_track() -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: 48_000,
            channels: 2,
            samples_per_frame: 1024,
            encoder_delay: 0,
            bitrate: 192_000,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::from(&[0x11u8, 0x90][..]),
            },
        }
    }

    fn video(frame: i64, sync: SyncPoint) -> Packet {
        Packet {
            track: Track::Video,
            pts: frame * 1000,
            dts: frame * 1000,
            duration: 1000,
            sync,
            data: Arc::from(&[1u8; 10][..]),
        }
    }

    fn audio(index: i64) -> Packet {
        Packet {
            track: Track::Audio,
            pts: index * 1024,
            dts: index * 1024,
            duration: 1024,
            sync: SyncPoint::Yes,
            data: Arc::from(&[2u8; 5][..]),
        }
    }

    fn router() -> (Router, mpsc::Receiver<RouterEvent>) {
        let (tx, rx) = mpsc::channel();
        let router = Router::new(Duration::from_secs(10), move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        (router, rx)
    }

    #[test]
    fn packets_reach_the_replay_buffer_and_the_counters() {
        let (router, _events) = router();
        assert!(matches!(
            router.snapshot(Duration::from_secs(5)),
            Err(SnapshotError::NoVideoTrack)
        ));
        assert_eq!(
            router.set_video_track(video_track(&[1, 2, 3])),
            TrackChange::Continues
        );
        router.set_audio_track(audio_track(), AudioContinuity::First);
        assert!(matches!(
            router.snapshot(Duration::from_secs(5)),
            Err(SnapshotError::Replay(rc_replay::Error::Empty))
        ));
        assert_eq!(router.newest_video_pts(), None);
        router.video(video(0, SyncPoint::Yes));
        router.video(video(1, SyncPoint::No));
        router.audio(audio(0));
        assert_eq!(router.newest_video_pts(), Some(1000));
        assert_eq!(router.newest_audio_end(), Some(1024));
        let stats = router.stats();
        assert_eq!((stats.video_packets, stats.key_frames), (2, 1));
        assert_eq!((stats.video_bytes, stats.audio_bytes), (20, 5));
        let snapshot = router.snapshot(Duration::from_secs(5)).unwrap();
        assert_eq!(snapshot.clip.video.len(), 2);
        assert_eq!(snapshot.clip.audio.len(), 1);
        assert!(snapshot.audio.is_some());
    }

    #[test]
    fn a_new_sequence_header_empties_the_buffer() {
        let (router, _events) = router();
        router.set_video_track(video_track(&[1, 2, 3]));
        router.video(video(0, SyncPoint::Yes));
        // The same description again (encoder rebuilt with identical output): keep going.
        assert_eq!(
            router.set_video_track(video_track(&[1, 2, 3])),
            TrackChange::Continues
        );
        assert_eq!(router.replay_stats().video_packets, 1);
        assert_eq!(
            router.set_video_track(video_track(&[9, 9, 9])),
            TrackChange::Replaced
        );
        assert_eq!(router.replay_stats().video_packets, 0);
        // The buffer restarts on the next key frame and snapshots carry the new description.
        router.video(video(5, SyncPoint::No));
        router.video(video(6, SyncPoint::Yes));
        let snapshot = router.snapshot(Duration::from_secs(5)).unwrap();
        assert_eq!(snapshot.clip.video.len(), 1);
        assert_eq!(snapshot.video, video_track(&[9, 9, 9]));
    }

    #[test]
    fn reaching_a_cut_depends_on_whether_audio_runs() {
        let (router, _events) = router();
        let cut = Cut {
            last_video_pts: 2000,
            audio_end: 2400,
        };
        router.video(video(0, SyncPoint::Yes));
        router.video(video(2, SyncPoint::No));
        assert!(router.reached(cut), "audio is not running: video decides");
        router.set_audio_flow(AudioFlow::Running);
        assert!(!router.reached(cut));
        router.audio(audio(0));
        router.audio(audio(1));
        assert!(!router.reached(cut));
        router.audio(audio(2));
        assert!(router.reached(cut));
    }

    /// The sequence header the RX 9070 XT's encoder writes for 2560x1440 at 60 fps (27 bytes).
    const AMF_SEQUENCE_HEADER: [u8; 27] = [
        0x0a, 0x98, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0xf3, 0x00, 0x00, 0x0e,
        0x5d, 0x4f, 0xfd, 0x9f, 0xe8, 0x01, 0x3e, 0x88, 0x08, 0x08, 0x08, 0x20,
    ];

    /// A temporal unit the muxer accepts: temporal delimiter plus one frame OBU. The muxer
    /// does not decode frames, so the payload is arbitrary.
    fn muxable(mut packet: Packet) -> Packet {
        packet.data = Arc::from(&[0x12u8, 0x00, 0x32, 0x02, 0xaa, 0xbb][..]);
        packet
    }

    #[test]
    fn unknown_recordings_are_harmless() {
        let (router, events) = router();
        assert!(!router.wants_key_frame());
        assert!(router.recording_drained(42), "unknown ids are drained");
        assert!(router.take_recording(42).is_none());
        assert!(router.closed_recordings().is_empty());
        assert!(router.recording_stats(42).is_none());
        router.key_frame_requested(0);
        router.stop_recording(42, Cut::at(0));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_recording_takes_exactly_its_span() {
        let dir = std::env::temp_dir().join(format!("rc-router-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("span.mp4");
        let (router, events) = router();
        let track = video_track(&AMF_SEQUENCE_HEADER);
        router.set_video_track(track.clone());
        router.set_audio_track(audio_track(), AudioContinuity::First);
        router.set_audio_flow(AudioFlow::Running);

        let writer = RecordingWriter::create(
            &path,
            track,
            Some(audio_track()),
            rc_mux::RecordingOptions::default(),
        )
        .unwrap();
        router.add_recording(7, writer);
        assert!(router.wants_key_frame());
        assert_eq!(router.stats().recordings, 1);

        // Frames 0..=9 were already inside the encoder: not part of the file.
        for frame in 0..10 {
            router.video(muxable(video(frame, SyncPoint::No)));
        }
        router.key_frame_requested(10_000);
        assert!(!router.wants_key_frame());
        // The file starts on the forced key frame; audio runs alongside.
        let frame = |n: i64| {
            let sync = if n == 10 {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            };
            muxable(video(n, sync))
        };
        for n in 10..36 {
            router.video(frame(n));
        }
        for index in 0..30 {
            router.audio(audio(index));
        }
        assert_eq!(
            events.try_recv().ok(),
            Some(RouterEvent::RecordingStarted {
                id: 7,
                first_video_pts: 10_000
            })
        );

        // Stop on frame 39 while frames 36.. are still inside the encoder: 10..=39 is 30 frames,
        // and frame 39 ends at sample 32 000.
        let cut = Cut {
            last_video_pts: 39_000,
            audio_end: 32_000,
        };
        router.stop_recording(7, cut);
        assert!(!router.recording_drained(7));
        for n in 36..46 {
            router.video(frame(n));
        }
        assert!(
            !router.recording_drained(7),
            "audio has not reached the cut"
        );
        for index in 30..40 {
            router.audio(audio(index));
        }
        assert!(router.recording_drained(7));
        assert!(router.recording_stats(7).is_some());

        let writer = router.take_recording(7).unwrap();
        assert_eq!(router.stats().recordings, 0);
        let summary = writer.finish().unwrap();
        assert_eq!(summary.video_frames, 30);
        assert_eq!(summary.duration, Duration::from_millis(500));
        assert!(!summary.stopped_early);
        assert!(events.try_recv().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_replaced_stream_closes_recordings() {
        let dir = std::env::temp_dir().join(format!("rc-router-close-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (router, _events) = router();
        let track = video_track(&AMF_SEQUENCE_HEADER);
        router.set_video_track(track.clone());
        let writer = RecordingWriter::create(
            &dir.join("closed.mp4"),
            track,
            None,
            rc_mux::RecordingOptions::default(),
        )
        .unwrap();
        router.add_recording(1, writer);
        assert!(router.closed_recordings().is_empty());
        let mut other = AMF_SEQUENCE_HEADER;
        other[26] = 0x21;
        assert_eq!(
            router.set_video_track(video_track(&other)),
            TrackChange::Replaced
        );
        assert_eq!(router.closed_recordings(), [1]);
        assert!(router.recording_drained(1));
        // It never received a frame, so finishing reports that there is no video.
        let writer = router.take_recording(1).unwrap();
        assert!(matches!(writer.finish(), Err(rc_mux::Error::NoVideo)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
