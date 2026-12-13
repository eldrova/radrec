//! The sections of the settings window: what each card shows and what its controls change.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};

use super::estimate;
use super::keys::{self, HotkeyField};
use super::programs::running_programs;
use super::theme::{self, Icon, Press, Tone};
use super::{COUNTDOWN, GameList, START_RECORDING, SettingsApp, win};
use crate::config::{
    self, Quality, REMINDER_PRESETS, REPLAY_MAX_SECONDS, REPLAY_MEMORY_PRESETS, REPLAY_MIN_SECONDS,
    REPLAY_PRESETS,
};
use crate::engine::sys::local_time;
use crate::feedback;
use crate::file_name;
use crate::ipc::{self, Command, Recording};
use crate::sound::{self, Cue};

/// The game shown in the file name example.
const EXAMPLE_GAME: &str = "Cyberpunk 2077";

/// Ready-made file name formats: name and format.
const FILE_NAME_PRESETS: [(&str, &str); 4] = [
    ("Default", file_name::DEFAULT_FORMAT),
    ("Date and time only", "%CCYY-%MM-%DD %hh-%mm-%ss"),
    ("Day first", "%DD-%MM-%CCYY %hh-%mm-%ss %GAME"),
    ("Month name", "%GAME %DD %B %CCYY %hh-%mm-%ss"),
];

impl SettingsApp {
    pub(super) fn replay_section(&mut self, ui: &mut egui::Ui) {
        theme::card(
            ui,
            "Replay buffer",
            Some("Always on while RadREC runs. The save clip hotkey keeps this much of the past."),
            |ui| {
                ui.label(RichText::new("Clip length").color(theme::TEXT));
                let mut labels: Vec<String> = REPLAY_PRESETS
                    .iter()
                    .map(|&s| {
                        if s >= 60 {
                            format!("{} min", s / 60)
                        } else {
                            format!("{s} s")
                        }
                    })
                    .collect();
                labels.push("Custom".to_owned());
                let selected = if self.custom_replay {
                    Some(REPLAY_PRESETS.len())
                } else {
                    REPLAY_PRESETS
                        .iter()
                        .position(|&s| s == self.draft.replay_seconds)
                };
                ui.horizontal_wrapped(|ui| {
                    if let Some(i) = theme::segmented(ui, &labels, selected) {
                        match REPLAY_PRESETS.get(i) {
                            Some(&seconds) => {
                                self.custom_replay = false;
                                self.draft.replay_seconds = seconds;
                            }
                            None => self.custom_replay = true,
                        }
                    }
                    if self.custom_replay {
                        ui.add(
                            egui::DragValue::new(&mut self.draft.replay_seconds)
                                .range(REPLAY_MIN_SECONDS..=REPLAY_MAX_SECONDS)
                                .suffix(" s"),
                        );
                    }
                });
                theme::divider(ui);
                ui.label(RichText::new("Memory limit").color(theme::TEXT));
                let labels = REPLAY_MEMORY_PRESETS.map(|gb| format!("{gb} GB"));
                let selected = REPLAY_MEMORY_PRESETS
                    .iter()
                    .position(|&gb| gb == self.draft.replay_memory_gb);
                if let Some(&gb) = theme::segmented(ui, &labels, selected)
                    .and_then(|i| REPLAY_MEMORY_PRESETS.get(i))
                {
                    self.draft.replay_memory_gb = gb;
                }
                let (quality, seconds, gb) = (
                    self.draft.quality,
                    self.draft.replay_seconds,
                    self.draft.replay_memory_gb,
                );
                match estimate::memory_warning(quality, seconds, gb) {
                    Some(warning) => theme::status(ui, &warning, Tone::Warn),
                    None => {
                        ui.add(
                            egui::Label::new(theme::muted(&estimate::memory_note(
                                quality, seconds, gb,
                            )))
                            .wrap(),
                        );
                    }
                }
            },
        );
    }

