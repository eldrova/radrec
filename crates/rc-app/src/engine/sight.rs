//! Whether the recorded picture shows the game.
//!
//! Some full-screen games are put on the screen by the display hardware directly, without
//! passing through the desktop compositor (measured with OpenGL games on this machine's AMD
//! driver: a borderless window exactly the size of the monitor, shown in front of everything,
//! is flipped straight to the screen). Windows.Graphics.Capture records what the compositor
//! composes, so it then keeps receiving the last picture composed before the game took over:
//! recordings show a frozen image while the sound goes on. No capture this application may use
//! (no hooks into games) sees such a game, so the engine notices it and the shell tells the
//! user what to change (run the game in a window).
//!
//! # The signal
//!
//! A window that presents over the whole captured monitor makes the compositor deliver a
//! frame whose changed area covers most of the picture for every frame it presents, even
//! when its picture stands still: [`rc_capture::Stats::whole_updates`]. The cursor, a clock
//! or a tooltip only change small parts. So the game is **hidden from capture** when, for
//! [`ENTER_AFTER`]:
//!
//! * its own window is the top window at the centre of the captured monitor, not minimised,
//!   and covers the whole monitor,
//! * the capture received (almost) no whole-picture update, and
//! * the game's process kept the GPU's 3D engine busy: it is rendering, not paused.
//!
//! The picture is **seen** again after [`LEAVE_AFTER`] of whole-picture updates, or as soon
//! as the game is no longer in front (minimised, behind another window, ended).
//!
//! # Cost
//!
//! Nothing while no game is detected: the capture does not look at changed areas and this
//! module only compares a process id. While a game is detected the video thread reads one
//! short list of changed rectangles per captured frame, and once a second this module reads
//! two counters and walks the top-level windows down to the one at the monitor's centre.
//! The GPU counters are only read while the picture looks stuck. Nothing touches the game's
//! process.

#![expect(unsafe_code, reason = "window, monitor and performance counter FFI")]

use std::time::{Duration, Instant};

use rc_capture::UpdateWatch;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_HWNDNEXT, GWL_EXSTYLE, GetTopWindow, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_TRANSPARENT,
};
use windows::core::{HSTRING, PCWSTR};

use super::Picture;

/// How often the measurements are taken while a game is detected.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long the picture must look stuck before the game counts as hidden.
pub const ENTER_AFTER: Duration = Duration::from_secs(3);
/// How long whole-picture updates must come before the game counts as seen again.
pub const LEAVE_AFTER: Duration = Duration::from_secs(2);
/// At most this many whole-picture updates a second count as "stuck". A presenting game
/// causes one per frame it presents (60 a second at the capture's rate); a hidden one none,
/// apart from a rare recomposition of the whole desktop.
const STUCK_RATE: f64 = 1.0;
/// At least this many a second count as "seen".
const SEEN_RATE: f64 = 5.0;
/// Use of the 3D engine by the game's process, in percent, above which it is rendering.
/// A process that does not render is at 0. Rendering costs little in a simple game: Icy Tower
/// measured 3 to 4 %, the test window that clears the screen and draws one bar (144 frames a
/// second at 2560x1440) 0.49 %, so the bar is set ten times below that.
const GPU_BUSY: f64 = 0.05;
/// Longest gap between two GPU counter collections that still gives a usable rate.
const GPU_MAX_GAP: Duration = Duration::from_millis(2500);
/// Upper bound on the windows looked at above the game.
const MAX_WINDOWS: u32 = 4096;

/// One set of measurements.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    /// The game's window is the top window at the monitor's centre and covers the monitor.
    pub in_front: bool,
    /// Whole-picture updates per second since the previous look.
    pub whole_per_s: f64,
    /// The game process's use of the 3D engine in percent; `None` when not measured.
    pub gpu: Option<f64>,
}

/// The decision, kept apart from the measurements so it can be tested.
#[derive(Debug, Default)]
pub struct Judge {
    picture: Picture,
    /// Since when the looks have pointed towards the other state.
    since: Option<Duration>,
}

impl Judge {
    pub fn picture(&self) -> Picture {
        self.picture
    }

