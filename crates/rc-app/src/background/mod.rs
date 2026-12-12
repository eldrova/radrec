//! Background mode: one hidden top-level window and a blocking Win32 message loop that owns the
//! tray icon, the hotkeys and the engine. No GUI toolkit is used here.
//!
//! Everything happens on the main thread, driven by messages: hotkeys (`WM_HOTKEY`, `WM_INPUT`,
//! `WM_TIMER`), tray clicks, engine events (posted by `EventSink`'s notifier), commands from other
//! processes (a registered message), `TaskbarCreated` and `WM_DISPLAYCHANGE`. There are no
//! periodic timers, so an idle process does not wake up.
//!
//! # Re-entrancy
//!
//! Windows can call the window procedure again while a handler is still running (a menu, a shell
//! call, a blocking system call). Each message is therefore first turned into an [`Event`] and
//! queued; see [`queue`]. Two things do not go through the queue because they cannot wait:
//!
//! * `WM_INPUT` is decoded at once, as its data is gone when the message returns; the decoded key
//!   is what gets queued.
//! * `WM_QUERYENDSESSION` and `WM_ENDSESSION` are answered at once. The engine is kept apart from
//!   the rest of the state ([`ENGINE`]) so that it can be shut down, and a running recording
//!   finished, whatever else is in progress when the session ends.
#![expect(unsafe_code, reason = "Win32 window, message loop and shell FFI")]

mod app;
mod folder;
mod hotkeys;
mod menu;
mod queue;
mod status;
mod tray;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Context as _;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, TranslateMessage,
    WM_APP, WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_HOTKEY, WM_INPUT, WM_QUERYENDSESSION,
    WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::w;

use crate::config::{self, Config};
use crate::engine::{self, Engine, EngineSettings, EngineState, EventSink};
use crate::ipc::{self, Command};
use crate::paths;
use app::{App, ApplyWhen, Deferred, SettingsWindow};
use hotkeys::{Hotkeys, RawKey};
use queue::Queue;
use status::Status;
use tray::Tray;

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_ENGINE: u32 = WM_APP + 2;
const WM_APP_FOLDER_FAILED: u32 = WM_APP + 3;

/// The registered message ids, stored for the window procedure (0 until `run` sets them).
static COMMAND_MSG: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static APP: Queue<App, Event> = const { Queue::new() };
    /// The engine, apart from [`APP`] so that the end of the session can always reach it. It is
    /// borrowed only for the duration of one engine call, and those return immediately.
    static ENGINE: RefCell<Option<Box<dyn Engine>>> = const { RefCell::new(None) };
    /// Set when the engine had to be shut down while an engine call was running; that call's
    /// caller does it as soon as the call returns.
    static SHUTDOWN_WANTED: Cell<bool> = const { Cell::new(false) };
    static MENU_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// A window message reduced to what its handler needs, so that it can be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// `WM_HOTKEY` with its id.
    Hotkey(usize),
    /// A key decoded from `WM_INPUT`.
    RawKey(RawKey),
    /// `WM_TIMER` for one of the hotkey module's timers.
    Timer(usize),
    /// The engine queued at least one event.
    Engine,
    /// A notification from the tray icon.
    Tray {
        wparam: usize,
        lparam: isize,
    },
    /// The running recording is due to remind the user of itself.
    Reminder,
    /// The user picked this entry of the tray menu.
    Menu(usize),
    /// A [`Command`] code from another process.
    Command(usize),
    /// Explorer (re)started and has no icons.
    TaskbarCreated,
    DisplayChanged,
    /// The worker thread could not open the recordings folder.
    FolderNotOpened,
}

impl Event {
    /// The event for a message, or `None` for messages left to `DefWindowProc`.
    fn from_message(msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<Self> {
        match msg {
            WM_HOTKEY => Some(Self::Hotkey(wparam.0)),
            WM_TIMER if Hotkeys::is_timer(wparam.0) => Some(Self::Timer(wparam.0)),
            WM_TIMER if wparam.0 == app::REMINDER_TIMER => Some(Self::Reminder),
            WM_APP_ENGINE => Some(Self::Engine),
            WM_APP_TRAY => Some(Self::Tray {
                wparam: wparam.0,
                lparam: lparam.0,
            }),
            WM_APP_FOLDER_FAILED => Some(Self::FolderNotOpened),
            WM_DISPLAYCHANGE => Some(Self::DisplayChanged),
            // Registered messages are 0xC000 and above; 0 means "not registered yet".
            m if m != 0 && m == COMMAND_MSG.load(Ordering::Relaxed) => {
                Some(Self::Command(wparam.0))
            }
            m if m != 0 && m == TASKBAR_CREATED_MSG.load(Ordering::Relaxed) => {
                Some(Self::TaskbarCreated)
            }
            _ => None,
        }
    }
}

/// Runs `call` on the engine, if there is one.
fn with_engine(call: impl FnOnce(&mut dyn Engine)) {
    ENGINE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut engine) => {
            if let Some(engine) = engine.as_mut() {
                call(engine.as_mut());
            }
        }
        // Only possible if an engine call ran a message loop, which none does.
        Err(_) => tracing::error!("engine is busy; the command was dropped"),
    });
    if SHUTDOWN_WANTED.get() {
        shutdown_engine();
    }
}

