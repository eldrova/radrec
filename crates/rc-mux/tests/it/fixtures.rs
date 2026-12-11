//! Test streams: encoded with ffmpeg once, cached under `out\rc-mux\fixtures`,
//! and parsed into `Packet`s the way the encoder and audio crates will
//! deliver them.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use rc_core::{
    AudioCodec, AudioTrackConfig, ColorInfo, Packet, SyncPoint, Track, VideoCodec, VideoTrackConfig,
};

use crate::common::{ffmpeg, out_dir};

#[derive(Debug, Clone)]
pub struct Stream {
    pub video: VideoTrackConfig,
    pub video_packets: Vec<Packet>,
    pub audio: AudioTrackConfig,
    pub audio_packets: Vec<Packet>,
}

impl Stream {
    /// Packets in the order the pipeline delivers them: after video frame
    /// `n`, the audio packets carrying sound up to the end of that frame
    /// (audio `pts` run `encoder_delay` ahead of the sound).
    pub fn interleaved(&self) -> Vec<Packet> {
        let mut out = Vec::new();
        let mut a = self.audio_packets.iter().peekable();
        let delay = i64::from(self.audio.encoder_delay);
        for v in &self.video_packets {
            out.push(v.clone());
            let end = rc_core::rescale(v.end_pts(), self.video.timescale, 48_000).unwrap() + delay;
            while let Some(p) = a.next_if(|p| p.pts < end) {
                out.push(p.clone());
            }
        }
        out.extend(a.cloned());
        out
    }
}

// ---- Alignment stream ----------------------------------------------------

pub const ALIGN_W: usize = 256;
pub const ALIGN_H: usize = 144;
pub const ALIGN_FRAMES: usize = 1200;
/// Frames on which the right half of the picture flashes white while a
/// 1 kHz beep starts at exactly the same instant.
pub const FLASH_FRAMES: [usize; 14] = [
    37, 131, 200, 250, 333, 461, 587, 650, 777, 905, 1001, 1100, 1150, 1170,
];
pub const SAMPLES_PER_FRAME: usize = 800; // 48 000 / 60

/// Left-half luma that encodes `frame % 50` (for checking seeks).
pub fn frame_tag_luma(frame: usize) -> u8 {
    u8::try_from(40 + 3 * (frame % 50)).unwrap()
}

/// Serialises fixture generation between tests running in parallel.
static GENERATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 20 s at 60 fps (256x144, libaom, key frame every 90 frames) and AAC.
pub fn alignment_stream() -> Stream {
    let _guard = GENERATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = out_dir("fixtures");
    let obu = dir.join("align_v2.obu");
    let aac = dir.join("align_v2.aac");
    if !obu.exists() || !aac.exists() {
        let yuv = dir.join("align.yuv");
        let pcm = dir.join("align.pcm");
        write_alignment_raw(&yuv, &pcm);
        ffmpeg(&[
            "-y",
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
            "256x144",
            "-r",
            "60",
            "-i",
            yuv.to_str().unwrap(),
            "-c:v",
            "libaom-av1",
            "-usage",
            "realtime",
            "-cpu-used",
            "8",
            "-g",
            "90",
            "-crf",
            "20",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
            "-color_range",
            "tv",
            "-f",
            "obu",
            obu.to_str().unwrap(),
        ]);
        ffmpeg(&[
            "-y",
            "-v",
            "error",
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            pcm.to_str().unwrap(),
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-f",
            "adts",
            aac.to_str().unwrap(),
        ]);
        let _ = std::fs::remove_file(yuv);
        let _ = std::fs::remove_file(pcm);
    }
    load(&obu, &aac, 256, 144)
}

