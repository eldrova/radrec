//! The settings window's look: one set of colour, type and spacing tokens and the few widgets
//! built from them. Nothing else in the window names a colour.
//!
//! Dark mode on neutral near-black surfaces, so the logo's crimson is the only colour that
//! stands out. Crimson has two roles: the logo's dark fold (`CRIMSON`) fills controls that carry
//! white text (6.1:1), the logo's bright face (`CRIMSON_BRIGHT`) draws marks, indicators and the
//! selection bar (4.5:1 on a card), and a lighter tint (`FOCUS`) draws the keyboard focus ring.
//! Every text colour below meets 4.5:1 on the surfaces it is used on.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText,
    Shadow, Stroke, TextStyle, Vec2,
};

// ----- colour tokens -------------------------------------------------------------------------

/// Window background.
pub const BG: Color32 = Color32::from_rgb(0x0C, 0x0C, 0x0E);
/// Cards, popups, dialogs.
pub const SURFACE: Color32 = Color32::from_rgb(0x18, 0x18, 0x1C);
/// Text fields and the track of segmented controls: sunk below the card.
pub const SUNKEN: Color32 = Color32::from_rgb(0x10, 0x10, 0x13);
/// Buttons at rest.
pub const CONTROL: Color32 = Color32::from_rgb(0x24, 0x24, 0x2A);
pub const CONTROL_HOVER: Color32 = Color32::from_rgb(0x2E, 0x2E, 0x35);
pub const CONTROL_PRESSED: Color32 = Color32::from_rgb(0x36, 0x36, 0x3E);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x31);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x45, 0x45, 0x4F);
/// Body text: 15.2:1 on a card.
pub const TEXT: Color32 = Color32::from_rgb(0xED, 0xED, 0xF0);
/// Secondary text: 6.9:1 on a card.
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0xA1, 0xA1, 0xAA);
/// The logo's dark fold: fills that carry white text.
pub const CRIMSON: Color32 = Color32::from_rgb(0xC5, 0x07, 0x1F);
pub const CRIMSON_HOVER: Color32 = Color32::from_rgb(0xD6, 0x0A, 0x24);
pub const CRIMSON_PRESSED: Color32 = Color32::from_rgb(0xA8, 0x05, 0x1A);
/// Hover fill of [`accent_button`]: a dark crimson tint, white text stays above 10:1.
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x3A, 0x0B, 0x13);
/// The logo's bright face: marks and indicators, never small text on white.
pub const CRIMSON_BRIGHT: Color32 = Color32::from_rgb(0xFA, 0x1F, 0x2D);
/// Keyboard focus ring: 5.3:1 on a card.
pub const FOCUS: Color32 = Color32::from_rgb(0xFF, 0x46, 0x55);
pub const ON_CRIMSON: Color32 = Color32::WHITE;
pub const GOOD: Color32 = Color32::from_rgb(0x5F, 0xD3, 0x8D);
pub const WARN: Color32 = Color32::from_rgb(0xF5, 0xB0, 0x41);
pub const BAD: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x6B);

// ----- type and shape tokens -----------------------------------------------------------------

/// Family for headings and emphasis: Segoe UI Semibold when Windows has it.
pub const SEMIBOLD: &str = "semibold";
pub const TEXT_SMALL: f32 = 12.5;
pub const TEXT_BODY: f32 = 14.0;
pub const TEXT_TITLE: f32 = 15.5;
pub const TEXT_HEADER: f32 = 19.0;
const RADIUS_CONTROL: u8 = 6;
const RADIUS_CARD: u8 = 10;
/// Space between cards and around the page.
pub const GAP: f32 = 12.0;
/// Height of a window's bottom action bar: a 32 px button with 12 px above and below.
pub const ACTION_BAR_HEIGHT: f32 = 56.0;

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

/// What a status message is about. The badge's mark differs (a check or `!`), not only its
/// colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

impl Tone {
    pub fn color(self) -> Color32 {
        match self {
            Self::Good => GOOD,
            Self::Warn => WARN,
            Self::Bad => BAD,
        }
    }
}

// ----- setup ---------------------------------------------------------------------------------

