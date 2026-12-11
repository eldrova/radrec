//! Clip writer tests.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rc_core::{Packet, Track};
use rc_mux::{ClipAudio, Error, write_clip, write_clip_file};
use rc_replay::{ReplayBuffer, ReplayConfig};

use crate::align::{self, frame_tag};
use crate::common::{
    decode_errors, decode_luma, ffprobe_warnings, get, getf, out_dir, probe, require_ffmpeg,
};
use crate::fixtures::{
    ALIGN_H, ALIGN_W, SAMPLES_PER_FRAME, Stream, alignment_stream, normalized_sample,
    realistic_stream,
};
use crate::mp4read;

/// Checks the file's structure with the test reader and returns it.
pub fn check_structure(path: &Path, video: &[Packet]) -> mp4read::Mp4 {
    let mp4 = mp4read::read(path);
    let moov = mp4.moov.as_ref().unwrap();
    assert!(!moov.has_mvex);
    let v = moov.track("vide").unwrap();
    assert_eq!(v.entry, "av01");
    assert!(!v.has_ctts, "AV1 must not use composition offsets");
    assert_eq!(v.sample_count(), video.len());
    // Sync table marks exactly the key frames.
    let expected_sync: Vec<u32> = video
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_sync())
        .map(|(i, _)| u32::try_from(i + 1).unwrap())
        .collect();
    assert_eq!(v.sync.as_ref().unwrap(), &expected_sync);
    // Every sample is the temporal unit without delimiters, at its offset.
    let bytes = std::fs::read(path).ok();
    for ((offset, size), p) in v.samples().iter().zip(video) {
        let want = normalized_sample(&p.data);
        assert_eq!(*size as usize, want.len());
        let got = match &bytes {
            Some(b) => b[usize::try_from(*offset).unwrap()..][..want.len()].to_vec(),
            None => mp4read::read_at(path, *offset, *size),
        };
        assert!(got == want, "sample at {offset} differs");
    }
    // colr nclx: BT.709, limited range.
    assert_eq!(v.colr, [b'n', b'c', b'l', b'x', 0, 1, 0, 1, 0, 1, 0]);
    mp4
}

fn clip_of(stream: &Stream, from: usize, to: usize) -> (Vec<Packet>, Vec<Packet>) {
    let v = stream.video_packets[from..to].to_vec();
    (v, stream.audio_packets.clone())
}

#[test]
fn realistic_clip_probes_clean_and_matches_parameters() {
    require_ffmpeg!();
    let (stream, encoder) = realistic_stream();
    let path = out_dir("clip").join("realistic.mp4");
    let (video, audio) = clip_of(&stream, 0, stream.video_packets.len());
    let summary = write_clip_file(
        &path,
        &stream.video,
        &video,
        Some(ClipAudio {
            config: &stream.audio,
            packets: &audio,
        }),
    )
    .unwrap();
    println!("realistic clip ({encoder}): {summary:?}");
    let frames = video.len();

    let mp4 = check_structure(&path, &video);
    assert_eq!(mp4.top_kinds(), ["ftyp", "moov", "mdat"]);

    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
    let pr = probe(&path);
    let v = pr.stream("video");
    println!("video stream: {v:?}");
    assert_eq!(get(v, "codec_name"), "av1");
    assert_eq!(get(v, "profile"), "Main");
    assert_eq!(get(v, "width"), "2560");
    assert_eq!(get(v, "height"), "1440");
    assert_eq!(get(v, "pix_fmt"), "yuv420p");
    assert_eq!(get(v, "color_range"), "tv");
    assert_eq!(get(v, "color_space"), "bt709");
    assert_eq!(get(v, "color_transfer"), "bt709");
    assert_eq!(get(v, "color_primaries"), "bt709");
    assert_eq!(get(v, "r_frame_rate"), "60/1");
    assert_eq!(get(v, "avg_frame_rate"), "60/1");
    assert_eq!(get(v, "nb_frames"), frames.to_string());
    assert_eq!(get(v, "nb_read_frames"), frames.to_string());
    assert_eq!(get(v, "start_time"), "0.000000");
    let expected = f64::from(u32::try_from(frames).unwrap()) / 60.0;
    assert!((getf(v, "duration") - expected).abs() < 1e-6);
    assert!((getf(&pr.format, "duration") - expected).abs() < 1e-3);
    let a = pr.stream("audio");
    println!("audio stream: {a:?}");
    println!("format: {:?}", pr.format);
    assert_eq!(get(a, "codec_name"), "aac");
    assert_eq!(get(a, "profile"), "LC");
    assert_eq!(get(a, "sample_rate"), "48000");
    assert_eq!(get(a, "channels"), "2");
    assert_eq!(get(a, "start_time"), "0.000000");
    assert!(
        (getf(a, "duration") - expected).abs() < 0.001,
        "audio duration"
    );
    assert_eq!(get(&pr.format, "TAG:major_brand"), "isom");
}

