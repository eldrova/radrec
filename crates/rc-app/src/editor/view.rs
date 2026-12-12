//! The editor window's layout: header, preview, transport and timeline, and the action bar.
//! It changes the session directly (grips, playhead) and returns the actions that need the
//! window or the application (open, save, show in folder, sound).

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, Vec2, pos2, vec2,
};

use super::audio_out::Sound;
use super::model::{format_size, format_time};
use super::timeline::{self, Change, Grip};
use super::{Doc, EditorApp, SaveState, Session};
use crate::settings::theme::{self, Press, Tone};

/// What the user asked for this frame that the view cannot do itself.
#[derive(Debug, Default)]
pub struct Actions {
    pub open: bool,
    pub open_latest: bool,
    pub save: bool,
    pub cancel_save: bool,
    pub show_in_folder: bool,
    pub sound: Option<Sound>,
}

const PAD: i8 = 16;

pub fn show(ui: &mut egui::Ui, app: &mut EditorApp) -> Actions {
    let mut actions = Actions::default();
    let saving = app.saving();
    egui::Panel::top("rc-editor-header")
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .stroke(Stroke::new(1.0, theme::BORDER))
                .inner_margin(Margin::symmetric(PAD, 10)),
        )
        .show(ui, |ui| header(ui, app, &mut actions));

    if let Doc::Ready(session) = &mut app.doc {
        egui::Panel::bottom("rc-editor-actions")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .inner_margin(Margin::symmetric(PAD, 10)),
            )
            .show(ui, |ui| {
                action_bar(ui, session, &app.save, app.status.as_ref(), &mut actions);
            });
        egui::Panel::bottom("rc-editor-timeline")
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin {
                left: PAD,
                right: PAD,
                top: 10,
                bottom: 14,
            }))
            .show(ui, |ui| {
                ui.add_enabled_ui(!saving, |ui| controls(ui, session, app.sound, &mut actions));
            });
    }

    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin {
            left: PAD,
            right: PAD,
            top: 12,
            bottom: 0,
        }))
        .show(ui, |ui| match &mut app.doc {
            Doc::Ready(session) => preview(ui, session),
            Doc::Empty => empty(ui, None, app.status.as_ref(), &mut actions),
            Doc::Loading { path, .. } => {
                let name = super::file_name(path);
                ui.centered_and_justified(|ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("Reading {name}…")).color(theme::TEXT_MUTED),
                        );
                    });
                });
            }
            Doc::Failed { message } => {
                let message = message.clone();
                empty(ui, Some(&message), app.status.as_ref(), &mut actions);
            }
        });

    drop_overlay(ui.ctx());
    actions
}

/// What the keyboard does (handled in `EditorApp::keyboard`), as the header's menu lists it.
pub const SHORTCUTS: [(&str, &str); 12] = [
    ("Space", "Play or pause"),
    ("R", "Go to the start of the selection"),
    ("T", "Go to the end of the selection"),
    ("Z", "Start the selection here (nearest key frame)"),
    ("C", "End the selection here"),
    ("Left / Right", "One frame back or forward"),
    ("Home / End", "Start or end of the selection"),
    (
        "On a clicked grip",
        "Left / Right, Home and End move that grip",
    ),
    ("Ctrl+S", "Save the selection as a new clip"),
    ("Esc", "Cancel saving"),
    ("Ctrl+L", "Open the latest clip"),
    ("Ctrl+O", "Play the last saved clip in the default player"),
];

