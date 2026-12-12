//! Diagnostics mode: the real engine without tray, hotkeys or settings file. Only part of a
//! build with the `diagnostics` feature.
//!
//! ```text
//! RecordAndClip.exe --headless --out DIR [--replay SECONDS] [--quality low|medium|high]
//!     [--no-cursor] [--always-game NAME]... [--never-game NAME]... [--feedback]
//!     [--stats-every SECONDS] [--rec-queue-packets N] [--rec-queue-bytes N]
//!     [--q-index N | --q-index INTRA,INTER,B] [--script "COMMAND; COMMAND; ..."]
//! ```
//!
//! `--q-index` replaces the q indexes of every quality level for the whole run (1..=255, lower
//! is better): a value far below the highest level records the near-lossless reference that
//! `tools/quality/rc_quality.py` tunes the levels against.
//!
//! Clips go to `DIR/clips/<game or Desktop>`, recordings to `DIR/recordings/<game or Desktop>`, the log to `DIR/headless.log` and
//! one line per command, event and statistics sample to `DIR/events.txt` (and standard output
//! when it is redirected). Without `--script`, commands are read from standard input.
//!
//! Commands: `wait SECONDS`, `clip`, `rec` (toggle), `stats`, `quit`,
//! `set replay SECONDS | quality LEVEL | cursor on|off | always A,B | never A,B`,
//! `fault device-lost | session | item-closed | encoder | video-panic | audio-panic | controller-panic
//! | disk-low | disk-ok` (`disk-low` makes the engine believe the disk is nearly full),
//! `fault suspend SECONDS` (video thread, audio thread and controller stand still together, as
//! around a sleep), `fault video-freeze SECONDS`, `fault audio-hang SECONDS` (the audio thread
//! blocks), `fault audio-start-delay SECONDS` (the next audio pipeline start takes that long),
//! `fault hold-router SECONDS` (a normal-priority thread keeps the router's lock), `fault crash`
//! (the process dies of an access violation on the video thread).
//!
//! Every line carries `t=` (seconds since start) and `qpc=` (the clock of the recording's
//! timeline, 100 ns ticks), so measurements can relate what was pressed to what was recorded.
//! `--feedback` gives the same clip and recording cues as the tray application.
#![expect(unsafe_code, reason = "process time and memory counters FFI")]

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use rc_capture::{Fault, qpc_ticks};
use rc_mux::RecordingOptions;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
};

use crate::config::Quality;
use crate::engine::controller::EngineStats;
use crate::engine::diag::{DebugCommand, DebugOptions};
use crate::engine::phases::Phase;
use crate::engine::real::RealEngine;
use crate::engine::video::VideoFault;
use crate::engine::{
    AudioCapture, Engine as _, EngineEvent, EngineSettings, EventSink, RecordingState,
};
use crate::feedback;
use crate::logging;
use crate::sound::Cue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feedback {
    Off,
    On,
}

