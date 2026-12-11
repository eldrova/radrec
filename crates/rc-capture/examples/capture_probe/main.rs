//! Runs the real monitor capture and reports what it did.
//!
//! ```text
//! capture_probe [--seconds N] [--label TEXT]
//!     tuning:   [--interval-us N] [--buffers N] [--gpu-timing on|off]
//!               [--priority library|library-wait|normal|above|highest|time-critical]
//!     session:  [--cursor on|off] [--border on|off]
//!     start:    [--start-at zero|upcoming|INDEX] [--epoch-age SECONDS]
//!               [--apartment sta|mta]         COM apartment of the calling thread
//!     consumer: [--hold N]            keep N handles alive like an encoder would
//!     output:   [--dump N] [--crop X,Y,W,H] [--csv FILE]     (written to out\)
//!     outages:  [--fault device-lost|item-closed|session|silent@SECONDS]...
//!               [--silence-limit MILLISECONDS]  watchdog limit (library: 20 s)
//!               [--stall MILLISECONDS@SECONDS]
//!               [--lost-hold MILLISECONDS]    after a lost device, retry
//!                                             `next_frame` naively this long
//!     overload: [--slow-caller MIN-MAX@SECONDS+SECONDS]       sleep MIN..MAX ms
//!                                             after every call, like a slow encoder
//!               [--slow-policy naive|skip-late]  skip-late: no sleep for slots
//!                                             more than 100 ms late (the app's rule)
//!               [--cpu-load THREADS@SECONDS+SECONDS]          busy threads
//!               [--work SPIN_US+BLOCK_US]     after every call: spin, sleep, spin,
//!                                             like an encoder that briefly blocks
//!               [--mode WIDTHxHEIGHT@SECONDS+SECONDS]         temporary display mode
//!     checks:   [--cursor-check] [--border-check] [--border-watch]
//! ```
//!
//! The report covers, per run: new versus repeated slots, index continuity
//! and drift against QPC, the lateness distribution of slot delivery, the
//! cadence of the captured content, GPU time per conversion, CPU time of the
//! capture thread, and every recovery event.

#![expect(unsafe_code, reason = "thread times, priorities and GDI are FFI")]

mod image;
mod screen;

use std::collections::VecDeque;
use std::error::Error;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rc_capture::{
    Border, CaptureConfig, CursorCapture, Fault, FirstSlot, GpuTiming, GraphicsDevice,
    MonitorCapture, PacingThread, SharedTexture, Stats, epoch_now, qpc_ticks, read_nv12,
};
use rc_core::{Epoch, OutputFormat};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessHandleCount, GetThreadPriority,
    SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::System::WindowsProgramming::{QueryProcessCycleTime, QueryThreadCycleTime};

use crate::image::Crop;

const TICKS_PER_MS: f64 = 10_000.0;

#[derive(Debug)]
struct Options {
    seconds: u64,
    label: String,
    config: CaptureConfig,
    /// A priority the probe sets itself, instead of the library's default.
    priority: Option<THREAD_PRIORITY>,
    hold: usize,
    dump: u64,
    crop: Option<Crop>,
    csv: Option<String>,
    faults: Vec<(Fault, f64)>,
    stall: Option<(u64, f64)>,
    /// How long to call `next_frame` in a naive loop after a lost device.
    lost_hold: Duration,
    slow_caller: Option<SlowCaller>,
    cpu_load: Option<(usize, f64, f64)>,
    /// Caller work after every call: spin, block, spin (microseconds).
    work: Option<(u64, u64)>,
    first: FirstSlot,
    /// How far in the past the epoch lies when the capture starts.
    epoch_age: f64,
    silence_limit: Option<Duration>,
    apartment: Option<Apartment>,
    mode: Option<(u32, u32, f64, f64)>,
    cursor_check: bool,
    border_check: bool,
    border_watch: bool,
}

/// The COM apartment the probe's main thread joins before starting capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Apartment {
    SingleThreaded,
    MultiThreaded,
}

/// Where the run sits on the clock.
#[derive(Debug, Clone, Copy)]
struct Timeline {
    /// The capture's epoch (QPC ticks).
    epoch: i64,
    /// When the run began (QPC ticks): the zero of every `@SECONDS` option
    /// and of the event log. The epoch, unless `--epoch-age` moved that into
    /// the past.
    origin: i64,
    /// Index of the first slot in the log.
    base: u64,
    fps: u32,
}

impl Timeline {
    /// When the slot at `offset` in the log is due.
    fn due(&self, offset: usize) -> i64 {
        let index = self.base + u64::try_from(offset).unwrap_or(0);
        self.epoch + i64::try_from(index * 10_000_000 / u64::from(self.fps)).unwrap_or(i64::MAX)
    }

    /// Seconds from the start of the run to a QPC time.
    fn seconds(&self, ticks: i64) -> f64 {
        ticks_ms(ticks - self.origin) / 1000.0
    }
}

/// A caller that is slower than the slot rate for a while.
#[derive(Debug, Clone, Copy)]
struct SlowCaller {
    min_ms: u64,
    max_ms: u64,
    start: f64,
    length: f64,
    policy: SlowPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlowPolicy {
    /// Every slot costs the caller the sleep.
    Naive,
    /// Slots delivered more than 100 ms late cost nothing (the application
    /// does not encode them).
    SkipLate,
}

/// `A@B+C` as (A, B, C).
fn at_window<'a>(
    text: &'a str,
    usage: &'static str,
) -> Result<(&'a str, f64, f64), Box<dyn Error>> {
    let (what, when) = text.split_once('@').ok_or(usage)?;
    let (start, length) = when.split_once('+').ok_or(usage)?;
    Ok((what, start.parse()?, length.parse()?))
}

fn on_off(text: &str) -> Result<bool, Box<dyn Error>> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!("expected on or off, got {other}").into()),
    }
}