fn header(ui: &mut egui::Ui, app: &EditorApp, actions: &mut Actions) {
    let saving = app.saving();
    ui.horizontal(|ui| {
        let (name, detail) = match &app.doc {
            Doc::Ready(s) => (
                super::file_name(&s.path),
                Some(format!(
                    "{} x {}  ·  {}  ·  {}",
                    s.size[0],
                    s.size[1],
                    format_time(s.frames.duration(), s.style),
                    format_size(s.frames.estimate_bytes(s.frames.all())).replace("about ", "")
                )),
            ),
            Doc::Loading { path, .. } => (super::file_name(path), None),
            Doc::Empty | Doc::Failed { .. } => ("No clip open".to_owned(), None),
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add(
                egui::Label::new(
                    RichText::new(name)
                        .font(theme::semibold(theme::TEXT_TITLE))
                        .color(theme::TEXT),
                )
                .truncate(),
            );
            if let Some(detail) = detail {
                ui.label(theme::muted(&detail));
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let press = if saving {
                Press::Blocked
            } else {
                Press::Allowed
            };
            if theme::button(ui, "Open…", press)
                .on_hover_text("Open another .mp4 file (or drop one on this window)")
                .clicked()
            {
                actions.open = true;
            }
            if theme::button(ui, "Open latest", press)
                .on_hover_text("Open the newest clip in the Clips folder (Ctrl+L)")
                .clicked()
            {
                actions.open_latest = true;
            }
            ui.menu_button(theme::muted("Shortcuts"), |ui| {
                egui::Grid::new("shortcuts").show(ui, |ui| {
                    for (keys, what) in SHORTCUTS {
                        ui.label(RichText::new(keys).color(theme::TEXT));
                        ui.label(theme::muted(what));
                        ui.end_row();
                    }
                });
            });
        });
    });
}

/// The picture, letterboxed in a black frame, with a label while a grip is dragged.
fn preview(ui: &mut egui::Ui, s: &Session) {
    let area = ui.available_rect_before_wrap();
    let (rect, _) = ui.allocate_exact_size(area.size(), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(10), Color32::BLACK);
    let aspect = if s.size[1] > 0 {
        f32::from(u16::try_from(s.size[0]).unwrap_or(16))
            / f32::from(u16::try_from(s.size[1]).unwrap_or(9))
    } else {
        16.0 / 9.0
    };
    let fit = if rect.width() / rect.height().max(1.0) > aspect {
        vec2(rect.height() * aspect, rect.height())
    } else {
        vec2(rect.width(), rect.width() / aspect)
    };
    let picture = Rect::from_center_size(rect.center(), fit);
    match &s.preview {
        Some(texture) => {
            painter.image(
                texture.id(),
                picture,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Loading the picture…",
                egui::FontId::proportional(theme::TEXT_BODY),
                theme::TEXT_MUTED,
            );
        }
    }
    if let Some(grip) = s.dragging {
        let (what, frame) = match grip {
            Grip::Start => ("New start", s.sel.first),
            Grip::End => ("New end", s.sel.last),
        };
        let t = match grip {
            Grip::Start => s.frames.start(frame),
            Grip::End => s.frames.end(frame),
        };
        let text = format!("{what}  {}", format_time(t, s.style));
        let galley =
            painter.layout_no_wrap(text, theme::semibold(theme::TEXT_BODY), theme::ON_CRIMSON);
        let chip = Rect::from_min_size(
            picture.left_top() + vec2(12.0, 12.0),
            galley.size() + vec2(20.0, 10.0),
        );
        painter.rect_filled(chip, CornerRadius::same(6), theme::CRIMSON);
        painter.galley(chip.min + vec2(10.0, 5.0), galley, theme::ON_CRIMSON);
    }
}

/// Transport row, timeline and the selection's numbers.
fn controls(ui: &mut egui::Ui, s: &mut Session, sound: Sound, actions: &mut Actions) {
    let playing = s.media.is_playing();
    ui.horizontal(|ui| {
        let (icon, label) = if playing {
            (Glyph::Pause, "Pause (Space)")
        } else {
            (Glyph::Play, "Play the selection (Space)")
        };
        if glyph_button(ui, icon, label, Fill::Crimson).clicked() {
            s.toggle_play();
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new(format_time(s.frames.start(s.playhead), s.style))
                .font(theme::semibold(theme::TEXT_BODY))
                .color(theme::TEXT),
        );
        ui.label(theme::muted(&format!(
            "/ {}",
            format_time(s.frames.duration(), s.style)
        )));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (glyph, label, next) = match sound {
                Sound::On => (Glyph::Sound, "Mute", Sound::Muted),
                Sound::Muted => (Glyph::Muted, "Unmute", Sound::On),
            };
            if glyph_button(ui, glyph, label, Fill::Plain).clicked() {
                actions.sound = Some(next);
            }
            ui.add_space(8.0);
            if theme::button(ui, "End here", Press::Allowed)
                .on_hover_text("End the selection on the frame at the playhead (C)")
                .clicked()
            {
                s.end_at_playhead();
            }
            if theme::button(ui, "Start here", Press::Allowed)
                .on_hover_text("Start the selection on the key frame nearest the playhead (Z)")
                .clicked()
            {
                s.start_at_playhead();
            }
        });
    });
    ui.add_space(6.0);
    let outcome = timeline::show(
        ui,
        &s.frames,
        &mut s.sel,
        s.playhead,
        &s.thumb_textures,
        &mut s.drag,
    );
    s.dragging = outcome.dragging;
    s.layout = outcome.layout;
    match outcome.change {
        Some(Change::Grip(grip)) => s.grip_moved(grip),
        Some(Change::Playhead(frame)) => s.seek(frame),
        None => {}
    }
    ui.add_space(8.0);
    numbers(ui, s);
}