    /// Takes one look made at `at` (any monotonic time) and returns the picture state.
    pub fn step(&mut self, look: Look, at: Duration) -> Picture {
        match self.picture {
            Picture::Seen => {
                let stuck = look.in_front && look.whole_per_s < STUCK_RATE;
                match look.gpu {
                    _ if !stuck => self.since = None,
                    // In front and stuck, but not rendering: a paused game, not a hidden one.
                    Some(gpu) if gpu < GPU_BUSY => self.since = None,
                    gpu => {
                        let since = *self.since.get_or_insert(at);
                        if gpu.is_some() && at.saturating_sub(since) >= ENTER_AFTER {
                            self.picture = Picture::GameHidden;
                            self.since = None;
                        }
                    }
                }
            }
            Picture::GameHidden => {
                if !look.in_front {
                    self.picture = Picture::Seen;
                    self.since = None;
                } else if look.whole_per_s >= SEEN_RATE {
                    let since = *self.since.get_or_insert(at);
                    if at.saturating_sub(since) >= LEAVE_AFTER {
                        self.picture = Picture::Seen;
                        self.since = None;
                    }
                } else {
                    self.since = None;
                }
            }
        }
        self.picture
    }
}

/// The capture counters a look compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    slots: u64,
    whole: u64,
}

/// The GPU counters of the watched game.
#[derive(Debug)]
enum Meter {
    /// Not open: not needed right now.
    Closed,
    Open(GpuMeter),
    /// Opening failed for this game; not tried again until another game is watched (a retry
    /// every second would only repeat the failure and its warning).
    Unavailable,
}

/// Watches whether the detected game's picture reaches the capture.
#[derive(Debug)]
pub struct Sight {
    started: Instant,
    judge: Judge,
    /// The game being watched.
    pid: Option<u32>,
    gpu: Meter,
    last: Option<Counts>,
    next_look: Instant,
}

impl Default for Sight {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            judge: Judge::default(),
            pid: None,
            gpu: Meter::Closed,
            last: None,
            next_look: now,
        }
    }
}

impl Sight {
    /// What the capture must do for this module: count whole-picture updates while a game is
    /// detected, nothing otherwise.
    pub fn watch(&self) -> UpdateWatch {
        if self.pid.is_some() {
            UpdateWatch::On
        } else {
            UpdateWatch::Off
        }
    }

    /// Called on every controller tick with the detected game (`pid` and name) and a way to
    /// read the capture's counters (`None` while the video stage is not up). Returns the
    /// picture state.
    pub fn tick(
        &mut self,
        game: Option<(u32, &str)>,
        capture: impl FnOnce() -> Option<rc_capture::Stats>,
        now: Instant,
    ) -> Picture {
        let pid = game.map(|(pid, _)| pid);
        if pid != self.pid {
            if self.judge.picture() == Picture::GameHidden {
                tracing::info!("the game the warning was about is gone; warning cleared");
            }
            self.judge = Judge::default();
            self.gpu = Meter::Closed;
            self.last = None;
            self.pid = pid;
            // The capture starts counting with the next frame; give it a moment.
            self.next_look = now + LOOK_EVERY;
        }
        let Some((pid, name)) = game else {
            return Picture::Seen;
        };
        if now < self.next_look {
            return self.judge.picture();
        }
        self.next_look = now + LOOK_EVERY;
        let Some(stats) = capture() else {
            self.last = None;
            return self.judge.picture();
        };
        let counts = Counts {
            slots: stats.slots,
            whole: stats.whole_updates,
        };
        let Some(prev) = self.last else {
            self.last = Some(counts);
            return self.judge.picture();
        };
        if counts.slots < prev.slots || counts.whole < prev.whole {
            // A new video thread started counting from zero.
            self.last = Some(counts);
            return self.judge.picture();
        }
        if counts.slots == prev.slots {
            // The counters are published once a second; nothing new yet.
            return self.judge.picture();
        }
        self.last = Some(counts);
        let whole_per_s = per_second(counts.whole - prev.whole, counts.slots - prev.slots);
        let walk = Instant::now();
        let front = front_window(pid);
        let walk_us = walk.elapsed().as_micros();
        let in_front = front == Front::Game;
        let gpu = if in_front && whole_per_s < STUCK_RATE && self.judge.picture() == Picture::Seen {
            self.gpu_use(pid)
        } else {
            None
        };
        let look = Look {
            in_front,
            whole_per_s,
            gpu,
        };
        let before = self.judge.picture();
        let after = self.judge.step(look, now.duration_since(self.started));
        if after != before {
            match after {
                Picture::GameHidden => tracing::warn!(
                    game = %name,
                    pid,
                    whole_updates_per_s = whole_per_s,
                    gpu_3d_percent = gpu.unwrap_or_default(),
                    stuck_for_s = ENTER_AFTER.as_secs(),
                    "the game is in front of the recorded monitor and rendering, but the screen \
                     capture receives none of its frames: recordings show a frozen picture \
                     (the game is shown without passing through the desktop compositor)"
                ),
                Picture::Seen if in_front => tracing::warn!(
                    game = %name,
                    pid,
                    whole_updates_per_s = whole_per_s,
                    "the screen capture receives the game's picture again"
                ),
                Picture::Seen => tracing::warn!(
                    game = %name,
                    pid,
                    front = ?front,
                    "the game is no longer in front of the recorded monitor; the warning is cleared"
                ),
            }
        } else {
            tracing::debug!(?look, ?front, walk_us, "sight");
        }
        if self.judge.picture() == Picture::Seen && !in_front && matches!(self.gpu, Meter::Open(_))
        {
            // The counters are not needed until the game is in front again.
            self.gpu = Meter::Closed;
        }
        after
    }

