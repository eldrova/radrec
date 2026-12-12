//! Global hotkeys: `RegisterHotKey` plus a raw-input fallback.
//!
//! A foreground window that registered raw keyboard input with `RIDEV_NOHOTKEYS` (some games do)
//! suppresses `WM_HOTKEY` for everybody. To still work there, this window also registers for raw
//! keyboard input with `RIDEV_INPUTSINK`, which delivers `WM_INPUT` for every keystroke even when
//! it is not in the foreground. It is a documented, per-process input registration: no hook DLL,
//! nothing injected, and unlike a low-level keyboard hook it cannot delay other programs' input.
//!
//! Both paths usually see the same key press, so the raw path waits [`RAW_GRACE`] before acting
//! and stands down if `WM_HOTKEY` arrives in that window; the hotkey path ignores a press the raw
//! path already acted on. The raw path is only armed for combinations that `RegisterHotKey`
//! accepted, so a combination owned by another program is not stolen.
//!
//! Limitation: Windows delivers neither `WM_HOTKEY` nor `WM_INPUT` to this process while a window
//! of a more privileged (elevated) process has focus. This application never runs elevated, so
//! the hotkeys do not work over a game that was started as administrator.
//!
//! While the settings window captures a new combination it asks for the hotkeys to be suspended.
//! A suspension is a [`Lease`]: it ends by itself unless it is renewed, so a settings process
//! that exits, dies or hangs cannot leave the hotkeys off.
#![expect(unsafe_code, reason = "hotkey and raw input FFI")]

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, HWND, LPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, RI_KEY_BREAK, SetTimer};

use crate::hotkey::{Hotkey, Modifiers};

/// How long the raw path waits for `WM_HOTKEY` before acting on its own.
pub const RAW_GRACE: Duration = Duration::from_millis(40);
/// A press acted on by one path is ignored by the other for this long.
const DEDUP_WINDOW: Duration = Duration::from_millis(300);

const TIMER_BASE: usize = 0x5200;
/// The timer that ends a suspension that was not renewed.
const LEASE_TIMER: usize = TIMER_BASE + 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SaveClip,
    ToggleRecording,
    Screenshot,
}

impl Action {
    const ALL: [Self; 3] = [Self::SaveClip, Self::ToggleRecording, Self::Screenshot];

    fn index(self) -> usize {
        match self {
            Self::SaveClip => 0,
            Self::ToggleRecording => 1,
            Self::Screenshot => 2,
        }
    }

    fn hotkey_id(self) -> i32 {
        match self {
            Self::SaveClip => 1,
            Self::ToggleRecording => 2,
            Self::Screenshot => 3,
        }
    }

    fn timer_id(self) -> usize {
        TIMER_BASE + self.index()
    }

    /// User-facing name.
    pub fn label(self) -> &'static str {
        match self {
            Self::SaveClip => "save clip",
            Self::ToggleRecording => "start/stop recording",
            Self::Screenshot => "screenshot",
        }
    }
}

/// Which path delivered a press; for logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Hotkey,
    RawInput,
}

