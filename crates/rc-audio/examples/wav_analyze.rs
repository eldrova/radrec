//! Measurements on 16-bit WAV files written by `audio_probe` or decoded by
//! ffmpeg.
//!
//! ```text
//! wav_analyze tones FILE [--window-ms 1000] F1 [F2 ...]
//!     Hann-windowed single-bin DFT level (dBFS, left channel) of each
//!     frequency per window, plus the window RMS.
//! wav_analyze clicks FILE EPOCH CLICKLOG [--search-ms 300]
//!     For each `CLICK frame=.. qpc=..` line in CLICKLOG, where the click
//!     should be (from EPOCH) and where it is, in ms.
//! wav_analyze disc FILE [--at S1,S2,...] [--radius-ms 150]
//!     Discontinuity check: largest second difference per 10 ms block
//!     (global top, and around the given times), and runs of digital
//!     silence longer than 5 ms.
//! wav_analyze phase FILE FREQ
//!     For every run of digital silence (> 1 ms) inside a FREQ sine: the
//!     sine's phase just before and just after, as a time shift. 0 means
//!     the silence replaced lost audio (timeline still continuous); minus
//!     the gap length means the audio after it was merely delayed.
//! wav_analyze phaseat FILE FREQ --at T1,T2,... [--gap-ms 50,350]
//!     Phase of a FREQ sine just before (ending GAP0 ms before) and after
//!     (starting GAP1 ms after) each time, as a time shift in ms. A source
//!     switch between streams that are not aligned shows up as a shift.
//! wav_analyze track FILE FREQ [--window-ms 100] [--from S] [--to S]
//!                [--report-us 8] [--amp-pct 3]
//!     Follows a FREQ sine through the file, however quiet: per window its
//!     phase (as a time shift against an ideal sine) and amplitude. A cut,
//!     repeat or gap in the audio is a step of the phase; a resampling-rate
//!     change is a bend. Prints every window where the phase leaves the
//!     line through its neighbours by more than --report-us microseconds
//!     or the amplitude differs from the median by more than --amp-pct
//!     percent, a line per minute, and a summary.
//! wav_analyze xcorr FILE EPOCH OTHER OTHER_EPOCH [--from 2] [--len 0.5]
//!                [--max-lag-ms 300]
//!     Cross-correlates (first-differenced) FILE against OTHER on the QPC
//!     timeline given by the two epochs: positive lag = OTHER is late.
//! wav_analyze impulse FILE N1 [N2 ...]
//!     Locates the peak nearest each expected impulse sample position.
//! ```

use std::error::Error;
use std::fs::File;
use std::io::BufReader;

use rc_audio::wav::{Wav, read_wav};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = args.split_first().ok_or("usage: see source")?;
    let (file, rest) = rest.split_first().ok_or("missing FILE")?;
    let wav = read_wav(BufReader::new(File::open(file)?))?;
    eprintln!(
        "{file}: {} Hz, {} ch, {} frames ({:.3} s)",
        wav.sample_rate,
        wav.channels,
        frames(&wav),
        f(frames(&wav)) / f(usize_from(wav.sample_rate))
    );
    match cmd.as_str() {
        "tones" => tones(&wav, rest),
        "clicks" => clicks(&wav, rest),
        "disc" => disc(&wav, rest),
        "impulse" => impulse(&wav, rest),
        "phase" => phase(&wav, rest),
        "phaseat" => phaseat(&wav, rest),
        "track" => track(&wav, rest),
        "xcorr" => xcorr(&wav, rest),
        _ => Err("unknown command".into()),
    }
}

fn frames(w: &Wav) -> usize {
    w.samples.len() / usize::from(w.channels.max(1))
}

fn left(w: &Wav) -> Vec<f64> {
    w.samples
        .iter()
        .step_by(usize::from(w.channels.max(1)))
        .map(|&s| f64::from(s) / 32_768.0)
        .collect()
}

fn f(v: usize) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "sample counts")]
    let x = v as f64;
    x
}

fn fi(v: i64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "sample counts")]
    let x = v as f64;
    x
}

fn usize_from(v: u32) -> usize {
    usize::try_from(v).unwrap_or(0)
}

