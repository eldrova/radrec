//! Prints raw packet metadata from one process-loopback client, to check
//! what `GetBuffer` reports (device position, QPC position, flags).
//!
//! ```text
//! loopback_raw [--pid PID] [--include] [--endpoint] [--seconds 3] [--every N]
//!              [--wav PATH]
//! ```
//! Default: exclude-tree on this process (system audio).
//!
//! ```text
//! loopback_raw --pid PID --phase-test N [--delay-us D]
//! ```
//! Starts a process capture of PID N times, each D µs after an endpoint
//! packet was read, and prints where its packet clock ticks relative to
//! the endpoint's packets. The capture is set up beforehand and only
//! started at that moment.

use std::error::Error;
use std::time::{Duration, Instant};

use rc_audio::loopback::{CaptureTarget, LoopbackCapture, LoopbackMode};
use rc_audio::sys::{ComGuard, qpc_now_ticks};

fn main() -> Result<(), Box<dyn Error>> {
    let mut pid = std::process::id();
    let mut mode = LoopbackMode::ExcludeTree;
    let mut endpoint = false;
    let mut seconds = 3.0f64;
    let mut every = 1u64;
    let mut wav_path: Option<String> = None;
    let mut phase_test: Option<u32> = None;
    let mut delay_us = 0i64;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pid" => pid = it.next().ok_or("--pid PID")?.parse()?,
            "--include" => mode = LoopbackMode::IncludeTree,
            "--endpoint" => endpoint = true,
            "--seconds" => seconds = it.next().ok_or("--seconds S")?.parse()?,
            "--every" => every = it.next().ok_or("--every N")?.parse()?,
            "--wav" => wav_path = Some(it.next().ok_or("--wav PATH")?.clone()),
            "--phase-test" => phase_test = Some(it.next().ok_or("--phase-test N")?.parse()?),
            "--delay-us" => delay_us = it.next().ok_or("--delay-us D")?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let _com = ComGuard::new()?;
    if let Some(n) = phase_test {
        return phase(pid, n, delay_us);
    }
    let mut wav = match &wav_path {
        Some(p) => Some(rc_audio::wav::WavWriter::new(
            std::io::BufWriter::new(std::fs::File::create(p)?),
            48_000,
            2,
        )?),
        None => None,
    };
    let mut pcm: Vec<i16> = Vec::with_capacity(8192);
    let t0 = qpc_now_ticks();
    let target = if endpoint {
        CaptureTarget::DefaultRenderEndpoint
    } else {
        CaptureTarget::Process { pid, mode }
    };
    let mut cap = LoopbackCapture::start(target.clone())?;
    println!("started {target:?} in {:.2} ms", ms(qpc_now_ticks() - t0));
    let start = Instant::now();
    let mut n = 0u64;
    let mut first: Option<(u64, u64)> = None;
    let mut frames_total = 0u64;
    let mut last_read = 0i64;
    let mut min_lat = i64::MAX;
    let mut expect_qpc: Option<i64> = None;
    let mut jumps = 0u64;
    // Runs of frames that are exactly 0.0 in the float data.
    let mut zero_run = 0u64;
    let mut zero_runs = 0u64;
    while start.elapsed() < Duration::from_secs_f64(seconds) {
        std::thread::sleep(Duration::from_millis(5));
        let res = cap.drain(|p| {
            if first.is_none() {
                println!("FIRST qpc={}", p.qpc_position);
            }
            let (d0, q0) = *first.get_or_insert((p.device_position, p.qpc_position));
            let lat = p.read_qpc - i64::try_from(p.qpc_position).unwrap_or(0);
            min_lat = min_lat.min(lat);
            let q = i64::try_from(p.qpc_position).unwrap_or(0);
            if let Some(e) = expect_qpc
                && (q - e).abs() > 1_000
            {
                jumps += 1;
                println!(
                    "JUMP at #{n} t={:.3}s raw frame {frames_total} ({:.4} s): qpc {:+.3} ms vs frame count, flags{}{}{} read-lat {:.3} ms",
                    start.elapsed().as_secs_f64(),
                    to_s(frames_total),
                    ms(q - e),
                    if p.samples.is_none() { " SILENT" } else { "" },
                    if p.discontinuity { " DISC" } else { "" },
                    if p.timestamp_error { " TSERR" } else { "" },
                    ms(lat)
                );
            }
            expect_qpc = Some(q + i64::from(p.frames) * 10_000_000 / 48_000);
            if n % every == every - 1 {
                let peak = p
                    .samples
                    .map_or(0.0f32, |s| s.iter().fold(0.0f32, |m, v| m.max(v.abs())));
                println!(
                    "#{n:5} frames {:4} dev {:10} (+{:8}) qpc +{:9.3} ms  read-qpc {:7.3} ms (min over block {:7.3})  sum-frames {:8} flags{}{}{} peak {:.4}",
                    p.frames,
                    p.device_position,
                    p.device_position.wrapping_sub(d0),
                    ms(i64::try_from(p.qpc_position).unwrap_or(0) - i64::try_from(q0).unwrap_or(0)),
                    ms(lat),
                    ms(min_lat),
                    frames_total,
                    if p.samples.is_none() { " SILENT" } else { "" },
                    if p.discontinuity { " DISC" } else { "" },
                    if p.timestamp_error { " TSERR" } else { "" },
                    peak
                );
                min_lat = i64::MAX;
            }
            match p.samples {
                Some(s) => {
                    for (i, fr) in s.as_chunks::<2>().0.iter().enumerate() {
                        if fr[0] == 0.0 && fr[1] == 0.0 {
                            zero_run += 1;
                        } else {
                            if zero_run >= 96 {
                                zero_runs += 1;
                                let at = frames_total + u64::try_from(i).unwrap_or(0);
                                println!(
                                    "ZERORUN of {zero_run} frames ending at raw frame {at} ({:.4} s), packet #{n} offset {i}, start offset {} qpc-read {:.3} ms",
                                    to_s(at),
                                    (at - zero_run) % 480,
                                    ms(lat)
                                );
                            }
                            zero_run = 0;
                        }
                    }
                }
                None => zero_run += u64::from(p.frames),
            }
            pcm.clear();
            match p.samples {
                Some(s) => pcm.extend(s.iter().map(|&v| rc_audio::dsp::mixer::to_i16(v))),
                None => pcm.resize(usize::try_from(p.frames).unwrap_or(0) * 2, 0),
            }
            if let Some(w) = wav.as_mut() {
                let _ = w.write_samples(&pcm);
            }
            frames_total += u64::from(p.frames);
            last_read = p.read_qpc;
            n += 1;
        });
        if let Err(e) = res {
            println!(
                "drain error after {:.3} s: {e}",
                start.elapsed().as_secs_f64()
            );
            break;
        }
    }
    if let Some(w) = wav {
        w.finish()?;
    }
    println!(
        "{jumps} timestamp jumps, {zero_runs} runs of exact zeros (2 ms or longer) inside audio"
    );
    println!(
        "{n} packets, {frames_total} frames, last read {:.1} ms ago",
        ms(qpc_now_ticks() - last_read)
    );
    Ok(())
}

