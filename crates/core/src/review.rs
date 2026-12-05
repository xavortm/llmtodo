//! The review section: what the owner tries and checks before a ticket
//! closes.
//!
//! A ticket moves to a review status only with this section. The
//! description stays the record. The format:
//!
//! ```text
//! +++ Review
//! ### Steps to reproduce
//! 1. Open the inbox.
//! 2. Hover an option button.
//!
//! ### What to check
//! - The text turns black on the white background.
//! +++
//! ```
//!
//! Each non-empty line under a heading is one item. A leading `1.`, `-` or
//! `*` is not part of the item.

use serde::{Deserialize, Serialize};

use crate::markdown::{SectionKind, sections};

/// The title of the review section.
pub const REVIEW_SECTION: &str = "Review";
/// The heading of the steps.
pub const STEPS_HEADING: &str = "Steps to reproduce";
/// The heading of the checks.
pub const CHECKS_HEADING: &str = "What to check";
/// The status names that get the review flag when the server creates a
/// status itself, for a new team or a Linear import. The flag on the status
/// decides; a name never does after that.
pub const DEFAULT_REVIEW_STATUSES: &[&str] = &["In Review", "User review"];

/// An example section, for error messages and docs.
pub const REVIEW_FORMAT: &str = "+++ Review\n### Steps to reproduce\n1. Open the inbox.\n2. Hover an option button.\n\n### What to check\n- The text turns black on the white background.\n+++\n";

/// Whether a new status of this name gets the review flag. The match
/// ignores case.
pub fn is_default_review_status(name: &str) -> bool {
    DEFAULT_REVIEW_STATUSES
        .iter()
        .any(|n| name.trim().eq_ignore_ascii_case(n))
}

/// The steps and checks of a review section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Review {
    pub steps: Vec<String>,
    pub checks: Vec<String>,
}

impl Review {
    /// The headings that have no items, such as `["What to check"]`.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.steps.is_empty() {
            out.push(STEPS_HEADING);
        }
        if self.checks.is_empty() {
            out.push(CHECKS_HEADING);
        }
        out
    }

    /// Whether both headings have items.
    pub fn is_complete(&self) -> bool {
        self.missing().is_empty()
    }
}

/// The review section of a description, or None when it has none. A
/// section with a missing or empty heading comes back with an empty list.
pub fn review(description: &str) -> Option<Review> {
    let section = sections(description).into_iter().find(|s| {
        s.kind == SectionKind::Collapsible && s.title.eq_ignore_ascii_case(REVIEW_SECTION)
    })?;
    let body = &description[section.body_start..section.body_end];
    let mut out = Review::default();
    for h in sections(body) {
        if !matches!(h.kind, SectionKind::Heading { .. }) {
            continue;
        }
        let list = if h.title.eq_ignore_ascii_case(STEPS_HEADING) {
            &mut out.steps
        } else if h.title.eq_ignore_ascii_case(CHECKS_HEADING) {
            &mut out.checks
        } else {
            continue;
        };
        if list.is_empty() {
            *list = items(&body[h.body_start..h.body_end]);
        }
    }
    Some(out)
}

/// The missing headings of a description's review section. Both are
/// missing when there is no section.
pub fn review_missing(description: &str) -> Vec<&'static str> {
    review(description).map_or_else(|| vec![STEPS_HEADING, CHECKS_HEADING], |r| r.missing())
}

fn items(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| strip_marker(l).to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn strip_marker(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix(['-', '*', '+'])
        && (rest.is_empty() || rest.starts_with(' '))
    {
        return rest.trim();
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(['.', ')'])
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return rest.trim();
        }
    }
    line
}

/// The notes in a reviewer's feedback, one per finding. A line that starts
/// with a list marker, such as `1.` or `-`, starts a note, without its
/// marker; the lines under it belong to it. Text before the first marker,
/// such as the reviewer's `Base: … · Head: … · Checks: …` line, is not a
/// note. Feedback without markers is one note, unless it is only that
/// line and `No findings.` Empty feedback has none.
pub fn review_notes(feedback: &str) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let mut marked = false;
    for line in feedback.lines() {
        let item = strip_marker(line);
        let starts = item.len() != line.len() && !line.starts_with(char::is_whitespace);
        if starts {
            marked = true;
            notes.push(item.to_string());
        } else if let Some(last) = notes.last_mut().filter(|_| !line.trim().is_empty()) {
            last.push('\n');
            last.push_str(line.trim());
        }
    }
    if marked {
        return notes;
    }
    // No markers: drop the checks line and a "No findings." answer.
    let rest: Vec<&str> = feedback
        .trim()
        .lines()
        .skip_while(|l| l.trim().is_empty() || is_checks_line(l))
        .collect();
    let rest = rest.join("\n");
    let rest = rest.trim();
    let none = rest
        .trim_end_matches('.')
        .eq_ignore_ascii_case("no findings");
    if rest.is_empty() || none {
        Vec::new()
    } else {
        vec![rest.to_string()]
    }
}

/// The first line of the reviewer's answer format, such as `Base: 94857f6 ·
/// Head: 0dd37c5 · Checks: fmt ok`.
fn is_checks_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("Base:") || line.starts_with("Checks:")
}