fn numbers(ui: &mut egui::Ui, s: &Session) {
    let f = &s.frames;
    let value = |ui: &mut egui::Ui, name: &str, text: String| {
        ui.label(theme::muted(name));
        ui.label(
            RichText::new(text)
                .font(theme::semibold(theme::TEXT_BODY))
                .color(theme::TEXT),
        );
        ui.add_space(14.0);
    };
    ui.horizontal(|ui| {
        value(ui, "Start", format_time(f.start(s.sel.first), s.style));
        value(ui, "End", format_time(f.end(s.sel.last), s.style));
        value(
            ui,
            "Selected",
            format!(
                "{} of {}",
                format_time(f.span(s.sel), s.style),
                format_time(f.duration(), s.style)
            ),
        );
        value(ui, "New file", format_size(f.estimate_bytes(s.sel)));
    });
}

fn action_bar(
    ui: &mut egui::Ui,
    s: &mut Session,
    save: &SaveState,
    status: Option<&(String, Tone)>,
    actions: &mut Actions,
) {
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        match save {
            SaveState::Running(saving) => {
                if theme::button(
                    ui,
                    if saving.is_cancelling() { "Cancelling…" } else { "Cancel" },
                    if saving.is_cancelling() { Press::Blocked } else { Press::Allowed },
                )
                .clicked()
                {
                    actions.cancel_save = true;
                }
                let fraction = saving.fraction();
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(ui.available_width().min(520.0))
                        .desired_height(10.0)
                        .fill(theme::CRIMSON_BRIGHT)
                        .corner_radius(CornerRadius::same(5)),
                );
                let percent = (fraction * 100.0).round();
                ui.label(theme::muted(&format!(
                    "Saving {}…  {percent:.0} %",
                    super::file_name(&saving.target)
                )));
            }
            SaveState::Idle | SaveState::Saved { .. } => {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::primary_button(ui, "Save as new clip", Press::Allowed)
                        .on_hover_text("Write the selection to a new file next to this one. The original is not changed.")
                        .clicked()
                    {
                        actions.save = true;
                    }
                    let full = s.sel == s.frames.all();
                    if theme::button(ui, "Reset", if full { Press::Blocked } else { Press::Allowed })
                        .on_hover_text("Select the whole clip again")
                        .clicked()
                    {
                        s.reset();
                    }
                    if matches!(save, SaveState::Saved { .. })
                        && theme::button(ui, "Show in folder", Press::Allowed).clicked()
                    {
                        actions.show_in_folder = true;
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        if let Some((text, tone)) = status {
                            theme::status(ui, text, *tone);
                        } else {
                            ui.label(theme::muted(
                                "Drag the grips to trim. The start snaps to key frames; nothing is re-encoded. Ctrl+S saves.",
                            ));
                        }
                    });
                });
            }
        }
    });
}

/// No file (or one that cannot be edited): a card that says what to do.
fn empty(
    ui: &mut egui::Ui,
    problem: Option<&str>,
    status: Option<&(String, Tone)>,
    actions: &mut Actions,
) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 120.0).max(12.0));
        ui.set_max_width(520.0);
        theme::card(
            ui,
            if problem.is_some() { "This clip cannot be edited" } else { "Trim a clip" },
            None,
            |ui| {
                match problem {
                    Some(text) => theme::status(ui, text, Tone::Bad),
                    None => {
                        ui.label(theme::muted(
                            "Open a clip, then drag the grips to cut its start and end. The new file is saved next to the original, which stays as it is.",
                        ));
                    }
                }
                if let Some((text, tone)) = status {
                    theme::status(ui, text, *tone);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "Open…", Press::Allowed).clicked() {
                        actions.open = true;
                    }
                    ui.label(theme::muted("or drop an .mp4 file on this window"));
                });
            },
        );
    });
}

