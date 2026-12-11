//! Built-in knowledge: programs that are never the game, and file names
//! that mark a helper process living inside a game's folder.
//!
//! Helper names come in two strengths (see [`Marker`]). An unmistakable
//! name vetoes outright; a word that real games also use ("crash",
//! "server", "editor") only loses a tie against a plainly named executable
//! of the same install, so `Crashlands.exe` or `Observer.exe` stay games.

/// Category of a built-in veto, shown in reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockCategory {
    Browser,
    VideoPlayer,
    Launcher,
    Chat,
    Editor,
    Shell,
    Media,
    Overlay,
}

impl BlockCategory {
    pub(crate) fn label(self) -> &'static str {
        match self {
            BlockCategory::Browser => "web browser",
            BlockCategory::VideoPlayer => "video player",
            BlockCategory::Launcher => "game launcher / store client",
            BlockCategory::Chat => "chat app",
            BlockCategory::Editor => "editor / creative tool",
            BlockCategory::Shell => "Windows shell / system tool",
            BlockCategory::Media => "music / streaming app",
            BlockCategory::Overlay => "overlay / driver tool",
        }
    }
}

use BlockCategory as C;

/// Executable names (lower case) that are never the game. Similar in spirit
/// to OBS's "capture any fullscreen application" exclusion list.
const BLOCKLIST: &[(&str, BlockCategory)] = &[
    // Browsers and web views.
    ("chrome.exe", C::Browser),
    ("msedge.exe", C::Browser),
    ("msedgewebview2.exe", C::Browser),
    ("firefox.exe", C::Browser),
    ("opera.exe", C::Browser),
    ("opera_gx.exe", C::Browser),
    ("brave.exe", C::Browser),
    ("vivaldi.exe", C::Browser),
    ("arc.exe", C::Browser),
    ("zen.exe", C::Browser),
    ("librewolf.exe", C::Browser),
    ("waterfox.exe", C::Browser),
    ("thorium.exe", C::Browser),
    ("iexplore.exe", C::Browser),
    ("yandex.exe", C::Browser),
    ("browser.exe", C::Browser),
    // Video players.
    ("vlc.exe", C::VideoPlayer),
    ("mpc-hc.exe", C::VideoPlayer),
    ("mpc-hc64.exe", C::VideoPlayer),
    ("mpc-be.exe", C::VideoPlayer),
    ("mpc-be64.exe", C::VideoPlayer),
    ("mpv.exe", C::VideoPlayer),
    ("mpvnet.exe", C::VideoPlayer),
    ("ffplay.exe", C::VideoPlayer),
    ("potplayer.exe", C::VideoPlayer),
    ("potplayer64.exe", C::VideoPlayer),
    ("potplayermini.exe", C::VideoPlayer),
    ("potplayermini64.exe", C::VideoPlayer),
    ("kmplayer.exe", C::VideoPlayer),
    ("kmplayer64x.exe", C::VideoPlayer),
    ("gom.exe", C::VideoPlayer),
    ("smplayer.exe", C::VideoPlayer),
    ("wmplayer.exe", C::VideoPlayer),
    ("video.ui.exe", C::VideoPlayer),
    ("microsoft.media.player.exe", C::VideoPlayer),
    ("plex.exe", C::VideoPlayer),
    ("plex media player.exe", C::VideoPlayer),
    ("jellyfinmediaplayer.exe", C::VideoPlayer),
    ("kodi.exe", C::VideoPlayer),
    ("stremio.exe", C::VideoPlayer),
    ("stremio-shell-ng.exe", C::VideoPlayer),
    ("stremio-runtime.exe", C::VideoPlayer),
    ("netflix.exe", C::VideoPlayer),
    ("daumpotplayer.exe", C::VideoPlayer),
    ("photos.exe", C::VideoPlayer),
    // Launchers and store clients.
    ("steam.exe", C::Launcher),
    ("steamwebhelper.exe", C::Launcher),
    ("steamservice.exe", C::Launcher),
    ("gameoverlayui.exe", C::Launcher),
    ("gameoverlayui64.exe", C::Launcher),
    ("battle.net.exe", C::Launcher),
    ("battle.net launcher.exe", C::Launcher),
    ("agent.exe", C::Launcher),
    ("blizzard battle.net.exe", C::Launcher),
    ("epicgameslauncher.exe", C::Launcher),
    ("epicwebhelper.exe", C::Launcher),
    ("galaxyclient.exe", C::Launcher),
    ("galaxyclient helper.exe", C::Launcher),
    ("gogalaxy.exe", C::Launcher),
    ("origin.exe", C::Launcher),
    ("eadesktop.exe", C::Launcher),
    ("eabackgroundservice.exe", C::Launcher),
    ("easteamproxy.exe", C::Launcher),
    ("upc.exe", C::Launcher),
    ("uplay.exe", C::Launcher),
    ("ubisoftconnect.exe", C::Launcher),
    ("uplaywebcore.exe", C::Launcher),
    ("riotclientservices.exe", C::Launcher),
    ("riotclientux.exe", C::Launcher),
    ("riotclientuxrender.exe", C::Launcher),
    ("xboxapp.exe", C::Launcher),
    ("xboxpcapp.exe", C::Launcher),
    ("gamingservices.exe", C::Launcher),
    ("gamingservicesnet.exe", C::Launcher),
    ("playnite.desktopapp.exe", C::Launcher),
    ("playnite.fullscreenapp.exe", C::Launcher),
    ("heroic.exe", C::Launcher),
    ("amazon games ui.exe", C::Launcher),
    ("rockstarservice.exe", C::Launcher),
    ("socialclubhelper.exe", C::Launcher),
    ("launcherpatcher.exe", C::Launcher),
    ("itch.exe", C::Launcher),
    // Chat.
    ("discord.exe", C::Chat),
    ("discordptb.exe", C::Chat),
    ("discordcanary.exe", C::Chat),
    ("vesktop.exe", C::Chat),
    ("slack.exe", C::Chat),
    ("teams.exe", C::Chat),
    ("ms-teams.exe", C::Chat),
    ("telegram.exe", C::Chat),
    ("whatsapp.exe", C::Chat),
    ("whatsapp.root.exe", C::Chat),
    ("signal.exe", C::Chat),
    ("zoom.exe", C::Chat),
    ("skype.exe", C::Chat),
    ("element.exe", C::Chat),
    ("teamspeak.exe", C::Chat),
    ("ts3client_win64.exe", C::Chat),
    // Editors, terminals and creative tools.
    ("devenv.exe", C::Editor),
    ("code.exe", C::Editor),
    ("cursor.exe", C::Editor),
    ("rider64.exe", C::Editor),
    ("idea64.exe", C::Editor),
    ("clion64.exe", C::Editor),
    ("pycharm64.exe", C::Editor),
    ("rustrover64.exe", C::Editor),
    ("sublime_text.exe", C::Editor),
    ("notepad.exe", C::Editor),
    ("notepad++.exe", C::Editor),
    ("windowsterminal.exe", C::Editor),
    ("wt.exe", C::Editor),
    ("cmd.exe", C::Editor),
    ("powershell.exe", C::Editor),
    ("pwsh.exe", C::Editor),
    ("conhost.exe", C::Editor),
    ("openconsole.exe", C::Editor),
    ("alacritty.exe", C::Editor),
    ("wezterm-gui.exe", C::Editor),
    ("obs64.exe", C::Editor),
    ("obs32.exe", C::Editor),
    ("blender.exe", C::Editor),
    ("unity.exe", C::Editor),
    ("unity hub.exe", C::Editor),
    ("unrealeditor.exe", C::Editor),
    ("ue4editor.exe", C::Editor),
    ("godot.exe", C::Editor),
    ("photoshop.exe", C::Editor),
    ("afterfx.exe", C::Editor),
    ("adobe premiere pro.exe", C::Editor),
    ("resolve.exe", C::Editor),
    ("orca.exe", C::Editor),
    ("claude.exe", C::Editor),
    // Music and streaming.
    ("spotify.exe", C::Media),
    ("applemusic.exe", C::Media),
    ("itunes.exe", C::Media),
    ("tidal.exe", C::Media),
    ("foobar2000.exe", C::Media),
    ("musicbee.exe", C::Media),
    ("aimp.exe", C::Media),
    // Windows shell and system tools.
    ("explorer.exe", C::Shell),
    ("applicationframehost.exe", C::Shell),
    ("systemsettings.exe", C::Shell),
    ("shellexperiencehost.exe", C::Shell),
    ("startmenuexperiencehost.exe", C::Shell),
    ("shellhost.exe", C::Shell),
    ("searchhost.exe", C::Shell),
    ("searchapp.exe", C::Shell),
    ("textinputhost.exe", C::Shell),
    ("lockapp.exe", C::Shell),
    ("logonui.exe", C::Shell),
    ("dwm.exe", C::Shell),
    ("taskmgr.exe", C::Shell),
    ("mmc.exe", C::Shell),
    ("rundll32.exe", C::Shell),
    ("dllhost.exe", C::Shell),
    ("sihost.exe", C::Shell),
    ("widgets.exe", C::Shell),
    ("widgetservice.exe", C::Shell),
    ("snippingtool.exe", C::Shell),
    ("screenclippinghost.exe", C::Shell),
    ("magnify.exe", C::Shell),
    ("osk.exe", C::Shell),
    ("control.exe", C::Shell),
    ("consent.exe", C::Shell),
    ("mstsc.exe", C::Shell),
    ("vmconnect.exe", C::Shell),
    ("msiexec.exe", C::Shell),
    ("winget.exe", C::Shell),
    ("procexp64.exe", C::Shell),
    ("procmon64.exe", C::Shell),
    // Overlays and driver tools.
    ("gamebar.exe", C::Overlay),
    ("gamebarftserver.exe", C::Overlay),
    ("xboxgamebarwidgets.exe", C::Overlay),
    ("radeonsoftware.exe", C::Overlay),
    ("amdrsserv.exe", C::Overlay),
    ("amdrssrcext.exe", C::Overlay),
    ("cncmd.exe", C::Overlay),
    ("nvidia overlay.exe", C::Overlay),
    ("nvidia app.exe", C::Overlay),
    ("msiafterburner.exe", C::Overlay),
    ("rtss.exe", C::Overlay),
    ("medal.exe", C::Overlay),
    ("overwolf.exe", C::Overlay),
    ("rc-app.exe", C::Overlay),
    ("detect_probe.exe", C::Overlay),
];

