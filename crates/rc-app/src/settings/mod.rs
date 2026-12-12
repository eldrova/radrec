//! Settings mode (`--settings`): a short-lived process showing one compact dark window. It edits
//! the config file and tells the background process to reload it. Only this process loads the GUI
//! toolkit (eframe/egui with the glow renderer). The look lives in [`theme`].

mod capture;
mod programs;
mod sections;
pub mod theme;
pub mod welcome;
mod win;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};

use crate::autostart;
use crate::config::{self, Config, REPLAY_PRESETS};
use crate::hotkey::{self, Verdict};
use crate::ipc::{self, Command, Delivery};
use crate::paths;
use capture::Press;
use programs::RunningProgram;
use theme::Tone;

/// How often a capturing hotkey field looks for the key that was pressed.
const CAPTURE_POLL: Duration = Duration::from_millis(30);

/// The RadREC logo at 64 x 64, straight-alpha RGBA, made by `build.rs`.
const WINDOW_ICON: &[u8; 64 * 64 * 4] =
    include_bytes!(concat!(env!("OUT_DIR"), "/window_icon.rgba"));

/// What the settings and editor windows share: the logo, the glow renderer and a centred
/// place. A test names another place in `test_variable` (see [`crate::test_position`]); the
/// window is then shown there without taking the focus.
pub fn native_options(
    viewport: egui::ViewportBuilder,
    test_variable: &str,
) -> eframe::NativeOptions {
    let mut viewport = viewport.with_icon(egui::IconData {
        rgba: WINDOW_ICON.to_vec(),
        width: 64,
        height: 64,
    });
    let at = crate::test_position::<f32>(test_variable);
    if let Some(at) = at {
        viewport = viewport.with_position(at).with_active(false);
    }
    eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        centered: at.is_none(),
        ..Default::default()
    }
}

/// How long the record button counts down.
const COUNTDOWN: Duration = Duration::from_secs(3);
const CLOSE_ANIMATION: Duration = Duration::from_millis(250);
/// The countdown ran out: the recording starts once the window has closed.
static START_RECORDING: AtomicBool = AtomicBool::new(false);

