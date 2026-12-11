//! The public capture object: slot pacing, frame selection and recovery.

use std::time::Duration;

use rc_core::{Epoch, OutputFormat, TICKS_PER_SECOND};
use windows::Graphics::Capture::Direct3D11CaptureFrame;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use crate::clock::{SlotTimer, qpc_ticks, slot_due, ticks_to_duration};
use crate::convert::Converter;
use crate::device::GraphicsDevice;
use crate::pool::{SharedTexture, TexturePool};
use crate::session::{Session, SessionOptions, close_frame, request_borderless_access};
use crate::{Context, Error};

/// Whether the mouse cursor is drawn into captured frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCapture {
    Shown,
    Hidden,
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
/// that calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingThread {
    /// Raise the calling thread to `THREAD_PRIORITY_HIGHEST` on its first
    /// call. The thread runs for a fraction of a millisecond per frame, so
    /// this costs a game nothing, and without it a machine with every core
    /// busy delivers slots tens to hundreds of milliseconds late (measured:
    /// p99 19-187 ms at normal priority against 0.7 ms raised).
    Highest,
    /// Leave the priority alone.
    Unchanged,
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
    /// nothing new was captured (or the slot was returned late) and no GPU
    /// work was done.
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
    /// Slots returned a whole slot or more late, as repeats, to catch up.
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
}

/// Captures the primary monitor as a constant-rate stream of NV12 textures.
#[derive(Debug)]
pub struct MonitorCapture {
    config: CaptureConfig,
    epoch: Epoch,
    timer: SlotTimer,
    /// Length of one slot in QPC ticks, for the catch-up test.
    slot_ticks: i64,
    next_index: u64,
    /// Id of the thread whose priority has been raised, 0 for none.
    paced_thread: u32,
    gpu: Gpu,
    device_lost: bool,
    /// When no session is running: the QPC time of the next attempt.
    retry_at: i64,
    pending_fault: Option<Fault>,
    stats: Stats,
    last_slot: SlotInfo,
}

/// How long to wait between attempts to restart a failed session.
const RETRY_TICKS: i64 = TICKS_PER_SECOND / 2;
/// How long `start` waits for the first captured frame so that slot 0 shows
/// the screen instead of black.
const FIRST_FRAME_TICKS: i64 = TICKS_PER_SECOND / 4;
/// Output textures created up front; the pool grows from here on demand.
const POOL_INITIAL: usize = 4;
/// Upper bound on output textures (about 5.5 MB each at 2560x1440). An
/// encoder with lookahead and B-frames holds a few dozen at most.
const POOL_CAPACITY: usize = 64;

