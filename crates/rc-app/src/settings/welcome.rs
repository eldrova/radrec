//! First start (`--welcome`): a short window, shown once, in three steps. It says that the replay
//! buffer is already on, that a recording is something else and that screenshots can be saved,
//! with their hotkeys, which can be changed right there; asks whether RadREC starts with Windows
//! (yes is recommended); and asks where clips and recordings go, and where screenshots go.
//!
//! A hotkey that may clash with something (Steam, AMD Adrenalin, a plain F key) is shown with a
//! yellow warning and does not hold the user up; only two actions on one hotkey do.
//!
//! The background process opens it instead of staying silent in the tray when there is no
//! settings file yet. However the window closes, it writes one, so it never comes back: Finish
//! saves the choices, and closing it early saves what the steps show (the recommended answers
//! for the steps not reached).

use std::path::PathBuf;

use eframe::egui::{self, CornerRadius, Margin, RichText, Stroke, Vec2};

use super::keys::{self, HotkeyField, KeyEditor};
use super::sections;
use super::theme::{self, Press, Tone};
use super::{WINDOW_ICON, native_options, win};
use crate::autostart;
use crate::config::{self, Config};
use crate::ipc::{self, Command};
use crate::paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Clips,
    Autostart,
    Folder,
}

impl Step {
    const ALL: [Self; 3] = [Self::Clips, Self::Autostart, Self::Folder];

    fn number(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0) + 1
    }

    fn next(self) -> Option<Self> {
        Self::ALL.get(self.number()).copied()
    }

    fn back(self) -> Option<Self> {
        self.number()
            .checked_sub(2)
            .and_then(|i| Self::ALL.get(i))
            .copied()
    }
}

/// Whether saving first checks that the folder can be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderCheck {
    /// Finish: a folder that cannot be used is shown at once, next to the field.
    Probe,
    /// The window is closing: save in any case; the engine reports a bad folder when it writes.
    Skip,
}

