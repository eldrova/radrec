//! Encodes NV12 frames to AV1 with the hardware encoder and reports speed,
//! latency, bitrate and stream structure. Writes an IVF file under `out\`.
//!
//! ```text
//! cargo run -p rc-amf --release --example amf_encode -- --help
//! ```
#![expect(
    unsafe_code,
    reason = "the example creates its own Direct3D device and textures through raw Win32 calls"
)]

mod ivf;
mod pattern;
mod source;
#[expect(
    dead_code,
    reason = "shared with the amf_probe example, which uses the other half"
)]
#[path = "../support/mod.rs"]
mod support;

use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rc_amf::obu::{ObuReader, ObuSummary, ObuType, TemporalUnitInfo};
use rc_amf::{
    AmfRuntime, AqMode, Av1Encoder, Av1EncoderConfig, CaqStrength, FrameType, LatencyMode,
    PerceptualAq, PreAnalysis, QualityPreset, RateControl, TemporalAq, TraceLevel, Usage,
};
use rc_core::Packet;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use crate::ivf::IvfWriter;
use crate::source::{GuardStats, ShaderResource, Source, SourceOptions};
use crate::support::{MemoryUsage, mib};

const HELP: &str = "\
amf_encode: encode NV12 frames to AV1 on the AMD hardware encoder.

Input
  --input <file.nv12|->   raw NV12 frames of the configured size, - for standard input
                          (default: synthetic pattern)
  --frames <n>            frames to encode (default 600; whole file when streaming)
  --preload <n>           load n frames into GPU textures first and cycle them
                          (always done for the synthetic pattern, default 120)
  --repeat <n>            submit every texture n times in a row (repeated frames)
  --no-shader-resource    create input textures without D3D11_BIND_SHADER_RESOURCE

Run
  --paced                 submit at the configured frame rate instead of as fast as possible
                          (applies to --churn as well)
  --out <file.ivf>        output file (default out\\amf_encode.ivf)
  --no-output             do not write a file
  --force-key <a,b,..>    force key frames at these frame indexes
  --drop-after <n>        drop the encoder without finishing after n frames (shutdown test)
  --churn <n>             first create and drop n encoders in assorted states (leak test)
  --dump <n>              print the OBU structure of the first n packets
  --mem-interval <secs>   print memory use every so often (long runs)
  --show-properties       print every effective encoder property after init
  --trace <level>         AMF console trace: error|warning|info|debug|trace

Encoder (defaults are Av1EncoderConfig::default())
  --size <WxH>            default 2560x1440
  --fps <n>               default 60
  --gop <n>               default 120
  --usage <u>             transcoding|low-latency|ultra-low-latency|webcam|high-quality|low-latency-high-quality
  --preset <p>            speed|balanced|quality|high-quality
  --rc <spec>             cqp:<intra>:<inter>:<b> | vbr:<target>:<peak> |
                          qvbr:<level>:<peak> | hqvbr:<target>:<peak>   (bitrates take k/M suffixes)
  --bframes <n>           B-frame pattern (0 = off)
  --max-b <n>             max consecutive B-frames
  --adaptive-minigop      adaptive mini-GOP (needs --lookahead >= 1)
  --pa                    enable pre-analysis
  --lookahead <n>         pre-analysis lookahead depth (implies --pa)
  --taq <0|1|2>           temporal AQ mode (implies --pa)
  --paq                   perceptual AQ (implies --pa)
  --caq-strength <s>      low|medium|high
  --no-scene-change       disable pre-analysis scene change detection
  --pa-motion-boost       pre-analysis high-motion quality boost (needs lookahead)
  --aq <none|caq>         the encoder's own AQ mode
  --no-screen-content     disable screen content tools
  --no-palette            disable palette mode
  --motion-boost          Av1HighMotionQualityBoost
  --refs <n>              max reference frames
  --latency <m>           none|power-saving-real-time|real-time|lowest
  --input-full-timeout <ms>
";

struct Options {
    input: Option<PathBuf>,
    frames: Option<u64>,
    preload: Option<usize>,
    repeat: u64,
    shader_resource: ShaderResource,
    paced: bool,
    out: Option<PathBuf>,
    force_key: Vec<u64>,
    drop_after: Option<u64>,
    churn: u64,
    dump: u64,
    mem_interval: Option<Duration>,
    show_properties: bool,
    trace: Option<TraceLevel>,
    config: Av1EncoderConfig,
}

type AnyResult<T> = Result<T, Box<dyn Error>>;

