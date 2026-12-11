//! Background mode: one hidden top-level window and a blocking Win32 message loop that owns the
//! tray icon, the hotkeys and the engine. No GUI toolkit is used here.
//!
//! Everything happens on the main thread, driven by messages: hotkeys (`WM_HOTKEY`, `WM_INPUT`,
//! `WM_TIMER`), tray clicks, engine events (posted by `EventSink`'s notifier), commands from other
//! processes (a registered message), foreground changes (WinEvent hook) and `TaskbarCreated`.
//! There are no periodic timers, so an idle process does not wake up.
#![expect(unsafe_code, reason = "Win32 window, message loop and shell FFI")]

mod elevation;
mod hotkeys;
mod tray;

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Receiver;

use anyhow::Context as _;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWait,
    WT_EXECUTEONLYONCE,
};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetMessageW, HMENU, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SW_SHOWNORMAL, SetForegroundWindow, SetMenuDefaultItem,
    TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_HOTKEY, WM_INPUT,
    WM_NULL, WM_QUERYENDSESSION, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::autostart;
use crate::config::{self, Config};
use crate::engine::{
    self, AudioCapture, AudioSource, Engine, EngineEvent, EngineSettings, EngineState,
    ErrorSeverity, EventSink, RecordingState, ReplayState,
};
use crate::feedback;
use crate::ipc::{self, Command, Instance};
use crate::paths;
use crate::sound::Cue;
use hotkeys::{Action, Hotkeys};
use tray::{Tray, TrayState};

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_ENGINE: u32 = WM_APP + 2;
const WM_APP_FOREGROUND: u32 = WM_APP + 3;
const WM_APP_SUSPENDER_EXITED: u32 = WM_APP + 4;
const NIN_SELECT: u32 = WM_USER;
const NIN_KEYSELECT: u32 = WM_USER + 1;

const MENU_SAVE_CLIP: usize = 1;
const MENU_TOGGLE_RECORDING: usize = 2;
const MENU_OPEN_FOLDER: usize = 3;
const MENU_SETTINGS: usize = 4;
const MENU_QUIT: usize = 5;

/// The background window, for callbacks that have no context pointer (WinEvent hook).
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// What the user should see: derived into the tray icon, tooltip and menu.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    engine: EngineState,
    replay_seconds: u32,
    last_error: Option<(String, ErrorSeverity)>,
    hotkey_problems: Vec<String>,
    privileged_foreground: Option<String>,
}

impl Status {
    fn tray_state(&self) -> TrayState {
        if self.last_error.is_some()
            || !self.hotkey_problems.is_empty()
            || self.engine.replay == ReplayState::Stopped
        {
            TrayState::Error
        } else if self.engine.recording == RecordingState::Recording {
            TrayState::Recording
        } else {
            TrayState::Running
        }
    }

    fn state_line(&self) -> String {
        match (self.engine.recording, self.engine.replay) {
            (RecordingState::Recording, _) => "● Kayıt sürüyor".to_owned(),
            (_, ReplayState::Running) => format!(
                "Anlık kayıt açık (son {})",
                duration_text(self.replay_seconds)
            ),
            (_, ReplayState::Starting) => "Başlatılıyor…".to_owned(),
            (_, ReplayState::Stopped) => "Anlık kayıt durdu".to_owned(),
        }
    }

    fn source_line(&self) -> String {
        match (&self.engine.source, self.engine.audio) {
            (_, AudioCapture::Unavailable) => "Ses kaydedilemiyor: yalnızca görüntü".to_owned(),
            (AudioSource::Game { name }, AudioCapture::SystemFallback(_)) => {
                format!("Oyun: {name} (sesi ayrılamadı: tüm sistem sesi)")
            }
            (AudioSource::Game { name }, _) => format!("Oyun: {name}"),
            (AudioSource::Desktop, _) => "Oyun yok: tüm sistem sesi".to_owned(),
        }
    }

    fn problem_line(&self) -> Option<String> {
        if let Some((message, _)) = &self.last_error {
            return Some(message.clone());
        }
        if let Some(p) = self.hotkey_problems.first() {
            return Some(p.clone());
        }
        self.privileged_foreground.as_ref().map(|exe| {
            format!("{exe} yönetici olarak çalışıyor: o pencere öndeyken kısayollar çalışmaz.")
        })
    }

