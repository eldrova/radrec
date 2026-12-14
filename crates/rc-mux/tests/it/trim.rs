//! Lossless trimming of real AV1 + AAC files, checked with ffmpeg and with
//! the Media Foundation source reader.

use std::path::{Path, PathBuf};

use rc_core::Packet;
use rc_mux::{
    ClipAudio, Flow, RecordingOptions, RecordingWriter, TrimRange, TrimSummary, read_index,
    trim_file, write_clip_file,
};

use crate::common::{ffmpeg, require_ffmpeg};
use crate::fixtures::{Stream, alignment_stream, normalized_sample};
use crate::players::{Sync, fresh, measure_sync, read_both, zero_delay};
use crate::{large, mp4read};

/// `(stream, size, md5)` of every line of `ffmpeg -f framemd5`.
fn framemd5(args: &[&str], path: &Path, output: &[&str]) -> Vec<(u32, u64, String)> {
    let mut all = vec!["-v", "error"];
    all.extend_from_slice(args);
    all.extend_from_slice(&["-i", path.to_str().unwrap()]);
    all.extend_from_slice(output);
    all.extend_from_slice(&["-f", "framemd5", "-"]);
    String::from_utf8(ffmpeg(&all).stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let f: Vec<&str> = l.split(',').map(str::trim).collect();
            (
                f[0].parse().unwrap(),
                f[4].parse().unwrap(),
                f[5].to_owned(),
            )
        })
        .collect()
}

/// Every stored packet, edit lists ignored.
fn packets_of(path: &Path, stream: u32) -> Vec<(u64, String)> {
    framemd5(
        &["-ignore_editlist", "1"],
        path,
        &["-map", "0", "-c", "copy"],
    )
    .into_iter()
    .filter(|l| l.0 == stream)
    .map(|l| (l.1, l.2))
    .collect()
}

/// Every decoded video frame.
fn pictures(path: &Path) -> Vec<String> {
    framemd5(&[], path, &["-map", "0:v", "-fps_mode", "passthrough"])
        .into_iter()
        .map(|l| l.2)
        .collect()
}

fn trim(src: &Path, name: &str, first: usize, last: usize) -> (PathBuf, TrimSummary) {
    let dst = fresh("trim", name);
    let summary = trim_file(src, &dst, &[TrimRange { first, last }], &mut |_| {
        Flow::Continue
    })
    .unwrap();
    (dst, summary)
}

fn source_clip(stream: &Stream) -> PathBuf {
    let path = fresh("trim", "source_clip.mp4");
    write_clip_file(
        &path,
        &stream.video,
        &stream.video_packets,
        Some(ClipAudio {
            config: &stream.audio,
            packets: &stream.audio_packets,
        }),
    )
    .unwrap();
    path
}

