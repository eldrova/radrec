//! Battle.net: `C:\ProgramData\Battle.net\Agent\product.db` is a protobuf
//! `Database` message. Only the fields needed to find install folders are
//! decoded:
//!
//! ```text
//! Database        { repeated ProductInstall product_install = 1; ... }
//! ProductInstall  { string uid = 1; string product_code = 2;
//!                   UserSettings settings = 3; ... }
//! UserSettings    { string install_path = 1; ... }
//! ```
//!
//! The layout was confirmed against this machine's `product.db` (entries
//! `agent`, `battle.net`, `wowf` with `C:/Program Files (x86)/World of
//! Warcraft`, `bdk`).

/// Product codes of the client and its tools; never games.
const NOT_GAMES: &[&str] = &["agent", "bna", "bdk", "battle.net"];

/// One installed product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Product {
    pub uid: String,
    pub product_code: String,
    pub install_path: String,
}

/// Decodes `product.db`. Malformed data ends the parse early; whatever was
/// decoded before that is returned.
pub(crate) fn parse_product_db(data: &[u8]) -> Vec<Product> {
    let mut out = Vec::new();
    for field in Fields::new(data) {
        let Field::Bytes(1, install) = field else {
            continue;
        };
        let mut uid = String::new();
        let mut product_code = String::new();
        let mut install_path = String::new();
        for inner in Fields::new(install) {
            match inner {
                Field::Bytes(1, s) => uid = String::from_utf8_lossy(s).into_owned(),
                Field::Bytes(2, s) => product_code = String::from_utf8_lossy(s).into_owned(),
                Field::Bytes(3, settings) => {
                    for setting in Fields::new(settings) {
                        if let Field::Bytes(1, s) = setting {
                            install_path = String::from_utf8_lossy(s).replace('/', "\\");
                        }
                    }
                }
                _ => {}
            }
        }
        let code = if product_code.is_empty() {
            uid.as_str()
        } else {
            product_code.as_str()
        };
        if install_path.is_empty()
            || NOT_GAMES.iter().any(|n| n.eq_ignore_ascii_case(code))
            || NOT_GAMES.iter().any(|n| n.eq_ignore_ascii_case(&uid))
        {
            continue;
        }
        out.push(Product {
            uid,
            product_code,
            install_path,
        });
    }
    out
}

/// One decoded protobuf field. Only length-delimited payloads are kept.
enum Field<'a> {
    Bytes(u64, &'a [u8]),
    Other,
}

/// Iterator over the top-level fields of one protobuf message.
struct Fields<'a> {
    data: &'a [u8],
}

impl<'a> Fields<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.data.split_first()?;
            self.data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn skip(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.data.len() {
            return None;
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Some(head)
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = Field<'a>;

    fn next(&mut self) -> Option<Field<'a>> {
        if self.data.is_empty() {
            return None;
        }
        let key = self.varint()?;
        let number = key >> 3;
        let parsed = match key & 7 {
            0 => self.varint().map(|_| Field::Other),
            1 => self.skip(8).map(|_| Field::Other),
            2 => {
                let len = usize::try_from(self.varint()?).ok()?;
                self.skip(len).map(|b| Field::Bytes(number, b))
            }
            5 => self.skip(4).map(|_| Field::Other),
            // Groups (3, 4) and unknown wire types: stop.
            _ => None,
        };
        if parsed.is_none() {
            self.data = &[];
        }
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_field(number: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![(number << 3) | 2];
        let mut len = payload.len();
        loop {
            let byte = u8::try_from(len & 0x7f).unwrap();
            len >>= 7;
            if len == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out.extend_from_slice(payload);
        out
    }

    fn install(uid: &str, code: &str, path: &str) -> Vec<u8> {
        let mut msg = bytes_field(1, uid.as_bytes());
        msg.extend(bytes_field(2, code.as_bytes()));
        let mut settings = bytes_field(1, path.as_bytes());
        settings.extend([0x18, 0x02]); // a varint field after the path
        msg.extend(bytes_field(3, &settings));
        msg.extend([0x20, 0x01]);
        bytes_field(1, &msg)
    }

    #[test]
    fn decodes_games_and_skips_client_entries() {
        let mut db = install("agent", "agent", "C:/ProgramData/Battle.net/Agent");
        db.extend(install(
            "battle.net",
            "bna",
            "C:/Program Files (x86)/Battle.net",
        ));
        db.extend(install(
            "wowf",
            "wowf",
            "C:/Program Files (x86)/World of Warcraft",
        ));
        db.extend(install("bdk", "bdk", "C:/ProgramData/Battle.net/bdk"));
        // Trailing top-level fields of other types.
        db.extend([0x12, 0x04]);
        db.extend(b"wowf");
        assert_eq!(
            parse_product_db(&db),
            vec![Product {
                uid: "wowf".into(),
                product_code: "wowf".into(),
                install_path: "C:\\Program Files (x86)\\World of Warcraft".into(),
            }]
        );
    }

    #[test]
    fn truncated_data_keeps_earlier_entries() {
        let mut db = install("fenris", "fen", "D:/Games/Diablo IV");
        let second = install("pro", "pro", "D:/Games/Overwatch");
        db.extend_from_slice(&second[..second.len() / 2]);
        let products = parse_product_db(&db);
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].install_path, "D:\\Games\\Diablo IV");
    }

    #[test]
    fn garbage_is_empty() {
        assert!(parse_product_db(&[0xff, 0xff, 0xff]).is_empty());
        assert!(parse_product_db(&[]).is_empty());
    }

    #[test]
    fn agent_only_database_is_empty() {
        // Same shape as the agent entry at the start of a real product.db.
        let real: &[u8] = &[
            0x0a, 0x1a, 0x0a, 0x05, b'a', b'g', b'e', b'n', b't', 0x12, 0x05, b'a', b'g', b'e',
            b'n', b't', 0x1a, 0x0a, 0x0a, 0x08, b'C', b':', b'/', b'A', b'g', b'e', b'n', b't',
        ];
        assert!(parse_product_db(real).is_empty());
    }
}
