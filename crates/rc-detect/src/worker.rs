//! The detector thread: samples the system, runs the decision engine and
//! reports state changes.
//!
//! # Threading contract
//!
//! - [`Detector::current`] is updated *before* `on_change` runs, so a
//!   consumer woken by the callback reads the new state.
//! - `on_change` runs on the detector thread. It must return quickly (send
//!   to a channel, set a flag): while it runs nothing is polled, and
//!   dropping the [`Detector`] waits for it.
//! - A panic in `on_change` is caught and logged; detection continues and
//!   the callback is called again at the next change.
//! - A panic anywhere else on the thread is caught at the thread boundary:
//!   the state falls back to `Desktop` (record everything rather than the
//!   wrong process), the sampler and the engine are rebuilt, and polling
//!   resumes after [`RESTART_DELAY`].
//! - [`Detector::is_alive`], [`Detector::last_poll_age`],
//!   [`Detector::restarts`] and [`Detector::callback_panics`] show from
//!   outside whether all of that is going well.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::decide::{Candidate, Engine, GpuObs, LibraryHit, Observation, ProcessObs, Report};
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

/// A path lookup that failed (access denied while the process starts, an
/// image-name query racing process creation) is tried again this often.
const PATH_RETRY_EVERY: Duration = Duration::from_secs(3);

/// A process whose path could not be read this many times is left alone
/// (protected system processes never allow it).
const PATH_RETRY_LIMIT: u32 = 10;

