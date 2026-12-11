//! Converts egui key events into [`Hotkey`]s.

use eframe::egui;

use crate::hotkey::{Hotkey, Key, Modifiers};

/// Win32 virtual-key code for an egui logical key, for the keys a hotkey may use.
pub fn vk_for(key: egui::Key) -> Option<u16> {
    use egui::Key as K;
    let vk = match key {
        K::A => 0x41,
        K::B => 0x42,
        K::C => 0x43,
        K::D => 0x44,
        K::E => 0x45,
        K::F => 0x46,
        K::G => 0x47,
        K::H => 0x48,
        K::I => 0x49,
        K::J => 0x4A,
        K::K => 0x4B,
        K::L => 0x4C,
        K::M => 0x4D,
        K::N => 0x4E,
        K::O => 0x4F,
        K::P => 0x50,
        K::Q => 0x51,
        K::R => 0x52,
        K::S => 0x53,
        K::T => 0x54,
        K::U => 0x55,
        K::V => 0x56,
        K::W => 0x57,
        K::X => 0x58,
        K::Y => 0x59,
        K::Z => 0x5A,
        K::Num0 => 0x30,
        K::Num1 => 0x31,
        K::Num2 => 0x32,
        K::Num3 => 0x33,
        K::Num4 => 0x34,
        K::Num5 => 0x35,
        K::Num6 => 0x36,
        K::Num7 => 0x37,
        K::Num8 => 0x38,
        K::Num9 => 0x39,
        K::F1 => 0x70,
        K::F2 => 0x71,
        K::F3 => 0x72,
        K::F4 => 0x73,
        K::F5 => 0x74,
        K::F6 => 0x75,
        K::F7 => 0x76,
        K::F8 => 0x77,
        K::F9 => 0x78,
        K::F10 => 0x79,
        K::F11 => 0x7A,
        K::F12 => 0x7B,
        K::F13 => 0x7C,
        K::F14 => 0x7D,
        K::F15 => 0x7E,
        K::F16 => 0x7F,
        K::F17 => 0x80,
        K::F18 => 0x81,
        K::F19 => 0x82,
        K::F20 => 0x83,
        K::F21 => 0x84,
        K::F22 => 0x85,
        K::F23 => 0x86,
        K::F24 => 0x87,
        K::Insert => 0x2D,
        K::Delete => 0x2E,
        K::Home => 0x24,
        K::End => 0x23,
        K::PageUp => 0x21,
        K::PageDown => 0x22,
        K::ArrowUp => 0x26,
        K::ArrowDown => 0x28,
        K::ArrowLeft => 0x25,
        K::ArrowRight => 0x27,
        K::Space => 0x20,
        K::Enter => 0x0D,
        K::Backspace => 0x08,
        K::Pause => 0x13,
        K::PrintScreen => 0x2C,
        K::ScrollLock => 0x91,
        _ => return None,
    };
    Some(vk)
}

/// Builds a hotkey from a key press. `None` for keys that cannot be hotkeys.
pub fn hotkey_from_event(key: egui::Key, modifiers: egui::Modifiers) -> Option<Hotkey> {
    let key = Key::from_vk(vk_for(key)?)?;
    let mut m = Modifiers::NONE;
    if modifiers.ctrl {
        m = m.union(Modifiers::CTRL);
    }
    if modifiers.alt {
        m = m.union(Modifiers::ALT);
    }
    if modifiers.shift {
        m = m.union(Modifiers::SHIFT);
    }
    Some(Hotkey::new(m, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_keys_are_valid_hotkey_keys() {
        for key in egui::Key::ALL {
            if let Some(vk) = vk_for(*key) {
                assert!(
                    Key::from_vk(vk).is_some(),
                    "{key:?} maps to unsupported vk {vk:#x}"
                );
            }
        }
    }

    #[test]
    fn alt_f10_from_event() {
        let h = hotkey_from_event(egui::Key::F10, egui::Modifiers::ALT).unwrap();
        assert_eq!(h, Hotkey::default_save_clip());
        let h = hotkey_from_event(egui::Key::S, egui::Modifiers::CTRL | egui::Modifiers::SHIFT)
            .unwrap();
        assert_eq!(h.to_string(), "Ctrl+Shift+S");
        assert!(hotkey_from_event(egui::Key::Copy, egui::Modifiers::CTRL).is_none());
    }
}
