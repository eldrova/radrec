//! Files past 4 GiB: 64-bit chunk offsets and `mdat` sizes.
//!
//! Each video packet is a real temporal unit from the alignment stream plus
//! an `OBU_PADDING` of about 1 MiB, so the files are large but still
//! decodable. One GOP (90 frames) of payloads is shared across the whole
//! file, so memory use stays around 100 MB.

use std::sync::Arc;
use std::time::Duration;

use rc_core::{Packet, SyncPoint, Track};
use rc_mux::{ClipAudio, RecordingOptions, RecordingWriter, write_clip_file};

use crate::common::{decode_errors, get, out_dir, probe, require_ffmpeg};
use crate::fixtures::{Stream, alignment_stream, normalized_sample};
use crate::mp4read;

const FRAMES: i64 = 4_200; // 70 s, about 4.4 GB

pub fn padded_gop(stream: &Stream) -> Vec<Arc<[u8]>> {
    stream.video_packets[..90]
        .iter()
        .map(|p| {
            let mut d = p.data.to_vec();
            let pad = 1_048_000usize;
            d.push((15 << 3) | 2); // OBU_PADDING with size field
            let mut len = pad;
            loop {
                let b = u8::try_from(len & 0x7F).unwrap();
                len >>= 7;
                if len == 0 {
                    d.push(b);
                    break;
                }
                d.push(b | 0x80);
            }
            d.extend(std::iter::repeat_n(0xA5, pad));
            Arc::from(d)
        })
        .collect()
}

pub fn packets(stream: &Stream) -> (Vec<Packet>, Vec<Packet>) {
    let gop = padded_gop(stream);
    let video: Vec<Packet> = (0..FRAMES)
        .map(|f| {
            let i = usize::try_from(f % 90).unwrap();
            Packet {
                track: Track::Video,
                pts: f * 1000,
                dts: f * 1000,
                duration: 1000,
                sync: if i == 0 {
                    SyncPoint::Yes
                } else {
                    SyncPoint::No
                },
                data: Arc::clone(&gop[i]),
            }
        })
        .collect();
    let n = stream.audio_packets.len();
    let audio: Vec<Packet> = (0..FRAMES * 800 / 1024 + 3)
        .map(|k| Packet {
            pts: k * 1024,
            dts: k * 1024,
            ..stream.audio_packets[usize::try_from(k).unwrap() % n].clone()
        })
        .collect();
    (video, audio)
}

fn check_large(path: &std::path::Path, video: &[Packet], audio: &[Packet]) {
    let mp4 = mp4read::read(path);
    println!(
        "{}: {} bytes, top-level {:?}",
        path.display(),
        mp4.file_size,
        mp4.top
    );
    assert!(mp4.file_size > 1 << 32);
    let mdat = mp4.top.iter().find(|b| b.kind == "mdat").unwrap();
    assert!(mdat.size > 1 << 32, "mdat must use a 64-bit size");
    let moov = mp4.moov.as_ref().unwrap();
    let v = moov.track("vide").unwrap();
    assert!(v.co64, "video must use co64");
    assert_eq!(v.sample_count(), video.len());
    let samples = v.samples();
    assert!(samples.last().unwrap().0 > 1 << 32);
    // Check samples at the start, across the 4 GiB boundary and at the end.
    let boundary = samples.iter().position(|s| s.0 > 1 << 32).unwrap();
    for i in [
        0,
        1,
        89,
        90,
        boundary - 1,
        boundary,
        boundary + 1,
        video.len() - 1,
    ] {
        let (offset, size) = samples[i];
        let got = mp4read::read_at(path, offset, size);
        assert!(
            got == normalized_sample(&video[i].data),
            "video sample {i} at {offset}"
        );
    }
    let a = moov.track("soun").unwrap();
    let a_samples = a.samples();
    let last = a_samples.len() - 1;
    for i in [0, 1, last / 2, last] {
        let (offset, size) = a_samples[i];
        // Video starts at 0 and the encoder primes with one frame, so the
        // first packet stored is packet 1: the one with the first sound.
        let got = mp4read::read_at(path, offset, size);
        assert!(got == audio[i + 1].data.to_vec(), "audio sample {i}");
    }
    let pr = probe(path);
    let vs = pr.stream("video");
    println!(
        "video stream: nb_frames={} duration={} | format duration={}",
        get(vs, "nb_frames"),
        get(vs, "duration"),
        get(&pr.format, "duration")
    );
    assert_eq!(get(vs, "nb_frames"), FRAMES.to_string());
    assert_eq!(get(vs, "nb_read_frames"), FRAMES.to_string());
    assert_eq!(get(vs, "duration"), "70.000000");
    let errors = decode_errors(path, &[]);
    assert_eq!(errors, "");
    assert_eq!(decode_errors(path, &["-ss", "69"]), "");
}

#[test]
#[ignore = "writes a 4.4 GB file; run with --ignored large"]
fn large_recording_over_4gb() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let (video, audio) = packets(&stream);
    let path = crate::players::fresh("large", "recording_4g.mp4");
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio),
        RecordingOptions::default(),
    )
    .unwrap();
    let mut a = audio.iter().peekable();
    for v in &video {
        // Keep well inside the queue limit: this test pushes far faster than
        // real time.
        while writer.stats().queued_bytes > 256 << 20 {
            std::thread::sleep(Duration::from_millis(1));
        }
        writer.push(v.clone()).unwrap();
        let end = (v.pts / 1000 + 1) * 800 + 1024;
        while let Some(p) = a.next_if(|p| p.pts < end) {
            writer.push(p.clone()).unwrap();
        }
    }
    let summary = writer.finish().unwrap();
    println!("{summary:?}");
    check_large(&path, &video, &audio);

    // Take the finish back (placeholder restored, index cut off): the file
    // is what a crash would have left. Recovery must rebuild the same index,
    // with 64-bit offsets.
    let top = mp4read::read(&path).top;
    assert_eq!(top[2].kind, "moov");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(top[1].offset)).unwrap();
        file.write_all(&[0, 0, 0, 16, b'f', b'r', b'e', b'e', 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        file.set_len(top[2].offset).unwrap();
    }
    assert_eq!(
        rc_mux::inspect_recording(&path).unwrap(),
        rc_mux::RecordingFile::Unfinished
    );
    let started = std::time::Instant::now();
    let recovered = rc_mux::recover(&path).unwrap();
    println!("recovered in {:?}: {recovered:?}", started.elapsed());
    let rc_mux::Recovery::Recovered(recovered) = recovered else {
        unreachable!();
    };
    assert_eq!(recovered.video_frames, summary.video_frames);
    assert_eq!(recovered.audio_frames, summary.audio_frames);
    assert_eq!(recovered.bytes, summary.bytes);
    assert_eq!(recovered.duration, summary.duration);
    assert_eq!(recovered.discarded_bytes, 0);
    check_large(&path, &video, &audio);
    std::fs::remove_file(&path).unwrap();
}

#[test]
#[ignore = "writes a 4.4 GB file; run with --ignored large"]
fn large_clip_over_4gb() {
    require_ffmpeg!();
    let stream = alignment_stream();
    let (video, audio) = packets(&stream);
    let path = out_dir("large").join("clip_4g.mp4");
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
    println!("{summary:?}");
    check_large(&path, &video, &audio);
    std::fs::remove_file(&path).unwrap();
}
