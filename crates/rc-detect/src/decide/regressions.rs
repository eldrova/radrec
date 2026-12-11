//! Regression tests for the review of this crate: cases r1-r14 of the
//! reviewer's reproductions, each of which failed before the fix, and
//! further cases for the same rules. The tables are in `tables.rs`.

use super::tests::{CP_ROOT, EXPLORER, P, STEAM, Sim, base, cyberpunk, game, pid, proc, secs};
use super::*;
use crate::library::Source;

const BNET: u32 = 300;
const WOW_ROOT: &str = "C:\\Program Files (x86)\\World of Warcraft";
const DL_ROOT: &str = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Deadlock";
const ICY_ROOT: &str = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\icytower";
const COD_ROOT: &str = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Call of Duty HQ";

fn audio_pid(s: &State) -> Option<u32> {
    match s {
        State::Game(g) => Some(g.audio_pid),
        State::Desktop => None,
    }
}

fn bnet() -> P {
    proc(
        BNET,
        EXPLORER,
        "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe",
    )
    .window("Battle.net", 1200, 800)
    .audio(AudioState::Inactive)
}

fn wow() -> P {
    proc(1000, BNET, &format!("{WOW_ROOT}\\_forever_\\Wow.exe"))
        .fullscreen("World of Warcraft")
        .lib_from("World of Warcraft", WOW_ROOT, Source::BattleNet)
        .audio(AudioState::Active)
}

// ---------------------------------------------------------------- r1

/// R1: with a window in a store folder, none of the helpers installed on
/// the target machine may become the game, alone or after their game.
#[test]
fn r1_installed_helpers_with_a_window_are_never_the_game() {
    for (root, exe) in [
        (WOW_ROOT, "BlizzardError.exe"),
        (WOW_ROOT, "World of Warcraft Launcher.exe"),
        (DL_ROOT, "vconsole2.exe"),
        (COD_ROOT, "CODSecureAttestationWizard.exe"),
        (COD_ROOT, "bootstrapper.exe"),
        (COD_ROOT, "codCrashHandler.exe"),
        (CP_ROOT, "REDprelauncher.exe"),
        (CP_ROOT, "REDEngineErrorReporter.exe"),
        (CP_ROOT, "CrashReporter.exe"),
    ] {
        let mut sim = Sim::new();
        let helper = proc(1100, STEAM, &format!("{root}\\{exe}"))
            .window(exe, 800, 600)
            .lib("Game", root);
        assert_eq!(sim.run(10, &[helper], Some(1100)), State::Desktop, "{exe}");
    }
}

/// R1 / finding 6: a game whose name contains a helper word is the game
/// when nothing plainly named of its install competes.
#[test]
fn r1_games_named_like_helpers_are_detected() {
    for exe in [
        "Vanguard.exe",
        "CrashBandicootNSaneTrilogy.exe",
        "Crashlands.exe",
        "Observer.exe",
    ] {
        let mut sim = Sim::new();
        let root = "D:\\Lib\\steamapps\\common\\Thing";
        let g = proc(1100, STEAM, &format!("{root}\\{exe}"))
            .fullscreen(exe)
            .lib("Thing", root);
        assert_eq!(pid(&sim.run(3, &[g], Some(1100))), Some(1100), "{exe}");
    }
}

