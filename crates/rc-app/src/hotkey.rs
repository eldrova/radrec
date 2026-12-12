//! Hotkey model: parsing, canonical formatting and validation. Pure logic, no Win32 calls.
//!
//! The canonical text form is `Ctrl+Alt+Shift+Win+Key` (modifiers in that order), for example
//! `Alt+F10`. Parsing is case-insensitive and accepts a few aliases (`Control`, `Menu`, `Super`).
//!
//! A [`Hotkey`] holds exactly what `RegisterHotKey` is given: the virtual-key code Windows
//! reports for the key press. That is why the numeric keypad has its own keys (`Num1` is not
//! `1`) and why the Pause key pressed with Ctrl is `Break` (Windows reports `VK_CANCEL` then).

use std::fmt;
use std::str::FromStr;

/// Modifier set as a small bit set. The bit values match Win32 `MOD_*` flags so the conversion to
/// `RegisterHotKey` arguments is a plain copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const ALT: Self = Self(0x1);
    pub const CTRL: Self = Self(0x2);
    pub const SHIFT: Self = Self(0x4);
    pub const WIN: Self = Self(0x8);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The `MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN` bits.
    pub fn win32_bits(self) -> u32 {
        u32::from(self.0)
    }
}

/// A key identified by its Win32 virtual-key code. Only keys from [`KEY_NAMES`] are constructible,
/// so every `Key` has a display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(u16);

impl Key {
    /// Returns the key for a virtual-key code if it is one of the supported hotkey keys.
    pub fn from_vk(vk: u16) -> Option<Self> {
        KEY_NAMES
            .iter()
            .any(|(code, _)| *code == vk)
            .then_some(Self(vk))
    }

    pub const fn vk(self) -> u16 {
        self.0
    }

    pub fn name(self) -> &'static str {
        KEY_NAMES
            .iter()
            .find(|(code, _)| *code == self.0)
            .map_or("?", |(_, name)| *name)
    }

    fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let alias = match lower.as_str() {
            "esc" => "escape",
            "return" => "enter",
            "del" => "delete",
            "ins" => "insert",
            "pgup" => "pageup",
            "pgdn" => "pagedown",
            "prtsc" | "printscreen" | "print" => "printscreen",
            other => other,
        };
        KEY_NAMES
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(alias))
            .map(|(code, _)| Self(*code))
    }

    fn is_function_key(self) -> bool {
        (0x70..=0x87).contains(&self.0)
    }

    fn is_extended_function_key(self) -> bool {
        // F13..F24: no keyboard driver or game uses these by default.
        (0x7C..=0x87).contains(&self.0)
    }

    /// A top-row letter or digit: the keys that type a character together with AltGr.
    fn is_letter_or_digit(self) -> bool {
        (0x41..=0x5A).contains(&self.0) || (0x30..=0x39).contains(&self.0)
    }
}

const VK_CANCEL: u16 = 0x03;
const VK_PAUSE: u16 = 0x13;

