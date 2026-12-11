//! The pure decision function. It sees one [`Observation`] per poll and
//! keeps the little history it needs (when each process started to qualify,
//! recent GPU samples, foreground times, who made sound). No Win32 calls
//! happen here, so every rule is unit-tested with hand-made observations.
//!
//! # One install, one game
//!
//! Several processes of one install (one store folder) can have a window:
//! the game, its launcher, a crash dialog, a developer console. Only one of
//! them is the game, and the others must never inherit that role just by
//! outliving it:
//!
//! - While the game runs, another process of its install replaces it only
//!   by a hand-over (it is ready, takes the foreground as it appears, and
//!   the game is not the one making the sound) or by holding the foreground
//!   for [`SWITCH_HOLD`]. The process it replaced is *demoted*.
//! - When the game exits the state is `Desktop` at once. Processes of the
//!   install that already stood ready beside it are demoted, unless the
//!   user was in one of them more recently than in the game.
//! - A demoted process loses its store-folder credit for as long as it
//!   lives; it can only come back like an unknown program, through the
//!   behavioural rule.
//! - For [`REENTRY_GRACE`] after the exit, a process of the install that
//!   was first seen after the game was gone (a restart, a launcher handing
//!   over) becomes the game without the usual hold.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{DetectorConfig, ListMatcher};
use crate::library::path_key;
use crate::rules::{self, Marker};
use crate::{Game, State};

/// A library match needs its window for this long before it is the game.
/// Covers splash screens that exist for a moment before the real window.
pub const HOLD_STRONG: Duration = Duration::from_secs(2);
/// A behavioural candidate must cover the monitor for this long.
pub const HOLD_BEHAVIOUR: Duration = Duration::from_secs(4);
/// GPU samples older than this are forgotten. This is the minimum: the
/// window grows with the poll interval, see [`gpu_window`].
pub const GPU_WINDOW: Duration = Duration::from_secs(5);
/// Fewest GPU samples (since the window started covering the monitor) needed
/// to judge a behavioural candidate.
pub const GPU_MIN_SAMPLES: usize = 3;
/// The GPU window is at least this many poll intervals, so
/// [`GPU_MIN_SAMPLES`] samples fit at every interval the config accepts.
const GPU_WINDOW_INTERVALS: u32 = 3;
/// Mean 3D engine utilisation (percent) that makes a window covering its
/// monitor a game with no further evidence.
pub const GPU_3D_THRESHOLD: f32 = 5.0;
/// Mean 3D engine utilisation (percent) that is enough when corroborated:
/// the window is in the foreground and its process tree is playing sound,
/// or the shell reports exclusive fullscreen.
///
/// Measured on the RX 9070 XT at 2560x1440 (see the crate docs): a
/// frame-capped light game reads 2.2 %, software-decoded 24/30 fps video
/// 0.5-1.0 %. The value sits between the two.
pub const GPU_3D_LIGHT_THRESHOLD: f32 = 1.5;
/// A behavioural candidate whose mean video-codec engine use is at least
/// this (percent) is decoding video, so it is treated as a video player.
pub const VIDEO_ENGINE_VETO: f32 = 1.0;
/// For this long after the game exited, a newly started process of the same
/// install becomes the game without the usual hold, so a restart or a
/// launcher handing over reconnects quickly. The state is `Desktop` in
/// between.
pub const REENTRY_GRACE: Duration = Duration::from_secs(30);
/// Old name of [`REENTRY_GRACE`]. The detector no longer keeps reporting a
/// game that has exited.
pub const EXIT_GRACE: Duration = REENTRY_GRACE;
/// Another game must be in the foreground this long in total, without the
/// current one coming to the front, before the detector switches to it.
pub const SWITCH_HOLD: Duration = Duration::from_secs(10);
/// A launcher may keep the foreground this long after its game's window
/// appeared and the game still takes over by the hand-over rule.
pub const HANDOVER_SLACK: Duration = Duration::from_secs(2);
/// Smallest window that counts as a game's main window.
pub const MIN_WINDOW_WIDTH: i32 = 320;
pub const MIN_WINDOW_HEIGHT: i32 = 200;
/// For this long after a game is chosen, audio sessions are read every
/// poll so its audio process settles quickly; afterwards only with the
/// periodic process-list refresh.
pub const AUDIO_SETTLE: Duration = Duration::from_secs(30);
/// A process counts as playing sound when an audio sample at most this
/// old (plus one poll interval) showed an active session.
const AUDIO_MEMORY: Duration = Duration::from_secs(6);