/// The built-in veto for this executable name, if any.
pub(crate) fn blocklisted(exe_name_lower: &str) -> Option<BlockCategory> {
    BLOCKLIST
        .iter()
        .find(|(name, _)| *name == exe_name_lower)
        .map(|(_, category)| *category)
}

/// How much a file name says about a process being a helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Marker {
    /// The name is unmistakable (`CrashReportClient`, `REDprelauncher`):
    /// never the game.
    Certain(&'static str),
    /// The word also occurs in game titles (`Crashlands`, `Observer`,
    /// `Vanguard`): only a tie-breaker against a plainly named executable
    /// of the same install.
    Ambiguous(&'static str),
}

impl Marker {
    #[cfg(test)]
    pub(crate) fn text(self) -> &'static str {
        match self {
            Marker::Certain(m) | Marker::Ambiguous(m) => m,
        }
    }
}

/// Substrings of the lower-case file stem that always mark a helper: crash
/// and error reporters, anti-cheat, launchers, installers and updaters
/// shipped inside game folders, embedded web views, developer consoles.
/// Each is a compound or a word no game is named after.
const CERTAIN_SUBSTRINGS: &[&str] = &[
    "crashhandler",
    "crashreport",
    "crashpad",
    "crashsender",
    "crashlog",
    "crashdump",
    "crashupload",
    "crashclient",
    "crashmonitor",
    "crashservice",
    "crash_",
    "crash-",
    "bugreport",
    "bugsplat",
    "bssndrpt",
    "errorreport",
    "errorhandler",
    "blizzarderror",
    "launcher",
    "anticheat",
    "anti-cheat",
    "battleye",
    "beservice",
    "easyanticheat",
    "attestation",
    "installer",
    "installcleaner",
    "uninstall",
    "unins0",
    "updater",
    "downloader",
    "redist",
    "dxsetup",
    "webhelper",
    "webview",
    "webengine",
    "cefsharp",
    "cefprocess",
    "subprocess",
    "bootstrapper",
    "touchup",
    "prereq",
    "vconsole",
];

