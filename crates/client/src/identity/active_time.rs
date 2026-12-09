//! Active working time, from the timestamps in a Claude Code transcript.
//! [`super::ClaudeCode`] uses it.
//!
//! The active time is the sum of the gaps between consecutive user and
//! assistant lines. Two kinds of gap do not count:
//!
//! - A gap that ends a wait: at a prompt the owner typed, at a new message
//!   from the parent in a subagent's file, or at the result of a subagent
//!   in the file of the agent that waited for it. The subagent's own file
//!   counts that time, so the waiting agent must not count it too (LLM-921).
//! - A gap over [`IDLE_GAP_MS`]. Nothing runs that long inside one step.
//!
//! Each transcript file has its own time, and the server adds up the files
//! a session counts (LLM-921), so parallel subagents add up. The whole
//! transcript's time, its main file and subagent files on one timeline,
//! still goes along for older servers and for marks from before LLM-921.

use serde_json::Value;

/// The longest gap that still counts as work: 10 minutes. It equals the
/// longest foreground tool call Claude Code allows, so a slow build counts
/// and a longer silence does not.
pub const IDLE_GAP_MS: i64 = 10 * 60 * 1000;

/// When a line was written, in Unix milliseconds, and whether it ends a
/// wait, so the gap before it does not count.
pub type Mark = (i64, bool);

/// The mark of one transcript line. None for lines that are not user or
/// assistant lines, because those also appear while nothing is running.
pub fn mark(line: &str) -> Option<Mark> {
    if !line.contains("\"type\":\"user\"") && !line.contains("\"type\":\"assistant\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if !matches!(v["type"].as_str(), Some("user" | "assistant")) {
        return None;
    }
    let at: jiff::Timestamp = v["timestamp"].as_str()?.parse().ok()?;
    Some((at.as_millisecond(), ends_a_wait(&v)))
}

/// True for a user line that ends a wait. See the module docs.
fn ends_a_wait(v: &Value) -> bool {
    if v["type"] != "user" {
        return false;
    }
    let kind = &v["origin"]["kind"];
    // The result of a subagent that ran in the foreground. A background
    // one answers at once, with the status `async_launched`.
    let result = &v["toolUseResult"];
    if result["agentId"].is_string() && result["status"] != "async_launched" {
        return true;
    }
    // A background subagent's notice that it finished. A background
    // command's notice is the agent's own work, and still counts.
    if kind == "task-notification" && text(&v["message"]["content"]).contains("<summary>Agent ") {
        return true;
    }
    if v["isSidechain"] == true {
        // A subagent's file: a new message from its parent or a peer.
        return kind == "coordinator" || kind == "peer";
    }
    kind == "human"
        || v["message"]["content"]
            .as_str()
            .is_some_and(|c| c.starts_with("<command-name>"))
}

/// The text of a message's content: a string, or its text parts.
fn text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The active seconds of a set of marks, in any order. The tests check
/// [`active_ms`] and the cache in `claude_code` against it.
#[cfg(test)]
pub fn active_seconds(marks: &[Mark]) -> u64 {
    let mut sorted = marks.to_vec();
    sorted.sort_unstable_by_key(|m| m.0);
    (active_ms(&sorted) / 1000) as u64
}