/// Runs the welcome window until it is closed. The caller holds the settings process's
/// single-instance mutex, so the settings window cannot open beside it.
pub fn run() -> anyhow::Result<()> {
    let config_path = paths::config_file()?;
    let defaults = Config::with_defaults(paths::default_folders()?);
    // Normally there is no file yet; one written meanwhile is shown as it is.
    let config = config::load(&config_path, &defaults).config;

    let viewport = egui::ViewportBuilder::default()
        .with_title(ipc::WELCOME_TITLE)
        .with_inner_size([560.0, 720.0])
        .with_resizable(false)
        .with_maximize_button(false);
    let options = native_options(viewport, "RC_SETTINGS_AT");
    let app = WelcomeApp::new(config_path, config);
    eframe::run_native(
        "RadREC.Welcome",
        options,
        Box::new(|cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("welcome window failed: {e}"))?;
    tracing::info!("welcome closed");
    Ok(())
}

struct WelcomeApp {
    config_path: PathBuf,
    draft: Config,
    step: Step,
    /// Why the chosen folder cannot be used, shown next to it.
    folder_error: Option<String>,
    /// Why the chosen screenshots folder cannot be used, shown next to it.
    screenshots_error: Option<String>,
    keys: KeyEditor,
    /// A problem to show in the bottom bar.
    status: Option<String>,
    /// The settings file is written; the window may close.
    saved: bool,
    logo: Option<egui::TextureHandle>,
}

impl WelcomeApp {
    fn new(config_path: PathBuf, draft: Config) -> Self {
        Self {
            config_path,
            keys: KeyEditor::new(&draft),
            draft,
            step: Step::Clips,
            folder_error: None,
            screenshots_error: None,
            status: None,
            saved: false,
            logo: None,
        }
    }

    /// Writes the settings file. Returns whether it was written.
    fn write(&mut self, check: FolderCheck) -> bool {
        if check == FolderCheck::Probe {
            if let Err(e) = self.draft.probe_output() {
                tracing::warn!(folder = %self.draft.output_folder.display(), error = %e, "output folder is not usable");
                self.folder_error = Some(format!("Cannot write to this folder: {e}"));
                return false;
            }
            self.folder_error = None;
            if let Err(e) = self.draft.probe_screenshots() {
                tracing::warn!(folder = %self.draft.screenshots_folder.display(), error = %e, "screenshots folder is not usable");
                self.screenshots_error = Some(format!("Cannot write to this folder: {e}"));
                return false;
            }
            self.screenshots_error = None;
        }
        match config::save(&self.config_path, &self.draft) {
            Ok(()) => {
                self.saved = true;
                true
            }
            Err(e) => {
                tracing::error!(error = %e, "saving the first settings failed");
                self.status = Some(format!("Could not save: {e}"));
                false
            }
        }
    }

    /// Saves, then makes the choices take effect: the Run value as chosen (the background
    /// process left it alone until now) and the background process reloads the file.
    fn save(&mut self, check: FolderCheck) -> bool {
        if !self.write(check) {
            return false;
        }
        tracing::info!(
            start_with_windows = self.draft.start_with_windows,
            folder = %self.draft.output_folder.display(),
            screenshots = %self.draft.screenshots_folder.display(),
            hotkeys = ?self.draft.hotkeys().map(|hk| hk.to_string()),
            "first settings saved"
        );
        if let Err(e) = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|exe| autostart::sync(&self.draft, &exe))
        {
            tracing::error!(error = %e, "cannot update autostart");
        }
        if let Err(e) = ipc::send(Command::ReloadConfig) {
            tracing::error!(error = %e, "cannot ask the background process to reload");
        }
        true
    }

    fn finish(&mut self, ctx: &egui::Context) {
        if self.save(FolderCheck::Probe) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Closed before Finish (the close button, or the application quitting): what the steps
    /// show is saved, so that this window is not shown again.
    fn on_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        self.keys.end();
        if !self.saved {
            tracing::info!(step = ?self.step, "welcome closed before the end; saving what it shows");
            if keys::conflict(&self.draft).is_some() {
                // Two actions on one hotkey cannot be saved; keep the ones it opened with.
                let opened = self.keys.opened();
                self.draft.hotkey_save_clip = opened.hotkey_save_clip;
                self.draft.hotkey_toggle_recording = opened.hotkey_toggle_recording;
                self.draft.hotkey_screenshot = opened.hotkey_screenshot;
            }
            self.save(FolderCheck::Skip);
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let logo = self
            .logo
            .get_or_insert_with(|| {
                ui.ctx().load_texture(
                    "radrec-logo",
                    egui::ColorImage::from_rgba_unmultiplied([64, 64], WINDOW_ICON),
                    egui::TextureOptions::LINEAR,
                )
            })
            .clone();
        ui.horizontal(|ui| {
            ui.add(egui::Image::new(&logo).fit_to_exact_size(Vec2::splat(44.0)));
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Welcome to RadREC")
                        .font(theme::semibold(theme::TEXT_HEADER))
                        .color(theme::TEXT),
                );
                ui.add_space(-6.0);
                ui.label(theme::muted(&format!(
                    "Step {} of {}",
                    self.step.number(),
                    Step::ALL.len()
                )));
            });
        });
        progress(ui, self.step);
    }

    /// A hotkey card whose key cap can be clicked to change it, with what the user is told
    /// about the combination under it.
    fn hotkey_card(&mut self, ui: &mut egui::Ui, field: HotkeyField, name: &str, text: &str) {
        let state = if self.keys.capturing() == Some(field) {
            KeyState::Capturing
        } else {
            KeyState::Shown
        };
        let keys_text = if state == KeyState::Capturing {
            "Press the keys…  Esc cancels".to_owned()
        } else {
            field.get(&self.draft).to_string()
        };
        let (refusal, advice) = self.keys.notes(&self.draft, field);
        let refusal = refusal.map(str::to_owned);
        let mut clicked = false;
        card_frame(Stroke::new(1.0, theme::BORDER)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(name)
                        .font(theme::semibold(theme::TEXT_TITLE))
                        .color(theme::TEXT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    clicked = key_button(ui, &keys_text, state);
                });
            });
            ui.add(egui::Label::new(theme::muted(text)).wrap());
            if let Some(refusal) = &refusal {
                theme::status(ui, refusal, Tone::Bad);
            }
            if let Some(advice) = &advice {
                theme::status(ui, advice, Tone::Warn);
            }
        });
        if clicked && let Some(problem) = self.keys.toggle(field) {
            self.status = Some(problem);
        }
    }

    fn clips_step(&mut self, ui: &mut egui::Ui) {
        title(ui, "The replay buffer is already on");
        paragraph(
            ui,
            &format!(
                "Every time RadREC runs, it keeps the last {} of your screen and game sound in \
                 memory. Nothing is written to disk until you ask for it.",
                length_text(self.draft.replay_seconds)
            ),
        );
        // Same order as the settings window: recording, clip, screenshot.
        self.hotkey_card(
            ui,
            HotkeyField::ToggleRecording,
            "Start or stop a recording",
            "Keeps everything from the moment you start it until you stop it. The replay \
             buffer keeps running while you record.",
        );
        let clip_text = format!(
            "Saves the last {} as a clip, with no recording needed: press it right after \
             something worth keeping happens. There is nothing to start first.",
            length_text(self.draft.replay_seconds)
        );
        self.hotkey_card(ui, HotkeyField::SaveClip, "Save a clip", &clip_text);
        self.hotkey_card(
            ui,
            HotkeyField::Screenshot,
            "Save a screenshot",
            "Saves the picture on screen at full resolution as a lossless PNG, straight from \
             the picture RadREC already captures.",
        );
        if let Some(conflict) = keys::conflict(&self.draft) {
            theme::status(ui, &conflict, Tone::Bad);
        }
        ui.add(
            egui::Label::new(theme::muted(
                "Click a hotkey to change it. RadREC lives in the tray, next to the clock; click \
                 its icon to open the settings, where all of this can be changed later.",
            ))
            .wrap(),
        );
    }

    fn autostart_step(&mut self, ui: &mut egui::Ui) {
        title(ui, "Start RadREC with Windows?");
        paragraph(ui, "Clips can only be saved while RadREC is running.");
        let (yes, no) = if self.draft.start_with_windows {
            (Mark::Chosen, Mark::NotChosen)
        } else {
            (Mark::NotChosen, Mark::Chosen)
        };
        if choice(
            ui,
            yes,
            "Yes, start with Windows",
            Some("Recommended"),
            "The replay buffer is ready whenever you play, so a moment worth keeping is never \
             missed. RadREC starts quietly in the tray, without a window.",
        ) {
            self.draft.start_with_windows = true;
        }
        if choice(
            ui,
            no,
            "No, I will start it myself",
            None,
            "Start RadREC from the Start menu before you play.",
        ) {
            self.draft.start_with_windows = false;
        }
        ui.label(theme::muted("You can change this later in the settings."));
    }

    fn folder_step(&mut self, ui: &mut egui::Ui) {
        title(ui, "Where should RadREC save your files?");
        paragraph(
            ui,
            "Choose folders on a drive with free space. RadREC creates its folders inside them.",
        );
        theme::card(ui, "Clips and recordings", None, |ui| {
            ui.horizontal(|ui| {
                let browse_width = 92.0;
                let mut text = self.draft.output_folder.display().to_string();
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .desired_width(ui.available_width() - browse_width - 8.0)
                        .margin(egui::vec2(8.0, 7.0)),
                );
                if edit.changed() {
                    self.draft.output_folder = PathBuf::from(text);
                    self.folder_error = None;
                }
                if theme::button(ui, "Browse…", Press::Allowed).clicked() {
                    match win::pick_folder(&self.draft.output_folder) {
                        Ok(Some(p)) => {
                            self.draft.output_folder = p;
                            self.folder_error = None;
                        }
                        Ok(None) => {}
                        Err(e) => self.status = Some(format!("Could not choose the folder: {e}")),
                    }
                }
            });
            if let Some(error) = &self.folder_error {
                theme::status(ui, error, Tone::Bad);
            }
            let note = sections::video_folders_note(&self.draft);
            ui.add(egui::Label::new(theme::muted(&note)).wrap());
            theme::row(ui, "A folder for each game", None, |ui| {
                theme::toggle(
                    ui,
                    &mut self.draft.game_folders_videos,
                    "A folder for each game (clips and recordings)",
                )
            });
        });
        theme::card(ui, "Screenshots", None, |ui| {
            ui.horizontal(|ui| {
                let browse_width = 92.0;
                let mut text = self.draft.screenshots_folder.display().to_string();
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .desired_width(ui.available_width() - browse_width - 8.0)
                        .margin(egui::vec2(8.0, 7.0)),
                );
                if edit.changed() {
                    self.draft.screenshots_folder = PathBuf::from(text);
                    self.screenshots_error = None;
                }
                if theme::button(ui, "Browse…", Press::Allowed)
                    .on_hover_text("Choose the screenshots folder")
                    .clicked()
                {
                    match win::pick_folder(&self.draft.screenshots_folder) {
                        Ok(Some(p)) => {
                            self.draft.screenshots_folder = p;
                            self.screenshots_error = None;
                        }
                        Ok(None) => {}
                        Err(e) => self.status = Some(format!("Could not choose the folder: {e}")),
                    }
                }
            });
            if let Some(error) = &self.screenshots_error {
                theme::status(ui, error, Tone::Bad);
            }
            let note = sections::screenshot_folders_note(&self.draft);
            ui.add(egui::Label::new(theme::muted(note)).wrap());
            theme::row(ui, "A folder for each game", None, |ui| {
                theme::toggle(
                    ui,
                    &mut self.draft.game_folders_screenshots,
                    "A folder for each game (screenshots)",
                )
            });
        });
        ui.label(theme::muted("You can change these later in the settings."));
    }

    fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal_centered(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Two actions on one hotkey cannot be saved; a warning does not hold anyone up.
                let conflict = keys::conflict(&self.draft).is_some();
                match self.step.next() {
                    Some(next) => {
                        let press = if self.step == Step::Clips && conflict {
                            Press::Blocked
                        } else {
                            Press::Allowed
                        };
                        if theme::primary_button(ui, "Next", press).clicked() {
                            self.keys.end();
                            self.step = next;
                            self.status = None;
                        }
                    }
                    None => {
                        if theme::primary_button(ui, "Finish", Press::Allowed).clicked() {
                            self.status = None;
                            self.finish(&ctx);
                        }
                    }
                }
                let back = self.step.back();
                let press = if back.is_some() {
                    Press::Allowed
                } else {
                    Press::Blocked
                };
                if theme::button(ui, "Back", press).clicked()
                    && let Some(back) = back
                {
                    self.keys.end();
                    self.step = back;
                    self.status = None;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if let Some(text) = &self.status {
                        theme::status(ui, text, Tone::Bad);
                    }
                });
            });
        });
    }
}

