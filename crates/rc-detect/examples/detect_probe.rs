//! Game-detection probe for testing on the real machine.
//!
//! ```text
//! detect_probe                 library scan, then live detection
//! detect_probe scan            library scan only
//! detect_probe apps            running windowed programs (settings picker)
//! detect_probe table           one candidate table, then exit
//! detect_probe live [options]  live detection only
//!
//! options:
//!   --always <name|path>   add to the always-a-game list (repeatable)
//!   --never <name|path>    add to the never-a-game list (repeatable)
//!   --interval <ms>        poll interval (default 1000)
//!   --seconds <n>          stop after n seconds (default: run until "q")
//!   --table-every <n>      print the candidate table every n seconds
//!   --all                  in tables, also list rows with no signal
//!   --callback-panic       the change callback panics every time (the
//!                          detector must survive it)
//!   --callback-sleep <ms>  the change callback blocks this long
//! ```
//!
//! While live: press Enter for a candidate table, `q` then Enter to quit.

use std::io::BufRead;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rc_detect::{AudioState, Candidate, Detector, DetectorConfig, State, scan_library};

/// Which candidate rows a table shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rows {
    WithSignal,
    All,
}

struct Args {
    mode: String,
    config: DetectorConfig,
    seconds: Option<u64>,
    table_every: Option<u64>,
    rows: Rows,
    callback_panic: bool,
    callback_sleep: Duration,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        mode: "default".into(),
        config: DetectorConfig::default(),
        seconds: None,
        table_every: None,
        rows: Rows::WithSignal,
        callback_panic: false,
        callback_sleep: Duration::ZERO,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "scan" | "apps" | "table" | "live" => args.mode = a,
            "--always" => args.config.always_game.push(value("--always")?),
            "--never" => args.config.never_game.push(value("--never")?),
            "--interval" => {
                let ms: u64 = value("--interval")?
                    .parse()
                    .map_err(|e| format!("--interval: {e}"))?;
                args.config.poll_interval = Duration::from_millis(ms);
            }
            "--seconds" => {
                args.seconds = Some(
                    value("--seconds")?
                        .parse()
                        .map_err(|e| format!("--seconds: {e}"))?,
                )
            }
            "--table-every" => {
                args.table_every = Some(
                    value("--table-every")?
                        .parse()
                        .map_err(|e| format!("--table-every: {e}"))?,
                );
            }
            "--all" => args.rows = Rows::All,
            "--callback-panic" => args.callback_panic = true,
            "--callback-sleep" => {
                let ms: u64 = value("--callback-sleep")?
                    .parse()
                    .map_err(|e| format!("--callback-sleep: {e}"))?;
                args.callback_sleep = Duration::from_millis(ms);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(args)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("detect_probe: {e}");
            std::process::exit(2);
        }
    };
    match args.mode.as_str() {
        "scan" => print_scan(),
        "apps" => print_apps(),
        "table" => one_table(&args),
        "live" => live(&args),
        _ => {
            print_scan();
            live(&args);
        }
    }
}

fn print_scan() {
    let started = Instant::now();
    let library = scan_library();
    let took = started.elapsed();
    println!("== Library scan ({} ms) ==", took.as_millis());
    for note in &library.notes {
        println!("  {note}");
    }
    println!();
    println!(
        "  {:<11} {:<36} {:<10} FOLDER",
        "SOURCE", "NAME", "STORE ID"
    );
    let mut games = library.games.clone();
    games.sort_by(|a, b| (a.source.to_string(), &a.name).cmp(&(b.source.to_string(), &b.name)));
    for g in &games {
        println!(
            "  {:<11} {:<36} {:<10} {}",
            g.source.to_string(),
            clip(&g.name, 36),
            clip(&g.store_id, 10),
            g.root.display()
        );
    }
    println!("  {} game folder(s)", games.len());
    if !library.known_game_exes.is_empty() {
        println!("\n  Windows known-game executables:");
        for exe in &library.known_game_exes {
            println!("    {}", exe.display());
        }
    }
    println!();
}

