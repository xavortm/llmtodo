//! JSON or table output, with `--fields` filtering.
//!
//! Every `--human` printer sends stored text through [`safe`] or
//! [`safe_text`], or prints with [`hprintln!`] and [`ehprintln!`], so a title
//! with terminal escapes cannot change the terminal (LLM-848). JSON output
//! keeps the text as it is: serde escapes control characters there.

use std::borrow::Cow;
use std::io::IsTerminal;

use llmtodo_api_types::{DepNode, Issue, IssueDetail, RelationSource, format_active_time};
use serde_json::{Map, Value};

/// `println!` for `--human` output: escapes control characters in the line,
/// but keeps newlines and tabs.
macro_rules! hprintln {
    ($($arg:tt)*) => {
        println!("{}", $crate::output::safe_text(&format!($($arg)*)))
    };
}

/// `eprintln!` with the same escaping as [`hprintln!`], for notes and
/// warnings that name stored text.
macro_rules! ehprintln {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::output::safe_text(&format!($($arg)*)))
    };
}

pub(crate) use {ehprintln, hprintln};

/// Escapes every control character, newlines included, so the text stays on
/// one line: ESC prints as `\u{1b}` and a newline as `\n`.
pub fn safe(s: &str) -> Cow<'_, str> {
    escape(s, |_| false)
}

/// Escapes every control character but newlines and tabs, for text that
/// spans lines, such as a description.
pub fn safe_text(s: &str) -> Cow<'_, str> {
    escape(s, |c| c == '\n' || c == '\t')
}