/// Converts for display and rate arithmetic; every value passed is a count
/// or size far below 2^52.
#[expect(
    clippy::cast_precision_loss,
    reason = "display and rate arithmetic on values far below 2^52"
)]
fn float(value: u64) -> f64 {
    value as f64
}

fn hex(bytes: &[u8]) -> String {
    let parts: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    parts.join(" ")
}

fn parse_bitrate(text: &str) -> AnyResult<u64> {
    let (digits, scale) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (text.get(..text.len() - 1), 1_000),
        Some(b'm' | b'M') => (text.get(..text.len() - 1), 1_000_000),
        _ => (Some(text), 1),
    };
    let value: u64 = digits.ok_or("empty bitrate")?.parse()?;
    Ok(value * scale)
}

fn parse_rate_control(spec: &str) -> AnyResult<RateControl> {
    let parts: Vec<&str> = spec.split(':').collect();
    match parts.as_slice() {
        ["cqp", intra, inter, b] => Ok(RateControl::Cqp {
            q_intra: intra.parse()?,
            q_inter: inter.parse()?,
            q_inter_b: b.parse()?,
        }),
        ["cqp", q] => {
            let q = q.parse()?;
            Ok(RateControl::Cqp {
                q_intra: q,
                q_inter: q,
                q_inter_b: q,
            })
        }
        ["vbr", target, peak] => Ok(RateControl::Vbr {
            target_bps: parse_bitrate(target)?,
            peak_bps: parse_bitrate(peak)?,
        }),
        ["hqvbr", target, peak] => Ok(RateControl::HighQualityVbr {
            target_bps: parse_bitrate(target)?,
            peak_bps: parse_bitrate(peak)?,
        }),
        ["qvbr", level, peak] => Ok(RateControl::Qvbr {
            quality_level: level.parse()?,
            peak_bps: parse_bitrate(peak)?,
        }),
        _ => Err(format!("unrecognised --rc value: {spec}").into()),
    }
}

