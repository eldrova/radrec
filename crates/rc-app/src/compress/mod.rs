//! Compressor mode (`--compress [<path>]`): a short-lived window process that encodes a
//! finished clip or recording again, smaller, with almost no visible loss. Like the
//! editor it shares nothing with the background recorder: its own process, its own decoder
//! and encoder. The source file is never changed. The look comes from the settings window's
//! [`theme`].
//!
//! It also makes the copies for X ([`x`]): H.264 at 1920x1080 (or, to try it, 2560x1440) for an
//! account with X Premium or 1280x720 for one without, because X does not take AV1. Starting
//! one shows a notice
//! that the general compressor is the one for keeping a video and for YouTube, until the user
//! ticks "Don't show this again" ([`prefs`]).
//!
//! [`theme`]: crate::settings::theme

mod decode;
mod goal;
mod job;
mod level;
mod pipeline;
mod prefs;
mod view;
mod x;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Duration;

use eframe::egui;

use crate::editor::model::{self, TimeStyle};
use crate::editor::win;
use crate::settings::theme::{self, Tone};
pub use goal::Goal;
use job::{Job, Outcome};
use level::Level;
use pipeline::Summary;
use prefs::Prefs;

pub const TITLE: &str = "RadREC Compressor";
/// What a compressed copy's name ends with: `x (compressed).mp4`.
const TAG: &str = "compressed";

/// What the compressor opens when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    Nothing,
    File(PathBuf),
    /// The newest clip in the output folder's `Clips` tree (nothing if there is none).
    LatestClip,
    /// No window: compress `src` to `dst` and write `<dst>.txt` with the result. For tests.
    #[cfg(feature = "diagnostics")]
    Run {
        src: PathBuf,
        dst: PathBuf,
        goal: Goal,
    },
}

/// Reads what follows `--compress` on the command line.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Open {
    let mut args = args.into_iter().skip_while(|a| a != "--compress").skip(1);
    match args.next() {
        Some(a) if a == "--latest-clip" => Open::LatestClip,
        #[cfg(feature = "diagnostics")]
        Some(a) if a == "--run" => {
            let (Some(src), Some(dst)) = (args.next(), args.next()) else {
                return Open::Nothing;
            };
            let goal = args
                .next()
                .and_then(|name| Goal::from_name(&name))
                .unwrap_or(Goal::Smaller(Level::Recommended));
            Open::Run {
                src: PathBuf::from(src),
                dst: PathBuf::from(dst),
                goal,
            }
        }
        Some(a) if !a.starts_with("--") => Open::File(PathBuf::from(a)),
        _ => Open::Nothing,
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn window_title(path: Option<&Path>) -> String {
    match path.and_then(Path::file_name) {
        Some(name) => format!("{TITLE} — {}", name.to_string_lossy()),
        None => TITLE.to_owned(),
    }
}

/// Whether the file's name ends with one of `tags`, as a copy made here does.
fn is_tagged(path: &Path, tags: impl IntoIterator<Item = &'static str>) -> bool {
    path.file_stem()
        .map(|stem| stem.to_string_lossy())
        .is_some_and(|stem| {
            tags.into_iter()
                .any(|tag| model::base_stem(&stem, tag) != stem)
        })
}

/// A copy for X, by its name: an H.264 file, which the editor and this compressor do not open.
pub(crate) fn is_copy_for_x(path: &Path) -> bool {
    is_tagged(path, x::ACCOUNTS.map(x::Account::tag))
}

/// A file this compressor wrote (a smaller copy or a copy for X), by its name.
fn is_copy(path: &Path) -> bool {
    is_copy_for_x(path) || is_tagged(path, [TAG])
}

/// The newest clip that is not itself a copy made here.
fn latest_clip(output_folder: &Path) -> Option<PathBuf> {
    win::newest_video_where(&output_folder.join("Clips"), |path| !is_copy(path))
}

/// Runs the compressor until its window is closed.
pub fn run(open: Open) -> anyhow::Result<()> {
    win::lower_priority();
    let output = crate::editor::output_folder();
    let file = match open {
        Open::Nothing => None,
        Open::File(path) => Some(path),
        Open::LatestClip => latest_clip(&output),
        #[cfg(feature = "diagnostics")]
        Open::Run { src, dst, goal } => return run_without_window(&src, &dst, goal),
    };
    tracing::info!(file = ?file, "compressor starting");
    let viewport = egui::ViewportBuilder::default()
        .with_title(window_title(file.as_deref()))
        .with_inner_size([760.0, 720.0])
        .with_min_inner_size([640.0, 480.0])
        .with_drag_and_drop(true);
    let options = crate::settings::native_options(viewport, "RC_COMPRESS_AT");
    eframe::run_native(
        "RadREC.Compressor",
        options,
        Box::new(move |cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            let mut app = CompressorApp::new(output);
            if let Some(file) = file {
                app.open(&cc.egui_ctx, file);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("compressor window failed: {e}"))?;
    tracing::info!("compressor closed");
    Ok(())
}

/// An open file, ready to compress.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    path: PathBuf,
    size: [u32; 2],
    frames: usize,
    duration: Duration,
    bytes: u64,
}

impl Source {
    /// Average bit rate of the whole file in Mbit/s.
    fn mbps(&self) -> f64 {
        let seconds = self.duration.as_secs_f64();
        if seconds <= 0.0 {
            return 0.0;
        }
        // File sizes are far below 2^53: exact in f64.
        #[expect(clippy::cast_precision_loss, reason = "a bit rate for display")]
        let bits = self.bytes as f64 * 8.0;
        bits / seconds / 1e6
    }
}

enum Doc {
    Empty,
    Loading {
        path: PathBuf,
        rx: Receiver<Result<Source, String>>,
    },
    Failed {
        message: String,
    },
    Ready(Source),
}

enum Work {
    Idle,
    Running(Job),
    Done {
        path: PathBuf,
        goal: Goal,
        summary: Summary,
    },
}

/// What the copy is for: the choice above the quality levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Keeping the video or uploading it to YouTube: a smaller AV1 copy.
    General,
    /// Posting on X from an account with X Premium.
    XPremium,
    /// The same, with the picture left at 1440p.
    XPremium1440,
    /// Posting on X from an account without it.
    X,
}

impl Purpose {
    /// The account a copy for X is made for; `None` for the general compressor.
    const fn account(self) -> Option<x::Account> {
        match self {
            Self::General => None,
            Self::XPremium => Some(x::Account::Premium),
            Self::XPremium1440 => Some(x::Account::Premium1440),
            Self::X => Some(x::Account::Standard),
        }
    }
}

/// What a notice before a job is about. Each kind is switched off on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    /// Before a general compression: finish in the editor first.
    General,
    /// Before a copy for X: it is only for X, and it cannot be trimmed afterwards.
    X,
}