    /// Tooltip text; the shell truncates it to 127 characters, so the important lines come first.
    fn tooltip(&self) -> String {
        let mut tip = format!(
            "{}\n{}\n{}",
            paths::PRODUCT_NAME,
            self.state_line(),
            self.source_line()
        );
        if let Some(p) = self.problem_line() {
            tip.push('\n');
            tip.push_str(&p);
        }
        tip
    }
}

fn duration_text(seconds: u32) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} dk", seconds / 60)
    } else {
        format!("{seconds} sn")
    }
}

/// Watches the process that asked us to suspend hotkeys, so they come back even if it crashes.
#[derive(Debug)]
struct SuspendWatch {
    process: HANDLE,
    wait: HANDLE,
}

impl Drop for SuspendWatch {
    fn drop(&mut self) {
        // SAFETY: both handles were created in `watch_suspender` and are released once here.
        // UnregisterWait does not block; a callback already running only posts a message.
        unsafe {
            let _ = UnregisterWait(self.wait);
            let _ = CloseHandle(self.process);
        }
    }
}

unsafe extern "system" fn on_suspender_exit(context: *mut core::ffi::c_void, _timed_out: u8) {
    // `context` carries our window handle value (not a pointer to memory).
    let hwnd = HWND(context);
    // SAFETY: PostMessageW is callable from any thread; a stale handle makes it fail harmlessly.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_SUSPENDER_EXITED, WPARAM(0), LPARAM(0)) };
}

fn watch_suspender(hwnd: HWND, pid: u32) -> Option<SuspendWatch> {
    // SAFETY: plain call; the handle is owned by the returned watch.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok()?;
    let mut wait = HANDLE::default();
    // SAFETY: `process` is a valid waitable handle kept open until the wait is unregistered; the
    // callback is a plain function and `context` is just the window handle value.
    let registered = unsafe {
        RegisterWaitForSingleObject(
            &raw mut wait,
            process,
            Some(on_suspender_exit),
            Some(hwnd.0.cast_const()),
            u32::MAX,
            WT_EXECUTEONLYONCE,
        )
    };
    if registered.is_err() {
        // SAFETY: closing the handle opened above.
        let _ = unsafe { CloseHandle(process) };
        return None;
    }
    Some(SuspendWatch { process, wait })
}

unsafe extern "system" fn on_foreground_change(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let hwnd = HWND(MAIN_HWND.load(Ordering::Relaxed) as *mut core::ffi::c_void);
    // SAFETY: posting to our own window; coalescing is unnecessary as foreground changes are rare.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_FOREGROUND, WPARAM(0), LPARAM(0)) };
}