/// Finding 6: the ambiguous word is a tie-breaker inside one install.
#[test]
fn ambiguous_helper_name_loses_only_against_a_plain_name() {
    let root = "D:\\Lib\\steamapps\\common\\Thing";
    let plain = |pid: u32| {
        proc(pid, STEAM, &format!("{root}\\Thing.exe"))
            .fullscreen("Thing")
            .lib("Thing", root)
    };
    let marked = |pid: u32, exe: &str| {
        proc(pid, STEAM, &format!("{root}\\{exe}"))
            .window(exe, 800, 600)
            .lib("Thing", root)
    };

    // Beside a plain candidate, even when the marked one is in front.
    let mut sim = Sim::new();
    let procs = [marked(1200, "ThingCrash.exe"), plain(1100)];
    assert_eq!(pid(&sim.run(3, &procs, Some(1200))), Some(1100));
    let status = sim.status(&procs, Some(1200), 1200);
    assert_eq!(status, "vetoed: helper name (\"crash\")");

    // After the plain game exited, the marked one does not follow it.
    let mut sim = Sim::new();
    assert_eq!(pid(&sim.run(3, &[plain(1100)], Some(1100))), Some(1100));
    let late = [marked(1200, "ThingServer.exe")];
    assert_eq!(sim.run(60, &late, Some(1200)), State::Desktop);

    // Alone it is picked, and a plain executable that shows up replaces it
    // at once (the name says which of the two is the game).
    let mut sim = Sim::new();
    let editor = marked(1200, "ThingEditor.exe");
    assert_eq!(
        pid(&sim.run(3, std::slice::from_ref(&editor), Some(1200))),
        Some(1200)
    );
    let s = sim.run(3, &[editor, plain(1100)], Some(1200));
    assert_eq!(pid(&s), Some(1100));
    assert!(game(&s).reason.contains("replaced ThingEditor.exe"));

    // The user's always-list overrules the name.
    let mut sim = Sim::with(DetectorConfig {
        always_game: vec!["ThingCrash".into()],
        ..DetectorConfig::default()
    });
    let procs = [marked(1200, "ThingCrash.exe")];
    assert_eq!(pid(&sim.poll(&procs, None)), Some(1200));
}

// ---------------------------------------------------------------- r2-r4

/// R2: World of Warcraft crashes and Blizzard's crash dialog appears. The
/// dialog used to become the game with its own (silent) audio target and
/// keep it for as long as it stayed open.
#[test]
fn r2_wow_crash_dialog_does_not_become_the_game() {
    let mut sim = Sim::new();
    let err = proc(
        1100,
        1000,
        &format!("{WOW_ROOT}\\_forever_\\BlizzardError.exe"),
    )
    .window("Blizzard Error", 600, 420)
    .lib_from("World of Warcraft", WOW_ROOT, Source::BattleNet);
    assert_eq!(pid(&sim.run(5, &[bnet(), wow()], Some(1000))), Some(1000));
    // Wow.exe exits in the poll the dialog appears.
    assert_eq!(sim.poll(&[bnet(), err.clone()], Some(1100)), State::Desktop);
    // The user ignores the dialog for ten minutes.
    for _ in 0..600 {
        assert_eq!(
            sim.poll(&[bnet(), err.clone()], Some(EXPLORER)),
            State::Desktop
        );
    }
}

/// R2, without the help of a telltale name: a window of the install that
/// stood ready beside the game does not inherit it.
#[test]
fn r2_unnamed_window_beside_the_game_does_not_inherit() {
    let mut sim = Sim::new();
    let dialog = proc(1100, 1000, &format!("{WOW_ROOT}\\_forever_\\WowDialog.exe"))
        .window("Something went wrong", 600, 420)
        .lib_from("World of Warcraft", WOW_ROOT, Source::BattleNet);
    assert_eq!(pid(&sim.run(5, &[bnet(), wow()], Some(1000))), Some(1000));
    // The dialog is up while the (frozen) game still runs.
    assert_eq!(
        pid(&sim.run(5, &[bnet(), wow(), dialog.clone()], Some(1000))),
        Some(1000)
    );
    for _ in 0..120 {
        assert_eq!(
            sim.poll(&[bnet(), dialog.clone()], Some(1100)),
            State::Desktop
        );
    }
    let status = sim.status(&[bnet(), dialog], Some(1100), 1100);
    assert!(status.starts_with("demoted"), "{status}");
}