fn escape(s: &str, keep: impl Fn(char) -> bool) -> Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() && !keep(c)) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() && !keep(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

#[derive(Debug, Clone)]
pub struct Out {
    pub json: bool,
    pub fields: Option<Vec<String>>,
}

fn print_dep(n: &DepNode, indent: usize) {
    hprintln!(
        "{}{}  {}  depth {}  {}{}",
        "  ".repeat(indent),
        n.issue.key,
        n.issue.status.name,
        n.depth,
        safe(&n.issue.title),
        if n.truncated { "  ..." } else { "" }
    );
}

fn print_dep_tree(n: &DepNode, indent: usize) {
    print_dep(n, indent);
    for child in n.depends_on.iter().chain(&n.blocks) {
        print_dep_tree(child, indent + 1);
    }
}

impl Out {
    pub fn new(force_json: bool, force_human: bool, fields: Option<String>) -> Self {
        let json = if force_json {
            true
        } else if force_human {
            false
        } else {
            !std::io::stdout().is_terminal()
        };
        let fields = fields.map(|f| {
            f.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        });
        Self { json, fields }
    }

    /// Prints any value: JSON, or pretty JSON for a person.
    pub fn value(&self, v: Value) {
        let v = self.filter(v);
        if self.json {
            println!("{}", serde_json::to_string(&v).unwrap_or_default());
        } else {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        }
    }

    pub fn ser<T: serde::Serialize>(&self, v: &T) {
        self.value(serde_json::to_value(v).unwrap_or(Value::Null));
    }

    pub fn issues(&self, items: &[Issue]) {
        if self.json {
            return self.ser(&items);
        }
        if items.is_empty() {
            hprintln!("No issues.");
            return;
        }
        let rows: Vec<[String; 5]> = items
            .iter()
            .map(|i| {
                [
                    i.key.to_string(),
                    i.status.name.clone(),
                    if i.priority == llmtodo_api_types::Priority::None {
                        "-".into()
                    } else {
                        i.priority.to_string()
                    },
                    i.assignee
                        .as_ref()
                        .map(|a| a.name.clone())
                        .unwrap_or_else(|| "-".into()),
                    i.title.clone(),
                ]
            })
            .collect();
        table(&["KEY", "STATUS", "PRIORITY", "ASSIGNEE", "TITLE"], &rows);
    }

    /// A list: JSON, or a table with one row per item for a person
    /// (LLM-849). `empty` prints when the list is empty.
    pub fn list<T: serde::Serialize, const N: usize>(
        &self,
        items: &[T],
        headers: &[&str; N],
        row: impl Fn(&T) -> [String; N],
        empty: &str,
    ) {
        if self.json {
            return self.ser(&items);
        }
        if items.is_empty() {
            hprintln!("{empty}");
            return;
        }
        let rows: Vec<[String; N]> = items.iter().map(row).collect();
        table(headers, &rows);
    }

    /// A dependency tree: JSON, or one indented line per issue.
    pub fn deps(&self, root: &DepNode) {
        if self.json {
            return self.ser(root);
        }
        print_dep(root, 0);
        for (title, list) in [("Depends on", &root.depends_on), ("Blocks", &root.blocks)] {
            if !list.is_empty() {
                hprintln!("{title}:");
                for node in list {
                    print_dep_tree(node, 1);
                }
            }
        }
    }

    pub fn issue_detail(&self, d: &IssueDetail) {
        if self.json {
            return self.ser(d);
        }
        let i = &d.issue;
        hprintln!("{}  {}", i.key, safe(&i.title));
        let mut meta = vec![
            format!("status: {}", i.status.name),
            format!("priority: {}", i.priority),
        ];
        if let Some(a) = &i.assignee {
            meta.push(format!("assignee: {}", a.name));
        }
        if let Some(p) = &i.project {
            meta.push(format!("project: {p}"));
        }
        if let Some(p) = &i.parent {
            meta.push(format!("parent: {p}"));
        }
        if let Some(n) = i.order_step {
            meta.push(format!("step: {n}"));
        }
        if !i.labels.is_empty() {
            meta.push(format!("labels: {}", i.labels.join(", ")));
        }
        if let Some(w) = i.waiting_on {
            meta.push(format!("waiting on: {w}"));
        }
        if !i.wanted_executor.is_empty() {
            meta.push(format!("for: {}", i.wanted_executor));
        }
        hprintln!(
            "{}  ·  version {}",
            meta.join("  ·  "),
            i.description_version
        );
        if !i.open_blockers.is_empty() {
            let keys: Vec<String> = i.open_blockers.iter().map(|b| b.key.to_string()).collect();
            hprintln!("depth {}  ·  waits for {}", i.depth, keys.join(", "));
        }
        if let Some(c) = &i.claim {
            hprintln!(
                "claimed by {} in session {}{}",
                c.actor.name,
                c.session_id,
                c.branch
                    .as_ref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default()
            );
        }
        if let Some(a) = &i.analyzing {
            hprintln!(
                "analyzed by {} in session {} until {}",
                a.actor.name,
                a.session_id,
                a.expires_at
            );
        }
        if let Some(desc) = &i.description
            && !desc.trim().is_empty()
        {
            hprintln!("\n{}", desc.trim_end());
        }
        if !d.children.is_empty() {
            hprintln!("\nSub-issues:");
            for c in &d.children {
                hprintln!("  {}  [{}]  {}", c.key, c.status.name, safe(&c.title));
            }
        }
        if !d.relations.is_empty() {
            hprintln!("\nRelations:");
            for r in &d.relations {
                hprintln!(
                    "  {} {}  [{}]  {}{}",
                    r.direction,
                    r.issue.key,
                    r.issue.status.name,
                    safe(&r.issue.title),
                    if r.source == RelationSource::Order {
                        "  (order)"
                    } else {
                        ""
                    }
                );
            }
        }
        let g = &d.git;
        if g.branch.is_some() || g.worktree.is_some() || g.pr.is_some() || !g.commits.is_empty() {
            hprintln!("\nGit:");
            if let Some(b) = &g.branch {
                hprintln!("  branch: {b}");
            }
            if let Some(w) = &g.worktree {
                match &g.host {
                    Some(h) => hprintln!("  worktree: {w} (on {h})"),
                    None => hprintln!("  worktree: {w}"),
                }
            }
            if let Some(pr) = &g.pr {
                let state = pr
                    .state
                    .as_deref()
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default();
                hprintln!("  pr: {}{state}", pr.url);
            }
            for c in &g.commits {
                hprintln!("  {c}");
            }
        }
        if let Some(b) = &d.preview_build {
            hprintln!("\nPreview build:");
            match &b.host {
                Some(h) => hprintln!("  path: {} (on {h})", b.path),
                None => hprintln!("  path: {}", b.path),
            }
            let short = b.commit.get(..7).unwrap_or(&b.commit);
            let stale = if b.stale {
                " (stale: the branch moved on)"
            } else {
                ""
            };
            hprintln!("  commit: {short}{stale}");
            hprintln!("  built: {}", b.built_at);
        }
        if !d.attachments.is_empty() {
            hprintln!("\nAttachments:");
            for a in &d.attachments {
                hprintln!(
                    "  {}  {}",
                    a.kind,
                    a.title
                        .as_deref()
                        .map(|t| format!("{t} — {}", a.url))
                        .unwrap_or_else(|| a.url.clone())
                );
            }
        }
        if !d.comments.is_empty() {
            hprintln!("\nComments:");
            for c in &d.comments {
                hprintln!(
                    "  {} ({}):\n    {}",
                    c.author.as_ref().map(|a| a.name.as_str()).unwrap_or("?"),
                    c.created_at,
                    c.body.trim().replace('\n', "\n    ")
                );
            }
        }
        if !d.sessions.is_empty() {
            hprintln!("\nWork log:");
            for s in &d.sessions {
                hprintln!(
                    "  {}  {}  {}{}",
                    s.session_id,
                    s.actor.name,
                    s.last_seen_at,
                    s.branch
                        .as_ref()
                        .map(|b| format!("  {b}"))
                        .unwrap_or_default()
                );
                if s.usage.total_tokens > 0 {
                    hprintln!("    usage: {}", crate::commands::usage::fmt_usage(&s.usage));
                }
                if let Some(t) = s.active_seconds {
                    hprintln!("    active time: {}", format_active_time(t));
                }
                for c in &s.commits {
                    hprintln!("    {c}");
                }
                for n in &s.notes {
                    hprintln!("    note: {}", n.body.trim());
                }
            }
        }
        if d.usage.total_tokens > 0 {
            hprintln!("\nUsage: {}", crate::commands::usage::fmt_usage(&d.usage));
        }
        if let Some(t) = d.issue.active_seconds {
            hprintln!("Active time: {}", format_active_time(t));
        }
        let minutes = d.issue.estimate_minutes.map(|m| format!("{m} minutes"));
        let cost = d.issue.estimate_cost_usd.map(|c| format!("${c:.2}"));
        hprintln!(
            "Estimate: {} · {}",
            minutes.as_deref().unwrap_or("no time"),
            cost.as_deref().unwrap_or("no cost")
        );
    }

    fn filter(&self, v: Value) -> Value {
        let Some(fields) = &self.fields else { return v };
        match v {
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|i| pick(i, fields)).collect())
            }
            Value::Object(ref o) if o.contains_key("items") && o.contains_key("next_cursor") => {
                let mut o = o.clone();
                if let Some(Value::Array(items)) = o.remove("items") {
                    o.insert(
                        "items".into(),
                        Value::Array(items.into_iter().map(|i| pick(i, fields)).collect()),
                    );
                }
                Value::Object(o)
            }
            other => pick(other, fields),
        }
    }
}

