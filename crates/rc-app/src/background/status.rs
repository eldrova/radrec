//! What the user should see: derived into the tray icon, tooltip and menu.

use std::time::{Duration, Instant};

use crate::engine::{
    AudioCapture, AudioFallback, AudioSource, EngineState, ErrorSeverity, Picture, RecordingState,
    ReplayState,
};
use crate::paths;

use super::tray::TrayState;

/// Tooltip and menu line while the game's picture does not reach the recording. Short: the
/// tooltip is cut at 127 characters.
pub const PICTURE_HIDDEN_LINE: &str = "Game picture not recorded: use windowed mode";
/// Notification when that starts (once per game).
pub const PICTURE_HIDDEN_NOTICE: &str = "The game's picture cannot be recorded: while the game runs in \
     this fullscreen mode, recordings show only a frozen picture; audio is recorded normally. \
     To fix it, choose windowed mode in the game's display settings (not borderless \
     fullscreen).";
/// Notification for a clip saved while the picture was missing.
pub const CLIP_WITHOUT_PICTURE: &str = "Clip saved, but the game's picture could not be recorded: \
     the clip shows a frozen picture, the audio is fine. Run the game in windowed mode (not \
     borderless fullscreen).";
/// Notification for a recording that was missing the picture for some of its length.
pub const RECORDING_WITHOUT_PICTURE: &str = "Recording saved, but part of it is missing the \
     game's picture (frozen picture, the audio is fine). Run the game in windowed mode \
     (not borderless fullscreen).";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub engine: EngineState,
    pub replay_seconds: u32,
    pub last_error: Option<(String, ErrorSeverity)>,
    pub hotkey_problems: Vec<String>,
    pub picture: PictureHistory,
}

/// When the game's picture was last missing, to tell clips and recordings that lack it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PictureHistory {
    /// The game the notification was last shown for, so that leaving and re-entering the
    /// game does not repeat it.
    warned_for: Option<String>,
    /// While the picture is missing: since when. Otherwise: when it was last missing.
    missing: Option<(Instant, Option<Instant>)>,
    /// When the running recording started.
    recording_since: Option<Instant>,
}

impl PictureHistory {
    /// Takes the engine's new state; returns the notification to show, if any.
    pub fn update(
        &mut self,
        old: &EngineState,
        new: &EngineState,
        now: Instant,
    ) -> Option<&'static str> {
        // Kept after the recording stops: its file is reported finished later.
        if new.recording == RecordingState::Recording && old.recording != RecordingState::Recording
        {
            self.recording_since = Some(now);
        }
        if new.source == AudioSource::Desktop {
            self.warned_for = None;
        }
        match (old.picture, new.picture) {
            (Picture::Seen, Picture::GameHidden) => {
                self.missing = Some((now, None));
                let game = match &new.source {
                    AudioSource::Game { name } => Some(name.clone()),
                    AudioSource::Desktop => None,
                };
                if game.is_some() && self.warned_for == game {
                    return None;
                }
                self.warned_for = game;
                Some(PICTURE_HIDDEN_NOTICE)
            }
            (Picture::GameHidden, Picture::Seen) => {
                if let Some((_, end)) = &mut self.missing {
                    *end = Some(now);
                }
                None
            }
            _ => None,
        }
    }

    /// Whether the picture was missing at any time since `since`.
    pub fn missing_since(&self, since: Instant) -> bool {
        self.missing
            .is_some_and(|(_, end)| end.is_none_or(|end| end >= since))
    }

    /// Whether the picture was missing during the last `length` before `now` (a clip).
    pub fn missing_in_last(&self, length: Duration, now: Instant) -> bool {
        self.missing_since(now.checked_sub(length).unwrap_or(now))
    }

    /// Whether the picture was missing during the recording that just ended.
    pub fn missing_in_recording(&self) -> bool {
        self.recording_since
            .is_some_and(|since| self.missing_since(since))
    }

    /// A recording's file is finished. If the recording goes on (it continued in a new file),
    /// the next file starts about now; otherwise forget when it started.
    pub fn recording_finished(&mut self, recording: RecordingState, now: Instant) {
        self.recording_since = match recording {
            RecordingState::Recording => Some(now),
            RecordingState::Idle => None,
        };
    }
}

impl Status {
    pub fn tray_state(&self) -> TrayState {
        if self.last_error.is_some()
            || !self.hotkey_problems.is_empty()
            || self.engine.replay == ReplayState::Stopped
            || self.engine.picture == Picture::GameHidden
        {
            TrayState::Error
        } else if self.engine.recording == RecordingState::Recording {
            TrayState::Recording
        } else {
            TrayState::Running
        }
    }