fn parse_options() -> Result<Options, Box<dyn Error>> {
    let mut options = Options {
        seconds: 10,
        label: String::new(),
        config: CaptureConfig::new(OutputFormat::QHD_60, CursorCapture::Shown),
        priority: None,
        hold: 0,
        dump: 0,
        crop: None,
        csv: None,
        faults: Vec::new(),
        stall: None,
        lost_hold: Duration::ZERO,
        slow_caller: None,
        cpu_load: None,
        work: None,
        first: FirstSlot::Zero,
        epoch_age: 0.0,
        silence_limit: None,
        apartment: None,
        mode: None,
        cursor_check: false,
        border_check: false,
        border_watch: false,
    };
    options.config.tuning.gpu_timing = GpuTiming::On;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => options.seconds = value()?.parse()?,
            "--label" => options.label = value()?,
            "--interval-us" => {
                options.config.tuning.min_update_interval =
                    Duration::from_micros(value()?.parse()?);
            }
            "--buffers" => options.config.tuning.frame_pool_buffers = value()?.parse()?,
            "--gpu-timing" => {
                options.config.tuning.gpu_timing = if on_off(&value()?)? {
                    GpuTiming::On
                } else {
                    GpuTiming::Off
                };
            }
            "--priority" => {
                let text = value()?;
                options.config.tuning.pacing_thread = PacingThread::Highest;
                options.priority = match text.as_str() {
                    "library" => None,
                    "library-wait" => {
                        options.config.tuning.pacing_thread = PacingThread::HighestWhileWaiting;
                        None
                    }
                    "normal" => Some(THREAD_PRIORITY_NORMAL),
                    "above" => Some(THREAD_PRIORITY_ABOVE_NORMAL),
                    "highest" => Some(THREAD_PRIORITY_HIGHEST),
                    "time-critical" => Some(THREAD_PRIORITY_TIME_CRITICAL),
                    other => return Err(format!("unknown priority {other}").into()),
                };
                if options.priority.is_some() {
                    options.config.tuning.pacing_thread = PacingThread::Unchanged;
                }
            }
            "--start-at" => {
                options.first = match value()?.as_str() {
                    "zero" => FirstSlot::Zero,
                    "upcoming" => FirstSlot::Upcoming,
                    index => FirstSlot::Index(index.parse()?),
                };
            }
            "--epoch-age" => options.epoch_age = value()?.parse()?,
            "--silence-limit" => {
                options.silence_limit = Some(Duration::from_millis(value()?.parse()?));
            }
            "--apartment" => {
                options.apartment = Some(match value()?.as_str() {
                    "sta" => Apartment::SingleThreaded,
                    "mta" => Apartment::MultiThreaded,
                    other => return Err(format!("unknown apartment {other}").into()),
                });
            }
            "--work" => {
                let text = value()?;
                let (spin, block) = text
                    .split_once('+')
                    .ok_or("--work wants SPIN_US+BLOCK_US")?;
                options.work = Some((spin.parse()?, block.parse()?));
            }
            "--border-watch" => options.border_watch = true,
            "--cursor" => {
                options.config.cursor = if on_off(&value()?)? {
                    CursorCapture::Shown
                } else {
                    CursorCapture::Hidden
                };
            }
            "--border" => {
                options.config.tuning.border = if on_off(&value()?)? {
                    Border::Shown
                } else {
                    Border::Hidden
                };
            }
            "--hold" => options.hold = value()?.parse()?,
            "--dump" => options.dump = value()?.parse()?,
            "--crop" => {
                let text = value()?;
                let parts: Vec<u32> = text.split(',').map(str::parse).collect::<Result<_, _>>()?;
                let [x, y, width, height] = parts[..] else {
                    return Err("--crop wants X,Y,W,H".into());
                };
                options.crop = Some(Crop {
                    x,
                    y,
                    width,
                    height,
                });
            }
            "--csv" => options.csv = Some(value()?),
            "--fault" => {
                let text = value()?;
                let (kind, at) = text.split_once('@').ok_or("--fault wants KIND@SECONDS")?;
                let fault = match kind {
                    "device-lost" => Fault::DeviceLost,
                    "item-closed" => Fault::ItemClosed,
                    "session" => Fault::SessionFailure,
                    "silent" => Fault::SilentSession,
                    other => return Err(format!("unknown fault {other}").into()),
                };
                options.faults.push((fault, at.parse()?));
            }
            "--stall" => {
                let text = value()?;
                let (ms, at) = text.split_once('@').ok_or("--stall wants MS@SECONDS")?;
                options.stall = Some((ms.parse()?, at.parse()?));
            }
            "--lost-hold" => options.lost_hold = Duration::from_millis(value()?.parse()?),
            "--slow-caller" => {
                let text = value()?;
                let usage = "--slow-caller wants MIN-MAX@START+LENGTH";
                let (range, start, length) = at_window(&text, usage)?;
                let (min, max) = range.split_once('-').ok_or(usage)?;
                let (min_ms, max_ms): (u64, u64) = (min.parse()?, max.parse()?);
                if max_ms < min_ms {
                    return Err(usage.into());
                }
                options.slow_caller = Some(SlowCaller {
                    min_ms,
                    max_ms,
                    start,
                    length,
                    policy: options
                        .slow_caller
                        .map_or(SlowPolicy::Naive, |slow| slow.policy),
                });
            }
            "--slow-policy" => {
                let policy = match value()?.as_str() {
                    "naive" => SlowPolicy::Naive,
                    "skip-late" => SlowPolicy::SkipLate,
                    other => return Err(format!("unknown slow policy {other}").into()),
                };
                let slow = options
                    .slow_caller
                    .as_mut()
                    .ok_or("--slow-policy goes after --slow-caller")?;
                slow.policy = policy;
            }
            "--cpu-load" => {
                let text = value()?;
                let (threads, start, length) =
                    at_window(&text, "--cpu-load wants THREADS@START+LENGTH")?;
                options.cpu_load = Some((threads.parse()?, start, length));
            }
            "--mode" => {
                let text = value()?;
                let (size, when) = text
                    .split_once('@')
                    .ok_or("--mode wants WxH@START+LENGTH")?;
                let (w, h) = size
                    .split_once('x')
                    .ok_or("--mode wants WxH@START+LENGTH")?;
                let (start, length) = when
                    .split_once('+')
                    .ok_or("--mode wants WxH@START+LENGTH")?;
                options.mode = Some((w.parse()?, h.parse()?, start.parse()?, length.parse()?));
            }
            "--cursor-check" => options.cursor_check = true,
            "--border-check" => options.border_check = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(options)
}