    fn hotkey_row(&mut self, ui: &mut egui::Ui, field: HotkeyField, label: &str) {
        let current = field.get(&self.draft);
        let capturing = self.keys.capturing() == Some(field);
        let clicked = theme::row(ui, label, None, |ui| {
            let text = if capturing {
                RichText::new("Press the keys…  Esc cancels").font(theme::semibold(13.0))
            } else {
                RichText::new(current.to_string()).font(theme::semibold(13.5))
            };
            ui.add_sized([200.0, 32.0], egui::Button::new(text).selected(capturing))
                .on_hover_text("Click, then press the new combination")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        });
        if clicked && let Some(problem) = self.keys.toggle(field) {
            self.status = Some((problem, Tone::Bad));
        }
        let (refusal, advice) = self.keys.notes(&self.draft, field);
        if let Some(refusal) = refusal {
            theme::status(ui, refusal, Tone::Bad);
        }
        if let Some(advice) = advice {
            theme::status(ui, &advice, Tone::Warn);
        }
    }

    pub(super) fn hotkey_section(&mut self, ui: &mut egui::Ui) {
        theme::card(
            ui,
            "Hotkeys",
            Some("Work everywhere, also inside games."),
            |ui| {
                self.hotkey_row(ui, HotkeyField::ToggleRecording, "Start / stop recording");
                theme::divider(ui);
                self.hotkey_row(ui, HotkeyField::SaveClip, "Save clip");
                theme::divider(ui);
                self.hotkey_row(ui, HotkeyField::Screenshot, "Save screenshot");
                if let Some(conflict) = keys::conflict(&self.draft) {
                    theme::status(ui, &conflict, Tone::Bad);
                }
            },
        );
    }

    /// Starts a recording after a countdown and closes the window, or stops the running one.
    pub(super) fn record_section(&mut self, ui: &mut egui::Ui) {
        let recording = ipc::recording();
        if self.changed() || recording != Recording::Idle {
            self.countdown = None;
        }
        let description = (!matches!(recording, Recording::Running(_)))
            .then_some("Counts down from 3, then starts recording and closes this window.");
        theme::card(ui, "Record", description, |ui| {
            ui.horizontal(|ui| {
                let mut wake = None;
                match (recording, self.countdown) {
                    (Recording::Running(elapsed), _) => {
                        if theme::primary_button(ui, "Stop recording", Press::Allowed).clicked()
                            && let Err(e) = ipc::send(Command::StopRecording)
                        {
                            self.status = Some((format!("{e:#}"), Tone::Bad));
                        }
                        let text = format!("Recording for {}", feedback::clock_text(elapsed));
                        theme::status(ui, &text, Tone::Good);
                        let part = Duration::from_millis(elapsed.subsec_millis().into());
                        wake = Some(Duration::from_secs(1) - part);
                    }
                    (_, Some(end)) => {
                        let left = end.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            START_RECORDING.store(true, Ordering::Relaxed);
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        let text = format!("Starting in {}…", left.as_millis().div_ceil(1000));
                        if theme::primary_button(ui, &text, Press::Allowed)
                            .on_hover_text("Click to cancel")
                            .clicked()
                        {
                            self.countdown = None;
                        }
                        wake = Some(Duration::from_millis(100));
                    }
                    (state, None) => {
                        let (press, note) = match state {
                            Recording::NoBackground => (Press::Blocked, "RadREC is not running."),
                            _ if self.changed() => (Press::Blocked, "Save your changes first."),
                            _ => (Press::Allowed, ""),
                        };
                        if theme::primary_button(ui, "Start recording", press).clicked() {
                            self.countdown = Some(Instant::now() + COUNTDOWN);
                        }
                        ui.label(theme::muted(note));
                    }
                }
                // shortcut: no timer while idle, so a recording started by the hotkey shows here
                // only at the window's next repaint (any pointer move); have the background
                // process invalidate this window if that is ever seen as stale.
                if let Some(wake) = wake {
                    ui.ctx().request_repaint_after(wake);
                }
            });
        });
    }