fn engine_present() -> bool {
    ENGINE.with(|cell| cell.try_borrow().map_or(true, |engine| engine.is_some()))
}

/// Stops the engine and waits until a recording in progress is a finished file. Safe to call
/// more than once and from inside any handler.
fn shutdown_engine() {
    let engine = ENGINE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut engine) => engine.take(),
        Err(_) => {
            tracing::error!("engine is busy; it is shut down when the running call returns");
            SHUTDOWN_WANTED.set(true);
            None
        }
    });
    if let Some(engine) = engine {
        SHUTDOWN_WANTED.set(false);
        engine.shutdown();
    }
}

/// Ends the message loop; cleanup runs in `run` after the loop, outside any handler.
fn quit() {
    // SAFETY: PostQuitMessage takes only an exit code and posts WM_QUIT to the calling thread,
    // which is the one running the message loop.
    unsafe { PostQuitMessage(0) };
}

fn deliver(hwnd: HWND, event: Event) {
    APP.with(|app| {
        app.deliver(event, App::handle, |deferred| after_handler(hwnd, deferred));
    });
}

/// What a handler asked to have done once the state is free again.
fn after_handler(hwnd: HWND, deferred: Option<Deferred>) {
    let Some(Deferred::Menu { x, y, model }) = deferred else {
        return;
    };
    if MENU_OPEN.replace(true) {
        return; // a second right-click while the menu is up
    }
    let chosen = menu::show(hwnd, x, y, &model);
    MENU_OPEN.set(false);
    match chosen {
        Ok(0) => {}
        Ok(id) => deliver(hwnd, Event::Menu(id)),
        Err(e) => tracing::error!(error = %e, "tray menu failed"),
    }
}

/// `WM_QUERYENDSESSION`: log-off or shutdown is being asked for. It is not refused, but Windows
/// is told why this process needs a moment, so it waits for `WM_ENDSESSION` to return instead of
/// ending the process while a file is being finished.
fn on_query_end_session(hwnd: HWND) {
    tracing::info!("session end requested");
    // SAFETY: `hwnd` is our own live window (we are in its window procedure) and the reason is
    // a static NUL-terminated string.
    let blocked = unsafe { ShutdownBlockReasonCreate(hwnd, w!("Finishing a recording")) };
    if let Err(error) = blocked {
        tracing::warn!(%error, "ShutdownBlockReasonCreate failed");
    }
}

/// What `WM_ENDSESSION` reports about the request made with `WM_QUERYENDSESSION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    Ending,
    Cancelled,
}

/// `WM_ENDSESSION`. Windows may end the process any time after this returns.
fn on_end_session(hwnd: HWND, outcome: SessionEnd) {
    match outcome {
        SessionEnd::Ending => {
            tracing::info!("session ending: finishing the recording and stopping");
            shutdown_engine();
            quit();
        }
        SessionEnd::Cancelled => tracing::info!("session end was cancelled"),
    }
    // SAFETY: `hwnd` is our own live window; destroying a reason that was never set is harmless.
    let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
}

// SAFETY: only ever called by Windows as the window procedure of the class registered in
// `create_window`, on the thread that created the window, with that window's handle and the
// message's own parameters.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_DESTROY => {
            // Destroyed from outside: leave the loop.
            quit();
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            on_query_end_session(hwnd);
            LRESULT(1)
        }
        WM_ENDSESSION => {
            let outcome = if wparam.0 == 0 {
                SessionEnd::Cancelled
            } else {
                SessionEnd::Ending
            };
            on_end_session(hwnd, outcome);
            LRESULT(0)
        }
        WM_INPUT => {
            if let Some(key) = hotkeys::read_raw_key(lparam) {
                deliver(hwnd, Event::RawKey(key));
            }
            // SAFETY: the arguments are the ones Windows passed in; DefWindowProc must still
            // run for WM_INPUT so that the system can release the input data.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => match Event::from_message(msg, wparam, lparam) {
            Some(event) => {
                deliver(hwnd, event);
                LRESULT(0)
            }
            // SAFETY: default processing with the arguments Windows passed in.
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        },
    }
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
        // `TaskbarCreated`, `WM_DISPLAYCHANGE` and the session-end messages, and raw input with
        // RIDEV_INPUTSINK needs a target window.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            ipc::BACKGROUND_CLASS,
            w!("RadREC"),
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