/// The notice shown before a job starts, while it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Notice {
    kind: NoticeKind,
    /// The "Don't show this again" tick.
    dont_show_again: bool,
}

/// How the notice was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeAnswer {
    Continue,
    Cancel,
}

struct CompressorApp {
    output_folder: PathBuf,
    doc: Doc,
    purpose: Purpose,
    level: Level,
    /// Where [`Prefs`] are kept; `None` if the folder cannot be found (nothing is remembered).
    prefs_file: Option<PathBuf>,
    prefs: Prefs,
    notice: Option<Notice>,
    work: Work,
    /// Status line in the action bar.
    status: Option<(String, Tone)>,
    /// The window was asked to close during a job: close when it has stopped.
    close_after_job: bool,
    title: String,
    /// `RC_COMPRESS_START=<level or x>`: what a test starts at once, as if Compress had been
    /// pressed.
    #[cfg(feature = "diagnostics")]
    autostart: Option<Goal>,
}

impl CompressorApp {
    fn new(output_folder: PathBuf) -> Self {
        let prefs_file = prefs::file();
        let prefs = prefs_file.as_deref().map(prefs::load).unwrap_or_default();
        Self {
            output_folder,
            doc: Doc::Empty,
            purpose: Purpose::General,
            level: Level::Recommended,
            prefs_file,
            prefs,
            notice: None,
            work: Work::Idle,
            status: None,
            close_after_job: false,
            title: TITLE.to_owned(),
            #[cfg(feature = "diagnostics")]
            autostart: std::env::var("RC_COMPRESS_START")
                .ok()
                .and_then(|name| Goal::from_name(&name)),
        }
    }

    /// The copy the current choices make.
    fn goal(&self) -> Goal {
        match self.purpose.account() {
            None => Goal::Smaller(self.level),
            Some(account) => Goal::X(account),
        }
    }

    fn running(&self) -> bool {
        matches!(self.work, Work::Running(_))
    }

