//! Claude Code, the first [`Harness`]. It sets `CLAUDECODE` and
//! `CLAUDE_CODE_SESSION_ID`, and keeps one JSON line per event in a
//! transcript under `~/.claude/projects`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{Harness, UsageMap, env};
use crate::TranscriptTotals;

/// The Claude Code harness.
pub struct ClaudeCode;

impl Harness for ClaudeCode {
    fn name(&self) -> &'static str {
        "claude-code"
    }

    fn detected(&self) -> bool {
        env("CLAUDECODE").is_some() || env("AI_AGENT").is_some_and(|a| a.starts_with("claude-code"))
    }

    fn session_id(&self) -> Option<String> {
        env("CLAUDE_CODE_SESSION_ID")
    }

    /// `AI_AGENT` looks like `claude-code_2-1-322_agent`.
    fn version(&self) -> Option<String> {
        env("AI_AGENT")
            .filter(|a| a.starts_with("claude-code"))
            .and_then(|a| a.split('_').nth(1).map(|v| v.replace('-', ".")))
    }

    fn effort(&self) -> Option<String> {
        env("CLAUDE_EFFORT")
    }

    fn transcript(&self, dir: &Path, session: &str) -> Option<PathBuf> {
        transcript_path(dir, session)
    }

    fn model(&self, transcript: &Path) -> Option<String> {
        model_from_transcript(transcript).map(|m| short_model(&m))
    }

    fn own_transcript(
        &self,
        transcript: &Path,
        session: &str,
        harness_session: &str,
    ) -> Option<PathBuf> {
        own_subagent_transcript(transcript, session, harness_session)
    }

    fn totals(&self, transcript: &Path, own: Option<&Path>, cache_dir: &Path) -> TranscriptTotals {
        let (usage, active_seconds) = cached_transcript_totals(transcript, cache_dir);
        TranscriptTotals {
            usage,
            active_seconds,
            files: Some(file_totals(transcript, own, cache_dir)),
            model: None,
            ack: None,
        }
    }
}

/// How much of the start of each subagent transcript
/// [`own_subagent_transcript`] reads. The brief is the first user line, and
/// a subagent sets its session in one of its first commands.
const OWN_HEAD_BYTES: u64 = 256 * 1024;

/// The subagent transcript of the subagent whose `LLMTODO_SESSION` is
/// `session`. Claude Code gives a subagent its parent's session ID and no
/// ID of its own in the environment, so the file is found by its text.
/// Two rules, in order:
///
/// 1. its agent ran `LLMTODO_SESSION=<session>` in a command, in its first
///    tool calls;
/// 2. its brief, the first user line, sets `LLMTODO_SESSION=<session>`.
///
/// A brief that only names the session counts for nothing: a parent names
/// its own session in the briefs it writes. The first rule that exactly one
/// file meets picks it. A rule that several files meet narrows the next
/// rule to those files, and a rule no file meets is skipped. When several
/// files still meet a rule, a later subagent reused an earlier one's
/// session name, and the newest file is the one at work. `$CLAUDE_CODE_SESSION_ID-x` in the text stands
/// for `<harness_session>-x`, as the guide tells parents to write the
/// brief, and the value may be quoted. None when no file meets a rule:
/// then the caller counts as the main agent, as before LLM-921.
fn own_subagent_transcript(
    transcript: &Path,
    session: &str,
    harness_session: &str,
) -> Option<PathBuf> {
    use std::io::Read;
    let mut needles = vec![session.to_string()];
    if let Some(rest) = session.strip_prefix(harness_session) {
        needles.push(format!("$CLAUDE_CODE_SESSION_ID{rest}"));
        needles.push(format!("${{CLAUDE_CODE_SESSION_ID}}{rest}"));
    }
    let assigns: Vec<String> = needles
        .iter()
        .flat_map(|n| ["", "\"", "'"].map(|q| format!("LLMTODO_SESSION={q}{n}")))
        .collect();
    let sets = |text: &str| assigns.iter().any(|a| names(text, a));
    // Each file with the rules it meets and when it last changed.
    let mut files: Vec<(PathBuf, [bool; 2], Option<std::time::SystemTime>)> = Vec::new();
    for f in transcript_files(transcript).into_iter().skip(1) {
        let Ok(file) = std::fs::File::open(&f) else {
            continue;
        };
        let changed = file.metadata().and_then(|m| m.modified()).ok();
        let mut head = Vec::new();
        if file.take(OWN_HEAD_BYTES).read_to_end(&mut head).is_err() {
            continue;
        }
        let head = String::from_utf8_lossy(&head);
        let mut brief: Option<String> = None;
        let mut ran = false;
        for line in head.lines() {
            let user = brief.is_none() && line.contains("\"type\":\"user\"");
            let tool = !ran && line.contains("\"tool_use\"") && line.contains("LLMTODO_SESSION");
            if !(user || tool) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let content = &v["message"]["content"];
            if user && v["type"] == "user" {
                brief = Some(message_text(content));
            }
            if tool && v["type"] == "assistant" {
                ran = content.as_array().is_some_and(|parts| {
                    parts.iter().any(|p| {
                        p["type"] == "tool_use" && p["input"]["command"].as_str().is_some_and(sets)
                    })
                });
            }
        }
        files.push((f, [ran, sets(&brief.unwrap_or_default())], changed));
    }
    let mut left: Option<Vec<&(PathBuf, [bool; 2], _)>> = None;
    for rule in 0..2 {
        let from = left.clone().unwrap_or_else(|| files.iter().collect());
        let meet: Vec<_> = from.into_iter().filter(|f| f.1[rule]).collect();
        match meet.len() {
            0 => {}
            1 => return Some(meet[0].0.clone()),
            _ => left = Some(meet),
        }
    }
    left?.into_iter().max_by_key(|f| f.2).map(|f| f.0.clone())
}