fn db(a: f64) -> f64 {
    20.0 * a.max(1e-12).log10()
}

/// Opt `--name value` out of `rest`.
fn opt(rest: &[String], name: &str) -> Option<String> {
    rest.iter()
        .position(|a| a == name)
        .and_then(|i| rest.get(i + 1).cloned())
}

fn positional(rest: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in rest {
        if skip {
            skip = false;
            continue;
        }
        if a.starts_with("--") {
            skip = true;
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn tone_level(x: &[f64], freq: f64, rate: f64) -> f64 {
    let n = x.len();
    if n == 0 {
        return 0.0;
    }
    let mut re = 0.0;
    let mut im = 0.0;
    let mut wsum = 0.0;
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    for (i, &v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * f(i) / f(n)).cos();
        let ph = w0 * f(i);
        re += v * w * ph.cos();
        im -= v * w * ph.sin();
        wsum += w;
    }
    2.0 * (re * re + im * im).sqrt() / wsum
}

fn tones(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let window_ms: f64 = opt(rest, "--window-ms").map_or(Ok(1000.0), |v| v.parse())?;
    let freqs: Vec<f64> = positional(rest)
        .iter()
        .map(|s| s.parse())
        .collect::<Result<_, _>>()?;
    let rate = f64::from(w.sample_rate);
    let x = left(w);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "window length"
    )]
    let win = (window_ms / 1000.0 * rate) as usize;
    print!("{:>8} {:>8}", "t_s", "rms_dB");
    for fr in &freqs {
        print!(" {:>9}", format!("{fr}Hz"));
    }
    println!();
    for (i, chunk) in x.chunks(win.max(1)).enumerate() {
        if chunk.len() < win / 2 {
            break;
        }
        let rms = (chunk.iter().map(|v| v * v).sum::<f64>() / f(chunk.len())).sqrt();
        print!("{:8.2} {:8.1}", f(i * win) / rate, db(rms));
        for &fr in &freqs {
            print!(" {:9.1}", db(tone_level(chunk, fr, rate)));
        }
        println!();
    }
    Ok(())
}

fn clicks(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let pos = positional(rest);
    let epoch: i64 = pos.first().ok_or("missing EPOCH")?.parse()?;
    let log = std::fs::read_to_string(pos.get(1).ok_or("missing CLICKLOG")?)?;
    let search_ms: f64 = opt(rest, "--search-ms").map_or(Ok(300.0), |v| v.parse())?;
    let rate = f64::from(w.sample_rate);
    let x = left(w);
    let mut errors = Vec::new();
    println!(
        "{:>12} {:>12} {:>12} {:>10} {:>9}",
        "click_qpc", "expected", "found", "error_ms", "peak_dB"
    );
    for line in log.lines() {
        let Some(q) = line.split("qpc=").nth(1) else {
            continue;
        };
        let qpc: i64 = q.trim().parse()?;
        #[expect(clippy::cast_precision_loss, reason = "QPC tick deltas")]
        let expected = (qpc - epoch) as f64 * rate / 1e7;
        let radius = search_ms / 1000.0 * rate;
        let lo = (expected - radius).max(1.0);
        let hi = (expected + radius).min(f(x.len()) - 1.0);
        if hi <= lo {
            println!("{qpc:>12} {expected:>12.1} out of range");
            continue;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "positive sample indices"
        )]
        let (lo, hi) = (lo as usize, hi as usize);
        let mut best = (0usize, 0.0f64);
        for i in lo..hi {
            let d = (x.get(i).copied().unwrap_or(0.0) - x.get(i - 1).copied().unwrap_or(0.0)).abs();
            if d > best.1 {
                best = (i, d);
            }
        }
        let err_ms = (f(best.0) - expected) / rate * 1000.0;
        errors.push(err_ms);
        println!(
            "{qpc:>12} {expected:>12.1} {:>12} {err_ms:>10.3} {:>9.1}",
            best.0,
            db(best.1)
        );
    }
    if !errors.is_empty() {
        let mean = errors.iter().sum::<f64>() / f(errors.len());
        let min = errors.iter().copied().fold(f64::INFINITY, f64::min);
        let max = errors.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        println!(
            "clicks {} error ms: mean {mean:.3} min {min:.3} max {max:.3}",
            errors.len()
        );
    }
    Ok(())
}

