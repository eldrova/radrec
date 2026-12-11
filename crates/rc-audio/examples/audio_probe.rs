//! Records from the audio pipeline to `out\<name>.aac` (ADTS), optionally
//! the pre-encoder PCM to `out\<name>.wav`, and prints running statistics.
//!
//! ```text
//! audio_probe [--seconds 10] [--source system|game:PID] [--name probe]
//!             [--wav] [--stats-ms 1000] [--latency-ms 150]
//!             [--toggle-ms M]          # alternate game:PID <-> system every M ms
//!             [--self-tone FREQ]       # play a tone from this process too
//!             [--system-exclude]       # system = exclude-tree process loopback
//!                                      # instead of default-endpoint loopback
//! audio_probe --impulse [--name impulse]   # encoder delay test, no capture
//! ```
//!
//! Every line is prefixed with the time since start. Stats are also written
//! to `out\<name>_stats.csv`.

#![expect(unsafe_code, reason = "WASAPI render calls in the shared tone module")]

#[path = "common/tone.rs"]
mod tone;

use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use rc_audio::aac::{AacEncoder, FRAME_SAMPLES};
use rc_audio::adts::AscInfo;
use rc_audio::sys::{ComGuard, MfGuard, qpc_now_ticks};
use rc_audio::wav::WavWriter;
use rc_audio::{AudioPipeline, AudioSource, AudioStats, PipelineOptions};
use rc_core::{AudioCodec, Epoch};

struct Args {
    seconds: f64,
    source: AudioSource,
    name: String,
    wav: bool,
    stats_ms: u64,
    latency_ms: Option<u32>,
    toggle_ms: Option<u64>,
    self_tone: Option<f64>,
    impulse: bool,
    system_capture: rc_audio::SystemCapture,
}

fn parse() -> Result<Args, Box<dyn Error>> {
    let mut a = Args {
        seconds: 10.0,
        source: AudioSource::System,
        name: "probe".into(),
        wav: false,
        stats_ms: 1000,
        latency_ms: None,
        toggle_ms: None,
        self_tone: None,
        impulse: false,
        system_capture: rc_audio::SystemCapture::DefaultEndpoint,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => a.seconds = val()?.parse()?,
            "--source" => {
                let v = val()?;
                a.source = if v == "system" {
                    AudioSource::System
                } else if let Some(pid) = v.strip_prefix("game:") {
                    AudioSource::Game { pid: pid.parse()? }
                } else {
                    return Err("--source system|game:PID".into());
                };
            }
            "--name" => a.name = val()?.clone(),
            "--wav" => a.wav = true,
            "--stats-ms" => a.stats_ms = val()?.parse()?,
            "--latency-ms" => a.latency_ms = Some(val()?.parse()?),
            "--toggle-ms" => a.toggle_ms = Some(val()?.parse()?),
            "--self-tone" => a.self_tone = Some(val()?.parse()?),
            "--impulse" => a.impulse = true,
            "--system-exclude" => a.system_capture = rc_audio::SystemCapture::ExcludeSelf,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(a)
}

fn out_dir() -> Result<PathBuf, Box<dyn Error>> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("out");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse()?;
    if args.impulse {
        return impulse(&args);
    }
    record(&args)
}

