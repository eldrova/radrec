//! Installed-game library: the folders that store clients installed games
//! into, plus Windows' own list of executables it identified as games.
//!
//! That Windows list contributes nothing on the target machine: build
//! 26300 keeps 58 entries under `GameConfigStore\Children`, none of them
//! with a `MatchedExeFullPath`, so [`Library::known_game_exes`] is empty
//! and no executable ever matches it. It is read once per scan (a few
//! dozen registry reads every ten minutes) for the diagnostic note, and
//! costs nothing per poll while it is empty.
//!
//! A scan reads a handful of small files and registry keys (tens of
//! milliseconds); the detector caches the result and rescans rarely.

mod battlenet;
mod epic;
mod steam;
mod uninstall;
pub(crate) mod vdf;
mod xbox;

use std::fmt;
use std::path::{Path, PathBuf};

use crate::sys::registry::{self, Hive};

/// Where a library entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Steam,
    BattleNet,
    Epic,
    Gog,
    Ubisoft,
    Ea,
    Riot,
    Xbox,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Steam => "Steam",
            Source::BattleNet => "Battle.net",
            Source::Epic => "Epic",
            Source::Gog => "GOG",
            Source::Ubisoft => "Ubisoft",
            Source::Ea => "EA",
            Source::Riot => "Riot",
            Source::Xbox => "Xbox",
        })
    }
}

/// One installed game: every executable under `root` belongs to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryGame {
    pub name: String,
    pub root: PathBuf,
    pub source: Source,
    /// The store's id for the game, when it has one (Steam app id, Battle.net
    /// product code, Epic app name).
    pub store_id: String,
    /// Lower-case root with a trailing backslash, for prefix matching.
    root_key: String,
}

/// Result of a library scan.
#[derive(Debug, Clone, Default)]
pub struct Library {
    pub games: Vec<LibraryGame>,
    /// Executables from `HKCU\System\GameConfigStore\Children\*\MatchedExeFullPath`.
    /// Empty on the target machine (its Windows build stores no paths
    /// there); nothing depends on it.
    pub known_game_exes: Vec<PathBuf>,
    known_keys: Vec<String>,
    /// One line per source describing what the scan found or why it found
    /// nothing, for logs and `detect_probe`.
    pub notes: Vec<String>,
}

impl Library {
    /// Builds a library from entries (deduplicated by root, first wins).
    pub(crate) fn from_parts(
        candidates: Vec<(Source, String, String, PathBuf)>,
        known_game_exes: Vec<PathBuf>,
        notes: Vec<String>,
    ) -> Self {
        let mut games: Vec<LibraryGame> = Vec::new();
        for (source, name, store_id, root) in candidates {
            let Some(root_key) = root_key(&root) else {
                continue;
            };
            if games.iter().any(|g| g.root_key == root_key) {
                continue;
            }
            games.push(LibraryGame {
                name,
                root,
                source,
                store_id,
                root_key,
            });
        }
        let known_keys = known_game_exes.iter().map(|p| path_key(p)).collect();
        Self {
            games,
            known_game_exes,
            known_keys,
            notes,
        }
    }

    /// The library game whose folder contains `exe` (the deepest one if
    /// folders nest).
    #[must_use]
    pub fn match_path(&self, exe: &Path) -> Option<&LibraryGame> {
        let key = path_key(exe);
        self.games
            .iter()
            .filter(|g| key.starts_with(&g.root_key))
            .max_by_key(|g| g.root_key.len())
    }

    /// Whether Windows' known-games list contains this executable. Always
    /// `false` on the target machine, where the list holds no paths.
    #[must_use]
    pub fn is_known_game(&self, exe: &Path) -> bool {
        if self.known_keys.is_empty() {
            return false;
        }
        let key = path_key(exe);
        self.known_keys.contains(&key)
    }
}

/// Lower-case, backslash-separated form of a path for comparisons.
pub(crate) fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_lowercase()
        .trim_start_matches("\\\\?\\")
        .to_owned()
}

/// Folder names too generic to be one game's install folder when they sit
/// directly under a drive root.
const GENERIC_TOP_FOLDERS: &[&str] = &[
    "program files",
    "program files (x86)",
    "windows",
    "users",
    "programdata",
    "games",
    "steamlibrary",
    "xboxgames",
    "epic games",
    "gog games",
    "riot games",
    "ea games",
];

