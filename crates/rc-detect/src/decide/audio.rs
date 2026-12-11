//! Choosing the process whose tree carries the game's sound.

use std::collections::HashMap;

use super::{Assessment, AudioState, Engine, ProcessObs, Veto};

impl Engine {
    /// Picks the process whose tree a process-loopback capture should
    /// include so the game's sound is in it.
    pub(super) fn choose_audio(
        &self,
        game: u32,
        index: &HashMap<u32, &ProcessObs>,
        assessments: &HashMap<u32, Assessment>,
        previous: Option<u32>,
    ) -> (u32, String) {
        let Some(g) = index.get(&game) else {
            return (game, "game process not found".into());
        };
        let family = Self::family_of(g);
        let builtin_veto = |pid: u32| {
            assessments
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
        let mut in_tree = Vec::new();
        let mut outside = Vec::new();
        for p in index.values() {
            let Some(state) = p.audio else { continue };
            if self.descends_from(p.pid, game, index) {
                in_tree.push((p.pid, state));
            } else if !builtin_veto(p.pid)
                && (same_install(p)
                    || orphaned_sibling(p)
                    || ancestors
                        .iter()
                        .any(|a| self.descends_from(p.pid, *a, index)))
            {
                outside.push((p.pid, state));
            }
        }
        let name = |pid: u32| {
            index
                .get(&pid)
                .map_or_else(|| pid.to_string(), |p| format!("{} ({pid})", p.exe_name))
        };
        if outside.is_empty() {
            return if in_tree.is_empty() {
                (
                    game,
                    "no audio session yet; capturing the game's process tree".into(),
                )
            } else {
                (game, "the game's process tree renders the sound".into())
            };
        }
        // Keep the previous choice while it is still valid, so sessions
        // switching between active and idle do not move the capture.
        outside.sort_by_key(|(pid, state)| {
            (Some(*pid) != previous, *state != AudioState::Active, *pid)
        });
        let outside_names: Vec<_> = outside.iter().map(|(pid, _)| name(*pid)).collect();
        if let Some(&ancestor) = ancestors.iter().find(|a| {
            outside
                .iter()
                .all(|(pid, _)| self.descends_from(*pid, **a, index))
        }) {
            return (
                ancestor,
                format!(
                    "sound also comes from {}; capturing the tree of their common parent {}",
                    outside_names.join(", "),
                    name(ancestor)
                ),
            );
        }
        if !in_tree.is_empty() {
            return (
                game,
                format!(
                    "the game renders sound; {} in the game folder also has a session but cannot be captured together with it",
                    outside_names.join(", ")
                ),
            );
        }
        let (pid, _) = outside[0];
        (
            pid,
            format!(
                "the game has no audio session; capturing {} from the game folder",
                name(pid)
            ),
        )
    }
}