/// One row of the per-slot log.
#[derive(Debug, Clone, Copy)]
struct Slot {
    repeated: bool,
    lateness: Duration,
    arrivals: u32,
    /// `SystemRelativeTime` of the converted frame, when there was one.
    source_time: Option<i64>,
    /// QPC time `next_frame` returned.
    returned_at: i64,
    /// QPC time `next_frame` was called.
    called_at: i64,
    /// QPC time the caller had finished its own work on the slot.
    finished_at: i64,
    /// For a slot the slow caller "encoded": whether its picture differs
    /// from the one it encoded before.
    encoded: Option<bool>,
}

/// CPU cycles consumed so far by (this thread, this process), and the
/// time-stamp counter itself. Cycle counts are exact, unlike
/// `GetThreadTimes`, which only counts whole scheduler ticks.
fn cpu_cycles() -> (u64, u64, u64) {
    let mut thread = 0_u64;
    let mut process = 0_u64;
    // SAFETY: the pseudo-handles are always valid and the out-pointers refer
    // to live locals; reading the time-stamp counter has no preconditions.
    unsafe {
        let _ = QueryThreadCycleTime(GetCurrentThread(), &raw mut thread);
        let _ = QueryProcessCycleTime(GetCurrentProcess(), &raw mut process);
        (thread, process, std::arch::x86_64::_rdtsc())
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "cycle counts in a probe run are far below 2^52"
)]
fn cycles_ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "tick counts in a probe run are far below 2^52"
)]
fn ticks_ms(ticks: i64) -> f64 {
    ticks as f64 / TICKS_PER_MS
}

#[expect(
    clippy::cast_precision_loss,
    reason = "slot counts in a probe run are far below 2^52"
)]
fn float(count: usize) -> f64 {
    count as f64
}

fn percent(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * float(part) / float(whole)
    }
}

/// The value at `per_mille` / 1000 of the way through sorted data.
fn percentile<T: Copy + Default>(sorted: &[T], per_mille: usize) -> T {
    let index = sorted.len().saturating_sub(1) * per_mille / 1000;
    sorted.get(index).copied().unwrap_or_default()
}

fn describe_changes(before: &Stats, after: &Stats) -> Option<String> {
    let mut text = String::new();
    let mut note = |name: &str, old: u64, new: u64| {
        if new != old {
            let _ = write!(text, "{name} +{} ", new - old);
        }
    };
    note(
        "pool-recreated",
        before.pool_recreations,
        after.pool_recreations,
    );
    note("item-closed", before.item_closed, after.item_closed);
    note(
        "session-failed",
        before.session_failures,
        after.session_failures,
    );
    note(
        "session-restarted",
        before.session_restarts,
        after.session_restarts,
    );
    note("device-lost", before.device_losses, after.device_losses);
    note(
        "pool-exhausted",
        before.pool_exhausted,
        after.pool_exhausted,
    );
    (!text.is_empty()).then_some(text)
}

fn out_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../out")
}

