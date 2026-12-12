//! User configuration: typed model, defaults, validation, lenient loading and atomic saving.
//!
//! Loading never fails: a missing file gives defaults, a damaged file gives defaults with the
//! original copied to a backup first, and a file with some bad fields keeps every good field and
//! falls back per field. The caller gets the list of problems to show the user.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::file_name;
use crate::hotkey::{self, Hotkey, Verdict};

/// Replay lengths the settings window offers as one-click presets, in seconds.
pub const REPLAY_PRESETS: [u32; 5] = [15, 30, 60, 120, 300];
pub const REPLAY_MIN_SECONDS: u32 = 5;
pub const REPLAY_MAX_SECONDS: u32 = 600;

/// Loudness of the confirmation sounds, in percent. 50 is the level they always had; 100 is
/// twice that amplitude and still far from clipping (see [`crate::sound`]).
pub const DEFAULT_FEEDBACK_VOLUME: u8 = 50;
pub const MAX_FEEDBACK_VOLUME: u8 = 100;

/// How often a running recording reminds the user of itself, in minutes: the choices offered.
pub const REMINDER_PRESETS: [u32; 3] = [15, 30, 60];

pub const CLIPS_SUBFOLDER: &str = "Clips";
pub const RECORDINGS_SUBFOLDER: &str = "Recordings";

/// Settings that no longer exist. A file that still has them loads without a complaint; they
/// disappear the next time the file is saved.
const RETIRED_KEYS: [&str; 1] = ["start_elevated"];

const FILE_HEADER: &str = "# RadREC settings. Edit with the settings window; unknown or invalid\n\
# values fall back to defaults and the original file is kept as config.bad-*.toml.\n\n";

/// Encoder quality level. The exact meaning is defined after encoder tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Low,
    #[default]
    Medium,
    High,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    /// User-facing name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Balanced",
            Self::High => "High",
        }
    }
}

/// The folders a fresh configuration starts with; they depend on the user's libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultFolders {
    /// Clips and recordings: `<Videos>\RadREC`.
    pub output: PathBuf,
    /// Screenshots: `<Pictures>\RadREC Screenshots`.
    pub screenshots: PathBuf,
}

impl DefaultFolders {
    /// Both folders under one test folder.
    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self {
            output: root.join("Videos"),
            screenshots: root.join("Screenshots"),
        }
    }
}

/// The hotkeys the screenshot action falls back to, in order, when its default is already
/// taken by one of the other two (a settings file from before screenshots existed).
const SCREENSHOT_FALLBACKS: [&str; 4] = ["Alt+F11", "Alt+F12", "Ctrl+Alt+F11", "Ctrl+Alt+F12"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Length of the replay buffer and of saved clips, in seconds.
    pub replay_seconds: u32,
    pub hotkey_save_clip: Hotkey,
    pub hotkey_toggle_recording: Hotkey,
    pub hotkey_screenshot: Hotkey,
    /// Root output folder; clips and recordings go in subfolders.
    pub output_folder: PathBuf,
    /// Screenshots go in `<game>` subfolders of this folder.
    pub screenshots_folder: PathBuf,
    pub start_with_windows: bool,
    pub feedback_sounds: bool,
    /// Percent, 0..=[`MAX_FEEDBACK_VOLUME`].
    pub feedback_volume: u8,
    /// While recording, a notice shows the recording's length every
    /// `recording_reminder_minutes` (one of [`REMINDER_PRESETS`]).
    pub recording_reminder: bool,
    pub recording_reminder_minutes: u32,
    pub capture_cursor: bool,
    pub quality: Quality,
    /// File names of clips and recordings; see [`crate::file_name`].
    pub file_name_format: String,
    /// Executable names (e.g. `game.exe`) always treated as games.
    pub always_game: Vec<String>,
    /// Executable names never treated as games.
    pub never_game: Vec<String>,
}

