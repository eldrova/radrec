//! The pure decision function. It sees one [`Observation`] per poll and
//! keeps the little history it needs (when each process started to qualify,
//! recent GPU samples, foreground times). No Win32 calls happen here, so
//! every rule is unit-tested with hand-made observations.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{DetectorConfig, ListMatcher};
use crate::library::path_key;
use crate::rules;
use crate::{Game, State};

/// A library match needs its window for this long before it is the game.
/// Covers splash screens that exist for a moment before the real window.
pub const HOLD_STRONG: Duration = Duration::from_secs(2);
/// A behavioural candidate must cover the monitor for this long.
pub const HOLD_BEHAVIOUR: Duration = Duration::from_secs(4);
/// GPU samples older than this are forgotten.
pub const GPU_WINDOW: Duration = Duration::from_secs(5);
/// Fewest GPU samples (since the window started covering the monitor) needed
/// to judge a behavioural candidate.
pub const GPU_MIN_SAMPLES: usize = 3;
/// Mean 3D engine utilisation (percent) a behavioural candidate needs.
pub const GPU_3D_THRESHOLD: f32 = 5.0;
/// A behavioural candidate whose mean video-codec engine use is at least
/// this (percent) is decoding video, so it is treated as a video player.
pub const VIDEO_ENGINE_VETO: f32 = 1.0;
/// After the game exits, keep reporting it this long, so a launcher handing
/// over to the real game (or a game restarting itself) does not flap.
pub const EXIT_GRACE: Duration = Duration::from_secs(5);
/// A different game must be the foreground window this long, while the
/// current one is not, before the detector switches to it.
pub const SWITCH_HOLD: Duration = Duration::from_secs(10);
/// Smallest window that counts as a game's main window.
pub const MIN_WINDOW_WIDTH: i32 = 320;
pub const MIN_WINDOW_HEIGHT: i32 = 200;
/// For this long after a game is chosen, audio sessions are read every
/// poll so its audio process settles quickly; afterwards only with the
/// periodic process-list refresh.
pub const AUDIO_SETTLE: Duration = Duration::from_secs(30);

pub use types::{AudioState, Candidate, Evidence, LibraryHit, Veto, WindowObs};
pub(crate) use types::{GpuObs, Needs, Observation, ProcessObs, Report};

#[derive(Debug, Clone)]
struct Track {
    exe_name: String,
    first_seen: Duration,
    qualify: Option<(Evidence, Duration)>,
    gpu: VecDeque<(Duration, GpuObs)>,
    last_foreground: Option<Duration>,
}

#[derive(Debug, Clone)]
struct Active {
    pid: u32,
    exe_name: String,
    family: String,
    base_reason: String,
    audio_note: String,
    game: Game,
    lost_since: Option<Duration>,
    /// When this process became the game.
    since: Duration,
}

#[derive(Debug, Clone)]
struct Assessment {
    veto: Option<Veto>,
    evidence: Option<Evidence>,
    detail: String,
}

/// The stateful decision engine.
#[derive(Debug)]
pub(crate) struct Engine {
    always: ListMatcher,
    never: ListMatcher,
    tracked: HashMap<u32, Track>,
    active: Option<Active>,
    foreground: Option<(u32, Duration)>,
}

impl Engine {
    pub(crate) fn new(config: &DetectorConfig) -> Self {
        Self {
            always: ListMatcher::new(&config.always_game),
            never: ListMatcher::new(&config.never_game),
            tracked: HashMap::new(),
            active: None,
            foreground: None,
        }
    }

    pub(crate) fn set_config(&mut self, config: &DetectorConfig) {
        self.always = ListMatcher::new(&config.always_game);
        self.never = ListMatcher::new(&config.never_game);
    }

    /// Whether a full path for this process could change a list decision.
    pub(crate) fn lists_need_path(&self, exe_name: &str) -> bool {
        self.always.may_need_path(exe_name) || self.never.may_need_path(exe_name)
    }