/// Exact lower-case stems that always mark a helper.
const CERTAIN_STEMS: &[&str] = &[
    "cef",
    "eac",
    "start_protected_game",
    "vgc",
    "vgtray",
    "setup",
    "crash",
    "report",
    "config",
];

/// Substrings that mark a helper only as a tie-breaker (see
/// [`Marker::Ambiguous`]).
const AMBIGUOUS_SUBSTRINGS: &[&str] = &[
    "crash", "error", "report", "setup", "patcher", "browser", "overlay", "helper", "console",
    "wizard", "config",
];

/// Suffixes of the lower-case file stem that mark a helper as a tie-breaker
/// (`PalServer`, but also the game `Observer`).
const AMBIGUOUS_SUFFIXES: &[&str] = &["server", "service", "editor", "settings"];

/// What this file name says about the process being a helper, if anything.
pub(crate) fn helper_marker(exe_name_lower: &str) -> Option<Marker> {
    let stem = exe_name_lower
        .strip_suffix(".exe")
        .unwrap_or(exe_name_lower);
    let certain = CERTAIN_STEMS
        .iter()
        .find(|s| **s == stem)
        .or_else(|| CERTAIN_SUBSTRINGS.iter().find(|s| stem.contains(**s)));
    if let Some(marker) = certain {
        return Some(Marker::Certain(marker));
    }
    AMBIGUOUS_SUBSTRINGS
        .iter()
        .find(|s| stem.contains(**s))
        .or_else(|| AMBIGUOUS_SUFFIXES.iter().find(|s| stem.ends_with(**s)))
        .copied()
        .map(Marker::Ambiguous)
}

/// File extensions that make a window title the name of a video file.
const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mkv", ".avi", ".webm", ".mov", ".m4v", ".wmv", ".flv", ".mpg", ".mpeg", ".m2ts",
];

