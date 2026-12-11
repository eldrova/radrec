//! The candidate table for diagnostics.

use std::collections::HashMap;

use super::{Assessment, Candidate, Engine, GPU_WINDOW, Observation, Veto};

impl Engine {
    pub(super) fn candidates(
        &self,
        obs: &Observation,
        assessments: &HashMap<u32, Assessment>,
    ) -> Vec<Candidate> {
        let active_pid = self.active.as_ref().map(|a| a.pid);
        let mut rows = Vec::new();
        for p in &obs.processes {
            let a = assessments.get(&p.pid);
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
            let gpu = t.and_then(|t| Self::gpu_mean(t, obs.now.saturating_sub(GPU_WINDOW)));
            let evidence = a.and_then(|a| a.evidence);
            let veto = a.and_then(|a| a.veto.clone());
            let status = if Some(p.pid) == active_pid {
                "ACTIVE".to_owned()
            } else if let Some(v) = &veto {
                format!("vetoed: {v}")
            } else if evidence.is_some() {
                match t.map(|t| Self::readiness(t, obs.now)) {
                    Some(Ok(_)) => "ready".to_owned(),
                    Some(Err(why)) => why,
                    None => String::new(),
                }
            } else if p.library.is_some() {
                "library match, no main window".to_owned()
            } else {
                "-".to_owned()
            };
            let w = p.window.as_ref();
            rows.push(Candidate {
                pid: p.pid,
                parent_pid: p.parent_pid,
                exe_name: p.exe_name.clone(),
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
