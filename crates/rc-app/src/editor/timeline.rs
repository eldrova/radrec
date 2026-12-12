//! The trim timeline: a thumbnail strip inside a crimson frame with a grip at each end, the
//! parts outside the selection dimmed, and a playhead. The left grip snaps to key frames (their
//! ticks show while it is held or focused); the right grip moves by single frames.

use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, Id, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, pos2,
    vec2,
};

use super::model::{Frames, Selection};
use crate::settings::theme;

/// Width of a grip as drawn; it is grabbed over [`GRIP_HIT`].
const GRIP_W: f32 = 16.0;
/// Grab width of a grip (at least 24 px, the WCAG target size).
const GRIP_HIT: f32 = 28.0;
const STRIP_H: f32 = 64.0;
/// Room above the strip for the key-frame ticks and the playhead's knob.
const TICK_H: f32 = 12.0;
const FRAME_STROKE: f32 = 3.0;
const RADIUS: u8 = 8;
const DIM: Color32 = Color32::from_black_alpha(176);

/// Which grip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grip {
    Start,
    End,
}

impl Grip {
    pub fn id(self) -> Id {
        match self {
            Self::Start => Id::unique("rc-editor-grip-start"),
            Self::End => Id::unique("rc-editor-grip-end"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Start => "Start of the selection",
            Self::End => "End of the selection",
        }
    }
}

/// What the user did on the timeline this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// A grip moved (the selection was updated).
    Grip(Grip),
    /// The playhead was put on a frame.
    Playhead(usize),
}

/// What the timeline reports back.
#[derive(Debug, Default)]
pub struct Outcome {
    pub change: Option<Change>,
    /// The grip being dragged, if any.
    pub dragging: Option<Grip>,
    pub layout: Option<Layout>,
}

/// Where the timeline's parts were drawn (after this frame's changes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub strip: Rect,
    pub start_x: f32,
    pub end_x: f32,
}

/// State kept between frames: where in a grip it was grabbed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Drag {
    grab_offset: f32,
}

struct Geometry {
    strip: Rect,
    duration: f32,
}

