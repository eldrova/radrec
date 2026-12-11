//! The real encoder's output: a dump of the AMD hardware encoder with two
//! B-frames (`out\final_forced.ivf`, 420 frames of 2560x1440, key frames at
//! irregular places, packets in presentation order), paired with AAC
//! packets, delivered in the order and with the lag the pipeline has.
//!
//! Tests that need the dump skip themselves when it is not there.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use rc_core::{
    AudioCodec, AudioTrackConfig, ColorInfo, Packet, SyncPoint, Track, VideoCodec, VideoTrackConfig,
};

use crate::fixtures::{obus, realistic_stream};

#[derive(Debug)]
pub struct Source {
    /// Temporal units and whether each is a key frame.
    pub tus: Vec<(Arc<[u8]>, bool)>,
    pub seq: Arc<[u8]>,
    pub aac: Vec<Arc<[u8]>>,
    pub asc: Arc<[u8]>,
}

/// The dump, or `None` if `out\final_forced.ivf` does not exist.
pub fn source() -> Option<&'static Source> {
    static SOURCE: OnceLock<Option<Source>> = OnceLock::new();
    SOURCE.get_or_init(load).as_ref()
}

/// Returns early from a test when the encoder dump is not there.
macro_rules! require_real {
    () => {{
        $crate::common::require_ffmpeg!();
        match $crate::real::source() {
            Some(source) => source,
            None => {
                eprintln!("out\\final_forced.ivf not found; skipping");
                return;
            }
        }
    }};
}
pub(crate) use require_real;

fn load() -> Option<Source> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("out")
        .join("final_forced.ivf");
    let file = std::fs::read(path).ok()?;
    let header = usize::from(u16::from_le_bytes([file[6], file[7]]));
    let mut pos = header;
    let mut tus = Vec::new();
    let mut seq: Option<Arc<[u8]>> = None;
    while pos + 12 <= file.len() {
        let size = u32::from_le_bytes(file[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        let tu = &file[pos..pos + size];
        pos += size;
        let list = obus(tu);
        let key = list.iter().any(|o| o.0 == 1);
        if seq.is_none() {
            let s = list.iter().find(|o| o.0 == 1).unwrap();
            seq = Some(Arc::from(&tu[s.1..s.2]));
        }
        tus.push((Arc::from(tu), key));
    }
    let (stream, _) = realistic_stream();
    let AudioCodec::AacLc {
        audio_specific_config: asc,
    } = &stream.audio.codec;
    Some(Source {
        tus,
        seq: seq.unwrap(),
        aac: stream
            .audio_packets
            .iter()
            .map(|p| Arc::clone(&p.data))
            .collect(),
        asc: Arc::clone(asc),
    })
}

impl Source {
    pub fn video_cfg(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            width: 2560,
            height: 1440,
            timescale: 60_000,
            frame_duration: 1_000,
            codec: VideoCodec::Av1 {
                sequence_header: Arc::clone(&self.seq),
            },
            color: ColorInfo::BT709_LIMITED,
        }
    }

    /// As the application's audio stage describes its track: timestamps
    /// already compensated, no encoder delay.
    pub fn audio_cfg(&self) -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: 48_000,
            channels: 2,
            samples_per_frame: 1024,
            encoder_delay: 0,
            bitrate: 160_000,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::clone(&self.asc),
            },
        }
    }

    /// Frame `i` of the looped source, presented at timeline frame `index`.
    pub fn video(&self, i: usize, index: i64) -> Packet {
        let (data, key) = &self.tus[i % self.tus.len()];
        Packet {
            track: Track::Video,
            pts: index * 1000,
            dts: index * 1000,
            duration: 1000,
            sync: if *key { SyncPoint::Yes } else { SyncPoint::No },
            data: Arc::clone(data),
        }
    }

    /// Whether source frame `i` is a key frame.
    pub fn is_key(&self, i: usize) -> bool {
        self.tus[i % self.tus.len()].1
    }

    pub fn audio(&self, k: i64) -> Packet {
        let n = i64::try_from(self.aac.len()).unwrap();
        Packet {
            track: Track::Audio,
            pts: k * 1024,
            dts: k * 1024,
            duration: 1024,
            sync: SyncPoint::Yes,
            data: Arc::clone(&self.aac[usize::try_from(k.rem_euclid(n)).unwrap()]),
        }
    }

    /// Packets in arrival order: `frames` video frames starting at timeline
    /// frame `base`; before each source index in `holes` one timeline frame
    /// is skipped (the encoder dropped a frame). Audio packet `k` arrives
    /// `audio_lag_ms` after the time of its last sample, and there is no
    /// audio before `audio_from_ms` after the start. Everything that would
    /// arrive after the last video frame is left out: the user pressed stop.
    pub fn arrival(
        &self,
        base: i64,
        frames: usize,
        holes: &[usize],
        audio_lag_ms: i64,
        audio_from_ms: i64,
    ) -> Vec<Packet> {
        // (arrival in 1/48000 s, packet)
        let mut events: Vec<(i64, Packet)> = Vec::new();
        let mut index = base;
        for i in 0..frames {
            if holes.contains(&i) {
                index += 1;
            }
            events.push(((index + 1) * 800, self.video(i, index)));
            index += 1;
        }
        let stop = index * 800;
        let lead = if audio_from_ms == 0 { 4 } else { 0 };
        let mut k = (base * 800 + audio_from_ms * 48) / 1024 - lead;
        loop {
            let arrives = (k + 1) * 1024 + audio_lag_ms * 48;
            if arrives > stop {
                break;
            }
            events.push((arrives, self.audio(k)));
            k += 1;
        }
        events.sort_by_key(|e| e.0);
        events.into_iter().map(|e| e.1).collect()
    }
}
