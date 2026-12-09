//! Who is calling and from where: the actor, the session, git details and
//! the agent's token usage. Every client builds its [`ClientContext`] here.
//!
//! A [`Harness`] is the program that runs an agent, such as Claude Code.
//! It knows how to find the agent's session, its transcript and its usage.
//! [`ClaudeCode`] and [`Antigravity`] have implementations. An agent from a harness with no
//! implementation still works: it names itself with `LLMTODO_ACTOR`, and
//! the client sends no usage for it.

mod active_time;
mod antigravity;
mod claude_code;
mod report;

use std::path::{Path, PathBuf};

use llmtodo_api_types::{ActorInput, ActorKind, ClientContext, TokenUsage, VERSION};

pub use antigravity::Antigravity;
pub use claude_code::ClaudeCode;

use crate::{TranscriptTotals, UsageFn};

/// Token usage by model key, such as `claude-opus-5-5`.
pub type UsageMap = std::collections::BTreeMap<String, TokenUsage>;

/// The program that runs an agent. Each method reads only what this
/// harness owns: its environment variables and its transcript files.
pub trait Harness: Send + Sync {
    /// The harness name an actor records, such as `claude-code`.
    fn name(&self) -> &'static str;

    /// True when this process runs inside the harness.
    fn detected(&self) -> bool;

    /// The harness's own session ID, which names its transcript.
    fn session_id(&self) -> Option<String>;

    /// The harness version, such as `2.1.322`.
    fn version(&self) -> Option<String>;

    /// The reasoning effort the agent runs at, when the harness says.
    fn effort(&self) -> Option<String>;

    /// The transcript of `session`, for an agent that works in `dir`.
    fn transcript(&self, dir: &Path, session: &str) -> Option<PathBuf>;

    /// The short model name the transcript's latest turn used, such as
    /// `opus-5.5`.
    fn model(&self, transcript: &Path) -> Option<String>;

    /// The caller's own transcript among the subagent transcripts of
    /// `transcript`, for a subagent that names its work session `session`
    /// while the harness gives it its parent's session `harness_session`.
    /// None when the harness keeps no such files, or when no single file
    /// names the session (LLM-921).
    fn own_transcript(
        &self,
        _transcript: &Path,
        _session: &str,
        _harness_session: &str,
    ) -> Option<PathBuf> {
        None
    }

    /// The usage and active time so far. `own` is the caller's own
    /// subagent transcript, from [`Harness::own_transcript`]. `cache_dir`
    /// may keep state between calls, so each call reads only what is new.
    fn totals(&self, transcript: &Path, own: Option<&Path>, cache_dir: &Path) -> TranscriptTotals;
}

/// Every harness with an implementation, in the order detection tries them.
/// An inner harness comes first: agy started from a Claude Code shell
/// inherits `CLAUDECODE` and `CLAUDE_CODE_SESSION_ID`, and the call is
/// still agy's. The reverse, Claude Code started from an agy shell, would
/// be recorded as agy and send no usage; nothing does that today.
pub fn harnesses() -> Vec<&'static dyn Harness> {
    vec![&Antigravity, &ClaudeCode]
}

/// The harness this process runs in, if any.
pub fn detect_harness() -> Option<&'static dyn Harness> {
    harnesses().into_iter().find(|h| h.detected())
}

/// The caller as [`detect`] found it.
pub struct Identity {
    pub context: ClientContext,
    /// The harness that reads the transcript: the detected one, else one
    /// that names its own session.
    pub harness: Option<&'static dyn Harness>,
    /// The agent's transcript, when usage should be sent.
    pub usage_transcript: Option<PathBuf>,
    /// A work session that differs from the harness's own, as
    /// `(LLMTODO_SESSION, harness session)`: a subagent with its own
    /// session, whose own transcript [`Identity::usage_source`] finds.
    pub subagent: Option<(String, String)>,
    /// True when the context's model came from the transcript, so a
    /// subagent's own transcript may name it instead.
    pub model_from_transcript: bool,
}