/// While files are dragged over the window.
fn drop_overlay(ctx: &egui::Context) {
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let rect = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("rc-drop"),
    ));
    painter.rect_filled(rect, 0.0, Color32::from_black_alpha(200));
    painter.rect_stroke(
        rect.shrink(12.0),
        CornerRadius::same(12),
        Stroke::new(2.0, theme::CRIMSON_BRIGHT),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Drop an .mp4 file to open it",
        theme::semibold(theme::TEXT_HEADER),
        theme::TEXT,
    );
}

// ----- drawn transport icons ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Glyph {
    Play,
    Pause,
    Sound,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    Crimson,
    Plain,
}

fn glyph_button(ui: &mut egui::Ui, glyph: Glyph, label: &str, fill: Fill) -> egui::Response {
    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(36.0), sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let (bg, fg) = match (fill, enabled) {
            (_, false) => (theme::CONTROL.gamma_multiply(0.5), theme::TEXT_MUTED),
            (Fill::Crimson, true) if response.is_pointer_button_down_on() => {
                (theme::CRIMSON_PRESSED, theme::ON_CRIMSON)
            }
            (Fill::Crimson, true) if response.hovered() => {
                (theme::CRIMSON_HOVER, theme::ON_CRIMSON)
            }
            (Fill::Crimson, true) => (theme::CRIMSON, theme::ON_CRIMSON),
            (Fill::Plain, true) if response.hovered() => (theme::CONTROL_HOVER, theme::TEXT),
            (Fill::Plain, true) => (theme::CONTROL, theme::TEXT),
        };
        let stroke = if response.has_focus() {
            Stroke::new(2.0, theme::FOCUS)
        } else {
            Stroke::new(
                1.0,
                if fill == Fill::Plain {
                    theme::BORDER
                } else {
                    bg
                },
            )
        };
        painter.rect(rect, CornerRadius::same(18), bg, stroke, StrokeKind::Inside);
        paint_glyph(painter, rect.center(), glyph, fg);
    }
    let response = response.on_hover_text(label);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn paint_glyph(painter: &egui::Painter, c: egui::Pos2, glyph: Glyph, color: Color32) {
    match glyph {
        Glyph::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    c + vec2(-4.0, -7.0),
                    c + vec2(7.0, 0.0),
                    c + vec2(-4.0, 7.0),
                ],
                color,
                Stroke::NONE,
            ));
        }
        Glyph::Pause => {
            for dx in [-4.5, 1.5] {
                painter.rect_filled(
                    Rect::from_min_size(c + vec2(dx, -7.0), vec2(3.5, 14.0)),
                    1.0,
                    color,
                );
            }
        }
        Glyph::Sound | Glyph::Muted => {
            let x = c.x - 3.0;
            let y = c.y;
            painter.rect_filled(
                Rect::from_min_max(pos2(x - 5.0, y - 2.8), pos2(x - 2.0, y + 2.8)),
                0.5,
                color,
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pos2(x - 2.0, y - 2.8),
                    pos2(x + 2.0, y - 6.5),
                    pos2(x + 2.0, y + 6.5),
                    pos2(x - 2.0, y + 2.8),
                ],
                color,
                Stroke::NONE,
            ));
            let stroke = Stroke::new(1.6, color);
            if glyph == Glyph::Sound {
                for r in [3.5_f32, 6.5] {
                    let points: Vec<egui::Pos2> = (0..=10u8)
                        .map(|i| {
                            let f = f32::from(i) / 10.0;
                            pos2(x + 3.0, y) + r * Vec2::angled(egui::lerp(-0.8..=0.8, f))
                        })
                        .collect();
                    painter.add(egui::Shape::line(points, stroke));
                }
            } else {
                painter.line_segment([pos2(x + 4.5, y - 3.5), pos2(x + 11.0, y + 3.5)], stroke);
                painter.line_segment([pos2(x + 4.5, y + 3.5), pos2(x + 11.0, y - 3.5)], stroke);
            }
        }
    }
}