/// After a panic on the detector thread, polling resumes after this long.
pub const RESTART_DELAY: Duration = Duration::from_secs(2);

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
    started: Instant,
    cpu_nanos: AtomicU64,
    polls: AtomicU64,
    cycles: AtomicU64,
    process_lists: AtomicU64,
    /// Milliseconds after `started` at which the last poll finished
    /// (`u64::MAX` before the first).
    last_poll_ms: AtomicU64,
    restarts: AtomicU64,
    callback_panics: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::Desktop),
            library: Mutex::new(Arc::new(Library::default())),
            started: Instant::now(),
            cpu_nanos: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            cycles: AtomicU64::new(0),
            process_lists: AtomicU64::new(0),
            last_poll_ms: AtomicU64::new(u64::MAX),
            restarts: AtomicU64::new(0),
            callback_panics: AtomicU64::new(0),
        }
    }

    fn set_library(&self, library: &Arc<Library>) {
        *self.library.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(library);
    }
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
    ///
    /// [`current`](Self::current) already returns the new state when
    /// `on_change` is called. The callback must be quick: polling stops
    /// while it runs and dropping the detector waits for it. A panic in it
    /// is caught and counted ([`callback_panics`](Self::callback_panics));
    /// it does not stop detection.
    pub fn start(
        config: DetectorConfig,
        on_change: Box<dyn FnMut(State) + Send>,
    ) -> Result<Detector, Error> {
        let shared = Arc::new(Shared::new());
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

    /// Whether the detector thread is running. It only stops on drop; if
    /// this is ever `false` on a live detector, [`current`](Self::current)
    /// is frozen and the detector should be recreated.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Time since the detector thread last finished a poll (`None` before
    /// the first one, which follows the initial library scan). Much more
    /// than the poll interval means the thread is stuck, usually in a slow
    /// `on_change` callback.
    #[must_use]
    pub fn last_poll_age(&self) -> Option<Duration> {
        let at = self.shared.last_poll_ms.load(Ordering::Relaxed);
        (at != u64::MAX).then(|| {
            self.shared
                .started
                .elapsed()
                .saturating_sub(Duration::from_millis(at))
        })
    }

    /// How often the detector thread recovered from a panic of its own
    /// (each time it fell back to `Desktop` and started over).
    #[must_use]
    pub fn restarts(&self) -> u64 {
        self.shared.restarts.load(Ordering::Relaxed)
    }

    /// How often the `on_change` callback panicked.
    #[must_use]
    pub fn callback_panics(&self) -> u64 {
        self.shared.callback_panics.load(Ordering::Relaxed)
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

/// Executable paths by process id. A failed lookup is retried every
/// [`PATH_RETRY_EVERY`], at most [`PATH_RETRY_LIMIT`] times, because one
/// refused `OpenProcess` while a game starts must not cost it its library
/// match for as long as it runs.
#[derive(Debug, Default)]
struct PathCache {
    entries: HashMap<u32, PathEntry>,
}

#[derive(Debug)]
struct PathEntry {
    exe_name: Arc<str>,
    path: Option<PathBuf>,
    failures: u32,
    tried_at: Duration,
}

impl PathCache {
    fn get(
        &mut self,
        pid: u32,
        exe_name: &Arc<str>,
        now: Duration,
        lookup: impl FnOnce(u32) -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        if let Some(entry) = self.entries.get_mut(&pid)
            && entry.exe_name == *exe_name
        {
            if entry.path.is_none()
                && entry.failures < PATH_RETRY_LIMIT
                && now.saturating_sub(entry.tried_at) >= PATH_RETRY_EVERY
            {
                entry.tried_at = now;
                entry.path = lookup(pid);
                if entry.path.is_none() {
                    entry.failures += 1;
                }
            }
            return entry.path.clone();
        }
        let path = lookup(pid);
        self.entries.insert(
            pid,
            PathEntry {
                exe_name: Arc::clone(exe_name),
                failures: u32::from(path.is_none()),
                path: path.clone(),
                tried_at: now,
            },
        );
        path
    }

    fn retain(&mut self, alive: &HashSet<u32>) {
        self.entries.retain(|pid, _| alive.contains(pid));
    }
}

/// Per-thread sampling state.
struct Sampler {
    /// Last full process list.
    raw: Vec<RawProcess>,
    /// Pids in `raw`.
    known: HashSet<u32>,
    /// Parent of each pid in `raw`.
    parents: HashMap<u32, u32>,
    /// Pids that had a main window in the previous poll.
    windowed: HashSet<u32>,
    last_full_list: Option<Duration>,
    process_list_reads: u64,
    paths: PathCache,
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
            parents: HashMap::new(),
            windowed: HashSet::new(),
            last_full_list: None,
            process_list_reads: 0,
            paths: PathCache::default(),
            gpu: GpuSampler::new(),
            audio,
            self_pid: std::process::id(),
        }
    }

    /// Re-reads the full process list (the expensive part of a poll: about
    /// 4 ms for 280 processes on the target machine).
    fn refresh_processes(&mut self, now: Duration) -> Result<(), Error> {
        sys::processes(&mut self.raw)?;
        self.known.clear();
        self.known.extend(self.raw.iter().map(|p| p.pid));
        self.parents.clear();
        self.parents
            .extend(self.raw.iter().map(|r| (r.pid, r.parent_pid)));
        self.paths.retain(&self.known);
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
        // The process list is re-read periodically, when the set of
        // windowed processes changes (something started or exited), and
        // when the engine needs fresh audio data.
        let same_windows = windows.len() == self.windowed.len()
            && windows.keys().all(|pid| self.windowed.contains(pid));
        if !same_windows {
            self.windowed.clear();
            self.windowed.extend(windows.keys().copied());
        }
        let mut fresh = full == Full::Yes
            || !same_windows
            || self
                .last_full_list
                .is_none_or(|t| now.saturating_sub(t) >= PROCESS_LIST_EVERY)
            || windows.keys().any(|pid| !self.known.contains(pid));
        if fresh {
            self.refresh_processes(now)?;
        }
        let mut obs = self.build(now, windows, engine, library);
        let needs = engine.needs(&obs);
        if needs.audio && !fresh {
            // Rare: a candidate became promising between two reads of the
            // process list. Audio needs a current process tree.
            self.refresh_processes(now)?;
            fresh = true;
            obs = self.build(now, sys::main_windows(), engine, library);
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
                        // Paths of session owners decide whether they
                        // belong to the game.
                        if p.audio.is_some() && p.exe_path.is_none() {
                            p.exe_path = self.paths.get(p.pid, &p.exe_name, now, sys::process_path);
                            attach_library(p, library);
                        }
                    }
                }
                Err(e) => tracing::debug!(error = %e, "audio session enumeration failed"),
            }
        }
        if (needs.gpu || full == Full::Yes)
            && let Some(gpu) = self.gpu.as_mut()
            && let Some(usage) = gpu.sample(gpu_gap)
        {
            const IDLE: GpuObs = GpuObs {
                three_d: 0.0,
                video: 0.0,
            };
            for p in &mut obs.processes {
                p.gpu = Some(usage.get(&p.pid).copied().unwrap_or(IDLE));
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
        // Paths are needed for windowed processes and for their nearest
        // ancestors (a launcher in the game folder may own the audio tree).
        let mut want_path: HashSet<u32> = HashSet::new();
        for pid in windows.keys() {
            let mut current = *pid;
            for _ in 0..=ANCESTOR_PATHS {
                if !want_path.insert(current) {
                    break;
                }
                match self.parents.get(&current) {
                    Some(&parent) if parent != 0 && parent != current => current = parent,
                    _ => break,
                }
            }
        }
        let mut processes = Vec::with_capacity(self.raw.len());
        for r in &self.raw {
            let exe_path = if want_path.contains(&r.pid) || engine.lists_need_path(&r.exe_name) {
                self.paths.get(r.pid, &r.exe_name, now, sys::process_path)
            } else {
                None
            };
            let mut process = ProcessObs {
                pid: r.pid,
                parent_pid: r.parent_pid,
                exe_name: Arc::clone(&r.exe_name),
                exe_path,
                window: windows.remove(&r.pid),
                gpu: None,
                library: None,
                known_game: false,
                audio: None,
            };
            attach_library(&mut process, library);
            processes.push(process);
        }
        Observation {
            now,
            processes,
            foreground_pid: sys::foreground_pid(),
            exclusive_fullscreen: sys::exclusive_fullscreen(),
            audio_sampled: false,
            self_pid: self.self_pid,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Full {
    Yes,
    No,
}

fn attach_library(p: &mut ProcessObs, library: &Library) {
    let Some(path) = p.exe_path.as_deref() else {
        return;
    };
    p.library = library.match_path(path).map(|g| LibraryHit {
        name: g.name.clone(),
        source: g.source,
        root: g.root.clone(),
    });
    p.known_game = library.is_known_game(path);
}

/// Publishes decisions: the shared state first, then the callback.
struct Notifier {
    on_change: Box<dyn FnMut(State) + Send>,
    /// What the callback was last told.
    reported: State,
}

impl Notifier {
    fn new(on_change: Box<dyn FnMut(State) + Send>) -> Self {
        Self {
            on_change,
            reported: State::Desktop,
        }
    }

    fn publish(&mut self, shared: &Shared, state: &State) {
        {
            let mut current = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            if *current != *state {
                current.clone_from(state);
            }
        }
        if state.same_target(&self.reported) {
            return;
        }
        match state {
            State::Desktop => tracing::info!("state: desktop"),
            State::Game(g) => tracing::info!(
                pid = g.pid,
                audio_pid = g.audio_pid,
                name = %g.name,
                reason = %g.reason,
                "state: game"
            ),
        }
        self.reported.clone_from(state);
        let on_change = &mut self.on_change;
        let told = state.clone();
        // The callback is the consumer's code. Its panic must not take the
        // detector down with it; what it captured is its own business.
        if let Err(payload) = catch_unwind(AssertUnwindSafe(move || on_change(told))) {
            shared.callback_panics.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                panic = panic_text(payload.as_ref()),
                "the on_change callback panicked; detection continues"
            );
        }
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)")
}

fn run(
    mut config: DetectorConfig,
    on_change: Box<dyn FnMut(State) + Send>,
    commands: &Receiver<Command>,
    shared: &Shared,
) {
    let _com = ComGuard::new();
    let mut notifier = Notifier::new(on_change);
    supervise(
        &mut config,
        &mut notifier,
        commands,
        shared,
        RESTART_DELAY,
        poll_loop,
    );
}

/// Runs `body` until it returns (a stop was requested). When it panics the
/// state falls back to `Desktop`, and after `delay` (during which commands
/// are still read) `body` starts over with fresh state.
fn supervise(
    config: &mut DetectorConfig,
    notifier: &mut Notifier,
    commands: &Receiver<Command>,
    shared: &Shared,
    delay: Duration,
    mut body: impl FnMut(&mut DetectorConfig, &mut Notifier, &Receiver<Command>, &Shared),
) {
    loop {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            body(config, notifier, commands, shared);
        }));
        let Err(payload) = outcome else {
            return;
        };
        let restarts = shared.restarts.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::error!(
            panic = panic_text(payload.as_ref()),
            restarts,
            "the detector thread panicked; falling back to desktop and starting over"
        );
        notifier.publish(shared, &State::Desktop);
        let deadline = Instant::now() + delay;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match commands.recv_timeout(left) {
                Ok(Command::Config(c)) => *config = c,
                // A table request is answered with "stopped" (its sender is
                // dropped); a rescan happens anyway when the body restarts.
                Ok(Command::Candidates(_) | Command::RescanLibrary) => {}
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

/// Polls until a stop is requested.
fn poll_loop(
    config: &mut DetectorConfig,
    notifier: &mut Notifier,
    commands: &Receiver<Command>,
    shared: &Shared,
) {
    let mut sampler = Sampler::new();
    let mut engine = Engine::new(config);
    let mut library = Arc::new(scan_library());
    let mut scanned = Instant::now();
    shared.set_library(&library);
    let mut waiting: Vec<(SyncSender<Vec<Candidate>>, u8)> = Vec::new();

    loop {
        let interval = config.clamped_interval();
        if scanned.elapsed() >= LIBRARY_REFRESH {
            library = Arc::new(scan_library());
            scanned = Instant::now();
            shared.set_library(&library);
        }
        let full = if waiting.is_empty() {
            Full::No
        } else {
            Full::Yes
        };
        let now = shared.started.elapsed();
        match sampler.observe(now, &engine, &library, full, interval * 3) {
            Ok(obs) => {
                // Answer table requests after a second full poll, when GPU
                // rates have a baseline.
                let report = if waiting.iter().any(|(_, n)| *n <= 1) {
                    Report::Candidates
                } else {
                    Report::StateOnly
                };
                let (state, table) = engine.step(&obs, report);
                notifier.publish(shared, state);
                if let Some(table) = table {
                    answer_table_requests(&mut waiting, table);
                }
                for (_, n) in &mut waiting {
                    *n = n.saturating_sub(1);
                }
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
        let finished = u64::try_from(shared.started.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        shared.last_poll_ms.store(finished, Ordering::Relaxed);

        let deadline = Instant::now() + interval;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match commands.recv_timeout(left) {
                Ok(Command::Config(c)) => {
                    engine.set_config(&c);
                    *config = c;
                    break;
                }
                Ok(Command::Candidates(tx)) => {
                    waiting.push((tx, 2));
                    break;
                }
                Ok(Command::RescanLibrary) => {
                    library = Arc::new(scan_library());
                    scanned = Instant::now();
                    shared.set_library(&library);
                }
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

/// Sends the table to every requester whose second poll this was. The last
/// one takes it; earlier ones (several at once are rare) get a copy.
fn answer_table_requests(
    waiting: &mut Vec<(SyncSender<Vec<Candidate>>, u8)>,
    table: Vec<Candidate>,
) {
    let mut due = waiting.iter().filter(|(_, n)| *n <= 1).count();
    let mut table = Some(table);
    waiting.retain(|(tx, n)| {
        if *n > 1 {
            return true;
        }
        due -= 1;
        let rows = if due == 0 {
            table.take()
        } else {
            table.clone()
        };
        if rows.is_some_and(|rows| tx.try_send(rows).is_err()) {
            tracing::debug!("candidate table requester went away");
        }
        false
    });
}

#[cfg(test)]
mod tests;