impl eframe::App for WelcomeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.on_close_request(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.keys.frame(&ctx, &mut self.draft);
        let margin = egui::Margin::symmetric(24, 0);
        egui::Panel::bottom("bottom")
            .resizable(false)
            .exact_size(theme::ACTION_BAR_HEIGHT)
            .show_separator_line(true)
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(margin))
            .show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: margin.left,
                        right: margin.right,
                        top: 20,
                        bottom: 0,
                    }),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::GAP;
                self.header(ui);
                ui.add_space(4.0);
                // Notes under a hotkey or a folder can make a step longer than the window.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = theme::GAP;
                        match self.step {
                            Step::Clips => self.clips_step(ui),
                            Step::Autostart => self.autostart_step(ui),
                            Step::Folder => self.folder_step(ui),
                        }
                        ui.add_space(8.0);
                    });
            });
    }
}

/// How long the replay buffer is, to follow "the last": "15 seconds", "minute", "5 minutes".
fn length_text(seconds: u32) -> String {
    match seconds {
        60 => "minute".to_owned(),
        s if s >= 120 && s.is_multiple_of(60) => format!("{} minutes", s / 60),
        s => format!("{s} seconds"),
    }
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(theme::semibold(theme::TEXT_TITLE + 1.5))
                .color(theme::TEXT),
        )
        .wrap(),
    );
}

