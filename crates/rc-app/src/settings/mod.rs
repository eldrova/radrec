//! Settings mode (`--settings`): a short-lived process showing one compact dark window. It edits
//! the config file and tells the background process to reload it. Only this process loads the GUI
//! toolkit (eframe/egui with the glow renderer).

mod capture;
mod programs;
mod win;

use std::path::PathBuf;
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use crate::autostart;
use crate::config::{
    self, Config, Quality, REPLAY_MAX_SECONDS, REPLAY_MIN_SECONDS, REPLAY_PRESETS,
};
use crate::hotkey::{self, Verdict};
use crate::ipc::{self, Command, Delivery};
use crate::paths;
use capture::Press;
use programs::{RunningProgram, running_programs};

const WARN: Color32 = Color32::from_rgb(0xF5, 0xB0, 0x41);
const BAD: Color32 = Color32::from_rgb(0xF2, 0x6B, 0x5B);
const GOOD: Color32 = Color32::from_rgb(0x6C, 0xD1, 0x8C);

/// How often a capturing hotkey field looks for the key that was pressed.
const CAPTURE_POLL: Duration = Duration::from_millis(30);

/// `RC_SETTINGS_AT=X,Y` (only in a `diagnostics` build) puts the window's top-left corner there
/// and shows it without taking the focus. Only for tests, which must keep their windows off the
/// monitor the user is working on.
fn test_position() -> Option<[f32; 2]> {
    #[cfg(feature = "diagnostics")]
    {
        let text = std::env::var("RC_SETTINGS_AT").ok()?;
        let (x, y) = text.split_once(',')?;
        Some([x.trim().parse().ok()?, y.trim().parse().ok()?])
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        None
    }
}

/// The RadREC logo at 64 x 64, straight-alpha RGBA, made by `build.rs`.
const WINDOW_ICON: &[u8; 64 * 64 * 4] =
    include_bytes!(concat!(env!("OUT_DIR"), "/window_icon.rgba"));