fn disc(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let rate = f64::from(w.sample_rate);
    let radius_ms: f64 = opt(rest, "--radius-ms").map_or(Ok(150.0), |v| v.parse())?;
    let at: Vec<f64> = opt(rest, "--at").map_or(Ok(Vec::new()), |v| {
        v.split(',')
            .filter(|s| !s.is_empty())
            .map(str::parse)
            .collect()
    })?;
    let x = left(w);
    let block = usize_from(w.sample_rate / 100);
    let mut maxima: Vec<(usize, f64)> = Vec::new();
    for (b, chunk) in x.chunks(block.max(1)).enumerate() {
        let base = b * block;
        let mut m = (base, 0.0f64);
        for i in 1..chunk.len().saturating_sub(1) {
            let d2 = (chunk.get(i + 1).copied().unwrap_or(0.0)
                - 2.0 * chunk.get(i).copied().unwrap_or(0.0)
                + chunk.get(i - 1).copied().unwrap_or(0.0))
            .abs();
            if d2 > m.1 {
                m = (base + i, d2);
            }
        }
        maxima.push(m);
    }
    let mut sorted: Vec<f64> = maxima.iter().map(|m| m.1).collect();
    sorted.sort_by(f64::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    println!("per-10ms max |d2|: median {:.1} dBFS", db(median));
    let mut top = maxima.clone();
    top.sort_by(|a, b| b.1.total_cmp(&a.1));
    println!("top 8 blocks:");
    for (i, v) in top.iter().take(8) {
        println!(
            "  t {:9.4} s  |d2| {:7.1} dBFS ({:+.1} dB vs median)",
            f(*i) / rate,
            db(*v),
            db(*v) - db(median)
        );
    }
    for t in at {
        let lo = (t - radius_ms / 1000.0).max(0.0);
        let hi = t + radius_ms / 1000.0;
        let near = maxima
            .iter()
            .filter(|(i, _)| (lo..hi).contains(&(f(*i) / rate)))
            .fold((0usize, 0.0f64), |a, b| if b.1 > a.1 { *b } else { a });
        println!(
            "around {t:8.3} s: max |d2| {:7.1} dBFS ({:+.1} dB vs median) at {:.4} s",
            db(near.1),
            db(near.1) - db(median),
            f(near.0) / rate
        );
    }
    // Runs of digital silence (both channels zero) longer than 5 ms.
    let ch = usize::from(w.channels.max(1));
    let min_run = usize_from(w.sample_rate / 200);
    let mut run_start: Option<usize> = None;
    let mut runs = 0usize;
    let total = frames(w);
    for i in 0..=total {
        let zero = i < total
            && w.samples
                .get(i * ch..(i + 1) * ch)
                .is_some_and(|s| s.iter().all(|&v| v == 0));
        match (zero, run_start) {
            (true, None) => run_start = Some(i),
            (false, Some(s)) => {
                if i - s >= min_run {
                    runs += 1;
                    if runs <= 20 {
                        println!(
                            "silence run {:.4}..{:.4} s ({:.1} ms)",
                            f(s) / rate,
                            f(i) / rate,
                            f(i - s) / rate * 1000.0
                        );
                    }
                }
                run_start = None;
            }
            _ => {}
        }
    }
    println!("silence runs > 5 ms: {runs}");
    Ok(())
}

/// Phase (radians) of `x[n] ~ A cos(w n + phi)` over `range`, with `n`
/// the absolute sample index.
fn abs_phase(x: &[f64], range: std::ops::Range<usize>, w0: f64) -> Option<(f64, f64)> {
    let mut re = 0.0;
    let mut im = 0.0;
    let len = range.len();
    for n in range {
        let v = *x.get(n)?;
        re += v * (w0 * f(n)).cos();
        im -= v * (w0 * f(n)).sin();
    }
    let amp = 2.0 * (re * re + im * im).sqrt() / f(len);
    Some((im.atan2(re), amp))
}

fn phase(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let freq: f64 = positional(rest).first().ok_or("missing FREQ")?.parse()?;
    let rate = f64::from(w.sample_rate);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let x = left(w);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "window length"
    )]
    let win = ((4.0 * rate / freq).round() as usize).max(16);
    let ch = usize::from(w.channels.max(1));
    let min_run = usize_from(w.sample_rate / 1000);
    let total = frames(w);
    let mut start: Option<usize> = None;
    let mut found = 0;
    for i in 0..=total {
        let zero = i < total
            && w.samples
                .get(i * ch..(i + 1) * ch)
                .is_some_and(|s| s.iter().all(|&v| v == 0));
        match (zero, start) {
            (true, None) => start = Some(i),
            (false, Some(g0)) => {
                start = None;
                if i - g0 < min_run || g0 < win || i + win > total {
                    continue;
                }
                let (Some((pb, ab)), Some((pa, aa))) = (
                    abs_phase(&x, g0 - win..g0, w0),
                    abs_phase(&x, i..i + win, w0),
                ) else {
                    continue;
                };
                let period_ms = 1000.0 / freq;
                let mut d = (pa - pb) / (2.0 * std::f64::consts::PI) * period_ms;
                while d > period_ms / 2.0 {
                    d -= period_ms;
                }
                while d <= -period_ms / 2.0 {
                    d += period_ms;
                }
                found += 1;
                println!(
                    "silence {:.4}..{:.4} s ({:.2} ms): phase shift across it {d:+.3} ms (amp before {:.1} dB, after {:.1} dB)",
                    f(g0) / rate,
                    f(i) / rate,
                    f(i - g0) / rate * 1000.0,
                    db(ab),
                    db(aa)
                );
            }
            _ => {}
        }
    }
    println!("{found} silence runs inside the tone");
    Ok(())
}

