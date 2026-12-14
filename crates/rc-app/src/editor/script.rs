//! Test driver (only in a `diagnostics` build): `RC_EDITOR_SCRIPT=<file>` plays a list of
//! steps into the window as synthetic pointer and key events, so drags can be tested without
//! the real mouse (which belongs to the user), and saves window screenshots to
//! `RC_EDITOR_SHOTS` (default: the script's folder). One step per line:
//!
//! ```text
//! wait-ready              the file is open, its picture and thumbnails are shown
//! wait-idle               nothing plays and no save runs
//! sleep 500               milliseconds
//! press grip-start        press the button on a target: grip-start, grip-end, strip:0.25, picture
//! move strip:0.40         move the pointer (the button stays as it is)
//! release                 release the button where the pointer is
//! key space               a key: space, left, right, home, end, escape, delete, a letter, ctrl+s
//! shot 1-initial          save <name>.png
//! close                   close the window
//! ```
//!
//! `RC_EDITOR_SLOW_SAVE=<ms>` makes every progress step of a save wait that long, so its
//! progress bar can be seen on a short clip.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use eframe::egui::{self, ColorImage, Event, Key, Modifiers, PointerButton, Pos2, pos2};

use super::timeline::Layout;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
    GripStart,
    GripEnd,
    Strip(f32),
    /// The picture above the timeline: a place where a press hits nothing.
    Picture,
}

#[derive(Debug, Clone, PartialEq)]
enum Step {
    WaitReady,
    WaitIdle,
    Sleep(Duration),
    Press(Target),
    Move(Target),
    Release,
    Key(Key, Modifiers),
    Shot(String),
    Close,
}

/// What the window reports to the script each frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct Status {
    pub ready: bool,
    pub idle: bool,
    pub layout: Option<Layout>,
}

/// Longest wait of a `wait-*` step.
const WAIT_LIMIT: Duration = Duration::from_secs(30);
/// Time between steps, so each one is drawn before the next.
const STEP_GAP: Duration = Duration::from_millis(60);

#[derive(Debug)]
pub struct Script {
    steps: VecDeque<Step>,
    shots: PathBuf,
    pointer: Pos2,
    not_before: Instant,
    waiting_since: Option<Instant>,
}

impl Script {
    /// The script named by `RC_EDITOR_SCRIPT`, if any.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(file) = std::env::var_os("RC_EDITOR_SCRIPT").map(PathBuf::from) else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("reading {}", file.display()))?;
        let steps = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(parse)
            .collect::<anyhow::Result<VecDeque<_>>>()?;
        let shots = std::env::var_os("RC_EDITOR_SHOTS")
            .map(PathBuf::from)
            .or_else(|| file.parent().map(Path::to_owned))
            .unwrap_or_default();
        tracing::info!(steps = steps.len(), shots = %shots.display(), "test script loaded");
        Ok(Some(Self {
            steps,
            shots,
            pointer: Pos2::ZERO,
            not_before: Instant::now(),
            waiting_since: None,
        }))
    }

    /// Keeps frames coming while steps are left. Called inside a pass: a repaint asked for
    /// before the pass starts (in the input hook) is cleared by it.
    pub fn keep_running(&self, ctx: &egui::Context) {
        if !self.steps.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(15));
        }
    }

    /// Runs the steps that are due, adding their events to `events`.
    pub fn tick(&mut self, ctx: &egui::Context, status: Status, events: &mut Vec<Event>) {
        if self.steps.is_empty() {
            return;
        }
        let now = Instant::now();
        if now < self.not_before {
            return;
        }
        let Some(step) = self.steps.front().cloned() else {
            return;
        };
        let done = match &step {
            Step::WaitReady | Step::WaitIdle => {
                let since = *self.waiting_since.get_or_insert(now);
                let met = if step == Step::WaitReady {
                    status.ready
                } else {
                    status.idle
                };
                if !met && now.duration_since(since) > WAIT_LIMIT {
                    tracing::error!(?step, "test script: wait timed out");
                }
                met || now.duration_since(since) > WAIT_LIMIT
            }
            Step::Sleep(d) => {
                self.not_before = now + *d;
                true
            }
            Step::Press(target) | Step::Move(target) => {
                let Some(pointer) = status.layout.and_then(|layout| point(layout, *target)) else {
                    tracing::error!(?step, "test script: nothing there to point at");
                    self.steps.clear();
                    return;
                };
                self.pointer = pointer;
                events.push(Event::PointerMoved(self.pointer));
                if matches!(step, Step::Press(_)) {
                    events.push(button(self.pointer, Button::Down));
                }
                true
            }
            Step::Release => {
                events.push(button(self.pointer, Button::Up));
                true
            }
            Step::Key(key, modifiers) => {
                for pressed in [true, false] {
                    events.push(Event::Key {
                        key: *key,
                        physical_key: Some(*key),
                        pressed,
                        repeat: false,
                        modifiers: *modifiers,
                    });
                }
                true
            }
            Step::Shot(name) => {
                let path = self.shots.join(format!("{name}.png"));
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::ScreenshotCallback::new(move |image| match save_png(&path, &image) {
                        Ok(()) => tracing::info!(path = %path.display(), "test screenshot saved"),
                        Err(e) => tracing::error!(error = %e, "test screenshot failed"),
                    }),
                ));
                true
            }
            Step::Close => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                true
            }
        };
        if done {
            tracing::info!(?step, "test script step");
            self.steps.pop_front();
            self.waiting_since = None;
            self.not_before = self.not_before.max(now + STEP_GAP);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Down,
    Up,
}

