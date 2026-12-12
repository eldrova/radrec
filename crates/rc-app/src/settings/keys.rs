//! Changing a hotkey in a window: the field that is capturing, the key press read by
//! [`capture`], and what the user is told about the result. The settings window and the
//! welcome window both use it.
//!
//! A combination that cannot work (reserved by Windows, no modifier, registered by another
//! program) is refused next to the field and capture goes on. One that works but may clash
//! with a game or another program (Steam, AMD Adrenalin, Xbox Game Bar, plain F keys) is
//! taken, with a yellow warning the user may ignore.

use std::time::Duration;

use eframe::egui;

use super::capture::{self, Press};
use super::win;
use crate::config::Config;
use crate::hotkey::{self, Hotkey, Verdict};

/// How often a capturing hotkey field looks for the key that was pressed.
const CAPTURE_POLL: Duration = Duration::from_millis(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyField {
    SaveClip,
    ToggleRecording,
    Screenshot,
}

impl HotkeyField {
    pub fn get(self, config: &Config) -> Hotkey {
        match self {
            Self::SaveClip => config.hotkey_save_clip,
            Self::ToggleRecording => config.hotkey_toggle_recording,
            Self::Screenshot => config.hotkey_screenshot,
        }
    }

    fn set(self, config: &mut Config, hotkey: Hotkey) {
        match self {
            Self::SaveClip => config.hotkey_save_clip = hotkey,
            Self::ToggleRecording => config.hotkey_toggle_recording = hotkey,
            Self::Screenshot => config.hotkey_screenshot = hotkey,
        }
    }
}

/// The hotkey fields of one window.
#[derive(Debug)]
pub struct KeyEditor {
    capturing: Option<HotkeyField>,
    /// The hotkeys the file had when the window opened. The user saw the advice about them
    /// when they chose them, so it is not repeated.
    opened: Config,
    /// Why the last combination pressed in a field was refused.
    refusals: Vec<(HotkeyField, String)>,
    /// The window's key messages can be read (see [`capture`]).
    ready: bool,
}

impl KeyEditor {
    pub fn new(opened: &Config) -> Self {
        Self {
            capturing: None,
            opened: opened.clone(),
            refusals: Vec::new(),
            ready: false,
        }
    }

    /// Call at the start of every frame: hooks up the window's key messages once it exists,
    /// and takes the key pressed while a field captures.
    pub fn frame(&mut self, ctx: &egui::Context, draft: &mut Config) {
        if !self.ready {
            // The window exists by the first frame; until then there is nothing to subclass.
            self.ready = win::own_window().is_some_and(capture::install);
        }
        self.handle_capture(ctx, draft);
    }

    /// The configuration the window opened with.
    pub fn opened(&self) -> &Config {
        &self.opened
    }

    pub fn capturing(&self) -> Option<HotkeyField> {
        self.capturing
    }

    /// A click on a field: starts capturing, or stops when it already does. Returns a problem
    /// to show when capturing cannot start.
    pub fn toggle(&mut self, field: HotkeyField) -> Option<String> {
        if self.capturing == Some(field) {
            self.end();
            return None;
        }
        if !capture::begin() {
            return Some("The hotkey cannot be read right now.".to_owned());
        }
        self.capturing = Some(field);
        None
    }

    pub fn end(&mut self) {
        self.capturing = None;
        capture::end();
    }

    /// What to show under a field: why a combination was refused (red), and the advice about
    /// the chosen one (yellow), which is only given for a combination chosen in this window.
    pub fn notes(&self, draft: &Config, field: HotkeyField) -> (Option<&str>, Option<String>) {
        let refusal = self
            .refusals
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, note)| note.as_str());
        (refusal, self.advice(draft, field))
    }

    pub fn advice(&self, draft: &Config, field: HotkeyField) -> Option<String> {
        let current = field.get(draft);
        match hotkey::check(current) {
            Verdict::Warning(advice) if current != field.get(&self.opened) => Some(advice),
            Verdict::Ok | Verdict::Warning(_) | Verdict::Rejected(_) => None,
        }
    }

    fn refuse(&mut self, field: HotkeyField, note: String) {
        self.refusals.retain(|(f, _)| *f != field);
        self.refusals.push((field, note));
    }

    /// Takes the key press read by [`capture`] while a field is capturing.
    fn handle_capture(&mut self, ctx: &egui::Context, draft: &mut Config) {
        let Some(field) = self.capturing else { return };
        if !capture::is_active() {
            // The window lost the keyboard focus and the capture ended itself.
            self.capturing = None;
            return;
        }
        // The key messages never reach the toolkit, so nothing else wakes this window up.
        ctx.request_repaint_after(CAPTURE_POLL);
        let Some(press) = capture::take_press() else {
            return;
        };
        let hk = match press {
            Press::Cancel => {
                self.end();
                return;
            }
            Press::Unsupported => {
                // Stay in capture mode, let the user try again.
                self.refuse(field, "This key cannot be used as a hotkey.".to_owned());
                return;
            }
            Press::Hotkey(hk) => hk,
        };
        if let Verdict::Rejected(msg) = hotkey::check(hk) {
            tracing::info!(?field, hotkey = %hk, "pressed combination cannot be a hotkey");
            self.refuse(field, msg);
            return;
        }
        // Our own hotkeys are suspended while capturing, so one of them is free here.
        if win::probe_hotkey(hk) == win::Availability::TakenByAnotherProgram {
            tracing::info!(?field, hotkey = %hk, "pressed combination is taken");
            self.refuse(field, format!("{hk} is used by another program."));
            return;
        }
        tracing::info!(?field, hotkey = %hk, vk = hk.key.vk(), "hotkey captured");
        self.refusals.retain(|(f, _)| *f != field);
        field.set(draft, hk);
        self.end();
    }
}