fn print_apps() {
    match rc_detect::list_windowed_apps() {
        Ok(apps) => {
            println!("{:>7}  {:<32} TITLE / PATH", "PID", "EXE");
            for a in apps {
                println!(
                    "{:>7}  {:<32} {}",
                    a.pid,
                    clip(&a.exe_name, 32),
                    clip(&a.title, 60)
                );
                if let Some(p) = a.exe_path {
                    println!("{:>7}  {:<32} {}", "", "", p.display());
                }
            }
        }
        Err(e) => eprintln!("detect_probe: {e}"),
    }
}

fn start(args: &Args, tx: Option<mpsc::Sender<(Duration, State)>>) -> Detector {
    let t0 = Instant::now();
    // Lets a test script line its own clock up with the times printed below.
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        println!("  t0 = unix ms {}", now.as_millis());
    }
    let (panics, sleep) = (args.callback_panic, args.callback_sleep);
    #[expect(
        clippy::panic,
        reason = "--callback-panic: a deliberately misbehaving consumer"
    )]
    let on_change: Box<dyn FnMut(State) + Send> = Box::new(move |state| {
        if let Some(tx) = &tx {
            let _ = tx.send((t0.elapsed(), state));
        }
        // Misbehaving consumers, to show the detector survives them.
        std::thread::sleep(sleep);
        if panics {
            panic!("detect_probe --callback-panic");
        }
    });
    match Detector::start(args.config.clone(), on_change) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("detect_probe: {e}");
            std::process::exit(1);
        }
    }
}

fn one_table(args: &Args) {
    let detector = start(args, None);
    std::thread::sleep(Duration::from_millis(1500));
    print_table(&detector, args.rows);
    println!("current: {}", describe(&detector.current()));
}

fn live(args: &Args) {
    let (tx, rx) = mpsc::channel();
    let detector = start(args, Some(tx));
    let (key_tx, key_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if key_tx.send(line.trim().to_lowercase()).is_err() {
                break;
            }
        }
    });
    println!("== Live detection (Enter: candidate table, q: quit) ==");
    println!("  shell state: {}", rc_detect::shell_notification_state());
    println!("[{:>7.1}s] start: DESKTOP", 0.0);
    let started = Instant::now();
    let mut last_table = Instant::now();
    let mut last_cpu_report = Instant::now();
    let mut mark = Cost::default();
    loop {
        if let Ok((at, state)) = rx.recv_timeout(Duration::from_millis(200)) {
            println!("[{:>7.1}s] {}", at.as_secs_f64(), describe(&state));
        }
        match key_rx.try_recv() {
            Ok(k) if k == "q" => break,
            Ok(_) => print_table(&detector, args.rows),
            Err(_) => {}
        }
        if let Some(n) = args.table_every
            && last_table.elapsed() >= Duration::from_secs(n)
        {
            last_table = Instant::now();
            print_table(&detector, args.rows);
        }
        if last_cpu_report.elapsed() >= Duration::from_secs(60) {
            last_cpu_report = Instant::now();
            mark = print_cpu(&detector, started.elapsed(), mark);
        }
        if args
            .seconds
            .is_some_and(|s| started.elapsed() >= Duration::from_secs(s))
        {
            break;
        }
    }
    print_cpu(&detector, started.elapsed(), mark);
    println!(
        "  detector thread: alive {}, last poll {} ms ago, {} restart(s), {} callback panic(s), current: {}",
        detector.is_alive(),
        detector
            .last_poll_age()
            .map_or_else(|| "-".to_owned(), |d| d.as_millis().to_string()),
        detector.restarts(),
        detector.callback_panics(),
        match detector.current() {
            State::Desktop => "DESKTOP".to_owned(),
            State::Game(g) => format!("GAME pid {} audio pid {}", g.pid, g.audio_pid),
        }
    );
}

/// Detector-thread counters at one moment.
#[derive(Clone, Copy, Default)]
struct Cost {
    wall: Duration,
    cpu: Duration,
    cycles: u64,
    polls: u64,
    lists: u64,
}