/// The text of a message's content: a string, or its text parts.
fn message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// True when `text` holds `needle` as a whole session name: no name
/// character follows it, so `s-build9` does not match `s-build92`.
fn names(text: &str, needle: &str) -> bool {
    let name_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    // A needle that starts with a name character must not continue one.
    let starts_name = needle.chars().next().is_some_and(name_char);
    text.match_indices(needle).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + needle.len()..].chars().next();
        !after.is_some_and(name_char) && !(starts_name && before.is_some_and(name_char))
    })
}

/// The usage and active time of each file of a transcript, on its own,
/// with the main transcript first. Files with nothing in them are left out,
/// except the main transcript. Each file keeps its own cache in
/// `cache_dir/files/<session>/`, named after its path in the session's
/// folder, since two folders may hold files of the same name.
fn file_totals(
    transcript: &Path,
    own: Option<&Path>,
    cache_dir: &Path,
) -> llmtodo_api_types::TranscriptFiles {
    let family = transcript
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "transcript".into());
    let folder = transcript.with_extension("");
    let dir = cache_dir.join("files").join(family);
    let mut files = Vec::new();
    for (i, f) in transcript_files(transcript).into_iter().enumerate() {
        let name = if i == 0 {
            "_main.json".to_string()
        } else {
            let rel = f.strip_prefix(&folder).unwrap_or(&f).with_extension("");
            format!("{}.json", rel.to_string_lossy().replace(['/', '\\'], "__"))
        };
        let (usage, active_seconds) = cached_totals(std::slice::from_ref(&f), &dir.join(name));
        if i > 0 && usage.is_empty() && active_seconds == 0 {
            continue;
        }
        files.push(llmtodo_api_types::TranscriptFileTotals {
            path: f.display().to_string(),
            usage,
            active_seconds,
        });
    }
    llmtodo_api_types::TranscriptFiles {
        main: transcript.display().to_string(),
        own: own.map(|p| p.display().to_string()),
        files,
        complete: true,
    }
}

/// `claude-opus-5-5` becomes `opus-5.5`.
fn short_model(id: &str) -> String {
    let id = id.trim().trim_start_matches("claude-");
    let id = id.split('[').next().unwrap_or(id);
    let parts: Vec<&str> = id.split('-').collect();
    let n = parts.len();
    if n >= 3
        && parts[n - 1].chars().all(|c| c.is_ascii_digit())
        && parts[n - 2].chars().all(|c| c.is_ascii_digit())
        && parts[n - 1].len() <= 2
    {
        format!(
            "{}-{}.{}",
            parts[..n - 2].join("-"),
            parts[n - 2],
            parts[n - 1]
        )
    } else {
        id.to_string()
    }
}

