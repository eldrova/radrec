use std::path::PathBuf;
use std::sync::Arc;

use rc_core::{AudioCodec, ColorInfo, SyncPoint, Track, VideoCodec};
use rc_mux::RecordingOptions;

use super::feed::FEED_CAPACITY;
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

/// A temporal unit the muxer accepts: temporal delimiter plus one frame OBU. The muxer does
/// not decode frames, so the payload is arbitrary.
fn video(frame: i64, sync: SyncPoint) -> Packet {
    Packet {
        track: Track::Video,
        pts: frame * 1000,
        dts: frame * 1000,
        duration: 1000,
        sync,
        data: Arc::from(&[0x12u8, 0x00, 0x32, 0x02, 0xaa, 0xbb][..]),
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

/// The sequence header the RX 9070 XT's encoder writes for 2560x1440 at 60 fps (27 bytes).
const AMF_SEQUENCE_HEADER: [u8; 27] = [
    0x0a, 0x98, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0xf3, 0x00, 0x00, 0x0e, 0x5d,
    0x4f, 0xfd, 0x9f, 0xe8, 0x01, 0x3e, 0x88, 0x08, 0x08, 0x08, 0x20,
];

const AUDIO_SOURCE: u64 = 1;

/// A router with both streams announced, and a feed for each.
fn running() -> (Arc<Router>, Feed, Feed) {
    let router = Arc::new(
        Router::new(ReplaySize {
            length: Duration::from_secs(10),
            memory_limit: 1 << 30,
        })
        .unwrap(),
    );
    router.set_video_track(video_track(&AMF_SEQUENCE_HEADER));
    router.set_audio_track(audio_track(), AUDIO_SOURCE);
    router.set_audio_flow(AudioFlow::Running);
    let video = Feed::video(Arc::clone(&router));
    let audio = Feed::audio(Arc::clone(&router), AUDIO_SOURCE);
    (router, video, audio)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rc-router-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn recording(
    router: &Router,
    dir: &TempDir,
    id: u64,
    options: RecordingOptions,
) -> Arc<RecordingLink> {
    let track = video_track(&AMF_SEQUENCE_HEADER);
    let writer = RecordingWriter::create(
        &dir.0.join(format!("{id}.mp4")),
        track.clone(),
        Some(audio_track()),
        options,
    )
    .unwrap();
    let link = RecordingLink::new();
    router
        .add_recording(id, writer, &link, &track, Some(&audio_track()))
        .unwrap();
    link
}

fn cut_after(frame: i64) -> Cut {
    Cut {
        last_video_pts: frame * 1000,
        audio_end: video_to_audio((frame + 1) * 1000),
    }
}

#[test]
fn packets_reach_the_replay_buffer_and_the_counters() {
    let router = Arc::new(
        Router::new(ReplaySize {
            length: Duration::from_secs(10),
            memory_limit: 1 << 30,
        })
        .unwrap(),
    );
    assert!(matches!(
        router.snapshot(Duration::from_secs(5), cut_after(100)),
        Err(SnapshotError::NoVideoTrack)
    ));
    assert_eq!(
        router.set_video_track(video_track(&[1, 2, 3])),
        TrackChange::Continues
    );
    router.set_audio_track(audio_track(), AUDIO_SOURCE);
    assert!(matches!(
        router.snapshot(Duration::from_secs(5), cut_after(100)),
        Err(SnapshotError::Replay(rc_replay::Error::Empty))
    ));
    assert_eq!(router.newest_video_pts(), None);
    let mut feed = Feed::video(Arc::clone(&router));
    let mut sound = Feed::audio(Arc::clone(&router), AUDIO_SOURCE);
    feed.packet(video(0, SyncPoint::Yes));
    feed.packet(video(1, SyncPoint::No));
    feed.packet(video(2, SyncPoint::No));
    sound.packet(audio(0));
    assert_eq!(router.newest_video_pts(), Some(2000));
    assert_eq!(router.newest_audio_end(), Some(1024));
    let stats = router.stats();
    assert_eq!((stats.video_packets, stats.key_frames), (3, 1));
    assert_eq!((stats.video_bytes, stats.audio_bytes), (18, 5));
    assert_eq!((stats.deferred, stats.lost_packets), (0, 0));
    // A clip that ends with frame 1 leaves out the frame that came after it.
    let snapshot = router
        .snapshot(Duration::from_secs(5), cut_after(1))
        .unwrap();
    assert_eq!(snapshot.clip.video.len(), 2);
    assert_eq!(snapshot.clip.audio.len(), 1);
    assert!(snapshot.audio.is_some());
}

#[test]
fn a_new_sequence_header_empties_the_buffer() {
    let router = Arc::new(
        Router::new(ReplaySize {
            length: Duration::from_secs(10),
            memory_limit: 1 << 30,
        })
        .unwrap(),
    );
    let mut feed = Feed::video(Arc::clone(&router));
    router.set_video_track(video_track(&[1, 2, 3]));
    feed.packet(video(0, SyncPoint::Yes));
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
    feed.packet(video(5, SyncPoint::No));
    feed.packet(video(6, SyncPoint::Yes));
    let snapshot = router
        .snapshot(Duration::from_secs(5), cut_after(6))
        .unwrap();
    assert_eq!(snapshot.clip.video.len(), 1);
    assert_eq!(snapshot.video, video_track(&[9, 9, 9]));
}

#[test]
fn reaching_a_cut_depends_on_whether_audio_runs() {
    let (router, mut feed, mut sound) = running();
    router.set_audio_flow(AudioFlow::Stopped);
    let cut = Cut {
        last_video_pts: 2000,
        audio_end: 2400,
    };
    feed.packet(video(0, SyncPoint::Yes));
    feed.packet(video(2, SyncPoint::No));
    assert!(router.reached(cut), "audio is not running: video decides");
    router.set_audio_flow(AudioFlow::Running);
    router.set_audio_track(audio_track(), AUDIO_SOURCE);
    assert!(!router.reached(cut));
    sound.packet(audio(0));
    sound.packet(audio(1));
    assert!(!router.reached(cut));
    sound.packet(audio(2));
    assert!(router.reached(cut));
}

#[test]
fn unknown_recordings_are_harmless() {
    let (router, mut feed, _sound) = running();
    assert!(router.take_recording(42).is_none());
    assert!(router.recording_stats(42).is_none());
    feed.key_requested(0);
    router.stop_recording(42, Cut::at(0));
    assert_eq!(router.stats().recordings, 0);
}

#[test]
fn a_recording_takes_exactly_its_span() {
    let dir = TempDir::new("span");
    let (router, mut feed, mut sound) = running();
    let requests = router.key_requests();
    let link = recording(&router, &dir, 7, RecordingOptions::default());
    assert_eq!(
        router.key_requests(),
        requests + 1,
        "a new recording asks for a key frame"
    );
    assert_eq!(router.stats().recordings, 1);

    // Frames 0..=9 were already inside the encoder: not part of the file.
    for frame in 0..10 {
        feed.packet(video(frame, SyncPoint::No));
    }
    feed.key_requested(10_000);
    assert_eq!(link.first_video_pts(), None);
    // The file starts on the forced key frame; audio runs alongside.
    let frame = |n: i64| {
        let sync = if n == 10 {
            SyncPoint::Yes
        } else {
            SyncPoint::No
        };
        video(n, sync)
    };
    for n in 10..36 {
        feed.packet(frame(n));
    }
    for index in 0..30 {
        sound.packet(audio(index));
    }
    assert_eq!(link.first_video_pts(), Some(10_000));

    // Stop on frame 39 while frames 36.. are still inside the encoder: 10..=39 is 30 frames,
    // and frame 39 ends at sample 32 000.
    let cut = cut_after(39);
    assert_eq!(cut.audio_end, 32_000);
    router.stop_recording(7, cut);
    assert!(!link.drained());
    for n in 36..46 {
        feed.packet(frame(n));
    }
    assert!(!link.drained(), "audio has not reached the cut");
    for index in 30..40 {
        sound.packet(audio(index));
    }
    assert!(link.drained());
    assert_eq!(link.ended(), None);
    assert!(router.recording_stats(7).is_some());

    let writer = router.take_recording(7).unwrap();
    assert_eq!(router.stats().recordings, 0);
    let summary = writer.finish_at(cut.end_pts()).unwrap();
    assert_eq!(summary.video_frames, 30);
    assert_eq!(summary.duration, Duration::from_millis(500));
    assert_eq!(summary.audio_duration, Duration::from_millis(500));
    assert_eq!(summary.end, rc_mux::RecordingEnd::Finished);
}

#[test]
fn a_recording_for_other_streams_is_refused() {
    let dir = TempDir::new("stale");
    let (router, _feed, _sound) = running();
    let old = video_track(&AMF_SEQUENCE_HEADER);
    let mut other = AMF_SEQUENCE_HEADER;
    other[26] = 0x21;
    // The encoder is replaced between reading the tracks and adding the recording.
    router.set_video_track(video_track(&other));
    let writer = RecordingWriter::create(
        &dir.0.join("a.mp4"),
        old.clone(),
        None,
        RecordingOptions::default(),
    )
    .unwrap();
    let link = RecordingLink::new();
    let refused = router.add_recording(1, writer, &link, &old, None);
    let StaleTracks(writer) = refused.unwrap_err();
    assert!(matches!(writer.finish(), Err(rc_mux::Error::NoVideo)));
    assert_eq!(router.stats().recordings, 0);
}

#[test]
fn a_replaced_stream_ends_recordings_at_their_last_frame() {
    let dir = TempDir::new("replaced");
    let (router, mut feed, mut sound) = running();
    let started = recording(&router, &dir, 1, RecordingOptions::default());
    feed.key_requested(0);
    for n in 0..30 {
        feed.packet(video(
            n,
            if n == 0 {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            },
        ));
    }
    // A second recording that has not seen its key frame yet.
    let waiting = recording(&router, &dir, 2, RecordingOptions::default());
    for index in 0..10 {
        sound.packet(audio(index));
    }

    let mut other = AMF_SEQUENCE_HEADER;
    other[26] = 0x21;
    assert_eq!(
        router.set_video_track(video_track(&other)),
        TrackChange::Replaced
    );
    assert_eq!(started.ended(), Some(Ended::StreamReplaced));
    assert_eq!(started.end_pts(), Some(30_000));
    assert!(
        !started.drained(),
        "audio up to the last frame is still due"
    );
    assert_eq!(waiting.ended(), Some(Ended::StreamReplaced));
    assert!(
        waiting.drained(),
        "nothing was recorded: nothing to wait for"
    );

    // The new stream's frames are not taken; the audio of the last old frame is.
    feed.packet(video(31, SyncPoint::Yes));
    for index in 10..24 {
        sound.packet(audio(index));
    }
    assert!(started.drained());
    let summary = router.take_recording(1).unwrap().finish_at(30_000).unwrap();
    assert_eq!(summary.video_frames, 30);
    assert_eq!(summary.audio_duration, summary.duration);
    assert!(matches!(
        router.take_recording(2).unwrap().finish(),
        Err(rc_mux::Error::NoVideo)
    ));
}

#[test]
fn a_busy_lock_never_holds_up_a_feed() {
    let (router, mut feed, mut sound) = running();
    feed.packet(video(0, SyncPoint::Yes));
    {
        // Another thread is in the middle of something long (here: this one, which a blocking
        // feed would deadlock on).
        let _held = router.lock();
        feed.packet(video(1, SyncPoint::No));
        feed.key_requested(2000);
        feed.packet(video(2, SyncPoint::No));
        sound.packet(audio(0));
        feed.flush();
        assert_eq!((feed.queued(), sound.queued()), (3, 1));
        assert_eq!(router.newest_video_pts(), Some(0), "nothing went in yet");
    }
    assert_eq!(router.stats().deferred, 4);
    // The next packet takes the queued ones with it, in order.
    feed.packet(video(3, SyncPoint::No));
    assert_eq!(feed.queued(), 0);
    sound.flush();
    assert_eq!(sound.queued(), 0);
    let snapshot = router
        .snapshot(Duration::from_secs(5), cut_after(3))
        .unwrap();
    let pts: Vec<i64> = snapshot.clip.video.iter().map(|p| p.pts).collect();
    assert_eq!(pts, [0, 1000, 2000, 3000]);
    assert_eq!(snapshot.clip.audio.len(), 1);
    assert_eq!(router.stats().lost_packets, 0);
}

#[test]
fn an_overflowing_feed_restarts_the_stream_instead_of_passing_on_a_hole() {
    let dir = TempDir::new("overflow");
    let (router, mut feed, _sound) = running();
    let link = recording(&router, &dir, 1, RecordingOptions::default());
    feed.key_requested(0);
    feed.packet(video(0, SyncPoint::Yes));
    feed.packet(video(1, SyncPoint::No));
    let requests = router.key_requests();
    let capacity = i64::try_from(FEED_CAPACITY).unwrap();
    {
        let _held = router.lock();
        for n in 0..=capacity {
            feed.packet(video(2 + n, SyncPoint::No));
        }
        assert_eq!(feed.queued(), 0, "the queue was given up");
    }
    assert_eq!(router.stats().lost_packets, len_u64(FEED_CAPACITY) + 1);
    // Frames that follow the hole are useless until a key frame; one has been asked for.
    feed.packet(video(capacity + 10, SyncPoint::No));
    assert_eq!(router.key_requests(), requests + 1);
    assert_eq!(router.replay_stats().video_packets, 0);
    assert_eq!(link.ended(), Some(Ended::PacketsLost));
    assert_eq!(
        link.end_pts(),
        Some(2000),
        "ended with the last frame it has"
    );
    feed.packet(video(capacity + 11, SyncPoint::Yes));
    assert_eq!(router.replay_stats().video_packets, 1);
    drop(router.take_recording(1));
}

#[test]
fn a_hole_in_the_timeline_ends_recordings_and_empties_the_buffer() {
    let dir = TempDir::new("gap");
    let (router, mut feed, mut sound) = running();
    let link = recording(&router, &dir, 1, RecordingOptions::default());
    feed.key_requested(0);
    for n in 0..60 {
        feed.packet(video(
            n,
            if n == 0 {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            },
        ));
    }
    for index in 0..40 {
        sound.packet(audio(index));
    }
    // A pause the timeline tolerates: five seconds exactly. Nothing happens.
    feed.packet(video(59 + 300, SyncPoint::No));
    assert_eq!(link.ended(), None);
    assert_eq!(router.stats().gaps, 0);

    // The machine sleeps for ten minutes; the first frame afterwards is not a key frame.
    let after = 59 + 300 + 36_000;
    let requests = router.key_requests();
    feed.packet(video(after, SyncPoint::No));
    assert_eq!(router.stats().gaps, 1);
    assert_eq!(link.ended(), Some(Ended::Gap));
    assert_eq!(
        link.end_pts(),
        Some(360_000),
        "the last frame before the hole"
    );
    assert_eq!(router.key_requests(), requests + 1);
    assert_eq!(router.replay_stats().video_packets, 0);
    // No clip can reach back across the hole.
    feed.packet(video(after + 1, SyncPoint::Yes));
    feed.packet(video(after + 2, SyncPoint::No));
    let snapshot = router
        .snapshot(Duration::from_secs(600), cut_after(after + 2))
        .unwrap();
    assert_eq!(
        snapshot.clip.video.first().map(|p| p.pts),
        Some((after + 1) * 1000)
    );
    assert_eq!(snapshot.clip.video.len(), 2);

    // The file ends before the hole and nothing from after it is in it.
    let summary = router
        .take_recording(1)
        .unwrap()
        .finish_at(360_000)
        .unwrap();
    assert_eq!(summary.video_frames, 61);
    assert_eq!(summary.duration, Duration::from_secs(6));
    assert_eq!(summary.end, rc_mux::RecordingEnd::Finished);
}

#[test]
fn the_video_thread_can_announce_a_hole_before_any_packet_shows_it() {
    let dir = TempDir::new("announced");
    let (router, mut feed, mut sound) = running();
    let link = recording(&router, &dir, 1, RecordingOptions::default());
    feed.key_requested(0);
    for n in 0..30 {
        feed.packet(video(
            n,
            if n == 0 {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            },
        ));
    }
    router.gap();
    assert_eq!(link.ended(), Some(Ended::Gap));
    assert_eq!(router.stats().gaps, 1);
    // Audio from after the hole arrives before the first frame does: it is not recorded.
    sound.packet(audio(100_000));
    assert!(link.drained());
    // The first packet after the hole does not count it a second time.
    feed.packet(video(100_000, SyncPoint::Yes));
    assert_eq!(router.stats().gaps, 1);
    let summary = router
        .take_recording(1)
        .unwrap()
        .finish_at(link.end_pts().unwrap())
        .unwrap();
    assert_eq!(summary.video_frames, 30);
}

#[test]
fn audio_of_a_replaced_pipeline_is_dropped() {
    let (router, _feed, mut old) = running();
    old.packet(audio(0));
    assert_eq!(router.stats().audio_packets, 1);
    // The pipeline is given up on: nothing of it is accepted any more, even before the next
    // one is announced.
    router.set_audio_flow(AudioFlow::Stopped);
    old.packet(audio(1));
    let mut new = Feed::audio(Arc::clone(&router), 2);
    new.packet(audio(2));
    assert_eq!(router.stats().audio_packets, 1, "not announced yet");
    router.set_audio_track(audio_track(), 2);
    router.set_audio_flow(AudioFlow::Running);
    new.packet(audio(3));
    old.packet(audio(4));
    let stats = router.stats();
    assert_eq!(stats.audio_packets, 2);
    assert_eq!(stats.stale_audio, 3);
    assert_eq!(router.newest_audio_end(), Some(4 * 1024));
}

#[test]
fn a_full_writer_queue_ends_the_recording_and_says_so() {
    let dir = TempDir::new("queue");
    let (router, mut feed, _sound) = running();
    let options = RecordingOptions {
        max_queue_bytes: 1,
        ..RecordingOptions::default()
    };
    let link = recording(&router, &dir, 1, options);
    feed.key_requested(0);
    // The very first packet does not fit.
    feed.packet(video(0, SyncPoint::Yes));
    assert_eq!(link.ended(), Some(Ended::QueueFull));
    assert!(Ended::QueueFull.writer_is_done());
    assert!(link.drained());
    // Nothing was written, and finishing says exactly that.
    assert!(matches!(
        router.take_recording(1).unwrap().finish(),
        Err(rc_mux::Error::NoVideo)
    ));
}

#[test]
fn end_reasons_round_trip() {
    for ended in Ended::ALL {
        assert_eq!(Ended::from_code(ended.code()), Some(ended));
    }
    assert_eq!(Ended::from_code(0), None);
    assert_eq!(Ended::from_code(200), None);
}

#[test]
fn restarting_the_replay_empties_it_and_keeps_recordings() {
    let dir = TempDir::new("restart-replay");
    let (router, mut feed, mut sound) = running();
    let started = recording(&router, &dir, 1, RecordingOptions::default());
    feed.key_requested(0);
    for n in 0..30 {
        let sync = if n == 0 {
            SyncPoint::Yes
        } else {
            SyncPoint::No
        };
        feed.packet(video(n, sync));
    }
    for index in 0..20 {
        sound.packet(audio(index));
    }
    assert_eq!(router.replay_stats().video_packets, 30);

    router.restart_replay();
    assert_eq!(router.replay_stats().video_packets, 0);
    assert_eq!(router.replay_stats().audio_packets, 0);
    assert_eq!(started.ended(), None, "the recording goes on");

    // The new encoder's first frame is a key frame: the buffer fills again from it, and the
    // recording takes every frame of both encoders.
    for n in 30..60 {
        let sync = if n == 30 {
            SyncPoint::Yes
        } else {
            SyncPoint::No
        };
        feed.packet(video(n, sync));
    }
    for index in 20..58 {
        sound.packet(audio(index));
    }
    assert_eq!(router.replay_stats().video_packets, 30);
    let summary = router.take_recording(1).unwrap().finish_at(60_000).unwrap();
    assert_eq!(summary.video_frames, 60);
}