    /// Starts reading `path`'s index on a worker thread.
    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.running() {
            return;
        }
        tracing::info!(file = %path.display(), "opening");
        let (tx, rx) = channel();
        let worker_path = path.clone();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("rc-compress-index".into())
            .spawn(move || {
                let result = rc_mux::read_index(&worker_path)
                    .map(|index| Source {
                        size: [index.width, index.height],
                        frames: index.frames.len(),
                        duration: index.duration,
                        bytes: index.file_size,
                        path: worker_path,
                    })
                    .map_err(|e| {
                        tracing::warn!(error = %e, "file cannot be compressed");
                        job::open_error_text(&e)
                    });
                if tx.send(result).is_err() {
                    tracing::debug!("index read for a file that is no longer open");
                }
                repaint.request_repaint();
            });
        self.work = Work::Idle;
        self.status = None;
        self.notice = None;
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
            Doc::Ready(source) => Some(&source.path),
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
            if let Some(read) = read {
                self.doc = match read {
                    Ok(source) if source.frames == 0 => Doc::Failed {
                        message: "This file has no video frames.".to_owned(),
                    },
                    Ok(source) => Doc::Ready(source),
                    Err(message) => Doc::Failed { message },
                };
                #[cfg(feature = "diagnostics")]
                if let Some(goal) = self.autostart.take() {
                    match goal {
                        Goal::Smaller(level) => {
                            self.purpose = Purpose::General;
                            self.level = level;
                        }
                        Goal::X(x::Account::Premium) => self.purpose = Purpose::XPremium,
                        Goal::X(x::Account::Premium1440) => {
                            self.purpose = Purpose::XPremium1440;
                        }
                        Goal::X(x::Account::Standard) => self.purpose = Purpose::X,
                    }
                    self.request_start(ctx);
                }
            }
        }
        self.poll_job(ctx);
        let title = window_title(self.path());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Work::Running(job) = &self.work else {
            return;
        };
        let Some(outcome) = job.poll() else {
            return;
        };
        let Work::Running(Job { target, goal, .. }) = std::mem::replace(&mut self.work, Work::Idle)
        else {
            return;
        };
        let name = file_name(&target);
        match outcome {
            Outcome::Done(summary) => {
                tracing::info!(file = %name, ?goal, "copy saved");
                let text = match goal {
                    Goal::Smaller(_) => result_text(&summary),
                    Goal::X(_) => format!("Copy for X saved: {}", size_text(summary.bytes)),
                };
                self.status = Some((text, Tone::Good));
                self.work = Work::Done {
                    path: target,
                    goal,
                    summary,
                };
            }
            Outcome::NotSmaller => {
                self.status = Some((
                    "This video is already about as small as this level makes it. Nothing was \
                     saved. General compression is for videos recorded at Extreme."
                        .to_owned(),
                    Tone::Warn,
                ));
            }
            Outcome::Cancelled => {
                self.status = Some((
                    "Compressing was cancelled. Nothing was written.".to_owned(),
                    Tone::Warn,
                ));
            }
            Outcome::Failed(message) => {
                self.status = Some((format!("Could not compress. {message}"), Tone::Bad));
            }
        }
        if self.close_after_job {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The notice the current choices call for, unless it has been switched off.
    fn due_notice(&self) -> Option<NoticeKind> {
        let (kind, hidden) = match self.goal() {
            Goal::Smaller(_) => (NoticeKind::General, self.prefs.hide_general_notice),
            Goal::X(_) => (NoticeKind::X, self.prefs.hide_x_notice),
        };
        (!hidden).then_some(kind)
    }

    /// Compress was pressed: starts the job, or shows its notice first if that has not been
    /// switched off.
    fn request_start(&mut self, ctx: &egui::Context) {
        if !matches!(self.doc, Doc::Ready(_)) || self.running() {
            return;
        }
        match self.due_notice() {
            Some(kind) => {
                self.notice = Some(Notice {
                    kind,
                    dont_show_again: false,
                });
            }
            None => self.start(ctx),
        }
    }

    /// The notice was answered.
    fn answer_notice(&mut self, ctx: &egui::Context, answer: NoticeAnswer) {
        let Some(notice) = self.notice.take() else {
            return;
        };
        if answer == NoticeAnswer::Cancel {
            return;
        }
        if notice.dont_show_again {
            match notice.kind {
                NoticeKind::General => self.prefs.hide_general_notice = true,
                NoticeKind::X => self.prefs.hide_x_notice = true,
            }
            // Not being able to remember it only means the notice comes again.
            if let Some(file) = &self.prefs_file
                && let Err(error) = prefs::save(file, self.prefs)
            {
                tracing::warn!(%error, "the compressor's preferences could not be saved");
            }
        }
        self.start(ctx);
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Doc::Ready(source) = &self.doc else {
            return;
        };
        if self.running() {
            return;
        }
        let goal = self.goal();
        let Some(target) = model::tagged_path(&source.path, goal.tag(), Path::exists) else {
            self.status = Some((
                "There is no free file name for the copy.".to_owned(),
                Tone::Bad,
            ));
            return;
        };
        match Job::start(&source.path, target, goal, source.frames, ctx) {
            Ok(job) => {
                self.status = None;
                self.work = Work::Running(job);
            }
            Err(e) => self.status = Some((format!("Could not start: {e}"), Tone::Bad)),
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let owner = crate::editor::own_window(frame);
        let start = self
            .path()
            .and_then(Path::parent)
            .map_or_else(|| self.output_folder.clone(), Path::to_owned);
        match win::pick_video(owner, &start, "Open a video to compress") {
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
            Some(path) if !self.running() => self.open(ctx, path),
            Some(_) => {}
            None => self.status = Some(("Only .mp4 files can be opened.".to_owned(), Tone::Warn)),
        }
    }

    /// Esc cancels a running job; a close request cancels it first, so no half-written file
    /// stays, and closes when it has stopped.
    fn keys_and_close(&mut self, ctx: &egui::Context) {
        let Work::Running(job) = &self.work else {
            return;
        };
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            job.cancel();
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            job.cancel();
            self.close_after_job = true;
        }
    }
}

