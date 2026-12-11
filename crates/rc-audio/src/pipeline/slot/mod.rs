//! One capture feeding one timeline ring.
//!
//! The two kinds of capture are placed on the timeline differently, because
//! their timestamps mean different things (all measured on this machine):
//!
//! * **Endpoint loopback** packets carry presentation times that follow the
//!   device clock. They are trusted: the aligner slews towards them. Lost
//!   data shows as a jump of the device position (or the engine's
//!   discontinuity flag); a timestamp that moves while the device position
//!   stays continuous is a correction of the timestamp and is slewed.
//! * **Process loopback** packets are stamped at exactly the nominal rate
//!   (10.000 ms per 480 frames) from an arbitrary start, and the device
//!   position is always 0, so the stamps say nothing about the clock. But
//!   the frames are the very frames the endpoint plays, packet for packet.
//!   So the stream is anchored once, on the endpoint packet that carries
//!   the same audio (the one boundary in the 10 ms range the audio can be
//!   in; the pipeline starts the capture at the moment in the engine's
//!   period that puts it mid-range), and from then on placed by counting
//!   frames at the endpoint stream's resampling ratio. It cannot drift against the
//!   endpoint stream, however long it runs, and nothing about it depends
//!   on what the audio sounds like. A jump of its stamps is lost data and
//!   becomes a gap of exactly that length.

use super::insert::{INSERT_FRAMES, InsertionGate, Permit};
use super::{RATE, RING_LOG2, SourceStats};
use crate::dsp::align::{AlignerConfig, Continuity, PacketData, SourceAligner};
use crate::dsp::ring::TimelineRing;
use crate::error::Error;
use crate::loopback::{CapturedPacket, LoopbackCapture};
use crate::sys::ticks_to_frames;

/// Where the audio of a process-loopback packet belongs relative to its
/// stamp, in the middle of the range it can be in: 15.5 ms earlier.
///
/// A process capture stamps its packets on a 10 ms clock of its own that
/// starts when the capture does, so the audio of a packet belongs anywhere
/// from about 10.5 to 20.5 ms before its stamp, depending on when in the
/// engine's 10 ms period the capture was started (measured over 24
/// captures started at arbitrary moments: 11.0 to 20.3 ms, evenly spread).
/// The audio is the endpoint's, packet for packet, so the place is the one
/// endpoint packet boundary in that range, which [`PacketGrid::snap`]
/// finds. Near the ends of the range the choice between two boundaries
/// 10 ms apart would be a coin toss, so the pipeline starts the capture at
/// the moment in the engine's period that puts the audio in the middle.
pub(super) const PROCESS_STAMP_OFFSET_FRAMES: f64 = -744.0;
/// A process-loopback stamp that differs from the nominal continuation by
/// more than this is a discontinuity: 0.5 ms. The stamps are exact, so any
/// real jump (they come in whole packets, 10 ms) is far above it.
const PROCESS_STAMP_JUMP_FRAMES: f64 = 24.0;
/// The anchor of a process capture is moved onto the nearest endpoint
/// packet boundary if that is no further than this: 5 ms, half a packet,
/// so that there is exactly one candidate.
const SNAP_MAX_FRAMES: f64 = 240.0;
/// An anchor that had to be moved further than this was started at a bad
/// moment and may be on the wrong boundary (10 ms off): 3.5 ms.
const SNAP_SAFE_FRAMES: f64 = 168.0;
/// Packets of a new process capture to discard while the endpoint stream
/// has no packet to anchor on: 200 ms. The pipeline starts a process
/// capture right after an endpoint packet, so this only happens when the
/// endpoint delivers nothing. After that (no endpoint device) the middle
/// of the range alone places the stream, up to 5 ms from where it
/// belongs.
const ANCHOR_WAIT_PACKETS: u32 = 20;
/// How long before its timestamp an endpoint packet is read, if the
/// endpoint stream cannot say: 11 ms, as measured on this machine's output
/// device.
const ENDPOINT_EARLY_FRAMES: f64 = 528.0;
/// Windows inserts its 30 ms of silence into a process-loopback stream
/// when the stream has caught up with the engine: when it is placed as far
/// ahead of its own timestamps as endpoint packets are read ahead of
/// theirs (measured: 10.9 against 10.9 to 11.1 ms, and at the same point
/// again 26.8 minutes later). An insertion is expected from this far
/// before that point: 4 ms, for the jitter of the endpoint's timestamps
/// (1 ms) and an engine that runs late. A run of exactly 30 ms of digital
/// silence at any other time is the game's. (A stream anchored without an
/// endpoint packet can be 5 ms off and miss this window; its insertion is
/// then found by [`INSERTION_MISSED_FRAMES`] a few minutes later.)
const INSERTION_WINDOW_FRAMES: f64 = 192.0;
/// A stream this far past that point would be handing out audio the
/// engine has not made yet, so an insertion must have gone by unseen:
/// 3 ms, which the stream gains in under three minutes.
const INSERTION_MISSED_FRAMES: f64 = 144.0;
/// How fast the remembered earliness of the endpoint's packets is
/// forgotten, frames per packet: 2 ms in a quarter of an hour.
const EARLY_DECAY_FRAMES: f64 = 0.001;
/// Packets to wait for digital silence in which to drop an unseen
/// insertion, noting the quietest packet: 20 s.
const OWED_WAIT_PACKETS: u32 = 2_000;
/// After this many packets the frames are skipped wherever the stream is:
/// 40 s.
const OWED_LIMIT_PACKETS: u32 = 4_000;
/// Consecutive device-position mismatches after which the positions are
/// taken not to count frames (a device that reports them in another unit)
/// and are ignored for the rest of the capture.
const POSITION_MISMATCH_LIMIT: u32 = 8;

