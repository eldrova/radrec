//! Scenario tests for the decision engine. Each test drives the engine
//! through a sequence of polls one second apart. The helpers are shared
//! with `regressions.rs`.

use std::path::PathBuf;

use super::*;
use crate::library::Source;
use crate::rules::BlockCategory;

pub(super) const SELF: u32 = 1;
pub(super) const EXPLORER: u32 = 100;
pub(super) const STEAM: u32 = 200;

pub(super) fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

#[derive(Clone)]
pub(super) struct P(pub(super) ProcessObs);

pub(super) fn proc(pid: u32, parent: u32, path: &str) -> P {
    let exe_name = path.rsplit('\\').next().unwrap_or(path).to_owned();
    P(ProcessObs {
        pid,
        parent_pid: parent,
        exe_name: exe_name.into(),
        exe_path: Some(PathBuf::from(path)),
        window: None,
        gpu: None,
        library: None,
        known_game: false,
        audio: None,
    })
}

impl P {
    pub(super) fn window(mut self, title: &str, w: i32, h: i32) -> Self {
        self.0.window = Some(WindowObs {
            title: title.into(),
            width: w,
            height: h,
            covers_monitor: w >= 2560 && h >= 1440,
            minimized: false,
        });
        self
    }
    pub(super) fn fullscreen(self, title: &str) -> Self {
        self.window(title, 2560, 1440)
    }
    /// Fullscreen on the secondary monitor of the target machine
    /// (2048x1152): smaller than the primary, yet it covers its monitor.
    pub(super) fn fullscreen_on_second_monitor(mut self, title: &str) -> Self {
        self = self.window(title, 2048, 1152);
        if let Some(w) = self.0.window.as_mut() {
            w.covers_monitor = true;
        }
        self
    }
    /// What the sampler really reports for an iconic window: the 160x28
    /// rectangle Windows parks at -32000,-32000, not the restored size.
    pub(super) fn minimized(mut self) -> Self {
        if let Some(w) = self.0.window.as_mut() {
            w.minimized = true;
            w.covers_monitor = false;
            w.width = 160;
            w.height = 28;
        }
        self
    }
    pub(super) fn gpu(mut self, three_d: f32) -> Self {
        self.0.gpu = Some(GpuObs {
            three_d,
            video: 0.0,
        });
        self
    }
    pub(super) fn video(mut self, three_d: f32, video: f32) -> Self {
        self.0.gpu = Some(GpuObs { three_d, video });
        self
    }
    pub(super) fn lib(self, name: &str, root: &str) -> Self {
        self.lib_from(name, root, Source::Steam)
    }
    pub(super) fn lib_from(mut self, name: &str, root: &str, source: Source) -> Self {
        self.0.library = Some(LibraryHit {
            name: name.into(),
            source,
            root: PathBuf::from(root),
        });
        self
    }
    fn known(mut self) -> Self {
        self.0.known_game = true;
        self
    }
    pub(super) fn no_path(mut self) -> Self {
        self.0.exe_path = None;
        self
    }
    pub(super) fn audio(mut self, state: AudioState) -> Self {
        self.0.audio = Some(state);
        self
    }
}

pub(super) fn base() -> Vec<P> {
    vec![
        proc(EXPLORER, 4, "C:\\Windows\\explorer.exe").window("", 2560, 1440),
        proc(STEAM, EXPLORER, "C:\\Program Files (x86)\\Steam\\steam.exe")
            .window("Steam", 1200, 800),
    ]
}

pub(super) const CP_ROOT: &str = "C:\\Steam\\steamapps\\common\\Cyberpunk 2077";
pub(super) const CP_EXE: &str =
    "C:\\Steam\\steamapps\\common\\Cyberpunk 2077\\bin\\x64\\Cyberpunk2077.exe";
const CP_LAUNCHER: &str = "C:\\Steam\\steamapps\\common\\Cyberpunk 2077\\REDprelauncher.exe";

pub(super) struct Sim {
    pub(super) engine: Engine,
    t_ms: u64,
    step_ms: u64,
}

