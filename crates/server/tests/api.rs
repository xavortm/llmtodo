//! Server integration tests against a temporary data folder.

use base64::Engine;
use llmtodo_api_types::*;
use serde_json::{Value, json};

struct T {
    url: String,
    http: reqwest::Client,
    running: Option<llmtodo_server::Running>,
    _dir: tempfile::TempDir,
}

#[derive(Clone)]
struct Who(ClientContext);

fn owner() -> Who {
    Who(ClientContext {
        session_id: Some("owner-session".into()),
        ..Default::default()
    })
}

fn agent(session: &str) -> Who {
    Who(ClientContext {
        actor: ActorInput {
            kind: ActorKind::Agent,
            name: None,
            harness: Some("claude-code".into()),
            model: Some("opus-5.5".into()),
            effort: Some("high".into()),
        },
        session_id: Some(session.into()),
        host: Some("test-host".into()),
        branch: Some(format!("{session}-branch")),
        head: Some("abc1234".into()),
        ..Default::default()
    })
}

impl T {
    async fn new() -> Self {
        let t = Self::bare(None).await;
        t.ok(
            &owner(),
            "POST",
            "/v1/teams",
            json!({ "key": "ABC", "name": "Acme" }),
        )
        .await;
        t
    }

    /// A server with no team, as on a fresh machine.
    async fn bare(host: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let running = llmtodo_server::start(llmtodo_server::Config {
            data_dir: dir.path().to_path_buf(),
            port: 0,
            host: host.map(str::to_string),
            github_poll: false,
            offline_copy: false,
            database: llmtodo_server::test_database(dir.path()).await,
        })
        .await
        .unwrap();
        let url = running.url();
        T {
            url,
            http: reqwest::Client::new(),
            running: Some(running),
            _dir: dir,
        }
    }

    async fn call(&self, who: &Who, method: &str, path: &str, body: Value) -> (u16, Value) {
        let ctx = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&who.0).unwrap());
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.url))
            .header(CONTEXT_HEADER, ctx);
        if method != "GET" {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        let v = res.json().await.unwrap_or(Value::Null);
        (status, v)
    }

    /// The usage header of a successful PATCH, if any (LLM-921).
    async fn usage_answer(&self, who: &Who, path: &str, body: Value) -> Option<String> {
        let ctx = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&who.0).unwrap());
        let res = self
            .http
            .patch(format!("{}{path}", self.url))
            .header(CONTEXT_HEADER, ctx)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(
            res.status().is_success(),
            "PATCH {path} -> {}",
            res.status()
        );
        res.headers()
            .get(USAGE_HEADER)
            .map(|v| v.to_str().unwrap().to_string())
    }

    async fn ok(&self, who: &Who, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(who, method, path, body).await;
        assert!(s < 300, "{method} {path} -> {s}: {v}");
        v
    }

    async fn err(&self, who: &Who, method: &str, path: &str, body: Value) -> String {
        let (s, v) = self.call(who, method, path, body).await;
        assert!(s >= 400, "{method} {path} should fail: {v}");
        v["error"]["code"].as_str().unwrap().to_string()
    }

    async fn issue(&self, title: &str, extra: Value) -> String {
        // Tests that claim need estimates, so tasks get them by default.
        // Pass nulls in `extra` for a task without estimates.
        let mut body = json!({ "title": title, "estimate_minutes": 30, "estimate_cost_usd": 1.5 });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        self.ok(&owner(), "POST", "/v1/issues", body).await["key"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn stop(mut self) {
        self.running.take().unwrap().stop().await.unwrap();
    }
}

#[tokio::test]
async fn create_view_query_update() {
    let t = T::new().await;
    let a = t.issue("Fix the login page", json!({ "description": "Users cannot log in.\n\n+++ Agent notes\nnone\n+++\n", "priority": "high" })).await;
    assert_eq!(a, "ABC-1");
    let b = t.issue("Add dark mode", json!({ "parent": "ABC-1" })).await;
    assert_eq!(b, "ABC-2");

    let v = t.ok(&owner(), "GET", "/v1/issues/abc-1", Value::Null).await;
    assert_eq!(v["status"]["name"], "Todo");
    assert_eq!(v["children"][0]["key"], "ABC-2");
    assert_eq!(v["description_version"], 1);

    let page = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "text": "login" }),
        )
        .await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert!(page["items"][0]["score"].as_f64().is_some());

    // Default sort: priority first, then no priority.
    let page = t.ok(&owner(), "POST", "/v1/issues/query", json!({})).await;
    let keys: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["ABC-1", "ABC-2"]);

    // Patch a section without a version.
    let v = t
        .ok(&owner(), "PATCH", "/v1/issues/ABC-1", json!({ "patches": [{ "op": "replace_section", "section": "Agent notes", "body": "plan: rewrite" }] }))
        .await;
    assert!(
        v["description"]
            .as_str()
            .unwrap()
            .contains("+++ Agent notes\nplan: rewrite\n+++")
    );
    assert_eq!(v["description_version"], 2);

    // A full replace needs the current version.
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-1",
            json!({ "body": "x" })
        )
        .await,
        "bad_request"
    );
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-1",
            json!({ "body": "x", "base_version": 1 })
        )
        .await,
        "stale_version"
    );
    t.ok(
        &owner(),
        "PATCH",
        "/v1/issues/ABC-1",
        json!({ "body": "x", "base_version": 2 }),
    )
    .await;
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-1",
            json!({ "patches": [{ "op": "replace_exact", "old": "nope", "new": "y" }] })
        )
        .await,
        "patch_mismatch"
    );

    // History and restore of a revision.
    let h = t
        .ok(&owner(), "GET", "/v1/issues/ABC-1/history", Value::Null)
        .await;
    assert_eq!(h["revisions"].as_array().unwrap().len(), 3);
    // The list leaves out each version's text unless asked.
    assert!(h["revisions"][0].get("body").is_none());
    let full = t
        .ok(
            &owner(),
            "GET",
            "/v1/issues/ABC-1/history?bodies=true",
            Value::Null,
        )
        .await;
    assert!(full["revisions"][0]["body"].is_string());
    let v = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/ABC-1/restore",
            json!({ "revision": 1 }),
        )
        .await;
    assert!(
        v["description"]
            .as_str()
            .unwrap()
            .starts_with("Users cannot log in.")
    );

    // Parent cycle.
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-1",
            json!({ "parent": "ABC-2" })
        )
        .await,
        "validation"
    );

    // Trash and restore.
    t.ok(&owner(), "DELETE", "/v1/issues/ABC-2", Value::Null)
        .await;
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-2",
            json!({ "title": "y" })
        )
        .await,
        "not_found"
    );
    let trash = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "trashed": true }),
        )
        .await;
    assert_eq!(trash["items"][0]["key"], "ABC-2");
    t.ok(&owner(), "POST", "/v1/issues/ABC-2/restore", json!({}))
        .await;
    t.stop().await;
}

/// LLM-860: a write that clashes with a unique index names the entity, the
/// field and the value, in the same words on SQLite and on Postgres, and
/// never shows the database's own text.
#[tokio::test]
async fn duplicates_name_the_clashing_value() {
    let t = T::new().await;
    let o = owner();
    async fn clash(t: &T, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = t.call(&owner(), method, path, body).await;
        assert_eq!(s, 409, "{method} {path}: {v}");
        let e = &v["error"];
        assert_eq!(e["code"], "conflict", "{v}");
        assert_eq!(e["details"]["reason"], "duplicate", "{v}");
        let m = e["message"].as_str().unwrap();
        for raw in ["UNIQUE", "constraint", "duplicate key"] {
            assert!(!m.contains(raw), "{m}");
        }
        e.clone()
    }

    t.ok(
        &o,
        "POST",
        "/v1/labels",
        json!({ "name": "Kind", "is_group": true }),
    )
    .await;
    t.ok(
        &o,
        "POST",
        "/v1/labels",
        json!({ "name": "bug", "group": "Kind" }),
    )
    .await;
    let e = clash(
        &t,
        "POST",
        "/v1/labels",
        json!({ "name": "BUG", "group": "Kind" }),
    )
    .await;
    assert_eq!(
        e["message"],
        r#"a label named "BUG" already exists in group Kind"#
    );
    assert_eq!(e["details"]["entity"], "label");
    assert_eq!(e["details"]["field"], "name");
    assert_eq!(e["details"]["value"], "BUG");
    let top = t
        .ok(&o, "POST", "/v1/labels", json!({ "name": "top" }))
        .await;
    let e = clash(&t, "POST", "/v1/labels", json!({ "name": "kind" })).await;
    assert_eq!(
        e["message"],
        r#"a top-level label or group named "kind" already exists"#
    );
    let e = clash(
        &t,
        "PATCH",
        &format!("/v1/labels/{}", top["id"].as_str().unwrap()),
        json!({ "name": "Kind" }),
    )
    .await;
    assert_eq!(e["details"]["value"], "Kind");

    let team = t.ok(&o, "GET", "/v1/teams/ABC", Value::Null).await;
    let started = team["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "In Progress")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let e = clash(
        &t,
        "PATCH",
        &format!("/v1/statuses/{started}"),
        json!({ "name": "done" }),
    )
    .await;
    assert_eq!(
        e["message"],
        r#"team ABC already has a status named "done""#
    );
    assert_eq!(e["details"]["entity"], "status");
    let e = clash(
        &t,
        "POST",
        "/v1/teams/ABC/statuses",
        json!({ "name": "Todo", "type": "unstarted" }),
    )
    .await;
    assert_eq!(e["details"]["value"], "Todo");

    let e = clash(
        &t,
        "POST",
        "/v1/teams",
        json!({ "key": "abc", "name": "Again" }),
    )
    .await;
    assert_eq!(e["message"], r#"a team with key "ABC" already exists"#);
    assert_eq!(e["details"]["field"], "key");

    t.ok(&o, "POST", "/v1/projects", json!({ "name": "Bughunt" }))
        .await;
    let e = clash(&t, "POST", "/v1/projects", json!({ "name": "bughunt" })).await;
    assert_eq!(
        e["message"],
        r#"a project with slug "bughunt" already exists"#
    );
    assert_eq!(e["details"]["entity"], "project");
    assert_eq!(e["details"]["field"], "slug");

    t.ok(
        &o,
        "POST",
        "/v1/projects/bughunt/milestones",
        json!({ "name": "M1" }),
    )
    .await;
    let e = clash(
        &t,
        "POST",
        "/v1/projects/bughunt/milestones",
        json!({ "name": "m1" }),
    )
    .await;
    assert_eq!(
        e["message"],
        r#"project bughunt already has a milestone named "m1""#
    );
    assert_eq!(e["details"]["entity"], "milestone");

    t.ok(
        &o,
        "POST",
        "/v1/views",
        json!({ "name": "Mine", "query": {} }),
    )
    .await;
    let e = clash(
        &t,
        "POST",
        "/v1/views",
        json!({ "name": "Mine", "query": {} }),
    )
    .await;
    assert_eq!(e["message"], r#"a view named "Mine" already exists"#);
    assert_eq!(e["details"]["entity"], "view");

    let doc = json!({ "project": "bughunt", "title": "Spec", "body": "a" });
    t.ok(&o, "POST", "/v1/documents", doc.clone()).await;
    let e = clash(&t, "POST", "/v1/documents", doc).await;
    assert_eq!(
        e["message"],
        r#"project bughunt already has a document with slug "spec""#
    );
    assert_eq!(e["details"]["entity"], "document");
    t.stop().await;
}

/// LLM-847: titles, names, branches, worktrees and actor parts are one
/// short line. Each refusal is a validation error that names the field and
/// the rule.
#[tokio::test]
async fn single_line_fields_refuse_newlines_control_characters_and_length() {
    let t = T::new().await;
    let o = owner();
    t.ok(&o, "POST", "/v1/projects", json!({ "name": "Proj" }))
        .await;
    let k = t.issue("Fine", json!({})).await;
    let long_title = "A".repeat(501);
    let long_name = "n".repeat(101);
    let cases = [
        (
            "POST",
            "/v1/issues".to_string(),
            json!({ "title": "line1\nline2" }),
            "title",
            "single_line",
        ),
        (
            "POST",
            "/v1/issues".into(),
            json!({ "title": "ctrl\u{1}\u{7}\u{1b}[31mred" }),
            "title",
            "single_line",
        ),
        (
            "POST",
            "/v1/issues".into(),
            json!({ "title": long_title }),
            "title",
            "max_length",
        ),
        (
            "PATCH",
            format!("/v1/issues/{k}"),
            json!({ "title": "a\rb" }),
            "title",
            "single_line",
        ),
        (
            "POST",
            "/v1/labels".into(),
            json!({ "name": "nl\nlabel" }),
            "label name",
            "single_line",
        ),
        (
            "POST",
            "/v1/labels".into(),
            json!({ "name": long_name }),
            "label name",
            "max_length",
        ),
        (
            "POST",
            "/v1/projects".into(),
            json!({ "name": "new\nline" }),
            "project name",
            "single_line",
        ),
        (
            "PATCH",
            "/v1/projects/proj".into(),
            json!({ "name": "tab\there" }),
            "project name",
            "single_line",
        ),
        (
            "POST",
            "/v1/projects/proj/milestones".into(),
            json!({ "name": "m\n1" }),
            "milestone name",
            "single_line",
        ),
        (
            "POST",
            "/v1/teams/ABC/statuses".into(),
            json!({ "name": "s\nt", "type": "started" }),
            "status name",
            "single_line",
        ),
        (
            "POST",
            "/v1/teams".into(),
            json!({ "key": "XYZ", "name": "a\nb" }),
            "team name",
            "single_line",
        ),
        (
            "POST",
            "/v1/views".into(),
            json!({ "name": "v\nw", "query": {} }),
            "view name",
            "single_line",
        ),
        (
            "POST",
            "/v1/documents".into(),
            json!({ "project": "proj", "title": "d\x1b", "body": "x" }),
            "document title",
            "single_line",
        ),
        (
            "PATCH",
            format!("/v1/issues/{k}"),
            json!({ "branch": "a\nb" }),
            "branch",
            "single_line",
        ),
        (
            "PATCH",
            format!("/v1/issues/{k}"),
            json!({ "worktree": "relative/path" }),
            "worktree",
            "absolute_path",
        ),
    ];
    for (method, path, body, field, rule) in cases {
        let (s, v) = t.call(&o, method, &path, body.clone()).await;
        assert_eq!(s, 422, "{method} {path} {body}: {v}");
        let e = &v["error"];
        assert_eq!(e["code"], "validation", "{v}");
        assert_eq!(e["details"]["field"], field, "{body}: {v}");
        assert_eq!(e["details"]["rule"], rule, "{body}: {v}");
    }

    // Unicode line separators and bidi overrides break a line too.
    for title in ["a\u{2028}b", "a\u{2029}b", "a\u{202E}b", "a\u{2066}b"] {
        let (s, v) = t
            .call(&o, "POST", "/v1/issues", json!({ "title": title }))
            .await;
        assert_eq!(s, 422, "{title:?}: {v}");
    }
    // A document needs a slug with letters or digits.
    let (s, v) = t
        .call(
            &o,
            "POST",
            "/v1/documents",
            json!({ "project": "proj", "title": "???", "body": "x" }),
        )
        .await;
    assert_eq!(s, 422, "{v}");

    // A claim copies the context's branch and worktree to the git panel.
    // A bad one is dropped there, and the request still works.
    let c = t.issue("Claimed", json!({})).await;
    let mut bad = agent("bad-git");
    bad.0.branch = Some("a\nb".into());
    bad.0.worktree = Some("rel/path".into());
    t.ok(&bad, "POST", &format!("/v1/issues/{c}/claim"), json!({}))
        .await;
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{c}"), Value::Null)
        .await;
    assert_eq!(v["git"]["branch"], Value::Null, "{}", v["git"]);
    assert_eq!(v["git"]["worktree"], Value::Null, "{}", v["git"]);
    // A bad host is cleaned, so the worktree keeps a host.
    let c = t.issue("Claimed 2", json!({})).await;
    let mut bad = agent("bad-host");
    bad.0.host = Some("h\nx".into());
    bad.0.worktree = Some("/tmp/wt-host".into());
    t.ok(&bad, "POST", &format!("/v1/issues/{c}/claim"), json!({}))
        .await;
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{c}"), Value::Null)
        .await;
    assert_eq!(v["git"]["worktree"], "/tmp/wt-host", "{}", v["git"]);
    assert_eq!(v["git"]["host"], "hx", "{}", v["git"]);
    assert_eq!(v["git"]["branch"], "bad-host-branch", "{}", v["git"]);
    // The workspace name and a PR URL are one line too.
    let (s, _) = t
        .call(
            &o,
            "PATCH",
            "/v1/settings",
            json!({ "workspace_name": "a\nb" }),
        )
        .await;
    assert_eq!(s, 422);
    let (s, _) = t
        .call(
            &o,
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "pr": "https://github.com/o/r/pull/1\nx" }),
        )
        .await;
    assert_eq!(s, 422);
    // A long model ID, such as a Bedrock ARN, fits.
    let mut arn = agent("arn");
    arn.0.actor.model = Some(format!("arn:aws:bedrock:{}", "x".repeat(130)));
    t.ok(&arn, "GET", "/v1/actors/me", Value::Null).await;

    // An actor part with a newline is cleaned, so the caller still works.
    let mut odd = agent("odd");
    odd.0.actor.harness = Some("x\ny".into());
    let v = t.ok(&odd, "GET", "/v1/actors/me", Value::Null).await;
    assert_eq!(v["harness"], "xy", "{v}");

    // Good values still work, trimmed, and a 500-character title fits.
    let v = t
        .ok(&o, "PATCH", &format!("/v1/issues/{k}"), json!({ "title": format!("  {}  ", "B".repeat(500)), "branch": "llm-1-x", "worktree": "/tmp/wt" }))
        .await;
    assert_eq!(v["title"].as_str().unwrap().len(), 500);
    t.stop().await;
}

#[tokio::test]
async fn labels_and_groups() {
    let t = T::new().await;
    t.ok(
        &owner(),
        "POST",
        "/v1/labels",
        json!({ "name": "Area", "is_group": true }),
    )
    .await;
    t.ok(
        &owner(),
        "POST",
        "/v1/labels",
        json!({ "name": "fe", "group": "Area" }),
    )
    .await;
    t.ok(
        &owner(),
        "POST",
        "/v1/labels",
        json!({ "name": "be", "group": "Area" }),
    )
    .await;
    t.ok(
        &owner(),
        "POST",
        "/v1/labels",
        json!({ "name": "needs-triage" }),
    )
    .await;
    let k = t
        .issue("Thing", json!({ "labels": ["fe", "needs-triage"] }))
        .await;
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "add_labels": ["Area/be"] })
        )
        .await,
        "validation"
    );
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "remove_labels": ["fe"], "add_labels": ["be"] }),
        )
        .await;
    assert_eq!(v["labels"], json!(["Area/be", "needs-triage"]));
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "remove_labels": ["needs-triage"] }),
        )
        .await;
    assert_eq!(v["labels"], json!(["Area/be"]));
    let q = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "labels": ["be"] }),
        )
        .await;
    assert_eq!(q["items"].as_array().unwrap().len(), 1);
    t.stop().await;
}

/// LLM-869: a long cycle's message names ten keys and counts the rest,
/// and `details.cycle` keeps them all.
#[tokio::test]
async fn a_long_cycle_keeps_the_message_short() {
    let t = T::new().await;
    let mut keys = Vec::new();
    for i in 0..15 {
        keys.push(t.issue(&format!("Link {i}"), json!({})).await);
    }
    for pair in keys.windows(2) {
        t.ok(
            &owner(),
            "POST",
            &format!("/v1/issues/{}/relations", pair[0]),
            json!({ "type": "blocks", "issue": pair[1] }),
        )
        .await;
    }
    let (status, v) = t
        .call(
            &owner(),
            "POST",
            &format!("/v1/issues/{}/relations", keys[14]),
            json!({ "type": "blocks", "issue": keys[0] }),
        )
        .await;
    assert_eq!(status, 422, "{v}");
    assert_eq!(
        v["error"]["details"]["cycle"].as_array().unwrap().len(),
        16,
        "{v}"
    );
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("… 6 more blocks {} (all 16 keys", keys[14])),
        "{message}"
    );
    t.stop().await;
}

/// LLM-857: an agent's status change that would end another session's
/// claim needs `force`, as release does. The holder, the owner and a move
/// that keeps the claim are not blocked.
#[tokio::test]
async fn a_status_change_keeps_another_sessions_claim() {
    let t = T::new().await;
    let k = t.issue("Work", json!({})).await;
    let path = format!("/v1/issues/{k}");
    let claim = format!("/v1/issues/{k}/claim");
    t.ok(&agent("s1"), "POST", &claim, json!({})).await;
    for status in ["Done", "Canceled", "In Review"] {
        assert_eq!(
            t.err(&agent("s2"), "PATCH", &path, json!({ "status": status }))
                .await,
            "claim_held",
            "{status}"
        );
    }
    // A new assignee in the same update does not get around it.
    assert_eq!(
        t.err(
            &agent("s2"),
            "PATCH",
            &path,
            json!({ "status": "Done", "assignee": "owner" })
        )
        .await,
        "claim_held"
    );
    // Other edits, and a move that keeps the claim, still work.
    let v = t
        .ok(
            &agent("s2"),
            "PATCH",
            &path,
            json!({ "status": "Todo", "title": "Work 2" }),
        )
        .await;
    assert_eq!(v["claim"]["session_id"], "s1", "{v}");
    let v = t
        .ok(
            &agent("s2"),
            "PATCH",
            &path,
            json!({ "status": "Done", "force": true }),
        )
        .await;
    assert_eq!(v["status"]["name"], "Done", "{v}");
    assert_eq!(v["claim"], Value::Null, "{v}");

    // A duplicate relation moves the issue to Duplicate, so it needs the
    // claim gone first.
    let k = t.issue("Dup", json!({})).await;
    let orig = t.issue("Original", json!({})).await;
    t.ok(
        &agent("s1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    assert_eq!(
        t.err(
            &agent("s2"),
            "POST",
            &format!("/v1/issues/{k}/relations"),
            json!({ "type": "duplicate", "issue": orig }),
        )
        .await,
        "claim_held"
    );

    // An agent with no session of its own makes a new one per call, and
    // still moves what its actor claimed.
    let sessionless = |s: &str| {
        let mut c = agent(s).0;
        c.session_generated = true;
        Who(c)
    };
    let k = t.issue("Sessionless", json!({})).await;
    t.ok(
        &sessionless("gen-1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    let v = t
        .ok(
            &sessionless("gen-2"),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "status": "Done" }),
        )
        .await;
    assert_eq!(v["status"]["name"], "Done", "{v}");
    // A sessionless call by the same actor cannot end a real session's
    // claim.
    let k = t.issue("Real session", json!({})).await;
    t.ok(
        &agent("s1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    assert_eq!(
        t.err(
            &sessionless("gen-3"),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "status": "Done" }),
        )
        .await,
        "claim_held"
    );

    // The session that holds the claim, and the owner, move it freely.
    for who in [agent("s1"), owner()] {
        let k = t.issue("More", json!({})).await;
        t.ok(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({}),
        )
        .await;
        let v = t
            .ok(
                &who,
                "PATCH",
                &format!("/v1/issues/{k}"),
                json!({ "status": "Done" }),
            )
            .await;
        assert_eq!(v["status"]["name"], "Done", "{v}");
    }
    // Nor does a move to another team, where the status is that team's.
    let k = t.issue("Moving", json!({})).await;
    t.ok(
        &agent("s1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    t.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "XYZ", "name": "Other" }),
    )
    .await;
    assert_eq!(
        t.err(
            &agent("s2"),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "status": "Done", "assignee": "owner", "team": "XYZ" })
        )
        .await,
        "claim_held"
    );
    t.stop().await;
}

