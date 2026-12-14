//! Editor mode (`--edit [<path>]`): a short-lived window process that trims a clip from the
//! start and the end, or keeps several parts of it joined into one, without re-encoding. It
//! shares nothing with the background recorder: its own process at below-normal priority, its
//! own decoders, no single-instance lock (several editors may be open). The look comes from the
//! settings window's [`theme`].
//!
//! The start of a part is always a key frame (it starts with a decodable frame), so the left
//! grip snaps to key frames; the end can be any frame.
//!
//! [`theme`]: crate::settings::theme

mod audio_out;
mod backend;
mod media;
pub(crate) mod mf;
pub(crate) mod model;
mod parts;
pub(crate) mod save;
#[cfg(feature = "diagnostics")]
mod script;
mod session;
mod thumbs;
mod timeline;
mod view;
pub(crate) mod win;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use eframe::egui;

use crate::config::{self, Config};
use crate::paths;
use crate::settings::theme::{self, Tone};
use audio_out::Sound;
use backend::{MediaIndex, TrimRange, TrimSummary};
use model::TimeStyle;
use parts::{Added, Ended, Started};
use save::{Outcome, Saving};
use session::{Session, Step};
use timeline::Grip;

pub const TITLE: &str = "RadREC Editor";

/// What the editor opens when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    Nothing,
    File(PathBuf),
    /// The newest clip in the output folder's `Clips` tree (nothing if there is none).
    LatestClip,
}

/// Reads what follows `--edit` on the command line.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Open {
    let mut args = args.into_iter().skip_while(|a| a != "--edit").skip(1);
    match args.next() {
        Some(a) if a == "--latest-clip" => Open::LatestClip,
        Some(a) if !a.starts_with("--") => Open::File(PathBuf::from(a)),
        _ => Open::Nothing,
    }
}

/// Sound starts on; `RC_EDITOR_MUTED=1` (only in a `diagnostics` build) starts muted, for tests
/// that must not make noise.
fn initial_sound() -> Sound {
    #[cfg(feature = "diagnostics")]
    if std::env::var_os("RC_EDITOR_MUTED").is_some() {
        return Sound::Muted;
    }
    Sound::On
}

fn window_title(path: Option<&Path>) -> String {
    match path.and_then(Path::file_name) {
        Some(name) => format!("{TITLE} — {}", name.to_string_lossy()),
        None => TITLE.to_owned(),
    }
}