/// Runs the settings window until it is closed. The caller holds the single-instance mutex.
pub fn run() -> anyhow::Result<()> {
    let config_path = paths::config_file()?;
    let default_output = paths::default_output_folder()?;
    let outcome = config::load(&config_path, &Config::with_defaults(default_output));

    let icon = egui::IconData {
        rgba: WINDOW_ICON.to_vec(),
        width: 64,
        height: 64,
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(ipc::SETTINGS_TITLE)
        .with_inner_size([470.0, 700.0])
        .with_min_inner_size([470.0, 420.0])
        .with_maximize_button(false)
        .with_icon(icon);
    let at = test_position();
    if let Some(at) = at {
        viewport = viewport.with_position(at).with_active(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        centered: at.is_none(),
        ..Default::default()
    };
    let app = SettingsApp::new(config_path, outcome);
    eframe::run_native(
        "RadREC.Settings",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
            cc.egui_ctx.global_style_mut(|s| {
                s.spacing.item_spacing = egui::vec2(8.0, 6.0);
                s.spacing.button_padding = egui::vec2(8.0, 3.0);
            });
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("settings window failed: {e}"))?;
    tracing::info!("settings closed");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    SaveClip,
    ToggleRecording,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Good,
    Warn,
    Bad,
}

impl Tone {
    fn color(self) -> Color32 {
        match self {
            Self::Good => GOOD,
            Self::Warn => WARN,
            Self::Bad => BAD,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameList {
    Always,
    Never,
}

struct SettingsApp {
    config_path: PathBuf,
    saved: Config,
    draft: Config,
    load_issues: Vec<String>,
    /// The file on disk is not what `saved` says: it loaded with problems. Saving writes a
    /// clean file even if the user changed nothing.
    needs_rewrite: bool,
    /// Why the recordings folder cannot be used, shown next to the field.
    folder_error: Option<String>,
    capturing: Option<HotkeyField>,
    /// Result of probing a newly captured combination: field and message.
    probe_notes: Vec<(HotkeyField, String)>,
    custom_replay: bool,
    new_entry: [String; 2],
    running: Option<Vec<RunningProgram>>,
    status: Option<(String, Tone)>,
    confirm_close: bool,
    allow_close: bool,
    /// The window's key messages can be read (see [`capture`]).
    capture_ready: bool,
}

impl SettingsApp {
    fn new(config_path: PathBuf, outcome: config::LoadOutcome) -> Self {
        let custom_replay = !REPLAY_PRESETS.contains(&outcome.config.replay_seconds);
        Self {
            config_path,
            saved: outcome.config.clone(),
            draft: outcome.config,
            needs_rewrite: !outcome.issues.is_empty(),
            load_issues: outcome.issues,
            folder_error: None,
            capturing: None,
            probe_notes: Vec::new(),
            custom_replay,
            new_entry: [String::new(), String::new()],
            running: None,
            status: None,
            confirm_close: false,
            allow_close: false,
            capture_ready: false,
        }
    }

    /// The user changed something that is not saved yet.
    fn changed(&self) -> bool {
        self.draft != self.saved
    }

    /// Saving would change the file: there are unsaved changes, or the file loaded with
    /// problems and should be replaced by a clean one.
    fn can_save(&self) -> bool {
        self.changed() || self.needs_rewrite
    }

    fn start_capture(&mut self, field: HotkeyField) {
        if !capture::begin() {
            self.status = Some(("The hotkey cannot be read right now.".to_owned(), Tone::Bad));
            return;
        }
        self.capturing = Some(field);
    }

    fn end_capture(&mut self) {
        self.capturing = None;
        capture::end();
    }

    fn set_note(&mut self, field: HotkeyField, note: String) {
        self.probe_notes.retain(|(f, _)| *f != field);
        self.probe_notes.push((field, note));
    }

    /// Takes the key press read by [`capture`] while a hotkey field is capturing.
    fn handle_capture(&mut self, ctx: &egui::Context) {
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
                self.end_capture();
                return;
            }
            Press::Unsupported => {
                // Stay in capture mode, let the user try again.
                self.set_note(field, "This key cannot be used as a hotkey.".to_owned());
                return;
            }
            Press::Hotkey(hk) => hk,
        };
        if let Verdict::Rejected(msg) = hotkey::check(hk) {
            tracing::info!(?field, hotkey = %hk, "pressed combination cannot be a hotkey");
            self.set_note(field, msg);
            return;
        }
        if win::probe_hotkey(hk) == win::Availability::TakenByAnotherProgram {
            tracing::info!(?field, hotkey = %hk, "pressed combination is taken");
            self.set_note(field, format!("{hk} is used by another program."));
            return;
        }
        tracing::info!(?field, hotkey = %hk, vk = hk.key.vk(), "hotkey captured");
        self.probe_notes.retain(|(f, _)| *f != field);
        match field {
            HotkeyField::SaveClip => self.draft.hotkey_save_clip = hk,
            HotkeyField::ToggleRecording => self.draft.hotkey_toggle_recording = hk,
        }
        self.end_capture();
    }

    fn save(&mut self) {
        if let Some(problem) = self.draft.validate().into_iter().next() {
            self.status = Some((problem, Tone::Bad));
            return;
        }
        // Found out now, next to the field, instead of later when a clip cannot be written.
        if let Err(e) = self.draft.probe_output() {
            tracing::warn!(folder = %self.draft.output_folder.display(), error = %e, "output folder is not usable");
            self.folder_error = Some(format!("Cannot write to this folder: {e}"));
            self.status = Some((
                "Not saved: the output folder cannot be used.".to_owned(),
                Tone::Bad,
            ));
            return;
        }
        self.folder_error = None;
        if let Err(e) = config::save(&self.config_path, &self.draft) {
            tracing::error!(error = %e, "saving config failed");
            self.status = Some((format!("Could not save: {e}"), Tone::Bad));
            return;
        }
        self.saved.clone_from(&self.draft);
        self.needs_rewrite = false;
        self.load_issues.clear();
        // Also done by the background process when it reloads; done here as well so that it
        // holds when that process is not running.
        let autostart = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|exe| autostart::sync(&self.saved, &exe));
        if let Err(e) = &autostart {
            tracing::error!(error = %e, "cannot update autostart");
        }
        self.status = Some(match (autostart, ipc::send(Command::ReloadConfig)) {
            (Err(_), _) => (
                "Saved, but the start with Windows setting could not be applied.".to_owned(),
                Tone::Warn,
            ),
            (Ok(()), Ok(Delivery::Sent)) => ("Saved and applied.".to_owned(), Tone::Good),
            (Ok(()), Ok(Delivery::NoBackground)) => (
                "Saved. The background app is not running; it will apply the settings when it starts.".to_owned(),
                Tone::Warn,
            ),
            (Ok(()), Err(e)) => (
                format!("Saved, but the settings could not be sent to the app: {e}"),
                Tone::Warn,
            ),
        });
    }

    fn section(ui: &mut egui::Ui, title: &str) {
        ui.add_space(6.0);
        ui.label(RichText::new(title).strong().size(15.0));
        ui.separator();
    }

    fn replay_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Replay buffer");
        ui.label("Length of a saved clip:");
        ui.horizontal_wrapped(|ui| {
            for s in REPLAY_PRESETS {
                let selected = !self.custom_replay && self.draft.replay_seconds == s;
                let text = if s >= 60 {
                    format!("{} min", s / 60)
                } else {
                    format!("{s} s")
                };
                if ui.selectable_label(selected, text).clicked() {
                    self.custom_replay = false;
                    self.draft.replay_seconds = s;
                }
            }
            if ui.selectable_label(self.custom_replay, "Custom").clicked() {
                self.custom_replay = true;
            }
            if self.custom_replay {
                ui.add(
                    egui::DragValue::new(&mut self.draft.replay_seconds)
                        .range(REPLAY_MIN_SECONDS..=REPLAY_MAX_SECONDS)
                        .suffix(" s"),
                );
            }
        });
    }

    fn hotkey_row(&mut self, ui: &mut egui::Ui, field: HotkeyField, label: &str) {
        let current = match field {
            HotkeyField::SaveClip => self.draft.hotkey_save_clip,
            HotkeyField::ToggleRecording => self.draft.hotkey_toggle_recording,
        };
        ui.label(label);
        let capturing = self.capturing == Some(field);
        let text = if capturing {
            RichText::new("Press the keys…  (Esc: cancel)").color(WARN)
        } else {
            RichText::new(current.to_string()).monospace()
        };
        let response = ui.add_sized([190.0, 22.0], egui::Button::new(text).selected(capturing));
        if response.clicked() {
            if capturing {
                self.end_capture();
            } else {
                self.start_capture(field);
            }
        }
        ui.end_row();
        let warning = match hotkey::check(current) {
            Verdict::Warning(w) => Some(w),
            Verdict::Ok | Verdict::Rejected(_) => None,
        };
        let notes = self
            .probe_notes
            .iter()
            .filter(|(f, _)| *f == field)
            .map(|(_, m)| (m.as_str(), Tone::Bad))
            .chain(warning.as_deref().map(|w| (w, Tone::Warn)));
        for (note, tone) in notes {
            ui.label("");
            ui.add(egui::Label::new(RichText::new(note).size(12.0).color(tone.color())).wrap());
            ui.end_row();
        }
    }

    fn hotkey_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Hotkeys");
        egui::Grid::new("hotkeys")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                self.hotkey_row(ui, HotkeyField::SaveClip, "Save clip");
                self.hotkey_row(ui, HotkeyField::ToggleRecording, "Start / stop recording");
            });
        if let Verdict::Rejected(msg) = hotkey::check_pair(
            self.draft.hotkey_save_clip,
            self.draft.hotkey_toggle_recording,
        ) {
            ui.label(RichText::new(msg).size(12.0).color(BAD));
        }
    }

    fn output_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Output folder");
        ui.horizontal(|ui| {
            let mut text = self.draft.output_folder.display().to_string();
            let edit = ui.add(egui::TextEdit::singleline(&mut text).desired_width(290.0));
            if edit.changed() {
                self.draft.output_folder = PathBuf::from(text);
                self.folder_error = None;
            }
            if ui.button("Browse…").clicked() {
                match win::pick_folder(&self.draft.output_folder) {
                    Ok(Some(p)) => {
                        self.draft.output_folder = p;
                        self.folder_error = None;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.status = Some((format!("Could not choose the folder: {e}"), Tone::Bad))
                    }
                }
            }
        });
        if let Some(error) = &self.folder_error {
            ui.label(RichText::new(error).size(12.0).color(BAD));
        }
        ui.label(
            RichText::new(format!(
                "Clips: {}\\<game>\\   Recordings: {}\\<game>\\",
                config::CLIPS_SUBFOLDER,
                config::RECORDINGS_SUBFOLDER
            ))
            .size(12.0)
            .weak(),
        );
    }

    fn general_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "General");
        egui::Grid::new("quality")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Quality");
                egui::ComboBox::from_id_salt("quality_combo")
                    .selected_text(self.draft.quality.label())
                    .width(190.0)
                    .show_ui(ui, |ui| {
                        for q in Quality::ALL {
                            ui.selectable_value(&mut self.draft.quality, q, q.label());
                        }
                    });
                ui.end_row();
            });
        ui.checkbox(&mut self.draft.capture_cursor, "Include the mouse cursor");
        ui.checkbox(
            &mut self.draft.feedback_sounds,
            "Notify when a clip is saved and when a recording starts or stops (a sound in games, a short notice on the desktop)",
        );
        ui.checkbox(&mut self.draft.start_with_windows, "Start with Windows");
    }

    fn game_list(&mut self, ui: &mut egui::Ui, which: GameList) {
        let (title, idx) = match which {
            GameList::Always => ("Always treat as a game", 0),
            GameList::Never => ("Never treat as a game", 1),
        };
        ui.label(RichText::new(title).strong());
        let list = match which {
            GameList::Always => &mut self.draft.always_game,
            GameList::Never => &mut self.draft.never_game,
        };
        if list.is_empty() {
            ui.label(RichText::new("(empty)").size(12.0).weak());
        }
        let mut remove = None;
        for (i, name) in list.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Remove from the list")
                    .clicked()
                {
                    remove = Some(i);
                }
                ui.label(RichText::new(name).monospace());
            });
        }
        if let Some(i) = remove {
            list.remove(i);
        }
        ui.horizontal(|ui| {
            let Some(entry) = self.new_entry.get_mut(idx) else {
                return;
            };
            let edit = ui.add(
                egui::TextEdit::singleline(entry)
                    .hint_text("game.exe")
                    .desired_width(ui.available_width() - 52.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Add").clicked() || enter) && !entry.is_empty() {
                if config::add_exe_name(list, entry) {
                    entry.clear();
                } else {
                    self.status = Some((
                        "Enter a valid program name (e.g. game.exe).".to_owned(),
                        Tone::Bad,
                    ));
                }
            }
        });
        ui.horizontal(|ui| {
            let running = &mut self.running;
            ui.menu_button("From running programs…", |ui| {
                let programs = running.get_or_insert_with(running_programs);
                if programs.is_empty() {
                    ui.label("No program with an open window was found.");
                }
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        for program in programs.iter() {
                            if ui.button(&program.label).clicked() {
                                config::add_exe_name(list, &program.exe);
                                ui.close();
                            }
                        }
                    });
            });
        });
    }

    fn games_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Game detection");
        ui.label(
            RichText::new(
                "When a game is detected only its audio is recorded; otherwise all system audio is.",
            )
            .size(12.0)
            .weak(),
        );
        ui.columns(2, |cols| {
            if let [left, right] = cols {
                self.game_list(left, GameList::Always);
                self.game_list(right, GameList::Never);
            }
        });
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let changed = self.changed();
            let can_save = self.can_save();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save =
                    ui.add_enabled(can_save, egui::Button::new(RichText::new("Save").strong()));
                if save.clicked() {
                    self.end_capture();
                    self.save();
                }
                if ui
                    .add_enabled(changed, egui::Button::new("Cancel"))
                    .clicked()
                {
                    self.end_capture();
                    self.draft.clone_from(&self.saved);
                    self.custom_replay = !REPLAY_PRESETS.contains(&self.draft.replay_seconds);
                    self.folder_error = None;
                    self.status = None;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if let Some((text, tone)) = self
                        .status
                        .as_ref()
                        .filter(|(_, t)| !can_save || *t != Tone::Good)
                    {
                        ui.label(RichText::new(text).size(12.0).color(tone.color()));
                    } else if changed {
                        ui.label(
                            RichText::new("There are unsaved changes.")
                                .size(12.0)
                                .weak(),
                        );
                    } else if can_save {
                        ui.label(
                            RichText::new("Save writes the corrected settings file.")
                                .size(12.0)
                                .weak(),
                        );
                    }
                });
            });
        });
        ui.add_space(2.0);
    }

    /// A close request (the close button, or the application quitting): with unsaved changes it
    /// is held back and the user is asked. Runs in [`eframe::App::logic`], which also runs while
    /// the window is minimised (then no `ui` pass runs, and a close request handled only there
    /// would close the window and lose the changes without asking).
    fn on_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.changed() && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.confirm_close {
                tracing::info!("close requested with unsaved changes; asking");
                self.confirm_close = true;
            }
            if ctx.input(|i| i.viewport().minimized) == Some(true) {
                // The question is shown in the window, so it must be seen.
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
        } else {
            self.end_capture();
        }
    }

    /// The question about unsaved changes, while it is open.
    fn close_question(&mut self, ctx: &egui::Context) {
        if !self.confirm_close {
            return;
        }
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("confirm_close")).show(ctx, |ui| {
            ui.label("There are unsaved changes.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Save and close").clicked() {
                    choice = Some(0);
                }
                if ui.button("Close without saving").clicked() {
                    choice = Some(1);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(2);
                }
            });
        });
        match choice {
            Some(0) => {
                self.save();
                self.confirm_close = false;
                if !self.changed() {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Some(1) => {
                self.confirm_close = false;
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(_) => self.confirm_close = false,
            None => {}
        }
    }
}

impl eframe::App for SettingsApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.on_close_request(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.capture_ready {
            // The window exists by the first frame; until then there is nothing to subclass.
            self.capture_ready = win::own_window().is_some_and(capture::install);
        }
        self.handle_capture(&ctx);
        self.close_question(&ctx);

        egui::Panel::bottom("bottom").show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                if !self.load_issues.is_empty() {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x3A, 0x2E, 0x14))
                        .inner_margin(6.0)
                        .corner_radius(4.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new("The settings file had problems; these settings were reset to their defaults:").color(WARN));
                            for issue in &self.load_issues {
                                ui.label(RichText::new(format!("• {issue}")).size(12.0));
                            }
                        });
                }
                self.replay_section(ui);
                self.hotkey_section(ui);
                self.output_section(ui);
                self.general_section(ui);
                self.games_section(ui);
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.end_capture();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(outcome: config::LoadOutcome) -> SettingsApp {
        SettingsApp::new(PathBuf::from(r"C:\nowhere\config.toml"), outcome)
    }

    fn defaults() -> Config {
        Config::with_defaults(PathBuf::from(r"C:\Videos\RC"))
    }

    /// Runs the logic pass eframe runs for a minimised window (no `ui` pass), with a close
    /// request, and returns the commands for the window.
    fn close_while_minimised(a: &mut SettingsApp) -> Vec<egui::ViewportCommand> {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                events: vec![egui::ViewportEvent::Close],
                minimized: Some(true),
                ..Default::default()
            },
        );
        let output = ctx.run_logic(&input, |ctx| a.on_close_request(ctx));
        output
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn closing_with_unsaved_changes_asks_even_while_minimised() {
        let outcome = || config::LoadOutcome {
            config: defaults(),
            issues: Vec::new(),
            backup: None,
        };
        let mut a = app(outcome());
        a.draft.replay_seconds = 30;
        let commands = close_while_minimised(&mut a);
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(commands.contains(&egui::ViewportCommand::Minimized(false)));
        assert!(a.confirm_close);

        // Without changes the window just closes.
        let mut a = app(outcome());
        assert!(close_while_minimised(&mut a).is_empty());
        assert!(!a.confirm_close);
    }

    #[test]
    fn a_clean_file_can_be_saved_only_after_a_change() {
        let mut a = app(config::LoadOutcome {
            config: defaults(),
            issues: Vec::new(),
            backup: None,
        });
        assert!(!a.changed() && !a.can_save());
        a.draft.replay_seconds = 30;
        assert!(a.changed() && a.can_save());
        a.draft.replay_seconds = a.saved.replay_seconds;
        assert!(!a.changed() && !a.can_save());
    }

    #[test]
    fn a_file_that_loaded_with_problems_can_be_saved_at_once() {
        let (config, issues) = config::parse_lenient("quality = \"ultra\"\n", &defaults());
        assert_eq!(issues.len(), 1);
        let a = app(config::LoadOutcome {
            config,
            issues,
            backup: None,
        });
        // Nothing to revert and no reason to ask before closing, but Save is offered.
        assert!(!a.changed());
        assert!(a.can_save());
    }

    #[test]
    fn a_retired_setting_alone_does_not_ask_for_a_save() {
        let (config, issues) = config::parse_lenient("start_elevated = true\n", &defaults());
        let a = app(config::LoadOutcome {
            config,
            issues,
            backup: None,
        });
        assert!(a.load_issues.is_empty());
        assert!(!a.can_save());
    }
}