#[tokio::test]
async fn claims_and_work_log() {
    let t = T::new().await;
    let k = t.issue("Work", json!({})).await;
    let blocker = t.issue("Blocker", json!({})).await;
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{blocker}/relations"),
        json!({ "type": "blocks", "issue": k }),
    )
    .await;

    let r = t
        .ok(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({}),
        )
        .await;
    assert_eq!(r["changed"], true);
    assert_eq!(r["issue"]["status"]["name"], "In Progress");
    assert_eq!(r["issue"]["assignee"]["name"], "claude-code/opus-5.5/high");
    assert_eq!(r["open_blockers"][0]["key"], blocker);
    assert!(!r["warnings"].as_array().unwrap().is_empty());

    // Same session again changes nothing.
    let r = t
        .ok(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({}),
        )
        .await;
    assert_eq!(r["changed"], false);
    // Another session fails, unless it steals.
    assert_eq!(
        t.err(
            &agent("s2"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({})
        )
        .await,
        "claim_held"
    );
    let r = t
        .ok(
            &agent("s2"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({ "steal": true }),
        )
        .await;
    assert_eq!(r["stolen_from"]["session_id"], "s1");

    // Release frees it and moves it back to Todo.
    assert_eq!(
        t.err(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/release"),
            json!({})
        )
        .await,
        "claim_held"
    );
    let r = t
        .ok(
            &agent("s2"),
            "POST",
            &format!("/v1/issues/{k}/release"),
            json!({}),
        )
        .await;
    assert_eq!(r["status"]["name"], "Todo");
    assert!(r["assignee"].is_null());

    // Completing ends the claim; a completed issue cannot be claimed.
    t.ok(
        &agent("s3"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    let v = t
        .ok(
            &agent("s3"),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "status": "Done" }),
        )
        .await;
    assert!(v["claim"].is_null());
    assert!(v["completed_at"].is_string());
    assert_eq!(
        t.err(
            &agent("s4"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({})
        )
        .await,
        "validation"
    );

    // The work log lists the sessions that wrote.
    let v = t
        .ok(&owner(), "GET", &format!("/v1/issues/{k}"), Value::Null)
        .await;
    let sessions: Vec<&str> = v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(sessions, ["s1", "s2", "s3"]);
    assert_eq!(v["sessions"][0]["first_head"], "abc1234");

    t.ok(
        &agent("s3"),
        "POST",
        "/v1/sessions/s3/notes",
        json!({ "body": "plan in /tmp/plan.md" }),
    )
    .await;
    let s = t.ok(&owner(), "GET", "/v1/sessions/s3", Value::Null).await;
    assert_eq!(s["issues"][0]["issue"], k);
    assert_eq!(s["notes"][0]["body"], "plan in /tmp/plan.md");
    t.stop().await;
}

#[tokio::test]
async fn twenty_claimers_one_owner_each() {
    let t = T::new().await;
    let map = t.issue("Map", json!({})).await;
    for i in 0..10 {
        t.issue(&format!("Task {i}"), json!({ "parent": map }))
            .await;
    }
    let t = std::sync::Arc::new(t);
    let mut tasks = Vec::new();
    for n in 0..20 {
        let t = t.clone();
        let map = map.clone();
        tasks.push(tokio::spawn(async move {
            let me = agent(&format!("claimer-{n}"));
            let mut won = Vec::new();
            loop {
                let (_, front) = t
                    .call(&me, "POST", "/v1/issues/frontier", json!({ "issue": map }))
                    .await;
                let Some(first) = front.as_array().and_then(|a| a.first()).cloned() else {
                    break;
                };
                let key = first["key"].as_str().unwrap().to_string();
                let (s, _) = t
                    .call(&me, "POST", &format!("/v1/issues/{key}/claim"), json!({}))
                    .await;
                if s < 300 {
                    won.push(key);
                }
            }
            won
        }));
    }
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    all.sort();
    let before = all.len();
    all.dedup();
    assert_eq!(before, all.len(), "an issue was won twice");
    assert_eq!(all.len(), 10);
    let t = std::sync::Arc::into_inner(t).unwrap();
    t.stop().await;
}

#[tokio::test]
async fn dependencies_depth_tree_and_cycles() {
    let t = T::new().await;
    let c = t.issue("C", json!({})).await;
    let b = t
        .issue("B", json!({ "relations": { "blocked-by": [c.clone()] } }))
        .await;
    let a = t
        .issue("A", json!({ "relations": { "blocked-by": [b.clone()] } }))
        .await;
    // D waits for A and also straight for C: the longest way counts.
    let d = t
        .issue(
            "D",
            json!({ "relations": { "blocked-by": [c.clone(), a.clone()] } }),
        )
        .await;

    let depth = async |key: &str| -> u64 {
        t.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await["depth"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(depth(&c).await, 0);
    assert_eq!(depth(&b).await, 1);
    assert_eq!(depth(&a).await, 2);
    assert_eq!(depth(&d).await, 3);

    // The list carries the same numbers, with the direct open blockers.
    let page = t.ok(&owner(), "POST", "/v1/issues/query", json!({})).await;
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == d)
        .unwrap()
        .clone();
    assert_eq!(row["depth"], 3);
    let keys: Vec<&str> = row["open_blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, [c.as_str(), a.as_str()]);

    // A cycle is refused, and the error names it.
    let (status, v) = t
        .call(
            &owner(),
            "POST",
            &format!("/v1/issues/{c}/relations"),
            json!({ "type": "blocked-by", "issue": a }),
        )
        .await;
    assert_eq!(status, 422, "{v}");
    assert_eq!(v["error"]["code"], "validation");
    let cycle: Vec<&str> = v["error"]["details"]["cycle"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k.as_str().unwrap())
        .collect();
    assert_eq!(cycle, [a.as_str(), c.as_str(), b.as_str(), a.as_str()]);
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("{a} blocks {c} blocks {b} blocks {a}")),
        "{message}"
    );

    // The tree goes both ways, with depth and status on each node.
    let tree = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{b}/deps"),
            Value::Null,
        )
        .await;
    assert_eq!(tree["key"], b);
    assert_eq!(tree["depth"], 1);
    assert_eq!(tree["depends_on"][0]["key"], c);
    assert_eq!(tree["depends_on"][0]["status"]["name"], "Todo");
    assert_eq!(tree["blocks"][0]["key"], a);
    assert_eq!(tree["blocks"][0]["depth"], 2);
    assert_eq!(tree["blocks"][0]["blocks"][0]["key"], d);

    // A claim names the chain.
    let claim = t
        .ok(
            &agent("deps"),
            "POST",
            &format!("/v1/issues/{d}/claim"),
            json!({}),
        )
        .await;
    let warning = claim["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains(&format!("{a} waits for {b} waits for {c}")),
        "{warning}"
    );

    // Dependents of an issue, through the chain.
    let found = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "depends_on": c }),
        )
        .await;
    let mut keys: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, [b.as_str(), a.as_str(), d.as_str()]);

    // Closing a blocker shortens every chain through it.
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{c}"),
        json!({ "status": "Done" }),
    )
    .await;
    assert_eq!(depth(&b).await, 0);
    assert_eq!(depth(&a).await, 1);
    assert_eq!(depth(&d).await, 2);

    // `open` hides the closed issue. Without it, the tree shows it.
    let open = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{b}/deps?open=true"),
            Value::Null,
        )
        .await;
    assert!(open.get("depends_on").is_none(), "{open}");
    let all = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{b}/deps"),
            Value::Null,
        )
        .await;
    assert_eq!(all["depends_on"][0]["status"]["name"], "Done");

    // A closed issue has no depth, even with open blockers.
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{d}"),
        json!({ "status": "Canceled" }),
    )
    .await;
    assert_eq!(depth(&d).await, 0);

    // A trashed blocker stops counting.
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{b}"), json!({}))
        .await;
    assert_eq!(depth(&a).await, 0);
    t.stop().await;
}

/// LLM-216: the server keeps the dependency graph in memory. Every write
/// that changes it must show in the next read.
#[tokio::test]
async fn the_dependency_graph_follows_every_write() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let get = async |key: &str| -> Value {
        t.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await
    };
    let status = async |key: &str, name: &str| {
        t.ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{key}"),
            json!({ "status": name }),
        )
        .await;
    };
    assert_eq!(get(&b).await["depth"], 0);

    // A blocks B.
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{a}/relations"),
        json!({ "type": "blocks", "issue": b }),
    )
    .await;
    assert_eq!(get(&b).await["depth"], 1);
    assert_eq!(get(&b).await["open_blockers"][0]["key"], a.as_str());

    // Closing A ends the chain, and A is held by the open B.
    status(&a, "Done").await;
    assert_eq!(get(&b).await["depth"], 0);
    assert_eq!(get(&a).await["has_open_dependents"], true);
    // Closing B frees A.
    status(&b, "Done").await;
    assert_eq!(get(&a).await["has_open_dependents"], false);
    status(&b, "Todo").await;
    status(&a, "Todo").await;
    assert_eq!(get(&b).await["depth"], 1);

    // Trash and restore.
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{a}"), json!({}))
        .await;
    assert_eq!(get(&b).await["depth"], 0);
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{a}/restore"),
        json!({}),
    )
    .await;
    assert_eq!(get(&b).await["depth"], 1);

    // Removing the relation.
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{a}/relations/remove"),
        json!({ "type": "blocks", "issue": b }),
    )
    .await;
    assert_eq!(get(&b).await["depth"], 0);
    assert_eq!(get(&b).await["open_blockers"], json!([]));
    t.stop().await;
}

/// LLM-469: the graph token moves when an issue opens, closes, moves team
/// or goes to the trash, and stays when it moves between open statuses, so
/// a claim does not make every server rebuild the graph.
#[tokio::test]
async fn the_graph_token_moves_only_when_the_graph_can_change() {
    let t = T::new().await;
    t.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "WEB", "name": "Web" }),
    )
    .await;
    let a = t.issue("A", json!({ "team": "ABC" })).await;
    let pool = t.running.as_ref().unwrap().state.pool();
    let token = async || -> Vec<u8> {
        llmtodo_server::store::backend::query_scalar("SELECT token FROM dep_graph_token")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let patch = async |body: Value| {
        t.ok(&owner(), "PATCH", &format!("/v1/issues/{a}"), body)
            .await
    };
    let before = token().await;
    patch(json!({ "status": "In Progress" })).await;
    assert_eq!(token().await, before, "open to open keeps the graph");
    patch(json!({ "title": "A again" })).await;
    assert_eq!(token().await, before);
    patch(json!({ "status": "Done" })).await;
    let closed = token().await;
    assert_ne!(closed, before, "closing changes the graph");
    patch(json!({ "status": "Canceled" })).await;
    assert_eq!(token().await, closed, "closed to closed keeps the graph");
    patch(json!({ "status": "Todo" })).await;
    let open = token().await;
    assert_ne!(open, closed, "opening changes the graph");
    let moved = patch(json!({ "team": "WEB" })).await;
    let key = moved["key"].as_str().unwrap().to_string();
    assert_ne!(token().await, open, "a team move changes the sort keys");
    let moved = token().await;
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{key}"), json!({}))
        .await;
    assert_ne!(token().await, moved, "the trash changes the graph");
    t.stop().await;
}

/// LLM-214: a closed issue that an open issue still waits for, directly or
/// through other closed issues, has `has_open_dependents`.
#[tokio::test]
async fn closed_issues_held_by_open_dependents() {
    let t = T::new().await;
    // A blocks B blocks C. E is closed and only a closed issue waits for it.
    let a = t.issue("A", json!({})).await;
    let b = t
        .issue("B", json!({ "relations": { "blocked-by": [a.clone()] } }))
        .await;
    let c = t
        .issue("C", json!({ "relations": { "blocked-by": [b.clone()] } }))
        .await;
    let e = t.issue("E", json!({})).await;
    let f = t
        .issue("F", json!({ "relations": { "blocked-by": [e.clone()] } }))
        .await;
    let status = async |key: &str, name: &str| {
        t.ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{key}"),
            json!({ "status": name }),
        )
        .await;
    };
    let held = async |key: &str| -> bool {
        t.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await["has_open_dependents"]
            .as_bool()
            .unwrap()
    };
    // An open issue is never held.
    assert!(!held(&a).await);
    for key in [&a, &b, &e, &f] {
        status(key, "Done").await;
    }
    // C is open, so A and B stay held, A through the closed B.
    assert!(held(&a).await);
    assert!(held(&b).await);
    assert!(!held(&c).await);
    // Only a closed issue waits for E.
    assert!(!held(&e).await);
    assert!(!held(&f).await);

    // The list carries the same flag.
    let page = t.ok(&owner(), "POST", "/v1/issues/query", json!({})).await;
    let flag = |key: &str| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
            .unwrap()["has_open_dependents"]
            .clone()
    };
    assert_eq!(flag(&a), true);
    assert_eq!(flag(&e), false);

    // The closed blockers of C, through closed issues.
    let found = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "closed_blockers_of": c }),
        )
        .await;
    let mut keys: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, [a.as_str(), b.as_str()]);

    // When the whole chain is closed, nothing holds it.
    status(&c, "Canceled").await;
    assert!(!held(&a).await);
    assert!(!held(&b).await);
    // Reopening the last step holds the chain again.
    status(&c, "Todo").await;
    assert!(held(&a).await);
    // A trashed dependent holds nothing.
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{c}"), json!({}))
        .await;
    assert!(!held(&a).await);
    // A trashed issue sits outside the graph, but its closed blockers are
    // still found, so the app can refresh them.
    let found = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "closed_blockers_of": c }),
        )
        .await;
    let mut keys: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, [a.as_str(), b.as_str()]);
    t.stop().await;
}

#[tokio::test]
async fn relations_cycles_and_duplicates() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t
        .issue("B", json!({ "relations": { "blocked-by": [a.clone()] } }))
        .await;
    let c = t.issue("C", json!({})).await;
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{b}/relations"),
        json!({ "type": "blocks", "issue": c }),
    )
    .await;
    assert_eq!(
        t.err(
            &owner(),
            "POST",
            &format!("/v1/issues/{c}/relations"),
            json!({ "type": "blocks", "issue": a })
        )
        .await,
        "validation"
    );

    // Frontier skips blocked issues, and a done blocker stops counting.
    let p = t
        .ok(&owner(), "POST", "/v1/projects", json!({ "name": "Proj" }))
        .await;
    for k in [&a, &b, &c] {
        t.ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "project": p["slug"] }),
        )
        .await;
    }
    let f = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/frontier",
            json!({ "project": "proj" }),
        )
        .await;
    assert_eq!(
        f.as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [a.as_str()]
    );
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "status": "Done" }),
    )
    .await;
    let f = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/frontier",
            json!({ "project": "proj" }),
        )
        .await;
    assert_eq!(
        f.as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [b.as_str()]
    );

    // Duplicate needs a relation, and the relation sets the status.
    let d = t.issue("A again", json!({})).await;
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{d}"),
            json!({ "status": "Duplicate" })
        )
        .await,
        "validation"
    );
    let v = t
        .ok(
            &owner(),
            "POST",
            &format!("/v1/issues/{d}/relations"),
            json!({ "type": "duplicate", "issue": a }),
        )
        .await;
    assert_eq!(v["status"]["name"], "Duplicate");
    assert_eq!(v["relations"][0]["direction"], "duplicate");

    // LLM-862: create follows the same rule, and takes the original.
    let (code, body) = t
        .call(
            &owner(),
            "POST",
            "/v1/issues",
            json!({ "title": "A once more", "status": "Duplicate" }),
        )
        .await;
    assert_eq!(code, 422, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--duplicate-of <KEY>"),
        "{body}"
    );
    assert_eq!(
        body["error"]["details"]["reason"],
        "duplicate_original_missing"
    );
    // A blank original is no original.
    let (code, body) = t
        .call(
            &owner(),
            "POST",
            "/v1/issues",
            json!({ "title": "A once more", "status": "Duplicate", "relations": { "duplicate": [" "] } }),
        )
        .await;
    assert_eq!(code, 422, "{body}");
    assert_eq!(
        body["error"]["details"]["reason"],
        "duplicate_original_missing"
    );
    // A finished issue waits on no one, also when it is created finished.
    let e = t
        .issue(
            "A once more",
            json!({ "status": "Duplicate", "relations": { "duplicate": [a] }, "waiting_on": "owner" }),
        )
        .await;
    let v = t
        .ok(&owner(), "GET", &format!("/v1/issues/{e}"), json!(null))
        .await;
    assert_eq!(v["status"]["name"], "Duplicate");
    assert_eq!(v["relations"][0]["direction"], "duplicate");
    assert_eq!(v["waiting_on"], serde_json::Value::Null);

    let v = t
        .ok(
            &owner(),
            "POST",
            &format!("/v1/issues/{b}/relations/remove"),
            json!({ "type": "blocks", "issue": c }),
        )
        .await;
    assert!(
        v["relations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["direction"] != "blocks")
    );

    // Similar search finds the duplicate candidate.
    let s = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "similar": "again" }),
        )
        .await;
    assert_eq!(s["items"][0]["key"], d);
    t.stop().await;
}

#[tokio::test]
async fn team_move_keeps_old_key() {
    let t = T::new().await;
    t.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "WEB", "name": "Web" }),
    )
    .await;
    let k = t.issue("Move me", json!({ "team": "ABC" })).await;
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "team": "WEB" }),
        )
        .await;
    assert_eq!(v["key"], "WEB-1");
    assert_eq!(v["aliases"], json!(["ABC-1"]));
    let v = t.ok(&owner(), "GET", "/v1/issues/ABC-1", Value::Null).await;
    assert_eq!(v["key"], "WEB-1");
    // Keys are never reused.
    let n = t.issue("Next", json!({ "team": "ABC" })).await;
    assert_eq!(n, "ABC-2");
    t.stop().await;
}

#[tokio::test]
async fn a_query_by_keys_returns_only_those_issues() {
    let t = T::new().await;
    t.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "WEB", "name": "Web" }),
    )
    .await;
    let a = t.issue("One", json!({ "team": "ABC" })).await;
    let b = t.issue("Two", json!({ "team": "ABC" })).await;
    t.issue("Three", json!({ "team": "ABC" })).await;
    // An old key still names its issue after a team move.
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{b}"),
        json!({ "team": "WEB" }),
    )
    .await;
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_string())
            .collect();
        k.sort();
        k
    };
    let page = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "keys": [a, b, "ABC-99"], "include_description": true }),
        )
        .await;
    assert_eq!(keys(&page), ["ABC-1", "WEB-1"]);
    // Only unknown keys: an empty page, not an error.
    let page = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "keys": ["ABC-99"] }),
        )
        .await;
    assert!(keys(&page).is_empty());
    // The trash filter still applies.
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{a}"), Value::Null)
        .await;
    let live = t
        .ok(&owner(), "POST", "/v1/issues/query", json!({ "keys": [a] }))
        .await;
    assert!(keys(&live).is_empty());
    let trash = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "keys": [a], "trashed": true }),
        )
        .await;
    assert_eq!(keys(&trash), ["ABC-1"]);
    t.stop().await;
}

#[tokio::test]
async fn guards_and_prune() {
    let t = T::new().await;
    let res = t
        .http
        .get(format!("{}/v1/health", t.url))
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 403);
    let res = t
        .http
        .get(format!("{}/v1/health", t.url))
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 403);
    let res = t
        .http
        .get(format!("{}/v1/health", t.url))
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()[VERSION_HEADER], VERSION);

    let k = t.issue("Old", json!({})).await;
    t.ok(
        &agent("s"),
        "DELETE",
        &format!("/v1/issues/{k}"),
        Value::Null,
    )
    .await;
    let future = "2999-01-01T00:00:00Z";
    assert_eq!(
        t.err(
            &agent("s"),
            "POST",
            "/v1/prune",
            json!({ "before": future })
        )
        .await,
        "forbidden"
    );
    let r = t
        .ok(
            &owner(),
            "POST",
            "/v1/prune",
            json!({ "before": future, "dry_run": true }),
        )
        .await;
    assert_eq!(r["issues"], json!([k]));
    let r = t
        .ok(&owner(), "POST", "/v1/prune", json!({ "before": future }))
        .await;
    assert!(r["backup"].is_string());
    assert_eq!(
        t.err(&owner(), "GET", &format!("/v1/issues/{k}"), Value::Null)
            .await,
        "not_found"
    );
    t.stop().await;
}

/// The owner confirms a dry-run list. Then an agent restores one issue and
/// trashes another. The confirmed prune must fail and delete nothing.
#[tokio::test]
async fn prune_deletes_only_what_the_owner_confirmed() {
    let t = T::new().await;
    let a = t.issue("Confirmed", json!({})).await;
    let b = t.issue("Trashed later", json!({})).await;
    t.ok(
        &agent("s"),
        "DELETE",
        &format!("/v1/issues/{a}"),
        Value::Null,
    )
    .await;
    let future = "2999-01-01T00:00:00Z";
    let preview = t
        .ok(
            &owner(),
            "POST",
            "/v1/prune",
            json!({ "before": future, "dry_run": true }),
        )
        .await;
    assert_eq!(preview["issues"], json!([a]));

    // A third issue goes to the trash before the owner answers.
    t.ok(
        &agent("s"),
        "DELETE",
        &format!("/v1/issues/{b}"),
        Value::Null,
    )
    .await;
    let code = t
        .err(
            &owner(),
            "POST",
            "/v1/prune",
            json!({ "before": future, "confirm_issues": [a], "confirm_revisions": 0 }),
        )
        .await;
    assert_eq!(code, "stale_version");

    // The confirmed issue is restored instead.
    t.ok(
        &agent("s"),
        "POST",
        &format!("/v1/issues/{b}/restore"),
        json!({}),
    )
    .await;
    t.ok(
        &agent("s"),
        "POST",
        &format!("/v1/issues/{a}/restore"),
        json!({}),
    )
    .await;
    let code = t
        .err(
            &owner(),
            "POST",
            "/v1/prune",
            json!({ "before": future, "confirm_issues": [a], "confirm_revisions": 0 }),
        )
        .await;
    assert_eq!(code, "stale_version");
    for k in [&a, &b] {
        let v = t
            .ok(&owner(), "GET", &format!("/v1/issues/{k}"), Value::Null)
            .await;
        assert!(v["deleted_at"].is_null(), "{k} must still be live: {v}");
    }

    // A matching confirmation deletes the confirmed issue.
    t.ok(
        &agent("s"),
        "DELETE",
        &format!("/v1/issues/{a}"),
        Value::Null,
    )
    .await;
    let r = t
        .ok(
            &owner(),
            "POST",
            "/v1/prune",
            json!({ "before": future, "confirm_issues": [a], "confirm_revisions": 0 }),
        )
        .await;
    assert_eq!(r["issues"], json!([a]));
    assert_eq!(
        t.err(&owner(), "GET", &format!("/v1/issues/{a}"), Value::Null)
            .await,
        "not_found"
    );
    t.stop().await;
}

#[tokio::test]
async fn activity_catch_up() {
    let t = T::new().await;
    let start = t.ok(&owner(), "GET", "/v1/activity", Value::Null).await["last_seq"]
        .as_i64()
        .unwrap();
    t.issue("One", NO_ESTIMATES()).await;
    t.issue("Two", NO_ESTIMATES()).await;
    let page = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/activity?after_seq={start}"),
            Value::Null,
        )
        .await;
    let fields: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["created", "created"]);
    assert_eq!(page["reload"], false);
    t.stop().await;
}

/// LLM-871: settings refuse an empty model name, an empty workspace name
/// and a relative sync folder; a name with no slug says to pass one.
#[tokio::test]
async fn small_validation_messages() {
    let t = T::new().await;
    let o = owner();
    let refused = |body: Value| {
        let t = &t;
        let o = &o;
        async move {
            let (s, v) = t.call(o, "PATCH", "/v1/settings", body).await;
            assert_eq!(s, 422, "{v}");
            v["error"]["message"].as_str().unwrap().to_string()
        }
    };
    let m = refused(json!({ "model_prices": { "": { "input": 1, "output": 2, "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": 0 } } })).await;
    assert!(m.contains("model name"), "{m}");
    let m = refused(json!({ "workspace_name": "  " })).await;
    assert!(m.contains("workspace name is empty"), "{m}");
    let m = refused(json!({ "sync_folder": "rel/folder" })).await;
    assert!(m.contains("absolute path"), "{m}");
    t.ok(
        &o,
        "PATCH",
        "/v1/settings",
        json!({ "sync_folder": "~/Dropbox/x" }),
    )
    .await;
    t.ok(&o, "PATCH", "/v1/settings", json!({ "sync_folder": "" }))
        .await;

    let (s, v) = t
        .call(&o, "POST", "/v1/projects", json!({ "name": "🚀🚀" }))
        .await;
    assert_eq!(s, 422, "{v}");
    let m = v["error"]["message"].as_str().unwrap();
    assert!(m.contains("--slug"), "{m}");
    t.stop().await;
}

/// LLM-859: a trashed project takes no writes, keeps its slug with an error
/// that says how to restore it, and comes back with restore. A trashed
/// document keeps its slug the same way. `trashed` lists only the trash.
#[tokio::test]
async fn trashed_projects_refuse_writes_and_keep_their_slug() {
    let t = T::new().await;
    let o = owner();
    t.ok(&o, "POST", "/v1/projects", json!({ "name": "Live" }))
        .await;
    let dup = t
        .ok(&o, "POST", "/v1/projects", json!({ "name": "Dup" }))
        .await;
    let did = dup["id"].as_str().unwrap().to_string();
    let m = t
        .ok(
            &o,
            "POST",
            "/v1/projects/dup/milestones",
            json!({ "name": "M0" }),
        )
        .await;
    let mid = m["id"].as_str().unwrap().to_string();
    let inside = t.issue("Inside", json!({ "project": "dup" })).await;
    let with_m = t
        .issue("With M0", json!({ "project": "dup", "milestone": "M0" }))
        .await;
    t.ok(
        &o,
        "POST",
        "/v1/documents",
        json!({ "project": "dup", "title": "Plan", "body": "x" }),
    )
    .await;
    t.ok(&o, "DELETE", "/v1/projects/dup", Value::Null).await;
    // A second delete succeeds and changes nothing, so a retry is safe.
    t.ok(&o, "DELETE", &format!("/v1/projects/{did}"), Value::Null)
        .await;
    // A live project named like the trashed one's slug wins over it.
    t.ok(
        &o,
        "POST",
        "/v1/projects",
        json!({ "name": "dup", "slug": "other" }),
    )
    .await;
    let v = t.ok(&o, "GET", "/v1/projects/dup", Value::Null).await;
    assert_eq!(v["slug"], "other", "{v}");
    // An issue already in the trashed project still takes other edits,
    // even when the request names its current project.
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{inside}"),
        json!({ "project": did, "priority": "high" }),
    )
    .await;

    let (s, v) = t
        .call(&o, "POST", "/v1/projects", json!({ "name": "Dup" }))
        .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["error"]["details"]["trashed"], true, "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("llmtodo project restore dup"), "{msg}");
    let (s, v) = t
        .call(&o, "PATCH", "/v1/projects/live", json!({ "slug": "dup" }))
        .await;
    assert_eq!(
        (s, &v["error"]["details"]["trashed"]),
        (409, &json!(true)),
        "{v}"
    );

    // A write that names "dup" goes into the same live project.
    let x = t.issue("x", json!({ "project": "dup" })).await;
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{x}"), Value::Null)
        .await;
    assert_eq!(v["project"], "other", "{v}");

    // Writes into the trashed project are refused as not found.
    let writes = [
        (
            "POST",
            "/v1/issues".to_string(),
            json!({ "title": "x", "project": did }),
        ),
        (
            "POST",
            format!("/v1/projects/{did}/milestones"),
            json!({ "name": "M" }),
        ),
        (
            "PATCH",
            format!("/v1/milestones/{mid}"),
            json!({ "name": "M1" }),
        ),
        ("DELETE", format!("/v1/milestones/{mid}"), Value::Null),
        (
            "POST",
            "/v1/documents".into(),
            json!({ "project": did, "title": "D", "body": "x" }),
        ),
        (
            "PATCH",
            format!("/v1/projects/{did}"),
            json!({ "name": "Y" }),
        ),
        (
            "PATCH",
            format!("/v1/issues/{inside}"),
            json!({ "milestone": "M0" }),
        ),
        (
            "PATCH",
            format!("/v1/issues/{with_m}"),
            json!({ "milestone": "" }),
        ),
        (
            "PATCH",
            "/v1/documents/dup%2Fplan".into(),
            json!({ "title": "Plan 2" }),
        ),
        (
            "POST",
            "/v1/documents/dup%2Fplan/restore".into(),
            json!({ "revision": 1 }),
        ),
        (
            "POST",
            format!("/v1/projects/{did}/repos"),
            json!({ "repo": "o/r" }),
        ),
    ];
    for (method, path, body) in writes {
        let (s, v) = t.call(&o, method, &path, body).await;
        assert_eq!(s, 404, "{method} {path}: {v}");
        assert_eq!(
            v["error"]["details"]["trashed"], true,
            "{method} {path}: {v}"
        );
    }

    // The trash lists only trashed projects, and the default only live ones.
    let slugs = |v: Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| p["slug"].as_str().unwrap().to_string())
            .collect()
    };
    let trash = t
        .ok(&o, "GET", "/v1/projects?trashed=true", Value::Null)
        .await;
    assert_eq!(slugs(trash), ["dup"]);
    let live = t.ok(&o, "GET", "/v1/projects", Value::Null).await;
    let mut live = slugs(live);
    live.sort();
    assert_eq!(live, ["live", "other"]);

    let p = t
        .ok(&o, "POST", "/v1/projects/dup/restore", Value::Null)
        .await;
    assert_eq!(p["deleted_at"], Value::Null);
    // A restored project goes after the live ones, as a new one does.
    let live = t.ok(&o, "GET", "/v1/projects", Value::Null).await;
    assert_eq!(slugs(live).last().map(String::as_str), Some("dup"));
    assert_eq!(
        t.err(&o, "POST", "/v1/projects/dup/restore", Value::Null)
            .await,
        "validation"
    );
    t.issue("x", json!({ "project": "dup" })).await;

    // A trashed document holds its slug too.
    let doc = json!({ "project": "live", "title": "Spec", "body": "a" });
    t.ok(&o, "POST", "/v1/documents", doc.clone()).await;
    t.ok(&o, "DELETE", "/v1/documents/live%2Fspec", Value::Null)
        .await;
    let (s, v) = t.call(&o, "POST", "/v1/documents", doc).await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["error"]["details"]["trashed"], true, "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("llmtodo doc restore live/spec"), "{msg}");
    t.stop().await;
}