#[test]
fn video_only_clip() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let path = out_dir("clip").join("video_only.mp4");
    let video = &stream.video_packets[90..400];
    let summary = write_clip_file(&path, &stream.video, video, None).unwrap();
    assert_eq!(summary.audio_frames, 0);
    let mp4 = check_structure(&path, video);
    assert_eq!(mp4.moov.as_ref().unwrap().tracks.len(), 1);
    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
    let pr = probe(&path);
    assert_eq!(pr.streams.len(), 1);
    assert_eq!(get(pr.stream("video"), "nb_read_frames"), "310");
}

/// The encoder may or may not emit temporal delimiters, and an OBU may lack
/// its size field; every form must produce the same, valid samples.
#[test]
fn obu_stream_variants() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let mut video = Vec::new();
    for (i, p) in stream.video_packets[..300].iter().enumerate() {
        let obus = crate::fixtures::obus(&p.data);
        let data: Vec<u8> = match i % 3 {
            0 => p.data.to_vec(),
            // No temporal delimiter.
            1 => obus
                .iter()
                .filter(|o| o.0 != 2)
                .flat_map(|o| p.data[o.1..o.2].to_vec())
                .collect(),
            // Last OBU without a size field.
            _ => {
                let &(_, start, end, _) = obus.last().unwrap();
                let h = p.data[start];
                let hl = 1 + usize::from((h >> 2) & 1);
                let mut q = start + hl;
                while p.data[q] & 0x80 != 0 {
                    q += 1;
                }
                let mut d = p.data[..start].to_vec();
                d.push(h & !2);
                d.extend_from_slice(&p.data[start + 1..start + hl]);
                d.extend_from_slice(&p.data[q + 1..end]);
                d
            }
        };
        let mut q = p.clone();
        q.data = Arc::from(data);
        video.push(q);
    }
    let path = out_dir("clip").join("obu_variants.mp4");
    write_clip_file(&path, &stream.video, &video, None).unwrap();
    check_structure(&path, &video);
    assert_eq!(ffprobe_warnings(&path), "");
    assert_eq!(decode_errors(&path, &[]), "");
}

#[test]
fn rejects_bad_input() {
    let stream = alignment_stream_or_skip();
    let Some(stream) = stream else { return };
    let mut sink = Vec::new();
    // Must start on a key frame.
    let r = write_clip(&mut sink, &stream.video, &stream.video_packets[1..10], None);
    assert!(matches!(r, Err(Error::FirstNotKeyFrame)), "{r:?}");
    // Empty.
    let r = write_clip(&mut sink, &stream.video, &[], None);
    assert!(matches!(r, Err(Error::NoVideo)));
    // Broken OBU size.
    let mut bad = stream.video_packets[..5].to_vec();
    let mut data = bad[2].data.to_vec();
    data.truncate(data.len() - 3);
    bad[2].data = Arc::from(data);
    let r = write_clip(&mut sink, &stream.video, &bad, None);
    assert!(matches!(r, Err(Error::Av1(_))), "{r:?}");
    // Timestamps going backwards.
    let mut back = stream.video_packets[..5].to_vec();
    back[3].pts = 1000;
    let r = write_clip(&mut sink, &stream.video, &back, None);
    assert!(matches!(r, Err(Error::NonMonotonic(Track::Video))), "{r:?}");
}

fn alignment_stream_or_skip() -> Option<Stream> {
    crate::common::tool("ffmpeg")?;
    Some(alignment_stream())
}

