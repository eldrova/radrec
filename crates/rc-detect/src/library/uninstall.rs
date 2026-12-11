//! Windows "Apps & features" uninstall entries. Several stores register
//! every game they install there with a recognisable uninstaller, which
//! gives the install folder without parsing the store's own database.

use super::Source;

/// The registry values of one uninstall entry that matter here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UninstallEntry {
    pub key: String,
    pub display_name: String,
    pub publisher: String,
    pub install_location: String,
    pub uninstall_string: String,
}

/// A game found in an uninstall entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UninstallGame {
    pub source: Source,
    pub name: String,
    pub root: String,
}

/// Decides whether an uninstall entry is a store-installed game.
pub(crate) fn classify(entry: &UninstallEntry) -> Option<UninstallGame> {
    let uninstall = entry.uninstall_string.to_ascii_lowercase();
    let publisher = entry.publisher.to_ascii_lowercase();
    let name = entry.display_name.trim();
    let source = if uninstall.contains("blizzard uninstaller") {
        // The client itself registers with --uid=battle.net.
        if uninstall.contains("--uid=battle.net") || uninstall.contains("--uid=agent") {
            return None;
        }
        Source::BattleNet
    } else if uninstall.contains("riotclientservices") {
        Source::Riot
    } else if uninstall.contains("steam://uninstall") {
        Source::Steam
    } else if uninstall.contains("uplay://") || uninstall.contains("ubisoft connect") {
        Source::Ubisoft
    } else if publisher == "gog.com" {
        Source::Gog
    } else if publisher.contains("electronic arts") {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("ea app") || lower == "ea" || lower.contains("origin") {
            return None;
        }
        Source::Ea
    } else {
        return None;
    };
    let root = entry
        .install_location
        .trim()
        .trim_matches('"')
        .trim_end_matches('\\')
        .replace('/', "\\");
    if root.is_empty() {
        return None;
    }
    let name = if name.is_empty() {
        entry.key.clone()
    } else {
        name.to_owned()
    };
    Some(UninstallGame { source, name, root })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, publisher: &str, location: &str, uninstall: &str) -> UninstallEntry {
        UninstallEntry {
            key: "key".into(),
            display_name: name.into(),
            publisher: publisher.into(),
            install_location: location.into(),
            uninstall_string: uninstall.into(),
        }
    }

    #[test]
    fn battle_net_client_is_not_a_game() {
        // The entry as it is on the target machine.
        let e = entry(
            "Battle.net",
            "Blizzard Entertainment",
            "C:\\Program Files (x86)\\Battle.net",
            "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --lang=enUS --uid=battle.net --displayname=\"Battle.net\"",
        );
        assert_eq!(classify(&e), None);
    }

    #[test]
    fn battle_net_game() {
        let e = entry(
            "Diablo IV",
            "Blizzard Entertainment",
            "D:\\Games\\Diablo IV\\",
            "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --lang=enUS --uid=fenris --displayname=\"Diablo IV\"",
        );
        assert_eq!(
            classify(&e),
            Some(UninstallGame {
                source: Source::BattleNet,
                name: "Diablo IV".into(),
                root: "D:\\Games\\Diablo IV".into(),
            })
        );
    }

    #[test]
    fn riot_steam_ubisoft_gog_ea() {
        let riot = entry(
            "VALORANT",
            "Riot Games, Inc",
            "C:\\Riot Games\\VALORANT\\live",
            "\"C:\\Riot Games\\Riot Client\\RiotClientServices.exe\" --uninstall-product=valorant --uninstall-patchline=live",
        );
        assert_eq!(classify(&riot).unwrap().source, Source::Riot);
        let steam = entry(
            "Deadlock",
            "Valve",
            "D:\\S\\Deadlock",
            "\"C:\\Program Files (x86)\\Steam\\steam.exe\" steam://uninstall/1422450",
        );
        assert_eq!(classify(&steam).unwrap().source, Source::Steam);
        let ubi = entry(
            "Anno",
            "Ubisoft",
            "C:\\Ubi\\Anno",
            "\"C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\Uplay.exe\" uplay://uninstall/1",
        );
        assert_eq!(classify(&ubi).unwrap().source, Source::Ubisoft);
        let gog = entry(
            "Witcher",
            "GOG.com",
            "C:\\GOG Games\\Witcher",
            "\"C:\\GOG Games\\Witcher\\unins000.exe\"",
        );
        assert_eq!(classify(&gog).unwrap().source, Source::Gog);
        let ea = entry("Battlefield 6", "Electronic Arts", "C:\\EA\\BF6", "x");
        assert_eq!(classify(&ea).unwrap().source, Source::Ea);
        let ea_app = entry(
            "EA app",
            "Electronic Arts",
            "C:\\Program Files\\Electronic Arts\\EA Desktop",
            "x",
        );
        assert_eq!(classify(&ea_app), None);
    }

    #[test]
    fn unrelated_or_locationless_entries_are_ignored() {
        assert_eq!(
            classify(&entry("7-Zip", "Igor Pavlov", "C:\\7z", "x")),
            None
        );
        let no_location = entry("Game", "GOG.com", "", "x");
        assert_eq!(classify(&no_location), None);
    }
}
