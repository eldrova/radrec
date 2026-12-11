//! One capture feeding one timeline ring.

use super::{RATE, RING_LOG2, SourceStats};
use crate::dsp::align::{AlignerConfig, Continuity, PacketData, SourceAligner};
use crate::dsp::ring::TimelineRing;
use crate::dsp::stamp::StampModel;
use crate::error::Error;
use crate::loopback::{CapturedPacket, LoopbackCapture};
use crate::sys::ticks_to_frames;

/// One capture feeding one ring.
pub(super) struct Slot {
    pub(super) capture: Option<LoopbackCapture>,
    pub(super) aligner: SourceAligner,
    pub(super) ring: TimelineRing,
    pub(super) stats: SourceStats,
    next_device_position: Option<u64>,
    window_min: f64,
    window_count: u32,
    /// Timestamp correction (game captures only; endpoint timestamps are
    /// used as they are).
    pub(super) stamps: Option<StampModel>,
}

/// Packets per read-latency window (10 s of 10 ms packets).
const LATENCY_WINDOW: u32 = 1000;

impl Slot {
    pub(super) fn new() -> Self {
        Self {
            capture: None,
            aligner: SourceAligner::new(AlignerConfig::default()),
            ring: TimelineRing::new(RING_LOG2),
            stats: SourceStats::default(),
            next_device_position: None,
            window_min: f64::INFINITY,
            window_count: 0,
            stamps: None,
        }
    }

    pub(super) fn install(&mut self, capture: LoopbackCapture) {
        self.capture = Some(capture);
        self.aligner = SourceAligner::new_keeping_drift(&self.aligner);
        self.next_device_position = None;
        self.stats.starts += 1;
        if let Some(m) = self.stamps.as_mut() {
            m.reset();
        }
    }

    /// Reads all pending packets into the ring.
    pub(super) fn pump(&mut self, epoch: i64) -> Result<(), Error> {
        let Some(capture) = self.capture.as_mut() else {
            return Ok(());
        };
        let aligner = &mut self.aligner;
        let ring = &mut self.ring;
        let stats = &mut self.stats;
        let next_dev = &mut self.next_device_position;
        let window_min = &mut self.window_min;
        let window_count = &mut self.window_count;
        let stamps = &mut self.stamps;
        capture.drain(|p: &CapturedPacket<'_>| {
            let qpc = i64::try_from(p.qpc_position).unwrap_or(0);
            let raw_t0 = ticks_to_frames(qpc - epoch, RATE);
            let t0 = stamps.as_mut().map_or(raw_t0, |m| m.map(raw_t0));
            #[expect(
                clippy::cast_precision_loss,
                reason = "latency in 100 ns ticks is small"
            )]
            let latency_ms = (p.read_qpc - qpc) as f64 / 10_000.0;
            if stats.align.packets == 0 {
                stats.read_latency_ms_min = latency_ms;
                stats.read_latency_ms_max = latency_ms;
            }
            stats.read_latency_ms_last = latency_ms;
            stats.read_latency_ms_min = stats.read_latency_ms_min.min(latency_ms);
            stats.read_latency_ms_max = stats.read_latency_ms_max.max(latency_ms);
            *window_min = window_min.min(latency_ms);
            *window_count += 1;
            if *window_count >= LATENCY_WINDOW {
                stats.read_latency_ms_window_min = *window_min;
                *window_min = f64::INFINITY;
                *window_count = 0;
            }
            if p.samples.is_none() {
                stats.silent_packets += 1;
            }
            if p.discontinuity {
                stats.discontinuity_flags += 1;
            }
            if p.timestamp_error {
                stats.timestamp_error_flags += 1;
            }
            if let Some(expected) = *next_dev
                && expected != p.device_position
            {
                stats.device_position_jumps += 1;
            }
            *next_dev = Some(p.device_position + u64::from(p.frames));
            let data = match p.samples {
                Some(s) => PacketData::Samples(s),
                None => PacketData::Silence(usize::try_from(p.frames).unwrap_or(0)),
            };
            let continuity = if p.discontinuity {
                Continuity::Discontinuity
            } else {
                Continuity::Continuous
            };
            aligner.push(t0, data, continuity, ring);
            stats.align = aligner.stats();
        })
    }
}