/// Cuts clips out of a replay buffer at several points (most of them land
/// in the middle of an AAC packet) and measures the beep onset against the
/// flash frame in each.
#[test]
fn replay_clips_are_aligned_at_many_cut_points() {
    require_ffmpeg!();
    let stream = alignment_stream();

    // Baseline: the AAC encoder itself. Decode the raw ADTS (no edit list:
    // ffmpeg outputs the 1024 priming samples) and measure the same onsets.
    let adts = crate::common::out_dir("fixtures").join("align_v2.aac");
    let pcm = crate::common::decode_pcm(&adts);
    let baseline: Vec<i64> = crate::fixtures::FLASH_FRAMES
        .iter()
        .map(|f| {
            let expected = f * SAMPLES_PER_FRAME + 1024;
            let at = align::onset(&pcm, expected - 1200).unwrap();
            i64::try_from(at).unwrap() - i64::try_from(expected).unwrap()
        })
        .collect();
    println!("encoder baseline onset offsets (samples): {baseline:?}");

    let interleaved = stream.interleaved();
    let mut worst = 0i64;
    for (end_frame, seconds) in [
        (1200usize, 60.0f64), // whole stream: starts at frame 0 (priming)
        (600, 5.0),
        (700, 3.0),
        (1000, 4.5),
        (1199, 2.0),
        (520, 3.1),
        (950, 7.0),
    ] {
        let config = ReplayConfig::new(
            &stream.video,
            &stream.audio,
            Duration::from_secs(600),
            u64::MAX,
        );
        let buffer = ReplayBuffer::new(&config).unwrap();
        for p in &interleaved {
            if p.track == Track::Video && p.pts >= i64::try_from(end_frame).unwrap() * 1000 {
                break;
            }
            buffer.push(p.clone());
        }
        let clip = buffer
            .snapshot_last(Duration::from_secs_f64(seconds))
            .unwrap();
        let first_frame = usize::try_from(clip.video[0].pts / 1000).unwrap();
        let sound_pos = first_frame * SAMPLES_PER_FRAME + 1024;
        let path = out_dir("clip").join(format!("cut_{end_frame}_{seconds}.mp4"));
        let summary = write_clip_file(
            &path,
            &stream.video,
            &clip.video,
            Some(ClipAudio {
                config: &stream.audio,
                packets: &clip.audio,
            }),
        )
        .unwrap();
        assert!(clip.video[0].is_sync());
        assert!(summary.duration >= Duration::from_secs_f64(seconds.min(end_frame as f64 / 60.0)));

        check_structure(&path, &clip.video);
        assert_eq!(ffprobe_warnings(&path), "", "{}", path.display());
        assert_eq!(decode_errors(&path, &[]), "", "{}", path.display());
        let pr = probe(&path);
        assert_eq!(get(pr.stream("video"), "start_time"), "0.000000");
        assert_eq!(get(pr.stream("audio"), "start_time"), "0.000000");

        let m = align::measure(&path, first_frame);
        println!(
            "cut {end_frame}/{seconds}s: starts at frame {first_frame} (sound at decoded sample \
             {sound_pos}, {} samples into an AAC packet), {} frames, flashes {:?}, onset offsets {:?}",
            sound_pos % 1024,
            clip.video.len(),
            m.flashes,
            m.offsets
        );
        for (flash, off) in m.flashes.iter().zip(&m.offsets) {
            let idx = crate::fixtures::FLASH_FRAMES
                .iter()
                .position(|f| f == flash)
                .unwrap();
            // Compare against what the encoder alone produces for this beep.
            let err = off - baseline[idx];
            worst = worst.max(err.abs());
        }
    }
    println!("worst alignment error vs encoder baseline: {worst} samples");
    assert!(worst <= 48, "alignment off by {worst} samples (> 1 ms)");
}

#[test]
fn clip_seeking_lands_on_the_right_frames() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let from = 180;
    let video = &stream.video_packets[from..1100];
    let path = out_dir("clip").join("seek.mp4");
    write_clip_file(
        &path,
        &stream.video,
        video,
        Some(ClipAudio {
            config: &stream.audio,
            packets: &stream.audio_packets,
        }),
    )
    .unwrap();
    for t in [0.0f64, 0.5, 1.7, 3.3, 7.9, 12.25, 15.0] {
        let ts = format!("{t}");
        assert_eq!(decode_errors(&path, &["-ss", &ts]), "", "seek to {t}");
        let frames = decode_luma(&path, &["-ss", &ts], ALIGN_W, ALIGN_H);
        let want = (t * 60.0).round() as usize;
        assert_eq!(frames.len(), video.len() - want, "frames after seek to {t}");
        assert_eq!(frame_tag(&frames[0]), (from + want) % 50, "seek to {t}");
        println!(
            "seek to {t}s: first frame is clip frame {want}, {} frames decoded",
            frames.len()
        );
    }
}
