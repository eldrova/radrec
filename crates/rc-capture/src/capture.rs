//! The public capture object: slot pacing, frame selection and recovery.

use std::collections::VecDeque;
use std::time::Duration;

use rc_core::{Epoch, OutputFormat, TICKS_PER_SECOND};
use windows::Graphics::Capture::Direct3D11CaptureFrame;

use crate::clock::{SlotTimer, qpc_ticks, ticks_to_duration};
use crate::convert::{ConversionId, Converter};
use crate::device::GraphicsDevice;
use crate::pacing::{Pacer, SlotWork, first_slot_at_or_after};
use crate::pool::{SharedTexture, TexturePool};
use crate::priority::{RaisedThread, raised_during};
use crate::session::{Session, close_frame, frame_texture, request_borderless_access};
use crate::snapshot::Snapshot;
use crate::{Context, Error};

mod types;

pub use types::{
    Border, CaptureConfig, CursorCapture, Fault, FirstSlot, Frame, GpuTiming, PacingThread,
    SlotInfo, Stats, Tuning, UpdateWatch,
};

/// Captures the primary monitor as a constant-rate stream of NV12 textures.
#[derive(Debug)]
pub struct MonitorCapture {
    config: CaptureConfig,
    timer: SlotTimer,
    pacer: Pacer,
    /// The thread [`PacingThread::Highest`] raised; dropping it restores
    /// that thread's priority.
    raised: Option<RaisedThread>,
    gpu: Gpu,
    device_lost: bool,
    /// When no session is running: the QPC time of the next attempt.
    retry_at: i64,
    /// The QPC time of the next poll for a removed device or a monitor that
    /// stopped being the captured one.
    health_at: i64,
    /// How long a session may deliver nothing before it is replaced.
    silence_limit: i64,
    pending_fault: Option<Fault>,
    /// Whether whole-picture updates are counted.
    watch: UpdateWatch,
    stats: Stats,
    last_slot: SlotInfo,
}

/// How long to wait between attempts to restart a failed session.
const RETRY_TICKS: i64 = TICKS_PER_SECOND / 2;
/// How often a removed device and a changed target monitor are polled for.
const HEALTH_TICKS: i64 = TICKS_PER_SECOND;
/// How long a session may deliver no frame before it is replaced. A screen
/// that does not change delivers none either, so this is not an error, but
/// nothing else would ever notice a session that silently died. Replacing a
/// session takes 10 to 25 ms inside one `next_frame` call (measured), which
/// makes the following slot a few milliseconds late and no slot overdue,
/// and shows nothing on screen or in the stream, so a screen that does not
/// change simply pays that every 20 seconds.
const SILENCE_LIMIT_TICKS: i64 = 20 * TICKS_PER_SECOND;
/// How long `start` waits for the first captured frame so that slot 0 shows
/// the screen instead of black.
const FIRST_FRAME_TICKS: i64 = TICKS_PER_SECOND / 4;
/// Output textures created up front; the pool grows from here on demand.
const POOL_INITIAL: usize = 4;
/// Upper bound on output textures (about 5.5 MB each at 2560x1440). An
/// encoder with lookahead and B-frames holds a few dozen at most.
const POOL_CAPACITY: usize = 64;

impl MonitorCapture {
    /// Starts capturing the primary monitor with slot 0 as the first slot:
    /// [`start_at`](Self::start_at) with [`FirstSlot::Zero`].
    ///
    /// Use it when the capture starts together with the pipeline. To put a
    /// new capture into a pipeline that has been running for a while, use
    /// `start_at` with [`FirstSlot::Upcoming`] or [`FirstSlot::Index`]:
    /// with the pipeline's old epoch this function would hand out every
    /// slot since that epoch again, at once.
    ///
    /// # Errors
    ///
    /// As [`start_at`](Self::start_at).
    pub fn start(
        graphics: &GraphicsDevice,
        config: CaptureConfig,
        epoch: Epoch,
    ) -> Result<Self, Error> {
        Self::start_at(graphics, config, epoch, FirstSlot::Zero)
    }