#[tokio::test]
async fn documents_and_views() {
    let t = T::new().await;
    t.ok(
        &owner(),
        "POST",
        "/v1/projects",
        json!({ "name": "Notebook", "teams": ["ABC"] }),
    )
    .await;
    let d = t.ok(&owner(), "POST", "/v1/documents", json!({ "project": "notebook", "title": "Game Rules", "body": "## Scoring\n\nOne point.\n" })).await;
    assert_eq!(d["slug"], "game-rules");
    let d = t.ok(&owner(), "PATCH", "/v1/documents/notebook%2Fgame-rules", json!({ "patches": [{ "op": "replace_section", "section": "Scoring", "body": "\nTwo points.\n" }] })).await;
    assert_eq!(d["version"], 2);
    assert!(d["body"].as_str().unwrap().contains("Two points."));
    // LLM-53: text search finds a term that only a document holds.
    t.ok(&owner(), "POST", "/v1/documents", json!({ "project": "notebook", "title": "Architecture", "body": "The server owns the websocket fanout.\n" })).await;
    let found = t
        .ok(&owner(), "GET", "/v1/documents?search=fanout", json!(null))
        .await;
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found[0]["slug"], "architecture");
    let found = t
        .ok(
            &owner(),
            "GET",
            "/v1/documents?search=points&project=notebook",
            json!(null),
        )
        .await;
    assert_eq!(found[0]["slug"], "game-rules", "{found}");
    // A trashed document leaves the results, and shows with --trashed.
    t.ok(
        &owner(),
        "DELETE",
        "/v1/documents/notebook%2Farchitecture",
        json!(null),
    )
    .await;
    let found = t
        .ok(&owner(), "GET", "/v1/documents?search=fanout", json!(null))
        .await;
    assert_eq!(found, json!([]));
    let found = t
        .ok(
            &owner(),
            "GET",
            "/v1/documents?search=fanout&trashed=true",
            json!(null),
        )
        .await;
    assert_eq!(found[0]["slug"], "architecture", "{found}");
    let m = t
        .ok(
            &owner(),
            "POST",
            "/v1/projects/notebook/milestones",
            json!({ "name": "Beta", "target_date": "2026-12-01" }),
        )
        .await;
    assert_eq!(m["name"], "Beta");
    let k = t
        .issue(
            "Thing",
            json!({ "project": "notebook", "milestone": "Beta" }),
        )
        .await;
    t.ok(
        &owner(),
        "POST",
        "/v1/views",
        json!({ "name": "beta", "query": { "milestone": "Beta" } }),
    )
    .await;
    let q = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "view": "beta" }),
        )
        .await;
    assert_eq!(q["items"][0]["key"], k);
    t.stop().await;
}

#[tokio::test]
async fn websocket_drop_and_catch_up() {
    use futures_util::StreamExt;
    let t = T::new().await;
    let ws_url = format!("{}/v1/ws", t.url.replacen("http://", "ws://", 1));

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let hello: Value = match ws.next().await.unwrap().unwrap() {
        tokio_tungstenite::tungstenite::Message::Text(t) => serde_json::from_str(&t).unwrap(),
        m => panic!("unexpected {m:?}"),
    };
    assert_eq!(hello["type"], "hello");
    let k = t.issue("Live", NO_ESTIMATES()).await;
    let event: Value = loop {
        if let tokio_tungstenite::tungstenite::Message::Text(t) = ws.next().await.unwrap().unwrap()
        {
            break serde_json::from_str(&t).unwrap();
        }
    };
    assert_eq!(event["type"], "event");
    assert_eq!(event["event"]["issue"], k);
    let last_seen = event["event"]["seq"].as_i64().unwrap();

    // The client drops. Writes happen while it is gone.
    drop(ws);
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "title": "Live, renamed" }),
    )
    .await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "priority": "urgent" }),
    )
    .await;

    // It reconnects and asks for everything after its last sequence number.
    let page = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/activity?after_seq={last_seen}"),
            Value::Null,
        )
        .await;
    let fields: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["title", "priority"]);
    assert_eq!(page["reload"], false);
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let hello: Value = match ws.next().await.unwrap().unwrap() {
        tokio_tungstenite::tungstenite::Message::Text(t) => serde_json::from_str(&t).unwrap(),
        m => panic!("unexpected {m:?}"),
    };
    assert_eq!(hello["last_seq"], page["last_seq"]);
    t.stop().await;
}

/// LLM-351: a socket that falls behind the live channel hears `lagged`, so
/// it catches up from its last seq. It does not hear `reload`, which would
/// make the app load a full snapshot, and the socket stays open.
#[tokio::test]
async fn a_lagging_socket_hears_lagged_not_reload() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let t = T::new().await;
    let ws_url = format!("{}/v1/ws", t.url.replacen("http://", "ws://", 1));
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let hello: Value = match ws.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        m => panic!("unexpected {m:?}"),
    };
    assert_eq!(hello["type"], "hello");

    // The test runs on one thread, so the socket's task cannot read the
    // channel while this loop fills it past its capacity.
    let events = &t.running.as_ref().unwrap().state.events;
    for _ in 0..2000 {
        let _ = events.send(WsMessage::Hello {
            last_seq: 0,
            version: "filler".into(),
        });
    }
    let first: Value = loop {
        if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
            break serde_json::from_str(&t).unwrap();
        }
    };
    assert_eq!(first["type"], "lagged");

    // The socket stays open and goes on with the events still kept.
    let next: Value = loop {
        if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
            break serde_json::from_str(&t).unwrap();
        }
    };
    assert_eq!(next["version"], "filler");
    t.stop().await;
}

/// LLM-867: a damaged or foreign manifest no longer blocks sync for good.
/// It is a validation error that names the file, status shows it as a
/// warning, and `push --force` replaces it. An old primary whose lock was
/// taken is warned in status.
#[tokio::test]
async fn sync_recovers_from_a_bad_manifest() {
    if llmtodo_server::testing_postgres() {
        return;
    }
    let shared = tempfile::tempdir().unwrap();
    let folder = shared.path().display().to_string();
    let manifest = shared.path().join("manifest.json");
    let a = T::bare(Some("mac-a")).await;
    let b = T::bare(Some("mac-b")).await;
    a.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "ABC", "name": "Acme" }),
    )
    .await;
    a.issue("Written on A", json!({})).await;
    a.ok(
        &owner(),
        "PATCH",
        "/v1/settings",
        json!({ "sync_folder": folder }),
    )
    .await;

    // Not valid JSON: push, pull and status name the file.
    std::fs::write(&manifest, r#"{"generation":"x""#).unwrap();
    let (code, v) = a.call(&owner(), "POST", "/v1/sync/push", json!({})).await;
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (422, Some("validation")),
        "{v}"
    );
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&manifest.display().to_string()),
        "{message}"
    );
    assert!(message.contains("sync push --force"), "{message}");
    let (_, v) = b
        .call(
            &owner(),
            "POST",
            "/v1/sync/pull",
            json!({ "folder": folder, "take": true }),
        )
        .await;
    assert_eq!(v["error"]["code"], "validation", "{v}");
    let st = a.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert!(st["remote"].is_null());
    assert!(
        st["warnings"][0].as_str().unwrap().contains("is not valid"),
        "{st}"
    );

    // --force replaces it.
    let r = a
        .ok(&owner(), "POST", "/v1/sync/push", json!({ "force": true }))
        .await;
    assert_eq!(r["manifest"]["generation"], 1);

    // A newer generation and schema from somewhere else: push refuses, and
    // --force replaces it with this machine's copy, which B can pull.
    std::fs::write(
        &manifest,
        r#"{"client_version":"9.9.9","db_bytes":1,"db_sha256":"00","generation":99,"owner_host":"mac-a","pushed_at":"2026-12-05T06:51:02Z","pushed_by":"mac-a","schema_version":999}"#,
    )
    .unwrap();
    assert_eq!(
        a.err(&owner(), "POST", "/v1/sync/push", json!({})).await,
        "conflict"
    );
    let r = a
        .ok(&owner(), "POST", "/v1/sync/push", json!({ "force": true }))
        .await;
    assert_eq!(r["manifest"]["generation"], 100);
    b.ok(
        &owner(),
        "POST",
        "/v1/sync/pull",
        json!({ "folder": folder, "take": true }),
    )
    .await;
    let v = b.ok(&owner(), "GET", "/v1/issues/ABC-1", Value::Null).await;
    assert_eq!(v["title"], "Written on A");

    // After `push --release` no machine is the primary. A manifest with a
    // generation out of range counts as damaged, and is still replaced, but
    // not with --release: the lock must name the machine that replaced it.
    let r = b
        .ok(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder, "release": true }),
        )
        .await;
    let released = r["manifest"]["generation"].as_i64().unwrap();
    std::fs::write(
        &manifest,
        r#"{"client_version":"x","db_bytes":1,"generation":9223372036854775807,"owner_host":null,"pushed_at":"2026-12-05T06:51:02Z","pushed_by":"x","schema_version":1}"#,
    )
    .unwrap();
    assert_eq!(
        b.err(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder })
        )
        .await,
        "not_primary"
    );
    assert_eq!(
        b.err(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder, "force": true, "release": true })
        )
        .await,
        "validation"
    );
    let r = b
        .ok(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder, "force": true }),
        )
        .await;
    assert_eq!(r["manifest"]["generation"], released + 1);
    assert_eq!(r["manifest"]["owner_host"], "mac-b");

    // A is still the primary, but B took the lock: A's status says so.
    let st = a.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert_eq!(st["is_primary"], true);
    let warning = st["warnings"][0].as_str().unwrap();
    assert!(warning.contains("mac-b took the sync lock"), "{st}");
    // B, the new holder, has no warning.
    b.ok(
        &owner(),
        "PATCH",
        "/v1/settings",
        json!({ "sync_folder": folder }),
    )
    .await;
    let st = b.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert!(st["remote"].is_object(), "{st}");
    assert!(st.get("warnings").is_none(), "{st}");
    a.stop().await;
    b.stop().await;
}

#[tokio::test]
async fn sync_handoff_between_two_machines() {
    // SQLite only: laptop handoff is SQLite only.
    if llmtodo_server::testing_postgres() {
        return;
    }
    let shared = tempfile::tempdir().unwrap();
    let folder = shared.path().display().to_string();
    let a = T::bare(Some("mac-a")).await;
    let b = T::bare(Some("mac-b")).await;
    a.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "ABC", "name": "Acme" }),
    )
    .await;
    a.issue("Written on A", json!({})).await;

    let r = a
        .ok(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder }),
        )
        .await;
    assert_eq!(r["manifest"]["generation"], 1);
    assert_eq!(r["manifest"]["owner_host"], "mac-a");

    // B cannot pull while A holds the lock, unless it takes it.
    assert_eq!(
        b.err(
            &owner(),
            "POST",
            "/v1/sync/pull",
            json!({ "folder": folder })
        )
        .await,
        "claim_held"
    );
    let r = b
        .ok(
            &owner(),
            "POST",
            "/v1/sync/pull",
            json!({ "folder": folder, "take": true }),
        )
        .await;
    assert!(r["backup"].is_string());
    let v = b.ok(&owner(), "GET", "/v1/issues/ABC-1", Value::Null).await;
    assert_eq!(v["title"], "Written on A");

    // A now finds B holding the lock.
    a.issue("Late write on A", json!({})).await;
    assert_eq!(
        a.err(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder })
        )
        .await,
        "claim_held"
    );

    // B writes, pushes with --release, and becomes read-only.
    b.issue("Written on B", json!({})).await;
    let r = b
        .ok(
            &owner(),
            "POST",
            "/v1/sync/push",
            json!({ "folder": folder, "release": true }),
        )
        .await;
    assert_eq!(r["manifest"]["generation"], 2);
    assert!(r["manifest"]["owner_host"].is_null());
    assert_eq!(
        b.err(&owner(), "POST", "/v1/issues", json!({ "title": "nope" }))
            .await,
        "not_primary"
    );

    // A has unpushed writes, so a pull refuses unless forced.
    assert_eq!(
        a.err(
            &owner(),
            "POST",
            "/v1/sync/pull",
            json!({ "folder": folder })
        )
        .await,
        "conflict"
    );
    a.ok(
        &owner(),
        "POST",
        "/v1/sync/pull",
        json!({ "folder": folder, "force": true }),
    )
    .await;
    let v = a.ok(&owner(), "GET", "/v1/issues/ABC-2", Value::Null).await;
    assert_eq!(v["title"], "Written on B");
    let st = a.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert_eq!(st["local_generation"], 2);
    assert_eq!(st["unpushed_writes"], false);
    assert_eq!(st["is_primary"], true);

    // A copy from a newer schema is refused.
    let mpath = shared.path().join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&mpath).unwrap()).unwrap();
    m["schema_version"] = json!(999_999);
    std::fs::write(&mpath, serde_json::to_vec(&m).unwrap()).unwrap();
    assert_eq!(
        b.err(
            &owner(),
            "POST",
            "/v1/sync/pull",
            json!({ "folder": folder, "take": true })
        )
        .await,
        "validation"
    );
    a.stop().await;
    b.stop().await;
}

/// LLM-24: the manifest for generation 2 arrives before its database file.
/// The old file has the same unpacked size, so a size check alone passes.
#[tokio::test]
async fn sync_pull_refuses_a_database_older_than_its_manifest() {
    // SQLite only: laptop handoff is SQLite only.
    if llmtodo_server::testing_postgres() {
        return;
    }
    let shared = tempfile::tempdir().unwrap();
    let folder = shared.path().display().to_string();
    let a = T::bare(Some("mac-a")).await;
    let b = T::bare(Some("mac-b")).await;
    a.ok(
        &owner(),
        "POST",
        "/v1/teams",
        json!({ "key": "ABC", "name": "Acme" }),
    )
    .await;
    a.issue("Generation 1", json!({})).await;
    a.ok(
        &owner(),
        "POST",
        "/v1/sync/push",
        json!({ "folder": folder, "release": true }),
    )
    .await;
    let old_db = std::fs::read(shared.path().join("llmtodo.db.gz")).unwrap();
    let old_manifest: Value =
        serde_json::from_slice(&std::fs::read(shared.path().join("manifest.json")).unwrap())
            .unwrap();

    // A takes the lock back, writes and pushes generation 2.
    a.ok(
        &owner(),
        "POST",
        "/v1/sync/pull",
        json!({ "folder": folder }),
    )
    .await;
    a.issue("Generation 2", json!({})).await;
    a.ok(
        &owner(),
        "POST",
        "/v1/sync/push",
        json!({ "folder": folder, "release": true }),
    )
    .await;

    // On B, the new manifest is in place but the old database file is not yet replaced.
    std::fs::write(shared.path().join("llmtodo.db.gz"), &old_db).unwrap();
    let mpath = shared.path().join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&mpath).unwrap()).unwrap();
    assert_eq!(m["generation"], 2);
    m["db_bytes"] = old_manifest["db_bytes"].clone();
    std::fs::write(&mpath, serde_json::to_vec(&m).unwrap()).unwrap();

    b.err(
        &owner(),
        "POST",
        "/v1/sync/pull",
        json!({ "folder": folder }),
    )
    .await;
    let st = b.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert_eq!(st["local_generation"], 0);
    a.stop().await;
    b.stop().await;
}

/// LLM-32: the incoming database cannot be opened. The pull fails, and
/// the server keeps serving reads and writes from the old database.
#[tokio::test]
async fn failed_sync_pull_leaves_the_server_working() {
    // SQLite only: laptop handoff is SQLite only.
    if llmtodo_server::testing_postgres() {
        return;
    }
    use sha2::Digest;
    use std::io::Write as _;
    let shared = tempfile::tempdir().unwrap();
    let folder = shared.path().display().to_string();
    let t = T::new().await;
    t.issue("Before the pull", json!({})).await;
    t.ok(
        &owner(),
        "POST",
        "/v1/sync/push",
        json!({ "folder": folder }),
    )
    .await;

    // A complete-looking copy whose database is not a SQLite file.
    let raw = vec![7u8; 8192];
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw).unwrap();
    std::fs::write(shared.path().join("llmtodo.db.gz"), gz.finish().unwrap()).unwrap();
    let mpath = shared.path().join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&mpath).unwrap()).unwrap();
    m["generation"] = json!(2);
    m["db_bytes"] = json!(raw.len());
    m["db_sha256"] = json!(hex::encode(sha2::Sha256::digest(&raw)));
    std::fs::write(&mpath, serde_json::to_vec(&m).unwrap()).unwrap();

    t.err(
        &owner(),
        "POST",
        "/v1/sync/pull",
        json!({ "folder": folder }),
    )
    .await;
    let v = t.ok(&owner(), "GET", "/v1/issues/ABC-1", Value::Null).await;
    assert_eq!(v["title"], "Before the pull");
    t.issue("After the failed pull", json!({})).await;
    let st = t.ok(&owner(), "GET", "/v1/sync/status", Value::Null).await;
    assert_eq!(st["is_primary"], true);
    assert_eq!(st["local_generation"], 1);
    t.stop().await;
}

#[tokio::test]
async fn usage_goes_to_the_ticket_being_written() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let with = |requests: u64, output: u64| {
        let mut w = agent("u1");
        w.0.transcript_path = Some("/tmp/transcript-u1.jsonl".into());
        let u = TokenUsage {
            requests,
            input: 10 * requests,
            output,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_read: 1_000_000 * requests,
        };
        w.0.usage = Some([("claude-opus-5-5".to_string(), u)].into());
        w
    };
    // First write: everything so far goes to A.
    t.ok(
        &with(2, 1_000),
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "priority": "low" }),
    )
    .await;
    // Second write: only the new part goes to B.
    t.ok(
        &with(5, 4_000),
        "PATCH",
        &format!("/v1/issues/{b}"),
        json!({ "priority": "low" }),
    )
    .await;
    // A write that touches no ticket keeps its usage for the next ticket write.
    t.ok(
        &with(6, 5_000),
        "POST",
        "/v1/labels",
        json!({ "name": "x" }),
    )
    .await;
    let v = t
        .ok(
            &with(6, 5_000),
            "PATCH",
            &format!("/v1/issues/{a}"),
            json!({ "priority": "high" }),
        )
        .await;
    let ua = &v["usage"]["by_model"]["claude-opus-5-5"];
    assert_eq!(
        (ua["requests"].as_u64(), ua["output"].as_u64()),
        (Some(3), Some(2_000))
    );
    // 20 input @ $4, 2000 output @ $20, 3M cache reads @ $0.20 per million.
    let cost = v["usage"]["cost_usd"].as_f64().unwrap();
    assert!(
        (cost - (20.0 * 4.0 + 2_000.0 * 20.0 + 3_000_000.0 * 0.20) / 1e6).abs() < 1e-3,
        "{cost}"
    );
    assert_eq!(v["sessions"][0]["usage"]["requests"], 3);

    // The list carries the same cost, and nothing for an issue with no usage.
    let idle = t
        .ok(&owner(), "POST", "/v1/issues", json!({ "title": "Idle" }))
        .await;
    let list = t.ok(&owner(), "POST", "/v1/issues/query", json!({})).await;
    let listed = |key: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
            .unwrap()
            .clone()
    };
    assert_eq!(listed(&a)["cost_usd"], v["usage"]["cost_usd"]);
    assert!(
        listed(idle["key"].as_str().unwrap())
            .get("cost_usd")
            .is_none()
    );

    let r = t.ok(&owner(), "GET", "/v1/usage", Value::Null).await;
    assert_eq!(r["total"]["requests"], 6);
    assert_eq!(r["issues"].as_array().unwrap().len(), 2);

    // A price override from settings wins.
    t.ok(&owner(), "PATCH", "/v1/settings", json!({ "model_prices": { "claude-opus-5-5": { "input": 0, "output": 1000000, "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": 0 } } })).await;
    let r = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/usage?issue={a}"),
            Value::Null,
        )
        .await;
    assert_eq!(r["total"]["cost_usd"], 2000.0);
    // Owner writes never carry usage.
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "priority": "low" }),
    )
    .await;
    t.stop().await;
}

/// LLM-840: usage that no request could use is never counted, so sums stay
/// sane and the usage report still answers.
#[tokio::test]
async fn implausible_usage_is_not_counted() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let with = |requests: u64, input: u64| {
        let mut w = agent("u2");
        w.0.transcript_path = Some("/tmp/transcript-u2.jsonl".into());
        let u = TokenUsage {
            requests,
            input,
            ..TokenUsage::default()
        };
        w.0.usage = Some([("claude-opus-5-5".to_string(), u)].into());
        w
    };
    // One request with 2^63 input tokens: ignored, and not marked seen.
    let v = t
        .ok(
            &with(1, 1 << 63),
            "PATCH",
            &format!("/v1/issues/{a}"),
            json!({ "priority": "low" }),
        )
        .await;
    assert!(v.get("cost_usd").is_none(), "{v}");
    // The next sane report counts in full.
    let v = t
        .ok(
            &with(2, 100),
            "PATCH",
            &format!("/v1/issues/{b}"),
            json!({ "priority": "low" }),
        )
        .await;
    let ub = &v["usage"]["by_model"]["claude-opus-5-5"];
    assert_eq!(
        (ub["requests"].as_u64(), ub["input"].as_u64()),
        (Some(2), Some(100))
    );
    // A request that was counted while it was still being written adds
    // tokens with no new request: they count.
    let v = t
        .ok(
            &with(2, 150),
            "PATCH",
            &format!("/v1/issues/{b}"),
            json!({ "priority": "high" }),
        )
        .await;
    let ub = &v["usage"]["by_model"]["claude-opus-5-5"];
    assert_eq!(
        (ub["requests"].as_u64(), ub["input"].as_u64()),
        (Some(2), Some(150))
    );
    // Counts at the top of the range on another transcript.
    let mut w = with(1, u64::MAX);
    w.0.transcript_path = Some("/tmp/transcript-u3.jsonl".into());
    t.ok(
        &w,
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "priority": "high" }),
    )
    .await;

    let r = t.ok(&owner(), "GET", "/v1/usage", Value::Null).await;
    assert_eq!(r["total"]["total_tokens"], 150, "{r}");
    assert_eq!(r["issues"].as_array().unwrap().len(), 1, "{r}");
    t.stop().await;
}

#[tokio::test]
async fn waiting_on_agent_or_owner() {
    let t = T::new().await;
    let map = t.issue("Map", json!({})).await;
    let ready = t
        .issue("Ready", json!({ "parent": map, "waiting_on": "agent" }))
        .await;
    let ask = t.issue("Needs an answer", json!({ "parent": map })).await;
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{ask}"),
            json!({ "waiting_on": "owner" }),
        )
        .await;
    assert_eq!(v["waiting_on"], "owner");
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{ask}"),
            json!({ "waiting_on": "robot" })
        )
        .await,
        "validation"
    );

    // The frontier skips issues that wait on the owner.
    let f = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/frontier",
            json!({ "issue": map }),
        )
        .await;
    let keys: Vec<&str> = f
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, [ready.as_str()]);
    let q = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "waiting_on": "owner" }),
        )
        .await;
    assert_eq!(q["items"][0]["key"], ask);
    let q = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "waiting_on": "none" }),
        )
        .await;
    assert_eq!(q["items"][0]["key"], map);

    // Clearing, and finishing, both empty it.
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{ask}"),
            json!({ "waiting_on": "" }),
        )
        .await;
    assert!(v["waiting_on"].is_null());
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{ready}"),
            json!({ "status": "Done" }),
        )
        .await;
    assert!(v["waiting_on"].is_null());
    t.stop().await;
}