fn source_recording(stream: &Stream) -> PathBuf {
    let path = fresh("trim", "source_recording.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    let mut audio = stream.audio_packets.iter().peekable();
    for v in &stream.video_packets {
        writer.push(v.clone()).unwrap();
        let end = (v.pts / 1000 + 1) * 800;
        while let Some(p) = audio.next_if(|p| p.pts < end) {
            writer.push(p.clone()).unwrap();
        }
    }
    writer.finish().unwrap();
    path
}

/// The offset of the beep of `flash` (a stream frame number), as ffmpeg plays.
fn offset_of(sync: &Sync, flash: usize) -> i64 {
    let i = sync.flashes.iter().position(|f| *f == flash).unwrap();
    sync.ffmpeg[i].unwrap()
}

#[test]
fn trimmed_files_are_lossless_and_stay_in_sync() {
    require_ffmpeg!();
    let stream = zero_delay(&alignment_stream());
    for (label, src) in [
        ("clip", source_clip(&stream)),
        ("recording", source_recording(&stream)),
    ] {
        let index = read_index(&src).unwrap();
        assert_eq!(index.frames.len(), stream.video_packets.len());
        for (f, p) in index.frames.iter().zip(&stream.video_packets) {
            assert_eq!(f.sync, p.is_sync());
        }
        let source_sync = measure_sync(&src, 0);
        let source_video = packets_of(&src, 0);
        let source_audio = packets_of(&src, 1);
        let source_pictures = pictures(&src);

        for (first, last) in [(90, 1003), (450, 450), (270, 1199), (0, 612)] {
            let (dst, summary) = trim(&src, &format!("{label}_{first}_{last}.mp4"), first, last);
            let frames = last - first + 1;
            assert_eq!(summary.frames, frames);

            // The same packets and the same pictures.
            assert_eq!(packets_of(&dst, 0), source_video[first..=last]);
            assert_eq!(pictures(&dst), source_pictures[first..=last]);
            let audio = packets_of(&dst, 1);
            // One contiguous run of the source's (silent packets repeat, so
            // where it is shows in the sync check below).
            assert!(source_audio.windows(audio.len()).any(|w| w == audio));

            // Both readers take it, and see the whole range from time zero.
            let readers = read_both(&dst);
            let seconds = frames as f64 / 60.0;
            readers.assert_complete(frames, seconds);
            let mp4 = mp4read::read(&dst);
            assert_eq!(mp4.top_kinds(), ["ftyp", "moov", "mdat"]);
            let moov = mp4.moov.unwrap();
            let original = mp4read::read(&src).moov.unwrap();
            for kind in ["vide", "soun"] {
                let (a, b) = (original.track(kind).unwrap(), moov.track(kind).unwrap());
                assert_eq!((&a.av1c, &a.colr, &a.esds), (&b.av1c, &b.colr, &b.esds));
            }

            if frames < 120 {
                continue;
            }
            // Sound and picture as in the source: ffmpeg (edit list) to the
            // sample, Media Foundation late by less than one audio frame.
            let sync = measure_sync(&dst, first);
            println!(
                "{label} {first}..={last}: flashes {:?}\n  ffmpeg {:?} ms\n  mf     {:?} ms",
                sync.flashes,
                Sync::ms(&sync.ffmpeg),
                Sync::ms(&sync.mf)
            );
            assert!(!sync.flashes.is_empty());
            let lead = moov.track("soun").unwrap().edits[0].1;
            assert!((0..1024).contains(&lead), "{lead}");
            for (i, flash) in sync.flashes.iter().enumerate() {
                let expected = offset_of(&source_sync, *flash);
                let ffmpeg = sync.ffmpeg[i].unwrap();
                assert!(
                    (ffmpeg - expected).abs() <= 1,
                    "flash {flash}: {ffmpeg} samples, source {expected}"
                );
                let mf = sync.mf[i].unwrap();
                assert!(
                    (mf - expected - lead).abs() <= 8,
                    "flash {flash}: {mf} samples in Media Foundation, lead-in {lead}"
                );
            }
        }
    }
}

#[test]
#[ignore = "writes two 4.4 GB files; run with --ignored large"]
fn large_trim_over_4gb() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let (video, audio): (Vec<Packet>, Vec<Packet>) = large::packets(&stream);
    let source = fresh("large", "trim_source.mp4");
    write_clip_file(
        &source,
        &stream.video,
        &video,
        Some(ClipAudio {
            config: &stream.audio,
            packets: &audio,
        }),
    )
    .unwrap();

    let check = |path: &Path, first: usize, last: usize| {
        let mp4 = mp4read::read(path);
        let moov = mp4.moov.as_ref().unwrap();
        let v = moov.track("vide").unwrap();
        let samples = v.samples();
        assert_eq!(samples.len(), last - first + 1);
        for i in [0, samples.len() / 2, samples.len() - 2, samples.len() - 1] {
            let (offset, size) = samples[i];
            assert!(
                mp4read::read_at(path, offset, size) == normalized_sample(&video[first + i].data),
                "sample {i}"
            );
        }
        (v.co64, mp4.file_size)
    };

    // Past 4 GiB in the output: 64-bit offsets and `mdat`. All but the last
    // frame, so that the last chunk still starts past 4 GiB.
    let started = std::time::Instant::now();
    let big = fresh("large", "trim_big.mp4");
    trim_file(
        &source,
        &big,
        &[TrimRange {
            first: 0,
            last: 4_198,
        }],
        &mut |_| Flow::Continue,
    )
    .unwrap();
    println!("trimmed 4.4 GB in {:?}", started.elapsed());
    let (co64, size) = check(&big, 0, 4_198);
    assert!(co64 && size > 1 << 32, "{size}");

    // And past 4 GiB in the source: the end of that file.
    let tail = fresh("large", "trim_tail.mp4");
    assert_eq!(read_index(&big).unwrap().frames.len(), 4_199);
    trim_file(
        &big,
        &tail,
        &[TrimRange {
            first: 4_050,
            last: 4_198,
        }],
        &mut |_| Flow::Continue,
    )
    .unwrap();
    let (co64, _) = check(&tail, 4_050, 4_198);
    assert!(!co64);
    read_both(&tail).assert_complete(149, 149.0 / 60.0);

    for path in [source, big, tail] {
        std::fs::remove_file(path).unwrap();
    }
}