/// R3: a second windowed program of the same install took the game over
/// when the game was minimised (the iconic 160x28 rectangle read as "no
/// window"), and inherited it when the game exited. Run once with the
/// real tool name (now a helper name) and once with a name that says
/// nothing, so the rule itself is tested.
#[test]
fn r3_minimised_game_keeps_the_state_and_the_tool_never_inherits() {
    for tool_exe in ["vconsole2.exe", "modkit.exe"] {
        let mut sim = Sim::new();
        let g = proc(
            2000,
            STEAM,
            &format!("{DL_ROOT}\\game\\bin\\win64\\deadlock.exe"),
        )
        .fullscreen("Deadlock")
        .lib("Deadlock", DL_ROOT)
        .audio(AudioState::Active);
        let tool = proc(
            2100,
            STEAM,
            &format!("{DL_ROOT}\\game\\bin\\win64\\{tool_exe}"),
        )
        .window("Tool", 1000, 700)
        .lib("Deadlock", DL_ROOT);
        // Game in front, tool open behind it.
        assert_eq!(
            pid(&sim.run(10, &[g.clone(), tool.clone()], Some(2000))),
            Some(2000),
            "{tool_exe}"
        );
        // Alt-tab to the desktop: the game is minimised.
        let s = sim.run(30, &[g.clone().minimized(), tool.clone()], Some(EXPLORER));
        assert_eq!((pid(&s), audio_pid(&s)), (Some(2000), Some(2000)));
        // The user works in the tool for a while: the game still plays
        // sound, so it stays the game.
        let s = sim.run(30, &[g.clone().minimized(), tool.clone()], Some(2100));
        assert_eq!((pid(&s), audio_pid(&s)), (Some(2000), Some(2000)));
        // Back in the game, then it exits and the tool stays open.
        assert_eq!(
            pid(&sim.run(15, &[g, tool.clone()], Some(2000))),
            Some(2000)
        );
        for fg in [EXPLORER, 2100] {
            for _ in 0..60 {
                assert_eq!(
                    sim.poll(std::slice::from_ref(&tool), Some(fg)),
                    State::Desktop,
                    "{tool_exe}"
                );
            }
        }
    }
}

/// R4: an in-folder launcher without a telltale name is picked first,
/// hands over to the game, stays open, and used to inherit the game again
/// after it exited, for as long as the launcher ran.
#[test]
fn r4_lingering_unnamed_launcher_does_not_get_the_game_back() {
    let mut sim = Sim::new();
    let root = "D:\\Gaming\\Steam Games\\steamapps\\common\\Civ";
    let launcher = proc(900, STEAM, &format!("{root}\\LaunchPad\\LaunchPad.exe"))
        .window("Civ", 1280, 720)
        .lib("Civ", root);
    let g = proc(
        950,
        900,
        &format!("{root}\\Base\\Binaries\\Win64\\Civ_DX12.exe"),
    )
    .fullscreen("Civ")
    .lib("Civ", root)
    .audio(AudioState::Active);
    assert_eq!(
        pid(&sim.run(4, std::slice::from_ref(&launcher), Some(900))),
        Some(900)
    );
    let s = sim.run(20, &[launcher.clone(), g], Some(950));
    assert_eq!((pid(&s), audio_pid(&s)), (Some(950), Some(950)));
    // The game exits; the launcher window is still open.
    for fg in [EXPLORER, 900] {
        for _ in 0..150 {
            assert_eq!(
                sim.poll(std::slice::from_ref(&launcher), Some(fg)),
                State::Desktop
            );
        }
    }
    // Pressing "Play" again: the new game process is the game at once.
    let again = proc(
        960,
        900,
        &format!("{root}\\Base\\Binaries\\Win64\\Civ_DX12.exe"),
    )
    .fullscreen("Civ")
    .lib("Civ", root);
    assert_eq!(pid(&sim.run(3, &[launcher, again], Some(960))), Some(960));
}

// ---------------------------------------------------------------- finding 1 tables

/// Who may follow a game that exited. `beside` polls with the second
/// process next to the running game, then the game is gone.
#[test]
fn heirs_after_exit() {
    struct Case {
        name: &'static str,
        /// Polls the second window exists next to the game (0: it appears
        /// in the poll the game is gone).
        beside: usize,
        /// Foreground while both run.
        front: u32,
        /// Polls after the exit until the second process is the game
        /// (`None`: never).
        game_after: Option<usize>,
    }
    let root = "D:\\Lib\\steamapps\\common\\Pair";
    let first = proc(900, STEAM, &format!("{root}\\First.exe"))
        .window("First", 1280, 720)
        .lib("Pair", root);
    let second = proc(950, STEAM, &format!("{root}\\Second.exe"))
        .fullscreen("Second")
        .lib("Pair", root);
    for case in [
        Case {
            name: "new process after the exit: no hold",
            beside: 0,
            front: 900,
            game_after: Some(1),
        },
        Case {
            name: "window appeared a moment before the exit: usual hold",
            beside: 1,
            front: 900,
            game_after: Some(2),
        },
        Case {
            name: "stood ready beside the game, game in front: never",
            beside: 6,
            front: 900,
            game_after: None,
        },
        Case {
            name: "stood ready beside the game, nothing in front: never",
            beside: 6,
            front: EXPLORER,
            game_after: None,
        },
    ] {
        let mut sim = Sim::new();
        assert_eq!(
            pid(&sim.run(4, std::slice::from_ref(&first), Some(900))),
            Some(900)
        );
        let both = [first.clone(), second.clone()];
        assert_eq!(
            pid(&sim.run(case.beside, &both, Some(case.front))).unwrap_or(900),
            900,
            "{}",
            case.name
        );
        let mut became = None;
        for i in 1..=40 {
            if pid(&sim.poll(std::slice::from_ref(&second), Some(950))) == Some(950) {
                became = Some(i);
                break;
            }
        }
        assert_eq!(became, case.game_after, "{}", case.name);
    }
}