/// Why the hotkeys cannot be saved as they are (two actions share one), if they cannot.
pub fn conflict(draft: &Config) -> Option<String> {
    match hotkey::check_distinct(&draft.hotkeys()) {
        Verdict::Rejected(msg) => Some(msg),
        Verdict::Ok | Verdict::Warning(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DefaultFolders;

    #[test]
    fn advice_is_shown_only_for_a_combination_chosen_in_this_window() {
        let defaults = Config::with_defaults(DefaultFolders::under(std::path::Path::new(r"C:\RC")));
        let f9: Hotkey = "F9".parse().unwrap();
        assert!(matches!(hotkey::check(f9), Verdict::Warning(_)));

        // Chosen now: the advice is shown.
        let editor = KeyEditor::new(&defaults);
        let mut draft = defaults.clone();
        assert_eq!(editor.advice(&draft, HotkeyField::SaveClip), None);
        HotkeyField::SaveClip.set(&mut draft, f9);
        assert!(editor.advice(&draft, HotkeyField::SaveClip).is_some());
        assert_eq!(editor.advice(&draft, HotkeyField::ToggleRecording), None);

        // Already in the file when the window opens: not repeated.
        let opened = Config {
            hotkey_save_clip: f9,
            ..defaults.clone()
        };
        let editor = KeyEditor::new(&opened);
        let mut draft = opened;
        assert_eq!(editor.advice(&draft, HotkeyField::SaveClip), None);
        // The same combination moved to another action is a new choice there.
        HotkeyField::Screenshot.set(&mut draft, f9);
        assert!(editor.advice(&draft, HotkeyField::Screenshot).is_some());
        assert!(conflict(&draft).is_some());
        assert_eq!(conflict(&defaults), None);
    }

    #[test]
    fn a_steam_key_is_a_warning_not_a_refusal() {
        // Steam's screenshot key: may be kept.
        assert!(
            matches!(hotkey::check("F12".parse().unwrap()), Verdict::Warning(w) if w.contains("Steam"))
        );
    }
}