/// Owner questions: asking adds to the `+++ Owner questions` section, and
/// the last answer hands the issue back to the agents.
#[tokio::test]
async fn answering_every_question_hands_back() {
    let t = T::new().await;
    let k = t.issue("Decide", json!({ "description": "Body." })).await;
    let ask = |q: &str, opts: serde_json::Value| {
        json!({
            "waiting_on": "owner",
            "patches": [{ "op": "ask_question", "question": q, "options": opts }]
        })
    };
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        ask(
            "Fork or PR?",
            json!([{ "letter": "a", "text": "Fork" }, { "letter": "b", "text": "PR" }]),
        ),
    )
    .await;
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            ask("Name?", json!([])),
        )
        .await;
    assert_eq!(v["waiting_on"], "owner");
    let d = v["description"].as_str().unwrap();
    assert!(
        d.contains("+++ Owner questions\n### Q1. Fork or PR?"),
        "{d}"
    );
    assert!(d.contains("### Q2. Name?"), "{d}");

    let answer = |id: &str, a: &str| json!({ "patches": [{ "op": "answer_question", "id": id, "answer": a }] });
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            answer("Q1", "b"),
        )
        .await;
    assert_eq!(v["waiting_on"], "owner", "one question is still open");
    assert!(
        v["description"]
            .as_str()
            .unwrap()
            .contains("**Answer:** b) PR")
    );
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            answer("Q2", "lt"),
        )
        .await;
    assert_eq!(v["waiting_on"], "agent");

    // A bad question ID is a validation error, not a patch mismatch.
    assert_eq!(
        t.err(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            answer("Q9", "x")
        )
        .await,
        "validation"
    );
    // Editing an issue whose questions were all answered already does not
    // change waiting_on again.
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "waiting_on": "owner" }),
    )
    .await;
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &format!("/v1/issues/{k}"),
            answer("Q2", "llmtodo"),
        )
        .await;
    assert_eq!(v["waiting_on"], "owner");
    t.stop().await;
}

/// An issue with one open choice question, waiting on the owner.
async fn asked(t: &T) -> String {
    let k = t.issue("Decide", json!({ "description": "Body." })).await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({
            "waiting_on": "owner",
            "patches": [{
                "op": "ask_question",
                "question": "Fork or PR?",
                "options": [{ "letter": "a", "text": "Fork" }, { "letter": "b", "text": "PR" }],
            }]
        }),
    )
    .await;
    k
}

async fn answer_q1(t: &T, k: &str) -> Value {
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "patches": [{ "op": "answer_question", "id": "Q1", "answer": "b" }] }),
    )
    .await
}

/// LLM-845: an answer needs text. Only undo-answer opens a question again.
#[tokio::test]
async fn an_empty_answer_is_refused() {
    let t = T::new().await;
    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    for blank in ["", "  "] {
        let (code, body) = t
            .call(
                &owner(),
                "PATCH",
                &format!("/v1/issues/{k}"),
                json!({ "patches": [{ "op": "answer_question", "id": "Q1", "answer": blank }] }),
            )
            .await;
        assert_eq!(code, 422, "{body}");
        assert_eq!(body["error"]["code"], "validation");
    }
    t.stop().await;
}

/// Undo reopens the question and waits on the owner again, and the
/// description is the same text as before the answer.
#[tokio::test]
async fn undo_answer_reopens_the_question() {
    let t = T::new().await;
    let k = asked(&t).await;
    let before = t
        .ok(&owner(), "GET", &format!("/v1/issues/{k}"), json!(null))
        .await;
    let v = answer_q1(&t, &k).await;
    assert_eq!(v["waiting_on"], "agent");

    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let v = t.ok(&owner(), "POST", &path, json!({})).await;
    assert_eq!(v["waiting_on"], "owner");
    assert_eq!(v["description"], before["description"]);

    // Nothing is left to undo, and the second try says so.
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["code"], "conflict");
    assert_eq!(body["error"]["details"]["reason"], "already_open");
    t.stop().await;
}

/// Any write by another actor after the answer means an agent may have
/// acted on it, so undo refuses and changes nothing.
#[tokio::test]
async fn undo_answer_refuses_after_an_agent_acted() {
    let t = T::new().await;
    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    t.ok(
        &agent("a1"),
        "POST",
        &format!("/v1/issues/{k}/comments"),
        json!({ "body": "Going with the PR." }),
    )
    .await;

    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "agent_acted");
    let v = t
        .ok(&owner(), "GET", &format!("/v1/issues/{k}"), json!(null))
        .await;
    assert!(
        v["description"]
            .as_str()
            .unwrap()
            .contains("**Answer:** b) PR")
    );
    assert_eq!(v["waiting_on"], "agent");
    t.stop().await;
}

/// A claim from before the answer is no reaction to it, so undo still works.
/// The owner's own later writes do not block undo either.
#[tokio::test]
async fn undo_answer_ignores_earlier_agent_writes_and_the_owners_own() {
    let t = T::new().await;
    let k = asked(&t).await;
    t.ok(
        &agent("a1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    answer_q1(&t, &k).await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "priority": "high" }),
    )
    .await;
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let v = t.ok(&owner(), "POST", &path, json!({})).await;
    assert_eq!(v["waiting_on"], "owner");
    t.stop().await;
}

/// An undo must clear the answer it means. A rewritten answer or question
/// is not that answer any more.
#[tokio::test]
async fn undo_answer_refuses_when_the_question_changed() {
    let t = T::new().await;
    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "patches": [{ "op": "replace_exact", "old": "Fork or PR?", "new": "Fork, PR or wait?" }] }),
    )
    .await;
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "question_changed");

    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "patches": [{ "op": "answer_question", "id": "Q1", "answer": "a" }] }),
    )
    .await;
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "question_changed");
    t.stop().await;
}

/// Only the actor who answered can take the answer back, a finished issue
/// keeps its answer, and an unknown question is a validation error.
#[tokio::test]
async fn undo_answer_guards() {
    let t = T::new().await;
    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let (code, body) = t.call(&agent("a1"), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "not_the_answerer");

    assert_eq!(
        t.err(
            &owner(),
            "POST",
            &format!("/v1/issues/{k}/questions/Q9/undo-answer"),
            json!({})
        )
        .await,
        "validation"
    );

    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "status": "Done" }),
    )
    .await;
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "issue_closed");
    t.stop().await;
}

/// A `head` that is not a commit hash could become a git option when
/// `issue view` reads the commit range, so the server rejects it.
#[tokio::test]
async fn head_must_be_a_commit_hash() {
    let t = T::new().await;
    let k = t.issue("Work", json!({})).await;
    let long = "a".repeat(65);
    for bad in [
        "--output=/tmp/x",
        "abc",
        "main",
        "abc1234 --all",
        long.as_str(),
    ] {
        let mut who = agent("s1");
        who.0.head = Some(bad.to_string());
        let code = t
            .err(&who, "POST", &format!("/v1/issues/{k}/claim"), json!({}))
            .await;
        assert_eq!(code, "bad_request", "{bad}");
    }
    let mut who = agent("s1");
    who.0.head = Some("0123456789abcdef0123456789abcdef01234567".into());
    t.ok(&who, "POST", &format!("/v1/issues/{k}/claim"), json!({}))
        .await;
    t.stop().await;
}

#[tokio::test]
async fn claim_respects_an_assignee_without_a_claim() {
    let t = T::new().await;
    let k = t.issue("Owner work", json!({})).await;
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "assignee": "owner" }),
    )
    .await;
    let (s, v) = t
        .call(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({}),
        )
        .await;
    assert_eq!(s, 409, "claim should fail: {v}");
    assert_eq!(v["error"]["code"], "claim_held");
    let v = t
        .ok(&owner(), "GET", &format!("/v1/issues/{k}"), Value::Null)
        .await;
    assert_eq!(v["assignee"]["kind"], "human");

    // The assignee may claim it, and --steal takes it over.
    let r = t
        .ok(
            &owner(),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({}),
        )
        .await;
    assert_eq!(r["changed"], true);
    let r = t
        .ok(
            &agent("s1"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({ "steal": true }),
        )
        .await;
    assert_eq!(r["issue"]["assignee"]["name"], "claude-code/opus-5.5/high");
    t.stop().await;
}

/// Walks every page of a query. `between` runs after the first page.
async fn walk_pages(t: &T, mut q: Value, between: impl AsyncFnOnce()) -> Vec<String> {
    let mut keys = Vec::new();
    let mut between = Some(between);
    loop {
        let page = t.ok(&owner(), "POST", "/v1/issues/query", q.clone()).await;
        keys.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["key"].as_str().unwrap().to_string()),
        );
        if let Some(f) = between.take() {
            f().await;
        }
        match page["next_cursor"].as_str() {
            Some(c) => q["cursor"] = json!(c),
            None => break,
        }
    }
    keys
}

/// A write between two pages moves an issue to the front. The rows after the
/// cursor must not shift, so no other issue is skipped or repeated.
#[tokio::test]
async fn query_pages_survive_a_write_between_pages() {
    let t = T::new().await;
    for n in 1..=5 {
        t.issue(&format!("Issue {n}"), json!({})).await;
    }
    // Newest update first: ABC-5, ABC-4 | ABC-3, ABC-2 | ABC-1.
    let keys = walk_pages(&t, json!({ "limit": 2 }), async || {
        t.ok(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-3",
            json!({ "title": "Issue 3, edited" }),
        )
        .await;
    })
    .await;
    assert_eq!(keys, ["ABC-5", "ABC-4", "ABC-2", "ABC-1"]);

    // In ID order a write moves nothing, so the walk sees every issue once.
    let keys = walk_pages(&t, json!({ "limit": 2, "order": "id" }), async || {
        t.ok(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-1",
            json!({ "priority": "low" }),
        )
        .await;
        t.ok(
            &owner(),
            "PATCH",
            "/v1/issues/ABC-4",
            json!({ "priority": "urgent" }),
        )
        .await;
    })
    .await;
    assert_eq!(keys, ["ABC-1", "ABC-2", "ABC-3", "ABC-4", "ABC-5"]);

    assert_eq!(
        t.err(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "cursor": "2" })
        )
        .await,
        "bad_request"
    );
    t.stop().await;
}

/// The executor filter runs before paging, so every page but the last is
/// full and the walk finds every match.
#[tokio::test]
async fn executor_filter_fills_each_page() {
    let t = T::new().await;
    for n in 1..=5 {
        t.issue(&format!("Issue {n}"), json!({})).await;
    }
    t.ok(
        &owner(),
        "PATCH",
        "/v1/issues/ABC-1",
        json!({ "wanted_executor": { "kind": "agent" } }),
    )
    .await;
    t.ok(
        &owner(),
        "PATCH",
        "/v1/issues/ABC-5",
        json!({ "wanted_executor": { "kind": "HUMAN" } }),
    )
    .await;
    let mut q = json!({ "limit": 2, "for_executor": { "kind": "human" } });
    let mut keys = Vec::new();
    loop {
        let page = t.ok(&owner(), "POST", "/v1/issues/query", q.clone()).await;
        let items = page["items"].as_array().unwrap();
        keys.extend(items.iter().map(|i| i["key"].as_str().unwrap().to_string()));
        match page["next_cursor"].as_str() {
            Some(c) => {
                assert_eq!(
                    items.len(),
                    2,
                    "a page with a next cursor must be full: {page}"
                );
                q["cursor"] = json!(c);
            }
            None => break,
        }
    }
    keys.sort();
    assert_eq!(keys, ["ABC-2", "ABC-3", "ABC-4", "ABC-5"]);
    t.stop().await;
}

/// One session may change its model or effort. It still holds its claim.
#[tokio::test]
async fn a_session_keeps_its_claim_after_its_effort_changes() {
    let t = T::new().await;
    let k = t.issue("Work", json!({})).await;
    t.ok(
        &agent("s1"),
        "POST",
        &format!("/v1/issues/{k}/claim"),
        json!({}),
    )
    .await;
    let mut medium = agent("s1");
    medium.0.actor.effort = Some("medium".into());
    let r = t
        .ok(&medium, "POST", &format!("/v1/issues/{k}/claim"), json!({}))
        .await;
    assert_eq!(r["issue"]["claim"]["session_id"], "s1");
    assert_eq!(
        r["issue"]["claim"]["actor"]["name"],
        "claude-code/opus-5.5/medium"
    );
    assert_eq!(
        r["issue"]["assignee"]["name"],
        "claude-code/opus-5.5/medium"
    );
    // Another session still cannot take it.
    assert_eq!(
        t.err(
            &agent("s2"),
            "POST",
            &format!("/v1/issues/{k}/claim"),
            json!({})
        )
        .await,
        "claim_held"
    );
    let r = t
        .ok(
            &medium,
            "POST",
            &format!("/v1/issues/{k}/release"),
            json!({}),
        )
        .await;
    assert!(r["claim"].is_null());
    t.stop().await;
}

/// Many writes commit at once. The live channel must send their events in
/// seq order with no gap, so a client that keeps the newest seq it saw can
/// catch up from it after a drop.
#[tokio::test]
async fn live_events_go_out_in_seq_order() {
    let t = std::sync::Arc::new(T::new().await);
    for n in 0..8 {
        t.issue(&format!("Issue {n}"), json!({})).await;
    }
    let mut rx = t.running.as_ref().unwrap().state.events.subscribe();
    let mut tasks = Vec::new();
    for round in 0..5 {
        for n in 1..=8 {
            let t = t.clone();
            tasks.push(tokio::spawn(async move {
                t.ok(
                    &owner(),
                    "PATCH",
                    &format!("/v1/issues/ABC-{n}"),
                    json!({ "title": format!("Issue {n}, round {round}") }),
                )
                .await;
            }));
        }
    }
    for task in tasks {
        task.await.unwrap();
    }
    let mut seqs = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let WsMessage::Event { event } = msg {
            seqs.push(event.seq);
        }
    }
    assert!(!seqs.is_empty());
    for pair in seqs.windows(2) {
        assert_eq!(
            pair[1],
            pair[0] + 1,
            "events out of order or with a gap: {seqs:?}"
        );
    }
    let t = std::sync::Arc::into_inner(t).unwrap();
    t.stop().await;
}

/// The git panel keeps the claim's branch and worktree after the claim ends,
/// and agents can change the branch, worktree and PR by hand.
#[tokio::test]
async fn git_panel_outlives_the_claim() {
    let t = T::new().await;
    let k = t.issue("Git work", json!({})).await;
    let url = format!("/v1/issues/{k}");
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["git"]["branch"], Value::Null);

    let mut who = agent("g1");
    who.0.worktree = Some("/tmp/wt-g1".into());
    t.ok(&who, "POST", &format!("{url}/claim"), json!({})).await;
    t.ok(&who, "POST", &format!("{url}/release"), json!({}))
        .await;
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["claim"], Value::Null);
    assert_eq!(v["git"]["branch"], "g1-branch");
    assert_eq!(v["git"]["worktree"], "/tmp/wt-g1");
    assert_eq!(v["git"]["host"], "test-host");
    assert_eq!(v["git"]["head"], "abc1234");
    assert_eq!(v["git"]["pr"], Value::Null);

    // A PR attachment shows as the PR until one is set by hand.
    t.ok(
        &owner(),
        "POST",
        &format!("{url}/attachments"),
        json!({ "url": "https://github.com/o/r/pull/1" }),
    )
    .await;
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["git"]["pr"]["url"], "https://github.com/o/r/pull/1");

    let pr = "https://github.com/o/r/pull/2";
    let v = t
        .ok(
            &who,
            "PATCH",
            &url,
            json!({ "branch": "fix/other", "worktree": "/tmp/wt-2", "pr": pr }),
        )
        .await;
    assert_eq!(v["git"]["branch"], "fix/other");
    assert_eq!(v["git"]["worktree"], "/tmp/wt-2");
    assert_eq!(v["git"]["pr"]["url"], pr);
    // The PR is attached too, so the GitHub sync follows it.
    let attached: Vec<&str> = v["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["url"].as_str())
        .collect();
    assert!(attached.contains(&pr), "{attached:?}");

    // Empty strings clear the fields; the worktree takes its host with it.
    let v = t
        .ok(
            &who,
            "PATCH",
            &url,
            json!({ "branch": "", "worktree": "", "pr": "" }),
        )
        .await;
    assert_eq!(v["git"]["branch"], Value::Null);
    assert_eq!(v["git"]["worktree"], Value::Null);
    assert_eq!(v["git"]["host"], Value::Null);
    // Clearing the PR removes its attachment (LLM-856), so the PR attached
    // before it shows again.
    assert_eq!(v["git"]["pr"]["url"], "https://github.com/o/r/pull/1");

    assert_eq!(
        t.err(&who, "PATCH", &url, json!({ "pr": "not a url" }))
            .await,
        "validation"
    );
    t.stop().await;
}

/// LLM-812: setting a PR that is already attached updates the attachment in
/// place. That statement must run on Postgres too, not only on SQLite.
#[tokio::test]
async fn setting_an_attached_pr_works_on_both_backends() {
    let t = T::new().await;
    let k = t.issue("PR already attached", json!({})).await;
    let url = format!("/v1/issues/{k}");
    let pr = "https://github.com/o/r/pull/7";
    t.ok(
        &owner(),
        "POST",
        &format!("{url}/attachments"),
        json!({ "url": pr }),
    )
    .await;

    let v = t.ok(&owner(), "PATCH", &url, json!({ "pr": pr })).await;
    assert_eq!(v["git"]["pr"]["url"], pr);
    // The same PR again is no change, and still no error.
    let v = t.ok(&owner(), "PATCH", &url, json!({ "pr": pr })).await;
    assert_eq!(v["git"]["pr"]["url"], pr);
    let attached = v["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["url"] == pr)
        .count();
    assert_eq!(attached, 1);
    t.stop().await;
}

/// LLM-590: an agent records a preview build of the branch. It goes stale
/// once an agent session sends a newer `HEAD`, and it can be cleared.
#[tokio::test]
async fn preview_build_records_and_goes_stale() {
    let t = T::new().await;
    let k = t.issue("Preview me", json!({})).await;
    let url = format!("/v1/issues/{k}");
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v.get("preview_build"), None);

    // The agent's session sends `HEAD` abc1234, the commit it built.
    let commit = format!("abc1234{}", "0".repeat(33));
    let who = agent("p1");
    let v = t
        .ok(
            &who,
            "PATCH",
            &url,
            json!({ "preview_build": { "path": "/w/target/preview/app", "commit": commit } }),
        )
        .await;
    let b = &v["preview_build"];
    assert_eq!(b["path"], "/w/target/preview/app");
    assert_eq!(b["commit"], commit.as_str());
    assert_eq!(b["host"], "test-host");
    assert_eq!(b["stale"], false);
    assert!(b["built_at"].is_string());

    // A newer commit on the branch makes the build stale.
    let mut later = agent("p1");
    later.0.head = Some("def5678".into());
    let v = t
        .ok(&later, "PATCH", &url, json!({ "priority": "high" }))
        .await;
    assert_eq!(v["preview_build"]["stale"], true);

    // A session on another branch says nothing about this build. The
    // script records the branch with the build.
    let v = t
        .ok(
            &who,
            "PATCH",
            &url,
            json!({
                "branch": "p1-branch",
                "preview_build": { "path": "/w/target/preview/app", "commit": commit },
            }),
        )
        .await;
    assert_eq!(v["preview_build"]["stale"], false);
    let mut elsewhere = agent("p2");
    elsewhere.0.branch = Some("main".into());
    elsewhere.0.head = Some("fff9999".into());
    let v = t
        .ok(&elsewhere, "PATCH", &url, json!({ "priority": "low" }))
        .await;
    assert_eq!(v["preview_build"]["stale"], false, "another branch");

    // The owner records a build of a newer commit. The agent sessions are
    // older than the build, so they do not make it stale.
    let newer = format!("bbb2222{}", "0".repeat(33));
    let v = t
        .ok(
            &owner(),
            "PATCH",
            &url,
            json!({ "preview_build": { "path": "/w/app", "commit": newer } }),
        )
        .await;
    assert_eq!(v["preview_build"]["stale"], false, "older sessions");

    // Only a full hash and a path are accepted.
    for bad in [
        json!({ "path": "/p", "commit": "abc1234" }),
        json!({ "path": " ", "commit": commit }),
    ] {
        assert_eq!(
            t.err(&who, "PATCH", &url, json!({ "preview_build": bad }))
                .await,
            "validation"
        );
    }

    let v = t
        .ok(&who, "PATCH", &url, json!({ "preview_build": "" }))
        .await;
    assert_eq!(v.get("preview_build"), None);
    let log = t.ok(&owner(), "GET", "/v1/activity", Value::Null).await;
    let fields: Vec<&str> = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["field"].as_str())
        .filter(|f| *f == "preview_build")
        .collect();
    // Three recorded builds and one clear.
    assert_eq!(fields.len(), 4, "{log}");
    t.stop().await;
}

/// LLM-108: `claimed` and `analyzing` narrow a query to the tasks an agent
/// is on, the same set the app calls Locked and Analyzing.
#[tokio::test]
async fn query_filters_by_llm_status() {
    let t = T::new().await;
    let locked = t.issue("Locked", json!({})).await;
    let reading = t.issue("Reading", json!({})).await;
    let expired = t.issue("Expired", json!({})).await;
    let by_owner = t.issue("Held by the owner", json!({})).await;
    let released = t.issue("Released", json!({})).await;
    t.issue("Nobody on it", json!({})).await;
    let path = |k: &str, p: &str| format!("/v1/issues/{k}{p}");
    let a = agent("worker");
    t.ok(&a, "POST", &path(&locked, "/claim"), json!({})).await;
    t.ok(&a, "POST", &path(&released, "/claim"), json!({}))
        .await;
    t.ok(&a, "POST", &path(&released, "/release"), json!({}))
        .await;
    t.ok(&owner(), "POST", &path(&by_owner, "/claim"), json!({}))
        .await;
    let reader = agent("reader");
    t.ok(&reader, "POST", &path(&reading, "/analyze"), json!({}))
        .await;
    let old = agent("old-reader");
    t.ok(&old, "POST", &path(&expired, "/analyze"), json!({}))
        .await;
    let expired_id = t.ok(&owner(), "GET", &path(&expired, ""), json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let pool = t.running.as_ref().unwrap().state.pool();
    llmtodo_server::store::backend::query(
        "UPDATE analyzing SET seen_at = '2020-01-01T00:00:00.000000Z' WHERE issue_id = ?",
    )
    .bind(expired_id)
    .execute(&pool)
    .await
    .unwrap();

    let keys = |q: Value| {
        let t = &t;
        async move {
            let page = t.ok(&owner(), "POST", "/v1/issues/query", q).await;
            let mut keys: Vec<String> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["key"].as_str().unwrap().to_string())
                .collect();
            keys.sort();
            keys
        }
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    assert_eq!(keys(json!({ "claimed": true })).await, vec![locked.clone()]);
    assert_eq!(
        keys(json!({ "analyzing": true })).await,
        vec![reading.clone()]
    );
    // Both flags keep a task with either one.
    assert_eq!(
        keys(json!({ "claimed": true, "analyzing": true })).await,
        sorted(vec![locked, reading])
    );
    assert_eq!(keys(json!({})).await.len(), 6);
}

#[tokio::test]
async fn analyzing_marks_never_block_and_expire() {
    let t = T::new().await;
    let key = t.issue("Fill me in", json!({})).await;
    let path = |p: &str| format!("/v1/issues/{key}{p}");
    let (a, b) = (agent("reader"), agent("worker"));

    let v = t.ok(&a, "POST", &path("/analyze"), json!({})).await;
    assert_eq!(v["changed"], true);
    assert_eq!(v["issue"]["analyzing"]["session_id"], "reader");
    assert!(v["issue"]["claim"].is_null());
    // A repeat keeps the mark and changes nothing.
    let again = t.ok(&a, "POST", &path("/analyze"), json!({})).await;
    assert_eq!(again["changed"], false);
    assert_eq!(
        again["issue"]["analyzing"]["started_at"],
        v["issue"]["analyzing"]["started_at"]
    );

    // Another session writes freely while the mark is on.
    t.ok(&b, "PATCH", &path(""), json!({ "title": "Filled in" }))
        .await;
    let view = t.ok(&owner(), "GET", &path(""), json!({})).await;
    assert_eq!(view["analyzing"]["session_id"], "reader");

    // `done` from another session leaves the mark.
    let v = t
        .ok(&b, "POST", &path("/analyze"), json!({ "done": true }))
        .await;
    assert_eq!(v["changed"], false);
    assert_eq!(v["issue"]["analyzing"]["session_id"], "reader");
    let v = t
        .ok(&a, "POST", &path("/analyze"), json!({ "done": true }))
        .await;
    assert_eq!(v["changed"], true);
    assert!(v["issue"]["analyzing"].is_null());

    // A claim ends the mark: Locked replaces Analyzing.
    t.ok(&a, "POST", &path("/analyze"), json!({})).await;
    let v = t.ok(&b, "POST", &path("/claim"), json!({})).await;
    assert!(v["issue"]["analyzing"].is_null());
    assert_eq!(v["issue"]["claim"]["session_id"], "worker");
    // Analyzing a claimed issue works, with a warning.
    let v = t.ok(&a, "POST", &path("/analyze"), json!({})).await;
    assert_eq!(v["issue"]["analyzing"]["session_id"], "reader");
    assert!(v["warnings"][0].as_str().unwrap().contains("claimed"));
    let h = t.ok(&owner(), "GET", &path("/history"), json!({})).await;
    assert!(h.to_string().contains("analyzing"), "{h}");

    // A mark without a write for 15 minutes expires. A later write by the
    // same session does not bring it back.
    let pool = t.running.as_ref().unwrap().state.pool();
    llmtodo_server::store::backend::query(
        "UPDATE analyzing SET seen_at = '2020-01-01T00:00:00.000000Z'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let view = t.ok(&owner(), "GET", &path(""), json!({})).await;
    assert!(view["analyzing"].is_null(), "{view}");
    t.ok(&a, "PATCH", &path(""), json!({ "title": "Again" }))
        .await;
    let view = t.ok(&owner(), "GET", &path(""), json!({})).await;
    assert!(view["analyzing"].is_null(), "{view}");

    // Finishing the issue ends a live mark.
    t.ok(&a, "POST", &path("/analyze"), json!({})).await;
    let v = t
        .ok(&b, "PATCH", &path(""), json!({ "status": "Done" }))
        .await;
    assert!(v["analyzing"].is_null(), "{v}");
    t.stop().await;
}

// ---------------------------------------------------------------- questions

const ONE_OPEN: &str =
    "Intro.\n\n+++ Owner questions\n### Q1. Name?\nShort, please.\n\n**Answer:**\n+++\n";
const ONE_ANSWERED: &str =
    "Intro.\n\n+++ Owner questions\n### Q1. Name?\nShort, please.\n\n**Answer:** lt\n+++\n";

async fn answer_as(t: &T, who: &Who, k: &str, q: &str, text: &str) -> Value {
    t.ok(
        who,
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "patches": [{ "op": "answer_question", "id": q, "answer": text }] }),
    )
    .await
}