/// Uses Segoe UI (the Windows UI font) when it can be read, egui's own font otherwise. The
/// semibold family always exists, so text asking for it never fails.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var_os("WINDIR")
        .map(|windir| std::path::PathBuf::from(windir).join("Fonts"))
        .unwrap_or_default();
    let read = |file: &str| match std::fs::read(dir.join(file)) {
        Ok(bytes) => Some(Arc::new(FontData::from_owned(bytes))),
        Err(error) => {
            tracing::info!(file, %error, "system font not used");
            None
        }
    };
    let proportional = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut regular = proportional;
    if let Some(data) = read("segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), data);
        regular.insert(0, "segoe".into());
    }
    let mut strong = regular.clone();
    if let Some(data) = read("seguisb.ttf") {
        fonts.font_data.insert("segoe-semibold".into(), data);
        strong.insert(0, "segoe-semibold".into());
    }
    fonts.families.insert(FontFamily::Proportional, regular);
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD.into()), strong);
    ctx.set_fonts(fonts);
}

/// Applies the tokens to every egui style.
pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(TEXT_SMALL)),
            (TextStyle::Body, FontId::proportional(TEXT_BODY)),
            (TextStyle::Button, FontId::proportional(TEXT_BODY)),
            (TextStyle::Heading, semibold(TEXT_HEADER)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();

        let spacing = &mut style.spacing;
        spacing.item_spacing = Vec2::new(8.0, 8.0);
        spacing.button_padding = Vec2::new(12.0, 5.0);
        spacing.interact_size = Vec2::new(40.0, 30.0);
        spacing.window_margin = Margin::same(16);
        spacing.menu_margin = Margin::same(6);

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.window_corner_radius = CornerRadius::same(RADIUS_CARD);
        v.menu_corner_radius = CornerRadius::same(8);
        v.window_shadow = Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(140),
        };
        v.popup_shadow = Shadow {
            offset: [0, 4],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(120),
        };
        v.faint_bg_color = SURFACE;
        v.extreme_bg_color = SUNKEN;
        v.text_edit_bg_color = Some(SUNKEN);
        v.hyperlink_color = FOCUS;
        v.warn_fg_color = WARN;
        v.error_fg_color = BAD;
        v.text_cursor.stroke = Stroke::new(2.0, FOCUS);
        // Selected chips and segments: crimson with white text. A focused text field is
        // outlined in the same white.
        v.selection.bg_fill = CRIMSON;
        v.selection.stroke = Stroke::new(1.0, ON_CRIMSON);

        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

        w.inactive.bg_fill = CONTROL;
        w.inactive.weak_bg_fill = CONTROL;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);
        w.inactive.expansion = 0.0;

        w.hovered.bg_fill = CONTROL_HOVER;
        w.hovered.weak_bg_fill = CONTROL_HOVER;
        w.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
        w.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);
        w.hovered.expansion = 0.0;

        // Pressed and keyboard-focused: the crimson focus ring.
        w.active.bg_fill = CONTROL_PRESSED;
        w.active.weak_bg_fill = CONTROL_PRESSED;
        w.active.bg_stroke = Stroke::new(2.0, FOCUS);
        w.active.fg_stroke = Stroke::new(1.0, TEXT);
        w.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);
        w.active.expansion = 0.0;

        w.open.bg_fill = CONTROL_HOVER;
        w.open.weak_bg_fill = CONTROL_HOVER;
        w.open.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.open.fg_stroke = Stroke::new(1.0, TEXT);
        w.open.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    });
}

// ----- building blocks -----------------------------------------------------------------------

/// A section: a raised card with a title, an optional one-line description and its rows.
pub fn card<R>(
    ui: &mut egui::Ui,
    title: &str,
    description: Option<&str>,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).font(semibold(TEXT_TITLE)).color(TEXT));
            if let Some(description) = description {
                ui.add_space(-4.0);
                ui.label(muted(description));
            }
            ui.add_space(4.0);
            add_contents(ui)
        })
        .inner
}

/// Secondary text.
pub fn muted(text: &str) -> RichText {
    RichText::new(text).size(TEXT_SMALL).color(TEXT_MUTED)
}

/// A thin line between the rows of a card.
pub fn divider(ui: &mut egui::Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, BORDER);
}

/// A setting: its name (and what it does) on the left, its control on the right.
pub fn row<R>(
    ui: &mut egui::Ui,
    label: &str,
    description: Option<&str>,
    control: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    // `horizontal` starts one control high and grows with the text, so the row never takes
    // the rest of the page's height.
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let result = control(ui);
            ui.add_space(12.0);
            match description {
                // One line: centred on the control by the row's layout.
                None => {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(label).color(TEXT)).wrap());
                    });
                }
                Some(description) => {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.add(egui::Label::new(RichText::new(label).color(TEXT)).wrap());
                        ui.add_space(-6.0);
                        ui.add(egui::Label::new(muted(description)).wrap());
                    });
                }
            }
            result
        })
        .inner
    })
    .inner
}