/// The launcher exits while the user is already in the game's window (the
/// hand-over was still waiting for the game's hold): the game follows at
/// once instead of being treated as a leftover.
#[test]
fn game_in_front_succeeds_the_launcher_that_exits() {
    let mut sim = Sim::new();
    let root = "D:\\Lib\\steamapps\\common\\Pair";
    let launcher = proc(900, STEAM, &format!("{root}\\Start.exe"))
        .window("Start", 1280, 720)
        .lib("Pair", root);
    let g = proc(950, STEAM, &format!("{root}\\Pair.exe"))
        .fullscreen("Pair")
        .lib("Pair", root);
    assert_eq!(
        pid(&sim.run(4, std::slice::from_ref(&launcher), Some(900))),
        Some(900)
    );
    assert_eq!(pid(&sim.poll(&[launcher, g.clone()], Some(950))), Some(900));
    let s = sim.poll(&[g], Some(950));
    assert_eq!(pid(&s), Some(950));
    assert!(game(&s).reason.contains("took over from Start.exe"));
}

/// A demoted process has no store credit left, but it can still prove
/// itself like an unknown program (covering the monitor with real GPU use).
#[test]
fn demoted_process_can_come_back_through_the_behaviour_rule() {
    let mut sim = Sim::new();
    let root = "D:\\Lib\\steamapps\\common\\Pair";
    let first = proc(900, STEAM, &format!("{root}\\First.exe"))
        .window("First", 1280, 720)
        .lib("Pair", root);
    let second = |gpu: f32| {
        proc(950, STEAM, &format!("{root}\\Second.exe"))
            .fullscreen("Second")
            .lib("Pair", root)
            .gpu(gpu)
    };
    assert_eq!(
        pid(&sim.run(4, std::slice::from_ref(&first), Some(900))),
        Some(900)
    );
    sim.run(6, &[first, second(0.0)], Some(900));
    assert_eq!(sim.run(20, &[second(0.0)], Some(950)), State::Desktop);
    let s = sim.run(6, &[second(40.0)], Some(950));
    assert_eq!(game(&s).evidence, Evidence::Behaviour);
}

// ---------------------------------------------------------------- r5, r13

/// R5: the launcher kept the focus for one poll after the game's window
/// appeared; the hand-over was then missed and only the ten-second switch
/// rule rescued it.
#[test]
fn r5_handover_survives_the_launcher_keeping_focus_for_a_moment() {
    let mut sim = Sim::new();
    let root = "D:\\Gaming\\Steam Games\\steamapps\\common\\G";
    let launcher = proc(900, STEAM, &format!("{root}\\Play.exe"))
        .window("G", 1280, 720)
        .lib("G", root);
    // Started by Steam on the launcher's request: not the launcher's child.
    let g = proc(950, STEAM, &format!("{root}\\bin\\G.exe"))
        .fullscreen("G")
        .lib("G", root)
        .audio(AudioState::Active);
    sim.run(4, std::slice::from_ref(&launcher), Some(900));
    let both = [launcher, g];
    let start = sim.now();
    sim.poll(&both, Some(900));
    let mut switched = None;
    for _ in 0..30 {
        let at = sim.now();
        if pid(&sim.poll(&both, Some(950))) == Some(950) {
            switched = Some(at - start);
            break;
        }
    }
    assert_eq!(switched, Some(HOLD_STRONG));
}