impl Config {
    /// Defaults, given the default folders (which depend on the user's libraries).
    pub fn with_defaults(folders: DefaultFolders) -> Self {
        Self {
            replay_seconds: 60,
            hotkey_save_clip: Hotkey::default_save_clip(),
            hotkey_toggle_recording: Hotkey::default_toggle_recording(),
            hotkey_screenshot: Hotkey::default_screenshot(),
            output_folder: folders.output,
            screenshots_folder: folders.screenshots,
            start_with_windows: true,
            feedback_sounds: true,
            feedback_volume: DEFAULT_FEEDBACK_VOLUME,
            recording_reminder: true,
            recording_reminder_minutes: 30,
            capture_cursor: true,
            quality: Quality::Medium,
            file_name_format: file_name::DEFAULT_FORMAT.to_owned(),
            always_game: Vec::new(),
            never_game: Vec::new(),
        }
    }

    pub fn clips_folder(&self) -> PathBuf {
        self.output_folder.join(CLIPS_SUBFOLDER)
    }

    pub fn recordings_folder(&self) -> PathBuf {
        self.output_folder.join(RECORDINGS_SUBFOLDER)
    }

    /// The three hotkeys: save clip, start/stop recording, screenshot.
    pub fn hotkeys(&self) -> [Hotkey; 3] {
        [
            self.hotkey_save_clip,
            self.hotkey_toggle_recording,
            self.hotkey_screenshot,
        ]
    }

    /// Validates the whole configuration. Returns user-facing messages; empty means valid.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if !(REPLAY_MIN_SECONDS..=REPLAY_MAX_SECONDS).contains(&self.replay_seconds) {
            problems.push(format!(
                "The replay length must be between {REPLAY_MIN_SECONDS} and {REPLAY_MAX_SECONDS} seconds."
            ));
        }
        for h in self.hotkeys() {
            if let Verdict::Rejected(msg) = hotkey::check(h) {
                problems.push(msg);
            }
        }
        if let Verdict::Rejected(msg) = hotkey::check_distinct(&self.hotkeys()) {
            problems.push(msg);
        }
        if self.feedback_volume > MAX_FEEDBACK_VOLUME {
            problems.push(format!(
                "The sound volume must be between 0 and {MAX_FEEDBACK_VOLUME} %."
            ));
        }
        if !REMINDER_PRESETS.contains(&self.recording_reminder_minutes) {
            problems.push("The recording reminder must be every 15, 30 or 60 minutes.".to_owned());
        }
        if let Err(problem) = file_name::check(&self.file_name_format) {
            problems.push(problem);
        }
        if !self.output_folder.is_absolute() {
            problems.push("The output folder must be a full path (e.g. D:\\Videos).".to_owned());
        }
        if !self.screenshots_folder.is_absolute() {
            problems
                .push("The screenshots folder must be a full path (e.g. D:\\Pictures).".to_owned());
        }
        for name in self.always_game.iter().chain(&self.never_game) {
            if normalize_exe_name(name).is_none() {
                problems.push(format!("Invalid program name: {name}"));
            }
        }
        problems
    }

    /// Checks that clips and recordings can really be written: creates both folders, then
    /// creates and deletes a small file in each. Only the settings window calls this, before it
    /// saves; it touches the disk and may take long on a folder that is slow to answer.
    pub fn probe_output(&self) -> std::io::Result<()> {
        for dir in [self.clips_folder(), self.recordings_folder()] {
            probe_folder(&dir)?;
        }
        Ok(())
    }

    /// As [`Self::probe_output`], for the screenshots folder.
    pub fn probe_screenshots(&self) -> std::io::Result<()> {
        probe_folder(&self.screenshots_folder)
    }

    /// Serializes to TOML with a short header comment.
    pub fn to_toml(&self) -> anyhow::Result<String> {
        let body = toml::to_string_pretty(self).context("serializing config")?;
        Ok(format!("{FILE_HEADER}{body}"))
    }
}

/// Creates `dir`, then creates and deletes a small file in it.
fn probe_folder(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".rc-write-test-{}.tmp", std::process::id()));
    fs::File::create(&probe)?;
    fs::remove_file(&probe)
}