    /// Where files go: clips and recordings first, screenshots below them.
    pub(super) fn output_section(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, "Output folders", None, |ui| {
            ui.label(RichText::new("Clips and recordings").color(theme::TEXT));
            folder_row(
                ui,
                &mut self.draft.output_folder,
                &mut self.folder_error,
                &mut self.status,
            );
            let video_note = video_folders_note(&self.draft);
            ui.add(egui::Label::new(theme::muted(&video_note)).wrap());
            theme::row(ui, "A folder for each game", None, |ui| {
                theme::toggle(
                    ui,
                    &mut self.draft.game_folders_videos,
                    "A folder for each game (clips and recordings)",
                )
            });
            theme::divider(ui);
            ui.label(RichText::new("Screenshots").color(theme::TEXT));
            folder_row(
                ui,
                &mut self.draft.screenshots_folder,
                &mut self.screenshots_error,
                &mut self.status,
            );
            let shots_note = screenshot_folders_note(&self.draft);
            ui.add(egui::Label::new(theme::muted(shots_note)).wrap());
            theme::row(ui, "A folder for each game", None, |ui| {
                theme::toggle(
                    ui,
                    &mut self.draft.game_folders_screenshots,
                    "A folder for each game (screenshots)",
                )
            });
        });
    }

    pub(super) fn file_name_section(&mut self, ui: &mut egui::Ui) {
        theme::card(
            ui,
            "File names",
            Some(
                "Used for clips, recordings and screenshots. A folder for each game, when it is \
                 on, is made even without %GAME.",
            ),
            |ui| self.file_name_rows(ui),
        );
    }

    /// The file name format: the field with its reset button, the placeholders, presets and an
    /// example of the result.
    fn file_name_rows(&mut self, ui: &mut egui::Ui) {
        let format = &mut self.draft.file_name_format;
        ui.horizontal(|ui| {
            let reset_width = 32.0;
            ui.add(
                egui::TextEdit::singleline(format)
                    .desired_width(ui.available_width() - reset_width - 8.0)
                    .char_limit(file_name::MAX_FORMAT_CHARS)
                    .margin(egui::vec2(8.0, 7.0)),
            );
            let is_default = format.as_str() == file_name::DEFAULT_FORMAT;
            let press = if is_default {
                Press::Blocked
            } else {
                Press::Allowed
            };
            if theme::icon_button(ui, Icon::Reset, "Back to the default format", press).clicked() {
                *format = file_name::DEFAULT_FORMAT.to_owned();
            }
        });
        let now = local_time();
        match file_name::check(format) {
            Ok(()) => {
                let example = file_name::render(format, Some(EXAMPLE_GAME), now);
                ui.label(theme::muted(&format!("Example: {example}.mp4")));
            }
            Err(problem) => theme::status(ui, &problem, Tone::Bad),
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            ui.spacing_mut().button_padding = egui::vec2(7.0, 2.0);
            for placeholder in &file_name::PLACEHOLDERS {
                if ui
                    .button(RichText::new(placeholder.token).size(theme::TEXT_SMALL))
                    .on_hover_text(format!("{}: add it to the end", placeholder.meaning))
                    .clicked()
                    && format.chars().count() + placeholder.token.chars().count()
                        <= file_name::MAX_FORMAT_CHARS
                {
                    format.push_str(placeholder.token);
                }
            }
            ui.menu_button(RichText::new("Presets…").size(theme::TEXT_SMALL), |ui| {
                for (name, preset) in FILE_NAME_PRESETS {
                    let example = file_name::render(preset, Some(EXAMPLE_GAME), now);
                    if ui.button(format!("{name}:  {example}")).clicked() {
                        *format = preset.to_owned();
                        ui.close();
                    }
                }
            });
        });
    }

    pub(super) fn general_section(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, "Recording", None, |ui| {
            ui.label(RichText::new("Quality").color(theme::TEXT));
            let labels: Vec<String> = Quality::ALL.iter().map(|q| q.label().to_owned()).collect();
            let selected = Quality::ALL.iter().position(|q| *q == self.draft.quality);
            if let Some(q) =
                theme::segmented(ui, &labels, selected).and_then(|i| Quality::ALL.get(i))
            {
                self.draft.quality = *q;
            }
            ui.add_space(-4.0);
            ui.add(egui::Label::new(theme::muted(&estimate::caption(self.draft.quality))).wrap());
            if let Some(warning) = estimate::size_warning(self.draft.quality) {
                theme::status(ui, &warning, Tone::Warn);
            }
            if let Some(warning) = estimate::memory_warning(
                self.draft.quality,
                self.draft.replay_seconds,
                self.draft.replay_memory_gb,
            ) {
                theme::status(ui, &warning, Tone::Warn);
            }
            if self.draft.quality != self.saved.quality {
                ui.add(
                    egui::Label::new(theme::muted(
                        "Saving restarts the replay buffer, so the next clips hold only the new \
                         quality. A recording in progress goes on.",
                    ))
                    .wrap(),
                );
            }
            theme::divider(ui);
            theme::row(ui, "Include the mouse cursor", None, |ui| {
                theme::toggle(
                    ui,
                    &mut self.draft.capture_cursor,
                    "Include the mouse cursor",
                )
            });
            theme::divider(ui);
            theme::row(
                ui,
                "Notifications",
                Some(
                    "When a clip is saved and a recording starts or stops: a short sound in games, a small notice on the desktop.",
                ),
                |ui| theme::toggle(ui, &mut self.draft.feedback_sounds, "Notifications"),
            );
            theme::divider(ui);
            let sounds = self.draft.feedback_sounds;
            let volume = &mut self.draft.feedback_volume;
            let volume_before_drag = &mut self.volume_before_drag;
            let mut turned_off = false;
            theme::row(
                ui,
                "Sound volume",
                Some("The sound plays while a game runs."),
                |ui| {
                    ui.add_enabled_ui(sounds, |ui| {
                        let test = theme::icon_button(
                            ui,
                            Icon::Speaker,
                            "Play the clip saved sound at this volume (without a game \
                             running, it is also recorded)",
                            Press::Allowed,
                        );
                        if test.clicked() {
                            sound::play(Cue::ClipSaved, *volume);
                        }
                        ui.spacing_mut().slider_width = 140.0;
                        let before = *volume;
                        let slider = ui.add(
                            egui::Slider::new(volume, 0..=config::MAX_FEEDBACK_VOLUME)
                                .suffix(" %")
                                .trailing_fill(true),
                        );
                        if slider.drag_started() || (slider.changed() && !slider.dragged()) {
                            *volume_before_drag = before;
                        }
                        // Zero means no sound: switch the notifications off instead, and keep
                        // the last audible volume for when they are switched on again.
                        if *volume == 0 {
                            *volume = if *volume_before_drag > 0 {
                                *volume_before_drag
                            } else {
                                config::DEFAULT_FEEDBACK_VOLUME
                            };
                            turned_off = true;
                        }
                    });
                },
            );
            if turned_off {
                self.draft.feedback_sounds = false;
            }
            theme::divider(ui);
            theme::row(
                ui,
                "Recording reminder",
                Some(
                    "While recording, a small notice at the top right shows the recording time \
                     for 3 seconds. It does not appear in the video.",
                ),
                |ui| theme::toggle(ui, &mut self.draft.recording_reminder, "Recording reminder"),
            );
            if self.draft.recording_reminder {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Every").color(theme::TEXT));
                    let labels = ["15 min", "30 min", "1 hour"].map(str::to_owned);
                    let minutes = &mut self.draft.recording_reminder_minutes;
                    let selected = REMINDER_PRESETS.iter().position(|m| m == minutes);
                    if let Some(m) = theme::segmented(ui, &labels, selected)
                        .and_then(|i| REMINDER_PRESETS.get(i))
                    {
                        *minutes = *m;
                    }
                });
            }
            theme::divider(ui);
            theme::row(ui, "Start with Windows", None, |ui| {
                theme::toggle(ui, &mut self.draft.start_with_windows, "Start with Windows")
            });
        });
    }

    fn game_list(&mut self, ui: &mut egui::Ui, which: GameList) {
        let (title, idx) = match which {
            GameList::Always => ("Always a game", 0),
            GameList::Never => ("Never a game", 1),
        };
        ui.label(
            RichText::new(title)
                .font(theme::semibold(theme::TEXT_BODY))
                .color(theme::TEXT),
        );
        let list = match which {
            GameList::Always => &mut self.draft.always_game,
            GameList::Never => &mut self.draft.never_game,
        };
        if list.is_empty() {
            ui.label(theme::muted("No programs"));
        }
        let mut remove = None;
        for (i, name) in list.iter().enumerate() {
            egui::Frame::new()
                .fill(theme::SUNKEN)
                .stroke(egui::Stroke::new(1.0, theme::BORDER))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(egui::Button::new("×").frame_when_inactive(false).small())
                            .on_hover_text(format!("Remove {name}"))
                            .clicked()
                        {
                            remove = Some(i);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(name).color(theme::TEXT)).truncate(),
                            );
                        });
                    });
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
                    .desired_width(ui.available_width() - 60.0)
                    .margin(egui::vec2(8.0, 6.0)),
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
    }

    pub(super) fn games_section(&mut self, ui: &mut egui::Ui) {
        theme::card(
            ui,
            "Game detection",
            Some(
                "While a game is detected only its audio is recorded; otherwise all system audio is. Correct the detection for a program here.",
            ),
            |ui| {
                ui.columns(2, |cols| {
                    if let [left, right] = cols {
                        self.game_list(left, GameList::Always);
                        self.game_list(right, GameList::Never);
                    }
                });
            },
        );
    }

    pub(super) fn bottom_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            let changed = self.changed();
            let can_save = self.can_save();
            let save = if can_save {
                Press::Allowed
            } else {
                Press::Blocked
            };
            let cancel = if changed {
                Press::Allowed
            } else {
                Press::Blocked
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::primary_button(ui, "Save", save).clicked() {
                    self.keys.end();
                    self.save();
                }
                if theme::button(ui, "Cancel", cancel).clicked() {
                    self.keys.end();
                    self.draft.clone_from(&self.saved);
                    self.custom_replay = !REPLAY_PRESETS.contains(&self.draft.replay_seconds);
                    self.folder_error = None;
                    self.status = None;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    if theme::primary_button(ui, "Open editor", Press::Allowed)
                        .on_hover_text("Trim clips and recordings without re-encoding.")
                        .clicked()
                        && let Err(e) = win::open_editor()
                    {
                        self.status =
                            Some((format!("The editor could not be opened: {e}"), Tone::Bad));
                    }
                    if let Some((text, tone)) = self
                        .status
                        .as_ref()
                        .filter(|(_, t)| !can_save || *t != Tone::Good)
                    {
                        theme::status(ui, text, *tone);
                    } else if changed {
                        ui.label(theme::muted("Unsaved changes"));
                    } else if can_save {
                        ui.label(theme::muted("Save writes the corrected settings file."));
                    }
                });
            });
        });
    }
}

