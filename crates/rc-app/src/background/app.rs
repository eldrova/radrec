//! The background process's state and what it does for each [`Event`].
#![expect(unsafe_code, reason = "PostMessageW and AllowSetForegroundWindow FFI")]

use std::path::PathBuf;
use std::process::Child;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, KillTimer, PostMessageW, SetTimer, WM_CONTEXTMENU, WM_USER,
};

use crate::autostart;
use crate::config::{self, Config, DefaultFolders};
use crate::engine::{EngineEvent, EngineSettings, ErrorSeverity, RecordingState, ReplayState};
use crate::feedback;
use crate::ipc::{self, Command};
use crate::notice;
use crate::paths;
use crate::sound::Cue;

use super::hotkeys::{Action, Hotkeys};
use super::menu::{self, MenuModel};
use super::status::{CLIP_WITHOUT_PICTURE, RECORDING_WITHOUT_PICTURE, Status, duration_text};
use super::tray::Tray;
use super::{Event, WM_APP_FOLDER_FAILED, folder, quit, with_engine};

const NIN_SELECT: u32 = WM_USER;
const NIN_KEYSELECT: u32 = WM_USER + 1;
/// `AllowSetForegroundWindow` argument meaning "any process".
const ASFW_ANY: u32 = u32::MAX;
/// Most time between a clip's key press and the event that it was cut from the replay buffer
/// (the engine waits at most a few hundred milliseconds for the tracks to reach the press), for
/// telling whether the game's picture was missing from it.
const CLIP_EVENT_DELAY: Duration = Duration::from_secs(1);
/// Timer on the background window: the next reminder of the running recording.
pub const REMINDER_TIMER: usize = 0x5300;

pub struct App {
    pub hwnd: HWND,
    pub exe: PathBuf,
    pub config_path: PathBuf,
    pub default_folders: DefaultFolders,
    pub config: Config,
    pub tray: Tray,
    pub hotkeys: Hotkeys,
    pub events: Receiver<EngineEvent>,
    pub status: Status,
    pub settings_child: Option<Child>,
    /// When the running recording started, for its reminders.
    pub recording_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyWhen {
    /// The engine was just created with this config.
    Startup,
    /// As `Startup`, but there is no settings file yet: the Run value is left alone until the
    /// welcome window has asked whether RadREC starts with Windows.
    FirstStart,
    Reload,
}

/// What the settings process is started to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsWindow {
    Settings,
    /// The first-start window.
    Welcome,
}

impl SettingsWindow {
    fn arg(self) -> &'static str {
        match self {
            Self::Settings => "--settings",
            Self::Welcome => "--welcome",
        }
    }
}

/// Work that must run after the borrow of the application state is released, because it runs a
/// message loop of its own.
#[derive(Debug)]
pub enum Deferred {
    Menu { x: i32, y: i32, model: MenuModel },
}

impl App {
    pub fn handle(&mut self, event: Event) -> Option<Deferred> {
        match event {
            Event::Hotkey(id) => {
                if let Some(action) = self.hotkeys.on_wm_hotkey(id) {
                    Self::perform(action);
                }
            }
            Event::RawKey(key) => self.hotkeys.on_raw_key(key),
            Event::Timer(id) if Hotkeys::is_lease_timer(id) => {
                let resumed = self.hotkeys.on_lease_timer();
                self.hotkeys_resumed(resumed);
            }
            Event::Timer(id) => {
                if let Some(action) = self.hotkeys.on_wm_timer(id) {
                    Self::perform(action);
                }
            }
            Event::Engine => self.drain_engine_events(),
            Event::Reminder => {
                if let Some(since) = self.recording_since {
                    notice::show_recording_time(since.elapsed());
                }
                self.arm_reminder();
            }
            Event::Tray { wparam, lparam } => return self.on_tray(wparam, lparam),
            Event::Menu(id) => self.on_menu_command(id),
            Event::Command(code) => self.on_command(code),
            Event::TaskbarCreated => {
                let ok = self.tray.recreate();
                tracing::info!(ok, "tray icon re-added after TaskbarCreated");
            }
            Event::DisplayChanged => {
                // The notice computes its position each time it is shown; only the icon needs
                // a look, in case the shell dropped it while the displays were rearranged.
                tracing::info!("display changed; refreshing the tray icon");
                self.tray.refresh();
            }
            Event::FolderNotOpened => {
                self.tray
                    .notify(paths::PRODUCT_NAME, "The folder could not be opened.");
            }
        }
        None
    }