    /// Starts capturing the primary monitor; `first` chooses the index of
    /// the first slot [`next_frame`](Self::next_frame) returns.
    ///
    /// Waits up to a quarter of a second for the first captured frame, so the
    /// first slots normally show the screen rather than black. With
    /// [`FirstSlot::Upcoming`] the first slot is chosen after that wait.
    ///
    /// May be called on any thread, including a single-threaded COM
    /// apartment such as a UI thread: it blocks that thread for its whole
    /// duration (about 50 ms plus the wait for the first frame) but needs no
    /// message loop to make progress, and the capture can be moved to
    /// another thread afterwards. `next_frame` has no apartment requirement
    /// either; it should simply not run on a thread that has other work.
    ///
    /// # Errors
    ///
    /// [`Error::UnsupportedFormat`] for a format NV12 cannot carry, or the
    /// failing Direct3D call. A capture session that cannot start (monitor
    /// asleep, secure desktop) is *not* an error: black frames are produced
    /// until capture becomes possible.
    pub fn start_at(
        graphics: &GraphicsDevice,
        config: CaptureConfig,
        epoch: Epoch,
        first: FirstSlot,
    ) -> Result<Self, Error> {
        validate(config.format)?;
        request_borderless_access();
        let fps = config.format.fps;
        let now = qpc_ticks();
        let first_index = match first {
            FirstSlot::Zero => 0,
            FirstSlot::Index(index) => index,
            FirstSlot::Upcoming => first_slot_at_or_after(epoch, now, fps),
        };
        let mut capture = Self {
            config,
            timer: SlotTimer::new()?,
            pacer: Pacer::new(epoch, fps, first_index, now),
            raised: None,
            gpu: Gpu::new(graphics, &config)?,
            device_lost: false,
            retry_at: 0,
            health_at: 0,
            silence_limit: SILENCE_LIMIT_TICKS,
            pending_fault: None,
            watch: UpdateWatch::Off,
            stats: Stats::default(),
            last_slot: SlotInfo::default(),
        };
        let deadline = qpc_ticks() + FIRST_FRAME_TICKS;
        let mut info = SlotInfo::default();
        loop {
            let now = qpc_ticks();
            capture.service(now, SlotWork::Capture, &mut info)?;
            if info.source_time.is_some() || now >= deadline || capture.gpu.session.is_none() {
                break;
            }
            capture.timer.wait_until(now + TICKS_PER_SECOND / 1000);
        }
        if first == FirstSlot::Upcoming {
            capture.pacer.skip_to(qpc_ticks());
        }
        Ok(capture)
    }