fn parse_options() -> AnyResult<Option<Options>> {
    let mut options = Options {
        input: None,
        frames: None,
        preload: None,
        repeat: 1,
        shader_resource: ShaderResource::Yes,
        paced: false,
        out: Some(PathBuf::from("out").join("amf_encode.ivf")),
        force_key: Vec::new(),
        drop_after: None,
        churn: 0,
        dump: 0,
        mem_interval: None,
        show_properties: false,
        trace: None,
        config: Av1EncoderConfig::default(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        let config = &mut options.config;
        let pa = |config: &mut Av1EncoderConfig| -> PreAnalysis {
            config.pre_analysis.unwrap_or_default()
        };
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--input" => options.input = Some(PathBuf::from(value()?)),
            "--frames" => options.frames = Some(value()?.parse()?),
            "--preload" => options.preload = Some(value()?.parse()?),
            "--repeat" => options.repeat = value()?.parse()?,
            "--no-shader-resource" => options.shader_resource = ShaderResource::No,
            "--paced" => options.paced = true,
            "--out" => options.out = Some(PathBuf::from(value()?)),
            "--no-output" => options.out = None,
            "--force-key" => {
                for index in value()?.split(',') {
                    options.force_key.push(index.trim().parse()?);
                }
            }
            "--drop-after" => options.drop_after = Some(value()?.parse()?),
            "--churn" => options.churn = value()?.parse()?,
            "--dump" => options.dump = value()?.parse()?,
            "--mem-interval" => {
                options.mem_interval = Some(Duration::from_secs_f64(value()?.parse()?));
            }
            "--show-properties" => options.show_properties = true,
            "--trace" => {
                options.trace = Some(match value()?.as_str() {
                    "error" => TraceLevel::Error,
                    "warning" => TraceLevel::Warning,
                    "info" => TraceLevel::Info,
                    "debug" => TraceLevel::Debug,
                    "trace" => TraceLevel::Trace,
                    other => return Err(format!("unknown trace level {other}").into()),
                });
            }
            "--size" => {
                let text = value()?;
                let (width, height) = text.split_once('x').ok_or("--size needs WxH")?;
                config.width = width.parse()?;
                config.height = height.parse()?;
            }
            "--fps" => config.frame_rate.num = value()?.parse()?,
            "--gop" => config.gop_length = value()?.parse()?,
            "--usage" => {
                config.usage = match value()?.as_str() {
                    "transcoding" => Usage::Transcoding,
                    "low-latency" => Usage::LowLatency,
                    "ultra-low-latency" => Usage::UltraLowLatency,
                    "webcam" => Usage::Webcam,
                    "high-quality" => Usage::HighQuality,
                    "low-latency-high-quality" => Usage::LowLatencyHighQuality,
                    other => return Err(format!("unknown usage {other}").into()),
                };
            }
            "--preset" => {
                config.quality_preset = match value()?.as_str() {
                    "speed" => QualityPreset::Speed,
                    "balanced" => QualityPreset::Balanced,
                    "quality" => QualityPreset::Quality,
                    "high-quality" => QualityPreset::HighQuality,
                    other => return Err(format!("unknown preset {other}").into()),
                };
            }
            "--rc" => config.rate_control = parse_rate_control(&value()?)?,
            "--bframes" => config.b_frames.pattern = value()?.parse()?,
            "--max-b" => config.b_frames.max_consecutive = Some(value()?.parse()?),
            "--adaptive-minigop" => config.b_frames.adaptive_mini_gop = true,
            "--pa" => config.pre_analysis = Some(pa(config)),
            "--lookahead" => {
                config.pre_analysis = Some(PreAnalysis {
                    lookahead_depth: value()?.parse()?,
                    ..pa(config)
                });
            }
            "--taq" => {
                let temporal_aq = match value()?.as_str() {
                    "0" => TemporalAq::None,
                    "1" => TemporalAq::Mode1,
                    "2" => TemporalAq::Mode2,
                    other => return Err(format!("unknown temporal AQ mode {other}").into()),
                };
                config.pre_analysis = Some(PreAnalysis {
                    temporal_aq,
                    ..pa(config)
                });
            }
            "--paq" => {
                config.pre_analysis = Some(PreAnalysis {
                    perceptual_aq: PerceptualAq::Caq,
                    ..pa(config)
                });
            }
            "--caq-strength" => {
                let caq_strength = match value()?.as_str() {
                    "low" => CaqStrength::Low,
                    "medium" => CaqStrength::Medium,
                    "high" => CaqStrength::High,
                    other => return Err(format!("unknown CAQ strength {other}").into()),
                };
                config.pre_analysis = Some(PreAnalysis {
                    caq_strength,
                    ..pa(config)
                });
            }
            "--no-scene-change" => {
                config.pre_analysis = Some(PreAnalysis {
                    scene_change_detection: false,
                    ..pa(config)
                });
            }
            "--pa-motion-boost" => {
                config.pre_analysis = Some(PreAnalysis {
                    high_motion_quality_boost: true,
                    ..pa(config)
                });
            }
            "--aq" => {
                config.aq_mode = match value()?.as_str() {
                    "none" => AqMode::None,
                    "caq" => AqMode::Caq,
                    other => return Err(format!("unknown AQ mode {other}").into()),
                };
            }
            "--no-screen-content" => config.screen_content_tools = false,
            "--no-palette" => config.palette_mode = false,
            "--motion-boost" => config.high_motion_quality_boost = true,
            "--refs" => config.max_reference_frames = value()?.parse()?,
            "--latency" => {
                config.latency_mode = match value()?.as_str() {
                    "none" => LatencyMode::None,
                    "power-saving-real-time" => LatencyMode::PowerSavingRealTime,
                    "real-time" => LatencyMode::RealTime,
                    "lowest" => LatencyMode::LowestLatency,
                    other => return Err(format!("unknown latency mode {other}").into()),
                };
            }
            "--input-full-timeout" => {
                config.input_full_timeout = Duration::from_millis(value()?.parse()?);
            }
            other => return Err(format!("unknown argument {other} (try --help)").into()),
        }
    }
    Ok(Some(options))
}

/// Minimum, mean and maximum of a series, kept incrementally.
#[derive(Default)]
struct Spread {
    count: u64,
    sum: f64,
    min: f64,
    max: f64,
}

impl Spread {
    fn add(&mut self, value: f64) {
        if self.count == 0 || value < self.min {
            self.min = value;
        }
        if self.count == 0 || value > self.max {
            self.max = value;
        }
        self.sum += value;
        self.count += 1;
    }

    fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / float(self.count)
        }
    }
}

/// When a packet came out, which decides whether its delay is typical.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// While frames are still being submitted.
    Steady,
    /// From `finish()`, where the delay is cut short by the drain.
    Finishing,
}