struct App {
    hwnd: HWND,
    exe: PathBuf,
    config_path: PathBuf,
    default_output: PathBuf,
    config: Config,
    tray: Tray,
    hotkeys: Hotkeys,
    engine: Option<Box<dyn Engine>>,
    events: Receiver<EngineEvent>,
    status: Status,
    settings_child: Option<Child>,
    suspend_watch: Option<SuspendWatch>,
    _foreground_hook: Option<elevation::ForegroundHook>,
    command_msg: u32,
    taskbar_created_msg: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyWhen {
    /// The engine was just created with this config.
    Startup,
    Reload,
}

/// Work that must run after the `APP` borrow is released (it pumps messages re-entrantly).
enum Deferred {
    Menu { x: i32, y: i32, model: MenuModel },
}

struct MenuModel {
    status_lines: Vec<String>,
    save_clip: String,
    toggle_recording: String,
}

impl App {
    fn handle(
        &mut self,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> (Option<LRESULT>, Option<Deferred>) {
        let done = Some(LRESULT(0));
        match msg {
            WM_HOTKEY => {
                if let Some(action) = self.hotkeys.on_wm_hotkey(wparam.0) {
                    self.perform(action);
                }
                (done, None)
            }
            WM_INPUT => {
                self.hotkeys.on_wm_input(lparam);
                (None, None) // DefWindowProc must still run for WM_INPUT
            }
            WM_TIMER if Hotkeys::is_timer(wparam.0) => {
                if let Some(action) = self.hotkeys.on_wm_timer(wparam.0) {
                    self.perform(action);
                }
                (done, None)
            }
            WM_APP_ENGINE => {
                self.drain_engine_events();
                (done, None)
            }
            WM_APP_TRAY => (done, self.on_tray(wparam, lparam)),
            WM_APP_FOREGROUND => {
                self.on_foreground_change();
                (done, None)
            }
            WM_APP_SUSPENDER_EXITED => {
                self.resume_hotkeys();
                (done, None)
            }
            WM_QUERYENDSESSION => {
                // Log-off or shutdown is being asked for. It is not refused, but Windows is
                // told why this process needs a moment, so it waits for WM_ENDSESSION to
                // return instead of ending the process while a file is being finished.
                tracing::info!("session end requested");
                // SAFETY: plain call on our own window with a static string.
                let blocked =
                    unsafe { ShutdownBlockReasonCreate(self.hwnd, w!("Kayıt tamamlanıyor")) };
                if let Err(error) = blocked {
                    tracing::warn!(%error, "ShutdownBlockReasonCreate failed");
                }
                (Some(LRESULT(1)), None)
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    tracing::info!("session ending: finishing the recording and stopping");
                    // Blocks until the recording in progress is a finished file.
                    self.shutdown_engine();
                    quit();
                } else {
                    tracing::info!("session end was cancelled");
                }
                // SAFETY: plain call on our own window; harmless without a reason set.
                let _ = unsafe { ShutdownBlockReasonDestroy(self.hwnd) };
                (done, None)
            }
            m if m == self.command_msg => {
                self.on_command(wparam, lparam);
                (done, None)
            }
            m if m == self.taskbar_created_msg => {
                tracing::info!("TaskbarCreated received, re-adding tray icon");
                let ok = self.tray.recreate();
                tracing::info!(ok, "tray icon re-added after TaskbarCreated");
                (done, None)
            }
            _ => (None, None),
        }
    }

    fn perform(&mut self, action: Action) {
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        match action {
            Action::SaveClip => engine.save_clip(),
            Action::ToggleRecording => engine.toggle_recording(),
        }
    }