/// Hann-windowed phase (radians, against absolute sample index) and
/// amplitude of a sine at `w0` over `range`.
fn hann_phase(x: &[f64], range: std::ops::Range<usize>, w0: f64) -> Option<(f64, f64)> {
    let mut re = 0.0;
    let mut im = 0.0;
    let mut wsum = 0.0;
    let len = f(range.len());
    let start = range.start;
    for n in range {
        let v = *x.get(n)?;
        let h = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * (f(n - start) + 0.5) / len).cos();
        re += v * h * (w0 * f(n)).cos();
        im -= v * h * (w0 * f(n)).sin();
        wsum += h;
    }
    Some((im.atan2(re), 2.0 * (re * re + im * im).sqrt() / wsum))
}

fn track(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let freq: f64 = positional(rest).first().ok_or("missing FREQ")?.parse()?;
    let window_ms: f64 = opt(rest, "--window-ms").map_or(Ok(100.0), |v| v.parse())?;
    let from: f64 = opt(rest, "--from").map_or(Ok(0.0), |v| v.parse())?;
    let to: f64 = opt(rest, "--to").map_or(Ok(f64::INFINITY), |v| v.parse())?;
    let report_us: f64 = opt(rest, "--report-us").map_or(Ok(8.0), |v| v.parse())?;
    let amp_pct: f64 = opt(rest, "--amp-pct").map_or(Ok(3.0), |v| v.parse())?;
    let rate = f64::from(w.sample_rate);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let period_us = 1e6 / freq;
    let x = left(w);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "window length and CLI ranges are small positive values"
    )]
    let (win, first, last) = (
        ((window_ms / 1000.0 * rate) as usize).max(16),
        (from.max(0.0) * rate) as usize,
        (to.min(f(x.len()) / rate) * rate) as usize,
    );
    // (start sample, time shift in us (unwrapped), amplitude)
    let mut pts: Vec<(usize, f64, f64)> = Vec::new();
    let mut start = first;
    let mut prev: Option<f64> = None;
    while start + win <= last.min(x.len()) {
        if let Some((ph, amp)) = hann_phase(&x, start..start + win, w0) {
            let mut shift = -ph / (2.0 * std::f64::consts::PI) * period_us;
            if let Some(p) = prev {
                while shift - p > period_us / 2.0 {
                    shift -= period_us;
                }
                while shift - p <= -period_us / 2.0 {
                    shift += period_us;
                }
            }
            prev = Some(shift);
            pts.push((start, shift, amp));
        }
        start += win;
    }
    if pts.len() < 3 {
        return Err("too short".into());
    }
    let mut amps: Vec<f64> = pts.iter().map(|p| p.2).collect();
    amps.sort_by(f64::total_cmp);
    let median = amps.get(amps.len() / 2).copied().unwrap_or(0.0);
    println!(
        "{} windows of {window_ms} ms, tone {freq} Hz at {:.1} dBFS (median, {:.2} LSB)",
        pts.len(),
        db(median),
        median * 32_768.0
    );
    let mut events = 0usize;
    let mut worst = (0.0f64, 0.0f64);
    let mut worst_amp = (0.0f64, 0.0f64);
    let mut next_minute = 0.0f64;
    let t_of = |s: usize| f(s) / rate;
    for i in 0..pts.len() {
        let Some(&(s, shift, amp)) = pts.get(i) else {
            continue;
        };
        let t = t_of(s);
        if t >= next_minute {
            let base = pts.first().map_or(0.0, |p| p.1);
            println!(
                "  t {t:8.1} s: phase {:+10.1} us since start, amplitude {:+.2} % vs median",
                shift - base,
                (amp / median - 1.0) * 100.0
            );
            next_minute = t + 60.0;
        }
        let amp_dev = (amp / median - 1.0) * 100.0;
        if amp_dev.abs() > worst_amp.0.abs() {
            worst_amp = (amp_dev, t);
        }
        let d2 = match (i.checked_sub(1).and_then(|j| pts.get(j)), pts.get(i + 1)) {
            (Some(a), Some(b)) => a.1 - 2.0 * shift + b.1,
            _ => 0.0,
        };
        if d2.abs() > worst.0.abs() {
            worst = (d2, t);
        }
        if d2.abs() > report_us || amp_dev.abs() > amp_pct {
            events += 1;
            if events <= 60 {
                println!("EVENT t {t:9.3} s: phase bend {d2:+9.2} us, amplitude {amp_dev:+7.2} %");
            }
        }
    }
    let (a, b) = (
        pts.first().copied().unwrap_or((0, 0.0, 0.0)),
        pts.last().copied().unwrap_or((0, 0.0, 0.0)),
    );
    let span = (t_of(b.0) - t_of(a.0)).max(1e-9);
    println!(
        "phase moved {:+.1} us over {span:.1} s ({:+.2} ppm); worst bend {:+.2} us at {:.3} s; worst amplitude {:+.2} % at {:.3} s; {events} events",
        b.1 - a.1,
        (b.1 - a.1) / span,
        worst.0,
        worst.1,
        worst_amp.0,
        worst_amp.1
    );
    Ok(())
}