/// The active milliseconds of marks already sorted by time.
pub fn active_ms(sorted: &[Mark]) -> i64 {
    sorted
        .windows(2)
        .filter(|w| !w[1].1)
        .map(|w| w[1].0 - w[0].0)
        .filter(|gap| *gap <= IDLE_GAP_MS)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    #[test]
    fn gaps_between_steps_add_up() {
        assert_eq!(
            active_seconds(&[(0, false), (MIN, false), (3 * MIN, false)]),
            180
        );
    }

    #[test]
    fn marks_from_several_files_count_once_in_time_order() {
        assert_eq!(
            active_seconds(&[(2 * MIN, false), (0, false), (MIN, false), (MIN, false)]),
            120
        );
    }

    #[test]
    fn a_gap_that_ends_at_an_owner_prompt_does_not_count() {
        assert_eq!(
            active_seconds(&[(0, false), (MIN, true), (2 * MIN, false)]),
            60
        );
    }

    #[test]
    fn the_idle_threshold_is_ten_minutes() {
        assert_eq!(active_seconds(&[(0, false), (10 * MIN, false)]), 600);
        assert_eq!(active_seconds(&[(0, false), (10 * MIN + 1, false)]), 0);
    }

    #[test]
    fn times_read_short() {
        use llmtodo_api_types::format_active_time as f;
        assert_eq!(f(45), "45s");
        assert_eq!(f(720), "12m");
        assert_eq!(f(3_900), "1h 05m");
    }

    #[test]
    fn only_user_and_assistant_lines_are_marks() {
        let at = "2026-11-11T07:00:00.000Z";
        assert!(mark(&format!(r#"{{"type":"system","timestamp":"{at}"}}"#)).is_none());
        let (when, prompt) = mark(&format!(
            r#"{{"type":"assistant","timestamp":"{at}","message":{{}}}}"#
        ))
        .unwrap();
        assert!(when > 0);
        assert!(!prompt);
    }

    #[test]
    fn owner_prompts_are_told_apart_from_tool_results_and_subagents() {
        let at = "2026-11-11T07:00:00.000Z";
        let line = |rest: &str| format!(r#"{{"type":"user","timestamp":"{at}",{rest}}}"#);
        let is_prompt = |l: String| mark(&l).unwrap().1;
        assert!(is_prompt(line(
            r#""origin":{"kind":"human"},"message":{"content":"go"}"#
        )));
        assert!(is_prompt(line(
            r#""message":{"content":"<command-name>/clear</command-name>"}"#
        )));
        assert!(!is_prompt(line(
            r#""message":{"content":[{"type":"tool_result"}]}"#
        )));
        assert!(!is_prompt(line(
            r#""isSidechain":true,"origin":{"kind":"human"},"message":{}"#
        )));
    }

    /// LLM-921: a gap spent waiting for a subagent belongs to the
    /// subagent's file, and a subagent idle until its parent writes again
    /// gains no time.
    #[test]
    fn waits_for_and_in_subagents_do_not_count() {
        let at = |m: u32| format!("2026-11-11T07:{m:02}:00.000Z");
        let line =
            |m: u32, rest: &str| format!(r#"{{"type":"user","timestamp":"{}",{rest}}}"#, at(m));
        let assistant = |m: u32| format!(r#"{{"type":"assistant","timestamp":"{}"}}"#, at(m));
        let secs = |lines: &[String]| {
            let marks: Vec<Mark> = lines.iter().filter_map(|l| mark(l)).collect();
            active_seconds(&marks)
        };
        // The parent waits 8 minutes for a foreground subagent.
        let fg = r#""toolUseResult":{"agentId":"a1","status":"completed"},"message":{"content":[{"type":"tool_result"}]}"#;
        assert_eq!(secs(&[assistant(0), line(8, fg), assistant(9)]), 60);
        // A background launch answers at once, and the gap counts.
        let bg = r#""toolUseResult":{"agentId":"a1","status":"async_launched"},"message":{"content":[{"type":"tool_result"}]}"#;
        assert_eq!(secs(&[assistant(0), line(1, bg)]), 60);
        // A background subagent's notice ends a wait; a command's does not.
        let notice = |summary: &str| {
            format!(
                r#""origin":{{"kind":"task-notification"}},"message":{{"content":"<task-notification><summary>{summary}</summary></task-notification>"}}"#
            )
        };
        assert_eq!(
            secs(&[assistant(0), line(8, &notice("Agent x completed"))]),
            0
        );
        assert_eq!(
            secs(&[
                assistant(0),
                line(8, &notice("Background command x completed"))
            ]),
            480
        );
        // A subagent idle from 7:00 until its parent's follow-up at 7:08.
        let follow_up =
            r#""isSidechain":true,"origin":{"kind":"coordinator"},"message":{"content":"Fix it."}"#;
        let tool_result = r#""isSidechain":true,"message":{"content":[{"type":"tool_result"}]}"#;
        assert_eq!(secs(&[assistant(0), line(8, follow_up), assistant(9)]), 60);
        assert_eq!(secs(&[assistant(0), line(8, tool_result)]), 480);
    }
}