    fn perform(action: Action) {
        with_engine(|engine| match action {
            Action::SaveClip => engine.save_clip(),
            Action::ToggleRecording => engine.toggle_recording(),
            Action::Screenshot => engine.save_screenshot(),
        });
    }

    fn drain_engine_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            tracing::info!(?event, "engine event");
            match event {
                EngineEvent::StateChanged(state) => {
                    if let Some(notice) =
                        self.status
                            .picture
                            .update(&self.status.engine, &state, Instant::now())
                    {
                        self.tray.notify(paths::PRODUCT_NAME, notice);
                    }
                    let was = self.status.engine.recording;
                    if was != state.recording {
                        ipc::publish_recording(self.hwnd, state.recording);
                        self.recording_since =
                            (state.recording == RecordingState::Recording).then(Instant::now);
                        self.arm_reminder();
                    }
                    if was != state.recording && self.config.feedback_sounds {
                        let cue = match state.recording {
                            RecordingState::Recording => Cue::RecordingStarted,
                            RecordingState::Idle => Cue::RecordingStopped,
                        };
                        feedback::give(cue, state.audio, self.config.feedback_volume);
                    }
                    if !super::engine_present() {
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
                EngineEvent::ClipCaptured { duration } => {
                    // The clip ended at the key press, a moment before this event. The sound
                    // is given now, while the clip is still being written: a failed write is
                    // reported in the tray when it happens.
                    let missing = self
                        .status
                        .picture
                        .missing_in_last(duration + CLIP_EVENT_DELAY, Instant::now());
                    if self.config.feedback_sounds {
                        let cue = if missing {
                            Cue::ClipSavedWithoutPicture
                        } else {
                            Cue::ClipSaved
                        };
                        feedback::give(cue, self.status.engine.audio, self.config.feedback_volume);
                    }
                    if missing {
                        self.tray.notify(paths::PRODUCT_NAME, CLIP_WITHOUT_PICTURE);
                    }
                }
                EngineEvent::ClipSaved { .. } => self.clear_operation_error(),
                EngineEvent::ScreenshotSaved { .. } => {
                    if self.config.feedback_sounds {
                        feedback::give(
                            Cue::ScreenshotSaved,
                            self.status.engine.audio,
                            self.config.feedback_volume,
                        );
                    }
                    self.clear_operation_error();
                }
                EngineEvent::RecordingFinished { .. } => {
                    if self.status.picture.missing_in_recording() {
                        self.tray
                            .notify(paths::PRODUCT_NAME, RECORDING_WITHOUT_PICTURE);
                    }
                    self.status
                        .picture
                        .recording_finished(self.status.engine.recording, Instant::now());
                    self.clear_operation_error();
                }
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

    fn on_tray(&mut self, wparam: usize, lparam: isize) -> Option<Deferred> {
        // NOTIFYICON_VERSION_4: LOWORD(lParam) is the event, wParam holds the anchor point.
        let event = u32::try_from(lparam & 0xFFFF).unwrap_or(0);
        match event {
            NIN_SELECT | NIN_KEYSELECT => {
                self.open_settings();
                None
            }
            WM_CONTEXTMENU => Some(Deferred::Menu {
                x: i32::from(loword_signed(wparam)),
                y: i32::from(hiword_signed(wparam)),
                model: self.menu_model(),
            }),
            _ => None,
        }
    }

    fn menu_model(&self) -> MenuModel {
        let mut status_lines = vec![self.status.state_line()];
        status_lines.extend(self.status.picture_line().map(str::to_owned));
        status_lines.push(self.status.source_line());
        status_lines.extend(self.status.problem_line().map(str::to_owned));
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
                "Save clip (last {}){}",
                duration_text(self.config.replay_seconds),
                hk(Action::SaveClip)
            ),
            toggle_recording: format!(
                "{}{}",
                if recording {
                    "Stop recording"
                } else {
                    "Start recording"
                },
                hk(Action::ToggleRecording)
            ),
            screenshot: format!("Save screenshot{}", hk(Action::Screenshot)),
        }
    }

    fn on_menu_command(&mut self, id: usize) {
        match id {
            menu::SAVE_CLIP => Self::perform(Action::SaveClip),
            menu::TOGGLE_RECORDING => Self::perform(Action::ToggleRecording),
            menu::SCREENSHOT => Self::perform(Action::Screenshot),
            menu::OPEN_EDITOR => self.open_tool(Tool::Editor, ToolStart::Empty),
            menu::EDIT_LAST_CLIP => self.open_tool(Tool::Editor, ToolStart::LatestClip),
            menu::OPEN_COMPRESSOR => self.open_tool(Tool::Compressor, ToolStart::Empty),
            menu::COMPRESS_LAST_CLIP => self.open_tool(Tool::Compressor, ToolStart::LatestClip),
            menu::OPEN_FOLDER => self.open_folder(self.config.output_folder.clone()),
            menu::OPEN_SCREENSHOTS => self.open_folder(self.config.screenshots_folder.clone()),
            menu::SETTINGS => self.open_settings(),
            menu::QUIT => {
                tracing::info!("quit from tray menu");
                quit();
            }
            _ => {}
        }
    }

    fn on_command(&mut self, code: usize) {
        let Some(command) = Command::from_code(code) else {
            tracing::warn!(code, "unknown command");
            return;
        };
        if command == Command::SuspendHotkeys {
            // Repeated every second while the settings window captures a hotkey.
            tracing::debug!(?command, "command received");
        } else {
            tracing::info!(?command, "command received");
        }
        match command {
            Command::OpenSettings => self.open_settings(),
            Command::ReloadConfig => self.reload_config(),
            Command::SuspendHotkeys => self.hotkeys.suspend(ipc::SUSPEND_LEASE),
            Command::ResumeHotkeys => {
                let resumed = self.hotkeys.resume();
                self.hotkeys_resumed(resumed);
            }
            Command::Quit => quit(),
            Command::StartRecording | Command::StopRecording => {
                let recording = self.status.engine.recording == RecordingState::Recording;
                if recording != (command == Command::StartRecording) {
                    Self::perform(Action::ToggleRecording);
                }
            }
        }
    }

    /// Shows what registering the hotkeys again turned up, if they were registered again.
    fn hotkeys_resumed(&mut self, problems: Option<Vec<String>>) {
        if let Some(problems) = problems {
            self.status.hotkey_problems = problems;
            self.refresh_tray();
        }
    }

    pub fn apply_config(&mut self, when: ApplyWhen) {
        // No folder is touched here: this is the message-loop thread. The settings window
        // checks the folder before it saves, and the engine creates it when it writes.
        if when != ApplyWhen::FirstStart
            && let Err(e) = autostart::sync(&self.config, &self.exe)
        {
            tracing::error!(error = %e, "cannot update autostart");
        }
        self.status.replay_seconds = self.config.replay_seconds;
        self.status.hotkey_problems = self.hotkeys.apply(self.config.hotkeys());
        if let Some(p) = self.status.hotkey_problems.first() {
            self.tray.notify("Hotkey problem", p);
        }
        if when == ApplyWhen::Reload {
            let settings = EngineSettings::from(&self.config);
            with_engine(|engine| engine.apply_settings(&settings));
        }
        self.refresh_tray();
    }

    /// Sets the timer for the running recording's next reminder, or stops it: no recording,
    /// or reminders are off. A timer message already queued finds no recording and does nothing.
    fn arm_reminder(&self) {
        let interval = Duration::from_secs(u64::from(self.config.recording_reminder_minutes) * 60);
        let next = self
            .recording_since
            .filter(|_| self.config.recording_reminder)
            .map(|since| feedback::next_reminder(since.elapsed(), interval));
        // SAFETY: a timer on this thread's own window; setting it again replaces it.
        unsafe {
            match next {
                Some(wait) => {
                    let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
                    SetTimer(Some(self.hwnd), REMINDER_TIMER, ms, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), REMINDER_TIMER);
                }
            }
        }
    }