fn write_alignment_raw(yuv: &Path, pcm: &Path) {
    let mut v = std::io::BufWriter::new(std::fs::File::create(yuv).unwrap());
    let mut frame = vec![0u8; ALIGN_W * ALIGN_H * 3 / 2];
    for n in 0..ALIGN_FRAMES {
        let flash = FLASH_FRAMES.contains(&n);
        let (y, uv) = frame.split_at_mut(ALIGN_W * ALIGN_H);
        for row in y.as_chunks_mut::<ALIGN_W>().0 {
            let (left, right) = row.split_at_mut(ALIGN_W / 2);
            left.fill(frame_tag_luma(n));
            right.fill(if flash { 235 } else { 16 });
        }
        uv.fill(128);
        v.write_all(&frame).unwrap();
    }
    v.flush().unwrap();

    let total = ALIGN_FRAMES * SAMPLES_PER_FRAME + 48_000;
    let mut samples = vec![0i16; total];
    for f in FLASH_FRAMES {
        let start = f * SAMPLES_PER_FRAME;
        for (i, s) in samples[start..start + 2400].iter_mut().enumerate() {
            let t = f64::from(u32::try_from(i).unwrap()) / 48_000.0;
            let v = (t * 1000.0 * std::f64::consts::TAU).sin() * 16_000.0;
            *s = v.round().clamp(-32_000.0, 32_000.0) as i16;
        }
    }
    let mut a = std::io::BufWriter::new(std::fs::File::create(pcm).unwrap());
    for s in samples {
        a.write_all(&s.to_le_bytes()).unwrap();
        a.write_all(&s.to_le_bytes()).unwrap();
    }
    a.flush().unwrap();
}

// ---- Realistic stream ----------------------------------------------------

/// 6 s of 2560x1440 at 60 fps with moving content, key frame every 120
/// frames, plus a stereo tone. Encoded with the AMD hardware encoder
/// (`av1_amf`, the encoder this app uses) when available, else SVT-AV1.
pub fn realistic_stream() -> (Stream, &'static str) {
    let _guard = GENERATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = out_dir("fixtures");
    let aac = dir.join("real_v1.aac");
    if !aac.exists() {
        ffmpeg(&[
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=7",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-f",
            "adts",
            aac.to_str().unwrap(),
        ]);
    }
    let amf = dir.join("real_amf_v1.obu");
    let svt = dir.join("real_svt_v1.obu");
    if !amf.exists() && !svt.exists() {
        let src = "testsrc2=size=2560x1440:rate=60:duration=6";
        let amf_ok = crate::common::run(
            "ffmpeg",
            &[
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                src,
                "-pix_fmt",
                "nv12",
                "-c:v",
                "av1_amf",
                "-usage",
                "transcoding",
                "-quality",
                "quality",
                "-rc",
                "cbr",
                "-b:v",
                "40M",
                "-g",
                "120",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-color_range",
                "tv",
                "-f",
                "obu",
                amf.to_str().unwrap(),
            ],
        )
        .status
        .success();
        if !amf_ok {
            let _ = std::fs::remove_file(&amf);
            ffmpeg(&[
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                src,
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
                "-g",
                "120",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-color_range",
                "tv",
                "-f",
                "obu",
                svt.to_str().unwrap(),
            ]);
        }
    }
    if amf.exists() {
        (load(&amf, &aac, 2560, 1440), "av1_amf")
    } else {
        (load(&svt, &aac, 2560, 1440), "libsvtav1")
    }
}

// ---- Parsing ---------------------------------------------------------------

/// `(obu_type, start, end, has_size_field)` for each OBU (test-side walker,
/// independent of the crate's).
pub fn obus(data: &[u8]) -> Vec<(u8, usize, usize, bool)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let h = data[pos];
        let ext = (h >> 2) & 1 == 1;
        let has_size = (h >> 1) & 1 == 1;
        let mut q = pos + 1 + usize::from(ext);
        let size = if has_size {
            let mut v = 0usize;
            let mut shift = 0;
            loop {
                let b = data[q];
                q += 1;
                v |= usize::from(b & 0x7F) << shift;
                shift += 7;
                if b & 0x80 == 0 {
                    break;
                }
            }
            v
        } else {
            data.len() - q
        };
        out.push(((h >> 3) & 0xF, pos, q + size, has_size));
        pos = q + size;
    }
    out
}

