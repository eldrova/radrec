//! What the compressor remembers between runs: `%APPDATA%\RadREC\compressor.toml`, a file
//! of its own so that the compressor never writes the recorder's settings.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "compressor.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// The user ticked "Don't show this again" on the notice about copies for X.
    pub hide_x_notice: bool,
    /// The same for the notice before a general compression (finish in the editor first).
    pub hide_general_notice: bool,
}

/// Where the file is: next to the settings file.
pub fn file() -> Option<PathBuf> {
    match crate::paths::config_file() {
        Ok(config) => Some(config.with_file_name(FILE_NAME)),
        Err(error) => {
            tracing::warn!(%error, "no place for the compressor's preferences");
            None
        }
    }
}

/// The stored preferences; the defaults if there are none or they cannot be read.
pub fn load(path: &Path) -> Prefs {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(%error, "unreadable compressor preferences; using the defaults");
            Prefs::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Prefs::default(),
        Err(error) => {
            tracing::warn!(%error, "compressor preferences could not be read");
            Prefs::default()
        }
    }
}

pub fn save(path: &Path, prefs: Prefs) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = toml::to_string(&prefs).context("serialising the preferences")?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_survive_a_restart_and_a_damaged_file_means_defaults() {
        let dir = std::env::temp_dir().join(format!("rc-compress-prefs-{}", std::process::id()));
        let path = dir.join("sub").join(FILE_NAME);
        assert_eq!(load(&path), Prefs::default());
        assert!(!Prefs::default().hide_x_notice);

        let prefs = Prefs {
            hide_x_notice: true,
            hide_general_notice: false,
        };
        save(&path, prefs).unwrap();
        assert_eq!(load(&path), prefs);

        std::fs::write(&path, "hide_x_notice = maybe").unwrap();
        assert_eq!(load(&path), Prefs::default());
        // A file from a later version with more in it still reads.
        std::fs::write(&path, "hide_x_notice = true\nsomething_new = 3\n").unwrap();
        assert_eq!(load(&path), prefs);
        // The two notices are switched off separately.
        let both = Prefs {
            hide_x_notice: true,
            hide_general_notice: true,
        };
        save(&path, both).unwrap();
        assert_eq!(load(&path), both);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