/// Supported keys and their canonical names (virtual-key code, name).
pub const KEY_NAMES: &[(u16, &str)] = &[
    (0x41, "A"),
    (0x42, "B"),
    (0x43, "C"),
    (0x44, "D"),
    (0x45, "E"),
    (0x46, "F"),
    (0x47, "G"),
    (0x48, "H"),
    (0x49, "I"),
    (0x4A, "J"),
    (0x4B, "K"),
    (0x4C, "L"),
    (0x4D, "M"),
    (0x4E, "N"),
    (0x4F, "O"),
    (0x50, "P"),
    (0x51, "Q"),
    (0x52, "R"),
    (0x53, "S"),
    (0x54, "T"),
    (0x55, "U"),
    (0x56, "V"),
    (0x57, "W"),
    (0x58, "X"),
    (0x59, "Y"),
    (0x5A, "Z"),
    (0x30, "0"),
    (0x31, "1"),
    (0x32, "2"),
    (0x33, "3"),
    (0x34, "4"),
    (0x35, "5"),
    (0x36, "6"),
    (0x37, "7"),
    (0x38, "8"),
    (0x39, "9"),
    (0x70, "F1"),
    (0x71, "F2"),
    (0x72, "F3"),
    (0x73, "F4"),
    (0x74, "F5"),
    (0x75, "F6"),
    (0x76, "F7"),
    (0x77, "F8"),
    (0x78, "F9"),
    (0x79, "F10"),
    (0x7A, "F11"),
    (0x7B, "F12"),
    (0x7C, "F13"),
    (0x7D, "F14"),
    (0x7E, "F15"),
    (0x7F, "F16"),
    (0x80, "F17"),
    (0x81, "F18"),
    (0x82, "F19"),
    (0x83, "F20"),
    (0x84, "F21"),
    (0x85, "F22"),
    (0x86, "F23"),
    (0x87, "F24"),
    (0x60, "Num0"),
    (0x61, "Num1"),
    (0x62, "Num2"),
    (0x63, "Num3"),
    (0x64, "Num4"),
    (0x65, "Num5"),
    (0x66, "Num6"),
    (0x67, "Num7"),
    (0x68, "Num8"),
    (0x69, "Num9"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x24, "Home"),
    (0x23, "End"),
    (0x21, "PageUp"),
    (0x22, "PageDown"),
    (0x26, "Up"),
    (0x28, "Down"),
    (0x25, "Left"),
    (0x27, "Right"),
    (0x20, "Space"),
    (0x0D, "Enter"),
    (0x1B, "Escape"),
    (0x09, "Tab"),
    (0x08, "Backspace"),
    (VK_PAUSE, "Pause"),
    (VK_CANCEL, "Break"),
    (0x2C, "PrintScreen"),
    (0x91, "ScrollLock"),
];

/// A global hotkey: modifiers plus one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub modifiers: Modifiers,
    pub key: Key,
}

impl Hotkey {
    /// The Pause key reports `VK_CANCEL` ("Break") while Ctrl is held and `VK_PAUSE` otherwise,
    /// so the other pairing can never be pressed; it is replaced by the one that can.
    pub const fn new(modifiers: Modifiers, key: Key) -> Self {
        let key = match (key.0, modifiers.contains(Modifiers::CTRL)) {
            (VK_PAUSE, true) => Key(VK_CANCEL),
            (VK_CANCEL, false) => Key(VK_PAUSE),
            _ => key,
        };
        Self { modifiers, key }
    }

    /// Alt+F10: default "save clip".
    pub const fn default_save_clip() -> Self {
        Self::new(Modifiers::ALT, Key(0x79))
    }

    /// Alt+F9: default "start/stop recording".
    pub const fn default_toggle_recording() -> Self {
        Self::new(Modifiers::ALT, Key(0x78))
    }

    /// Alt+F11: default "save screenshot".
    pub const fn default_screenshot() -> Self {
        Self::new(Modifiers::ALT, Key(0x7A))
    }
}

/// Why a hotkey string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    UnknownPart(String),
    MissingKey,
    TwoKeys,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty hotkey"),
            Self::UnknownPart(p) => write!(f, "unknown key or modifier `{p}`"),
            Self::MissingKey => write!(f, "hotkey has modifiers but no key"),
            Self::TwoKeys => write!(f, "hotkey has more than one non-modifier key"),
        }
    }
}

impl std::error::Error for ParseError {}