/// Whether a window title names a video file (`film.mkv - Player`, a full
/// path ending in `.mp4`). Players show what they play; games do not.
pub(crate) fn title_names_video(title: &str) -> bool {
    let lower = title.to_lowercase();
    VIDEO_EXTENSIONS.iter().any(|ext| {
        lower.match_indices(ext).any(|(at, _)| {
            lower
                .get(at + ext.len()..)
                .and_then(|rest| rest.chars().next())
                .is_none_or(|next| !next.is_alphanumeric())
        })
    })
}

/// Whether the path is inside the Windows directory.
pub(crate) fn is_system_path(path_key: &str) -> bool {
    path_key
        .get(1..)
        .is_some_and(|rest| rest.starts_with(":\\windows\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocklist_hits() {
        assert_eq!(blocklisted("chrome.exe"), Some(BlockCategory::Browser));
        assert_eq!(blocklisted("vlc.exe"), Some(BlockCategory::VideoPlayer));
        assert_eq!(blocklisted("steam.exe"), Some(BlockCategory::Launcher));
        assert_eq!(blocklisted("cyberpunk2077.exe"), None);
    }

    #[test]
    fn certain_helper_names() {
        // Includes every helper found in the game folders on the target
        // machine (review case r1).
        for name in [
            "redprelauncher.exe",
            "world of warcraft launcher.exe",
            "unitycrashhandler64.exe",
            "crashreportclient.exe",
            "crashreporter.exe",
            "crashreport.exe",
            "crashlogsgenerator.exe",
            "codcrashhandler.exe",
            "bootstrapper.exe",
            "bootstrappercrashhandler.exe",
            "bootstrapper_installer.exe",
            "codbrokerinstaller.exe",
            "codinstallcleaner.exe",
            "ccsdownloader.exe",
            "gameinputprerequisiteinstaller.exe",
            "installermessage.exe",
            "redengineerrorreporter.exe",
            "epicwebhelper.exe",
            "easyanticheat_eos.exe",
            "beservice_x64.exe",
            "cefsharp.browsersubprocess.exe",
            "qtwebengineprocess.exe",
            "start_protected_game.exe",
            "unins000.exe",
            "vc_redist.x64.exe",
            "minecraftlauncher.exe",
            "setup.exe",
            // Review case r1: these three were not recognised.
            "blizzarderror.exe",
            "vconsole2.exe",
            "codsecureattestationwizard.exe",
        ] {
            assert!(
                matches!(helper_marker(name), Some(Marker::Certain(_))),
                "{name}: {:?}",
                helper_marker(name)
            );
        }
    }

    #[test]
    fn game_names_with_helper_words_are_only_ambiguous() {
        // Real games whose names the old substring filter rejected outright.
        for (name, word) in [
            ("crashbandicootnsanetrilogy.exe", "crash"),
            ("crashlands.exe", "crash"),
            ("observer.exe", "server"),
            ("palserver.exe", "server"),
            ("blizzardbrowser.exe", "browser"),
            ("codbrokerservice.exe", "service"),
            ("gamesettings.exe", "settings"),
        ] {
            assert_eq!(helper_marker(name), Some(Marker::Ambiguous(word)), "{name}");
            assert_eq!(helper_marker(name).map(Marker::text), Some(word));
        }
    }

    #[test]
    fn plain_game_names_have_no_marker() {
        for name in [
            "cyberpunk2077.exe",
            "project8.exe",
            "deadlock.exe",
            "streetfighter6.exe",
            "forzahorizon6.exe",
            "dawnwalker.exe",
            "dispatch.exe",
            "wow.exe",
            "cod.exe",
            "icytower.exe",
            "icytower13.exe",
            "vanguard.exe",
            "genshinimpact.exe",
            "launchpad.exe",
            "tslgame_be.exe",
        ] {
            assert_eq!(helper_marker(name), None, "{name}");
        }
    }

    #[test]
    fn video_titles() {
        for title in [
            "movie.mkv",
            "C:\\Videos\\clip.mp4",
            "Some.Film.2024.1080p.WEBM - mpv",
            "holiday.MOV - Fancy Player",
            "\"trailer.mp4\" (paused)",
        ] {
            assert!(title_names_video(title), "{title}");
        }
        for title in [
            "Cyberpunk 2077 (C) 2020 by CD Projekt RED",
            "Fake Game",
            "Movie Night Simulator",
            "run.mp4x",
            "",
        ] {
            assert!(!title_names_video(title), "{title}");
        }
    }

    #[test]
    fn system_paths() {
        assert!(is_system_path("c:\\windows\\explorer.exe"));
        assert!(is_system_path("d:\\windows\\system32\\x.exe"));
        assert!(!is_system_path("c:\\games\\windows\\x.exe"));
        assert!(!is_system_path(""));
    }
}
