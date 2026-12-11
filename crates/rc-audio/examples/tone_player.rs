//! Plays a quiet sine (and optional clicks) through the default render
//! device, so tests can create distinguishable audio in separate processes.
//!
//! ```text
//! tone_player --freq 440 [--db -30] [--seconds 10]
//!             [--clicks FIRST_S,PERIOD_S] [--click-db -12]
//!             [--child-freq F]     # also launch a child tone_player at F Hz
//!             [--noise]            # white noise (peak --db) instead of a sine
//!             [--noise-db D]       # add white noise at peak D dBFS
//!             [--silent-for S]     # digital silence for the first S seconds
//! ```
//!
//! Prints `PID <pid>`, `CHILD_PID <pid>` and, for every click after it has
//! played, `CLICK frame=<n> qpc=<100ns ticks>`.

#![expect(unsafe_code, reason = "WASAPI render calls in the shared tone module")]

#[path = "common/tone.rs"]
mod tone;

use std::error::Error;
use std::io::Write;
use std::sync::atomic::AtomicBool;

fn main() -> Result<(), Box<dyn Error>> {
    let mut cfg = tone::ToneConfig {
        freq: 440.0,
        db: -30.0,
        seconds: 10.0,
        clicks: None,
        click_db: -12.0,
        noise: false,
        noise_db: None,
        silent_for: 0.0,
    };
    let mut child_freq: Option<f64> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--freq" => cfg.freq = val()?.parse()?,
            "--db" => cfg.db = val()?.parse()?,
            "--seconds" => cfg.seconds = val()?.parse()?,
            "--click-db" => cfg.click_db = val()?.parse()?,
            "--clicks" => {
                let v = val()?;
                let (a, b) = v.split_once(',').ok_or("--clicks FIRST,PERIOD")?;
                cfg.clicks = Some((a.parse()?, b.parse()?));
            }
            "--child-freq" => child_freq = Some(val()?.parse()?),
            "--noise" => cfg.noise = true,
            "--noise-db" => cfg.noise_db = Some(val()?.parse()?),
            "--silent-for" => cfg.silent_for = val()?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    println!("PID {}", std::process::id());
    let mut child = match child_freq {
        Some(f) => {
            let c = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--freq",
                    &f.to_string(),
                    "--db",
                    &cfg.db.to_string(),
                    "--seconds",
                    &cfg.seconds.to_string(),
                ])
                .stdout(std::process::Stdio::null())
                .spawn()?;
            println!("CHILD_PID {}", c.id());
            Some(c)
        }
        None => None,
    };
    std::io::stdout().flush()?;
    let stop = AtomicBool::new(false);
    let result = tone::play(cfg, &stop, |c| {
        println!("CLICK frame={} qpc={}", c.frame, c.qpc);
        let _ = std::io::stdout().flush();
    });
    if let Some(c) = child.as_mut() {
        let _ = c.wait();
    }
    result
}