/// Normalizes an executable name for the game lists: trimmed, lower case, must be a bare file name
/// ending in `.exe`. Returns `None` if the name is not usable.
pub fn normalize_exe_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let lower = trimmed.to_lowercase();
    let valid = lower.len() > 4
        && lower.ends_with(".exe")
        && !lower.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']);
    valid.then_some(lower)
}

/// Adds a name to a game list if it is valid and not already present. Returns whether it was added.
pub fn add_exe_name(list: &mut Vec<String>, name: &str) -> bool {
    match normalize_exe_name(name) {
        Some(n) if !list.contains(&n) => {
            list.push(n);
            true
        }
        _ => false,
    }
}

/// What loading produced.
#[derive(Debug)]
pub struct LoadOutcome {
    pub config: Config,
    /// User-facing descriptions of what was wrong with the file; empty if it was clean or absent.
    pub issues: Vec<String>,
    /// Where the damaged original was copied, if it was.
    pub backup: Option<PathBuf>,
}

/// Parses config text leniently. Every field that is missing or invalid takes its default; each
/// invalid or unknown entry is reported. Never fails.
pub fn parse_lenient(text: &str, defaults: &Config) -> (Config, Vec<String>) {
    let mut issues = Vec::new();
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(e) => {
            let first_line = e.to_string().lines().next().unwrap_or_default().to_owned();
            issues.push(format!(
                "The settings file could not be read; using defaults ({first_line})."
            ));
            return (defaults.clone(), issues);
        }
    };

    let mut cfg = defaults.clone();
    let mut known = Vec::new();
    macro_rules! field {
        ($name:ident) => {{
            let key = stringify!($name);
            known.push(key);
            if let Some(value) = table.get(key) {
                match value.clone().try_into() {
                    Ok(v) => cfg.$name = v,
                    Err(e) => issues.push(format!("`{key}` is invalid; using the default ({e}).")),
                }
            }
        }};
    }
    field!(replay_seconds);
    field!(hotkey_save_clip);
    field!(hotkey_toggle_recording);
    field!(hotkey_screenshot);
    field!(output_folder);
    field!(screenshots_folder);
    field!(start_with_windows);
    field!(feedback_sounds);
    field!(feedback_volume);
    field!(recording_reminder);
    field!(recording_reminder_minutes);
    field!(capture_cursor);
    field!(quality);
    field!(file_name_format);
    field!(always_game);
    field!(never_game);

    for key in table.keys() {
        if !known.contains(&key.as_str()) && !RETIRED_KEYS.contains(&key.as_str()) {
            issues.push(format!("Unknown setting `{key}` was ignored."));
        }
    }

    let screenshot_in_file = if table.contains_key("hotkey_screenshot") {
        InFile::Yes
    } else {
        InFile::No
    };
    repair(&mut cfg, defaults, screenshot_in_file, &mut issues);
    (cfg, issues)
}

/// Whether a setting was written in the file or taken from the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InFile {
    Yes,
    No,
}

