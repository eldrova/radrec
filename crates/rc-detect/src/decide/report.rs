//! The candidate table for diagnostics.

use super::{Candidate, Engine, Poll, Veto};

impl Engine {
    pub(super) fn candidates(&self, poll: &Poll<'_>) -> Vec<Candidate> {
        let obs = poll.obs;
        let active_pid = self.active.as_ref().map(|a| a.pid);
        let since = obs.now.saturating_sub(self.gpu_window());
        let mut rows = Vec::new();
        for p in &obs.processes {
            let a = poll.assessments.get(&p.pid);
            let interesting = p.window.is_some()
                || p.audio.is_some()
                || Some(p.pid) == active_pid
                || a.is_some_and(|a| {
                    a.evidence.is_some() || matches!(a.veto, Some(Veto::UserNever(_)))
                });
            if !interesting {
                continue;
            }
            let t = self.tracked.get(&p.pid);
            let gpu = t.and_then(|t| Self::gpu_mean(t, since));
            let evidence = a.and_then(|a| a.evidence);
            let veto = a.and_then(|a| a.veto.clone());
            let status = if Some(p.pid) == active_pid {
                "ACTIVE".to_owned()
            } else if let Some(v) = &veto {
                format!("vetoed: {v}")
            } else if evidence.is_some() {
                match t.map(|t| self.readiness(p.pid, t, poll)) {
                    Some(Ok(_)) => "ready".to_owned(),
                    Some(Err(why)) => why.to_string(),
                    None => String::new(),
                }
            } else if t.is_some_and(|t| t.demoted) {
                "demoted: stood beside or was replaced by the game of this install".to_owned()
            } else if p.library.is_some() {
                "library match, no main window".to_owned()
            } else {
                "-".to_owned()
            };
            let w = p.window.as_ref();
            rows.push(Candidate {
                pid: p.pid,
                parent_pid: p.parent_pid,
                exe_name: p.exe_name.to_string(),
                exe_path: p.exe_path.clone(),
                title: w.map(|w| w.title.clone()),
                library: p.library.clone(),
                known_game: p.known_game,
                covers_monitor: w.is_some_and(|w| w.covers_monitor),
                minimized: w.is_some_and(|w| w.minimized),
                foreground: obs.foreground_pid == Some(p.pid),
                gpu_3d: gpu.map(|g| g.0),
                gpu_video: gpu.map(|g| g.1),
                audio: p.audio,
                veto,
                evidence,
                status,
            });
        }
        rows.sort_by_key(|c| {
            (
                c.status != "ACTIVE",
                c.evidence.is_none(),
                c.veto.is_some(),
                c.pid,
            )
        });
        rows
    }
}