fn phaseat(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let freq: f64 = positional(rest).first().ok_or("missing FREQ")?.parse()?;
    let at: Vec<f64> = opt(rest, "--at").map_or(Ok(Vec::new()), |v| {
        v.split(',')
            .filter(|s| !s.is_empty())
            .map(str::parse)
            .collect()
    })?;
    let gaps: Vec<f64> = opt(rest, "--gap-ms")
        .unwrap_or_else(|| "50,350".into())
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let (g0, g1) = (
        gaps.first().copied().unwrap_or(50.0),
        gaps.get(1).copied().unwrap_or(350.0),
    );
    let rate = f64::from(w.sample_rate);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let x = left(w);
    let win = 4.0 * rate / freq;
    let period_ms = 1000.0 / freq;
    let mut worst = 0.0f64;
    for t in at {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "sample index"
        )]
        let idx = |s: f64| s.max(0.0) as usize;
        let b_end = idx(t * rate - g0 / 1000.0 * rate);
        let b_start = idx(t * rate - g0 / 1000.0 * rate - win);
        let a_start = idx(t * rate + g1 / 1000.0 * rate);
        let a_end = idx(t * rate + g1 / 1000.0 * rate + win);
        let (Some((pb, ab)), Some((pa, aa))) = (
            abs_phase(&x, b_start..b_end, w0),
            abs_phase(&x, a_start..a_end, w0),
        ) else {
            println!("at {t:.3} s: out of range");
            continue;
        };
        let mut d = (pa - pb) / (2.0 * std::f64::consts::PI) * period_ms;
        while d > period_ms / 2.0 {
            d -= period_ms;
        }
        while d <= -period_ms / 2.0 {
            d += period_ms;
        }
        worst = worst.max(d.abs());
        println!(
            "at {t:8.3} s: {freq} Hz phase shift {d:+.3} ms (amp before {:.1} dB, after {:.1} dB)",
            db(ab),
            db(aa)
        );
    }
    println!("worst |shift| {worst:.3} ms");
    Ok(())
}