fn main() -> Result<(), Box<dyn Error>> {
    let options = parse_options()?;
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(std::io::stderr)
        .init();
    screen::make_dpi_aware();
    if let Some(priority) = options.priority {
        // SAFETY: the pseudo-handle is always valid.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) }?;
    }

    let display = screen::target_display()?;
    println!("== capture_probe {} ==", options.label);
    println!(
        "display {} {}x{} @ {} Hz | min update interval {} us | frame pool buffers {} | cursor {:?} | border {:?} | pacing thread priority {}",
        display.name,
        display.width,
        display.height,
        display.hertz,
        options.config.tuning.min_update_interval.as_micros(),
        options.config.tuning.frame_pool_buffers,
        options.config.cursor,
        options.config.tuning.border,
        options.priority.map_or_else(
            || format!("library: {:?}", options.config.tuning.pacing_thread),
            |p| p.0.to_string()
        ),
    );
    if let Some(apartment) = options.apartment {
        let model = match apartment {
            Apartment::SingleThreaded => COINIT_APARTMENTTHREADED,
            Apartment::MultiThreaded => COINIT_MULTITHREADED,
        };
        // SAFETY: no pointers; initialises COM on this thread for the rest
        // of the process's life.
        unsafe { CoInitializeEx(None, model) }.ok()?;
        println!(
            "the calling thread joined a {apartment:?} apartment and does not pump messages while capture starts"
        );
    }

    let fps = options.config.format.fps;
    let total_slots = options.seconds * u64::from(fps);
    let mut slots: Vec<Slot> = Vec::with_capacity(usize::try_from(total_slots)? + 64);
    let mut gpu_times: Vec<Duration> = Vec::with_capacity(slots.capacity());
    let mut events: Vec<(f64, String)> = Vec::new();
    let mut held: VecDeque<SharedTexture> = VecDeque::with_capacity(options.hold + 1);
    let mut faults = options.faults.clone();
    let mut stall = options.stall;
    let dump_every = total_slots
        .checked_div(options.dump)
        .map_or(u64::MAX, |every| every.max(1));
    let mut dumps: Vec<(u64, SharedTexture)> = Vec::new();

    // The display mode change runs on its own thread, like a game would.
    let mode_thread = options.mode.map(|(width, height, start, length)| {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(start));
            let changed = screen::set_temporary_mode(width, height).map_err(|e| e.to_string());
            std::thread::sleep(Duration::from_secs_f64(length));
            screen::restore_mode();
            changed
        })
    });

    let (handles_start, private_start) = process_resources();
    let setup_start = qpc_ticks();
    let mut graphics = GraphicsDevice::new()?;
    let device_ready = qpc_ticks();
    let origin = epoch_now().qpc_ticks;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "an epoch age is at most a few weeks of ticks"
    )]
    let epoch = Epoch {
        qpc_ticks: origin - (options.epoch_age * 1e7) as i64,
    };
    // A start that hangs must not hang the probe.
    let start_returned = Arc::new(AtomicBool::new(false));
    {
        let returned = Arc::clone(&start_returned);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(15));
            if !returned.load(Ordering::Acquire) {
                println!("capture start did not return within 15 s: HANG");
                std::process::exit(3);
            }
        });
    }
    // Busy threads at normal priority: a stand-in for a game that keeps
    // every core occupied.
    let load_thread = options.cpu_load.map(|(threads, start, length)| {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(start));
            let until = Instant::now() + Duration::from_secs_f64(length);
            let spinners: Vec<_> = (0..threads)
                .map(|_| {
                    std::thread::spawn(move || {
                        let mut value = 1_u64;
                        while Instant::now() < until {
                            for _ in 0..10_000 {
                                value = std::hint::black_box(
                                    value
                                        .wrapping_mul(6_364_136_223_846_793_005)
                                        .wrapping_add(1),
                                );
                            }
                        }
                    })
                })
                .collect();
            for spinner in spinners {
                let _ = spinner.join();
            }
        })
    });
    let mut capture = if options.first == FirstSlot::Zero {
        // The original entry point, kept in use so that it stays covered.
        MonitorCapture::start(&graphics, options.config, epoch)?
    } else {
        MonitorCapture::start_at(&graphics, options.config, epoch, options.first)?
    };
    let started = qpc_ticks();
    start_returned.store(true, Ordering::Release);
    println!(
        "startup: device {:.1} ms, capture start (shaders, pool, session, first frame) {:.1} ms",
        ticks_ms(device_ready - setup_start),
        ticks_ms(started - device_ready),
    );
    if let Some(limit) = options.silence_limit {
        capture.set_silence_limit(limit);
    }
    if options.epoch_age > 0.0 || options.first != FirstSlot::Zero {
        println!(
            "epoch {:.3} s before the start | first slot {:?} | first index {} (the slot due now is {})",
            ticks_ms(started - epoch.qpc_ticks) / 1000.0,
            options.first,
            capture.next_index(),
            u64::try_from(started - epoch.qpc_ticks).unwrap_or(0) * u64::from(fps) / 10_000_000,
        );
        drain_backlog(&mut capture, fps);
    }
    let timeline = Timeline {
        epoch: epoch.qpc_ticks,
        origin,
        base: capture.next_index(),
        fps,
    };
    let border_watch = options
        .border_watch
        .then(|| BorderWatch::start(display.clone(), origin));

    let (thread_cycles_start, process_cycles_start, tsc_start) = cpu_cycles();
    let loop_start = qpc_ticks();
    let mut expected_index = timeline.base;
    let mut index_errors = 0_u64;
    let mut last_stats = capture.stats();
    let mut last_texture: Option<SharedTexture> = None;
    let mut last_encoded: Option<SharedTexture> = None;
    let mut repeat_flag_errors = 0_u64;
    // xorshift64: the slow caller's sleep lengths.
    let mut random = 0x9E37_79B9_7F4A_7C15_u64;
    // What the calling thread's priority is between calls.
    let mut priority_between_calls: Option<i32> = None;

    while expected_index < timeline.base + total_slots {
        let seconds_in = timeline.seconds(qpc_ticks());
        if let Some(position) = faults.iter().position(|(_, at)| seconds_in >= *at) {
            let (fault, _) = faults.swap_remove(position);
            events.push((seconds_in, format!("injecting {fault:?}")));
            capture.inject_fault(fault);
        }
        if let Some((ms, at)) = stall
            && seconds_in >= at
        {
            stall = None;
            events.push((
                seconds_in,
                format!("stalling the capture thread for {ms} ms"),
            ));
            std::thread::sleep(Duration::from_millis(ms));
        }

        let called_at = qpc_ticks();
        let frame = match capture.next_frame() {
            Ok(frame) => frame,
            Err(error) => {
                events.push((seconds_in, format!("next_frame failed: {error}")));
                if !options.lost_hold.is_zero() {
                    events.push((seconds_in, naive_retry(&mut capture, options.lost_hold)));
                }
                // What the application does: new device, new encoder (none
                // here), then hand the device to the capture.
                let rebuild_start = qpc_ticks();
                graphics = GraphicsDevice::new()?;
                capture.replace_device(&graphics)?;
                held.clear();
                last_texture = None;
                events.push((
                    seconds_in,
                    format!(
                        "device replaced in {:.1} ms",
                        ticks_ms(qpc_ticks() - rebuild_start)
                    ),
                ));
                continue;
            }
        };
        let returned_at = qpc_ticks();
        let info = capture.last_slot();
        if priority_between_calls.is_none() {
            // SAFETY: the pseudo-handle is always valid.
            priority_between_calls = Some(unsafe { GetThreadPriority(GetCurrentThread()) });
        }

        if frame.index != expected_index {
            index_errors += 1;
        }
        expected_index = frame.index + 1;
        // `repeated` must mean exactly "same handle as the previous slot".
        let same_handle = last_texture
            .as_ref()
            .is_some_and(|last| last.ptr_eq(&frame.texture));
        if same_handle != frame.repeated && last_texture.is_some() {
            repeat_flag_errors += 1;
        }
        last_texture = Some(frame.texture.clone());

        gpu_times.extend(info.gpu_time);

        let stats = capture.stats();
        if let Some(change) = describe_changes(&last_stats, &stats) {
            let woke = timeline.due(slots.len())
                + i64::try_from(info.lateness.as_nanos() / 100).unwrap_or(0);
            events.push((
                seconds_in,
                format!(
                    "{change}| slot {} serviced in {:.3} ms, delivered {:.3} ms late, repeated: {}",
                    frame.index,
                    ticks_ms(returned_at - woke),
                    info.lateness.as_secs_f64() * 1e3,
                    frame.repeated,
                ),
            ));
        }
        last_stats = stats;

        if frame.index % dump_every == dump_every / 2 && !frame.repeated {
            dumps.push((frame.index, frame.texture.clone()));
        }
        let mut encoded = None;
        if let Some(slow) = options.slow_caller {
            let at = timeline.seconds(returned_at);
            let costs =
                slow.policy == SlowPolicy::Naive || info.lateness <= Duration::from_millis(100);
            if at >= slow.start && at < slow.start + slow.length && costs {
                encoded = Some(
                    !last_encoded
                        .as_ref()
                        .is_some_and(|last| last.ptr_eq(&frame.texture)),
                );
                last_encoded = Some(frame.texture.clone());
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let span = slow.max_ms - slow.min_ms + 1;
                std::thread::sleep(Duration::from_millis(slow.min_ms + random % span));
            }
        }
        if let Some((spin, block)) = options.work {
            spin_for(Duration::from_micros(spin));
            if block > 0 {
                std::thread::sleep(Duration::from_micros(block));
            }
            spin_for(Duration::from_micros(spin));
        }
        if options.hold > 0 {
            held.push_back(frame.texture);
            if held.len() > options.hold {
                held.pop_front();
            }
        }
        slots.push(Slot {
            repeated: frame.repeated,
            lateness: info.lateness,
            arrivals: info.arrivals,
            source_time: info.source_time,
            returned_at,
            called_at,
            finished_at: qpc_ticks(),
            encoded,
        });
    }
    let loop_end = qpc_ticks();
    let (thread_cycles_end, process_cycles_end, tsc_end) = cpu_cycles();

    report(&options, &slots, &mut gpu_times, &timeline);
    if let Some(slow) = options.slow_caller {
        println!(
            "slow caller ({}-{} ms after each call, {:?}):",
            slow.min_ms, slow.max_ms, slow.policy
        );
        report_window(&slots, &timeline, slow.start, slow.length);
    }
    if let Some((threads, start, length)) = options.cpu_load {
        println!(
            "cpu load ({threads} busy threads at normal priority; the calling thread's priority between calls is {}; caller work {:?}):",
            priority_between_calls.unwrap_or(0),
            options.work,
        );
        // The load threads take a moment to start; leave the edges out.
        report_window(&slots, &timeline, start + 0.5, length - 1.0);
    }
    println!(
        "index continuity: {index_errors} skipped or duplicated indexes | repeated-flag mismatches: {repeat_flag_errors}"
    );
    // The time-stamp counter runs at a constant rate, so cycles used divided
    // by cycles elapsed is the share of one core.
    let wall = ticks_ms(loop_end - loop_start) / 1000.0;
    let elapsed_cycles = tsc_end.saturating_sub(tsc_start);
    let thread_share = cycles_ratio(thread_cycles_end - thread_cycles_start, elapsed_cycles);
    let process_share = cycles_ratio(process_cycles_end - process_cycles_start, elapsed_cycles);
    println!(
        "cpu: capture thread {:.3} % of one core over {wall:.1} s ({:.1} us per slot) | whole process {:.3} %",
        100.0 * thread_share,
        thread_share * wall * 1e6 / float(slots.len().max(1)),
        100.0 * process_share,
    );
    println!("output textures created: {}", capture.pool_textures());
    println!("totals: {:?}", capture.stats());
    let (handles_end, private_end) = process_resources();
    println!(
        "process: {handles_start} handles and {:.1} MB private before the device was created, {handles_end} and {:.1} MB now",
        float(private_start) / 1_048_576.0,
        float(private_end) / 1_048_576.0,
    );
    if let Some(watch) = border_watch {
        watch.finish();
    }
    if events.is_empty() {
        println!("recovery events: none");
    } else {
        println!("recovery events:");
        for (at, text) in &events {
            println!("  {at:8.3} s  {text}");
        }
    }

    if options.border_check {
        let edges = screen::screen_edges(&display)?;
        let [top, bottom, left, right] = edges.dominant_share;
        println!(
            "border check (outermost pixel row of each screen edge, share covered by one colour): top {:.1} % | bottom {:.1} % | left {:.1} % | right {:.1} % | same colour on all four edges: {} => border {}",
            top * 100.0,
            bottom * 100.0,
            left * 100.0,
            right * 100.0,
            edges.same_colour_all_round,
            if edges.same_colour_all_round && edges.dominant_share.iter().all(|share| *share > 0.95)
            {
                "PRESENT"
            } else {
                "absent"
            }
        );
    }
    if options.cursor_check {
        cursor_check(&graphics, last_texture.as_ref())?;
    }

    let directory = out_dir();
    if !dumps.is_empty() {
        std::fs::create_dir_all(&directory)?;
        for (index, texture) in &dumps {
            let picture = read_nv12(&graphics, texture)?;
            let path = directory.join(format!("probe_{}_{index:06}.bmp", options.label));
            image::write_bmp(&path, &picture, options.crop)?;
            println!("dumped slot {index} to {}", path.display());
        }
    }
    if let Some(name) = &options.csv {
        std::fs::create_dir_all(&directory)?;
        let mut text =
            String::from("index,repeated,lateness_us,arrivals,source_time,returned_at\n");
        for (index, slot) in slots.iter().enumerate() {
            let _ = writeln!(
                text,
                "{index},{},{},{},{},{}",
                u8::from(slot.repeated),
                slot.lateness.as_micros(),
                slot.arrivals,
                slot.source_time.unwrap_or(0),
                slot.returned_at
            );
        }
        let path = directory.join(name);
        std::fs::write(&path, text)?;
        println!("per-slot log written to {}", path.display());
    }

    drop(capture);
    if let Some(thread) = load_thread {
        let _ = thread.join();
    }
    if let Some(thread) = mode_thread {
        match thread.join() {
            Ok(Ok(())) => println!("display mode was changed and restored"),
            Ok(Err(error)) => println!("display mode change failed: {error}"),
            Err(_) => println!("display mode thread panicked"),
        }
        screen::restore_mode();
    }
    Ok(())
}