/// Receives packets: writes them, checks them, measures them.
struct Sink {
    writer: Option<IvfWriter>,
    frame_duration: i64,
    dump: u64,
    /// `(frame index, when submit returned)` for frames not yet output.
    in_flight: VecDeque<(u64, Instant)>,
    last_submitted: u64,
    packets: u64,
    bytes: u64,
    /// `(frame index, packet number)` of every sync packet.
    sync_frames: Vec<(u64, u64)>,
    previous_index: Option<u64>,
    timestamp_errors: u64,
    missing_frames: u64,
    with_temporal_delimiter: u64,
    with_sequence_header: u64,
    with_hidden_frames: u64,
    with_show_existing: u64,
    without_size_fields: u64,
    sync_without_header: u64,
    largest_packet: usize,
    latency_frames: Spread,
    latency_ms: Spread,
}

impl Sink {
    fn accept(&mut self, packet: &Packet, phase: Phase) -> AnyResult<()> {
        let index = u64::try_from(packet.pts / self.frame_duration)?;
        if packet.pts % self.frame_duration != 0
            || packet.dts != packet.pts
            || i64::from(packet.duration) != self.frame_duration
        {
            self.timestamp_errors += 1;
        }
        match self.previous_index {
            Some(previous) if index <= previous => self.timestamp_errors += 1,
            Some(previous) => self.missing_frames += index - previous - 1,
            None => {}
        }
        self.previous_index = Some(index);

        let info = TemporalUnitInfo::inspect(&packet.data)?;
        let starts_with_delimiter = matches!(
            ObuReader::new(&packet.data).next(),
            Some(Ok(obu)) if obu.obu_type == ObuType::TemporalDelimiter
        );
        self.with_temporal_delimiter +=
            u64::from(starts_with_delimiter && info.temporal_delimiters == 1);
        self.with_sequence_header += u64::from(info.sequence_headers > 0);
        self.with_hidden_frames += u64::from(info.hidden_frames > 0);
        self.with_show_existing += u64::from(info.show_existing_frames > 0);
        self.without_size_fields += u64::from(!info.all_obus_have_size_fields);
        if packet.is_sync() {
            self.sync_frames.push((index, self.packets));
            self.sync_without_header += u64::from(!info.is_random_access_point());
        }
        if self.packets < self.dump {
            println!(
                "  packet {:>4}: frame {:>4} sync={:<5} {:>8} B  {}",
                self.packets,
                index,
                packet.is_sync(),
                packet.data.len(),
                ObuSummary(&packet.data)
            );
        }

        while let Some(&(submitted_index, at)) = self.in_flight.front() {
            if submitted_index > index {
                break;
            }
            self.in_flight.pop_front();
            if submitted_index == index && phase == Phase::Steady {
                self.latency_frames
                    .add(float(self.last_submitted.saturating_sub(index)));
                self.latency_ms.add(at.elapsed().as_secs_f64() * 1000.0);
            }
        }

        self.packets += 1;
        self.bytes += packet.data.len() as u64;
        self.largest_packet = self.largest_packet.max(packet.data.len());
        if let Some(writer) = &mut self.writer {
            writer.write_frame(index, &packet.data)?;
        }
        Ok(())
    }

    /// Polls the encoder until it has nothing more.
    fn drain(&mut self, encoder: &mut Av1Encoder) -> AnyResult<()> {
        while let Some(packet) = encoder.poll()? {
            self.accept(&packet, Phase::Steady)?;
        }
        Ok(())
    }
}

/// Describes the observed key frames against the configured GOP: a key
/// frame is due `gop` encoded frames after the previous one; anything
/// earlier was forced by the caller or inserted by the encoder (scene
/// change). `sync` holds `(frame index, packet number)` of each sync packet.
fn describe_cadence(sync: &[(u64, u64)], gop: u64, forced: &[u64], packets: u64) -> String {
    let mut late = Vec::new();
    let mut forced_seen = Vec::new();
    let mut inserted = Vec::new();
    let mut previous: Option<u64> = None;
    for &(index, ordinal) in sync {
        match previous {
            None if ordinal != 0 => late.push(index),
            None => {}
            Some(before) if gop != 0 && ordinal - before == gop => {}
            Some(before) if gop == 0 || ordinal - before < gop => {
                if forced.contains(&index) {
                    forced_seen.push(index);
                } else {
                    inserted.push(index);
                }
            }
            Some(_) => late.push(index),
        }
        previous = Some(ordinal);
    }
    // A key frame that should have come before the end but did not.
    let overdue = previous.is_some_and(|last| gop != 0 && last + gop < packets);
    let mut text = if late.is_empty() && !overdue {
        format!("OK: a key frame {gop} encoded frames after the previous one, never later")
    } else {
        format!("WRONG: key frames late at {late:?}, one missing at the end: {overdue}")
    };
    if !forced_seen.is_empty() {
        text.push_str(&format!(
            "; forced key frames honoured at {forced_seen:?} (each restarts the GOP)"
        ));
    }
    if !inserted.is_empty() {
        text.push_str(&format!(
            "; encoder-inserted key frames at {inserted:?} (each restarts the GOP)"
        ));
    }
    text
}