/// Prefix-match key for a game root, or `None` when the folder is too
/// broad to identify one game (a drive root, `Program Files`, ...).
fn root_key(root: &Path) -> Option<String> {
    let key = path_key(root);
    let key = key.trim_end_matches('\\');
    let mut parts = key.split('\\').filter(|p| !p.is_empty());
    let drive = parts.next()?;
    if !drive.ends_with(':') {
        return None;
    }
    let first = parts.next()?;
    let depth = 2 + parts.count();
    if depth == 2 && GENERIC_TOP_FOLDERS.contains(&first) {
        return None;
    }
    if key.ends_with("\\steamapps\\common") || key.ends_with("\\steamapps") {
        return None;
    }
    Some(format!("{key}\\"))
}

/// Scans every supported store. Never fails: a store that is missing or
/// unreadable contributes a note instead of games.
#[must_use]
pub fn scan_library() -> Library {
    let mut found = Vec::new();
    let mut notes = Vec::new();
    scan_steam(&mut found, &mut notes);
    scan_battlenet(&mut found, &mut notes);
    scan_epic(&mut found, &mut notes);
    scan_gog_ubisoft(&mut found, &mut notes);
    scan_uninstall_entries(&mut found, &mut notes);
    scan_xbox(&mut found, &mut notes);
    let known = scan_known_games(&mut notes);
    // Only folders that exist identify anything.
    found.retain(|(_, _, _, root): &(Source, String, String, PathBuf)| root.is_dir());
    let library = Library::from_parts(found, known, notes);
    tracing::info!(
        games = library.games.len(),
        known_exes = library.known_game_exes.len(),
        "library scanned"
    );
    library
}

type Found = Vec<(Source, String, String, PathBuf)>;

fn scan_steam(found: &mut Found, notes: &mut Vec<String>) {
    let Some(steam) =
        registry::read_string(Hive::CurrentUser, "Software\\Valve\\Steam", "SteamPath")
    else {
        notes.push("Steam: not installed (no HKCU\\Software\\Valve\\Steam\\SteamPath)".into());
        return;
    };
    let steam = PathBuf::from(steam.replace('/', "\\"));
    let vdf_path = steam.join("steamapps").join("libraryfolders.vdf");
    let vdf_path = if vdf_path.is_file() {
        vdf_path
    } else {
        steam.join("config").join("libraryfolders.vdf")
    };
    let mut libraries = match std::fs::read_to_string(&vdf_path) {
        Ok(text) => steam::parse_library_folders(&text),
        Err(e) => {
            notes.push(format!("Steam: cannot read {}: {e}", vdf_path.display()));
            Vec::new()
        }
    };
    if !libraries.iter().any(|l| path_key(l) == path_key(&steam)) {
        libraries.insert(0, steam);
    }
    let mut apps = 0usize;
    for library in &libraries {
        let Ok(dir) = std::fs::read_dir(library.join("steamapps")) else {
            continue;
        };
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if !(name.starts_with("appmanifest_") && name.ends_with(".acf")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(manifest) = steam::parse_app_manifest(&text) {
                apps += 1;
                let root = steam::install_root(library, &manifest);
                let name = if manifest.fully_installed {
                    manifest.name
                } else {
                    format!("{} (not fully installed)", manifest.name)
                };
                found.push((Source::Steam, name, manifest.app_id, root));
            }
        }
    }
    // Folders under steamapps\common without a manifest (a library whose
    // manifests are elsewhere or being rewritten) still hold games. Added
    // after the manifests, so a manifest's name wins in deduplication.
    let mut orphans = 0usize;
    for library in &libraries {
        let Ok(dir) = std::fs::read_dir(library.join("steamapps").join("common")) else {
            continue;
        };
        for entry in dir.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let has_files = std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some());
            if !has_files
                || steam::NOT_GAME_FOLDERS
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            if found
                .iter()
                .any(|(_, _, _, root)| path_key(root) == path_key(&path))
            {
                continue;
            }
            orphans += 1;
            found.push((Source::Steam, name, String::new(), path));
        }
    }
    notes.push(format!(
        "Steam: {} library folder(s), {apps} app manifest(s), {orphans} folder(s) without a manifest",
        libraries.len()
    ));
}

fn scan_battlenet(found: &mut Found, notes: &mut Vec<String>) {
    let program_data = std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from("C:\\ProgramData"), PathBuf::from);
    let db = program_data
        .join("Battle.net")
        .join("Agent")
        .join("product.db");
    match std::fs::read(&db) {
        Ok(data) => {
            let products = battlenet::parse_product_db(&data);
            notes.push(format!(
                "Battle.net: product.db lists {} game install(s)",
                products.len()
            ));
            for p in products {
                let root = PathBuf::from(&p.install_path);
                let name = root.file_name().map_or_else(
                    || p.product_code.clone(),
                    |n| n.to_string_lossy().into_owned(),
                );
                found.push((Source::BattleNet, name, p.uid, root));
            }
        }
        Err(_) => notes.push(format!("Battle.net: no {}", db.display())),
    }
}

