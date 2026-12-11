//! Which game capture runs, and when it is audible.

use std::time::Instant;

use super::super::helpers::f64_to_i64;
use super::super::slot::Placement;
use super::super::{
    AudioSource, Command, FADE_FRAMES, FADE_IN_MARGIN_FRAMES, Fallback, GAME_LINGER,
    GAME_PREPARE_TIMEOUT, GAME_START_PACKETS, GAME_START_PHASE_TICKS, GAME_START_SLACK_TICKS,
    GAME_START_TIMEOUT, RATE, SystemCapture,
};
use super::{Engine, GameState};
use crate::loopback::{CaptureTarget, LoopbackCapture, LoopbackMode};
use crate::sys::{ProcessWatch, qpc_now_ticks};

impl Engine {
    pub(super) fn on_command(&mut self, cmd: Command) {
        let Command::Source { source, watch } = cmd;
        if source != self.requested {
            self.stats.source_switches += 1;
        }
        self.requested = source;
        self.failed_pid = None;
        match source {
            AudioSource::System => {
                self.fallback = None;
                self.request_watch = None;
            }
            AudioSource::Game { pid } => {
                // A capture of this id whose process is still alive is a
                // capture of the requested process (an id is not reused
                // while a handle to its process is open); keep it.
                let same = match self.game_state {
                    GameState::Starting(p) | GameState::Running(p) | GameState::Leaving(p) => {
                        p == pid && self.game_alive()
                    }
                    GameState::Off => false,
                };
                self.request_watch = if same { None } else { watch };
            }
        }
    }

    fn game_alive(&self) -> bool {
        self.game.capture.is_some() && self.game_watch.as_ref().is_some_and(|w| !w.has_exited())
    }

    pub(super) fn pump_game(&mut self) {
        let pid = match self.game_state {
            GameState::Starting(p) | GameState::Running(p) | GameState::Leaving(p) => p,
            GameState::Off => return,
        };
        let grid = (self.system_capture == SystemCapture::DefaultEndpoint)
            .then_some(self.system.track.grid);
        if let Err(e) = self.game.pump(self.epoch, grid.as_ref()) {
            tracing::warn!(pid, "game capture failed: {e}");
            self.game.uninstall();
            self.fall_back(Fallback::GameCaptureLost { pid });
            return;
        }
        self.stats.game_offset_ms =
            self.game.track.placer.anchor_offset() / f64::from(RATE) * 1000.0;
        if matches!(
            self.game_state,
            GameState::Running(_) | GameState::Starting(_)
        ) && self
            .game_watch
            .as_ref()
            .is_none_or(ProcessWatch::has_exited)
        {
            tracing::info!(pid, "game process exited; falling back to system audio");
            self.fall_back(Fallback::GameExited { pid });
        }
    }