impl Sim {
    pub(super) fn new() -> Self {
        Self::with(DetectorConfig::default())
    }
    pub(super) fn with(config: DetectorConfig) -> Self {
        Self {
            engine: Engine::new(&config),
            t_ms: 0,
            step_ms: u64::try_from(config.clamped_interval().as_millis()).unwrap(),
        }
    }
    /// A detector polling every `ms` milliseconds. `period_ms` is the real
    /// distance between polls (the interval plus the poll's own run time).
    pub(super) fn with_interval(ms: u64, period_ms: u64) -> Self {
        let mut sim = Self::with(DetectorConfig {
            poll_interval: Duration::from_millis(ms),
            ..DetectorConfig::default()
        });
        sim.step_ms = period_ms;
        sim
    }
    pub(super) fn now(&self) -> Duration {
        Duration::from_millis(self.t_ms)
    }
    fn observation(&self, procs: &[P], fg: Option<u32>, shell: Shell) -> Observation {
        let mut all: Vec<ProcessObs> = base().into_iter().map(|p| p.0).collect();
        all.extend(procs.iter().map(|p| p.0.clone()));
        Observation {
            now: self.now(),
            processes: all,
            foreground_pid: fg,
            exclusive_fullscreen: shell == Shell::ExclusiveFullscreen,
            audio_sampled: true,
            self_pid: SELF,
        }
    }
    /// One poll with these processes and this foreground pid.
    pub(super) fn poll(&mut self, procs: &[P], fg: Option<u32>) -> State {
        self.poll_full(procs, fg, Shell::Normal)
    }
    pub(super) fn poll_full(&mut self, procs: &[P], fg: Option<u32>, shell: Shell) -> State {
        let obs = self.observation(procs, fg, shell);
        self.t_ms += self.step_ms;
        self.engine.step(&obs, Report::StateOnly).0.clone()
    }
    /// `n` identical polls; returns the last state.
    pub(super) fn run(&mut self, n: usize, procs: &[P], fg: Option<u32>) -> State {
        let mut state = State::Desktop;
        for _ in 0..n {
            state = self.poll(procs, fg);
        }
        state
    }
    pub(super) fn table(&mut self, procs: &[P], fg: Option<u32>) -> Vec<Candidate> {
        let obs = self.observation(procs, fg, Shell::Normal);
        self.t_ms += self.step_ms;
        self.engine.step(&obs, Report::Candidates).1.unwrap()
    }
    /// The verdict column of the candidate table for one process.
    pub(super) fn status(&mut self, procs: &[P], fg: Option<u32>, pid: u32) -> String {
        self.table(procs, fg)
            .into_iter()
            .find(|c| c.pid == pid)
            .map(|c| c.status)
            .unwrap()
    }
}

/// What `SHQueryUserNotificationState` reports in a simulated poll.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shell {
    Normal,
    ExclusiveFullscreen,
}

pub(super) fn game(state: &State) -> &Game {
    match state {
        State::Game(g) => Some(g),
        State::Desktop => None,
    }
    .expect("expected a game, got desktop")
}

pub(super) fn pid(state: &State) -> Option<u32> {
    match state {
        State::Game(g) => Some(g.pid),
        State::Desktop => None,
    }
}

pub(super) fn cyberpunk() -> P {
    proc(1000, STEAM, CP_EXE)
        .fullscreen("Cyberpunk 2077 (C) 2020 by CD Projekt RED")
        .lib("Cyberpunk 2077", CP_ROOT)
}

#[test]
fn idle_desktop_stays_desktop() {
    let mut sim = Sim::new();
    assert_eq!(sim.run(10, &[], Some(EXPLORER)), State::Desktop);
}

#[test]
fn library_game_enters_after_hold() {
    let mut sim = Sim::new();
    let procs = [cyberpunk()];
    // t=0 starts qualifying, t=1 held 1 s, t=2 held 2 s -> game.
    assert_eq!(sim.poll(&procs, Some(1000)), State::Desktop);
    assert_eq!(sim.poll(&procs, Some(1000)), State::Desktop);
    let s = sim.poll(&procs, Some(1000));
    let g = game(&s);
    assert_eq!(g.pid, 1000);
    assert_eq!(g.name, "Cyberpunk 2077");
    assert_eq!(g.evidence, Evidence::Library(Source::Steam));
    assert!(g.reason.contains("Steam library"), "{}", g.reason);
}

#[test]
fn library_game_in_a_window_needs_no_gpu() {
    let mut sim = Sim::new();
    let icy = proc(
        1100,
        STEAM,
        "C:\\Steam\\steamapps\\common\\icytower\\icytower13.exe",
    )
    .window("Icy Tower", 640, 480)
    .lib("Icy Tower", "C:\\Steam\\steamapps\\common\\icytower");
    assert_eq!(pid(&sim.run(3, &[icy], Some(EXPLORER))), Some(1100));
}

