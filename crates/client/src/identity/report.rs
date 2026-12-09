//! What a write reports of the transcript files (LLM-921): the caller's own
//! subagent transcript, found once per session, and only the files that
//! changed since the session's last report that the server recorded.
//!
//! Both caches live in the data folder's usage cache, one file per work
//! session. Losing either is safe: the next write looks again, or sends
//! every file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use llmtodo_api_types::{TranscriptFileTotals, TranscriptFiles};
use serde::{Deserialize, Serialize};

use super::Harness;
use crate::{UsageAck, UsageAnswer};

/// The most files one write reports. About 400 bytes each in the context
/// header, so the header stays far below the server's limit. Files left
/// out go with the next write.
pub const MAX_REPORT_FILES: usize = 200;

/// A file name for a work session: its safe characters and a hash of the
/// whole name, so two sessions never share a file.
fn session_file(session: &str) -> String {
    let safe: String = session
        .chars()
        .take(80)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}-{:016x}.json", fnv(session.as_bytes()))
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

fn read<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Writes through a temp file, so a parallel call never reads half a file.
fn write<T: Serialize>(path: &Path, value: &T) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(value)
        && std::fs::write(&tmp, bytes).is_ok()
        && std::fs::rename(&tmp, path).is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Own {
    main: String,
    own: String,
    /// How many transcripts lay beside `own` when it was found.
    #[serde(default)]
    beside: usize,
}

/// The number of transcripts in `own`'s folder. A new one, such as a later
/// subagent that reuses an earlier one's session name, makes the next write
/// search again.
fn beside(own: &Path) -> usize {
    own.parent()
        .and_then(|d| std::fs::read_dir(d).ok())
        .map_or(0, |entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .count()
        })
}

/// The subagent transcript of work session `session`, from the cache in
/// `cache_dir/own/`, else from [`Harness::own_transcript`]. Only a found
/// file is kept: a later write may find one that this one could not. The
/// cache holds while no transcript joins or leaves the found file's folder.
pub fn own_transcript(
    harness: &dyn Harness,
    transcript: &Path,
    session: &str,
    harness_session: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    let path = cache_dir.join("own").join(session_file(session));
    let main = transcript.display().to_string();
    let kept: Own = read(&path);
    let kept_own = Path::new(&kept.own);
    if kept.main == main && kept_own.is_file() && kept.beside == beside(kept_own) {
        return Some(PathBuf::from(kept.own));
    }
    let own = harness.own_transcript(transcript, session, harness_session)?;
    write(
        &path,
        &Own {
            main,
            own: own.display().to_string(),
            beside: beside(&own),
        },
    );
    Some(own)
}

/// What a session's last recorded reports held, by file.
#[derive(Default, Serialize, Deserialize)]
struct Sent {
    main: String,
    /// A hash of each file's totals, as the server recorded them.
    files: BTreeMap<String, u64>,
    /// The server asked for every file in the next report.
    #[serde(default)]
    send_all: bool,
}

fn totals_hash(f: &TranscriptFileTotals) -> u64 {
    fnv(&serde_json::to_vec(&(&f.usage, f.active_seconds)).unwrap_or_default())
}

