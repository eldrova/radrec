//! An open file in the editor: its frames, what is kept of it, the playhead and the decoders
//! that show it.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use super::audio_out::Sound;
use super::backend::MediaIndex;
use super::media::{Media, Picture};
use super::model::{self, Frames, Selection, TimeStyle};
use super::parts::{Added, Ended, Parts, Started};
use super::thumbs::{self, Thumbs};
use super::timeline::{self, Grip};

/// An open file, ready to edit.
pub(super) struct Session {
    pub(super) path: PathBuf,
    pub(super) frames: Arc<Frames>,
    /// What is kept. The grips, the keys and the transport work on its active part.
    pub(super) parts: Parts,
    pub(super) playhead: usize,
    pub(super) style: TimeStyle,
    pub(super) size: [u32; 2],
    pub(super) media: Media,
    pub(super) thumbs: Thumbs,
    pub(super) thumb_textures: Vec<Option<TextureHandle>>,
    pub(super) preview: Option<TextureHandle>,
    pub(super) drag: timeline::Drag,
    pub(super) dragging: Option<Grip>,
    pub(super) layout: Option<timeline::Layout>,
}

impl Session {
    pub(super) fn new(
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
        let parts = Parts::whole(&frames);
        let sel = frames.all();
        let media = Media::start(&path, &frames, ctx, sound);
        media.show(sel.first);
        let thumbs = Thumbs::start(&path, &frames, ctx);
        Ok(Self {
            style: TimeStyle::for_duration(frames.duration()),
            size: [index.width, index.height],
            playhead: sel.first,
            path,
            parts,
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

    pub(super) fn take_pictures(&mut self, ctx: &egui::Context) {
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
    pub(super) fn seek(&mut self, frame: usize) {
        let frame = frame.min(self.frames.last_index());
        if self.media.is_playing() {
            self.media.pause();
        }
        self.playhead = frame;
        self.media.show(frame);
    }

    /// The selected part, if there is one.
    pub(super) fn sel(&self) -> Option<Selection> {
        self.parts.active()
    }

    /// What the transport plays and the keys go to the ends of: the selected part, or the
    /// whole file while no part is selected.
    pub(super) fn range(&self) -> Selection {
        self.sel().unwrap_or(self.frames.all())
    }

    /// Puts the playhead on the start of the selected part, if there is one.
    fn seek_to_part(&mut self) {
        if let Some(sel) = self.sel() {
            self.seek(sel.first);
        }
    }

    pub(super) fn toggle_play(&mut self) {
        if self.media.is_playing() {
            self.media.pause();
            return;
        }
        let sel = self.range();
        let from = if (sel.first..sel.last).contains(&self.playhead) {
            self.playhead
        } else {
            sel.first
        };
        self.playhead = from;
        self.media.play(from, sel.last);
    }

    /// Back to the start of the active part; a playing video plays on from there.
    pub(super) fn restart(&mut self) {
        let sel = self.range();
        if self.media.is_playing() {
            self.playhead = sel.first;
            self.media.play(sel.first, sel.last);
        } else {
            self.seek(sel.first);
        }
    }

    pub(super) fn grip_moved(&mut self, grip: Grip) {
        let Some(sel) = self.sel() else { return };
        self.seek(match grip {
            Grip::Start => sel.first,
            Grip::End => sel.last,
        });
    }

    pub(super) fn reset(&mut self) {
        self.parts = Parts::whole(&self.frames);
        self.seek_to_part();
    }

    /// "Start here": a part starts at the key frame nearest the playhead; see
    /// [`Parts::start_here`].
    pub(super) fn start_at_playhead(&mut self) -> Started {
        let started = self.parts.start_here(&self.frames, self.playhead);
        if started != Started::Added(Added::NoRoom) {
            self.grip_moved(Grip::Start);
        }
        started
    }

    /// "End here": a part ends on the playhead; see [`Parts::end_here`].
    pub(super) fn end_at_playhead(&mut self) -> Ended {
        let ended = self.parts.end_here(&self.frames, self.playhead);
        if ended == Ended::Moved {
            self.grip_moved(Grip::End);
        }
        ended
    }

    /// Keeps another part from the playhead on.
    pub(super) fn add_part(&mut self) -> Added {
        let added = self.parts.add_at(&self.frames, self.playhead);
        if added != Added::NoRoom {
            self.seek_to_part();
        }
        added
    }

    /// Drops the active part, unless it is the only one.
    pub(super) fn remove_part(&mut self) -> bool {
        let removed = self.parts.remove_active();
        if removed {
            self.seek_to_part();
        }
        removed
    }

    /// Moves a grip of the active part with the keyboard.
    pub(super) fn step_grip(&mut self, grip: Grip, step: Step) {
        let f = Arc::clone(&self.frames);
        let Some((sel, (low, high))) = self.sel().zip(self.parts.room(&f)) else {
            return;
        };
        match grip {
            Grip::Start => {
                let first = match step {
                    Step::Back => f.prev_key(sel.first),
                    Step::Forward => f.next_key(sel.first, high),
                    Step::First => f.key_at_or_after(low).unwrap_or(sel.first),
                    Step::Last => f.key_at_or_before(sel.last),
                };
                self.parts.set_first(&f, first);
            }
            Grip::End => {
                let last = match step {
                    // A key press moves the end only: it does not take the start along.
                    Step::Back => sel.last.saturating_sub(1).max(sel.first),
                    Step::Forward => sel.last + 1,
                    Step::First => sel.first,
                    Step::Last => high,
                };
                self.parts.set_last(&f, last);
            }
        }
        self.grip_moved(grip);
    }
}

/// A step of the arrow keys, Home or End.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Back,
    Forward,
    First,
    Last,
}

fn to_image(picture: Picture) -> ColorImage {
    ColorImage::new(picture.size, picture.pixels)
}