impl FromStr for Hotkey {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(ParseError::Empty);
        }
        let mut modifiers = Modifiers::NONE;
        let mut key = None;
        for raw in trimmed.split('+') {
            let part = raw.trim();
            let modifier = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => Some(Modifiers::CTRL),
                "alt" | "menu" => Some(Modifiers::ALT),
                "shift" => Some(Modifiers::SHIFT),
                "win" | "super" | "windows" => Some(Modifiers::WIN),
                _ => None,
            };
            if let Some(m) = modifier {
                modifiers = modifiers.union(m);
                continue;
            }
            let k = Key::from_name(part).ok_or_else(|| ParseError::UnknownPart(part.to_owned()))?;
            if key.replace(k).is_some() {
                return Err(ParseError::TwoKeys);
            }
        }
        let key = key.ok_or(ParseError::MissingKey)?;
        Ok(Self::new(modifiers, key))
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (m, name) in [
            (Modifiers::CTRL, "Ctrl"),
            (Modifiers::ALT, "Alt"),
            (Modifiers::SHIFT, "Shift"),
            (Modifiers::WIN, "Win"),
        ] {
            if self.modifiers.contains(m) {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(self.key.name())
    }
}

impl serde::Serialize for Hotkey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Hotkey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Result of checking a hotkey for use as a global shortcut. Messages are user-facing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// Usable, but likely to clash with something; the user may keep it.
    Warning(String),
    /// Not usable.
    Rejected(String),
}

/// Combinations that Windows itself owns; `RegisterHotKey` either fails or steals them.
const RESERVED: &[&str] = &[
    "Alt+F4",
    "Alt+Tab",
    "Alt+Escape",
    "Ctrl+Escape",
    "Alt+Space",
    "Ctrl+Alt+Delete",
    "Alt+Enter",
];

/// Known shortcuts of software that commonly runs next to games on this machine.
const KNOWN_CLASHES: &[(&str, &str)] = &[
    ("Ctrl+Shift+S", "AMD Adrenalin"),
    ("Ctrl+Shift+E", "AMD Adrenalin"),
    ("Ctrl+Shift+I", "AMD Adrenalin"),
    ("Ctrl+Shift+O", "AMD Adrenalin"),
    ("Ctrl+Shift+R", "AMD Adrenalin"),
    ("Alt+R", "AMD Adrenalin"),
    ("Alt+Z", "AMD Adrenalin"),
    ("F12", "Steam"),
    ("Shift+Tab", "Steam"),
    ("Win+G", "Xbox Game Bar"),
    ("Win+Alt+R", "Xbox Game Bar"),
    ("Win+Alt+G", "Xbox Game Bar"),
    ("Win+Alt+PrintScreen", "Xbox Game Bar"),
    ("Win+Alt+M", "Xbox Game Bar"),
    ("Win+Alt+B", "Xbox Game Bar"),
    ("Alt+PrintScreen", "Windows"),
    ("PrintScreen", "Windows"),
];

/// Checks one hotkey in isolation.
pub fn check(hotkey: Hotkey) -> Verdict {
    let text = hotkey.to_string();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&text)) {
        return Verdict::Rejected(format!("{text} is reserved by Windows."));
    }
    let m = hotkey.modifiers;
    let has_strong =
        m.contains(Modifiers::CTRL) || m.contains(Modifiers::ALT) || m.contains(Modifiers::WIN);
    if !has_strong && !hotkey.key.is_extended_function_key() {
        if hotkey.key.is_function_key() && !m.contains(Modifiers::SHIFT) {
            // Plain F1..F12: allowed only with a warning, games bind these.
            if let Some(w) = clash(&text) {
                return w;
            }
            return Verdict::Warning(format!(
                "{text} on its own is often used by games; combining it with Ctrl or Alt is recommended."
            ));
        }
        let rule = "A hotkey must include Ctrl, Alt or Win (except F13–F24).";
        return Verdict::Rejected(match clash(&text) {
            // Shift+Tab: say whose key it is, and why it still cannot be taken.
            Some(Verdict::Warning(owner)) => format!("{owner} {rule}"),
            _ => rule.to_owned(),
        });
    }
    if m.contains(Modifiers::CTRL)
        && m.contains(Modifiers::ALT)
        && !m.contains(Modifiers::WIN)
        && hotkey.key.is_letter_or_digit()
    {
        // On the Turkish Q layout (and most European ones) AltGr is Ctrl+Alt.
        let key = hotkey.key.name();
        return Verdict::Warning(format!(
            "{text}: Ctrl+Alt is the same as AltGr. This hotkey also fires when typing \
             a character with AltGr+{key} (e.g. AltGr+Q = @), and that character cannot be typed."
        ));
    }
    if m.contains(Modifiers::WIN) && clash(&text).is_none() {
        return Verdict::Warning(format!(
            "{text}: most Win key shortcuts are used by Windows."
        ));
    }
    clash(&text).unwrap_or(Verdict::Ok)
}

