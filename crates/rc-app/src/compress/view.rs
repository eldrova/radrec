//! The compressor window's layout: header, what the copy is for, the quality choice and the
//! action bar, and the notice before a copy for X. It changes the choices directly and returns
//! the actions that need the window or the application.

use std::time::Duration;

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Stroke};

use super::goal::Goal;
use super::job::Job;
use super::level::Level;
use super::{CompressorApp, Doc, Notice, NoticeAnswer, NoticeKind, Purpose, Source, Work, x};
use crate::settings::theme::{self, Press, Tone};

/// What the user asked for this frame that the view cannot do itself.
#[derive(Debug, Default)]
pub struct Actions {
    pub open: bool,
    pub open_latest: bool,
    pub start: bool,
    pub cancel: bool,
    pub show_in_folder: bool,
    pub play: bool,
    /// The notice about copies for X was answered.
    pub notice: Option<NoticeAnswer>,
}

const PAD: i8 = 16;

pub fn show(ui: &mut egui::Ui, app: &mut CompressorApp) -> Actions {
    let mut actions = Actions::default();
    let bar = egui::Frame::new()
        .fill(theme::BG)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .inner_margin(Margin::symmetric(PAD, 10));
    egui::Panel::top("rc-compress-header")
        .frame(bar)
        .show(ui, |ui| header(ui, app, &mut actions));
    if matches!(app.doc, Doc::Ready(_)) {
        egui::Panel::bottom("rc-compress-actions")
            .frame(bar)
            .show(ui, |ui| action_bar(ui, app, &mut actions));
    }
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::same(PAD)),
        )
        .show(ui, |ui| match &app.doc {
            Doc::Ready(_) => {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| page(ui, app));
            }
            Doc::Empty => empty(ui, None, app.status.as_ref(), &mut actions),
            Doc::Loading { path, .. } => {
                let name = super::file_name(path);
                ui.centered_and_justified(|ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("Reading {name}…")).color(theme::TEXT_MUTED),
                        );
                    });
                });
            }
            Doc::Failed { message } => {
                empty(ui, Some(message), app.status.as_ref(), &mut actions);
            }
        });
    theme::drop_overlay(ui.ctx());
    if let Some(kind) = app.notice.map(|notice| notice.kind) {
        let (title, lines) = notice_text(app, kind);
        if let Some(notice) = &mut app.notice {
            actions.notice = notice_window(ui.ctx(), notice, title, &lines);
        }
    }
    actions
}

/// The title and the paragraphs of a notice.
fn notice_text(app: &CompressorApp, kind: NoticeKind) -> (&'static str, Vec<String>) {
    match kind {
        NoticeKind::General => (
            "Finished in the editor?",
            vec![
                "Do your work in the editor before you compress: trim the video first, then \
                 compress it."
                    .to_owned(),
                "A compressed file can be cut in the editor only every five seconds.".to_owned(),
            ],
        ),
        NoticeKind::X => {
            let size = app
                .purpose
                .account()
                .map(|account| x_size_text(app, account))
                .unwrap_or_default();
            (
                "Make a copy for X?",
                vec![
                    format!(
                        "This copy is made only for posting on X: {size} H.264, because X does \
                         not take AV1."
                    ),
                    "To keep a video on this computer or to upload it to YouTube, the normal \
                     compressor (\"General\") is recommended. It keeps the full size and looks \
                     better."
                        .to_owned(),
                    "A video compressed for X cannot be trimmed in the editor afterwards: do \
                     your trimming first."
                        .to_owned(),
                ],
            )
        }
    }
}

/// A notice before a job starts. Shown every time until "Don't show this again" is ticked and
/// the notice is confirmed.
fn notice_window(
    ctx: &egui::Context,
    notice: &mut Notice,
    title: &str,
    lines: &[String],
) -> Option<NoticeAnswer> {
    let mut answer = None;
    let modal = egui::Modal::new(egui::Id::unique("rc-compress-notice")).show(ctx, |ui| {
        ui.set_max_width(440.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(
            RichText::new(title)
                .font(theme::semibold(theme::TEXT_TITLE))
                .color(theme::TEXT),
        );
        for line in lines {
            ui.add(egui::Label::new(RichText::new(line).color(theme::TEXT)).wrap());
        }
        ui.add_space(2.0);
        ui.scope(|ui| {
            // An empty box that stands out from the notice's dark background.
            let widgets = &mut ui.visuals_mut().widgets;
            for state in [
                &mut widgets.inactive,
                &mut widgets.hovered,
                &mut widgets.active,
            ] {
                state.bg_fill = theme::CONTROL;
                state.bg_stroke = egui::Stroke::new(1.0, theme::BORDER_STRONG);
            }
            ui.checkbox(
                &mut notice.dont_show_again,
                RichText::new("Don't show this again").color(theme::TEXT),
            );
        });
        ui.add_space(4.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::primary_button(ui, "Continue", Press::Allowed).clicked() {
                answer = Some(NoticeAnswer::Continue);
            }
            if theme::button(ui, "Cancel", Press::Allowed).clicked() {
                answer = Some(NoticeAnswer::Cancel);
            }
        });
    });
    // Esc or a click beside the notice: not confirmed.
    if answer.is_none() && modal.should_close() {
        answer = Some(NoticeAnswer::Cancel);
    }
    answer
}

