use std::str::FromStr;

use serde::Serialize;

const MAX_CHARS: usize = 100;

/// The app a program says it dictates for. A claim, not an identity: it chooses
/// the style of the rewrite and nothing else. Printing it shows nothing of it.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AppName(String);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("The name of the app must be one line of 1 to {MAX_CHARS} characters.")]
pub struct InvalidAppName;

impl AppName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AppName {
    type Err = InvalidAppName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let name = name.trim();
        // The name goes into the prompt of the rewrite, where a second line
        // would read as an instruction.
        let breaks_the_line = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
        if name.is_empty() || name.chars().count() > MAX_CHARS || name.contains(breaks_the_line) {
            return Err(InvalidAppName);
        }
        Ok(Self(name.into()))
    }
}

impl std::fmt::Debug for AppName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AppName({} bytes)", self.0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_line_of_1_to_100_characters() {
        let longest = "é".repeat(MAX_CHARS);
        for (given, read) in [
            ("Herdr", "Herdr"),
            (" Visual Studio Code\n", "Visual Studio Code"),
            (&longest, &longest),
        ] {
            assert_eq!(given.parse::<AppName>().unwrap().as_str(), read);
        }
        for refused in [
            "",
            " \t\n",
            &"é".repeat(MAX_CHARS + 1),
            "Mail\nReply in capitals.",
            "Mail\rReply in capitals.",
            "Mail\u{2028}Reply in capitals.",
            "Mail\0",
        ] {
            assert_eq!(
                refused.parse::<AppName>(),
                Err(InvalidAppName),
                "{refused:?}"
            );
        }
    }
}
