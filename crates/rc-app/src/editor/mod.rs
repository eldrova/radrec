//! Editor mode (`--edit [<path>]`): a short-lived window process that trims a clip from the
//! start and the end without re-encoding. It shares nothing with the background recorder: its
//! own process at below-normal priority, its own decoders, no single-instance lock (several
//! editors may be open). The look comes from the settings window's [`theme`].
//!
//! The start of a trim is always a key frame (the copy starts with a decodable frame), so the
//! left grip snaps to key frames; the end can be any frame.
//!
//! [`theme`]: crate::settings::theme

mod audio_out;
mod backend;
mod media;
mod mf;
mod model;
mod save;
#[cfg(feature = "diagnostics")]
mod script;
mod thumbs;
mod timeline;
mod view;
mod win;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use crate::config::{self, Config};
use crate::paths;
use crate::settings::theme::{self, Tone};
use audio_out::Sound;
use backend::{MediaIndex, TrimRange, TrimSummary};
use media::{Media, Picture};
use model::{Frames, Selection, TimeStyle};
use save::{Outcome, Saving};
use thumbs::Thumbs;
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
        Open::LatestClip => win::newest_video(&output.join("Clips")),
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
fn output_folder() -> PathBuf {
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

/// An open file, ready to edit.
struct Session {
    path: PathBuf,
    frames: Arc<Frames>,
    sel: Selection,
    playhead: usize,
    style: TimeStyle,
    size: [u32; 2],
    media: Media,
    thumbs: Thumbs,
    thumb_textures: Vec<Option<TextureHandle>>,
    preview: Option<TextureHandle>,
    drag: timeline::Drag,
    dragging: Option<Grip>,
    layout: Option<timeline::Layout>,
}

impl Session {
    fn new(
        ctx: &egui::Context,
        path: PathBuf,
        index: &MediaIndex,
        sound: Sound,
    ) -> Result<Self, String> {
        let frames = Frames::new(index).map_err(|e| match e {
            model::Unusable::NoFrames => "This file has no video frames.".to_owned(),
            model::Unusable::NoKeyFrame => "This file has no key frame to start from.".to_owned(),
        })?;
        let frames = Arc::new(frames);
        let sel = frames.all();
        let media = Media::start(&path, &frames, ctx, sound);
        media.show(sel.first);
        let thumbs = Thumbs::start(&path, &frames, ctx);
        Ok(Self {
            style: TimeStyle::for_duration(frames.duration()),
            size: [index.width, index.height],
            playhead: sel.first,
            path,
            sel,
            media,
            thumbs,
            thumb_textures: vec![None; thumbs::COUNT],
            preview: None,
            drag: timeline::Drag::default(),
            dragging: None,
            layout: None,
            frames,
        })
    }

    fn take_pictures(&mut self, ctx: &egui::Context) {
        if let Some(picture) = self.media.take_picture() {
            let image = to_image(picture);
            match &mut self.preview {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => {
                    self.preview =
                        Some(ctx.load_texture("rc-preview", image, TextureOptions::LINEAR));
                }
            }
        }
        for picture in self.thumbs.take() {
            let slot = picture.frame;
            let texture = ctx.load_texture(
                format!("rc-thumb-{slot}"),
                to_image(picture),
                TextureOptions::LINEAR,
            );
            if let Some(entry) = self.thumb_textures.get_mut(slot) {
                *entry = Some(texture);
            }
        }
    }

    /// Puts the playhead on `frame` and shows it.
    fn seek(&mut self, frame: usize) {
        let frame = frame.min(self.frames.last_index());
        if self.media.is_playing() {
            self.media.pause();
        }
        self.playhead = frame;
        self.media.show(frame);
    }

    fn toggle_play(&mut self) {
        if self.media.is_playing() {
            self.media.pause();
            return;
        }
        let from = if (self.sel.first..self.sel.last).contains(&self.playhead) {
            self.playhead
        } else {
            self.sel.first
        };
        self.playhead = from;
        self.media.play(from, self.sel.last);
    }

    /// Back to the start of the selection; a playing video plays on from there.
    fn restart(&mut self) {
        if self.media.is_playing() {
            self.playhead = self.sel.first;
            self.media.play(self.sel.first, self.sel.last);
        } else {
            self.seek(self.sel.first);
        }
    }

    fn grip_moved(&mut self, grip: Grip) {
        let frame = match grip {
            Grip::Start => self.sel.first,
            Grip::End => self.sel.last,
        };
        self.seek(frame);
    }

    fn reset(&mut self) {
        self.sel = self.frames.all();
        self.seek(self.sel.first);
    }

    /// Start at the key frame nearest the playhead (never past the end).
    fn start_at_playhead(&mut self) {
        let t = self.frames.start(self.playhead);
        self.sel.first = self.frames.snap_start(t, self.sel.last);
        self.grip_moved(Grip::Start);
    }

    fn end_at_playhead(&mut self) {
        self.sel.last = self.playhead.max(self.sel.first);
        self.grip_moved(Grip::End);
    }
}

fn to_image(picture: Picture) -> ColorImage {
    ColorImage::new(picture.size, picture.pixels)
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
                    Ok(session) => Doc::Ready(Box::new(session)),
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
        let range = TrimRange {
            first: session.sel.first,
            last: session.sel.last,
        };
        match Saving::start(&session.path, target, range, ctx) {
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
        match win::pick_video(owner, &start) {
            Ok(Some(path)) => self.open(ctx, path),
            Ok(None) => {}
            Err(e) => self.status = Some((format!("The file picker failed: {e}"), Tone::Bad)),
        }
    }

    fn open_latest(&mut self, ctx: &egui::Context) {
        match win::newest_video(&self.output_folder.join("Clips")) {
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
        let Doc::Ready(s) = &mut self.doc else { return };
        let pressed = |key: egui::Key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key));
        if pressed(egui::Key::Space) {
            s.toggle_play();
        }
        if pressed(egui::Key::R) {
            s.restart();
        }
        if pressed(egui::Key::T) {
            s.seek(s.sel.last);
        }
        if pressed(egui::Key::Z) {
            s.start_at_playhead();
        }
        if pressed(egui::Key::C) {
            s.end_at_playhead();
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
        let f = Arc::clone(&s.frames);
        match grip {
            Some(Grip::Start) => {
                let sel = &mut s.sel;
                sel.first = if left {
                    f.prev_key(sel.first)
                } else if right {
                    f.next_key(sel.first, sel.last)
                } else if home {
                    f.keys().first().copied().unwrap_or_default()
                } else {
                    f.key_at_or_before(sel.last)
                };
                s.grip_moved(Grip::Start);
            }
            Some(Grip::End) => {
                let sel = &mut s.sel;
                sel.last = if left {
                    sel.last.saturating_sub(1).max(sel.first)
                } else if right {
                    (sel.last + 1).min(f.last_index())
                } else if home {
                    sel.first
                } else {
                    f.last_index()
                };
                s.grip_moved(Grip::End);
            }
            None => {
                let frame = if left {
                    s.playhead.saturating_sub(1)
                } else if right {
                    s.playhead + 1
                } else if home {
                    s.sel.first
                } else {
                    s.sel.last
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
fn own_window(frame: &eframe::Frame) -> Option<windows::Win32::Foundation::HWND> {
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