impl Geometry {
    fn x(&self, t: Duration) -> f32 {
        let f = if self.duration > 0.0 {
            (t.as_secs_f32() / self.duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        egui::lerp(self.strip.left()..=self.strip.right(), f)
    }

    fn time(&self, x: f32) -> Duration {
        let f = ((x - self.strip.left()) / self.strip.width().max(1.0)).clamp(0.0, 1.0);
        Duration::from_secs_f32(f * self.duration)
    }
}

/// Draws the timeline and applies drags to `sel`. `thumbs` has one entry per slot.
pub fn show(
    ui: &mut egui::Ui,
    frames: &Frames,
    sel: &mut Selection,
    playhead: usize,
    thumbs: &[Option<TextureHandle>],
    drag: &mut Drag,
) -> Outcome {
    let width = ui.available_width();
    let (outer, _) = ui.allocate_exact_size(vec2(width, STRIP_H + TICK_H), Sense::hover());
    let strip = Rect::from_min_max(
        pos2(outer.left() + GRIP_W, outer.top() + TICK_H),
        pos2(outer.right() - GRIP_W, outer.bottom()),
    );
    let geo = Geometry {
        strip,
        duration: frames.duration().as_secs_f32(),
    };
    let mut outcome = Outcome::default();

    // The strip itself: click or drag to put the playhead somewhere.
    let track = ui.interact(
        strip,
        Id::unique("rc-editor-track"),
        Sense::click_and_drag(),
    );
    if (track.clicked() || track.dragged())
        && let Some(p) = track.interact_pointer_pos()
    {
        let frame = frames.frame_at(geo.time(p.x));
        outcome.change = Some(Change::Playhead(frame));
    }

    let start_x = geo.x(frames.start(sel.first));
    let end_x = geo.x(frames.end(sel.last));
    let start = grip_response(ui, Grip::Start, start_x, strip);
    let end = grip_response(ui, Grip::End, end_x, strip);

    for (grip, response) in [(Grip::Start, &start), (Grip::End, &end)] {
        if response.drag_started()
            && let Some(p) = ui.input(|i| i.pointer.press_origin())
        {
            // Where the button went down, not where the drag was recognised: the grip has
            // not moved since the press.
            let edge = if grip == Grip::Start { start_x } else { end_x };
            drag.grab_offset = p.x - edge;
            response.request_focus();
        }
        if response.clicked() {
            response.request_focus();
        }
        if response.dragged() {
            outcome.dragging = Some(grip);
            if let Some(p) = response.interact_pointer_pos() {
                let t = geo.time(p.x - drag.grab_offset);
                let moved = match grip {
                    Grip::Start => {
                        let first = frames.snap_start(t, sel.last);
                        std::mem::replace(&mut sel.first, first) != first
                    }
                    Grip::End => {
                        // The frame whose end is nearest the edge.
                        let at = frames.frame_at(t);
                        let mid = frames.start(at) + (frames.end(at) - frames.start(at)) / 2;
                        let last = if t < mid { at.saturating_sub(1) } else { at };
                        let last = last.max(sel.first);
                        std::mem::replace(&mut sel.last, last) != last
                    }
                };
                if moved || response.drag_started() {
                    tracing::debug!(
                        ?grip,
                        x = p.x,
                        ?t,
                        first = sel.first,
                        last = sel.last,
                        "grip dragged"
                    );
                    outcome.change = Some(Change::Grip(grip));
                }
            }
        }
    }

    // ----- painting ---------------------------------------------------------------------
    let painter = ui.painter_at(outer.expand(4.0));
    let radius = CornerRadius::same(RADIUS);
    painter.rect_filled(strip, radius, theme::SUNKEN);
    paint_thumbs(&painter, strip, thumbs);
    // Outside the selection: dimmed.
    let start_x = geo.x(frames.start(sel.first));
    let end_x = geo.x(frames.end(sel.last));
    if start_x > strip.left() {
        painter.rect_filled(
            Rect::from_min_max(strip.min, pos2(start_x, strip.bottom())),
            CornerRadius {
                nw: RADIUS,
                sw: RADIUS,
                ..CornerRadius::ZERO
            },
            DIM,
        );
    }
    if end_x < strip.right() {
        painter.rect_filled(
            Rect::from_min_max(pos2(end_x, strip.top()), strip.max),
            CornerRadius {
                ne: RADIUS,
                se: RADIUS,
                ..CornerRadius::ZERO
            },
            DIM,
        );
    }
    let start_focus = start.has_focus();
    if outcome.dragging == Some(Grip::Start) || start_focus {
        paint_key_ticks(&painter, frames, &geo, outer.top());
    }
    // The frame: top and bottom bars between the grips.
    let bar = theme::CRIMSON_BRIGHT;
    let top = Rect::from_min_max(
        pos2(start_x, strip.top()),
        pos2(end_x, strip.top() + FRAME_STROKE),
    );
    let bottom = Rect::from_min_max(
        pos2(start_x, strip.bottom() - FRAME_STROKE),
        pos2(end_x, strip.bottom()),
    );
    painter.rect_filled(top, 0.0, bar);
    painter.rect_filled(bottom, 0.0, bar);
    paint_grip(&painter, Grip::Start, start_x, strip, &start);
    paint_grip(&painter, Grip::End, end_x, strip, &end);
    paint_playhead(&painter, geo.x(frames.start(playhead)), strip);
    outcome.layout = Some(Layout {
        strip,
        start_x,
        end_x,
    });
    outcome
}

fn grip_rect(grip: Grip, edge: f32, strip: Rect, width: f32) -> Rect {
    let (left, right) = match grip {
        Grip::Start => (edge - width, edge),
        Grip::End => (edge, edge + width),
    };
    Rect::from_min_max(pos2(left, strip.top()), pos2(right, strip.bottom()))
}

fn grip_response(ui: &mut egui::Ui, grip: Grip, edge: f32, strip: Rect) -> egui::Response {
    // The hit area reaches a little into the selection so a grip at the strip's edge is easy
    // to take.
    let drawn = grip_rect(grip, edge, strip, GRIP_W);
    let extra = (GRIP_HIT - GRIP_W) / 2.0;
    let hit = drawn.expand2(vec2(extra, 0.0));
    let response = ui
        .interact(hit, grip.id(), Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, grip.label()));
    if response.has_focus() {
        // Arrow keys move the grip instead of the focus.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                grip.id(),
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: false,
                    tab: false,
                    escape: false,
                },
            );
        });
    }
    response
}

