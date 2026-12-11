//! Parser for Valve's text KeyValues format (`libraryfolders.vdf`, `*.acf`).
//!
//! The format is a tree of `"key" "value"` pairs and `"key" { ... }` blocks.
//! Keys may repeat and are compared case-insensitively by Steam. Tokens may be
//! unquoted, `//` starts a comment, and `[$WIN32]`-style conditionals may
//! follow a value; those are skipped.

/// A KeyValues node: a string value or an ordered list of children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Vdf {
    Str(String),
    Obj(Vec<(String, Vdf)>),
}

impl Vdf {
    /// First child with this key (case-insensitive), if this is an object.
    pub(crate) fn get(&self, key: &str) -> Option<&Vdf> {
        match self {
            Vdf::Obj(children) => children
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            Vdf::Str(_) => None,
        }
    }

    /// String value of the first child with this key.
    pub(crate) fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(Vdf::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// Children of an object (empty for a string).
    pub(crate) fn children(&self) -> &[(String, Vdf)] {
        match self {
            Vdf::Obj(children) => children,
            Vdf::Str(_) => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Text(String),
    Open,
    Close,
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            }
            '{' => {
                chars.next();
                tokens.push(Token::Open);
            }
            '}' => {
                chars.next();
                tokens.push(Token::Close);
            }
            '/' => {
                chars.next();
                if chars.peek() == Some(&'/') {
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                } else {
                    // A lone slash starts an unquoted token.
                    let mut s = String::from('/');
                    read_unquoted(&mut chars, &mut s);
                    tokens.push(Token::Text(s));
                }
            }
            '"' => {
                chars.next();
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(other) => s.push(other),
                            None => break,
                        },
                        other => s.push(other),
                    }
                }
                tokens.push(Token::Text(s));
            }
            '[' => {
                // Platform conditional such as [$WIN32]; ignore it.
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            }
            _ => {
                let mut s = String::new();
                read_unquoted(&mut chars, &mut s);
                tokens.push(Token::Text(s));
            }
        }
    }
    tokens
}

fn read_unquoted(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == '{' || c == '}' || c == '"' {
            break;
        }
        out.push(c);
        chars.next();
    }
}

/// Parses a KeyValues document into a root object holding its top-level
/// pairs. Malformed input yields whatever parsed before the problem; unknown
/// trailing tokens are ignored, so this never fails.
pub(crate) fn parse(input: &str) -> Vdf {
    let tokens = tokenize(input.trim_start_matches('\u{feff}'));
    let mut pos = 0;
    Vdf::Obj(parse_object(&tokens, &mut pos))
}

fn parse_object(tokens: &[Token], pos: &mut usize) -> Vec<(String, Vdf)> {
    let mut out = Vec::new();
    while let Some(token) = tokens.get(*pos) {
        match token {
            Token::Close => {
                *pos += 1;
                break;
            }
            Token::Open => {
                // A block without a key; parse and drop it.
                *pos += 1;
                parse_object(tokens, pos);
            }
            Token::Text(key) => {
                *pos += 1;
                match tokens.get(*pos) {
                    Some(Token::Text(value)) => {
                        *pos += 1;
                        out.push((key.clone(), Vdf::Str(value.clone())));
                    }
                    Some(Token::Open) => {
                        *pos += 1;
                        let children = parse_object(tokens, pos);
                        out.push((key.clone(), Vdf::Obj(children)));
                    }
                    Some(Token::Close) | None => {}
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_blocks_and_escapes() {
        let doc = parse(
            "\"root\"\n{\n\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t\"apps\"\n\t{\n\t\t\"10\"\t\"1\"\n\t}\n}\n",
        );
        let root = doc.get("ROOT").unwrap();
        assert_eq!(root.get_str("path"), Some("C:\\Program Files (x86)\\Steam"));
        assert_eq!(root.get("apps").unwrap().get_str("10"), Some("1"));
    }

    #[test]
    fn skips_comments_conditionals_and_unquoted_tokens() {
        let doc =
            parse("// header comment\nroot {\n key value [$WIN32]\n \"q\" \"x\" // trailing\n}\n");
        let root = doc.get("root").unwrap();
        assert_eq!(root.get_str("key"), Some("value"));
        assert_eq!(root.get_str("q"), Some("x"));
    }

    #[test]
    fn tolerates_truncated_input() {
        let doc = parse("\"a\" { \"b\" \"c\" \"d\"");
        assert_eq!(doc.get("a").unwrap().get_str("b"), Some("c"));
        assert_eq!(parse(""), Vdf::Obj(Vec::new()));
    }

    #[test]
    fn keeps_repeated_keys_in_order() {
        let doc = parse("r { \"k\" \"1\" \"k\" \"2\" }");
        let values: Vec<_> = doc
            .get("r")
            .unwrap()
            .children()
            .iter()
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(values, vec![Vdf::Str("1".into()), Vdf::Str("2".into())]);
    }
}
