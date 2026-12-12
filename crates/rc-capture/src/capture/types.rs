//! What a capture is asked to do and what it reports: configuration,
//! tuning, the frame it hands out and its diagnostics.

use std::time::Duration;

use rc_core::OutputFormat;

#[cfg(doc)]
use super::MonitorCapture;
use crate::pool::SharedTexture;

/// Whether the mouse cursor is drawn into captured frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCapture {
    Shown,
    Hidden,
}

/// Whether the capture looks at which part of the picture each captured
/// frame changed (see [`Stats::whole_updates`]). `Off` costs nothing; `On`
/// asks Windows for one short list of rectangles per captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateWatch {
    #[default]
    Off,
    On,
}

/// Whether Windows draws its yellow capture border around the monitor.
/// `Shown` exists only so a test can prove that `Hidden` hides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Border {
    Hidden,
    Shown,
}

/// Whether conversions are timed with GPU timestamp queries (diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuTiming {
    Off,
    On,
}

/// What [`MonitorCapture::next_frame`] does to the priority of the thread
/// that calls it. A thread that already runs at `THREAD_PRIORITY_HIGHEST` or
/// above is never touched.
///
/// Measured with 16 busy threads at normal priority on the 16 logical
/// processors, 420 slots each, the caller spinning 0.6 ms per slot as a
/// stand-in for an encoder (p99 / worst, in ms after the slot's due time):
///
/// | | woke | slot returned | caller's work done |
/// |---|---|---|---|
/// | `Highest` | 0.5 / 0.6 | 0.8 / 0.9 | 1.4 / 1.5 |
/// | `HighestWhileWaiting` | 0.9 / 17 | 17 / 33 | 18 / 34 |
/// | `Unchanged` | 12 / 35 | 14 / 36 | 15 / 36 |
///
/// Lowering the priority after the wake-up gives the processor straight back
/// to the thread that was pre-empted, so the capture and everything after it
/// wait for a scheduler quantum, and the next wake-up is late as well. The
/// work has to be done either way; raised, it takes the thread about 0.2 ms
/// of one processor per slot for the capture plus whatever the caller does
/// between calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingThread {
    /// Raise the calling thread to `THREAD_PRIORITY_HIGHEST` on its first
    /// call and keep it there, so that everything the thread does between
    /// calls (the encoder's submit and poll) also runs raised and the whole
    /// frame is finished on time. The thread's own priority is put back when
    /// the capture is dropped, on whichever thread that happens, and when
    /// `next_frame` is first called from another thread. The default.
    Highest,
    /// Leave the priority alone.
    Unchanged,
    /// Raise the calling thread only while it waits for a slot to become
    /// due and put its own priority back before the slot is serviced. Only
    /// for comparison: with every processor busy it is hardly better than
    /// [`Unchanged`](Self::Unchanged), see the table above.
    HighestWhileWaiting,
}

/// Which slot a new capture hands out first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSlot {
    /// Slot 0, due at the epoch: for a capture that starts together with
    /// the pipeline. Slots that became due while the capture started are
    /// handed out at once by the first calls to
    /// [`next_frame`](MonitorCapture::next_frame).
    Zero,
    /// The first slot due at or after the moment the capture is ready: for
    /// a capture that is rebuilt in a pipeline that has been running, with
    /// that pipeline's epoch. No overdue slots are handed out; the indexes
    /// that passed in the meantime are simply never returned by this
    /// capture.
    Upcoming,
    /// Exactly this index: to continue a sequence where another capture
    /// left off (pass its [`next_index`](MonitorCapture::next_index)). When
    /// the index is already overdue the slots up to the present are handed
    /// out at once, as with [`Zero`](Self::Zero).
    Index(u64),
}

/// Knobs whose defaults were chosen by measurement on the target machine.
/// Only the probe changes them.
///
/// The defaults make capture *on demand*. The frame pool has two buffers and
/// the frame behind the current picture stays open until the next one has
/// been converted, so at any time the compositor has at most one buffer to
/// fill. It fills it at the first screen update after a slot and then cannot
/// copy again until the next slot returns the other buffer: at most one
/// screen copy per output frame, however fast the screen updates, and the
/// captured instants are one slot apart to within one refresh. Screen
/// updates that happen while both buffers are taken are not lost: the
/// compositor delivers the latest state as soon as a buffer comes back.
///
/// Raising `frame_pool_buffers` and `min_update_interval` turns this into
/// the classic free-running capture where the newest of several frames is
/// taken at each slot (OBS uses half a frame interval). Measured here, that
/// costs more compositor copies and gives a less even cadence; a full frame
/// interval repeats about 5 % of slots on a steadily updating screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// `GraphicsCaptureSession.MinUpdateInterval`: the compositor copies the
    /// screen for us at most once per this interval. With on-demand capture
    /// it only needs to be shorter than a display refresh.
    pub min_update_interval: Duration,
    /// Buffers in the Windows.Graphics.Capture frame pool (2..=8). One is
    /// always held, so two means on-demand capture.
    pub frame_pool_buffers: u32,
    pub border: Border,
    pub gpu_timing: GpuTiming,
    pub pacing_thread: PacingThread,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            min_update_interval: Duration::from_millis(1),
            frame_pool_buffers: 2,
            border: Border::Hidden,
            gpu_timing: GpuTiming::Off,
            pacing_thread: PacingThread::Highest,
        }
    }
}