/// Calls `next_frame` in a loop that does nothing else for `hold`, the way
/// a careless caller would react to a lost device, and reports how often
/// the call returned.
fn naive_retry(capture: &mut MonitorCapture, hold: Duration) -> String {
    let (cycles_start, _, tsc_start) = cpu_cycles();
    let start = Instant::now();
    let mut failed = 0_u64;
    let mut succeeded = 0_u64;
    while start.elapsed() < hold {
        match capture.next_frame() {
            Ok(_) => succeeded += 1,
            Err(_) => failed += 1,
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let (cycles_end, _, tsc_end) = cpu_cycles();
    #[expect(
        clippy::cast_precision_loss,
        reason = "call counts in a probe run are far below 2^52"
    )]
    let rate = (failed + succeeded) as f64 / elapsed.max(1e-9);
    format!(
        "naive retry loop for {:.0} ms: {failed} failed and {succeeded} successful calls, {rate:.0} calls per second, thread used {:.2} % of one core",
        elapsed * 1e3,
        100.0 * cycles_ratio(cycles_end - cycles_start, tsc_end.saturating_sub(tsc_start)),
    )
}

/// Handles open in this process and its private bytes.
fn process_resources() -> (u32, usize) {
    let mut handles = 0_u32;
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).unwrap_or(0);
    // SAFETY: the pseudo-handle is always valid; the out-pointers refer to
    // live locals, and `size` tells the system that the extended structure
    // (which starts with the basic one) is there.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &raw mut handles);
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        );
    }
    (handles, memory.PrivateUsage)
}

