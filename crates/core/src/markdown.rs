//! Markdown helpers: `+++` collapsible sections, heading sections and
//! description patches.
//!
//! The parser is line based. It knows about fenced code blocks, so a `#` or a
//! `+++` inside a fence never counts as a section boundary.

use serde::{Deserialize, Serialize};

/// What kind of section a [`Section`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SectionKind {
    /// `## Title`, up to the next heading of the same or a higher level, or
    /// the next `+++` open or close line, whichever comes first.
    Heading { level: u8 },
    /// `+++ Title` up to a line that holds only `+++`.
    Collapsible,
}

/// One section of a Markdown document. All ranges are byte offsets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Section {
    pub kind: SectionKind,
    pub title: String,
    /// The whole section, from its first line to its last, including the
    /// closing `+++` line and its newline.
    pub start: usize,
    pub end: usize,
    /// The body only: after the opening line, before the closing line.
    pub body_start: usize,
    pub body_end: usize,
}

struct Line<'a> {
    start: usize,
    /// End of the line, after its newline if it has one.
    end: usize,
    text: &'a str,
    in_fence: bool,
}

fn lines(src: &str) -> Vec<Line<'_>> {
    scan(src).0
}

/// The lines of `src`, and the index of the line that opens a code fence
/// that is still open at the end, if one is.
fn scan(src: &str) -> (Vec<Line<'_>>, Option<usize>) {
    let mut out = Vec::new();
    let mut pos = 0;
    let mut fence: Option<(u8, usize)> = None;
    let mut opened_at = 0;
    for raw in src.split_inclusive('\n') {
        let text = raw.trim_end_matches(['\n', '\r']);
        let trimmed = text.trim_start();
        let indent = text.len() - trimmed.len();
        let fence_char = trimmed
            .as_bytes()
            .first()
            .copied()
            .filter(|c| *c == b'`' || *c == b'~');
        let mut is_fence_line = false;
        if indent < 4
            && let Some(c) = fence_char
        {
            let run = trimmed.bytes().take_while(|b| *b == c).count();
            if run >= 3 {
                match fence {
                    None => {
                        fence = Some((c, run));
                        opened_at = out.len();
                        is_fence_line = true;
                    }
                    Some((fc, fr)) if fc == c && run >= fr && trimmed[run..].trim().is_empty() => {
                        fence = None;
                        is_fence_line = true;
                    }
                    _ => {}
                }
            }
        }
        out.push(Line {
            start: pos,
            end: pos + raw.len(),
            text,
            in_fence: fence.is_some() || is_fence_line,
        });
        pos += raw.len();
    }
    (out, fence.map(|_| opened_at))
}

fn heading(text: &str) -> Option<(u8, String)> {
    let t = text.trim_start();
    if text.len() - t.len() > 3 {
        return None;
    }
    let level = t.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim().to_string();
    Some((level as u8, title))
}

fn collapsible_open(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("+++")?;
    if rest.starts_with('+') {
        return None;
    }
    let title = rest.trim();
    (!title.is_empty()).then(|| title.to_string())
}

fn is_collapsible_close(text: &str) -> bool {
    text.trim() == "+++"
}

/// Lists every heading section and `+++` section, in document order.
///
/// An unclosed `+++` section runs to the end of the document, the way Linear
/// shows it.
pub fn sections(src: &str) -> Vec<Section> {
    let ls = lines(src);
    let mut out = Vec::new();
    for (i, l) in ls.iter().enumerate() {
        if l.in_fence {
            continue;
        }
        if let Some((level, title)) = heading(l.text) {
            // A `+++` line ends the heading section too. Otherwise a patch on
            // the heading would swallow the `+++` sections after it, or run
            // past the close of the `+++` section that holds it.
            let end = ls[i + 1..]
                .iter()
                .find(|n| {
                    !n.in_fence
                        && (heading(n.text).is_some_and(|(lv, _)| lv <= level)
                            || collapsible_open(n.text).is_some()
                            || is_collapsible_close(n.text))
                })
                .map_or(src.len(), |n| n.start);
            out.push(Section {
                kind: SectionKind::Heading { level },
                title,
                start: l.start,
                end,
                body_start: l.end,
                body_end: end,
            });
        } else if let Some(title) = collapsible_open(l.text) {
            let close = ls[i + 1..]
                .iter()
                .find(|n| !n.in_fence && is_collapsible_close(n.text));
            let (body_end, end) = close.map_or((src.len(), src.len()), |c| (c.start, c.end));
            out.push(Section {
                kind: SectionKind::Collapsible,
                title,
                start: l.start,
                end,
                body_start: l.end,
                body_end,
            });
        }
    }
    out
}

