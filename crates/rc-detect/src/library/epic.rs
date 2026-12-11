//! Epic Games Launcher: one JSON `*.item` manifest per install in
//! `%ProgramData%\Epic\EpicGamesLauncher\Data\Manifests`.
//!
//! Only a few string fields are needed, so this reads them with a small
//! JSON string scanner instead of pulling in a JSON library.

/// One installed Epic app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpicItem {
    pub display_name: String,
    pub install_location: String,
    pub app_name: String,
}

/// Parses an Epic `.item` manifest. Returns `None` when the install
/// location is missing or the manifest marks the install incomplete.
pub(crate) fn parse_item(text: &str) -> Option<EpicItem> {
    let install_location = json_string_field(text, "InstallLocation")?;
    if install_location.is_empty() {
        return None;
    }
    if json_literal_field(text, "bIsIncompleteInstall") == Some("true") {
        return None;
    }
    let app_name = json_string_field(text, "AppName").unwrap_or_default();
    let display_name = json_string_field(text, "DisplayName")
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| app_name.clone());
    Some(EpicItem {
        display_name,
        install_location: install_location.replace('/', "\\"),
        app_name,
    })
}

/// Position just after `"key"` followed by optional whitespace and a colon.
fn find_value_start(text: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\"");
    let mut from = 0;
    while let Some(found) = text.get(from..)?.find(&needle) {
        let after = from + found + needle.len();
        let rest = text.get(after..)?;
        let trimmed = rest.trim_start();
        if let Some(value) = trimmed.strip_prefix(':') {
            let value_start = text.len() - value.len();
            let skipped = value.len() - value.trim_start().len();
            return Some(value_start + skipped);
        }
        from = after;
    }
    None
}

/// The string value of the first `"key": "..."` in `text`, unescaped.
pub(crate) fn json_string_field(text: &str, key: &str) -> Option<String> {
    let start = find_value_start(text, key)?;
    let mut chars = text.get(start..)?.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// A bare literal value (`true`, `false`, a number) for `key`.
fn json_literal_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = find_value_start(text, key)?;
    let rest = text.get(start..)?;
    let end = rest
        .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
        .unwrap_or(rest.len());
    rest.get(..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: &str = r#"{
	"FormatVersion": 0,
	"bIsIncompleteInstall": false,
	"LaunchExecutable": "FortniteGame/Binaries/Win64/FortniteLauncher.exe",
	"DisplayName": "Fortnite \u00ae \"Battle\"",
	"InstallLocation": "C:\\Program Files\\Epic Games\\Fortnite",
	"AppName" : "Fortnite"
}"#;

    #[test]
    fn parses_item() {
        let item = parse_item(ITEM).unwrap();
        assert_eq!(item.display_name, "Fortnite \u{ae} \"Battle\"");
        assert_eq!(
            item.install_location,
            "C:\\Program Files\\Epic Games\\Fortnite"
        );
        assert_eq!(item.app_name, "Fortnite");
    }

    #[test]
    fn incomplete_install_is_skipped() {
        let text = ITEM.replace(
            "\"bIsIncompleteInstall\": false",
            "\"bIsIncompleteInstall\": true",
        );
        assert_eq!(parse_item(&text), None);
    }

    #[test]
    fn missing_location_is_skipped() {
        assert_eq!(parse_item("{\"DisplayName\": \"X\"}"), None);
        assert_eq!(parse_item("not json"), None);
    }

    #[test]
    fn key_text_inside_a_value_is_not_a_key() {
        let text = r#"{"A": "\"InstallLocation\"", "InstallLocation": "D:/G"}"#;
        assert_eq!(parse_item(text).unwrap().install_location, "D:\\G");
    }

    #[test]
    fn display_name_falls_back_to_app_name() {
        let item = parse_item(r#"{"InstallLocation": "D:\\X", "AppName": "Sugar"}"#).unwrap();
        assert_eq!(item.display_name, "Sugar");
    }
}