fn scan_epic(found: &mut Found, notes: &mut Vec<String>) {
    let data = registry::read_string(
        Hive::LocalMachine,
        "SOFTWARE\\WOW6432Node\\Epic Games\\EpicGamesLauncher",
        "AppDataPath",
    )
    .map_or_else(
        || PathBuf::from("C:\\ProgramData\\Epic\\EpicGamesLauncher\\Data"),
        PathBuf::from,
    );
    let dir = data.join("Manifests");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        notes.push(format!("Epic: not installed (no {})", dir.display()));
        return;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case("item"))
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(item) = epic::parse_item(&text) {
            count += 1;
            found.push((
                Source::Epic,
                item.display_name,
                item.app_name,
                PathBuf::from(item.install_location),
            ));
        }
    }
    notes.push(format!("Epic: {count} manifest(s)"));
}

fn scan_gog_ubisoft(found: &mut Found, notes: &mut Vec<String>) {
    let gog_key = "SOFTWARE\\WOW6432Node\\GOG.com\\Games";
    let gog = registry::subkey_names(Hive::LocalMachine, gog_key);
    for id in &gog {
        let sub = format!("{gog_key}\\{id}");
        let Some(path) = registry::read_string(Hive::LocalMachine, &sub, "path") else {
            continue;
        };
        let name = registry::read_string(Hive::LocalMachine, &sub, "gameName")
            .or_else(|| registry::read_string(Hive::LocalMachine, &sub, "GAMENAME"))
            .unwrap_or_else(|| id.clone());
        found.push((Source::Gog, name, id.clone(), PathBuf::from(path)));
    }
    notes.push(format!("GOG: {} registry entr(ies)", gog.len()));

    let ubi_key = "SOFTWARE\\WOW6432Node\\Ubisoft\\Launcher\\Installs";
    let ubi = registry::subkey_names(Hive::LocalMachine, ubi_key);
    for id in &ubi {
        let sub = format!("{ubi_key}\\{id}");
        let Some(dir) = registry::read_string(Hive::LocalMachine, &sub, "InstallDir") else {
            continue;
        };
        let root = PathBuf::from(dir.replace('/', "\\"));
        let name = root.components().next_back().map_or_else(
            || id.clone(),
            |c| c.as_os_str().to_string_lossy().into_owned(),
        );
        found.push((Source::Ubisoft, name, id.clone(), root));
    }
    notes.push(format!("Ubisoft: {} registry entr(ies)", ubi.len()));
}