fn button(pos: Pos2, state: Button) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: state == Button::Down,
        modifiers: Modifiers::NONE,
    }
}

/// Where `target` is in the window; `None` for a grip while no part is selected.
fn point(layout: Layout, target: Target) -> Option<Pos2> {
    let strip = layout.strip;
    let y = strip.center().y;
    Some(match target {
        Target::GripStart => pos2(layout.grips?.0 - 8.0, y),
        Target::GripEnd => pos2(layout.grips?.1 + 8.0, y),
        Target::Strip(f) => pos2(egui::lerp(strip.x_range(), f.clamp(0.0, 1.0)), y),
        // Well above the timeline and its buttons.
        Target::Picture => pos2(strip.center().x, strip.top() - 260.0),
    })
}

fn parse(line: &str) -> anyhow::Result<Step> {
    let (word, arg) = line.split_once(' ').unwrap_or((line, ""));
    let arg = arg.trim();
    let target = || -> anyhow::Result<Target> {
        Ok(match arg {
            "grip-start" => Target::GripStart,
            "grip-end" => Target::GripEnd,
            "picture" => Target::Picture,
            _ => match arg.strip_prefix("strip:") {
                Some(f) => Target::Strip(f.parse()?),
                None => bail!("unknown target {arg:?}"),
            },
        })
    };
    Ok(match word {
        "wait-ready" => Step::WaitReady,
        "wait-idle" => Step::WaitIdle,
        "sleep" => Step::Sleep(Duration::from_millis(arg.parse()?)),
        "press" => Step::Press(target()?),
        "move" => Step::Move(target()?),
        "release" => Step::Release,
        "key" => {
            let (modifiers, name) = match arg.strip_prefix("ctrl+") {
                Some(name) => (Modifiers::COMMAND, name),
                None => (Modifiers::NONE, arg),
            };
            let key = match name {
                "space" => Key::Space,
                "left" => Key::ArrowLeft,
                "right" => Key::ArrowRight,
                "home" => Key::Home,
                "end" => Key::End,
                "escape" => Key::Escape,
                "delete" => Key::Delete,
                letter => Key::from_name(&letter.to_uppercase())
                    .with_context(|| format!("unknown key {arg:?}"))?,
            };
            Step::Key(key, modifiers)
        }
        "shot" => Step::Shot(arg.to_owned()),
        "close" => Step::Close,
        _ => bail!("unknown step {line:?}"),
    })
}

fn save_png(path: &Path, image: &Arc<ColorImage>) -> anyhow::Result<()> {
    let [w, h] = image.resolution();
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, u32::try_from(w)?, u32::try_from(h)?);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let bytes: Vec<u8> = image.pixels().iter().flat_map(|c| c.to_array()).collect();
    writer.write_image_data(&bytes)?;
    Ok(())
}

/// The pause `RC_EDITOR_SLOW_SAVE` puts into each progress step of a save.
pub fn slow_save() -> Option<Duration> {
    std::env::var("RC_EDITOR_SLOW_SAVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_parse() {
        assert_eq!(
            parse("press grip-start").unwrap(),
            Step::Press(Target::GripStart)
        );
        assert_eq!(
            parse("move strip:0.5").unwrap(),
            Step::Move(Target::Strip(0.5))
        );
        assert_eq!(
            parse("key ctrl+s").unwrap(),
            Step::Key(Key::S, Modifiers::COMMAND)
        );
        assert_eq!(
            parse("sleep 20").unwrap(),
            Step::Sleep(Duration::from_millis(20))
        );
        assert!(parse("jump").is_err());
        assert!(parse("move nowhere").is_err());
    }
}
