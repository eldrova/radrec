//! What a copy is made for.

use super::level::Level;
use super::x::Account;

/// The kinds of copy the compressor makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// A smaller AV1 file of the same size, for keeping and for YouTube.
    Smaller(Level),
    /// An H.264 file for X; see [`super::x`].
    X(Account),
}

impl Goal {
    /// What the copy's name ends with: `clip (compressed).mp4`, `clip (x).mp4`,
    /// `clip (x 1440p).mp4`, `clip (x 720p).mp4`.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Smaller(_) => super::TAG,
            Self::X(account) => account.tag(),
        }
    }

    /// The name used on a test's command line: a level's name, `x` (X Premium), `x1440` or
    /// `x720`.
    #[cfg(any(test, feature = "diagnostics"))]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "x" => Some(Self::X(Account::Premium)),
            "x1440" => Some(Self::X(Account::Premium1440)),
            "x720" => Some(Self::X(Account::Standard)),
            _ => Level::from_name(name).map(Self::Smaller),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goals_have_names_and_tags() {
        assert_eq!(Goal::from_name("x"), Some(Goal::X(Account::Premium)));
        assert_eq!(
            Goal::from_name("x1440"),
            Some(Goal::X(Account::Premium1440))
        );
        assert_eq!(Goal::from_name("x720"), Some(Goal::X(Account::Standard)));
        assert_eq!(
            Goal::from_name("smallest"),
            Some(Goal::Smaller(Level::Smallest))
        );
        assert_eq!(Goal::from_name("X"), None);
        assert_eq!(Goal::X(Account::Premium).tag(), "x");
        assert_eq!(Goal::X(Account::Premium1440).tag(), "x 1440p");
        assert_eq!(Goal::X(Account::Standard).tag(), "x 720p");
        assert_eq!(Goal::Smaller(Level::Recommended).tag(), "compressed");
    }
}