    /// The game process's 3D engine use since the previous call, or `None` when this call only
    /// started the measurement (or the counters are unavailable).
    fn gpu_use(&mut self, pid: u32) -> Option<f64> {
        if matches!(self.gpu, Meter::Closed) {
            self.gpu = GpuMeter::open(pid).map_or(Meter::Unavailable, Meter::Open);
        }
        let Meter::Open(meter) = &mut self.gpu else {
            return None;
        };
        let started = Instant::now();
        let use_percent = meter.sample();
        tracing::debug!(
            cost_us = started.elapsed().as_micros(),
            ?use_percent,
            "gpu counters"
        );
        use_percent
    }
}

/// `count` events over `slots` slots of 1/60 s, per second.
fn per_second(count: u64, slots: u64) -> f64 {
    let count = f64::from(u32::try_from(count).unwrap_or(u32::MAX));
    let slots = f64::from(u32::try_from(slots).unwrap_or(u32::MAX).max(1));
    count * 60.0 / slots
}

// ----- the window in front ----------------------------------------------------------------------

/// What is at the centre of the captured monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Front {
    /// The game's window, covering the whole monitor.
    Game,
    /// The game's window, minimised or not covering the monitor.
    GameNotCovering,
    /// Another window (or none could be found).
    Other,
}

/// Walks the top-level windows from the top of the z-order to the first one that is visible,
/// not cloaked, not click-through, and contains the centre of the captured monitor.
fn front_window(pid: u32) -> Front {
    let Some(monitor) = monitor_rect() else {
        return Front::Other;
    };
    let centre_x = monitor.left + (monitor.right - monitor.left) / 2;
    let centre_y = monitor.top + (monitor.bottom - monitor.top) / 2;
    // SAFETY: no pointers; the result is a window handle or an error.
    let mut next = unsafe { GetTopWindow(None) }.ok();
    let mut seen = 0;
    while let Some(window) = next {
        seen += 1;
        if seen > MAX_WINDOWS {
            break;
        }
        if let Some(rect) = shown_rect(window)
            && rect.left <= centre_x
            && centre_x < rect.right
            && rect.top <= centre_y
            && centre_y < rect.bottom
        {
            let mut owner = 0_u32;
            // SAFETY: `owner` is a valid out pointer; a dead handle only makes the call fail.
            unsafe { GetWindowThreadProcessId(window, Some(&raw mut owner)) };
            if owner != pid {
                return Front::Other;
            }
            // SAFETY: plain query on a window handle.
            let minimised = unsafe { IsIconic(window) }.as_bool();
            let covers = rect.left <= monitor.left
                && rect.top <= monitor.top
                && rect.right >= monitor.right
                && rect.bottom >= monitor.bottom;
            return if covers && !minimised {
                Front::Game
            } else {
                Front::GameNotCovering
            };
        }
        // SAFETY: walking the z-order with handles Windows returned; a window that closed
        // meanwhile only ends the walk early.
        next = unsafe { GetWindow(window, GW_HWNDNEXT) }.ok();
    }
    Front::Other
}