/// A change to a description or document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Patch {
    /// Replace the body of the one section whose title matches. The title
    /// match ignores case and surrounding spaces. The heading or `+++` lines
    /// stay.
    ReplaceSection { section: String, body: String },
    /// Add a new `+++ Title` section at the end when no section has the
    /// title, or replace its body when one does.
    UpsertCollapsible { section: String, body: String },
    /// Replace one exact string, which must occur exactly once.
    ReplaceExact { old: String, new: String },
    /// Add a question to the `+++ Owner questions` section. See
    /// [`crate::questions`] for the format.
    AskQuestion {
        question: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        context: String,
        /// Empty for a free-text question.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<crate::questions::QuestionOption>,
    },
    /// Write the answer to one question, such as `Q1`. A single option
    /// letter expands to the option. An empty answer opens it again, but
    /// the update route refuses one: `undo-answer` opens a question, with
    /// its checks.
    AnswerQuestion { id: String, answer: String },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatchError {
    #[error("patch target {target:?} matched {count} times; it must match exactly once")]
    MatchCount { target: String, count: usize },
    #[error("patch target is empty")]
    EmptyTarget,
    #[error("{0}")]
    Question(String),
    /// The text would change the sections around it, such as a body line
    /// `+++` that closes its section early.
    #[error("{0}")]
    Structure(String),
}

/// Checks text that a write puts inside a section, such as a section body,
/// a question's context or an answer, so it cannot change the structure
/// around it (LLM-844, LLM-845). Outside a code fence, a `+++` line would
/// open or close a `+++` section. A code fence left open would hide the
/// lines after the text, the closing `+++` included. `mark` names more lines
/// that the caller's section reads as structure: it returns what such a
/// line would do, such as "would start a new question". `what` names the
/// text in the error, such as "the body".
pub fn check_inner_text(
    what: &str,
    text: &str,
    mark: impl Fn(&str) -> Option<&'static str>,
) -> Result<(), PatchError> {
    // The parser breaks lines at `\n` only, but a Markdown renderer or an
    // editor may also break them at a lone `\r`.
    if text.replace("\r\n", "\n").contains('\r') {
        return Err(PatchError::Structure(format!(
            "{what} breaks a line with a lone carriage return (\\r). Use \\n"
        )));
    }
    let (ls, strict_open) = scan(text);
    // Other readers find fences with looser rules: the app's section finder
    // closes a fence on any line that starts with the same three marks, and
    // the owner questions parser on any fence line at all. A line counts as
    // fenced only when every reader agrees.
    let (app, app_open) = loose_fences(&ls, true);
    let (toggle, toggle_open) = loose_fences(&ls, false);
    let open_fence = [strict_open, app_open, toggle_open]
        .into_iter()
        .flatten()
        .min();
    for (n, l) in ls.iter().enumerate() {
        // CommonMark opens no fence on a backtick line whose info string
        // holds a backtick, so a renderer would read its fence another way.
        let t = l.text.trim_start();
        let run = t.bytes().take_while(|b| *b == b'`').count();
        if run >= 3 && t[run..].contains('`') {
            return Err(PatchError::Structure(format!(
                "{what} line {} `{}` is not a code fence for a Markdown renderer, because the text after the backticks holds a backtick. Remove that backtick",
                n + 1,
                t.trim_end()
            )));
        }
        if l.in_fence && app[n] && toggle[n] {
            continue;
        }
        let why = if is_collapsible_close(l.text) {
            Some("would close the section early")
        } else if collapsible_open(l.text).is_some() {
            Some("would start a new `+++` section")
        } else {
            mark(l.text)
        };
        if let Some(why) = why {
            return Err(PatchError::Structure(format!(
                "{what} line {} `{}` {why}. Put the line in a code fence, or reword it",
                n + 1,
                l.text.trim()
            )));
        }
    }
    if let Some(n) = open_fence {
        return Err(PatchError::Structure(format!(
            "{what} opens a code fence on line {} and never closes it, so the fence would hide the lines after it. Close the fence",
            n + 1
        )));
    }
    Ok(())
}