/// Keeps the calling thread busy without giving up the processor.
fn spin_for(duration: Duration) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// Takes the slots that are already overdue when the capture starts (a
/// capture started with an old epoch) and reports what they cost.
fn drain_backlog(capture: &mut MonitorCapture, fps: u32) {
    let slot = Duration::from_secs_f64(1.0 / f64::from(fps));
    let before = capture.stats();
    let (cycles_start, _, tsc_start) = cpu_cycles();
    let start = Instant::now();
    let first = capture.next_index();
    let mut overdue = 0_u64;
    // Stop at the first slot that is not a whole slot late; the main loop
    // takes over from there.
    while capture.next_frame().is_ok() && capture.last_slot().lateness >= slot {
        overdue += 1;
    }
    let elapsed = start.elapsed();
    let (cycles_end, _, tsc_end) = cpu_cycles();
    let after = capture.stats();
    println!(
        "backlog: {overdue} overdue slots ({first}..) handed out in {:.3} ms, thread used {:.1} % of one core | new pictures among them {} | capture skipped in {}",
        elapsed.as_secs_f64() * 1e3,
        100.0 * cycles_ratio(cycles_end - cycles_start, tsc_end.saturating_sub(tsc_start)),
        after.converted - before.converted,
        after.caught_up - before.caught_up,
    );
}

/// Samples the outermost pixels of the captured display for the whole run,
/// looking for the capture border flashing up.
struct BorderWatch {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<(u64, u64, Vec<f64>)>,
}

impl BorderWatch {
    fn start(display: screen::Display, origin: i64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut samples = 0_u64;
            let mut failed = 0_u64;
            let mut framed = Vec::new();
            while !flag.load(Ordering::Acquire) {
                match screen::screen_edges(&display) {
                    Ok(edges) => {
                        samples += 1;
                        if edges.same_colour_all_round
                            && edges.dominant_share.iter().all(|share| *share > 0.95)
                        {
                            framed.push(ticks_ms(qpc_ticks() - origin) / 1000.0);
                        }
                    }
                    Err(_) => failed += 1,
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            (samples, failed, framed)
        });
        Self { stop, thread }
    }

    fn finish(self) {
        self.stop.store(true, Ordering::Release);
        let Ok((samples, failed, framed)) = self.thread.join() else {
            println!("border watch: the sampling thread panicked");
            return;
        };
        let mut line = format!(
            "border watch: {samples} samples of the display's outermost pixels ({failed} failed grabs) | samples with one colour all round the display: {}",
            framed.len()
        );
        if let (Some(first), Some(last)) = (framed.first(), framed.last()) {
            let _ = write!(line, " (first at {first:.3} s, last at {last:.3} s)");
        }
        println!("{line}");
    }
}

