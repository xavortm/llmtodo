//! Checks for single-line text: titles, names, branches and paths (LLM-847).
//!
//! The app and the `--human` tables show these values on one short line, so
//! a newline, a control character or an ANSI escape breaks their layout.

use std::fmt;

/// The longest issue or document title, in characters.
pub const MAX_TITLE: usize = 500;
/// The longest name of a label, project, status, team, milestone, view or
/// human actor, in characters.
pub const MAX_NAME: usize = 100;
/// The longest git branch name, in characters.
pub const MAX_BRANCH: usize = 255;
/// The longest worktree path, in characters.
pub const MAX_PATH: usize = 1024;
/// The longest actor harness, model or effort, in characters. Some model
/// IDs, such as a Bedrock inference-profile ARN, pass 100.
pub const MAX_ACTOR_PART: usize = 200;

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
    /// A path that must be absolute is relative.
    RelativePath { field: String, value: String },
}

impl LineError {
    /// The rule the value broke, as a short code for `details.rule`.
    pub fn rule(&self) -> &'static str {
        match self {
            LineError::ControlCharacter { .. } => "single_line",
            LineError::TooLong { .. } => "max_length",
            LineError::RelativePath { .. } => "absolute_path",
        }
    }

    pub fn field(&self) -> &str {
        match self {
            LineError::ControlCharacter { field }
            | LineError::TooLong { field, .. }
            | LineError::RelativePath { field, .. } => field,
        }
    }
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineError::ControlCharacter { field } => write!(
                f,
                "{field} must be one line, with no newlines, tabs, other control characters or bidi overrides"
            ),
            LineError::RelativePath { field, value } => {
                write!(f, "{field} must be an absolute path, got {value:?}")
            }
            LineError::TooLong { field, len, max } => {
                write!(f, "{field} is {len} characters long; the limit is {max}")
            }
        }
    }
}

impl std::error::Error for LineError {}

/// True for a character that breaks a line or the direction of the text
/// after it: control characters, the Unicode line and paragraph separators,
/// and the bidi embeddings, overrides and isolates. The plain direction marks
/// U+200E and U+200F stay allowed, since right-to-left text needs them.
pub fn breaks_a_line(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Trims `value` and checks that it is one line of at most `max` characters
/// with no control characters. Returns the trimmed value. An empty value
/// passes: each caller decides whether empty is allowed.
pub fn single_line<'a>(field: &str, value: &'a str, max: usize) -> Result<&'a str, LineError> {
    let value = value.trim();
    if value.chars().any(breaks_a_line) {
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

/// Makes `value` a valid single line instead of refusing it: drops the
/// characters that break a line, trims, and cuts it to `max` characters.
/// For values the client fills in on its own, such as the host or the
/// actor's model, where refusing would lock the caller out.
pub fn clean_line(value: &str, max: usize) -> String {
    let kept: String = value.chars().filter(|c| !breaks_a_line(*c)).collect();
    kept.trim()
        .chars()
        .take(max)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// [`single_line`] for a path that must also be absolute, such as a
/// worktree. Returns the trimmed path. An empty value passes.
pub fn absolute_path<'a>(field: &str, value: &'a str) -> Result<&'a str, LineError> {
    let value = single_line(field, value, MAX_PATH)?;
    if !value.is_empty() && !std::path::Path::new(value).is_absolute() {
        return Err(LineError::RelativePath {
            field: field.to_string(),
            value: value.to_string(),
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
            "ls\u{2028}x",
            "ps\u{2029}x",
            "rlo\u{202E}x",
            "isolate\u{2066}x",
        ] {
            let e = single_line("title", bad, 100).unwrap_err();
            assert_eq!(e.rule(), "single_line", "{bad:?}");
            assert_eq!(e.field(), "title");
        }
    }

    #[test]
    fn cleans_a_line() {
        assert_eq!(clean_line(" a\nb\u{202E}c ", 10), "abc");
        assert_eq!(clean_line("abcdef", 3), "abc");
        assert_eq!(clean_line("\n", 3), "");
    }

    #[test]
    fn keeps_direction_marks() {
        assert!(single_line("title", "שלום\u{200F} ok", 100).is_ok());
    }

    #[test]
    fn paths_must_be_absolute() {
        assert_eq!(
            absolute_path("worktree", " /tmp/my disk/x "),
            Ok("/tmp/my disk/x")
        );
        assert!(absolute_path("worktree", "/tmp/w\nt").is_err());
        assert_eq!(absolute_path("worktree", ""), Ok(""));
        let e = absolute_path("worktree", "rel/path").unwrap_err();
        assert_eq!(e.rule(), "absolute_path");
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
