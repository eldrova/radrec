//! Manual verification tool for the background process (not part of the product).
//!
//! `cargo run -p rc-app --example hotkey_probe -- fullscreen [--nohotkeys] [--keys Alt+F10]`
//!   Opens a borderless full-screen window, takes the foreground, optionally registers raw keyboard
//!   input with `RIDEV_NOHOTKEYS` (as some games do), injects the key combination with `SendInput`
//!   and closes again. Injection is skipped unless this window really is in the foreground, so keys
//!   never reach another program. Check the background log for which path fired.
//!
//! `cargo run -p rc-app --example hotkey_probe -- taskbar`
//!   Sends the `TaskbarCreated` message to the background window only (not a broadcast) and prints
//!   the tray icon's rectangle before and after.
#![expect(unsafe_code, reason = "Win32 test harness")]

use std::time::{Duration, Instant};

use anyhow::Context as _;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_NOHOTKEYS, RegisterRawInputDevices};
use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, MSG, PM_REMOVE, PeekMessageW,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW,
    SetForegroundWindow, ShowWindow, TranslateMessage, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

// SAFETY: only Windows calls this, as the window procedure of the window this example creates,
// on the thread that created it and with that window's handle.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: default handling for a window we own.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn pump(duration: Duration) {
    let end = Instant::now() + duration;
    let mut msg = MSG::default();
    while Instant::now() < end {
        // SAFETY: standard non-blocking message pump on the window's thread.
        unsafe {
            while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn key(vk: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn parse_keys(text: &str) -> anyhow::Result<(Vec<u16>, u16)> {
    let mut mods = Vec::new();
    let mut main = None;
    for part in text.split('+') {
        match part.to_ascii_lowercase().as_str() {
            "alt" => mods.push(VK_MENU.0),
            "ctrl" => mods.push(VK_CONTROL.0),
            "shift" => mods.push(VK_SHIFT.0),
            f if f.starts_with('f') => main = Some(0x6F + f[1..].parse::<u16>()?),
            other => anyhow::bail!("unsupported key {other}"),
        }
    }
    Ok((mods, main.context("no main key")?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RawMode {
    Plain,
    NoHotkeys,
}

const DOWN: KEYBD_EVENT_FLAGS = KEYBD_EVENT_FLAGS(0);

fn fullscreen(raw: RawMode, keys: &str) -> anyhow::Result<()> {
    let (mods, main) = parse_keys(keys)?;
    // SAFETY: window class registration and creation with valid static strings; the window is
    // destroyed at the end of this function.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("RecordAndClip.HotkeyProbe"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&raw const class);
        CreateWindowExW(
            WS_EX_TOPMOST,
            w!("RecordAndClip.HotkeyProbe"),
            w!("Hotkey probe (full screen)"),
            WS_POPUP,
            0,
            0,
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };
    if raw == RawMode::NoHotkeys {
        let device = RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: 6,
            dwFlags: RIDEV_NOHOTKEYS,
            hwndTarget: hwnd,
        };
        // SAFETY: one valid device entry targeting our own window.
        unsafe {
            RegisterRawInputDevices(
                &[device],
                u32::try_from(std::mem::size_of::<RAWINPUTDEVICE>())?,
            )
        }?;
        println!("registered raw keyboard input with RIDEV_NOHOTKEYS");
    }
    // SAFETY: plain window calls; AttachThreadInput is undone right after.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        pump(Duration::from_millis(200));
        if GetForegroundWindow() != hwnd {
            let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let me = GetCurrentThreadId();
            let _ = AttachThreadInput(me, fg_thread, true);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        pump(Duration::from_millis(300));
    }
    // SAFETY: takes no arguments and returns a window handle that is only compared, never used.
    let foreground = unsafe { GetForegroundWindow() } == hwnd;
    println!("probe window in foreground: {foreground}");
    if foreground {
        let mut inputs: Vec<INPUT> = mods.iter().map(|&m| key(m, DOWN)).collect();
        inputs.push(key(main, DOWN));
        inputs.push(key(main, KEYEVENTF_KEYUP));
        inputs.extend(mods.iter().rev().map(|&m| key(m, KEYEVENTF_KEYUP)));
        // SAFETY: `inputs` is a valid array of keyboard INPUTs with the correct element size.
        let sent = unsafe { SendInput(&inputs, i32::try_from(std::mem::size_of::<INPUT>())?) };
        println!("injected {keys}: {sent} events");
        pump(Duration::from_millis(800));
    } else {
        println!("NOT injecting keys: another window has focus");
    }
    // SAFETY: destroying our own window.
    unsafe { DestroyWindow(hwnd) }?;
    Ok(())
}

fn tray_rect(bg: HWND) -> String {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONIDENTIFIER>()).unwrap_or(0),
        hWnd: bg,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: valid identifier struct; the call only reads it.
    match unsafe { Shell_NotifyIconGetRect(&raw const id) } {
        Ok(r) => format!(
            "present at ({}, {})-({}, {})",
            r.left, r.top, r.right, r.bottom
        ),
        Err(e) => format!("not found ({e})"),
    }
}

fn taskbar() -> anyhow::Result<()> {
    // SAFETY: plain lookups and one targeted post.
    unsafe {
        let bg = FindWindowW(w!("RecordAndClip.Background"), PCWSTR::null())
            .context("background not running")?;
        println!("tray icon before: {}", tray_rect(bg));
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        PostMessageW(Some(bg), msg, WPARAM(0), LPARAM(0))?;
        std::thread::sleep(Duration::from_millis(500));
        println!("tray icon after:  {}", tray_rect(bg));
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let keys = args
        .iter()
        .position(|a| a == "--keys")
        .and_then(|i| args.get(i + 1))
        .map_or("Alt+F10", String::as_str);
    match args.first().map(String::as_str) {
        Some("fullscreen") => fullscreen(
            if args.iter().any(|a| a == "--nohotkeys") {
                RawMode::NoHotkeys
            } else {
                RawMode::Plain
            },
            keys,
        ),
        Some("taskbar") => taskbar(),
        _ => {
            anyhow::bail!("usage: hotkey_probe fullscreen [--nohotkeys] [--keys Alt+F10] | taskbar")
        }
    }
}