/// The body of a review section, for `+++ Review`. Steps get numbers and
/// checks get dashes.
/// Checks the steps and checks for a new review section: each one a single
/// line of text (LLM-846). An empty item would give an empty heading, which
/// the move to a review status refuses one step too late. The error names
/// the item, such as "step 2 is empty".
pub fn check_items(steps: &[String], checks: &[String]) -> Result<(), String> {
    for (kind, items) in [("step", steps), ("check", checks)] {
        for (ix, item) in items.iter().enumerate() {
            let n = ix + 1;
            if item.trim().is_empty() {
                return Err(format!("{kind} {n} is empty. Each {kind} needs text"));
            }
            if item.contains(['\n', '\r']) {
                return Err(format!(
                    "{kind} {n} has a line break. Give each {kind} one line, and repeat the flag for more"
                ));
            }
        }
    }
    Ok(())
}

pub fn render_review(steps: &[String], checks: &[String]) -> String {
    let mut out = format!("### {STEPS_HEADING}\n");
    for (ix, s) in steps.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", ix + 1, s.trim()));
    }
    out.push_str(&format!("\n### {CHECKS_HEADING}\n"));
    for c in checks {
        out.push_str(&format!("- {}\n", c.trim()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_steps_and_checks() {
        let doc = format!("Intro.\n\n{REVIEW_FORMAT}\n+++ Agent notes\nx\n+++\n");
        let r = review(&doc).unwrap();
        assert_eq!(r.steps, ["Open the inbox.", "Hover an option button."]);
        assert_eq!(r.checks, ["The text turns black on the white background."]);
        assert!(r.is_complete());
    }

    #[test]
    fn reports_missing_headings() {
        assert_eq!(
            review_missing("No section."),
            [STEPS_HEADING, CHECKS_HEADING]
        );
        let doc = "+++ Review\n### Steps to reproduce\n1. Open it.\n\n### What to check\n\n+++\n";
        assert_eq!(review_missing(doc), [CHECKS_HEADING]);
        let doc = "+++ review\n### what to check\n- It works.\n+++\n";
        assert_eq!(review_missing(doc), [STEPS_HEADING]);
    }

    #[test]
    fn render_round_trips() {
        let body = render_review(&["Open it.".into()], &["It opens.".into()]);
        let doc = format!("+++ Review\n{body}+++\n");
        let r = review(&doc).unwrap();
        assert_eq!(r.steps, ["Open it."]);
        assert_eq!(r.checks, ["It opens."]);
    }

    #[test]
    fn markers_strip_but_text_stays() {
        assert_eq!(strip_marker("12) Go"), "Go");
        assert_eq!(strip_marker("- Go"), "Go");
        assert_eq!(strip_marker("2026 is a year"), "2026 is a year");
        assert_eq!(strip_marker("-not a marker"), "-not a marker");
    }

    #[test]
    fn notes_split_on_markers() {
        assert!(review_notes("").is_empty());
        assert!(review_notes("  \n").is_empty());
        assert_eq!(review_notes("Looks fine."), ["Looks fine."]);
        assert_eq!(review_notes("One.\n\nTwo."), ["One.\n\nTwo."]);
        let feedback = "1. a.rs:3: blocking. Fix it.\n   More on it.\n2. nit: a name.\n\n- should-fix: a test.";
        assert_eq!(
            review_notes(feedback),
            [
                "a.rs:3: blocking. Fix it.\nMore on it.",
                "nit: a name.",
                "should-fix: a test."
            ]
        );
        assert_eq!(review_notes("Intro.\n1. One."), ["One."]);
    }

    /// The reviewer's answer format, from the llmtodo-review skill.
    #[test]
    fn notes_skip_the_checks_line() {
        let head = "Base: 94857f6 · Head: 0dd37c5 · Checks: fmt ok, test ok";
        assert!(review_notes(&format!("{head}\n\nNo findings.")).is_empty());
        assert!(review_notes(&format!("{head}\n")).is_empty());
        assert!(review_notes("no findings").is_empty());
        assert_eq!(
            review_notes(&format!("{head}\n\n1. [nit] a.rs:3: a name.")),
            ["[nit] a.rs:3: a name."]
        );
        assert_eq!(
            review_notes(&format!("{head}\n\nThe test name could be shorter.")),
            ["The test name could be shorter."]
        );
    }

    #[test]
    fn review_status_ignores_case() {
        assert!(is_default_review_status("user Review"));
        assert!(is_default_review_status(" in review"));
        assert!(!is_default_review_status("In Progress"));
    }

    #[test]
    fn blank_or_multi_line_items_are_refused() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(check_items(&v(&["Open it."]), &v(&["It opens."])), Ok(()));
        let e = check_items(&v(&["Open it.", " "]), &v(&["x"])).unwrap_err();
        assert!(e.starts_with("step 2 is empty"), "{e}");
        let e = check_items(&v(&["x"]), &v(&[""])).unwrap_err();
        assert!(e.starts_with("check 1 is empty"), "{e}");
        let e = check_items(&v(&["a\n+++"]), &v(&["x"])).unwrap_err();
        assert!(e.starts_with("step 1 has a line break"), "{e}");
    }
}
