//! Small helpers of the audio thread.

use std::sync::Arc;

use rc_core::{Packet, SyncPoint, Track};

use super::PacketSink;
use crate::aac::FRAME_SAMPLES;
use crate::dsp::align::{AlignerConfig, SourceAligner};
use crate::dsp::ring::TimelineRing;
use crate::error::Error;

impl SourceAligner {
    /// A fresh aligner that keeps the learned clock drift of `old`.
    pub(super) fn new_keeping_drift(old: &SourceAligner) -> SourceAligner {
        let mut a = SourceAligner::new(AlignerConfig::default());
        a.inherit_drift(old);
        a
    }
}

pub(super) fn f64_from_i64(v: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "frame positions stay far below 2^52"
    )]
    let f = v as f64;
    f
}

/// Hands the start-up result to `AudioPipeline::start_with`, which may have
/// stopped waiting.
pub(super) fn report_ready(
    ready: &std::sync::mpsc::SyncSender<Result<Vec<u8>, Error>>,
    result: Result<Vec<u8>, Error>,
) {
    if ready.send(result).is_err() {
        tracing::warn!("audio pipeline start-up result had no receiver");
    }
}

/// Fills `out` with the first difference of the mono mix of `range`.
/// Returns false if any frame (or the one before the range) is missing.
pub(super) fn diff_mono(
    ring: &TimelineRing,
    range: std::ops::Range<i64>,
    out: &mut Vec<f32>,
) -> bool {
    out.clear();
    let mono = |f: [f32; 2]| 0.5 * (f[0] + f[1]);
    let Some(mut prev) = ring.read(range.start - 1).map(mono) else {
        return false;
    };
    for p in range {
        let Some(v) = ring.read(p).map(mono) else {
            return false;
        };
        out.push(v - prev);
        prev = v;
    }
    true
}

/// Turns encoder output into packets numbered by `frame_index`.
pub(super) fn packet_emitter<'a>(
    on_packet: &'a mut PacketSink,
    frame_index: &'a mut i64,
    packets_out: &'a mut u64,
) -> impl FnMut(&[u8]) + 'a {
    move |data: &[u8]| {
        let duration = u32::try_from(FRAME_SAMPLES).unwrap_or(1024);
        let pts = *frame_index * i64::from(duration);
        *frame_index += 1;
        *packets_out += 1;
        on_packet(Packet {
            track: Track::Audio,
            pts,
            dts: pts,
            duration,
            sync: SyncPoint::Yes,
            data: Arc::from(data),
        });
    }
}

pub(super) fn f64_to_i64(v: f64) -> i64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "frame positions are far inside i64 range"
    )]
    let i = v.floor() as i64;
    i
}
