//! The video thread: owns the Direct3D device, the monitor capture and the AV1 encoder, and
//! turns one captured frame per 60 Hz slot into packets for the [`Router`].
//!
//! ```text
//! loop:  next_frame ─▶ submit(texture, slot, keep-alive) ─▶ poll… ─▶ feed.packet(packet)
//! ```
//!
//! The thread runs at raised priority and waits for nothing but the slot timer and the
//! encoder: packets go to the router through a [`Feed`], which never blocks; settings, the
//! key-frame request and a screenshot request are read from atomics; statistics are published
//! with a `try_lock`. A screenshot costs this thread one GPU copy on the slot after the
//! request (see [`super::screenshots`]) and nothing on any other slot.
//! Where each pass of the loop spends its time is measured ([`super::phases`]).
//!
//! # Slots
//!
//! Slot `n` is due `n / 60` s after the engine's epoch and becomes the frame with
//! `pts = n * 1000`. A capture that starts at any time after the epoch (the first one, one
//! rebuilt after a failure, one started by a new video thread after a panic) begins with the
//! slot that is due next, never with slot 0: the slots that passed are simply not part of the
//! stream.
//!
//! # Failure handling
//!
//! * **Encoder overloaded**: one frame is dropped. Packet timestamps come from the slot number,
//!   so the next packet is simply two frames after the previous one, and the muxers and the
//!   replay buffer honour timestamps rather than counting frames.
//! * **Any other encoder error, or the capture reporting a lost device**: the encoder is
//!   dropped, a new device and encoder are built and the capture is moved to the new device,
//!   with back-off, for as long as it takes. Slots whose time has passed are skipped, not
//!   encoded.
//! * **The loop stood still for longer than [`policy::TIMELINE_GAP`]** (the machine slept, the
//!   process was frozen): the router is told ([`Router::gap`]), the capture is started again
//!   at the present and the stage is rebuilt. Nothing is encoded for the slots in between.
//! * **A different sequence header after a rebuild**: the router empties the replay buffer and
//!   ends running recordings (see [`TrackChange::Replaced`]).
//! * **A key frame was asked for and the encoder broke before taking it**: the request is a
//!   counter in the router that this thread compares with what it has served, so it is still
//!   there for the next encoder, or the next video thread.
//! * **A panic**: caught at the thread boundary and reported; the controller starts a new
//!   video thread, which continues at the present slot.

mod worker;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_amf::EncoderStats;
use rc_capture::{CursorCapture, UpdateWatch, qpc_ticks};

use self::worker::Worker;
use super::gpu_priority;
use super::phases::{PhaseClock, PhaseStats};
use super::router::{Feed, Router};
use super::screenshots::{ShotJob, ShotSender};
use super::timeline::Timeline;
use crate::config::Quality;

/// The settings the video stage is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSettings {
    pub cursor: CursorCapture,
    pub quality: Quality,
}

impl VideoSettings {
    /// One number for an atomic: the quality level's position, and a bit for the cursor.
    fn pack(self) -> u32 {
        let quality = Quality::ALL
            .iter()
            .position(|quality| *quality == self.quality)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0);
        let cursor = u32::from(self.cursor == CursorCapture::Shown);
        quality << 1 | cursor
    }

    fn unpack(packed: u32) -> Self {
        let quality = usize::try_from(packed >> 1)
            .ok()
            .and_then(|index| Quality::ALL.get(index).copied())
            .unwrap_or_default();
        Self {
            cursor: if packed & 1 == 1 {
                CursorCapture::Shown
            } else {
                CursorCapture::Hidden
            },
            quality,
        }
    }
}

/// Failures the diagnostics mode can inject to exercise the recovery paths.
#[cfg(feature = "diagnostics")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFault {
    /// Passed to the capture stage (`DeviceLost`, `ItemClosed`, `SessionFailure`).
    Capture(rc_capture::Fault),
    /// Behave as if the encoder returned a fatal error.
    Encoder,
    /// Panic on the video thread.
    Panic,
    /// Stand still for this long, as the thread does while the machine sleeps.
    Freeze(Duration),
    /// Die of an access violation on the video thread.
    Crash,
}