/// Whether `text` leaves a code fence open at its end, for any reader: core,
/// the app's section finder, or the owner questions parser.
pub fn leaves_fence_open(text: &str) -> bool {
    let (ls, strict_open) = scan(text);
    strict_open.is_some()
        || loose_fences(&ls, true).1.is_some()
        || loose_fences(&ls, false).1.is_some()
}

/// Which lines sit in a code fence under a loose rule: any line that starts
/// with three backticks or tildes, after any indent, is a fence line. With
/// `same_marker`, only the opening marks close a fence. Without it, every
/// fence line opens or closes one. Also returns the line that opens a fence
/// still open at the end.
fn loose_fences(ls: &[Line<'_>], same_marker: bool) -> (Vec<bool>, Option<usize>) {
    let mut out = Vec::with_capacity(ls.len());
    let mut fence: Option<(&str, usize)> = None;
    for (n, l) in ls.iter().enumerate() {
        let t = l.text.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|m| t.starts_with(m));
        match (fence, marker) {
            (Some((open, _)), Some(m)) if !same_marker || open == m => fence = None,
            (None, Some(m)) => fence = Some((m, n)),
            _ => {}
        }
        out.push(fence.is_some() || marker.is_some());
    }
    (out, fence.map(|(_, n)| n))
}

/// Checks a new body for a section. In a heading section, a heading of the
/// same or a higher level would end the section early, too.
fn check_section_body(s: &Section, body: &str) -> Result<(), PatchError> {
    match s.kind {
        SectionKind::Heading { level } => check_inner_text("the body", body, |line| {
            heading(line)
                .is_some_and(|(lv, _)| lv <= level)
                .then_some("would end the section and start a new one")
        }),
        SectionKind::Collapsible => check_inner_text("the body", body, |_| None),
    }
}

/// Checks the title of a new `+++` section: one line, with no `+++` in it.
fn check_section_title(title: &str) -> Result<(), PatchError> {
    if title.contains(['\n', '\r']) || title.contains("+++") {
        return Err(PatchError::Structure(format!(
            "the section name {title:?} must be one line without `+++`"
        )));
    }
    Ok(())
}

fn ensure_newline(s: &str) -> String {
    if s.is_empty() || s.ends_with('\n') {
        s.to_string()
    } else {
        format!("{s}\n")
    }
}

/// Applies a patch and returns the new text.
pub fn apply_patch(src: &str, patch: &Patch) -> Result<String, PatchError> {
    match patch {
        Patch::ReplaceExact { old, new } => {
            if old.is_empty() {
                return Err(PatchError::EmptyTarget);
            }
            let count = src.matches(old.as_str()).count();
            if count != 1 {
                return Err(PatchError::MatchCount {
                    target: old.clone(),
                    count,
                });
            }
            Ok(src.replacen(old.as_str(), new, 1))
        }
        Patch::AskQuestion {
            question,
            context,
            options,
        } => crate::questions::ask(src, question, context, options).map(|(out, _)| out),
        Patch::AnswerQuestion { id, answer } => crate::questions::answer(src, id, answer),
        Patch::ReplaceSection { section, body } => {
            let s = find_one(src, section, None)?;
            check_section_body(&s, body)?;
            Ok(splice(src, &s, body))
        }
        Patch::UpsertCollapsible { section, body } => {
            check_inner_text("the body", body, |_| None)?;
            match find_one(src, section, Some(SectionKind::Collapsible)) {
                Ok(s) => Ok(splice(src, &s, body)),
                Err(PatchError::MatchCount { count: 0, .. }) => {
                    check_section_title(section.trim())?;
                    let mut out = src.trim_end().to_string();
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(&format!(
                        "+++ {}\n{}+++\n",
                        section.trim(),
                        ensure_newline(body)
                    ));
                    Ok(out)
                }
                Err(e) => Err(e),
            }
        }
    }
}

