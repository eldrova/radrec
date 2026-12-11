//! What the user should see: derived into the tray icon, tooltip and menu.

use crate::engine::{
    AudioCapture, AudioSource, EngineState, ErrorSeverity, RecordingState, ReplayState,
};
use crate::paths;

use super::tray::TrayState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub engine: EngineState,
    pub replay_seconds: u32,
    pub last_error: Option<(String, ErrorSeverity)>,
    pub hotkey_problems: Vec<String>,
}

impl Status {
    pub fn tray_state(&self) -> TrayState {
        if self.last_error.is_some()
            || !self.hotkey_problems.is_empty()
            || self.engine.replay == ReplayState::Stopped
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
            (RecordingState::Recording, _) => "● Kayıt sürüyor".to_owned(),
            (_, ReplayState::Running) => format!(
                "Anlık kayıt açık (son {})",
                duration_text(self.replay_seconds)
            ),
            (_, ReplayState::Starting) => "Başlatılıyor…".to_owned(),
            (_, ReplayState::Stopped) => "Anlık kayıt durdu".to_owned(),
        }
    }

    pub fn source_line(&self) -> String {
        match (&self.engine.source, self.engine.audio) {
            (_, AudioCapture::Unavailable) => "Ses kaydedilemiyor: yalnızca görüntü".to_owned(),
            (AudioSource::Game { name }, AudioCapture::SystemFallback(_)) => {
                format!("Oyun: {name} (sesi ayrılamadı: tüm sistem sesi)")
            }
            (AudioSource::Game { name }, _) => format!("Oyun: {name}"),
            (AudioSource::Desktop, _) => "Oyun yok: tüm sistem sesi".to_owned(),
        }
    }

    pub fn problem_line(&self) -> Option<&str> {
        self.last_error
            .as_ref()
            .map(|(message, _)| message.as_str())
            .or_else(|| self.hotkey_problems.first().map(String::as_str))
    }

    /// Tooltip text; the shell truncates it to 127 characters, so the important lines come first.
    pub fn tooltip(&self) -> String {
        let mut tip = format!(
            "{}\n{}\n{}",
            paths::PRODUCT_NAME,
            self.state_line(),
            self.source_line()
        );
        if let Some(p) = self.problem_line() {
            tip.push('\n');
            tip.push_str(p);
        }
        tip
    }
}

pub fn duration_text(seconds: u32) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} dk", seconds / 60)
    } else {
        format!("{seconds} sn")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::AudioFallback;

    fn status() -> Status {
        Status {
            engine: EngineState {
                replay: ReplayState::Running,
                ..EngineState::initial()
            },
            replay_seconds: 60,
            last_error: None,
            hotkey_problems: Vec::new(),
        }
    }

    #[test]
    fn tooltip_and_state() {
        let mut s = status();
        assert_eq!(s.tray_state(), TrayState::Running);
        assert_eq!(
            s.tooltip(),
            "Record and Clip\nAnlık kayıt açık (son 1 dk)\nOyun yok: tüm sistem sesi"
        );
        s.engine.recording = RecordingState::Recording;
        s.engine.source = AudioSource::Game {
            name: "Cyberpunk2077.exe".into(),
        };
        assert_eq!(s.tray_state(), TrayState::Recording);
        assert!(
            s.tooltip()
                .contains("● Kayıt sürüyor\nOyun: Cyberpunk2077.exe")
        );
        s.last_error = Some(("Kodlayıcı başlatılamadı.".into(), ErrorSeverity::Engine));
        assert_eq!(s.tray_state(), TrayState::Error);
        assert!(s.tooltip().ends_with("Kodlayıcı başlatılamadı."));
        assert!(s.tooltip().chars().count() < 128);
    }

    #[test]
    fn audio_problems_are_shown() {
        let mut s = status();
        s.engine.audio = AudioCapture::Unavailable;
        assert_eq!(s.source_line(), "Ses kaydedilemiyor: yalnızca görüntü");
        s.engine.source = AudioSource::Game {
            name: "oyun.exe".into(),
        };
        s.engine.audio = AudioCapture::SystemFallback(AudioFallback::CaptureFailed);
        assert_eq!(
            s.source_line(),
            "Oyun: oyun.exe (sesi ayrılamadı: tüm sistem sesi)"
        );
        s.engine.audio = AudioCapture::Game;
        assert_eq!(s.source_line(), "Oyun: oyun.exe");
    }

    #[test]
    fn a_hotkey_problem_is_shown_when_nothing_worse_is() {
        let mut s = status();
        s.hotkey_problems = vec!["Alt+F10 kısayolu kullanılamıyor.".into()];
        assert_eq!(s.tray_state(), TrayState::Error);
        assert_eq!(s.problem_line(), Some("Alt+F10 kısayolu kullanılamıyor."));
        s.last_error = Some(("Disk dolu.".into(), ErrorSeverity::Operation));
        assert_eq!(s.problem_line(), Some("Disk dolu."));
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(15), "15 sn");
        assert_eq!(duration_text(120), "2 dk");
        assert_eq!(duration_text(90), "90 sn");
    }
}