/// Fixes values that parsed but are out of range, recording each repair.
fn repair(cfg: &mut Config, defaults: &Config, screenshot: InFile, issues: &mut Vec<String>) {
    let clamped = cfg
        .replay_seconds
        .clamp(REPLAY_MIN_SECONDS, REPLAY_MAX_SECONDS);
    if clamped != cfg.replay_seconds {
        issues.push(format!(
            "The replay length of {} s is out of range; it was set to {clamped} s.",
            cfg.replay_seconds
        ));
        cfg.replay_seconds = clamped;
    }
    for (hk, default, label) in [
        (
            &mut cfg.hotkey_save_clip,
            defaults.hotkey_save_clip,
            "save clip",
        ),
        (
            &mut cfg.hotkey_toggle_recording,
            defaults.hotkey_toggle_recording,
            "start/stop recording",
        ),
        (
            &mut cfg.hotkey_screenshot,
            defaults.hotkey_screenshot,
            "screenshot",
        ),
    ] {
        if let Verdict::Rejected(msg) = hotkey::check(*hk) {
            issues.push(format!(
                "The {label} hotkey cannot be used ({msg}); it was reset to the default."
            ));
            *hk = default;
        }
    }
    if matches!(
        hotkey::check_distinct(&[cfg.hotkey_save_clip, cfg.hotkey_toggle_recording]),
        Verdict::Rejected(_)
    ) {
        issues.push("Both hotkeys were the same; they were reset to their defaults.".to_owned());
        cfg.hotkey_save_clip = defaults.hotkey_save_clip;
        cfg.hotkey_toggle_recording = defaults.hotkey_toggle_recording;
    }
    let others = [cfg.hotkey_save_clip, cfg.hotkey_toggle_recording];
    if others.contains(&cfg.hotkey_screenshot) {
        // Silent for a file from before screenshots existed: the default was simply taken.
        if screenshot == InFile::Yes {
            issues.push(format!(
                "The screenshot hotkey {} was also used by another action; it was changed.",
                cfg.hotkey_screenshot
            ));
        }
        cfg.hotkey_screenshot = SCREENSHOT_FALLBACKS
            .iter()
            .filter_map(|text| text.parse::<Hotkey>().ok())
            .find(|hk| !others.contains(hk))
            .unwrap_or(defaults.hotkey_screenshot);
    }
    if cfg.output_folder.as_os_str().is_empty() || !cfg.output_folder.is_absolute() {
        if !cfg.output_folder.as_os_str().is_empty() {
            issues.push("The output folder was not a full path; using the default.".to_owned());
        }
        cfg.output_folder.clone_from(&defaults.output_folder);
    }
    if cfg.screenshots_folder.as_os_str().is_empty() || !cfg.screenshots_folder.is_absolute() {
        if !cfg.screenshots_folder.as_os_str().is_empty() {
            issues
                .push("The screenshots folder was not a full path; using the default.".to_owned());
        }
        cfg.screenshots_folder
            .clone_from(&defaults.screenshots_folder);
    }
    if cfg.feedback_volume > MAX_FEEDBACK_VOLUME {
        issues.push(format!(
            "The sound volume of {} % is out of range; it was set to {MAX_FEEDBACK_VOLUME} %.",
            cfg.feedback_volume
        ));
        cfg.feedback_volume = MAX_FEEDBACK_VOLUME;
    }
    if !REMINDER_PRESETS.contains(&cfg.recording_reminder_minutes) {
        issues.push(format!(
            "The recording reminder of {} minutes is not offered; it was set to {}.",
            cfg.recording_reminder_minutes, defaults.recording_reminder_minutes
        ));
        cfg.recording_reminder_minutes = defaults.recording_reminder_minutes;
    }
    if let Err(problem) = file_name::check(&cfg.file_name_format) {
        issues.push(format!(
            "The file name format could not be used ({problem}); it was reset to the default."
        ));
        cfg.file_name_format.clone_from(&defaults.file_name_format);
    }
    for list in [&mut cfg.always_game, &mut cfg.never_game] {
        let original = std::mem::take(list);
        for name in &original {
            if !add_exe_name(list, name) && normalize_exe_name(name).is_none() {
                issues.push(format!("Invalid program name `{name}` was removed."));
            }
        }
    }
}

/// Loads the config file at `path`. See the module docs for the fallback rules.
pub fn load(path: &Path, defaults: &Config) -> LoadOutcome {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LoadOutcome {
                config: defaults.clone(),
                issues: Vec::new(),
                backup: None,
            };
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot read config, using defaults");
            return LoadOutcome {
                config: defaults.clone(),
                issues: vec![format!(
                    "The settings file could not be read ({e}); using defaults."
                )],
                backup: None,
            };
        }
    };
    let (config, mut issues) = match std::str::from_utf8(&bytes) {
        Ok(text) => parse_lenient(text.trim_start_matches('\u{feff}'), defaults),
        Err(_) => (
            defaults.clone(),
            vec!["The settings file is not UTF-8; using defaults.".to_owned()],
        ),
    };
    let backup = if issues.is_empty() {
        None
    } else {
        for issue in &issues {
            tracing::warn!(issue = %issue, "config problem");
        }
        match backup_damaged(path, &bytes) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(error = %e, "could not back up damaged config");
                issues.push("The damaged settings file could not be backed up.".to_owned());
                None
            }
        }
    };
    LoadOutcome {
        config,
        issues,
        backup,
    }
}

