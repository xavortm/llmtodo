//! JSON or table output, with `--fields` filtering.

use std::io::IsTerminal;

use llmtodo_api_types::{DepNode, Issue, IssueDetail, RelationSource, format_active_time};
use serde_json::{Map, Value};

/// Whether errors print as JSON bodies. `main` sets it once the flags are
/// read, so a failed stdout write can report its error in the same shape.
static JSON_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets the shape of the error that [`write_stdout`] prints.
pub fn set_json_errors(json: bool) {
    JSON_ERRORS.store(json, std::sync::atomic::Ordering::Relaxed);
}

/// Writes text to stdout. Every text write of the CLI goes through here, by
/// [`outln!`] and [`out!`] (LLM-839), and clippy refuses `println!`. Only
/// `file get` writes its bytes itself, because a file cut short by a closed
/// pipe is a failure.
///
/// `println!` panics when the reader closed the pipe early, as `| head`
/// does. Here a closed pipe ends the run quietly with exit code 0: the
/// reader took what it wanted. Any other write error, such as a full disk,
/// ends the run with exit code 1 and the error on stderr.
pub fn write_stdout(bytes: &[u8]) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        let message = format!("cannot write to stdout: {e}");
        if JSON_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
            write_stderr(
                format!(
                    "{}\n",
                    crate::error_body(llmtodo_api_types::ErrorCode::Internal, &message)
                )
                .as_bytes(),
            );
        } else {
            write_stderr(format!("error: {message}\n").as_bytes());
        }
        std::process::exit(llmtodo_api_types::ErrorCode::Internal.exit_code());
    }
}

/// Writes to stderr, and ignores a failure. `eprintln!` panics when stderr
/// is a closed pipe, as in `2>&1 | head`, and stderr has no better place to
/// report its own failure.
pub fn write_stderr(bytes: &[u8]) {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(bytes).and_then(|()| stderr.flush());
}

/// `print!` that ends the run quietly on a closed pipe. See [`write_stdout`].
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format!($($arg)*).as_bytes())
    };
}

/// `println!` that ends the run quietly on a closed pipe. See
/// [`write_stdout`].
macro_rules! outln {
    () => {
        $crate::output::write_stdout(b"\n")
    };
    ($($arg:tt)*) => {{
        let mut line = format!($($arg)*);
        line.push('\n');
        $crate::output::write_stdout(line.as_bytes())
    }};
}

/// `eprint!` that never panics. See [`write_stderr`].
macro_rules! err {
    ($($arg:tt)*) => {
        $crate::output::write_stderr(format!($($arg)*).as_bytes())
    };
}

/// `eprintln!` that never panics. See [`write_stderr`].
macro_rules! errln {
    ($($arg:tt)*) => {{
        let mut line = format!($($arg)*);
        line.push('\n');
        $crate::output::write_stderr(line.as_bytes())
    }};
}

pub(crate) use {err, errln, out, outln};

#[derive(Debug, Clone)]
pub struct Out {
    pub json: bool,
    pub fields: Option<Vec<String>>,
}

fn print_dep(n: &DepNode, indent: usize) {
    outln!(
        "{}{}  {}  depth {}  {}{}",
        "  ".repeat(indent),
        n.issue.key,
        n.issue.status.name,
        n.depth,
        n.issue.title,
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
            outln!("{}", serde_json::to_string(&v).unwrap_or_default());
        } else {
            outln!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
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
            outln!("No issues.");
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

    /// A dependency tree: JSON, or one indented line per issue.
    pub fn deps(&self, root: &DepNode) {
        if self.json {
            return self.ser(root);
        }
        print_dep(root, 0);
        for (title, list) in [("Depends on", &root.depends_on), ("Blocks", &root.blocks)] {
            if !list.is_empty() {
                outln!("{title}:");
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
        outln!("{}  {}", i.key, i.title);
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
        outln!(
            "{}  ·  version {}",
            meta.join("  ·  "),
            i.description_version
        );
        if !i.open_blockers.is_empty() {
            let keys: Vec<String> = i.open_blockers.iter().map(|b| b.key.to_string()).collect();
            outln!("depth {}  ·  waits for {}", i.depth, keys.join(", "));
        }
        if let Some(c) = &i.claim {
            outln!(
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
            outln!(
                "analyzed by {} in session {} until {}",
                a.actor.name,
                a.session_id,
                a.expires_at
            );
        }
        if let Some(desc) = &i.description
            && !desc.trim().is_empty()
        {
            outln!("\n{}", desc.trim_end());
        }
        if !d.children.is_empty() {
            outln!("\nSub-issues:");
            for c in &d.children {
                outln!("  {}  [{}]  {}", c.key, c.status.name, c.title);
            }
        }
        if !d.relations.is_empty() {
            outln!("\nRelations:");
            for r in &d.relations {
                outln!(
                    "  {} {}  [{}]  {}{}",
                    r.direction,
                    r.issue.key,
                    r.issue.status.name,
                    r.issue.title,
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
            outln!("\nGit:");
            if let Some(b) = &g.branch {
                outln!("  branch: {b}");
            }
            if let Some(w) = &g.worktree {
                match &g.host {
                    Some(h) => outln!("  worktree: {w} (on {h})"),
                    None => outln!("  worktree: {w}"),
                }
            }
            if let Some(pr) = &g.pr {
                let state = pr
                    .state
                    .as_deref()
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default();
                outln!("  pr: {}{state}", pr.url);
            }
            for c in &g.commits {
                outln!("  {c}");
            }
        }
        if let Some(b) = &d.preview_build {
            outln!("\nPreview build:");
            match &b.host {
                Some(h) => outln!("  path: {} (on {h})", b.path),
                None => outln!("  path: {}", b.path),
            }
            let short = b.commit.get(..7).unwrap_or(&b.commit);
            let stale = if b.stale {
                " (stale: the branch moved on)"
            } else {
                ""
            };
            outln!("  commit: {short}{stale}");
            outln!("  built: {}", b.built_at);
        }
        if !d.attachments.is_empty() {
            outln!("\nAttachments:");
            for a in &d.attachments {
                outln!(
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
            outln!("\nComments:");
            for c in &d.comments {
                outln!(
                    "  {} ({}):\n    {}",
                    c.author.as_ref().map(|a| a.name.as_str()).unwrap_or("?"),
                    c.created_at,
                    c.body.trim().replace('\n', "\n    ")
                );
            }
        }
        if !d.sessions.is_empty() {
            outln!("\nWork log:");
            for s in &d.sessions {
                outln!(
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
                    outln!("    usage: {}", crate::commands::usage::fmt_usage(&s.usage));
                }
                if let Some(t) = s.active_seconds {
                    outln!("    active time: {}", format_active_time(t));
                }
                for c in &s.commits {
                    outln!("    {c}");
                }
                for n in &s.notes {
                    outln!("    note: {}", n.body.trim());
                }
            }
        }
        if d.usage.total_tokens > 0 {
            outln!("\nUsage: {}", crate::commands::usage::fmt_usage(&d.usage));
        }
        if let Some(t) = d.issue.active_seconds {
            outln!("Active time: {}", format_active_time(t));
        }
        let minutes = d.issue.estimate_minutes.map(|m| format!("{m} minutes"));
        let cost = d.issue.estimate_cost_usd.map(|c| format!("${c:.2}"));
        outln!(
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

pub fn table<const N: usize>(headers: &[&str; N], rows: &[[String; N]]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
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
        outln!("{}", s.trim_end());
    };
    line(headers.to_vec());
    for r in rows {
        line(r.iter().map(String::as_str).collect());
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
}