/// Reports the slots whose call started inside a window of the run.
fn report_window(all_slots: &[Slot], timeline: &Timeline, start: f64, length: f64) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "window bounds in a probe run are a few seconds"
    )]
    let ticks = |seconds: f64| timeline.origin + (seconds * 1e7) as i64;
    let (from, to) = (ticks(start), ticks(start + length));
    let first = all_slots.partition_point(|slot| slot.called_at < from);
    let end = all_slots.partition_point(|slot| slot.called_at < to);
    let slots = all_slots.get(first..end).unwrap_or_default();
    let (Some(head), Some(tail)) = (slots.first(), slots.last()) else {
        println!("  no slots in the window");
        return;
    };
    let wall = ticks_ms(tail.returned_at - head.called_at) / 1000.0;
    let fresh = slots.iter().filter(|slot| !slot.repeated).count();
    // The longest stretch without a new picture, in slots and in time.
    let mut longest_run = 0_usize;
    let mut run = 0_usize;
    let mut longest_gap = 0_i64;
    let mut last_fresh = head.called_at;
    for slot in slots {
        if slot.repeated {
            run += 1;
            longest_run = longest_run.max(run);
        } else {
            run = 0;
            longest_gap = longest_gap.max(slot.returned_at - last_fresh);
            last_fresh = slot.returned_at;
        }
    }
    longest_gap = longest_gap.max(tail.returned_at - last_fresh);
    println!(
        "  {} slots returned in {wall:.2} s ({:.1} per second) | new pictures {fresh} ({:.1} per second, {:.1} % of slots) | longest run of repeats {longest_run} slots | longest time without a new picture {:.1} ms",
        slots.len(),
        float(slots.len()) / wall.max(1e-9),
        float(fresh) / wall.max(1e-9),
        percent(fresh, slots.len()),
        ticks_ms(longest_gap),
    );
    let encoded = slots.iter().filter(|slot| slot.encoded.is_some()).count();
    if encoded > 0 {
        let distinct = slots
            .iter()
            .filter(|slot| slot.encoded == Some(true))
            .count();
        println!(
            "  slots the caller spent time on (\"encoded\"): {encoded} ({:.1} per second) | of those with a picture it had not seen before: {distinct} ({:.1} per second, {:.1} %)",
            float(encoded) / wall.max(1e-9),
            float(distinct) / wall.max(1e-9),
            percent(distinct, encoded),
        );
    }
    let due = |index: usize| timeline.due(index);
    let mut finished: Vec<i64> = slots
        .iter()
        .enumerate()
        .map(|(offset, slot)| slot.finished_at - due(first + offset))
        .collect();
    finished.sort_unstable();
    let mut woke: Vec<i64> = slots
        .iter()
        .map(|slot| i64::try_from(slot.lateness.as_nanos() / 100).unwrap_or(i64::MAX))
        .collect();
    let mut returned: Vec<i64> = slots
        .iter()
        .enumerate()
        .map(|(offset, slot)| slot.returned_at - due(first + offset))
        .collect();
    // Time inside `next_frame` after the wait ended: servicing the slot.
    let mut service: Vec<i64> = returned.iter().zip(&woke).map(|(r, w)| r - w).collect();
    woke.sort_unstable();
    returned.sort_unstable();
    service.sort_unstable();
    for (name, values) in [
        ("woke after the due time", &woke),
        ("returned after the due time", &returned),
        ("from waking to returning", &service),
        ("caller finished after the due time", &finished),
    ] {
        println!(
            "  {name} (ms): p50 {:.3} | p90 {:.3} | p99 {:.3} | max {:.3}",
            ticks_ms(percentile(values, 500)),
            ticks_ms(percentile(values, 900)),
            ticks_ms(percentile(values, 990)),
            ticks_ms(percentile(values, 1000)),
        );
    }
}