/// Packets per read-latency window (10 s of 10 ms packets).
const LATENCY_WINDOW: u32 = 1000;

/// How a capture's packets are placed on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    /// By their timestamps (endpoint loopback).
    Stamped,
    /// By counting frames from an anchor (process loopback).
    Counted,
}

/// Timeline positions at which the most recent endpoint packets start.
#[derive(Debug, Clone, Copy)]
pub(super) struct PacketGrid {
    /// Start and length of each packet, frames.
    starts: [(f64, f64); Self::LEN],
    next: usize,
    len: usize,
    /// The longest a packet was read before its position, frames.
    early: Option<f64>,
}

impl PacketGrid {
    /// 16 packets: 160 ms, several times the delay of the process-loopback
    /// path behind the endpoint path.
    const LEN: usize = 16;
    /// How many packet lengths beyond a recorded packet a boundary is
    /// still trusted: 80 ms.
    const EXTEND_PACKETS: f64 = 8.0;

    pub(super) const fn new() -> Self {
        Self {
            starts: [(0.0, 0.0); Self::LEN],
            next: 0,
            len: 0,
            early: None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
        self.early = None;
    }

    /// Notes that a packet stamped `stamp` was read at `read`. Scheduling
    /// only ever delays a read, so the largest lead seen lately is how
    /// early the engine hands the audio out.
    pub(super) fn note_read(&mut self, stamp: f64, read: f64) {
        let lead = stamp - read;
        self.early = Some(
            self.early
                .map_or(lead, |e| (e - EARLY_DECAY_FRAMES).max(lead)),
        );
    }

    /// How long before its timestamp the endpoint's audio is handed out,
    /// frames, once a packet has been read.
    pub(super) fn early(&self) -> Option<f64> {
        self.early
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn record(&mut self, start: f64, frames: u32) {
        if let Some(s) = self.starts.get_mut(self.next) {
            *s = (start, f64::from(frames));
        }
        self.next = (self.next + 1) % Self::LEN;
        self.len = (self.len + 1).min(Self::LEN);
    }

    /// The packet boundary nearest to `estimate`, if one is within
    /// [`SNAP_MAX_FRAMES`]; otherwise `estimate` itself.
    ///
    /// The engine produces packets of one length at a steady pace, so the
    /// boundaries continue a few packets beyond the recorded ones on both
    /// sides. That matters when the endpoint capture is younger than the
    /// audio a new process capture starts with (both started together).
    pub(super) fn snap(&self, estimate: f64) -> f64 {
        let nearest = self
            .starts
            .iter()
            .take(self.len)
            .copied()
            .min_by(|a, b| (a.0 - estimate).abs().total_cmp(&(b.0 - estimate).abs()));
        let Some((start, period)) = nearest else {
            return estimate;
        };
        let boundary = if period >= 1.0 {
            let periods = ((estimate - start) / period).round();
            if periods.abs() > Self::EXTEND_PACKETS {
                return estimate;
            }
            start + periods * period
        } else {
            start
        };
        if (boundary - estimate).abs() <= SNAP_MAX_FRAMES {
            boundary
        } else {
            estimate
        }
    }
}

/// What one packet says about timing, reduced to what placement needs.
#[derive(Debug, Clone, Copy)]
pub(super) struct PacketTiming {
    /// Timeline position of the packet's stamp, frames.
    pub(super) stamp: f64,
    pub(super) frames: u32,
    pub(super) device_position: u64,
    pub(super) discontinuity_flag: bool,
    pub(super) timestamp_error: bool,
    /// Timeline position of the moment the packet was read, frames.
    pub(super) read: f64,
}

/// What to do with a packet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Place {
    /// Append or slew towards this stamp.
    At(f64, Continuity),
    /// Append where the previous packet ended; the stamp is unusable.
    Untimed,
    /// Nowhere to put it (no anchor and no usable stamp).
    Drop,
    /// Not yet: the stream cannot be anchored until the endpoint stream
    /// has started. The packet is discarded; the stream is not audible
    /// before it is anchored.
    Wait,
}

/// The placement decisions of one capture, separate from the capture and
/// the ring so they can be tested without hardware.
#[derive(Debug)]
pub(super) struct Placer {
    placement: Placement,
    next_device_position: Option<u64>,
    position_mismatches: u32,
    positions_count_frames: bool,
    /// Stamp the next packet has if the stream continues (counted
    /// placement).
    next_stamp: Option<f64>,
    /// Anchor position minus anchor stamp of the current capture, frames.
    anchor_offset: f64,
    /// The next packet starts a new segment whatever came before it (a
    /// new capture, or the timeline jumped).
    fresh: bool,
    /// Packets discarded while waiting for the endpoint stream.
    waited: u32,
}

impl Placer {
    pub(super) fn new(placement: Placement) -> Self {
        Self {
            placement,
            next_device_position: None,
            position_mismatches: 0,
            positions_count_frames: true,
            next_stamp: None,
            anchor_offset: 0.0,
            fresh: true,
            waited: 0,
        }
    }

