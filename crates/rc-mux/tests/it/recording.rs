//! Recording writer tests, including crash safety with a killed child
//! process.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rc_core::{Packet, SyncPoint, Track};
use rc_mux::{
    Error, RecordingFile, RecordingOptions, RecordingState, RecordingWriter, Recovery,
    inspect_recording, recover,
};

use crate::align;
use crate::clip::check_structure;
use crate::common::{decode_errors, ffprobe_warnings, get, getf, probe, require_ffmpeg};
use crate::fixtures::{alignment_stream, realistic_stream};
use crate::mp4read;
use crate::players::{fresh, read_both};

#[test]
fn clean_finish_is_a_regular_mp4_with_exact_duration() {
    require_ffmpeg!();
    let (stream, encoder) = realistic_stream();
    let path = fresh("recording", "realistic.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    for p in stream.interleaved() {
        writer.push(p).unwrap();
    }
    let summary = writer.finish().unwrap();
    println!("recording ({encoder}): {summary:?}");
    let frames = stream.video_packets.len();
    assert_eq!(summary.video_frames, u64::try_from(frames).unwrap());
    assert!(!summary.stopped_early);

    let mp4 = check_structure(&path, &stream.video_packets);
    assert_eq!(mp4.top_kinds(), ["ftyp", "mdat", "moov"]);
    assert_eq!(
        mp4.top[1].offset, mp4.top[0].size,
        "the mdat header replaces the free slot right after ftyp"
    );
    assert_eq!(
        mp4.moov
            .as_ref()
            .unwrap()
            .track("soun")
            .unwrap()
            .edits
            .len(),
        1
    );

    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
    let pr = probe(&path);
    let v = pr.stream("video");
    let expected = f64::from(u32::try_from(frames).unwrap()) / 60.0;
    println!("format: {:?}", pr.format);
    assert_eq!(get(v, "nb_frames"), frames.to_string());
    assert_eq!(get(v, "nb_read_frames"), frames.to_string());
    assert_eq!(get(v, "r_frame_rate"), "60/1");
    assert_eq!(get(v, "color_primaries"), "bt709");
    assert_eq!(get(v, "start_time"), "0.000000");
    assert!((getf(v, "duration") - expected).abs() < 1e-6);
    assert!((getf(&pr.format, "duration") - expected).abs() < 1e-3);
    let a = pr.stream("audio");
    assert_eq!(get(a, "start_time"), "0.000000");
    assert!((getf(a, "duration") - expected).abs() < 0.001);
    for t in ["0.9", "2.5", "4.01", "5.5"] {
        assert_eq!(decode_errors(&path, &["-ss", t]), "", "seek to {t}");
    }
}

/// Starts recording in the middle of the stream (with audio arriving before
/// the first key frame), checks alignment in the fragmented file as it is
/// on disk while recording, and again after the clean finish.
#[test]
fn alignment_while_recording_and_after_finish() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let path = fresh("recording", "align.mp4");
    let snapshot = fresh("recording", "align_unfinished.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    // Push from frame 250: frames 250..269 are not key frames and are
    // dropped; the recording starts at the key frame at 270.
    assert!(stream.video_packets[270].is_sync());
    let mut started = false;
    let mut last_frame = 0;
    for p in stream.interleaved() {
        if p.track == Track::Video {
            started |= p.pts >= 250_000;
            if p.pts >= 1_100_000 {
                break;
            }
            last_frame = p.pts / 1000;
        }
        if started || (p.track == Track::Audio && p.pts >= 190_000) {
            writer.push(p).unwrap();
        }
    }
    // Wait until all complete fragments are on disk, then copy the file as
    // a crash would leave it.
    let deadline = Instant::now() + Duration::from_secs(20);
    while writer.stats().duration_written < Duration::from_secs(13) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    std::fs::copy(&path, &snapshot).unwrap();
    let summary = writer.finish().unwrap();
    assert_eq!(
        summary.video_frames,
        u64::try_from(last_frame - 269).unwrap()
    );

    for file in [&snapshot, &path] {
        assert_eq!(ffprobe_warnings(file), "", "{}", file.display());
        assert_eq!(decode_errors(file, &[]), "", "{}", file.display());
        let m = align::measure(file, 270);
        println!(
            "{}: flashes {:?}, onset offsets {:?}",
            file.display(),
            m.flashes,
            m.offsets
        );
        for off in m.offsets {
            assert!((-48..=48).contains(&off), "offset {off} samples");
        }
    }
    let unfinished = mp4read::read(&snapshot);
    let kinds = unfinished.top_kinds();
    assert_eq!(&kinds[..3], ["ftyp", "free", "moov"]);
    assert!(unfinished.moov.as_ref().unwrap().has_mvex);
    assert!(kinds[3..].chunks(2).all(|c| c == ["moof", "mdat"]));
}