/// Pure de-duplication state between the two paths. Times are passed in for testability.
#[derive(Debug, Default)]
pub struct Deduper {
    pending: [bool; 3],
    last_fired: [Option<Instant>; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyDecision {
    /// Act now; if `cancel_timer`, stop the raw path's pending timer.
    Fire {
        cancel_timer: bool,
    },
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawDecision {
    StartTimer,
    Ignore,
}

impl Deduper {
    fn recently_fired(&self, i: usize, now: Instant) -> bool {
        self.last_fired[i].is_some_and(|t| now.saturating_duration_since(t) < DEDUP_WINDOW)
    }

    pub fn on_hotkey(&mut self, action: Action, now: Instant) -> HotkeyDecision {
        let i = action.index();
        if self.pending[i] {
            self.pending[i] = false;
            self.last_fired[i] = Some(now);
            return HotkeyDecision::Fire { cancel_timer: true };
        }
        if self.recently_fired(i, now) {
            return HotkeyDecision::Ignore;
        }
        self.last_fired[i] = Some(now);
        HotkeyDecision::Fire {
            cancel_timer: false,
        }
    }

    pub fn on_raw_press(&mut self, action: Action, now: Instant) -> RawDecision {
        let i = action.index();
        if self.pending[i] || self.recently_fired(i, now) {
            return RawDecision::Ignore;
        }
        self.pending[i] = true;
        RawDecision::StartTimer
    }

    /// The grace timer expired: act if `WM_HOTKEY` did not arrive meanwhile.
    pub fn on_timer(&mut self, action: Action, now: Instant) -> bool {
        let i = action.index();
        if std::mem::take(&mut self.pending[i]) {
            self.last_fired[i] = Some(now);
            true
        } else {
            false
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// A suspension that runs out unless it is renewed. Times are passed in for testability.
#[derive(Debug, Default)]
pub struct Lease {
    until: Option<Instant>,
}

impl Lease {
    pub fn renew(&mut self, now: Instant, length: Duration) {
        self.until = Some(now + length);
    }

    pub fn release(&mut self) {
        self.until = None;
    }

    /// How much longer the lease runs; `None` once it has run out or was released.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until?
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }
}

/// One key event from the raw-input path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKey {
    pub vk: u16,
    pub transition: KeyTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTransition {
    Down,
    Up,
}

#[derive(Debug, Clone, Copy)]
struct Binding {
    action: Action,
    hotkey: Hotkey,
    registered: bool,
    /// Raw path: the binding's key is currently held down (to ignore auto-repeat).
    held: bool,
}

/// Owns the hotkey registrations of the background window.
#[derive(Debug)]
pub struct Hotkeys {
    hwnd: HWND,
    bindings: Vec<Binding>,
    raw_registered: bool,
    suspended: bool,
    lease: Lease,
    dedup: Deduper,
}

impl Hotkeys {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            bindings: Vec::new(),
            raw_registered: false,
            suspended: false,
            lease: Lease::default(),
            dedup: Deduper::default(),
        }
    }

    /// Replaces the bindings: the hotkeys of save clip, start/stop recording and screenshot, in
    /// that order. Returns user-facing problems (e.g. a combination taken by another program);
    /// the remaining bindings still work.
    pub fn apply(&mut self, hotkeys: [Hotkey; 3]) -> Vec<String> {
        self.unregister_all();
        self.bindings = Action::ALL
            .into_iter()
            .zip(hotkeys)
            .map(|(action, hotkey)| Binding {
                action,
                hotkey,
                registered: false,
                held: false,
            })
            .collect();
        if self.suspended {
            Vec::new()
        } else {
            self.register_all()
        }
    }

    /// Turns the hotkeys off for `length`, or extends a suspension that is already running.
    pub fn suspend(&mut self, length: Duration) {
        self.lease.renew(Instant::now(), length);
        self.arm_lease_timer(length);
        if !self.suspended {
            self.suspended = true;
            self.unregister_all();
            tracing::info!(?length, "hotkeys suspended");
        }
    }

    fn arm_lease_timer(&self, after: Duration) {
        let ms = u32::try_from(after.as_millis()).unwrap_or(u32::MAX).max(1);
        // SAFETY: a timer on our own live window, delivered as WM_TIMER to this (its owning)
        // thread; setting an id that already exists restarts that timer.
        unsafe { SetTimer(Some(self.hwnd), LEASE_TIMER, ms, None) };
    }

    /// The lease timer fired. Returns the registration problems if the suspension ran out and
    /// the hotkeys were turned back on, `None` if it was renewed or ended in the meantime.
    pub fn on_lease_timer(&mut self) -> Option<Vec<String>> {
        if let Some(left) = self.lease.remaining(Instant::now()) {
            self.arm_lease_timer(left);
            return None;
        }
        if self.suspended {
            tracing::warn!("hotkey suspension was not renewed; turning the hotkeys back on");
        }
        self.resume()
    }

    /// Ends a suspension. Returns the registration problems, or `None` if the hotkeys were not
    /// suspended (and so nothing was registered again).
    pub fn resume(&mut self) -> Option<Vec<String>> {
        self.lease.release();
        // SAFETY: killing a timer of our own window; one that does not exist is harmless.
        let _ = unsafe { KillTimer(Some(self.hwnd), LEASE_TIMER) };
        if !self.suspended {
            return None;
        }
        self.suspended = false;
        tracing::info!("hotkeys resumed");
        Some(self.register_all())
    }

    fn register_all(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        for b in &mut self.bindings {
            let modifiers = HOT_KEY_MODIFIERS(b.hotkey.modifiers.win32_bits()) | MOD_NOREPEAT;
            // SAFETY: `hwnd` is our live window on this (its owning) thread; the id is unique to it.
            match unsafe {
                RegisterHotKey(
                    Some(self.hwnd),
                    b.action.hotkey_id(),
                    modifiers,
                    u32::from(b.hotkey.key.vk()),
                )
            } {
                Ok(()) => {
                    b.registered = true;
                    tracing::info!(action = ?b.action, hotkey = %b.hotkey, "hotkey registered");
                }
                Err(e) => {
                    b.registered = false;
                    let message = if e.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
                        format!(
                            "{} is used by another program, so the {} hotkey will not work. Choose another hotkey in Settings.",
                            b.hotkey,
                            b.action.label()
                        )
                    } else {
                        format!(
                            "The hotkey {} could not be registered ({}).",
                            b.hotkey,
                            e.message()
                        )
                    };
                    tracing::warn!(action = ?b.action, hotkey = %b.hotkey, error = %e, "hotkey registration failed");
                    problems.push(message);
                }
            }
        }
        if self.bindings.iter().any(|b| b.registered) {
            self.register_raw();
        }
        problems
    }

    fn unregister_all(&mut self) {
        for b in &mut self.bindings {
            if std::mem::take(&mut b.registered) {
                // SAFETY: unregisters an id we registered on this window and thread.
                if let Err(e) = unsafe { UnregisterHotKey(Some(self.hwnd), b.action.hotkey_id()) } {
                    tracing::warn!(error = %e, "UnregisterHotKey failed");
                }
            }
            b.held = false;
        }
        for a in Action::ALL {
            // SAFETY: killing a timer that may not exist is harmless.
            let _ = unsafe { KillTimer(Some(self.hwnd), a.timer_id()) };
        }
        self.dedup.reset();
        self.unregister_raw();
    }

    fn register_raw(&mut self) {
        if self.raw_registered {
            return;
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: 0x01, // generic desktop
            usUsage: 0x06,     // keyboard
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: self.hwnd,
        };
        // SAFETY: one fully initialised RAWINPUTDEVICE with a correct struct size; the target is
        // our own window.
        match unsafe { RegisterRawInputDevices(&[device], raw_device_size()) } {
            Ok(()) => {
                self.raw_registered = true;
                tracing::info!("raw keyboard input fallback registered");
            }
            Err(e) => tracing::warn!(error = %e, "raw keyboard input fallback unavailable"),
        }
    }

    fn unregister_raw(&mut self) {
        if !std::mem::take(&mut self.raw_registered) {
            return;
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        };
        // SAFETY: as in `register_raw`; RIDEV_REMOVE requires a null target window.
        if let Err(e) = unsafe { RegisterRawInputDevices(&[device], raw_device_size()) } {
            tracing::warn!(error = %e, "removing raw keyboard input failed");
        }
    }

    /// `WM_HOTKEY`. Returns the action to perform, if any.
    pub fn on_wm_hotkey(&mut self, id: usize) -> Option<Action> {
        let action = Action::ALL
            .into_iter()
            .find(|a| usize::try_from(a.hotkey_id()).ok() == Some(id))?;
        match self.dedup.on_hotkey(action, Instant::now()) {
            HotkeyDecision::Fire { cancel_timer } => {
                if cancel_timer {
                    // SAFETY: killing our own timer on our own window.
                    let _ = unsafe { KillTimer(Some(self.hwnd), action.timer_id()) };
                }
                tracing::info!(?action, path = ?Path::Hotkey, "hotkey pressed");
                Some(action)
            }
            HotkeyDecision::Ignore => None,
        }
    }

    /// A key event read from `WM_INPUT`. May start a grace timer; never acts directly.
    pub fn on_raw_key(&mut self, key: RawKey) {
        if self.suspended || !self.raw_registered {
            return;
        }
        let ours = |b: &Binding| b.registered && b.hotkey.key.vk() == key.vk;
        if !self.bindings.iter().any(ours) {
            return;
        }
        let mut pressed = current_modifiers();
        if alt_gr_down() {
            let bound = self.bindings.iter().filter(|b| ours(b));
            pressed = alt_gr_as_alt(pressed, bound.map(|b| b.hotkey.modifiers));
        }
        for b in &mut self.bindings {
            if !ours(b) {
                continue;
            }
            if key.transition == KeyTransition::Up {
                b.held = false;
                continue;
            }
            if std::mem::replace(&mut b.held, true) {
                continue; // auto-repeat
            }
            let action = b.action;
            if pressed == b.hotkey.modifiers
                && self.dedup.on_raw_press(action, Instant::now()) == RawDecision::StartTimer
            {
                let grace = u32::try_from(RAW_GRACE.as_millis()).unwrap_or(40);
                // SAFETY: timer on our own window, delivered as WM_TIMER to this thread.
                unsafe { SetTimer(Some(self.hwnd), action.timer_id(), grace, None) };
            }
        }
    }

    /// `WM_TIMER`. Returns the action if the raw path should act.
    pub fn on_wm_timer(&mut self, timer_id: usize) -> Option<Action> {
        let action = Action::ALL.into_iter().find(|a| a.timer_id() == timer_id)?;
        // SAFETY: one-shot use of our own timer.
        let _ = unsafe { KillTimer(Some(self.hwnd), timer_id) };
        if self.dedup.on_timer(action, Instant::now()) {
            tracing::info!(?action, path = ?Path::RawInput, "hotkey pressed (WM_HOTKEY was suppressed)");
            Some(action)
        } else {
            None
        }
    }

    /// Whether a `WM_TIMER` id belongs to this module.
    pub fn is_timer(timer_id: usize) -> bool {
        Self::is_lease_timer(timer_id) || Action::ALL.iter().any(|a| a.timer_id() == timer_id)
    }

    pub fn is_lease_timer(timer_id: usize) -> bool {
        timer_id == LEASE_TIMER
    }

    /// Hotkey text for menus, e.g. `Alt+F10`.
    pub fn text(&self, action: Action) -> Option<String> {
        self.bindings
            .iter()
            .find(|b| b.action == action)
            .map(|b| b.hotkey.to_string())
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        // SAFETY: killing a timer of our own window; one that does not exist is harmless.
        let _ = unsafe { KillTimer(Some(self.hwnd), LEASE_TIMER) };
        self.unregister_all();
    }
}

fn raw_device_size() -> u32 {
    u32::try_from(std::mem::size_of::<RAWINPUTDEVICE>()).unwrap_or(0)
}

/// Reads a keyboard `WM_INPUT` packet. The packet behind `lparam` exists only while that message
/// is being handled, so this is called at once, before the event is queued.
pub fn read_raw_key(lparam: LPARAM) -> Option<RawKey> {
    let mut raw = RAWINPUT::default();
    let mut size = u32::try_from(std::mem::size_of::<RAWINPUT>()).ok()?;
    let header = u32::try_from(std::mem::size_of::<RAWINPUTHEADER>()).ok()?;
    // SAFETY: `lparam` of WM_INPUT is an HRAWINPUT valid during this message; `raw` is writable
    // for `size` bytes, which is the largest packet a keyboard produces.
    let n = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            Some((&raw mut raw).cast()),
            &raw mut size,
            header,
        )
    };
    if n == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    // SAFETY: dwType says the union holds keyboard data.
    let kb = unsafe { raw.data.keyboard };
    if kb.VKey == 0xFF {
        return None; // fake key used for escape sequences
    }
    let transition = if u32::from(kb.Flags) & RI_KEY_BREAK != 0 {
        KeyTransition::Up
    } else {
        KeyTransition::Down
    };
    Some(RawKey {
        vk: kb.VKey,
        transition,
    })
}