impl Identity {
    /// Reads usage from the transcript on demand, with the cache in
    /// `<data_dir>/usage-cache`. None when there is nothing to send.
    ///
    /// Only writes call it. For a subagent with its own session, it finds
    /// the subagent's own transcript, once per session, and takes the
    /// model from it (LLM-921). It sends only the files that changed since
    /// the session's last report that the server recorded.
    pub fn usage_source(&self, data_dir: &Path) -> Option<UsageFn> {
        let harness = self.harness?;
        let transcript = self.usage_transcript.clone()?;
        let cache = data_dir.join("usage-cache");
        let subagent = self.subagent.clone();
        let session = self.context.session_id.clone();
        let model_from_transcript = self.model_from_transcript;
        Some(std::sync::Arc::new(move || {
            let own = subagent
                .as_ref()
                .and_then(|(s, hs)| report::own_transcript(harness, &transcript, s, hs, &cache));
            let mut t = harness.totals(&transcript, own.as_deref(), &cache);
            if model_from_transcript && let Some(own) = &own {
                t.model = harness.model(own);
            }
            if let (Some(files), Some(session)) = (t.files.take(), &session) {
                let (files, ack) = report::unsent(&cache, session, files);
                t.files = Some(files);
                t.ack = Some(ack);
            }
            Some(t)
        }))
    }
}

/// The host name the client stores with claims and work sessions:
/// `LLMTODO_HOST`, else this machine's short host name.
pub fn local_host() -> Option<String> {
    env("LLMTODO_HOST").or_else(short_hostname)
}

/// This machine's host name without its domain, as `hostname -s` prints
/// it. It is read once per process, through `gethostname` rather than a
/// `hostname` subprocess.
pub fn short_hostname() -> Option<String> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(read_hostname).clone()
}

/// Cuts the domain off a host name: `mac.local` becomes `mac`.
fn strip_domain(name: &str) -> Option<String> {
    let short = name.trim().split('.').next().unwrap_or("").trim();
    (!short.is_empty()).then(|| short.to_string())
}

#[cfg(unix)]
fn read_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes, and gethostname
    // writes at most that many.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    strip_domain(&String::from_utf8_lossy(&buf[..end]))
}

#[cfg(not(unix))]
fn read_hostname() -> Option<String> {
    let out = std::process::Command::new("hostname").output().ok()?;
    strip_domain(&String::from_utf8_lossy(&out.stdout))
}