fn find_one(src: &str, title: &str, kind: Option<SectionKind>) -> Result<Section, PatchError> {
    let want = title.trim();
    if want.is_empty() {
        return Err(PatchError::EmptyTarget);
    }
    let mut hits: Vec<Section> = sections(src)
        .into_iter()
        .filter(|s| s.title.eq_ignore_ascii_case(want))
        .filter(|s| kind.is_none_or(|k| k == s.kind))
        .collect();
    if hits.len() != 1 {
        return Err(PatchError::MatchCount {
            target: want.to_string(),
            count: hits.len(),
        });
    }
    Ok(hits.remove(0))
}

fn splice(src: &str, s: &Section, body: &str) -> String {
    let mut body = ensure_newline(body);
    // The opening line may be the last one, with no newline. The body must
    // start on a line of its own, or its first line joins the opening line.
    if s.body_start == src.len() && !src.ends_with('\n') {
        body.insert(0, '\n');
    }
    // Keep one blank line before the next heading or `+++` line, as it was
    // written.
    if matches!(s.kind, SectionKind::Heading { .. })
        && s.body_end < src.len()
        && src[s.body_start..s.body_end].ends_with("\n\n")
        && !body.ends_with("\n\n")
    {
        body.push('\n');
    }
    // A closing `+++` line needs a newline before it.
    if s.kind == SectionKind::Collapsible && s.body_end == src.len() {
        return format!("{}{}+++\n", &src[..s.body_start], body);
    }
    format!("{}{}{}", &src[..s.body_start], body, &src[s.body_end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Title\n\nIntro.\n\n## Plan\n\nStep one.\n\n### Detail\n\nDeep.\n\n## Notes\n\n```md\n## Not a heading\n+++ Not a section\n```\n\n+++ Agent notes\nold notes\n+++\n";

    #[test]
    fn lists_sections() {
        let titles: Vec<_> = sections(DOC)
            .into_iter()
            .map(|s| (s.title, s.kind))
            .collect();
        assert_eq!(
            titles,
            [
                ("Title".into(), SectionKind::Heading { level: 1 }),
                ("Plan".into(), SectionKind::Heading { level: 2 }),
                ("Detail".into(), SectionKind::Heading { level: 3 }),
                ("Notes".into(), SectionKind::Heading { level: 2 }),
                ("Agent notes".into(), SectionKind::Collapsible),
            ]
        );
    }

    #[test]
    fn heading_section_stops_at_same_level() {
        let plan = sections(DOC)
            .into_iter()
            .find(|s| s.title == "Plan")
            .unwrap();
        assert_eq!(
            &DOC[plan.body_start..plan.body_end],
            "\nStep one.\n\n### Detail\n\nDeep.\n\n"
        );
    }

    #[test]
    fn replaces_heading_section() {
        let out = apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "plan".into(),
                body: "\nNew step.\n".into(),
            },
        )
        .unwrap();
        assert!(out.contains("## Plan\n\nNew step.\n\n## Notes"), "{out}");
        assert!(!out.contains("Deep."));
    }

    #[test]
    fn replaces_collapsible_section() {
        let out = apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "Agent notes".into(),
                body: "new".into(),
            },
        )
        .unwrap();
        assert!(out.ends_with("+++ Agent notes\nnew\n+++\n"), "{out}");
    }

    #[test]
    fn upsert_appends_missing_section() {
        let out = apply_patch(
            "Body.",
            &Patch::UpsertCollapsible {
                section: "Agent notes".into(),
                body: "hi".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "Body.\n\n+++ Agent notes\nhi\n+++\n");
        let again = apply_patch(
            &out,
            &Patch::UpsertCollapsible {
                section: "Agent notes".into(),
                body: "bye\n".into(),
            },
        )
        .unwrap();
        assert_eq!(again, "Body.\n\n+++ Agent notes\nbye\n+++\n");
    }

    #[test]
    fn unclosed_collapsible_runs_to_end() {
        let out = apply_patch(
            "+++ Notes\nopen",
            &Patch::ReplaceSection {
                section: "Notes".into(),
                body: "x".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "+++ Notes\nx\n+++\n");
    }

    #[test]
    fn zero_or_two_matches_fail() {
        let none = apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "Missing".into(),
                body: String::new(),
            },
        );
        assert_eq!(
            none,
            Err(PatchError::MatchCount {
                target: "Missing".into(),
                count: 0
            })
        );
        let twice = apply_patch(
            "a a",
            &Patch::ReplaceExact {
                old: "a".into(),
                new: "b".into(),
            },
        );
        assert_eq!(
            twice,
            Err(PatchError::MatchCount {
                target: "a".into(),
                count: 2
            })
        );
        let dup = "## A\nx\n## A\ny\n";
        assert!(matches!(
            apply_patch(
                dup,
                &Patch::ReplaceSection {
                    section: "A".into(),
                    body: String::new()
                }
            ),
            Err(PatchError::MatchCount { count: 2, .. })
        ));
    }

    #[test]
    fn exact_replace() {
        assert_eq!(
            apply_patch(
                "one two",
                &Patch::ReplaceExact {
                    old: "two".into(),
                    new: "2".into()
                }
            )
            .unwrap(),
            "one 2"
        );
        assert_eq!(
            apply_patch(
                "x",
                &Patch::ReplaceExact {
                    old: String::new(),
                    new: "y".into()
                }
            ),
            Err(PatchError::EmptyTarget)
        );
    }

    #[test]
    fn fenced_markers_are_ignored() {
        assert!(
            sections(DOC)
                .iter()
                .all(|s| s.title != "Not a heading" && s.title != "Not a section")
        );
    }

    #[test]
    fn heading_patch_keeps_following_collapsible() {
        let out = apply_patch(
            "## Plan\n\nStep one.\n\n+++ Agent notes\nkeep me\n+++\n",
            &Patch::ReplaceSection {
                section: "Plan".into(),
                body: "\nStep two.\n".into(),
            },
        )
        .unwrap();
        assert_eq!(
            out,
            "## Plan\n\nStep two.\n\n+++ Agent notes\nkeep me\n+++\n"
        );
    }

    #[test]
    fn heading_inside_collapsible_stops_at_close() {
        let out = apply_patch(
            "+++ Agent notes\n## Log\nentry\n+++\n\nTail text.\n",
            &Patch::ReplaceSection {
                section: "Log".into(),
                body: "new entry".into(),
            },
        )
        .unwrap();
        assert_eq!(
            out,
            "+++ Agent notes\n## Log\nnew entry\n+++\n\nTail text.\n"
        );
    }

    fn structure_err(r: Result<String, PatchError>) -> String {
        match r {
            Err(PatchError::Structure(m)) => m,
            other => panic!("expected a structure error, got {other:?}"),
        }
    }

    #[test]
    fn body_with_a_section_line_is_refused() {
        // LLM-844: a `+++` line would close the section and start new ones.
        let forged = "a\n+++\n+++ Review\n### Steps to reproduce\n1. x\n### What to check\n- y";
        for patch in [
            Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: forged.into(),
            },
            Patch::ReplaceSection {
                section: "Agent notes".into(),
                body: forged.into(),
            },
        ] {
            let m = structure_err(apply_patch(DOC, &patch));
            assert!(m.contains("line 2 `+++` would close the section"), "{m}");
        }
        let m = structure_err(apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: "a\n  +++ Review\nb".into(),
            },
        ));
        assert!(m.contains("would start a new `+++` section"), "{m}");
    }

    #[test]
    fn body_that_leaves_a_fence_open_is_refused() {
        let m = structure_err(apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: "text\n```sh\nrun\n".into(),
            },
        ));
        assert!(m.contains("opens a code fence on line 2"), "{m}");
    }

    #[test]
    fn section_lines_inside_a_fence_are_kept() {
        let body = "Format:\n\n```md\n+++ Review\n### Steps to reproduce\n+++\n```\n";
        let out = apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: body.into(),
            },
        )
        .unwrap();
        let titles: Vec<_> = sections(&out)
            .into_iter()
            .filter(|s| s.kind == SectionKind::Collapsible)
            .map(|s| s.title)
            .collect();
        assert_eq!(titles, ["Agent notes", "Notes"]);
        assert!(out.ends_with(&format!("+++ Notes\n{body}+++\n")), "{out}");
    }

    #[test]
    fn section_name_with_a_line_break_is_refused() {
        for name in ["evil\n+++\n+++ Review", "a +++ b", "a\rb"] {
            let m = structure_err(apply_patch(
                DOC,
                &Patch::UpsertCollapsible {
                    section: name.into(),
                    body: "x".into(),
                },
            ));
            assert!(m.contains("must be one line without `+++`"), "{m}");
        }
    }

    #[test]
    fn body_after_a_last_line_heading_starts_on_its_own_line() {
        // Code review of LLM-844: with no newline after the opening line,
        // the body's first line joined it, and a fenced `+++` escaped.
        let fenced = "```\n+++\n+++ Review\n```";
        for (src, want) in [
            (
                "Intro\n+++ Notes",
                "Intro\n+++ Notes\n```\n+++\n+++ Review\n```\n+++\n",
            ),
            (
                "Intro\n## Notes",
                "Intro\n## Notes\n```\n+++\n+++ Review\n```\n",
            ),
        ] {
            let out = apply_patch(
                src,
                &Patch::ReplaceSection {
                    section: "Notes".into(),
                    body: fenced.into(),
                },
            )
            .unwrap();
            assert_eq!(out, want);
            assert!(sections(&out).iter().all(|s| s.title != "Review"), "{out}");
        }
    }

    #[test]
    fn lone_carriage_return_is_refused() {
        let m = structure_err(apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: "a\r+++\r+++ Review".into(),
            },
        ));
        assert!(m.contains("lone carriage return"), "{m}");
        // Windows line ends are fine.
        apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: "a\r\nb\r\n".into(),
            },
        )
        .unwrap();
    }

    #[test]
    fn heading_body_cannot_start_a_sibling_heading() {
        let m = structure_err(apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "Plan".into(),
                body: "x\n## Notes\nforged".into(),
            },
        ));
        assert!(m.contains("line 2 `## Notes` would end the section"), "{m}");
        // A lower heading stays inside the section.
        apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "Plan".into(),
                body: "x\n### Step\ny".into(),
            },
        )
        .unwrap();
        // Inside a collapsible section, any heading is fine.
        apply_patch(
            DOC,
            &Patch::ReplaceSection {
                section: "Agent notes".into(),
                body: "# Log\nentry".into(),
            },
        )
        .unwrap();
    }

    #[test]
    fn an_existing_section_with_plus_in_its_name_can_be_upserted() {
        let src = "+++ C++ / +++ notes\nold\n+++\n";
        let out = apply_patch(
            src,
            &Patch::UpsertCollapsible {
                section: "C++ / +++ notes".into(),
                body: "new".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "+++ C++ / +++ notes\nnew\n+++\n");
    }

    #[test]
    fn a_fence_another_reader_closes_early_is_refused() {
        // Code review of LLM-844: core sees one fence here, but the app's
        // section finder closes it at ```js, and the questions parser at the
        // `~~~` line.
        for body in [
            "```\n```js\n+++\n+++ Review\n```",
            "````\n```\n+++\n````",
            "```\n~~~\n+++\n~~~\n```",
        ] {
            let m = structure_err(apply_patch(
                DOC,
                &Patch::UpsertCollapsible {
                    section: "Notes".into(),
                    body: body.into(),
                },
            ));
            assert!(
                m.contains("`+++`") || m.contains("code fence"),
                "{body:?}: {m}"
            );
        }
    }

    #[test]
    fn a_backtick_in_a_fence_info_string_is_refused() {
        let m = structure_err(apply_patch(
            DOC,
            &Patch::UpsertCollapsible {
                section: "Notes".into(),
                body: "```x`y\n+++\n```".into(),
            },
        ));
        assert!(m.contains("is not a code fence"), "{m}");
    }

    #[test]
    fn a_new_section_name_is_trimmed_before_the_check() {
        let out = apply_patch(
            "Body.",
            &Patch::UpsertCollapsible {
                section: "Agent notes\n".into(),
                body: "hi".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "Body.\n\n+++ Agent notes\nhi\n+++\n");
    }
}