/// What the controller reads to know how the video stage is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStatus {
    /// Frames are being encoded.
    pub up: bool,
    /// Consecutive failed attempts to (re)build the stage.
    pub failures: u32,
    /// Set when the thread has ended.
    pub exit: Option<VideoExit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoExit {
    /// Asked to stop.
    Stopped,
    /// Panicked; the panic hook has logged where.
    Panicked,
}

/// Counters for diagnostics, refreshed once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoStats {
    /// Frames the encoder accepted.
    pub submitted: u64,
    /// Frames dropped because the encoder could not take them in time.
    pub overloaded: u64,
    /// Slots not encoded because they were delivered too late (see `policy::frame_action`).
    pub skipped_late: u64,
    /// Times the device and encoder were rebuilt after a failure.
    pub rebuilds: u64,
    /// Times the stage was restarted after standing still for longer than the timeline
    /// tolerates.
    pub gaps: u64,
    /// Worst lateness of an encoded slot, in microseconds.
    pub max_lateness_us: u64,
    /// Input textures the encoder holds right now.
    pub encoder_holds: u64,
    pub pool_textures: usize,
    pub phases: PhaseStats,
    pub capture: rc_capture::Stats,
    pub encoder: EncoderStats,
    pub gpu: Option<gpu_priority::Outcome>,
}

const EXIT_STOPPED: u8 = 1;
const EXIT_PANICKED: u8 = 2;

#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    /// The settings the controller wants, packed ([`VideoSettings::pack`]).
    wanted: AtomicU32,
    /// Whether the capture counts whole-picture updates ([`VideoHandle::watch_updates`]).
    watch: AtomicBool,
    /// A screenshot is waiting in `shot`: the one thing the frame loop reads on every slot.
    shot_wanted: AtomicBool,
    shot: Mutex<Option<(ShotJob, ShotSender)>>,
    /// QPC time of the thread's last sign of life.
    alive_at: AtomicI64,
    up: AtomicBool,
    failures: AtomicU32,
    /// 0 while the thread runs.
    exit: AtomicU8,
    submitted: AtomicU64,
    overloaded: AtomicU64,
    skipped_late: AtomicU64,
    rebuilds: AtomicU64,
    gaps: AtomicU64,
    stats: Mutex<VideoStats>,
}

impl Shared {
    fn touch(&self) {
        self.alive_at.store(qpc_ticks(), Ordering::Release);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn wanted(&self) -> VideoSettings {
        VideoSettings::unpack(self.wanted.load(Ordering::Acquire))
    }

    fn watch(&self) -> UpdateWatch {
        if self.watch.load(Ordering::Relaxed) {
            UpdateWatch::On
        } else {
            UpdateWatch::Off
        }
    }
}

/// The running video thread. Dropping the handle asks the thread to stop and does not wait
/// for it: a thread that is stuck in a driver call must not take its owner with it.
#[derive(Debug)]
pub struct VideoHandle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    #[cfg(feature = "diagnostics")]
    faults: std::sync::mpsc::SyncSender<VideoFault>,
}

