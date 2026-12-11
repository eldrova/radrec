//! Audio/video alignment as two different readers see it: ffmpeg, which
//! honours edit lists, and Media Foundation, which ignores them in
//! non-fragmented files.

use std::path::{Path, PathBuf};

use rc_core::Packet;
use rc_mux::{ClipAudio, ClipSummary, RecordingOptions, RecordingWriter, write_clip_file};

use crate::align::halves;
use crate::common::{
    decode_errors, decode_luma, ffmpeg, ffprobe_warnings, get, getf, out_dir, probe, require_ffmpeg,
};
use crate::fixtures::{
    ALIGN_H, ALIGN_W, FLASH_FRAMES, SAMPLES_PER_FRAME, Stream, alignment_stream,
};
use crate::mf;

/// The alignment stream as the real audio stage delivers it: timestamps
/// already compensated for the encoder's priming, `encoder_delay == 0`.
pub fn zero_delay(stream: &Stream) -> Stream {
    let mut s = stream.clone();
    let delay = i64::from(s.audio.encoder_delay);
    s.audio.encoder_delay = 0;
    for p in &mut s.audio_packets {
        p.pts -= delay;
        p.dts -= delay;
    }
    s
}

/// A fresh file path under `out\rc-mux\<sub>` (an old file is removed).
pub fn fresh(sub: &str, name: &str) -> PathBuf {
    let path = out_dir(sub).join(name);
    let _ = std::fs::remove_file(&path);
    path
}