#[test]
fn queue_overflow_stops_the_recording_but_leaves_a_valid_file() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let path = fresh("recording", "overrun.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions {
            max_queue_bytes: 256 * 1024,
            ..RecordingOptions::default()
        },
    )
    .unwrap();
    let mut pushed_frames = 0;
    for p in stream.interleaved() {
        if p.track == Track::Video {
            if p.pts >= 200_000 {
                break;
            }
            pushed_frames += 1;
        }
        writer.push(p).unwrap();
    }
    // A packet larger than the whole queue: the disk "cannot keep up".
    let huge = Packet {
        data: Arc::from(vec![0u8; 512 * 1024]),
        ..stream.video_packets[200].clone()
    };
    assert!(matches!(writer.push(huge), Err(Error::QueueFull)));
    assert_eq!(writer.stats().state, RecordingState::Overrun);
    assert!(matches!(
        writer.push(stream.video_packets[201].clone()),
        Err(Error::QueueFull)
    ));
    let summary = writer.finish().unwrap();
    assert!(summary.stopped_early);
    assert_eq!(summary.video_frames, pushed_frames);
    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
}

#[test]
fn finish_without_video_is_an_error() {
    let Some(stream) = crate::common::tool("ffmpeg").map(|_| alignment_stream()) else {
        return;
    };
    let path = fresh("recording", "no_video.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    for p in stream.audio_packets.iter().take(50) {
        writer.push(p.clone()).unwrap();
    }
    assert!(matches!(writer.finish(), Err(Error::NoVideo)));
    // Nothing was recorded, so no file is left behind (it would be a
    // 52-byte MP4 that no player opens).
    assert!(!path.exists());
}

// ---- Crash safety ------------------------------------------------------------

const CHILD_PATH: &str = "RC_MUX_CRASH_CHILD";
const CHILD_FRAMES: &str = "RC_MUX_CHILD_FRAMES";

/// Child process body: records the realistic stream, looped, at twice real
/// time, and prints progress. Without `RC_MUX_CHILD_FRAMES` it runs until it
/// is killed; with it, it stops after that many frames and finishes.
#[test]
#[ignore = "entry point of the child process used by crash_safety_under_kill"]
fn crash_child() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let limit: Option<i64> = std::env::var(CHILD_FRAMES).ok().map(|v| v.parse().unwrap());
    let (stream, _) = realistic_stream();
    let gop_frames = stream.video_packets.len() / 120 * 120;
    let writer = RecordingWriter::create(
        std::path::Path::new(&path),
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    println!("ready");
    let start = Instant::now();
    let n_audio = i64::try_from(stream.audio_packets.len()).unwrap();
    let mut audio_k = 0i64;
    let mut frame = 0i64;
    loop {
        if limit.is_some_and(|l| frame >= l) {
            break;
        }
        // Two frames per 1/60 s of wall time.
        let due = Duration::from_secs_f64(frame as f64 / 120.0);
        if let Some(wait) = due.checked_sub(start.elapsed()) {
            thread::sleep(wait);
        }
        let src = &stream.video_packets[usize::try_from(frame).unwrap() % gop_frames];
        writer
            .push(Packet {
                pts: frame * 1000,
                dts: frame * 1000,
                ..src.clone()
            })
            .unwrap();
        let sound_end = (frame + 1) * 800 + 1024;
        while audio_k * 1024 < sound_end {
            let src = &stream.audio_packets[usize::try_from(audio_k % n_audio).unwrap()];
            writer
                .push(Packet {
                    pts: audio_k * 1024,
                    dts: audio_k * 1024,
                    sync: SyncPoint::Yes,
                    ..src.clone()
                })
                .unwrap();
            audio_k += 1;
        }
        frame += 1;
        if frame % 12 == 0 {
            println!("pushed {frame}");
        }
    }
    let summary = writer.finish().unwrap();
    println!("finished {summary:?}");
}