/// R13: a library game left open in the background owned the state, and
/// the game actually played never got it because a one-poll focus blip
/// every few seconds restarted the ten seconds.
#[test]
fn r13_played_game_takes_over_from_a_background_game_despite_focus_blips() {
    let mut sim = Sim::new();
    let icy = proc(1100, STEAM, &format!("{ICY_ROOT}\\icytower.exe"))
        .window("Icy Tower", 640, 480)
        .lib("Icy Tower", ICY_ROOT);
    let cp = cyberpunk().audio(AudioState::Active);
    sim.run(5, std::slice::from_ref(&icy), Some(1100));
    let both = [icy, cp];
    let start = sim.now();
    let mut switched = None;
    for i in 0..120u32 {
        let fg = if i % 8 == 7 { EXPLORER } else { 1000 };
        let at = sim.now();
        if pid(&sim.poll(&both, Some(fg))) == Some(1000) {
            switched = Some(at - start);
            break;
        }
    }
    // Ten seconds in front in total, one of them lost to the blip.
    assert_eq!(switched, Some(secs(10)));
    // Coming back to the background game resets the count.
    let mut sim = Sim::new();
    sim.run(5, std::slice::from_ref(&both[0]), Some(1100));
    for _ in 0..10 {
        sim.run(8, &both, Some(1000));
        assert_eq!(pid(&sim.run(1, &both, Some(1100))), Some(1100));
    }
}

// ---------------------------------------------------------------- r6

/// R6: at poll intervals above about 2.5 s three GPU samples never fit the
/// five-second window, so the behavioural rule could not fire at all.
#[test]
fn r6_behaviour_rule_works_at_every_poll_interval() {
    // (configured interval, real period: the interval plus the poll's run time)
    for (interval, period) in [
        (250, 255),
        (1000, 1000),
        (2000, 2000),
        (2500, 2505),
        (3000, 3010),
        (5000, 5005),
        // Longer than the config accepts: clamped to five seconds.
        (60_000, 5005),
    ] {
        let mut sim = Sim::with_interval(interval, period);
        let g = proc(2000, EXPLORER, "E:\\Indie\\Game\\indie.exe")
            .fullscreen("Indie")
            .gpu(60.0);
        let mut polls = None;
        for i in 1..=60 {
            if pid(&sim.poll(std::slice::from_ref(&g), Some(2000))) == Some(2000) {
                polls = Some(i);
                break;
            }
        }
        // The hold, and never fewer than three samples.
        let hold_polls =
            usize::try_from(HOLD_BEHAVIOUR.as_millis().div_ceil(u128::from(period))).unwrap() + 1;
        assert_eq!(
            polls,
            Some(hold_polls.max(GPU_MIN_SAMPLES)),
            "interval {interval} ms"
        );
    }
}

#[test]
fn gpu_window_scales_with_the_interval() {
    for (interval_ms, window_ms) in [
        (250, 5000),
        (1000, 5000),
        (1600, 5000),
        (2000, 6000),
        (2500, 7500),
        (5000, 15_000),
    ] {
        assert_eq!(
            gpu_window(Duration::from_millis(interval_ms)),
            Duration::from_millis(window_ms)
        );
    }
}

// ---------------------------------------------------------------- r7

/// R7 / finding 3: Call of Duty restarts itself through its bootstrapper.
/// The dead process used to be reported for five seconds; the state is
/// desktop at once now, and the new process is the game in its first poll.
#[test]
fn r7_restart_reports_desktop_at_once_and_reconnects_without_hold() {
    // (seconds the bootstrapper runs, polls until the new cod.exe is the game)
    for (gap, polls_to_game) in [(1, 1), (12, 1), (29, 1), (45, 3)] {
        let mut sim = Sim::new();
        let cod = |p: u32| {
            proc(p, STEAM, &format!("{COD_ROOT}\\cod.exe"))
                .fullscreen("Call of Duty")
                .lib("Call of Duty", COD_ROOT)
                .audio(AudioState::Active)
        };
        let boot = proc(1001, STEAM, &format!("{COD_ROOT}\\bootstrapper.exe"))
            .window("Call of Duty", 800, 450)
            .lib("Call of Duty", COD_ROOT);
        assert_eq!(pid(&sim.run(5, &[cod(1000)], Some(1000))), Some(1000));
        for _ in 0..gap {
            assert_eq!(
                sim.poll(std::slice::from_ref(&boot), Some(1001)),
                State::Desktop,
                "gap {gap}"
            );
        }
        let mut polls = 0;
        let s = loop {
            polls += 1;
            let s = sim.poll(&[cod(1002)], Some(1002));
            if s != State::Desktop || polls > 10 {
                break s;
            }
        };
        assert_eq!((pid(&s), polls), (Some(1002), polls_to_game), "gap {gap}");
        assert_eq!(
            game(&s).reason.contains("took over from cod.exe"),
            polls_to_game == 1,
            "{}",
            game(&s).reason
        );
    }
}