/// Where clips and recordings go inside the output folder.
pub(super) fn video_folders_note(config: &config::Config) -> String {
    if config.game_folders_videos {
        format!(
            "Clips go to {}\\<game>\\ and recordings to {}\\<game>\\ inside it; Desktop when \
             no game runs.",
            config::CLIPS_SUBFOLDER,
            config::RECORDINGS_SUBFOLDER
        )
    } else {
        format!(
            "Clips go to {}\\ and recordings to {}\\ inside it, with no folder per game.",
            config::CLIPS_SUBFOLDER,
            config::RECORDINGS_SUBFOLDER
        )
    }
}

/// Where screenshots go inside their folder.
pub(super) fn screenshot_folders_note(config: &config::Config) -> &'static str {
    if config.game_folders_screenshots {
        "Lossless PNG at full resolution, in <game>\\ inside it; Desktop when no game runs."
    } else {
        "Lossless PNG at full resolution, straight into this folder."
    }
}

/// A folder field with its Browse button, then the folder's error, if any.
fn folder_row(
    ui: &mut egui::Ui,
    folder: &mut PathBuf,
    error: &mut Option<String>,
    status: &mut Option<(String, Tone)>,
) {
    ui.horizontal(|ui| {
        let browse_width = 92.0;
        let mut text = folder.display().to_string();
        let edit = ui.add(
            egui::TextEdit::singleline(&mut text)
                .desired_width(ui.available_width() - browse_width - 8.0)
                .margin(egui::vec2(8.0, 7.0)),
        );
        if edit.changed() {
            *folder = PathBuf::from(text);
            *error = None;
        }
        if theme::button(ui, "Browse…", Press::Allowed).clicked() {
            match win::pick_folder(folder) {
                Ok(Some(p)) => {
                    *folder = p;
                    *error = None;
                }
                Ok(None) => {}
                Err(e) => *status = Some((format!("Could not choose the folder: {e}"), Tone::Bad)),
            }
        }
    });
    if let Some(message) = error {
        theme::status(ui, message, Tone::Bad);
    }
}