#[test]
fn library_process_without_a_window_is_not_a_game() {
    let mut sim = Sim::new();
    let bootstrap = proc(1000, STEAM, CP_EXE).lib("Cyberpunk 2077", CP_ROOT);
    let tiny = proc(
        1001,
        STEAM,
        "C:\\Steam\\steamapps\\common\\Cyberpunk 2077\\tool.exe",
    )
    .window("x", 200, 100)
    .lib("Cyberpunk 2077", CP_ROOT);
    assert_eq!(sim.run(10, &[bootstrap, tiny], None), State::Desktop);
}

#[test]
fn launcher_then_game() {
    let mut sim = Sim::new();
    // REDprelauncher is in the game folder but its name marks a launcher.
    let launcher = proc(900, STEAM, CP_LAUNCHER)
        .window("REDlauncher", 1280, 720)
        .lib("Cyberpunk 2077", CP_ROOT);
    assert_eq!(
        sim.run(5, std::slice::from_ref(&launcher), Some(900)),
        State::Desktop
    );
    // The launcher starts the game and stays open.
    let g = proc(1000, 900, CP_EXE)
        .fullscreen("Cyberpunk 2077")
        .lib("Cyberpunk 2077", CP_ROOT);
    let s = sim.run(3, &[launcher, g.clone()], Some(1000));
    assert_eq!(pid(&s), Some(1000));
    // The launcher exits; nothing changes.
    assert_eq!(pid(&sim.run(3, &[g], Some(1000))), Some(1000));
}

