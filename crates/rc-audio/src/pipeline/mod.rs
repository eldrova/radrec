//! The audio pipeline: an endpoint and a process-loopback capture, timeline alignment,
//! crossfading mixer and AAC encoder, all on one MMCSS "Pro Audio" thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rc_core::{AudioCodec, AudioTrackConfig, Epoch, Packet};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::WaitForMultipleObjects;

use crate::aac::{AacEncoder, BITRATE, ENCODER_DELAY, FRAME_SAMPLES};
use crate::dsp::mixer::{Mixer, to_i16};
use crate::dsp::stamp::StampModel;
use crate::dsp::xcorr::LagEstimator;
use crate::error::Error;
use crate::loopback::{CaptureTarget, LoopbackCapture, LoopbackMode, default_render_device_id};
use crate::sys::{ComGuard, MfGuard, MmcssGuard, ProcessWatch, qpc_now_ticks, ticks_to_frames};

mod helpers;
mod slot;
mod types;

use helpers::{diff_mono, f64_from_i64, f64_to_i64, packet_emitter, report_ready};
use slot::Slot;
pub use types::{
    AudioSource, AudioStats, AudioStatus, Fallback, PcmTap, PipelineOptions, SourceStats,
    SystemCapture,
};

const RATE: u32 = rc_core::AUDIO_SAMPLE_RATE;
/// Crossfade length: 30 ms.
const FADE_FRAMES: i64 = 1_440;
/// A game capture is faded in this far after it was aligned, so the fade
/// lands on data placed with the new offset: 10 ms.
const FADE_IN_MARGIN_FRAMES: f64 = 480.0;
/// Longest wait for the first alignment before fading the game in anyway
/// (a silent game cannot be aligned, and there is nothing to misalign).
const FADE_IN_TIMEOUT: Duration = Duration::from_secs(1);
/// Game/system cross-correlation window: 4096 frames (85 ms).
const CAL_WINDOW: usize = 4096;
/// Largest game/system offset searched: 40 ms.
const CAL_MAX_LAG: usize = 1920;
/// Search radius once calibrated: 2 ms.
const CAL_TRACK_RADIUS: usize = 96;
/// Minimum normalised correlation for a calibration to count.
/// 0.12 accepts a game 15 dB below the rest of the system audio; the
/// peak-uniqueness test in the estimator guards against false peaks.
const CAL_MIN_RHO: f32 = 0.12;
/// Calibration attempts: every 100 ms until the first success, then every
/// 2 s to follow any residual drift.
const CAL_FIRST_INTERVAL: Duration = Duration::from_millis(100);
const CAL_TRACK_INTERVAL: Duration = Duration::from_secs(2);
/// Ring capacity: 2^15 frames = 683 ms, well above the mix latency.
const RING_LOG2: u32 = 15;
/// How long to wait before retrying a failed system capture.
const SYSTEM_RETRY: Duration = Duration::from_secs(1);
/// How often to check whether the default render endpoint changed.
const DEVICE_CHECK: Duration = Duration::from_secs(1);
/// Longest wait for capture events before the loop runs anyway.
const WAIT_MS: u32 = 10;

#[derive(Debug)]
struct Shared {
    status: AudioStatus,
    stats: AudioStats,
}

/// The running audio pipeline. Dropping it stops capture, flushes the
/// encoder (the last packets are delivered before `drop` returns) and joins
/// the thread.
pub struct AudioPipeline {
    commands: Sender<AudioSource>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    config: AudioTrackConfig,
}

impl std::fmt::Debug for AudioPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPipeline")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

type PacketSink = Box<dyn FnMut(Packet) + Send>;

impl AudioPipeline {
    /// Starts capturing system audio, aligned to `epoch`. Every AAC frame is
    /// passed to `on_packet` on the audio thread; keep it short.
    pub fn start(epoch: Epoch, on_packet: PacketSink) -> Result<Self, Error> {
        Self::start_with(epoch, PipelineOptions::default(), on_packet)
    }

