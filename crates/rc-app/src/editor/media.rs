//! The preview thread: shows any frame on request and plays a range with sound. It owns its
//! decoders and blocks on its request channel while nothing plays, so an idle editor uses no
//! CPU. Pictures go to the window through [`Shared`]; the window is woken for each one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32};
use windows::Win32::Media::MediaFoundation::IMFSample;

use super::audio_out::{Playback, Sound};
use super::mf::{AudioReader, Gpu, MfThread, VideoReader};
use super::model::Frames;

/// Size the preview is decoded at (scaled on the GPU); the window shows it at most this big.
pub const PREVIEW_SIZE: [u32; 2] = [1280, 720];
/// Longest sleep between two looks at the clock while playing.
const PLAY_TICK: Duration = Duration::from_millis(4);
/// Decoder timestamps are rounded to 100 ns; this much slack maps them to the right frame.
const TIME_SLACK: Duration = Duration::from_millis(2);

/// A decoded picture of one frame.
#[derive(Debug)]
pub struct Picture {
    pub frame: usize,
    pub size: [usize; 2],
    pub pixels: Vec<Color32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Show(usize),
    Play { from: usize, to: usize },
    Pause,
    Sound(Sound),
}

#[derive(Debug, Default)]
struct Shared {
    picture: Mutex<Option<Picture>>,
    playing: AtomicBool,
    /// The frame last shown (or about to be).
    position: AtomicUsize,
    error: Mutex<Option<String>>,
}

/// The window's handle on the preview thread. Dropping it ends the thread.
#[derive(Debug)]
pub struct Media {
    tx: Sender<Request>,
    shared: Arc<Shared>,
}