/// Encodes silence with impulses at known positions (no capture) so the
/// encoder delay can be measured by decoding with ffmpeg.
fn impulse(args: &Args) -> Result<(), Box<dyn Error>> {
    let _com = ComGuard::new()?;
    let _mf = MfGuard::new()?;
    let mut enc = AacEncoder::new()?;
    let asc = enc.audio_specific_config().to_vec();
    println!("AudioSpecificConfig: {asc:02X?}");
    let info = AscInfo::parse(&asc)?;
    let dir = out_dir()?;
    let mut aac = BufWriter::new(File::create(dir.join(format!("{}.aac", args.name)))?);
    let mut wav = WavWriter::new(
        BufWriter::new(File::create(dir.join(format!("{}.wav", args.name)))?),
        48_000,
        2,
    )?;
    let impulses = [300usize, 1_500, 10_000, 60_000, 140_000];
    println!("impulses at samples {impulses:?}");
    let frames = 144_000 / FRAME_SAMPLES;
    let mut pcm = vec![0i16; FRAME_SAMPLES * 2];
    let mut packets = 0usize;
    let mut write_err: Option<std::io::Error> = None;
    let mut emit = |d: &[u8]| {
        packets += 1;
        let r = info
            .adts_header(d.len())
            .map_err(std::io::Error::other)
            .and_then(|h| aac.write_all(&h))
            .and_then(|()| aac.write_all(d));
        if let Err(e) = r {
            write_err = Some(e);
        }
    };
    for f in 0..frames {
        pcm.fill(0);
        for &i in &impulses {
            let start = f * FRAME_SAMPLES;
            if (start..start + FRAME_SAMPLES).contains(&i)
                && let Some(s) = pcm.get_mut((i - start) * 2..(i - start) * 2 + 2)
            {
                s.fill(16_384);
            }
        }
        wav.write_samples(&pcm)?;
        enc.encode(&pcm, &mut emit)?;
    }
    enc.drain(&mut emit)?;
    drop(emit);
    if let Some(e) = write_err {
        return Err(e.into());
    }
    aac.flush()?;
    wav.finish()?;
    println!(
        "input frames {} ({} samples), packets {packets} ({} samples)",
        frames,
        frames * FRAME_SAMPLES,
        packets * FRAME_SAMPLES
    );
    Ok(())
}

