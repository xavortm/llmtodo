//! Checks for single-line text: titles, names, branches and paths (LLM-847).
//!
//! The app and the `--human` tables show these values on one short line, so
//! a newline, a control character or an ANSI escape breaks their layout.

use std::fmt;

/// The longest issue or document title, in characters.
pub const MAX_TITLE: usize = 500;
/// The longest name of a label, project, status, team, milestone, view or
/// actor part, in characters.
pub const MAX_NAME: usize = 100;
/// The longest git branch name, in characters.
pub const MAX_BRANCH: usize = 255;
/// The longest worktree path, in characters.
pub const MAX_PATH: usize = 1024;

/// Why a value is not a valid single line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineError {
    /// It holds a newline, a tab or another control character.
    ControlCharacter { field: String },
    /// It is longer than the limit.
    TooLong {
        field: String,
        len: usize,
        max: usize,
    },
}

impl LineError {
    /// The rule the value broke, as a short code for `details.rule`.
    pub fn rule(&self) -> &'static str {
        match self {
            LineError::ControlCharacter { .. } => "single_line",
            LineError::TooLong { .. } => "max_length",
        }
    }

    pub fn field(&self) -> &str {
        match self {
            LineError::ControlCharacter { field } | LineError::TooLong { field, .. } => field,
        }
    }
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineError::ControlCharacter { field } => write!(
                f,
                "{field} must be one line, with no newlines, tabs or other control characters"
            ),
            LineError::TooLong { field, len, max } => {
                write!(f, "{field} is {len} characters long; the limit is {max}")
            }
        }
    }
}

impl std::error::Error for LineError {}

/// Trims `value` and checks that it is one line of at most `max` characters
/// with no control characters. Returns the trimmed value. An empty value
/// passes: each caller decides whether empty is allowed.
pub fn single_line<'a>(field: &str, value: &'a str, max: usize) -> Result<&'a str, LineError> {
    let value = value.trim();
    if value.chars().any(char::is_control) {
        return Err(LineError::ControlCharacter {
            field: field.to_string(),
        });
    }
    let len = value.chars().count();
    if len > max {
        return Err(LineError::TooLong {
            field: field.to_string(),
            len,
            max,
        });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_keeps_one_line() {
        assert_eq!(
            single_line("title", "  Fix the bug  ", 11),
            Ok("Fix the bug")
        );
        assert_eq!(single_line("title", "", 10), Ok(""));
        // Trailing newlines are trimmed, as a shell often adds one.
        assert_eq!(single_line("title", "ok\n", 10), Ok("ok"));
        assert_eq!(single_line("title", "Ünïcødé ✓", 9), Ok("Ünïcødé ✓"));
    }

    #[test]
    fn refuses_control_characters() {
        for bad in [
            "line1\nline2",
            "a\rb",
            "a\tb",
            "ctrl\x01",
            "\x1b[31mred",
            "bell\x07",
            "del\x7f",
            "c1\u{85}x",
        ] {
            let e = single_line("title", bad, 100).unwrap_err();
            assert_eq!(e.rule(), "single_line", "{bad:?}");
            assert_eq!(e.field(), "title");
        }
    }

    #[test]
    fn caps_the_length_in_characters() {
        assert!(single_line("name", &"é".repeat(100), MAX_NAME).is_ok());
        let e = single_line("name", &"é".repeat(101), MAX_NAME).unwrap_err();
        assert_eq!(e.rule(), "max_length");
        assert_eq!(
            e.to_string(),
            "name is 101 characters long; the limit is 100"
        );
    }
}
