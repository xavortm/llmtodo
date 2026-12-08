//! Who is calling and from where. The client's `identity` module finds the
//! actor, the session and the usage. This module adds the repo's
//! `.llmtodo.toml`, which only the CLI reads.

use std::path::{Path, PathBuf};

use llmtodo_client::identity::{self, Identity};
use serde::Deserialize;

use crate::output::ehprintln;

pub use llmtodo_client::git::git_root;

/// `.llmtodo.toml`, found in the current folder or a parent up to the git
/// root.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct RepoConfig {
    pub team: Option<String>,
    pub project: Option<String>,
    /// Same format as `LLMTODO_ACTOR`. A human actor here is ignored when
    /// an agent is detected.
    pub actor: Option<String>,
}

pub fn repo_config(cwd: &Path, root: Option<&Path>) -> (RepoConfig, Option<PathBuf>) {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let p = d.join(".llmtodo.toml");
        if p.is_file() {
            let (cfg, warnings) = parse_repo_config(std::fs::read(&p));
            for w in warnings {
                ehprintln!("warning: {}: {w}", p.display());
            }
            return (cfg, Some(p));
        }
        if root == Some(d) {
            break;
        }
        dir = d.parent();
    }
    (RepoConfig::default(), None)
}

const KNOWN_KEYS: [&str; 3] = ["team", "project", "actor"];

/// Reads `.llmtodo.toml`. A file that cannot be read is ignored, and an
/// unknown key is skipped; each comes back as a warning, so a typo such as
/// `projekt` does not pass unseen (LLM-870).
fn parse_repo_config(read: std::io::Result<Vec<u8>>) -> (RepoConfig, Vec<String>) {
    let ignored = |why: String| {
        (
            RepoConfig::default(),
            vec![format!("ignoring the file: {why}")],
        )
    };
    let text = match read.map(String::from_utf8) {
        Err(e) => return ignored(e.to_string()),
        Ok(Err(_)) => return ignored("it is not valid UTF-8 text".into()),
        Ok(Ok(t)) => t,
    };
    let at = |e: &toml::de::Error| {
        let line = e.span().map(|s| {
            text.as_bytes()[..s.start.min(text.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        let msg = e.message().trim().to_string();
        match line {
            Some(n) => format!("line {n}: {msg}"),
            None => msg,
        }
    };
    let table: toml::Table = match toml::from_str(&text) {
        Ok(t) => t,
        Err(e) => return ignored(at(&e)),
    };
    let warnings: Vec<String> = table
        .keys()
        .filter(|k| !KNOWN_KEYS.contains(&k.as_str()))
        .map(|k| {
            format!(
                "unknown key {k}, which is ignored; the keys are {}",
                KNOWN_KEYS.join(", ")
            )
        })
        .collect();
    match toml::from_str(&text) {
        Ok(cfg) => (cfg, warnings),
        Err(e) => {
            let (cfg, mut ignore) = ignored(at(&e));
            ignore.extend(warnings);
            (cfg, ignore)
        }
    }
}

pub struct Detected {
    pub identity: Identity,
    pub repo: RepoConfig,
    pub repo_root: Option<PathBuf>,
}

pub fn detect(cwd: &Path) -> Result<Detected, String> {
    // One git call finds the root, the branch and HEAD.
    let checkout = llmtodo_client::git::checkout(cwd);
    let root = checkout.as_ref().map(|c| c.root.clone());
    let (repo, _) = repo_config(cwd, root.as_deref());
    let identity = identity::detect(cwd, checkout.as_ref(), repo.actor.as_deref())?;
    Ok(Detected {
        identity,
        repo,
        repo_root: root,
    })
}

/// [`detect`] without git and without `.llmtodo.toml`, for commands that
/// never use the repo.
pub fn detect_without_repo(cwd: &Path) -> Result<Detected, String> {
    Ok(Detected {
        identity: identity::detect(cwd, None, None)?,
        repo: RepoConfig::default(),
        repo_root: None,
    })
}