    /// Fades back to system audio, ending where the game's data ends.
    fn fall_back(&mut self, reason: Fallback) {
        let pid = match reason {
            Fallback::GameCaptureFailed { pid }
            | Fallback::GameCaptureLost { pid }
            | Fallback::GameExited { pid } => pid,
        };
        self.fallback = Some(reason);
        self.failed_pid = Some(pid);
        match self.game_state {
            GameState::Running(p) => {
                let data_end = self.game.track.aligner.write_pos().unwrap_or(self.out_pos);
                let now = f64_to_i64(self.now_frames());
                let at = (data_end.min(now) - FADE_FRAMES).max(self.out_pos);
                self.mixer.fade_game(at, 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            GameState::Starting(_) => self.retire_game(),
            GameState::Leaving(_) | GameState::Off => {}
        }
    }

    fn fade_pos_now(&self) -> i64 {
        f64_to_i64(self.now_frames()).max(self.out_pos)
    }

    pub(super) fn reconcile(&mut self) {
        // Retire a faded-out game capture once the fade has been mixed.
        if let GameState::Leaving(_) = self.game_state
            && self.mixer.game_envelope().holds_from(self.out_pos, 0.0)
        {
            self.retire_game();
        }
        // Fade a new capture in once its audio is flowing.
        if let GameState::Starting(p) = self.game_state
            && self.requested == (AudioSource::Game { pid: p })
        {
            if self.game_prepared.is_some() {
                // Not started yet; `launch_game` has its own time limit.
            } else if self.game.track.aligner.write_pos().is_some()
                && self.game.track.placed >= GAME_START_PACKETS
            {
                let at = self.fade_pos_now() + FADE_IN_MARGIN_FRAMES;
                self.mixer.fade_game(at, 1.0, FADE_FRAMES);
                self.game_state = GameState::Running(p);
            } else if self.game_started.elapsed() >= GAME_START_TIMEOUT {
                tracing::warn!(pid = p, "game capture delivers nothing; giving up on it");
                self.fall_back(Fallback::GameCaptureFailed { pid: p });
            }
        }
        match (self.requested, self.game_state) {
            (AudioSource::Game { pid }, GameState::Starting(p)) if p == pid => {
                self.starting_unwanted = None;
            }
            (AudioSource::System, GameState::Starting(_)) => {
                let since = *self.starting_unwanted.get_or_insert_with(Instant::now);
                if since.elapsed() >= GAME_LINGER {
                    self.retire_game();
                }
            }
            (AudioSource::Game { pid }, GameState::Starting(p)) if p != pid => self.retire_game(),
            (AudioSource::System, GameState::Running(p)) => {
                self.mixer.fade_game(self.fade_pos_now(), 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            (AudioSource::Game { pid }, GameState::Running(p)) if p != pid => {
                self.mixer.fade_game(self.fade_pos_now(), 0.0, FADE_FRAMES);
                self.game_state = GameState::Leaving(p);
            }
            (AudioSource::Game { pid }, GameState::Leaving(p))
                if p == pid
                    && self.failed_pid != Some(pid)
                    && self.request_watch.is_none()
                    && self.game_alive() =>
            {
                self.mixer.fade_game(self.fade_pos_now(), 1.0, FADE_FRAMES);
                self.game_state = GameState::Running(p);
                self.fallback = None;
            }
            (AudioSource::Game { pid }, GameState::Off) if self.failed_pid != Some(pid) => {
                self.start_game(pid);
            }
            _ => {}
        }
    }

    /// Drops the game capture (it must be silent in the mix by now).
    fn retire_game(&mut self) {
        self.game.uninstall();
        self.game_prepared = None;
        // The next game capture is another stream; it starts wherever its
        // own anchor puts it.
        self.game
            .track
            .aligner
            .end_segment(&mut self.game.track.ring);
        self.game.track.ring.clear();
        self.starting_unwanted = None;
        self.game_watch = None;
        self.game_state = GameState::Off;
    }

    fn start_game(&mut self, pid: u32) {
        // The process was opened when the capture was requested. Process
        // loopback itself starts happily for an id that names no process
        // and then delivers silence for ever, so the open handle is what
        // tells a capture of the game from a capture of nothing.
        let watch = match self.request_watch.take() {
            Some(w) if w.pid() == pid => w,
            _ => {
                tracing::warn!(
                    pid,
                    "game process could not be opened; staying on system audio"
                );
                self.fallback = Some(Fallback::GameCaptureFailed { pid });
                self.failed_pid = Some(pid);
                return;
            }
        };
        if watch.has_exited() {
            tracing::info!(pid, "game process has already exited");
            self.fallback = Some(Fallback::GameExited { pid });
            self.failed_pid = Some(pid);
            return;
        }
        // Set up now, started by `launch_game` at the right moment.
        match LoopbackCapture::prepare(CaptureTarget::Process {
            pid,
            mode: LoopbackMode::IncludeTree,
        }) {
            Ok(c) => {
                let now = Instant::now();
                self.game_prepared = Some((c, now));
                self.game_watch = Some(watch);
                self.game_started = now;
                self.game_state = GameState::Starting(pid);
                self.fallback = None;
            }
            Err(e) => {
                tracing::warn!(pid, "game capture failed to start: {e}");
                self.fallback = Some(Fallback::GameCaptureFailed { pid });
                self.failed_pid = Some(pid);
            }
        }
    }

    /// Starts the prepared game capture, at a fixed moment after the
    /// engine produced an endpoint packet: where a process capture's audio
    /// sits relative to its timestamps depends on that moment.
    pub(super) fn launch_game(&mut self) {
        let Some((_, since)) = self.game_prepared.as_ref() else {
            return;
        };
        let GameState::Starting(pid) = self.game_state else {
            self.game_prepared = None;
            return;
        };
        let endpoint_runs =
            self.system_capture == SystemCapture::DefaultEndpoint && self.system.capture.is_some();
        if endpoint_runs && since.elapsed() < GAME_PREPARE_TIMEOUT {
            let Some(read) = self.system.take_fresh_read() else {
                return;
            };
            let at = read + GAME_START_PHASE_TICKS;
            if qpc_now_ticks() > at + GAME_START_SLACK_TICKS {
                return;
            }
            // At most 2.5 ms, once per capture; a sleep is too coarse.
            while qpc_now_ticks() < at {
                std::hint::spin_loop();
            }
        }
        let Some((prepared, _)) = self.game_prepared.take() else {
            return;
        };
        match prepared.start() {
            Ok(c) => {
                self.game.install(c, Placement::Counted);
                self.game_started = Instant::now();
                tracing::info!(pid, "game capture started");
            }
            Err(e) => {
                tracing::warn!(pid, "game capture failed to start: {e}");
                self.fall_back(Fallback::GameCaptureFailed { pid });
            }
        }
    }
}