fn run_child(
    path: &std::path::Path,
    frames: Option<u32>,
    kill_after: Option<Duration>,
) -> (i64, Vec<String>) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        "recording::crash_child",
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(CHILD_PATH, path)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    if let Some(f) = frames {
        cmd.env(CHILD_FRAMES, f.to_string());
    }
    let mut child = cmd.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = {
        let lines = Arc::clone(&lines);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                // The harness prints "test ... " on the same line.
                if line.ends_with("ready") {
                    let _ = ready_tx.send(());
                }
                lines.lock().unwrap().push(line);
            }
        })
    };
    ready_rx.recv_timeout(Duration::from_secs(120)).unwrap();
    let mut pushed_at_kill = -1;
    if let Some(after) = kill_after {
        thread::sleep(after);
        // Read the progress before the kill: anything printed is pushed.
        pushed_at_kill = last_pushed(&lines.lock().unwrap());
        child.kill().unwrap();
    }
    child.wait().unwrap();
    reader.join().unwrap();
    let lines = lines.lock().unwrap().clone();
    if kill_after.is_none() {
        pushed_at_kill = last_pushed(&lines);
    }
    (pushed_at_kill, lines)
}

fn last_pushed(lines: &[String]) -> i64 {
    lines
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("pushed ").map(|n| n.parse().unwrap()))
        .unwrap_or(0)
}

/// Kills a recording child process at random moments and checks that each
/// file opens, decodes without errors and plays up to shortly before the
/// kill; then runs `recover` on it and checks the result, now a regular MP4,
/// in both readers. Finally records a run to completion in a child and
/// checks the clean file.
#[test]
fn crash_safety_under_kill() {
    require_ffmpeg!();
    realistic_stream(); // make sure the fixture exists before spawning
    let mut seed = u64::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos(),
    );
    for i in 0..6 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let kill_ms = 1_200 + (seed >> 33) % 7_000;
        let path = fresh("crash", &format!("kill_{i}.mp4"));
        let (pushed, _) = run_child(&path, None, Some(Duration::from_millis(kill_ms)));
        let pushed_s = pushed as f64 / 60.0;

        let mp4 = mp4read::read(&path);
        let warnings = ffprobe_warnings(&path);
        let errors = decode_errors(&path, &[]);
        let pr = probe(&path);
        let v = pr.stream("video");
        let frames: i64 = get(v, "nb_read_frames").parse().unwrap();
        let playable_s = frames as f64 / 60.0;
        println!(
            "kill {i} after {kill_ms} ms: {pushed} frames pushed ({pushed_s:.2} s), file {} bytes, \
             {} top-level boxes ending {:?}, plays {frames} frames ({playable_s:.2} s), \
             format duration {}, ffprobe warnings {warnings:?}, decode errors {errors:?}",
            mp4.file_size,
            mp4.top.len(),
            mp4.top_kinds().last(),
            get(&pr.format, "duration"),
        );
        assert_eq!(warnings, "");
        assert_eq!(errors, "");
        assert!(frames <= pushed + 12, "more frames than pushed?");
        assert!(
            pushed - frames <= 150,
            "lost more than 2.5 s ({} frames)",
            pushed - frames
        );
        let a = pr.stream("audio");
        assert!(
            (getf(a, "duration") - playable_s).abs() < 0.05,
            "audio duration"
        );

        // Recovery: the same frames, in a regular MP4 that Media Foundation
        // reads too.
        assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Unfinished);
        let Recovery::Recovered(recovered) = recover(&path).unwrap() else {
            unreachable!("kill {i}");
        };
        assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Finished);
        assert_eq!(mp4read::read(&path).top_kinds(), ["ftyp", "mdat", "moov"]);
        let readers = read_both(&path);
        println!("kill {i} recovered: {recovered:?}\n  {readers:?}");
        assert_eq!(i64::try_from(recovered.video_frames).unwrap(), frames);
        assert_eq!(recovered.bytes, mp4read::read(&path).file_size);
        readers.assert_video(usize::try_from(frames).unwrap(), playable_s);
        assert!((readers.ff_audio.unwrap() - playable_s).abs() < 0.05);
        let (_, mf_audio_end) = readers.mf_audio.unwrap();
        assert!((mf_audio_end - playable_s).abs() < 0.08, "{mf_audio_end}");
    }

    // Clean finish in a child process.
    let path = fresh("crash", "clean.mp4");
    let (pushed, lines) = run_child(&path, Some(600), None);
    assert!(lines.iter().any(|l| l.starts_with("finished")), "{lines:?}");
    assert_eq!(pushed, 600);
    let mp4 = mp4read::read(&path);
    assert_eq!(mp4.top_kinds(), ["ftyp", "mdat", "moov"]);
    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
    let pr = probe(&path);
    println!("clean child recording: format {:?}", pr.format);
    assert_eq!(get(pr.stream("video"), "nb_read_frames"), "600");
    assert!((getf(pr.stream("video"), "duration") - 10.0).abs() < 1e-6);
    assert!((getf(&pr.format, "duration") - 10.0).abs() < 1e-3);
}
