//! The detector thread: samples the system, runs the decision engine and
//! reports state changes.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::decide::{Candidate, Engine, LibraryHit, Observation, ProcessObs, Report};
use crate::library::{Library, scan_library};
use crate::sys::audio::AudioSampler;
use crate::sys::gpu::GpuSampler;
use crate::sys::{self, ComGuard, RawProcess};
use crate::{DetectorConfig, Error, State};

/// Commands queued for the detector thread before `send` waits.
const COMMAND_QUEUE: usize = 32;

/// How often the installed-games library is rescanned.
const LIBRARY_REFRESH: Duration = Duration::from_secs(600);

/// How many generations above a windowed process get their path looked up.
const ANCESTOR_PATHS: usize = 2;

/// Longest time between two reads of the full process list. In between,
/// only top-level windows are enumerated (about 0.1 ms).
const PROCESS_LIST_EVERY: Duration = Duration::from_secs(5);

enum Command {
    Config(DetectorConfig),
    Candidates(SyncSender<Vec<Candidate>>),
    RescanLibrary,
    Stop,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    library: Mutex<Arc<Library>>,
    cpu_nanos: AtomicU64,
    polls: AtomicU64,
    cycles: AtomicU64,
    process_lists: AtomicU64,
}

/// Running game detector. Stops its thread on drop.
#[derive(Debug)]
pub struct Detector {
    shared: Arc<Shared>,
    commands: SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Detector {
    /// Starts the detector thread. `on_change` runs on that thread whenever
    /// the game process or its audio process changes (including the first
    /// decision, which is reported only if it is not `Desktop`).
    pub fn start(
        config: DetectorConfig,
        on_change: Box<dyn FnMut(State) + Send>,
    ) -> Result<Detector, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Desktop),
            library: Mutex::new(Arc::new(Library::default())),
            cpu_nanos: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            cycles: AtomicU64::new(0),
            process_lists: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::sync_channel(COMMAND_QUEUE);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("rc-detect".into())
            .spawn(move || run(config, on_change, &rx, &thread_shared))
            .map_err(Error::Spawn)?;
        Ok(Detector {
            shared,
            commands: tx,
            thread: Some(thread),
        })
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::warn!("detector thread is not running; command dropped");
        }
    }

    /// Replaces the user's lists and poll interval; takes effect at once.
    pub fn update_config(&self, config: DetectorConfig) {
        self.send(Command::Config(config));
    }

    /// The latest decision.
    #[must_use]
    pub fn current(&self) -> State {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The library the detector is using (empty until the first scan on the
    /// detector thread finishes).
    #[must_use]
    pub fn library(&self) -> Arc<Library> {
        Arc::clone(
            &self
                .shared
                .library
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Asks for a rescan of installed games at the next poll.
    pub fn rescan_library(&self) {
        self.send(Command::RescanLibrary);
    }

    /// The candidate table with every signal, sampled fully (GPU and audio
    /// for every process) over the next two polls. For diagnostics; costs a
    /// little more than a normal poll.
    pub fn candidates(&self, timeout: Duration) -> Result<Vec<Candidate>, Error> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.commands
            .send(Command::Candidates(tx))
            .map_err(|_| Error::Stopped)?;
        rx.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => Error::Timeout,
            RecvTimeoutError::Disconnected => Error::Stopped,
        })
    }

    /// CPU time (kernel + user) the detector thread has used so far.
    #[must_use]
    pub fn cpu_time(&self) -> Duration {
        Duration::from_nanos(self.shared.cpu_nanos.load(Ordering::Relaxed))
    }

    /// CPU cycles the detector thread has used (`QueryThreadCycleTime`;
    /// precise, unlike [`cpu_time`](Self::cpu_time), which Windows accounts
    /// in 15.6 ms clock ticks).
    #[must_use]
    pub fn cpu_cycles(&self) -> u64 {
        self.shared.cycles.load(Ordering::Relaxed)
    }

    /// Number of polls completed.
    #[must_use]
    pub fn polls(&self) -> u64 {
        self.shared.polls.load(Ordering::Relaxed)
    }

    /// Number of polls that re-read the full process list.
    #[must_use]
    pub fn process_list_reads(&self) -> u64 {
        self.shared.process_lists.load(Ordering::Relaxed)
    }
}