/// The part of `report` that work session `session` sends, and what to do
/// with the server's answer. A subagent with its own file sends only that
/// file. The main agent sends the files that changed since its last
/// recorded report, at most [`MAX_REPORT_FILES`]. A file left out stays
/// unchanged in the server's eyes, and an answer other than "recorded"
/// never marks a file as sent, so no usage is lost for good.
pub fn unsent(
    cache_dir: &Path,
    session: &str,
    report: TranscriptFiles,
) -> (TranscriptFiles, UsageAck) {
    let path = cache_dir.join("sent").join(session_file(session));
    let mut sent: Sent = read(&path);
    if sent.main != report.main {
        sent = Sent {
            main: report.main.clone(),
            ..Sent::default()
        };
    }
    let total = report.files.len();
    let files: Vec<TranscriptFileTotals> = match &report.own {
        Some(own) if !sent.send_all => report
            .files
            .into_iter()
            .filter(|f| &f.path == own)
            .collect(),
        _ => report
            .files
            .into_iter()
            .filter(|f| sent.send_all || sent.files.get(&f.path) != Some(&totals_hash(f)))
            .take(MAX_REPORT_FILES)
            .collect(),
    };
    let hashes: Vec<(String, u64)> = files
        .iter()
        .map(|f| (f.path.clone(), totals_hash(f)))
        .collect();
    let out = TranscriptFiles {
        complete: files.len() == total,
        main: report.main,
        own: report.own,
        files,
    };
    let sent = std::sync::Mutex::new(sent);
    let ack: UsageAck = std::sync::Arc::new(move |answer| {
        let mut sent = sent.lock().unwrap_or_else(|e| e.into_inner());
        match answer {
            UsageAnswer::Recorded => {
                sent.files.extend(hashes.iter().cloned());
                sent.send_all = false;
                write(&path, &*sent);
            }
            UsageAnswer::SendAll => {
                sent.send_all = true;
                write(&path, &*sent);
            }
            // Nothing recorded, such as a write that touched no ticket:
            // the next write sends every file again.
            UsageAnswer::Nothing => {
                sent.files.clear();
                let _ = std::fs::remove_file(&path);
            }
        }
    });
    (out, ack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmtodo_api_types::TokenUsage;

    fn file(path: &str, requests: u64) -> TranscriptFileTotals {
        TranscriptFileTotals {
            path: path.into(),
            usage: [(
                "claude-opus-5-5".to_string(),
                TokenUsage {
                    requests,
                    ..TokenUsage::default()
                },
            )]
            .into(),
            active_seconds: requests,
        }
    }

    /// LLM-921, code review pass 2: two subagents use the same session
    /// name one after the other. The first one's file was found and kept;
    /// the second one's file joins the folder, so the next write searches
    /// again and takes the newest file that sets the session.
    #[test]
    fn a_reused_session_name_finds_the_later_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let main = dir.path().join("S.jsonl");
        std::fs::write(&main, "{\"type\":\"user\"}\n").unwrap();
        let subs = dir.path().join("S/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let agent = |name: &str, at: u64| {
            let path = subs.join(format!("agent-{name}.jsonl"));
            let brief =
                serde_json::json!({ "type": "user", "message": { "content": "Build it." } });
            let ran = serde_json::json!({ "type": "assistant", "message": { "content": [
                { "type": "tool_use", "input": { "command": "export LLMTODO_SESSION=S-x" } }
            ] } });
            std::fs::write(&path, format!("{brief}\n{ran}\n")).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            path
        };
        let harness = super::super::claude_code::ClaudeCode;
        let own = || own_transcript(&harness, &main, "S-x", "S", &cache);
        let first = agent("first", 1_000);
        assert_eq!(own(), Some(first.clone()));
        assert_eq!(own(), Some(first.clone()), "kept");
        let second = agent("second", 2_000);
        assert_eq!(own(), Some(second.clone()));
        // A file that does not set the session changes nothing.
        std::fs::write(subs.join("agent-other.jsonl"), "{\"type\":\"user\"}\n").unwrap();
        assert_eq!(own(), Some(second));
    }

    fn report(own: Option<&str>, files: &[TranscriptFileTotals]) -> TranscriptFiles {
        TranscriptFiles {
            main: "/m.jsonl".into(),
            own: own.map(str::to_string),
            files: files.to_vec(),
            complete: true,
        }
    }

    fn paths(r: &TranscriptFiles) -> Vec<&str> {
        r.files.iter().map(|f| f.path.as_str()).collect()
    }

    /// LLM-921, code review: a write sends only the files that changed
    /// since the last recorded report. An answer that records nothing
    /// marks nothing as sent, so a file is never left out for good.
    #[test]
    fn only_changed_files_go_and_none_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let all = [
            file("/m.jsonl", 1),
            file("/m/a.jsonl", 1),
            file("/m/b.jsonl", 1),
        ];
        let (r, ack) = unsent(dir.path(), "S", report(None, &all));
        assert_eq!(paths(&r).len(), 3);
        assert!(r.complete);
        ack(UsageAnswer::Recorded);

        // Only b changed.
        let next = [
            file("/m.jsonl", 1),
            file("/m/a.jsonl", 1),
            file("/m/b.jsonl", 2),
        ];
        let (r, ack) = unsent(dir.path(), "S", report(None, &next));
        assert_eq!(paths(&r), ["/m/b.jsonl"]);
        assert!(!r.complete);
        // That write touched no ticket: nothing was recorded.
        ack(UsageAnswer::Nothing);
        let (r, ack) = unsent(dir.path(), "S", report(None, &next));
        assert_eq!(paths(&r).len(), 3, "everything goes again");
        // A write that failed does not answer: b still goes next time.
        drop(ack);
        let (r, _) = unsent(dir.path(), "S", report(None, &next));
        assert_eq!(paths(&r).len(), 3);

        // Another session keeps its own record.
        let (r, _) = unsent(dir.path(), "S-other", report(None, &next));
        assert_eq!(paths(&r).len(), 3);
    }

    /// A subagent sends its own file, unless the server asked for all.
    #[test]
    fn a_subagent_sends_its_own_file_until_asked_for_all() {
        let dir = tempfile::tempdir().unwrap();
        let all = [
            file("/m.jsonl", 1),
            file("/m/a.jsonl", 1),
            file("/m/b.jsonl", 1),
        ];
        let (r, ack) = unsent(dir.path(), "S-a", report(Some("/m/a.jsonl"), &all));
        assert_eq!(paths(&r), ["/m/a.jsonl"]);
        assert!(!r.complete);
        ack(UsageAnswer::SendAll);
        let (r, _) = unsent(dir.path(), "S-a", report(Some("/m/a.jsonl"), &all));
        assert_eq!(paths(&r).len(), 3);
        assert!(r.complete);
    }

    /// LLM-921, code review: a report holds at most MAX_REPORT_FILES
    /// files, and the rest go with the next writes.
    #[test]
    fn a_report_has_a_bounded_size() {
        let dir = tempfile::tempdir().unwrap();
        let many: Vec<_> = (0..MAX_REPORT_FILES + 50)
            .map(|i| file(&format!("/m/agent-{i}.jsonl"), 1))
            .collect();
        let (r, ack) = unsent(dir.path(), "S", report(None, &many));
        assert_eq!(r.files.len(), MAX_REPORT_FILES);
        assert!(!r.complete);
        ack(UsageAnswer::Recorded);
        let (r, _) = unsent(dir.path(), "S", report(None, &many));
        assert_eq!(r.files.len(), 50);
    }
}