fn ids_of(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| {
            format!(
                "{} {}",
                q["key"].as_str().unwrap(),
                q["id"].as_str().unwrap()
            )
        })
        .collect()
}

/// Every write that changes a description keeps the count and the list in
/// step with the Markdown.
#[tokio::test]
async fn questions_table_follows_every_description_write() {
    let t = T::new().await;
    let o = owner();
    let k = t.issue("Decide", json!({ "description": ONE_OPEN })).await;
    let count = |v: &Value| v["open_questions"].as_u64().unwrap();
    let path = format!("/v1/issues/{k}");

    let v = t.ok(&o, "GET", &path, json!(null)).await;
    assert_eq!(count(&v), 1, "a new issue counts its questions");
    assert_eq!(
        ids_of(&t.ok(&o, "GET", "/v1/questions", json!(null)).await),
        [format!("{k} Q1")]
    );

    let q = t
        .ok(&o, "POST", "/v1/issues/query", json!({ "open": true }))
        .await;
    assert_eq!(count(&q["items"][0]), 1, "lists carry the count: {q}");

    let v = answer_as(&t, &o, &k, "Q1", "lt").await;
    assert_eq!(count(&v), 0);
    assert!(
        ids_of(&t.ok(&o, "GET", "/v1/questions", json!(null)).await).is_empty(),
        "an answered question leaves the open list"
    );
    let all = t.ok(&o, "GET", "/v1/questions?all=true", json!(null)).await;
    assert_eq!(all["items"][0]["answer"], "lt");
    assert_eq!(all["items"][0]["text"], "Name?");
    assert_eq!(all["items"][0]["context"], "Short, please.");

    // Restoring the first revision opens the question again.
    let v = t
        .ok(
            &o,
            "POST",
            &format!("{path}/restore"),
            json!({ "revision": 1 }),
        )
        .await;
    assert_eq!(count(&v), 1);

    // A full replace can drop the section.
    let v = t
        .ok(
            &o,
            "PATCH",
            &path,
            json!({ "body": "No section.", "force": true }),
        )
        .await;
    assert_eq!(count(&v), 0);
    let all = t.ok(&o, "GET", "/v1/questions?all=true", json!(null)).await;
    assert!(ids_of(&all).is_empty(), "{all}");
    t.stop().await;
}

#[tokio::test]
async fn question_list_filters_and_pages() {
    let t = T::new().await;
    let o = owner();
    t.ok(&o, "POST", "/v1/projects", json!({ "name": "Proj" }))
        .await;
    let two = ONE_OPEN.replace(
        "**Answer:**\n+++",
        "**Answer:**\n\n### Q2. Colour?\n\n- a) Red\n- b) Blue\n\n**Answer:**\n+++",
    );
    let a = t
        .issue("A", json!({ "description": two, "project": "proj" }))
        .await;
    let b = t.issue("B", json!({ "description": ONE_OPEN })).await;
    let closed = t
        .issue("C", json!({ "description": ONE_OPEN, "status": "Done" }))
        .await;
    let trashed = t.issue("D", json!({ "description": ONE_OPEN })).await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{trashed}"), json!(null))
        .await;

    let page = t.ok(&o, "GET", "/v1/questions", json!(null)).await;
    assert_eq!(
        ids_of(&page),
        [format!("{a} Q1"), format!("{a} Q2"), format!("{b} Q1")],
        "closed and trashed issues stay out of the list"
    );
    assert_eq!(page["items"][1]["options"][1]["text"], "Blue");

    let page = t
        .ok(&o, "GET", "/v1/questions?project=proj", json!(null))
        .await;
    assert_eq!(ids_of(&page).len(), 2);

    // One issue is listed whatever its status.
    let page = t
        .ok(
            &o,
            "GET",
            &format!("/v1/questions?issue={closed}"),
            json!(null),
        )
        .await;
    assert_eq!(ids_of(&page), [format!("{closed} Q1")]);

    // Pages cover every row once.
    let mut seen = Vec::new();
    let mut path = "/v1/questions?limit=1".to_string();
    loop {
        let page = t.ok(&o, "GET", &path, json!(null)).await;
        seen.extend(ids_of(&page));
        match page["next_cursor"].as_str() {
            Some(c) => path = format!("/v1/questions?limit=1&cursor={}", c.replace('|', "%7C")),
            None => break,
        }
    }
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(
        t.err(&o, "GET", "/v1/questions?cursor=nope", json!(null))
            .await,
        "bad_request"
    );
    assert_eq!(
        t.err(&o, "GET", "/v1/questions?issue=ABC-999", json!(null))
            .await,
        "not_found"
    );
    t.stop().await;
}

/// Undo reads the table, so it still works after the revisions are gone.
#[tokio::test]
async fn undo_answer_needs_no_revisions() {
    let t = T::new().await;
    let k = asked(&t).await;
    answer_q1(&t, &k).await;
    let pool = t.running.as_ref().unwrap().state.pool();
    llmtodo_server::store::backend::query("DELETE FROM revisions WHERE entity_type = 'issue'")
        .execute(&pool)
        .await
        .unwrap();
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let v = t.ok(&owner(), "POST", &path, json!({})).await;
    assert_eq!(v["waiting_on"], "owner");
    assert_eq!(v["open_questions"], 1);
    t.stop().await;
}

/// An answer present from the first revision has no recorded author.
#[tokio::test]
async fn undo_refuses_an_answer_written_at_creation() {
    let t = T::new().await;
    let k = t
        .issue("Decide", json!({ "description": ONE_ANSWERED }))
        .await;
    let path = format!("/v1/issues/{k}/questions/Q1/undo-answer");
    let (code, body) = t.call(&owner(), "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "no_answer_record");
    t.stop().await;
}

type Row = (String, String, i64, String);

async fn issue_rows(pool: &llmtodo_server::store::backend::Pool) -> Vec<Row> {
    llmtodo_server::store::backend::query_as(
        "SELECT id, description, description_version, updated_at FROM issues ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count(pool: &llmtodo_server::store::backend::Pool, sql: &'static str) -> i64 {
    llmtodo_server::store::backend::query_scalar(sql)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Turns a current database back into one from before the questions table,
/// so the next open runs the migration and the backfill as an upgrade does.
async fn downgrade(pool: &llmtodo_server::store::backend::Pool) {
    for sql in [
        "DROP TABLE questions",
        "DELETE FROM _sqlx_migrations WHERE version = 9",
    ] {
        llmtodo_server::store::backend::query(sql)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn author_of(
    pool: &llmtodo_server::store::backend::Pool,
    key: &str,
    number: i64,
) -> (Option<i64>, Option<String>) {
    llmtodo_server::store::backend::query_as(
        "SELECT q.answered_version, CASE WHEN a.is_owner THEN 'owner' ELSE a.name END FROM questions q
         JOIN issues i ON i.id = q.issue_id
         LEFT JOIN actors a ON a.id = q.answered_by
         WHERE i.key = ? AND q.number = ? ORDER BY q.position LIMIT 1",
    )
    .bind(key)
    .bind(number)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The upgrade fills the table from existing descriptions, finds who wrote
/// each answer in the revisions, and changes nothing else.
#[tokio::test]
async fn backfill_rebuilds_the_table_and_keeps_answer_authors() {
    // SQLite only: it rolls back a SQLite migration.
    if llmtodo_server::testing_postgres() {
        return;
    }
    let mut t = T::new().await;
    let o = owner();
    let a1 = agent("s1");
    let a2 = agent("s2");

    // The owner answers Q1. Q2 stays open.
    let mixed = asked(&t).await;
    t.ok(
        &a1,
        "PATCH",
        &format!("/v1/issues/{mixed}"),
        json!({ "patches": [{ "op": "ask_question", "question": "Name?" }] }),
    )
    .await;
    answer_as(&t, &o, &mixed, "Q1", "b").await;
    // A later agent write to another section must not take over the answer.
    t.ok(
        &a2,
        "PATCH",
        &format!("/v1/issues/{mixed}"),
        json!({ "patches": [{ "op": "upsert_collapsible", "section": "Agent notes", "body": "notes" }] }),
    )
    .await;

    // An agent answered this one, and undo must stay theirs.
    let by_agent = t
        .issue("By agent", json!({ "description": ONE_OPEN }))
        .await;
    answer_as(&t, &a1, &by_agent, "Q1", "lt").await;

    // Answered, taken back, then answered by someone else: the newest wins.
    let again = t.issue("Again", json!({ "description": ONE_OPEN })).await;
    answer_as(&t, &a1, &again, "Q1", "one").await;
    t.ok(
        &a1,
        "POST",
        &format!("/v1/issues/{again}/questions/Q1/undo-answer"),
        json!({}),
    )
    .await;
    answer_as(&t, &o, &again, "Q1", "two").await;

    // The answer is in the first revision, so no revision shows its author.
    let at_birth = t
        .issue("Birth", json!({ "description": ONE_ANSWERED }))
        .await;

    // The older revisions are gone, so the answer has no record.
    let trimmed = t.issue("Trimmed", json!({ "description": ONE_OPEN })).await;
    answer_as(&t, &o, &trimmed, "Q1", "lt").await;

    // Closed and trashed issues are filled too.
    let closed = t
        .issue(
            "Closed",
            json!({ "description": ONE_OPEN, "status": "Done" }),
        )
        .await;
    let trashed = t.issue("Trashed", json!({ "description": ONE_OPEN })).await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{trashed}"), json!(null))
        .await;

    // Hand-edited text: a repeated number, a section in another case, two
    // sections, and no section.
    let dup = "+++ Owner questions\n### Q1. First?\n\n**Answer:**\n\n### Q1. Again?\n\n**Answer:** x\n+++\n";
    let dup = t.issue("Dup", json!({ "description": dup })).await;
    let lower = "+++ owner QUESTIONS\n### Q7: Odd case?\n\n**Answer:**\n+++\n";
    let lower = t.issue("Lower", json!({ "description": lower })).await;
    let two = format!("{ONE_OPEN}\n{ONE_OPEN}");
    let two = t.issue("Two sections", json!({ "description": two })).await;
    let plain = t
        .issue(
            "Plain",
            json!({ "description": "Owner questions are fun." }),
        )
        .await;

    let running = t.running.take().unwrap();
    let pool = running.state.pool();
    llmtodo_server::store::backend::query(
        "DELETE FROM revisions WHERE entity_type = 'issue' AND version = 1
         AND entity_id = (SELECT id FROM issues WHERE key = ?)",
    )
    .bind(&trimmed)
    .execute(&pool)
    .await
    .unwrap();
    // A description with no matching revision must still be read.
    llmtodo_server::store::backend::query(
        "DELETE FROM revisions WHERE entity_id = (SELECT id FROM issues WHERE key = ?)",
    )
    .bind(&lower)
    .execute(&pool)
    .await
    .unwrap();
    let live: Vec<(String, i64, String, Option<String>)> = llmtodo_server::store::backend::query_as(
        "SELECT i.key, q.number, q.text, q.answer FROM questions q JOIN issues i ON i.id = q.issue_id
         ORDER BY i.key, q.position",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    downgrade(&pool).await;
    let before = issue_rows(&pool).await;
    let revisions = count(&pool, "SELECT count(*) FROM revisions").await;
    let activity = count(&pool, "SELECT count(*) FROM activity").await;
    let sessions = count(&pool, "SELECT count(*) FROM work_sessions").await;
    running.stop().await.unwrap();

    let dir = t._dir.path().to_path_buf();
    let pool = llmtodo_server::db::open(&dir).await.unwrap();

    assert_eq!(
        issue_rows(&pool).await,
        before,
        "the backfill changed an issue"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM revisions").await,
        revisions
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM activity").await,
        activity
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM work_sessions").await,
        sessions
    );
    let pending: i64 = llmtodo_server::store::backend::query_scalar(
        "SELECT count(*) FROM settings WHERE key = 'questions_backfill'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);

    // The backfill agrees with what the live writes stored.
    let filled: Vec<(String, i64, String, Option<String>)> = llmtodo_server::store::backend::query_as(
        "SELECT i.key, q.number, q.text, q.answer FROM questions q JOIN issues i ON i.id = q.issue_id
         ORDER BY i.key, q.position",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(filled, live);
    assert!(filled.iter().any(|(k, ..)| k == &closed));
    assert!(filled.iter().any(|(k, ..)| k == &trashed));
    assert!(filled.iter().any(|(k, n, ..)| k == &lower && *n == 7));
    assert_eq!(filled.iter().filter(|(k, ..)| k == &dup).count(), 2);
    assert!(!filled.iter().any(|(k, ..)| k == &two || k == &plain));

    let (version, name) = author_of(&pool, &mixed, 1).await;
    assert_eq!(version, Some(4), "the answer is the fourth revision");
    assert_eq!(name.as_deref(), Some("owner"));
    assert_eq!(author_of(&pool, &mixed, 2).await, (None, None));
    let (version, name) = author_of(&pool, &by_agent, 1).await;
    assert_eq!(version, Some(2));
    assert!(name.unwrap().starts_with("claude-code"));
    let (version, name) = author_of(&pool, &again, 1).await;
    assert_eq!(version, Some(4));
    assert_eq!(name.as_deref(), Some("owner"));
    assert_eq!(author_of(&pool, &at_birth, 1).await, (None, None));
    assert_eq!(author_of(&pool, &trimmed, 1).await, (None, None));
    pool.close().await;

    // A second start has nothing to do, and undo works on the filled rows.
    let running = llmtodo_server::start(llmtodo_server::Config {
        data_dir: dir.clone(),
        port: 0,
        host: None,
        github_poll: false,
        offline_copy: false,
        database: llmtodo_server::test_database(&dir).await,
    })
    .await
    .unwrap();
    t.url = running.url();
    t.running = Some(running);

    let path = format!("/v1/issues/{by_agent}/questions/Q1/undo-answer");
    let (code, body) = t.call(&o, "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "not_the_answerer");
    let v = t.ok(&a1, "POST", &path, json!({})).await;
    assert_eq!(v["open_questions"], 1);

    let path = format!("/v1/issues/{trimmed}/questions/Q1/undo-answer");
    let (code, body) = t.call(&o, "POST", &path, json!({})).await;
    assert_eq!(code, 409);
    assert_eq!(body["error"]["details"]["reason"], "no_answer_record");

    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{mixed}"), json!(null))
        .await;
    assert_eq!(v["open_questions"], 1);
    t.stop().await;
}

const NO_ESTIMATES: fn() -> Value =
    || json!({ "estimate_minutes": null, "estimate_cost_usd": null });

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_needs_both_estimates() {
    let t = T::new().await;
    let k = t.issue("No estimates", NO_ESTIMATES()).await;
    let url = format!("/v1/issues/{k}");
    let claim = format!("{url}/claim");
    let who = agent("gate");

    let (status, v) = t.call(&who, "POST", &claim, json!({})).await;
    assert_eq!(status, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "estimate_missing");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("--estimate-minutes"), "{message}");
    assert!(message.contains("--estimate-cost"), "{message}");
    assert!(message.contains(&k), "{message}");

    // One estimate is not enough, and the error names the other one.
    t.ok(&who, "PATCH", &url, json!({ "estimate_minutes": 45 }))
        .await;
    let (_, v) = t.call(&who, "POST", &claim, json!({})).await;
    assert_eq!(
        v["error"]["details"]["missing"],
        json!(["estimate_cost_usd"])
    );
    assert!(t.ok(&owner(), "GET", &url, Value::Null).await["claim"].is_null());

    t.ok(&who, "PATCH", &url, json!({ "estimate_cost_usd": 2.25 }))
        .await;
    let v = t.ok(&who, "POST", &claim, json!({})).await;
    assert_eq!(v["changed"], true);
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["estimate_minutes"], 45);
    assert_eq!(v["estimate_cost_usd"], 2.25);
    t.stop().await;
}

/// Tasks claimed before the gate existed have no estimates. Their holder
/// can claim again, and another session can still take them over.
#[tokio::test(flavor = "multi_thread")]
async fn the_estimate_gate_leaves_claimed_tasks_alone() {
    let t = T::new().await;
    let k = t.issue("Old claim", json!({})).await;
    let claim = format!("/v1/issues/{k}/claim");
    t.ok(&agent("first"), "POST", &claim, json!({})).await;
    llmtodo_server::store::backend::query(
        "UPDATE issues SET estimate_minutes = NULL, estimate_cost_usd = NULL",
    )
    .execute(&t.running.as_ref().unwrap().state.pool())
    .await
    .unwrap();

    let again = t.ok(&agent("first"), "POST", &claim, json!({})).await;
    assert_eq!(again["changed"], false);
    assert_eq!(
        t.err(&agent("second"), "POST", &claim, json!({})).await,
        "claim_held",
        "a claim held by another session stays exit code 4"
    );
    t.ok(&agent("second"), "POST", &claim, json!({ "steal": true }))
        .await;
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_set_estimate_changes_only_with_a_reason() {
    let t = T::new().await;
    let k = t.issue("Frozen", NO_ESTIMATES()).await;
    let url = format!("/v1/issues/{k}");
    let who = agent("frozen");

    // Filling in an empty estimate needs no reason.
    t.ok(
        &who,
        "PATCH",
        &url,
        json!({ "estimate_minutes": 60, "estimate_cost_usd": 3.0 }),
    )
    .await;
    // The same value is not a change.
    t.ok(&who, "PATCH", &url, json!({ "estimate_minutes": 60 }))
        .await;

    for change in [
        json!({ "estimate_minutes": 90 }),
        json!({ "estimate_cost_usd": 4.0 }),
    ] {
        let (status, v) = t.call(&who, "PATCH", &url, change).await;
        assert_eq!(status, 422, "{v}");
        assert_eq!(v["error"]["details"]["reason"], "estimate_frozen");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--estimate-reason")
        );
    }
    let blank = json!({ "estimate_minutes": 90, "estimate_reason": "  " });
    assert_eq!(t.call(&who, "PATCH", &url, blank).await.0, 422);
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["estimate_minutes"], 60);
    assert_eq!(v["estimate_cost_usd"], 3.0);

    t.ok(
        &who,
        "PATCH",
        &url,
        json!({ "estimate_minutes": 90, "estimate_reason": "The spec added CSV export." }),
    )
    .await;
    let history = t
        .ok(&owner(), "GET", &format!("{url}/history"), Value::Null)
        .await;
    let events = history["activity"].as_array().unwrap();
    let field = |name: &str| events.iter().rfind(|e| e["field"] == name).unwrap().clone();
    let minutes = field("estimate_minutes");
    assert_eq!((&minutes["old"], &minutes["new"]), (&json!(60), &json!(90)));
    assert_eq!(
        field("estimate_reason")["new"],
        "The spec added CSV export."
    );

    // Bad values and a reason with no estimate are refused.
    for bad in [
        json!({ "estimate_minutes": 0 }),
        json!({ "estimate_cost_usd": -1.0 }),
        json!({ "estimate_reason": "why" }),
    ] {
        assert_eq!(t.call(&who, "PATCH", &url, bad).await.0, 422);
    }
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn active_time_adds_up_across_sessions() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let idle = t.issue("No work", json!({})).await;
    let with = |session: &str, seconds: u64| {
        let mut w = agent(session);
        w.0.transcript_path = Some(format!("/tmp/transcript-{session}.jsonl"));
        w.0.active_seconds = Some(seconds);
        w
    };
    let patch = json!({ "priority": "low" });
    let url = |k: &str| format!("/v1/issues/{k}");

    // Two sessions work on A. A later write adds only the new part.
    t.ok(&with("s1", 100), "PATCH", &url(&a), patch.clone())
        .await;
    t.ok(
        &with("s2", 40),
        "PATCH",
        &url(&a),
        json!({ "priority": "medium" }),
    )
    .await;
    t.ok(
        &with("s1", 130),
        "PATCH",
        &url(&a),
        json!({ "priority": "high" }),
    )
    .await;
    // The same session moves to B, which gets only what is new.
    t.ok(&with("s1", 150), "PATCH", &url(&b), patch.clone())
        .await;

    let v = t.ok(&owner(), "GET", &url(&a), Value::Null).await;
    assert_eq!(v["active_seconds"], 170);
    let by_session = |id: &str| {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == id)
            .unwrap()["active_seconds"]
            .clone()
    };
    assert_eq!(by_session("s1"), 130);
    assert_eq!(by_session("s2"), 40);

    let list = t.ok(&owner(), "POST", "/v1/issues/query", json!({})).await;
    let in_list = |k: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == k)
            .unwrap()
            .clone()
    };
    assert_eq!(in_list(&a)["active_seconds"], 170);
    assert_eq!(in_list(&b)["active_seconds"], 20);
    assert!(
        in_list(&idle).get("active_seconds").is_none(),
        "no time data leaves the field out"
    );

    let usage = t.ok(&owner(), "GET", "/v1/usage", Value::Null).await;
    assert_eq!(usage["total_active_seconds"], 190);
    t.stop().await;
}

/// A session that reported tokens before time tracking existed gets no
/// time for that past work. Only what comes after counts.
#[tokio::test(flavor = "multi_thread")]
async fn time_tracking_invents_nothing_for_past_work() {
    let t = T::new().await;
    let k = t.issue("Older", json!({})).await;
    let url = format!("/v1/issues/{k}");
    let mut w = agent("old");
    w.0.transcript_path = Some("/tmp/transcript-old.jsonl".into());
    w.0.usage = Some(
        [(
            "claude-opus-5-5".to_string(),
            TokenUsage {
                requests: 1,
                input: 10,
                output: 10,
                cache_write_5m: 0,
                cache_write_1h: 0,
                cache_read: 0,
            },
        )]
        .into(),
    );
    t.ok(&w, "PATCH", &url, json!({ "priority": "low" })).await;

    w.0.active_seconds = Some(5_000);
    t.ok(&w, "PATCH", &url, json!({ "priority": "high" })).await;
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert!(v.get("active_seconds").is_none(), "{v}");

    w.0.active_seconds = Some(5_060);
    t.ok(&w, "PATCH", &url, json!({ "priority": "low" })).await;
    let v = t.ok(&owner(), "GET", &url, Value::Null).await;
    assert_eq!(v["active_seconds"], 60);
    t.stop().await;
}

const MAIN: &str = "/tmp/llm921/S.jsonl";
const SUB_A: &str = "/tmp/llm921/S/subagents/agent-a.jsonl";
const SUB_B: &str = "/tmp/llm921/S/subagents/agent-b.jsonl";
const SUB_C: &str = "/tmp/llm921/S/subagents/agent-c.jsonl";

/// Cumulative totals of one transcript file: `requests` requests of 100
/// input tokens each, and `seconds` of active time.
fn file(path: &str, requests: u64, seconds: u64) -> TranscriptFileTotals {
    TranscriptFileTotals {
        path: path.into(),
        usage: [(
            "claude-opus-5-5".to_string(),
            TokenUsage {
                requests,
                input: 100 * requests,
                ..TokenUsage::default()
            },
        )]
        .into(),
        active_seconds: seconds,
    }
}

/// A caller in transcript `S` that reports each file on its own (LLM-921).
/// `own` is its own subagent file; None is the main agent. The whole
/// transcript's totals go along as an older server reads them: the sum of
/// the usage, and `whole_seconds` of time on one timeline.
fn per_file(
    session: &str,
    own: Option<&str>,
    files: &[TranscriptFileTotals],
    whole_seconds: u64,
) -> Who {
    let mut w = agent(session);
    w.0.transcript_path = Some(MAIN.into());
    let mut whole = TokenUsage::default();
    for f in files {
        whole.add(&f.usage["claude-opus-5-5"]);
    }
    w.0.usage = Some([("claude-opus-5-5".to_string(), whole)].into());
    w.0.active_seconds = Some(whole_seconds);
    w.0.transcript_files = Some(TranscriptFiles {
        main: MAIN.into(),
        own: own.map(str::to_string),
        files: files.to_vec(),
        complete: true,
    });
    w
}

/// The active seconds and the requests of one issue.
async fn time_and_requests(t: &T, key: &str) -> (u64, u64) {
    let v = t
        .ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
        .await;
    (
        v["active_seconds"].as_u64().unwrap_or(0),
        v["usage"]["requests"].as_u64().unwrap_or(0),
    )
}

/// LLM-921: two subagents share their parent's transcript and work in
/// parallel on two tickets. Each ticket gets its own subagent's time and
/// tokens, whatever the order of the writes. The parent keeps its own
/// transcript and a subagent file that no session reports as its own.
#[tokio::test(flavor = "multi_thread")]
async fn parallel_subagents_each_get_their_own_time_and_tokens() {
    let t = T::new().await;
    let a = t.issue("Subagent a's ticket", json!({})).await;
    let b = t.issue("Subagent b's ticket", json!({})).await;
    let p = t.issue("The parent's ticket", json!({})).await;
    let patch = |n: &str| json!({ "priority": if n == "1" { "low" } else { "high" } });
    let url = |k: &str| format!("/v1/issues/{k}");

    // Both subagents ran 10 minutes at once; a writes first.
    let all = |ra, rb| {
        vec![
            file(MAIN, 2, 60),
            file(SUB_A, ra, 60 * ra),
            file(SUB_B, rb, 60 * rb),
            file(SUB_C, 3, 120),
        ]
    };
    t.ok(
        &per_file("S-a", Some(SUB_A), &all(10, 10), 660),
        "PATCH",
        &url(&a),
        patch("1"),
    )
    .await;
    t.ok(
        &per_file("S-b", Some(SUB_B), &all(10, 10), 660),
        "PATCH",
        &url(&b),
        patch("1"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &a).await, (600, 10));
    assert_eq!(time_and_requests(&t, &b).await, (600, 10));

    // b goes on for a minute; a writes again and takes none of it.
    t.ok(
        &per_file("S-a", Some(SUB_A), &all(10, 11), 720),
        "PATCH",
        &url(&a),
        patch("2"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &a).await, (600, 10));
    t.ok(
        &per_file("S-b", Some(SUB_B), &all(10, 11), 720),
        "PATCH",
        &url(&b),
        patch("2"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &b).await, (660, 11));

    // The parent counts its own file and c's, which no session claims,
    // but not a's or b's.
    t.ok(
        &per_file("S", None, &all(10, 11), 720),
        "PATCH",
        &url(&p),
        patch("1"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &p).await, (60 + 120, 2 + 3));

    // c writes after the parent counted its file. It keeps only what is
    // new from then on, and from then on the parent no longer counts c.
    let c = t.issue("Subagent c's ticket", json!({})).await;
    let mut later = all(10, 11);
    later[3] = file(SUB_C, 4, 180);
    t.ok(
        &per_file("S-c", Some(SUB_C), &later, 780),
        "PATCH",
        &url(&c),
        patch("1"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &c).await, (60, 1));
    later[0] = file(MAIN, 3, 90);
    later[3] = file(SUB_C, 5, 240);
    t.ok(
        &per_file("S", None, &later, 840),
        "PATCH",
        &url(&p),
        patch("2"),
    )
    .await;
    assert_eq!(time_and_requests(&t, &p).await, (60 + 120 + 30, 2 + 3 + 1));

    // Nothing counts twice.
    let v = t.ok(&owner(), "GET", "/v1/usage", Value::Null).await;
    assert_eq!(v["total"]["requests"], 3 + 10 + 11 + 4, "{v}");
    assert_eq!(v["total_active_seconds"], 90 + 600 + 660 + 180, "{v}");
    t.stop().await;
}

/// LLM-921: a session with no subagents counts as before. Each write adds
/// what is new in its one transcript.
#[tokio::test(flavor = "multi_thread")]
async fn a_single_session_counts_per_file_as_before() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let url = |k: &str| format!("/v1/issues/{k}");
    t.ok(
        &per_file("S", None, &[file(MAIN, 3, 100)], 100),
        "PATCH",
        &url(&a),
        json!({ "priority": "low" }),
    )
    .await;
    t.ok(
        &per_file("S", None, &[file(MAIN, 5, 130)], 130),
        "PATCH",
        &url(&b),
        json!({ "priority": "low" }),
    )
    .await;
    t.ok(
        &per_file("S", None, &[file(MAIN, 6, 150)], 150),
        "PATCH",
        &url(&a),
        json!({ "priority": "high" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &a).await, (120, 4));
    assert_eq!(time_and_requests(&t, &b).await, (30, 2));
    t.stop().await;
}

/// LLM-921: a transcript with marks from before the upgrade, one for the
/// main file and its subagent files together. Its first report per file
/// counts what is new since those marks, once, and then each file counts
/// on its own. No past work moves, and nothing counts twice.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_write_after_the_upgrade_counts_nothing_twice() {
    let t = T::new().await;
    let old = t.issue("Before the upgrade", json!({})).await;
    let a = t.issue("Subagent a after", json!({})).await;
    let b = t.issue("Subagent b after", json!({})).await;
    let url = |k: &str| format!("/v1/issues/{k}");

    // An older client: one report for the whole transcript.
    let mut w = agent("S-a");
    w.0.transcript_path = Some(MAIN.into());
    w.0.usage = Some(
        [(
            "claude-opus-5-5".to_string(),
            TokenUsage {
                requests: 12,
                input: 1_200,
                ..TokenUsage::default()
            },
        )]
        .into(),
    );
    w.0.active_seconds = Some(500);
    t.ok(&w, "PATCH", &url(&old), json!({ "priority": "low" }))
        .await;
    assert_eq!(time_and_requests(&t, &old).await, (500, 12));

    // After the upgrade, subagent b writes first. What is new in the whole
    // transcript since the old mark goes to b, once, as before the upgrade.
    let files = |ra, rb| {
        vec![
            file(MAIN, 2, 60),
            file(SUB_A, ra, 60 * ra),
            file(SUB_B, rb, 60 * rb),
        ]
    };
    t.ok(
        &per_file("S-b", Some(SUB_B), &files(6, 6), 560),
        "PATCH",
        &url(&b),
        json!({ "priority": "low" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &b).await, (60, 2));
    // From then on each file counts on its own.
    t.ok(
        &per_file("S-a", Some(SUB_A), &files(8, 7), 680),
        "PATCH",
        &url(&a),
        json!({ "priority": "low" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &a).await, (120, 2));
    t.ok(
        &per_file("S-b", Some(SUB_B), &files(8, 7), 680),
        "PATCH",
        &url(&b),
        json!({ "priority": "high" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &b).await, (120, 3));
    // The ticket from before the upgrade keeps what it had.
    assert_eq!(time_and_requests(&t, &old).await, (500, 12));

    // Every request counts exactly once.
    let v = t.ok(&owner(), "GET", "/v1/usage", Value::Null).await;
    assert_eq!(v["total"]["requests"], 2 + 8 + 7, "{v}");
    t.stop().await;
}

/// LLM-921, code review: an older CLI reports the whole transcript.
/// After a newer CLI counted its files one by one, that report counts
/// nothing, and the next report per file counts the work once.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_cli_after_per_file_reports_counts_nothing_twice() {
    let t = T::new().await;
    let a = t.issue("Per file", json!({})).await;
    let old = t.issue("Older CLI", json!({})).await;
    let url = |k: &str| format!("/v1/issues/{k}");
    let older = |requests: u64, seconds: u64| {
        let mut w = agent("S");
        w.0.transcript_path = Some(MAIN.into());
        w.0.usage = Some(
            [(
                "claude-opus-5-5".to_string(),
                TokenUsage {
                    requests,
                    input: 100 * requests,
                    ..TokenUsage::default()
                },
            )]
            .into(),
        );
        w.0.active_seconds = Some(seconds);
        w
    };
    t.ok(
        &per_file("S", None, &[file(MAIN, 2, 60), file(SUB_A, 3, 180)], 180),
        "PATCH",
        &url(&a),
        json!({ "priority": "low" }),
    )
    .await;
    t.ok(
        &older(7, 300),
        "PATCH",
        &url(&old),
        json!({ "priority": "low" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &old).await, (0, 0));
    t.ok(
        &per_file("S", None, &[file(MAIN, 3, 90), file(SUB_A, 4, 240)], 240),
        "PATCH",
        &url(&a),
        json!({ "priority": "high" }),
    )
    .await;
    assert_eq!(time_and_requests(&t, &a).await, (330, 7));

    // A transcript whose only marks per file are a subagent's.
    let main2 = "/tmp/llm921/T.jsonl";
    let sub2 = "/tmp/llm921/T/subagents/agent-x.jsonl";
    let mut w = per_file("T-x", Some(sub2), &[file(sub2, 5, 300)], 300);
    w.0.transcript_path = Some(main2.into());
    w.0.transcript_files.as_mut().unwrap().main = main2.into();
    t.ok(&w, "PATCH", &url(&a), json!({ "priority": "low" }))
        .await;
    let mut o = older(6, 360);
    o.0.transcript_path = Some(main2.into());
    t.ok(&o, "PATCH", &url(&old), json!({ "priority": "high" }))
        .await;
    assert_eq!(time_and_requests(&t, &old).await, (0, 0));
    t.stop().await;
}

/// LLM-921, code review: the server tells the client what it did with the
/// files, so the client can leave unchanged files out of the next report.
/// A transcript with marks from before LLM-921 needs every file once.
#[tokio::test(flavor = "multi_thread")]
async fn the_usage_header_answers_each_report() {
    let t = T::new().await;
    let a = t.issue("A", json!({})).await;
    let url = format!("/v1/issues/{a}");
    let mut w = per_file("S", None, &[file(MAIN, 2, 60)], 60);
    assert_eq!(
        t.usage_answer(&w, &url, json!({ "priority": "low" }))
            .await
            .as_deref(),
        Some(USAGE_RECORDED)
    );
    // A write that touches no ticket records nothing.
    let (s, _) = t
        .call(&w, "POST", "/v1/labels", json!({ "name": "x" }))
        .await;
    assert!(s < 300);
    // A report that leaves out unchanged files, after marks per file.
    w.0.transcript_files.as_mut().unwrap().complete = false;
    assert_eq!(
        t.usage_answer(&w, &url, json!({ "priority": "high" }))
            .await
            .as_deref(),
        Some(USAGE_RECORDED)
    );

    // Old marks for the whole of another transcript, and a report that
    // leaves files out: the server counts it the old way and asks for all.
    let main2 = "/tmp/llm921/U.jsonl";
    let mut old = agent("U");
    old.0.transcript_path = Some(main2.into());
    old.0.active_seconds = Some(100);
    t.ok(&old, "PATCH", &url, json!({ "priority": "low" }))
        .await;
    let mut w = per_file("U", None, &[file(main2, 1, 160)], 160);
    w.0.transcript_path = Some(main2.into());
    let files = w.0.transcript_files.as_mut().unwrap();
    files.main = main2.into();
    files.complete = false;
    assert_eq!(
        t.usage_answer(&w, &url, json!({ "priority": "high" }))
            .await
            .as_deref(),
        Some(USAGE_SEND_ALL)
    );
    w.0.transcript_files.as_mut().unwrap().complete = true;
    assert_eq!(
        t.usage_answer(&w, &url, json!({ "priority": "low" }))
            .await
            .as_deref(),
        Some(USAGE_RECORDED)
    );
    // 60 from S, then 100 and 60 from U's whole marks; nothing twice.
    assert_eq!(time_and_requests(&t, &a).await.0, 60 + 100 + 60);
    // An older client gets no answer.
    assert_eq!(
        t.usage_answer(&old, &url, json!({ "priority": "high" }))
            .await,
        None
    );
    t.stop().await;
}

/// An issue from the API, as the shared filter reads it.
struct Subject(Issue);

impl FilterSubject for Subject {
    fn status_name(&self) -> &str {
        &self.0.status.name
    }
    fn status_type(&self) -> StatusType {
        self.0.status.kind
    }
    fn label_names(&self) -> impl Iterator<Item = &str> {
        self.0.labels.iter().map(String::as_str)
    }
    fn assignee(&self) -> Option<AssigneeRef<'_>> {
        self.0.assignee.as_ref().map(|a| AssigneeRef {
            name: &a.name,
            is_owner: a.is_owner,
        })
    }
    fn claimed(&self) -> bool {
        self.0.claim.as_ref().is_some_and(|c| !c.actor.is_owner)
    }
    fn analyzing(&self) -> bool {
        self.0.analyzing.is_some() && !self.claimed()
    }
}

/// LLM-128: the server's SQL and `IssueFilter::matches` in core keep the
/// same issues, so a saved view and the app's list agree.
#[tokio::test]
async fn sql_and_core_filters_keep_the_same_issues() {
    let t = T::new().await;
    for body in [
        json!({ "name": "Area", "is_group": true }),
        json!({ "name": "app", "group": "Area" }),
        json!({ "name": "bug" }),
    ] {
        t.ok(&owner(), "POST", "/v1/labels", body).await;
    }
    let a = agent("worker");
    let path = |k: &str, p: &str| format!("/v1/issues/{k}{p}");
    t.issue("Plain", json!({})).await;
    t.issue(
        "Owner bug in review",
        json!({ "status": "In Review", "labels": ["bug"], "assignee": "owner",
                "description": "+++ Review\n### Steps to reproduce\n1. Open it.\n\n### What to check\n- It works.\n+++\n" }),
    )
    .await;
    t.issue(
        "App work done",
        json!({ "status": "Done", "labels": ["Area/app"] }),
    )
    .await;
    let locked = t
        .issue("Claimed app bug", json!({ "labels": ["app", "bug"] }))
        .await;
    t.ok(&a, "POST", &path(&locked, "/claim"), json!({})).await;
    let reading = t.issue("Being read", json!({ "status": "Backlog" })).await;
    t.ok(
        &agent("reader"),
        "POST",
        &path(&reading, "/analyze"),
        json!({}),
    )
    .await;

    let page = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "limit": 1000 }),
        )
        .await;
    let all: Vec<Issue> = serde_json::from_value(page["items"].clone()).unwrap();
    assert_eq!(all.len(), 5);
    let filters = [
        json!({}),
        json!({ "statuses": ["in review", "done"] }),
        json!({ "status_types": ["started", "completed"] }),
        json!({ "statuses": ["Done"], "status_types": ["started"] }),
        json!({ "open": true }),
        json!({ "labels": ["app"] }),
        json!({ "labels": ["Area/app", "bug"] }),
        json!({ "assignee": "owner" }),
        json!({ "assignee": "none" }),
        json!({ "assignee": "OPUS" }),
        json!({ "claimed": true }),
        json!({ "analyzing": true }),
        json!({ "claimed": true, "analyzing": true, "open": true }),
    ];
    for f in filters {
        let filter: IssueFilter = serde_json::from_value(f.clone()).unwrap();
        let mut want: Vec<String> = all
            .iter()
            .filter(|i| filter.matches(&Subject((*i).clone())))
            .map(|i| i.key.to_string())
            .collect();
        want.sort();
        let page = t.ok(&owner(), "POST", "/v1/issues/query", f.clone()).await;
        let mut got: Vec<String> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_string())
            .collect();
        got.sort();
        assert_eq!(got, want, "filter {f}");
    }
    // A word that matches no actor is still an error on the server.
    let err = t
        .err(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ "assignee": "nobody" }),
        )
        .await;
    assert_eq!(err, "not_found");
    t.stop().await;
}