fn key_down(vk: u16) -> bool {
    // SAFETY: GetAsyncKeyState takes only a key code; any value is accepted. The high bit of
    // the result is the "currently down" state.
    let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
    state < 0
}

/// Right Alt on a keyboard layout with AltGr (Turkish Q) is reported as Ctrl+Alt, so
/// `RegisterHotKey` never matches it to an `Alt+key` hotkey. The raw path reads it as Alt,
/// unless Ctrl+Alt+key is bound itself (`bound`: the modifiers of the hotkeys on this key).
fn alt_gr_as_alt(pressed: Modifiers, mut bound: impl Iterator<Item = Modifiers>) -> Modifiers {
    if bound.any(|modifiers| modifiers == pressed) {
        pressed
    } else {
        pressed.without(Modifiers::CTRL)
    }
}

/// Right Alt with the left Ctrl that an AltGr layout adds to it. Left Ctrl + right Alt held by
/// hand looks the same.
fn alt_gr_down() -> bool {
    key_down(VK_RMENU.0) && key_down(VK_LCONTROL.0) && !key_down(VK_RCONTROL.0)
}

fn current_modifiers() -> Modifiers {
    let mut m = Modifiers::NONE;
    if key_down(VK_CONTROL.0) {
        m = m.union(Modifiers::CTRL);
    }
    if key_down(VK_MENU.0) {
        m = m.union(Modifiers::ALT);
    }
    if key_down(VK_SHIFT.0) {
        m = m.union(Modifiers::SHIFT);
    }
    if key_down(VK_LWIN.0) || key_down(VK_RWIN.0) {
        m = m.union(Modifiers::WIN);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_alt_on_an_alt_gr_layout_counts_as_alt_unless_ctrl_alt_is_bound() {
        let ctrl_alt = Modifiers::CTRL.union(Modifiers::ALT);
        let defaults = [Modifiers::NONE, Modifiers::ALT];
        assert_eq!(
            alt_gr_as_alt(ctrl_alt, defaults.into_iter()),
            Modifiers::ALT
        );
        assert_eq!(
            alt_gr_as_alt(ctrl_alt, [Modifiers::ALT, ctrl_alt].into_iter()),
            ctrl_alt
        );
    }

    #[test]
    fn hotkey_first_then_raw_fires_once() {
        let mut d = Deduper::default();
        let t = Instant::now();
        assert_eq!(
            d.on_hotkey(Action::SaveClip, t),
            HotkeyDecision::Fire {
                cancel_timer: false
            }
        );
        assert_eq!(
            d.on_raw_press(Action::SaveClip, t + Duration::from_millis(2)),
            RawDecision::Ignore
        );
    }

    #[test]
    fn raw_first_then_hotkey_fires_once_without_waiting() {
        let mut d = Deduper::default();
        let t = Instant::now();
        assert_eq!(d.on_raw_press(Action::SaveClip, t), RawDecision::StartTimer);
        assert_eq!(
            d.on_hotkey(Action::SaveClip, t + Duration::from_millis(1)),
            HotkeyDecision::Fire { cancel_timer: true }
        );
        // A timer message already queued before KillTimer must not fire again.
        assert!(!d.on_timer(Action::SaveClip, t + Duration::from_millis(40)));
    }

    #[test]
    fn suppressed_hotkey_fires_via_raw_path() {
        let mut d = Deduper::default();
        let t = Instant::now();
        assert_eq!(
            d.on_raw_press(Action::ToggleRecording, t),
            RawDecision::StartTimer
        );
        assert!(d.on_timer(Action::ToggleRecording, t + RAW_GRACE));
        // Second press later fires again.
        let t2 = t + Duration::from_secs(1);
        assert_eq!(
            d.on_raw_press(Action::ToggleRecording, t2),
            RawDecision::StartTimer
        );
        assert!(d.on_timer(Action::ToggleRecording, t2 + RAW_GRACE));
    }

    #[test]
    fn a_suspension_runs_out_unless_it_is_renewed() {
        let length = Duration::from_secs(3);
        let t = Instant::now();
        let mut lease = Lease::default();
        assert_eq!(lease.remaining(t), None);

        lease.renew(t, length);
        assert_eq!(
            lease.remaining(t + Duration::from_secs(1)),
            Some(length - Duration::from_secs(1))
        );
        // Renewed after one second: it now runs three seconds from then.
        lease.renew(t + Duration::from_secs(1), length);
        assert!(lease.remaining(t + Duration::from_millis(3500)).is_some());
        // The requester stopped renewing (it exited, died or hangs).
        assert_eq!(lease.remaining(t + Duration::from_secs(4)), None);
        assert_eq!(lease.remaining(t + Duration::from_secs(60)), None);

        lease.renew(t, length);
        lease.release();
        assert_eq!(lease.remaining(t), None);
    }

    #[test]
    fn lease_timer_is_one_of_ours_and_distinct() {
        assert!(Hotkeys::is_timer(LEASE_TIMER));
        assert!(Hotkeys::is_lease_timer(LEASE_TIMER));
        for action in Action::ALL {
            assert!(Hotkeys::is_timer(action.timer_id()));
            assert!(!Hotkeys::is_lease_timer(action.timer_id()));
        }
        assert!(!Hotkeys::is_timer(1));
    }

    #[test]
    fn actions_are_independent() {
        let mut d = Deduper::default();
        let t = Instant::now();
        assert_eq!(
            d.on_hotkey(Action::SaveClip, t),
            HotkeyDecision::Fire {
                cancel_timer: false
            }
        );
        assert_eq!(
            d.on_hotkey(Action::ToggleRecording, t),
            HotkeyDecision::Fire {
                cancel_timer: false
            }
        );
        assert_eq!(
            d.on_hotkey(Action::SaveClip, t + Duration::from_millis(10)),
            HotkeyDecision::Ignore
        );
        assert_eq!(
            d.on_hotkey(Action::SaveClip, t + Duration::from_millis(500)),
            HotkeyDecision::Fire {
                cancel_timer: false
            }
        );
    }
}