impl Drop for Detector {
    fn drop(&mut self) {
        self.send(Command::Stop);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("detector thread panicked");
        }
    }
}

/// Per-thread sampling state.
struct Sampler {
    /// Last full process list.
    raw: Vec<RawProcess>,
    /// Pids in `raw`.
    known: HashSet<u32>,
    /// Pids that had a main window in the previous poll.
    windowed: HashSet<u32>,
    last_full_list: Option<Duration>,
    process_list_reads: u64,
    paths: HashMap<u32, (String, Option<PathBuf>)>,
    gpu: Option<GpuSampler>,
    audio: Option<AudioSampler>,
    self_pid: u32,
}

impl Sampler {
    fn new() -> Self {
        let audio = match AudioSampler::new() {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!(error = %e, "audio sessions unavailable");
                None
            }
        };
        Self {
            raw: Vec::new(),
            known: HashSet::new(),
            windowed: HashSet::new(),
            last_full_list: None,
            process_list_reads: 0,
            paths: HashMap::new(),
            gpu: GpuSampler::new(),
            audio,
            self_pid: std::process::id(),
        }
    }

    fn path(&mut self, pid: u32, exe_name: &str) -> Option<PathBuf> {
        if let Some((name, path)) = self.paths.get(&pid)
            && name == exe_name
        {
            return path.clone();
        }
        let path = sys::process_path(pid);
        self.paths.insert(pid, (exe_name.to_owned(), path.clone()));
        path
    }

    /// Re-reads the full process list (the expensive part of a poll: about
    /// 3 ms for 280 processes on the target machine).
    fn refresh_processes(&mut self, now: Duration) -> Result<(), Error> {
        sys::processes(&mut self.raw)?;
        self.known = self.raw.iter().map(|p| p.pid).collect();
        let known = &self.known;
        self.paths.retain(|pid, _| known.contains(pid));
        self.last_full_list = Some(now);
        self.process_list_reads += 1;
        Ok(())
    }

    fn observe(
        &mut self,
        now: Duration,
        engine: &Engine,
        library: &Library,
        full: Full,
        gpu_gap: Duration,
    ) -> Result<Observation, Error> {
        let windows = sys::main_windows();
        let windowed: HashSet<u32> = windows.keys().copied().collect();
        // The process list is re-read periodically, when the set of
        // windowed processes changes (something started or exited), and
        // when the engine needs fresh audio data.
        let mut fresh = full == Full::Yes
            || self
                .last_full_list
                .is_none_or(|t| now.saturating_sub(t) >= PROCESS_LIST_EVERY)
            || windowed != self.windowed
            || windowed.iter().any(|pid| !self.known.contains(pid));
        self.windowed = windowed;
        if fresh {
            self.refresh_processes(now)?;
        }
        let mut obs = self.build(now, windows.clone(), engine, library);
        let needs = engine.needs(&obs);
        if needs.audio && !fresh {
            self.refresh_processes(now)?;
            fresh = true;
            obs = self.build(now, windows, engine, library);
        }
        if fresh
            && (needs.audio || engine.active_pid().is_some() || full == Full::Yes)
            && let Some(audio) = self.audio.as_mut()
        {
            match audio.sample() {
                Ok(sessions) => {
                    obs.audio_sampled = true;
                    for p in &mut obs.processes {
                        p.audio = sessions.get(&p.pid).copied();
                    }
                    // Paths of session owners decide whether they belong to the game.
                    let missing: Vec<(usize, u32, String)> = obs
                        .processes
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.audio.is_some() && p.exe_path.is_none())
                        .map(|(i, p)| (i, p.pid, p.exe_name.clone()))
                        .collect();
                    for (i, pid, name) in missing {
                        let path = self.path(pid, &name);
                        if let Some(p) = obs.processes.get_mut(i) {
                            p.exe_path = path;
                        }
                    }
                    attach_library(&mut obs, library);
                }
                Err(e) => tracing::debug!(error = %e, "audio session enumeration failed"),
            }
        }
        if (needs.gpu || full == Full::Yes)
            && let Some(gpu) = self.gpu.as_mut()
            && let Some(usage) = gpu.sample(gpu_gap)
        {
            for p in &mut obs.processes {
                p.gpu = Some(usage.get(&p.pid).copied().unwrap_or(crate::decide::GpuObs {
                    three_d: 0.0,
                    video: 0.0,
                }));
            }
        }
        Ok(obs)
    }

    /// Builds an observation from the cached process list and this poll's
    /// windows.
    fn build(
        &mut self,
        now: Duration,
        mut windows: HashMap<u32, crate::decide::WindowObs>,
        engine: &Engine,
        library: &Library,
    ) -> Observation {
        let raw = std::mem::take(&mut self.raw);
        // Paths are needed for windowed processes and for their nearest
        // ancestors (a launcher in the game folder may own the audio tree).
        let parents: HashMap<u32, u32> = raw.iter().map(|r| (r.pid, r.parent_pid)).collect();
        let mut want_path: HashSet<u32> = HashSet::new();
        for pid in windows.keys() {
            let mut current = *pid;
            for _ in 0..=ANCESTOR_PATHS {
                if !want_path.insert(current) {
                    break;
                }
                match parents.get(&current) {
                    Some(&parent) if parent != 0 && parent != current => current = parent,
                    _ => break,
                }
            }
        }
        let mut processes = Vec::with_capacity(raw.len());
        for r in &raw {
            let window = windows.remove(&r.pid);
            let exe_path = if want_path.contains(&r.pid) || engine.lists_need_path(&r.exe_name) {
                self.path(r.pid, &r.exe_name)
            } else {
                None
            };
            processes.push(ProcessObs {
                pid: r.pid,
                parent_pid: r.parent_pid,
                exe_name: r.exe_name.clone(),
                exe_path,
                window,
                gpu: None,
                library: None,
                known_game: false,
                audio: None,
            });
        }
        self.raw = raw;
        let mut obs = Observation {
            now,
            processes,
            foreground_pid: sys::foreground_pid(),
            exclusive_fullscreen: sys::exclusive_fullscreen(),
            audio_sampled: false,
            self_pid: self.self_pid,
        };
        attach_library(&mut obs, library);
        obs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Full {
    Yes,
    No,
}

fn attach_library(obs: &mut Observation, library: &Library) {
    for p in &mut obs.processes {
        let Some(path) = p.exe_path.as_deref() else {
            continue;
        };
        p.library = library.match_path(path).map(|g| LibraryHit {
            name: g.name.clone(),
            source: g.source,
            root: g.root.clone(),
        });
        p.known_game = library.is_known_game(path);
    }
}

fn run(
    mut config: DetectorConfig,
    mut on_change: Box<dyn FnMut(State) + Send>,
    commands: &Receiver<Command>,
    shared: &Shared,
) {
    let _com = ComGuard::new();
    let mut sampler = Sampler::new();
    let mut engine = Engine::new(&config);
    let started = Instant::now();
    let mut library = Arc::new(scan_library());
    let mut scanned = Instant::now();
    *shared
        .library
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&library);
    let mut reported = State::Desktop;
    let mut waiting: Vec<(SyncSender<Vec<Candidate>>, u8)> = Vec::new();

    loop {
        let interval = config.clamped_interval();
        if scanned.elapsed() >= LIBRARY_REFRESH {
            library = Arc::new(scan_library());
            scanned = Instant::now();
            *shared
                .library
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&library);
        }
        let full = if waiting.is_empty() {
            Full::No
        } else {
            Full::Yes
        };
        match sampler.observe(started.elapsed(), &engine, &library, full, interval * 3) {
            Ok(obs) => {
                // Answer table requests after a second full poll, when GPU
                // rates have a baseline.
                let report = if waiting.iter().any(|(_, n)| *n <= 1) {
                    Report::Candidates
                } else {
                    Report::StateOnly
                };
                let (state, table) = engine.step(&obs, report);
                if let Some(table) = table {
                    waiting.retain(|(tx, n)| {
                        if *n <= 1 {
                            if tx.try_send(table.clone()).is_err() {
                                tracing::debug!("candidate table requester went away");
                            }
                            false
                        } else {
                            true
                        }
                    });
                }
                for (_, n) in &mut waiting {
                    *n = n.saturating_sub(1);
                }
                if !state.same_target(&reported) {
                    match &state {
                        State::Desktop => tracing::info!("state: desktop"),
                        State::Game(g) => tracing::info!(
                            pid = g.pid,
                            audio_pid = g.audio_pid,
                            name = %g.name,
                            reason = %g.reason,
                            "state: game"
                        ),
                    }
                    reported = state.clone();
                    on_change(state.clone());
                }
                *shared.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
            }
            Err(e) => tracing::warn!(error = %e, "sampling failed"),
        }
        shared.polls.fetch_add(1, Ordering::Relaxed);
        let cpu = u64::try_from(sys::thread_cpu_time().as_nanos()).unwrap_or(u64::MAX);
        shared.cpu_nanos.store(cpu, Ordering::Relaxed);
        shared.cycles.store(sys::thread_cycles(), Ordering::Relaxed);
        shared
            .process_lists
            .store(sampler.process_list_reads, Ordering::Relaxed);

        let deadline = Instant::now() + interval;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match commands.recv_timeout(left) {
                Ok(Command::Config(c)) => {
                    engine.set_config(&c);
                    config = c;
                    break;
                }
                Ok(Command::Candidates(tx)) => {
                    waiting.push((tx, 2));
                    break;
                }
                Ok(Command::RescanLibrary) => {
                    library = Arc::new(scan_library());
                    scanned = Instant::now();
                    *shared
                        .library
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&library);
                }
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cycle cost of the parts of a light poll on the live system.
    /// `cargo test -p rc-detect --release -- --ignored --nocapture light_poll_cost`
    #[test]
    #[ignore = "measures the live system; run by hand"]
    fn light_poll_cost() {
        let _com = ComGuard::new();
        let mut sampler = Sampler::new();
        let mut engine = Engine::new(&DetectorConfig::default());
        let library = scan_library();
        let started = Instant::now();
        let gap = Duration::from_secs(3);
        // Warm up (first poll reads the process list and caches paths).
        let obs = sampler
            .observe(started.elapsed(), &engine, &library, Full::No, gap)
            .unwrap();
        engine.step(&obs, Report::StateOnly);
        let (mut observe, mut step, mut windows) = (0u64, 0u64, 0u64);
        let n = 200u64;
        for _ in 0..n {
            let c0 = sys::thread_cycles();
            std::hint::black_box(sys::main_windows());
            let c1 = sys::thread_cycles();
            // Keep `now` inside the process-list period so these are light polls.
            let obs = sampler
                .observe(Duration::from_secs(1), &engine, &library, Full::No, gap)
                .unwrap();
            let c2 = sys::thread_cycles();
            engine.step(&obs, Report::StateOnly);
            let c3 = sys::thread_cycles();
            windows += c1 - c0;
            observe += c2 - c1;
            step += c3 - c2;
        }
        println!(
            "per light poll: main_windows {} kcycles, observe {} kcycles, step {} kcycles; full lists {}",
            windows / n / 1000,
            observe / n / 1000,
            step / n / 1000,
            sampler.process_list_reads
        );
        let c0 = sys::thread_cycles();
        let mut raw = Vec::new();
        for _ in 0..20 {
            sys::processes(&mut raw).unwrap();
        }
        println!(
            "process list: {} kcycles",
            (sys::thread_cycles() - c0) / 20 / 1000
        );
    }
}