/// What to capture and what to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureConfig {
    /// Output size and frame rate. The recorder uses
    /// [`OutputFormat::QHD_60`].
    pub format: OutputFormat,
    pub cursor: CursorCapture,
    pub tuning: Tuning,
}

impl CaptureConfig {
    /// A configuration with the measured default tuning.
    #[must_use]
    pub fn new(format: OutputFormat, cursor: CursorCapture) -> Self {
        Self {
            format,
            cursor,
            tuning: Tuning::default(),
        }
    }
}

/// One output slot.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Slot number, counted from 0 at the epoch. Consecutive calls return
    /// consecutive indexes; the frame's presentation time is
    /// `index / fps` seconds after the epoch.
    pub index: u64,
    /// The NV12 picture for this slot. See [`SharedTexture`].
    pub texture: SharedTexture,
    /// True when `texture` is the same handle the previous slot returned:
    /// nothing new was captured, or the slot was overdue and skipped the
    /// capture to catch up (see [`MonitorCapture::next_frame`]). No GPU work
    /// was done.
    pub repeated: bool,
}

/// Diagnostics for the slot most recently returned by
/// [`MonitorCapture::next_frame`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlotInfo {
    /// How long after its due time the slot was delivered to the wait's
    /// wake-up (timer jitter plus any time the caller spent away).
    pub lateness: Duration,
    /// Captured frames taken from the compositor for this slot. More than
    /// one means the older ones were dropped unconverted.
    pub arrivals: u32,
    /// `SystemRelativeTime` (QPC, 100 ns) of the captured frame converted
    /// for this slot, when one was.
    pub source_time: Option<i64>,
    /// GPU time of an earlier conversion, when [`GpuTiming::On`] and a
    /// result became available during this slot.
    pub gpu_time: Option<Duration>,
}

/// Running totals since [`MonitorCapture::start`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Slots returned.
    pub slots: u64,
    /// Slots that carried a newly converted picture.
    pub converted: u64,
    /// Slots that repeated the previous handle.
    pub repeated: u64,
    /// Overdue slots handed out as repeats without looking for a new
    /// picture, to catch up.
    pub caught_up: u64,
    /// Frames received from Windows.Graphics.Capture.
    pub source_frames: u64,
    /// Received frames discarded because a newer one arrived in the same slot.
    pub source_superseded: u64,
    /// Frame pool recreations after the captured surface changed size.
    pub pool_recreations: u64,
    /// Times the capture item reported it had closed.
    pub item_closed: u64,
    /// Times the session failed and was torn down.
    pub session_failures: u64,
    /// Capture sessions started after the first one.
    pub session_restarts: u64,
    /// Times the Direct3D device was found removed.
    pub device_losses: u64,
    /// Converted pictures dropped because every pooled texture was in use.
    pub pool_exhausted: u64,
    /// Capture sessions replaced because no frame had arrived for a long
    /// time (also counted in `session_restarts`). A screen that does not
    /// change causes one per silence limit; that is expected and invisible.
    pub watchdog_restarts: u64,
    /// Times a captured frame could not go back to the compositor when its
    /// successor was converted, because the GPU had not finished reading it.
    /// The frame goes back in a later slot; until then nothing new can be
    /// captured.
    pub release_deferred: u64,
    /// Slots, while [`UpdateWatch::On`], whose newest captured frame changed
    /// at least half of the picture (or whose changed area Windows did not
    /// report). A window that presents over the whole monitor causes one
    /// per frame it presents, even when its picture stands still; the
    /// cursor, a tooltip or a clock cause none. A full-screen window that
    /// renders but causes none is being shown by the display without
    /// passing through the compositor, which is what capture records.
    pub whole_updates: u64,
}

/// Failures the probe can inject to exercise the recovery paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Behave as if `GetDeviceRemovedReason` reported a removed device.
    DeviceLost,
    /// Behave as if the capture item raised `Closed`.
    ItemClosed,
    /// Behave as if a capture call failed.
    SessionFailure,
    /// Behave as if the session went on existing but stopped delivering
    /// frames, without any error.
    SilentSession,
}
