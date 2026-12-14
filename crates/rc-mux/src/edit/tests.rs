//! Tests with synthetic packets: the muxer does not look inside a frame, so no
//! encoder is needed. Trims of real streams are in `tests/it/trim.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rc_core::{
    AudioCodec, AudioTrackConfig, ColorInfo, ColorRange, Packet, SyncPoint, Track, VideoCodec,
    VideoTrackConfig,
};

use super::*;
use crate::av1::write_leb128;
use crate::{ClipAudio, RecordingOptions, RecordingWriter, write_clip_file};

const FRAME: i64 = 1_000;
/// Key frames are deliberately irregular: they are read from the file.
const KEYS: [usize; 4] = [0, 4, 10, 37];
const FRAMES: usize = 60;
/// Encoder priming of the test audio, in samples.
const DELAY: i64 = 1024;

fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![(obu_type << 3) | 0x02];
    write_leb128(&mut v, len64(payload.len()));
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
    trim_file(src, dst, &[TrimRange { first, last }], &mut go_on)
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

fn trim_ranges(src: &Path, dst: &Path, ranges: &[(usize, usize)]) -> Result<TrimSummary, Error> {
    let ranges: Vec<TrimRange> = ranges
        .iter()
        .map(|&(first, last)| TrimRange { first, last })
        .collect();
    trim_file(src, dst, &ranges, &mut go_on)
}

/// Where a packet of `dst` is in `src`: every test packet is different.
fn source_packets(src: &Path, dst: &Path) -> Vec<usize> {
    let a = source::open(src).unwrap();
    let b = source::open(dst).unwrap();
    let all = payloads(src, &a.audio.as_ref().unwrap().track.samples);
    payloads(dst, &b.audio.as_ref().unwrap().track.samples)
        .iter()
        .map(|p| all.iter().position(|q| q == p).unwrap())
        .collect()
}

#[test]
fn several_ranges_are_joined_in_order() {
    for kind in ["clip", "recording"] {
        let dir = dir(&format!("join-{kind}"));
        let src = if kind == "clip" {
            clip(&dir, Sound::Included)
        } else {
            recording(&dir)
        };
        let before = fs::read(&src).unwrap();
        let ranges = [(0, 3), (10, 20), (37, 59)];
        let dst = dir.join("joined.mp4");
        let summary = trim_ranges(&src, &dst, &ranges).unwrap();
        assert_eq!(fs::read(&src).unwrap(), before, "the source changed");
        assert_eq!(top_boxes(&dst), ["ftyp", "moov", "mdat"]);
        assert_eq!(summary.frames, 4 + 11 + 23);
        assert_eq!(summary.duration, ticks_to_duration(38_000, 60_000));
        assert_eq!(summary.bytes, fs::metadata(&dst).unwrap().len());

        // Video: the frames of the ranges, one range after the other.
        let a = source::open(&src).unwrap();
        let b = source::open(&dst).unwrap();
        let kept: Vec<SourceSample> = ranges
            .iter()
            .flat_map(|&(first, last)| a.video.samples[first..=last].to_vec())
            .collect();
        assert_eq!(payloads(&dst, &b.video.samples), payloads(&src, &kept));
        assert_eq!(b.video.stsd, a.video.stsd);
        let index = read_index(&dst).unwrap();
        assert_eq!(index.frames.len(), 38);
        assert_eq!(index.duration, summary.duration);
        let keys: Vec<usize> = (0..38).filter(|i| index.frames[*i].sync).collect();
        assert_eq!(keys, [0, 4, 15]);

        // Audio: packets of the source in its order, as long as the video,
        // and each range's sound within half a packet of its picture.
        let a_audio = a.audio.as_ref().unwrap();
        let b_audio = b.audio.as_ref().unwrap();
        assert_eq!(b_audio.track.stsd, a_audio.track.stsd);
        assert_eq!(b_audio.presentation_end, 38_000);
        let packets = source_packets(&src, &dst);
        assert!(packets.windows(2).all(|w| w[0] < w[1]), "{packets:?}");
        assert!((0..1024).contains(&b_audio.media_at_zero));
        let samples = i64::try_from(packets.len()).unwrap() * 1024 - b_audio.media_at_zero;
        assert!((30_400..30_400 + 1024).contains(&samples), "{samples}");
        let spans: Vec<(u64, u64)> = ranges
            .iter()
            .map(|&(first, last)| {
                let ticks = |n: usize| u64::try_from(n).unwrap() * 1_000;
                (ticks(first), ticks(last - first + 1))
            })
            .collect();
        let errors = sync_errors(
            &packets,
            b_audio.media_at_zero,
            a_audio.media_at_zero,
            &spans,
        );
        assert_eq!(errors.len(), 3);
        assert_eq!(errors[0], 0);
        assert!(errors.iter().all(|e| e.abs() <= 512), "{errors:?}");

        // The joined file is one of ours: it can be cut again.
        let again = dir.join("again.mp4");
        let summary = trim(&dst, &again, 4, 30).unwrap();
        check(&dst, &again, 4, 30, summary);
    }
}