fn print_memory(label: &str, memory: MemoryUsage) {
    println!(
        "  {label:<14} private {:>8.1} MiB  working set {:>8.1} MiB  GPU {:>8.1} MiB",
        mib(memory.private),
        mib(memory.working_set),
        mib(memory.gpu)
    );
}

/// Creates and drops `rounds` encoders, each left in a different state:
/// a varying number of frames inside, polled or not, finished or not.
/// With `frame_interval` the frames are submitted at that pace.
fn churn(
    rounds: u64,
    runtime: &AmfRuntime,
    gpu: &support::Gpu,
    source: &mut Source,
    config: &Av1EncoderConfig,
    frame_interval: Option<Duration>,
) -> AnyResult<()> {
    let before = MemoryUsage::read(&gpu.adapter);
    let started = Instant::now();
    let guards = Arc::new(GuardStats::default());
    let mut submitted = 0u64;
    // Surfaces AMF still held when an encoder was about to be dropped, and
    // guards that were still alive right after each drop.
    let mut held_before_drop = 0u64;
    let mut alive_after_drop = 0i64;
    let mut quarter_memory = Vec::new();
    for round in 0..rounds {
        let mut encoder = Av1Encoder::new(runtime, &gpu.device, config)?;
        let round_started = Instant::now();
        for index in 0..round % 40 {
            if let Some(interval) = frame_interval {
                let due = round_started + interval.mul_f64(float(index));
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
            let Some(frame) = source.frame(index)? else {
                break;
            };
            let guard = frame.guard(&guards, index);
            match encoder.submit(&frame.texture, index, FrameType::Auto, guard) {
                Ok(()) => submitted += 1,
                Err(error) if error.is_overloaded() => {}
                Err(error) => return Err(error.into()),
            }
            if round % 2 == 0 {
                while encoder.poll()?.is_some() {}
            }
        }
        if round % 3 == 0 {
            encoder.finish()?;
        }
        held_before_drop += encoder.surface_counts().outstanding();
        drop(encoder);
        alive_after_drop += guards.live.load(Ordering::Acquire);
        if rounds >= 4 && (round + 1) % (rounds / 4) == 0 {
            quarter_memory.push((round + 1, MemoryUsage::read(&gpu.adapter)));
        }
    }
    println!(
        "churn: {rounds} encoders created and dropped in {:.2} s, {submitted} frames submitted; AMF held {held_before_drop} surfaces in all when the encoders were dropped, {alive_after_drop} guards were alive after a drop, {} are alive now",
        started.elapsed().as_secs_f64(),
        guards.live.load(Ordering::Acquire)
    );
    println!(
        "churn guard threads: {} guards dropped on the encoder's thread, {} on other threads",
        guards.dropped_on_encoder_thread.load(Ordering::Acquire),
        guards.dropped_elsewhere.load(Ordering::Acquire)
    );
    print_memory("before churn", before);
    for (round, memory) in quarter_memory {
        print_memory(&format!("after {round}"), memory);
    }
    Ok(())
}

/// Sets the system timer to 1 ms for the lifetime of the value, so paced
/// runs sleep accurately.
struct TimerResolution;

impl TimerResolution {
    fn new() -> Self {
        // SAFETY: plain call; paired with `timeEndPeriod` in `Drop`.
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: matches the `timeBeginPeriod(1)` in `new`.
        unsafe { timeEndPeriod(1) };
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear run: set up, encode loop, tear down, report"
)]
fn run(options: &Options) -> AnyResult<()> {
    let config = &options.config;
    let runtime = AmfRuntime::load()?;
    if let Some(level) = options.trace {
        runtime.set_console_trace(level)?;
    }
    let gpu = support::create_amd_device()?;
    println!("AMF runtime {} on {}", runtime.version(), gpu.name);

    let setup = Instant::now();
    let mut source = Source::new(
        &gpu.device,
        &gpu.context,
        &SourceOptions {
            width: config.width,
            height: config.height,
            input: options.input.as_deref(),
            preload: options.preload,
            repeat: options.repeat,
            shader_resource: options.shader_resource,
        },
    )?;
    let frames = match (options.frames, source.preloaded_frames()) {
        (Some(frames), _) => frames,
        (None, Some(_)) => 600,
        (None, None) => u64::MAX,
    };
    match (&options.input, source.preloaded_frames()) {
        (None, Some(count)) => println!(
            "input: synthetic pattern, {count} distinct frames preloaded in {:.1} s",
            setup.elapsed().as_secs_f64()
        ),
        (Some(path), Some(count)) => println!(
            "input: {} ({count} frames preloaded and cycled)",
            path.display()
        ),
        (Some(path), None) => println!("input: {} (streamed)", path.display()),
        (None, None) => {}
    }
    let frame_interval = Duration::from_secs_f64(
        f64::from(config.frame_rate.den) / f64::from(config.frame_rate.num),
    );
    let _timer = options.paced.then(TimerResolution::new);
    if options.churn > 0 {
        let pace = options.paced.then_some(frame_interval);
        churn(options.churn, &runtime, &gpu, &mut source, config, pace)?;
    }
    let memory_before = MemoryUsage::read(&gpu.adapter);

    let creating = Instant::now();
    let mut encoder = Av1Encoder::new(&runtime, &gpu.device, config)?;
    let creation_time = creating.elapsed();
    println!("config: {config:?}");
    let sequence_header = encoder.sequence_header();
    println!(
        "sequence header ({} bytes): {}  [{}]",
        sequence_header.len(),
        hex(&sequence_header),
        ObuSummary(&sequence_header)
    );
    let extra_data_at_start = encoder.amf_extra_data()?;
    println!(
        "Av1ExtraData    ({} bytes): {}",
        extra_data_at_start.len(),
        hex(&extra_data_at_start)
    );
    if !encoder.ignored_settings().is_empty() {
        println!(
            "optional settings ignored by this runtime: {:?}",
            encoder.ignored_settings()
        );
    }
    if options.show_properties {
        println!("effective encoder properties:");
        for (name, value) in encoder.effective_properties()? {
            println!("  {name:<40} = {value}");
        }
    }

    let track = encoder.video_track_config();
    let writer = match &options.out {
        Some(path) => Some(IvfWriter::create(
            path,
            config.width,
            config.height,
            config.frame_rate.num,
            config.frame_rate.den,
        )?),
        None => None,
    };
    let mut sink = Sink {
        writer,
        frame_duration: i64::from(track.frame_duration),
        dump: options.dump,
        in_flight: VecDeque::with_capacity(128),
        last_submitted: 0,
        packets: 0,
        bytes: 0,
        sync_frames: Vec::new(),
        previous_index: None,
        timestamp_errors: 0,
        missing_frames: 0,
        with_temporal_delimiter: 0,
        with_sequence_header: 0,
        with_hidden_frames: 0,
        with_show_existing: 0,
        without_size_fields: 0,
        sync_without_header: 0,
        largest_packet: 0,
        latency_frames: Spread::default(),
        latency_ms: Spread::default(),
    };
    let guard_stats = Arc::new(GuardStats::default());

    let mut accepted = 0u64;
    let mut dropped = 0u64;
    let mut retries = 0u64;
    let mut late = Spread::default();
    let mut submit_ms = Spread::default();
    let mut poll_ms = Spread::default();
    let mut next_memory_report = options.mem_interval;
    let mut memory_baseline: Option<(Duration, MemoryUsage)> = None;
    let mut dropped_mid_stream = false;

    let start = Instant::now();
    let mut frame_index = 0u64;
    while frame_index < frames {
        if options.paced {
            let due = start + frame_interval.mul_f64(float(frame_index));
            loop {
                sink.drain(&mut encoder)?;
                let now = Instant::now();
                if now >= due {
                    late.add((now - due).as_secs_f64() * 1000.0);
                    break;
                }
                std::thread::sleep((due - now).min(Duration::from_millis(1)));
            }
        }
        let Some(frame) = source.frame(frame_index)? else {
            break;
        };
        let frame_type = if options.force_key.contains(&frame_index) {
            FrameType::ForceKey
        } else {
            FrameType::Auto
        };
        guard_stats
            .last_submitted
            .store(frame_index, Ordering::Release);
        loop {
            let guard = frame.guard(&guard_stats, frame_index);
            let submitting = Instant::now();
            let result = encoder.submit(&frame.texture, frame_index, frame_type, guard);
            submit_ms.add(submitting.elapsed().as_secs_f64() * 1000.0);
            match result {
                Ok(()) => {
                    accepted += 1;
                    sink.last_submitted = frame_index;
                    sink.in_flight.push_back((frame_index, Instant::now()));
                    break;
                }
                // A real-time pipeline drops the frame; a file encode waits.
                Err(error) if error.is_overloaded() && options.paced => {
                    dropped += 1;
                    break;
                }
                Err(error) if error.is_overloaded() => {
                    retries += 1;
                    sink.drain(&mut encoder)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let polling = Instant::now();
        sink.drain(&mut encoder)?;
        poll_ms.add(polling.elapsed().as_secs_f64() * 1000.0);
        frame_index += 1;

        if let (Some(interval), Some(due)) = (options.mem_interval, next_memory_report)
            && start.elapsed() >= due
        {
            let memory = MemoryUsage::read(&gpu.adapter);
            let elapsed = start.elapsed();
            println!(
                "[{:>7.1} s] {frame_index} frames, {:.1} fps, AMF holds {} surfaces, {} INPUT_FULL",
                elapsed.as_secs_f64(),
                float(frame_index) / elapsed.as_secs_f64(),
                encoder.surface_counts().outstanding(),
                encoder.stats().input_full_events
            );
            print_memory("", memory);
            memory_baseline.get_or_insert((elapsed, memory));
            next_memory_report = Some(due + interval);
        }

        if options.drop_after == Some(frame_index) {
            dropped_mid_stream = true;
            break;
        }
    }
    let submit_time = start.elapsed();
    let extra_data_now = encoder.amf_extra_data()?;
    if extra_data_now != extra_data_at_start {
        println!(
            "Av1ExtraData changed while encoding ({} bytes): {}",
            extra_data_now.len(),
            hex(&extra_data_now)
        );
    }
    let surfaces_at_end = encoder.surface_counts();
    let guards_live_at_end = guard_stats.live.load(Ordering::Acquire);

    let (finish_time, finish_packets) = if dropped_mid_stream {
        (Duration::ZERO, 0)
    } else {
        let finishing = Instant::now();
        let rest = encoder.finish()?;
        for packet in &rest {
            sink.accept(packet, Phase::Finishing)?;
        }
        (finishing.elapsed(), rest.len())
    };
    let total_time = start.elapsed();
    let surfaces_after_finish = encoder.surface_counts();
    let stats = encoder.stats();

    let dropping = Instant::now();
    drop(encoder);
    let drop_time = dropping.elapsed();
    let guards_live_after_drop = guard_stats.live.load(Ordering::Acquire);
    let memory_after = MemoryUsage::read(&gpu.adapter);
    if let Some(writer) = sink.writer.take() {
        writer.finish()?;
    }

    // ---- report ----
    let fps = f64::from(config.frame_rate.num) / f64::from(config.frame_rate.den);
    println!();
    println!(
        "mode: {}{}",
        if options.paced {
            "paced at the frame rate"
        } else {
            "as fast as possible"
        },
        if dropped_mid_stream {
            ", encoder dropped mid-stream without finish()"
        } else {
            ""
        }
    );
    println!(
        "frames: {accepted} accepted, {dropped} dropped as overloaded, {} packets ({} from finish())",
        sink.packets, finish_packets
    );
    println!(
        "speed: {:.1} fps while submitting ({:.2} s), {:.1} fps including finish ({:.2} s) -> {:.2}x real time",
        float(accepted) / submit_time.as_secs_f64(),
        submit_time.as_secs_f64(),
        float(sink.packets) / total_time.as_secs_f64(),
        total_time.as_secs_f64(),
        float(sink.packets) / total_time.as_secs_f64() / fps
    );
    if options.paced {
        println!(
            "pacing: submit started {:.2} ms late on average, {:.2} ms worst",
            late.mean(),
            late.max
        );
    }
    println!(
        "calls: submit() took {:.3} ms on average, {:.2} ms worst; polling after it {:.3} ms on average, {:.2} ms worst",
        submit_ms.mean(),
        submit_ms.max,
        poll_ms.mean(),
        poll_ms.max
    );
    println!(
        "output delay: {:.0} / {:.1} / {:.0} frames (min/mean/max), {:.1} / {:.1} / {:.1} ms, over {} packets",
        sink.latency_frames.min,
        sink.latency_frames.mean(),
        sink.latency_frames.max,
        sink.latency_ms.min,
        sink.latency_ms.mean(),
        sink.latency_ms.max,
        sink.latency_frames.count
    );
    let seconds = float(sink.packets) / fps;
    if seconds > 0.0 {
        println!(
            "bitrate: {:.2} Mbit/s ({} bytes over {:.2} s of video), largest packet {} bytes",
            float(sink.bytes) * 8.0 / seconds / 1e6,
            sink.bytes,
            seconds,
            sink.largest_packet
        );
    }
    println!(
        "AMF_INPUT_FULL: {} events, {} frames delayed, {} frames rejected (retried {retries}x), {:.1} ms waited",
        stats.input_full_events,
        stats.frames_delayed,
        stats.frames_overloaded,
        stats.input_full_wait.as_secs_f64() * 1000.0
    );

    let shown: Vec<String> = sink
        .sync_frames
        .iter()
        .take(24)
        .map(|(index, _)| index.to_string())
        .collect();
    println!(
        "sync frames ({}): {}{}",
        sink.sync_frames.len(),
        shown.join(" "),
        if sink.sync_frames.len() > 24 {
            " .."
        } else {
            ""
        }
    );
    let forced_missed: Vec<u64> = options
        .force_key
        .iter()
        .copied()
        .filter(|index| {
            *index < frame_index && !sink.sync_frames.iter().any(|(sync, _)| sync == index)
        })
        .collect();
    if !forced_missed.is_empty() {
        println!("forced key frames NOT produced (or their frame was dropped): {forced_missed:?}");
    }
    if !dropped_mid_stream {
        println!(
            "key frame cadence: {}",
            describe_cadence(
                &sink.sync_frames,
                u64::from(config.gop_length),
                &options.force_key,
                sink.packets
            )
        );
    }
    println!(
        "timestamps: {} errors (pts not a multiple of the frame duration, dts != pts, wrong duration, or not increasing), {} frame indexes missing",
        sink.timestamp_errors, sink.missing_frames
    );
    println!(
        "bitstream: {} of {} packets start with their only temporal delimiter, {} carry a sequence header, {} have hidden frames, {} use show_existing_frame, {} have an OBU without a size field, {} sync packets lack a header; AMF frame type disagreed {} times, in-band sequence header differed from sequence_header() {} times",
        sink.with_temporal_delimiter,
        sink.packets,
        sink.with_sequence_header,
        sink.with_hidden_frames,
        sink.with_show_existing,
        sink.without_size_fields,
        sink.sync_without_header,
        stats.frame_type_mismatches,
        stats.sequence_header_mismatches
    );
    let released = guard_stats.released.load(Ordering::Acquire);
    println!(
        "surfaces: AMF held at most {} input textures at once; {} still held after the last submit, {} after finish(), {} guards alive after drop",
        guard_stats.max_live.load(Ordering::Acquire),
        surfaces_at_end.outstanding(),
        surfaces_after_finish.outstanding(),
        guards_live_after_drop
    );
    if released > 0 {
        println!(
            "keep-alive release: a guard is dropped {:.1} frames after its submit on average, {} at most ({:.1} ms at most); {} guards alive at the last submit",
            float(guard_stats.lag_frames_sum.load(Ordering::Acquire)) / float(released),
            guard_stats.lag_frames_max.load(Ordering::Acquire),
            float(guard_stats.lag_micros_max.load(Ordering::Acquire)) / 1000.0,
            guards_live_at_end
        );
    }
    println!(
        "guard threads: {} guards dropped on the encoder's thread, {} on other threads",
        guard_stats
            .dropped_on_encoder_thread
            .load(Ordering::Acquire),
        guard_stats.dropped_elsewhere.load(Ordering::Acquire)
    );
    println!(
        "lifecycle: new() took {:.1} ms, finish() {:.1} ms, drop {:.1} ms; texture pool size {}",
        creation_time.as_secs_f64() * 1000.0,
        finish_time.as_secs_f64() * 1000.0,
        drop_time.as_secs_f64() * 1000.0,
        source.pool_size()
    );
    println!("memory:");
    print_memory("before encoder", memory_before);
    if let Some((at, memory)) = memory_baseline {
        print_memory(&format!("at {:.0} s", at.as_secs_f64()), memory);
    }
    print_memory("after drop", memory_after);
    if let Some(path) = &options.out {
        println!("wrote {}", path.display());
    }
    Ok(())
}

fn main() -> AnyResult<()> {
    // The library reports trouble (a surface AMF never released, a guard
    // that panicked) through `tracing`; show it.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();
    match parse_options()? {
        Some(options) => run(&options),
        None => {
            print!("{HELP}");
            Ok(())
        }
    }
}