/// `1.81 GB`, `411 MB`, `52 KB` (decimal units, rounded).
fn size_text(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    const MB: u64 = 1_000_000;
    let rounded = |unit: u64| bytes.saturating_add(unit / 2) / unit;
    if bytes >= GB {
        let hundredths = rounded(GB / 100);
        format!("{}.{:02} GB", hundredths / 100, hundredths % 100)
    } else if bytes >= MB {
        format!("{} MB", rounded(MB))
    } else {
        format!("{} KB", rounded(1000))
    }
}

/// `1.81 GB to 411 MB: 4.4 times smaller`.
fn result_text(summary: &Summary) -> String {
    let size = size_text;
    // Tenths of the ratio, rounded.
    let tenths = summary
        .source_bytes
        .saturating_mul(10)
        .saturating_add(summary.bytes / 2)
        / summary.bytes.max(1);
    format!(
        "{} to {}: {}.{} times smaller",
        size(summary.source_bytes),
        size(summary.bytes),
        tenths / 10,
        tenths % 10
    )
}

/// `0:49.48` or `1:02:03`.
fn time_text(duration: Duration) -> String {
    model::format_time(duration, TimeStyle::for_duration(duration))
}

impl eframe::App for CompressorApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.keys_and_close(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        self.take_dropped(&ctx);
        let actions = view::show(ui, self);
        if actions.open {
            self.pick_file(&ctx, frame);
        }
        if actions.open_latest {
            self.open_latest(&ctx);
        }
        if actions.start {
            self.request_start(&ctx);
        }
        if let Some(answer) = actions.notice {
            self.answer_notice(&ctx, answer);
        }
        if actions.cancel
            && let Work::Running(job) = &self.work
        {
            job.cancel();
        }
        if let Work::Done { path, .. } = &self.work {
            if actions.show_in_folder {
                win::show_in_folder(path);
            }
            if actions.play {
                win::open_in_player(path);
            }
        }
    }
}

/// Compresses one file and writes what happened next to the result.
#[cfg(feature = "diagnostics")]
fn run_without_window(
    src: &std::path::Path,
    dst: &std::path::Path,
    goal: Goal,
) -> anyhow::Result<()> {
    let mut report = dst.as_os_str().to_owned();
    report.push(".txt");
    let cancel_at: Option<f32> = std::env::var("RC_COMPRESS_CANCEL_AT")
        .ok()
        .and_then(|text| text.parse().ok());
    let mut progress = |p: pipeline::Progress| {
        if cancel_at.is_some_and(|at| p.fraction >= at) {
            rc_mux::Flow::Stop
        } else {
            rc_mux::Flow::Continue
        }
    };
    let result = pipeline::compress(src, dst, goal, &mut progress);
    let text = match &result {
        Ok(s) => format!(
            "ok frames={} duration_ms={} bytes={} source_bytes={} elapsed_ms={}\n",
            s.frames,
            s.duration.as_millis(),
            s.bytes,
            s.source_bytes,
            s.elapsed.as_millis()
        ),
        Err(e) => format!("error {e}\n"),
    };
    std::fs::write(report, text)?;
    result.map(|_| ()).map_err(anyhow::Error::new)
}

#[cfg(test)]
mod tests;