fn clash(text: &str) -> Option<Verdict> {
    KNOWN_CLASHES
        .iter()
        .find(|(combo, _)| combo.eq_ignore_ascii_case(text))
        .map(|(_, owner)| Verdict::Warning(format!("{text} is also used by {owner}.")))
}

/// Checks the configured hotkeys against each other: no two actions may share one.
pub fn check_distinct(hotkeys: &[Hotkey]) -> Verdict {
    let shared = hotkeys
        .iter()
        .enumerate()
        .find(|(i, hk)| hotkeys.iter().skip(i + 1).any(|other| other == *hk));
    match shared {
        Some((_, hk)) => Verdict::Rejected(format!(
            "{hk} is set for two actions; each needs its own hotkey."
        )),
        None => Verdict::Ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hk(s: &str) -> Hotkey {
        s.parse().unwrap()
    }

    #[test]
    fn defaults_format_canonically() {
        assert_eq!(Hotkey::default_save_clip().to_string(), "Alt+F10");
        assert_eq!(Hotkey::default_toggle_recording().to_string(), "Alt+F9");
        assert_eq!(Hotkey::default_screenshot().to_string(), "Alt+F11");
    }

    #[test]
    fn parse_is_case_insensitive_and_orders_modifiers() {
        assert_eq!(hk("shift+ctrl+f5").to_string(), "Ctrl+Shift+F5");
        assert_eq!(hk(" Control + Alt + del ").to_string(), "Ctrl+Alt+Delete");
        assert_eq!(hk("win+alt+prtsc").to_string(), "Alt+Win+PrintScreen");
        assert_eq!(hk("Alt+Num5").key.vk(), 0x65);
    }

    #[test]
    fn every_key_name_round_trips() {
        for (vk, name) in KEY_NAMES {
            // Pause and Break are the same key; which one it is follows from Ctrl.
            let modifier = if *vk == VK_PAUSE { "Alt" } else { "Ctrl" };
            let h = hk(&format!("{modifier}+{name}"));
            assert_eq!(h.key.vk(), *vk);
            assert_eq!(hk(&h.to_string()), h);
        }
    }

    #[test]
    fn numpad_keys_are_not_the_digit_row() {
        let numpad = Hotkey::new(Modifiers::ALT, Key::from_vk(0x61).unwrap());
        let digit = Hotkey::new(Modifiers::ALT, Key::from_vk(0x31).unwrap());
        assert_eq!(numpad.to_string(), "Alt+Num1");
        assert_eq!(digit.to_string(), "Alt+1");
        assert_ne!(numpad, digit);
        assert_eq!(hk("Alt+Num1"), numpad);
    }

    #[test]
    fn pause_with_ctrl_is_break() {
        // What the keyboard sends: VK_CANCEL with Ctrl, VK_PAUSE without.
        assert_eq!(hk("Ctrl+Pause").key.vk(), VK_CANCEL);
        assert_eq!(hk("Ctrl+Pause").to_string(), "Ctrl+Break");
        assert_eq!(hk("Ctrl+Shift+Break").key.vk(), VK_CANCEL);
        assert_eq!(hk("Alt+Break").to_string(), "Alt+Pause");
        assert_eq!(hk("Alt+Pause").key.vk(), VK_PAUSE);
    }

    #[test]
    fn altgr_combinations_are_warned_about() {
        for text in ["Ctrl+Alt+Q", "Ctrl+Alt+2", "Ctrl+Alt+Shift+E"] {
            assert!(
                matches!(check(hk(text)), Verdict::Warning(w) if w.contains("AltGr")),
                "{text}"
            );
        }
        // Keys that type nothing with AltGr, and combinations AltGr does not produce.
        for text in [
            "Ctrl+Alt+F11",
            "Ctrl+Alt+Num1",
            "Ctrl+Q",
            "Alt+Q",
            "Ctrl+Shift+Q",
        ] {
            assert!(
                !matches!(check(hk(text)), Verdict::Warning(w) if w.contains("AltGr")),
                "{text}"
            );
        }
    }

    #[test]
    fn parse_errors() {
        assert_eq!("".parse::<Hotkey>(), Err(ParseError::Empty));
        assert_eq!(
            "Alt+".parse::<Hotkey>(),
            Err(ParseError::UnknownPart(String::new()))
        );
        assert_eq!("Ctrl+Alt".parse::<Hotkey>(), Err(ParseError::MissingKey));
        assert_eq!("Alt+A+B".parse::<Hotkey>(), Err(ParseError::TwoKeys));
        assert!(matches!(
            "Alt+Foo".parse::<Hotkey>(),
            Err(ParseError::UnknownPart(_))
        ));
    }

    #[test]
    fn modifier_bits_match_win32() {
        // MOD_ALT = 1, MOD_CONTROL = 2, MOD_SHIFT = 4, MOD_WIN = 8
        assert_eq!(hk("Ctrl+Alt+Shift+Win+A").modifiers.win32_bits(), 0xF);
    }

    #[test]
    fn defaults_are_accepted() {
        assert_eq!(check(Hotkey::default_save_clip()), Verdict::Ok);
        assert_eq!(check(Hotkey::default_toggle_recording()), Verdict::Ok);
        assert_eq!(check(Hotkey::default_screenshot()), Verdict::Ok);
        assert_eq!(
            check_distinct(&[
                Hotkey::default_save_clip(),
                Hotkey::default_toggle_recording(),
                Hotkey::default_screenshot(),
            ]),
            Verdict::Ok
        );
    }

    #[test]
    fn validation_rules() {
        assert!(matches!(check(hk("Alt+F4")), Verdict::Rejected(_)));
        assert!(matches!(check(hk("A")), Verdict::Rejected(_)));
        assert!(matches!(check(hk("Shift+A")), Verdict::Rejected(_)));
        assert_eq!(check(hk("F13")), Verdict::Ok);
        assert!(matches!(check(hk("F9")), Verdict::Warning(_)));
        assert!(matches!(check(hk("F12")), Verdict::Warning(w) if w.contains("Steam")));
        assert!(matches!(check(hk("Alt+Z")), Verdict::Warning(w) if w.contains("AMD")));
        assert!(matches!(check(hk("Ctrl+Shift+S")), Verdict::Warning(w) if w.contains("AMD")));
        assert!(matches!(check(hk("Win+G")), Verdict::Warning(w) if w.contains("Xbox")));
        assert!(matches!(check(hk("Win+K")), Verdict::Warning(_)));
        assert!(matches!(check(hk("Shift+Tab")), Verdict::Rejected(w) if w.contains("Steam")));
        assert!(matches!(
            check_distinct(&[hk("Alt+F9"), hk("alt+f9")]),
            Verdict::Rejected(_)
        ));
        assert!(matches!(
            check_distinct(&[hk("Alt+F1"), hk("Alt+F9"), hk("alt+f9")]),
            Verdict::Rejected(w) if w.starts_with("Alt+F9")
        ));
        assert_eq!(
            check_distinct(&[hk("Alt+F1"), hk("Alt+F2"), hk("Alt+F3")]),
            Verdict::Ok
        );
    }

    #[test]
    fn unsupported_vk_is_not_a_key() {
        assert!(Key::from_vk(0x10).is_none()); // VK_SHIFT itself
        assert_eq!(Key::from_vk(0x79).map(Key::name), Some("F10"));
    }
}
