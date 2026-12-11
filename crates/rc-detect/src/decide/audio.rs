//! Choosing the process whose tree carries the game's sound.
//!
//! Process-loopback capture takes one process id and records that process
//! and its descendants, nothing else. So the choice is one root:
//!
//! 1. The game itself whenever its own tree is playing. A launcher or
//!    helper is never the root while the game makes sound.
//! 2. Otherwise, when a related process (same install, a sibling under the
//!    same launcher) is *playing*, the nearest in-folder parent that covers
//!    it together with the game, or that process itself. An idle session
//!    never widens the capture.
//! 3. A widened choice is kept while its source still has a session, so a
//!    pause does not move the capture back and forth.

use super::{AudioState, Engine, Poll, ProcessObs, Veto};

/// Why the audio process was chosen. Compared between polls so the reason
/// text is rebuilt only when the choice changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AudioWhy {
    /// Audio sessions were not read yet.
    Unknown,
    /// Nothing of the game has a session.
    Silent,
    /// The game's own tree is playing.
    OwnTree,
    /// The game's own tree has a session, idle now; nothing related plays.
    OwnIdle,
    /// `source` plays (or did, while the choice is kept); capturing the
    /// parent it shares with the game.
    Parent { source: u32 },
    /// The chosen process itself plays (or did); it shares no in-folder
    /// parent with the game.
    Related,
}

impl AudioWhy {
    pub(super) fn describe(self, audio_pid: u32, poll: &Poll<'_>) -> String {
        match self {
            AudioWhy::Unknown => {
                "audio sessions not read yet; capturing the game's process tree".into()
            }
            AudioWhy::Silent => "no audio session yet; capturing the game's process tree".into(),
            AudioWhy::OwnTree => "the game's process tree renders the sound".into(),
            AudioWhy::OwnIdle => {
                "the game's process tree has an idle audio session; capturing it".into()
            }
            AudioWhy::Parent { source } => format!(
                "the game is silent and {} renders sound; capturing the tree of their common parent {}",
                poll.name(source),
                poll.name(audio_pid)
            ),
            AudioWhy::Related => format!(
                "the game has no active audio session; capturing {} from the game folder",
                poll.name(audio_pid)
            ),
        }
    }
}

impl Engine {
    /// Re-evaluates the audio process of the active game and rebuilds the
    /// reason text when the choice changed.
    pub(super) fn update_audio(&mut self, poll: &Poll<'_>) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let game = active.pid;
        if !poll.index.contains_key(&game) {
            return;
        }
        let previous = active.game.audio_pid;
        let (audio_pid, why) = if poll.obs.audio_sampled {
            self.choose_audio(game, poll, previous)
        } else if poll.index.contains_key(&previous) {
            (previous, active.audio_why)
        } else {
            // The process captured so far is gone; the game's own tree is
            // the safe target until sessions are read again.
            (game, AudioWhy::Unknown)
        };
        if let Some(active) = self.active.as_mut()
            && (audio_pid != active.game.audio_pid || why != active.audio_why)
        {
            active.game.audio_pid = audio_pid;
            active.audio_why = why;
            active.game.reason = format!(
                "{}; audio: {}",
                active.base_reason,
                why.describe(audio_pid, poll)
            );
        }
    }

    /// Picks the process whose tree a process-loopback capture should
    /// include so the game's sound is in it.
    fn choose_audio(&self, game: u32, poll: &Poll<'_>, previous: u32) -> (u32, AudioWhy) {
        let index = &poll.index;
        let Some(g) = index.get(&game) else {
            return (game, AudioWhy::Unknown);
        };
        let family = Self::family_of(g);
        let builtin_veto = |pid: u32| {
            poll.assessments
                .get(&pid)
                .and_then(|a| a.veto.as_ref())
                .is_some_and(|v| {
                    matches!(
                        v,
                        Veto::Builtin(_) | Veto::System | Veto::SelfProcess | Veto::UserNever(_)
                    )
                })
        };
        // Parents of the game that belong to the same game (same folder),
        // nearest first. Steam, explorer and other launchers end the chain.
        let mut ancestors = Vec::new();
        let (mut child, mut ancestor) = (game, g.parent_pid);
        for _ in 0..16 {
            if ancestor == 0 || !self.parent_is_plausible(child, ancestor) {
                break;
            }
            let Some(a) = index.get(&ancestor) else { break };
            if Self::family_of(a) != family || builtin_veto(ancestor) {
                break;
            }
            ancestors.push(ancestor);
            child = ancestor;
            ancestor = a.parent_pid;
        }
        // Other processes count as the game's only when related to it: a
        // descendant of one of those parents, or (for store games) inside the
        // same install folder. Sharing a plain folder is not enough.
        let same_install = |p: &ProcessObs| {
            g.library.is_some()
                && p.library.as_ref().map(|l| &l.root) == g.library.as_ref().map(|l| &l.root)
        };
        // Children of the same launcher that has already exited: the parent
        // pid is gone, but both still name it.
        let orphaned_sibling = |p: &ProcessObs| {
            g.parent_pid != 0
                && p.parent_pid == g.parent_pid
                && !index.contains_key(&g.parent_pid)
                && Self::family_of(p) == family
        };
        let mut own_playing = false;
        let mut own_session = false;
        // Related sessions outside the game's tree: (pid, playing).
        let mut outside: Vec<(u32, bool)> = Vec::new();
        for p in &poll.obs.processes {
            let Some(state) = p.audio else { continue };
            let playing = state == AudioState::Active;
            if self.descends_from(p.pid, game, index) {
                own_session = true;
                own_playing |= playing;
            } else if !builtin_veto(p.pid)
                && (same_install(p)
                    || orphaned_sibling(p)
                    || ancestors
                        .iter()
                        .any(|a| self.descends_from(p.pid, *a, index)))
            {
                outside.push((p.pid, playing));
            }
        }
        if own_playing {
            return (game, AudioWhy::OwnTree);
        }
        // Whether capturing `root` includes the session of `source`.
        let covers = |root: u32, source: u32| {
            root == source || (ancestors.contains(&root) && self.descends_from(source, root, index))
        };
        let why_for = |root: u32, source: u32| {
            if root == source {
                AudioWhy::Related
            } else {
                AudioWhy::Parent { source }
            }
        };
        let playing = || outside.iter().filter(|(_, p)| *p).map(|(pid, _)| *pid);
        // Keep the widened choice while it still covers a playing source,
        // or, when nothing related plays, any source at all.
        if previous != game {
            let kept = playing().find(|s| covers(previous, *s)).or_else(|| {
                playing()
                    .next()
                    .is_none()
                    .then(|| {
                        outside
                            .iter()
                            .map(|(pid, _)| *pid)
                            .find(|s| covers(previous, *s))
                    })
                    .flatten()
            });
            if let Some(source) = kept {
                return (previous, why_for(previous, source));
            }
        }
        let Some(source) = playing().min() else {
            return if own_session {
                (game, AudioWhy::OwnIdle)
            } else {
                (game, AudioWhy::Silent)
            };
        };
        let root = ancestors
            .iter()
            .copied()
            .find(|a| playing().all(|s| self.descends_from(s, *a, index)))
            .unwrap_or(source);
        (root, why_for(root, source))
    }
}
