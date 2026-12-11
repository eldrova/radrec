//! Steam: `libraryfolders.vdf` lists library roots, and every
//! `steamapps\appmanifest_<id>.acf` names one installed app.

use std::path::{Path, PathBuf};

use super::vdf;

/// App ids that Steam installs alongside games but that are not games.
const NOT_GAMES: &[&str] = &[
    "228980", // Steamworks Common Redistributables
    "1070560", "1391110", "1628350", // Steam Linux Runtime variants
    "1493710", "2180100", "1887720", // Proton builds
    "250820",  // SteamVR
];

/// Folders under `steamapps\common` that hold tools, not games.
pub(crate) const NOT_GAME_FOLDERS: &[&str] = &[
    "Steamworks Shared",
    "SteamVR",
    "Steam Controller Configs",
    "SteamLinuxRuntime",
    "SteamLinuxRuntime_soldier",
    "SteamLinuxRuntime_sniper",
];

/// One app manifest's useful fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppManifest {
    pub app_id: String,
    pub name: String,
    pub install_dir: String,
    pub fully_installed: bool,
}

/// Library root folders from `libraryfolders.vdf`, both the current format
/// (`"0" { "path" "..." }`) and the pre-2021 format (`"1" "D:\\Games"`).
pub(crate) fn parse_library_folders(text: &str) -> Vec<PathBuf> {
    let doc = vdf::parse(text);
    let Some(root) = doc
        .get("libraryfolders")
        .or_else(|| doc.get("LibraryFolders"))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, value) in root.children() {
        if !key.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let path = match value {
            vdf::Vdf::Str(path) => Some(path.as_str()),
            vdf::Vdf::Obj(_) => value.get_str("path"),
        };
        if let Some(path) = path.filter(|p| !p.is_empty()) {
            out.push(PathBuf::from(path));
        }
    }
    out
}

/// Parses an `appmanifest_*.acf`. Returns `None` for non-games and for
/// manifests that lack the fields needed to locate the install.
pub(crate) fn parse_app_manifest(text: &str) -> Option<AppManifest> {
    let doc = vdf::parse(text);
    let state = doc.get("AppState")?;
    let app_id = state.get_str("appid")?.to_owned();
    if NOT_GAMES.contains(&app_id.as_str()) {
        return None;
    }
    let install_dir = state.get_str("installdir")?.to_owned();
    if install_dir.is_empty() {
        return None;
    }
    let name = state
        .get_str("name")
        .filter(|n| !n.is_empty())
        .unwrap_or(&install_dir)
        .to_owned();
    // StateFlags bit 2 (value 4) is "fully installed".
    let flags: u32 = state
        .get_str("StateFlags")
        .and_then(|f| f.parse().ok())
        .unwrap_or(0);
    Some(AppManifest {
        app_id,
        name,
        install_dir,
        fully_installed: flags & 4 != 0,
    })
}

/// Install folder for a manifest found in `library`.
pub(crate) fn install_root(library: &Path, manifest: &AppManifest) -> PathBuf {
    library
        .join("steamapps")
        .join("common")
        .join(&manifest.install_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARY_FOLDERS: &str = r#""libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
		"apps"
		{
			"228980"		"157925367"
			"1091500"		"81445041657"
		}
	}
	"1"
	{
		"path"		"D:\\Gaming\\Steam Games"
		"apps"
		{
			"1364780"		"114550564954"
		}
	}
}
"#;

    #[test]
    fn library_folders_current_format() {
        assert_eq!(
            parse_library_folders(LIBRARY_FOLDERS),
            vec![
                PathBuf::from("C:\\Program Files (x86)\\Steam"),
                PathBuf::from("D:\\Gaming\\Steam Games"),
            ]
        );
    }

    #[test]
    fn library_folders_legacy_format() {
        let text = "\"LibraryFolders\"\n{\n\t\"TimeNextStatsReport\"\t\t\"1\"\n\t\"ContentStatsID\"\t\t\"2\"\n\t\"1\"\t\t\"E:\\\\SteamLibrary\"\n}\n";
        assert_eq!(
            parse_library_folders(text),
            vec![PathBuf::from("E:\\SteamLibrary")]
        );
    }

    #[test]
    fn library_folders_garbage() {
        assert!(parse_library_folders("not a vdf").is_empty());
    }

    #[test]
    fn app_manifest_game() {
        let text = r#""AppState"
{
	"appid"		"1091500"
	"Universe"		"1"
	"LauncherPath"		"C:\\Program Files (x86)\\Steam\\steam.exe"
	"name"		"Cyberpunk 2077"
	"StateFlags"		"4"
	"installdir"		"Cyberpunk 2077"
	"InstalledDepots"
	{
		"1091501"
		{
			"manifest"		"8257246828900712620"
		}
	}
}"#;
        let m = parse_app_manifest(text).unwrap();
        assert_eq!(m.app_id, "1091500");
        assert_eq!(m.name, "Cyberpunk 2077");
        assert_eq!(m.install_dir, "Cyberpunk 2077");
        assert!(m.fully_installed);
        assert_eq!(
            install_root(Path::new("D:\\Lib"), &m),
            PathBuf::from("D:\\Lib\\steamapps\\common\\Cyberpunk 2077")
        );
    }

    #[test]
    fn app_manifest_redistributable_is_skipped() {
        let text = "\"AppState\" { \"appid\" \"228980\" \"name\" \"Steamworks Common Redistributables\" \"installdir\" \"Steamworks Shared\" \"StateFlags\" \"4\" }";
        assert_eq!(parse_app_manifest(text), None);
    }

    #[test]
    fn app_manifest_partial_install_and_missing_fields() {
        let text = "\"AppState\" { \"appid\" \"5\" \"installdir\" \"X\" \"StateFlags\" \"1026\" }";
        let m = parse_app_manifest(text).unwrap();
        assert!(!m.fully_installed);
        assert_eq!(m.name, "X");
        assert_eq!(parse_app_manifest("\"AppState\" { \"appid\" \"5\" }"), None);
    }
}