    /// Forgets the previous capture. The next packet starts a new segment
    /// at its own position: after a gap, or crossfaded into what the
    /// previous capture wrote there.
    pub(super) fn reset(&mut self, placement: Placement) {
        *self = Self::new(placement);
    }

    pub(super) fn placement(&self) -> Placement {
        self.placement
    }

    pub(super) fn anchor_offset(&self) -> f64 {
        self.anchor_offset
    }

    /// Decides where a packet goes. `predicted` is where the aligner would
    /// continue (`None` before the anchor); `grid` holds the endpoint
    /// stream's recent packet starts, for anchoring a counted stream.
    pub(super) fn place(
        &mut self,
        p: &PacketTiming,
        predicted: Option<f64>,
        grid: Option<&PacketGrid>,
        stats: &mut SourceStats,
    ) -> Place {
        match self.placement {
            Placement::Stamped => self.place_stamped(p, predicted, stats),
            Placement::Counted => self.place_counted(p, predicted, grid),
        }
    }

    fn place_stamped(
        &mut self,
        p: &PacketTiming,
        predicted: Option<f64>,
        stats: &mut SourceStats,
    ) -> Place {
        let mut position_jump = false;
        if let Some(expected) = self.next_device_position
            && self.positions_count_frames
        {
            if expected == p.device_position {
                self.position_mismatches = 0;
            } else {
                position_jump = true;
                stats.device_position_jumps += 1;
                self.position_mismatches += 1;
                if self.position_mismatches >= POSITION_MISMATCH_LIMIT {
                    tracing::warn!(
                        "device positions do not count frames; ignoring them for this capture"
                    );
                    self.positions_count_frames = false;
                }
            }
        }
        self.next_device_position = Some(p.device_position + u64::from(p.frames));
        if p.timestamp_error {
            return if predicted.is_some() {
                Place::Untimed
            } else {
                Place::Drop
            };
        }
        let continuity = if p.discontinuity_flag || position_jump || self.fresh {
            Continuity::Discontinuity
        } else {
            Continuity::Continuous
        };
        self.fresh = false;
        Place::At(p.stamp, continuity)
    }