fn report(options: &Options, all_slots: &[Slot], gpu_times: &mut [Duration], timeline: &Timeline) {
    let fps = timeline.fps;
    // Slots that were already due when capture finished starting are handed
    // out at once; they say nothing about steady-state pacing, so the
    // distributions below leave them (and the rest of the first second) out.
    let slot_length = Duration::from_secs_f64(1.0 / f64::from(fps));
    let overdue_at_start = all_slots
        .iter()
        .take_while(|slot| slot.lateness >= slot_length)
        .count();
    let warm_up = usize::try_from(fps).unwrap_or(60).min(all_slots.len());
    let all_repeated = all_slots.iter().filter(|slot| slot.repeated).count();
    println!(
        "slots: {} | new {} | repeated {all_repeated} | already due when capture started: {overdue_at_start}",
        all_slots.len(),
        all_slots.len() - all_repeated,
    );
    let slots = all_slots.get(warm_up..).unwrap_or_default();
    let first_index = warm_up;
    let total = slots.len();
    let repeated = slots.iter().filter(|slot| slot.repeated).count();
    println!(
        "after the first second: {total} slots | new {} ({:.2} %) | repeated {repeated} ({:.2} %)",
        total - repeated,
        percent(total - repeated, total),
        percent(repeated, total),
    );

    // Drift: how far the last slot's delivery is from where the QPC clock
    // says it should be, compared with the first.
    let due = |index: usize| timeline.due(first_index + index);
    if let (Some(first), Some(last)) = (slots.first(), slots.last()) {
        let nominal = due(total - 1) - due(0);
        let actual = last.returned_at - first.returned_at;
        println!(
            "drift against QPC: slot {} returned {:.3} ms after its due time, slot {} {:.3} ms after its own; {:.3} ms between the two returns vs {:.3} ms nominal (difference {:+.3} ms)",
            timeline.base + u64::try_from(first_index).unwrap_or(0),
            ticks_ms(first.returned_at - due(0)),
            timeline.base + u64::try_from(first_index + total - 1).unwrap_or(0),
            ticks_ms(last.returned_at - due(total - 1)),
            ticks_ms(actual),
            ticks_ms(nominal),
            ticks_ms(actual - nominal),
        );
    }

    let mut lateness: Vec<Duration> = slots.iter().map(|slot| slot.lateness).collect();
    lateness.sort();
    let late_ms = |per_mille| percentile(&lateness, per_mille).as_secs_f64() * 1e3;
    println!(
        "lateness of slot delivery (ms): p50 {:.3} | p90 {:.3} | p99 {:.3} | p99.9 {:.3} | max {:.3} | slots later than 1 ms: {} | later than one slot: {}",
        late_ms(500),
        late_ms(900),
        late_ms(990),
        late_ms(999),
        late_ms(1000),
        lateness
            .iter()
            .filter(|late| **late > Duration::from_millis(1))
            .count(),
        lateness
            .iter()
            .filter(|late| late.as_secs_f64() >= 1.0 / f64::from(fps))
            .count(),
    );

    let mut arrivals = [0_usize; 5];
    for slot in slots {
        let bucket = usize::try_from(slot.arrivals).unwrap_or(4).min(4);
        if let Some(count) = arrivals.get_mut(bucket) {
            *count += 1;
        }
    }
    let source_frames: u64 = slots.iter().map(|slot| u64::from(slot.arrivals)).sum();
    println!(
        "captured frames per slot: 0: {} | 1: {} | 2: {} | 3: {} | 4+: {} | total {source_frames} ({:.1} per second)",
        arrivals[0],
        arrivals[1],
        arrivals[2],
        arrivals[3],
        arrivals[4],
        float(usize::try_from(source_frames).unwrap_or(0)) * f64::from(fps) / float(total.max(1)),
    );
    if slots
        .iter()
        .any(|slot| slot.arrivals >= options.config.tuning.frame_pool_buffers)
    {
        println!(
            "note: some slots drained as many frames as the pool has buffers ({}); the compositor may have had nowhere to put a newer one",
            options.config.tuning.frame_pool_buffers
        );
    }

    // Cadence of the content: the step in capture time from one converted
    // frame to the next, and how old the content is when its slot is due.
    let mut steps: Vec<i64> = Vec::new();
    let mut ages: Vec<i64> = Vec::new();
    let mut previous: Option<i64> = None;
    for (index, slot) in slots.iter().enumerate() {
        if let Some(time) = slot.source_time {
            if let Some(before) = previous {
                steps.push(time - before);
            }
            previous = Some(time);
            ages.push(due(index) - time);
        }
    }
    if !steps.is_empty() {
        let mean = steps.iter().sum::<i64>() / i64::try_from(steps.len()).unwrap_or(1);
        let variance = steps
            .iter()
            .map(|step| ticks_ms(step - mean).powi(2))
            .sum::<f64>()
            / float(steps.len());
        let mut sorted = steps.clone();
        sorted.sort_unstable();
        println!(
            "content step between consecutive new frames (ms): mean {:.3} | std dev {:.3} | min {:.3} | p1 {:.3} | p50 {:.3} | p99 {:.3} | max {:.3}",
            ticks_ms(mean),
            variance.sqrt(),
            ticks_ms(percentile(&sorted, 0)),
            ticks_ms(percentile(&sorted, 10)),
            ticks_ms(percentile(&sorted, 500)),
            ticks_ms(percentile(&sorted, 990)),
            ticks_ms(percentile(&sorted, 1000)),
        );
        // Histogram in 1 ms bins up to 40 ms.
        let mut bins = [0_usize; 41];
        for step in &steps {
            let bin = usize::try_from((step + 5_000) / 10_000)
                .unwrap_or(0)
                .min(40);
            if let Some(count) = bins.get_mut(bin) {
                *count += 1;
            }
        }
        let mut line = String::from("content step histogram (ms: count):");
        for (bin, count) in bins.iter().enumerate().filter(|(_, count)| **count > 0) {
            let _ = write!(
                line,
                " {bin}{}: {count} |",
                if bin == 40 { "+" } else { "" }
            );
        }
        println!("{line}");
        ages.sort_unstable();
        println!(
            "content age when its slot is due (ms): p1 {:.3} | p50 {:.3} | p99 {:.3} | max {:.3}",
            ticks_ms(percentile(&ages, 10)),
            ticks_ms(percentile(&ages, 500)),
            ticks_ms(percentile(&ages, 990)),
            ticks_ms(percentile(&ages, 1000)),
        );
    }

    if gpu_times.is_empty() {
        println!("conversion GPU time: no samples");
    } else {
        gpu_times.sort();
        let total_gpu: Duration = gpu_times.iter().sum();
        let us = |per_mille| percentile(gpu_times, per_mille).as_secs_f64() * 1e6;
        println!(
            "conversion GPU time (us, {} samples): min {:.1} | p50 {:.1} | p90 {:.1} | p99 {:.1} | max {:.1} | mean {:.1}",
            gpu_times.len(),
            us(0),
            us(500),
            us(900),
            us(990),
            us(1000),
            total_gpu.as_secs_f64() * 1e6 / float(gpu_times.len()),
        );
    }
}

/// Looks for the mouse pointer in the last captured picture: counts luma
/// samples around the cursor position that differ from the surrounding flat
/// colour. Needs a flat-coloured window under the pointer
/// (`test_pattern --flat --at-cursor --click-through`).
fn cursor_check(
    graphics: &GraphicsDevice,
    texture: Option<&SharedTexture>,
) -> Result<(), Box<dyn Error>> {
    let texture = texture.ok_or("no frame was captured")?;
    let (x, y) = screen::cursor_position()?;
    let picture = read_nv12(graphics, texture)?;
    let (x, y) = (u32::try_from(x.max(0))?, u32::try_from(y.max(0))?);
    // The pointer image extends right and down from the hot spot; look at a
    // box around it and at a reference ring further out.
    let sample = |px: u32, py: u32| {
        picture
            .y
            .get((py.min(picture.height - 1) * picture.width + px.min(picture.width - 1)) as usize)
            .copied()
            .unwrap_or(0)
    };
    let mut histogram = [0_u32; 256];
    for py in y.saturating_sub(96)..y + 96 {
        for px in x.saturating_sub(96)..x + 96 {
            if let Some(count) = histogram.get_mut(usize::from(sample(px, py))) {
                *count += 1;
            }
        }
    }
    let background = histogram
        .iter()
        .enumerate()
        .max_by_key(|(_, count)| **count)
        .map_or(0, |(value, _)| value);
    let mut different = 0_u32;
    let mut total = 0_u32;
    for py in y.saturating_sub(8)..y + 56 {
        for px in x.saturating_sub(8)..x + 56 {
            total += 1;
            if usize::from(sample(px, py)).abs_diff(background) > 6 {
                different += 1;
            }
        }
    }
    let flat_share = histogram.get(background).copied().unwrap_or(0);
    println!(
        "cursor check at ({x}, {y}): background luma {background} covers {flat_share} of 36864 samples nearby; {different} of {total} samples in the pointer box differ from it"
    );
    Ok(())
}