fn record(args: &Args) -> Result<(), Box<dyn Error>> {
    let dir = out_dir()?;
    let start = Instant::now();
    let ts = move || start.elapsed().as_secs_f64();

    let self_tone_stop = Arc::new(AtomicBool::new(false));
    let self_tone = args.self_tone.map(|freq| {
        let stop = Arc::clone(&self_tone_stop);
        let seconds = args.seconds;
        std::thread::spawn(move || {
            let cfg = tone::ToneConfig {
                freq,
                db: -30.0,
                seconds,
                clicks: None,
                click_db: -12.0,
                noise: false,
                noise_db: None,
            };
            if let Err(e) = tone::play(cfg, &stop, |c| {
                println!("SELF_CLICK frame={} qpc={}", c.frame, c.qpc);
            }) {
                eprintln!("self tone failed: {e}");
            }
        })
    });

    let epoch = Epoch {
        qpc_ticks: qpc_now_ticks(),
    };
    println!("EPOCH {}", epoch.qpc_ticks);

    // Writer threads keep file I/O off the audio thread.
    let (pkt_tx, pkt_rx) = channel::<rc_core::Packet>();
    let (pcm_tx, pcm_rx) = channel::<Vec<i16>>();
    let pcm_tap: Option<rc_audio::PcmTap> = if args.wav {
        Some(Box::new(move |pcm: &[i16]| {
            let _ = pcm_tx.send(pcm.to_vec());
        }))
    } else {
        None
    };
    let pipeline = AudioPipeline::start_with(
        epoch,
        PipelineOptions {
            pcm_tap,
            latency_ms: args.latency_ms,
            initial_source: Some(args.source),
            system_capture: args.system_capture,
        },
        Box::new(move |p| {
            let _ = pkt_tx.send(p);
        }),
    )?;
    let config = pipeline.track_config();
    let AudioCodec::AacLc {
        audio_specific_config,
    } = &config.codec;
    println!(
        "track: {} Hz, {} ch, {} samples/frame, delay {}, {} bps, ASC {:02X?}",
        config.sample_rate,
        config.channels,
        config.samples_per_frame,
        config.encoder_delay,
        config.bitrate,
        audio_specific_config
    );
    let info = AscInfo::parse(audio_specific_config)?;

    let aac_path = dir.join(format!("{}.aac", args.name));
    let aac_writer = std::thread::spawn(move || -> std::io::Result<(u64, i64)> {
        let mut f = BufWriter::new(File::create(aac_path)?);
        let mut n = 0u64;
        let mut next_pts = 0i64;
        for p in pkt_rx {
            if p.pts != next_pts || p.duration != 1024 || !p.is_sync() {
                eprintln!("packet sequence error: pts {} expected {next_pts}", p.pts);
            }
            next_pts = p.end_pts();
            let h = info
                .adts_header(p.data.len())
                .map_err(std::io::Error::other)?;
            f.write_all(&h)?;
            f.write_all(&p.data)?;
            n += 1;
        }
        f.flush()?;
        Ok((n, next_pts))
    });
    let wav_path = dir.join(format!("{}.wav", args.name));
    let wav_writer = args.wav.then(|| {
        std::thread::spawn(move || -> std::io::Result<u64> {
            let mut w = WavWriter::new(BufWriter::new(File::create(wav_path)?), 48_000, 2)?;
            let mut frames = 0u64;
            for block in pcm_rx {
                w.write_samples(&block)?;
                frames += u64::try_from(block.len() / 2).unwrap_or(0);
            }
            w.finish()?;
            Ok(frames)
        })
    });

    let mut csv = BufWriter::new(File::create(dir.join(format!("{}_stats.csv", args.name)))?);
    writeln!(
        csv,
        "t_s,frames_out,qpc_frames,packets_out,switches,active,fallback,\
         sys_packets,sys_input_frames,sys_resyncs,sys_gap_frames,sys_err,sys_err_filt,sys_corr_ppm,sys_rate_ppm,sys_lat_ms,sys_lat_min,sys_lat_max,sys_silent,sys_devjumps,sys_tserr,\
         game_packets,game_input_frames,game_resyncs,game_gap_frames,game_err,game_err_filt,game_corr_ppm,game_rate_ppm,game_lat_ms,game_silent,game_starts,\
         silent_mix_sys,silent_mix_game,calibrations,game_offset_ms,last_cal_lag_ms,last_cal_rho,game_ff_ppm"
    )?;

    let deadline = Duration::from_secs_f64(args.seconds);
    let mut next_stats = Duration::from_millis(args.stats_ms);
    let mut next_toggle = args.toggle_ms.map(Duration::from_millis);
    let mut on_game = matches!(args.source, AudioSource::Game { .. });
    let mut last_status = pipeline.status();
    println!("[{:8.3}] status {last_status:?}", ts());
    while start.elapsed() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        let el = start.elapsed();
        if let (Some(t), AudioSource::Game { pid }) = (next_toggle, args.source)
            && el >= t
        {
            on_game = !on_game;
            let src = if on_game {
                AudioSource::Game { pid }
            } else {
                AudioSource::System
            };
            println!("[{:8.3}] SWITCH -> {src:?} (qpc {})", ts(), qpc_now_ticks());
            pipeline.set_source(src);
            next_toggle = Some(t + Duration::from_millis(args.toggle_ms.unwrap_or(1000)));
        }
        let status = pipeline.status();
        if status != last_status {
            println!("[{:8.3}] status {status:?}", ts());
            last_status = status;
        }
        if el >= next_stats {
            next_stats += Duration::from_millis(args.stats_ms);
            let s = pipeline.stats();
            print_stats(ts(), &s);
            write_csv(&mut csv, ts(), &s, &status)?;
        }
    }
    let final_stats = pipeline.stats();
    let final_status = pipeline.status();
    drop(pipeline);
    self_tone_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(t) = self_tone {
        let _ = t.join();
    }
    csv.flush()?;
    let (packets, end_pts) = aac_writer.join().map_err(|_| "aac writer panicked")??;
    print_stats(ts(), &final_stats);
    println!("final status {final_status:?}");
    println!("packets written {packets}, end pts {end_pts}");
    if let Some(w) = wav_writer {
        let frames = w.join().map_err(|_| "wav writer panicked")??;
        println!("wav frames {frames}");
    }
    Ok(())
}