fn scan_uninstall_entries(found: &mut Found, notes: &mut Vec<String>) {
    const KEYS: &[(Hive, &str)] = &[
        (
            Hive::LocalMachine,
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
        (
            Hive::LocalMachine,
            "SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
        (
            Hive::CurrentUser,
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
    ];
    let mut count = 0usize;
    for (hive, key) in KEYS {
        for sub in registry::subkey_names(*hive, key) {
            let path = format!("{key}\\{sub}");
            let read = |value: &str| registry::read_string(*hive, &path, value).unwrap_or_default();
            let entry = uninstall::UninstallEntry {
                display_name: read("DisplayName"),
                publisher: read("Publisher"),
                install_location: read("InstallLocation"),
                uninstall_string: read("UninstallString"),
                key: sub,
            };
            if let Some(game) = uninstall::classify(&entry) {
                count += 1;
                found.push((game.source, game.name, entry.key, PathBuf::from(game.root)));
            }
        }
    }
    notes.push(format!("Uninstall entries: {count} store game(s)"));
}

fn scan_xbox(found: &mut Found, notes: &mut Vec<String>) {
    let mut roots = 0usize;
    let mut games = 0usize;
    for letter in b'C'..=b'Z' {
        let drive = format!("{}:\\", char::from(letter));
        let Ok(data) = std::fs::read(format!("{drive}.GamingRoot")) else {
            continue;
        };
        for rel in xbox::parse_gaming_root(&data) {
            roots += 1;
            let root = PathBuf::from(&drive).join(rel.trim_start_matches('\\'));
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                if xbox::NOT_GAMES
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(&name))
                    || !path.join("Content").is_dir()
                {
                    continue;
                }
                games += 1;
                found.push((Source::Xbox, name.clone(), name, path));
            }
        }
    }
    notes.push(format!(
        "Xbox: {roots} gaming root(s), {games} game folder(s)"
    ));
}

fn scan_known_games(notes: &mut Vec<String>) -> Vec<PathBuf> {
    let key = "System\\GameConfigStore\\Children";
    let children = registry::subkey_names(Hive::CurrentUser, key);
    let mut exes = Vec::new();
    for child in &children {
        if let Some(path) = registry::read_string(
            Hive::CurrentUser,
            &format!("{key}\\{child}"),
            "MatchedExeFullPath",
        ) && !path.is_empty()
        {
            exes.push(PathBuf::from(path));
        }
    }
    notes.push(format!(
        "Windows known games (GameConfigStore): {} entr(ies), {} with MatchedExeFullPath{}",
        children.len(),
        exes.len(),
        if exes.is_empty() {
            " (the known-games rule matches nothing on this system)"
        } else {
            ""
        }
    ));
    exes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Library {
        Library::from_parts(
            vec![
                (
                    Source::Steam,
                    "Cyberpunk 2077".into(),
                    "1091500".into(),
                    PathBuf::from(
                        "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Cyberpunk 2077",
                    ),
                ),
                (
                    Source::Steam,
                    "Dup".into(),
                    "1".into(),
                    PathBuf::from("c:/program files (x86)/steam/steamapps/common/cyberpunk 2077/"),
                ),
                (
                    Source::BattleNet,
                    "World of Warcraft".into(),
                    "wowf".into(),
                    PathBuf::from("C:\\Program Files (x86)\\World of Warcraft"),
                ),
                (
                    Source::Xbox,
                    "Nested".into(),
                    "n".into(),
                    PathBuf::from("C:\\Program Files (x86)\\World of Warcraft\\_classic_"),
                ),
                (
                    Source::Gog,
                    "Too broad".into(),
                    "x".into(),
                    PathBuf::from("D:\\Games"),
                ),
                (
                    Source::Gog,
                    "Drive".into(),
                    "x".into(),
                    PathBuf::from("E:\\"),
                ),
            ],
            vec![PathBuf::from("D:\\Other\\Game.exe")],
            Vec::new(),
        )
    }

    #[test]
    fn dedups_and_drops_broad_roots() {
        let names: Vec<_> = lib().games.iter().map(|g| g.name.clone()).collect();
        assert_eq!(names, vec!["Cyberpunk 2077", "World of Warcraft", "Nested"]);
    }

    #[test]
    fn matches_on_folder_boundary_case_insensitively() {
        let l = lib();
        let hit = l
            .match_path(Path::new(
                "c:\\PROGRAM FILES (X86)\\steam\\steamapps\\common\\Cyberpunk 2077\\bin\\x64\\Cyberpunk2077.exe",
            ))
            .unwrap();
        assert_eq!(hit.name, "Cyberpunk 2077");
        assert!(
            l.match_path(Path::new(
                "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Cyberpunk 2077 Mods\\x.exe"
            ))
            .is_none()
        );
        assert!(
            l.match_path(Path::new("C:\\Program Files (x86)\\Steam\\steam.exe"))
                .is_none()
        );
    }

    #[test]
    fn deepest_root_wins() {
        let l = lib();
        let hit = l
            .match_path(Path::new(
                "C:\\Program Files (x86)\\World of Warcraft\\_classic_\\WowClassic.exe",
            ))
            .unwrap();
        assert_eq!(hit.name, "Nested");
    }

    /// The matching itself, on a hand-made list. The real list is empty
    /// on the target machine (see the module docs).
    #[test]
    fn known_games_exact_match() {
        let l = lib();
        assert!(l.is_known_game(Path::new("d:\\other\\game.EXE")));
        assert!(!l.is_known_game(Path::new("d:\\other\\game2.exe")));
    }

    #[test]
    fn root_key_rules() {
        assert_eq!(root_key(Path::new("D:\\Games")), None);
        assert_eq!(root_key(Path::new("D:\\")), None);
        assert_eq!(root_key(Path::new("relative\\x")), None);
        assert_eq!(
            root_key(Path::new("D:\\Gaming\\Steam Games\\steamapps\\common")),
            None
        );
        assert_eq!(
            root_key(Path::new("D:\\Fortnite")),
            Some("d:\\fortnite\\".into())
        );
        assert_eq!(
            root_key(Path::new("\\\\?\\D:\\Games\\X\\")),
            Some("d:\\games\\x\\".into())
        );
    }

    #[test]
    fn empty_known_games_list_matches_nothing() {
        let l = Library::from_parts(Vec::new(), Vec::new(), Vec::new());
        assert!(l.known_game_exes.is_empty());
        assert!(!l.is_known_game(Path::new("d:\\other\\game.exe")));
    }
}
