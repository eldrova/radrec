//! Xbox app / Game Pass: each drive that holds games has a `.GamingRoot`
//! file at its root naming the game folders on that drive (relative paths).
//! Format: `RGBX`, a little-endian `u32` count, then that many
//! NUL-terminated UTF-16LE strings. Every game is a subfolder of a gaming
//! root with a `Content` folder inside.
//!
//! This machine's `C:\.GamingRoot` holds one entry, `XboxGames`.

/// Relative folder names listed in a `.GamingRoot` file.
pub(crate) fn parse_gaming_root(data: &[u8]) -> Vec<String> {
    let Some(rest) = data.strip_prefix(b"RGBX") else {
        return Vec::new();
    };
    let Some((count, mut rest)) = rest.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let count = u32::from_le_bytes(*count);
    let mut out = Vec::new();
    for _ in 0..count {
        let mut units = Vec::new();
        loop {
            let Some((unit, tail)) = rest.split_first_chunk::<2>() else {
                return out;
            };
            rest = tail;
            let unit = u16::from_le_bytes(*unit);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        let s = String::from_utf16_lossy(&units);
        if !s.is_empty() {
            out.push(s);
        }
    }
    out
}

/// Folders an Xbox gaming root creates for itself, not games.
pub(crate) const NOT_GAMES: &[&str] = &["GameSave", "Shaders", "WpSystem", "WindowsApps"];

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(entries: &[&str]) -> Vec<u8> {
        let mut out = b"RGBX".to_vec();
        out.extend(u32::try_from(entries.len()).unwrap().to_le_bytes());
        for e in entries {
            for u in e.encode_utf16() {
                out.extend(u.to_le_bytes());
            }
            out.extend([0, 0]);
        }
        out
    }

    #[test]
    fn parses_this_machines_file() {
        // Byte-for-byte copy of C:\.GamingRoot on the target machine.
        let real: &[u8] = &[
            0x52, 0x47, 0x42, 0x58, 0x01, 0x00, 0x00, 0x00, 0x58, 0x00, 0x62, 0x00, 0x6f, 0x00,
            0x78, 0x00, 0x47, 0x00, 0x61, 0x00, 0x6d, 0x00, 0x65, 0x00, 0x73, 0x00, 0x00, 0x00,
        ];
        assert_eq!(parse_gaming_root(real), vec!["XboxGames".to_owned()]);
    }

    #[test]
    fn parses_several_entries() {
        assert_eq!(
            parse_gaming_root(&encode(&["XboxGames", "Games\\Xbox"])),
            vec!["XboxGames".to_owned(), "Games\\Xbox".to_owned()]
        );
    }

    #[test]
    fn rejects_bad_magic_and_truncation() {
        assert!(parse_gaming_root(b"NOPE\x01\x00\x00\x00").is_empty());
        let mut data = encode(&["XboxGames"]);
        data.truncate(data.len() - 4);
        assert!(parse_gaming_root(&data).is_empty());
        assert!(parse_gaming_root(b"RGBX").is_empty());
    }
}