#[test]
fn ranges_that_touch_give_the_file_of_one_range() {
    let dir = dir("join-touching");
    let src = clip(&dir, Sound::Included);
    let whole = dir.join("whole.mp4");
    let parts = dir.join("parts.mp4");
    trim(&src, &whole, 4, 59).unwrap();
    trim_ranges(&src, &parts, &[(4, 9), (10, 36), (37, 59)]).unwrap();
    let a = source::open(&whole).unwrap();
    let b = source::open(&parts).unwrap();
    assert_eq!(
        payloads(&parts, &b.video.samples),
        payloads(&whole, &a.video.samples)
    );
    let sound = |s: &Source| {
        let audio = s.audio.as_ref().unwrap();
        (audio.media_at_zero, audio.presentation_end)
    };
    assert_eq!(sound(&b), sound(&a));
    assert_eq!(source_packets(&src, &parts), source_packets(&src, &whole));

    // Without sound there is nothing to join but the pictures.
    let silent = dir.join("silent");
    fs::create_dir_all(&silent).unwrap();
    let src = clip(&silent, Sound::Absent);
    let dst = silent.join("joined.mp4");
    let summary = trim_ranges(&src, &dst, &[(0, 0), (37, 40)]).unwrap();
    assert_eq!(summary.frames, 5);
    assert!(source::open(&dst).unwrap().audio.is_none());
}

#[test]
fn rejects_range_lists_that_are_empty_or_out_of_order() {
    let dir = dir("join-refuse");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("out.mp4");
    let lists: [&[(usize, usize)]; 6] = [
        &[],
        // Overlapping, repeated, backwards.
        &[(0, 10), (10, 20)],
        &[(4, 9), (4, 9)],
        &[(10, 20), (0, 3)],
        // The second range does not start on a key frame, or ends too late.
        &[(0, 3), (5, 9)],
        &[(0, 3), (37, FRAMES)],
    ];
    for ranges in lists {
        let result = trim_ranges(&src, &dst, ranges);
        assert!(
            matches!(result, Err(Error::InvalidRange(_))),
            "{ranges:?}: {result:?}"
        );
        assert!(!dst.exists() && !clip_part_path(&dst).exists());
    }
}

/// The creation and modification times of the movie header of a file.
fn movie_times(path: &Path) -> (u32, u32) {
    let data = fs::read(path).unwrap();
    let at = find(&data, b"mvhd").unwrap();
    let field = |n: usize| u32::from_be_bytes(data[at + n..at + n + 4].try_into().unwrap());
    // Version 0: these tests are not run after the year 2040.
    assert_eq!(field(4), 0);
    (field(8), field(12))
}

