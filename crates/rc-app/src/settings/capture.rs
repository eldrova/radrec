//! Reads the key the user presses while a hotkey field is capturing, straight from the window's
//! own key messages.
//!
//! The GUI toolkit's key events are not enough: they report a logical key, so the numeric keypad
//! arrives as the digit row, the Win key is not a modifier, PrintScreen never arrives and a
//! layout that types a symbol with Shift+digit hides the digit. What a global hotkey needs is the
//! virtual-key code and modifier state Windows itself reports, because that is what
//! `RegisterHotKey` matches against.
//!
//! So the settings window is subclassed (in this process only, on this window only; this is not
//! a keyboard hook and sees nothing while another window has focus). While capturing, the
//! subclass takes the key messages for itself, which also keeps them from acting on the window
//! (Alt+F4, Alt+Space, Tab). Everything else, and every message when not capturing, goes to the
//! toolkit unchanged.
//!
//! Capturing also keeps the background process's hotkeys suspended, by renewing the suspension
//! from a timer (see [`crate::ipc::SUSPEND_LEASE`]). It ends when a key is taken, when the caller
//! ends it, and by itself when the window loses the keyboard focus.
#![expect(unsafe_code, reason = "window procedure subclassing FFI")]

use std::cell::Cell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_SYSCHAR,
    WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
};

use crate::hotkey::{Hotkey, Key, Modifiers};
use crate::ipc::{self, Command};

/// Timer on the settings window that renews the suspension of the background hotkeys.
const RENEW_TIMER: usize = 0x5243;
const SUBCLASS_ID: usize = 0x5243;

const VK_ESCAPE: u16 = 0x1B;
const VK_SNAPSHOT: u16 = 0x2C;
/// Bit 30 of a key-down message's `lParam`: the key was already down (auto-repeat).
const WAS_DOWN: isize = 1 << 30;

/// What a key press means to a capturing hotkey field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// Escape on its own: stop capturing, keep the old hotkey.
    Cancel,
    /// A key that can be a hotkey, with the modifiers held at that moment.
    Hotkey(Hotkey),
    /// A key that cannot be part of a hotkey (it has no fixed name, like the letter keys that
    /// differ between keyboard layouts).
    Unsupported,
}

thread_local! {
    /// The settings window, once it is subclassed.
    static WINDOW: Cell<Option<isize>> = const { Cell::new(None) };
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static PRESSED: Cell<Option<Press>> = const { Cell::new(None) };
}

fn is_modifier_key(vk: u16) -> bool {
    // Shift, Ctrl, Alt, the two Win keys, and the left/right variants of the first three.
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

/// Whether a key-down message is the first for this press or an auto-repeat of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stroke {
    First,
    Repeat,
}

/// Decides what one key message means. `held` are the modifiers down at the time of the
/// message.
pub fn interpret(msg: u32, vk: u16, stroke: Stroke, held: Modifiers) -> Option<Press> {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            // 0xE5: an input method is composing; 0xFF: no key at all.
            if stroke == Stroke::Repeat || is_modifier_key(vk) || vk == 0xE5 || vk == 0xFF {
                return None;
            }
            if vk == VK_ESCAPE && held.is_empty() {
                return Some(Press::Cancel);
            }
            Some(match Key::from_vk(vk) {
                Some(key) => Press::Hotkey(Hotkey::new(held, key)),
                None => Press::Unsupported,
            })
        }
        // Windows keeps the PrintScreen key-down for itself; only its release arrives.
        WM_KEYUP | WM_SYSKEYUP if vk == VK_SNAPSHOT => {
            Key::from_vk(vk).map(|key| Press::Hotkey(Hotkey::new(held, key)))
        }
        _ => None,
    }
}

fn key_is_down(vk: u16) -> bool {
    // SAFETY: GetKeyState takes only a key code and accepts any value. It reports the state as
    // of the message being handled, which is what a key message's modifiers must be read with.
    let state = unsafe { GetKeyState(i32::from(vk)) };
    state < 0
}

fn held_modifiers() -> Modifiers {
    let mut held = Modifiers::NONE;
    for (keys, modifier) in [
        (&[VK_CONTROL][..], Modifiers::CTRL),
        (&[VK_MENU][..], Modifiers::ALT),
        (&[VK_SHIFT][..], Modifiers::SHIFT),
        (&[VK_LWIN, VK_RWIN][..], Modifiers::WIN),
    ] {
        if keys.iter().any(|key| key_is_down(key.0)) {
            held = held.union(modifier);
        }
    }
    held
}