impl Media {
    pub fn start(path: &Path, frames: &Arc<Frames>, ctx: &egui::Context, sound: Sound) -> Self {
        let (path, frames, ctx) = (path.to_owned(), Arc::clone(frames), ctx.clone());
        let (tx, rx) = channel();
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("rc-editor-media".into())
            .spawn(move || {
                let result = Worker::new(
                    &path,
                    frames,
                    ctx.clone(),
                    Arc::clone(&thread_shared),
                    sound,
                )
                .and_then(|mut worker| worker.run(&rx));
                if let Err(e) = result {
                    tracing::error!(error = format!("{e:#}"), "preview failed");
                    *lock(&thread_shared.error) = Some(format!("{e:#}"));
                    thread_shared.playing.store(false, Ordering::Release);
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            *lock(&shared.error) = Some(format!("the preview could not start: {e}"));
        }
        Self { tx, shared }
    }

    fn send(&self, request: Request) {
        if self.tx.send(request).is_err() {
            // The thread ended with an error, which the window already shows.
            tracing::debug!(?request, "preview thread gone; request dropped");
        }
    }

    pub fn show(&self, frame: usize) {
        self.shared.position.store(frame, Ordering::Release);
        self.send(Request::Show(frame));
    }

    pub fn play(&self, from: usize, to: usize) {
        self.shared.playing.store(true, Ordering::Release);
        self.send(Request::Play { from, to });
    }

    pub fn pause(&self) {
        self.shared.playing.store(false, Ordering::Release);
        self.send(Request::Pause);
    }

    pub fn set_sound(&self, sound: Sound) {
        self.send(Request::Sound(sound));
    }

    pub fn take_picture(&self) -> Option<Picture> {
        lock(&self.shared.picture).take()
    }

    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
    }

    pub fn position(&self) -> usize {
        self.shared.position.load(Ordering::Acquire)
    }

    pub fn take_error(&self) -> Option<String> {
        lock(&self.shared.error).take()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the playback clock follows.
enum Clock {
    Sound(Box<Playback>),
    Wall(Instant),
}

struct Worker {
    path: PathBuf,
    frames: Arc<Frames>,
    ctx: egui::Context,
    shared: Arc<Shared>,
    sound: Sound,
    video: VideoReader,
    /// The frame the decoder delivered last, if it is positioned.
    at: Option<usize>,
    /// The frame whose picture the window has.
    shown: Option<usize>,
    _gpu: Option<Gpu>,
    // Declared last: dropped after every Media Foundation object above.
    _mf: MfThread,
}

impl Worker {
    fn new(
        path: &Path,
        frames: Arc<Frames>,
        ctx: egui::Context,
        shared: Arc<Shared>,
        sound: Sound,
    ) -> anyhow::Result<Self> {
        let mf = MfThread::start()?;
        let gpu = Gpu::new()
            .inspect_err(|e| tracing::warn!(error = %e, "no GPU device; decoding in software"))
            .ok();
        let [w, h] = PREVIEW_SIZE;
        let video = match VideoReader::open(path, gpu.as_ref(), w, h) {
            Ok(video) => video,
            Err(e) if gpu.is_some() => {
                tracing::warn!(error = %e, "GPU decoding refused; trying software");
                VideoReader::open(path, None, w, h)?
            }
            Err(e) => return Err(e),
        };
        tracing::info!(size = ?video.size(), gpu = gpu.is_some(), "preview decoder ready");
        Ok(Self {
            path: path.to_owned(),
            frames,
            ctx,
            shared,
            sound,
            video,
            at: None,
            shown: None,
            _gpu: gpu,
            _mf: mf,
        })
    }

    fn run(&mut self, rx: &Receiver<Request>) -> anyhow::Result<()> {
        let mut next = None;
        loop {
            let request = match next.take() {
                Some(r) => r,
                None => match rx.recv() {
                    Ok(r) => r,
                    Err(_) => return Ok(()),
                },
            };
            // Only the newest request matters (a drag sends many).
            let mut request = request;
            loop {
                match rx.try_recv() {
                    Ok(Request::Sound(s)) => self.sound = s,
                    Ok(r) => request = r,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            match request {
                Request::Show(frame) => self.show(frame)?,
                Request::Play { from, to } => next = self.play(from, to, rx)?,
                Request::Pause => {}
                Request::Sound(s) => self.sound = s,
            }
        }
    }

    /// Positions the decoder on `target` and returns its picture, or `None` past the end.
    fn decode_to(&mut self, target: usize) -> anyhow::Result<Option<IMFSample>> {
        let key = self.frames.key_at_or_before(target);
        // Decoding on from where the decoder is costs (target - at) frames, a seek costs
        // (target - key + 1): go on whenever that is not more.
        let go_on = self.at.is_some_and(|at| at < target && at + 1 >= key);
        if !go_on {
            self.video.seek(self.frames.start(key))?;
            self.at = None;
        }
        while let Some((t, sample)) = self.video.next()? {
            let frame = self.frames.frame_at(t + TIME_SLACK);
            self.at = Some(frame);
            if frame >= target {
                return Ok(Some(sample));
            }
        }
        self.at = None;
        Ok(None)
    }

    fn publish(&mut self, frame: usize, sample: &IMFSample) -> anyhow::Result<()> {
        let mut pixels = Vec::new();
        self.video.copy(sample, &mut pixels)?;
        *lock(&self.shared.picture) = Some(Picture {
            frame,
            size: self.video.size(),
            pixels,
        });
        self.shown = Some(frame);
        self.shared.position.store(frame, Ordering::Release);
        self.ctx.request_repaint();
        Ok(())
    }

    fn show(&mut self, frame: usize) -> anyhow::Result<()> {
        let frame = frame.min(self.frames.last_index());
        if self.shown == Some(frame) {
            return Ok(());
        }
        if let Some(sample) = self.decode_to(frame)? {
            let at = self.at.unwrap_or(frame);
            self.publish(at, &sample)?;
        }
        Ok(())
    }

    /// Plays `from..=to` until its end, a pause or another request (returned to be handled).
    fn play(
        &mut self,
        from: usize,
        to: usize,
        rx: &Receiver<Request>,
    ) -> anyhow::Result<Option<Request>> {
        self.shared.playing.store(true, Ordering::Release);
        let result = self.play_inner(from, to, rx);
        self.shared.playing.store(false, Ordering::Release);
        self.ctx.request_repaint();
        result
    }

    fn play_inner(
        &mut self,
        from: usize,
        to: usize,
        rx: &Receiver<Request>,
    ) -> anyhow::Result<Option<Request>> {
        let to = to.min(self.frames.last_index());
        if self.shown != Some(from) {
            match self.decode_to(from)? {
                Some(sample) => self.publish(from, &sample)?,
                None => return Ok(None),
            }
        }
        let begin = self.frames.start(from);
        let end = self.frames.end(to);
        let mut clock = self.start_clock(begin);
        let mut next = from + 1;
        loop {
            match rx.try_recv() {
                Ok(Request::Sound(s)) => {
                    self.sound = s;
                    if let Clock::Sound(p) = &mut clock {
                        p.set_sound(s);
                    }
                }
                Ok(Request::Pause) => return Ok(None),
                Ok(other) => return Ok(Some(other)),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Ok(None),
            }
            let now = match &mut clock {
                Clock::Sound(p) => match p.fill().and_then(|()| p.played()) {
                    Ok(played) => begin + played,
                    Err(e) => {
                        // The device went away: carry on in silence from where it was.
                        tracing::warn!(error = %e, "sound output failed; playing without sound");
                        let here = self.frames.start(next.saturating_sub(1));
                        clock = Clock::Wall(Instant::now() - here.saturating_sub(begin));
                        here
                    }
                },
                Clock::Wall(t0) => begin + t0.elapsed(),
            };
            if now >= end || next > to {
                self.shared.position.store(to, Ordering::Release);
                return Ok(None);
            }
            let due = self.frames.frame_at(now).min(to);
            if due >= next {
                match self.decode_to(due)? {
                    Some(sample) => {
                        let at = self.at.unwrap_or(due);
                        self.publish(at, &sample)?;
                        next = at + 1;
                    }
                    None => return Ok(None),
                }
            }
            let wait = self.frames.start(next).saturating_sub(now);
            std::thread::sleep(wait.clamp(Duration::from_millis(1), PLAY_TICK));
        }
    }

    fn start_clock(&self, begin: Duration) -> Clock {
        let sound = AudioReader::open(&self.path).and_then(|reader| {
            reader
                .map(|r| Playback::start(r, begin, self.sound))
                .transpose()
        });
        match sound {
            Ok(Some(playback)) => Clock::Sound(Box::new(playback)),
            Ok(None) => Clock::Wall(Instant::now()),
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "no sound for playback");
                Clock::Wall(Instant::now())
            }
        }
    }
}