#[derive(Debug, Clone, PartialEq)]
struct Options {
    out: PathBuf,
    replay: Duration,
    quality: Quality,
    cursor: bool,
    always_game: Vec<String>,
    never_game: Vec<String>,
    feedback: Feedback,
    stats_every: Option<Duration>,
    rec_queue_packets: Option<usize>,
    rec_queue_bytes: Option<u64>,
    q_indexes: Option<(u8, u8, u8)>,
    script: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum Setting {
    Replay(Duration),
    Quality(Quality),
    Cursor(bool),
    Always(Vec<String>),
    Never(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
enum Command {
    Wait(Duration),
    Clip,
    ToggleRecording,
    Stats,
    Set(Setting),
    Fault(DebugCommand),
    Quit,
}

fn parse_seconds(text: &str) -> anyhow::Result<Duration> {
    let seconds: f64 = text
        .parse()
        .with_context(|| format!("not a number of seconds: {text}"))?;
    Duration::try_from_secs_f64(seconds).with_context(|| format!("not a duration: {text}"))
}

fn parse_quality(text: &str) -> anyhow::Result<Quality> {
    Ok(match text {
        "low" => Quality::Low,
        "medium" => Quality::Medium,
        "high" => Quality::High,
        _ => bail!("unknown quality: {text}"),
    })
}

/// One q index for all frame types, or `INTRA,INTER,B`.
fn parse_q_indexes(text: &str) -> anyhow::Result<(u8, u8, u8)> {
    let parse = |part: &str| -> anyhow::Result<u8> {
        match part.trim().parse() {
            Ok(q) if q >= 1 => Ok(q),
            _ => bail!("not a q index in 1..=255: {part}"),
        }
    };
    let parts: Vec<&str> = text.split(',').collect();
    Ok(match parts.as_slice() {
        [all] => {
            let q = parse(all)?;
            (q, q, q)
        }
        [intra, inter, b] => (parse(intra)?, parse(inter)?, parse(b)?),
        _ => bail!("expected N or INTRA,INTER,B: {text}"),
    })
}

fn parse_switch(text: &str) -> anyhow::Result<bool> {
    Ok(match text {
        "on" => true,
        "off" => false,
        _ => bail!("expected on or off: {text}"),
    })
}

fn parse_names(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_options(args: impl IntoIterator<Item = String>) -> anyhow::Result<Options> {
    let mut options = Options {
        out: PathBuf::new(),
        replay: Duration::from_secs(30),
        quality: Quality::default(),
        cursor: true,
        always_game: Vec::new(),
        never_game: Vec::new(),
        feedback: Feedback::Off,
        stats_every: None,
        rec_queue_packets: None,
        rec_queue_bytes: None,
        q_indexes: None,
        script: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--headless" => {}
            "--out" => options.out = PathBuf::from(value()?),
            "--replay" => options.replay = parse_seconds(&value()?)?,
            "--quality" => options.quality = parse_quality(&value()?)?,
            "--no-cursor" => options.cursor = false,
            "--always-game" => options.always_game.push(value()?),
            "--never-game" => options.never_game.push(value()?),
            "--feedback" => options.feedback = Feedback::On,
            "--stats-every" => options.stats_every = Some(parse_seconds(&value()?)?),
            "--rec-queue-packets" => options.rec_queue_packets = Some(value()?.parse()?),
            "--rec-queue-bytes" => options.rec_queue_bytes = Some(value()?.parse()?),
            "--q-index" => options.q_indexes = Some(parse_q_indexes(&value()?)?),
            "--script" => options.script = Some(value()?),
            other => bail!("unknown option: {other}"),
        }
    }
    if options.out.as_os_str().is_empty() {
        bail!("--out DIR is required");
    }
    Ok(options)
}

fn parse_command(line: &str) -> anyhow::Result<Command> {
    let mut words = line.split_whitespace();
    let Some(verb) = words.next() else {
        bail!("empty command");
    };
    let mut word = || words.next().with_context(|| format!("incomplete: {line}"));
    Ok(match verb {
        "wait" => Command::Wait(parse_seconds(word()?)?),
        "clip" => Command::Clip,
        "rec" => Command::ToggleRecording,
        "stats" => Command::Stats,
        "quit" => Command::Quit,
        "set" => Command::Set(match word()? {
            "replay" => Setting::Replay(parse_seconds(word()?)?),
            "quality" => Setting::Quality(parse_quality(word()?)?),
            "cursor" => Setting::Cursor(parse_switch(word()?)?),
            "always" => Setting::Always(parse_names(words.next().unwrap_or_default())),
            "never" => Setting::Never(parse_names(words.next().unwrap_or_default())),
            other => bail!("unknown setting: {other}"),
        }),
        "fault" => Command::Fault(match word()? {
            "device-lost" => DebugCommand::Video(VideoFault::Capture(Fault::DeviceLost)),
            "session" => DebugCommand::Video(VideoFault::Capture(Fault::SessionFailure)),
            "item-closed" => DebugCommand::Video(VideoFault::Capture(Fault::ItemClosed)),
            "encoder" => DebugCommand::Video(VideoFault::Encoder),
            "video-panic" => DebugCommand::Video(VideoFault::Panic),
            "crash" => DebugCommand::Video(VideoFault::Crash),
            "audio-panic" => DebugCommand::AudioPanic,
            "controller-panic" => DebugCommand::ControllerPanic,
            "disk-low" => DebugCommand::PretendFreeSpace(Some(0)),
            "disk-ok" => DebugCommand::PretendFreeSpace(None),
            "suspend" => DebugCommand::Suspend(parse_seconds(word()?)?),
            "video-freeze" => DebugCommand::Video(VideoFault::Freeze(parse_seconds(word()?)?)),
            "audio-hang" => DebugCommand::AudioHang(parse_seconds(word()?)?),
            "audio-start-delay" => DebugCommand::AudioStartDelay(parse_seconds(word()?)?),
            "hold-router" => DebugCommand::HoldRouter(parse_seconds(word()?)?),
            other => bail!("unknown fault: {other}"),
        }),
        other => bail!("unknown command: {other}"),
    })
}

fn apply_setting(settings: &mut EngineSettings, setting: Setting) {
    match setting {
        Setting::Replay(length) => settings.replay_length = length,
        Setting::Quality(quality) => settings.quality = quality,
        Setting::Cursor(shown) => settings.capture_cursor = shown,
        Setting::Always(names) => settings.always_game = names,
        Setting::Never(names) => settings.never_game = names,
    }
}

/// For writes whose failure cannot be reported anywhere better: the event file itself, a
/// standard output that is not there, text appended to a `String`.
fn best_effort<T, E>(_result: Result<T, E>) {}

/// Writes lines to `events.txt` and, when it is there, standard output.
#[derive(Debug, Clone)]
struct Lines {
    started: Instant,
    file: Arc<Mutex<File>>,
}

impl Lines {
    fn create(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join("events.txt");
        let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self {
            started: Instant::now(),
            file: Arc::new(Mutex::new(file)),
        })
    }

    fn write(&self, kind: &str, text: &str) {
        let line = format!(
            "{kind} t={:.3} qpc={} {text}\n",
            self.started.elapsed().as_secs_f64(),
            qpc_ticks()
        );
        // A poisoned lock only means another writer panicked mid-line; keep writing.
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        best_effort(file.write_all(line.as_bytes()));
        // Standard output is absent when started without redirection; that is fine.
        let mut stdout = std::io::stdout().lock();
        best_effort(stdout.write_all(line.as_bytes()));
        best_effort(stdout.flush());
    }
}

fn filetime_ms(time: FILETIME) -> u64 {
    ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) / 10_000
}

/// This process's CPU time, memory and handle count: `(cpu_ms, working_set, commit, handles)`.
fn process_counters() -> (u64, usize, usize, u32) {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    let mut handles = 0_u32;
    // SAFETY: the pseudo handle of this process is always valid; every out pointer refers to
    // a live local of the type the call fills, and `cb` is that type's size.
    let read = unsafe {
        let process = GetCurrentProcess();
        let times = GetProcessTimes(
            process,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        );
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or(0);
        let memory_read = K32GetProcessMemoryInfo(process, &raw mut memory, size);
        let handles_read = GetProcessHandleCount(process, &raw mut handles);
        times.is_ok() && memory_read.as_bool() && handles_read.is_ok()
    };
    if !read {
        // The counters that could not be read stay zero.
        tracing::debug!("a process counter could not be read");
    }
    (
        filetime_ms(kernel) + filetime_ms(user),
        memory.WorkingSetSize,
        memory.PagefileUsage,
        handles,
    )
}

fn stats_line(stats: Option<&EngineStats>) -> String {
    let (cpu_ms, working_set, commit, handles) = process_counters();
    let mut line = format!(
        "cpu_ms={cpu_ms} ws_kb={} commit_kb={} handles={handles}",
        working_set / 1024,
        commit / 1024
    );
    let Some(s) = stats else {
        line.push_str(" engine=unresponsive");
        return line;
    };
    let (v, c, e) = (&s.video, &s.video.capture, &s.video.encoder);
    best_effort(write!(
        line,
        " uptime_s={:.1} replay={:?} audio={:?} submitted={} overloaded={} skipped_late={} \
         rebuilds={} video_gaps={} max_late_us={} holds={} pool={} slots={} converted={} \
         repeated={} caught_up={} src_frames={} whole_updates={} superseded={} pool_exhausted={} \
         session_restarts={} device_losses={} enc_packets={} enc_keys={} input_full={} \
         delayed={} input_full_wait_ms={} v_packets={} v_bytes={} a_packets={} keys={} \
         deferred={} lost_packets={} stale_audio={} gaps={} replay_ms={} replay_bytes={} \
         rejected={} replay_breaks={} audio_starts={} audio_abandoned={} video_threads={} jobs={}",
        s.uptime.as_secs_f64(),
        s.state.replay,
        s.state.audio,
        v.submitted,
        v.overloaded,
        v.skipped_late,
        v.rebuilds,
        v.gaps,
        v.max_lateness_us,
        v.encoder_holds,
        v.pool_textures,
        c.slots,
        c.converted,
        c.repeated,
        c.caught_up,
        c.source_frames,
        c.whole_updates,
        c.source_superseded,
        c.pool_exhausted,
        c.session_restarts,
        c.device_losses,
        e.packets_produced,
        e.key_frames_produced,
        e.input_full_events,
        e.frames_delayed,
        e.input_full_wait.as_millis(),
        s.router.video_packets,
        s.router.video_bytes,
        s.router.audio_packets,
        s.router.key_frames,
        s.router.deferred,
        s.router.lost_packets,
        s.router.stale_audio,
        s.router.gaps,
        s.replay.duration_held.as_millis(),
        s.replay.bytes_held(),
        s.replay.rejected_packets,
        s.replay.discontinuities,
        s.audio_starts,
        s.audio_abandoned,
        s.video_threads,
        s.jobs,
    ));
    // Where the video thread's time went: the longest each phase of its loop ever took, and
    // how often each took longer than 30 ms.
    for phase in Phase::ALL {
        let index = phase as usize;
        best_effort(write!(
            line,
            " {}_max_us={} {}_slow={}",
            phase.name(),
            v.phases.max_us.get(index).copied().unwrap_or(0),
            phase.name(),
            v.phases.slow.get(index).copied().unwrap_or(0),
        ));
    }
    if let Some((status, audio, fault)) = &s.audio {
        best_effort(write!(
            line,
            " a_frames={} a_switches={} a_generation={} silent_sys={} silent_game={} \
             device_changes={} a_breaks={} a_enc_errors={} a_dropped_blocks={} a_fault={fault:?}",
            audio.frames_out,
            audio.source_switches,
            status.generation,
            audio.silent_mix_frames_system,
            audio.silent_mix_frames_game,
            audio.device_changes,
            audio.timeline_breaks,
            audio.encoder_errors,
            audio.dropped_blocks,
        ));
    }
    if let Some(recording) = &s.recording {
        best_effort(write!(
            line,
            " rec_queued={} rec_written={} rec_ms={}",
            recording.queued_bytes,
            recording.written_bytes,
            recording.duration_written.as_millis(),
        ));
    }
    if let Some(gpu) = &v.gpu {
        best_effort(write!(line, " gpu={gpu:?}"));
    }
    line
}

/// Prints engine events and gives the feedback the tray application would give.
fn print_events(events: &Receiver<EngineEvent>, lines: &Lines, feedback: Feedback) {
    let mut audio = AudioCapture::System;
    let mut recording = RecordingState::Idle;
    let cue = |cue: Cue, audio: AudioCapture| {
        if feedback == Feedback::On {
            feedback::give(cue, audio);
        }
    };
    while let Ok(event) = events.recv() {
        match event {
            EngineEvent::StateChanged(state) => {
                lines.write(
                    "EVENT",
                    &format!(
                        "state replay={:?} recording={:?} source={:?} audio={:?} picture={:?}",
                        state.replay, state.recording, state.source, state.audio, state.picture
                    ),
                );
                if state.recording != recording {
                    cue(
                        match state.recording {
                            RecordingState::Recording => Cue::RecordingStarted,
                            RecordingState::Idle => Cue::RecordingStopped,
                        },
                        state.audio,
                    );
                }
                audio = state.audio;
                recording = state.recording;
            }
            EngineEvent::ClipSaved { path, duration } => {
                lines.write(
                    "EVENT",
                    &format!(
                        "clip duration_ms={} path={}",
                        duration.as_millis(),
                        path.display()
                    ),
                );
                cue(Cue::ClipSaved, audio);
            }
            EngineEvent::RecordingFinished { path, duration } => lines.write(
                "EVENT",
                &format!(
                    "recording duration_ms={} path={}",
                    duration.as_millis(),
                    path.display()
                ),
            ),
            EngineEvent::Error { message, severity } => {
                lines.write("EVENT", &format!("error severity={severity:?} {message}"));
            }
        }
    }
}

/// Feeds command lines from the script, or from standard input until it ends.
fn command_lines(script: Option<String>) -> Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(16);
    let feed = move || {
        let lines: Box<dyn Iterator<Item = String>> = match script {
            Some(script) => Box::new(
                script
                    .split(';')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .into_iter(),
            ),
            None => Box::new(std::io::stdin().lock().lines().map_while(Result::ok)),
        };
        for line in lines.chain(std::iter::once("quit".to_owned())) {
            // The session ended without reading the rest: nothing more to feed.
            if !line.trim().is_empty() && tx.send(line.trim().to_owned()).is_err() {
                return;
            }
        }
    };
    if let Err(error) = std::thread::Builder::new()
        .name("rc-headless-input".into())
        .spawn(feed)
    {
        tracing::error!(%error, "command reader could not be started");
    }
    rx
}