/// Runs the background process until it is asked to quit. The caller holds the single-instance
/// mutex. An error means it could not start.
pub fn run(exe: PathBuf) -> anyhow::Result<()> {
    tracing::info!(exe = %exe.display(), version = env!("CARGO_PKG_VERSION"), "background start");

    let config_path = paths::config_file()?;
    let default_output = paths::default_output_folder()?;
    let defaults = Config::with_defaults(default_output.clone());
    // No settings file yet: the first start after installing. The welcome window asks what the
    // user wants and writes the file; until then autostart is left alone.
    let first_start = matches!(config_path.try_exists(), Ok(false));
    let outcome = config::load(&config_path, &defaults);
    tracing::info!(path = %config_path.display(), first_start, config = ?outcome.config, "config loaded");

    COMMAND_MSG.store(ipc::command_message(), Ordering::Relaxed);
    // SAFETY: RegisterWindowMessageW only reads the static NUL-terminated string it is given.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.store(taskbar_created, Ordering::Relaxed);
    let hwnd = create_window()?;
    let tray = Tray::new(hwnd, WM_APP_TRAY)?;

    let hwnd_value = hwnd.0 as isize;
    let (sink, events) = EventSink::new(move || {
        let target = HWND(hwnd_value as *mut core::ffi::c_void);
        // SAFETY: PostMessageW is thread-safe; the window outlives the engine (it is shut down
        // before the window is destroyed), and a stale handle would only make the post fail.
        let _ = unsafe { PostMessageW(Some(target), WM_APP_ENGINE, WPARAM(0), LPARAM(0)) };
    });
    let engine =
        engine::start(EngineSettings::from(&outcome.config), sink).context("starting engine")?;
    ENGINE.with(|cell| *cell.borrow_mut() = Some(engine));

    tray.add();
    let mut app = App {
        hwnd,
        exe,
        config_path,
        default_output,
        config: outcome.config,
        tray,
        hotkeys: Hotkeys::new(hwnd),
        events,
        status: Status {
            engine: EngineState::initial(),
            replay_seconds: 0,
            last_error: None,
            hotkey_problems: Vec::new(),
            picture: status::PictureHistory::default(),
        },
        settings_child: None,
        recording_since: None,
    };
    if first_start {
        app.apply_config(ApplyWhen::FirstStart);
        app.open_window(SettingsWindow::Welcome);
    } else {
        app.apply_config(ApplyWhen::Startup);
    }
    if let Some(first) = outcome.issues.first() {
        let backup = outcome
            .backup
            .as_ref()
            .map(|b| format!(" Backup: {}", b.display()))
            .unwrap_or_default();
        let text = format!(
            "The settings file had problems; some settings were reset to their defaults. {first}{backup}"
        );
        app.tray.notify("Settings file", &text);
    }
    APP.with(|queue| {
        if queue.install(app).is_err() {
            tracing::error!("application state could not be installed");
        }
        // Anything that arrived while starting up.
        queue.drain(App::handle, |deferred| after_handler(hwnd, deferred));
    });

    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a live local the call fills; this is the thread that owns the
        // window, and no filter is applied.
        let r = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break;
        }
        // SAFETY: `msg` was just filled by GetMessageW on this thread.
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    let mut app = APP.with(Queue::take);
    // First, so that the settings window closes while the engine finishes its files.
    if let Some(app) = app.as_mut() {
        app.close_settings();
    }
    shutdown_engine();
    // Removes the tray icon and unregisters the hotkeys.
    drop(app);
    // SAFETY: our own window, destroyed once after everything using it is gone.
    let _ = unsafe { DestroyWindow(hwnd) };
    tracing::info!("background exit");
    Ok(())
}

/// For `--quit`: asks a running background process to exit.
pub fn request_quit() -> anyhow::Result<()> {
    match ipc::send(Command::Quit)? {
        ipc::Delivery::Sent => tracing::info!("quit requested"),
        ipc::Delivery::NoBackground => tracing::info!("no background process to quit"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_become_events() {
        COMMAND_MSG.store(0xC123, Ordering::Relaxed);
        TASKBAR_CREATED_MSG.store(0xC456, Ordering::Relaxed);
        let event = |msg, w, l| Event::from_message(msg, WPARAM(w), LPARAM(l));
        assert_eq!(event(WM_HOTKEY, 2, 0), Some(Event::Hotkey(2)));
        assert_eq!(event(WM_APP_ENGINE, 0, 0), Some(Event::Engine));
        assert_eq!(
            event(WM_APP_TRAY, 7, 9),
            Some(Event::Tray {
                wparam: 7,
                lparam: 9
            })
        );
        assert_eq!(event(0xC123, 3, 0), Some(Event::Command(3)));
        assert_eq!(event(0xC456, 0, 0), Some(Event::TaskbarCreated));
        assert_eq!(event(WM_DISPLAYCHANGE, 32, 0), Some(Event::DisplayChanged));
        // Somebody else's timer and unrelated messages go to DefWindowProc.
        assert_eq!(event(WM_TIMER, 1, 0), None);
        assert_eq!(event(0, 0, 0), None);
        assert_eq!(event(0xC999, 0, 0), None);
    }

    #[test]
    fn shutting_the_engine_down_twice_is_harmless() {
        // No engine on this thread: both calls do nothing.
        shutdown_engine();
        with_engine(|_| unreachable!("there is no engine"));
        shutdown_engine();
        assert!(!engine_present());
    }
}