    /// [`AudioPipeline::start`] with options.
    pub fn start_with(
        epoch: Epoch,
        options: PipelineOptions,
        on_packet: PacketSink,
    ) -> Result<Self, Error> {
        let initial = options.initial_source.unwrap_or(AudioSource::System);
        let shared = Arc::new(Mutex::new(Shared {
            status: AudioStatus {
                requested: initial,
                active: AudioSource::System,
                fallback: None,
                generation: 0,
            },
            stats: AudioStats::default(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let thread = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("rc-audio".into())
                .spawn(move || {
                    audio_thread(
                        epoch, options, initial, on_packet, cmd_rx, shared, stop, ready_tx,
                    );
                })
                .map_err(Error::ThreadStart)?
        };
        let asc: Vec<u8> = match ready_rx.recv() {
            Ok(Ok(asc)) => asc,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(Error::ThreadExited);
            }
        };
        let config = AudioTrackConfig {
            sample_rate: RATE,
            channels: rc_core::AUDIO_CHANNELS,
            samples_per_frame: u32::try_from(FRAME_SAMPLES).unwrap_or(1024),
            encoder_delay: ENCODER_DELAY,
            bitrate: BITRATE,
            codec: AudioCodec::AacLc {
                audio_specific_config: Arc::from(asc.as_slice()),
            },
        };
        Ok(Self {
            commands: cmd_tx,
            shared,
            stop,
            thread: Some(thread),
            config,
        })
    }

    /// Switches the recorded source with a short crossfade.
    pub fn set_source(&self, source: AudioSource) {
        if let Ok(mut s) = self.shared.lock() {
            s.status.requested = source;
        }
        if self.commands.send(source).is_err() {
            tracing::warn!(?source, "audio thread has exited; source change ignored");
        }
    }

    /// The track description for the muxer.
    #[must_use]
    pub fn track_config(&self) -> AudioTrackConfig {
        self.config.clone()
    }

    /// What is being captured right now.
    #[must_use]
    pub fn status(&self) -> AudioStatus {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
    }

    /// Running diagnostics.
    #[must_use]
    pub fn stats(&self) -> AudioStats {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameState {
    Off,
    /// Capturing, not yet faded in: waiting for the first alignment
    /// measurement (or its timeout) so the fade lands on aligned data.
    Starting(u32),
    /// Capturing; faded (or fading) in.
    Running(u32),
    /// Fading out; the capture is dropped once the fade has been mixed.
    Leaving(u32),
}

struct Engine {
    epoch: i64,
    latency_frames: i64,
    system: Slot,
    game: Slot,
    game_state: GameState,
    game_watch: Option<ProcessWatch>,
    /// Game pid that failed or exited; not retried until a new request.
    failed_pid: Option<u32>,
    requested: AudioSource,
    fallback: Option<Fallback>,
    mixer: Mixer,
    out_pos: i64,
    pcm: Vec<i16>,
    encoder: AacEncoder,
    frame_index: i64,
    on_packet: PacketSink,
    pcm_tap: Option<PcmTap>,
    shared: Arc<Mutex<Shared>>,
    stats: AudioStats,
    generation: u64,
    last_active: AudioSource,
    system_retry_at: Option<Instant>,
    system_capture: SystemCapture,
    next_device_check: Instant,
    estimator: LagEstimator,
    cal_game: Vec<f32>,
    cal_system: Vec<f32>,
    /// Whether the current game capture has been aligned at least once.
    calibrated: bool,
    next_calibration: Instant,
    fade_in_deadline: Instant,
}

#[expect(
    clippy::too_many_arguments,
    reason = "thread entry point; the arguments are moved in once"
)]
fn audio_thread(
    epoch: Epoch,
    options: PipelineOptions,
    initial: AudioSource,
    on_packet: PacketSink,
    commands: Receiver<AudioSource>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    ready: std::sync::mpsc::SyncSender<Result<Vec<u8>, Error>>,
) {
    let _mmcss = MmcssGuard::register();
    let com = match ComGuard::new() {
        Ok(c) => c,
        Err(e) => {
            report_ready(&ready, Err(e));
            return;
        }
    };
    let mf = match MfGuard::new() {
        Ok(m) => m,
        Err(e) => {
            report_ready(&ready, Err(e));
            return;
        }
    };
    let mut engine = match Engine::new(epoch, options, initial, on_packet, shared) {
        Ok(e) => e,
        Err(e) => {
            report_ready(&ready, Err(e));
            return;
        }
    };
    report_ready(&ready, Ok(engine.encoder.audio_specific_config().to_vec()));
    engine.run(&commands, &stop);
    drop(engine);
    drop(mf);
    drop(com);
}

impl Engine {
    fn new(
        epoch: Epoch,
        options: PipelineOptions,
        initial: AudioSource,
        on_packet: PacketSink,
        shared: Arc<Mutex<Shared>>,
    ) -> Result<Self, Error> {
        let encoder = AacEncoder::new()?;
        let mut system = Slot::new();
        let mut game = Slot::new();
        game.stamps = Some(StampModel::default());
        let system_capture = options.system_capture;
        system.install(LoopbackCapture::start(system_capture.target())?);
        let latency_ms = i64::from(options.latency_ms.unwrap_or(150));
        Ok(Self {
            epoch: epoch.qpc_ticks,
            latency_frames: latency_ms * i64::from(RATE) / 1000,
            system,
            game,
            game_state: GameState::Off,
            game_watch: None,
            failed_pid: None,
            requested: initial,
            fallback: None,
            mixer: Mixer::new(),
            out_pos: 0,
            pcm: Vec::with_capacity(FRAME_SAMPLES * 2),
            encoder,
            frame_index: 0,
            on_packet,
            pcm_tap: options.pcm_tap,
            shared,
            stats: AudioStats::default(),
            generation: 0,
            last_active: AudioSource::System,
            system_retry_at: None,
            system_capture,
            next_device_check: Instant::now() + DEVICE_CHECK,
            estimator: LagEstimator::new(),
            cal_game: Vec::with_capacity(CAL_WINDOW),
            cal_system: Vec::with_capacity(CAL_WINDOW + 2 * CAL_MAX_LAG),
            calibrated: false,
            next_calibration: Instant::now(),
            fade_in_deadline: Instant::now(),
        })
    }

    fn now_frames(&self) -> f64 {
        ticks_to_frames(qpc_now_ticks() - self.epoch, RATE)
    }

    fn run(&mut self, commands: &Receiver<AudioSource>, stop: &AtomicBool) {
        loop {
            self.wait();
            while let Ok(src) = commands.try_recv() {
                if src != self.requested {
                    self.stats.source_switches += 1;
                }
                self.requested = src;
                self.failed_pid = None;
                if matches!(src, AudioSource::System) {
                    self.fallback = None;
                }
            }
            self.pump_system();
            self.feed_drift_forward();
            self.pump_game();
            self.calibrate_game();
            self.reconcile();
            let stopping = stop.load(Ordering::Acquire);
            self.mix_until(self.now_frames() - f64_from_i64(self.latency_frames));
            self.publish();
            if stopping {
                break;
            }
        }
        self.finish();
    }

    fn wait(&self) {
        let mut handles: [HANDLE; 2] = [HANDLE::default(); 2];
        let mut n = 0;
        for slot in [&self.system, &self.game] {
            if let Some(c) = &slot.capture
                && let Some(h) = handles.get_mut(n)
            {
                *h = c.event();
                n += 1;
            }
        }
        match handles.get(..n) {
            Some(hs) if !hs.is_empty() => {
                // SAFETY: the handles are owned by captures that outlive this
                // call (they are only dropped by this thread).
                let _ = unsafe { WaitForMultipleObjects(hs, false, WAIT_MS) };
            }
            _ => std::thread::sleep(Duration::from_millis(u64::from(WAIT_MS))),
        }
    }

    /// Drops the endpoint capture if the default render device changed, so
    /// the next pump re-opens it on the new device.
    fn check_default_device(&mut self) {
        if self.system_capture != SystemCapture::DefaultEndpoint
            || Instant::now() < self.next_device_check
        {
            return;
        }
        self.next_device_check = Instant::now() + DEVICE_CHECK;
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
                self.system.capture = None;
                self.system_retry_at = None;
                self.stats.device_changes += 1;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("cannot query the default render device: {e}"),
        }
    }

    fn pump_system(&mut self) {
        self.check_default_device();
        if self.system.capture.is_none() {
            let due = self.system_retry_at.is_none_or(|t| Instant::now() >= t);
            if !due {
                return;
            }
            match LoopbackCapture::start(self.system_capture.target()) {
                Ok(c) => {
                    tracing::info!("system capture restarted");
                    self.system.install(c);
                    self.system_retry_at = None;
                }
                Err(e) => {
                    tracing::warn!("system capture restart failed: {e}");
                    self.system_retry_at = Some(Instant::now() + SYSTEM_RETRY);
                    return;
                }
            }
        }
        if let Err(e) = self.system.pump(self.epoch) {
            tracing::warn!("system capture failed: {e}");
            self.system.capture = None;
            self.system_retry_at = Some(Instant::now() + SYSTEM_RETRY);
        }
    }

    fn pump_game(&mut self) {
        let pid = match self.game_state {
            GameState::Starting(p) | GameState::Running(p) | GameState::Leaving(p) => p,
            GameState::Off => return,
        };
        let result = self.game.pump(self.epoch);
        if let Err(e) = result {
            tracing::warn!(pid, "game capture failed: {e}");
            self.game.capture = None;
            self.fall_back(Fallback::GameCaptureLost { pid });
            return;
        }
        if matches!(
            self.game_state,
            GameState::Running(_) | GameState::Starting(_)
        ) && self
            .game_watch
            .as_ref()
            .is_some_and(ProcessWatch::has_exited)
        {
            tracing::info!(pid, "game process exited; falling back to system audio");
            self.fall_back(Fallback::GameExited { pid });
        }
    }

    /// Fades back to system audio as early as the game's data ends.
    fn fall_back(&mut self, reason: Fallback) {
        let pid = match reason {
            Fallback::GameCaptureFailed { pid }
            | Fallback::GameCaptureLost { pid }
            | Fallback::GameExited { pid } => pid,
        };
        self.fallback = Some(reason);
        self.failed_pid = Some(pid);
        match self.game_state {
            GameState::Running(p) => {
                let data_end = self.game.aligner.write_pos().unwrap_or(self.out_pos);
                let now = f64_to_i64(self.now_frames());
                let at = data_end.min(now).max(self.out_pos);
                self.mixer.fade_game(at, 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            GameState::Starting(_) => self.retire_game(),
            GameState::Leaving(_) | GameState::Off => {}
        }
    }

    /// The endpoint capture's timestamps follow the device clock, so its
    /// aligner learns the device drift; process-loopback timestamps do not,
    /// so the game stream borrows it.
    fn feed_drift_forward(&mut self) {
        if self.system_capture != SystemCapture::DefaultEndpoint {
            return;
        }
        let ppm = self.system.aligner.stats().correction_ppm;
        if let Some(m) = self.game.stamps.as_mut() {
            m.set_rate_ppm(ppm);
        }
        self.stats.game_rate_ppm = ppm;
    }

    /// Measures where the game's sound sits in the system stream and moves
    /// the game timestamps onto it.
    fn calibrate_game(&mut self) {
        if self.system_capture != SystemCapture::DefaultEndpoint
            || self.game.capture.is_none()
            || Instant::now() < self.next_calibration
        {
            return;
        }
        self.next_calibration = Instant::now()
            + if self.calibrated {
                CAL_TRACK_INTERVAL
            } else {
                CAL_FIRST_INTERVAL
            };
        let (Some(sys_end), Some(game_end)) = (
            self.system.aligner.write_pos(),
            self.game.aligner.write_pos(),
        ) else {
            return;
        };
        let lag = i64::try_from(CAL_MAX_LAG).unwrap_or(0);
        let window = i64::try_from(CAL_WINDOW).unwrap_or(0);
        let end = (sys_end - lag).min(game_end) - 16;
        let start = end - window;
        if start < 0 {
            return;
        }
        // Mono, first-differenced: the difference whitens the spectrum so
        // broadband detail, which has a unique correlation peak, outweighs
        // bass and held tones, which correlate equally at every period.
        if !diff_mono(&self.game.ring, start..end, &mut self.cal_game)
            || !diff_mono(
                &self.system.ring,
                start - lag..end + lag,
                &mut self.cal_system,
            )
        {
            return;
        }
        let hint = self.calibrated.then_some((0.0, CAL_TRACK_RADIUS));
        let Some(est) = self.estimator.estimate(
            &self.cal_game,
            &self.cal_system,
            CAL_MAX_LAG,
            hint,
            CAL_MIN_RHO,
        ) else {
            return;
        };
        // The measured lag is of where the samples were placed. The aligner
        // is still steering towards the stamps by its residual error (it
        // places packets `filtered_error` frames early), so only the rest is
        // a stamp offset error. Correcting the full lag would count the
        // residual twice and make the two loops oscillate.
        let correction = est.lag - self.game.aligner.stats().filtered_error;
        if let Some(m) = self.game.stamps.as_mut() {
            m.adjust_offset(correction);
            self.stats.game_offset_ms = m.offset() / 48.0;
        }
        if !self.calibrated {
            tracing::info!(
                lag_ms = est.lag / 48.0,
                rho = est.rho,
                "game stream aligned"
            );
        }
        self.calibrated = true;
        self.stats.calibrations += 1;
        self.stats.last_calibration_lag_ms = est.lag / 48.0;
        self.stats.last_calibration_rho = est.rho;
    }

    fn fade_pos_now(&self) -> i64 {
        f64_to_i64(self.now_frames()).max(self.out_pos)
    }

    fn reconcile(&mut self) {
        // Retire a faded-out game capture once the fade has been mixed.
        if let GameState::Leaving(_) = self.game_state {
            let ramp = self.mixer.game_ramp();
            if ramp.target() == 0.0 && ramp.settled_at(self.out_pos) {
                self.retire_game();
            }
        }
        // Fade a new capture in once it is aligned (or alignment timed out).
        if let GameState::Starting(p) = self.game_state
            && self.requested == (AudioSource::Game { pid: p })
            && (self.calibrated || Instant::now() >= self.fade_in_deadline)
        {
            if !self.calibrated {
                tracing::info!(
                    pid = p,
                    "game not aligned yet (silent?); fading in unaligned"
                );
            }
            let at = f64_to_i64(self.now_frames() + FADE_IN_MARGIN_FRAMES).max(self.out_pos);
            self.mixer.fade_game(at, 1.0, FADE_FRAMES);
            self.game_state = GameState::Running(p);
        }
        match (self.requested, self.game_state) {
            (AudioSource::System, GameState::Starting(_)) => self.retire_game(),
            (AudioSource::Game { pid }, GameState::Starting(p)) if p != pid => self.retire_game(),
            (AudioSource::System, GameState::Running(p)) => {
                self.mixer.fade_game(self.fade_pos_now(), 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            (AudioSource::Game { pid }, GameState::Running(p)) if p != pid => {
                self.mixer.fade_game(self.fade_pos_now(), 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            (AudioSource::Game { pid }, GameState::Leaving(p))
                if p == pid && self.failed_pid != Some(pid) && self.game.capture.is_some() =>
            {
                self.mixer.fade_game(self.fade_pos_now(), 1.0, FADE_FRAMES);
                self.game_state = GameState::Running(p);
            }
            (AudioSource::Game { pid }, GameState::Off) if self.failed_pid != Some(pid) => {
                self.start_game(pid);
            }
            _ => {}
        }
    }

    /// Drops the game capture (it must be silent in the mix by now).
    fn retire_game(&mut self) {
        self.game.capture = None;
        self.game.ring.clear();
        self.game_watch = None;
        self.game_state = GameState::Off;
    }

    fn start_game(&mut self, pid: u32) {
        match LoopbackCapture::start(CaptureTarget::Process {
            pid,
            mode: LoopbackMode::IncludeTree,
        }) {
            Ok(c) => {
                self.game.install(c);
                self.calibrated = false;
                self.next_calibration = Instant::now();
                self.game_watch = match ProcessWatch::open(pid) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        tracing::warn!(pid, "cannot watch game process: {e}");
                        None
                    }
                };
                self.fade_in_deadline = Instant::now() + FADE_IN_TIMEOUT;
                self.game_state = GameState::Starting(pid);
                self.fallback = None;
                tracing::info!(pid, "game capture started");
            }
            Err(e) => {
                tracing::warn!(pid, "game capture failed to start: {e}");
                self.fallback = Some(Fallback::GameCaptureFailed { pid });
                self.failed_pid = Some(pid);
            }
        }
    }

    fn mix_until(&mut self, target: f64) {
        let target = f64_to_i64(target.floor());
        while self.out_pos < target {
            let k = self.out_pos;
            let s = self.system.ring.read(k);
            let g = self.game.ring.read(k);
            let gain = self.mixer.game_ramp().at(k);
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
                self.encode_block();
            }
        }
        self.stats.frames_out = self.out_pos;
        self.stats.qpc_frames = f64_from_i64(target + self.latency_frames);
    }

    fn encode_block(&mut self) {
        if let Some(tap) = self.pcm_tap.as_mut() {
            tap(&self.pcm);
        }
        let mut emit = packet_emitter(
            &mut self.on_packet,
            &mut self.frame_index,
            &mut self.stats.packets_out,
        );
        if let Err(e) = self.encoder.encode(&self.pcm, &mut emit) {
            tracing::error!("AAC encode failed: {e}");
        }
        self.pcm.clear();
    }

    fn finish(&mut self) {
        if !self.pcm.is_empty() {
            // Pad the last partial frame with silence.
            self.pcm.resize(FRAME_SAMPLES * 2, 0);
            self.encode_block();
        }
        {
            let mut emit = packet_emitter(
                &mut self.on_packet,
                &mut self.frame_index,
                &mut self.stats.packets_out,
            );
            if let Err(e) = self.encoder.drain(&mut emit) {
                tracing::error!("AAC drain failed: {e}");
            }
        }
        self.publish();
    }

    fn active(&self) -> AudioSource {
        match self.game_state {
            GameState::Running(pid) => AudioSource::Game { pid },
            GameState::Starting(_) | GameState::Leaving(_) | GameState::Off => AudioSource::System,
        }
    }

    fn publish(&mut self) {
        self.stats.system = self.system.stats;
        self.stats.game = self.game.stats;
        let active = self.active();
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if active != self.last_active || shared.status.fallback != self.fallback {
            self.generation += 1;
            self.last_active = active;
        }
        shared.status.active = active;
        shared.status.fallback = self.fallback;
        shared.status.generation = self.generation;
        shared.stats = self.stats;
    }
}