impl MonitorCapture {
    /// Starts capturing the primary monitor.
    ///
    /// Waits up to a quarter of a second for the first captured frame, so the
    /// first slots normally show the screen rather than black. Slots that
    /// became due in the meantime are returned immediately by the first calls
    /// to [`next_frame`](Self::next_frame).
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedFormat`] for a format NV12 cannot carry, or the
    /// failing Direct3D call. A capture session that cannot start (monitor
    /// asleep, secure desktop) is *not* an error: black frames are produced
    /// until capture becomes possible.
    pub fn start(
        graphics: &GraphicsDevice,
        config: CaptureConfig,
        epoch: Epoch,
    ) -> Result<Self, Error> {
        validate(config.format)?;
        request_borderless_access();
        let mut capture = Self {
            config,
            epoch,
            timer: SlotTimer::new()?,
            slot_ticks: TICKS_PER_SECOND / i64::from(config.format.fps),
            next_index: 0,
            paced_thread: 0,
            gpu: Gpu::new(graphics, &config)?,
            device_lost: false,
            retry_at: 0,
            pending_fault: None,
            stats: Stats::default(),
            last_slot: SlotInfo::default(),
        };
        let deadline = qpc_ticks() + FIRST_FRAME_TICKS;
        let mut info = SlotInfo::default();
        loop {
            let now = qpc_ticks();
            capture.service(now, &mut info)?;
            if info.source_time.is_some() || now >= deadline || capture.gpu.session.is_none() {
                break;
            }
            capture.timer.wait_until(now + TICKS_PER_SECOND / 1000);
        }
        Ok(capture)
    }

    /// Blocks until the next output slot is due and returns it.
    ///
    /// Slot `n` is due `n / fps` seconds after the epoch, measured on the QPC
    /// clock at every call, so the stream cannot drift. Every index is
    /// returned exactly once, in order. When the caller arrives a whole slot
    /// or more late, the missed slots are returned at once as repeats.
    ///
    /// Nothing on this path allocates in this crate or blocks on anything but
    /// the slot timer, except when the output pool has to grow or a capture
    /// session is being rebuilt after an outage.
    ///
    /// Call it from one dedicated thread. Unless the tuning says otherwise,
    /// the first call raises that thread's priority (see [`PacingThread`]).
    ///
    /// # Errors
    ///
    /// Only [`Error::DeviceLost`]: the Direct3D device was removed. The slot
    /// counter does not advance; call
    /// [`replace_device`](Self::replace_device) and continue. Every other
    /// failure is handled internally by repeating the last good frame while
    /// the capture session is rebuilt.
    pub fn next_frame(&mut self) -> Result<Frame, Error> {
        self.raise_thread_priority();
        let index = self.next_index;
        let due = slot_due(self.epoch, index, self.config.format.fps);
        let now = self.timer.wait_until(due);
        if self.device_lost {
            return Err(Error::DeviceLost);
        }
        let lateness = now - due;
        let mut info = SlotInfo {
            lateness: ticks_to_duration(lateness),
            ..SlotInfo::default()
        };
        if lateness >= self.slot_ticks {
            // The following slot is already due: hand this one out as a
            // repeat without touching the GPU and catch up.
            self.stats.caught_up += 1;
        } else if let Err(error) = self.service(now, &mut info) {
            tracing::error!(%error, "Direct3D device lost; capture is waiting for a new device");
            self.device_lost = true;
            self.stats.device_losses += 1;
            return Err(Error::DeviceLost);
        }
        info.gpu_time = self.gpu.converter.take_gpu_time();

        let repeated = !std::mem::take(&mut self.gpu.fresh);
        self.stats.slots += 1;
        if repeated {
            self.stats.repeated += 1;
        } else {
            self.stats.converted += 1;
        }
        self.last_slot = info;
        self.next_index = index + 1;
        Ok(Frame {
            index,
            texture: self.gpu.last.clone(),
            repeated,
        })
    }

    /// Moves capture to a new device after [`Error::DeviceLost`] (or at any
    /// other time). The slot counter is kept; the first frame afterwards is
    /// black or the first picture captured on the new device, and is not
    /// marked repeated. Handles returned earlier belong to the old device.
    ///
    /// # Errors
    ///
    /// The failing Direct3D call; the capture then still needs a device.
    pub fn replace_device(&mut self, graphics: &GraphicsDevice) -> Result<(), Error> {
        self.gpu = Gpu::new(graphics, &self.config)?;
        self.device_lost = false;
        self.retry_at = 0;
        tracing::info!("capture moved to a new Direct3D device");
        Ok(())
    }

    /// Diagnostics for the slot most recently returned.
    #[must_use]
    pub fn last_slot(&self) -> SlotInfo {
        self.last_slot
    }

    /// Running totals since the capture started.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The configuration this capture was started with.
    #[must_use]
    pub fn config(&self) -> &CaptureConfig {
        &self.config
    }

    /// Number of NV12 output textures created so far on the current device.
    #[must_use]
    pub fn pool_textures(&self) -> usize {
        self.gpu.pool.len()
    }

    /// Makes the next slot behave as if the given failure had happened.
    /// For the probe and tests.
    #[doc(hidden)]
    pub fn inject_fault(&mut self, fault: Fault) {
        self.pending_fault = Some(fault);
    }

    /// Raises the calling thread's priority once per thread.
    fn raise_thread_priority(&mut self) {
        if self.config.tuning.pacing_thread != PacingThread::Highest {
            return;
        }
        // SAFETY: no arguments; reads the calling thread's id.
        let thread = unsafe { GetCurrentThreadId() };
        if thread == self.paced_thread {
            return;
        }
        self.paced_thread = thread;
        // SAFETY: the pseudo-handle from `GetCurrentThread` is always valid
        // for the calling thread.
        let raised = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        if let Err(error) = raised {
            tracing::warn!(%error, "the pacing thread's priority could not be raised");
        }
    }

    /// Everything a slot does besides waiting: watch for outages, take the
    /// newest captured frame and convert it. An `Err` means the device is
    /// lost; session-level failures are absorbed here.
    fn service(&mut self, now: i64, info: &mut SlotInfo) -> Result<(), Error> {
        let fault = self.pending_fault.take();
        if fault == Some(Fault::DeviceLost) {
            return Err(Error::DeviceLost);
        }
        // Once a second: a removed device makes draw calls silently do
        // nothing, and a monitor that stopped being the primary one never
        // raises `Closed`, so both are polled.
        let health_check = self
            .next_index
            .is_multiple_of(u64::from(self.config.format.fps));
        if health_check {
            self.gpu.graphics.check_alive()?;
        }

        let Some(session) = &self.gpu.session else {
            if now >= self.retry_at {
                self.restart_session(now)?;
            }
            return Ok(());
        };
        if fault == Some(Fault::ItemClosed) {
            session.mark_closed();
        }
        if session.is_closed() {
            tracing::warn!("capture item closed; restarting the session");
            self.stats.item_closed += 1;
            self.drop_session(now);
            return Ok(());
        }
        if health_check && !session.monitor_is_primary() {
            tracing::warn!("the captured monitor is no longer the primary; restarting the session");
            self.stats.session_failures += 1;
            self.drop_session(now);
            return Ok(());
        }

        let outcome = if fault == Some(Fault::SessionFailure) {
            Err(Error::UnexpectedTexture("injected session failure"))
        } else {
            self.gpu.capture_newest(info, &mut self.stats)
        };
        match outcome {
            Ok(()) => Ok(()),
            Err(error) if error.is_device_lost() => Err(error),
            Err(error) => {
                // A capture call failed. If that is because the device died,
                // say so; otherwise rebuild just the session.
                self.gpu.graphics.check_alive()?;
                tracing::warn!(%error, "capture session failed; restarting it");
                self.stats.session_failures += 1;
                self.drop_session(now);
                Ok(())
            }
        }
    }

    fn drop_session(&mut self, now: i64) {
        self.gpu.end_session();
        self.retry_at = now + RETRY_TICKS;
    }

    fn restart_session(&mut self, now: i64) -> Result<(), Error> {
        match Session::start(&self.gpu.graphics, &session_options(&self.config)) {
            Ok(session) => {
                self.gpu.session = Some(session);
                self.stats.session_restarts += 1;
                Ok(())
            }
            Err(error) if error.is_device_lost() => Err(error),
            Err(error) => {
                self.gpu.graphics.check_alive()?;
                tracing::debug!(%error, "capture session could not start yet");
                self.retry_at = now + RETRY_TICKS;
                Ok(())
            }
        }
    }
}

fn validate(format: OutputFormat) -> Result<(), Error> {
    let reject = |reason| {
        Err(Error::UnsupportedFormat {
            width: format.width,
            height: format.height,
            fps: format.fps,
            reason,
        })
    };
    if format.fps == 0 || format.fps > 1000 {
        return reject("the frame rate must be between 1 and 1000");
    }
    if format.width == 0 || format.height == 0 || format.width > 16384 || format.height > 16384 {
        return reject("the size must be between 2 and 16384 pixels");
    }
    if !format.width.is_multiple_of(2) || !format.height.is_multiple_of(2) {
        return reject("NV12 needs even dimensions");
    }
    Ok(())
}

fn session_options(config: &CaptureConfig) -> SessionOptions {
    SessionOptions {
        cursor: config.cursor,
        border: config.tuning.border,
        min_update_interval: config.tuning.min_update_interval,
        buffers: config.tuning.frame_pool_buffers,
    }
}

/// Everything that lives on one Direct3D device.
#[derive(Debug)]
struct Gpu {
    graphics: GraphicsDevice,
    converter: Converter,
    pool: TexturePool,
    session: Option<Session>,
    /// The captured frame behind `last`, kept open until the next conversion
    /// so its buffer cannot go back to the compositor while the GPU may
    /// still be reading it.
    held: Option<Direct3D11CaptureFrame>,
    /// The picture the current slot shows: the last conversion, or black.
    last: SharedTexture,
    /// True until `last` has been handed out once.
    fresh: bool,
}

impl Gpu {
    fn new(graphics: &GraphicsDevice, config: &CaptureConfig) -> Result<Self, Error> {
        let format = config.format;
        let converter = Converter::new(
            graphics,
            format.width,
            format.height,
            config.tuning.gpu_timing,
        )?;
        let mut pool = TexturePool::new(
            graphics.device(),
            format.width,
            format.height,
            POOL_INITIAL,
            POOL_CAPACITY,
        )?;
        let black = pool
            .acquire()?
            .ok_or(Error::UnexpectedTexture("the output pool has no capacity"))?;
        converter.clear_black(black.slot());
        let session = match Session::start(graphics, &session_options(config)) {
            Ok(session) => Some(session),
            Err(error) if error.is_device_lost() => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "capture session could not start; producing black until it can");
                None
            }
        };
        Ok(Self {
            graphics: graphics.clone(),
            converter,
            pool,
            session,
            held: None,
            last: black,
            fresh: true,
        })
    }

    /// Takes the newest captured frame, if any, and converts it into a
    /// pooled texture that becomes `last`.
    fn capture_newest(&mut self, info: &mut SlotInfo, stats: &mut Stats) -> Result<(), Error> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let (frame, arrivals) = session.take_newest()?;
        info.arrivals = arrivals;
        stats.source_frames += u64::from(arrivals);
        let Some(frame) = frame else {
            return Ok(());
        };
        stats.source_superseded += u64::from(arrivals - 1);
        let result = Self::convert_frame(
            &self.graphics,
            session,
            &mut self.converter,
            &mut self.pool,
            &mut self.held,
            &frame,
            stats,
        );
        match result {
            Ok(Some((texture, source_time))) => {
                self.last = texture;
                self.fresh = true;
                info.source_time = source_time;
                // The previous frame's conversion was flushed a whole slot
                // ago; its buffer can go back to the compositor now. The
                // new frame stays open until the next conversion.
                if let Some(previous) = self.held.replace(frame) {
                    close_frame(&previous);
                }
                Ok(())
            }
            Ok(None) => {
                close_frame(&frame);
                Ok(())
            }
            Err(error) => {
                close_frame(&frame);
                Err(error)
            }
        }
    }

    /// Ends the capture session, returning any frame still held.
    fn end_session(&mut self) {
        if let Some(frame) = self.held.take() {
            close_frame(&frame);
        }
        self.session = None;
    }

    fn convert_frame(
        graphics: &GraphicsDevice,
        session: &mut Session,
        converter: &mut Converter,
        pool: &mut TexturePool,
        held: &mut Option<Direct3D11CaptureFrame>,
        frame: &Direct3D11CaptureFrame,
        stats: &mut Stats,
    ) -> Result<Option<(SharedTexture, Option<i64>)>, Error> {
        let content = frame
            .ContentSize()
            .context("Direct3D11CaptureFrame::ContentSize")?;
        if session.needs_resize(content) {
            // The display mode changed. Give back every old buffer, then
            // recreate the pool at the new size. This frame still has the
            // old buffer size; the next one is right.
            if let Some(previous) = held.take() {
                close_frame(&previous);
            }
            session.resize(graphics, content)?;
            stats.pool_recreations += 1;
            return Ok(None);
        }
        let source = session.view(graphics, frame)?;
        let Some(target) = pool.acquire()? else {
            // Every output texture is held downstream. Keep the clock
            // running on the previous picture rather than stall.
            if stats.pool_exhausted.is_multiple_of(600) {
                tracing::warn!("all NV12 output textures are in use; repeating the last frame");
            }
            stats.pool_exhausted += 1;
            return Ok(None);
        };
        converter.convert(&source.view, source.width, source.height, target.slot())?;
        let source_time = frame.SystemRelativeTime().ok().map(|time| time.duration);
        Ok(Some((target, source_time)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_objects_can_move_between_threads() {
        fn assert_send<T: Send + 'static>() {}
        assert_send::<MonitorCapture>();
        assert_send::<Frame>();
        assert_send::<SharedTexture>();
        assert_send::<GraphicsDevice>();
    }

    #[test]
    fn odd_or_empty_formats_are_rejected() {
        let ok = OutputFormat::QHD_60;
        assert!(validate(ok).is_ok());
        assert!(validate(OutputFormat { width: 2559, ..ok }).is_err());
        assert!(validate(OutputFormat { height: 0, ..ok }).is_err());
        assert!(validate(OutputFormat { fps: 0, ..ok }).is_err());
    }
}