#[test]
fn unnamed_launcher_hands_over_to_game_in_same_folder() {
    let mut sim = Sim::new();
    // A launcher without a telltale name gets picked first...
    let launcher = proc(900, STEAM, "D:\\Lib\\steamapps\\common\\Game\\Game.exe")
        .window("Game", 1280, 720)
        .lib("Game", "D:\\Lib\\steamapps\\common\\Game");
    assert_eq!(
        pid(&sim.run(3, std::slice::from_ref(&launcher), Some(900))),
        Some(900)
    );
    // ...then the real game starts and takes the foreground.
    let real = proc(
        950,
        900,
        "D:\\Lib\\steamapps\\common\\Game\\Binaries\\Win64\\Game-Win64-Shipping.exe",
    )
    .fullscreen("Game")
    .lib("Game", "D:\\Lib\\steamapps\\common\\Game");
    let s = sim.run(3, &[launcher, real], Some(950));
    assert_eq!(pid(&s), Some(950));
    assert!(
        game(&s).reason.contains("replaced Game.exe"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn launcher_exits_then_game_appears_within_the_reentry_grace() {
    let mut sim = Sim::new();
    let launcher = proc(900, STEAM, "D:\\Lib\\steamapps\\common\\Game\\Game.exe")
        .window("Game", 1280, 720)
        .lib("Game", "D:\\Lib\\steamapps\\common\\Game");
    assert_eq!(pid(&sim.run(3, &[launcher], Some(900))), Some(900));
    // Launcher gone, game not up yet: nothing to capture, so desktop.
    assert_eq!(sim.run(2, &[], Some(EXPLORER)), State::Desktop);
    let real = proc(
        950,
        STEAM,
        "D:\\Lib\\steamapps\\common\\Game\\Game-Win64-Shipping.exe",
    )
    .fullscreen("Game")
    .lib("Game", "D:\\Lib\\steamapps\\common\\Game");
    let s = sim.poll(&[real], Some(950));
    assert_eq!(pid(&s), Some(950), "hand-over needs no hold");
    assert!(game(&s).reason.contains("took over"), "{}", game(&s).reason);
}

#[test]
fn exit_returns_to_desktop_at_once() {
    let mut sim = Sim::new();
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    // Review finding 3: the dead pid used to be reported for five seconds.
    assert_eq!(sim.poll(&[], Some(EXPLORER)), State::Desktop);
    assert_eq!(sim.run(40, &[], Some(EXPLORER)), State::Desktop);
}

#[test]
fn alt_tab_and_minimise_keep_the_game() {
    let mut sim = Sim::new();
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    let discord = proc(
        300,
        EXPLORER,
        "C:\\Users\\u\\AppData\\Local\\Discord\\app\\Discord.exe",
    )
    .window("Discord", 1600, 1000)
    .audio(AudioState::Active);
    // Alt-tab to Discord for a minute.
    assert_eq!(
        pid(&sim.run(60, &[cyberpunk(), discord.clone()], Some(300))),
        Some(1000)
    );
    // Minimised.
    assert_eq!(
        pid(&sim.run(60, &[cyberpunk().minimized(), discord], Some(300))),
        Some(1000)
    );
}

#[test]
fn behaviour_game_needs_coverage_and_gpu() {
    let mut sim = Sim::new();
    let g = |gpu| {
        proc(2000, EXPLORER, "E:\\Indie\\Game\\indie.exe")
            .fullscreen("Indie")
            .gpu(gpu)
    };
    // Polls at t=0..3: qualifying, too short.
    for _ in 0..4 {
        assert_eq!(sim.poll(&[g(40.0)], Some(2000)), State::Desktop);
    }
    let s = sim.poll(&[g(40.0)], Some(2000));
    assert_eq!(pid(&s), Some(2000));
    assert_eq!(game(&s).evidence, Evidence::Behaviour);
    assert_eq!(game(&s).name, "Indie");
    assert!(game(&s).reason.contains("3D GPU"), "{}", game(&s).reason);
}

#[test]
fn behaviour_low_gpu_fullscreen_is_not_a_game() {
    let mut sim = Sim::new();
    let viewer = proc(2100, EXPLORER, "E:\\Tools\\viewer.exe")
        .fullscreen("Slides")
        .gpu(0.5);
    assert_eq!(
        sim.run(30, std::slice::from_ref(&viewer), Some(2100)),
        State::Desktop
    );
    let table = sim.table(&[viewer], Some(2100));
    let row = table.iter().find(|c| c.pid == 2100).unwrap();
    assert!(row.status.contains("3D only"), "{}", row.status);
}

#[test]
fn behaviour_windowed_high_gpu_is_not_a_game() {
    let mut sim = Sim::new();
    let tool = proc(2200, EXPLORER, "E:\\Tools\\render.exe")
        .window("Render", 1600, 900)
        .gpu(90.0);
    assert_eq!(sim.run(30, &[tool], Some(2200)), State::Desktop);
}

#[test]
fn unknown_video_player_decoding_video_is_not_a_game() {
    let mut sim = Sim::new();
    let player = proc(2300, EXPLORER, "E:\\Apps\\FancyPlayer\\fancy.exe")
        .fullscreen("Fancy Player")
        .video(12.0, 6.0);
    assert_eq!(
        sim.run(30, std::slice::from_ref(&player), Some(2300)),
        State::Desktop
    );
    let row = sim
        .table(&[player], Some(2300))
        .into_iter()
        .find(|c| c.pid == 2300)
        .unwrap();
    assert!(row.status.contains("decoding video"), "{}", row.status);
}

#[test]
fn fullscreen_browser_and_blocklisted_player_are_vetoed() {
    let mut sim = Sim::new();
    let chrome = proc(
        2400,
        EXPLORER,
        "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    )
    .fullscreen("YouTube")
    .gpu(30.0)
    .audio(AudioState::Active);
    let vlc = proc(2500, EXPLORER, "C:\\Program Files\\VideoLAN\\VLC\\vlc.exe")
        .fullscreen("film")
        .gpu(30.0);
    assert_eq!(
        sim.run(30, &[chrome.clone(), vlc.clone()], Some(2400)),
        State::Desktop
    );
    let table = sim.table(&[chrome, vlc], Some(2400));
    for pid in [2400, 2500] {
        let row = table.iter().find(|c| c.pid == pid).unwrap();
        assert!(matches!(row.veto, Some(Veto::Builtin(_))), "{row:?}");
    }
}

#[test]
fn exclusive_fullscreen_counts_as_covering_for_the_foreground() {
    let mut sim = Sim::new();
    let g = proc(2600, EXPLORER, "E:\\Old\\old.exe")
        .window("Old", 1024, 768)
        .gpu(20.0);
    let mut last = State::Desktop;
    for _ in 0..6 {
        last = sim.poll_full(
            std::slice::from_ref(&g),
            Some(2600),
            Shell::ExclusiveFullscreen,
        );
    }
    assert_eq!(pid(&last), Some(2600));
}

#[test]
fn always_list_wins_immediately_even_without_window() {
    let cfg = DetectorConfig {
        always_game: vec!["chrome".into()],
        ..DetectorConfig::default()
    };
    let mut sim = Sim::with(cfg);
    let chrome = proc(
        2400,
        EXPLORER,
        "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    );
    let s = sim.poll(&[chrome], None);
    assert_eq!(pid(&s), Some(2400));
    assert_eq!(game(&s).evidence, Evidence::UserList);
    assert!(game(&s).reason.contains("always"), "{}", game(&s).reason);
}

#[test]
fn never_list_vetoes_library_game_and_drops_active_one() {
    let mut sim = Sim::new();
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    let cfg = DetectorConfig {
        never_game: vec![CP_EXE.to_lowercase().replace('\\', "/")],
        ..DetectorConfig::default()
    };
    sim.engine.set_config(&cfg);
    assert_eq!(sim.poll(&[cyberpunk()], Some(1000)), State::Desktop);
    assert_eq!(sim.run(10, &[cyberpunk()], Some(1000)), State::Desktop);
    // Removing it from the list brings it back after the hold.
    sim.engine.set_config(&DetectorConfig::default());
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
}

#[test]
fn never_list_beats_always_list() {
    let cfg = DetectorConfig {
        always_game: vec!["x.exe".into()],
        never_game: vec!["X".into()],
        ..DetectorConfig::default()
    };
    let mut sim = Sim::with(cfg);
    let x = proc(2700, EXPLORER, "E:\\x.exe").fullscreen("x").gpu(50.0);
    assert_eq!(sim.run(10, &[x], Some(2700)), State::Desktop);
}

/// The Windows known-games rule is dormant on the target machine: its
/// registry list holds no executable paths (58 entries, none with
/// `MatchedExeFullPath`), so `known_game` is never set by the sampler. This
/// only shows the rule still works if a later Windows build fills the list;
/// it says nothing about any game on this machine.
#[test]
fn dormant_known_games_rule_works_when_fed_by_hand() {
    let mut sim = Sim::new();
    let g = proc(2800, EXPLORER, "E:\\Somewhere\\thing.exe")
        .window("Thing", 1280, 720)
        .known();
    let s = sim.run(3, &[g], None);
    assert_eq!(game(&s).evidence, Evidence::KnownGame);
}

/// No decision about the installed games needs the known-games list: a
/// library game is found with `known_game` unset, and a windowed program
/// outside every library stays desktop without it.
#[test]
fn nothing_depends_on_the_known_games_list() {
    let mut sim = Sim::new();
    assert!(!cyberpunk().0.known_game);
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    let mut sim = Sim::new();
    let plain = proc(2800, EXPLORER, "E:\\Somewhere\\thing.exe").window("Thing", 1280, 720);
    assert_eq!(sim.run(10, &[plain], Some(2800)), State::Desktop);
}

#[test]
fn helpers_in_game_folders_are_never_picked() {
    let mut sim = Sim::new();
    let root = "D:\\Lib\\steamapps\\common\\Shooter";
    let helpers = [
        proc(
            3001,
            STEAM,
            &format!("{root}\\EasyAntiCheat\\EasyAntiCheat_EOS_Setup.exe"),
        )
        .window("EAC", 600, 400),
        proc(
            3002,
            STEAM,
            &format!("{root}\\Engine\\Binaries\\Win64\\CrashReportClient.exe"),
        )
        .window("Crash", 800, 600),
        proc(
            3003,
            STEAM,
            &format!("{root}\\launcher\\CefSharp.BrowserSubprocess.exe"),
        )
        .fullscreen("cef"),
        proc(3004, STEAM, &format!("{root}\\UnityCrashHandler64.exe")).window("x", 800, 600),
    ]
    .map(|p| p.lib("Shooter", root).gpu(30.0));
    assert_eq!(sim.run(10, &helpers, Some(3003)), State::Desktop);
}

#[test]
fn two_games_most_recent_foreground_wins() {
    let mut sim = Sim::new();
    let a = proc(4000, STEAM, "D:\\L\\steamapps\\common\\A\\a.exe")
        .window("A", 1920, 1080)
        .lib("A", "D:\\L\\steamapps\\common\\A");
    let b = proc(4100, STEAM, "D:\\L\\steamapps\\common\\B\\b.exe")
        .window("B", 1920, 1080)
        .lib("B", "D:\\L\\steamapps\\common\\B");
    // A was in the foreground once, then B; both qualify at the same time.
    sim.poll(&[a.clone(), b.clone()], Some(4000));
    sim.poll(&[a.clone(), b.clone()], Some(4100));
    let s = sim.poll(&[a, b], Some(EXPLORER));
    assert_eq!(pid(&s), Some(4100));
    assert!(
        game(&s).reason.contains("chosen over a.exe (4000)"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn two_games_never_foreground_is_deterministic() {
    let mut sim = Sim::new();
    let a = proc(4000, STEAM, "D:\\L\\steamapps\\common\\A\\a.exe")
        .window("A", 1920, 1080)
        .lib("A", "D:\\L\\steamapps\\common\\A");
    let b = proc(4100, STEAM, "D:\\L\\steamapps\\common\\B\\b.exe")
        .window("B", 1920, 1080)
        .lib("B", "D:\\L\\steamapps\\common\\B");
    assert_eq!(
        pid(&sim.run(3, &[b, a], None)),
        Some(4000),
        "lowest pid breaks the tie"
    );
}

#[test]
fn switching_games_needs_sustained_foreground() {
    let mut sim = Sim::new();
    let a = proc(4000, STEAM, "D:\\L\\steamapps\\common\\A\\a.exe")
        .window("A", 1920, 1080)
        .lib("A", "D:\\L\\steamapps\\common\\A");
    let b = proc(4100, STEAM, "D:\\L\\steamapps\\common\\B\\b.exe")
        .window("B", 1920, 1080)
        .lib("B", "D:\\L\\steamapps\\common\\B");
    assert_eq!(
        pid(&sim.run(3, std::slice::from_ref(&a), Some(4000))),
        Some(4000)
    );
    // B starts in the background: A stays.
    assert_eq!(
        pid(&sim.run(5, &[a.clone(), b.clone()], Some(4000))),
        Some(4000)
    );
    // A quick look at B does not switch.
    assert_eq!(
        pid(&sim.run(5, &[a.clone(), b.clone()], Some(4100))),
        Some(4000)
    );
    assert_eq!(
        pid(&sim.poll(&[a.clone(), b.clone()], Some(4000))),
        Some(4000)
    );
    // Staying in B does.
    let s = sim.run(11, &[a, b], Some(4100));
    assert_eq!(pid(&s), Some(4100));
    assert!(game(&s).reason.contains("switched"), "{}", game(&s).reason);
}

#[test]
fn exit_of_active_game_moves_to_other_running_game_at_once() {
    let mut sim = Sim::new();
    let a = proc(4000, STEAM, "D:\\L\\steamapps\\common\\A\\a.exe")
        .window("A", 1920, 1080)
        .lib("A", "D:\\L\\steamapps\\common\\A");
    let b = proc(4100, STEAM, "D:\\L\\steamapps\\common\\B\\b.exe")
        .window("B", 1920, 1080)
        .lib("B", "D:\\L\\steamapps\\common\\B");
    assert_eq!(
        pid(&sim.run(3, std::slice::from_ref(&a), Some(4000))),
        Some(4000)
    );
    assert_eq!(pid(&sim.run(5, &[a, b.clone()], Some(4000))), Some(4000));
    // A exits; B is already ready, so no grace period.
    assert_eq!(pid(&sim.poll(&[b], Some(4100))), Some(4100));
}

#[test]
fn audio_from_the_game_itself() {
    let mut sim = Sim::new();
    let s = sim.run(3, &[cyberpunk().audio(AudioState::Active)], Some(1000));
    assert_eq!(game(&s).audio_pid, 1000);
    assert!(
        game(&s).reason.contains("process tree renders"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn audio_from_a_child_uses_the_game_tree() {
    let mut sim = Sim::new();
    let child = proc(
        1010,
        1000,
        "C:\\Steam\\steamapps\\common\\Cyberpunk 2077\\bin\\x64\\audio.exe",
    )
    .audio(AudioState::Active);
    let s = sim.run(3, &[cyberpunk(), child], Some(1000));
    assert_eq!(game(&s).audio_pid, 1000);
}

#[test]
fn audio_from_a_sibling_uses_the_common_in_folder_parent() {
    let mut sim = Sim::new();
    let root = "D:\\L\\steamapps\\common\\Sib";
    let launcher = proc(5000, STEAM, &format!("{root}\\start.exe")).lib("Sib", root);
    let g = proc(5001, 5000, &format!("{root}\\bin\\sib.exe"))
        .fullscreen("Sib")
        .lib("Sib", root);
    let snd = proc(5002, 5000, &format!("{root}\\bin\\sibaudio.exe"))
        .lib("Sib", root)
        .audio(AudioState::Active);
    let s = sim.run(3, &[launcher, g, snd], Some(5001));
    assert_eq!(game(&s).pid, 5001);
    assert_eq!(game(&s).audio_pid, 5000);
    assert!(
        game(&s).reason.contains("common parent start.exe (5000)"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn audio_from_a_sibling_without_common_parent_uses_the_sibling() {
    let mut sim = Sim::new();
    let root = "D:\\L\\steamapps\\common\\Sib";
    // Both started by Steam, which is not part of the game.
    let g = proc(5001, STEAM, &format!("{root}\\sib.exe"))
        .fullscreen("Sib")
        .lib("Sib", root);
    let snd = proc(5002, STEAM, &format!("{root}\\sibaudio.exe"))
        .lib("Sib", root)
        .audio(AudioState::Active);
    let s = sim.run(3, &[g.clone(), snd.clone()], Some(5001));
    assert_eq!(game(&s).audio_pid, 5002);
    // Once the game plays itself, its own tree wins.
    let s = sim.poll(&[g.audio(AudioState::Active), snd], Some(5001));
    assert_eq!(game(&s).audio_pid, 5001);
    assert!(
        game(&s).reason.contains("process tree renders"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn audio_from_unrelated_program_in_the_same_plain_folder_is_ignored() {
    // Found on the target machine: other test tools living next to the
    // fake game in target\release\examples were picked as its audio.
    let mut sim = Sim::new();
    let dir = "D:\\Tools\\bin";
    let g = |gpu| {
        proc(8000, EXPLORER, &format!("{dir}\\game.exe"))
            .fullscreen("G")
            .gpu(gpu)
    };
    let other = proc(8100, 7000, &format!("{dir}\\tone_player.exe")).audio(AudioState::Active);
    let s = sim.run(6, &[g(40.0), other.clone()], Some(8000));
    assert_eq!(game(&s).audio_pid, 8000);
    let s = sim.poll(&[g(40.0).audio(AudioState::Inactive), other], Some(8000));
    assert_eq!(game(&s).audio_pid, 8000);
}

#[test]
fn audio_from_a_sibling_after_the_launcher_exited() {
    let mut sim = Sim::new();
    let dir = "E:\\Indie";
    // Launcher 9000 started both and exited; neither is a store game.
    let g = proc(9001, 9000, &format!("{dir}\\indie.exe"))
        .fullscreen("Indie")
        .gpu(40.0);
    let snd = proc(9002, 9000, &format!("{dir}\\indie_audio.exe")).audio(AudioState::Active);
    let s = sim.run(6, &[g, snd], Some(9001));
    assert_eq!(game(&s).audio_pid, 9002);
}

#[test]
fn audio_choice_follows_the_playing_sibling_but_does_not_flap() {
    let mut sim = Sim::new();
    let root = "D:\\L\\steamapps\\common\\Sib";
    let g = proc(5001, STEAM, &format!("{root}\\sib.exe"))
        .fullscreen("Sib")
        .lib("Sib", root);
    let a = |s| {
        proc(5002, STEAM, &format!("{root}\\a.exe"))
            .lib("Sib", root)
            .audio(s)
    };
    let b = |s| {
        proc(5003, STEAM, &format!("{root}\\b.exe"))
            .lib("Sib", root)
            .audio(s)
    };
    use AudioState::{Active, Inactive};
    // (a's session, b's session, expected audio pid)
    let steps = [
        (Active, Inactive, 5002),
        // Both play: the choice stays.
        (Active, Active, 5002),
        // Only b plays now: the sound is there, so the capture moves.
        (Inactive, Active, 5003),
        // Both play again: no move back.
        (Active, Active, 5003),
        // A pause: the widened choice is kept.
        (Inactive, Inactive, 5003),
    ];
    for (i, (sa, sb, expected)) in steps.into_iter().enumerate() {
        let s = sim.run(3, &[g.clone(), a(sa), b(sb)], Some(5001));
        assert_eq!(game(&s).audio_pid, expected, "step {i}");
    }
}

#[test]
fn low_gpu_window_in_the_same_folder_does_not_inherit_an_exited_game() {
    let mut sim = Sim::new();
    let dir = "E:\\Indie";
    let g = proc(2000, EXPLORER, &format!("{dir}\\indie.exe"))
        .fullscreen("Indie")
        .gpu(40.0);
    assert_eq!(pid(&sim.run(6, &[g], Some(2000))), Some(2000));
    let menu = proc(2001, EXPLORER, &format!("{dir}\\indie.exe"))
        .fullscreen("Menu")
        .gpu(0.5);
    let mut last = State::Desktop;
    for _ in 0..=REENTRY_GRACE.as_secs() {
        last = sim.poll(std::slice::from_ref(&menu), Some(2001));
        assert_eq!(last, State::Desktop);
    }
    assert_eq!(last, State::Desktop);
}

#[test]
fn unrelated_audio_is_ignored_and_missing_sample_keeps_choice() {
    let mut sim = Sim::new();
    let spotify = proc(
        600,
        EXPLORER,
        "C:\\Users\\u\\AppData\\Roaming\\Spotify\\Spotify.exe",
    )
    .audio(AudioState::Active);
    let s = sim.run(3, &[cyberpunk(), spotify], Some(1000));
    assert_eq!(game(&s).audio_pid, 1000);
    assert!(
        game(&s).reason.contains("no audio session yet"),
        "{}",
        game(&s).reason
    );
}

#[test]
fn pid_reuse_is_not_the_old_game() {
    let mut sim = Sim::new();
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    // pid 1000 now belongs to an unrelated program.
    let other = proc(1000, EXPLORER, "C:\\Tools\\other.exe");
    let mut last = State::Desktop;
    for _ in 0..=REENTRY_GRACE.as_secs() {
        last = sim.poll(std::slice::from_ref(&other), Some(EXPLORER));
        assert_eq!(last, State::Desktop);
    }
    assert_eq!(last, State::Desktop);
}

#[test]
fn self_and_system_processes_are_vetoed() {
    let mut sim = Sim::new();
    let me = proc(SELF, EXPLORER, "D:\\rc\\anything.exe")
        .fullscreen("me")
        .gpu(50.0);
    let sys = proc(7000, EXPLORER, "C:\\Windows\\System32\\thing.exe")
        .fullscreen("sys")
        .gpu(50.0);
    assert_eq!(sim.run(10, &[me, sys], Some(7000)), State::Desktop);
}

#[test]
fn needs_reports_gpu_only_for_unresolved_behaviour_candidates() {
    let sim = Sim::new();
    let obs = |procs: Vec<P>| Observation {
        now: Duration::ZERO,
        processes: procs.into_iter().map(|p| p.0).collect(),
        foreground_pid: None,
        exclusive_fullscreen: false,
        audio_sampled: false,
        self_pid: SELF,
    };
    assert_eq!(sim.engine.needs(&obs(base())), Needs::default());
    let mut with_game = base();
    with_game.push(proc(2000, EXPLORER, "E:\\g.exe").fullscreen("g"));
    // A covering window needs GPU samples; audio only once its GPU use looks
    // like a game's.
    assert_eq!(
        sim.engine.needs(&obs(with_game)),
        Needs {
            gpu: true,
            audio: false
        }
    );
    let mut with_library_game = base();
    with_library_game.push(cyberpunk());
    assert_eq!(
        sim.engine.needs(&obs(with_library_game)),
        Needs {
            gpu: false,
            audio: true
        }
    );
    let mut with_browser = base();
    with_browser.push(proc(2400, EXPLORER, "C:\\x\\chrome.exe").fullscreen("yt"));
    assert_eq!(sim.engine.needs(&obs(with_browser)), Needs::default());
}

#[test]
fn needs_audio_once_behaviour_candidate_looks_like_a_game() {
    let mut sim = Sim::new();
    let g = proc(2000, EXPLORER, "E:\\g.exe").fullscreen("g").gpu(40.0);
    sim.run(2, std::slice::from_ref(&g), Some(2000));
    let mut procs: Vec<ProcessObs> = base().into_iter().map(|p| p.0).collect();
    procs.push(g.0);
    let obs = Observation {
        now: sim.now(),
        processes: procs,
        foreground_pid: Some(2000),
        exclusive_fullscreen: false,
        audio_sampled: false,
        self_pid: SELF,
    };
    assert_eq!(
        sim.engine.needs(&obs),
        Needs {
            gpu: true,
            audio: true
        }
    );
}

#[test]
fn candidate_table_shows_signals() {
    let mut sim = Sim::new();
    sim.run(3, &[cyberpunk()], Some(1000));
    let table = sim.table(&[cyberpunk()], Some(1000));
    let first = &table[0];
    assert_eq!(first.status, "ACTIVE");
    assert!(first.library.is_some());
    assert!(first.covers_monitor && first.foreground);
    let steam = table.iter().find(|c| c.pid == STEAM).unwrap();
    assert!(matches!(
        steam.veto,
        Some(Veto::Builtin(BlockCategory::Launcher))
    ));
}