    /// Blocks until the next output slot is due and returns it.
    ///
    /// Slot `n` is due `n / fps` seconds after the epoch, measured on the QPC
    /// clock at every call, so the stream cannot drift. Every index is
    /// returned exactly once, in order.
    ///
    /// A caller that arrives late gets the overdue slots without waiting.
    /// An overdue slot repeats the previous picture, without GPU work, when
    /// the slot after it is due as well and a slot looked for a new picture
    /// less than one slot length ago. So a burst of overdue slots is one
    /// capture followed by repeats, the slot that brings the caller level
    /// with the clock always looks for the newest picture, and a caller that
    /// needs longer than a slot for every call still gets a new picture
    /// with every call: a lower effective frame rate, never a frozen
    /// picture. The outage checks run in every slot, overdue or not.
    ///
    /// Nothing on this path allocates in this crate or blocks on anything but
    /// the slot timer, except when the output pool has to grow or a capture
    /// session is being rebuilt after an outage.
    ///
    /// Call it from one dedicated thread. Unless the tuning says otherwise,
    /// the first call raises that thread's priority until the capture is
    /// dropped (see [`PacingThread`]).
    ///
    /// # Errors
    ///
    /// Only [`Error::DeviceLost`]: the Direct3D device was removed. The slot
    /// counter does not advance; call
    /// [`replace_device`](Self::replace_device) and continue. Until then
    /// every further call blocks until the next slot boundary and fails
    /// again, so a caller that retries in a loop wakes once per slot instead
    /// of spinning. Every other failure is handled internally by repeating
    /// the last good frame while the capture session is rebuilt.
    pub fn next_frame(&mut self) -> Result<Frame, Error> {
        if self.device_lost {
            let boundary = self.pacer.retry_due(qpc_ticks());
            self.wait_until(boundary);
            return Err(Error::DeviceLost);
        }
        let index = self.pacer.next_index();
        let due = self.pacer.due();
        let now = self.wait_until(due);
        let mut info = SlotInfo {
            lateness: ticks_to_duration(now - due),
            ..SlotInfo::default()
        };
        let work = self.pacer.work(now);
        if let Err(error) = self.service(now, work, &mut info) {
            tracing::error!(%error, "Direct3D device lost; capture is waiting for a new device");
            self.device_lost = true;
            self.stats.device_losses += 1;
            return Err(Error::DeviceLost);
        }
        if work == SlotWork::Repeat {
            self.stats.caught_up += 1;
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
        self.pacer.advance();
        Ok(Frame {
            index,
            texture: self.gpu.last.clone(),
            repeated,
        })
    }

    /// The index the next successful [`next_frame`](Self::next_frame) call
    /// returns. Pass it to [`FirstSlot::Index`] to continue this capture's
    /// sequence with a new one.
    #[must_use]
    pub fn next_index(&self) -> u64 {
        self.pacer.next_index()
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
        self.health_at = 0;
        tracing::info!("capture moved to a new Direct3D device");
        Ok(())
    }

    /// Queues a copy of the picture the slot most recently returned shows,
    /// at the captured resolution and untouched (BGRA8, before the NV12
    /// conversion), and hands it out to be read back on another thread.
    ///
    /// Costs one GPU copy and one event query, on this call only. Returns
    /// `None` when there is no captured picture to copy: the capture has not
    /// received one yet, or its session is being rebuilt (the stream then
    /// shows black or a repeat of an older picture), or the device is lost.
    ///
    /// # Errors
    ///
    /// The failing Direct3D call. The capture itself is not affected.
    pub fn snapshot(&mut self) -> Result<Option<Snapshot>, Error> {
        if self.device_lost {
            return Ok(None);
        }
        self.gpu.snapshot()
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

    /// Starts or stops counting [`Stats::whole_updates`]. Cheap to call on
    /// every slot; survives session restarts and [`Self::replace_device`].
    pub fn watch_updates(&mut self, watch: UpdateWatch) {
        self.watch = watch;
    }

    /// Makes the next slot behave as if the given failure had happened.
    /// For the probe and tests.
    #[doc(hidden)]
    pub fn inject_fault(&mut self, fault: Fault) {
        self.pending_fault = Some(fault);
    }

    /// Changes how long a session may deliver no frame before it is
    /// replaced (20 seconds unless set). For the probe and tests.
    #[doc(hidden)]
    pub fn set_silence_limit(&mut self, limit: Duration) {
        self.silence_limit = i64::try_from(limit.as_nanos() / 100).unwrap_or(i64::MAX);
    }

    /// Sleeps until `due` (QPC ticks) with the thread priority the tuning
    /// asks for and returns the QPC time it woke at.
    fn wait_until(&mut self, due: i64) -> i64 {
        match self.config.tuning.pacing_thread {
            PacingThread::Unchanged => self.timer.wait_until(due),
            PacingThread::Highest => {
                if !self.raised.as_ref().is_some_and(RaisedThread::is_current) {
                    // `next_frame` moved to this thread (or this is the first
                    // call). Dropping the old value first gives the thread
                    // that was raised before its own priority back.
                    self.raised = None;
                    self.raised = Some(RaisedThread::raise_current());
                }
                self.timer.wait_until(due)
            }
            PacingThread::HighestWhileWaiting => {
                let now = qpc_ticks();
                if due <= now {
                    // An overdue slot: no wait, so nothing to be punctual for.
                    return now;
                }
                raised_during(|| self.timer.wait_until(due))
            }
        }
    }

    /// Everything a slot does besides waiting: watch for outages and, when
    /// `work` says so, take the newest captured frame and convert it. An
    /// `Err` means the device is lost; session-level failures are absorbed
    /// here.
    fn service(&mut self, now: i64, work: SlotWork, info: &mut SlotInfo) -> Result<(), Error> {
        let fault = self.pending_fault.take();
        if fault == Some(Fault::DeviceLost) {
            return Err(Error::DeviceLost);
        }
        // Once a second by the clock, not by slot count, so that a caller
        // that is behind is checked as often as one that keeps up: a removed
        // device makes draw calls silently do nothing, and a monitor that
        // stopped being the captured one never raises `Closed`, so both are
        // polled.
        let health_check = now >= self.health_at;
        if health_check {
            self.health_at = now + HEALTH_TICKS;
            self.gpu.graphics.check_alive()?;
        }

        let Some(session) = &mut self.gpu.session else {
            if now >= self.retry_at {
                self.restart_session(now)?;
            }
            return Ok(());
        };
        match fault {
            Some(Fault::ItemClosed) => session.mark_closed(),
            Some(Fault::SilentSession) => session.mute(),
            _ => {}
        }
        if session.is_closed() {
            tracing::warn!("capture item closed; restarting the session");
            self.stats.item_closed += 1;
            self.drop_session(now);
            return Ok(());
        }
        if health_check && !session.monitor_is_target() {
            tracing::warn!(
                "the captured monitor is no longer the one to capture; restarting the session"
            );
            self.stats.session_failures += 1;
            self.drop_session(now);
            return Ok(());
        }

        let outcome = if fault == Some(Fault::SessionFailure) {
            Err(Error::UnexpectedTexture("injected session failure"))
        } else if work == SlotWork::Capture {
            self.pacer.captured(now);
            self.gpu
                .capture_newest(now, info, self.watch, &mut self.stats)
        } else {
            // Not looking for a picture, but a frame the GPU has finished
            // with since the last slot can still go back to the compositor.
            self.gpu.release_finished();
            Ok(())
        };
        match outcome {
            Ok(()) => {}
            Err(error) if error.is_device_lost() => return Err(error),
            Err(error) => {
                // A capture call failed. If that is because the device died,
                // say so; otherwise rebuild just the session.
                self.gpu.graphics.check_alive()?;
                tracing::warn!(%error, "capture session failed; restarting it");
                self.stats.session_failures += 1;
                self.drop_session(now);
                return Ok(());
            }
        }
        let silent = self
            .gpu
            .session
            .as_ref()
            .map_or(0, |session| session.silent_for(now));
        if work == SlotWork::Capture && silent >= self.silence_limit {
            self.replace_silent_session(now, silent)?;
        }
        Ok(())
    }

    fn drop_session(&mut self, now: i64) {
        self.gpu.end_session();
        self.retry_at = now + RETRY_TICKS;
    }

    fn restart_session(&mut self, now: i64) -> Result<(), Error> {
        match Session::start(&self.gpu.graphics, &self.config) {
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

    /// The watchdog: the session has delivered no frame for the silence
    /// limit. Either the screen did not change or the session died without
    /// saying so; the two cannot be told apart and a new session is cheap,
    /// so it is replaced either way. The new session is started before the
    /// old one ends: the monitor is never without a capture session, so the
    /// compositor has no reason to change how it presents (a game would
    /// show that as a hitch).
    fn replace_silent_session(&mut self, now: i64, silent: i64) -> Result<(), Error> {
        match Session::start(&self.gpu.graphics, &self.config) {
            Ok(session) => {
                self.gpu.end_session();
                self.gpu.session = Some(session);
                self.stats.session_restarts += 1;
                self.stats.watchdog_restarts += 1;
                tracing::debug!(
                    silent_ms = silent / 10_000,
                    "no captured frame for a long time; capture session replaced"
                );
                Ok(())
            }
            Err(error) if error.is_device_lost() => Err(error),
            Err(error) => {
                self.gpu.graphics.check_alive()?;
                // Capture cannot start right now (secure desktop, display
                // asleep), which also explains the silence. Keep the old
                // session and look again after another silence limit.
                tracing::debug!(%error, "a silent capture session could not be replaced yet");
                if let Some(session) = &mut self.gpu.session {
                    session.restart_silence(now);
                }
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

/// Everything that lives on one Direct3D device.
#[derive(Debug)]
struct Gpu {
    graphics: GraphicsDevice,
    converter: Converter,
    pool: TexturePool,
    session: Option<Session>,
    /// Captured frames whose buffers have not gone back to the compositor,
    /// oldest first. The newest is the frame behind `last`: it stays open
    /// until its successor has been converted, which is what limits the
    /// compositor to one screen copy per output frame (see [`Tuning`]). The
    /// older ones are only still here when the GPU had not finished reading
    /// them at that point; each goes back as soon as it has.
    held: VecDeque<HeldFrame>,
    /// The picture the current slot shows: the last conversion, or black.
    last: SharedTexture,
    /// True until `last` has been handed out once.
    fresh: bool,
}

/// A captured frame that has been converted, and the conversion that reads
/// its buffer.
#[derive(Debug)]
struct HeldFrame {
    frame: Direct3D11CaptureFrame,
    conversion: ConversionId,
}

/// Room for every buffer a frame pool can have, so `Gpu::held` never grows.
const HELD_CAPACITY: usize = 9;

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
        let session = match Session::start(graphics, config) {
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
            held: VecDeque::with_capacity(HELD_CAPACITY),
            last: black,
            fresh: true,
        })
    }

    /// Takes the newest captured frame, if any, and converts it into a
    /// pooled texture that becomes `last`.
    fn capture_newest(
        &mut self,
        now: i64,
        info: &mut SlotInfo,
        watch: UpdateWatch,
        stats: &mut Stats,
    ) -> Result<(), Error> {
        self.release_finished();
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let (frame, arrivals) = session.take_newest(now)?;
        info.arrivals = arrivals;
        stats.source_frames += u64::from(arrivals);
        let Some(frame) = frame else {
            return Ok(());
        };
        stats.source_superseded += u64::from(arrivals - 1);
        if watch == UpdateWatch::On && session.changed_most(&frame) {
            stats.whole_updates += 1;
        }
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
            Ok(Some((texture, source_time, conversion))) => {
                self.last = texture;
                self.fresh = true;
                info.source_time = source_time;
                // The new frame stays open until the next conversion. The
                // previous one goes back to the compositor now, provided the
                // GPU has finished the conversion that reads it: normally it
                // was flushed a whole slot ago and is long done.
                self.held.push_back(HeldFrame { frame, conversion });
                if !self.release_finished() {
                    stats.release_deferred += 1;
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

    /// See [`MonitorCapture::snapshot`]. The frame behind `last` is the
    /// newest held one. It goes back to the compositor once its successor has
    /// been converted and the GPU has passed its mark, so the mark is moved
    /// behind the copy: the compositor cannot reuse the buffer while the copy
    /// still reads it.
    fn snapshot(&mut self) -> Result<Option<Snapshot>, Error> {
        let Some(held) = self.held.back_mut() else {
            return Ok(None);
        };
        let texture = frame_texture(&held.frame)?;
        let snapshot = Snapshot::copy(&self.graphics, &texture)?;
        held.conversion = self.converter.mark();
        Ok(Some(snapshot))
    }

    /// Returns to the compositor every superseded frame whose conversion the
    /// GPU has completed, oldest first, and reports whether only the newest
    /// frame is still held. Never waits: a frame the GPU is still reading
    /// stays open, which leaves the compositor without a free buffer, so
    /// under a GPU stall capture slows down to what the GPU gets done
    /// instead of handing the compositor a buffer that is being read.
    fn release_finished(&mut self) -> bool {
        while self.held.len() > 1 {
            let finished = self
                .held
                .front()
                .is_none_or(|held| self.converter.is_finished(held.conversion));
            if !finished {
                return false;
            }
            if let Some(held) = self.held.pop_front() {
                close_frame(&held.frame);
            }
        }
        true
    }

    /// Ends the capture session, returning every frame still held. The
    /// session's buffers are not reused by anyone after this, and Direct3D
    /// keeps a texture alive for as long as queued commands refer to it.
    fn end_session(&mut self) {
        for held in self.held.drain(..) {
            close_frame(&held.frame);
        }
        self.session = None;
    }

    fn convert_frame(
        graphics: &GraphicsDevice,
        session: &mut Session,
        converter: &mut Converter,
        pool: &mut TexturePool,
        held: &mut VecDeque<HeldFrame>,
        frame: &Direct3D11CaptureFrame,
        stats: &mut Stats,
    ) -> Result<Option<(SharedTexture, Option<i64>, ConversionId)>, Error> {
        let content = frame
            .ContentSize()
            .context("Direct3D11CaptureFrame::ContentSize")?;
        if session.needs_resize(content) {
            // The display mode changed. Give back every old buffer, then
            // recreate the pool at the new size (the old buffers are
            // discarded with it, not refilled). This frame still has the
            // old buffer size; the next one is right.
            for previous in held.drain(..) {
                close_frame(&previous.frame);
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
        let conversion =
            converter.convert(&source.view, source.width, source.height, target.slot())?;
        let source_time = frame.SystemRelativeTime().ok().map(|time| time.duration);
        Ok(Some((target, source_time, conversion)))
    }
}

#[cfg(test)]
mod tests;