// ---------------------------------------------------------------- r8 and audio

/// R8 / finding 5: an in-folder launcher that is the game's parent became
/// the capture root because another child of it had an (idle) audio
/// session, and stayed the root even when the game played itself.
#[test]
fn r8_audio_target_is_not_widened_to_the_launcher_by_an_idle_session() {
    let mut sim = Sim::new();
    let pre =
        proc(900, STEAM, &format!("{CP_ROOT}\\REDprelauncher.exe")).lib("Cyberpunk 2077", CP_ROOT);
    // REDlauncher itself is installed outside the game folder.
    let red = proc(
        920,
        900,
        "C:\\Program Files (x86)\\GOG Galaxy\\REDlauncher\\REDlauncher.exe",
    )
    .window("REDlauncher", 1280, 720)
    .audio(AudioState::Inactive);
    let g = proc(
        1000,
        900,
        &format!("{CP_ROOT}\\bin\\x64\\Cyberpunk2077.exe"),
    )
    .fullscreen("Cyberpunk 2077")
    .lib("Cyberpunk 2077", CP_ROOT);
    // No game session yet.
    let s = sim.run(4, &[pre.clone(), red.clone(), g.clone()], Some(1000));
    assert_eq!((pid(&s), audio_pid(&s)), (Some(1000), Some(1000)));
    // The game opens its session.
    let playing = g.audio(AudioState::Active);
    let s = sim.run(3, &[pre, red, playing.clone()], Some(1000));
    assert_eq!(audio_pid(&s), Some(1000));
    // The launchers exit.
    assert_eq!(audio_pid(&sim.run(3, &[playing], Some(1000))), Some(1000));
}

/// Finding 5 as a table: the game `G` (5001) under the in-folder launcher
/// `L` (5000) with a sibling `S` (5002), and `X` (5003), another process of
/// the install started by Steam. Each row is one step of one session, so
/// the previous choice carries over.
#[test]
fn audio_target_table() {
    use AudioState::{Active, Inactive};
    type Session = Option<AudioState>;
    let root = "D:\\L\\steamapps\\common\\Sib";
    let procs = |game: Session, launcher: Session, sibling: Session, other: Session| {
        let with = |p: P, s: Session| match s {
            Some(s) => p.audio(s),
            None => p,
        };
        vec![
            with(
                proc(5000, STEAM, &format!("{root}\\Launcher.exe")).lib("Sib", root),
                launcher,
            ),
            with(
                proc(5001, 5000, &format!("{root}\\bin\\sib.exe"))
                    .fullscreen("Sib")
                    .lib("Sib", root),
                game,
            ),
            with(
                proc(5002, 5000, &format!("{root}\\bin\\sibaudio.exe")).lib("Sib", root),
                sibling,
            ),
            with(
                proc(5003, STEAM, &format!("{root}\\extra.exe")).lib("Sib", root),
                other,
            ),
        ]
    };
    // (game, launcher, sibling, other) -> audio pid, what the row shows
    let rows: [(Session, Session, Session, Session, u32, &str); 12] = [
        (None, None, None, None, 5001, "nothing has a session"),
        (
            None,
            Some(Inactive),
            Some(Inactive),
            Some(Inactive),
            5001,
            "idle sessions never widen",
        ),
        (Some(Inactive), None, None, None, 5001, "own idle session"),
        (
            Some(Active),
            Some(Active),
            Some(Active),
            Some(Active),
            5001,
            "game plays: always the game",
        ),
        (
            Some(Inactive),
            None,
            Some(Active),
            None,
            5000,
            "playing sibling beats the game's idle session",
        ),
        (
            Some(Inactive),
            None,
            Some(Inactive),
            None,
            5000,
            "sibling pauses: choice kept",
        ),
        (
            Some(Active),
            Some(Active),
            Some(Active),
            None,
            5001,
            "game plays again: back to the game",
        ),
        (
            None,
            Some(Active),
            None,
            None,
            5000,
            "launcher plays while the game is silent",
        ),
        (
            Some(Active),
            Some(Active),
            None,
            None,
            5001,
            "never the launcher while the game plays",
        ),
        (
            None,
            None,
            None,
            Some(Active),
            5003,
            "related process without a common parent",
        ),
        (
            None,
            None,
            Some(Active),
            Some(Active),
            5003,
            "kept while it still plays",
        ),
        (
            None,
            None,
            Some(Active),
            Some(Inactive),
            5000,
            "moves when only the sibling plays",
        ),
    ];
    let mut sim = Sim::new();
    sim.run(3, &procs(None, None, None, None), Some(5001));
    for (game_s, launcher, sibling, other, expected, what) in rows {
        let s = sim.poll(&procs(game_s, launcher, sibling, other), Some(5001));
        assert_eq!(
            (pid(&s), audio_pid(&s)),
            (Some(5001), Some(expected)),
            "{what}: {}",
            game(&s).reason
        );
    }
}