    pub fn state_line(&self) -> String {
        match (self.engine.recording, self.engine.replay) {
            (RecordingState::Recording, _) => "● Recording".to_owned(),
            (_, ReplayState::Running) => format!(
                "Replay buffer on (last {})",
                duration_text(self.replay_seconds)
            ),
            (_, ReplayState::Starting) => "Starting…".to_owned(),
            (_, ReplayState::Stopped) => "Replay buffer stopped".to_owned(),
        }
    }

    pub fn source_line(&self) -> String {
        match (&self.engine.source, self.engine.audio) {
            (_, AudioCapture::Unavailable) => "Audio unavailable: video only".to_owned(),
            (
                AudioSource::Game { name },
                AudioCapture::SystemFallback(AudioFallback::CaptureFailed),
            ) => {
                format!("Game: {name} (its audio could not be isolated: all system audio)")
            }
            // The game's audio process ended: almost always the game closing, which the game
            // detector notices a few seconds later. Not a failure, so not worded as one.
            (
                AudioSource::Game { name },
                AudioCapture::SystemFallback(AudioFallback::ProcessExited),
            ) => {
                format!("Game: {name} (all system audio)")
            }
            (AudioSource::Game { name }, _) => format!("Game: {name}"),
            (AudioSource::Desktop, _) => "No game: all system audio".to_owned(),
        }
    }

    pub fn picture_line(&self) -> Option<&'static str> {
        (self.engine.picture == Picture::GameHidden).then_some(PICTURE_HIDDEN_LINE)
    }

    pub fn problem_line(&self) -> Option<&str> {
        self.last_error
            .as_ref()
            .map(|(message, _)| message.as_str())
            .or_else(|| self.hotkey_problems.first().map(String::as_str))
    }

    /// Tooltip text; the shell truncates it to 127 characters, so the important lines come first.
    pub fn tooltip(&self) -> String {
        let mut tip = format!("{}\n{}", paths::PRODUCT_NAME, self.state_line());
        if let Some(picture) = self.picture_line() {
            tip.push('\n');
            tip.push_str(picture);
        }
        tip.push('\n');
        tip.push_str(&self.source_line());
        if let Some(p) = self.problem_line() {
            tip.push('\n');
            tip.push_str(p);
        }
        tip
    }
}