/// Claude Code keeps transcripts in `~/.claude/projects/<slug>/<session>.jsonl`,
/// where the slug is the project path with every `/` and `.` as `-`.
fn transcript_path(project_dir: &Path, session: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let slug: String = project_dir
        .to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect();
    let p = home
        .join(".claude/projects")
        .join(slug)
        .join(format!("{session}.jsonl"));
    if p.is_file() {
        return Some(p);
    }
    // The session may have started in a parent folder; search by file name.
    let dir = home.join(".claude/projects");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path().join(format!("{session}.jsonl")))
        .find(|p| p.is_file())
}

/// The model of the latest assistant turn in a transcript.
fn model_from_transcript(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(256 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let needle = "\"model\":\"";
    let at = text.rfind(needle)? + needle.len();
    let end = text[at..].find('"')? + at;
    let m = &text[at..end];
    (m.starts_with("claude") && m != "<synthetic>").then(|| m.to_string())
}

/// What [`cached_transcript_usage`] keeps between calls. Its size stays
/// bounded: old requests and old time marks fold into running totals, so
/// a long session does not rewrite an ever larger file on each write.
#[derive(Debug, Default, serde::Serialize, Deserialize)]
struct UsageCache {
    /// Bumped when the format or the parsing changes.
    format: u32,
    /// Bytes parsed so far, by file. Always the end of a whole line.
    offsets: std::collections::BTreeMap<String, u64>,
    /// The usage of every request that left `recent`, by model key.
    #[serde(default)]
    settled: UsageMap,
    /// The latest requests, oldest first: the request ID, the model key
    /// and the last usage line seen for it. One request can span several
    /// lines, and those lines may fall in two calls, so a request stays
    /// here until [`RECENT_REQUESTS`] newer ones arrived.
    #[serde(default)]
    recent: Vec<(String, String, llmtodo_api_types::TokenUsage)>,
    /// The active milliseconds between marks that left `marks`.
    #[serde(default)]
    settled_ms: i64,
    /// The time marks of the recent lines, sorted by time. The first one
    /// is the anchor of the settled part. See [`super::active_time`].
    #[serde(default)]
    marks: Vec<super::active_time::Mark>,
}

/// Bumped when the format or the parsing changes. 4 skips implausible lines
/// (LLM-840), so a cache that summed one is parsed again. 5 stops counting
/// waits for subagents and in them (LLM-921).
const USAGE_CACHE_FORMAT: u32 = 5;

/// How many requests [`UsageCache::recent`] keeps by ID.
const RECENT_REQUESTS: usize = 256;

/// Marks older than this, before the newest mark, fold into
/// [`UsageCache::settled_ms`]. A later call reads only lines written after
/// the previous one, so no new mark lands that far back.
const MARK_SETTLE_MS: i64 = 60 * 60 * 1000;

impl UsageCache {
    /// Records the latest usage line of one request.
    fn record(&mut self, id: String, model: String, usage: llmtodo_api_types::TokenUsage) {
        // A repeated ID is nearly always the latest request, so look from
        // the end.
        if let Some(r) = self.recent.iter_mut().rev().find(|r| r.0 == id) {
            r.1 = model;
            r.2 = usage;
        } else {
            self.recent.push((id, model, usage));
        }
    }

    /// Folds the requests and the marks that can no longer change into the
    /// running totals.
    fn settle(&mut self) {
        if self.recent.len() > RECENT_REQUESTS {
            let old = self.recent.len() - RECENT_REQUESTS;
            for (_, model, u) in self.recent.drain(..old) {
                self.settled.entry(model).or_default().add(&u);
            }
        }
        self.marks.sort_unstable_by_key(|m| m.0);
        let Some(newest) = self.marks.last().map(|m| m.0) else {
            return;
        };
        // Keep the last old mark as the anchor of the gap to the next one.
        let old = self
            .marks
            .partition_point(|m| m.0 < newest - MARK_SETTLE_MS);
        if old > 1 {
            self.settled_ms += super::active_time::active_ms(&self.marks[..old]);
            self.marks.drain(..old - 1);
        }
    }

    fn usage(&self) -> UsageMap {
        let mut out = self.settled.clone();
        for (_, model, u) in &self.recent {
            out.entry(model.clone()).or_default().add(u);
        }
        out
    }

    fn active_seconds(&self) -> u64 {
        ((self.settled_ms + super::active_time::active_ms(&self.marks)) / 1000) as u64
    }
}

/// The transcript and its subagent transcripts, which live in a folder named
/// after the session.
fn transcript_files(path: &Path) -> Vec<PathBuf> {
    let mut files = vec![path.to_path_buf()];
    if let Some(dir) = path
        .to_str()
        .and_then(|p| p.strip_suffix(".jsonl"))
        .map(PathBuf::from)
    {
        collect_jsonl(&dir, &mut files, 0);
    }
    files
}

/// Parses the whole lines of `text` and passes each usage line to
/// `record` as its request ID, model key and usage. `base` is the byte
/// offset of `text` in the file, used as the ID of a line without one.
fn parse_usage_lines(
    file: &Path,
    text: &str,
    base: u64,
    record: &mut impl FnMut(String, String, llmtodo_api_types::TokenUsage),
) {
    let mut at = base;
    for line in text.split_inclusive('\n') {
        let line_at = at;
        at += line.len() as u64;
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let msg = &v["message"];
        let u = &msg["usage"];
        let Some(model) = msg["model"].as_str().filter(|m| m.starts_with("claude")) else {
            continue;
        };
        let n64 = |x: &serde_json::Value| x.as_u64().unwrap_or(0);
        let (w5, w1) = match u["cache_creation"].as_object() {
            Some(cc) => (
                n64(&cc["ephemeral_5m_input_tokens"]),
                n64(&cc["ephemeral_1h_input_tokens"]),
            ),
            None => (n64(&u["cache_creation_input_tokens"]), 0),
        };
        let key = if u["speed"] == "fast" {
            format!("{model}:fast")
        } else {
            model.to_string()
        };
        let usage = llmtodo_api_types::TokenUsage {
            requests: 1,
            input: n64(&u["input_tokens"]),
            output: n64(&u["output_tokens"]),
            cache_write_5m: w5,
            cache_write_1h: w1,
            cache_read: n64(&u["cache_read_input_tokens"]),
        };
        // A damaged or made-up line counts nothing (LLM-840).
        if !usage.is_plausible() {
            continue;
        }
        let id = v["requestId"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("{}@{line_at}", file.display()));
        record(id, key, usage);
    }
}

/// Sums token usage by model over a Claude Code transcript, plus any
/// subagent transcripts in the session's folder. One API request can appear
/// on several lines, so each request ID counts once, with its last line.
/// The tests check [`cached_transcript_usage`] against it.
#[cfg(test)]
fn transcript_usage(path: &Path) -> UsageMap {
    let mut requests = std::collections::BTreeMap::new();
    for f in transcript_files(path) {
        if let Ok(text) = std::fs::read_to_string(&f) {
            parse_usage_lines(&f, &text, 0, &mut |id, model, u| {
                requests.insert(id, (model, u));
            });
        }
    }
    let mut out = UsageMap::new();
    for (model, u) in requests.values() {
        out.entry(model.clone()).or_default().add(u);
    }
    out
}

/// Same result as [`transcript_usage`], but it parses only the lines added
/// since the last call. The state is kept in `cache_dir`, one file per
/// transcript. A file that got shorter starts the cache over.
#[cfg(test)]
fn cached_transcript_usage(path: &Path, cache_dir: &Path) -> UsageMap {
    cached_transcript_totals(path, cache_dir).0
}

/// The usage by model and the active seconds of a transcript and its
/// subagent transcripts together, on one timeline. The state is kept as
/// [`cached_transcript_usage`] describes.
fn cached_transcript_totals(path: &Path, cache_dir: &Path) -> (UsageMap, u64) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().replace(".jsonl", ".json"))
        .unwrap_or_else(|| "transcript.json".into());
    cached_totals(&transcript_files(path), &cache_dir.join(name))
}

