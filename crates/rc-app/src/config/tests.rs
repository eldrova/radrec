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
fn tonight_s_settings_load_and_repair() {
    // A file from before them: game folders on, 4 GB.
    let (c, issues) = parse_lenient("replay_seconds = 30\n", &defaults());
    assert!(issues.is_empty(), "{issues:?}");
    assert!(c.game_folders_videos && c.game_folders_screenshots);
    assert_eq!(c.replay_memory_gb, DEFAULT_REPLAY_MEMORY_GB);
    assert_eq!(c.replay_memory_limit(), 4 << 30);

    let text = "game_folders_videos = false\nreplay_memory_gb = 16\nquality = \"raw\"\n";
    let (c, issues) = parse_lenient(text, &defaults());
    assert!(issues.is_empty(), "{issues:?}");
    assert!(!c.game_folders_videos && c.game_folders_screenshots);
    assert_eq!(c.replay_memory_gb, 16);
    // The RAW level is gone: a file that still asks for it gets the highest level there is,
    // without a complaint, and is saved with that level's name.
    assert_eq!(c.quality, Quality::Extreme);
    assert!(c.to_toml().unwrap().contains("quality = \"extreme\""));

    let (c, issues) = parse_lenient("replay_memory_gb = 3\n", &defaults());
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(c.replay_memory_gb, DEFAULT_REPLAY_MEMORY_GB);

    // Volume 0 means the sounds are off.
    let (c, _) = parse_lenient("feedback_sounds = true\nfeedback_volume = 0\n", &defaults());
    assert!(!c.feedback_sounds);
    assert_eq!(c.feedback_volume, DEFAULT_FEEDBACK_VOLUME);
    assert!(c.validate().is_empty());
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
        quality = "ultimate"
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
