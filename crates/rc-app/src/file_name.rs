//! The user's file name format for clips and recordings: literal text with placeholders, in the
//! style of OBS Studio's "Filename Formatting" (`%CCYY-%MM-%DD %hh-%mm-%ss`), plus `%GAME`.
//!
//! Unlike OBS, an unknown placeholder is an error rather than silently dropped, so a typo shows
//! up in the settings window instead of in the file names. The per-game folder a file goes in
//! does not depend on the format.

use crate::engine::policy::{LocalTime, game_folder};

/// Today's names: `<game or Desktop> yyyy-MM-dd HH-mm-ss`.
pub const DEFAULT_FORMAT: &str = "%GAME %CCYY-%MM-%DD %hh-%mm-%ss";

/// Longest format accepted, in characters. With the longest game name (60) the file name stays
/// far below the 255-character limit of a path component.
pub const MAX_FORMAT_CHARS: usize = 100;

/// Characters Windows does not allow in a file name.
const FORBIDDEN: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Game,
    Year,
    ShortYear,
    Month,
    MonthName,
    ShortMonthName,
    Day,
    Hour,
    Minute,
    Second,
    Percent,
}

/// A placeholder as the settings window lists it.
pub struct Placeholder {
    pub token: &'static str,
    pub meaning: &'static str,
    field: Field,
}

/// Every placeholder, longest token first where one is a prefix of another.
pub const PLACEHOLDERS: [Placeholder; 11] = [
    Placeholder {
        token: "%GAME",
        meaning: "Game name, or Desktop",
        field: Field::Game,
    },
    Placeholder {
        token: "%CCYY",
        meaning: "Year (2026)",
        field: Field::Year,
    },
    Placeholder {
        token: "%YY",
        meaning: "Year (26)",
        field: Field::ShortYear,
    },
    Placeholder {
        token: "%MM",
        meaning: "Month (01-12)",
        field: Field::Month,
    },
    Placeholder {
        token: "%B",
        meaning: "Month name (December)",
        field: Field::MonthName,
    },
    Placeholder {
        token: "%b",
        meaning: "Short month name (Dec)",
        field: Field::ShortMonthName,
    },
    Placeholder {
        token: "%DD",
        meaning: "Day (01-31)",
        field: Field::Day,
    },
    Placeholder {
        token: "%hh",
        meaning: "Hour (00-23)",
        field: Field::Hour,
    },
    Placeholder {
        token: "%mm",
        meaning: "Minute",
        field: Field::Minute,
    },
    Placeholder {
        token: "%ss",
        meaning: "Second",
        field: Field::Second,
    },
    Placeholder {
        token: "%%",
        meaning: "A % sign",
        field: Field::Percent,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part<'a> {
    Text(&'a str),
    Field(Field),
}

/// Splits a format into literal text and placeholders. The error is a user-facing message.
fn parse(format: &str) -> Result<Vec<Part<'_>>, String> {
    let mut parts = Vec::new();
    let mut rest = format;
    while let Some(at) = rest.find('%') {
        let (text, from_percent) = rest.split_at(at);
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        let Some(placeholder) = PLACEHOLDERS
            .iter()
            .find(|p| from_percent.starts_with(p.token))
        else {
            let shown: String = from_percent.chars().take(5).collect();
            return Err(format!(
                "Unknown placeholder at \"{shown}\". Use one of the listed ones, or %% for a % sign."
            ));
        };
        parts.push(Part::Field(placeholder.field));
        rest = from_percent
            .get(placeholder.token.len()..)
            .unwrap_or_default();
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest));
    }
    Ok(parts)
}

fn month_name(month: u16) -> &'static str {
    usize::from(month)
        .checked_sub(1)
        .and_then(|i| MONTHS.get(i))
        .copied()
        .unwrap_or("Month")
}

fn expand(parts: &[Part<'_>], game: Option<&str>, time: LocalTime) -> String {
    let mut out = String::new();
    for part in parts {
        match *part {
            Part::Text(text) => out.push_str(text),
            Part::Field(field) => {
                let piece = match field {
                    Field::Game => game_folder(game),
                    Field::Year => format!("{:04}", time.year),
                    Field::ShortYear => format!("{:02}", time.year % 100),
                    Field::Month => format!("{:02}", time.month),
                    Field::MonthName => month_name(time.month).to_owned(),
                    Field::ShortMonthName => month_name(time.month).chars().take(3).collect(),
                    Field::Day => format!("{:02}", time.day),
                    Field::Hour => format!("{:02}", time.hour),
                    Field::Minute => format!("{:02}", time.minute),
                    Field::Second => format!("{:02}", time.second),
                    Field::Percent => "%".to_owned(),
                };
                out.push_str(&piece);
            }
        }
    }
    out
}

/// Windows drops trailing dots and spaces from file names, and a leading space is easy to miss.
fn tidy(name: &str) -> &str {
    name.trim_start_matches(' ').trim_end_matches([' ', '.'])
}

/// Names Windows reserves for devices, with or without an extension.
fn is_reserved(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or_default().trim_end();
    let upper = base.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.ends_with(|c: char| ('1'..='9').contains(&c)))
}