    fn drain_engine_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            tracing::info!(?event, "engine event");
            match event {
                EngineEvent::StateChanged(state) => {
                    let was = self.status.engine.recording;
                    if was != state.recording && self.config.feedback_sounds {
                        let cue = match state.recording {
                            RecordingState::Recording => Cue::RecordingStarted,
                            RecordingState::Idle => Cue::RecordingStopped,
                        };
                        feedback::give(cue, state.audio);
                    }
                    if self.engine.is_none() {
                        // Shutting down: the engine's last report ("stopped") is not a
                        // problem to show in the tray during its final moment.
                        continue;
                    }
                    if state.replay == ReplayState::Running
                        && matches!(self.status.last_error, Some((_, ErrorSeverity::Engine)))
                    {
                        self.status.last_error = None;
                    }
                    self.status.engine = state;
                }
                EngineEvent::ClipSaved { .. } => {
                    if self.config.feedback_sounds {
                        feedback::give(Cue::ClipSaved, self.status.engine.audio);
                    }
                    self.clear_operation_error();
                }
                EngineEvent::RecordingFinished { .. } => self.clear_operation_error(),
                EngineEvent::Error { message, severity } => {
                    self.tray.notify(paths::PRODUCT_NAME, &message);
                    self.status.last_error = Some((message, severity));
                }
            }
        }
        self.refresh_tray();
    }

    fn clear_operation_error(&mut self) {
        if matches!(self.status.last_error, Some((_, ErrorSeverity::Operation))) {
            self.status.last_error = None;
        }
    }

    fn refresh_tray(&mut self) {
        let state = self.status.tray_state();
        let tip = self.status.tooltip();
        self.tray.update(state, &tip);
    }

    fn on_tray(&mut self, wparam: WPARAM, lparam: LPARAM) -> Option<Deferred> {
        // NOTIFYICON_VERSION_4: LOWORD(lParam) is the event, wParam holds the anchor point.
        let event = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
        match event {
            NIN_SELECT | NIN_KEYSELECT => {
                self.open_settings();
                None
            }
            WM_CONTEXTMENU => {
                let x = i32::from(loword_signed(wparam.0));
                let y = i32::from(hiword_signed(wparam.0));
                Some(Deferred::Menu {
                    x,
                    y,
                    model: self.menu_model(),
                })
            }
            _ => None,
        }
    }

    fn menu_model(&self) -> MenuModel {
        let mut status_lines = vec![self.status.state_line(), self.status.source_line()];
        status_lines.extend(self.status.problem_line());
        let hk = |a| {
            self.hotkeys
                .text(a)
                .map(|t| format!("\t{t}"))
                .unwrap_or_default()
        };
        let recording = self.status.engine.recording == RecordingState::Recording;
        MenuModel {
            status_lines,
            save_clip: format!(
                "Klibi kaydet (son {}){}",
                duration_text(self.config.replay_seconds),
                hk(Action::SaveClip)
            ),
            toggle_recording: format!(
                "{}{}",
                if recording {
                    "Kaydı durdur"
                } else {
                    "Kaydı başlat"
                },
                hk(Action::ToggleRecording)
            ),
        }
    }

    fn on_menu_command(&mut self, id: usize) {
        match id {
            MENU_SAVE_CLIP => self.perform(Action::SaveClip),
            MENU_TOGGLE_RECORDING => self.perform(Action::ToggleRecording),
            MENU_OPEN_FOLDER => self.open_output_folder(),
            MENU_SETTINGS => self.open_settings(),
            MENU_QUIT => {
                tracing::info!("quit from tray menu");
                quit();
            }
            _ => {}
        }
    }

    fn on_command(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let Some(command) = Command::from_code(wparam.0) else {
            tracing::warn!(code = wparam.0, "unknown command");
            return;
        };
        tracing::info!(?command, "command received");
        match command {
            Command::OpenSettings => self.open_settings(),
            Command::ReloadConfig => self.reload_config(),
            Command::SuspendHotkeys => {
                self.hotkeys.suspend();
                let pid = u32::try_from(lparam.0).unwrap_or(0);
                self.suspend_watch = watch_suspender(self.hwnd, pid);
                if self.suspend_watch.is_none() {
                    tracing::warn!(
                        pid,
                        "cannot watch suspending process; hotkeys return on resume only"
                    );
                }
            }
            Command::ResumeHotkeys => self.resume_hotkeys(),
            Command::Quit => quit(),
        }
    }

    fn resume_hotkeys(&mut self) {
        self.suspend_watch = None;
        self.status.hotkey_problems = self.hotkeys.resume();
        self.refresh_tray();
    }

    fn on_foreground_change(&mut self) {
        let privileged = elevation::privileged_foreground();
        if privileged != self.status.privileged_foreground {
            if let Some(exe) = &privileged {
                tracing::warn!(%exe, "elevated window has focus; hotkeys cannot reach this process");
            }
            self.status.privileged_foreground = privileged;
            self.refresh_tray();
        }
    }

    fn apply_config(&mut self, when: ApplyWhen) {
        let c = &self.config;
        for dir in [c.clips_folder(), c.recordings_folder()] {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                tracing::error!(dir = %dir.display(), error = %e, "cannot create output folder");
            }
        }
        if paths::test_data_dir().is_some() {
            tracing::warn!("RC_DATA_DIR is set: autostart is left as it is");
        } else if let Err(e) = autostart::sync_run_key(autostart::desired_run_key(c), &self.exe) {
            tracing::error!(error = %e, "cannot update autostart");
        }
        self.status.replay_seconds = c.replay_seconds;
        self.status.hotkey_problems = self
            .hotkeys
            .apply(c.hotkey_save_clip, c.hotkey_toggle_recording);
        if let Some(p) = self.status.hotkey_problems.first() {
            self.tray.notify("Kısayol sorunu", p);
        }
        if when == ApplyWhen::Reload
            && let Some(engine) = self.engine.as_mut()
        {
            engine.apply_settings(&EngineSettings::from(&self.config));
        }
        self.refresh_tray();
    }

    fn reload_config(&mut self) {
        let defaults = Config::with_defaults(self.default_output.clone());
        let outcome = config::load(&self.config_path, &defaults);
        if outcome.config == self.config {
            tracing::info!("config reloaded, unchanged");
            return;
        }
        self.config = outcome.config;
        tracing::info!(config = ?self.config, "config reloaded");
        self.apply_config(ApplyWhen::Reload);
    }

    fn open_output_folder(&self) {
        let folder = &self.config.output_folder;
        if let Err(e) = std::fs::create_dir_all(folder) {
            tracing::error!(error = %e, "cannot create output folder");
        }
        // SAFETY: plain call with valid NUL-terminated strings for the duration of the call.
        let result = unsafe {
            ShellExecuteW(
                Some(self.hwnd),
                w!("open"),
                &HSTRING::from(folder.as_os_str()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as usize <= 32 {
            tracing::error!(code = result.0 as usize, "opening output folder failed");
        }
    }

    fn open_settings(&mut self) {
        if let Some(child) = self.settings_child.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            if !ipc::focus_process_window(child.id()) {
                tracing::warn!("settings process running but its window was not found");
            }
            return;
        }
        // SAFETY: plain call; passes our foreground right (if we have it) to the new process.
        let _ =
            unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX) };
        match std::process::Command::new(&self.exe)
            .arg("--settings")
            .spawn()
        {
            Ok(child) => {
                tracing::info!(pid = child.id(), "settings process started");
                self.settings_child = Some(child);
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot start settings process");
                self.tray
                    .notify(paths::PRODUCT_NAME, "Ayarlar penceresi açılamadı.");
            }
        }
    }

    fn shutdown_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
    }
}