/// Subclasses `hwnd`, which must be a window of the calling thread. Returns whether capturing
/// is available. Harmless to call again.
pub fn install(hwnd: HWND) -> bool {
    if WINDOW.get().is_some() {
        return true;
    }
    // SAFETY: `hwnd` is a live window of this thread (the caller's contract), which is what
    // SetWindowSubclass requires; `subclass` is a valid subclass procedure for the lifetime of
    // the process and passes on every message it does not consume.
    let installed = unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0) }.as_bool();
    if !installed {
        tracing::warn!("settings window could not be subclassed; hotkey capture is off");
        return false;
    }
    WINDOW.set(Some(hwnd.0 as isize));
    true
}

fn window() -> Option<HWND> {
    WINDOW
        .get()
        .map(|hwnd| HWND(hwnd as *mut core::ffi::c_void))
}

fn suspend_background_hotkeys() {
    // The background process's own registrations would swallow the keys we want to see.
    if let Err(error) = ipc::send(Command::SuspendHotkeys) {
        tracing::warn!(%error, "could not suspend background hotkeys");
    }
}

/// Starts capturing. Returns `false` if [`install`] has not succeeded.
pub fn begin() -> bool {
    let Some(hwnd) = window() else {
        return false;
    };
    PRESSED.set(None);
    if !ACTIVE.replace(true) {
        suspend_background_hotkeys();
        let every = u32::try_from(ipc::SUSPEND_RENEW.as_millis()).unwrap_or(1000);
        // SAFETY: a timer on our own live window, delivered as WM_TIMER to this thread, where
        // `subclass` handles it.
        unsafe { SetTimer(Some(hwnd), RENEW_TIMER, every, None) };
        tracing::info!("hotkey capture started");
    }
    true
}

/// Stops capturing and lets the background process have its hotkeys back. Does nothing if not
/// capturing.
pub fn end() {
    if !ACTIVE.replace(false) {
        return;
    }
    if let Some(hwnd) = window() {
        // SAFETY: killing a timer of our own window; one that does not exist is harmless.
        let _ = unsafe { KillTimer(Some(hwnd), RENEW_TIMER) };
    }
    if let Err(error) = ipc::send(Command::ResumeHotkeys) {
        tracing::warn!(%error, "could not resume background hotkeys");
    }
    tracing::info!("hotkey capture ended");
}

pub fn is_active() -> bool {
    ACTIVE.get()
}

/// The key pressed since the last call, if any.
pub fn take_press() -> Option<Press> {
    PRESSED.take()
}

/// Handles a message while capturing. `Some` means the message is consumed.
fn on_message(msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let vk = u16::try_from(wparam.0 & 0xFFFF).unwrap_or(0xFF);
            let stroke = if lparam.0 & WAS_DOWN == 0 {
                Stroke::First
            } else {
                Stroke::Repeat
            };
            if let Some(press) = interpret(msg, vk, stroke, held_modifiers()) {
                PRESSED.set(Some(press));
            }
            Some(LRESULT(0))
        }
        // The characters those key presses would have typed.
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => Some(LRESULT(0)),
        WM_TIMER if wparam.0 == RENEW_TIMER => {
            suspend_background_hotkeys();
            Some(LRESULT(0))
        }
        WM_KILLFOCUS => {
            // The user went elsewhere: the keys pressed there are not for us, and the hotkeys
            // must work again. The toolkit still gets the message.
            end();
            None
        }
        _ => None,
    }
}