/// The usage by model and the active seconds of `files` together, with
/// the state kept in `cache_path`.
fn cached_totals(files: &[PathBuf], cache_path: &Path) -> (UsageMap, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let mut cache: UsageCache = std::fs::read(cache_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|c: &UsageCache| c.format == USAGE_CACHE_FORMAT)
        .unwrap_or_default();
    let shrunk = files.iter().any(|f| {
        let len = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        cache
            .offsets
            .get(&f.display().to_string())
            .is_some_and(|&o| len < o)
    });
    if shrunk {
        cache = UsageCache::default();
    }
    cache.format = USAGE_CACHE_FORMAT;
    let mut changed = shrunk;
    for f in files {
        let key = f.display().to_string();
        let from = cache.offsets.get(&key).copied().unwrap_or(0);
        let Ok(mut file) = std::fs::File::open(f) else {
            continue;
        };
        if file.seek(SeekFrom::Start(from)).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            continue;
        }
        // A line still being written waits for the next call.
        let Some(end) = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1) else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf[..end]);
        parse_usage_lines(f, &text, from, &mut |id, model, u| {
            cache.record(id, model, u)
        });
        cache
            .marks
            .extend(text.lines().filter_map(super::active_time::mark));
        cache.offsets.insert(key, from + end as u64);
        changed = true;
    }
    if changed {
        cache.settle();
    }
    if changed
        && cache_path
            .parent()
            .is_some_and(|d| std::fs::create_dir_all(d).is_ok())
    {
        // Write to a temp file, then rename, so a parallel call never reads
        // half a file.
        let tmp = cache_path.with_extension(format!("json.{}.tmp", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec(&cache)
            && std::fs::write(&tmp, bytes).is_ok()
            && std::fs::rename(&tmp, cache_path).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    (cache.usage(), cache.active_seconds())
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "tool-results") {
                collect_jsonl(&p, out, depth + 1);
            }
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn cached_totals_count_active_time_across_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let cache = dir.path().join("cache");
        let line = |at: &str| format!("{{\"type\":\"assistant\",\"timestamp\":\"{at}\"}}\n");
        std::fs::write(
            &path,
            line("2026-11-11T07:00:00Z") + &line("2026-11-11T07:01:00Z"),
        )
        .unwrap();
        assert_eq!(cached_transcript_totals(&path, &cache).1, 60);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, line("2026-11-11T07:03:00Z").as_bytes()).unwrap();
        assert_eq!(cached_transcript_totals(&path, &cache).1, 180);
    }
    use super::*;

    /// A long session keeps a bounded cache, and its totals still match a
    /// full parse.
    #[test]
    fn cache_stays_bounded_over_a_long_session() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let t = dir.path().join("long.jsonl");
        let start: jiff::Timestamp = "2026-11-11T07:00:00Z".parse().unwrap();
        let mut full_marks = Vec::new();
        for i in 0..(RECENT_REQUESTS as i64 * 3) {
            let at = start + jiff::SignedDuration::from_secs(i * 30);
            let mark = format!("{{\"type\":\"assistant\",\"timestamp\":\"{at}\"}}\n");
            full_marks.extend(super::super::active_time::mark(mark.trim_end()));
            append(&t, &mark);
            append(&t, &usage_line(&format!("r{i}"), "claude-opus-5-5", 10, 1));
            if i % 50 == 0 {
                cached_transcript_totals(&t, &cache);
            }
        }
        let (usage, seconds) = cached_transcript_totals(&t, &cache);
        assert_eq!(usage, transcript_usage(&t));
        assert_eq!(
            seconds,
            super::super::active_time::active_seconds(&full_marks)
        );
        let state: UsageCache =
            serde_json::from_slice(&std::fs::read(cache.join("long.json")).unwrap()).unwrap();
        assert!(
            state.recent.len() <= RECENT_REQUESTS,
            "{}",
            state.recent.len()
        );
        assert!(state.marks.len() < 200, "{}", state.marks.len());
        assert!(state.settled_ms > 0);
    }

    /// LLM-921: a session name matches only as a whole name.
    #[test]
    fn names_match_whole_session_names() {
        assert!(names("LLMTODO_SESSION=s-a.", "s-a"));
        assert!(names("\"s-a\"", "s-a"));
        assert!(names("x=s-a\\n", "s-a"));
        assert!(!names("LLMTODO_SESSION=s-a2", "s-a"));
        assert!(!names("xs-a", "s-a"));
        // The text is decoded, so a line break or a tab ends a name.
        assert!(names("cd /x\nLLMTODO_SESSION=s-a", "LLMTODO_SESSION=s-a"));
        assert!(names("a\ts-a b", "s-a"));
        assert!(names(
            "$CLAUDE_CODE_SESSION_ID-a and",
            "$CLAUDE_CODE_SESSION_ID-a"
        ));
    }

    /// LLM-921: a subagent's own transcript is the one file whose agent ran
    /// the export of its session, else the one file whose brief sets it. A
    /// brief that only names the session counts for nothing: no file gives
    /// None.
    #[test]
    fn own_subagent_transcript_is_found_by_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("S.jsonl");
        append(&main, "{\"type\":\"user\"}\n");
        let subs = dir.path().join("S/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let brief = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({ "type": "user", "message": { "content": text } })
            )
        };
        let ran = |cmd: &str| {
            format!(
                "{}\n",
                serde_json::json!({ "type": "assistant", "message": { "content": [
                    { "type": "tool_use", "input": { "command": cmd } }
                ] } })
            )
        };
        let a = subs.join("agent-a.jsonl");
        let b = subs.join("agent-b.jsonl");
        let c = subs.join("agent-c.jsonl");
        // a's brief uses the guide's form; b's names a's session in passing.
        append(&a, &brief("Use LLMTODO_SESSION=$CLAUDE_CODE_SESSION_ID-a."));
        append(&b, &brief("Agent S-a works beside you. You are S-b."));
        append(&c, &brief("Read the code."));
        let own = |session: &str| own_subagent_transcript(&main, session, "S");
        assert_eq!(own("S-a"), Some(a.clone()));
        // A main agent with a session of its own names it in the briefs it
        // writes; that does not make it a subagent (code review pass 2).
        assert_eq!(own("S-b"), None);
        assert_eq!(own("S-x"), None);
        // b's agent runs the export of b's session: that settles b.
        append(&a, &brief("Also tell S-b hello."));
        append(
            &b,
            &ran("cd /repo\nLLMTODO_SESSION=S-b llmtodo issue view ABC-1"),
        );
        assert_eq!(own("S-b"), Some(b.clone()));
        // A brief over several lines sets the session on a line of its own,
        // and another brief names it in passing.
        let f = subs.join("agent-f.jsonl");
        append(
            &f,
            &brief("Build ABC-9.\nLLMTODO_SESSION=S-f\nThen report."),
        );
        append(&subs.join("agent-g.jsonl"), &brief("S-f works beside you."));
        assert_eq!(own("S-f"), Some(f));
        // Two briefs name c's session, and none sets it.
        std::fs::write(&c, brief("You are S-c.")).unwrap();
        std::fs::write(subs.join("agent-e.jsonl"), brief("S-c and you share it.")).unwrap();
        assert_eq!(own("S-c"), None);
        // A session with no subagent files.
        let lone = dir.path().join("L.jsonl");
        append(&lone, "{}\n");
        assert_eq!(own_subagent_transcript(&lone, "L-a", "L"), None);
    }

    /// LLM-921, code review: a quoted value counts, only a command counts
    /// as running the export, an ambiguous rule narrows the next one, and
    /// a fork's brief is its first user line, after the lines a fork
    /// starts with.
    #[test]
    fn own_subagent_transcript_reads_quotes_commands_and_forks() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("S.jsonl");
        append(&main, "{\"type\":\"user\"}\n");
        let subs = dir.path().join("S/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let line = |v: serde_json::Value| format!("{v}\n");
        let brief = |text: &str| {
            line(serde_json::json!({ "type": "user", "message": { "content": text } }))
        };
        let ran = |cmd: &str| {
            line(
                serde_json::json!({ "type": "assistant", "message": { "content": [
                { "type": "tool_use", "name": "Bash", "input": { "command": cmd } }
            ] } }),
            )
        };
        let said = |text: &str| {
            line(
                serde_json::json!({ "type": "assistant", "message": { "content": [
                { "type": "text", "text": text }
            ] } }),
            )
        };
        let own = |session: &str| own_subagent_transcript(&main, session, "S");

        // Quoted values, in a command and in a brief.
        let q = subs.join("agent-q.jsonl");
        append(&q, &brief("Work."));
        append(
            &q,
            &ran("export LLMTODO_SESSION=\"$CLAUDE_CODE_SESSION_ID-q\""),
        );
        assert_eq!(own("S-q"), Some(q.clone()));
        let r = subs.join("agent-r.jsonl");
        append(&r, &brief("export LLMTODO_SESSION='S-r'"));
        assert_eq!(own("S-r"), Some(r.clone()));

        // Text that only shows the export is no command.
        let t = subs.join("agent-t.jsonl");
        append(&t, &brief("You are LLMTODO_SESSION=S-t."));
        let u = subs.join("agent-u.jsonl");
        append(&u, &brief("Read the code."));
        append(&u, &said("Others run LLMTODO_SESSION=S-t here."));
        assert_eq!(own("S-t"), Some(t.clone()));

        // Two briefs set S-v; the agent of one of them ran it. Two briefs
        // name S-w; only one sets it.
        let v1 = subs.join("agent-v1.jsonl");
        let v2 = subs.join("agent-v2.jsonl");
        append(&v1, &brief("LLMTODO_SESSION=S-v; S-w waits."));
        append(&v2, &brief("LLMTODO_SESSION=S-v; LLMTODO_SESSION=S-w"));
        append(&v2, &ran("LLMTODO_SESSION=S-v llmtodo issue view ABC-1"));
        assert_eq!(own("S-v"), Some(v2.clone()));
        assert_eq!(own("S-w"), Some(v2.clone()));

        // Two agents ran S-z's export, one to look at the other's work.
        // Only one brief sets it: the first rule narrows the second.
        let z1 = subs.join("agent-z1.jsonl");
        let z2 = subs.join("agent-z2.jsonl");
        append(&z1, &brief("LLMTODO_SESSION=S-z"));
        append(&z1, &ran("export LLMTODO_SESSION=S-z"));
        append(&z2, &brief("Check S-z."));
        append(&z2, &ran("LLMTODO_SESSION=S-z llmtodo session show"));
        assert_eq!(own("S-z"), Some(z1));

        // A fork starts with a system line and attachments.
        let fork = subs.join("agent-fork.jsonl");
        append(
            &fork,
            &line(
                serde_json::json!({ "type": "system", "subtype": "compact_boundary", "content": "Conversation compacted" }),
            ),
        );
        append(
            &fork,
            &line(serde_json::json!({ "type": "attachment", "attachment": {} })),
        );
        append(
            &fork,
            &line(
                serde_json::json!({ "type": "user", "message": { "content": [
            { "type": "text", "text": "Review it. LLMTODO_SESSION=S-fork" }
        ] } }),
            ),
        );
        assert_eq!(own("S-fork"), Some(fork));
    }

    /// LLM-921, code review: the parent's wait for a foreground subagent
    /// counts in the subagent's file only, so 8 minutes show as 8.
    #[test]
    fn a_foreground_subagent_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let main = dir.path().join("S.jsonl");
        let sub = dir.path().join("S/subagents/agent-a.jsonl");
        std::fs::create_dir_all(sub.parent().unwrap()).unwrap();
        let at = |m: u32| format!("2026-11-11T07:{m:02}:00Z");
        let assistant =
            |m: u32| format!("{{\"type\":\"assistant\",\"timestamp\":\"{}\"}}\n", at(m));
        append(&main, &assistant(0));
        append(
            &main,
            &format!(
                "{}\n",
                serde_json::json!({ "type": "user", "timestamp": at(8),
                "toolUseResult": { "agentId": "a", "status": "completed" },
                "message": { "content": [{ "type": "tool_result" }] } })
            ),
        );
        for m in 0..=8 {
            append(&sub, &assistant(m));
        }
        let r = file_totals(&main, None, &cache);
        let total: u64 = r.files.iter().map(|f| f.active_seconds).sum();
        assert_eq!(total, 8 * 60);
    }

    /// LLM-921, code review: two files of one name in two folders keep two
    /// caches, so neither counts the other's usage.
    #[test]
    fn files_of_one_name_in_two_folders_count_apart() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let main = dir.path().join("S.jsonl");
        append(&main, "{\"type\":\"user\"}\n");
        let one = dir.path().join("S/subagents/agent-1.jsonl");
        let two = dir.path().join("S/workflows/run-2/agent-1.jsonl");
        for f in [&one, &two] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        }
        append(&one, &usage_line("r1", "claude-opus-5-5", 10, 1));
        append(&two, &usage_line("r2", "claude-opus-5-5", 20, 1));
        for _ in 0..2 {
            let r = file_totals(&main, None, &cache);
            let input = |p: &Path| {
                r.files
                    .iter()
                    .find(|f| f.path == p.display().to_string())
                    .unwrap()
                    .usage["claude-opus-5-5"]
                    .input
            };
            assert_eq!((input(&one), input(&two)), (10, 20));
        }
    }

    /// LLM-921: each file reports on its own, the main transcript first,
    /// and a file with nothing in it is left out.
    #[test]
    fn file_totals_report_each_file_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let main = dir.path().join("S.jsonl");
        let subs = dir.path().join("S/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        append(&main, &usage_line("m1", "claude-opus-5-5", 10, 1));
        append(
            &subs.join("agent-a.jsonl"),
            &usage_line("a1", "claude-sonnet-5-5", 20, 2),
        );
        append(&subs.join("agent-b.jsonl"), "{\"type\":\"progress\"}\n");
        let own = subs.join("agent-a.jsonl");
        let r = file_totals(&main, Some(&own), &cache);
        assert_eq!(r.main, main.display().to_string());
        assert_eq!(r.own, Some(own.display().to_string()));
        let paths: Vec<&str> = r.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            [main.display().to_string(), own.display().to_string()]
        );
        assert_eq!(r.files[0].usage["claude-opus-5-5"].input, 10);
        assert_eq!(r.files[1].usage["claude-sonnet-5-5"].input, 20);
        // The whole transcript's cache is a separate file, as before.
        assert_eq!(
            cached_transcript_usage(&main, &cache).len(),
            2,
            "both models together"
        );
        assert!(cache.join("files/S/subagents__agent-a.json").is_file());
    }

    #[test]
    fn models() {
        assert_eq!(short_model("claude-opus-5-5"), "opus-5.5");
        assert_eq!(short_model("claude-sonnet-5-5[1m]"), "sonnet-5.5");
        assert_eq!(short_model("qwen3-coder"), "qwen3-coder");
    }

    fn usage_line(id: &str, model: &str, input: u64, output: u64) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "requestId": id,
                "message": { "model": model, "usage": {
                    "input_tokens": input, "output_tokens": output,
                    "cache_read_input_tokens": 7,
                    "cache_creation": { "ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 1 }
                }}
            })
        )
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    /// LLM-840: a line with counts no request can use counts nothing, so
    /// the sums never overflow.
    #[test]
    fn implausible_lines_count_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("s1.jsonl");
        append(&t, &usage_line("r1", "claude-opus-5-5", u64::MAX, 1));
        append(&t, &usage_line("r2", "claude-opus-5-5", u64::MAX, 1));
        append(
            &t,
            &usage_line("r3", "claude-opus-5-5", 9_223_372_036_854_775_808, 1),
        );
        append(&t, &usage_line("r4", "claude-opus-5-5", 10, 1));
        let u = transcript_usage(&t)["claude-opus-5-5"];
        assert_eq!((u.requests, u.input), (1, 10));
    }

    /// Each call parses only the new lines, and still gives the same totals
    /// as a full parse: a request split over two calls counts once, a half
    /// written line waits, and subagent files count.
    #[test]
    fn cached_usage_matches_a_full_parse() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let t = dir.path().join("s1.jsonl");
        let sub = dir.path().join("s1/subagents/agent-a.jsonl");
        std::fs::create_dir_all(sub.parent().unwrap()).unwrap();

        append(&t, "{\"type\":\"user\"}\n");
        append(&t, &usage_line("r1", "claude-opus-5-5", 10, 1));
        let check = |step: &str| {
            assert_eq!(
                cached_transcript_usage(&t, &cache),
                transcript_usage(&t),
                "{step}"
            );
        };
        check("first call");
        // The same request again, with more output, after the cache saved.
        append(&t, &usage_line("r1", "claude-opus-5-5", 10, 5));
        append(&t, &usage_line("r2", "claude-opus-5-5", 20, 2));
        check("request split over two calls");
        assert_eq!(
            cached_transcript_usage(&t, &cache)["claude-opus-5-5"].requests,
            2
        );

        // A half written line is not counted until it ends.
        let line = usage_line("r3", "claude-sonnet-5-5", 4, 4);
        let (a, b) = line.split_at(30);
        append(&t, a);
        let partial = cached_transcript_usage(&t, &cache);
        assert!(!partial.contains_key("claude-sonnet-5-5"));
        append(&t, b);
        check("finished line");

        append(&sub, &usage_line("s1", "claude-haiku-5-5", 1, 1));
        check("subagent file");

        // The second call reads only the cache and the new bytes.
        let state: UsageCache =
            serde_json::from_slice(&std::fs::read(cache.join("s1.json")).unwrap()).unwrap();
        assert_eq!(
            state.offsets[&t.display().to_string()],
            std::fs::metadata(&t).unwrap().len()
        );

        // A new, shorter transcript with the same name starts over.
        std::fs::write(&t, usage_line("r9", "claude-opus-5-5", 1, 1)).unwrap();
        check("file got shorter");
    }
}