/// Runs the editor window until it is closed.
pub fn run(open: Open) -> anyhow::Result<()> {
    win::lower_priority();
    let output = output_folder();
    let file = match open {
        Open::Nothing => None,
        Open::File(path) => Some(path),
        Open::LatestClip => latest_clip(&output),
    };
    tracing::info!(file = ?file, "editor starting");
    let viewport = egui::ViewportBuilder::default()
        .with_title(window_title(file.as_deref()))
        .with_inner_size([1180.0, 840.0])
        .with_min_inner_size([820.0, 600.0])
        .with_drag_and_drop(true);
    let options = crate::settings::native_options(viewport, "RC_EDITOR_AT");
    eframe::run_native(
        "RadREC.Editor",
        options,
        Box::new(move |cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            // Text here is not for copying, and a press on it is a press on nothing: it
            // selects no part, like one on the picture.
            cc.egui_ctx
                .all_styles_mut(|style| style.interaction.selectable_labels = false);
            let mut app = EditorApp::new(output);
            if let Some(file) = file {
                app.open(&cc.egui_ctx, file);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("editor window failed: {e}"))?;
    tracing::info!("editor closed");
    Ok(())
}

/// The configured output folder (the file picker starts there).
/// The newest clip the editor can open: copies for X are H.264 and are left out.
fn latest_clip(output_folder: &Path) -> Option<PathBuf> {
    win::newest_video_where(&output_folder.join("Clips"), |path| {
        !crate::compress::is_copy_for_x(path)
    })
}

/// What to say about a file whose key frames are further apart than a recording's: a part
/// can start only on them. `None` for a recording (one key frame a second).
fn sparse_keys_text(longest: std::time::Duration) -> Option<String> {
    (longest > std::time::Duration::from_millis(1500)).then(|| {
        format!(
            "This file has a key frame only every {} seconds, like a compressed copy: a part \
             can start only there. The original clip allows every second.",
            longest.as_secs_f32().round()
        )
    })
}

pub(crate) fn output_folder() -> PathBuf {
    let defaults = paths::default_output_folder().unwrap_or_default();
    let folders = config::DefaultFolders {
        output: defaults.clone(),
        screenshots: paths::default_screenshots_folder().unwrap_or_default(),
    };
    match paths::config_file() {
        Ok(file) => {
            config::load(&file, &Config::with_defaults(folders))
                .config
                .output_folder
        }
        Err(_) => defaults,
    }
}

enum Doc {
    Empty,
    Loading {
        path: PathBuf,
        rx: Receiver<Result<MediaIndex, String>>,
    },
    Failed {
        message: String,
    },
    Ready(Box<Session>),
}

enum SaveState {
    Idle,
    Running(Saving),
    Saved { path: PathBuf },
}

struct EditorApp {
    output_folder: PathBuf,
    doc: Doc,
    save: SaveState,
    /// The newest file saved in this window, for Ctrl+O.
    last_saved: Option<PathBuf>,
    /// Status line in the action bar.
    status: Option<(String, Tone)>,
    sound: Sound,
    /// The window was asked to close during a save: close when it has stopped.
    close_after_save: bool,
    title: String,
    #[cfg(feature = "diagnostics")]
    script: Option<script::Script>,
}

impl EditorApp {
    fn new(output_folder: PathBuf) -> Self {
        Self {
            output_folder,
            doc: Doc::Empty,
            save: SaveState::Idle,
            last_saved: None,
            status: None,
            sound: initial_sound(),
            close_after_save: false,
            title: TITLE.to_owned(),
            #[cfg(feature = "diagnostics")]
            script: script::Script::from_env().unwrap_or_else(|e| {
                tracing::error!(error = format!("{e:#}"), "test script not loaded");
                None
            }),
        }
    }

    fn saving(&self) -> bool {
        matches!(self.save, SaveState::Running(_))
    }

    /// Starts reading `path`'s index on a worker thread.
    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.saving() {
            return;
        }
        tracing::info!(file = %path.display(), "opening");
        let (tx, rx) = channel();
        let worker_path = path.clone();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("rc-editor-index".into())
            .spawn(move || {
                let result = backend::read_index(&worker_path).map_err(|e| {
                    tracing::warn!(error = %e, "file cannot be edited");
                    backend::open_error_text(&e)
                });
                if tx.send(result).is_err() {
                    tracing::debug!("index read for a file that is no longer open");
                }
                repaint.request_repaint();
            });
        self.save = SaveState::Idle;
        self.status = None;
        self.doc = match spawned {
            Ok(_) => Doc::Loading { path, rx },
            Err(e) => Doc::Failed {
                message: format!("The file could not be opened: {e}"),
            },
        };
    }

    fn path(&self) -> Option<&Path> {
        match &self.doc {
            Doc::Loading { path, .. } => Some(path),
            Doc::Ready(s) => Some(&s.path),
            Doc::Empty | Doc::Failed { .. } => None,
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Doc::Loading { rx, .. } = &self.doc {
            let read = match rx.try_recv() {
                Ok(read) => Some(read),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("The file could not be read.".to_owned()))
                }
            };
            if let Some(read) = read
                && let Doc::Loading { path, .. } = std::mem::replace(&mut self.doc, Doc::Empty)
            {
                self.doc = match read.and_then(|index| Session::new(ctx, path, &index, self.sound))
                {
                    Ok(session) => {
                        self.status = sparse_keys_text(session.frames.longest_key_distance())
                            .map(|text| (text, Tone::Warn));
                        Doc::Ready(Box::new(session))
                    }
                    Err(message) => Doc::Failed { message },
                };
            }
        }
        if let Doc::Ready(session) = &mut self.doc {
            session.take_pictures(ctx);
            if session.media.is_playing() {
                session.playhead = session.media.position();
            }
            if let Some(error) = session.media.take_error() {
                self.status = Some((format!("The preview stopped: {error}"), Tone::Bad));
            }
        }
        self.poll_save(ctx);
        let title = window_title(self.path());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn poll_save(&mut self, ctx: &egui::Context) {
        let SaveState::Running(saving) = &self.save else {
            return;
        };
        let Some(outcome) = saving.poll() else {
            return;
        };
        let SaveState::Running(Saving { target, .. }) =
            std::mem::replace(&mut self.save, SaveState::Idle)
        else {
            return;
        };
        let name = file_name(&target);
        match outcome {
            Outcome::Saved(summary) => {
                self.status = Some((saved_text(&name, &summary), Tone::Good));
                self.last_saved = Some(target.clone());
                self.save = SaveState::Saved { path: target };
            }
            Outcome::Cancelled => {
                self.status = Some((
                    "Saving was cancelled. Nothing was written.".to_owned(),
                    Tone::Warn,
                ));
                self.save = SaveState::Idle;
            }
            Outcome::Failed(message) => {
                self.status = Some((format!("Could not save {name}. {message}"), Tone::Bad));
                self.save = SaveState::Idle;
            }
        }
        if self.close_after_save {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn start_save(&mut self, ctx: &egui::Context) {
        let Doc::Ready(session) = &self.doc else {
            return;
        };
        if self.saving() {
            return;
        }
        session.media.pause();
        let Some(target) = model::output_path(&session.path, Path::exists) else {
            self.status = Some((
                "There is no free file name for the copy.".to_owned(),
                Tone::Bad,
            ));
            return;
        };
        let ranges = session
            .parts
            .list()
            .iter()
            .map(|part| TrimRange {
                first: part.first,
                last: part.last,
            })
            .collect();
        match Saving::start(&session.path, target, ranges, ctx) {
            Ok(saving) => {
                self.status = None;
                self.save = SaveState::Running(saving);
            }
            Err(e) => self.status = Some((format!("Could not start saving: {e}"), Tone::Bad)),
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let owner = own_window(frame);
        let start = self
            .path()
            .and_then(Path::parent)
            .map_or_else(|| self.output_folder.clone(), Path::to_owned);
        match win::pick_video(owner, &start, "Open a clip to edit") {
            Ok(Some(path)) => self.open(ctx, path),
            Ok(None) => {}
            Err(e) => self.status = Some((format!("The file picker failed: {e}"), Tone::Bad)),
        }
    }

    fn open_latest(&mut self, ctx: &egui::Context) {
        match latest_clip(&self.output_folder) {
            Some(path) => self.open(ctx, path),
            None => self.status = Some(("There are no clips yet.".to_owned(), Tone::Warn)),
        }
    }

    /// Opens the last saved file in the default media player.
    fn play_saved(&mut self) {
        let Some(path) = self.last_saved.as_deref().filter(|p| p.exists()) else {
            self.status = Some(("There is no saved file to play yet.".to_owned(), Tone::Warn));
            return;
        };
        win::open_in_player(path);
    }

    /// Files dropped on the window: the first .mp4 is opened.
    fn take_dropped(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_owned())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        let video = dropped
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")));
        match video {
            Some(path) if !self.saving() => self.open(ctx, path),
            Some(_) => {}
            None => self.status = Some(("Only .mp4 files can be opened.".to_owned(), Tone::Warn)),
        }
    }

    /// Keeps another part from the playhead on (the Add part button and its key).
    fn add_part(&mut self) {
        let Doc::Ready(s) = &mut self.doc else { return };
        self.status = Some(added_text(s.add_part()));
    }

    /// The Start here button and its key.
    fn start_here(&mut self) {
        let Doc::Ready(s) = &mut self.doc else { return };
        self.status = match s.start_at_playhead() {
            Started::Moved => None,
            Started::Added(added) => Some(added_text(added)),
        };
    }

    /// The End here button and its key.
    fn end_here(&mut self) {
        let Doc::Ready(s) = &mut self.doc else { return };
        self.status = match s.end_at_playhead() {
            Ended::Moved => None,
            Ended::NothingBefore => Some((
                "No part starts before this place. Use Start here or Add part first.".to_owned(),
                Tone::Warn,
            )),
        };
    }

    /// Drops the active part (the Remove part button and its key).
    fn remove_part(&mut self) {
        let Doc::Ready(s) = &mut self.doc else { return };
        if s.sel().is_none() {
            self.status = Some((
                "No part is selected. Click the part to remove first.".to_owned(),
                Tone::Warn,
            ));
        } else if s.remove_part() {
            self.status = None;
        }
    }

    /// The keys listed in [`view::SHORTCUTS`].
    fn keyboard(&mut self, ctx: &egui::Context) {
        if let SaveState::Running(saving) = &self.save {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                saving.cancel();
            }
            return;
        }
        let ctrl = |key: egui::Key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key));
        if ctrl(egui::Key::S) {
            self.start_save(ctx);
            return;
        }
        if ctrl(egui::Key::L) {
            self.open_latest(ctx);
            return;
        }
        if ctrl(egui::Key::O) {
            self.play_saved();
            return;
        }
        let pressed = |key: egui::Key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        if pressed(egui::Key::A) {
            self.add_part();
        }
        if pressed(egui::Key::Delete) {
            self.remove_part();
        }
        if pressed(egui::Key::Z) {
            self.start_here();
        }
        if pressed(egui::Key::C) {
            self.end_here();
        }
        let Doc::Ready(s) = &mut self.doc else { return };
        if pressed(egui::Key::Space) {
            s.toggle_play();
        }
        if pressed(egui::Key::R) {
            s.restart();
        }
        if pressed(egui::Key::T) {
            s.seek(s.range().last);
        }
        let focused = ctx.memory(|m| m.focused());
        let grip = [Grip::Start, Grip::End]
            .into_iter()
            .find(|g| focused == Some(g.id()));
        let (left, right, home, end) = (
            pressed(egui::Key::ArrowLeft),
            pressed(egui::Key::ArrowRight),
            pressed(egui::Key::Home),
            pressed(egui::Key::End),
        );
        if !(left || right || home || end) {
            return;
        }
        tracing::debug!(?grip, left, right, home, end, "timeline key");
        let step = if left {
            Step::Back
        } else if right {
            Step::Forward
        } else if home {
            Step::First
        } else {
            Step::Last
        };
        match grip {
            Some(grip) => s.step_grip(grip, step),
            None => {
                let frame = match step {
                    Step::Back => s.playhead.saturating_sub(1),
                    Step::Forward => s.playhead + 1,
                    Step::First => s.range().first,
                    Step::Last => s.range().last,
                };
                s.seek(frame);
            }
        }
    }

    /// A close request during a save cancels the save first, so no half-written file stays.
    fn on_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if let SaveState::Running(saving) = &self.save {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            saving.cancel();
            self.close_after_save = true;
        }
    }
}