/// An on/off switch. Crimson track when on; the knob's position also says it, not only the
/// colour. Space or Enter toggles it when it has the keyboard focus.
pub fn toggle(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    let size = Vec2::new(40.0, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let state = *on;
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), state, label)
    });
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_with_time(response.id, state, 0.12);
        let radius = rect.height() / 2.0;
        let (track, border) = if state {
            (CRIMSON, CRIMSON_BRIGHT)
        } else if response.hovered() {
            (CONTROL_HOVER, BORDER_STRONG)
        } else {
            (CONTROL, BORDER_STRONG)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            radius,
            track,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        let knob = if state { ON_CRIMSON } else { TEXT_MUTED };
        painter.circle_filled(egui::pos2(knob_x, rect.center().y), radius - 4.0, knob);
        if response.has_focus() {
            painter.rect_stroke(
                rect.expand(3.0),
                radius + 3.0,
                Stroke::new(2.0, FOCUS),
                egui::StrokeKind::Outside,
            );
        }
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A row of mutually exclusive choices on a sunken track; the chosen one is crimson.
/// Returns the index clicked, if any.
pub fn segmented(ui: &mut egui::Ui, labels: &[String], selected: Option<usize>) -> Option<usize> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(SUNKEN)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.spacing_mut().button_padding = Vec2::new(10.0, 3.0);
            ui.spacing_mut().interact_size.y = 26.0;
            ui.horizontal(|ui| {
                for (i, label) in labels.iter().enumerate() {
                    let button = egui::Button::selectable(selected == Some(i), label.as_str());
                    if ui
                        .add(button)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        clicked = Some(i);
                    }
                }
            });
        });
    clicked
}

/// Whether a button can be pressed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Allowed,
    Blocked,
}