/// How far back GPU samples are averaged at this poll interval.
#[must_use]
pub fn gpu_window(poll_interval: Duration) -> Duration {
    GPU_WINDOW.max(poll_interval.saturating_mul(GPU_WINDOW_INTERVALS))
}

pub use types::{AudioState, Candidate, Evidence, LibraryHit, Veto, WindowObs};
pub(crate) use types::{GpuObs, Needs, Observation, ProcessObs, Report};

use audio::AudioWhy;
use verdict::{Pending, Proof};

#[derive(Debug, Clone)]
struct Track {
    exe_name: Arc<str>,
    first_seen: Duration,
    qualify: Option<(Evidence, Duration)>,
    gpu: VecDeque<(Duration, GpuObs)>,
    last_foreground: Option<Duration>,
    /// Foreground time collected since the epoch in `.0` (the last time the
    /// active game was in front); stale when the engine's epoch moved on.
    front: (Duration, Duration),
    /// When an audio sample last showed this process playing.
    audible_at: Option<Duration>,
    /// Known not to be the game of its install (see the module docs).
    demoted: bool,
}

#[derive(Debug, Clone)]
struct Active {
    pid: u32,
    exe_name: Arc<str>,
    family: String,
    base_reason: String,
    audio_why: AudioWhy,
    game: Game,
    /// When this process became the game.
    since: Duration,
    /// Its file name carries an ambiguous helper word.
    ambiguous_name: bool,
}

/// The game that exited most recently.
#[derive(Debug, Clone)]
struct Departed {
    family: String,
    exe_name: Arc<str>,
    /// First poll that no longer saw it.
    at: Duration,
    /// Last poll that saw it.
    last_alive: Duration,
    /// A process of the install the user had already moved on to.
    successor: Option<u32>,
    /// Its file name carried no helper word.
    plain: bool,
}

#[derive(Debug, Clone)]
struct Assessment {
    veto: Option<Veto>,
    evidence: Option<Evidence>,
    /// An ambiguous helper word in the file name (a tie-breaker only).
    ambiguous: Option<&'static str>,
}

/// One poll as the rules see it.
struct Poll<'a> {
    obs: &'a Observation,
    index: HashMap<u32, &'a ProcessObs>,
    /// Only processes with a veto or evidence.
    assessments: HashMap<u32, Assessment>,
}

impl Poll<'_> {
    fn evidence(&self, pid: u32) -> Option<Evidence> {
        self.assessments.get(&pid).and_then(|a| a.evidence)
    }

    fn name(&self, pid: u32) -> String {
        self.index
            .get(&pid)
            .map_or_else(|| pid.to_string(), |p| format!("{} ({pid})", p.exe_name))
    }
}

/// The stateful decision engine.
#[derive(Debug)]
pub(crate) struct Engine {
    always: ListMatcher,
    never: ListMatcher,
    interval: Duration,
    tracked: HashMap<u32, Track>,
    active: Option<Active>,
    departed: Option<Departed>,
    /// The last time the active game was in front (or changed).
    front_epoch: Duration,
    last_poll: Option<Duration>,
    state: State,
}

impl Engine {
    pub(crate) fn new(config: &DetectorConfig) -> Self {
        Self {
            always: ListMatcher::new(&config.always_game),
            never: ListMatcher::new(&config.never_game),
            interval: config.clamped_interval(),
            tracked: HashMap::new(),
            active: None,
            departed: None,
            front_epoch: Duration::ZERO,
            last_poll: None,
            state: State::Desktop,
        }
    }