    fn place_counted(
        &mut self,
        p: &PacketTiming,
        predicted: Option<f64>,
        grid: Option<&PacketGrid>,
    ) -> Place {
        if p.timestamp_error {
            // Keep counting from the stamp this packet should have had.
            self.next_stamp = self.next_stamp.map(|s| s + f64::from(p.frames));
            return if predicted.is_some() {
                Place::Untimed
            } else {
                Place::Drop
            };
        }
        let jump = self.next_stamp.map(|expected| p.stamp - expected);
        self.next_stamp = Some(p.stamp + f64::from(p.frames));
        let pred = match predicted {
            Some(pred) if !self.fresh => pred,
            _ => {
                // Anchor: on the endpoint packet that carries the same
                // audio. If the endpoint stream has not delivered anything
                // yet (both captures just started), give it a moment.
                if grid.is_some_and(PacketGrid::is_empty) && self.waited < ANCHOR_WAIT_PACKETS {
                    self.waited += 1;
                    return Place::Wait;
                }
                self.fresh = false;
                let estimate = p.stamp + PROCESS_STAMP_OFFSET_FRAMES;
                let at = grid.map_or(estimate, |g| g.snap(estimate));
                if (at - estimate).abs() > SNAP_SAFE_FRAMES {
                    tracing::warn!(
                        moved_ms = (at - estimate) / f64::from(RATE) * 1000.0,
                        "process capture started near the edge of the engine period; \
                         its audio may be placed 10 ms off"
                    );
                }
                self.anchor_offset = at - p.stamp;
                return Place::At(at, Continuity::Discontinuity);
            }
        };
        match jump {
            Some(j) if j.abs() > PROCESS_STAMP_JUMP_FRAMES => {
                // Lost data: the stamps moved by the time that is missing.
                Place::At(pred + j, Continuity::Discontinuity)
            }
            _ if p.discontinuity_flag => Place::At(pred, Continuity::Discontinuity),
            // The aligner ignores the stamp of a continuous packet while
            // it follows; passing where the stamp would put the packet
            // keeps its error statistic meaningful (stamp drift against
            // the placement).
            _ => Place::At(p.stamp + self.anchor_offset, Continuity::Continuous),
        }
    }
}

/// One stream on the timeline: everything about a capture except the
/// capture itself, so that it can be driven without hardware.
pub(super) struct Track {
    pub(super) aligner: SourceAligner,
    pub(super) ring: TimelineRing,
    pub(super) stats: SourceStats,
    pub(super) placer: Placer,
    /// Recent packet starts (filled for stamped placement).
    pub(super) grid: PacketGrid,
    /// Packets placed since the capture was installed.
    pub(super) placed: u64,
    gate: InsertionGate,
    /// The packet being passed on, without inserted silence.
    scratch: Vec<f32>,
    /// Packets since frames were first owed to the gate.
    owed_packets: u32,
    /// Lowest packet peak while frames were owed.
    owed_quietest: f32,
}

/// Peak of a packet, both channels.
fn peak(data: PacketData<'_>) -> f32 {
    match data {
        PacketData::Samples(s) => s.iter().fold(0.0f32, |m, v| m.max(v.abs())),
        PacketData::Silence(_) => 0.0,
    }
}

fn frames_f64(frames: u32) -> f64 {
    f64::from(frames)
}

impl Track {
    pub(super) fn new(placement: Placement) -> Self {
        Self {
            aligner: SourceAligner::new(AlignerConfig::default()),
            ring: TimelineRing::new(RING_LOG2),
            stats: SourceStats::default(),
            placer: Placer::new(placement),
            grid: PacketGrid::new(),
            placed: 0,
            gate: InsertionGate::default(),
            scratch: Vec::with_capacity(2 * (480 + 1_440)),
            owed_packets: 0,
            owed_quietest: f32::INFINITY,
        }
    }

    /// Starts over for a new capture. The aligner is kept: it knows where
    /// the previous capture's audio ends, so the new one is joined to it
    /// cleanly, and it keeps the learned clock drift.
    pub(super) fn restart(&mut self, placement: Placement) {
        self.placer.reset(placement);
        self.grid.clear();
        self.gate.reset();
        self.owed_packets = 0;
        self.placed = 0;
    }

    /// Makes the next packet start a new segment at its own position.
    pub(super) fn reanchor(&mut self) {
        let held = self.gate.take_held();
        if held > 0 {
            self.aligner.push_untimed(
                PacketData::Silence(usize::try_from(held).unwrap_or(0)),
                &mut self.ring,
            );
        }
        self.restart(self.placer.placement());
    }