/// The one main action of the window. Crimson with white text; plain grey while disabled.
pub fn primary_button(ui: &mut egui::Ui, text: &str, press: Press) -> egui::Response {
    let enabled = press == Press::Allowed;
    ui.scope(|ui| {
        if enabled {
            let w = &mut ui.visuals_mut().widgets;
            for (visuals, fill) in [
                (&mut w.inactive, CRIMSON),
                (&mut w.hovered, CRIMSON_HOVER),
                (&mut w.active, CRIMSON_PRESSED),
            ] {
                visuals.weak_bg_fill = fill;
                visuals.bg_fill = fill;
                visuals.fg_stroke = Stroke::new(1.0, ON_CRIMSON);
                if visuals.bg_stroke.color != FOCUS {
                    visuals.bg_stroke = Stroke::new(1.0, fill);
                }
            }
        }
        let text = RichText::new(text).font(semibold(TEXT_BODY));
        ui.add_enabled(
            enabled,
            egui::Button::new(text).min_size(Vec2::new(88.0, 32.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

/// A secondary action that still carries the brand: white text on a dark fill inside a bright
/// crimson outline, the same size as [`primary_button`]. A window has one filled crimson button
/// (its main action); this one sits beside it without competing.
pub fn accent_button(ui: &mut egui::Ui, text: &str, press: Press) -> egui::Response {
    let enabled = press == Press::Allowed;
    ui.scope(|ui| {
        if enabled {
            let w = &mut ui.visuals_mut().widgets;
            for (visuals, fill) in [
                (&mut w.inactive, CONTROL),
                (&mut w.hovered, ACCENT_HOVER),
                (&mut w.active, CRIMSON_PRESSED),
            ] {
                visuals.weak_bg_fill = fill;
                visuals.bg_fill = fill;
                visuals.fg_stroke = Stroke::new(1.0, ON_CRIMSON);
                if visuals.bg_stroke.color != FOCUS {
                    visuals.bg_stroke = Stroke::new(1.5, CRIMSON_BRIGHT);
                }
            }
        }
        let text = RichText::new(text).font(semibold(TEXT_BODY));
        ui.add_enabled(
            enabled,
            egui::Button::new(text).min_size(Vec2::new(88.0, 32.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

/// A plain button of the same height as [`primary_button`].
pub fn button(ui: &mut egui::Ui, text: &str, press: Press) -> egui::Response {
    let enabled = press == Press::Allowed;
    ui.add_enabled(
        enabled,
        egui::Button::new(text).min_size(Vec2::new(88.0, 32.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A drawn icon (no icon font: nothing can turn into an empty box).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// A clockwise circular arrow: back to the default.
    Reset,
    /// A speaker with two sound waves: play a test sound.
    Speaker,
}

fn paint_icon(painter: &egui::Painter, center: egui::Pos2, icon: Icon, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    match icon {
        Icon::Reset => {
            let radius = 6.5;
            let start = -std::f32::consts::FRAC_PI_2 + 0.55;
            let end = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU - 0.35;
            let at = |angle: f32| center + radius * Vec2::angled(angle);
            let points: Vec<egui::Pos2> = (0..=24)
                .map(|i| {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "i counts 0..=24 arc segments; exact in f32"
                    )]
                    let f = i as f32 / 24.0;
                    at(egui::lerp(start..=end, f))
                })
                .collect();
            painter.add(egui::Shape::line(points, stroke));
            // Arrowhead at the end, pointing on round (clockwise on screen).
            let tip_base = at(end);
            let along = Vec2::angled(end + std::f32::consts::FRAC_PI_2);
            let out = Vec2::angled(end);
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip_base + along * 3.5,
                    tip_base - along * 1.0 + out * 3.2,
                    tip_base - along * 1.0 - out * 3.2,
                ],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Speaker => {
            let x = center.x - 1.5;
            let y = center.y;
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x - 6.5, y - 2.8),
                    egui::pos2(x - 3.5, y + 2.8),
                ),
                0.5,
                color,
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(x - 3.5, y - 2.8),
                    egui::pos2(x + 0.5, y - 6.5),
                    egui::pos2(x + 0.5, y + 6.5),
                    egui::pos2(x - 3.5, y + 2.8),
                ],
                color,
                Stroke::NONE,
            ));
            for radius in [3.5_f32, 6.5] {
                let points: Vec<egui::Pos2> = (0..=12)
                    .map(|i| {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "i counts 0..=12 arc segments; exact in f32"
                        )]
                        let f = i as f32 / 12.0;
                        egui::pos2(x + 1.5, y) + radius * Vec2::angled(egui::lerp(-0.8..=0.8, f))
                    })
                    .collect();
                painter.add(egui::Shape::line(points, stroke));
            }
        }
    }
}

/// A square button with a drawn icon, as tall as [`button`]. `label` is its tooltip and its
/// name for screen readers.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, label: &str, press: Press) -> egui::Response {
    let enabled = press == Press::Allowed && ui.is_enabled();
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.0), sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            *ui.style().interact(&response)
        } else {
            ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            if enabled {
                visuals.weak_bg_fill
            } else {
                CONTROL.gamma_multiply(0.5)
            },
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let color = if enabled {
            TEXT
        } else {
            TEXT_MUTED.gamma_multiply(0.5)
        };
        paint_icon(painter, rect.center(), icon, color);
    }
    let response = response.on_hover_text(label);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// A small round badge with ✓ or ! in the tone's colour, before a status text.
fn badge(ui: &mut egui::Ui, tone: Tone) {
    let size = 16.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let painter = ui.painter();
    let c = rect.center();
    painter.circle_filled(c, size / 2.0, tone.color());
    match tone {
        // Drawn: none of the window's fonts has a check mark (it showed as an empty box).
        Tone::Good => {
            painter.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-3.8, 0.2),
                    c + Vec2::new(-1.0, 3.0),
                    c + Vec2::new(4.0, -2.8),
                ],
                Stroke::new(2.0, BG),
            ));
        }
        Tone::Warn | Tone::Bad => {
            painter.text(c, egui::Align2::CENTER_CENTER, "!", semibold(11.5), BG);
        }
    }
}

/// One status line: badge and text.
pub fn status(ui: &mut egui::Ui, text: &str, tone: Tone) {
    ui.horizontal(|ui| {
        badge(ui, tone);
        ui.add(egui::Label::new(RichText::new(text).size(TEXT_SMALL).color(tone.color())).wrap());
    });
}

/// A framed notice above the settings: badge, a title and the lines under it.
pub fn banner(ui: &mut egui::Ui, tone: Tone, title: &str, lines: &[String]) {
    egui::Frame::new()
        .fill(tone.color().gamma_multiply(0.12))
        .stroke(Stroke::new(1.0, tone.color().gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                badge(ui, tone);
                ui.add(
                    egui::Label::new(RichText::new(title).font(semibold(TEXT_BODY)).color(TEXT))
                        .wrap(),
                );
            });
            for line in lines {
                // Parser messages can carry line breaks of their own.
                let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("•  {line}"))
                            .size(TEXT_SMALL)
                            .color(TEXT),
                    )
                    .wrap(),
                );
            }
        });
}