fn loword_signed(v: usize) -> i16 {
    let [lo, hi, ..] = v.to_le_bytes();
    i16::from_le_bytes([lo, hi])
}

fn hiword_signed(v: usize) -> i16 {
    loword_signed(v >> 16)
}

fn show_menu(hwnd: HWND, x: i32, y: i32, model: &MenuModel) -> anyhow::Result<usize> {
    // SAFETY: menu creation and population with valid strings; the menu is destroyed below.
    unsafe {
        let menu: HMENU = CreatePopupMenu()?;
        let result = (|| -> anyhow::Result<usize> {
            for line in &model.status_lines {
                AppendMenuW(
                    menu,
                    MF_STRING | MF_GRAYED,
                    0,
                    &HSTRING::from(line.as_str()),
                )?;
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(
                menu,
                MF_STRING,
                MENU_SAVE_CLIP,
                &HSTRING::from(model.save_clip.as_str()),
            )?;
            AppendMenuW(
                menu,
                MF_STRING,
                MENU_TOGGLE_RECORDING,
                &HSTRING::from(model.toggle_recording.as_str()),
            )?;
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(menu, MF_STRING, MENU_OPEN_FOLDER, w!("Kayıt klasörünü aç"))?;
            AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Ayarlar…"))?;
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Çıkış"))?;
            SetMenuDefaultItem(menu, u32::try_from(MENU_SETTINGS)?, 0)?;
            // Required so the menu closes when the user clicks elsewhere.
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                x,
                y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            Ok(usize::try_from(cmd.0).unwrap_or(0))
        })();
        let _ = DestroyMenu(menu);
        result
    }
}

/// Messages that may arrive while a handler is running a nested loop (menu, shell calls); they
/// are re-posted instead of dropped.
fn is_deferrable(msg: u32, command_msg: u32) -> bool {
    matches!(
        msg,
        WM_HOTKEY
            | WM_TIMER
            | WM_APP_ENGINE
            | WM_APP_FOREGROUND
            | WM_APP_SUSPENDER_EXITED
            | WM_APP_TRAY
    ) || msg == command_msg
}

/// Ends the message loop; cleanup runs in un after the loop, outside any handler.
fn quit() {
    // SAFETY: plain call on the UI thread.
    unsafe { PostQuitMessage(0) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        // Destroyed from outside (e.g. session end): leave the loop.
        quit();
        return LRESULT(0);
    }
    let handled = APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            if is_deferrable(msg, ipc::command_message()) {
                // SAFETY: re-posting to our own window.
                let _ = unsafe { PostMessageW(Some(hwnd), msg, wparam, lparam) };
                return Some(LRESULT(0));
            }
            return None;
        };
        let app = guard.as_mut()?;
        let (result, deferred) = app.handle(msg, wparam, lparam);
        drop(guard);
        if let Some(Deferred::Menu { x, y, model }) = deferred {
            match show_menu(hwnd, x, y, &model) {
                Ok(0) => {}
                Ok(id) => {
                    if let Ok(mut guard) = cell.try_borrow_mut()
                        && let Some(app) = guard.as_mut()
                    {
                        app.on_menu_command(id);
                    }
                }
                Err(e) => tracing::error!(error = %e, "tray menu failed"),
            }
        }
        result
    });
    // SAFETY: default processing for everything we did not fully handle.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn create_window() -> anyhow::Result<HWND> {
    // SAFETY: registering a class with a valid wndproc and static class name, then creating a
    // hidden window of it. The window is never shown.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: ipc::BACKGROUND_CLASS,
            ..Default::default()
        };
        anyhow::ensure!(
            RegisterClassW(&raw const class) != 0,
            "RegisterClassW failed"
        );
        // A hidden top-level window (not message-only): it must receive the broadcast
        // `TaskbarCreated`, and raw input with RIDEV_INPUTSINK needs a target window.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WINDOW_EX_STYLE(0),
            ipc::BACKGROUND_CLASS,
            w!("Record and Clip"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

/// Allows a message through User Interface Privilege Isolation when we run elevated (so a
/// non-elevated second launch, settings process or Explorer can still reach us).
fn allow_message(hwnd: HWND, msg: u32) {
    // SAFETY: plain call on our own window.
    if let Err(e) = unsafe { ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None) } {
        tracing::warn!(msg, error = %e, "ChangeWindowMessageFilterEx failed");
    }
}