/// The window's rectangle if it can be seen at all: visible, not cloaked (another virtual
/// desktop, a suspended app) and not click-through (overlays drawn over games are).
fn shown_rect(window: HWND) -> Option<RECT> {
    // SAFETY: plain queries on a window handle; a dead handle only makes them fail.
    unsafe {
        if !IsWindowVisible(window).as_bool() {
            return None;
        }
        let ex_style = u32::from_ne_bytes(GetWindowLongW(window, GWL_EXSTYLE).to_ne_bytes());
        if ex_style & WS_EX_TRANSPARENT.0 != 0 {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(window, &raw mut rect).ok()?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        let mut cloaked = 0_u32;
        let size = u32::try_from(size_of::<u32>()).unwrap_or(4);
        if DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size).is_ok()
            && cloaked != 0
        {
            return None;
        }
        Some(rect)
    }
}

/// The captured monitor's rectangle in desktop coordinates (physical pixels: the process is
/// per-monitor DPI aware, as are the window rectangles compared with it).
fn monitor_rect() -> Option<RECT> {
    let monitor = rc_capture::captured_monitor();
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or(0),
        ..MONITORINFO::default()
    };
    // SAFETY: `info` is a valid MONITORINFO with its size set; a stale handle only makes the
    // call fail.
    unsafe { GetMonitorInfoW(monitor, &raw mut info) }
        .as_bool()
        .then_some(info.rcMonitor)
}

// ----- GPU use ------------------------------------------------------------------------------------

/// The `GPU Engine` performance counters of one process's 3D engines. Instance names look
/// like `pid_10476_luid_0x00000000_0x0000D1DE_phys_0_eng_0_engtype_3D`; the wildcard is
/// expanded on every collection. Utilisation is a rate, so the first collection (and one after
/// a long pause) only sets the baseline.
#[derive(Debug)]
struct GpuMeter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    last_collect: Option<Instant>,
    /// Reused item buffer; `u64` keeps it 8-byte aligned.
    buffer: Vec<u64>,
}

impl GpuMeter {
    fn open(pid: u32) -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: a null data source means the live system; `query` is a valid out pointer.
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query) };
        if status != 0 {
            tracing::warn!(
                status,
                "PdhOpenQueryW failed; the game's GPU use is unknown"
            );
            return None;
        }
        // Owns the query from here on, so it is closed on every path.
        let mut meter = Self {
            query,
            counter: PDH_HCOUNTER::default(),
            last_collect: None,
            buffer: Vec::new(),
        };
        let path = HSTRING::from(format!(
            "\\GPU Engine(pid_{pid}_*engtype_3D)\\Utilization Percentage"
        ));
        let counter = &raw mut meter.counter;
        // SAFETY: `meter.query` is open, `path` is NUL-terminated and `counter` points at a
        // field of `meter`, which outlives the call.
        let status = unsafe { PdhAddEnglishCounterW(meter.query, &path, 0, counter) };
        if status != 0 {
            tracing::warn!(
                status,
                "PdhAddEnglishCounterW failed; the game's GPU use is unknown"
            );
            return None;
        }
        Some(meter)
    }

    /// Sum of the process's 3D engine use in percent since the previous call.
    fn sample(&mut self) -> Option<f64> {
        // SAFETY: `self.query` is an open query owned by this meter.
        let status = unsafe { PdhCollectQueryData(self.query) };
        let fresh = self
            .last_collect
            .is_some_and(|at| at.elapsed() <= GPU_MAX_GAP);
        self.last_collect = Some(Instant::now());
        if status != 0 || !fresh {
            return None;
        }
        let mut bytes = 0_u32;
        let mut count = 0_u32;
        // SAFETY: a null item buffer with zero size asks PDH for the size.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                None,
            )
        };
        if status != PDH_MORE_DATA {
            // No instance (the process has not used the GPU): nothing is rendering.
            return Some(0.0);
        }
        let words = usize::try_from(bytes).ok()?.div_ceil(8);
        if self.buffer.len() < words {
            self.buffer.resize(words, 0);
        }
        let items = self
            .buffer
            .as_mut_ptr()
            .cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        // SAFETY: `items` points at `bytes` writable bytes, aligned for the item type.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                Some(items),
            )
        };
        if status != 0 {
            return None;
        }
        let count = usize::try_from(count).ok()?;
        // SAFETY: on success PDH wrote `count` initialised items at the start of the buffer
        // (their strings follow them in it), and the buffer is not touched while the slice
        // lives.
        let items = unsafe { std::slice::from_raw_parts(items, count) };
        let mut total = 0.0;
        for item in items {
            let status = item.FmtValue.CStatus;
            if status == PDH_CSTATUS_VALID_DATA || status == PDH_CSTATUS_NEW_DATA {
                // SAFETY: PDH_FMT_DOUBLE was asked for, so the double is the member written.
                total += unsafe { item.FmtValue.Anonymous.doubleValue };
            }
        }
        Some(total.min(100.0))
    }
}