/// The sample bytes the muxer must store: the TU without temporal
/// delimiters, every OBU with a size field.
pub fn normalized_sample(tu: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (t, start, end, has_size) in obus(tu) {
        if t == 2 {
            continue;
        }
        if has_size {
            out.extend_from_slice(&tu[start..end]);
        } else {
            let h = tu[start];
            let hl = 1 + usize::from((h >> 2) & 1);
            out.push(h | 2);
            out.extend_from_slice(&tu[start + 1..start + hl]);
            let mut len = end - start - hl;
            loop {
                let b = u8::try_from(len & 0x7F).unwrap();
                len >>= 7;
                if len == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
            out.extend_from_slice(&tu[start + hl..end]);
        }
    }
    out
}

fn is_key_frame(tu: &[u8]) -> bool {
    let list = obus(tu);
    let has_seq = list.iter().any(|o| o.0 == 1);
    let Some(&(_, start, end, has_size)) = list.iter().find(|o| o.0 == 3 || o.0 == 6) else {
        return false;
    };
    // Skip header (+ extension) and size field to the frame header.
    let h = tu[start];
    let mut q = start + 1 + usize::from((h >> 2) & 1);
    if has_size {
        while tu[q] & 0x80 != 0 {
            q += 1;
        }
        q += 1;
    }
    assert!(q < end);
    let b = tu[q];
    let show_existing = b >> 7;
    let frame_type = (b >> 5) & 3;
    let show_frame = (b >> 4) & 1;
    has_seq && show_existing == 0 && frame_type == 0 && show_frame == 1
}

fn load(obu_path: &Path, aac_path: &Path, width: u32, height: u32) -> Stream {
    let data = std::fs::read(obu_path).unwrap();
    let mut tus: Vec<Vec<u8>> = Vec::new();
    let mut seq: Option<Vec<u8>> = None;
    for (t, start, end, _) in obus(&data) {
        if t == 2 || tus.is_empty() {
            tus.push(Vec::new());
        }
        if t == 1 && seq.is_none() {
            seq = Some(data[start..end].to_vec());
        }
        tus.last_mut().unwrap().extend_from_slice(&data[start..end]);
    }
    let video_packets: Vec<Packet> = tus
        .iter()
        .enumerate()
        .map(|(i, tu)| {
            let pts = i64::try_from(i).unwrap() * 1000;
            Packet {
                track: Track::Video,
                pts,
                dts: pts,
                duration: 1000,
                sync: if is_key_frame(tu) {
                    SyncPoint::Yes
                } else {
                    SyncPoint::No
                },
                data: Arc::from(tu.as_slice()),
            }
        })
        .collect();
    let video = VideoTrackConfig {
        width,
        height,
        timescale: VideoTrackConfig::TIMESCALE_60FPS,
        frame_duration: VideoTrackConfig::FRAME_DURATION_60FPS,
        codec: VideoCodec::Av1 {
            sequence_header: Arc::from(seq.unwrap().as_slice()),
        },
        color: ColorInfo::BT709_LIMITED,
    };

    let adts = std::fs::read(aac_path).unwrap();
    let mut audio_packets = Vec::new();
    let mut asc = None;
    let mut pos = 0;
    while pos + 7 <= adts.len() {
        let h = &adts[pos..pos + 7];
        assert_eq!((h[0], h[1] & 0xF0), (0xFF, 0xF0), "ADTS sync");
        let protection_absent = h[1] & 1 == 1;
        let object = ((h[2] >> 6) & 3) + 1;
        let sf = (h[2] >> 2) & 0xF;
        let ch = ((h[2] & 1) << 2) | (h[3] >> 6);
        let len = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
        let hl = if protection_absent { 7 } else { 9 };
        asc.get_or_insert([(object << 3) | (sf >> 1), ((sf & 1) << 7) | (ch << 3)]);
        let k = i64::try_from(audio_packets.len()).unwrap();
        audio_packets.push(Packet {
            track: Track::Audio,
            pts: k * 1024,
            dts: k * 1024,
            duration: 1024,
            sync: SyncPoint::Yes,
            data: Arc::from(&adts[pos + hl..pos + len]),
        });
        pos += len;
    }
    let audio = AudioTrackConfig {
        sample_rate: 48_000,
        channels: 2,
        samples_per_frame: 1024,
        // ffmpeg's AAC encoder primes with 1024 samples.
        encoder_delay: 1024,
        bitrate: 160_000,
        codec: AudioCodec::AacLc {
            audio_specific_config: Arc::from(&asc.unwrap()[..]),
        },
    };
    Stream {
        video,
        video_packets,
        audio,
        audio_packets,
    }
}