fn print_stats(t: f64, s: &AudioStats) {
    let sy = &s.system;
    let g = &s.game;
    println!(
        "[{t:8.3}] out {} (qpc-latency {:.0}, diff {:+.0}) pkts {} sw {} | SYS pk {} in {} rs {} gap {} err {:+.1}/{:+.2} corr {:+.1}ppm rate {:+.1}ppm lat {:.1}ms [{:.1},{:.1}] silent {} devjump {} | GAME pk {} in {} rs {} gap {} err {:+.1}/{:+.2} corr {:+.1} rate {:+.1} lat {:.1} starts {} | silent-mix sys {} game {} | cal {} off {:+.3}ms last {:+.3}ms rho {:.2} ff {:+.1}ppm devchg {}",
        s.frames_out,
        s.qpc_frames,
        f64_from(s.frames_out) - s.qpc_frames,
        s.packets_out,
        s.source_switches,
        sy.align.packets,
        sy.align.input_frames,
        sy.align.resyncs,
        sy.align.gap_frames,
        sy.align.last_error,
        sy.align.filtered_error,
        sy.align.correction_ppm,
        sy.align.measured_rate_ppm,
        sy.read_latency_ms_last,
        sy.read_latency_ms_min,
        sy.read_latency_ms_max,
        sy.silent_packets,
        sy.device_position_jumps,
        g.align.packets,
        g.align.input_frames,
        g.align.resyncs,
        g.align.gap_frames,
        g.align.last_error,
        g.align.filtered_error,
        g.align.correction_ppm,
        g.align.measured_rate_ppm,
        g.read_latency_ms_last,
        g.starts,
        s.silent_mix_frames_system,
        s.silent_mix_frames_game,
        s.calibrations,
        s.game_offset_ms,
        s.last_calibration_lag_ms,
        s.last_calibration_rho,
        s.game_rate_ppm,
        s.device_changes,
    );
}

fn write_csv(
    w: &mut impl Write,
    t: f64,
    s: &AudioStats,
    status: &rc_audio::AudioStatus,
) -> std::io::Result<()> {
    let sy = &s.system;
    let g = &s.game;
    let active = match status.active {
        AudioSource::System => "system".to_string(),
        AudioSource::Game { pid } => format!("game:{pid}"),
    };
    writeln!(
        w,
        "{t:.3},{},{:.1},{},{},{active},{},{},{},{},{},{:.2},{:.3},{:.3},{:.3},{:.2},{:.2},{:.2},{},{},{},{},{},{},{},{:.2},{:.3},{:.3},{:.3},{:.2},{},{},{},{},{},{:.4},{:.4},{:.3},{:.2}",
        s.frames_out,
        s.qpc_frames,
        s.packets_out,
        s.source_switches,
        status
            .fallback
            .map_or_else(String::new, |f| format!("{f:?}").replace(',', ";")),
        sy.align.packets,
        sy.align.input_frames,
        sy.align.resyncs,
        sy.align.gap_frames,
        sy.align.last_error,
        sy.align.filtered_error,
        sy.align.correction_ppm,
        sy.align.measured_rate_ppm,
        sy.read_latency_ms_last,
        sy.read_latency_ms_min,
        sy.read_latency_ms_max,
        sy.silent_packets,
        sy.device_position_jumps,
        sy.timestamp_error_flags,
        g.align.packets,
        g.align.input_frames,
        g.align.resyncs,
        g.align.gap_frames,
        g.align.last_error,
        g.align.filtered_error,
        g.align.correction_ppm,
        g.align.measured_rate_ppm,
        g.read_latency_ms_last,
        g.silent_packets,
        g.starts,
        s.silent_mix_frames_system,
        s.silent_mix_frames_game,
        s.calibrations,
        s.game_offset_ms,
        s.last_calibration_lag_ms,
        s.last_calibration_rho,
        s.game_rate_ppm,
    )
}

fn f64_from(v: i64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "frame counts")]
    let f = v as f64;
    f
}