/// `2560 x 1440  ·  0:49.48  ·  1.81 GB  ·  293 Mbit/s`.
fn detail(source: &Source) -> String {
    format!(
        "{} x {}  ·  {}  ·  {}  ·  {:.0} Mbit/s",
        source.size[0],
        source.size[1],
        super::time_text(source.duration),
        super::size_text(source.bytes),
        source.mbps()
    )
}

fn header(ui: &mut egui::Ui, app: &CompressorApp, actions: &mut Actions) {
    ui.horizontal(|ui| {
        let (name, detail) = match &app.doc {
            Doc::Ready(source) => (super::file_name(&source.path), Some(detail(source))),
            Doc::Loading { path, .. } => (super::file_name(path), None),
            Doc::Empty | Doc::Failed { .. } => ("No video open".to_owned(), None),
        };
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let press = if app.running() {
                Press::Blocked
            } else {
                Press::Allowed
            };
            if theme::button(ui, "Open…", press)
                .on_hover_text("Open another .mp4 file (or drop one on this window)")
                .clicked()
            {
                actions.open = true;
            }
            if theme::button(ui, "Open latest", press)
                .on_hover_text("Open the newest clip in the Clips folder")
                .clicked()
            {
                actions.open_latest = true;
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add(
                    egui::Label::new(
                        RichText::new(name)
                            .font(theme::semibold(theme::TEXT_TITLE))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
                if let Some(detail) = detail {
                    ui.label(theme::muted(&detail));
                }
            });
        });
    });
}

/// `1920 x 1080`: the size of the open file's copy for an account on X.
fn x_size_text(app: &CompressorApp, account: x::Account) -> String {
    let [width, height] = match &app.doc {
        Doc::Ready(source) => source.size,
        _ => [0, 0],
    };
    let (width, height) = account.size(width, height);
    format!("{width} x {height}")
}

const PURPOSES: [Purpose; 4] = [
    Purpose::General,
    Purpose::XPremium,
    Purpose::XPremium1440,
    Purpose::X,
];

impl Purpose {
    const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::XPremium => "X Premium",
            Self::XPremium1440 => "X Premium 1440p",
            Self::X => "X",
        }
    }

    const fn caption(self) -> &'static str {
        match self {
            Self::General => {
                "General compression: a smaller AV1 file of the same size. The best choice \
                 for keeping a video on this computer and for YouTube."
            }
            Self::XPremium => {
                "Use this if your x.com account has X Premium. An H.264 file of at most \
                 1920 x 1080, which X plays as 1080p. The best choice for games with fast action."
            }
            Self::XPremium1440 => {
                "For X Premium, to try: an H.264 file of at most 2560 x 1440. X has been seen to \
                 keep 1440p, at about the bit rate it gives 1080p. Calm pictures can look \
                 sharper this way; fast action looks better as X Premium."
            }
            Self::X => {
                "For x.com accounts without Premium, which X plays at 720p. An H.264 file of at \
                 most 1280 x 720, made as good as X takes it."
            }
        }
    }
}