fn env(k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Finds who is calling from `cwd`. `checkout` is the git checkout of
/// `cwd`, from [`crate::git::checkout`], or None outside a repo. `repo_actor` is the
/// `actor` line of the repo's `.llmtodo.toml`, in the format of
/// `LLMTODO_ACTOR`.
///
/// Only `LLMTODO_ACTOR` overrides agent detection. A repo file is shared by
/// everyone in the repo, so a human actor there must not turn a detected
/// agent into the owner. It may still set agent details.
pub fn detect(
    cwd: &Path,
    checkout: Option<&crate::git::Checkout>,
    repo_actor: Option<&str>,
) -> Result<Identity, String> {
    let root = checkout.map(|c| c.root.as_path());
    // `AI_AGENT` looks like `claude-code_2-1-322_agent`. Any harness that
    // sets it marks an agent, even one with no implementation here.
    let ai_agent = env("AI_AGENT");
    let harness = detect_harness();
    let detected_agent = ai_agent.is_some() || harness.is_some();
    let harness_name = harness.map(|h| h.name().to_string()).or_else(|| {
        ai_agent
            .as_deref()
            .map(|a| a.split('_').next().unwrap_or(a).to_string())
    });

    // `LLMTODO_ACTOR` wins, so a bad repo line matters only without it.
    let env_actor = env("LLMTODO_ACTOR");
    let repo_actor = repo_actor
        .filter(|_| env_actor.is_none())
        .map(|a| parse_actor(a).map_err(|e| format!("the actor line of .llmtodo.toml: {e}")))
        .transpose()?;
    // A detected agent may still act as a human through `LLMTODO_ACTOR`,
    // and the server logs it as an override (LLM-855).
    let mut actor_override = None;
    let mut actor = if let Some(a) = env_actor {
        let a = parse_actor(&a).map_err(|e| format!("LLMTODO_ACTOR: {e}"))?;
        if detected_agent && a.kind == ActorKind::Human {
            actor_override = Some(
                harness_name
                    .clone()
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| "agent".to_string()),
            );
        }
        a
    } else if let Some(a) = repo_actor.filter(|a| !detected_agent || a.kind == ActorKind::Agent) {
        a
    } else if detected_agent {
        ActorInput {
            kind: ActorKind::Agent,
            harness: harness_name,
            ..ActorInput::default()
        }
    } else {
        ActorInput::default()
    };

    // A detected harness names its own version. `AI_AGENT` may belong to
    // an outer harness, so it counts only when none is detected.
    let harness_version = match harness {
        Some(h) => h.version(),
        None => ai_agent
            .as_deref()
            .and_then(|a| a.split('_').nth(1))
            .map(|v| v.replace('-', ".")),
    };
    // The harness that reads the transcript: the detected one, else one
    // that names its own session, such as a test or a script that sets
    // `CLAUDE_CODE_SESSION_ID` with its own `LLMTODO_ACTOR`.
    let reader = harness.or_else(|| harnesses().into_iter().find(|h| h.session_id().is_some()));
    let own_session = reader.and_then(|h| h.session_id());
    let session = env("LLMTODO_SESSION").or_else(|| own_session.clone());
    let generated = session.is_none() && actor.kind == ActorKind::Agent;
    let session_id = session
        .clone()
        .or_else(|| generated.then(|| format!("gen-{}", uuid::Uuid::now_v7())));

    // The transcript is named after the harness's own session ID, even when
    // LLMTODO_SESSION names the work session differently.
    let transcript = match (reader, own_session.clone().or(session.clone()), actor.kind) {
        (Some(h), Some(s), ActorKind::Agent) => h
            .transcript(root.unwrap_or(cwd), &s)
            .or_else(|| h.transcript(cwd, &s)),
        _ => None,
    };
    // A subagent shares its parent's harness session and transcript. When
    // it names its own work session, its own subagent transcript holds its
    // model, usage and time (LLM-921). Writes look for it: see
    // `usage_source`.
    let subagent = match (&session, &own_session) {
        (Some(s), Some(hs)) if s != hs => Some((s.clone(), hs.clone())),
        _ => None,
    };
    let mut model_from_transcript = false;
    if actor.kind == ActorKind::Agent {
        if let Some(m) = env("LLMTODO_MODEL") {
            actor.model = Some(m);
        } else if actor.model.is_none() {
            actor.model = reader
                .zip(transcript.as_deref())
                .and_then(|(h, t)| h.model(t));
            model_from_transcript = true;
        }
        if actor.effort.is_none() {
            actor.effort = reader.and_then(|h| h.effort());
        }
    }

    let (worktree, branch, head) = match checkout {
        Some(c) => (
            Some(c.root.display().to_string()),
            c.branch.clone(),
            c.head.clone(),
        ),
        None => (None, None, None),
    };
    let host = local_host();
    let context = ClientContext {
        actor,
        session_id,
        session_generated: generated,
        host,
        worktree,
        branch,
        head,
        transcript_path: transcript.as_ref().map(|p| p.display().to_string()),
        herdr_pane: env("HERDR_PANE_ID"),
        harness_version,
        client_version: Some(VERSION.to_string()),
        usage: None,
        active_seconds: None,
        transcript_files: None,
        actor_override,
    };
    // Usage is read later, and only for writes: see `usage_source`.
    let usage_transcript = transcript
        .filter(|_| context.actor.kind == ActorKind::Agent && env("LLMTODO_NO_USAGE").is_none());
    Ok(Identity {
        context,
        harness: reader,
        usage_transcript,
        subagent,
        model_from_transcript,
    })
}

