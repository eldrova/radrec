//! Table-driven cases for rules the review fixes changed: the
//! behavioural rule and its corroboration, monitors and minimised
//! windows.

use super::tests::{CP_ROOT, EXPLORER, STEAM, Shell, Sim, base, cyberpunk, game, pid, proc};
use super::*;

// ---------------------------------------------------------------- finding 2

/// Finding 2: the behavioural rule as a table. The GPU numbers are the
/// ones measured on the target machine (RX 9070 XT, 2560x1440).
#[test]
fn behaviour_rule_table() {
    #[derive(Clone, Copy)]
    struct Row {
        what: &'static str,
        exe: &'static str,
        title: &'static str,
        three_d: f32,
        video: f32,
        front: bool,
        sound: Option<AudioState>,
        shell: Shell,
        /// `Ok(reason part)` for a game, `Err(status part)` for desktop.
        expect: Result<&'static str, &'static str>,
    }
    let base_row = Row {
        what: "",
        exe: "indie.exe",
        title: "Thing",
        three_d: 0.0,
        video: 0.0,
        front: true,
        sound: Some(AudioState::Active),
        shell: Shell::Normal,
        expect: Err(""),
    };
    let rows = [
        Row {
            what: "uncapped game (measured 10 %), no sound, in the background",
            three_d: 10.0,
            front: false,
            sound: None,
            expect: Ok("averaged 10% 3D GPU"),
            ..base_row
        },
        Row {
            what: "light game capped at 60 fps (measured 2.2 %), in front with sound",
            three_d: 2.2,
            expect: Ok("in the foreground, plays sound and averaged 2.2% 3D GPU"),
            ..base_row
        },
        Row {
            what: "the same without a sound session",
            three_d: 2.2,
            sound: None,
            expect: Err("needs foreground (yes) and sound (no)"),
            ..base_row
        },
        Row {
            what: "the same with an idle session only",
            three_d: 2.2,
            sound: Some(AudioState::Inactive),
            expect: Err("needs foreground (yes) and sound (no)"),
            ..base_row
        },
        Row {
            what: "the same behind another window",
            three_d: 2.2,
            front: false,
            expect: Err("needs foreground (no) and sound (yes)"),
            ..base_row
        },
        Row {
            what: "the same in exclusive fullscreen, no sound",
            three_d: 2.2,
            sound: None,
            shell: Shell::ExclusiveFullscreen,
            expect: Ok("exclusive fullscreen and averaged 2.2% 3D GPU"),
            ..base_row
        },
        Row {
            what: "software-decoded 1440p30 video in an unknown player (measured 1.0 %)",
            exe: "mystery_player.exe",
            three_d: 1.0,
            expect: Err("3D only 1.0%"),
            ..base_row
        },
        Row {
            what: "software-decoded 1080p24 video (measured 0.6 %)",
            exe: "mystery_player.exe",
            three_d: 0.6,
            expect: Err("3D only 0.6%"),
            ..base_row
        },
        Row {
            what: "software-decoded 1440p60 video (measured 2.0 %): only its title tells",
            exe: "mystery_player.exe",
            title: "C:\\Videos\\clip.mp4",
            three_d: 2.0,
            expect: Err("window title names a video file"),
            ..base_row
        },
        Row {
            what: "a player with heavy shaders, by its title",
            exe: "mystery_player.exe",
            title: "film.mkv - Mystery Player",
            three_d: 30.0,
            expect: Err("window title names a video file"),
            ..base_row
        },
        Row {
            what: "hardware-decoded video in an unknown player (measured 3.2 % / 14 %)",
            exe: "mystery_player.exe",
            three_d: 3.2,
            video: 14.0,
            expect: Err("decoding video"),
            ..base_row
        },
        Row {
            what: "heavy 3D with video decoding is still a player",
            exe: "mystery_player.exe",
            three_d: 30.0,
            video: 6.0,
            expect: Err("decoding video"),
            ..base_row
        },
        Row {
            what: "ffplay by name",
            exe: "ffplay.exe",
            three_d: 2.2,
            expect: Err("vetoed: blocklist: video player"),
            ..base_row
        },
        Row {
            what: "Stremio's shell (installed on the target machine) by name",
            exe: "stremio-shell-ng.exe",
            three_d: 30.0,
            expect: Err("vetoed: blocklist: video player"),
            ..base_row
        },
        Row {
            what: "a browser by name",
            exe: "chrome.exe",
            three_d: 30.0,
            expect: Err("vetoed: blocklist: web browser"),
            ..base_row
        },
    ];
    for row in rows {
        let mut sim = Sim::new();
        let mut p = proc(2000, EXPLORER, &format!("E:\\Apps\\Thing\\{}", row.exe))
            .fullscreen(row.title)
            .video(row.three_d, row.video);
        if let Some(sound) = row.sound {
            p = p.audio(sound);
        }
        let fg = if row.front { 2000 } else { EXPLORER };
        let mut state = State::Desktop;
        for _ in 0..30 {
            state = sim.poll_full(std::slice::from_ref(&p), Some(fg), row.shell);
        }
        match row.expect {
            Ok(reason) => {
                let g = game(&state);
                assert_eq!(g.evidence, Evidence::Behaviour, "{}", row.what);
                assert!(g.reason.contains(reason), "{}: {}", row.what, g.reason);
            }
            Err(status) => {
                assert_eq!(state, State::Desktop, "{}", row.what);
                let table = sim.table(std::slice::from_ref(&p), Some(fg));
                let shown = &table.iter().find(|c| c.pid == 2000).unwrap().status;
                assert!(shown.contains(status), "{}: {shown}", row.what);
            }
        }
    }
}