pub fn run(exe: PathBuf) -> anyhow::Result<()> {
    let Some(_instance) = ipc::acquire(Instance::Background)? else {
        tracing::info!("already running; asking the running instance to open settings");
        ipc::send(Command::OpenSettings, 0)?;
        return Ok(());
    };
    let self_elevated = elevation::current_process();
    tracing::info!(exe = %exe.display(), ?self_elevated, version = env!("CARGO_PKG_VERSION"), "background start");

    let config_path = paths::config_file()?;
    let default_output = paths::default_output_folder()?;
    let defaults = Config::with_defaults(default_output.clone());
    let outcome = config::load(&config_path, &defaults);
    tracing::info!(path = %config_path.display(), config = ?outcome.config, "config loaded");

    let hwnd = create_window()?;
    MAIN_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    let command_msg = ipc::command_message();
    // SAFETY: plain call with a static string.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    for m in [command_msg, taskbar_created_msg, WM_APP_TRAY] {
        allow_message(hwnd, m);
    }

    let hwnd_value = hwnd.0 as isize;
    let (sink, events) = EventSink::new(move || {
        let target = HWND(hwnd_value as *mut core::ffi::c_void);
        // SAFETY: PostMessageW is thread-safe; the window outlives the engine (it is shut down
        // before the window is destroyed), and a stale handle would only make the post fail.
        let _ = unsafe { PostMessageW(Some(target), WM_APP_ENGINE, WPARAM(0), LPARAM(0)) };
    });
    let engine =
        engine::start(EngineSettings::from(&outcome.config), sink).context("starting engine")?;

    let tray = Tray::new(hwnd, WM_APP_TRAY)?;
    tray.add();
    let foreground_hook = match self_elevated {
        elevation::Elevation::Elevated => None,
        _ => elevation::ForegroundHook::install(on_foreground_change),
    };

    let mut app = App {
        hwnd,
        exe,
        config_path,
        default_output,
        config: outcome.config,
        tray,
        hotkeys: Hotkeys::new(hwnd),
        engine: Some(engine),
        events,
        status: Status {
            engine: EngineState::initial(),
            replay_seconds: 0,
            last_error: None,
            hotkey_problems: Vec::new(),
            privileged_foreground: None,
        },
        settings_child: None,
        suspend_watch: None,
        _foreground_hook: foreground_hook,
        command_msg,
        taskbar_created_msg,
    };
    app.apply_config(ApplyWhen::Startup);
    if !outcome.issues.is_empty() {
        let text = format!(
            "Ayar dosyasında sorun bulundu, bazı ayarlar varsayılana döndü. {}{}",
            outcome.issues.first().map_or("", String::as_str),
            outcome
                .backup
                .as_ref()
                .map(|b| format!(" Yedek: {}", b.display()))
                .unwrap_or_default()
        );
        app.tray.notify("Ayar dosyası", &text);
    }
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    let mut msg = MSG::default();
    loop {
        // SAFETY: standard message loop on the thread that owns the window.
        let r = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break;
        }
        // SAFETY: as above.
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    let app = APP.with(|cell| cell.borrow_mut().take());
    if let Some(mut app) = app {
        app.shutdown_engine();
        drop(app); // removes the tray icon, unregisters hotkeys and hooks
    }
    // SAFETY: our own window, destroyed once after everything using it is gone.
    let _ = unsafe { DestroyWindow(hwnd) };
    tracing::info!("background exit");
    Ok(())
}