// SAFETY: only ever called by the system as the subclass procedure `install` registered, on the
// thread of the window it was registered for, with the message's own parameters.
unsafe extern "system" fn subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if ACTIVE.get()
        && let Some(result) = on_message(msg, wparam, lparam)
    {
        return result;
    }
    // SAFETY: passes the message on to the window's own procedure with the arguments the system
    // passed in, as a subclass procedure must for messages it does not consume.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Stroke = Stroke::First;

    fn as_hotkey(press: Option<Press>) -> Option<Hotkey> {
        match press {
            Some(Press::Hotkey(h)) => Some(h),
            _ => None,
        }
    }

    fn hotkey(press: Option<Press>) -> String {
        as_hotkey(press).map_or_else(|| format!("{press:?}"), |h| h.to_string())
    }

    #[test]
    fn the_numeric_keypad_is_not_the_digit_row() {
        // VK_NUMPAD1 = 0x61, the digit row's 1 = 0x31.
        let numpad = interpret(WM_SYSKEYDOWN, 0x61, FIRST, Modifiers::ALT);
        assert_eq!(hotkey(numpad), "Alt+Num1");
        let h = as_hotkey(numpad).unwrap();
        // What is stored is what RegisterHotKey gets, and it reads back as the same hotkey.
        assert_eq!(h.key.vk(), 0x61);
        assert_eq!(h.modifiers.win32_bits(), 0x1);
        assert_eq!(h.to_string().parse::<Hotkey>(), Ok(h));
        assert_eq!(
            hotkey(interpret(WM_SYSKEYDOWN, 0x31, FIRST, Modifiers::ALT)),
            "Alt+1"
        );
    }

    #[test]
    fn ctrl_shift_digit_keeps_the_digit() {
        // Shift+digit types a symbol on every layout; the virtual key is still the digit.
        let held = Modifiers::CTRL.union(Modifiers::SHIFT);
        assert_eq!(
            hotkey(interpret(WM_KEYDOWN, 0x32, FIRST, held)),
            "Ctrl+Shift+2"
        );
    }

    #[test]
    fn the_win_key_is_a_modifier() {
        let held = Modifiers::WIN.union(Modifiers::ALT);
        assert_eq!(
            hotkey(interpret(WM_SYSKEYDOWN, 0x52, FIRST, held)),
            "Alt+Win+R"
        );
        // Pressing a modifier alone captures nothing.
        for vk in [0x10, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA5] {
            assert_eq!(interpret(WM_KEYDOWN, vk, FIRST, Modifiers::NONE), None);
        }
    }

    #[test]
    fn print_screen_is_taken_from_its_release() {
        assert_eq!(
            hotkey(interpret(WM_KEYUP, VK_SNAPSHOT, FIRST, Modifiers::CTRL)),
            "Ctrl+PrintScreen"
        );
        assert_eq!(
            hotkey(interpret(WM_SYSKEYUP, VK_SNAPSHOT, FIRST, Modifiers::ALT)),
            "Alt+PrintScreen"
        );
        // The release of any other key means nothing.
        assert_eq!(interpret(WM_KEYUP, 0x79, FIRST, Modifiers::ALT), None);
    }

    #[test]
    fn ctrl_pause_is_break() {
        // With Ctrl held the Pause key reports VK_CANCEL (0x03); without, VK_PAUSE (0x13).
        let with_ctrl = interpret(WM_KEYDOWN, 0x03, FIRST, Modifiers::CTRL);
        assert_eq!(hotkey(with_ctrl), "Ctrl+Break");
        let h = as_hotkey(with_ctrl).unwrap();
        assert_eq!(h.key.vk(), 0x03);
        assert_eq!(
            hotkey(interpret(WM_SYSKEYDOWN, 0x13, FIRST, Modifiers::ALT)),
            "Alt+Pause"
        );
    }

    #[test]
    fn escape_cancels_only_on_its_own() {
        assert_eq!(
            interpret(WM_KEYDOWN, VK_ESCAPE, FIRST, Modifiers::NONE),
            Some(Press::Cancel)
        );
        assert_eq!(
            hotkey(interpret(WM_KEYDOWN, VK_ESCAPE, FIRST, Modifiers::CTRL)),
            "Ctrl+Escape"
        );
    }

    #[test]
    fn repeats_and_unknown_keys() {
        assert_eq!(
            interpret(WM_KEYDOWN, 0x79, Stroke::Repeat, Modifiers::ALT),
            None
        );
        // VK_OEM_1 (ş on a Turkish keyboard, ; on a US one) has no fixed name.
        assert_eq!(
            interpret(WM_KEYDOWN, 0xBA, FIRST, Modifiers::CTRL),
            Some(Press::Unsupported)
        );
        assert_eq!(interpret(WM_KEYDOWN, 0xE5, FIRST, Modifiers::NONE), None);
        assert_eq!(interpret(WM_CHAR, 0x41, FIRST, Modifiers::NONE), None);
    }

    #[test]
    fn capturing_needs_the_window() {
        // Nothing was installed on this thread.
        assert!(!begin());
        assert!(!is_active());
        end();
        assert_eq!(take_press(), None);
    }
}