/// The sound that corroborates a light game may come from a child process.
#[test]
fn light_game_is_corroborated_by_sound_from_its_child() {
    let mut sim = Sim::new();
    let g = proc(2000, EXPLORER, "E:\\Indie\\Game\\indie.exe")
        .fullscreen("Indie")
        .gpu(2.2);
    let child = proc(2001, 2000, "E:\\Indie\\Game\\audio.exe").audio(AudioState::Active);
    let stranger = proc(2002, EXPLORER, "E:\\Music\\player.exe").audio(AudioState::Active);
    assert_eq!(
        sim.run(10, &[g.clone(), stranger], Some(2000)),
        State::Desktop
    );
    let s = sim.run(2, &[g, child], Some(2000));
    assert_eq!(pid(&s), Some(2000));
}

/// A light candidate asks for audio sessions only when it is in front
/// (corroboration is impossible otherwise), so a fullscreen window in the
/// background costs GPU counters only.
#[test]
fn light_candidate_needs_audio_only_in_the_foreground() {
    let mut sim = Sim::new();
    let g = proc(2000, EXPLORER, "E:\\g.exe").fullscreen("g").gpu(2.2);
    sim.run(3, std::slice::from_ref(&g), Some(2000));
    let obs = |fg: u32| {
        let mut procs: Vec<ProcessObs> = base().into_iter().map(|p| p.0).collect();
        procs.push(g.0.clone());
        Observation {
            now: sim.now(),
            processes: procs,
            foreground_pid: Some(fg),
            exclusive_fullscreen: false,
            audio_sampled: false,
            self_pid: super::tests::SELF,
        }
    };
    assert!(sim.engine.needs(&obs(2000)).audio);
    assert!(!sim.engine.needs(&obs(EXPLORER)).audio);
    assert!(sim.engine.needs(&obs(EXPLORER)).gpu);
}

// ---------------------------------------------------------------- monitors, minimise

/// "Covers the monitor" is judged against the monitor the window is on.
/// The target machine has a 2048x1152 monitor next to the 2560x1440
/// primary; a game fullscreen there is smaller than the primary.
#[test]
fn game_on_the_second_monitor() {
    // Behavioural game.
    let mut sim = Sim::new();
    let g = proc(2000, EXPLORER, "E:\\Indie\\Game\\indie.exe")
        .fullscreen_on_second_monitor("Indie")
        .gpu(40.0);
    assert_eq!(pid(&sim.run(6, &[g], Some(2000))), Some(2000));
    // A window of the same size that does not cover a monitor is not one.
    let mut sim = Sim::new();
    let w = proc(2000, EXPLORER, "E:\\Indie\\Game\\indie.exe")
        .window("Indie", 2048, 1152)
        .gpu(40.0);
    assert_eq!(sim.run(10, &[w], Some(2000)), State::Desktop);
    // Library game: found as usual, and kept while the user works on the
    // primary monitor.
    let mut sim = Sim::new();
    let cp = proc(1000, STEAM, super::tests::CP_EXE)
        .fullscreen_on_second_monitor("Cyberpunk 2077")
        .lib("Cyberpunk 2077", CP_ROOT);
    assert_eq!(
        pid(&sim.run(3, std::slice::from_ref(&cp), Some(1000))),
        Some(1000)
    );
    assert_eq!(pid(&sim.run(60, &[cp], Some(EXPLORER))), Some(1000));
}

/// A minimised window reports 160x28. That is neither a qualifying main
/// window nor a sign that the game lost its window.
#[test]
fn minimised_window_model() {
    // Starting minimised does not qualify; restoring does.
    let mut sim = Sim::new();
    assert_eq!(
        sim.run(10, &[cyberpunk().minimized()], Some(EXPLORER)),
        State::Desktop
    );
    assert_eq!(pid(&sim.run(3, &[cyberpunk()], Some(1000))), Some(1000));
    // Minimised for a long time: still the game.
    assert_eq!(
        pid(&sim.run(600, &[cyberpunk().minimized()], Some(EXPLORER))),
        Some(1000)
    );
}