    pub(crate) fn set_config(&mut self, config: &DetectorConfig) {
        self.always = ListMatcher::new(&config.always_game);
        self.never = ListMatcher::new(&config.never_game);
        self.interval = config.clamped_interval();
    }

    /// Whether a full path for this process could change a list decision.
    pub(crate) fn lists_need_path(&self, exe_name: &str) -> bool {
        self.always.may_need_path(exe_name) || self.never.may_need_path(exe_name)
    }

    /// The current game's process id.
    pub(crate) fn active_pid(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.pid)
    }

    fn gpu_window(&self) -> Duration {
        gpu_window(self.interval)
    }

    /// What the sampler should gather for this observation (which has no
    /// GPU or audio data yet). Audio sessions (and a fresh process tree)
    /// are needed while a candidate may become the game and for
    /// [`AUDIO_SETTLE`] after one did, when games open their streams.
    pub(crate) fn needs(&self, obs: &Observation) -> Needs {
        let active_pid = self.active_pid();
        let mut needs = Needs {
            gpu: false,
            audio: self
                .active
                .as_ref()
                .is_some_and(|a| obs.now.saturating_sub(a.since) < AUDIO_SETTLE),
        };
        let since = obs.now.saturating_sub(self.gpu_window());
        for p in &obs.processes {
            let a = self.assess(p, obs);
            if a.veto.is_some() {
                continue;
            }
            // Audio (and the process tree) only for a candidate that may
            // become the game soon: strong evidence, or a covering window
            // whose GPU use so far passes a threshold (the light one only
            // counts in the foreground). A fullscreen non-game (video,
            // slides) then costs only the GPU counters.
            let promising = match a.evidence {
                Some(Evidence::Behaviour) => self
                    .tracked
                    .get(&p.pid)
                    .and_then(|t| Self::gpu_mean(t, since))
                    .is_some_and(|(three_d, video, _)| {
                        video < VIDEO_ENGINE_VETO
                            && !Self::shows_video_title(Some(p))
                            && (three_d >= GPU_3D_THRESHOLD
                                || (three_d >= GPU_3D_LIGHT_THRESHOLD
                                    && obs.foreground_pid == Some(p.pid)))
                    }),
                Some(_) => true,
                None => false,
            };
            if promising && active_pid.is_none() {
                needs.audio = true;
            }
            if a.evidence == Some(Evidence::Behaviour) && Some(p.pid) != active_pid {
                needs.gpu = true;
            }
        }
        needs
    }

    fn assess(&self, p: &ProcessObs, obs: &Observation) -> Assessment {
        let verdict = |veto, evidence, ambiguous| Assessment {
            veto,
            evidence,
            ambiguous,
        };
        if p.pid == obs.self_pid {
            return verdict(Some(Veto::SelfProcess), None, None);
        }
        let path = p.exe_path.as_deref();
        if let Some(entry) = self.never.find(&p.exe_name, path) {
            return verdict(Some(Veto::UserNever(entry.to_owned())), None, None);
        }
        if self.always.find(&p.exe_name, path).is_some() {
            return verdict(None, Some(Evidence::UserList), None);
        }
        // Without a window or an audio session nothing below can apply, so
        // skip the string work for the few hundred background processes.
        let foreground_exclusive = obs.exclusive_fullscreen && obs.foreground_pid == Some(p.pid);
        if p.window.is_none() && p.audio.is_none() && !foreground_exclusive {
            return verdict(None, None, None);
        }
        let name = p.exe_name.to_lowercase();
        if let Some(category) = rules::blocklisted(&name) {
            return verdict(Some(Veto::Builtin(category)), None, None);
        }
        if path.is_some_and(|p| rules::is_system_path(&path_key(p))) {
            return verdict(Some(Veto::System), None, None);
        }
        let ambiguous = match rules::helper_marker(&name) {
            Some(Marker::Certain(marker)) => {
                return verdict(Some(Veto::Helper(marker)), None, None);
            }
            Some(Marker::Ambiguous(marker)) => Some(marker),
            None => None,
        };
        let window = p.window.as_ref().filter(|w| !w.minimized);
        let main_window = window.is_some_and(|w| {
            w.covers_monitor || (w.width >= MIN_WINDOW_WIDTH && w.height >= MIN_WINDOW_HEIGHT)
        });
        // A demoted process has no store-folder credit left.
        let demoted = self
            .tracked
            .get(&p.pid)
            .is_some_and(|t| t.demoted && t.exe_name.eq_ignore_ascii_case(&p.exe_name));
        if main_window && !demoted {
            if let Some(lib) = &p.library {
                return verdict(None, Some(Evidence::Library(lib.source)), ambiguous);
            }
            // Dormant on the target machine: its Windows build stores no
            // executable paths in the known-games list, so `known_game` is
            // never set there (see `library::scan_library`).
            if p.known_game {
                return verdict(None, Some(Evidence::KnownGame), ambiguous);
            }
        }
        if window.is_some_and(|w| w.covers_monitor) || foreground_exclusive {
            return verdict(None, Some(Evidence::Behaviour), ambiguous);
        }
        verdict(None, None, ambiguous)
    }

    /// An ambiguous helper word loses against a plainly named executable of
    /// the same install: one that qualifies now, is the game, or was the
    /// game that just exited. Alone in its install the name does not count.
    fn break_name_ties(&self, poll: &mut Poll<'_>) {
        let contested = |a: &Assessment| {
            a.ambiguous.is_some() && a.evidence.is_some_and(|e| e != Evidence::UserList)
        };
        if !poll.assessments.values().any(contested) {
            return;
        }
        let active_pid = self.active_pid();
        let mut plain: Vec<String> = Vec::new();
        if let Some(a) = self.active.as_ref().filter(|a| !a.ambiguous_name) {
            plain.push(a.family.clone());
        }
        if let Some(d) = self.departed.as_ref().filter(|d| d.plain) {
            plain.push(d.family.clone());
        }
        for (pid, a) in &poll.assessments {
            if a.evidence.is_some()
                && a.ambiguous.is_none()
                && let Some(p) = poll.index.get(pid)
            {
                plain.push(Self::family_of(p));
            }
        }
        for (pid, a) in &mut poll.assessments {
            if !contested(a) || Some(*pid) == active_pid {
                continue;
            }
            let Some(p) = poll.index.get(pid) else {
                continue;
            };
            if let Some(marker) = a.ambiguous
                && plain.contains(&Self::family_of(p))
            {
                a.veto = Some(Veto::Helper(marker));
                a.evidence = None;
            }
        }
    }

    /// Mean (3D, video) GPU use over samples taken since `since`.
    fn gpu_mean(track: &Track, since: Duration) -> Option<(f32, f32, usize)> {
        let (sum_3d, sum_video, n) = track
            .gpu
            .iter()
            .filter(|(t, _)| *t >= since)
            .fold((0.0f32, 0.0f32, 0usize), |(a, b, n), (_, g)| {
                (a + g.three_d, b + g.video, n + 1)
            });
        if n == 0 {
            return None;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "sample counts are tiny (a few per GPU window)"
        )]
        let count = n as f32;
        Some((sum_3d / count, sum_video / count, n))
    }

    /// Whether the qualifying process `pid` has held long enough and, for a
    /// behavioural candidate, shown what its GPU use requires.
    fn readiness(&self, pid: u32, track: &Track, poll: &Poll<'_>) -> Result<Proof, Pending> {
        let Some((evidence, since)) = track.qualify else {
            return Err(Pending::NotQualifying);
        };
        let now = poll.obs.now;
        let held = now.saturating_sub(since);
        let hold = evidence.hold();
        if evidence != Evidence::Behaviour {
            return if held < hold {
                Err(Pending::Hold { held, hold })
            } else {
                Ok(Proof::Held)
            };
        }
        if Self::shows_video_title(poll.index.get(&pid).copied()) {
            return Err(Pending::VideoTitle);
        }
        let gpu_since = since.max(now.saturating_sub(self.gpu_window()));
        let Some((mean_3d, mean_video, samples)) = Self::gpu_mean(track, gpu_since) else {
            return Err(Pending::NoGpu { held, hold });
        };
        if mean_video >= VIDEO_ENGINE_VETO {
            return Err(Pending::Video(mean_video));
        }
        if held < hold || samples < GPU_MIN_SAMPLES {
            return Err(Pending::Sampling {
                held,
                hold,
                mean_3d,
                samples,
            });
        }
        if mean_3d >= GPU_3D_THRESHOLD {
            return Ok(Proof::Gpu { mean_3d, samples });
        }
        if mean_3d < GPU_3D_LIGHT_THRESHOLD {
            return Err(Pending::LowGpu(mean_3d));
        }
        // A light or frame-capped game: the GPU number alone is in the
        // range of a video being presented, so it needs corroboration.
        let front = poll.obs.foreground_pid == Some(pid);
        if front && poll.obs.exclusive_fullscreen {
            return Ok(Proof::Exclusive { mean_3d, samples });
        }
        let sound = self.tree_audible(pid, poll);
        if front && sound {
            Ok(Proof::FrontAndSound { mean_3d, samples })
        } else {
            Err(Pending::Uncorroborated {
                mean_3d,
                front,
                sound,
            })
        }
    }

    /// Whether the process's window title names a video file: a player
    /// that decodes in software shows no video-engine use, and its 3D use
    /// is that of a light game.
    fn shows_video_title(p: Option<&ProcessObs>) -> bool {
        p.and_then(|p| p.window.as_ref())
            .is_some_and(|w| rules::title_names_video(&w.title))
    }

    /// Whether `pid` or one of its descendants was playing sound at the
    /// last audio sample.
    fn tree_audible(&self, pid: u32, poll: &Poll<'_>) -> bool {
        let now = poll.obs.now;
        let memory = AUDIO_MEMORY + self.interval;
        self.tracked.iter().any(|(other, t)| {
            t.audible_at
                .is_some_and(|at| now.saturating_sub(at) <= memory)
                && self.descends_from(*other, pid, &poll.index)
        })
    }

    /// Foreground time `pid` collected since the active game was last in
    /// front.
    fn front_time(&self, pid: u32) -> Duration {
        self.tracked
            .get(&pid)
            .filter(|t| t.front.0 == self.front_epoch)
            .map_or(Duration::ZERO, |t| t.front.1)
    }

    /// Runs one poll's decision. Returns the state (also available from
    /// the engine until the next step) and, when asked, the candidate
    /// table.
    pub(crate) fn step(
        &mut self,
        obs: &Observation,
        report: Report,
    ) -> (&State, Option<Vec<Candidate>>) {
        let now = obs.now;
        let index: HashMap<u32, &ProcessObs> = obs.processes.iter().map(|p| (p.pid, p)).collect();

        // The game's exit is handled first, while the tracks still hold
        // what the previous poll saw.
        self.note_exit(obs, &index);

        // Forget exited processes; restart tracking on pid reuse.
        self.tracked.retain(|pid, t| {
            index
                .get(pid)
                .is_some_and(|p| p.exe_name.eq_ignore_ascii_case(&t.exe_name))
        });
        for p in &obs.processes {
            self.tracked.entry(p.pid).or_insert_with(|| Track {
                exe_name: p.exe_name.clone(),
                first_seen: now,
                qualify: None,
                gpu: VecDeque::new(),
                last_foreground: None,
                front: (Duration::ZERO, Duration::ZERO),
                audible_at: None,
                demoted: false,
            });
        }
        self.note_foreground(obs);
        if obs.audio_sampled {
            for p in &obs.processes {
                if let Some(t) = self.tracked.get_mut(&p.pid) {
                    t.audible_at = (p.audio == Some(AudioState::Active)).then_some(now);
                }
            }
        }

        // Assess every process and advance its qualification timer.
        let mut poll = Poll {
            obs,
            index,
            assessments: HashMap::new(),
        };
        for p in &obs.processes {
            let a = self.assess(p, obs);
            if a.veto.is_some() || a.evidence.is_some() {
                poll.assessments.insert(p.pid, a);
            }
        }
        self.break_name_ties(&mut poll);
        let window = self.gpu_window();
        for p in &obs.processes {
            let Some(t) = self.tracked.get_mut(&p.pid) else {
                continue;
            };
            if let Some(g) = p.gpu {
                t.gpu.push_back((now, g));
            }
            while t
                .gpu
                .front()
                .is_some_and(|(at, _)| now.saturating_sub(*at) > window)
            {
                t.gpu.pop_front();
            }
            t.qualify = match (poll.evidence(p.pid), t.qualify) {
                (Some(e), Some((old, since))) if e.same_kind(old) => Some((e, since)),
                (Some(e), _) => Some((e, now)),
                (None, _) => None,
            };
        }

        let ready: Vec<(u32, Proof)> = obs
            .processes
            .iter()
            .filter_map(|p| {
                poll.evidence(p.pid)?;
                let t = self.tracked.get(&p.pid)?;
                let proof = self.readiness(p.pid, t, &poll).ok()?;
                Some((p.pid, proof))
            })
            .collect();

        self.update_active(&poll, &ready);
        if self.active.is_none() {
            self.reenter(&poll, &ready);
        }
        if self.active.is_none() {
            self.select(&poll, &ready);
        }
        self.update_audio(&poll);

        match &self.active {
            Some(a) => {
                if !matches!(&self.state, State::Game(g) if *g == a.game) {
                    self.state = State::Game(a.game.clone());
                }
            }
            None => self.state = State::Desktop,
        }
        self.last_poll = Some(now);
        let candidates = match report {
            Report::Candidates => Some(self.candidates(&poll)),
            Report::StateOnly => None,
        };
        (&self.state, candidates)
    }

    fn note_foreground(&mut self, obs: &Observation) {
        let Some(fg) = obs.foreground_pid else {
            return;
        };
        let now = obs.now;
        // A stalled detector must not credit a long gap to one window.
        let longest = self.interval.saturating_mul(2).max(Duration::from_secs(2));
        let step = self
            .last_poll
            .map_or(Duration::ZERO, |t| now.saturating_sub(t))
            .min(longest);
        if Some(fg) == self.active_pid() {
            self.front_epoch = now;
        }
        if let Some(t) = self.tracked.get_mut(&fg) {
            t.last_foreground = Some(now);
            if t.front.0 != self.front_epoch {
                t.front = (self.front_epoch, Duration::ZERO);
            }
            t.front.1 += step;
        }
    }

    fn family_of(p: &ProcessObs) -> String {
        if let Some(lib) = &p.library {
            return path_key(&lib.root);
        }
        if let Some(dir) = p.exe_path.as_deref().and_then(Path::parent) {
            return path_key(dir);
        }
        format!("name:{}", p.exe_name.to_lowercase())
    }

    /// Whether `pid` is `ancestor` or one of its descendants. Parents that
    /// appeared after the child are a reused pid, not the real parent.
    fn descends_from(&self, pid: u32, ancestor: u32, index: &HashMap<u32, &ProcessObs>) -> bool {
        let mut current = pid;
        for _ in 0..64 {
            if current == ancestor {
                return true;
            }
            let Some(p) = index.get(&current) else {
                return false;
            };
            let parent = p.parent_pid;
            if parent == 0 || parent == current || !self.parent_is_plausible(current, parent) {
                return false;
            }
            current = parent;
        }
        false
    }

    fn parent_is_plausible(&self, child: u32, parent: u32) -> bool {
        match (self.tracked.get(&child), self.tracked.get(&parent)) {
            (Some(c), Some(p)) => p.first_seen <= c.first_seen,
            _ => false,
        }
    }
}

mod audio;
mod report;
mod succession;
mod types;
mod verdict;

#[cfg(test)]
mod regressions;
#[cfg(test)]
mod tables;
#[cfg(test)]
mod tests;