/// What the copy is for, the quality choice and what to know before starting; the result once
/// there is one.
fn page(ui: &mut egui::Ui, app: &mut CompressorApp) {
    ui.spacing_mut().item_spacing.y = theme::GAP;
    if let Work::Done {
        path,
        goal,
        summary,
    } = &app.work
    {
        let (result, verb) = match goal {
            Goal::Smaller(_) => (super::result_text(summary), "compressed"),
            Goal::X(account) => (
                format!(
                    "{}, H.264, {}: ready to post on X",
                    x_size_text(app, *account),
                    super::size_text(summary.bytes)
                ),
                "converted",
            ),
        };
        theme::banner(
            ui,
            Tone::Good,
            &format!("Saved {}", super::file_name(path)),
            &[
                result,
                format!(
                    "{} of video {verb} in {}. The original was not changed.",
                    super::time_text(summary.duration),
                    whole_time(summary.elapsed)
                ),
            ],
        );
    }
    let running = app.running();
    theme::card(
        ui,
        "Compress For",
        Some("What the copy is made for."),
        |ui| {
            ui.add_enabled_ui(!running, |ui| {
                let labels: Vec<String> = PURPOSES.iter().map(|p| p.label().to_owned()).collect();
                let selected = PURPOSES.iter().position(|p| *p == app.purpose);
                if let Some(purpose) =
                    theme::segmented(ui, &labels, selected).and_then(|i| PURPOSES.get(i))
                {
                    app.purpose = *purpose;
                }
            });
            ui.add(
                egui::Label::new(RichText::new(app.purpose.caption()).color(theme::TEXT)).wrap(),
            );
        },
    );
    match app.purpose.account() {
        None => quality_card(ui, app),
        Some(account) => x_card(ui, app, account),
    }
    if matches!(app.work, Work::Done { .. }) {
        return;
    }
    let trim = match app.purpose.account() {
        None => {
            "Trim before you compress: the editor can cut a compressed file only every five \
             seconds."
        }
        Some(_) => "Trim before you make the copy: the editor does not open a copy for X.",
    };
    theme::card(ui, "Good to know", None, |ui| {
        for line in [
            "The new file is saved next to the original, which stays as it is.",
            trim,
            "The compressor works on the graphics card. Use it while you are not in a game; \
             while RadREC is recording it slows down so that no recorded frame is lost.",
        ] {
            ui.add(egui::Label::new(theme::muted(&format!("•  {line}"))).wrap());
        }
    });
}

/// What a copy for X is: there is nothing to choose, the quality levels belong to the general
/// compressor.
fn x_card(ui: &mut egui::Ui, app: &CompressorApp, account: x::Account) {
    let (title, limits) = match account {
        x::Account::Premium => (
            "For X Premium",
            "X compresses every video again, so it looks less sharp there than on YouTube.",
        ),
        x::Account::Premium1440 => (
            "For X Premium, at 1440p",
            "X compresses every video again, with about as many bits for 1440p as for 1080p. \
             Compare both copies on X before you rely on this one.",
        ),
        x::Account::Standard => (
            "For X",
            "X takes videos of up to 2:20 from accounts without Premium, and compresses every \
             video again.",
        ),
    };
    theme::card(ui, title, None, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{}, 60 fps, H.264 at about {} Mbit/s. Sound is copied as it is.",
                    x_size_text(app, account),
                    account.target_mbps()
                ))
                .color(theme::TEXT),
            )
            .wrap(),
        );
        ui.add(
            egui::Label::new(theme::muted(
                "There is no quality to choose: the copy is always made at the best X takes.",
            ))
            .wrap(),
        );
        ui.add(egui::Label::new(theme::muted(limits)).wrap());
        if let Some(text) = too_long_for_x(app, account) {
            theme::status(ui, &text, Tone::Warn);
        }
    });
}

/// The warning for a video X will not take from the account.
fn too_long_for_x(app: &CompressorApp, account: x::Account) -> Option<String> {
    let Doc::Ready(source) = &app.doc else {
        return None;
    };
    (account == x::Account::Standard && source.duration > x::STANDARD_LIMIT).then(|| {
        format!(
            "This video is {} long: too long for an account without Premium. Trim it first.",
            super::time_text(source.duration)
        )
    })
}

fn quality_card(ui: &mut egui::Ui, app: &mut CompressorApp) {
    let running = app.running();
    theme::card(
        ui,
        "Quality",
        Some("How much of the picture is kept. Sound is copied as it is."),
        |ui| {
            ui.add_enabled_ui(!running, |ui| {
                let labels: Vec<String> = Level::ALL
                    .iter()
                    .map(|level| level.label().to_owned())
                    .collect();
                let selected = Level::ALL.iter().position(|level| *level == app.level);
                if let Some(level) =
                    theme::segmented(ui, &labels, selected).and_then(|i| Level::ALL.get(i))
                {
                    app.level = *level;
                }
            });
            ui.add(egui::Label::new(RichText::new(app.level.caption()).color(theme::TEXT)).wrap());
            ui.add(
                egui::Label::new(theme::muted(
                    "For videos recorded at Extreme. A video recorded at Ultra or lower is \
                     already this small: nothing is saved for it.",
                ))
                .wrap(),
            );
        },
    );
}