/// Runs the settings window until it is closed. The caller holds the single-instance mutex.
pub fn run() -> anyhow::Result<()> {
    let config_path = paths::config_file()?;
    let default_output = paths::default_output_folder()?;
    let outcome = config::load(&config_path, &Config::with_defaults(default_output));

    let viewport = egui::ViewportBuilder::default()
        .with_title(ipc::SETTINGS_TITLE)
        .with_inner_size([540.0, 760.0])
        .with_min_inner_size([480.0, 460.0])
        .with_maximize_button(false);
    let options = native_options(viewport, "RC_SETTINGS_AT");
    let app = SettingsApp::new(config_path, outcome);
    eframe::run_native(
        "RadREC.Settings",
        options,
        Box::new(|cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("settings window failed: {e}"))?;
    tracing::info!("settings closed");
    if START_RECORDING.load(Ordering::Relaxed) {
        // The window is gone, but its closing animation is still on the screen.
        std::thread::sleep(CLOSE_ANIMATION);
        ipc::send(Command::StartRecording)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    SaveClip,
    ToggleRecording,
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
    /// The hotkeys the file had when this window opened (save clip, toggle recording). The
    /// user saw the advice about them when they chose them, so it is not repeated.
    opened_hotkeys: (hotkey::Hotkey, hotkey::Hotkey),
    /// Result of probing a newly captured combination: field and message.
    probe_notes: Vec<(HotkeyField, String)>,
    custom_replay: bool,
    new_entry: [String; 2],
    running: Option<Vec<RunningProgram>>,
    status: Option<(String, Tone)>,
    /// When the record button's countdown ends.
    countdown: Option<Instant>,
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
            opened_hotkeys: (
                outcome.config.hotkey_save_clip,
                outcome.config.hotkey_toggle_recording,
            ),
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
            countdown: None,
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

    /// The hotkey a field shows.
    fn hotkey(&self, field: HotkeyField) -> hotkey::Hotkey {
        match field {
            HotkeyField::SaveClip => self.draft.hotkey_save_clip,
            HotkeyField::ToggleRecording => self.draft.hotkey_toggle_recording,
        }
    }

    /// The advice about a field's hotkey (it may clash with a game or another program), only
    /// for a combination chosen in this window: once the window is opened again the choice is
    /// taken as made and the advice is gone.
    fn hotkey_advice(&self, field: HotkeyField) -> Option<String> {
        let current = self.hotkey(field);
        let opened = match field {
            HotkeyField::SaveClip => self.opened_hotkeys.0,
            HotkeyField::ToggleRecording => self.opened_hotkeys.1,
        };
        match hotkey::check(current) {
            Verdict::Warning(advice) if current != opened => Some(advice),
            Verdict::Ok | Verdict::Warning(_) | Verdict::Rejected(_) => None,
        }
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
            ui.set_max_width(380.0);
            ui.label(
                RichText::new("Save your changes?")
                    .font(theme::semibold(theme::TEXT_TITLE))
                    .color(theme::TEXT),
            );
            ui.label(theme::muted(
                "The settings window is closing with unsaved changes.",
            ));
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::primary_button(ui, "Save and close", theme::Press::Allowed).clicked() {
                    choice = Some(0);
                }
                if theme::button(ui, "Don't save", theme::Press::Allowed).clicked() {
                    choice = Some(1);
                }
                if theme::button(ui, "Cancel", theme::Press::Allowed).clicked() {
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

        let margin = egui::Margin::symmetric(16, 0);
        // A fixed-height bar whose buttons sit exactly in its middle. Only the panel's own
        // separator draws the top edge: a frame stroke would add a second line there and draw
        // the window's sides and bottom as well.
        egui::Panel::bottom("bottom")
            .resizable(false)
            .exact_size(theme::ACTION_BAR_HEIGHT)
            .show_separator_line(true)
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(margin))
            .show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin {
                left: margin.left,
                right: margin.right,
                top: 14,
                bottom: 0,
            }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = theme::GAP;
                        if !self.load_issues.is_empty() {
                            theme::banner(
                                ui,
                                Tone::Warn,
                                "The settings file had problems; these settings were reset to their defaults:",
                                &self.load_issues,
                            );
                        }
                        self.replay_section(ui);
                        self.hotkey_section(ui);
                        self.record_section(ui);
                        self.output_section(ui);
                        self.general_section(ui);
                        self.games_section(ui);
                        ui.add_space(4.0);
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
    fn hotkey_advice_is_shown_only_for_a_combination_chosen_in_this_window() {
        let f9: hotkey::Hotkey = "F9".parse().unwrap();
        assert!(matches!(hotkey::check(f9), Verdict::Warning(_)));
        let outcome = |config| config::LoadOutcome {
            config,
            issues: Vec::new(),
            backup: None,
        };

        // Chosen now: the advice is shown, and stays after saving while the window is open.
        let mut a = app(outcome(defaults()));
        assert_eq!(a.hotkey_advice(HotkeyField::SaveClip), None);
        a.draft.hotkey_save_clip = f9;
        assert!(a.hotkey_advice(HotkeyField::SaveClip).is_some());
        assert_eq!(a.hotkey_advice(HotkeyField::ToggleRecording), None);
        a.saved.clone_from(&a.draft);
        assert!(a.hotkey_advice(HotkeyField::SaveClip).is_some());

        // Already in the file when the window opens: not repeated.
        let mut a = app(outcome(Config {
            hotkey_save_clip: f9,
            ..defaults()
        }));
        assert_eq!(a.hotkey_advice(HotkeyField::SaveClip), None);
        // The same combination moved to the other action is a new choice there.
        a.draft.hotkey_toggle_recording = f9;
        assert!(a.hotkey_advice(HotkeyField::ToggleRecording).is_some());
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
