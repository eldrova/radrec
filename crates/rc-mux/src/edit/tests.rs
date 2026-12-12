//! Tests with synthetic packets: the muxer does not look inside a frame, so no
//! encoder is needed. Trims of real streams are in `tests/it/trim.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rc_core::{
    AudioCodec, AudioTrackConfig, ColorInfo, ColorRange, Packet, SyncPoint, Track, VideoCodec,
    VideoTrackConfig,
};

use super::*;
use crate::{ClipAudio, RecordingOptions, RecordingWriter, write_clip_file};

const FRAME: i64 = 1_000;
/// Key frames are deliberately irregular: they are read from the file.
const KEYS: [usize; 4] = [0, 4, 10, 37];
const FRAMES: usize = 60;
/// Encoder priming of the test audio, in samples.
const DELAY: i64 = 1024;

fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![(obu_type << 3) | 0x02];
    let mut len = payload.len();
    loop {
        let byte = u8::try_from(len & 0x7F).unwrap();
        len >>= 7;
        if len == 0 {
            v.push(byte);
            break;
        }
        v.push(byte | 0x80);
    }
    v.extend_from_slice(payload);
    v
}

/// A reduced still picture sequence header for 2560x1440 BT.709.
fn sequence_header() -> Vec<u8> {
    let mut bits = Vec::new();
    let mut push = |value: u32, count: u32| {
        for i in (0..count).rev() {
            bits.push((value >> i) & 1);
        }
    };
    for (value, count) in [
        (0, 3),     // profile
        (1, 1),     // still picture
        (1, 1),     // reduced header
        (8, 5),     // level
        (11, 4),    // width bits - 1
        (10, 4),    // height bits - 1
        (2559, 12), // width - 1
        (1439, 11), // height - 1
        (0, 3),
        (0, 3),
        (0, 1), // 8 bit
        (0, 1), // not monochrome
        (1, 1), // colour description
        (1, 8),
        (1, 8),
        (1, 8),
        (0, 1), // limited range
        (0, 2),
        (0, 1),
        (0, 1),
    ] {
        push(value, count);
    }
    let mut payload = vec![0u8; bits.len().div_ceil(8)];
    for (i, b) in bits.iter().enumerate() {
        payload[i / 8] |= u8::try_from(*b).unwrap() << (7 - i % 8);
    }
    obu(1, &payload)
}

fn video_config() -> VideoTrackConfig {
    VideoTrackConfig {
        width: 2560,
        height: 1440,
        timescale: 60_000,
        frame_duration: 1_000,
        codec: VideoCodec::Av1 {
            sequence_header: Arc::from(sequence_header()),
        },
        color: ColorInfo {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            range: ColorRange::Limited,
        },
    }
}

fn audio_config() -> AudioTrackConfig {
    AudioTrackConfig {
        sample_rate: 48_000,
        channels: 2,
        samples_per_frame: 1024,
        encoder_delay: u32::try_from(DELAY).unwrap(),
        bitrate: 192_000,
        codec: AudioCodec::AacLc {
            audio_specific_config: Arc::from([0x11u8, 0x90].as_slice()),
        },
    }
}

fn video_packets() -> Vec<Packet> {
    (0..FRAMES)
        .map(|i| {
            let tag = u8::try_from(i).unwrap();
            let pts = i64::try_from(i).unwrap() * FRAME;
            Packet {
                track: Track::Video,
                pts,
                dts: pts,
                duration: 1_000,
                sync: if KEYS.contains(&i) {
                    SyncPoint::Yes
                } else {
                    SyncPoint::No
                },
                // OBU_FRAME, a different size and content for every frame.
                data: Arc::from(obu(6, &vec![tag; 100 + i * 7])),
            }
        })
        .collect()
}