fn paragraph(ui: &mut egui::Ui, text: &str) {
    ui.add_space(-6.0);
    ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT_MUTED)).wrap());
}

/// Three bars under the header; the steps reached are crimson.
fn progress(ui: &mut egui::Ui, step: Step) {
    let gap = 6.0;
    let count = Step::ALL.len();
    #[expect(clippy::cast_precision_loss, reason = "count is 3; exact in f32")]
    let parts = count as f32;
    let width = (ui.available_width() - gap * (parts - 1.0)) / parts;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for s in Step::ALL {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 4.0), egui::Sense::hover());
            let color = if s.number() <= step.number() {
                theme::CRIMSON_BRIGHT
            } else {
                theme::CONTROL
            };
            ui.painter().rect_filled(rect, 2.0, color);
        }
    });
}

fn card_frame(stroke: Stroke) -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(theme::RADIUS_CARD))
        .inner_margin(Margin::same(14))
}

/// Whether a key cap waits for the new keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyState {
    Shown,
    Capturing,
}

/// A key cap that can be clicked to change the hotkey; crimson-edged while it waits for the
/// keys. Returns whether it was clicked.
fn key_button(ui: &mut egui::Ui, keys: &str, state: KeyState) -> bool {
    let id = ui.next_auto_id().with("key_button");
    let hovered = ui.ctx().read_response(id).is_some_and(|r| r.hovered());
    let stroke = if state == KeyState::Capturing {
        Stroke::new(1.5, theme::CRIMSON_BRIGHT)
    } else if hovered {
        Stroke::new(1.0, theme::TEXT_MUTED)
    } else {
        Stroke::new(1.0, theme::BORDER_STRONG)
    };
    let frame = egui::Frame::new()
        .fill(theme::SUNKEN)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(
                RichText::new(keys)
                    .font(theme::semibold(theme::TEXT_BODY))
                    .color(theme::TEXT),
            );
        });
    let response = ui
        .interact(frame.response.rect, id, egui::Sense::click())
        .on_hover_text("Click, then press the new combination")
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, keys));
    if response.has_focus() {
        ui.painter().rect_stroke(
            frame.response.rect.expand(2.0),
            8,
            Stroke::new(2.0, theme::FOCUS),
            egui::StrokeKind::Outside,
        );
    }
    response.clicked()
}