fn paint_grip(painter: &egui::Painter, grip: Grip, edge: f32, strip: Rect, r: &egui::Response) {
    let rect = grip_rect(grip, edge, strip, GRIP_W);
    let fill = if r.dragged() {
        theme::CRIMSON_BRIGHT
    } else if r.hovered() {
        theme::CRIMSON_HOVER
    } else {
        theme::CRIMSON
    };
    let corners = match grip {
        Grip::Start => CornerRadius {
            nw: RADIUS,
            sw: RADIUS,
            ..CornerRadius::ZERO
        },
        Grip::End => CornerRadius {
            ne: RADIUS,
            se: RADIUS,
            ..CornerRadius::ZERO
        },
    };
    painter.rect_filled(rect, corners, fill);
    // A chevron pointing outwards, in white.
    let c = rect.center();
    let dir = match grip {
        Grip::Start => -1.0,
        Grip::End => 1.0,
    };
    let stroke = Stroke::new(2.5, theme::ON_CRIMSON);
    painter.line_segment(
        [c + vec2(-dir * 2.5, -7.0), c + vec2(dir * 2.5, 0.0)],
        stroke,
    );
    painter.line_segment(
        [c + vec2(dir * 2.5, 0.0), c + vec2(-dir * 2.5, 7.0)],
        stroke,
    );
    if r.has_focus() {
        // A dark gap, then the ring, so it stands apart from the crimson grip.
        painter.rect_stroke(
            rect.expand(1.0),
            CornerRadius::same(RADIUS + 1),
            Stroke::new(2.0, theme::BG),
            StrokeKind::Outside,
        );
        painter.rect_stroke(
            rect.expand(3.0),
            CornerRadius::same(RADIUS + 3),
            Stroke::new(2.0, theme::FOCUS),
            StrokeKind::Outside,
        );
    }
}

fn paint_thumbs(painter: &egui::Painter, strip: Rect, thumbs: &[Option<TextureHandle>]) {
    let n = thumbs.len();
    if n == 0 {
        return;
    }
    #[expect(clippy::cast_precision_loss, reason = "a dozen slots; exact in f32")]
    let slot_w = strip.width() / n as f32;
    for (i, thumb) in thumbs.iter().enumerate() {
        let Some(texture) = thumb else { continue };
        #[expect(clippy::cast_precision_loss, reason = "slot index below a dozen")]
        let left = strip.left() + slot_w * i as f32;
        let slot = Rect::from_min_size(pos2(left, strip.top()), vec2(slot_w, strip.height()));
        // Fill the slot, cropping the picture's middle.
        let [tw, th] = texture.resolution_vec2().into();
        let (sa, ta) = (slot.width() / slot.height(), tw / th.max(1.0));
        let uv = if ta > sa {
            let w = sa / ta;
            Rect::from_min_max(pos2(0.5 - w / 2.0, 0.0), pos2(0.5 + w / 2.0, 1.0))
        } else {
            let h = ta / sa;
            Rect::from_min_max(pos2(0.0, 0.5 - h / 2.0), pos2(1.0, 0.5 + h / 2.0))
        };
        painter.image(texture.id(), slot, uv, Color32::WHITE);
    }
}

/// Small marks above the strip where the start can go.
fn paint_key_ticks(painter: &egui::Painter, frames: &Frames, geo: &Geometry, top: f32) {
    let mut last_x = f32::NEG_INFINITY;
    for &key in frames.keys() {
        let x = geo.x(frames.start(key));
        // Too dense to tell apart: leave some out.
        if x - last_x < 3.0 {
            continue;
        }
        last_x = x;
        painter.line_segment(
            [pos2(x, top + 3.0), pos2(x, top + TICK_H - 2.0)],
            Stroke::new(1.5, theme::TEXT_MUTED),
        );
    }
}

fn paint_playhead(painter: &egui::Painter, x: f32, strip: Rect) {
    let line = Rect::from_min_max(
        pos2(x - 1.0, strip.top() - 4.0),
        pos2(x + 1.0, strip.bottom() + 4.0),
    );
    painter.rect_filled(line.expand(1.0), 1.5, Color32::from_black_alpha(140));
    painter.rect_filled(line, 1.0, theme::TEXT);
    let knob = Pos2::new(x, strip.top() - 5.0);
    painter.circle_filled(knob, 4.5, theme::TEXT);
}