/// Audio that covers `FRAMES` of video and a little more.
fn audio_packets() -> Vec<Packet> {
    (0..55i64)
        .map(|k| {
            let tag = u8::try_from(k).unwrap();
            Packet {
                track: Track::Audio,
                pts: k * 1024,
                dts: k * 1024,
                duration: 1024,
                sync: SyncPoint::Yes,
                data: Arc::from(vec![0x80 | tag; 40 + usize::from(tag)]),
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sound {
    Included,
    Absent,
}

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../out/rc-mux/trim-unit")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn clip(dir: &Path, sound: Sound) -> PathBuf {
    let path = dir.join("clip.mp4");
    let audio = audio_packets();
    let config = audio_config();
    write_clip_file(
        &path,
        &video_config(),
        &video_packets(),
        (sound == Sound::Included).then_some(ClipAudio {
            config: &config,
            packets: &audio,
        }),
    )
    .unwrap();
    path
}

fn recorder(path: &Path) -> RecordingWriter {
    RecordingWriter::create(
        path,
        video_config(),
        Some(audio_config()),
        RecordingOptions::default(),
    )
    .unwrap()
}

fn push_all(writer: &RecordingWriter) {
    let audio = audio_packets();
    let mut audio = audio.iter().peekable();
    for v in video_packets() {
        let end = (v.pts / FRAME + 1) * 800 + DELAY;
        writer.push(v).unwrap();
        while let Some(p) = audio.next_if(|p| p.pts < end) {
            writer.push(p.clone()).unwrap();
        }
    }
}

fn recording(dir: &Path) -> PathBuf {
    let path = dir.join("recording.mp4");
    let writer = recorder(&path);
    push_all(&writer);
    writer.finish().unwrap();
    path
}

fn go_on(_: f32) -> Flow {
    Flow::Continue
}

fn trim(src: &Path, dst: &Path, first: usize, last: usize) -> Result<TrimSummary, Error> {
    trim_file(src, dst, TrimRange { first, last }, &mut go_on)
}

/// The bytes of every sample of a track.
fn payloads(path: &Path, samples: &[SourceSample]) -> Vec<Vec<u8>> {
    let data = fs::read(path).unwrap();
    samples
        .iter()
        .map(|s| {
            let at = usize::try_from(s.offset).unwrap();
            data[at..at + usize::try_from(s.size).unwrap()].to_vec()
        })
        .collect()
}

fn top_boxes(path: &Path) -> Vec<String> {
    let data = fs::read(path).unwrap();
    let mut pos = 0usize;
    let mut found = Vec::new();
    while pos < data.len() {
        let mut size = u64::from(u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()));
        if size == 1 {
            size = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
        }
        found.push(String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned());
        pos += usize::try_from(size).unwrap();
    }
    found
}

/// Checks everything a trim promises about `dst` against `src`.
fn check(src: &Path, dst: &Path, first: usize, last: usize, summary: TrimSummary) {
    let a = source::open(src).unwrap();
    let b = source::open(dst).unwrap();
    assert_eq!(top_boxes(dst), ["ftyp", "moov", "mdat"]);
    assert_eq!(summary.frames, last - first + 1);
    assert_eq!(summary.bytes, fs::metadata(dst).unwrap().len());
    assert_eq!((b.width, b.height), (a.width, a.height));

    // Video: the same samples, durations and sync flags, the same entry.
    assert_eq!(b.video.stsd, a.video.stsd);
    assert_eq!(b.video.tkhd_size, a.video.tkhd_size);
    assert_eq!(b.video.timescale, a.video.timescale);
    let kept = &a.video.samples[first..=last];
    assert_eq!(payloads(dst, &b.video.samples), payloads(src, kept));
    let shape = |s: &[SourceSample]| -> Vec<(u32, SyncPoint)> {
        s.iter().map(|s| (s.duration, s.sync)).collect()
    };
    assert_eq!(shape(&b.video.samples), shape(kept));

    let index = read_index(dst).unwrap();
    assert_eq!(index.frames.len(), summary.frames);
    assert_eq!(index.frames[0].start, Duration::ZERO);
    assert_eq!(index.duration, summary.duration);

    let Some(a_audio) = &a.audio else {
        assert!(b.audio.is_none());
        return;
    };
    // Audio: a contiguous run of the source's packets, byte for byte.
    let b_audio = b.audio.as_ref().unwrap();
    assert_eq!(b_audio.track.stsd, a_audio.track.stsd);
    let source_packets = payloads(src, &a_audio.track.samples);
    let kept_packets = payloads(dst, &b_audio.track.samples);
    let k = source_packets
        .iter()
        .position(|p| *p == kept_packets[0])
        .unwrap();
    assert_eq!(
        &source_packets[k..k + kept_packets.len()],
        &kept_packets[..]
    );

    // The sound of the first kept frame, as a position in the source's audio
    // media, is where the new file starts playing: exactly.
    let start_ticks: u64 = a.video.samples[..first]
        .iter()
        .map(|s| u64::from(s.duration))
        .sum();
    let target = a_audio.media_at_zero + i64::try_from(start_ticks * 4 / 5).unwrap();
    let new_media_start = i64::try_from(k).unwrap() * 1024;
    assert_eq!(new_media_start + b_audio.media_at_zero, target);
    // Inside the first packet kept.
    assert!((0..1024).contains(&b_audio.media_at_zero));
    // The audio ends with the video (or where the source's did).
    let video_ticks: u64 = b.video.samples.iter().map(|s| u64::from(s.duration)).sum();
    let expected_end = video_ticks.min(a_audio.presentation_end - start_ticks);
    assert_eq!(b_audio.presentation_end, expected_end);
    // No packet is stored that could not be heard.
    let last_start = new_media_start + i64::try_from(kept_packets.len() - 1).unwrap() * 1024;
    assert!(last_start < target + i64::try_from(expected_end * 4 / 5).unwrap());
}

#[test]
fn index_of_a_clip() {
    let dir = dir("index");
    let path = clip(&dir, Sound::Included);
    let index = read_index(&path).unwrap();
    assert_eq!((index.width, index.height), (2560, 1440));
    assert!(index.has_audio);
    assert_eq!(index.file_size, fs::metadata(&path).unwrap().len());
    assert_eq!(index.duration, Duration::from_secs(1));
    assert_eq!(index.frames.len(), FRAMES);
    for (i, f) in index.frames.iter().enumerate() {
        assert_eq!(f.sync, KEYS.contains(&i), "frame {i}");
        assert_eq!(
            f.size,
            u32::try_from(video_packets()[i].data.len()).unwrap()
        );
        let start = ticks_to_duration(u64::try_from(i).unwrap() * 1_000, 60_000);
        assert_eq!(f.start, start);
    }
}

#[test]
fn trims_start_on_a_key_frame_and_end_anywhere() {
    let dir = dir("ranges");
    let src = clip(&dir, Sound::Included);
    let before = fs::read(&src).unwrap();
    let mut n = 0;
    for first in KEYS {
        for last in [first, first + 1, first + 7, 41, FRAMES - 2, FRAMES - 1] {
            if last < first || last >= FRAMES {
                continue;
            }
            n += 1;
            let dst = dir.join(format!("{n}.mp4"));
            let summary = trim(&src, &dst, first, last).unwrap();
            check(&src, &dst, first, last, summary);
            assert!(!clip_part_path(&dst).exists());
        }
    }
    assert!(n > 15, "{n}");
    assert_eq!(fs::read(&src).unwrap(), before, "the source changed");
}

#[test]
fn trims_a_finished_recording_and_a_trimmed_file() {
    let dir = dir("recording");
    let src = recording(&dir);
    assert_eq!(top_boxes(&src), ["ftyp", "mdat", "moov"]);
    assert_eq!(read_index(&src).unwrap().frames.len(), FRAMES);
    let once = dir.join("once.mp4");
    let summary = trim(&src, &once, 4, 50).unwrap();
    check(&src, &once, 4, 50, summary);
    // Frame 10 of the recording is frame 6 of the trimmed file.
    let twice = dir.join("twice.mp4");
    let summary = trim(&once, &twice, 6, 30).unwrap();
    check(&once, &twice, 6, 30, summary);
    let a = source::open(&src).unwrap();
    let b = source::open(&twice).unwrap();
    assert_eq!(
        payloads(&twice, &b.video.samples),
        payloads(&src, &a.video.samples[10..=34])
    );
}

#[test]
fn trims_a_video_only_clip() {
    let dir = dir("silent");
    let src = clip(&dir, Sound::Absent);
    assert!(!read_index(&src).unwrap().has_audio);
    let dst = dir.join("cut.mp4");
    let summary = trim(&src, &dst, 10, 29).unwrap();
    check(&src, &dst, 10, 29, summary);
}

#[test]
fn rejects_bad_ranges_and_existing_destinations() {
    let dir = dir("refuse");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("out.mp4");
    for (first, last) in [(4, 3), (0, FRAMES), (FRAMES, FRAMES), (1, 20), (11, 20)] {
        let result = trim(&src, &dst, first, last);
        assert!(
            matches!(result, Err(Error::InvalidRange(_))),
            "{first}..={last}: {result:?}"
        );
    }
    assert!(matches!(
        trim(&src, &dst, 0, usize::MAX),
        Err(Error::InvalidRange(_))
    ));
    assert!(!dst.exists() && !clip_part_path(&dst).exists());

    let before = fs::read(&src).unwrap();
    assert!(matches!(trim(&src, &src, 0, 9), Err(Error::Exists(_))));
    fs::write(&dst, b"precious").unwrap();
    assert!(matches!(trim(&src, &dst, 0, 9), Err(Error::Exists(_))));
    assert_eq!(fs::read(&dst).unwrap(), b"precious");

    let other = dir.join("other.mp4");
    fs::write(clip_part_path(&other), b"precious").unwrap();
    assert!(matches!(trim(&src, &other, 0, 9), Err(Error::Exists(_))));
    assert_eq!(fs::read(clip_part_path(&other)).unwrap(), b"precious");
    assert!(!other.exists());

    // A source that is called like the temporary file of the destination.
    let odd = dir.join("odd.mp4.part");
    fs::copy(&src, &odd).unwrap();
    assert!(matches!(
        trim(&odd, &dir.join("odd.mp4"), 0, 9),
        Err(Error::Exists(_))
    ));
    assert_eq!(fs::read(&odd).unwrap(), before);
    assert_eq!(fs::read(&src).unwrap(), before);

    assert!(matches!(
        read_index(&dir.join("nothing.mp4")),
        Err(Error::Io(_))
    ));
}

#[test]
fn rejects_unfinished_recordings() {
    let dir = dir("unfinished");
    // One that is being written now.
    let live = dir.join("live.mp4");
    let writer = recorder(&live);
    push_all(&writer);
    assert!(matches!(read_index(&live), Err(Error::Unfinished)));
    assert!(matches!(
        trim(&live, &dir.join("live-cut.mp4"), 0, 3),
        Err(Error::Unfinished)
    ));
    writer.finish().unwrap();
    assert_eq!(read_index(&live).unwrap().frames.len(), FRAMES);

    // One whose process died: the placeholder still there, no final index.
    let mut data = fs::read(recording(&dir)).unwrap();
    let ftyp = mp4::ftyp_bytes(&mp4::RECORDING_BRANDS).unwrap().len();
    let mdat = u64::from_be_bytes(data[ftyp + 8..ftyp + 16].try_into().unwrap());
    data.truncate(ftyp + usize::try_from(mdat).unwrap());
    data[ftyp..ftyp + 16]
        .copy_from_slice(&[0, 0, 0, 16, b'f', b'r', b'e', b'e', 0, 0, 0, 0, 0, 0, 0, 0]);
    let dead = dir.join("dead.mp4");
    fs::write(&dead, &data).unwrap();
    assert!(matches!(read_index(&dead), Err(Error::Unfinished)));
}

/// Replaces the first occurrence of `from` in the `moov` of a clip.
fn patched(src: &Path, name: &str, from: &[u8], to: &[u8]) -> PathBuf {
    let mut data = fs::read(src).unwrap();
    let at = data.windows(from.len()).position(|w| w == from).unwrap();
    data[at..at + to.len()].copy_from_slice(to);
    let path = src.with_file_name(name);
    fs::write(&path, data).unwrap();
    path
}

#[test]
fn rejects_foreign_and_damaged_files() {
    let dir = dir("damaged");
    let src = clip(&dir, Sound::Included);
    let data = fs::read(&src).unwrap();

    let file = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path
    };
    for (name, bytes) in [
        ("empty.mp4", &[][..]),
        (
            "text.mp4",
            &b"this is not a video at all, only some text"[..],
        ),
    ] {
        let result = read_index(&file(name, bytes));
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    }
    let brand = patched(&src, "brand.mp4", b"isom", b"qt  ");
    assert!(matches!(read_index(&brand), Err(Error::Unsupported(_))));

    // Cut short anywhere: inside the media data, inside the index, right
    // after it.
    let ftyp = mp4::ftyp_bytes(&mp4::CLIP_BRANDS).unwrap().len();
    for len in [data.len() - 1, data.len() / 2, ftyp + 100, ftyp] {
        let result = read_index(&file("short.mp4", &data[..len]));
        assert!(
            matches!(result, Err(Error::Damaged(_))),
            "{len}: {result:?}"
        );
    }
    let mut longer = data.clone();
    longer.extend_from_slice(b"\0\0\0\x08free");
    assert!(matches!(
        read_index(&file("longer.mp4", &longer)),
        Err(Error::Unsupported(_))
    ));

    let entry = b"av01\0\0\0\0\0\0\0\x01";
    let asc = [0x05, 0x80, 0x80, 0x80, 0x02, 0x11];
    let he_asc = [0x05, 0x80, 0x80, 0x80, 0x02, 0x29];
    for (name, from, to) in [
        ("codec.mp4", &entry[..], &b"avc1"[..]),
        ("second-video.mp4", b"soun", b"vide"),
        ("subtitles.mp4", b"soun", b"text"),
        ("he-aac.mp4", &asc, &he_asc),
    ] {
        let result = read_index(&patched(&src, name, from, to));
        assert!(
            matches!(result, Err(Error::Unsupported(_))),
            "{name}: {result:?}"
        );
    }
    // The second track turned into the box that announces fragments.
    let at = data.windows(4).rposition(|w| w == b"trak").unwrap();
    let mut fragmented = data.clone();
    fragmented[at..at + 4].copy_from_slice(b"mvex");
    assert!(matches!(
        read_index(&file("mvex.mp4", &fragmented)),
        Err(Error::Unfinished)
    ));

    // A sample table that does not add up, and one that points outside the
    // media data.
    let tables = |name: &str, kind: &[u8; 4], at: usize, value: u32| {
        let mut data = data.clone();
        let box_at = data.windows(4).position(|w| w == kind).unwrap();
        // `at` counts from the start of the box body.
        data[box_at + 4 + at..box_at + 8 + at].copy_from_slice(&value.to_be_bytes());
        file(name, &data)
    };
    for (name, kind, at, value) in [
        ("count.mp4", b"stsz", 8, u32::MAX),
        ("size.mp4", b"stsz", 12, u32::MAX),
        ("durations.mp4", b"stts", 8, 7),
        ("zero.mp4", b"stts", 12, 0),
        ("sync.mp4", b"stss", 8, 2),
        ("offset.mp4", b"stco", 8, 1),
        ("chunks.mp4", b"stsc", 8, 0),
    ] {
        let result = read_index(&tables(name, kind, at, value));
        assert!(
            matches!(result, Err(Error::Damaged(_))),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn cancelling_removes_the_part_file() {
    let dir = dir("cancel");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("out.mp4");
    let range = TrimRange {
        first: 0,
        last: FRAMES - 1,
    };
    // Before anything is written, in the middle, and after the last byte.
    for stop_at in [0.0f32, 0.5, 1.0] {
        let mut seen = Vec::new();
        let result = trim_file(&src, &dst, range, &mut |p| {
            seen.push(p);
            if p >= stop_at {
                Flow::Stop
            } else {
                Flow::Continue
            }
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(seen.last().is_some_and(|p| *p >= stop_at));
        assert!(!dst.exists() && !clip_part_path(&dst).exists(), "{stop_at}");
    }

    let mut seen = Vec::new();
    trim_file(&src, &dst, range, &mut |p| {
        seen.push(p);
        Flow::Continue
    })
    .unwrap();
    assert_eq!(seen.first(), Some(&0.0));
    assert_eq!(seen.last(), Some(&1.0));
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
}

// ---------------------------------------------------------------------------
// The audio offset
// ---------------------------------------------------------------------------

/// 200 packets of 1024 samples, 48 kHz audio against 60000 Hz video.
fn cut(media_at_zero: i64, presentation_end: u64, start: u64, duration: u64) -> Option<AudioCut> {
    cut_audio(
        std::iter::repeat_n(1024u32, 200),
        AudioSource {
            media_at_zero,
            presentation_end,
            rate: 48_000,
        },
        VideoSpan {
            start,
            duration,
            timescale: 60_000,
        },
    )
    .unwrap()
}

#[test]
fn audio_offset_of_the_whole_file_is_the_source_one() {
    let c = cut(640, 60_000, 0, 60_000).unwrap();
    assert_eq!((c.first, c.media_position, c.target), (0, 0, 640));
    assert_eq!(
        c.edits,
        [Edit {
            duration: 60_000,
            media_time: 640
        }]
    );
    // 640 + 48 000 samples are needed: 47.5 packets.
    assert_eq!(c.count, 48);
}

#[test]
fn audio_offset_follows_a_later_start() {
    // 2 s later: 96 000 samples after the source's 640.
    let c = cut(640, 600_000, 120_000, 60_000).unwrap();
    assert_eq!(c.target, 96_640);
    assert_eq!((c.first, c.media_position), (94, 96_256));
    assert_eq!(c.edits[0].media_time, 384);
    assert_eq!(c.edits[0].duration, 60_000);
    // Up to sample 144 640, which falls in packet 141.
    assert_eq!(c.count, 48);
}

#[test]
fn audio_offset_on_a_packet_boundary() {
    // Video frame 64 is at 51 200 samples, a multiple of 1024.
    let c = cut(0, 600_000, 64_000, 1_000).unwrap();
    assert_eq!((c.first, c.media_position, c.target), (50, 51_200, 51_200));
    assert_eq!(c.edits[0].media_time, 0);
    assert_eq!(c.count, 1);
}

#[test]
fn audio_that_stops_early_stays_short() {
    // The source's audio ends at 0.5 s; the cut starts at 0.25 s.
    let c = cut(640, 30_000, 15_000, 45_000).unwrap();
    assert_eq!(c.edits[0].duration, 15_000);
    assert!(cut(640, 30_000, 30_000, 45_000).is_none());
    assert!(cut(640, 30_000, 45_000, 45_000).is_none());
    // Media (204 800 samples) that ends before the video does.
    let c = cut(640, 600_000, 230_000, 60_000).unwrap();
    assert_eq!((c.first, c.count), (180, 20));
    assert_eq!(c.edits[0].duration, 25_200);
}

#[test]
fn audio_that_starts_late_keeps_its_gap() {
    // Sound starts 4800 samples (0.1 s, 6000 ticks) after the video.
    let c = cut(-4_800, 60_000, 0, 60_000).unwrap();
    assert_eq!((c.first, c.media_position), (0, 0));
    assert_eq!(
        c.edits,
        [
            Edit {
                duration: 6_000,
                media_time: -1
            },
            Edit {
                duration: 54_000,
                media_time: 0
            }
        ]
    );
    // The cut starts inside the gap: what is left of it stays.
    let c = cut(-4_800, 60_000, 3_000, 30_000).unwrap();
    assert_eq!(c.edits[0].duration, 3_000);
    assert_eq!(c.edits[1].duration, 27_000);
    // The range ends before the sound starts.
    assert!(cut(-4_800, 60_000, 0, 6_000).is_none());
}