/// `Saved x.mp4 (0:24.65, about 42.1 MB)`.
/// What the status line says after a try to add a part.
fn added_text(added: Added) -> (String, Tone) {
    match added {
        Added::Part => (
            "Part added from here. Drag its grips, or set its end with End here (C).".to_owned(),
            Tone::Good,
        ),
        Added::Behind => (
            "Part added in the next free place, because this one is already kept. Drag its \
             grips to where it should be."
                .to_owned(),
            Tone::Good,
        ),
        Added::NoRoom => (
            "No room for a part: everything behind the playhead is kept already. End the part \
             there first (End here or its right grip)."
                .to_owned(),
            Tone::Warn,
        ),
    }
}

fn saved_text(name: &str, summary: &TrimSummary) -> String {
    let style = TimeStyle::for_duration(summary.duration);
    format!(
        "Saved {name} ({}, {})",
        model::format_time(summary.duration, style),
        model::format_size(summary.bytes).replace("about ", "")
    )
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The window's handle, to own the file picker.
pub(crate) fn own_window(frame: &eframe::Frame) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(windows::Win32::Foundation::HWND(
            h.hwnd.get() as *mut core::ffi::c_void
        )),
        _ => None,
    }
}

impl eframe::App for EditorApp {
    #[cfg(feature = "diagnostics")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let Some(script) = &mut self.script else {
            return;
        };
        let status = match &self.doc {
            Doc::Ready(s) => script::Status {
                ready: s.preview.is_some() && s.thumb_textures.iter().all(Option::is_some),
                idle: !s.media.is_playing() && !matches!(self.save, SaveState::Running(_)),
                layout: s.layout,
            },
            _ => script::Status::default(),
        };
        // The test window is shown without taking the focus (the user's window keeps it), so
        // egui would hide focus rings; it is told the window has the focus.
        raw_input.focused = true;
        script.tick(ctx, status, &mut raw_input.events);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.on_close_request(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(feature = "diagnostics")]
        if let Some(script) = &self.script {
            script.keep_running(&ctx);
        }
        self.poll(&ctx);
        self.take_dropped(&ctx);
        self.keyboard(&ctx);
        let actions = view::show(ui, self);
        if actions.open {
            self.pick_file(&ctx, frame);
        }
        if actions.open_latest {
            self.open_latest(&ctx);
        }
        if actions.save {
            self.start_save(&ctx);
        }
        if actions.add_part {
            self.add_part();
        }
        if actions.remove_part {
            self.remove_part();
        }
        if actions.start_here {
            self.start_here();
        }
        if actions.end_here {
            self.end_here();
        }
        if actions.cancel_save
            && let SaveState::Running(saving) = &self.save
        {
            saving.cancel();
        }
        if actions.show_in_folder
            && let SaveState::Saved { path, .. } = &self.save
        {
            win::show_in_folder(path);
        }
        if let Some(sound) = actions.sound {
            self.sound = sound;
            if let Doc::Ready(s) = &self.doc {
                s.media.set_sound(sound);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Open {
        parse_args(args.iter().map(ToString::to_string))
    }

    #[test]
    fn the_latest_clip_is_one_the_editor_can_open() {
        let dir = std::env::temp_dir().join(format!("rc-editor-latest-{}", std::process::id()));
        let clips = dir.join("Clips").join("Game");
        std::fs::create_dir_all(&clips).unwrap();
        assert_eq!(latest_clip(&dir), None);
        std::fs::write(clips.join("clip.mp4"), b"a").unwrap();
        // Copies for X are newer, and are not what "Open latest" means.
        std::thread::sleep(std::time::Duration::from_millis(30));
        for copy in ["clip (x).mp4", "clip (x 1440p).mp4", "clip (x 720p 2).mp4"] {
            std::fs::write(clips.join(copy), b"b").unwrap();
        }
        assert_eq!(latest_clip(&dir), Some(clips.join("clip.mp4")));
        // A trimmed or a compressed copy is a clip like any other.
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(clips.join("clip (trimmed).mp4"), b"c").unwrap();
        assert_eq!(latest_clip(&dir), Some(clips.join("clip (trimmed).mp4")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_file_with_few_key_frames_gets_a_note() {
        let secs = std::time::Duration::from_secs_f32;
        assert_eq!(sparse_keys_text(secs(1.0)), None);
        assert_eq!(sparse_keys_text(secs(1.017)), None);
        let text = sparse_keys_text(secs(5.0)).unwrap();
        assert!(text.contains("every 5 seconds"), "{text}");
    }

    #[test]
    fn edit_arguments() {
        assert_eq!(parse(&["--edit"]), Open::Nothing);
        assert_eq!(
            parse(&["--edit", r"D:\a b\c.mp4"]),
            Open::File(PathBuf::from(r"D:\a b\c.mp4"))
        );
        assert_eq!(parse(&["--edit", "--latest-clip"]), Open::LatestClip);
        assert_eq!(parse(&["--edit", "--other"]), Open::Nothing);
    }

    #[test]
    fn the_saved_message_names_the_file_length_and_size() {
        let summary = TrimSummary {
            frames: 1479,
            duration: std::time::Duration::from_millis(24_650),
            bytes: 42_100_000,
        };
        assert_eq!(
            saved_text("x (trimmed).mp4", &summary),
            "Saved x (trimmed).mp4 (0:24.65, 42.1 MB)"
        );
    }

    #[test]
    fn the_title_names_the_file() {
        assert_eq!(window_title(None), "RadREC Editor");
        assert_eq!(
            window_title(Some(Path::new(r"D:\Clips\x.mp4"))),
            "RadREC Editor — x.mp4"
        );
    }
}