    /// The current game's process id.
    pub(crate) fn active_pid(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.pid)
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
        for p in &obs.processes {
            let a = self.assess(p, obs);
            if a.veto.is_some() {
                continue;
            }
            // Audio (and the process tree) only for a candidate that may
            // become the game soon: strong evidence, or a covering window
            // whose GPU use so far passes the threshold. A fullscreen
            // non-game (video, slides) then costs only the GPU counters.
            let promising = match a.evidence {
                Some(Evidence::Behaviour) => self
                    .tracked
                    .get(&p.pid)
                    .and_then(|t| Self::gpu_mean(t, obs.now.saturating_sub(GPU_WINDOW)))
                    .is_some_and(|(three_d, video, _)| {
                        three_d >= GPU_3D_THRESHOLD && video < VIDEO_ENGINE_VETO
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
        let none = |veto| Assessment {
            veto,
            evidence: None,
            detail: String::new(),
        };
        if p.pid == obs.self_pid {
            return none(Some(Veto::SelfProcess));
        }
        let path = p.exe_path.as_deref();
        if let Some(entry) = self.never.find(&p.exe_name, path) {
            return none(Some(Veto::UserNever(entry.to_owned())));
        }
        if let Some(entry) = self.always.find(&p.exe_name, path) {
            return Assessment {
                veto: None,
                evidence: Some(Evidence::UserList),
                detail: format!("on your always-a-game list (\"{entry}\")"),
            };
        }
        // Without a window or an audio session nothing below can apply, so
        // skip the string work for the few hundred background processes.
        let foreground_exclusive = obs.exclusive_fullscreen && obs.foreground_pid == Some(p.pid);
        if p.window.is_none() && p.audio.is_none() && !foreground_exclusive {
            return none(None);
        }
        let name = p.exe_name.to_lowercase();
        if let Some(category) = rules::blocklisted(&name) {
            return none(Some(Veto::Builtin(category)));
        }
        if path.is_some_and(|p| rules::is_system_path(&path_key(p))) {
            return none(Some(Veto::System));
        }
        if let Some(marker) = rules::helper_marker(&name) {
            return none(Some(Veto::Helper(marker)));
        }
        let window = p.window.as_ref().filter(|w| !w.minimized);
        let main_window = window.is_some_and(|w| {
            w.covers_monitor || (w.width >= MIN_WINDOW_WIDTH && w.height >= MIN_WINDOW_HEIGHT)
        });
        if let Some(lib) = &p.library
            && main_window
        {
            return Assessment {
                veto: None,
                evidence: Some(Evidence::Library(lib.source)),
                detail: format!(
                    "{} library: \"{}\" ({})",
                    lib.source,
                    lib.name,
                    lib.root.display()
                ),
            };
        }
        if p.known_game && main_window {
            return Assessment {
                veto: None,
                evidence: Some(Evidence::KnownGame),
                detail: "Windows lists this executable as a game".into(),
            };
        }
        let covers = window.is_some_and(|w| w.covers_monitor)
            || (obs.exclusive_fullscreen && obs.foreground_pid == Some(p.pid));
        if covers {
            return Assessment {
                veto: None,
                evidence: Some(Evidence::Behaviour),
                detail: String::new(),
            };
        }
        none(None)
    }

    /// Mean (3D, video) GPU use over samples taken since `since`.
    fn gpu_mean(track: &Track, since: Duration) -> Option<(f32, f32, usize)> {
        let samples: Vec<_> = track.gpu.iter().filter(|(t, _)| *t >= since).collect();
        if samples.is_empty() {
            return None;
        }
        let n = samples.len();
        let (sum_3d, sum_video) = samples.iter().fold((0.0f32, 0.0f32), |(a, b), (_, g)| {
            (a + g.three_d, b + g.video)
        });
        #[expect(
            clippy::cast_precision_loss,
            reason = "sample counts are tiny (a few per GPU_WINDOW)"
        )]
        let count = n as f32;
        Some((sum_3d / count, sum_video / count, n))
    }

    /// `Ok(detail)` when the qualifying process has held long enough;
    /// `Err(why not yet)` otherwise.
    fn readiness(track: &Track, now: Duration) -> Result<String, String> {
        let Some((evidence, since)) = track.qualify else {
            return Err("not qualifying".into());
        };
        let held = now.saturating_sub(since);
        let hold = evidence.hold();
        if evidence == Evidence::Behaviour {
            let gpu_since = since.max(now.saturating_sub(GPU_WINDOW));
            let Some((mean_3d, mean_video, n)) = Self::gpu_mean(track, gpu_since) else {
                return Err(format!(
                    "covers monitor {:.0}/{:.0} s, no GPU samples yet",
                    held.as_secs_f32(),
                    hold.as_secs_f32()
                ));
            };
            if mean_video >= VIDEO_ENGINE_VETO {
                return Err(format!(
                    "decoding video ({mean_video:.1}% video engine), treated as a player"
                ));
            }
            if held < hold || n < GPU_MIN_SAMPLES {
                return Err(format!(
                    "covers monitor {:.0}/{:.0} s, 3D {mean_3d:.1}% over {n} sample(s)",
                    held.as_secs_f32(),
                    hold.as_secs_f32()
                ));
            }
            if mean_3d < GPU_3D_THRESHOLD {
                return Err(format!(
                    "covers monitor but 3D only {mean_3d:.1}% (< {GPU_3D_THRESHOLD}%)"
                ));
            }
            return Ok(format!(
                "window covers the monitor and averaged {mean_3d:.0}% 3D GPU over {n} samples"
            ));
        }
        if held < hold {
            return Err(format!(
                "waiting {:.0}/{:.0} s",
                held.as_secs_f32(),
                hold.as_secs_f32()
            ));
        }
        Ok(String::new())
    }

    /// Runs one poll's decision.
    pub(crate) fn step(
        &mut self,
        obs: &Observation,
        report: Report,
    ) -> (State, Option<Vec<Candidate>>) {
        let now = obs.now;
        let index: HashMap<u32, &ProcessObs> = obs.processes.iter().map(|p| (p.pid, p)).collect();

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
            });
        }
        if let Some(fg) = obs.foreground_pid {
            if let Some(t) = self.tracked.get_mut(&fg) {
                t.last_foreground = Some(now);
            }
            if self.foreground.is_none_or(|(pid, _)| pid != fg) {
                self.foreground = Some((fg, now));
            }
        } else {
            self.foreground = None;
        }

        // Assess every process and advance its qualification timer.
        let mut assessments: HashMap<u32, Assessment> = HashMap::with_capacity(index.len());
        for p in &obs.processes {
            let a = self.assess(p, obs);
            if let Some(t) = self.tracked.get_mut(&p.pid) {
                if let Some(g) = p.gpu {
                    t.gpu.push_back((now, g));
                }
                while t
                    .gpu
                    .front()
                    .is_some_and(|(at, _)| now.saturating_sub(*at) > GPU_WINDOW)
                {
                    t.gpu.pop_front();
                }
                t.qualify = match (a.evidence, t.qualify) {
                    (Some(e), Some((old, since))) if e.same_kind(old) => Some((e, since)),
                    (Some(e), _) => Some((e, now)),
                    (None, _) => None,
                };
            }
            assessments.insert(p.pid, a);
        }

        let ready: Vec<(u32, String)> = obs
            .processes
            .iter()
            .filter_map(|p| {
                let t = self.tracked.get(&p.pid)?;
                let a = assessments.get(&p.pid)?;
                a.evidence?;
                let extra = Self::readiness(t, now).ok()?;
                let detail = if extra.is_empty() {
                    a.detail.clone()
                } else {
                    extra
                };
                Some((p.pid, detail))
            })
            .collect();

        self.update_active(obs, &index, &assessments, &ready);
        if self.active.is_none() {
            self.select(&index, &assessments, &ready, now);
        }
        if let Some(pid) = self.active.as_ref().map(|a| a.pid)
            && index.contains_key(&pid)
        {
            let previous = self
                .active
                .as_ref()
                .map(|a| (a.game.audio_pid, a.audio_note.clone()));
            let (audio_pid, note) = if obs.audio_sampled {
                self.choose_audio(pid, &index, &assessments, previous.as_ref().map(|p| p.0))
            } else {
                previous.unwrap_or((pid, String::new()))
            };
            if let Some(active) = self.active.as_mut() {
                active.game.audio_pid = audio_pid;
                active.audio_note = note;
                active.game.reason =
                    format!("{}; audio: {}", active.base_reason, active.audio_note);
            }
        }

        let state = match &self.active {
            Some(a) => State::Game(a.game.clone()),
            None => State::Desktop,
        };
        let candidates = match report {
            Report::Candidates => Some(self.candidates(obs, &assessments)),
            Report::StateOnly => None,
        };
        (state, candidates)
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

    fn make_active(
        &self,
        p: &ProcessObs,
        evidence: Evidence,
        reason: String,
        now: Duration,
    ) -> Active {
        let name = p
            .library
            .as_ref()
            .map(|l| l.name.clone())
            .or_else(|| {
                p.window
                    .as_ref()
                    .map(|w| w.title.trim().to_owned())
                    .filter(|t| !t.is_empty())
            })
            .unwrap_or_else(|| {
                Path::new(&p.exe_name)
                    .file_stem()
                    .map_or_else(|| p.exe_name.clone(), |s| s.to_string_lossy().into_owned())
            });
        let exe_path = p
            .exe_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(&p.exe_name));
        tracing::info!(pid = p.pid, exe = %exe_path.display(), %reason, "game selected");
        Active {
            pid: p.pid,
            exe_name: p.exe_name.clone(),
            family: Self::family_of(p),
            base_reason: reason.clone(),
            audio_note: String::new(),
            game: Game {
                pid: p.pid,
                exe_path,
                name,
                audio_pid: p.pid,
                evidence,
                reason,
            },
            lost_since: None,
            since: now,
        }
    }

    fn evidence_of(&self, pid: u32, assessments: &HashMap<u32, Assessment>) -> Option<Evidence> {
        assessments.get(&pid).and_then(|a| a.evidence)
    }

    fn update_active(
        &mut self,
        obs: &Observation,
        index: &HashMap<u32, &ProcessObs>,
        assessments: &HashMap<u32, Assessment>,
        ready: &[(u32, String)],
    ) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let now = obs.now;
        let active_pid = active.pid;
        let alive = index
            .get(&active_pid)
            .is_some_and(|p| p.exe_name.eq_ignore_ascii_case(&active.exe_name));

        if alive {
            if let Some(Veto::UserNever(entry)) =
                assessments.get(&active_pid).and_then(|a| a.veto.clone())
            {
                tracing::info!(pid = active_pid, %entry, "active game is on the never list now");
                self.active = None;
                return;
            }
            if let Some(a) = self.active.as_mut() {
                a.lost_since = None;
            }
        } else {
            let lost = match self.active.as_mut() {
                Some(a) => *a.lost_since.get_or_insert(now),
                None => now,
            };
            // Hand over to another qualifying process of the same game. Strong
            // evidence needs no hold here; behaviour still has to be ready
            // (its GPU test), or a menu-only window would inherit the game.
            let family = self
                .active
                .as_ref()
                .map(|a| a.family.clone())
                .unwrap_or_default();
            let exited = self
                .active
                .as_ref()
                .map(|a| a.exe_name.clone())
                .unwrap_or_default();
            let heir = obs
                .processes
                .iter()
                .filter(|p| p.pid != active_pid && Self::family_of(p) == family)
                .filter_map(|p| self.evidence_of(p.pid, assessments).map(|e| (p, e)))
                .filter(|(p, e)| {
                    *e != Evidence::Behaviour || ready.iter().any(|(r, _)| *r == p.pid)
                })
                .min_by_key(|(p, e)| (e.rank(), p.pid));
            if let Some((p, e)) = heir {
                let detail = assessments
                    .get(&p.pid)
                    .map(|a| a.detail.clone())
                    .unwrap_or_default();
                let reason = format!(
                    "{}; took over from {exited} after it exited",
                    join_detail(e, &detail)
                );
                self.active = Some(self.make_active(p, e, reason, now));
            } else if !ready.is_empty() || now.saturating_sub(lost) >= EXIT_GRACE {
                // Another game is already running and ready: no reason to
                // wait out the grace period with a dead process.
                tracing::info!(pid = active_pid, "game exited");
                self.active = None;
            }
            return;
        }

        let Some(active) = self.active.as_ref() else {
            return;
        };
        let active_fg = self
            .tracked
            .get(&active_pid)
            .and_then(|t| t.last_foreground);
        let active_has_window = index
            .get(&active_pid)
            .and_then(|p| p.window.as_ref())
            .is_some_and(|w| w.width >= MIN_WINDOW_WIDTH && w.height >= MIN_WINDOW_HEIGHT);
        let fg = obs.foreground_pid;

        // Same game, better process: the launcher handed over to the game.
        for (pid, detail) in ready {
            if *pid == active_pid {
                continue;
            }
            let Some(p) = index.get(pid) else { continue };
            let related =
                Self::family_of(p) == active.family || self.descends_from(*pid, active_pid, index);
            if !related {
                continue;
            }
            let qualify_since = self
                .tracked
                .get(pid)
                .and_then(|t| t.qualify)
                .map(|(_, s)| s);
            let took_focus =
                fg == Some(*pid) && active_fg.is_none_or(|t| qualify_since.is_some_and(|s| t < s));
            let has_window = p.window.as_ref().is_some_and(|w| !w.minimized);
            if took_focus || (!active_has_window && has_window) {
                let Some(e) = self.evidence_of(*pid, assessments) else {
                    continue;
                };
                let reason = format!(
                    "{}; replaced {} of the same game",
                    join_detail(e, detail),
                    active.exe_name
                );
                self.active = Some(self.make_active(p, e, reason, now));
                return;
            }
        }

        // A different game held the foreground long enough.
        if let (Some(fg_pid), Some((tracked_fg, fg_since))) = (fg, self.foreground)
            && fg_pid == tracked_fg
            && fg_pid != active_pid
            && now.saturating_sub(fg_since) >= SWITCH_HOLD
            && active_fg.is_none_or(|t| t < fg_since)
            && let Some((_, detail)) = ready.iter().find(|(pid, _)| *pid == fg_pid)
            && let Some(p) = index.get(&fg_pid)
            && let Some(e) = self.evidence_of(fg_pid, assessments)
        {
            let reason = format!(
                "{}; you switched to it from {} for {} s",
                join_detail(e, detail),
                active.exe_name,
                SWITCH_HOLD.as_secs()
            );
            self.active = Some(self.make_active(p, e, reason, now));
        }
    }

    fn select(
        &mut self,
        index: &HashMap<u32, &ProcessObs>,
        assessments: &HashMap<u32, Assessment>,
        ready: &[(u32, String)],
        now: Duration,
    ) {
        let mut ranked: Vec<(u32, Evidence, &String)> = ready
            .iter()
            .filter_map(|(pid, d)| self.evidence_of(*pid, assessments).map(|e| (*pid, e, d)))
            .collect();
        if ranked.is_empty() {
            return;
        }
        let key = |pid: u32, e: Evidence| {
            let t = self.tracked.get(&pid);
            (
                std::cmp::Reverse(t.and_then(|t| t.last_foreground)),
                e.rank(),
                t.map(|t| t.first_seen),
                pid,
            )
        };
        ranked.sort_by_key(|(pid, e, _)| key(*pid, *e));
        let Some(&(pid, evidence, detail)) = ranked.first() else {
            return;
        };
        let Some(p) = index.get(&pid) else { return };
        let mut reason = join_detail(evidence, detail);
        if ranked.len() > 1 {
            let others: Vec<_> = ranked
                .iter()
                .skip(1)
                .filter_map(|(pid, _, _)| index.get(pid).map(|p| format!("{} ({pid})", p.exe_name)))
                .collect();
            let _ = write!(
                reason,
                "; chosen over {} because it was in the foreground most recently",
                others.join(", ")
            );
        }
        self.active = Some(self.make_active(p, evidence, reason, now));
    }
}

fn join_detail(evidence: Evidence, detail: &str) -> String {
    match (detail.is_empty(), evidence) {
        (false, _) => detail.to_owned(),
        (true, Evidence::Behaviour) => "window covers the monitor".to_owned(),
        (true, e) => e.to_string(),
    }
}

mod audio;
mod report;
mod types;

#[cfg(test)]
mod tests;