    /// Places one packet. `grid` is the endpoint stream's packet grid, for
    /// anchoring a process capture. Returns where the packet's first frame
    /// belongs on the timeline, if it was placed.
    pub(super) fn feed(
        &mut self,
        p: &PacketTiming,
        data: PacketData<'_>,
        grid: Option<&PacketGrid>,
    ) -> Option<f64> {
        let predicted = self.aligner.predicted_pos();
        let place = self.placer.place(p, predicted, grid, &mut self.stats);
        let start = match (self.placer.placement(), place) {
            (_, Place::Drop) => {
                self.stats.dropped_packets += 1;
                None
            }
            (_, Place::Wait) => None,
            (Placement::Stamped, Place::At(t0, continuity)) => {
                self.aligner.push(t0, data, continuity, &mut self.ring);
                // Where the packet actually starts: its stamp if it
                // (re-)anchored the stream, else the continuation.
                let start = match predicted {
                    Some(pred) if self.aligner.stats().resyncs == self.stats.align.resyncs => pred,
                    _ => t0,
                };
                self.grid.record(start, p.frames);
                self.grid.note_read(p.stamp, p.read);
                Some(start)
            }
            (Placement::Stamped, Place::Untimed) => {
                self.aligner.push_untimed(data, &mut self.ring);
                if let Some(pred) = predicted {
                    self.grid.record(pred, p.frames);
                }
                predicted
            }
            (Placement::Counted, Place::At(t0, continuity)) => {
                self.feed_counted(p, data, predicted, t0, continuity, grid)
            }
            (Placement::Counted, Place::Untimed) => match predicted {
                Some(pred) => {
                    self.feed_counted(p, data, predicted, pred, Continuity::Continuous, grid)
                }
                None => None,
            },
        };
        if let Some(start) = start {
            self.placed += 1;
            self.stats.read_after_position_ms = (p.read - start) / f64::from(RATE) * 1000.0;
        }
        self.stats.align = self.aligner.stats();
        start
    }

    /// A process-loopback packet: frames are counted, and silence the
    /// capture inserted is taken out again (see [`insert`](super::insert)).
    fn feed_counted(
        &mut self,
        p: &PacketTiming,
        data: PacketData<'_>,
        predicted: Option<f64>,
        t0: f64,
        continuity: Continuity,
        endpoint: Option<&PacketGrid>,
    ) -> Option<f64> {
        let (mut t0, mut continuity) = (t0, continuity);
        // The furthest ahead of its stamps the stream can be: where the
        // capture has caught up with the engine.
        let limit = endpoint
            .and_then(PacketGrid::early)
            .unwrap_or(ENDPOINT_EARLY_FRAMES);
        let mut permit = Permit::NotDue;
        let mut start = t0;
        match predicted {
            Some(pred) if continuity == Continuity::Continuous => {
                // How far the placement is ahead of the timestamps. The
                // stamps advance at the nominal rate, the audio at the
                // device's, so this grows until the capture has caught up
                // with the engine and Windows inserts silence.
                start = pred + frames_f64(self.gate.held());
                let lead = start - p.stamp;
                self.stats.stamp_lead_ms = lead / f64::from(RATE) * 1000.0;
                if lead >= limit - INSERTION_WINDOW_FRAMES {
                    permit = Permit::Due;
                }
                if lead > limit + INSERTION_MISSED_FRAMES
                    && self.gate.owed() == 0
                    && self.gate.held() == 0
                {
                    // Further ahead than a capture can be: an insertion
                    // went by unseen, inside digital silence.
                    tracing::info!(
                        lead_ms = self.stats.stamp_lead_ms,
                        "process loopback inserted silence unseen; removing it at the next silence"
                    );
                    self.gate.owe(INSERT_FRAMES);
                    self.owed_packets = 0;
                    self.owed_quietest = f32::INFINITY;
                }
                if self.gate.owed() > 0 {
                    self.owed_packets += 1;
                    let level = peak(data);
                    let quiet_now =
                        self.owed_packets > OWED_WAIT_PACKETS && level <= self.owed_quietest * 1.5;
                    if quiet_now || self.owed_packets > OWED_LIMIT_PACKETS {
                        // No digital silence came: skip the frames with a
                        // crossfade, at a quiet moment if there was one.
                        let owed = self.gate.take_owed();
                        let held = self.gate.take_held();
                        if held > 0 {
                            self.aligner.push_untimed(
                                PacketData::Silence(usize::try_from(held).unwrap_or(0)),
                                &mut self.ring,
                            );
                        }
                        start = pred + frames_f64(held) - frames_f64(owed);
                        t0 = start;
                        continuity = Continuity::Discontinuity;
                        self.stats.forced_skips += 1;
                        tracing::warn!("skipped inserted silence with a crossfade");
                    } else if self.owed_packets <= OWED_WAIT_PACKETS {
                        self.owed_quietest = self.owed_quietest.min(level);
                    }
                }
            }
            Some(_) => {
                // A new segment: what the gate holds belongs to the old.
                let held = self.gate.take_held();
                if held > 0 {
                    self.aligner.push_untimed(
                        PacketData::Silence(usize::try_from(held).unwrap_or(0)),
                        &mut self.ring,
                    );
                }
            }
            None => {}
        }
        let removed = self.gate.filter(data, permit, &mut self.scratch);
        if removed > 0 {
            self.stats.removed_frames += u64::from(removed);
            tracing::info!(
                removed,
                lead_ms = self.stats.stamp_lead_ms,
                "removed silence inserted by process loopback"
            );
        }
        if !self.scratch.is_empty()
            || continuity == Continuity::Discontinuity
            || predicted.is_none()
        {
            self.aligner.push(
                t0,
                PacketData::Samples(&self.scratch),
                continuity,
                &mut self.ring,
            );
        }
        Some(start)
    }
}

/// One capture feeding one ring.
pub(super) struct Slot {
    pub(super) capture: Option<LoopbackCapture>,
    pub(super) track: Track,
    window_min: f64,
    window_count: u32,
    /// When the last pass read its one packet, QPC ticks (`None` if it
    /// read none or several, or the time has been taken).
    fresh_read: Option<i64>,
}

impl Slot {
    pub(super) fn new(placement: Placement) -> Self {
        Self {
            capture: None,
            track: Track::new(placement),
            window_min: f64::INFINITY,
            window_count: 0,
            fresh_read: None,
        }
    }

