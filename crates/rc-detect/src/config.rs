//! User configuration and list matching.

use std::path::Path;
use std::time::Duration;

/// Shortest poll interval accepted; shorter values are raised to this.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Longest poll interval accepted; longer values are lowered to this.
pub const MAX_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// What the user can change.
///
/// List entries are either an executable file name (`game.exe`, or `game`
/// without the extension) or a full path (anything containing `\` or `/`).
/// Matching ignores case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectorConfig {
    /// Programs that are always the game while they run. Wins over every
    /// other rule except `never_game`.
    pub always_game: Vec<String>,
    /// Programs that are never the game. Wins over everything.
    pub never_game: Vec<String>,
    /// How often the detector samples the system. Clamped to
    /// [`MIN_POLL_INTERVAL`]..=[`MAX_POLL_INTERVAL`].
    pub poll_interval: Duration,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            always_game: Vec::new(),
            never_game: Vec::new(),
            poll_interval: Duration::from_secs(1),
        }
    }
}

impl DetectorConfig {
    pub(crate) fn clamped_interval(&self) -> Duration {
        self.poll_interval
            .clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL)
    }
}

/// A compiled always/never list.
#[derive(Debug, Clone, Default)]
pub(crate) struct ListMatcher {
    names: Vec<String>,
    paths: Vec<String>,
}

impl ListMatcher {
    pub(crate) fn new(entries: &[String]) -> Self {
        let mut names = Vec::new();
        let mut paths = Vec::new();
        for entry in entries {
            let e = entry
                .trim()
                .trim_matches('"')
                .replace('/', "\\")
                .to_lowercase();
            if e.is_empty() {
                continue;
            }
            if e.contains('\\') {
                paths.push(e);
            } else {
                names.push(e);
            }
        }
        Self { names, paths }
    }

    /// The entry that matches this process, if any.
    pub(crate) fn find(&self, exe_name: &str, exe_path: Option<&Path>) -> Option<&str> {
        if self.names.is_empty() && self.paths.is_empty() {
            return None;
        }
        let name = exe_name.to_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        if let Some(hit) = self.names.iter().find(|n| **n == name || **n == stem) {
            return Some(hit);
        }
        let path = crate::library::path_key(exe_path?);
        self.paths.iter().find(|p| **p == path).map(String::as_str)
    }

    /// Whether a full-path entry could match a process with this file name,
    /// so its path is worth looking up.
    pub(crate) fn may_need_path(&self, exe_name: &str) -> bool {
        if self.paths.is_empty() {
            return false;
        }
        let name = exe_name.to_lowercase();
        self.paths
            .iter()
            .any(|p| p.rsplit('\\').next().is_some_and(|f| f == name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(entries: &[&str]) -> ListMatcher {
        ListMatcher::new(&entries.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn name_entries_ignore_case_and_extension() {
        let list = m(&["Game.EXE", "other", "  "]);
        assert_eq!(list.find("game.exe", None), Some("game.exe"));
        assert_eq!(list.find("OTHER.exe", None), Some("other"));
        assert_eq!(list.find("gamex.exe", None), None);
    }

    #[test]
    fn path_entries_need_the_full_path() {
        let list = m(&["\"D:/Games/X/x.exe\""]);
        assert_eq!(list.find("x.exe", None), None);
        assert_eq!(
            list.find("x.exe", Some(Path::new("d:\\games\\x\\X.exe"))),
            Some("d:\\games\\x\\x.exe")
        );
        assert_eq!(
            list.find("x.exe", Some(Path::new("d:\\games\\y\\x.exe"))),
            None
        );
        assert!(list.may_need_path("X.exe"));
        assert!(!list.may_need_path("y.exe"));
    }

    #[test]
    fn interval_is_clamped() {
        let mut c = DetectorConfig {
            poll_interval: Duration::ZERO,
            ..DetectorConfig::default()
        };
        assert_eq!(c.clamped_interval(), MIN_POLL_INTERVAL);
        c.poll_interval = Duration::from_secs(60);
        assert_eq!(c.clamped_interval(), MAX_POLL_INTERVAL);
    }
}
