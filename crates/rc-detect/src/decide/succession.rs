//! Who is the game over time: the exit of the game, hand-overs inside
//! one install, switches between games, re-entry after an exit and the
//! first selection. The rules are described in the parent module.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::audio::AudioWhy;
use super::verdict::Proof;
use super::{
    Active, Departed, Engine, Evidence, HANDOVER_SLACK, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
    Observation, Poll, ProcessObs, REENTRY_GRACE, SWITCH_HOLD, Veto, WindowObs,
};
use crate::Game;

/// A window that exists for the user: big enough, or minimised (an iconic
/// window reports a 160x28 rectangle, which says nothing about its size).
pub(super) fn is_real_window(w: &WindowObs) -> bool {
    w.minimized
        || w.covers_monitor
        || (w.width >= MIN_WINDOW_WIDTH && w.height >= MIN_WINDOW_HEIGHT)
}

impl Engine {
    /// When the game's process is gone: report nothing for it any more,
    /// remember it for [`REENTRY_GRACE`], and demote the processes of its
    /// install that merely stood beside it.
    pub(super) fn note_exit(&mut self, obs: &Observation, index: &HashMap<u32, &ProcessObs>) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let alive = index
            .get(&active.pid)
            .is_some_and(|p| p.exe_name.eq_ignore_ascii_case(&active.exe_name));
        if alive {
            return;
        }
        let now = obs.now;
        let last_alive = self.last_poll.unwrap_or(now);
        let game_front = self
            .tracked
            .get(&active.pid)
            .and_then(|t| t.last_foreground);
        let mut successor: Option<(Duration, u32)> = None;
        for p in &obs.processes {
            if p.pid == active.pid {
                continue;
            }
            let Some(t) = self.tracked.get_mut(&p.pid) else {
                continue;
            };
            let Some((evidence, since)) = t.qualify else {
                continue;
            };
            let strong = matches!(evidence, Evidence::Library(_) | Evidence::KnownGame);
            if !strong
                || !t.exe_name.eq_ignore_ascii_case(&p.exe_name)
                || Self::family_of(p) != active.family
            {
                continue;
            }
            // The user was in it more recently than in the game that just
            // exited: a hand-over was under way, so it may succeed it.
            if let Some(front) = t.last_foreground
                && game_front.is_none_or(|g| front > g)
            {
                if successor.is_none_or(|(at, _)| front > at) {
                    successor = Some((front, p.pid));
                }
                continue;
            }
            if last_alive.saturating_sub(since) >= evidence.hold() {
                tracing::info!(
                    pid = p.pid,
                    exe = %p.exe_name,
                    game = %active.exe_name,
                    "stood beside the game that exited; demoted"
                );
                t.demoted = true;
            }
        }
        tracing::info!(pid = active.pid, exe = %active.exe_name, "game exited");
        self.departed = Some(Departed {
            family: active.family.clone(),
            exe_name: active.exe_name.clone(),
            at: now,
            last_alive,
            successor: successor.map(|(_, pid)| pid),
            plain: !active.ambiguous_name,
        });
        self.active = None;
        self.front_epoch = now;
    }

    /// The reason text for the rule that makes `p` the game.
    fn detail(&self, p: &ProcessObs, evidence: Evidence, proof: Proof) -> String {
        match evidence {
            Evidence::UserList => {
                let entry = self
                    .always
                    .find(&p.exe_name, p.exe_path.as_deref())
                    .unwrap_or_default();
                format!("on your always-a-game list (\"{entry}\")")
            }
            Evidence::Library(_) => p.library.as_ref().map_or_else(
                || evidence.to_string(),
                |lib| {
                    format!(
                        "{} library: \"{}\" ({})",
                        lib.source,
                        lib.name,
                        lib.root.display()
                    )
                },
            ),
            Evidence::KnownGame => "Windows lists this executable as a game".to_owned(),
            Evidence::Behaviour => proof.to_string(),
        }
    }

    fn make_active(&mut self, p: &ProcessObs, evidence: Evidence, reason: String, poll: &Poll<'_>) {
        let name = p
            .library
            .as_ref()
            .map(|l| l.name.clone())
            .or_else(|| {
                p.window
                    .as_ref()
                    .map(|w| w.title.trim().to_owned())
                    .filter(|t| !t.is_empty())
            })
            .unwrap_or_else(|| {
                Path::new(&*p.exe_name).file_stem().map_or_else(
                    || p.exe_name.to_string(),
                    |s| s.to_string_lossy().into_owned(),
                )
            });
        let exe_path = p
            .exe_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(&*p.exe_name));
        tracing::info!(pid = p.pid, exe = %exe_path.display(), %reason, "game selected");
        let audio_why = AudioWhy::Unknown;
        self.active = Some(Active {
            pid: p.pid,
            exe_name: p.exe_name.clone(),
            family: Self::family_of(p),
            audio_why,
            game: Game {
                pid: p.pid,
                exe_path,
                name,
                audio_pid: p.pid,
                evidence,
                reason: format!("{reason}; audio: {}", audio_why.describe(p.pid, poll)),
            },
            base_reason: reason,
            since: poll.obs.now,
            ambiguous_name: poll
                .assessments
                .get(&p.pid)
                .is_some_and(|a| a.ambiguous.is_some()),
        });
        self.front_epoch = poll.obs.now;
    }

    /// While the game runs: the never-list, a hand-over to another process
    /// of the same game, or a switch to a different game.
    pub(super) fn update_active(&mut self, poll: &Poll<'_>, ready: &[(u32, Proof)]) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let active_pid = active.pid;
        if let Some(Veto::UserNever(entry)) = poll
            .assessments
            .get(&active_pid)
            .and_then(|a| a.veto.as_ref())
        {
            tracing::info!(pid = active_pid, %entry, "active game is on the never list now");
            self.active = None;
            self.front_epoch = poll.obs.now;
            return;
        }
        let fg = poll.obs.foreground_pid;
        let active_front = self
            .tracked
            .get(&active_pid)
            .and_then(|t| t.last_foreground);
        let active_window = poll
            .index
            .get(&active_pid)
            .and_then(|p| p.window.as_ref())
            .is_some_and(is_real_window);
        let mut active_audible: Option<bool> = None;
        let mut takeover: Option<(&ProcessObs, Evidence, String, bool)> = None;
        for &(pid, proof) in ready {
            if pid == active_pid {
                continue;
            }
            let (Some(p), Some(evidence)) = (poll.index.get(&pid), poll.evidence(pid)) else {
                continue;
            };
            let related = Self::family_of(p) == active.family
                || self.descends_from(pid, active_pid, &poll.index);
            let switched = fg == Some(pid) && self.front_time(pid) >= SWITCH_HOLD;
            let handed_over = related && {
                // Same game, better process: the launcher handed over.
                let qualified = self.tracked.get(&pid).and_then(|t| t.qualify);
                let took_focus = fg == Some(pid)
                    && active_front
                        .is_none_or(|t| qualified.is_some_and(|(_, s)| t < s + HANDOVER_SLACK));
                let shows = p.window.as_ref().is_some_and(|w| !w.minimized);
                let outranks = active.ambiguous_name
                    && poll
                        .assessments
                        .get(&pid)
                        .is_some_and(|a| a.ambiguous.is_none());
                took_focus || (!active_window && shows) || outranks
            };
            if !handed_over && !switched {
                continue;
            }
            // Within one install the process that makes the sound is the
            // game: it is not replaced by a silent window next to it.
            if related
                && *active_audible.get_or_insert_with(|| self.tree_audible(active_pid, poll))
                && !self.tree_audible(pid, poll)
            {
                continue;
            }
            let detail = self.detail(p, evidence, proof);
            let reason = if handed_over {
                format!("{detail}; replaced {} of the same game", active.exe_name)
            } else {
                format!(
                    "{detail}; you switched to it from {} for {} s",
                    active.exe_name,
                    SWITCH_HOLD.as_secs()
                )
            };
            takeover = Some((p, evidence, reason, related));
            break;
        }
        if let Some((p, evidence, reason, related)) = takeover {
            if related && let Some(t) = self.tracked.get_mut(&active_pid) {
                t.demoted = true;
            }
            self.make_active(p, evidence, reason, poll);
        }
    }

    /// Within [`REENTRY_GRACE`] of the game's exit, a process of its
    /// install that appeared after it was gone becomes the game at once.
    /// Strong evidence needs no hold here; behaviour still has to be ready
    /// (its GPU test), or a menu-only window would inherit the game.
    pub(super) fn reenter(&mut self, poll: &Poll<'_>, ready: &[(u32, Proof)]) {
        let Some(departed) = self.departed.as_ref() else {
            return;
        };
        let gone = poll.obs.now.saturating_sub(departed.at);
        if gone > REENTRY_GRACE {
            return;
        }
        let heir = poll
            .obs
            .processes
            .iter()
            .filter_map(|p| {
                let evidence = poll.evidence(p.pid)?;
                let t = self.tracked.get(&p.pid)?;
                let new = t.first_seen > departed.last_alive || departed.successor == Some(p.pid);
                if !new || t.demoted {
                    return None;
                }
                let proof = match ready.iter().find(|(pid, _)| *pid == p.pid) {
                    Some((_, proof)) => *proof,
                    None if evidence == Evidence::Behaviour => return None,
                    None => Proof::Held,
                };
                (Self::family_of(p) == departed.family).then_some((p, evidence, proof))
            })
            .min_by_key(|(p, e, _)| (e.rank(), p.pid));
        if let Some((p, evidence, proof)) = heir {
            let reason = format!(
                "{}; took over from {} {:.0} s after it exited",
                self.detail(p, evidence, proof),
                departed.exe_name,
                gone.as_secs_f32()
            );
            self.make_active(p, evidence, reason, poll);
        }
    }

    pub(super) fn select(&mut self, poll: &Poll<'_>, ready: &[(u32, Proof)]) {
        let key = |pid: u32, e: Evidence| {
            let t = self.tracked.get(&pid);
            (
                std::cmp::Reverse(t.and_then(|t| t.last_foreground)),
                e.rank(),
                t.map(|t| t.first_seen),
                pid,
            )
        };
        let mut ranked: Vec<(u32, Evidence, Proof)> = ready
            .iter()
            .filter_map(|(pid, proof)| poll.evidence(*pid).map(|e| (*pid, e, *proof)))
            .collect();
        ranked.sort_by_key(|(pid, e, _)| key(*pid, *e));
        let Some(&(pid, evidence, proof)) = ranked.first() else {
            return;
        };
        let Some(p) = poll.index.get(&pid) else {
            return;
        };
        let mut reason = self.detail(p, evidence, proof);
        if ranked.len() > 1 {
            let others: Vec<_> = ranked
                .iter()
                .skip(1)
                .map(|(pid, _, _)| poll.name(*pid))
                .collect();
            reason.push_str("; chosen over ");
            reason.push_str(&others.join(", "));
            reason.push_str(" because it was in the foreground most recently");
        }
        self.make_active(p, evidence, reason, poll);
    }
}
