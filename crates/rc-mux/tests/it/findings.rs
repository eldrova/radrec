//! Regression tests for the review findings: what the writers do when the
//! input or the disk misbehaves, and ending a file at a chosen instant.
//! Recovery of unfinished recordings is in `recovery.rs`; alignment in both
//! readers is in `players.rs`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rc_core::{Packet, SyncPoint, Track};
use rc_mux::{
    ClipAudio, Error, FinishOptions, RecordingEnd, RecordingFile, RecordingOptions, RecordingState,
    RecordingWriter, Recovery, clip_part_path, inspect_recording, recover, sweep_partial_clips,
    write_clip_file,
};
use rc_replay::{ReplayBuffer, ReplayConfig};

use crate::common::{out_dir, require_ffmpeg};
use crate::fixtures::alignment_stream;
use crate::mp4read;
use crate::players::{fresh, read_both};
use crate::real::{Source, require_real};

fn record(src: &Source, name: &str) -> (PathBuf, RecordingWriter) {
    let path = fresh("findings", name);
    let writer = RecordingWriter::create(
        &path,
        src.video_cfg(),
        Some(src.audio_cfg()),
        RecordingOptions::default(),
    )
    .unwrap();
    (path, writer)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn seconds(d: Duration) -> f64 {
    d.as_secs_f64()
}

// ---- Finding 1: the timeline restarts or jumps ------------------------------

#[test]
fn a_restarted_timeline_ends_the_recording_with_its_own_error() {
    let src = require_real!();
    let (path, writer) = record(src, "restart.mp4");
    for p in src.arrival(1000, 300, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    assert_eq!(writer.stats().state, RecordingState::Running);
    // The pipeline restarted its clock: a key frame at time zero.
    for p in src.arrival(0, 120, &[], 150, 0) {
        let r = writer.push(p);
        assert!(matches!(r, Err(Error::Discontinuity)), "{r:?}");
    }
    assert_eq!(writer.stats().state, RecordingState::Discontinuity);

    // The caller finishes this file (and starts a new one for the rest).
    let summary = writer.finish().unwrap();
    println!("restart: {summary:?}");
    assert_eq!(summary.end, RecordingEnd::Discontinuity);
    assert!(summary.stopped_early);
    assert_eq!(summary.video_frames, 300);
    assert_eq!(summary.duration, Duration::from_secs(5));
    let r = read_both(&path);
    println!("restart: {r:?}");
    r.assert_video(300, 5.0);
}

#[test]
fn a_jump_forward_ends_the_recording_but_a_stall_within_the_limit_does_not() {
    let src = require_real!();
    assert!(src.is_key(170));
    let audio_until = |writer: &RecordingWriter, k: &mut i64, frame_end: i64| {
        while *k * 1024 < frame_end * 800 {
            writer.push(src.audio(*k)).unwrap();
            *k += 1;
        }
    };

    // The pipeline stalls for exactly MAX_GAP (5 s = 300 frames) and comes
    // back with a key frame on the same clock: one long frame.
    let (path, writer) = record(src, "stall.mp4");
    let mut k = 0;
    for i in 0..300usize {
        let index = i64::try_from(i).unwrap() + if i >= 170 { 299 } else { 0 };
        writer.push(src.video(i, index)).unwrap();
        audio_until(&writer, &mut k, index + 1);
    }
    let summary = writer.finish().unwrap();
    println!("stall: {summary:?}");
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!(summary.video_frames, 300);
    assert_eq!(
        summary.duration,
        Duration::from_nanos(599 * 1_000_000_000 / 60)
    );
    assert_eq!(summary.audio_duration, summary.duration);
    let r = read_both(&path);
    println!("stall: {r:?}");
    r.assert_complete(300, 599.0 / 60.0);

    // One frame more than MAX_GAP: a break.
    let (path, writer) = record(src, "jump.mp4");
    let mut k = 0;
    for i in 0..170usize {
        let index = i64::try_from(i).unwrap();
        writer.push(src.video(i, index)).unwrap();
        audio_until(&writer, &mut k, index + 1);
    }
    let r = writer.push(src.video(170, 169 + 301));
    assert!(matches!(r, Err(Error::Discontinuity)), "{r:?}");
    assert_eq!(writer.stats().state, RecordingState::Discontinuity);
    let summary = writer.finish().unwrap();
    assert_eq!(summary.end, RecordingEnd::Discontinuity);
    assert_eq!(summary.video_frames, 170);
    read_both(&path).assert_complete(170, 170.0 / 60.0);
}

#[test]
fn a_stale_delta_frame_is_dropped_and_counted() {
    let src = require_real!();
    let (path, writer) = record(src, "stale.mp4");
    for i in 0..60 {
        writer
            .push(src.video(i, i64::try_from(i).unwrap()))
            .unwrap();
    }
    assert!(!src.is_key(30));
    writer.push(src.video(30, 30)).unwrap();
    assert_eq!(writer.stats().dropped_packets, 1);
    assert_eq!(writer.stats().state, RecordingState::Running);
    for i in 60..120 {
        writer
            .push(src.video(i, i64::try_from(i).unwrap()))
            .unwrap();
    }
    let summary = writer.finish().unwrap();
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!((summary.video_frames, summary.dropped_video), (120, 1));
    read_both(&path).assert_video(120, 2.0);
}

// ---- Finding 2: one bad packet, one failed write ----------------------------

#[test]
fn a_packet_without_a_frame_is_dropped_without_further_effect() {
    let src = require_real!();
    let (path, writer) = record(src, "empty_packet.mp4");
    for p in src.arrival(6000, 200, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    // A temporal delimiter and nothing else, just before frame 6200.
    writer
        .push(Packet {
            track: Track::Video,
            pts: 6200 * 1000 - 1,
            dts: 6200 * 1000 - 1,
            duration: 1000,
            sync: SyncPoint::No,
            data: Arc::from(&[0x12u8, 0x00][..]),
        })
        .unwrap();
    for i in 200..300usize {
        writer
            .push(src.video(i, 6000 + i64::try_from(i).unwrap()))
            .unwrap();
    }
    let summary = writer.finish().unwrap();
    println!("empty packet: {summary:?}");
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert!(!summary.stopped_early);
    assert_eq!((summary.video_frames, summary.dropped_video), (300, 1));
    read_both(&path).assert_video(300, 5.0);
}

#[test]
fn a_damaged_packet_costs_the_video_up_to_the_next_key_frame() {
    let src = require_real!();
    // Key frames at 50 and 170; frame 60 arrives damaged.
    assert!(src.is_key(170) && (51..170).all(|i| !src.is_key(i)));
    let (path, writer) = record(src, "damaged_packet.mp4");
    let mut k = 0;
    let mut push = |i: usize| {
        let index = i64::try_from(i).unwrap();
        let mut p = src.video(i, index);
        if i == 60 {
            p.data = Arc::from(&p.data[..p.data.len() - 3]);
        }
        writer.push(p).unwrap();
        while k * 1024 < (index + 1) * 800 {
            writer.push(src.audio(k)).unwrap();
            k += 1;
        }
    };
    (0..=60).for_each(&mut push);
    wait_until("the writer to ask for a key frame", || {
        writer.stats().waiting_for_key_frame
    });
    (61..300).for_each(&mut push);
    wait_until("the key frame to be accepted", || {
        !writer.stats().waiting_for_key_frame
    });
    assert_eq!(writer.stats().state, RecordingState::Running);
    let summary = writer.finish().unwrap();
    println!("damaged packet: {summary:?}");
    // Frames 60..=169 are gone; frame 59 stays on screen until 170.
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!((summary.video_frames, summary.dropped_video), (190, 110));
    assert_eq!(summary.duration, Duration::from_secs(5));
    assert_eq!(summary.audio_duration, Duration::from_secs(5));
    let r = read_both(&path);
    println!("damaged packet: {r:?}");
    r.assert_complete(190, 5.0);
}

/// Records three seconds, then makes every further write fail by locking
/// the file through another handle. Returns the writer in its failed state
/// and the lock.
fn recording_with_failed_write(src: &Source, name: &str) -> (PathBuf, RecordingWriter, File) {
    let (path, writer) = record(src, name);
    let mut packets = src.arrival(0, 600, &[], 150, 0).into_iter();
    for p in packets.by_ref() {
        let last = p.track == Track::Video && p.pts == 179_000;
        writer.push(p).unwrap();
        if last {
            break;
        }
    }
    wait_until("two seconds on disk", || {
        writer.stats().duration_written >= Duration::from_secs(2)
    });
    let guard = File::open(&path).unwrap();
    guard.lock().unwrap();
    for p in packets {
        match writer.push(p) {
            Ok(()) => {}
            Err(Error::Stopped) => break,
            Err(e) => unreachable!("{e}"),
        }
    }
    wait_until("the write to fail", || {
        writer.stats().state == RecordingState::Failed
    });
    let r = writer.push(src.video(0, 100_000));
    assert!(matches!(r, Err(Error::Stopped)), "{r:?}");
    (path, writer, guard)
}

#[test]
fn a_write_error_ends_the_recording_and_finish_still_finalises_it() {
    let src = require_real!();
    let (path, writer, guard) = recording_with_failed_write(src, "write_error.mp4");
    let on_disk = writer.stats().duration_written;
    assert!(on_disk >= Duration::from_secs(2));
    // The disk works again by the time the recording is finished.
    guard.unlock().unwrap();
    drop(guard);
    let summary = writer.finish().unwrap();
    println!("write error: {summary:?}");
    assert_eq!(summary.end, RecordingEnd::WriteFailed);
    assert!(summary.stopped_early);
    assert!(summary.write_error.is_some());
    assert_eq!(summary.duration, on_disk);
    assert!(summary.dropped_video > 0);
    assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Finished);
    let frames = usize::try_from(summary.video_frames).unwrap();
    let r = read_both(&path);
    println!("write error: {r:?}");
    r.assert_video(frames, seconds(on_disk));
    // The audio is what had arrived when the last fragment was written.
    assert!(seconds(on_disk) - r.ff_audio.unwrap() < 0.2);
}

#[test]
fn a_recording_whose_index_cannot_be_written_is_left_recoverable() {
    let src = require_real!();
    let (path, writer, guard) = recording_with_failed_write(src, "unfinalized.mp4");
    let on_disk = writer.stats().duration_written;
    // Still failing at finish: the index cannot be written either.
    let r = writer.finish();
    let Err(Error::Unfinalized { path: reported, .. }) = &r else {
        unreachable!("{r:?}");
    };
    assert_eq!(reported, &path);
    println!("unfinalized: {}", r.unwrap_err());
    guard.unlock().unwrap();
    drop(guard);

    // Every fragment is still there, and recovery finishes the job.
    assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Unfinished);
    let Recovery::Recovered(recovered) = recover(&path).unwrap() else {
        unreachable!();
    };
    println!("unfinalized, recovered: {recovered:?}");
    assert_eq!(recovered.duration, on_disk);
    let frames = usize::try_from(recovered.video_frames).unwrap();
    let r = read_both(&path);
    r.assert_video(frames, seconds(on_disk));
    assert!(seconds(on_disk) - r.ff_audio.unwrap() < 0.2);
}

// ---- Finding 4: ending at a chosen instant ----------------------------------

#[test]
fn finish_at_ends_both_tracks_at_the_instant() {
    let src = require_real!();

    // Stop pressed after 10 s, finished at once: the last 150 ms of audio
    // have not arrived, and the summary says so.
    let (path, writer) = record(src, "stop_now.mp4");
    for p in src.arrival(0, 600, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    let summary = writer.finish().unwrap();
    let missing = seconds(summary.duration) - seconds(summary.audio_duration);
    println!(
        "finished at once: {summary:?}\n  audio short by {:.1} ms",
        missing * 1e3
    );
    assert_eq!(summary.duration, Duration::from_secs(10));
    assert!((0.150..0.172).contains(&missing), "{missing}");
    let r = read_both(&path);
    r.assert_video(600, 10.0);
    assert!((r.ff_audio.unwrap() - seconds(summary.audio_duration)).abs() < 1e-3);

    // Stop pressed after 10 s; the caller keeps pushing until the audio has
    // caught up (here: 20 more frames) and names the instant.
    let (path, writer) = record(src, "stop_at.mp4");
    for p in src.arrival(0, 620, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    let summary = writer.finish_at(600 * 1000).unwrap();
    println!("finish_at(10 s): {summary:?}");
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!(summary.video_frames, 600);
    assert_eq!(summary.duration, Duration::from_secs(10));
    assert_eq!(summary.audio_duration, Duration::from_secs(10));
    // Packets 0..=468 cover samples 0..480 000.
    assert_eq!(summary.audio_frames, 469);
    let r = read_both(&path);
    println!("finish_at(10 s): {r:?}");
    r.assert_complete(600, 10.0);
}

#[test]
fn finish_at_can_cut_what_is_already_on_disk() {
    let src = require_real!();
    let (path, writer) = record(src, "stop_earlier.mp4");
    for p in src.arrival(0, 900, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    wait_until("14 s on disk", || {
        writer.stats().duration_written >= Duration::from_secs(14)
    });
    let summary = writer.finish_at(600 * 1000).unwrap();
    println!("finish_at(10 s) of 15 s: {summary:?}");
    assert_eq!(summary.video_frames, 600);
    assert_eq!(summary.duration, Duration::from_secs(10));
    assert_eq!(summary.audio_duration, Duration::from_secs(10));
    assert_eq!(summary.audio_frames, 469);
    let r = read_both(&path);
    println!("finish_at(10 s) of 15 s: {r:?}");
    r.assert_complete(600, 10.0);
    // An instant before the first frame leaves nothing: no file.
    let (path, writer) = record(src, "stop_before_start.mp4");
    for p in src.arrival(100, 120, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    assert!(matches!(writer.finish_at(100 * 1000), Err(Error::NoVideo)));
    assert!(!path.exists());
}

/// Clips from the replay buffer with the real encoder's B-frame output, a
/// dropped frame, and audio that arrives 150 ms after the video.
#[test]
fn clips_end_at_the_instant_once_the_audio_has_arrived() {
    let src = require_real!();
    let (video_cfg, audio_cfg) = (src.video_cfg(), src.audio_cfg());
    let config = ReplayConfig::new(&video_cfg, &audio_cfg, Duration::from_secs(30), u64::MAX);
    let buffer = ReplayBuffer::new(&config).unwrap();
    // 10 s from timeline frame 1000, the encoder dropped the frame before
    // source frame 400; then the hotkey is pressed.
    let mut packets = src.arrival(1000, 660, &[400], 150, 0).into_iter();
    let instant = (1000 + 601) * 1000;
    for p in packets.by_ref() {
        let last = p.track == Track::Video && p.end_pts() == instant;
        buffer.push(p);
        if last {
            break;
        }
    }
    let write = |name: &str, clip: &rc_replay::ReplayClip| {
        let path = fresh("findings", name);
        let summary = write_clip_file(
            &path,
            &video_cfg,
            &clip.video,
            Some(ClipAudio {
                config: &audio_cfg,
                packets: &clip.audio,
            }),
        )
        .unwrap();
        (path, summary)
    };

    // Saved at once: the audio stops about 150 ms early.
    assert!(!buffer.ends().reached(instant, instant * 48 / 60));
    let clip = buffer.snapshot_last(Duration::from_secs(5)).unwrap();
    let (path, at_once) = write("clip_at_once.mp4", &clip);
    let missing = seconds(at_once.duration) - seconds(at_once.audio_duration);
    println!(
        "clip saved at once: {at_once:?}\n  audio short by {:.1} ms",
        missing * 1e3
    );
    assert!((0.150..0.172).contains(&missing), "{missing}");
    read_both(&path);

    // Saved when the audio has caught up: both tracks end at the instant,
    // and the video that arrived meanwhile is not in the clip.
    let mut waited = 0;
    while !buffer.ends().reached(instant, instant * 48 / 60) {
        buffer.push(packets.next().unwrap());
        waited += 1;
    }
    let clip = buffer
        .snapshot_until(Duration::from_secs(5), instant)
        .unwrap();
    assert_eq!(clip.video.last().unwrap().end_pts(), instant);
    let (path, summary) = write("clip_until.mp4", &clip);
    println!("clip saved after {waited} more packets: {summary:?}");
    assert_eq!(summary.audio_duration, summary.duration);
    assert_eq!(summary.duration, at_once.duration);
    assert_eq!(summary.silent_audio_frames, 0);
    let r = read_both(&path);
    println!("clip until: {r:?}");
    r.assert_complete(summary.video_frames, seconds(summary.duration));
    // The dropped frame is a hole of one frame, not a shorter clip.
    let holes = clip
        .video
        .windows(2)
        .filter(|w| w[1].pts - w[0].pts == 2000)
        .count();
    assert_eq!(holes, 1);
}

// ---- Finding 6: the rename of a finished clip --------------------------------

/// Holds `part` open the way a virus scanner or indexer does (reading,
/// letting others read and write but not rename or delete) for `hold`.
/// The file exists and is held when this returns.
fn hold_open(part: &Path, hold: Duration) -> thread::JoinHandle<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_WRITE: u32 = 3;
    std::fs::write(part, b"").unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(part)
        .unwrap();
    thread::spawn(move || {
        thread::sleep(hold);
        drop(file);
    })
}

fn small_clip(path: &Path) -> Result<rc_mux::ClipSummary, Error> {
    let stream = alignment_stream();
    write_clip_file(
        path,
        &stream.video,
        &stream.video_packets[..300],
        Some(ClipAudio {
            config: &stream.audio,
            packets: &stream.audio_packets,
        }),
    )
}

#[test]
fn the_rename_is_retried_while_another_program_holds_the_clip() {
    require_ffmpeg!();
    let path = fresh("rename", "held_briefly.mp4");
    let part = clip_part_path(&path);
    let holder = hold_open(&part, Duration::from_millis(1200));
    let started = Instant::now();
    let summary = small_clip(&path).unwrap();
    println!(
        "clip renamed after {:?} with the .part file held for 1.2 s",
        started.elapsed()
    );
    holder.join().unwrap();
    assert!(path.exists() && !part.exists());
    read_both(&path).assert_complete(summary.video_frames, 5.0);
}

#[test]
fn a_clip_that_cannot_be_renamed_is_kept_and_the_error_says_where() {
    require_ffmpeg!();
    let dir = out_dir("rename_fail");
    let path = dir.join("held_long.mp4");
    let part = clip_part_path(&path);
    for old in [&path, &part] {
        let _ = std::fs::remove_file(old);
    }
    let holder = hold_open(&part, Duration::from_secs(6));
    let started = Instant::now();
    let r = small_clip(&path);
    println!(
        "gave up after {:?}: {:?}",
        started.elapsed(),
        r.as_ref().err()
    );
    let Err(Error::ClipNotRenamed {
        part: reported_part,
        path: reported_path,
        ..
    }) = r
    else {
        unreachable!("{r:?}");
    };
    assert_eq!((&reported_part, &reported_path), (&part, &path));
    // The whole clip is there under its temporary name.
    assert!(part.exists() && !path.exists());
    holder.join().unwrap();

    // At the next start the sweep gives it its name.
    let swept = sweep_partial_clips(&dir).unwrap();
    assert_eq!(swept.finished, std::slice::from_ref(&path));
    assert!(
        swept.removed.is_empty() && swept.kept.is_empty(),
        "{swept:?}"
    );
    assert!(path.exists() && !part.exists());
    read_both(&path).assert_complete(300, 5.0);
}

// ---- Finding 7: the small things ---------------------------------------------

#[test]
fn the_sweep_finishes_complete_clips_and_removes_only_our_leftovers() {
    require_ffmpeg!();
    let dir = out_dir("sweep");
    for entry in std::fs::read_dir(&dir).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let whole = dir.join("whole.mp4");
    small_clip(&whole).unwrap();
    let clip = std::fs::read(&whole).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    // A complete clip that only lacks its name.
    let complete = write("complete.mp4.part", &clip);
    // Killed while writing: half the file, a few bytes, nothing at all.
    let half = write("half.mp4.part", &clip[..clip.len() / 2]);
    let stub = write("stub.mp4.part", &clip[..20]);
    let in_moov = write("in_moov.mp4.part", &clip[..300]);
    let empty = write("empty.mp4.part", &[]);
    // A complete clip whose name was taken in the meantime.
    let taken = write("whole.mp4.part", &clip);
    // Other programs' files.
    let download = write("download.zip.part", b"PK\x03\x04 somebody else's download");
    let empty_other = write("notes.txt.part", &[]);
    let mut longer = clip.clone();
    longer.extend_from_slice(b"trailing bytes");
    let not_quite = write("longer.mp4.part", &longer);
    let other_mp4 = write("other.mp4", b"not ours and not a .part file");

    let mut swept = sweep_partial_clips(&dir).unwrap();
    swept.removed.sort();
    swept.kept.sort();
    println!("{swept:?}");
    assert_eq!(swept.finished, [dir.join("complete.mp4")]);
    let mut removed = [half, stub, in_moov, empty];
    removed.sort();
    assert_eq!(swept.removed, removed);
    let mut kept = [taken, download, empty_other, not_quite];
    kept.sort();
    assert_eq!(swept.kept, kept);
    for gone in &swept.removed {
        assert!(!gone.exists());
    }
    for still in swept.kept.iter().chain([&other_mp4, &whole]) {
        assert!(still.exists());
    }
    assert!(!complete.exists());
    assert_eq!(std::fs::read(dir.join("complete.mp4")).unwrap(), clip);
    assert_eq!(std::fs::read(&whole).unwrap(), clip);
    // A second sweep finds nothing to do.
    let again = sweep_partial_clips(&dir).unwrap();
    assert!(again.finished.is_empty() && again.removed.is_empty());
}

#[test]
fn create_refuses_to_overwrite_an_existing_file() {
    let Some(stream) = crate::common::tool("ffmpeg").map(|_| alignment_stream()) else {
        return;
    };
    let path = fresh("findings", "precious.mp4");
    std::fs::write(&path, b"last week's recording").unwrap();
    let r = RecordingWriter::create(
        &path,
        stream.video,
        Some(stream.audio),
        RecordingOptions::default(),
    );
    let Err(Error::Io(e)) = &r else {
        unreachable!("{r:?}");
    };
    assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&path).unwrap(), b"last week's recording");
}

/// A full queue and a disk that is far behind: `finish_with` returns when
/// its timeout is up instead of waiting for a free slot or for the disk, and
/// the writer thread still completes the file.
#[test]
fn finish_with_a_timeout_does_not_wait_for_the_disk() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let gop = crate::large::padded_gop(&stream);
    let path = fresh("findings", "backlog.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video,
        None,
        RecordingOptions {
            max_queue_packets: 400,
            max_queue_bytes: u64::MAX,
            ..RecordingOptions::default()
        },
    )
    .unwrap();
    // About 1 MiB per frame, pushed as fast as the loop runs, until the
    // queue has no slot left.
    let mut accepted = 0u64;
    let overflow = loop {
        let i = usize::try_from(accepted % 90).unwrap();
        let pts = i64::try_from(accepted).unwrap() * 1000;
        let r = writer.push(Packet {
            track: Track::Video,
            pts,
            dts: pts,
            duration: 1000,
            sync: if i == 0 {
                SyncPoint::Yes
            } else {
                SyncPoint::No
            },
            data: Arc::clone(&gop[i]),
        });
        match r {
            Ok(()) => accepted += 1,
            Err(e) => break e,
        }
        assert!(accepted < 100_000);
    };
    assert!(matches!(overflow, Error::QueueFull), "{overflow}");
    let backlog = writer.stats().queued_bytes;
    assert!(backlog > 300 << 20, "{backlog}");
    let started = Instant::now();
    let r = writer.finish_with(FinishOptions {
        end: None,
        timeout: Some(Duration::from_millis(20)),
    });
    let took = started.elapsed();
    println!(
        "finish_with(20 ms) with {accepted} frames accepted and {} MB queued returned {:?} after {took:?}",
        backlog >> 20,
        r.as_ref().map(|s| s.end)
    );
    assert!(matches!(r, Err(Error::FinishTimeout)), "{r:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");

    // The thread carries on and completes the file.
    wait_until("the writer thread to finish the file", || {
        inspect_recording(&path).unwrap() == RecordingFile::Finished
    });
    let mp4 = mp4read::read(&path);
    let frames = mp4
        .moov
        .as_ref()
        .unwrap()
        .track("vide")
        .unwrap()
        .sample_count();
    assert_eq!(u64::try_from(frames).unwrap(), accepted);
    std::fs::remove_file(&path).unwrap();
}

// ---- The reviewer's plain scenarios, in both readers -------------------------

/// Clips and recordings of the real encoder's B-frame output: as it comes,
/// with dropped frames, with audio far behind, with audio that starts late,
/// and with the timestamps of a machine that has been up for a month.
#[test]
fn real_encoder_output_plays_in_both_readers() {
    let src = require_real!();
    let (video_cfg, audio_cfg) = (src.video_cfg(), src.audio_cfg());
    let month = 30 * 86_400 * 60;
    let frame_time = |frames: usize| frames as f64 / 60.0;

    let no_holes: &[usize] = &[];
    for (name, base, holes) in [
        ("clip_b.mp4", 0, no_holes),
        ("clip_month.mp4", month, no_holes),
        ("clip_hole.mp4", 600, &[200][..]),
    ] {
        let packets = src.arrival(base, 420, holes, 0, 0);
        let (video, audio): (Vec<Packet>, Vec<Packet>) =
            packets.into_iter().partition(|p| p.track == Track::Video);
        let path = fresh("findings", name);
        let summary = write_clip_file(
            &path,
            &video_cfg,
            &video,
            Some(ClipAudio {
                config: &audio_cfg,
                packets: &audio,
            }),
        )
        .unwrap();
        let r = read_both(&path);
        println!("{name}: {summary:?}\n  {r:?}");
        let expected = frame_time(420 + holes.len());
        assert_eq!(summary.video_frames, 420);
        assert_eq!(summary.silent_audio_frames, 0);
        r.assert_video(420, expected);
        // Without lag only the packet still being encoded is missing.
        let audio_s = seconds(summary.audio_duration);
        assert!((0.0..0.0214).contains(&(expected - audio_s)), "{name}");
        assert!((r.ff_audio.unwrap() - audio_s).abs() < 1e-3, "{name}");
    }

    for (name, base, holes, lag_ms, audio_from_ms, silent) in [
        ("rec_b.mp4", 6000, no_holes, 150, 0, 0),
        ("rec_holes.mp4", 6000, &[60, 200][..], 150, 0, 0),
        ("rec_audio_1500ms_behind.mp4", 6000, no_holes, 1500, 0, 0),
        // The first packet starts 116.5 frames after the first video frame.
        ("rec_audio_from_2500ms.mp4", 6000, no_holes, 150, 2500, 117),
        ("rec_month.mp4", month, no_holes, 150, 0, 0),
    ] {
        let (path, writer) = record(src, name);
        for p in src.arrival(base, 600, holes, lag_ms, audio_from_ms) {
            writer.push(p).unwrap();
        }
        let summary = writer.finish().unwrap();
        let r = read_both(&path);
        println!("{name}: {summary:?}\n  {r:?}");
        let expected = frame_time(600 + holes.len());
        assert_eq!(summary.end, RecordingEnd::Finished);
        assert_eq!(summary.video_frames, 600);
        assert_eq!(summary.silent_audio_frames, silent, "{name}");
        assert_eq!((summary.dropped_video, summary.dropped_audio), (0, 0));
        r.assert_video(600, expected);
        // The audio that had not arrived when the recording was finished
        // is missing at the end, and nowhere else.
        let audio_s = seconds(summary.audio_duration);
        let lag = lag_ms as f64 / 1e3;
        assert!(
            (lag..lag + 0.0214).contains(&(expected - audio_s)),
            "{name}: {audio_s}"
        );
        assert!((r.ff_audio.unwrap() - audio_s).abs() < 1e-3, "{name}");
        let (_, mf_audio_end) = r.mf_audio.unwrap();
        assert!(
            (audio_s - 1e-6..audio_s + 0.0214).contains(&mf_audio_end),
            "{name}: {mf_audio_end}"
        );
    }
}

/// Past 19.9 hours the durations no longer fit 32 bits at 60 000 units per
/// second: the version-1 forms of the header boxes, in a clip, in a finished
/// recording and in a recovered one. No step exceeds `MAX_GAP`, as in any
/// file the application can produce: one frame every five seconds.
#[test]
fn thirty_hours_fit_in_every_kind_of_file() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let frames = 30 * 3600 / 5;
    // 1170 frames are thirteen whole GOPs.
    let video: Vec<Packet> = (0..frames)
        .map(|i| Packet {
            pts: i64::try_from(i).unwrap() * 300_000,
            dts: i64::try_from(i).unwrap() * 300_000,
            ..stream.video_packets[i % 1170].clone()
        })
        .collect();
    // The last frame lasts one frame time, the others five seconds.
    let expected = ((frames - 1) * 300 + 1) as f64 / 60.0;

    let path = fresh("findings", "clip_30h.mp4");
    let summary = write_clip_file(&path, &stream.video, &video, None).unwrap();
    let r = read_both(&path);
    println!("clip_30h: {summary:?}\n  {r:?}");
    assert!((seconds(summary.duration) - expected).abs() < 1e-6);
    r.assert_video(frames, expected);

    let path = fresh("findings", "rec_30h.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video,
        None,
        RecordingOptions {
            fragment_duration: Duration::from_secs(600),
            max_queue_packets: 32_768,
            ..RecordingOptions::default()
        },
    )
    .unwrap();
    for p in &video {
        writer.push(p.clone()).unwrap();
    }
    wait_until("29 hours on disk", || {
        writer.stats().duration_written >= Duration::from_secs(29 * 3600 + 3000)
    });
    let unfinished = fresh("findings", "rec_30h_unfinished.mp4");
    std::fs::copy(&path, &unfinished).unwrap();
    let on_disk = writer.stats().duration_written;
    let summary = writer.finish().unwrap();
    let r = read_both(&path);
    println!("rec_30h: {summary:?}\n  {r:?}");
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!(usize::try_from(summary.video_frames).unwrap(), frames);
    assert!((seconds(summary.duration) - expected).abs() < 1e-6);
    r.assert_video(frames, expected);

    assert_eq!(
        inspect_recording(&unfinished).unwrap(),
        RecordingFile::Unfinished
    );
    let Recovery::Recovered(recovered) = recover(&unfinished).unwrap() else {
        unreachable!();
    };
    let r = read_both(&unfinished);
    println!("rec_30h_unfinished recovered: {recovered:?}\n  {r:?}");
    assert_eq!(recovered.duration, on_disk);
    assert!(on_disk > Duration::from_secs(29 * 3600));
    assert_eq!(recovered.discarded_bytes, 0);
    r.assert_video(
        usize::try_from(recovered.video_frames).unwrap(),
        seconds(on_disk),
    );
}