impl Drop for GpuMeter {
    fn drop(&mut self) {
        // SAFETY: the query was opened by PdhOpenQueryW and is closed once, with its counter.
        let _ = unsafe { PdhCloseQuery(self.query) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "a test shorthand for building a `Look`"
    )]
    fn look(in_front: bool, whole_per_s: f64, gpu: Option<f64>) -> Look {
        Look {
            in_front,
            whole_per_s,
            gpu,
        }
    }

    /// Feeds one look a second, starting at second 1, and returns the states.
    fn run(looks: &[Look]) -> Vec<Picture> {
        let mut judge = Judge::default();
        (1_u32..)
            .zip(looks)
            .map(|(second, look)| judge.step(*look, S * second))
            .collect()
    }

    const BLIND: Look = Look {
        in_front: true,
        whole_per_s: 0.0,
        gpu: Some(12.0),
    };

    #[test]
    fn a_hidden_rendering_game_is_reported_after_a_few_seconds() {
        let states = run(&[look(true, 0.0, None), BLIND, BLIND, BLIND, BLIND]);
        assert_eq!(&states[..3], &[Picture::Seen; 3]);
        assert_eq!(states[3], Picture::GameHidden, "{states:?}");
    }

    #[test]
    fn a_presenting_game_is_never_reported_even_with_a_still_picture() {
        let states = run(&[look(true, 60.0, None); 20]);
        assert!(states.iter().all(|s| *s == Picture::Seen));
        let states = run(&[look(true, 30.0, Some(40.0)); 20]);
        assert!(states.iter().all(|s| *s == Picture::Seen));
    }

    #[test]
    fn a_still_desktop_or_a_game_in_the_background_is_never_reported() {
        // Nothing moves and the game renders, but it is not in front (minimised, behind
        // another window).
        let states = run(&[look(false, 0.0, None); 20]);
        assert!(states.iter().all(|s| *s == Picture::Seen));
    }

    #[test]
    fn a_paused_game_is_not_reported() {
        let states = run(&[look(true, 0.0, Some(0.0)); 20]);
        assert!(states.iter().all(|s| *s == Picture::Seen));
    }

    #[test]
    fn a_short_stall_is_not_reported() {
        // Two stuck seconds, then the game presents again (a loading hitch).
        let mut looks = vec![BLIND, BLIND, look(true, 50.0, None)];
        looks.extend([BLIND, BLIND, look(true, 50.0, None)]);
        let states = run(&looks);
        assert!(states.iter().all(|s| *s == Picture::Seen), "{states:?}");
    }

    #[test]
    fn unknown_gpu_use_never_reports() {
        let states = run(&[look(true, 0.0, None); 20]);
        assert!(states.iter().all(|s| *s == Picture::Seen));
    }

    #[test]
    fn the_warning_clears_when_the_picture_comes_back_or_the_game_leaves_the_front() {
        let mut judge = Judge::default();
        for second in 1..=5 {
            judge.step(BLIND, S * second);
        }
        assert_eq!(judge.picture(), Picture::GameHidden);
        // One whole-desktop recomposition does not clear it; steady updates do.
        assert_eq!(
            judge.step(look(true, 8.0, None), S * 6),
            Picture::GameHidden
        );
        assert_eq!(judge.step(BLIND, S * 7), Picture::GameHidden);
        assert_eq!(
            judge.step(look(true, 60.0, None), S * 8),
            Picture::GameHidden
        );
        assert_eq!(
            judge.step(look(true, 60.0, None), S * 9),
            Picture::GameHidden
        );
        assert_eq!(judge.step(look(true, 60.0, None), S * 10), Picture::Seen);

        let mut judge = Judge::default();
        for second in 1..=5 {
            judge.step(BLIND, S * second);
        }
        assert_eq!(judge.step(look(false, 0.0, None), S * 6), Picture::Seen);
    }

    #[test]
    fn rates() {
        assert!((per_second(60, 60) - 60.0).abs() < 1e-9);
        assert!((per_second(3, 120) - 1.5).abs() < 1e-9);
        assert!(per_second(5, 0) > 0.0);
    }
}