/// Copies a damaged file next to itself as `config.bad-<hash>.toml`. The name depends on the
/// content, so the same damaged file is backed up once however often it is loaded.
fn backup_damaged(path: &Path, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    let dir = path.parent().context("config path has no parent")?;
    let backup = dir.join(format!("config.bad-{:016x}.toml", fnv1a(bytes)));
    if !backup.exists() {
        fs::write(&backup, bytes).with_context(|| format!("writing {}", backup.display()))?;
        tracing::info!(backup = %backup.display(), "backed up damaged config");
    }
    Ok(backup)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Writes the config atomically: temp file in the same folder, flushed to disk, then renamed over
/// the old file (`MoveFileExW` with replace semantics, via `std::fs::rename`).
pub fn save(path: &Path, config: &Config) -> anyhow::Result<()> {
    let problems = config.validate();
    anyhow::ensure!(
        problems.is_empty(),
        "invalid config: {}",
        problems.join("; ")
    );
    let dir = path.parent().context("config path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let text = config.to_toml()?;
    let tmp = path.with_extension("toml.tmp");
    {
        let mut f =
            fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    tracing::info!(path = %path.display(), "config saved");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Config {
        Config::with_defaults(DefaultFolders {
            output: PathBuf::from(r"C:\Users\Test\Videos\RadREC"),
            screenshots: PathBuf::from(r"C:\Users\Test\Pictures\RadREC Screenshots"),
        })
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rc-app-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_match_spec() {
        let d = defaults();
        assert_eq!(d.replay_seconds, 60);
        assert_eq!(d.hotkey_save_clip.to_string(), "Alt+F10");
        assert_eq!(d.hotkey_toggle_recording.to_string(), "Alt+F9");
        assert_eq!(d.hotkey_screenshot.to_string(), "Alt+F11");
        assert!(d.screenshots_folder.ends_with("RadREC Screenshots"));
        assert!(d.start_with_windows && d.feedback_sounds && d.capture_cursor);
        assert_eq!(d.quality, Quality::Medium);
        assert!(d.validate().is_empty());
        assert!(d.clips_folder().ends_with("Clips"));
        assert_eq!(d.feedback_volume, 50);
        assert_eq!(d.file_name_format, "%GAME %CCYY-%MM-%DD %hh-%mm-%ss");
    }

    #[test]
    fn a_file_from_before_volume_and_name_format_loads_cleanly() {
        let text = "replay_seconds = 30\nfeedback_sounds = true\nquality = \"high\"\n";
        let (c, issues) = parse_lenient(text, &defaults());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(c.feedback_volume, DEFAULT_FEEDBACK_VOLUME);
        assert_eq!(c.file_name_format, file_name::DEFAULT_FORMAT);
    }

    #[test]
    fn bad_volume_and_name_format_are_repaired() {
        let text = "feedback_volume = 250\nfile_name_format = \"clip %Q\"\n";
        let (c, issues) = parse_lenient(text, &defaults());
        assert_eq!(c.feedback_volume, MAX_FEEDBACK_VOLUME);
        assert_eq!(c.file_name_format, file_name::DEFAULT_FORMAT);
        assert_eq!(issues.len(), 2, "{issues:?}");
        let (c, issues) = parse_lenient("feedback_volume = -3\n", &defaults());
        assert_eq!(c.feedback_volume, DEFAULT_FEEDBACK_VOLUME);
        assert_eq!(issues.len(), 1, "{issues:?}");
        let mut c = defaults();
        c.file_name_format = "a/b".to_owned();
        assert_eq!(c.validate().len(), 1);
    }

    #[test]
    fn round_trip_through_toml() {
        let mut c = defaults();
        c.replay_seconds = 120;
        c.hotkey_save_clip = "Ctrl+Alt+F11".parse().unwrap();
        c.hotkey_screenshot = "Ctrl+Shift+F12".parse().unwrap();
        c.screenshots_folder = PathBuf::from(r"E:\Shots");
        c.quality = Quality::High;
        c.feedback_volume = 15;
        c.file_name_format = "%DD.%MM.%CCYY %hh-%mm %GAME".to_owned();
        c.always_game = vec!["game.exe".into()];
        c.never_game = vec!["obs64.exe".into(), "chrome.exe".into()];
        let text = c.to_toml().unwrap();
        let (back, issues) = parse_lenient(&text, &defaults());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(back, c);
        assert!(text.contains("hotkey_save_clip = \"Ctrl+Alt+F11\""));
        assert!(text.contains("hotkey_screenshot = \"Ctrl+Shift+F12\""));
        assert!(text.contains("quality = \"high\""));
    }

    #[test]
    fn a_file_from_before_screenshots_keeps_its_hotkeys() {
        // The user had put "save clip" on the key that is now the screenshot default.
        let text = "hotkey_save_clip = \"Alt+F11\"\nhotkey_toggle_recording = \"Alt+F12\"\n";
        let (c, issues) = parse_lenient(text, &defaults());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(c.hotkey_save_clip.to_string(), "Alt+F11");
        assert_eq!(c.hotkey_toggle_recording.to_string(), "Alt+F12");
        assert_eq!(c.hotkey_screenshot.to_string(), "Ctrl+Alt+F11");
        assert!(c.validate().is_empty());
        assert_eq!(c.screenshots_folder, defaults().screenshots_folder);

        // Written in the file and clashing: changed, and said so.
        let text = "hotkey_screenshot = \"Alt+F10\"\n";
        let (c, issues) = parse_lenient(text, &defaults());
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(c.hotkey_screenshot.to_string(), "Alt+F11");
    }

    #[test]
    fn missing_fields_take_defaults_silently() {
        let (c, issues) = parse_lenient("replay_seconds = 30\n", &defaults());
        assert!(issues.is_empty());
        assert_eq!(c.replay_seconds, 30);
        assert_eq!(c.hotkey_save_clip, defaults().hotkey_save_clip);
    }

    #[test]
    fn bad_fields_fall_back_individually() {
        let text = r#"
            replay_seconds = "lots"
            hotkey_save_clip = "Alt+Banana"
            hotkey_toggle_recording = "Ctrl+Shift+F9"
            quality = "ultra"
            capture_cursor = false
            mystery = 1
            always_game = ["Game.EXE", "notes.txt", "game.exe"]
        "#;
        let (c, issues) = parse_lenient(text, &defaults());
        assert_eq!(c.replay_seconds, 60);
        assert_eq!(c.hotkey_save_clip.to_string(), "Alt+F10");
        assert_eq!(c.hotkey_toggle_recording.to_string(), "Ctrl+Shift+F9");
        assert_eq!(c.quality, Quality::Medium);
        assert!(!c.capture_cursor);
        assert_eq!(c.always_game, vec!["game.exe".to_owned()]);
        // replay, hotkey, quality, unknown key, bad exe name
        assert_eq!(issues.len(), 5, "{issues:?}");
    }

    #[test]
    fn out_of_range_values_are_repaired() {
        let text =
            "replay_seconds = 9999\nhotkey_save_clip = \"Alt+F4\"\noutput_folder = \"relative\"\n";
        let (c, issues) = parse_lenient(text, &defaults());
        assert_eq!(c.replay_seconds, REPLAY_MAX_SECONDS);
        assert_eq!(c.hotkey_save_clip, defaults().hotkey_save_clip);
        assert_eq!(c.output_folder, defaults().output_folder);
        assert_eq!(issues.len(), 3, "{issues:?}");

        let (c, issues) = parse_lenient("hotkey_save_clip = \"Alt+F9\"\n", &defaults());
        assert_eq!(issues.len(), 1);
        assert_ne!(c.hotkey_save_clip, c.hotkey_toggle_recording);
    }

    #[test]
    fn a_retired_setting_is_ignored_without_a_complaint() {
        for value in ["true", "false", "\"yes\""] {
            let text = format!("start_elevated = {value}\nreplay_seconds = 30\n");
            let (c, issues) = parse_lenient(&text, &defaults());
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(c.replay_seconds, 30);
            assert!(!c.to_toml().unwrap().contains("start_elevated"));
        }
    }

    #[test]
    fn syntax_error_gives_defaults() {
        let (c, issues) = parse_lenient("replay_seconds = = 3\n[[[", &defaults());
        assert_eq!(c, defaults());
        assert_eq!(issues.len(), 1);
    }

    #[test]
    fn exe_name_normalization() {
        assert_eq!(
            normalize_exe_name("  Cyberpunk2077.EXE "),
            Some("cyberpunk2077.exe".into())
        );
        assert_eq!(normalize_exe_name("game.exe"), Some("game.exe".into()));
        assert_eq!(normalize_exe_name(".exe"), None);
        assert_eq!(normalize_exe_name(r"C:\Games\x.exe"), None);
        assert_eq!(normalize_exe_name("x.bat"), None);
    }

    #[test]
    fn save_then_load_and_damaged_file_is_backed_up() {
        let dir = temp_dir("save");
        let path = dir.join("config.toml");

        let missing = load(&path, &defaults());
        assert_eq!(missing.config, defaults());
        assert!(missing.issues.is_empty() && missing.backup.is_none());

        let mut c = defaults();
        c.replay_seconds = 300;
        save(&path, &c).unwrap();
        assert!(!path.with_extension("toml.tmp").exists());
        let loaded = load(&path, &defaults());
        assert_eq!(loaded.config, c);
        assert!(loaded.issues.is_empty());

        let garbage = b"\xff\xfe not toml at all [[[";
        fs::write(&path, garbage).unwrap();
        let damaged = load(&path, &defaults());
        assert_eq!(damaged.config, defaults());
        let backup = damaged.backup.unwrap();
        assert_eq!(fs::read(&backup).unwrap(), garbage);
        // The user's file itself is untouched until they save.
        assert_eq!(fs::read(&path).unwrap(), garbage);
        // Loading the same damaged file again does not create a second backup.
        let again = load(&path, &defaults());
        assert_eq!(again.backup.as_ref(), Some(&backup));
        let backups = fs::read_dir(&dir).unwrap().filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("config.bad-")
        });
        assert_eq!(backups.count(), 1);

        save(&path, &c).unwrap();
        assert_eq!(load(&path, &defaults()).config, c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_output_folder_is_probed_by_writing_to_it() {
        let dir = temp_dir("probe");
        let mut c = defaults();
        c.output_folder = dir.join("new").join("deeper");
        c.probe_output().unwrap();
        // Both folders now exist and the test files are gone.
        for sub in [c.clips_folder(), c.recordings_folder()] {
            assert_eq!(fs::read_dir(&sub).unwrap().count(), 0, "{}", sub.display());
        }
        c.screenshots_folder = dir.join("shots");
        c.probe_screenshots().unwrap();
        assert_eq!(fs::read_dir(dir.join("shots")).unwrap().count(), 0);
        // A path that runs through a file can never become a folder.
        let file = dir.join("a-file");
        fs::write(&file, b"x").unwrap();
        c.output_folder = file.join("below");
        assert!(c.probe_output().is_err());
        c.output_folder = file;
        assert!(c.probe_output().is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_rejects_invalid_config() {
        let dir = temp_dir("invalid");
        let mut c = defaults();
        c.replay_seconds = 1;
        assert!(save(&dir.join("config.toml"), &c).is_err());
        assert!(!dir.join("config.toml").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
