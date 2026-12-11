//! The audio thread: captures, mixer and encoder.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rc_core::{Epoch, Packet, SyncPoint, Track};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::WaitForMultipleObjects;

use super::framer::{BlockEncoder, Framer};
use super::helpers::{f64_from_i64, f64_to_i64, report_ready};
use super::slot::{Placement, Slot};
use super::{
    AudioFault, AudioSource, AudioStats, BLOCK, Command, DEVICE_CHECK, DEVICE_RECHECK, Fallback,
    MAX_CATCH_UP_FRAMES, MIX_SLICE_FRAMES, PacketSink, PcmTap, PipelineOptions, RATE,
    SYSTEM_RETRY_MS, Shared, SystemCapture, WAIT_MS,
};
use crate::aac::{AacEncoder, FRAME_SAMPLES};
use crate::dsp::mixer::{Mixer, to_i16};
use crate::error::Error;
use crate::loopback::{
    CaptureTarget, DefaultDeviceWatch, LoopbackCapture, PreparedCapture, default_render_device_id,
};
use crate::sys::{ComGuard, MfGuard, MmcssGuard, ProcessWatch, qpc_now_ticks, ticks_to_frames};

mod game;

/// What the mixer does in one pass of the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advance {
    /// Mix up to `end` (not beyond the target, and one slice at most).
    Mix { end: i64 },
    /// Too far behind to fill with silence: continue at `resume`.
    Jump { resume: i64 },
}

