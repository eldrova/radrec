//! Settings mode (`--settings`): a short-lived process showing one compact dark window. It edits
//! the config file and tells the background process to reload it. Only this process loads the GUI
//! toolkit (eframe/egui with the glow renderer).

mod keys;
mod win;

use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText};

use crate::autostart::{self, ElevatedOutcome, TaskChange};
use crate::config::{
    self, Config, Quality, REPLAY_MAX_SECONDS, REPLAY_MIN_SECONDS, REPLAY_PRESETS,
};
use crate::hotkey::{self, Verdict};
use crate::icon_art::{self, IconKind};
use crate::ipc::{self, Command, Delivery, Instance};
use crate::paths;

const WARN: Color32 = Color32::from_rgb(0xF5, 0xB0, 0x41);
const BAD: Color32 = Color32::from_rgb(0xF2, 0x6B, 0x5B);
const GOOD: Color32 = Color32::from_rgb(0x6C, 0xD1, 0x8C);

pub fn run() -> anyhow::Result<()> {
    let Some(_instance) = ipc::acquire(Instance::Settings)? else {
        tracing::info!("settings already open; focusing it");
        ipc::focus_settings_window();
        return Ok(());
    };
    let config_path = paths::config_file()?;
    let default_output = paths::default_output_folder()?;
    let outcome = config::load(&config_path, &Config::with_defaults(default_output.clone()));

    let icon = egui::IconData {
        rgba: icon_art::render_rgba(IconKind::Running, 64),
        width: 64,
        height: 64,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(ipc::SETTINGS_TITLE)
            .with_inner_size([470.0, 700.0])
            .with_min_inner_size([470.0, 420.0])
            .with_maximize_button(false)
            .with_icon(icon),
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    };
    let app = SettingsApp::new(config_path, default_output, outcome);
    eframe::run_native(
        "RecordAndClip.Settings",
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

/// One entry of "add from running programs".
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunningProgram {
    /// What is added to the list.
    exe: String,
    /// What the user sees: the executable and its window title.
    label: String,
}

/// Longest window title shown next to an executable name.
const TITLE_CHARS: usize = 40;

/// One entry per executable (the first window wins), labelled with its window title.
fn running_entries(apps: impl IntoIterator<Item = (String, String)>) -> Vec<RunningProgram> {
    let mut entries: Vec<RunningProgram> = Vec::new();
    for (exe, title) in apps {
        let exe = exe.to_lowercase();
        if entries.iter().any(|e| e.exe == exe) {
            continue;
        }
        let title = title.trim();
        let mut shown: String = title.chars().take(TITLE_CHARS).collect();
        if title.chars().count() > TITLE_CHARS {
            shown.push('…');
        }
        let label = if shown.is_empty() {
            exe.clone()
        } else {
            format!("{exe}  —  {shown}")
        };
        entries.push(RunningProgram { exe, label });
    }
    entries
}

/// Programs that have a window right now, as the game detector sees them.
fn running_programs() -> Vec<RunningProgram> {
    match rc_detect::list_windowed_apps() {
        Ok(apps) => running_entries(apps.into_iter().map(|app| (app.exe_name, app.title))),
        Err(error) => {
            tracing::warn!(%error, "running programs could not be listed");
            Vec::new()
        }
    }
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
    capturing: Option<HotkeyField>,
    /// Result of probing a newly captured combination: field and message.
    probe_notes: Vec<(HotkeyField, String)>,
    custom_replay: bool,
    new_entry: [String; 2],
    running: Option<Vec<RunningProgram>>,
    status: Option<(String, Tone)>,
    confirm_close: bool,
    allow_close: bool,
}

impl SettingsApp {
    fn new(config_path: PathBuf, _default_output: PathBuf, outcome: config::LoadOutcome) -> Self {
        let custom_replay = !REPLAY_PRESETS.contains(&outcome.config.replay_seconds);
        Self {
            config_path,
            saved: outcome.config.clone(),
            draft: outcome.config,
            load_issues: outcome.issues,
            capturing: None,
            probe_notes: Vec::new(),
            custom_replay,
            new_entry: [String::new(), String::new()],
            running: None,
            status: None,
            confirm_close: false,
            allow_close: false,
        }
    }

    fn dirty(&self) -> bool {
        self.draft != self.saved
    }

    fn start_capture(&mut self, field: HotkeyField) {
        if self.capturing.is_none() {
            // The background process's own registrations would swallow the keys we want to see.
            match ipc::send(
                Command::SuspendHotkeys,
                isize::try_from(ipc::current_pid()).unwrap_or(0),
            ) {
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "could not suspend background hotkeys"),
            }
        }
        self.capturing = Some(field);
    }

    fn end_capture(&mut self) {
        if self.capturing.take().is_some()
            && let Err(e) = ipc::send(Command::ResumeHotkeys, 0)
        {
            tracing::warn!(error = %e, "could not resume background hotkeys");
        }
    }

    /// Reads key presses while a hotkey field is capturing.
    fn handle_capture(&mut self, ctx: &egui::Context) {
        let Some(field) = self.capturing else { return };
        let presses: Vec<(egui::Key, egui::Modifiers)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } => Some((*key, *modifiers)),
                    _ => None,
                })
                .collect()
        });
        for (key, modifiers) in presses {
            if key == egui::Key::Escape && modifiers.is_none() {
                self.end_capture();
                return;
            }
            let Some(hk) = keys::hotkey_from_event(key, modifiers) else {
                continue;
            };
            self.probe_notes.retain(|(f, _)| *f != field);
            if let Verdict::Rejected(msg) = hotkey::check(hk) {
                self.probe_notes.push((field, msg));
                continue; // stay in capture mode, let the user try again
            }
            if win::probe_hotkey(hk) == win::Availability::TakenByAnotherProgram {
                self.probe_notes.push((
                    field,
                    format!("{hk} başka bir program tarafından kullanılıyor."),
                ));
                continue;
            }
            match field {
                HotkeyField::SaveClip => self.draft.hotkey_save_clip = hk,
                HotkeyField::ToggleRecording => self.draft.hotkey_toggle_recording = hk,
            }
            self.end_capture();
            return;
        }
    }

    fn save(&mut self) {
        let problems = self.draft.validate();
        if let Some(p) = problems.first() {
            self.status = Some((p.clone(), Tone::Bad));
            return;
        }
        let mut notes = Vec::new();
        let want_task = self.draft.start_with_windows && self.draft.start_elevated;
        if want_task != autostart::elevated_task_exists() {
            let change = if want_task {
                TaskChange::Create
            } else {
                TaskChange::Delete
            };
            let exe = std::env::current_exe().unwrap_or_default();
            match autostart::change_elevated_task(change, &exe) {
                Ok(ElevatedOutcome::Done) => {}
                Ok(ElevatedOutcome::Declined) => {
                    if want_task {
                        self.draft.start_elevated = false;
                    }
                    notes.push(
                        "Yönetici izni verilmedi; yönetici olarak başlatma kapalı kaldı."
                            .to_owned(),
                    );
                }
                Err(e) => {
                    tracing::error!(error = %e, ?change, "elevated task change failed");
                    if want_task {
                        self.draft.start_elevated = false;
                    }
                    notes.push("Zamanlanmış görev değiştirilemedi.".to_owned());
                }
            }
        }
        if let Err(e) = config::save(&self.config_path, &self.draft) {
            tracing::error!(error = %e, "saving config failed");
            self.status = Some((format!("Kaydedilemedi: {e}"), Tone::Bad));
            return;
        }
        self.saved = self.draft.clone();
        let delivery = ipc::send(Command::ReloadConfig, 0);
        self.status = Some(match (notes.first(), delivery) {
            (Some(n), _) => (n.clone(), Tone::Warn),
            (None, Ok(Delivery::Sent)) => ("Kaydedildi ve uygulandı.".to_owned(), Tone::Good),
            (None, Ok(Delivery::NoBackground)) => (
                "Kaydedildi. Arka plan uygulaması çalışmıyor; açıldığında uygulanacak.".to_owned(),
                Tone::Warn,
            ),
            (None, Err(e)) => (
                format!("Kaydedildi, ancak uygulamaya iletilemedi: {e}"),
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
        Self::section(ui, "Anlık kayıt");
        ui.label("Klip olarak kaydedilecek süre:");
        ui.horizontal_wrapped(|ui| {
            for s in REPLAY_PRESETS {
                let selected = !self.custom_replay && self.draft.replay_seconds == s;
                let text = if s >= 60 {
                    format!("{} dk", s / 60)
                } else {
                    format!("{s} sn")
                };
                if ui.selectable_label(selected, text).clicked() {
                    self.custom_replay = false;
                    self.draft.replay_seconds = s;
                }
            }
            if ui.selectable_label(self.custom_replay, "Özel").clicked() {
                self.custom_replay = true;
            }
            if self.custom_replay {
                ui.add(
                    egui::DragValue::new(&mut self.draft.replay_seconds)
                        .range(REPLAY_MIN_SECONDS..=REPLAY_MAX_SECONDS)
                        .suffix(" sn"),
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
            RichText::new("Tuşlara basın…  (Esc: iptal)").color(WARN)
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
        if capturing {
            response.request_focus();
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                );
            });
        }
        ui.end_row();
        let mut notes: Vec<(String, Tone)> = self
            .probe_notes
            .iter()
            .filter(|(f, _)| *f == field)
            .map(|(_, m)| (m.clone(), Tone::Bad))
            .collect();
        if let Verdict::Warning(w) = hotkey::check(current) {
            notes.push((w, Tone::Warn));
        }
        for (note, tone) in notes {
            ui.label("");
            ui.label(RichText::new(note).size(12.0).color(tone.color()));
            ui.end_row();
        }
    }

    fn hotkey_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Kısayollar");
        egui::Grid::new("hotkeys")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                self.hotkey_row(ui, HotkeyField::SaveClip, "Klibi kaydet");
                self.hotkey_row(ui, HotkeyField::ToggleRecording, "Kaydı başlat / durdur");
            });
        if let Verdict::Rejected(msg) = hotkey::check_pair(
            self.draft.hotkey_save_clip,
            self.draft.hotkey_toggle_recording,
        ) {
            ui.label(RichText::new(msg).size(12.0).color(BAD));
        }
    }

    fn output_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Kayıt klasörü");
        ui.horizontal(|ui| {
            let mut text = self.draft.output_folder.display().to_string();
            let edit = ui.add(egui::TextEdit::singleline(&mut text).desired_width(290.0));
            if edit.changed() {
                self.draft.output_folder = PathBuf::from(text);
            }
            if ui.button("Gözat…").clicked() {
                match win::pick_folder(&self.draft.output_folder) {
                    Ok(Some(p)) => self.draft.output_folder = p,
                    Ok(None) => {}
                    Err(e) => self.status = Some((format!("Klasör seçilemedi: {e}"), Tone::Bad)),
                }
            }
        });
        ui.label(
            RichText::new(format!(
                "Klipler: {}\\   Kayıtlar: {}\\",
                config::CLIPS_SUBFOLDER,
                config::RECORDINGS_SUBFOLDER
            ))
            .size(12.0)
            .weak(),
        );
    }

    fn general_section(&mut self, ui: &mut egui::Ui) {
        Self::section(ui, "Genel");
        egui::Grid::new("quality")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Kalite");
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
        ui.checkbox(&mut self.draft.capture_cursor, "Fare imlecini kayda ekle");
        ui.checkbox(
            &mut self.draft.feedback_sounds,
            "Klip kaydedilince ve kayıt başlayıp durunca bildir (oyunda ses, masaüstünde kısa bildirim)",
        );
        ui.checkbox(
            &mut self.draft.start_with_windows,
            "Windows açılınca başlat",
        );
        ui.add_enabled_ui(self.draft.start_with_windows, |ui| {
            ui.checkbox(&mut self.draft.start_elevated, "Yönetici olarak başlat");
            ui.label(
                RichText::new(
                    "Yönetici olarak çalışan oyunlar öndeyken kısayollar ancak bu açıkken çalışır. \
                     Kaydederken bir kez yönetici izni istenir.",
                )
                .size(12.0)
                .weak(),
            );
        });
    }

    fn game_list(&mut self, ui: &mut egui::Ui, which: GameList) {
        let (title, idx) = match which {
            GameList::Always => ("Her zaman oyun say", 0),
            GameList::Never => ("Asla oyun sayma", 1),
        };
        ui.label(RichText::new(title).strong());
        let list = match which {
            GameList::Always => &mut self.draft.always_game,
            GameList::Never => &mut self.draft.never_game,
        };
        if list.is_empty() {
            ui.label(RichText::new("(boş)").size(12.0).weak());
        }
        let mut remove = None;
        for (i, name) in list.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Listeden çıkar")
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
                    .hint_text("oyun.exe")
                    .desired_width(ui.available_width() - 52.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Ekle").clicked() || enter) && !entry.is_empty() {
                if config::add_exe_name(list, entry) {
                    entry.clear();
                } else {
                    self.status = Some((
                        "Geçerli bir program adı girin (ör. oyun.exe).".to_owned(),
                        Tone::Bad,
                    ));
                }
            }
        });
        ui.horizontal(|ui| {
            let running = &mut self.running;
            ui.menu_button("Çalışan programlardan…", |ui| {
                let programs = running.get_or_insert_with(running_programs);
                if programs.is_empty() {
                    ui.label("Penceresi açık program bulunamadı.");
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
        Self::section(ui, "Oyun algılama");
        ui.label(
            RichText::new(
                "Oyun algılanınca yalnızca oyunun sesi, algılanmazsa tüm sistem sesi kaydedilir.",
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
            let dirty = self.dirty();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save =
                    ui.add_enabled(dirty, egui::Button::new(RichText::new("Kaydet").strong()));
                if save.clicked() {
                    self.end_capture();
                    self.save();
                }
                if ui.add_enabled(dirty, egui::Button::new("Vazgeç")).clicked() {
                    self.end_capture();
                    self.draft = self.saved.clone();
                    self.custom_replay = !REPLAY_PRESETS.contains(&self.draft.replay_seconds);
                    self.status = None;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if let Some((text, tone)) = self
                        .status
                        .as_ref()
                        .filter(|(_, t)| !dirty || *t != Tone::Good)
                    {
                        ui.label(RichText::new(text).size(12.0).color(tone.color()));
                    } else if dirty {
                        ui.label(
                            RichText::new("Kaydedilmemiş değişiklikler var.")
                                .size(12.0)
                                .weak(),
                        );
                    }
                });
            });
        });
        ui.add_space(2.0);
    }

    fn close_guard(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.dirty() && !self.allow_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_close = true;
            } else {
                self.end_capture();
            }
        }
        if !self.confirm_close {
            return;
        }
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("confirm_close")).show(ctx, |ui| {
            ui.label("Kaydedilmemiş değişiklikler var.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Kaydet ve kapat").clicked() {
                    choice = Some(0);
                }
                if ui.button("Kaydetmeden kapat").clicked() {
                    choice = Some(1);
                }
                if ui.button("Vazgeç").clicked() {
                    choice = Some(2);
                }
            });
        });
        match choice {
            Some(0) => {
                self.save();
                self.confirm_close = false;
                if !self.dirty() {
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
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_capture(&ctx);
        self.close_guard(&ctx);

        egui::Panel::bottom("bottom").show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                if !self.load_issues.is_empty() {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x3A, 0x2E, 0x14))
                        .inner_margin(6.0)
                        .corner_radius(4.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new("Ayar dosyasında sorun bulundu; şu ayarlar varsayılana döndü:").color(WARN));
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

    #[test]
    fn running_programs_are_listed_once_with_their_title() {
        let long = "x".repeat(60);
        let entries = running_entries([
            ("Game.exe".to_owned(), " My Game ".to_owned()),
            ("game.exe".to_owned(), "Second window".to_owned()),
            ("tool.exe".to_owned(), long),
            ("bare.exe".to_owned(), "  ".to_owned()),
        ]);
        let exes: Vec<&str> = entries.iter().map(|e| e.exe.as_str()).collect();
        assert_eq!(exes, ["game.exe", "tool.exe", "bare.exe"]);
        assert_eq!(entries[0].label, "game.exe  —  My Game");
        assert_eq!(
            entries[1].label.chars().count(),
            "tool.exe  —  ".chars().count() + 41
        );
        assert!(entries[1].label.ends_with('…'));
        assert_eq!(entries[2].label, "bare.exe");
    }

    #[test]
    fn the_detector_lists_real_windows() {
        // A desktop session always has some window; every entry must be a usable list item.
        let programs = running_programs();
        assert!(!programs.is_empty());
        for program in &programs {
            assert_eq!(program.exe, program.exe.to_lowercase());
            assert!(
                config::normalize_exe_name(&program.exe).is_some(),
                "{}",
                program.exe
            );
        }
    }
}