/// Checks a format. The error is a user-facing message.
pub fn check(format: &str) -> Result<(), String> {
    if format.chars().count() > MAX_FORMAT_CHARS {
        return Err(format!(
            "The file name format can have at most {MAX_FORMAT_CHARS} characters."
        ));
    }
    if let Some(c) = format
        .chars()
        .find(|c| c.is_control() || FORBIDDEN.contains(c))
    {
        let shown = if c.is_control() {
            "a control character".to_owned()
        } else {
            format!("\"{c}\"")
        };
        return Err(format!(
            "A file name cannot contain {shown}. These are not allowed: < > : \" / \\ | ? *"
        ));
    }
    let parts = parse(format)?;
    // Every placeholder expands to something; only literal text can leave the name empty.
    let sample = LocalTime {
        year: 2026,
        month: 1,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
    };
    if tidy(&expand(&parts, None, sample)).is_empty() {
        return Err("The file name format gives an empty name.".to_owned());
    }
    Ok(())
}

/// The file name for a clip or recording, without extension. A format that does not pass
/// [`check`] (the config loader replaces those) falls back to [`DEFAULT_FORMAT`].
pub fn render(format: &str, game: Option<&str>, time: LocalTime) -> String {
    let parts = match check(format).and_then(|()| parse(format)) {
        Ok(parts) => parts,
        Err(error) => {
            tracing::warn!(format, %error, "file name format not usable; using the default");
            parse(DEFAULT_FORMAT).unwrap_or_default()
        }
    };
    let name = expand(&parts, game, time);
    let mut name = tidy(&name).to_owned();
    if name.is_empty() {
        name = game_folder(game);
    }
    if is_reserved(&name) {
        name.push('_');
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time() -> LocalTime {
        LocalTime {
            year: 2026,
            month: 3,
            day: 7,
            hour: 9,
            minute: 5,
            second: 1,
        }
    }

    #[test]
    fn the_default_gives_the_names_used_so_far() {
        let r = |game| render(DEFAULT_FORMAT, game, time());
        assert_eq!(r(None), "Desktop 2026-03-07 09-05-01");
        assert_eq!(r(Some("Elden Ring")), "Elden Ring 2026-03-07 09-05-01");
        assert_eq!(r(Some("???")), "Game 2026-03-07 09-05-01");
        assert_eq!(r(Some("con")), "con (Game) 2026-03-07 09-05-01");
        assert_eq!(check(DEFAULT_FORMAT), Ok(()));
    }

    #[test]
    fn every_placeholder_expands() {
        let all = "%GAME|%CCYY|%YY|%MM|%B|%b|%DD|%hh|%mm|%ss|%%".replace('|', "_");
        assert_eq!(
            render(&all, Some("Doom"), time()),
            "Doom_2026_26_03_March_Mar_07_09_05_01_%"
        );
        assert_eq!(
            render("%DD.%MM.%CCYY %hh.%mm", None, time()),
            "07.03.2026 09.05"
        );
        assert_eq!(
            render("%CCYY-%MM-%DD_%hh-%mm-%ss", Some("Doom"), time()),
            "2026-03-07_09-05-01"
        );
        // Case matters: %MM is the month, %mm the minute.
        assert_eq!(render("%MM %mm", None, time()), "03 05");
    }

    #[test]
    fn bad_formats_are_rejected_with_a_reason() {
        for bad in [
            "%GAME %Q",
            "%",
            "clip %c",
            "a/b",
            "a:b",
            "what?",
            "tab\there",
            "",
            "   ",
            "...",
        ] {
            assert!(check(bad).is_err(), "{bad:?}");
        }
        assert!(check(&"x".repeat(MAX_FORMAT_CHARS + 1)).is_err());
        assert!(check(&"x".repeat(MAX_FORMAT_CHARS)).is_ok());
        assert!(check("100%% %GAME").is_ok());
    }

    #[test]
    fn rendering_is_always_a_usable_name() {
        // Not checked by the loader (it would be replaced), still safe.
        assert_eq!(render("a/b", None, time()), "Desktop 2026-03-07 09-05-01");
        assert_eq!(render(" clip %hh. ", None, time()), "clip 09");
        assert_eq!(render("NUL", None, time()), "NUL_");
        assert_eq!(render("com3.%hh", None, time()), "com3.09_");
        assert_eq!(render("com3x", None, time()), "com3x");
        assert_eq!(render("%GAME", Some("Tom: Clancy?"), time()), "Tom Clancy");
    }
}