struct Session {
    engine: RealEngine,
    settings: EngineSettings,
    lines: Lines,
    stats_every: Option<Duration>,
    next_stats: Instant,
}

impl Session {
    fn print_stats(&self) {
        let stats = self.engine.stats(Duration::from_secs(2));
        self.lines.write("STATS", &stats_line(stats.as_ref()));
    }

    /// Time until the next periodic statistics line, printing it when it is due.
    fn until_next_stats(&mut self) -> Duration {
        let Some(every) = self.stats_every else {
            return Duration::from_secs(3600);
        };
        let now = Instant::now();
        if now >= self.next_stats {
            self.print_stats();
            self.next_stats += every;
            if self.next_stats < now {
                self.next_stats = now + every;
            }
        }
        self.next_stats.saturating_duration_since(Instant::now())
    }

    fn wait(&mut self, length: Duration) {
        let until = Instant::now() + length;
        loop {
            let stats_in = self.until_next_stats();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(stats_in));
        }
    }

    /// Returns `false` when the session should end.
    fn execute(&mut self, command: Command) -> bool {
        match command {
            Command::Wait(length) => self.wait(length),
            Command::Clip => self.engine.save_clip(),
            Command::ToggleRecording => self.engine.toggle_recording(),
            Command::Stats => self.print_stats(),
            Command::Set(setting) => {
                apply_setting(&mut self.settings, setting);
                self.engine.apply_settings(&self.settings);
            }
            Command::Fault(fault) => self.engine.debug(fault),
            Command::Quit => return false,
        }
        true
    }
}