fn to_s(frames: u64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "small frame counts")]
    let f = frames as f64;
    f / 48_000.0
}

fn ms(ticks: i64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "small tick deltas")]
    let t = ticks as f64;
    t / 10_000.0
}

/// Blocks until `cap` hands out a packet; returns the stamp and read time
/// of the last one of the batch.
fn next_packet(cap: &mut LoopbackCapture) -> Result<(i64, i64), Box<dyn Error>> {
    loop {
        let mut last = None;
        cap.drain(|p| {
            last = Some((i64::try_from(p.qpc_position).unwrap_or(0), p.read_qpc));
        })?;
        if let Some(l) = last {
            return Ok(l);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn phase(pid: u32, n: u32, delay_us: i64) -> Result<(), Box<dyn Error>> {
    let _mmcss = rc_audio::sys::MmcssGuard::register();
    let mut endpoint = LoopbackCapture::start(CaptureTarget::DefaultRenderEndpoint)?;
    for _ in 0..50 {
        next_packet(&mut endpoint)?;
    }
    let target = CaptureTarget::Process {
        pid,
        mode: LoopbackMode::IncludeTree,
    };
    for i in 0..n {
        let prepared = LoopbackCapture::prepare(target.clone())?;
        // Skip what queued up meanwhile, then take a fresh packet.
        next_packet(&mut endpoint)?;
        let (stamp, read) = next_packet(&mut endpoint)?;
        let wait_until = read + delay_us * 10;
        while qpc_now_ticks() < wait_until {
            std::hint::spin_loop();
        }
        let t_start = qpc_now_ticks();
        let mut cap = prepared.start()?;
        let t_started = qpc_now_ticks();
        let (first, _) = loop {
            let mut got = None;
            cap.drain(|p| {
                if got.is_none() {
                    got = Some((i64::try_from(p.qpc_position).unwrap_or(0), p.read_qpc));
                }
            })?;
            if let Some(g) = got {
                break g;
            }
            std::thread::sleep(Duration::from_micros(500));
        };
        // Where the process capture's packets are stamped within the
        // endpoint's 10 ms packet grid.
        let rel = (first - stamp).rem_euclid(100_000);
        println!(
            "#{i:3} start called {:6.2} ms after the endpoint read (which was {:6.2} ms before its stamp), took {:5.2} ms; first process stamp {:7.2} ms after the call; phase in the endpoint grid {:5.2} ms",
            ms(t_start - read),
            ms(stamp - read),
            ms(t_started - t_start),
            ms(first - t_start),
            ms(rel)
        );
        drop(cap);
        std::thread::sleep(Duration::from_millis(37));
    }
    Ok(())
}