/// For `--quit`: asks a running background process to exit.
pub fn request_quit() -> anyhow::Result<()> {
    match ipc::send(Command::Quit, 0)? {
        ipc::Delivery::Sent => tracing::info!("quit requested"),
        ipc::Delivery::NoBackground => tracing::info!("no background process to quit"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            engine: EngineState {
                replay: ReplayState::Running,
                ..EngineState::initial()
            },
            replay_seconds: 60,
            last_error: None,
            hotkey_problems: Vec::new(),
            privileged_foreground: None,
        }
    }

    #[test]
    fn tooltip_and_state() {
        let mut s = status();
        assert_eq!(s.tray_state(), TrayState::Running);
        assert_eq!(
            s.tooltip(),
            "Record and Clip\nAnlık kayıt açık (son 1 dk)\nOyun yok: tüm sistem sesi"
        );
        s.engine.recording = RecordingState::Recording;
        s.engine.source = AudioSource::Game {
            name: "Cyberpunk2077.exe".into(),
        };
        assert_eq!(s.tray_state(), TrayState::Recording);
        assert!(
            s.tooltip()
                .contains("● Kayıt sürüyor\nOyun: Cyberpunk2077.exe")
        );
        s.last_error = Some(("Kodlayıcı başlatılamadı.".into(), ErrorSeverity::Engine));
        assert_eq!(s.tray_state(), TrayState::Error);
        assert!(s.tooltip().ends_with("Kodlayıcı başlatılamadı."));
        assert!(s.tooltip().chars().count() < 128);
    }

    #[test]
    fn audio_problems_are_shown() {
        let mut s = status();
        s.engine.audio = AudioCapture::Unavailable;
        assert_eq!(s.source_line(), "Ses kaydedilemiyor: yalnızca görüntü");
        s.engine.source = AudioSource::Game {
            name: "oyun.exe".into(),
        };
        s.engine.audio = AudioCapture::SystemFallback(engine::AudioFallback::CaptureFailed);
        assert_eq!(
            s.source_line(),
            "Oyun: oyun.exe (sesi ayrılamadı: tüm sistem sesi)"
        );
        s.engine.audio = AudioCapture::Game;
        assert_eq!(s.source_line(), "Oyun: oyun.exe");
    }

    #[test]
    fn elevated_foreground_is_mentioned() {
        let mut s = status();
        s.privileged_foreground = Some("game.exe".into());
        assert_eq!(s.tray_state(), TrayState::Running);
        assert!(s.tooltip().contains("game.exe yönetici olarak çalışıyor"));
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(15), "15 sn");
        assert_eq!(duration_text(120), "2 dk");
        assert_eq!(duration_text(90), "90 sn");
    }

    #[test]
    fn signed_words() {
        assert_eq!(loword_signed(0x0010_FFFE), -2);
        assert_eq!(hiword_signed(0x0010_FFFE), 16);
    }
}
