//! `recover` on every state a dead process or a power cut can leave a
//! recording in, and on files it must not touch. (Recordings killed for real
//! are recovered in `recording::crash_safety_under_kill`.)

use std::path::{Path, PathBuf};
use std::time::Duration;

use rc_mux::{
    Error, RecordingFile, RecordingOptions, RecordingWriter, Recovery, inspect_recording, recover,
};

use crate::common::out_dir;
use crate::mp4read;
use crate::players::{fresh, read_both};
use crate::real::require_real;

fn be32(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// Sample count of the first (video) run of a `moof`.
fn video_samples_in(moof: &[u8]) -> usize {
    let trun = moof.windows(4).position(|w| w == b"trun").unwrap();
    be32(moof, trun + 8)
}

fn write(name: &str, bytes: &[u8]) -> PathBuf {
    let path = out_dir("recovery").join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// Runs `recover` on a file that must come out as a regular MP4 of `frames`
/// frames (from the start of the recording, so including the dropped
/// frame), and checks the result in both readers.
fn recovers_to(path: &Path, frames: usize, discarded: u64) {
    let before = std::fs::metadata(path).unwrap().len();
    assert_eq!(inspect_recording(path).unwrap(), RecordingFile::Unfinished);
    let Recovery::Recovered(r) = recover(path).unwrap() else {
        unreachable!("{}", path.display());
    };
    let name = path.file_name().unwrap().to_string_lossy();
    println!("{name}: {r:?}");
    assert_eq!(usize::try_from(r.video_frames).unwrap(), frames, "{name}");
    assert_eq!(r.discarded_bytes, discarded, "{name}");
    assert_eq!(r.bytes, std::fs::metadata(path).unwrap().len(), "{name}");
    assert!(r.bytes > before - discarded, "{name}");
    // One frame index was skipped (the dropped frame), so the frames span
    // one frame time more than their number.
    let seconds = (frames + 1) as f64 / 60.0;
    assert!((r.duration.as_secs_f64() - seconds).abs() < 1e-6, "{name}");
    // Audio arrives 150 ms late, so a little is missing at the end.
    let missing = seconds - r.audio_duration.as_secs_f64();
    assert!(
        (0.0..0.2).contains(&missing),
        "{name}: audio short by {missing}"
    );

    assert_eq!(inspect_recording(path).unwrap(), RecordingFile::Finished);
    let mp4 = mp4read::read(path);
    assert_eq!(mp4.top_kinds(), ["ftyp", "mdat", "moov"], "{name}");
    let readers = read_both(path);
    println!("{name}: {readers:?}");
    readers.assert_video(frames, seconds);
    assert!((readers.ff_audio.unwrap() - r.audio_duration.as_secs_f64()).abs() < 1e-3);
    let (_, mf_audio_end) = readers.mf_audio.unwrap();
    assert!(
        mf_audio_end > seconds - 0.2 && mf_audio_end < seconds + 0.05,
        "{name}"
    );

    // Recovering again changes nothing.
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(recover(path).unwrap(), Recovery::AlreadyFinished);
    assert!(std::fs::read(path).unwrap() == bytes, "{name}");
}

/// Runs `recover` on a file it must refuse or has nothing to do with, and
/// checks that not one byte changed.
fn left_alone(path: &Path, kind: RecordingFile, expect: &str) {
    let name = path.file_name().unwrap().to_string_lossy();
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(inspect_recording(path).unwrap(), kind, "{name}");
    let r = recover(path);
    println!("{name}: {r:?}");
    match expect {
        "empty" => assert_eq!(r.unwrap(), Recovery::Empty, "{name}"),
        "finished" => assert_eq!(r.unwrap(), Recovery::AlreadyFinished, "{name}"),
        _ => assert!(matches!(r, Err(Error::NotARecording(_))), "{name}"),
    }
    assert!(std::fs::read(path).unwrap() == bytes, "{name} was changed");
}

#[test]
fn recover_handles_every_way_a_recording_can_be_cut_short() {
    let src = require_real!();
    // Six seconds of the real encoder's output with a dropped frame and
    // audio 150 ms behind; copied as it is on disk while recording, then
    // finished.
    let path = fresh("recovery", "finished.mp4");
    let writer = RecordingWriter::create(
        &path,
        src.video_cfg(),
        Some(src.audio_cfg()),
        RecordingOptions::default(),
    )
    .unwrap();
    for p in src.arrival(3000, 372, &[100], 150, 0) {
        writer.push(p).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while writer.stats().duration_written < Duration::from_secs(6) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let unfinished = std::fs::read(&path).unwrap();
    let summary = writer.finish().unwrap();
    let finished = std::fs::read(&path).unwrap();
    let all_frames = usize::try_from(summary.video_frames).unwrap();
    assert_eq!(all_frames, 372);

    // Top-level boxes of the unfinished file: ftyp free moov (moof mdat)*.
    let kept = write("unfinished.mp4", &unfinished);
    let top = mp4read::read(&kept).top;
    let kinds: Vec<&str> = top.iter().map(|b| b.kind.as_str()).collect();
    assert_eq!(&kinds[..3], ["ftyp", "free", "moov"]);
    assert_eq!(kinds.len(), 3 + 2 * 6);
    let at = |i: usize| usize::try_from(top[i].offset).unwrap();
    let size = |i: usize| usize::try_from(top[i].size).unwrap();
    let (moof, mdat) = (top.len() - 2, top.len() - 1);
    let slot = at(1);
    assert_eq!((slot, size(1)), (36, 16));
    let last_fragment = video_samples_in(&unfinished[at(moof)..at(moof) + size(moof)]);
    // Six whole seconds are on disk, one frame index was skipped.
    let whole = 359;
    let short = whole - last_fragment;
    let tail = u64::try_from(unfinished.len() - at(moof)).unwrap();

    // The process was killed: everything on disk is complete fragments.
    recovers_to(&kept, whole, 0);

    // Power cut with the last fragment half written.
    let cut = at(mdat) + size(mdat) / 2;
    let p = write("cut_in_mdat.mp4", &unfinished[..cut]);
    recovers_to(&p, short, u64::try_from(cut - at(moof)).unwrap());
    let cut = at(moof) + size(moof) / 2;
    let p = write("cut_in_moof.mp4", &unfinished[..cut]);
    recovers_to(&p, short, u64::try_from(cut - at(moof)).unwrap());
    let p = write("cut_in_mdat_header.mp4", &unfinished[..at(mdat) + 4]);
    recovers_to(&p, short, u64::try_from(size(moof) + 4).unwrap());

    // NTFS after a power cut: the length is there, the data reads as zeros.
    let mut zeroed = unfinished.clone();
    zeroed[at(moof)..].fill(0);
    recovers_to(&write("zero_tail.mp4", &zeroed), short, tail);
    let mut zeroed = unfinished.clone();
    zeroed[at(mdat) + size(mdat) / 2..].fill(0);
    recovers_to(&write("zero_half_mdat.mp4", &zeroed), short, tail);
    let mut zeroed = unfinished.clone();
    let audio_tail = unfinished.len() - 2_000;
    zeroed[audio_tail..].fill(0);
    recovers_to(&write("zero_last_audio.mp4", &zeroed), short, tail);

    // Died between writing the index and switching to it, and with the
    // switch itself torn.
    let moov_len = u64::try_from(finished.len() - at_moov(&finished)).unwrap();
    let mut unpatched = finished.clone();
    unpatched[slot..slot + 16]
        .copy_from_slice(&[0, 0, 0, 16, b'f', b'r', b'e', b'e', 0, 0, 0, 0, 0, 0, 0, 0]);
    recovers_to(
        &write("index_not_switched.mp4", &unpatched),
        all_frames,
        moov_len,
    );
    let mut torn = finished.clone();
    torn[slot + 4..slot + 8].copy_from_slice(b"free");
    recovers_to(&write("torn_switch.mp4", &torn), all_frames, moov_len);
    // The index half written.
    let half_index = finished.len() - usize::try_from(moov_len).unwrap() / 2;
    let mut partial = finished[..half_index].to_vec();
    partial[slot..slot + 16].copy_from_slice(&unfinished[slot..slot + 16]);
    recovers_to(
        &write("index_half_written.mp4", &partial),
        all_frames,
        moov_len - moov_len / 2,
    );
    // A finished file that lost its end (a copy that was interrupted).
    let lost_end = &finished[..finished.len() - 5];
    recovers_to(
        &write("finished_minus_5_bytes.mp4", lost_end),
        all_frames,
        moov_len - 5,
    );

    // Nothing to recover: died within the first second.
    let header_only = write("header_only.mp4", &unfinished[..slot + 16]);
    left_alone(&header_only, RecordingFile::Unfinished, "empty");
    let p = write("cut_in_first_moov.mp4", &unfinished[..at(2) + size(2) / 2]);
    left_alone(&p, RecordingFile::Unfinished, "empty");
    let p = write("cut_in_first_fragment.mp4", &unfinished[..at(4) + 1000]);
    left_alone(&p, RecordingFile::Unfinished, "empty");
    let mut zeroed = unfinished[..at(4) + size(4)].to_vec();
    zeroed[slot + 16..].fill(0);
    left_alone(
        &write("zero_after_header.mp4", &zeroed),
        RecordingFile::Unfinished,
        "empty",
    );
    let mut zeroed = unfinished[..at(4) + size(4)].to_vec();
    zeroed[at(4) + 100..].fill(0);
    left_alone(
        &write("zero_in_first_fragment.mp4", &zeroed),
        RecordingFile::Unfinished,
        "empty",
    );

    // Already finished.
    left_alone(&path, RecordingFile::Finished, "finished");

    // Not ours, or not understood: refused, untouched.
    let mut junk = vec![0u8; 4096];
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    for b in &mut junk {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *b = (seed >> 24) as u8;
    }
    left_alone(
        &write("junk.mp4", &junk),
        RecordingFile::NotARecording,
        "refused",
    );
    left_alone(
        &write("empty.mp4", &[]),
        RecordingFile::NotARecording,
        "refused",
    );
    left_alone(
        &write("short.mp4", &unfinished[..40]),
        RecordingFile::NotARecording,
        "refused",
    );
    let mut header_and_junk = unfinished[..slot + 16].to_vec();
    header_and_junk.extend_from_slice(&junk);
    left_alone(
        &write("header_and_junk.mp4", &header_and_junk),
        RecordingFile::Unfinished,
        "refused",
    );
    // A fragment that does not continue where the one before ended.
    let mut reordered = unfinished[..at(5)].to_vec();
    reordered.extend_from_slice(&unfinished[at(7)..at(9)]);
    left_alone(
        &write("fragment_missing.mp4", &reordered),
        RecordingFile::Unfinished,
        "refused",
    );
    // A clip is a different kind of file.
    let stream = crate::fixtures::alignment_stream();
    let clip = out_dir("recovery").join("a_clip.mp4");
    rc_mux::write_clip_file(&clip, &stream.video, &stream.video_packets[..90], None).unwrap();
    left_alone(&clip, RecordingFile::NotARecording, "refused");
}

/// Offset of the last top-level box (the final `moov`) of a finished file.
fn at_moov(finished: &[u8]) -> usize {
    // ftyp, then the 64-bit mdat header that says where the moov starts.
    let ftyp = be32(finished, 0);
    let mdat = u64::from_be_bytes(finished[ftyp + 8..ftyp + 16].try_into().unwrap());
    ftyp + usize::try_from(mdat).unwrap()
}

/// A recording that is still being written looks unfinished, but `recover`
/// cannot open it and does nothing to it.
#[test]
fn recover_cannot_touch_a_recording_in_progress() {
    let src = require_real!();
    let path = fresh("recovery", "in_progress.mp4");
    let writer = RecordingWriter::create(
        &path,
        src.video_cfg(),
        Some(src.audio_cfg()),
        RecordingOptions::default(),
    )
    .unwrap();
    for p in src.arrival(0, 200, &[], 150, 0) {
        writer.push(p).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while writer.stats().duration_written < Duration::from_secs(3) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Unfinished);
    let r = recover(&path);
    println!("recover on a live recording: {r:?}");
    assert!(matches!(r, Err(Error::Io(_))), "{r:?}");
    let summary = writer.finish().unwrap();
    assert_eq!(summary.video_frames, 200);
    assert_eq!(inspect_recording(&path).unwrap(), RecordingFile::Finished);
    read_both(&path).assert_video(200, 200.0 / 60.0);
}