/// A value's wire name, such as `started` for a status type, for a table
/// cell.
pub fn wire<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        Ok(Value::Null) | Err(_) => "-".into(),
        Ok(other) => other.to_string(),
    }
}

/// An optional cell: the text, or `-`.
pub fn or_dash(v: Option<&str>) -> String {
    v.filter(|s| !s.is_empty()).unwrap_or("-").to_string()
}

/// Keeps only the named fields. `status.name` keeps a nested field.
pub fn pick(v: Value, fields: &[String]) -> Value {
    let Value::Object(src) = v else { return v };
    let mut out = Map::new();
    for f in fields {
        let mut parts = f.split('.');
        let first = parts.next().unwrap_or_default();
        let rest: Vec<String> = parts.map(str::to_string).collect();
        if let Some(val) = src.get(first) {
            if rest.is_empty() {
                out.insert(first.to_string(), val.clone());
            } else {
                let nested = pick(val.clone(), &[rest.join(".")]);
                match out.get_mut(first) {
                    Some(Value::Object(existing)) => {
                        if let Value::Object(n) = nested {
                            existing.extend(n);
                        }
                    }
                    _ => {
                        out.insert(first.to_string(), nested);
                    }
                }
            }
        }
    }
    Value::Object(out)
}

/// Prints a table. Cells go through [`safe`], so each row stays one line.
pub fn table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) {
    let rows: Vec<Vec<Cow<'_, str>>> = rows
        .iter()
        .map(|r| r.iter().map(|c| safe(c)).collect())
        .collect();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i + 1 == N {
                s.push_str(c);
            } else {
                s.push_str(&format!("{c:<w$}  ", w = widths[i]));
            }
        }
        println!("{}", s.trim_end());
    };
    line(headers.to_vec());
    for r in &rows {
        line(r.iter().map(AsRef::as_ref).collect());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_nested_fields() {
        let v = json!({ "key": "ABC-1", "title": "t", "status": { "name": "Todo", "type": "unstarted" } });
        let f: Vec<String> = ["key", "status.name"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(
            pick(v, &f),
            json!({ "key": "ABC-1", "status": { "name": "Todo" } })
        );
    }

    #[test]
    fn escapes_control_characters() {
        assert_eq!(safe("plain"), "plain");
        assert!(matches!(safe("plain"), Cow::Borrowed(_)));
        assert_eq!(
            safe("a\x01\x07\x1b[31mred\nb\x7f\u{9b}"),
            "a\\u{1}\\u{7}\\u{1b}[31mred\\nb\\u{7f}\\u{9b}"
        );
        assert_eq!(safe_text("one\n\ttwo\x1b\r"), "one\n\ttwo\\u{1b}\\r");
        assert_eq!(safe("é ✓ 日本"), "é ✓ 日本");
    }
}