fn xcorr(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let pos = positional(rest);
    let epoch: i64 = pos.first().ok_or("EPOCH")?.parse()?;
    let other = read_wav(BufReader::new(File::open(pos.get(1).ok_or("OTHER")?)?))?;
    let other_epoch: i64 = pos.get(2).ok_or("OTHER_EPOCH")?.parse()?;
    let from: f64 = opt(rest, "--from").map_or(Ok(2.0), |v| v.parse())?;
    let len: f64 = opt(rest, "--len").map_or(Ok(0.5), |v| v.parse())?;
    let max_lag_ms: f64 = opt(rest, "--max-lag-ms").map_or(Ok(300.0), |v| v.parse())?;
    let rate = f64::from(w.sample_rate);
    let diff = |v: Vec<f64>| -> Vec<f64> { v.windows(2).map(|p| p[1] - p[0]).collect() };
    let a = diff(left(w));
    let b = diff(left(&other));
    #[expect(
        clippy::cast_precision_loss,
        reason = "epoch difference of a few minutes in ticks is exact in f64"
    )]
    let shift = (epoch - other_epoch) as f64 * rate / 1e7; // a[k] ~ b[k + shift]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "CLI ranges are small positive values; truncation to whole frames intended"
    )]
    let (a0, n, maxlag) = (
        (from * rate) as usize,
        (len * rate) as usize,
        (max_lag_ms / 1000.0 * rate) as i64,
    );
    #[expect(
        clippy::cast_possible_truncation,
        reason = "frame shift of a few minutes fits i64; rounding intended"
    )]
    let shift_i = shift.round() as i64;
    let seg = a.get(a0..a0 + n).ok_or("FILE too short")?;
    let ea: f64 = seg.iter().map(|v| v * v).sum();
    let mut best = (0i64, f64::NEG_INFINITY, 0.0f64);
    for lag in -maxlag..=maxlag {
        let start = i64::try_from(a0).unwrap_or(0) + shift_i + lag;
        let Ok(start) = usize::try_from(start) else {
            continue;
        };
        let Some(sb) = b.get(start..start + n) else {
            continue;
        };
        let c: f64 = seg.iter().zip(sb).map(|(x, y)| x * y).sum();
        if c > best.1 {
            let eb: f64 = sb.iter().map(|v| v * v).sum();
            best = (lag, c, c / (ea * eb).sqrt().max(1e-30));
        }
    }
    println!(
        "best lag {:+.3} ms (OTHER late by this much), rho {:.3}",
        fi(best.0) / rate * 1000.0,
        best.2
    );
    Ok(())
}

fn impulse(w: &Wav, rest: &[String]) -> Result<(), Box<dyn Error>> {
    let x = left(w);
    for p in positional(rest) {
        let n: usize = p.parse()?;
        let lo = n.saturating_sub(100);
        let hi = (n + 5_000).min(x.len());
        let mut best = (lo, 0.0f64);
        for i in lo..hi {
            let v = x.get(i).copied().unwrap_or(0.0).abs();
            if v > best.1 {
                best = (i, v);
            }
        }
        println!(
            "impulse at {n}: peak at {} (delay {} samples), |x| {:.3}",
            best.0,
            i64::try_from(best.0).unwrap_or(0) - i64::try_from(n).unwrap_or(0),
            best.1
        );
    }
    Ok(())
}