/// Between audio samples the choice is kept, unless the captured process
/// is gone.
#[test]
fn audio_choice_between_samples() {
    let mut sim = Sim::new();
    let root = "D:\\L\\steamapps\\common\\Sib";
    let g = proc(5001, STEAM, &format!("{root}\\sib.exe"))
        .fullscreen("Sib")
        .lib("Sib", root);
    let snd = proc(5002, STEAM, &format!("{root}\\sibaudio.exe"))
        .lib("Sib", root)
        .audio(AudioState::Active);
    let s = sim.run(3, &[g.clone(), snd], Some(5001));
    assert_eq!(audio_pid(&s), Some(5002));
    let unsampled = |sim: &Sim, procs: &[P]| {
        let mut all: Vec<ProcessObs> = base().into_iter().map(|p| p.0).collect();
        all.extend(procs.iter().map(|p| p.0.clone()));
        Observation {
            now: sim.now() + secs(1),
            processes: all,
            foreground_pid: Some(5001),
            exclusive_fullscreen: false,
            audio_sampled: false,
            self_pid: super::tests::SELF,
        }
    };
    let silent_snd = proc(5002, STEAM, &format!("{root}\\sibaudio.exe")).lib("Sib", root);
    let obs = unsampled(&sim, &[g.clone(), silent_snd]);
    let s = sim.engine.step(&obs, Report::StateOnly).0.clone();
    assert_eq!(audio_pid(&s), Some(5002), "no sample: kept");
    let mut obs = unsampled(&sim, &[g]);
    obs.now += secs(1);
    let s = sim.engine.step(&obs, Report::StateOnly).0.clone();
    assert_eq!(audio_pid(&s), Some(5001), "captured process gone");
}

// ---------------------------------------------------------------- r14

/// R14 / finding 7: while Windows refuses the path there is no library
/// match, and a windowed game has nothing else to qualify with. The
/// sampler now retries the lookup (see `worker::PathCache`); as soon as a
/// retry succeeds the game is found after the usual hold.
#[test]
fn r14_library_game_is_found_once_its_path_can_be_read() {
    let mut sim = Sim::new();
    let denied = proc(3000, STEAM, "cod.exe")
        .window("Call of Duty", 1920, 1080)
        .gpu(70.0)
        .no_path();
    assert_eq!(
        sim.run(30, std::slice::from_ref(&denied), Some(3000)),
        State::Desktop
    );
    let readable = proc(3000, STEAM, &format!("{COD_ROOT}\\cod.exe"))
        .window("Call of Duty", 1920, 1080)
        .lib("Call of Duty", COD_ROOT);
    assert_eq!(pid(&sim.run(3, &[readable], Some(3000))), Some(3000));
}