pub fn duration_text(seconds: u32) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            engine: EngineState {
                replay: ReplayState::Running,
                ..EngineState::initial()
            },
            replay_seconds: 60,
            last_error: None,
            hotkey_problems: Vec::new(),
            picture: PictureHistory::default(),
        }
    }

    #[test]
    fn tooltip_and_state() {
        let mut s = status();
        assert_eq!(s.tray_state(), TrayState::Running);
        assert_eq!(
            s.tooltip(),
            "Record and Clip\nReplay buffer on (last 1 min)\nNo game: all system audio"
        );
        s.engine.recording = RecordingState::Recording;
        s.engine.source = AudioSource::Game {
            name: "Cyberpunk2077.exe".into(),
        };
        assert_eq!(s.tray_state(), TrayState::Recording);
        assert!(s.tooltip().contains("● Recording\nGame: Cyberpunk2077.exe"));
        s.last_error = Some((
            "The encoder could not be started.".into(),
            ErrorSeverity::Engine,
        ));
        assert_eq!(s.tray_state(), TrayState::Error);
        assert!(s.tooltip().ends_with("The encoder could not be started."));
        assert!(s.tooltip().chars().count() < 128);
    }

    #[test]
    fn audio_problems_are_shown() {
        let mut s = status();
        s.engine.audio = AudioCapture::Unavailable;
        assert_eq!(s.source_line(), "Audio unavailable: video only");
        s.engine.source = AudioSource::Game {
            name: "game.exe".into(),
        };
        s.engine.audio = AudioCapture::SystemFallback(AudioFallback::CaptureFailed);
        assert_eq!(
            s.source_line(),
            "Game: game.exe (its audio could not be isolated: all system audio)"
        );
        s.engine.audio = AudioCapture::Game;
        assert_eq!(s.source_line(), "Game: game.exe");
    }

    #[test]
    fn a_hotkey_problem_is_shown_when_nothing_worse_is() {
        let mut s = status();
        s.hotkey_problems = vec!["The hotkey Alt+F10 cannot be used.".into()];
        assert_eq!(s.tray_state(), TrayState::Error);
        assert_eq!(s.problem_line(), Some("The hotkey Alt+F10 cannot be used."));
        s.last_error = Some(("Disk dolu.".into(), ErrorSeverity::Operation));
        assert_eq!(s.problem_line(), Some("Disk dolu."));
    }

    #[test]
    fn a_missing_picture_is_shown_first_and_fits_the_tooltip() {
        let mut s = status();
        s.engine.source = AudioSource::Game {
            name: "Cyberpunk2077.exe".into(),
        };
        s.engine.picture = Picture::GameHidden;
        assert_eq!(s.tray_state(), TrayState::Error);
        assert_eq!(
            s.tooltip(),
            format!(
                "Record and Clip\nReplay buffer on (last 1 min)\n{PICTURE_HIDDEN_LINE}\nGame: \
                 Cyberpunk2077.exe"
            )
        );
        assert!(s.tooltip().chars().count() < 128);
        assert!(PICTURE_HIDDEN_NOTICE.chars().count() < 256);
        assert!(CLIP_WITHOUT_PICTURE.chars().count() < 256);
        assert!(RECORDING_WITHOUT_PICTURE.chars().count() < 256);
    }

    #[test]
    fn the_missing_picture_is_announced_once_per_game_and_remembered() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let game = |picture| EngineState {
            source: AudioSource::Game {
                name: "a.exe".into(),
            },
            picture,
            ..EngineState::initial()
        };
        let mut h = PictureHistory::default();
        let seen = game(Picture::Seen);
        let hidden = game(Picture::GameHidden);
        assert!(!h.missing_in_last(Duration::from_secs(60), s(0)));
        assert_eq!(h.update(&seen, &hidden, s(10)), Some(PICTURE_HIDDEN_NOTICE));
        assert!(h.missing_in_last(Duration::from_secs(1), s(11)));
        assert_eq!(h.update(&hidden, &seen, s(20)), None);
        // A clip of the last 30 s at 40 s contains the missing part; one of 15 s does not.
        assert!(h.missing_in_last(Duration::from_secs(30), s(40)));
        assert!(!h.missing_in_last(Duration::from_secs(15), s(40)));
        // Back into the same game: no second notification.
        assert_eq!(h.update(&seen, &hidden, s(50)), None);
        h.update(&hidden, &seen, s(55));
        // Another game, after the desktop: announced again.
        let desktop = EngineState::initial();
        h.update(&seen, &desktop, s(60));
        assert_eq!(
            h.update(&desktop, &hidden, s(70)),
            Some(PICTURE_HIDDEN_NOTICE)
        );
        // A recording that spans a missing part.
        let mut recording = hidden.clone();
        recording.recording = RecordingState::Recording;
        h.update(&hidden, &recording, s(71));
        let mut back = recording.clone();
        back.picture = Picture::Seen;
        h.update(&recording, &back, s(80));
        assert!(h.missing_in_recording());
        h.update(&back, &seen, s(90));
        assert!(h.missing_in_recording());
        h.recording_finished(RecordingState::Idle, s(91));
        assert!(!h.missing_in_recording());
    }

    #[test]
    fn a_recording_that_goes_on_in_a_new_file_is_still_watched() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let state = |recording, picture| EngineState {
            source: AudioSource::Game {
                name: "a.exe".into(),
            },
            recording,
            picture,
            ..EngineState::initial()
        };
        let mut h = PictureHistory::default();
        let idle = state(RecordingState::Idle, Picture::Seen);
        let seen = state(RecordingState::Recording, Picture::Seen);
        let hidden = state(RecordingState::Recording, Picture::GameHidden);
        h.update(&idle, &seen, s(0));
        // The first file is finished while the recording goes on in a second one.
        h.recording_finished(RecordingState::Recording, s(100));
        assert!(!h.missing_in_recording());
        h.update(&seen, &hidden, s(120));
        h.update(&hidden, &seen, s(130));
        assert!(
            h.missing_in_recording(),
            "the second file lacks the picture"
        );
        h.recording_finished(RecordingState::Recording, s(200));
        assert!(!h.missing_in_recording(), "the third file does not");
    }

    #[test]
    fn a_game_whose_process_ended_is_not_reported_as_a_failure() {
        let mut s = status();
        s.engine.source = AudioSource::Game {
            name: "Cyberpunk 2077".into(),
        };
        s.engine.audio = AudioCapture::SystemFallback(AudioFallback::ProcessExited);
        assert_eq!(s.source_line(), "Game: Cyberpunk 2077 (all system audio)");
        assert!(!s.tooltip().contains("could not be isolated"));
        assert_eq!(s.tray_state(), TrayState::Running);
        assert_eq!(s.problem_line(), None);
        assert!(s.tooltip().chars().count() < 128);
        // A real failure keeps saying so.
        s.engine.audio = AudioCapture::SystemFallback(AudioFallback::CaptureFailed);
        assert_eq!(
            s.source_line(),
            "Game: Cyberpunk 2077 (its audio could not be isolated: all system audio)"
        );
        assert!(s.tooltip().chars().count() < 128);
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(15), "15 s");
        assert_eq!(duration_text(120), "2 min");
        assert_eq!(duration_text(90), "90 s");
    }
}