    fn reload_config(&mut self) {
        let defaults = Config::with_defaults(self.default_folders.clone());
        let outcome = config::load(&self.config_path, &defaults);
        if outcome.config == self.config {
            tracing::info!("config reloaded, unchanged");
            return;
        }
        self.config = outcome.config;
        tracing::info!(config = ?self.config, "config reloaded");
        self.apply_config(ApplyWhen::Reload);
        self.arm_reminder();
    }

    fn open_folder(&self, path: PathBuf) {
        // The window handle as a plain number, for the worker thread.
        let target = self.hwnd.0 as isize;
        folder::open(path, move || {
            let hwnd = HWND(target as *mut core::ffi::c_void);
            // SAFETY: PostMessageW may be called from any thread with any handle value; if the
            // window is gone the call fails and nothing else happens.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_FOLDER_FAILED, WPARAM(0), LPARAM(0)) };
        });
    }

    fn open_settings(&mut self) {
        self.open_window(SettingsWindow::Settings);
    }

    /// Starts the settings process showing `window`, or brings its window to the front if it is
    /// already open (whichever of the two it shows).
    pub fn open_window(&mut self, window: SettingsWindow) {
        if let Some(child) = self.settings_child.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            if !ipc::focus_settings_window_of(child.id()) {
                tracing::warn!("settings process running but its window was not found");
            }
            return;
        }
        // SAFETY: AllowSetForegroundWindow takes only a process id (here "any"); it passes our
        // foreground right, if we have it, to the process started below.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        match std::process::Command::new(&self.exe)
            .arg(window.arg())
            .spawn()
        {
            Ok(child) => {
                tracing::info!(pid = child.id(), ?window, "settings process started");
                self.settings_child = Some(child);
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot start settings process");
                self.tray.notify(
                    paths::PRODUCT_NAME,
                    "The settings window could not be opened.",
                );
            }
        }
    }

    /// Starts an editor or compressor process, empty or on the newest clip. It finds the clip
    /// itself (the folder walk stays off this thread), runs on its own and is not tracked:
    /// several may be open, and quitting the recorder leaves them open.
    fn open_tool(&mut self, tool: Tool, start: ToolStart) {
        // SAFETY: AllowSetForegroundWindow takes only a process id (here "any"); it passes our
        // foreground right, if we have it, to the process started below.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        match std::process::Command::new(&self.exe)
            .arg(tool.mode())
            .args(start.args())
            .spawn()
        {
            Ok(child) => tracing::info!(pid = child.id(), ?tool, "tool process started"),
            Err(e) => {
                tracing::error!(error = %e, ?tool, "cannot start tool process");
                self.tray.notify(paths::PRODUCT_NAME, tool.failure());
            }
        }
    }

    /// The application is quitting: asks the settings window it opened, if still open, to
    /// close as its close button does. Without changes it closes; with unsaved changes it asks
    /// the user (save, discard or keep editing) instead of losing them. Does not wait.
    pub fn close_settings(&mut self) {
        let Some(child) = self.settings_child.as_mut() else {
            return;
        };
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        let pid = child.id();
        if ipc::close_settings_window_of(pid) {
            tracing::info!(pid, "asked the settings window to close");
        } else {
            tracing::warn!(pid, "settings process running but its window was not found");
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

/// A window of its own process that works on a finished file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Editor,
    Compressor,
}

impl Tool {
    /// The command-line mode that starts it.
    fn mode(self) -> &'static str {
        match self {
            Self::Editor => "--edit",
            Self::Compressor => "--compress",
        }
    }

    fn failure(self) -> &'static str {
        match self {
            Self::Editor => "The editor could not be opened.",
            Self::Compressor => "The compressor could not be opened.",
        }
    }
}

/// What a new editor or compressor window opens with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolStart {
    /// No file: the window shows its Open button.
    Empty,
    /// The newest clip in the output folder.
    LatestClip,
}

impl ToolStart {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Empty => &[],
            Self::LatestClip => &["--latest-clip"],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_words() {
        assert_eq!(loword_signed(0x0010_FFFE), -2);
        assert_eq!(hiword_signed(0x0010_FFFE), 16);
    }
}
