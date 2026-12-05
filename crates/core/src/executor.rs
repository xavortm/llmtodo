//! Wanted executor: a set of `key=value` filters on actor fields.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Actor fields a filter can test.
pub const EXECUTOR_FIELDS: &[&str] = &["kind", "harness", "model", "effort"];

/// The fields of an actor that a wanted executor tests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActorFields {
    pub kind: String,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ActorFields {
    fn get(&self, field: &str) -> Option<&str> {
        match field {
            "kind" => Some(&self.kind),
            "harness" => self.harness.as_deref(),
            "model" => self.model.as_deref(),
            "effort" => self.effort.as_deref(),
            _ => None,
        }
    }
}

/// An empty set means anyone. An actor matches when every filter matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct WantedExecutor(pub BTreeMap<String, String>);

/// The kinds a `kind=` filter takes. A client cannot act as a system actor.
pub const EXECUTOR_KINDS: &[&str] = &["agent", "human"];

impl WantedExecutor {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Checks each filter and returns them as the CLI's parse makes them:
    /// a known field in lowercase, a trimmed one-line value, and a `kind` of
    /// agent or human in lowercase (LLM-854). The server runs it on every
    /// write, since an API client can skip the CLI's parse.
    pub fn normalized(&self) -> Result<WantedExecutor, String> {
        let mut map = BTreeMap::new();
        for (k, v) in &self.0 {
            let k = k.trim().to_ascii_lowercase();
            let mut v = v.trim().to_string();
            if k == "kind" {
                v = v.to_ascii_lowercase();
            }
            check_filter(&k, &v)?;
            if map.insert(k.clone(), v).is_some() {
                return Err(format!("executor field {k:?} is given twice"));
            }
        }
        Ok(Self(map))
    }

    pub fn matches(&self, actor: &ActorFields) -> bool {
        self.0
            .iter()
            .all(|(k, v)| actor.get(k).is_some_and(|a| a.eq_ignore_ascii_case(v)))
    }

    /// True when every filter in `self` also appears in `query` with the same
    /// value. The frontier `--for` filter uses this: an issue that wants
    /// `kind=agent` suits a caller who says `kind=agent,model=opus`.
    pub fn satisfied_by(&self, query: &WantedExecutor) -> bool {
        self.0
            .iter()
            .all(|(k, v)| query.0.get(k).is_some_and(|q| q.eq_ignore_ascii_case(v)))
    }
}

impl fmt::Display for WantedExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(|(k, v)| format!("{k}={v}")).collect();
        f.write_str(&parts.join(","))
    }
}

impl FromStr for WantedExecutor {
    type Err = String;

    /// Parses `kind=agent,model=opus-5.5`. An empty string means anyone.
    fn from_str(s: &str) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("expected key=value, got {part:?}"))?;
            let k = k.trim().to_ascii_lowercase();
            let mut v = v.trim().to_string();
            if k == "kind" {
                v = v.to_ascii_lowercase();
            }
            check_filter(&k, &v)?;
            if map.insert(k.clone(), v).is_some() {
                return Err(format!("executor field {k:?} is given twice"));
            }
        }
        Ok(Self(map))
    }
}

fn check_filter(k: &str, v: &str) -> Result<(), String> {
    if !EXECUTOR_FIELDS.contains(&k) {
        return Err(format!(
            "unknown executor field {k:?}; expected one of: {}",
            EXECUTOR_FIELDS.join(", ")
        ));
    }
    let v = crate::single_line(&format!("executor {k}"), v, crate::MAX_ACTOR_PART)
        .map_err(|e| e.to_string())?;
    if v.is_empty() {
        return Err(format!("executor field {k:?} has no value"));
    }
    // Matching ignores case, so the kind check does too.
    if k == "kind" && !EXECUTOR_KINDS.contains(&v.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "executor kind must be one of: {}, got {v:?}",
            EXECUTOR_KINDS.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(model: &str) -> ActorFields {
        ActorFields {
            kind: "agent".into(),
            harness: Some("claude-code".into()),
            model: Some(model.into()),
            effort: Some("high".into()),
        }
    }

    #[test]
    fn matching() {
        let any: WantedExecutor = "".parse().unwrap();
        assert!(any.matches(&agent("opus-5.5")));
        let opus: WantedExecutor = "kind=agent, model=opus-5.5".parse().unwrap();
        assert!(opus.matches(&agent("opus-5.5")));
        assert!(!opus.matches(&agent("sonnet-5.5")));
        let human: WantedExecutor = "kind=human".parse().unwrap();
        assert!(!human.matches(&agent("opus-5.5")));
        assert_eq!(opus.to_string(), "kind=agent,model=opus-5.5");
    }

    #[test]
    fn satisfied_by_query() {
        let wants: WantedExecutor = "kind=agent".parse().unwrap();
        assert!(wants.satisfied_by(&"kind=agent,model=opus".parse().unwrap()));
        assert!(!wants.satisfied_by(&"model=opus".parse().unwrap()));
        assert!(WantedExecutor::default().satisfied_by(&"model=x".parse().unwrap()));
    }

    #[test]
    fn rejects_unknown_field() {
        assert!("color=red".parse::<WantedExecutor>().is_err());
    }

    #[test]
    fn rejects_bad_kind_repeats_and_empty_values() {
        assert!("kind=alien".parse::<WantedExecutor>().is_err());
        assert!("kind=system".parse::<WantedExecutor>().is_err());
        assert!("kind=agent,kind=human".parse::<WantedExecutor>().is_err());
        assert!("model=".parse::<WantedExecutor>().is_err());
        let w: WantedExecutor = "kind=Agent,effort=ultra".parse().unwrap();
        assert_eq!(w.to_string(), "effort=ultra,kind=agent");
        let mut bad = WantedExecutor::default();
        bad.0.insert("kind".into(), "alien".into());
        assert!(bad.normalized().is_err());
        let mut padded = WantedExecutor::default();
        padded.0.insert("Model".into(), " opus ".into());
        padded.0.insert("kind".into(), "Agent".into());
        assert_eq!(
            padded.normalized().unwrap().to_string(),
            "kind=agent,model=opus"
        );
    }
}