pub fn run(args: impl IntoIterator<Item = String>) -> anyhow::Result<()> {
    let options = parse_options(args)?;
    std::fs::create_dir_all(&options.out)
        .with_context(|| format!("creating {}", options.out.display()))?;
    let lines = Lines::create(&options.out)?;
    if let Err(error) = logging::init(&options.out, "headless") {
        lines.write("BAD", &format!("no log file: {error:#}"));
    }
    lines.write("START", &format!("pid={}", std::process::id()));
    if let Some(q_indexes) = options.q_indexes {
        crate::engine::quality::override_q_indexes(q_indexes);
        tracing::info!(?q_indexes, "q indexes overridden for every quality level");
        lines.write("Q", &format!("intra,inter,b={q_indexes:?}"));
    }

    let settings = EngineSettings {
        replay_length: options.replay,
        clips_folder: options.out.join("clips"),
        recordings_folder: options.out.join("recordings"),
        capture_cursor: options.cursor,
        quality: options.quality,
        always_game: options.always_game,
        never_game: options.never_game,
    };
    let limits = RecordingOptions::default();
    let narrowed = options.rec_queue_packets.is_some() || options.rec_queue_bytes.is_some();
    let debug = DebugOptions {
        recording: narrowed.then(|| RecordingOptions {
            max_queue_packets: options
                .rec_queue_packets
                .unwrap_or(limits.max_queue_packets),
            max_queue_bytes: options.rec_queue_bytes.unwrap_or(limits.max_queue_bytes),
            ..limits
        }),
    };
    let (sink, events) = EventSink::new(|| {});
    let printer = {
        let lines = lines.clone();
        let feedback = options.feedback;
        std::thread::Builder::new()
            .name("rc-headless-events".into())
            .spawn(move || print_events(&events, &lines, feedback))?
    };
    let engine = RealEngine::spawn_with(settings.clone(), sink, debug)?;
    let mut session = Session {
        engine,
        settings,
        lines: lines.clone(),
        stats_every: options.stats_every,
        next_stats: Instant::now() + options.stats_every.unwrap_or_default(),
    };

    let commands = command_lines(options.script);
    loop {
        let line = match commands.recv_timeout(session.until_next_stats()) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match parse_command(&line) {
            Ok(command) => {
                lines.write("CMD", &line);
                if !session.execute(command) {
                    break;
                }
            }
            Err(error) => lines.write("BAD", &format!("{error:#}")),
        }
    }

    session.print_stats();
    Box::new(session.engine).shutdown();
    // The engine has dropped its sink, so the printer sees the channel close; unless the
    // engine thread had to be left behind, and then the printer is too.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !printer.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !printer.is_finished() {
        lines.write("BAD", "the engine did not stop cleanly");
    } else if printer.join().is_err() {
        tracing::error!("the event printer panicked");
    }
    lines.write("END", "");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn options() -> anyhow::Result<()> {
        let o = parse_options(args(&[
            "--headless",
            "--out",
            "out/x",
            "--replay",
            "15",
            "--quality",
            "high",
            "--no-cursor",
            "--always-game",
            "a.exe",
            "--always-game",
            "b.exe",
            "--feedback",
            "--stats-every",
            "2.5",
            "--script",
            "wait 1; clip",
        ]))?;
        assert_eq!(o.out, PathBuf::from("out/x"));
        assert_eq!(o.replay, Duration::from_secs(15));
        assert_eq!(o.quality, Quality::High);
        assert!(!o.cursor);
        assert_eq!(o.always_game, ["a.exe", "b.exe"]);
        assert_eq!(o.feedback, Feedback::On);
        assert_eq!(o.stats_every, Some(Duration::from_millis(2500)));
        assert_eq!(o.script.as_deref(), Some("wait 1; clip"));
        assert_eq!(o.q_indexes, None);
        Ok(())
    }

    #[test]
    fn q_index_override() -> anyhow::Result<()> {
        let q = |text: &str| parse_options(args(&["--out", "x", "--q-index", text]));
        assert_eq!(q("8")?.q_indexes, Some((8, 8, 8)));
        assert_eq!(q("4, 8,12")?.q_indexes, Some((4, 8, 12)));
        for bad in ["", "0", "256", "8,8", "8,0,8", "8,8,8,8", "x"] {
            assert!(q(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn options_need_an_output_folder_and_reject_typos() {
        assert!(parse_options(args(&["--headless"])).is_err());
        assert!(parse_options(args(&["--out", "x", "--replya", "3"])).is_err());
        assert!(parse_options(args(&["--out"])).is_err());
    }

    #[test]
    fn commands() -> anyhow::Result<()> {
        assert_eq!(
            parse_command("wait 0.25")?,
            Command::Wait(Duration::from_millis(250))
        );
        assert_eq!(parse_command("clip")?, Command::Clip);
        assert_eq!(parse_command("rec")?, Command::ToggleRecording);
        assert_eq!(
            parse_command("set replay 120")?,
            Command::Set(Setting::Replay(Duration::from_secs(120)))
        );
        assert_eq!(
            parse_command("set cursor off")?,
            Command::Set(Setting::Cursor(false))
        );
        assert_eq!(
            parse_command("set always a.exe,b.exe")?,
            Command::Set(Setting::Always(vec!["a.exe".into(), "b.exe".into()]))
        );
        assert_eq!(
            parse_command("set never")?,
            Command::Set(Setting::Never(Vec::new()))
        );
        assert_eq!(
            parse_command("fault device-lost")?,
            Command::Fault(DebugCommand::Video(VideoFault::Capture(Fault::DeviceLost)))
        );
        assert_eq!(
            parse_command("fault audio-panic")?,
            Command::Fault(DebugCommand::AudioPanic)
        );
        assert_eq!(
            parse_command("fault suspend 8")?,
            Command::Fault(DebugCommand::Suspend(Duration::from_secs(8)))
        );
        assert_eq!(
            parse_command("fault video-freeze 0.5")?,
            Command::Fault(DebugCommand::Video(VideoFault::Freeze(
                Duration::from_millis(500)
            )))
        );
        assert_eq!(
            parse_command("fault hold-router 2")?,
            Command::Fault(DebugCommand::HoldRouter(Duration::from_secs(2)))
        );
        for bad in [
            "",
            "wait",
            "wait x",
            "set",
            "set replay",
            "fault",
            "fault x",
            "fault suspend",
            "dance",
        ] {
            assert!(parse_command(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn process_counters_are_plausible() {
        let (_, working_set, commit, handles) = process_counters();
        assert!(working_set > 0 && commit > 0 && handles > 0);
    }
}