impl VideoHandle {
    /// Starts the video thread.
    ///
    /// `next_slot` is the first slot index this timeline has not encoded yet; it is shared
    /// with every video thread of the engine so a new one never repeats a slot. `on_change`
    /// is called on the video thread whenever [`VideoHandle::status`] changes and must only
    /// wake somebody up.
    pub fn spawn(
        timeline: Timeline,
        settings: VideoSettings,
        router: Arc<Router>,
        next_slot: Arc<AtomicU64>,
        on_change: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            wanted: AtomicU32::new(settings.pack()),
            watch: AtomicBool::new(false),
            shot_wanted: AtomicBool::new(false),
            shot: Mutex::new(None),
            alive_at: AtomicI64::new(qpc_ticks()),
            up: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            exit: AtomicU8::new(0),
            submitted: AtomicU64::new(0),
            overloaded: AtomicU64::new(0),
            skipped_late: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
            stats: Mutex::new(VideoStats::default()),
        });
        #[cfg(feature = "diagnostics")]
        let (faults, fault_receiver) = std::sync::mpsc::sync_channel(8);
        let thread_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rc-video".into())
            .spawn(move || {
                let mut worker = Worker {
                    timeline,
                    feed: Feed::video(Arc::clone(&router)),
                    router,
                    shared: thread_shared,
                    next_slot,
                    on_change: Box::new(on_change),
                    key_served: 0,
                    phases: PhaseClock::default(),
                    #[cfg(feature = "diagnostics")]
                    faults: fault_receiver,
                };
                // The panic hook logs the panic itself; here it only must not vanish.
                let exit = match catch_unwind(AssertUnwindSafe(|| worker.run())) {
                    Ok(()) => EXIT_STOPPED,
                    Err(_) => EXIT_PANICKED,
                };
                worker.shared.up.store(false, Ordering::Release);
                worker.shared.exit.store(exit, Ordering::Release);
                (worker.on_change)();
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
            #[cfg(feature = "diagnostics")]
            faults,
        })
    }

    /// Changes the cursor setting (the capture session is restarted, the encoder keeps
    /// running) or the quality level (the encoder is replaced, device and capture keep
    /// running). Takes effect on the next frame, or when the stage is next up.
    pub fn set(&self, settings: VideoSettings) {
        self.shared.wanted.store(settings.pack(), Ordering::Release);
    }

    /// Starts or stops counting whole-picture updates in the capture statistics
    /// ([`rc_capture::Stats::whole_updates`]). Takes effect on the next frame.
    pub fn watch_updates(&self, watch: UpdateWatch) {
        self.shared
            .watch
            .store(watch == UpdateWatch::On, Ordering::Relaxed);
    }

    /// Asks for a copy of the picture of the next slot, delivered to `writer`. Returns `false`
    /// when the previous request has not been taken yet.
    pub fn screenshot(&self, job: ShotJob, writer: ShotSender) -> bool {
        let mut shot = self
            .shared
            .shot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if shot.is_some() {
            return false;
        }
        *shot = Some((job, writer));
        self.shared.shot_wanted.store(true, Ordering::Release);
        true
    }

    #[cfg(feature = "diagnostics")]
    pub fn inject(&self, fault: VideoFault) {
        if self.faults.try_send(fault).is_err() {
            tracing::warn!(?fault, "the video thread takes no faults right now");
        }
    }

    pub fn status(&self) -> VideoStatus {
        VideoStatus {
            up: self.shared.up.load(Ordering::Acquire),
            failures: self.shared.failures.load(Ordering::Acquire),
            exit: match self.shared.exit.load(Ordering::Acquire) {
                0 => None,
                EXIT_PANICKED => Some(VideoExit::Panicked),
                _ => Some(VideoExit::Stopped),
            },
        }
    }

    /// QPC time of the thread's last sign of life.
    pub fn alive_at(&self) -> i64 {
        self.shared.alive_at.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> VideoStats {
        let mut stats = *self
            .shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        stats.submitted = self.shared.submitted.load(Ordering::Relaxed);
        stats.overloaded = self.shared.overloaded.load(Ordering::Relaxed);
        stats.skipped_late = self.shared.skipped_late.load(Ordering::Relaxed);
        stats.rebuilds = self.shared.rebuilds.load(Ordering::Relaxed);
        stats.gaps = self.shared.gaps.load(Ordering::Relaxed);
        stats
    }

    /// Asks the thread to stop; it drains the encoder into the router first.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
    }

    /// Waits up to `timeout` for the thread to end after [`VideoHandle::stop`]. Returns
    /// whether it did.
    pub fn wait(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.shared.exit.load(Ordering::Acquire) == 0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // The thread has passed its last statement that matters; joining is immediate.
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the video thread could not be joined");
        }
        true
    }
}

impl Drop for VideoHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_the_atomic() {
        for quality in Quality::ALL {
            for cursor in [CursorCapture::Shown, CursorCapture::Hidden] {
                let settings = VideoSettings { cursor, quality };
                assert_eq!(VideoSettings::unpack(settings.pack()), settings);
            }
        }
        // A number no setting packs to still gives usable settings.
        assert_eq!(VideoSettings::unpack(u32::MAX).quality, Quality::default());
    }
}