    /// Starts feeding the ring from `capture`.
    pub(super) fn install(&mut self, capture: LoopbackCapture, placement: Placement) {
        self.capture = Some(capture);
        self.track.restart(placement);
        self.window_min = f64::INFINITY;
        self.window_count = 0;
        self.track.stats.starts += 1;
    }

    /// Drops the capture; what is in the ring stays until overwritten.
    pub(super) fn uninstall(&mut self) {
        self.capture = None;
        self.track.grid.clear();
        self.fresh_read = None;
    }

    /// When the last [`Slot::pump`] read a packet, QPC ticks, if it read
    /// exactly one (several at once mean the pass was late, and then the
    /// read says little about when the engine produced the packet). Each
    /// read is handed out once.
    pub(super) fn take_fresh_read(&mut self) -> Option<i64> {
        self.fresh_read.take()
    }

    /// Reads all pending packets into the ring. `grid` is the endpoint
    /// stream's packet grid, for anchoring a process capture.
    pub(super) fn pump(&mut self, epoch: i64, grid: Option<&PacketGrid>) -> Result<(), Error> {
        let Some(capture) = self.capture.as_mut() else {
            return Ok(());
        };
        let track = &mut self.track;
        let window_min = &mut self.window_min;
        let window_count = &mut self.window_count;
        let mut reads = 0u32;
        let mut last_read = 0i64;
        let drained = capture.drain(|p: &CapturedPacket<'_>| {
            reads += 1;
            last_read = p.read_qpc;
            let qpc = i64::try_from(p.qpc_position).unwrap_or(0);
            #[expect(
                clippy::cast_precision_loss,
                reason = "latency in 100 ns ticks is small"
            )]
            let latency_ms = (p.read_qpc - qpc) as f64 / 10_000.0;
            let stats = &mut track.stats;
            if stats.align.packets == 0 && stats.dropped_packets == 0 {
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
            let timing = PacketTiming {
                stamp: ticks_to_frames(qpc - epoch, RATE),
                frames: p.frames,
                device_position: p.device_position,
                discontinuity_flag: p.discontinuity,
                timestamp_error: p.timestamp_error,
                read: ticks_to_frames(p.read_qpc - epoch, RATE),
            };
            let data = match p.samples {
                Some(s) => PacketData::Samples(s),
                None => PacketData::Silence(usize::try_from(p.frames).unwrap_or(0)),
            };
            track.feed(&timing, data, grid);
        });
        self.fresh_read = (reads == 1).then_some(last_read);
        drained
    }
}

#[cfg(test)]
mod tests;