impl Cost {
    fn now(detector: &Detector, wall: Duration) -> Cost {
        Cost {
            wall,
            cpu: detector.cpu_time(),
            cycles: detector.cpu_cycles(),
            polls: detector.polls(),
            lists: detector.process_list_reads(),
        }
    }
}

/// Prints the cost since `since` (and the total) and returns the new mark.
fn print_cpu(detector: &Detector, wall: Duration, since: Cost) -> Cost {
    let now = Cost::now(detector, wall);
    let line = |label: &str, a: Cost, b: Cost| {
        let wall = (b.wall - a.wall).as_secs_f64().max(1e-9);
        let polls = (b.polls - a.polls).max(1);
        #[expect(clippy::cast_precision_loss, reason = "display only")]
        let (cycles, polls_f) = ((b.cycles - a.cycles) as f64, polls as f64);
        println!(
            "  {label}: {:.0} s wall, {} polls ({} full process lists), thread time {:.1} ms (tick-accounted), \
             {:.1} Mcycles = {:.0} kcycles/poll, ~{:.3}% of one core at 5 GHz",
            wall,
            b.polls - a.polls,
            b.lists - a.lists,
            (b.cpu - a.cpu).as_secs_f64() * 1e3,
            cycles / 1e6,
            cycles / polls_f / 1e3,
            cycles / 5e9 / wall * 100.0
        );
    };
    line("last interval", since, now);
    line("since start  ", Cost::default(), now);
    now
}

fn describe(state: &State) -> String {
    match state {
        State::Desktop => "DESKTOP (record all system audio)".into(),
        State::Game(g) => format!(
            "GAME \"{}\" pid {} audio pid {}\n             exe: {}\n             why: {}",
            g.name,
            g.pid,
            g.audio_pid,
            g.exe_path.display(),
            g.reason
        ),
    }
}

fn print_table(detector: &Detector, which: Rows) {
    let rows = match detector.candidates(Duration::from_secs(10)) {
        Ok(r) => r,
        Err(e) => {
            println!("  (no table: {e})");
            return;
        }
    };
    println!(
        "  {:>6} {:>6} {:<26} {:<16} {:<5} {:<4} {:<3} {:>5} {:>5} {:<6} VERDICT",
        "PID", "PARENT", "EXE", "LIBRARY", "KNOWN", "FULL", "FG", "3D%", "VID%", "AUDIO"
    );
    for c in rows.iter().filter(|c| which == Rows::All || has_signal(c)) {
        let library = c
            .library
            .as_ref()
            .map_or_else(|| "-".to_owned(), |l| format!("{}:{}", l.source, l.name));
        let full = if c.minimized {
            "min"
        } else if c.covers_monitor {
            "yes"
        } else {
            "-"
        };
        let pct = |v: Option<f32>| v.map_or_else(|| "-".to_owned(), |v| format!("{v:.1}"));
        let audio = match c.audio {
            Some(AudioState::Active) => "active",
            Some(AudioState::Inactive) => "idle",
            None => "-",
        };
        println!(
            "  {:>6} {:>6} {:<26} {:<16} {:<5} {:<4} {:<3} {:>5} {:>5} {:<6} {}",
            c.pid,
            c.parent_pid,
            clip(&c.exe_name, 26),
            clip(&library, 16),
            if c.known_game { "yes" } else { "-" },
            full,
            if c.foreground { "*" } else { "" },
            pct(c.gpu_3d),
            pct(c.gpu_video),
            audio,
            c.status
        );
    }
    println!();
}

/// Rows worth showing by default: anything that is or could become the
/// game, or has a signal the decision looked at.
fn has_signal(c: &Candidate) -> bool {
    c.status == "ACTIVE"
        || c.evidence.is_some()
        || c.library.is_some()
        || c.known_game
        || c.covers_monitor
        || c.foreground
        || c.audio.is_some()
        || c.gpu_3d.is_some_and(|g| g >= 1.0)
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('~');
        out
    }
}