/// Decides how the stream, mixed up to `out_pos`, moves towards `target`
/// (the position the mix latency behind now).
fn plan_advance(out_pos: i64, target: i64) -> Advance {
    if target - out_pos > MAX_CATCH_UP_FRAMES {
        // Blocks stay on multiples of 1024 frames.
        Advance::Jump {
            resume: target.div_euclid(BLOCK) * BLOCK,
        }
    } else {
        Advance::Mix {
            end: target.min(out_pos + MIX_SLICE_FRAMES),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameState {
    Off,
    /// Capturing, not yet faded in: waiting for its first packets.
    Starting(u32),
    /// Capturing; faded (or fading) in.
    Running(u32),
    /// Fading out; the capture is dropped once the fade has been mixed.
    Leaving(u32),
}

impl BlockEncoder for AacEncoder {
    fn encode(&mut self, pcm: &[i16], emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
        AacEncoder::encode(self, pcm, emit)
    }

    fn drain(&mut self, emit: &mut dyn FnMut(&[u8])) -> Result<(), Error> {
        AacEncoder::drain(self, emit)
    }
}

/// Hands packets to the application, and survives the application's
/// callback panicking.
struct Output {
    on_packet: PacketSink,
    pcm_tap: Option<PcmTap>,
    delivered: Arc<AtomicI64>,
    packets_out: u64,
    panicked: bool,
}

impl Output {
    fn deliver(&mut self, pts: i64, data: &[u8]) {
        if self.panicked {
            return;
        }
        let duration = u32::try_from(BLOCK).unwrap_or(1024);
        let packet = Packet {
            track: Track::Audio,
            pts,
            dts: pts,
            duration,
            sync: SyncPoint::Yes,
            data: Arc::from(data),
        };
        let end = packet.end_pts();
        let on_packet = &mut self.on_packet;
        if catch_unwind(AssertUnwindSafe(|| on_packet(packet))).is_err() {
            tracing::error!("the audio packet callback panicked; it will not be called again");
            self.panicked = true;
            return;
        }
        self.packets_out += 1;
        self.delivered.store(end, Ordering::Release);
    }

    fn tap(&mut self, pcm: &[i16]) {
        if self.panicked {
            return;
        }
        if let Some(tap) = self.pcm_tap.as_mut()
            && catch_unwind(AssertUnwindSafe(|| tap(pcm))).is_err()
        {
            tracing::error!("the PCM tap panicked; audio callbacks will not be called again");
            self.panicked = true;
        }
    }
}

type MakeEncoder = Box<dyn FnMut() -> Result<AacEncoder, Error>>;

struct Engine {
    epoch: i64,
    latency_frames: i64,
    system: Slot,
    game: Slot,
    game_state: GameState,
    /// The process of the running game capture.
    game_watch: Option<ProcessWatch>,
    /// The process opened for the latest request, until a capture of it
    /// starts.
    request_watch: Option<ProcessWatch>,
    game_started: Instant,
    /// A game capture that is set up and waits for the right moment to
    /// start, and since when.
    game_prepared: Option<(PreparedCapture, Instant)>,
    /// Since when the capture that is starting has not been wanted.
    starting_unwanted: Option<Instant>,
    /// Game pid that failed or exited; not retried until a new request.
    failed_pid: Option<u32>,
    requested: AudioSource,
    fallback: Option<Fallback>,
    mixer: Mixer,
    out_pos: i64,
    /// Whether the mixer has run (the first pass decides where the stream
    /// starts).
    started: bool,
    /// Whether the mixer is still catching up after this pass.
    behind: bool,
    pcm: Vec<i16>,
    framer: Framer<AacEncoder, MakeEncoder>,
    output: Output,
    shared: Arc<Mutex<Shared>>,
    stats: AudioStats,
    generation: u64,
    last_active: AudioSource,
    last_fault: Option<AudioFault>,
    timeline_break: Option<AudioFault>,
    system_capture: SystemCapture,
    system_retry_at: Instant,
    system_retry_step: usize,
    system_down_logged: bool,
    device_watch: Option<DefaultDeviceWatch>,
    next_device_check: Instant,
    /// Correction the game stream follows, ppm.
    game_rate_ppm: f64,
}

pub(super) struct Setup {
    pub(super) epoch: Epoch,
    pub(super) options: PipelineOptions,
    pub(super) initial: AudioSource,
    pub(super) initial_watch: Option<ProcessWatch>,
    pub(super) latency_frames: i64,
    pub(super) on_packet: PacketSink,
    pub(super) shared: Arc<Mutex<Shared>>,
    pub(super) delivered: Arc<AtomicI64>,
}

pub(super) fn audio_thread(
    setup: Setup,
    commands: &Receiver<Command>,
    stop: &AtomicBool,
    ready: &std::sync::mpsc::SyncSender<Result<Vec<u8>, Error>>,
) {
    let _mmcss = MmcssGuard::register();
    let com = match ComGuard::new() {
        Ok(c) => c,
        Err(e) => {
            report_ready(ready, Err(e));
            return;
        }
    };
    let mf = match MfGuard::new() {
        Ok(m) => m,
        Err(e) => {
            report_ready(ready, Err(e));
            return;
        }
    };
    let shared = Arc::clone(&setup.shared);
    let (mut engine, asc) = match Engine::new(setup) {
        Ok(e) => e,
        Err(e) => {
            report_ready(ready, Err(e));
            return;
        }
    };
    report_ready(ready, Ok(asc));
    // The engine contains no panicking code by design; if a bug makes it
    // panic anyway, the application must be able to find out.
    if catch_unwind(AssertUnwindSafe(|| engine.run(commands, stop))).is_err() {
        tracing::error!("the audio thread panicked");
        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
        s.fault = Some(AudioFault::ThreadPanicked);
        s.status.generation += 1;
    }
    drop(engine);
    drop(mf);
    drop(com);
}

impl Engine {
    fn new(setup: Setup) -> Result<(Self, Vec<u8>), Error> {
        let Setup {
            epoch,
            options,
            initial,
            initial_watch,
            latency_frames,
            on_packet,
            shared,
            delivered,
        } = setup;
        let encoder = AacEncoder::new()?;
        let asc = encoder.audio_specific_config().to_vec();
        let make: MakeEncoder = {
            let asc = asc.clone();
            Box::new(move || {
                let e = AacEncoder::new()?;
                if e.audio_specific_config() == asc.as_slice() {
                    Ok(e)
                } else {
                    Err(Error::UnexpectedEncoderFormat(
                        "a recreated encoder has a different configuration",
                    ))
                }
            })
        };
        let system_capture = options.system_capture;
        let device_watch = if system_capture == SystemCapture::DefaultEndpoint {
            match DefaultDeviceWatch::new() {
                Ok(w) => Some(w),
                Err(e) => {
                    tracing::warn!("no device notifications ({e}); polling instead");
                    None
                }
            }
        } else {
            None
        };
        let now = Instant::now();
        let engine = Self {
            epoch: epoch.qpc_ticks,
            latency_frames,
            system: Slot::new(system_capture.placement()),
            game: Slot::new(Placement::Counted),
            game_state: GameState::Off,
            game_watch: None,
            request_watch: initial_watch,
            game_started: now,
            game_prepared: None,
            starting_unwanted: None,
            failed_pid: None,
            requested: initial,
            fallback: None,
            mixer: Mixer::new(),
            out_pos: 0,
            started: false,
            behind: false,
            pcm: Vec::with_capacity(FRAME_SAMPLES * 2),
            framer: Framer::new(encoder, make),
            output: Output {
                on_packet,
                pcm_tap: options.pcm_tap,
                delivered,
                packets_out: 0,
                panicked: false,
            },
            shared,
            stats: AudioStats::default(),
            generation: 0,
            last_active: AudioSource::System,
            last_fault: None,
            timeline_break: None,
            system_capture,
            system_retry_at: now,
            system_retry_step: 0,
            system_down_logged: false,
            device_watch,
            next_device_check: now + DEVICE_CHECK,
            game_rate_ppm: 0.0,
        };
        Ok((engine, asc))
    }

    fn now_frames(&self) -> f64 {
        ticks_to_frames(qpc_now_ticks() - self.epoch, RATE)
    }

    fn run(&mut self, commands: &Receiver<Command>, stop: &AtomicBool) {
        loop {
            if !self.behind {
                self.wait();
            }
            while let Ok(cmd) = commands.try_recv() {
                self.on_command(cmd);
            }
            self.pump_system();
            self.launch_game();
            self.feed_rate();
            self.pump_game();
            self.reconcile();
            let stopping = stop.load(Ordering::Acquire);
            self.mix();
            self.publish();
            if stopping {
                break;
            }
        }
        self.finish();
    }

    fn wait(&self) {
        let mut handles: [HANDLE; 3] = [HANDLE::default(); 3];
        let mut n = 0;
        let events = [
            self.system.capture.as_ref().map(LoopbackCapture::event),
            self.game.capture.as_ref().map(LoopbackCapture::event),
            self.device_watch.as_ref().map(DefaultDeviceWatch::event),
        ];
        for event in events.into_iter().flatten() {
            if let Some(h) = handles.get_mut(n) {
                *h = event;
                n += 1;
            }
        }
        match handles.get(..n) {
            Some(hs) if !hs.is_empty() => {
                // SAFETY: the handles are owned by captures and the device
                // watch, which outlive this call (they are only dropped by
                // this thread).
                let _ = unsafe { WaitForMultipleObjects(hs, false, WAIT_MS) };
            }
            _ => std::thread::sleep(Duration::from_millis(u64::from(WAIT_MS))),
        }
    }

    /// Moves the endpoint capture to the default render device if that is
    /// no longer the one being captured. The old capture keeps running
    /// until the new one has started, so nothing is lost in between.
    fn follow_default_device(&mut self) {
        let Some(current) = self
            .system
            .capture
            .as_ref()
            .and_then(LoopbackCapture::device_id)
        else {
            return;
        };
        match default_render_device_id() {
            Ok(id) if id != current => {
                tracing::info!(old = current, new = id, "default render device changed");
                match LoopbackCapture::start(CaptureTarget::DefaultRenderEndpoint) {
                    Ok(c) => {
                        self.system.install(c, Placement::Stamped);
                        self.stats.device_changes += 1;
                    }
                    Err(e) => {
                        tracing::warn!("cannot capture the new default device yet: {e}");
                        self.next_device_check = Instant::now() + DEVICE_RECHECK;
                    }
                }
            }
            Ok(_) => {}
            // No default device at all: the capture fails by itself and
            // the retry loop takes over.
            Err(e) => tracing::debug!("cannot query the default render device: {e}"),
        }
    }

    fn pump_system(&mut self) {
        let now = Instant::now();
        if self.system_capture == SystemCapture::DefaultEndpoint {
            let notified = self
                .device_watch
                .as_ref()
                .is_some_and(DefaultDeviceWatch::take_changed);
            if notified {
                // A device appeared, went away or became the default:
                // whatever we were waiting for may be there now.
                self.system_retry_at = now;
                self.system_retry_step = 0;
            }
            if notified || now >= self.next_device_check {
                self.next_device_check = now + DEVICE_CHECK;
                self.follow_default_device();
            }
        }
        if self.system.capture.is_none() {
            if now < self.system_retry_at {
                return;
            }
            match LoopbackCapture::start(self.system_capture.target()) {
                Ok(c) => {
                    tracing::info!("system capture started");
                    self.system.install(c, self.system_capture.placement());
                    self.system_retry_step = 0;
                    self.system_down_logged = false;
                }
                Err(e) => {
                    if !self.system_down_logged {
                        tracing::warn!("system capture cannot start (recording silence): {e}");
                        self.system_down_logged = true;
                    }
                    let delay = SYSTEM_RETRY_MS
                        .get(self.system_retry_step)
                        .or(SYSTEM_RETRY_MS.last())
                        .copied()
                        .unwrap_or(1_000);
                    self.system_retry_step =
                        (self.system_retry_step + 1).min(SYSTEM_RETRY_MS.len());
                    self.system_retry_at = Instant::now() + Duration::from_millis(delay);
                    return;
                }
            }
        }
        if let Err(e) = self.system.pump(self.epoch, None) {
            tracing::warn!("system capture failed: {e}");
            self.system.uninstall();
            // Most often the device went away; its successor is usually
            // ready at once.
            self.system_retry_at = Instant::now();
            self.system_retry_step = 0;
        }
    }

    /// The game stream is the endpoint stream's audio, frame for frame, so
    /// it is resampled by the same ratio; see [`slot`].
    fn feed_rate(&mut self) {
        if self.system_capture == SystemCapture::DefaultEndpoint
            && self.system.track.aligner.write_pos().is_some()
        {
            self.game_rate_ppm = self.system.track.aligner.stats().correction_ppm;
        }
        self.game
            .track
            .aligner
            .set_external_rate(Some(self.game_rate_ppm));
        self.stats.game_rate_ppm = self.game_rate_ppm;
    }

    /// Mixes up to the position `latency` behind now, at most one slice.
    fn mix(&mut self) {
        let now = self.now_frames();
        let target = f64_to_i64(now) - self.latency_frames;
        let end = match plan_advance(self.out_pos, target) {
            Advance::Mix { end } => end,
            Advance::Jump { resume } => {
                if self.started {
                    self.break_timeline(resume);
                } else {
                    // The epoch is long past: the stream starts here
                    // instead of with that much silence.
                    self.out_pos = resume;
                    tracing::info!(start = resume, "audio starts late on the timeline");
                }
                target.min(resume + MIX_SLICE_FRAMES)
            }
        };
        self.started = true;
        self.behind = end < target;
        while self.out_pos < end {
            let k = self.out_pos;
            let s = self.system.track.ring.read(k);
            let g = self.game.track.ring.read(k);
            let gain = self.mixer.game_gain_at(k);
            if s.is_none() && gain < 1.0 {
                self.stats.silent_mix_frames_system += 1;
            }
            if g.is_none() && gain > 0.0 {
                self.stats.silent_mix_frames_game += 1;
            }
            let f = self.mixer.mix(k, s, g);
            self.pcm.push(to_i16(f[0]));
            self.pcm.push(to_i16(f[1]));
            self.out_pos += 1;
            if self.pcm.len() == FRAME_SAMPLES * 2 {
                self.encode_block(self.out_pos - BLOCK);
            }
        }
        self.mixer.discard_before(self.out_pos);
        self.stats.frames_out = self.out_pos;
        self.stats.qpc_frames = f64_from_i64(target + self.latency_frames);
    }

    /// The clock is further ahead than we fill with silence: jump to
    /// `resume`.
    fn break_timeline(&mut self, resume: i64) {
        let at = self.out_pos;
        if !self.pcm.is_empty() {
            let start = self.out_pos - i64::try_from(self.pcm.len() / 2).unwrap_or(0);
            self.pcm.resize(FRAME_SAMPLES * 2, 0);
            self.encode_block(start);
        }
        self.out_pos = resume;
        self.stats.timeline_breaks += 1;
        self.timeline_break = Some(AudioFault::TimelineDiscontinuity {
            at_frame: at,
            resume_frame: resume,
        });
        tracing::error!(
            at,
            resume,
            "audio timeline jumped (clock moved ahead by more than the catch-up limit)"
        );
        // Whatever the captures hold belongs to the time before the jump.
        self.system.track.reanchor();
        self.game.track.reanchor();
    }

    /// Encodes the full block in `pcm`, whose first frame is at `start`.
    fn encode_block(&mut self, start: i64) {
        self.output.tap(&self.pcm);
        let output = &mut self.output;
        self.framer
            .push(start, &self.pcm, &mut |pts, data| output.deliver(pts, data));
        self.pcm.clear();
    }

    fn finish(&mut self) {
        if !self.pcm.is_empty() {
            // Pad the last partial frame with silence.
            let start = self.out_pos - i64::try_from(self.pcm.len() / 2).unwrap_or(0);
            self.pcm.resize(FRAME_SAMPLES * 2, 0);
            self.encode_block(start);
        }
        let output = &mut self.output;
        self.framer
            .finish(&mut |pts, data| output.deliver(pts, data));
        self.publish();
    }

    fn active(&self) -> AudioSource {
        match self.game_state {
            GameState::Running(pid) => AudioSource::Game { pid },
            GameState::Starting(_) | GameState::Leaving(_) | GameState::Off => AudioSource::System,
        }
    }

    fn fault(&self) -> Option<AudioFault> {
        if self.output.panicked {
            Some(AudioFault::SinkPanicked)
        } else if self.timeline_break.is_some() {
            self.timeline_break
        } else if self.framer.encoder().is_none() {
            Some(AudioFault::EncoderUnavailable)
        } else {
            None
        }
    }

    fn publish(&mut self) {
        self.stats.system = self.system.track.stats;
        self.stats.game = self.game.track.stats;
        self.stats.packets_out = self.output.packets_out;
        self.stats.delivered_frames = self.output.delivered.load(Ordering::Acquire);
        let framer = self.framer.stats();
        self.stats.encoder_errors = framer.errors;
        self.stats.encoder_restarts = framer.restarts;
        self.stats.dropped_blocks = framer.dropped_blocks;
        let active = self.active();
        let fault = self.fault();
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if active != self.last_active
            || shared.status.fallback != self.fallback
            || fault != self.last_fault
        {
            self.generation += 1;
            self.last_active = active;
            self.last_fault = fault;
        }
        shared.status.active = active;
        shared.status.fallback = self.fallback;
        shared.status.generation = self.generation;
        shared.fault = fault;
        shared.stats = self.stats;
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn mix_end(a: Advance) -> Option<i64> {
        match a {
            Advance::Mix { end } => Some(end),
            Advance::Jump { .. } => None,
        }
    }

    #[test]
    fn catching_up_is_done_in_slices_and_bounded() {
        // Review finding: after a clock jump the mixer produced silence
        // for the whole jump in one go, however long, deaf to "stop".
        // Normal operation: up to the target.
        assert_eq!(plan_advance(1_000, 1_480), Advance::Mix { end: 1_480 });
        assert_eq!(plan_advance(1_000, 900), Advance::Mix { end: 900 });
        // Held up for 3 s: catch up 100 ms per pass, so the captures are
        // read (and "stop" is seen) in between.
        let mut pos = 0;
        let target = 144_000;
        let mut passes = 0;
        while pos < target {
            let end = mix_end(plan_advance(pos, target)).expect("3 s is caught up, not skipped");
            assert!(end - pos <= MIX_SLICE_FRAMES);
            pos = end;
            passes += 1;
        }
        assert_eq!(passes, 30);
        // Exactly the limit is still filled; beyond it the stream jumps to
        // a block boundary at or just before the target.
        assert!(matches!(
            plan_advance(0, MAX_CATCH_UP_FRAMES),
            Advance::Mix { .. }
        ));
        let target = 3 * 3_600 * 48_000 + 77;
        let resume = match plan_advance(5_000, target) {
            Advance::Jump { resume } => Some(resume),
            Advance::Mix { .. } => None,
        }
        .expect("hours of silence are not synthesised");
        assert_eq!(resume % BLOCK, 0);
        assert!(resume <= target && target - resume < BLOCK);
        // From there it is ordinary mixing again.
        assert_eq!(plan_advance(resume, target), Advance::Mix { end: target });
    }
}