/// Parses `owner`, `human`, `human:Name`, or
/// `agent:harness/model/effort` (any part may be empty). With more than
/// three parts, the first is the harness, the last the effort, and the ones
/// between are a model ID with slashes, such as a Bedrock ARN, so no part is
/// dropped. `owner` and `human` both mean the human owner.
pub fn parse_actor(s: &str) -> Result<ActorInput, String> {
    let s = s.trim();
    let bad = || {
        format!(
            "actor must be `owner`, `human`, `human:<name>` or `agent:<harness>/<model>/<effort>`, got {s:?}"
        )
    };
    let (kind, rest) = s.split_once(':').unwrap_or((s, ""));
    match kind.to_ascii_lowercase().as_str() {
        "owner" if !rest.is_empty() => Err(bad()),
        "human" | "owner" => Ok(ActorInput {
            kind: ActorKind::Human,
            name: (!rest.is_empty()).then(|| rest.to_string()),
            ..ActorInput::default()
        }),
        "agent" => {
            let part = |p: &str| (!p.trim().is_empty()).then(|| p.trim().to_string());
            let parts: Vec<&str> = rest.split('/').collect();
            let (harness, model, effort) = match parts.as_slice() {
                [h] => (part(h), None, None),
                [h, m] => (part(h), part(m), None),
                [h, middle @ .., e] => (part(h), part(&middle.join("/")), part(e)),
                [] => (None, None, None),
            };
            Ok(ActorInput {
                kind: ActorKind::Agent,
                name: None,
                harness,
                model,
                effort,
            })
        }
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actors() {
        let a = parse_actor("agent:ollama/qwen3-coder").unwrap();
        assert_eq!(
            (a.kind, a.harness.as_deref(), a.model.as_deref(), a.effort),
            (ActorKind::Agent, Some("ollama"), Some("qwen3-coder"), None)
        );
        assert_eq!(parse_actor("human").unwrap().kind, ActorKind::Human);
        assert_eq!(
            parse_actor("human:Sam").unwrap().name.as_deref(),
            Some("Sam")
        );
        assert!(parse_actor("robot").is_err());
        // LLM-854: at most three agent parts; `owner` stands alone.
        let a = parse_actor("agent:cc/arn:aws:bedrock:x:inference-profile/us.m/high").unwrap();
        assert_eq!(
            (
                a.harness.as_deref(),
                a.model.as_deref(),
                a.effort.as_deref()
            ),
            (
                Some("cc"),
                Some("arn:aws:bedrock:x:inference-profile/us.m"),
                Some("high")
            )
        );
        let a = parse_actor("agent:a/b/c").unwrap();
        assert_eq!(a.effort.as_deref(), Some("c"));
        assert_eq!(parse_actor("owner").unwrap().kind, ActorKind::Human);
        assert!(parse_actor("owner:Sam").is_err());
    }

    #[test]
    fn host_names_lose_their_domain() {
        assert_eq!(strip_domain("mac.local\n").as_deref(), Some("mac"));
        assert_eq!(strip_domain("mac").as_deref(), Some("mac"));
        assert_eq!(strip_domain(""), None);
        assert_eq!(strip_domain(".local"), None);
    }

    #[cfg(unix)]
    #[test]
    fn short_hostname_matches_hostname_s() {
        let out = std::process::Command::new("hostname")
            .arg("-s")
            .output()
            .unwrap();
        let want = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(short_hostname().unwrap_or_default(), want);
    }

    #[test]
    fn claude_code_is_a_known_harness() {
        assert!(harnesses().iter().any(|h| h.name() == "claude-code"));
    }

    #[test]
    fn antigravity_is_tried_before_claude_code() {
        let names: Vec<_> = harnesses().iter().map(|h| h.name()).collect();
        assert_eq!(names, ["antigravity", "claude-code"]);
    }
}