/// A saved view stored before the filter moved into its own type still
/// reads, because the fields stay at the top level of the query.
#[test]
fn an_old_saved_query_still_reads() {
    let q: IssueQuery = serde_json::from_value(json!({
        "projects": ["app"],
        "statuses": ["Todo"],
        "labels": ["bug"],
        "assignee": "owner",
        "claimed": true,
        "text": "crash"
    }))
    .unwrap();
    assert_eq!(q.filter.statuses, ["Todo"]);
    assert_eq!(q.filter.labels, ["bug"]);
    assert_eq!(q.filter.assignee.as_deref(), Some("owner"));
    assert!(q.filter.claimed);
    assert_eq!(q.text.as_deref(), Some("crash"));
    let back = serde_json::to_value(&q).unwrap();
    assert_eq!(back["statuses"], json!(["Todo"]));
}

/// LLM-180: the team and project lists load statuses, teams and repos in one
/// query each, and each item still matches its own view.
#[tokio::test]
async fn catalog_lists_match_each_view() {
    let t = T::new().await;
    let o = owner();
    t.ok(
        &o,
        "POST",
        "/v1/teams",
        json!({ "key": "BEE", "name": "Bee" }),
    )
    .await;
    t.ok(
        &o,
        "PATCH",
        "/v1/teams/BEE",
        json!({ "pr_open_status": "In Progress" }),
    )
    .await;
    for (name, teams) in [
        ("One", json!(["ABC"])),
        ("Two", json!(["BEE", "ABC"])),
        ("Three", json!([])),
    ] {
        t.ok(
            &o,
            "POST",
            "/v1/projects",
            json!({ "name": name, "teams": teams }),
        )
        .await;
    }
    for (p, repo) in [("one", "o/a"), ("two", "o/c"), ("two", "o/b")] {
        t.ok(
            &o,
            "POST",
            &format!("/v1/projects/{p}/repos"),
            json!({ "repo": repo }),
        )
        .await;
    }

    let teams = t.ok(&o, "GET", "/v1/teams", json!(null)).await;
    assert_eq!(teams.as_array().unwrap().len(), 2);
    for team in teams.as_array().unwrap() {
        let key = team["key"].as_str().unwrap();
        let one = t
            .ok(&o, "GET", &format!("/v1/teams/{key}"), json!(null))
            .await;
        assert_eq!(team, &one);
        assert!(!team["statuses"].as_array().unwrap().is_empty());
    }
    assert_eq!(teams[1]["pr_open_status"], "In Progress");

    let projects = t.ok(&o, "GET", "/v1/projects", json!(null)).await;
    let by_slug = |slug: &str| {
        projects
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["slug"] == slug)
            .unwrap()
            .clone()
    };
    assert_eq!(by_slug("one")["teams"], json!(["ABC"]));
    assert_eq!(by_slug("one")["repos"], json!(["o/a"]));
    assert_eq!(by_slug("two")["teams"], json!(["ABC", "BEE"]));
    assert_eq!(by_slug("two")["repos"], json!(["o/b", "o/c"]));
    assert_eq!(by_slug("three")["teams"], json!([]));
    for p in projects.as_array().unwrap() {
        let slug = p["slug"].as_str().unwrap();
        let one = t
            .ok(&o, "GET", &format!("/v1/projects/{slug}"), json!(null))
            .await;
        assert_eq!(p, &one);
    }

    // The document list sends no body, and a document view still does.
    t.ok(
        &o,
        "POST",
        "/v1/documents",
        json!({ "project": "one", "title": "Notes", "body": "Long text.\n" }),
    )
    .await;
    let docs = t.ok(&o, "GET", "/v1/documents", json!(null)).await;
    assert!(docs[0]["body"].is_null(), "{docs}");
    let doc = t
        .ok(&o, "GET", "/v1/documents/one%2Fnotes", json!(null))
        .await;
    assert_eq!(doc["body"], "Long text.\n");

    // A relation shows the other issue's short form.
    let a = t.issue("Blocked", json!({ "team": "ABC" })).await;
    let b = t.issue("Blocker", json!({ "team": "ABC" })).await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{b}/relations"),
        json!({ "type": "blocks", "issue": a }),
    )
    .await;
    let d = t
        .ok(&o, "GET", &format!("/v1/issues/{a}"), json!(null))
        .await;
    assert_eq!(d["relations"][0]["direction"], "blocked-by");
    assert_eq!(d["relations"][0]["issue"]["key"], b);
    assert_eq!(d["relations"][0]["issue"]["title"], "Blocker");
    assert_eq!(d["relations"][0]["issue"]["status"]["name"], "Todo");
    t.stop().await;
}

/// The keys of an order view, step by step.
fn order_steps(v: &Value) -> Vec<Vec<String>> {
    v["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            s["issues"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["key"].as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

fn keys_of(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap().to_string())
        .collect();
    k.sort();
    k
}

/// An epic with six sub-issues, `a` to `f`.
async fn epic(t: &T) -> (String, Vec<String>) {
    let p = t.issue("Epic", json!({})).await;
    let mut kids = Vec::new();
    for name in ["a", "b", "c", "d", "e", "f"] {
        kids.push(t.issue(name, json!({ "parent": p })).await);
    }
    (p, kids)
}

async fn set_order(t: &T, p: &str, steps: Value) -> (u16, Value) {
    t.call(
        &owner(),
        "PUT",
        &format!("/v1/issues/{p}/order"),
        json!({ "steps": steps }),
    )
    .await
}

#[tokio::test]
async fn order_set_show_and_the_frontier_follows_it() {
    let t = T::new().await;
    let (p, k) = epic(&t).await;
    let start = t.ok(&owner(), "GET", "/v1/activity", Value::Null).await["last_seq"]
        .as_i64()
        .unwrap();
    // a, then b and c in any order, then d. e and f have no step.
    let (s, v) = set_order(&t, &p, json!([[k[0]], [k[1], k[2]], [k[3]]])).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        order_steps(&v),
        [
            vec![k[0].clone()],
            vec![k[1].clone(), k[2].clone()],
            vec![k[3].clone()]
        ]
    );
    assert_eq!(keys_of(&v["unordered"]), [k[4].clone(), k[5].clone()]);
    assert_eq!(v["steps"][0]["done"], false);
    let shown = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{p}/order"),
            Value::Null,
        )
        .await;
    assert_eq!(order_steps(&shown), order_steps(&v));

    // One live event, on the parent, for the whole change.
    let events = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/activity?after_seq={start}"),
            Value::Null,
        )
        .await;
    let orders: Vec<&Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["field"] == "order")
        .collect();
    assert_eq!(orders.len(), 1, "{events}");
    let relation_events = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["field"] == "relation_added")
        .count();
    assert_eq!(relation_events, 0);

    let view = async |key: &str| {
        t.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await
    };
    // Steps and depth follow the order.
    let d = view(&k[3]).await;
    assert_eq!(d["order_step"], 3);
    assert_eq!(d["depth"], 2);
    assert_eq!(keys_of(&d["open_blockers"]), [k[1].clone(), k[2].clone()]);
    assert_eq!(view(&k[4]).await["order_step"], Value::Null);
    // The order edges show as relations with source `order`, and only
    // between neighbouring steps.
    let b = view(&k[1]).await;
    let rels = b["relations"].as_array().unwrap();
    assert_eq!(rels.len(), 2, "{rels:?}");
    assert!(rels.iter().all(|r| r["source"] == "order"));
    let a = view(&k[0]).await;
    assert!(
        a["relations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["issue"]["key"] != k[3]),
        "no edge skips a step"
    );

    // The frontier offers the first step and the tasks with no step.
    let frontier = async || {
        t.ok(
            &owner(),
            "POST",
            "/v1/issues/frontier",
            json!({ "issue": p }),
        )
        .await
    };
    assert_eq!(
        keys_of(&frontier().await),
        [k[0].clone(), k[4].clone(), k[5].clone()]
    );
    t.ok(
        &owner(),
        "PATCH",
        &format!("/v1/issues/{}", k[0]),
        json!({ "status": "Done" }),
    )
    .await;
    assert_eq!(
        keys_of(&frontier().await),
        [k[1].clone(), k[2].clone(), k[4].clone(), k[5].clone()]
    );
    // A closed task keeps its step, and its step reads as done.
    let shown = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{p}/order"),
            Value::Null,
        )
        .await;
    assert_eq!(shown["steps"][0]["done"], true);
    assert_eq!(order_steps(&shown)[0], [k[0].clone()]);

    // Clearing the order removes every order edge.
    let (s, v) = set_order(&t, &p, json!([])).await;
    assert_eq!(s, 200, "{v}");
    assert!(order_steps(&v).is_empty());
    assert!(
        view(&k[1]).await["relations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(view(&k[3]).await["depth"], 0);
    t.stop().await;
}

#[tokio::test]
async fn order_refuses_foreign_keys_and_repeats() {
    let t = T::new().await;
    let (p, k) = epic(&t).await;
    let other = t.issue("Other", json!({})).await;
    let nephew = t.issue("Nephew", json!({ "parent": other })).await;
    for bad in [other.as_str(), nephew.as_str(), p.as_str(), "ABC-999"] {
        let (s, v) = set_order(&t, &p, json!([[k[0]], [bad]])).await;
        assert_eq!(s, 422, "{bad}: {v}");
        assert_eq!(v["error"]["code"], "validation");
        assert_eq!(v["error"]["details"]["reason"], "not_a_sub_issue");
    }
    let (s, v) = set_order(&t, &p, json!([[k[0]], [k[1], k[0]]])).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "repeated");
    // Nothing was written.
    let shown = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{p}/order"),
            Value::Null,
        )
        .await;
    assert!(order_steps(&shown).is_empty());
    t.stop().await;
}

