//! The sound volume slider of the settings window.

use eframe::egui;

use crate::config;

/// Width of the slider's rail, in points.
const RAIL: f32 = 140.0;

/// Shows the slider. A volume of zero means no sound, which is what the notifications switch
/// says: once the slider rests at zero (let go there, or brought there with the keyboard) the
/// inner value is `true`, for the caller to switch the notifications off, and the volume is
/// back at the last audible one for when they are switched on again. While the slider is
/// still held it may reach zero and leave it again without any of that.
pub fn slider(
    ui: &mut egui::Ui,
    volume: &mut u8,
    before_drag: &mut u8,
) -> egui::InnerResponse<bool> {
    ui.spacing_mut().slider_width = RAIL;
    let before = *volume;
    let response = ui.add(
        egui::Slider::new(volume, 0..=config::MAX_FEEDBACK_VOLUME)
            .suffix(" %")
            .trailing_fill(true),
    );
    if response.drag_started() || (response.changed() && !response.dragged()) {
        *before_drag = before;
    }
    let held = response.dragged() || response.is_pointer_button_down_on();
    let rests_at_zero = *volume == 0 && !held;
    if rests_at_zero {
        *volume = if *before_drag > 0 {
            *before_drag
        } else {
            config::DEFAULT_FEEDBACK_VOLUME
        };
    }
    egui::InnerResponse::new(rests_at_zero, response)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Window {
        ctx: egui::Context,
        volume: u8,
        before_drag: u8,
    }

    impl Window {
        fn new(volume: u8) -> Self {
            Self {
                ctx: egui::Context::default(),
                volume,
                before_drag: volume,
            }
        }

        /// One frame with these events: whether the notifications are to be switched off, and
        /// where the slider is.
        fn frame(&mut self, events: Vec<egui::Event>) -> (bool, egui::Rect) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                events,
                ..Default::default()
            };
            let mut seen = None;
            let output = self.ctx.run_ui(input, |ui| {
                let slider = slider(ui, &mut self.volume, &mut self.before_drag);
                seen = Some((slider.inner, slider.response.rect));
            });
            output.drop_without_applying_deltas();
            seen.unwrap()
        }
    }

    fn press(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn zero_counts_only_when_the_slider_is_let_go() {
        let mut window = Window::new(40);
        let (_, rect) = window.frame(Vec::new());
        let grab = egui::pos2(rect.left() + RAIL / 2.0, rect.center().y);
        let far_left = egui::pos2(rect.left() - 100.0, rect.center().y);

        window.frame(vec![egui::Event::PointerMoved(grab)]);
        window.frame(vec![press(grab)]);
        // Held at zero, for as long as it takes: nothing is switched off.
        for _ in 0..3 {
            let (off, _) = window.frame(vec![egui::Event::PointerMoved(far_left)]);
            assert!(!off);
            assert_eq!(window.volume, 0);
        }
        // Let go at zero: notifications off, and the volume from before the drag is kept.
        let (off, _) = window.frame(vec![release(far_left)]);
        assert!(off);
        assert_eq!(window.volume, 40);
    }

    #[test]
    fn passing_through_zero_and_back_changes_only_the_volume() {
        let mut window = Window::new(40);
        let (_, rect) = window.frame(Vec::new());
        let grab = egui::pos2(rect.left() + RAIL / 2.0, rect.center().y);
        let far_left = egui::pos2(rect.left() - 100.0, rect.center().y);
        let far_right = egui::pos2(rect.left() + RAIL + 100.0, rect.center().y);

        window.frame(vec![egui::Event::PointerMoved(grab)]);
        window.frame(vec![press(grab)]);
        let (off, _) = window.frame(vec![egui::Event::PointerMoved(far_left)]);
        assert!(!off);
        assert_eq!(window.volume, 0);
        let (off, _) = window.frame(vec![egui::Event::PointerMoved(far_right)]);
        assert!(!off);
        let (off, _) = window.frame(vec![release(far_right)]);
        assert!(!off);
        assert_eq!(window.volume, config::MAX_FEEDBACK_VOLUME);
        // Nothing more happens in the frames after.
        let (off, _) = window.frame(Vec::new());
        assert!(!off);
        assert_eq!(window.volume, config::MAX_FEEDBACK_VOLUME);
    }
}