#[test]
fn a_copy_keeps_the_time_the_source_was_made() {
    let dir = dir("created");
    let new = clip(&dir, Sound::Included);
    let (made, _) = movie_times(&new);
    // The same clip, made on 2000-01-01.
    let then = 3_029_529_600u32;
    let mut data = fs::read(&new).unwrap();
    let at = find(&data, b"mvhd").unwrap() + 8;
    data[at..at + 4].copy_from_slice(&then.to_be_bytes());
    let src = dir.join("old.mp4");
    fs::write(&src, data).unwrap();
    assert_eq!(source::open(&src).unwrap().created, u64::from(then));

    let trimmed = dir.join("trimmed.mp4");
    trim(&src, &trimmed, 4, 30).unwrap();
    let joined = dir.join("joined.mp4");
    trim_ranges(&src, &joined, &[(0, 3), (37, 59)]).unwrap();
    let encoded = dir.join("encoded.mp4");
    replace(&src, &encoded).unwrap();
    for copy in [&trimmed, &joined, &encoded] {
        let (created, modified) = movie_times(copy);
        assert_eq!(created, then, "{}", copy.display());
        // Written now, which the header also says.
        assert!(modified >= made, "{}", copy.display());
        assert_eq!(source::open(copy).unwrap().created, u64::from(then));
    }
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
        let result = trim_file(&src, &dst, &[range], &mut |p| {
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
    trim_file(&src, &dst, &[range], &mut |p| {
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
        &[VideoSpan {
            start,
            duration,
            timescale: 60_000,
        }],
    )
    .unwrap()
}

/// The same audio cut for several spans: `(start, duration)` of each.
fn cut_spans(media_at_zero: i64, presentation_end: u64, spans: &[(u64, u64)]) -> Option<AudioCut> {
    let spans: Vec<VideoSpan> = spans
        .iter()
        .map(|&(start, duration)| VideoSpan {
            start,
            duration,
            timescale: 60_000,
        })
        .collect();
    cut_audio(
        std::iter::repeat_n(1024u32, 200),
        AudioSource {
            media_at_zero,
            presentation_end,
            rate: 48_000,
        },
        &spans,
    )
    .unwrap()
}

/// For every span: how many samples the sound is away from its picture in
/// the new file, taken in the middle of the span (the packets change within
/// half a packet of a joint, on either side of it). `packets` are the kept
/// packets as indices of the source's, `first_at_zero` the position inside
/// the first one that plays at time zero.
fn sync_errors(
    packets: &[usize],
    first_at_zero: i64,
    media_at_zero: i64,
    spans: &[(u64, u64)],
) -> Vec<i64> {
    let mut start = 0u64;
    let mut errors = Vec::new();
    for &(source_start, duration) in spans {
        // 48 000 samples a second against 60 000 ticks.
        let middle = duration / 2;
        let plays = first_at_zero + i64::try_from((start + middle) * 4 / 5).unwrap();
        let slot = usize::try_from(plays / 1024).unwrap();
        let Some(packet) = packets.get(slot) else {
            break;
        };
        let heard = i64::try_from(*packet).unwrap() * 1024 + plays % 1024;
        let wanted = media_at_zero + i64::try_from((source_start + middle) * 4 / 5).unwrap();
        errors.push(heard - wanted);
        start += duration;
    }
    errors
}

fn packets_of(cut: &AudioCut) -> Vec<usize> {
    cut.runs
        .iter()
        .flat_map(|run| run.first..run.first + run.count)
        .collect()
}

#[test]
fn spans_that_touch_are_cut_like_one() {
    let whole = cut(640, 600_000, 30_000, 120_000).unwrap();
    for split in [1_000, 37_000, 60_000, 119_000] {
        let parts = cut_spans(
            640,
            600_000,
            &[(30_000, split), (30_000 + split, 120_000 - split)],
        );
        assert_eq!(parts.as_ref(), Some(&whole), "split at {split}");
    }
}

#[test]
fn every_joined_span_is_within_half_a_packet_of_its_picture() {
    // Nine spans of odd lengths from odd places, some as short as a few
    // frames: shorter than that, a span has no packet of its own to measure.
    let spans = [
        (7_000, 4_000),
        (19_000, 23_000),
        (61_000, 3_000),
        (65_000, 5_000),
        (90_000, 31_000),
        (140_000, 17_000),
        (158_000, 3_000),
        (170_000, 29_000),
        (201_000, 13_000),
    ];
    let total: u64 = spans.iter().map(|s| s.1).sum();
    for media_at_zero in [0, 640, 1023] {
        let c = cut_spans(media_at_zero, 600_000, &spans).unwrap();
        // One edit: the whole video, from inside the first packet.
        assert_eq!(c.edits.len(), 1);
        assert_eq!(c.edits[0].duration, total);
        let first_at_zero = c.edits[0].media_time;
        assert!((0..1024).contains(&first_at_zero));
        let packets = packets_of(&c);
        assert!(packets.windows(2).all(|w| w[0] < w[1]), "{packets:?}");
        let errors = sync_errors(&packets, first_at_zero, media_at_zero, &spans);
        assert_eq!(errors.len(), spans.len());
        assert_eq!(errors[0], 0);
        assert!(errors.iter().all(|e| e.abs() <= 512), "{errors:?}");
        // The audio covers the video, with no packet that cannot be heard.
        let samples = i64::try_from(packets.len()).unwrap() * 1024 - first_at_zero;
        let needed = i64::try_from(total * 4 / 5).unwrap();
        assert!((needed..needed + 1024).contains(&samples), "{samples}");
    }
}

#[test]
fn audio_that_stops_in_a_later_span_ends_the_track_there() {
    // The source's audio stops 0.25 s into the second span.
    let spans = [(0, 30_000), (60_000, 30_000), (120_000, 30_000)];
    let c = cut_spans(640, 75_000, &spans).unwrap();
    assert_eq!(c.edits.len(), 1);
    assert_eq!(c.edits[0].duration, 45_000);
    let errors = sync_errors(&packets_of(&c), c.edits[0].media_time, 640, &spans[..2]);
    assert!(errors.iter().all(|e| e.abs() <= 512), "{errors:?}");
    // Nothing of the third span, and nothing past the end of the sound.
    let last = *packets_of(&c).last().unwrap();
    assert!(last * 1024 < 640 + 75_000 * 4 / 5, "{last}");

    // Stopped before the second span: only the first has sound.
    let c = cut_spans(640, 45_000, &spans).unwrap();
    assert_eq!(c, cut(640, 45_000, 0, 30_000).unwrap());
}

#[test]
fn audio_that_starts_after_the_first_span_keeps_its_gap() {
    // The sound starts 0.1 s after frame zero of the source; the first span
    // is over by then.
    let spans = [(0, 3_000), (30_000, 30_000)];
    let c = cut_spans(-4_800, 600_000, &spans).unwrap();
    // The second span starts 0.4 s into the sound, in packet 18, and 0.05 s
    // into the new file: that packet starts 1632 samples (2040 ticks) in.
    assert_eq!(packets_of(&c)[0], 18);
    assert_eq!(c.target - c.media_position, -1_632);
    assert_eq!(
        c.edits,
        [
            Edit {
                duration: 2_040,
                media_time: -1
            },
            Edit {
                duration: 30_960,
                media_time: 0
            }
        ]
    );
    let errors = sync_errors(&packets_of(&c), -1_632, -4_800, &spans);
    assert_eq!(errors.get(1), Some(&0), "{errors:?}");
}

#[test]
fn audio_offset_of_the_whole_file_is_the_source_one() {
    let c = cut(640, 60_000, 0, 60_000).unwrap();
    assert_eq!((c.runs[0].first, c.media_position, c.target), (0, 0, 640));
    assert_eq!(
        c.edits,
        [Edit {
            duration: 60_000,
            media_time: 640
        }]
    );
    // 640 + 48 000 samples are needed: 47.5 packets.
    assert_eq!(c.runs[0].count, 48);
}

#[test]
fn audio_offset_follows_a_later_start() {
    // 2 s later: 96 000 samples after the source's 640.
    let c = cut(640, 600_000, 120_000, 60_000).unwrap();
    assert_eq!(c.target, 96_640);
    assert_eq!((c.runs[0].first, c.media_position), (94, 96_256));
    assert_eq!(c.edits[0].media_time, 384);
    assert_eq!(c.edits[0].duration, 60_000);
    // Up to sample 144 640, which falls in packet 141.
    assert_eq!(c.runs[0].count, 48);
}

#[test]
fn audio_offset_on_a_packet_boundary() {
    // Video frame 64 is at 51 200 samples, a multiple of 1024.
    let c = cut(0, 600_000, 64_000, 1_000).unwrap();
    assert_eq!(
        (c.runs[0].first, c.media_position, c.target),
        (50, 51_200, 51_200)
    );
    assert_eq!(c.edits[0].media_time, 0);
    assert_eq!(c.runs[0].count, 1);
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
    assert_eq!((c.runs[0].first, c.runs[0].count), (180, 20));
    assert_eq!(c.edits[0].duration, 25_200);
}

#[test]
fn audio_that_starts_late_keeps_its_gap() {
    // Sound starts 4800 samples (0.1 s, 6000 ticks) after the video.
    let c = cut(-4_800, 60_000, 0, 60_000).unwrap();
    assert_eq!((c.runs[0].first, c.media_position), (0, 0));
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

// ---------------------------------------------------------------------------
// VideoReplacement
// ---------------------------------------------------------------------------

/// Key frames of the new "encode": elsewhere than in the source.
const NEW_KEYS: [usize; 2] = [0, 30];

/// The frame of the new encode for source frame `i`: another size and content.
fn new_frame(i: usize) -> Vec<u8> {
    obu(6, &vec![0xA0 ^ u8::try_from(i).unwrap(); 30 + i * 3])
}

/// The temporal unit an encoder emits for it: a temporal delimiter in front.
fn new_unit(i: usize) -> Vec<u8> {
    let mut unit = obu(2, &[]);
    unit.extend(new_frame(i));
    unit
}

fn new_sync(i: usize) -> SyncPoint {
    if NEW_KEYS.contains(&i) {
        SyncPoint::Yes
    } else {
        SyncPoint::No
    }
}

fn replace(src: &Path, dst: &Path) -> Result<ReplaceSummary, Error> {
    let mut replacement = VideoReplacement::start(src, dst)?;
    for i in 0..replacement.frames() {
        replacement.push(&new_unit(i), new_sync(i))?;
    }
    replacement.finish(&video_config(), &mut go_on)
}

fn leftovers(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".part") || n.ends_with(".tmp"))
        .collect();
    names.sort();
    names
}

#[test]
fn replaced_video_keeps_the_audio_and_the_timing() {
    for kind in ["clip", "recording"] {
        let dir = dir(&format!("replace-{kind}"));
        let src = if kind == "clip" {
            clip(&dir, Sound::Included)
        } else {
            recording(&dir)
        };
        let dst = dir.join("new.mp4");
        let summary = replace(&src, &dst).unwrap();
        assert_eq!(leftovers(&dir), Vec::<String>::new());
        assert_eq!(top_boxes(&dst), ["ftyp", "moov", "mdat"]);
        assert_eq!(summary.frames, FRAMES);
        assert_eq!(summary.bytes, fs::metadata(&dst).unwrap().len());
        assert_eq!(summary.source_bytes, fs::metadata(&src).unwrap().len());

        let a = source::open(&src).unwrap();
        let b = source::open(&dst).unwrap();
        assert_eq!((b.width, b.height), (a.width, a.height));
        assert_eq!(b.video.timescale, a.video.timescale);
        // Video: the new frames without their delimiters, the source's durations.
        let frames: Vec<Vec<u8>> = (0..FRAMES).map(new_frame).collect();
        assert_eq!(payloads(&dst, &b.video.samples), frames);
        let durations = |s: &[SourceSample]| -> Vec<u32> { s.iter().map(|s| s.duration).collect() };
        assert_eq!(durations(&b.video.samples), durations(&a.video.samples));
        let sync: Vec<SyncPoint> = b.video.samples.iter().map(|s| s.sync).collect();
        assert_eq!(sync, (0..FRAMES).map(new_sync).collect::<Vec<_>>());

        // Audio: what a trim of the whole file keeps, byte for byte.
        let whole = dir.join("whole.mp4");
        trim(&src, &whole, 0, FRAMES - 1).unwrap();
        let w = source::open(&whole).unwrap();
        let (wa, ba) = (w.audio.unwrap(), b.audio.unwrap());
        assert_eq!(ba.track.stsd, wa.track.stsd);
        assert_eq!(ba.track.timescale, wa.track.timescale);
        assert_eq!(ba.media_at_zero, wa.media_at_zero);
        assert_eq!(ba.presentation_end, wa.presentation_end);
        assert_eq!(
            payloads(&dst, &ba.track.samples),
            payloads(&whole, &wa.track.samples)
        );
        assert_eq!(durations(&ba.track.samples), durations(&wa.track.samples));

        // The result is a file like any other: it can be indexed and trimmed.
        let index = read_index(&dst).unwrap();
        assert_eq!(index.frames.len(), FRAMES);
        assert_eq!(index.duration, summary.duration);
        assert!(index.has_audio);
        trim(&dst, &dir.join("cut.mp4"), 30, FRAMES - 1).unwrap();
    }
}

#[test]
fn replaced_video_without_sound() {
    let dir = dir("replace-silent");
    let src = clip(&dir, Sound::Absent);
    let dst = dir.join("new.mp4");
    replace(&src, &dst).unwrap();
    let b = source::open(&dst).unwrap();
    assert!(b.audio.is_none());
    assert_eq!(b.video.samples.len(), FRAMES);
}

#[test]
fn a_unit_without_a_frame_lengthens_the_frame_before() {
    let dir = dir("replace-dropped");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("new.mp4");
    let mut replacement = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..replacement.frames() {
        if i == 7 {
            // A temporal delimiter only.
            replacement.push(&obu(2, &[]), SyncPoint::No).unwrap();
        } else {
            replacement.push(&new_unit(i), new_sync(i)).unwrap();
        }
    }
    let summary = replacement.finish(&video_config(), &mut go_on).unwrap();
    assert_eq!(summary.frames, FRAMES - 1);
    let (a, b) = (source::open(&src).unwrap(), source::open(&dst).unwrap());
    assert_eq!(b.video.samples[6].duration, 2_000);
    let total = |s: &Source| -> u64 { s.video.samples.iter().map(|s| u64::from(s.duration)).sum() };
    assert_eq!(total(&b), total(&a));
}

#[test]
fn wrong_frame_counts_are_refused_and_leave_nothing() {
    let dir = dir("replace-count");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("new.mp4");

    let mut short = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..FRAMES - 1 {
        short.push(&new_unit(i), new_sync(i)).unwrap();
    }
    assert_eq!(short.pushed(), FRAMES - 1);
    assert!(matches!(
        short.finish(&video_config(), &mut go_on),
        Err(Error::FrameCount { expected: FRAMES, got }) if got == FRAMES - 1
    ));

    let mut long = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..FRAMES {
        long.push(&new_unit(i), new_sync(i)).unwrap();
    }
    assert!(matches!(
        long.push(&new_unit(0), SyncPoint::No),
        Err(Error::FrameCount { .. })
    ));
    drop(long);

    let mut not_key = VideoReplacement::start(&src, &dst).unwrap();
    assert!(matches!(
        not_key.push(&new_unit(1), SyncPoint::No),
        Err(Error::FirstNotKeyFrame)
    ));
    drop(not_key);

    assert!(!dst.exists());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[test]
fn replace_never_overwrites_and_cancel_cleans_up() {
    let dir = dir("replace-refuse");
    let src = clip(&dir, Sound::Included);
    assert!(matches!(
        VideoReplacement::start(&src, &src),
        Err(Error::Exists(_))
    ));
    assert_eq!(leftovers(&dir), Vec::<String>::new());

    let dst = dir.join("new.mp4");
    let mut replacement = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..FRAMES {
        replacement.push(&new_unit(i), new_sync(i)).unwrap();
    }
    let mut stop = |_: f32| Flow::Stop;
    assert!(matches!(
        replacement.finish(&video_config(), &mut stop),
        Err(Error::Cancelled)
    ));
    assert!(!dst.exists());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    // The source is untouched and still a valid file.
    assert_eq!(read_index(&src).unwrap().frames.len(), FRAMES);
}

// ---------------------------------------------------------------------------
// VideoReplacement with H.264
// ---------------------------------------------------------------------------

const H264_SPS: [u8; 6] = [0x67, 0x64, 0x00, 0x2A, 0xAC, 0x2B];
const H264_PPS: [u8; 3] = [0x68, 0xEE, 0x3C];
const H264_SIZE: H264Video = H264Video {
    width: 1920,
    height: 1080,
    color: ColorInfo::BT709_LIMITED,
};

/// The slice NAL unit of the new H.264 encode for source frame `i`.
fn h264_slice(i: usize) -> Vec<u8> {
    let header = if NEW_KEYS.contains(&i) { 0x65 } else { 0x41 };
    let mut nal = vec![header];
    nal.extend(vec![0xB0 ^ u8::try_from(i).unwrap(); 20 + i * 2]);
    // A NAL unit never ends in a zero byte.
    nal.push(0x80);
    nal
}

/// The access unit an encoder emits for it: Annex B, parameter sets in front
/// of every key frame.
fn h264_unit(i: usize) -> Vec<u8> {
    let mut unit = Vec::new();
    if NEW_KEYS.contains(&i) {
        for set in [&H264_SPS[..], &H264_PPS] {
            unit.extend([0, 0, 0, 1]);
            unit.extend(set);
        }
    }
    unit.extend([0, 0, 0, 1]);
    unit.extend(h264_slice(i));
    unit
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn an_h264_replacement_is_an_avc1_file_of_its_own_size() {
    let dir = dir("replace-h264");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("x.mp4");
    let mut replacement = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..replacement.frames() {
        if i == 7 {
            replacement.skip().unwrap();
        } else {
            replacement.push_h264(&h264_unit(i), new_sync(i)).unwrap();
        }
    }
    assert_eq!(replacement.pushed(), FRAMES);
    let summary = replacement.finish_h264(&H264_SIZE, &mut go_on).unwrap();
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    assert_eq!(top_boxes(&dst), ["ftyp", "moov", "mdat"]);
    // The skipped frame left no sample; the whole duration is the source's.
    assert_eq!(summary.frames, FRAMES - 1);
    assert_eq!(summary.duration, read_index(&src).unwrap().duration);
    let bytes = fs::read(&dst).unwrap();
    assert_eq!(summary.bytes, len64(bytes.len()));

    // An H.264 brand, an avc1 entry of the new size with the parameter sets.
    assert_eq!(&bytes[4..8], b"ftyp");
    assert_eq!(&bytes[16..32], b"isomiso2avc1mp41");
    let entry = find(&bytes, b"avc1\0\0\0\0\0\0\0\x01").unwrap();
    assert_eq!(&bytes[entry + 28..entry + 32], [0x07, 0x80, 0x04, 0x38]);
    let record = [
        &[1u8, 0x64, 0x00, 0x2A, 0xFF, 0xE1, 0, 6][..],
        &H264_SPS,
        &[1, 0, 3],
        &H264_PPS,
        &[0xFD, 0xF8, 0xF8, 0],
    ]
    .concat();
    let avcc = find(&bytes, b"avcC").unwrap();
    assert_eq!(&bytes[avcc + 4..avcc + 4 + record.len()], record);
    assert!(find(&bytes, b"av01").is_none());

    // Samples: each slice behind its length, no parameter sets, in order.
    let mut at = find(&bytes, b"mdat").unwrap();
    for i in [0usize, 1, 30] {
        let slice = h264_slice(i);
        let sample = [
            &u32::try_from(slice.len()).unwrap().to_be_bytes()[..],
            &slice,
        ]
        .concat();
        at += find(&bytes[at..], &sample).unwrap();
    }
    assert_eq!(find(&bytes[at..], &H264_SPS), None);

    // The sound is the source's, byte for byte.
    let a = source::open(&src).unwrap();
    let first_audio = payloads(&src, &a.audio.unwrap().track.samples).swap_remove(3);
    assert!(find(&bytes, &first_audio).is_some());

    // An end product: this crate does not read it back.
    assert!(matches!(read_index(&dst), Err(Error::Unsupported(_))));
}

#[test]
fn h264_and_av1_frames_do_not_mix_and_the_first_frame_needs_its_parameter_sets() {
    let dir = dir("replace-h264-refuse");
    let src = clip(&dir, Sound::Included);
    let dst = dir.join("x.mp4");

    let mut h264 = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..FRAMES {
        h264.push_h264(&h264_unit(i), new_sync(i)).unwrap();
    }
    assert!(matches!(
        h264.push_h264(&h264_unit(1), SyncPoint::No),
        Err(Error::FrameCount { .. })
    ));
    assert!(matches!(
        h264.finish(&video_config(), &mut go_on),
        Err(Error::InvalidConfig(_))
    ));

    let mut av1 = VideoReplacement::start(&src, &dst).unwrap();
    for i in 0..FRAMES {
        av1.push(&new_unit(i), new_sync(i)).unwrap();
    }
    assert!(matches!(
        av1.finish_h264(&H264_SIZE, &mut go_on),
        Err(Error::InvalidConfig(_))
    ));

    let mut bare = VideoReplacement::start(&src, &dst).unwrap();
    assert!(matches!(bare.skip(), Err(Error::FirstNotKeyFrame)));
    assert!(matches!(
        bare.push_h264(&h264_unit(1), SyncPoint::No),
        Err(Error::FirstNotKeyFrame)
    ));
    // A key frame without SPS and PPS cannot describe the stream.
    let slice_only = [&[0u8, 0, 0, 1][..], &h264_slice(0)].concat();
    assert!(matches!(
        bare.push_h264(&slice_only, SyncPoint::Yes),
        Err(Error::H264(_))
    ));
    assert_eq!(bare.pushed(), 0);
    drop(bare);

    let mut short = VideoReplacement::start(&src, &dst).unwrap();
    short.push_h264(&h264_unit(0), SyncPoint::Yes).unwrap();
    assert!(matches!(
        short.finish_h264(&H264_SIZE, &mut go_on),
        Err(Error::FrameCount {
            expected: FRAMES,
            got: 1
        })
    ));

    assert!(!dst.exists());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}
