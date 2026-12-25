//! Diagnostics mode: the real engine without tray, hotkeys or settings file. Only part of a
//! build with the `diagnostics` feature.
//!
//! ```text
//! RadREC.exe --headless --out DIR [--replay SECONDS] [--replay-memory-gb GB] [--game-folders on|off]
//!     [--quality low|medium|high|ultra|extreme|raw]
//!     [--no-cursor] [--always-game NAME]... [--never-game NAME]... [--feedback]
//!     [--stats-every SECONDS] [--rec-queue-packets N] [--rec-queue-bytes N]
//!     [--q-index N | --q-index INTRA,INTER,B] [--name-format FORMAT]
//!     [--script "COMMAND; COMMAND; ..."]
//! ```
//!
//! `--q-index` replaces the q indexes of every quality level for the whole run (1..=255, lower
//! is better): a value far below the highest level records the near-lossless reference that
//! `tools/quality/rc_quality.py` tunes the levels against.
//!
//! Clips go to `DIR/clips/<game or Desktop>`, recordings to `DIR/recordings/<game or Desktop>`,
//! screenshots to `DIR/screenshots/<game or Desktop>`, the log to `DIR/headless.log` and
//! one line per command, event and statistics sample to `DIR/events.txt` (and standard output
//! when it is redirected). Without `--script`, commands are read from standard input.
//!
//! Commands: `wait SECONDS`, `clip`, `rec` (toggle), `shot` (screenshot), `stats`, `quit`,
//! `reminder SECONDS` (shows
//! the recording reminder for a recording of that length),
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

mod args;

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rc_capture::qpc_ticks;
use rc_mux::RecordingOptions;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
};

use crate::config;
use crate::engine::controller::EngineStats;
use crate::engine::diag::DebugOptions;
use crate::engine::phases::Phase;
use crate::engine::policy::GameFolders;
use crate::engine::real::RealEngine;
use crate::engine::{
    AudioCapture, Engine as _, EngineEvent, EngineSettings, EventSink, RecordingState,
};
use crate::feedback;
use crate::logging;
use crate::sound::Cue;
use args::{Command, Feedback, apply_setting, parse_command, parse_options};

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
            feedback::give(cue, audio, config::DEFAULT_FEEDBACK_VOLUME);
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
            EngineEvent::ClipCaptured { duration } => {
                lines.write(
                    "EVENT",
                    &format!("clip_captured duration_ms={}", duration.as_millis()),
                );
                cue(Cue::ClipSaved, audio);
            }
            EngineEvent::ClipSaved { path, duration } => lines.write(
                "EVENT",
                &format!(
                    "clip duration_ms={} path={}",
                    duration.as_millis(),
                    path.display()
                ),
            ),
            EngineEvent::ScreenshotSaved { path } => {
                lines.write("EVENT", &format!("screenshot path={}", path.display()));
                cue(Cue::ScreenshotSaved, audio);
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
            Command::Screenshot => self.engine.save_screenshot(),
            Command::ToggleRecording => self.engine.toggle_recording(),
            Command::Stats => self.print_stats(),
            Command::Reminder(elapsed) => crate::notice::show_recording_time(elapsed),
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

    let game_folders = if options.game_folders {
        GameFolders::PerGame
    } else {
        GameFolders::Off
    };
    let settings = EngineSettings {
        replay_length: options.replay,
        replay_memory_limit: options.replay_memory,
        clips_folder: options.out.join("clips"),
        recordings_folder: options.out.join("recordings"),
        screenshots_folder: options.out.join("screenshots"),
        video_folders: game_folders,
        screenshot_folders: game_folders,
        capture_cursor: options.cursor,
        quality: options.quality,
        file_name_format: options.name_format,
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

    #[test]
    fn process_counters_are_plausible() {
        let (_, working_set, commit, handles) = process_counters();
        assert!(working_set > 0 && commit > 0 && handles > 0);
    }
}