#[tokio::test]
async fn order_and_manual_edges_never_make_a_cycle() {
    let t = T::new().await;
    let (p, k) = epic(&t).await;
    // d blocks a by hand, so an order with a before d is a cycle.
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{}/relations", k[3]),
        json!({ "type": "blocks", "issue": k[0] }),
    )
    .await;
    let (s, v) = set_order(&t, &p, json!([[k[0]], [k[1]], [k[3]]])).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "order_cycle");
    let shown = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{p}/order"),
            Value::Null,
        )
        .await;
    assert!(order_steps(&shown).is_empty(), "the write rolled back");

    // The other way round works, and a manual edge against it is refused.
    let (s, v) = set_order(&t, &p, json!([[k[3]], [k[1]], [k[0]]])).await;
    assert_eq!(s, 200, "{v}");
    let code = t
        .err(
            &owner(),
            "POST",
            &format!("/v1/issues/{}/relations", k[0]),
            json!({ "type": "blocks", "issue": k[1] }),
        )
        .await;
    assert_eq!(code, "validation");

    // `relation remove` refuses an order edge and names the way out.
    let (s, v) = t
        .call(
            &owner(),
            "POST",
            &format!("/v1/issues/{}/relations/remove", k[1]),
            json!({ "type": "blocks", "issue": k[0] }),
        )
        .await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "order_edge");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--order-step none"),
        "{v}"
    );

    // A manual relation takes over an order edge, so it stays when the
    // order goes.
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{}/relations", k[1]),
        json!({ "type": "blocks", "issue": k[0] }),
    )
    .await;
    set_order(&t, &p, json!([])).await;
    let a = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{}", k[0]),
            Value::Null,
        )
        .await;
    let rels: Vec<(&str, &str)> = a["relations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["issue"]["key"].as_str().unwrap(),
                r["source"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(rels.len(), 2, "{rels:?}");
    assert!(rels.contains(&(k[1].as_str(), "manual")));
    assert!(rels.contains(&(k[3].as_str(), "manual")));
    t.stop().await;
}

#[tokio::test]
async fn order_step_moves_one_task_and_trash_rewrites_the_edges() {
    let t = T::new().await;
    let (p, k) = epic(&t).await;
    set_order(&t, &p, json!([[k[0]], [k[1], k[2]], [k[3]]])).await;
    let patch = async |key: &str, body: Value| {
        t.call(&owner(), "PATCH", &format!("/v1/issues/{key}"), body)
            .await
    };
    let steps = async || {
        order_steps(
            &t.ok(
                &owner(),
                "GET",
                &format!("/v1/issues/{p}/order"),
                Value::Null,
            )
            .await,
        )
    };
    let depth = async |key: &str| {
        t.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await["depth"]
            .as_u64()
            .unwrap()
    };

    // e joins step 1, f starts a new last step.
    assert_eq!(patch(&k[4], json!({ "order_step": 1 })).await.0, 200);
    assert_eq!(patch(&k[5], json!({ "order_step": 4 })).await.0, 200);
    assert_eq!(
        steps().await,
        [
            vec![k[0].clone(), k[4].clone()],
            vec![k[1].clone(), k[2].clone()],
            vec![k[3].clone()],
            vec![k[5].clone()],
        ]
    );
    assert_eq!(depth(&k[5]).await, 3);
    // Past the last step plus one is refused.
    let (s, v) = patch(&k[5], json!({ "order_step": 9 })).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "step_out_of_range");
    // A task with no parent has no order.
    let lone = t.issue("Lone", json!({})).await;
    let (s, v) = patch(&lone, json!({ "order_step": 1 })).await;
    assert_eq!(s, 422, "{v}");

    // d leaves the order: its step closes up, and f follows b and c.
    assert_eq!(patch(&k[3], json!({ "order_step": "" })).await.0, 200);
    assert_eq!(steps().await.len(), 3);
    assert_eq!(depth(&k[5]).await, 2);

    // Trash drops b out of the order, and the edges follow.
    t.ok(
        &owner(),
        "DELETE",
        &format!("/v1/issues/{}", k[1]),
        Value::Null,
    )
    .await;
    assert_eq!(
        steps().await,
        [
            vec![k[0].clone(), k[4].clone()],
            vec![k[2].clone()],
            vec![k[5].clone()],
        ]
    );
    let f = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{}", k[5]),
            Value::Null,
        )
        .await;
    assert_eq!(keys_of(&f["open_blockers"]), [k[2].clone()]);
    // Restore brings b back with no step.
    t.ok(
        &owner(),
        "POST",
        &format!("/v1/issues/{}/restore", k[1]),
        json!({}),
    )
    .await;
    let b = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{}", k[1]),
            Value::Null,
        )
        .await;
    assert_eq!(b["order_step"], Value::Null);
    assert!(b["relations"].as_array().unwrap().is_empty());
    assert_eq!(steps().await.len(), 3);

    // A new parent takes the task out of the old order.
    let other = t.issue("Other epic", json!({})).await;
    assert_eq!(patch(&k[2], json!({ "parent": other })).await.0, 200);
    assert_eq!(
        steps().await,
        [vec![k[0].clone(), k[4].clone()], vec![k[5].clone()]]
    );
    let c = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/issues/{}", k[2]),
            Value::Null,
        )
        .await;
    assert_eq!(c["order_step"], Value::Null);
    assert!(c["relations"].as_array().unwrap().is_empty());
    assert_eq!(depth(&k[5]).await, 1);
    t.stop().await;
}

/// Keys of the issues a text or similar search finds.
async fn search_keys(t: &T, field: &str, terms: &str) -> Vec<String> {
    let v = t
        .ok(
            &owner(),
            "POST",
            "/v1/issues/query",
            json!({ field: terms }),
        )
        .await;
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap().to_string())
        .collect()
}

async fn doc_titles(t: &T, terms: &str) -> Vec<String> {
    let v = t
        .ok(
            &owner(),
            "GET",
            &format!("/v1/documents?search={terms}"),
            json!(null),
        )
        .await;
    v.as_array()
        .or_else(|| v["items"].as_array())
        .unwrap()
        .iter()
        .map(|d| d["title"].as_str().unwrap().to_string())
        .collect()
}

async fn fts_count(db: &mut sqlx::SqliteConnection, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&mut *db).await.unwrap()
}

/// Every FTS row has its key in `search_rows`, and the tables hold one row
/// per issue, live comment and document (LLM-342).
async fn assert_search_rows_consistent(db: &mut sqlx::SqliteConnection) {
    let issues = fts_count(db, "SELECT count(*) FROM issues").await;
    let entities = fts_count(db, "SELECT (SELECT count(*) FROM issues) + (SELECT count(*) FROM comments) + (SELECT count(*) FROM documents)").await;
    let indexed = fts_count(db, "SELECT (SELECT count(*) FROM issues) + (SELECT count(*) FROM comments WHERE deleted_at IS NULL) + (SELECT count(*) FROM documents)").await;
    assert_eq!(
        fts_count(db, "SELECT count(*) FROM search_fts").await,
        indexed,
        "search_fts rows"
    );
    assert_eq!(
        fts_count(db, "SELECT count(*) FROM issues_trgm").await,
        issues,
        "issues_trgm rows"
    );
    assert_eq!(
        fts_count(db, "SELECT count(*) FROM search_rows").await,
        entities,
        "search_rows keys"
    );
    let orphans = fts_count(
        db,
        "SELECT count(*) FROM search_fts f LEFT JOIN search_rows r ON r.id = f.rowid
         WHERE r.id IS NULL OR r.entity_type <> f.entity_type OR r.entity_id <> f.entity_id",
    )
    .await;
    assert_eq!(orphans, 0, "FTS rows without their key");
    let orphans = fts_count(
        db,
        "SELECT count(*) FROM issues_trgm g LEFT JOIN search_rows r ON r.id = g.rowid
         WHERE r.id IS NULL OR r.entity_type <> 'issue' OR r.entity_id <> g.issue_id",
    )
    .await;
    assert_eq!(orphans, 0, "trigram rows without their key");
}

/// LLM-342: the search triggers find their rows by rowid. Each kind of write
/// still adds, replaces and removes the right FTS rows.
#[tokio::test]
async fn search_rows_follow_every_write() {
    // SQLite only: it reads SQLite's FTS tables and query plans; LLM-455 covers search on Postgres.
    if llmtodo_server::testing_postgres() {
        return;
    }
    use sqlx::Connection as _;
    let t = T::new().await;
    let mut db = sqlx::SqliteConnection::connect(&format!(
        "sqlite://{}",
        t._dir.path().join("llmtodo.db").display()
    ))
    .await
    .unwrap();
    let o = owner();
    t.ok(
        &o,
        "POST",
        "/v1/projects",
        json!({ "name": "Notebook", "teams": ["ABC"] }),
    )
    .await;
    let a = t
        .issue(
            "Zebra crossing",
            json!({ "description": "An aardvark sighting." }),
        )
        .await;
    let b = t.issue("Quiet issue", json!({})).await;
    let c = t
        .ok(
            &o,
            "POST",
            &format!("/v1/issues/{b}/comments"),
            json!({ "body": "A pelican landed." }),
        )
        .await;
    let comment = c["id"].as_str().unwrap().to_string();
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{b}/comments"),
        json!({ "body": "Second comment, about otters." }),
    )
    .await;
    t.ok(
        &o,
        "POST",
        "/v1/documents",
        json!({ "project": "notebook", "title": "Narwhal notes", "body": "Tusks.\n" }),
    )
    .await;
    assert_eq!(search_keys(&t, "text", "zebra").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "text", "aardvark").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "similar", "ebra cross").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "text", "pelican").await, [b.as_str()]);
    assert_eq!(doc_titles(&t, "narwhal").await, ["Narwhal notes"]);
    assert_search_rows_consistent(&mut db).await;

    // Title and description.
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "title": "Yak crossing" }),
    )
    .await;
    assert!(search_keys(&t, "text", "zebra").await.is_empty());
    assert!(search_keys(&t, "similar", "ebra").await.is_empty());
    assert_eq!(search_keys(&t, "text", "yak").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "similar", "Yak cro").await, [a.as_str()]);
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{a}"),
        json!({ "body": "A bison herd.", "force": true }),
    )
    .await;
    assert!(search_keys(&t, "text", "aardvark").await.is_empty());
    assert_eq!(search_keys(&t, "text", "bison").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "similar", "bison herd").await, [a.as_str()]);
    assert_search_rows_consistent(&mut db).await;

    // The key, by a team move.
    t.ok(
        &o,
        "POST",
        "/v1/teams",
        json!({ "key": "WEB", "name": "Web" }),
    )
    .await;
    let moved = t
        .ok(
            &o,
            "PATCH",
            &format!("/v1/issues/{a}"),
            json!({ "team": "WEB" }),
        )
        .await;
    let new_key = moved["key"].as_str().unwrap().to_string();
    assert_ne!(new_key, a);
    let title: String = sqlx::query_scalar(
        "SELECT f.title FROM search_fts f JOIN search_rows r ON r.id = f.rowid
         WHERE r.entity_type = 'issue' AND r.entity_id = (SELECT id FROM issues WHERE key = ?)",
    )
    .bind(&new_key)
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(title, format!("{new_key} Yak crossing"));
    assert_eq!(search_keys(&t, "text", "yak").await, [new_key.as_str()]);
    assert_search_rows_consistent(&mut db).await;

    // Comment edit and delete.
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/comments/{comment}"),
        json!({ "body": "A heron landed." }),
    )
    .await;
    assert!(search_keys(&t, "text", "pelican").await.is_empty());
    assert_eq!(search_keys(&t, "text", "heron").await, [b.as_str()]);
    assert_search_rows_consistent(&mut db).await;
    t.ok(
        &o,
        "DELETE",
        &format!("/v1/comments/{comment}"),
        json!(null),
    )
    .await;
    assert!(search_keys(&t, "text", "heron").await.is_empty());
    assert_eq!(search_keys(&t, "text", "otters").await, [b.as_str()]);
    assert_search_rows_consistent(&mut db).await;

    // Document edit.
    t.ok(
        &o,
        "PATCH",
        "/v1/documents/notebook%2Fnarwhal-notes",
        json!({ "title": "Walrus notes" }),
    )
    .await;
    assert!(doc_titles(&t, "narwhal").await.is_empty());
    assert_eq!(doc_titles(&t, "walrus").await, ["Walrus notes"]);
    assert_search_rows_consistent(&mut db).await;

    // Issue delete: a prune removes the issue's rows and its comments' rows.
    t.ok(&o, "DELETE", &format!("/v1/issues/{b}"), json!(null))
        .await;
    t.ok(
        &o,
        "POST",
        "/v1/prune",
        json!({ "before": "2999-01-01T00:00:00Z" }),
    )
    .await;
    let left = fts_count(
        &mut db,
        "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'otters OR quiet'",
    )
    .await;
    assert_eq!(left, 0);
    assert_search_rows_consistent(&mut db).await;
    assert_eq!(search_keys(&t, "text", "yak").await, [new_key]);

    // The trigger deletes find rows by rowid. FTS5 shows a rowid lookup as
    // `INDEX 0:=` and a full scan as `INDEX 0:`.
    for sql in [
        "EXPLAIN QUERY PLAN DELETE FROM search_fts WHERE rowid = (SELECT id FROM search_rows WHERE entity_type = 'issue' AND entity_id = 'x')",
        "EXPLAIN QUERY PLAN DELETE FROM search_fts WHERE rowid IN (SELECT id FROM search_rows WHERE issue_id = 'x')",
        "EXPLAIN QUERY PLAN DELETE FROM issues_trgm WHERE rowid = (SELECT id FROM search_rows WHERE entity_type = 'issue' AND entity_id = 'x')",
    ] {
        let rows: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sql).fetch_all(&mut db).await.unwrap();
        let plan: Vec<&str> = rows.iter().map(|r| r.3.as_str()).collect();
        assert!(
            plan.iter().any(|p| p.ends_with("VIRTUAL TABLE INDEX 0:=")),
            "{sql}: {plan:?}"
        );
        assert!(
            plan.iter().any(|p| p.starts_with("SEARCH search_rows")),
            "{sql}: {plan:?}"
        );
    }
    db.close().await.unwrap();
    t.stop().await;
}

/// LLM-342: migration 0018 rebuilds the FTS tables with the same rows, so
/// ranked results stay the same.
#[tokio::test]
async fn fts_rowid_migration_keeps_search_results() {
    // SQLite only: it tests a SQLite migration.
    if llmtodo_server::testing_postgres() {
        return;
    }
    use sqlx::Connection as _;
    let dir = tempfile::tempdir().unwrap();
    let mut db = sqlx::SqliteConnection::connect(&format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("m.db").display()
    ))
    .await
    .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let (before, after): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|p| p.file_name().unwrap().to_str().unwrap() < "0018");
    async fn run(db: &mut sqlx::SqliteConnection, files: &[std::path::PathBuf]) {
        for f in files {
            sqlx::raw_sql(sqlx::AssertSqlSafe(std::fs::read_to_string(f).unwrap()))
                .execute(&mut *db)
                .await
                .unwrap();
        }
    }
    run(&mut db, &before).await;
    // The rows go in without their parents, so foreign keys stay off here.
    sqlx::raw_sql(
        "PRAGMA foreign_keys = OFF;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO issues (id, team_id, number, key, title, description, status_id, created_at, updated_at)
         SELECT 'i' || i, 't', i, 'ABC-' || i, 'title ' || i || ' alpha' || (i % 7), 'body beta' || (i % 5) || ' gamma ' || i, 's', 'x', 'x' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 90)
         INSERT INTO comments (id, issue_id, body, created_at, updated_at)
         SELECT 'c' || i, 'i' || (i % 60 + 1), 'comment beta' || (i % 3) || ' delta', 'x', 'x' FROM n;
         UPDATE comments SET deleted_at = 'x' WHERE id IN ('c1', 'c2', 'c3');
         INSERT INTO documents (id, project_id, slug, title, body, created_at, updated_at)
         VALUES ('d1', 'p', 'one', 'Alpha3 doc', 'beta1 gamma', 'x', 'x'), ('d2', 'p', 'two', 'Other', 'delta', 'x', 'x');",
    )
    .execute(&mut db)
    .await
    .unwrap();
    const RANKED: &str = "SELECT entity_type || ' ' || entity_id || ' ' || coalesce(issue_id, '-') || ' ' || printf('%.9f', rank)
         FROM search_fts WHERE search_fts MATCH 'alpha3 OR beta1 OR delta OR gamma' ORDER BY rank, entity_id";
    const SIMILAR: &str = "SELECT issue_id || ' ' || printf('%.9f', rank)
         FROM issues_trgm WHERE issues_trgm MATCH 'eta1' ORDER BY rank, issue_id";
    let ranked: Vec<String> = sqlx::query_scalar(RANKED).fetch_all(&mut db).await.unwrap();
    let similar: Vec<String> = sqlx::query_scalar(SIMILAR)
        .fetch_all(&mut db)
        .await
        .unwrap();
    assert!(ranked.len() > 50 && !similar.is_empty());

    run(&mut db, &after).await;
    let ranked_after: Vec<String> = sqlx::query_scalar(RANKED).fetch_all(&mut db).await.unwrap();
    let similar_after: Vec<String> = sqlx::query_scalar(SIMILAR)
        .fetch_all(&mut db)
        .await
        .unwrap();
    assert_eq!(ranked_after, ranked);
    assert_eq!(similar_after, similar);
    assert_search_rows_consistent(&mut db).await;
    db.close().await.unwrap();
}

/// LLM-470: the app's first load asks for a count, to show its progress.
/// Only the first page carries it, and only when asked.
#[tokio::test]
async fn an_issue_query_counts_its_matches_on_the_first_page() {
    let t = T::new().await;
    for n in 0..5 {
        t.issue(&format!("Task {n}"), json!({})).await;
    }
    t.issue("Fix the login page", json!({})).await;
    let who = owner();
    let query = |body: Value| t.ok(&who, "POST", "/v1/issues/query", body);
    let plain = query(json!({ "limit": 2 })).await;
    assert!(
        plain.get("total").is_none(),
        "no count unless asked: {plain}"
    );
    let first = query(json!({ "limit": 2, "with_total": true, "order": "id" })).await;
    assert_eq!(first["total"], 6);
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second =
        query(json!({ "limit": 2, "with_total": true, "order": "id", "cursor": cursor })).await;
    assert!(second.get("total").is_none(), "a later page has no count");
    // The count follows the filters, and a text search.
    let found = query(json!({ "text": "login", "with_total": true })).await;
    assert_eq!(found["total"], 1);
    let trashed = query(json!({ "trashed": true, "with_total": true })).await;
    assert_eq!(trashed["total"], 0);
    t.stop().await;
}

/// LLM-651: a query's teams, projects and labels each resolve in one
/// statement, by any name they take, and an unknown one still fails.
#[tokio::test]
async fn an_issue_query_resolves_its_lists_of_names() {
    let t = T::new().await;
    let o = owner();
    t.ok(
        &o,
        "POST",
        "/v1/teams",
        json!({ "key": "XYZ", "name": "Other" }),
    )
    .await;
    for name in ["App", "Web"] {
        t.ok(
            &o,
            "POST",
            "/v1/projects",
            json!({ "name": name, "teams": ["ABC", "XYZ"] }),
        )
        .await;
    }
    for name in ["bug", "ui"] {
        t.ok(&o, "POST", "/v1/labels", json!({ "name": name }))
            .await;
    }
    let a = t
        .issue(
            "A",
            json!({ "team": "ABC", "project": "app", "labels": ["bug"] }),
        )
        .await;
    let b = t
        .issue(
            "B",
            json!({ "team": "XYZ", "project": "web", "labels": ["ui", "bug"] }),
        )
        .await;
    t.issue("C", json!({ "team": "XYZ", "labels": ["bug"] }))
        .await;
    t.issue("D", json!({ "team": "ABC", "project": "web" }))
        .await;
    let keys = |body: Value| {
        let t = &t;
        let o = &o;
        async move {
            let page = t.ok(o, "POST", "/v1/issues/query", body).await;
            let mut keys: Vec<String> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["key"].as_str().unwrap().to_string())
                .collect();
            keys.sort();
            (keys, page["total"].clone())
        }
    };
    let (found, total) = keys(json!({
        "teams": ["abc", " xyz "],
        "projects": ["App", "web"],
        "labels": ["BUG"],
        "with_total": true,
    }))
    .await;
    assert_eq!(found, [a.clone(), b.clone()]);
    assert_eq!(total, 2);
    let (found, _) = keys(json!({ "labels": ["bug", "ui"] })).await;
    assert_eq!(found, [b]);
    for bad in [
        json!({ "teams": ["ABC", "NOPE"] }),
        json!({ "projects": ["app", "nope"] }),
        json!({ "teams": ["ABC"], "labels": ["nope"] }),
    ] {
        assert_eq!(
            t.err(&o, "POST", "/v1/issues/query", bad).await,
            "not_found"
        );
    }
    t.stop().await;
}

/// LLM-524: the owner orders projects. Until then they sort by name. The
/// listed ones come first, the rest keep their order after them, and a new
/// project goes last.
#[tokio::test]
async fn projects_keep_the_order_the_owner_sets() {
    let t = T::new().await;
    let o = owner();
    for name in ["Zeta", "Alpha", "Mid", "Beta"] {
        t.ok(&o, "POST", "/v1/projects", json!({ "name": name }))
            .await;
    }
    let slugs = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| p["slug"].as_str().unwrap().to_string())
            .collect()
    };
    let list = t.ok(&o, "GET", "/v1/projects", json!(null)).await;
    assert_eq!(slugs(&list), ["alpha", "beta", "mid", "zeta"], "by name");

    let set = t
        .ok(
            &o,
            "PUT",
            "/v1/projects/order",
            json!({ "projects": ["zeta", "Mid"] }),
        )
        .await;
    assert_eq!(slugs(&set), ["zeta", "mid", "alpha", "beta"]);
    let list = t.ok(&o, "GET", "/v1/projects", json!(null)).await;
    assert_eq!(slugs(&list), ["zeta", "mid", "alpha", "beta"]);
    assert_eq!(list[1]["position"], 1);

    // A new project goes last once there is an order.
    t.ok(&o, "POST", "/v1/projects", json!({ "name": "Aaa" }))
        .await;
    let list = t.ok(&o, "GET", "/v1/projects", json!(null)).await;
    assert_eq!(slugs(&list), ["zeta", "mid", "alpha", "beta", "aaa"]);

    // Each moved project logs an order event.
    let moved = t.ok(&o, "GET", "/v1/activity?limit=200", json!(null)).await;
    let orders = moved["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["entity_type"] == "project" && e["field"] == "order")
        .count();
    // zeta 0 → 0 is no move; mid, alpha and beta move.
    assert_eq!(orders, 3, "an order event per moved project: {moved}");

    assert_eq!(
        t.err(
            &o,
            "PUT",
            "/v1/projects/order",
            json!({ "projects": ["zeta", "zeta"] })
        )
        .await,
        "validation"
    );
    assert_eq!(
        t.err(
            &o,
            "PUT",
            "/v1/projects/order",
            json!({ "projects": ["nope"] })
        )
        .await,
        "not_found"
    );
    t.stop().await;
}

/// LLM-868: a word of a script written without spaces, such as Japanese, or
/// an emoji, is found inside a longer run of text, on both backends.
/// Combining marks stay in their word. Postgres also drops them, so a plain
/// word finds the marked one.
#[tokio::test]
async fn search_finds_words_inside_unspaced_text() {
    let t = T::new().await;
    let o = owner();
    let a = t
        .issue("Привет мир 日本語のタスク über Straße", json!({}))
        .await;
    let b = t
        .issue(
            "Quiet issue",
            json!({ "description": "Ship it 🚀 today. ☀\u{FE0F} 🏳\u{FE0F}\u{200D}🌈" }),
        )
        .await;
    let c = t.issue("Z̷̢a̶l̸g̵o ⭐ ❤", json!({})).await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{b}/comments"),
        json!({ "body": "中文评论内容" }),
    )
    .await;
    t.ok(
        &o,
        "POST",
        "/v1/projects",
        json!({ "name": "Notebook", "teams": ["ABC"] }),
    )
    .await;
    t.ok(
        &o,
        "POST",
        "/v1/documents",
        json!({ "project": "notebook", "title": "会議のメモ", "body": "議事録\n" }),
    )
    .await;

    assert_eq!(search_keys(&t, "text", "日本語").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "text", "タスク").await, [a.as_str()]);
    assert_eq!(search_keys(&t, "text", "Привет").await, [a.as_str()]);
    // Every word must still appear, of either kind.
    assert_eq!(search_keys(&t, "text", "タスク über").await, [a.as_str()]);
    assert!(search_keys(&t, "text", "タスク zebra").await.is_empty());
    assert!(search_keys(&t, "text", "日本人").await.is_empty());
    // LIKE wildcards in a word are plain characters.
    assert!(search_keys(&t, "text", "日_語").await.is_empty());
    assert_eq!(search_keys(&t, "text", "🚀").await, [b.as_str()]);
    // An emoji stuck to a word searches both, each its own way.
    assert_eq!(search_keys(&t, "text", "🚀Ship").await, [b.as_str()]);
    assert_eq!(search_keys(&t, "text", "⭐").await, [c.as_str()]);
    // A variation selector on either side does not count.
    assert_eq!(search_keys(&t, "text", "❤\u{FE0F}").await, [c.as_str()]);
    assert_eq!(search_keys(&t, "text", "☀").await, [b.as_str()]);
    assert_eq!(search_keys(&t, "text", "🏳\u{200D}🌈").await, [b.as_str()]);
    assert_eq!(search_keys(&t, "text", "评论").await, [b.as_str()]);
    assert_eq!(search_keys(&t, "text", "Z̷̢a̶l̸g̵o").await, [c.as_str()]);
    if llmtodo_server::testing_postgres() {
        assert_eq!(search_keys(&t, "text", "Zalgo").await, [c.as_str()]);
    }
    let encoded: String = "メモ".bytes().map(|b| format!("%{b:02X}")).collect();
    assert_eq!(doc_titles(&t, &encoded).await, ["会議のメモ"]);
}