/// Decodes the audio with ffmpeg onto the presentation timeline: sample 0 of
/// the result is presentation time zero, whatever the track's start time.
pub fn ffmpeg_pcm_on_timeline(path: &Path) -> Vec<i16> {
    let out = ffmpeg(&[
        "-v",
        "error",
        "-i",
        path.to_str().unwrap(),
        "-vn",
        "-af",
        "aresample=async=1:first_pts=0",
        "-ac",
        "1",
        "-ar",
        "48000",
        "-f",
        "s16le",
        "-",
    ]);
    out.stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// First sample in `from..to` louder than a quarter of the beep amplitude.
fn onset_in(pcm: &[i16], from: i64, to: i64) -> Option<i64> {
    let from = usize::try_from(from.max(0)).unwrap();
    let to = usize::try_from(to.max(0)).unwrap().min(pcm.len());
    (from..to)
        .find(|i| pcm[*i].unsigned_abs() > 4_000)
        .map(|i| i64::try_from(i).unwrap())
}

#[derive(Debug, Default)]
pub struct Sync {
    /// Stream frame numbers of the flashes in the file.
    pub flashes: Vec<usize>,
    /// Beep onset minus flash time in samples (48 kHz), per flash, as ffmpeg
    /// plays the file. `None`: no beep within 50 ms of the flash.
    pub ffmpeg: Vec<Option<i64>>,
    /// The same as Media Foundation plays it.
    pub mf: Vec<Option<i64>>,
    /// Media Foundation: `(duration, video end, audio first ts, audio end)`
    /// in seconds.
    pub mf_times: (f64, f64, f64, f64),
}

impl Sync {
    pub fn ms(v: &[Option<i64>]) -> Vec<Option<f64>> {
        v.iter()
            .map(|o| o.map(|s| (s as f64 / 48.0 * 100.0).round() / 100.0))
            .collect()
    }
}

/// Measures beep onset against flash time in both readers. The file was cut
/// from the alignment stream starting at stream frame `first_frame`.
pub fn measure_sync(path: &Path, first_frame: usize) -> Sync {
    let frames = decode_luma(path, &[], ALIGN_W, ALIGN_H);
    let ff_pcm = ffmpeg_pcm_on_timeline(path);
    let mf_file = mf::read(path).unwrap();
    assert!(mf_file.clean(), "{mf_file:?}");
    let mf_pcm = mf::decode_audio(path).unwrap();
    let mf_left = mf_pcm.left();
    let mf_video = mf_file.video();
    assert_eq!(mf_video.timestamps.len(), frames.len(), "frame count");

    let mut sync = Sync::default();
    for (j, f) in frames.iter().enumerate() {
        if halves(f).1 <= 128.0 {
            continue;
        }
        let stream_frame = first_frame + j;
        assert!(FLASH_FRAMES.contains(&stream_frame), "flash {stream_frame}");
        sync.flashes.push(stream_frame);
        // ffmpeg: frame j is presented at j / 60 s.
        let expected = i64::try_from(j * SAMPLES_PER_FRAME).unwrap();
        sync.ffmpeg
            .push(onset_in(&ff_pcm, expected - 2400, expected + 2400).map(|at| at - expected));
        // Media Foundation: its own timestamp for that video sample, and the
        // decoded audio placed at the timestamp of its first sample.
        let flash = (mf_video.timestamps[j] as f64 * 48_000.0 / mf::HNS).round() as i64;
        let base = mf_pcm.first_sample();
        sync.mf.push(
            onset_in(&mf_left, flash - base - 2400, flash - base + 2400)
                .map(|at| at + base - flash),
        );
    }
    let audio = mf_file.audio().unwrap();
    sync.mf_times = (
        mf_file.duration.unwrap_or(-1.0),
        mf_video.end_s(),
        audio.first() as f64 / mf::HNS,
        audio.end_s(),
    );
    sync
}

/// What both readers make of a file.
#[derive(Debug)]
pub struct Readers {
    /// ffprobe: frames decoded, and the durations it reports in seconds.
    pub ff_frames: usize,
    pub ff_video: f64,
    pub ff_audio: Option<f64>,
    pub ff_format: f64,
    /// Media Foundation: video samples read and `MF_PD_DURATION`.
    pub mf_frames: usize,
    pub mf_duration: f64,
    pub mf_video_end: f64,
    /// Media Foundation: time of the first audio sample and end of the last.
    pub mf_audio: Option<(f64, f64)>,
}

/// Opens `path` with ffprobe/ffmpeg and with the Media Foundation source
/// reader and asserts that both read it to the end without a complaint:
/// no ffprobe warning, no decode error, no failed `ReadSample`.
pub fn read_both(path: &Path) -> Readers {
    assert_eq!(ffprobe_warnings(path), "", "{}", path.display());
    assert_eq!(decode_errors(path, &[]), "", "{}", path.display());
    let pr = probe(path);
    let v = pr.stream("video");
    let audio = pr
        .streams
        .iter()
        .find(|s| s.get("codec_type").map(String::as_str) == Some("audio"));
    let m = mf::read(path).unwrap_or_else(|e| unreachable!("Media Foundation: {e}"));
    assert!(m.clean(), "{}: {m:?}", path.display());
    Readers {
        ff_frames: get(v, "nb_read_frames").parse().unwrap(),
        ff_video: getf(v, "duration"),
        ff_audio: audio.map(|a| getf(a, "duration")),
        ff_format: getf(&pr.format, "duration"),
        mf_frames: m.video().timestamps.len(),
        mf_duration: m.duration.unwrap_or(-1.0),
        mf_video_end: m.video().end_s(),
        mf_audio: m.audio().map(|a| (a.first() as f64 / mf::HNS, a.end_s())),
    }
}

impl Readers {
    /// Asserts that both readers see `frames` video frames lasting
    /// `seconds` and that this is the duration of the file.
    pub fn assert_video(&self, frames: usize, seconds: f64) {
        assert_eq!(self.ff_frames, frames, "{self:?}");
        assert_eq!(self.mf_frames, frames, "{self:?}");
        assert!((self.ff_video - seconds).abs() < 1e-6, "{self:?}");
        assert!((self.ff_format - seconds).abs() < 2e-3, "{self:?}");
        assert!((self.mf_duration - seconds).abs() < 1e-3, "{self:?}");
        assert!((self.mf_video_end - seconds).abs() < 1e-3, "{self:?}");
        if let Some((first, _)) = self.mf_audio {
            assert!(first.abs() < 1e-4, "{self:?}");
        }
    }

    /// Asserts that both readers see `frames` video frames lasting
    /// `seconds`, and audio (if any) that starts at zero and ends with the
    /// video: within a millisecond in ffmpeg, which applies the edit list,
    /// and within two audio frames after it in Media Foundation, which plays
    /// whole packets.
    pub fn assert_complete(&self, frames: usize, seconds: f64) {
        self.assert_video(frames, seconds);
        if let Some(audio) = self.ff_audio {
            assert!((audio - seconds).abs() < 1e-3, "{self:?}");
        }
        if let Some((first, end)) = self.mf_audio {
            assert!(first.abs() < 1e-4, "{self:?}");
            assert!(
                end > seconds - 1e-3 && end < seconds + 2.0 * 1024.0 / 48_000.0 + 1e-3,
                "{self:?}"
            );
        }
    }
}

/// Audio of `stream` as it reaches a writer when the audio stage only
/// starts at sample `from` and drops everything in `hole` (sample ranges).
fn audio_with_gaps(stream: &Stream, from: i64, hole: Option<(i64, i64)>) -> Vec<Packet> {
    stream
        .audio_packets
        .iter()
        .filter(|p| p.pts >= from && hole.is_none_or(|(a, b)| p.pts < a || p.pts >= b))
        .cloned()
        .collect()
}

fn write_clip_from(
    stream: &Stream,
    name: &str,
    frames: (usize, usize),
    audio: &[Packet],
) -> (PathBuf, ClipSummary) {
    let path = fresh("players", name);
    let summary = write_clip_file(
        &path,
        &stream.video,
        &stream.video_packets[frames.0..frames.1],
        Some(ClipAudio {
            config: &stream.audio,
            packets: audio,
        }),
    )
    .unwrap();
    (path, summary)
}

/// Records frames `frames.0..frames.1`; returns the path and the number of
/// silent frames stored.
fn record_from(
    stream: &Stream,
    name: &str,
    frames: (usize, usize),
    audio: &[Packet],
) -> (PathBuf, u64) {
    let path = fresh("players", name);
    let writer = RecordingWriter::create(
        &path,
        stream.video.clone(),
        Some(stream.audio.clone()),
        RecordingOptions::default(),
    )
    .unwrap();
    let mut audio = audio.iter().peekable();
    for v in &stream.video_packets[frames.0..frames.1] {
        writer.push(v.clone()).unwrap();
        let end = (v.pts / 1000 + 1) * 800;
        while let Some(p) = audio.next_if(|p| p.pts < end) {
            writer.push(p.clone()).unwrap();
        }
    }
    let summary = writer.finish().unwrap();
    assert_eq!(summary.end, rc_mux::RecordingEnd::Finished);
    (path, summary.silent_audio_frames)
}

/// Every case in both readers, with the application's audio convention
/// (`encoder_delay == 0`): continuous audio, audio that starts 2.5 s after
/// the video, and audio with half a second missing in the middle.
///
/// ffmpeg honours the edit list and must be sample-accurate. Media
/// Foundation ignores it and plays the audio media from its first sample,
/// so its audio is late by the part of the first packet that lies before
/// the first video frame: at least zero, less than one audio frame.
#[test]
fn alignment_in_both_readers() {
    require_ffmpeg!();
    let stream = zero_delay(&alignment_stream());
    // Key frames every 90 frames; 270 is one.
    assert!(stream.video_packets[270].is_sync());
    let all = audio_with_gaps(&stream, i64::MIN, None);
    // Audio only exists from 7.0 s: 2.5 s after a start at frame 270.
    let late = audio_with_gaps(&stream, 420 * 800, None);
    // 9.0 s to 9.5 s is missing (not a whole number of frames).
    let holed = audio_with_gaps(&stream, i64::MIN, Some((540 * 800, 570 * 800)));

    let clip = |name: &str, from: usize, to: usize, audio: &[Packet]| {
        let (path, summary) = write_clip_from(&stream, name, (from, to), audio);
        (path, u64::try_from(summary.silent_audio_frames).unwrap())
    };
    let cases = [
        ("clip", clip("clip_270.mp4", 270, 1100, &all), 270, 0),
        ("clip", clip("clip_90.mp4", 90, 1000, &all), 90, 0),
        ("clip", clip("clip_0.mp4", 0, 600, &all), 0, 0),
        ("clip", clip("clip_540.mp4", 540, 1199, &all), 540, 0),
        (
            "clip, audio starts 2.5 s late",
            clip("clip_late.mp4", 270, 1100, &late),
            270,
            420,
        ),
        (
            "clip, 0.5 s of audio missing",
            clip("clip_hole.mp4", 270, 1100, &holed),
            270,
            0,
        ),
        (
            "recording",
            record_from(&stream, "rec_270.mp4", (270, 1100), &all),
            270,
            0,
        ),
        (
            "recording",
            record_from(&stream, "rec_180.mp4", (180, 1000), &all),
            180,
            0,
        ),
        (
            "recording, audio starts 2.5 s late",
            record_from(&stream, "rec_late.mp4", (270, 1100), &late),
            270,
            420,
        ),
        (
            "recording, 0.5 s of audio missing",
            record_from(&stream, "rec_hole.mp4", (270, 1100), &holed),
            270,
            0,
        ),
    ];

    let mut worst_ff = 0i64;
    let mut mf_range = (i64::MAX, i64::MIN);
    for (label, (path, silent), first, audible_from) in cases {
        let s = measure_sync(&path, first);
        println!(
            "{label} from frame {first} ({}), {silent} silent frames:\n  flashes {:?}\n  \
             ffmpeg offsets ms {:?}\n  MF offsets ms     {:?}\n  MF duration {:.4} s, video end \
             {:.4} s, audio first {:.4} s, audio end {:.4} s",
            path.file_name().unwrap().to_string_lossy(),
            s.flashes,
            Sync::ms(&s.ffmpeg),
            Sync::ms(&s.mf),
            s.mf_times.0,
            s.mf_times.1,
            s.mf_times.2,
            s.mf_times.3,
        );
        // Lead-in silence: from the first frame to the first packet that
        // starts at or after 7.0 s, 118.06 frames, in whole frames. A hole
        // of 0.5 s is 23.4.
        let expect_silent = if label.contains("late") {
            119..=119
        } else if label.contains("missing") {
            23..=24
        } else {
            0..=0
        };
        assert!(
            expect_silent.contains(&silent),
            "{label}: {silent} silent frames"
        );
        assert!(
            s.mf_times.2.abs() < 1e-4,
            "{label}: MF audio starts at {}",
            s.mf_times.2
        );
        // After a filled hole the audio is on a new packet grid, up to half
        // a frame from where it was.
        let after_hole = if label.contains("missing") { 512 } else { 0 };
        for ((flash, ff), m) in s.flashes.iter().zip(&s.ffmpeg).zip(&s.mf) {
            if *flash < audible_from {
                assert!(
                    ff.is_none() && m.is_none(),
                    "{label}: a beep before the audio starts"
                );
                continue;
            }
            // The beep that started inside the hole is gone.
            if after_hole > 0 && (540..570).contains(flash) {
                continue;
            }
            let slack = if *flash >= 570 { after_hole } else { 0 };
            let ff =
                ff.unwrap_or_else(|| unreachable!("{label}: no beep at flash {flash} (ffmpeg)"));
            let m = m.unwrap_or_else(|| unreachable!("{label}: no beep at flash {flash} (MF)"));
            assert!(
                (-48 - slack..=48 + slack).contains(&ff),
                "{label}: ffmpeg offset {ff} samples at flash {flash}"
            );
            assert!(
                (-48 - slack..=1023 + 48 + slack).contains(&m),
                "{label}: Media Foundation offset {m} samples at flash {flash}"
            );
            if slack == 0 {
                worst_ff = worst_ff.max(ff.abs());
                mf_range = (mf_range.0.min(m), mf_range.1.max(m));
            }
        }
    }
    println!(
        "worst ffmpeg |offset| {:.2} ms; Media Foundation offsets from {:.2} to {:.2} ms",
        worst_ff as f64 / 48.0,
        mf_range.0 as f64 / 48.0,
        mf_range.1 as f64 / 48.0
    );
}

/// The frames stored where audio is missing decode to digital silence in
/// both readers, and the decoders carry on cleanly into the real audio.
#[test]
fn silent_frames_decode_to_silence_in_both_readers() {
    require_ffmpeg!();
    let stream = zero_delay(&alignment_stream());
    let late = audio_with_gaps(&stream, 420 * 800, None);
    let (clip, summary) = write_clip_from(&stream, "silence_clip.mp4", (270, 1100), &late);
    assert_eq!(summary.silent_audio_frames, 119);
    let (recording, silent) = record_from(&stream, "silence_rec.mp4", (270, 1100), &late);
    assert_eq!(silent, 119);
    for path in [clip, recording] {
        read_both(&path).assert_complete(830, 830.0 / 60.0);
        // The first 2.4 s are silent frames only (the real audio starts at
        // 2.5 s, and its first frame fades in a little before that).
        let n = 48_000 * 24 / 10;
        let ff = ffmpeg_pcm_on_timeline(&path);
        let ff_peak = ff[..n].iter().map(|s| s.unsigned_abs()).max().unwrap();
        let mf_pcm = mf::decode_audio(&path).unwrap();
        assert_eq!((mf_pcm.sample_rate, mf_pcm.channels), (48_000, 2));
        assert_eq!(mf_pcm.first_sample(), 0);
        let mf_peak = mf_pcm.samples[..2 * n]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        // And the rest is not silent: the beeps are there.
        let ff_loud = ff[n..].iter().any(|s| s.unsigned_abs() > 8_000);
        let mf_loud = mf_pcm.samples[2 * n..]
            .iter()
            .any(|s| s.unsigned_abs() > 8_000);
        println!(
            "{}: peak of the silent 2.4 s: ffmpeg {ff_peak}, Media Foundation {mf_peak}",
            path.file_name().unwrap().to_string_lossy()
        );
        assert_eq!((ff_peak, mf_peak), (0, 0));
        assert!(ff_loud && mf_loud);
    }
}
