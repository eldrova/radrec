//! The programs offered by "add from running programs" in the game lists.

/// One entry of "add from running programs".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProgram {
    /// What is added to the list.
    pub exe: String,
    /// What the user sees: the executable and its window title.
    pub label: String,
}

/// Longest window title shown next to an executable name.
const TITLE_CHARS: usize = 40;

/// One entry per executable (the first window wins), labelled with its window title.
fn running_entries(apps: impl IntoIterator<Item = (String, String)>) -> Vec<RunningProgram> {
    let mut entries: Vec<RunningProgram> = Vec::new();
    for (exe, title) in apps {
        let exe = exe.to_lowercase();
        if entries.iter().any(|e| e.exe == exe) {
            continue;
        }
        let title = title.trim();
        let mut shown: String = title.chars().take(TITLE_CHARS).collect();
        if title.chars().count() > TITLE_CHARS {
            shown.push('…');
        }
        let label = if shown.is_empty() {
            exe.clone()
        } else {
            format!("{exe}  —  {shown}")
        };
        entries.push(RunningProgram { exe, label });
    }
    entries
}

/// Programs that have a window right now, as the game detector sees them.
pub fn running_programs() -> Vec<RunningProgram> {
    match rc_detect::list_windowed_apps() {
        Ok(apps) => running_entries(apps.into_iter().map(|app| (app.exe_name, app.title))),
        Err(error) => {
            tracing::warn!(%error, "running programs could not be listed");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[test]
    fn running_programs_are_listed_once_with_their_title() {
        let long = "x".repeat(60);
        let entries = running_entries([
            ("Game.exe".to_owned(), " My Game ".to_owned()),
            ("game.exe".to_owned(), "Second window".to_owned()),
            ("tool.exe".to_owned(), long),
            ("bare.exe".to_owned(), "  ".to_owned()),
        ]);
        let exes: Vec<&str> = entries.iter().map(|e| e.exe.as_str()).collect();
        assert_eq!(exes, ["game.exe", "tool.exe", "bare.exe"]);
        assert_eq!(entries[0].label, "game.exe  —  My Game");
        assert_eq!(
            entries[1].label.chars().count(),
            "tool.exe  —  ".chars().count() + 41
        );
        assert!(entries[1].label.ends_with('…'));
        assert_eq!(entries[2].label, "bare.exe");
    }

    #[test]
    fn the_detector_lists_real_windows() {
        // A desktop session always has some window; every entry must be a usable list item.
        let programs = running_programs();
        assert!(!programs.is_empty());
        for program in &programs {
            assert_eq!(program.exe, program.exe.to_lowercase());
            assert!(
                config::normalize_exe_name(&program.exe).is_some(),
                "{}",
                program.exe
            );
        }
    }
}