/// LLM-856: an attachment is an http(s) link, a file URL or an absolute
/// path, once per issue. A new PR replaces the old one, and only a GitHub
/// PR URL is a pull request.
#[tokio::test]
async fn attachment_urls_are_checked_and_a_pr_replaces_the_last() {
    let t = T::new().await;
    let o = owner();
    let k = t.issue("Links", json!({})).await;
    let attach = format!("/v1/issues/{k}/attachments");
    for bad in [
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "x",
        "rel/path",
        "ftp://example.com/f",
        "https://a.example/\nx",
        "http:foo",
        "https:",
        "https://",
        "file:/tmp/f.txt",
        "//evil.example/x",
    ] {
        let (s, v) = t.call(&o, "POST", &attach, json!({ "url": bad })).await;
        assert_eq!(s, 422, "{bad}: {v}");
    }
    for good in [
        "https://example.com/a",
        "HTTP://example.com/b",
        "file:///tmp/f.txt",
        "/tmp/notes.md",
        "~/notes.md",
    ] {
        t.ok(&o, "POST", &attach, json!({ "url": good })).await;
    }
    let (s, v) = t
        .call(
            &o,
            "POST",
            &attach,
            json!({ "url": "https://example.com/a" }),
        )
        .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "duplicate", "{v}");
    // The same URL with a title renames it.
    let v = t
        .ok(
            &o,
            "POST",
            &attach,
            json!({ "url": "https://example.com/a", "title": "Spec" }),
        )
        .await;
    assert_eq!(v["title"], "Spec", "{v}");

    let kinds = |v: &Value| -> Vec<(String, String)> {
        v["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| {
                a["url"].as_str().unwrap().contains("/pull/")
                    || a["url"].as_str().unwrap().contains("/issues/")
            })
            .map(|a| {
                (
                    a["kind"].as_str().unwrap().to_string(),
                    a["url"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let path = format!("/v1/issues/{k}");
    for pr in [
        "https://github.com/o/r/pull/1",
        "https://evil.example/pull/2",
        "https://github.com/o/r/issues/3",
        "https://github.com/o/r/pull/4",
    ] {
        t.ok(&o, "PATCH", &path, json!({ "pr": pr })).await;
        let v = t.ok(&o, "GET", &path, Value::Null).await;
        let want = if pr.contains("github.com/o/r/pull/") {
            "pull_request"
        } else {
            "link"
        };
        assert_eq!(kinds(&v), [(want.to_string(), pr.to_string())], "{pr}");
    }
    // A blank --pr clears the PR and its attachment.
    t.ok(&o, "PATCH", &path, json!({ "pr": "" })).await;
    let v = t.ok(&o, "GET", &path, Value::Null).await;
    assert!(kinds(&v).is_empty(), "{v}");
    assert_eq!(v["git"]["pr"], Value::Null);

    // A PR a person attached stays when --pr moves on.
    let hand = "https://github.com/o/r/pull/9";
    t.ok(&o, "POST", &attach, json!({ "url": hand })).await;
    t.ok(&o, "PATCH", &path, json!({ "pr": hand })).await;
    let v = t
        .ok(
            &o,
            "PATCH",
            &path,
            json!({ "pr": "HTTPS://GitHub.com/o/r/pull/10" }),
        )
        .await;
    assert_eq!(
        kinds(&v),
        [
            ("pull_request".to_string(), hand.to_string()),
            (
                "pull_request".to_string(),
                "https://github.com/o/r/pull/10".to_string()
            )
        ],
        "{v}"
    );
    // A PR --pr made that a person then attaches with a title is theirs,
    // so the next --pr keeps it.
    let made = "https://github.com/o/r/pull/11";
    t.ok(&o, "PATCH", &path, json!({ "pr": made })).await;
    t.ok(&o, "POST", &attach, json!({ "url": made, "title": "Mine" }))
        .await;
    let v = t
        .ok(
            &o,
            "PATCH",
            &path,
            json!({ "pr": "https://github.com/o/r/pull/12" }),
        )
        .await;
    let urls: Vec<String> = kinds(&v).into_iter().map(|(_, u)| u).collect();
    assert!(urls.contains(&made.to_string()), "{urls:?}");
    // Attaching a URL --pr already attached succeeds, and makes it theirs.
    let pr13 = "https://github.com/o/r/pull/13";
    t.ok(&o, "PATCH", &path, json!({ "pr": pr13 })).await;
    t.ok(&o, "POST", &attach, json!({ "url": pr13 })).await;
    let v = t
        .ok(
            &o,
            "PATCH",
            &path,
            json!({ "pr": "https://github.com/o/r/pull/14" }),
        )
        .await;
    let urls: Vec<String> = kinds(&v).into_iter().map(|(_, u)| u).collect();
    assert!(urls.contains(&pr13.to_string()), "{urls:?}");
    // --pr stores the scheme and host the way the GitHub sync does.
    let v = t
        .ok(
            &o,
            "PATCH",
            &path,
            json!({ "pr": " HTTPS://WWW.GitHub.com/o/r/pull/20 " }),
        )
        .await;
    let urls: Vec<String> = kinds(&v).into_iter().map(|(_, u)| u).collect();
    assert!(
        urls.contains(&"https://github.com/o/r/pull/20".to_string()),
        "{urls:?}"
    );
    // Attaching the --pr URL in another case finds the same attachment.
    t.ok(
        &o,
        "POST",
        &attach,
        json!({ "url": "HTTPS://www.github.com/o/r/pull/20" }),
    )
    .await;
    let v = t.ok(&o, "GET", &path, json!({})).await;
    let n = kinds(&v)
        .into_iter()
        .filter(|(_, u)| u.ends_with("/pull/20"))
        .count();
    assert_eq!(n, 1, "{v}");
    t.stop().await;
}

/// LLM-858: a reply's parent is a live comment on the same issue, and
/// deleting a comment moves its replies to the top level.
#[tokio::test]
async fn replies_need_a_live_parent_on_the_same_issue() {
    let t = T::new().await;
    let o = owner();
    let a = t.issue("A", json!({})).await;
    let b = t.issue("B", json!({})).await;
    let add = |k: &str| format!("/v1/issues/{k}/comments");
    let p = t
        .ok(&o, "POST", &add(&a), json!({ "body": "parent" }))
        .await;
    let pid = p["id"].as_str().unwrap().to_string();
    let r = t
        .ok(
            &o,
            "POST",
            &add(&a),
            json!({ "body": "reply", "parent_id": pid }),
        )
        .await;
    assert_eq!(r["parent_id"], pid.as_str());

    // A parent on another issue is refused.
    let (s, v) = t
        .call(
            &o,
            "POST",
            &add(&b),
            json!({ "body": "cross", "parent_id": pid }),
        )
        .await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "other_issue", "{v}");

    // Deleting the parent keeps the reply, at the top level.
    t.ok(&o, "DELETE", &format!("/v1/comments/{pid}"), Value::Null)
        .await;
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{a}"), Value::Null)
        .await;
    let comments = v["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1, "{v}");
    assert_eq!(comments[0]["body"], "reply");
    assert_eq!(comments[0]["parent_id"], Value::Null);

    // A deleted parent, or one that never existed, is refused.
    for parent in [
        pid.clone(),
        "01a00000-0000-7000-8000-000000000000".to_string(),
    ] {
        let (s, v) = t
            .call(
                &o,
                "POST",
                &add(&a),
                json!({ "body": "orphan", "parent_id": parent }),
            )
            .await;
        assert_eq!(s, 422, "{v}");
        assert_eq!(v["error"]["details"]["reason"], "deleted", "{v}");
    }
    t.stop().await;
}

/// LLM-863: an unknown status is refused as an unknown label is, a saved
/// view's filters are checked, a view does not start from another view,
/// and a limit of 0 is refused.
#[tokio::test]
async fn query_and_view_filters_are_checked() {
    let t = T::new().await;
    let o = owner();
    t.ok(
        &o,
        "POST",
        "/v1/teams",
        json!({ "key": "XYZ", "name": "Other" }),
    )
    .await;
    // A status only XYZ has.
    t.ok(
        &o,
        "POST",
        "/v1/teams/XYZ/statuses",
        json!({ "name": "Parked", "type": "backlog" }),
    )
    .await;
    t.issue("A", json!({ "team": "ABC" })).await;
    let q = async |body: Value| t.call(&owner(), "POST", "/v1/issues/query", body).await;

    let (s, v) = q(json!({ "statuses": ["Nope"] })).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    assert_eq!(v["error"]["details"]["kind"], "status");
    // Known names, any case, still work.
    let (s, v) = q(json!({ "statuses": ["todo"] })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    // A status any team has is fine, with or without a team filter.
    let (s, _) = q(json!({ "statuses": ["Parked"] })).await;
    assert_eq!(s, 200);
    let (s, _) = q(json!({ "teams": ["ABC", "XYZ"], "statuses": ["Parked"] })).await;
    assert_eq!(s, 200);
    // The app sends every team's names for a status type with one team.
    let (s, v) = q(json!({ "teams": ["ABC"], "statuses": ["Todo", "Parked"] })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 1);

    let (s, v) = q(json!({ "limit": 0 })).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("bad_request")),
        "{v}"
    );
    // The IDs query has no pages and ignores a limit, as before.
    let (s, v) = t
        .call(&o, "POST", "/v1/issues/query/ids", json!({ "limit": 0 }))
        .await;
    assert_eq!(s, 200, "{v}");

    // Views are checked when they are saved.
    let code = t
        .err(
            &o,
            "POST",
            "/v1/views",
            json!({ "name": "Bad", "query": { "statuses": ["Nope"] } }),
        )
        .await;
    assert_eq!(code, "not_found");
    let code = t
        .err(
            &o,
            "POST",
            "/v1/views",
            json!({ "name": "Bad", "query": { "labels": ["zzz"] } }),
        )
        .await;
    assert_eq!(code, "not_found");
    t.ok(
        &o,
        "POST",
        "/v1/views",
        json!({ "name": "Mine", "query": { "statuses": ["Todo"] } }),
    )
    .await;
    // A view stores no limit, so a limit of 0 there is dropped.
    let v = t
        .ok(
            &o,
            "POST",
            "/v1/views",
            json!({ "name": "Paged", "query": { "limit": 0 } }),
        )
        .await;
    assert!(v["query"]["limit"].is_null(), "{v}");
    let code = t
        .err(
            &o,
            "POST",
            "/v1/views",
            json!({ "name": "Nested", "query": { "view": "Mine" } }),
        )
        .await;
    assert_eq!(code, "bad_request");
    let code = t
        .err(
            &o,
            "PATCH",
            "/v1/views/Mine",
            json!({ "query": { "view": "Mine" } }),
        )
        .await;
    assert_eq!(code, "bad_request");
    let code = t
        .err(
            &o,
            "PATCH",
            "/v1/views/Mine",
            json!({ "query": { "statuses": ["Nope"] } }),
        )
        .await;
    assert_eq!(code, "not_found");
    // The view is unchanged and still runs.
    let (s, v) = q(json!({ "view": "Mine" })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    // A status renamed after the view was saved does not break it.
    let parked = t.ok(&o, "GET", "/v1/teams/XYZ", json!(null)).await["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Parked")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    t.ok(
        &o,
        "POST",
        "/v1/views",
        json!({ "name": "Parked", "query": { "statuses": ["Parked"] } }),
    )
    .await;
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/statuses/{parked}"),
        json!({ "name": "On hold" }),
    )
    .await;
    let (s, v) = q(json!({ "view": "Parked" })).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = t
        .call(
            &o,
            "POST",
            "/v1/issues/query/ids",
            json!({ "view": "Parked" }),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    // An ID with spaces around it matches as the ID does.
    let todo = t.ok(&o, "GET", "/v1/teams/ABC", json!(null)).await["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Todo")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, v) = q(json!({ "statuses": [format!(" {todo} ")] })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    t.stop().await;
}

/// LLM-854: a read does not store a new actor, and a wanted executor names
/// known fields once, with a `kind` of agent or human.
#[tokio::test]
async fn reads_store_no_actor_and_executors_are_checked() {
    let t = T::new().await;
    let o = owner();
    let names = |v: Value| -> Vec<String> {
        v["actors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap().to_string())
            .collect()
    };
    let mut fresh = agent("fresh");
    fresh.0.actor.model = Some("brand-new".into());
    let me = t.ok(&fresh, "GET", "/v1/actors/me", Value::Null).await;
    assert_eq!(me["name"], "claude-code/brand-new/high", "{me}");
    assert_eq!(me["id"], "00000000-0000-0000-0000-000000000000", "{me}");
    // A read sent as a POST, such as a query, stores none either.
    t.ok(&fresh, "POST", "/v1/issues/query", json!({})).await;
    t.ok(&fresh, "POST", "/v1/issues/query/ids", json!({}))
        .await;
    let list = t.ok(&o, "GET", "/v1/actors", Value::Null).await;
    assert!(!names(list).contains(&"claude-code/brand-new/high".to_string()));

    // Its first write stores it.
    let k = t.issue("Work", json!({})).await;
    t.ok(&fresh, "POST", &format!("/v1/issues/{k}/claim"), json!({}))
        .await;
    let list = t.ok(&o, "GET", "/v1/actors", Value::Null).await;
    assert!(names(list).contains(&"claude-code/brand-new/high".to_string()));
    let me = t.ok(&fresh, "GET", "/v1/actors/me", Value::Null).await;
    assert_ne!(me["id"], "00000000-0000-0000-0000-000000000000", "{me}");

    for bad in [
        json!({ "kind": "alien" }),
        json!({ "kind": "system" }),
        json!({ "model": "" }),
        json!({ "model": "   " }),
        json!({ "color": "red" }),
        json!({ "model": "a\nb" }),
    ] {
        let (s, v) = t
            .call(
                &o,
                "PATCH",
                &format!("/v1/issues/{k}"),
                json!({ "wanted_executor": bad }),
            )
            .await;
        assert_eq!(s, 422, "{bad}: {v}");
        let (s, v) = t
            .call(
                &o,
                "POST",
                "/v1/issues",
                json!({ "title": "x", "wanted_executor": bad }),
            )
            .await;
        assert_eq!(s, 422, "{bad}: {v}");
    }
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{k}"),
        json!({ "wanted_executor": { "kind": "agent", "effort": "ultra" } }),
    )
    .await;
    // A value sent over the API is stored trimmed, with the kind in
    // lowercase, so it matches as the CLI's would.
    let v = t
        .ok(
            &o,
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "wanted_executor": { "kind": "Agent", "model": " opus " } }),
        )
        .await;
    assert_eq!(
        v["wanted_executor"],
        json!({ "kind": "agent", "model": "opus" })
    );
    t.stop().await;
}

/// LLM-866: trashing a parent moves its live children to the top level, and
/// restoring it attaches again the ones that still have no parent.
#[tokio::test]
async fn a_trashed_parent_lets_its_children_go_and_takes_them_back() {
    let t = T::new().await;
    let o = owner();
    let parent = t.issue("Parent", json!({})).await;
    let kept = t.issue("Kept", json!({ "parent": parent })).await;
    let moved = t.issue("Moved", json!({ "parent": parent })).await;
    let trashed = t.issue("Trashed", json!({ "parent": parent })).await;
    let other = t.issue("Other", json!({})).await;
    let parent_of = |v: &Value| v["parent"].clone();
    let get = |k: String| {
        let t = &t;
        let o = owner();
        async move { t.ok(&o, "GET", &format!("/v1/issues/{k}"), json!({})).await }
    };
    t.ok(&o, "DELETE", &format!("/v1/issues/{trashed}"), json!({}))
        .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{parent}"), json!({}))
        .await;
    for k in [&kept, &moved] {
        assert!(parent_of(&get(k.clone()).await).is_null(), "{k}");
    }
    let history = t
        .ok(&o, "GET", &format!("/v1/issues/{kept}/history"), json!({}))
        .await;
    assert!(
        history["activity"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["field"] == "parent" && e["old"] == json!(parent)),
        "{history}"
    );
    // A child given another parent meanwhile stays there.
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{moved}"),
        json!({ "parent": other }),
    )
    .await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{parent}/restore"),
        json!({}),
    )
    .await;
    assert_eq!(parent_of(&get(kept.clone()).await), json!(parent));
    assert_eq!(parent_of(&get(moved.clone()).await), json!(other));
    // The trashed child kept its parent all along.
    let (_, v) = t
        .call(&o, "GET", &format!("/v1/issues/{trashed}"), json!({}))
        .await;
    assert_eq!(v["parent"], json!(parent), "{v}");
    // A child moved to another parent and back to the top level stays.
    let wandered = t.issue("Wandered", json!({ "parent": parent })).await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{parent}"), json!({}))
        .await;
    for p in [json!(other), json!("")] {
        t.ok(
            &o,
            "PATCH",
            &format!("/v1/issues/{wandered}"),
            json!({ "parent": p }),
        )
        .await;
    }
    // A trashed child restored while its parent is in the trash goes to
    // the top level, and comes back with the parent.
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{trashed}/restore"),
        json!({}),
    )
    .await;
    assert!(parent_of(&get(trashed.clone()).await).is_null());
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{parent}/restore"),
        json!({}),
    )
    .await;
    assert!(parent_of(&get(wandered.clone()).await).is_null());
    assert_eq!(parent_of(&get(trashed.clone()).await), json!(parent));
    assert_eq!(parent_of(&get(kept.clone()).await), json!(parent));
    // The order of the children comes back with the parent.
    t.ok(
        &o,
        "PUT",
        &format!("/v1/issues/{parent}/order"),
        json!({ "steps": [[trashed.clone()], [kept.clone()]] }),
    )
    .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{parent}"), json!({}))
        .await;
    assert!(get(kept.clone()).await["order_step"].is_null());
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{parent}/restore"),
        json!({}),
    )
    .await;
    assert_eq!(get(trashed.clone()).await["order_step"], 1);
    assert_eq!(get(kept.clone()).await["order_step"], 2);
    // A child the trash moved and that was trashed before its parent came
    // back returns to it on its own restore.
    t.ok(&o, "DELETE", &format!("/v1/issues/{parent}"), json!({}))
        .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{kept}"), json!({}))
        .await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{parent}/restore"),
        json!({}),
    )
    .await;
    t.ok(&o, "POST", &format!("/v1/issues/{kept}/restore"), json!({}))
        .await;
    assert_eq!(parent_of(&get(kept.clone()).await), json!(parent));
    // A child whose parent was cleared by hand after a restore stays put.
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/issues/{kept}"),
        json!({ "parent": "" }),
    )
    .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{kept}"), json!({}))
        .await;
    t.ok(&o, "POST", &format!("/v1/issues/{kept}/restore"), json!({}))
        .await;
    assert!(parent_of(&get(kept.clone()).await).is_null());
    // An order cleared before the trash stays cleared, and an order that
    // would now close a cycle does not block the restore.
    let q = t.issue("Q", json!({})).await;
    let x = t.issue("X", json!({ "parent": q })).await;
    let y = t.issue("Y", json!({ "parent": q })).await;
    let order = format!("/v1/issues/{q}/order");
    t.ok(
        &o,
        "PUT",
        &order,
        json!({ "steps": [[x.clone()], [y.clone()]] }),
    )
    .await;
    t.ok(&o, "PUT", &order, json!({ "steps": [] })).await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{q}"), json!({}))
        .await;
    t.ok(&o, "POST", &format!("/v1/issues/{q}/restore"), json!({}))
        .await;
    assert!(get(x.clone()).await["order_step"].is_null());
    t.ok(
        &o,
        "PUT",
        &order,
        json!({ "steps": [[x.clone()], [y.clone()]] }),
    )
    .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{q}"), json!({}))
        .await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{y}/relations"),
        json!({ "type": "blocks", "issue": x }),
    )
    .await;
    t.ok(&o, "POST", &format!("/v1/issues/{q}/restore"), json!({}))
        .await;
    assert_eq!(parent_of(&get(x.clone()).await), json!(q));
    assert!(get(x.clone()).await["order_step"].is_null());
    // A three-step order whose ends another relation now joins backwards.
    let r = t.issue("R", json!({})).await;
    let ks: Vec<String> = {
        let mut v = Vec::new();
        for name in ["R1", "R2", "R3"] {
            v.push(t.issue(name, json!({ "parent": r })).await);
        }
        v
    };
    t.ok(
        &o,
        "PUT",
        &format!("/v1/issues/{r}/order"),
        json!({ "steps": [[ks[0].clone()], [ks[1].clone()], [ks[2].clone()]] }),
    )
    .await;
    t.ok(&o, "DELETE", &format!("/v1/issues/{r}"), json!({}))
        .await;
    t.ok(
        &o,
        "POST",
        &format!("/v1/issues/{}/relations", ks[2]),
        json!({ "type": "blocks", "issue": ks[0] }),
    )
    .await;
    t.ok(&o, "POST", &format!("/v1/issues/{r}/restore"), json!({}))
        .await;
    assert_eq!(parent_of(&get(ks[1].clone()).await), json!(r));
    assert!(get(ks[1].clone()).await["order_step"].is_null());
    t.stop().await;
}

/// A status filter by name folds case the same on SQLite and Postgres, so
/// a name with a non-ASCII capital finds its issues (LLM-883).
#[tokio::test(flavor = "multi_thread")]
async fn status_filters_fold_non_ascii_case() {
    let t = T::new().await;
    let o = owner();
    t.ok(
        &o,
        "POST",
        "/v1/teams/ABC/statuses",
        json!({ "name": "Écrit", "type": "started" }),
    )
    .await;
    t.issue("A", json!({ "status": "Écrit" })).await;
    t.issue("B", json!({})).await;
    for name in ["Écrit", "écrit", "ÉCRIT", " écrit "] {
        let v = t
            .ok(
                &o,
                "POST",
                "/v1/issues/query",
                json!({ "statuses": [name] }),
            )
            .await;
        assert_eq!(v["items"].as_array().unwrap().len(), 1, "{name}: {v}");
    }
    // A saved view whose status is gone matches nothing, as before.
    t.ok(
        &o,
        "POST",
        "/v1/views",
        json!({ "name": "Gone", "query": { "statuses": ["Écrit"] } }),
    )
    .await;
    let id = t.ok(&o, "GET", "/v1/teams/ABC", json!(null)).await["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Écrit")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    t.ok(
        &o,
        "PATCH",
        &format!("/v1/statuses/{id}"),
        json!({ "name": "Done-ish" }),
    )
    .await;
    let v = t
        .ok(&o, "POST", "/v1/issues/query", json!({ "view": "Gone" }))
        .await;
    assert_eq!(v["items"].as_array().unwrap().len(), 0, "{v}");
    t.stop().await;
}

/// LLM-865: a create that names the key the new issue would take, as its
/// parent or a related issue, finds no such issue.
#[tokio::test]
async fn a_create_cannot_name_its_own_next_key() {
    let t = T::new().await;
    let o = owner();
    t.issue("One", json!({})).await;
    for extra in [
        json!({ "parent": "ABC-2" }),
        json!({ "relations": { "blocked-by": ["ABC-2"] } }),
    ] {
        let mut body = json!({ "title": "Child" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap());
        assert_eq!(t.err(&o, "POST", "/v1/issues", body).await, "not_found");
    }
    // A real parent still works, and the next key is still free.
    let child = t.issue("Child", json!({ "parent": "ABC-1" })).await;
    assert_eq!(child, "ABC-2");
    t.stop().await;
}

/// A one-pixel PNG, followed by `tail`, so each test image has its own hash.
fn png(tail: &[u8]) -> Vec<u8> {
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        .unwrap();
    bytes.extend_from_slice(tail);
    bytes
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// LLM-976: an uploaded image is stored by its hash, attached to its issue
/// under a free name, and served with the type its bytes have.
#[tokio::test]
async fn an_uploaded_image_is_attached_and_served() {
    let t = T::new().await;
    let o = owner();
    let k = t.issue("Broken login", json!({})).await;
    let images = format!("/v1/issues/{k}/images");
    let first = png(b"1");
    let a = t
        .ok(&o, "POST", &images, json!({ "data": b64(&first) }))
        .await;
    assert_eq!(a["title"], "image-1.png", "{a}");
    assert_eq!(a["kind"], "file");
    assert_eq!(
        a["metadata"],
        json!({ "mime": "image/png", "size": first.len() })
    );
    let url = a["url"].as_str().unwrap();
    assert!(url.starts_with("/v1/files/"), "{a}");

    let res = t.http.get(format!("{}{url}", t.url)).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/png");
    assert_eq!(res.bytes().await.unwrap().to_vec(), first);

    // The next image gets the next number. The same bytes again keep their
    // attachment, whatever name comes with them.
    let b = t
        .ok(&o, "POST", &images, json!({ "data": b64(&png(b"2")) }))
        .await;
    assert_eq!(b["title"], "image-2.png");
    let again = t
        .ok(
            &o,
            "POST",
            &images,
            json!({ "name": "other.png", "data": b64(&first) }),
        )
        .await;
    assert_eq!((&again["id"], &again["title"]), (&a["id"], &a["title"]));

    // Detaching leaves the file, so a link in the text still opens.
    let id = a["id"].as_str().unwrap();
    t.ok(&o, "DELETE", &format!("/v1/attachments/{id}"), json!(null))
        .await;
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{k}"), json!(null))
        .await;
    assert_eq!(v["attachments"].as_array().unwrap().len(), 1, "{v}");
    let res = t.http.get(format!("{}{url}", t.url)).send().await.unwrap();
    assert_eq!(res.status(), 200);

    // The activity names the image, not its hash.
    let h = t
        .ok(&o, "GET", &format!("/v1/issues/{k}/history"), json!(null))
        .await;
    assert!(
        h["activity"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["field"] == "attached" && e["new"]["title"] == "image-1.png"),
        "{h}"
    );
}

/// LLM-976: a Retina screenshot is far over axum's 2 MB default. Bytes that
/// are no image, such as an SVG with a script, and an image over the limit
/// are refused, and nothing is attached.
#[tokio::test]
async fn image_uploads_are_checked_by_their_bytes_and_size() {
    let t = T::new().await;
    let o = owner();
    let k = t.issue("Sizes", json!({})).await;
    let images = format!("/v1/issues/{k}/images");
    let big = png(&vec![7; 8 * 1024 * 1024]);
    t.ok(
        &o,
        "POST",
        &images,
        json!({ "name": "big.png", "data": b64(&big) }),
    )
    .await;
    let over = png(&vec![7; 20 * 1024 * 1024]);
    for (data, says) in [
        (b64(b"<svg onload=\"alert(1)\"/>"), "not a PNG"),
        ("not base64!".to_string(), "not base64"),
        (b64(&over), "the limit is 20 MB"),
        ("A".repeat(65 * 1024 * 1024), "the limit is 20 MB"),
    ] {
        let (s, v) = t
            .call(
                &o,
                "POST",
                &images,
                json!({ "name": "x.png", "data": data }),
            )
            .await;
        assert_eq!(s, 422, "{says}: {v}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains(says), "{message}");
    }
    let v = t
        .ok(&o, "GET", &format!("/v1/issues/{k}"), json!(null))
        .await;
    assert_eq!(v["attachments"].as_array().unwrap().len(), 1, "{v}");
}

/// LLM-976: a new issue brings its images in the same write. A bad image
/// creates no issue.
#[tokio::test]
async fn a_new_issue_brings_its_images() {
    let t = T::new().await;
    let o = owner();
    let (s, v) = t
        .call(
            &o,
            "POST",
            "/v1/issues",
            json!({ "team": "ABC", "title": "Bad", "images": [{ "data": b64(b"text") }] }),
        )
        .await;
    assert_eq!(s, 422, "{v}");
    let v = t
        .ok(
            &o,
            "POST",
            "/v1/issues",
            json!({
                "team": "ABC",
                "title": "With images",
                "images": [
                    { "name": "a.png", "data": b64(&png(b"a")) },
                    { "name": "a.png", "data": b64(&png(&vec![1; 3 * 1024 * 1024])) },
                ],
            }),
        )
        .await;
    assert_eq!(v["key"], "ABC-1", "the refused create took no number: {v}");
    let names: Vec<&str> = v["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["title"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a.png", "a-2.png"]);
}