/// Whether an answer is the chosen one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Chosen,
    NotChosen,
}

/// One answer of a question, as a card with a radio mark. The chosen one has a crimson edge.
/// Returns whether it was clicked.
fn choice(ui: &mut egui::Ui, mark: Mark, name: &str, tag: Option<&str>, text: &str) -> bool {
    let selected = mark == Mark::Chosen;
    let id = ui.scope_id().with(("choice", name));
    let hovered = ui.ctx().read_response(id).is_some_and(|r| r.hovered());
    let stroke = if selected {
        Stroke::new(1.5, theme::CRIMSON_BRIGHT)
    } else if hovered {
        Stroke::new(1.0, theme::BORDER_STRONG)
    } else {
        Stroke::new(1.0, theme::BORDER)
    };
    let frame = card_frame(stroke).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            radio_mark(ui, mark);
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(name)
                            .font(theme::semibold(theme::TEXT_TITLE))
                            .color(theme::TEXT),
                    );
                    if let Some(tag) = tag {
                        egui::Frame::new()
                            .fill(theme::CRIMSON)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(7, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(tag)
                                        .font(theme::semibold(theme::TEXT_SMALL))
                                        .color(theme::ON_CRIMSON),
                                );
                            });
                    }
                });
                ui.add_space(-4.0);
                ui.add(egui::Label::new(theme::muted(text)).wrap());
            });
        });
    });
    let response = ui
        .interact(frame.response.rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, name));
    if response.has_focus() {
        ui.painter().rect_stroke(
            frame.response.rect.expand(2.0),
            theme::RADIUS_CARD + 2,
            Stroke::new(2.0, theme::FOCUS),
            egui::StrokeKind::Outside,
        );
    }
    response.clicked()
}

fn radio_mark(ui: &mut egui::Ui, mark: Mark) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::hover());
    let c = rect.center();
    let painter = ui.painter();
    if mark == Mark::Chosen {
        painter.circle_stroke(c, 8.5, Stroke::new(1.5, theme::CRIMSON_BRIGHT));
        painter.circle_filled(c, 4.5, theme::CRIMSON_BRIGHT);
    } else {
        painter.circle_stroke(c, 8.5, Stroke::new(1.5, theme::BORDER_STRONG));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_go_forward_and_back() {
        assert_eq!(Step::Clips.number(), 1);
        assert_eq!(Step::Clips.next(), Some(Step::Autostart));
        assert_eq!(Step::Autostart.next(), Some(Step::Folder));
        assert_eq!(Step::Folder.next(), None);
        assert_eq!(Step::Folder.back(), Some(Step::Autostart));
        assert_eq!(Step::Autostart.back(), Some(Step::Clips));
        assert_eq!(Step::Clips.back(), None);
    }

    #[test]
    fn lengths_read_naturally() {
        assert_eq!(length_text(15), "15 seconds");
        assert_eq!(length_text(60), "minute");
        assert_eq!(length_text(90), "90 seconds");
        assert_eq!(length_text(300), "5 minutes");
    }

    #[test]
    fn the_choices_are_written_to_the_settings_file() {
        let dir = std::env::temp_dir().join(format!("rc-welcome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let defaults = Config::with_defaults(config::DefaultFolders::under(&dir));
        // The recommended answer is the one shown first.
        assert!(defaults.start_with_windows);

        let mut app = WelcomeApp::new(path.clone(), defaults.clone());
        app.draft.start_with_windows = false;
        app.draft.output_folder = dir.join("chosen");
        app.draft.screenshots_folder = dir.join("shots");
        app.draft.hotkey_screenshot = "F12".parse().unwrap();
        // Steam's key: a warning, which does not stop the choice from being saved.
        assert!(
            app.keys
                .advice(&app.draft, HotkeyField::Screenshot)
                .is_some()
        );
        assert!(app.write(FolderCheck::Probe));
        assert!(app.saved);
        assert!(dir.join("chosen").join(config::CLIPS_SUBFOLDER).is_dir());
        assert!(dir.join("shots").is_dir());

        let loaded = config::load(&path, &defaults);
        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.config, app.draft);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