fn action_bar(ui: &mut egui::Ui, app: &CompressorApp, actions: &mut Actions) {
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        match &app.work {
            Work::Running(job) => running(ui, job, actions),
            Work::Idle | Work::Done { .. } => {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let about = match app.purpose.account() {
                        None => {
                            "Write a smaller copy next to this file. The original is not changed."
                        }
                        Some(_) => {
                            "Write a copy for X next to this file. The original is not changed."
                        }
                    };
                    if theme::primary_button(ui, "Compress", Press::Allowed)
                        .on_hover_text(about)
                        .clicked()
                    {
                        actions.start = true;
                    }
                    if matches!(app.work, Work::Done { .. }) {
                        if theme::button(ui, "Show in folder", Press::Allowed).clicked() {
                            actions.show_in_folder = true;
                        }
                        if theme::button(ui, "Play", Press::Allowed)
                            .on_hover_text("Open the new file in the default player")
                            .clicked()
                        {
                            actions.play = true;
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        if let Some((text, tone)) = &app.status {
                            theme::status(ui, text, *tone);
                        } else {
                            ui.label(theme::muted(match app.purpose.account() {
                                None => "Choose a quality, then press Compress. Esc cancels.",
                                Some(_) => "Press Compress to make the copy for X. Esc cancels.",
                            }));
                        }
                    });
                });
            }
        }
    });
}

/// Cancel, the progress bar and how it is going.
fn running(ui: &mut egui::Ui, job: &Job, actions: &mut Actions) {
    let cancelling = job.is_cancelling();
    if theme::button(
        ui,
        if cancelling {
            "Cancelling…"
        } else {
            "Cancel"
        },
        if cancelling {
            Press::Blocked
        } else {
            Press::Allowed
        },
    )
    .clicked()
    {
        actions.cancel = true;
    }
    let fraction = job.fraction();
    ui.add(
        egui::ProgressBar::new(fraction)
            .desired_width((ui.available_width() - 250.0).clamp(120.0, 520.0))
            .desired_height(10.0)
            .fill(theme::CRIMSON_BRIGHT)
            .corner_radius(CornerRadius::same(5)),
    );
    let percent = (fraction * 100.0).floor();
    let text = match job.rate() {
        Some(rate) => format!(
            "{percent:.0} %  ·  {:.0} fps  ·  about {} left",
            rate.fps,
            whole_time(rate.left)
        ),
        None => format!("{percent:.0} %  ·  starting…"),
    };
    ui.label(theme::muted(&text));
}

/// `0:52` (minutes and seconds) or `1:02:03`.
fn whole_time(t: Duration) -> String {
    let secs = t.as_secs();
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// No file (or one that cannot be compressed): a card that says what to do.
fn empty(
    ui: &mut egui::Ui,
    problem: Option<&str>,
    status: Option<&(String, Tone)>,
    actions: &mut Actions,
) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 110.0).max(12.0));
        ui.set_max_width(520.0);
        theme::card(
            ui,
            if problem.is_some() {
                "This video cannot be compressed"
            } else {
                "Make a video smaller"
            },
            None,
            |ui| {
                match problem {
                    Some(text) => theme::status(ui, text, Tone::Bad),
                    None => {
                        ui.add(
                            egui::Label::new(theme::muted(
                                "Open a clip or a recording to make a smaller copy that \
                                 looks almost the same. The copy is saved next to the original, \
                                 which stays as it is.",
                            ))
                            .wrap(),
                        );
                    }
                }
                if let Some((text, tone)) = status {
                    theme::status(ui, text, *tone);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "Open…", Press::Allowed).clicked() {
                        actions.open = true;
                    }
                    if theme::button(ui, "Open latest", Press::Allowed)
                        .on_hover_text("Open the newest clip in the Clips folder")
                        .clicked()
                    {
                        actions.open_latest = true;
                    }
                    ui.label(theme::muted("or drop an .mp4 file on this window"));
                });
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_without_fractions() {
        assert_eq!(whole_time(Duration::from_millis(52_900)), "0:52");
        assert_eq!(whole_time(Duration::from_secs(605)), "10:05");
        assert_eq!(whole_time(Duration::from_secs(3723)), "1:02:03");
    }

    #[test]
    fn the_header_describes_the_file() {
        let source = Source {
            path: std::path::PathBuf::from("x.mp4"),
            size: [2560, 1440],
            frames: 2969,
            duration: Duration::from_millis(49_483),
            bytes: 1_812_117_458,
        };
        assert_eq!(
            detail(&source),
            "2560 x 1440  ·  0:49.48  ·  1.81 GB  ·  293 Mbit/s"
        );
    }
}