/// Thirty hours with a full audio track (5 million frames, past 2^32
/// samples): the finished recording keeps its timing to the end in both
/// readers. Silent frames stand in for sound to keep the file small.
#[test]
#[ignore = "thirty hours of audio packets take a few minutes; run with --ignored thirty"]
fn thirty_hours_with_audio() {
    require_ffmpeg!();
    let stream = crate::players::zero_delay(&alignment_stream());
    let silent: Arc<[u8]> = Arc::from(&[0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C][..]);
    let frames = 30 * 3600 / 5;
    let path = fresh("findings", "rec_30h_audio.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions {
            fragment_duration: Duration::from_secs(600),
            max_queue_packets: 131_072,
            ..RecordingOptions::default()
        },
    )
    .unwrap();
    let mut k = 0i64;
    for i in 0..frames {
        let index = i64::try_from(i).unwrap() * 300;
        // Never more than two fragments ahead of the disk.
        wait_until("the disk to keep up", || {
            let written = writer.stats().duration_written.as_secs();
            u64::try_from(index / 60).unwrap() < written + 1200
        });
        writer
            .push(Packet {
                pts: index * 1000,
                dts: index * 1000,
                ..stream.video_packets[i % 1170].clone()
            })
            .unwrap();
        let until = if i + 1 == frames {
            index + 1
        } else {
            index + 300
        };
        while k * 1024 < until * 800 {
            writer
                .push(Packet {
                    track: Track::Audio,
                    pts: k * 1024,
                    dts: k * 1024,
                    duration: 1024,
                    sync: SyncPoint::Yes,
                    data: Arc::clone(&silent),
                })
                .unwrap();
            k += 1;
        }
    }
    let summary = writer.finish().unwrap();
    println!("rec_30h_audio: {summary:?}");
    let expected = ((frames - 1) * 300 + 1) as f64 / 60.0;
    assert_eq!(summary.end, RecordingEnd::Finished);
    assert_eq!(summary.audio_duration, summary.duration);
    assert_eq!(summary.audio_frames, u64::try_from(k).unwrap());

    let pr = crate::common::probe(&path);
    let (v, a) = (pr.stream("video"), pr.stream("audio"));
    println!(
        "ffprobe: video {} s, {} frames; audio {} s, {} frames",
        crate::common::get(v, "duration"),
        crate::common::get(v, "nb_read_frames"),
        crate::common::get(a, "duration"),
        crate::common::get(a, "nb_read_frames"),
    );
    assert!((crate::common::getf(v, "duration") - expected).abs() < 1e-6);
    assert!((crate::common::getf(a, "duration") - expected).abs() < 1e-3);
    assert_eq!(crate::common::get(v, "nb_read_frames"), frames.to_string());
    assert_eq!(crate::common::get(a, "nb_read_frames"), k.to_string());

    let m = crate::mf::read(&path).unwrap();
    assert!(m.clean());
    assert!((m.duration.unwrap() - expected).abs() < 1e-3);
    for s in &m.streams {
        let ts = &s.timestamps;
        let backwards = ts.windows(2).filter(|w| w[1] <= w[0]).count();
        println!(
            "Media Foundation {}: {} samples, last at {:.4} s, ends {:.4} s, {backwards} steps back",
            if s.video { "video" } else { "audio" },
            ts.len(),
            ts[ts.len() - 1] as f64 / crate::mf::HNS,
            s.end_s(),
        );
        assert_eq!(backwards, 0);
        assert!((s.end_s() - expected).abs() < 0.03, "{}", s.end_s());
    }
    assert_eq!(m.video().timestamps.len(), frames);
    assert_eq!(
        m.audio().unwrap().timestamps.len(),
        usize::try_from(k).unwrap()
    );
    std::fs::remove_file(&path).unwrap();
}
