//! LLM-141: a seeded data set where every value the CLI and the app show is
//! known, checked against what the API returns. It runs on SQLite, and on
//! Postgres when `LLMTODO_TEST_POSTGRES_URL` is set, so the SQL of both
//! backends stays checked.
//!
//! The values: depth, open blockers and held closed tasks; children; open
//! owner questions and the question list; cost and active time per issue,
//! per session and in the usage report; completion times; and the number
//! of issues that common filters keep.

use base64::Engine;
use llmtodo_api_types::*;
use serde_json::{Value, json};

struct T {
    url: String,
    http: reqwest::Client,
    running: Option<llmtodo_server::Running>,
    _dir: tempfile::TempDir,
}

fn owner() -> ClientContext {
    ClientContext {
        session_id: Some("owner-session".into()),
        ..Default::default()
    }
}

/// An agent session that reports its transcript's cumulative usage and
/// active time, as the CLI does on each write.
fn agent(session: &str, usage: Value, seconds: u64) -> ClientContext {
    ClientContext {
        actor: ActorInput {
            kind: ActorKind::Agent,
            name: None,
            harness: Some("claude-code".into()),
            model: Some("opus-5.5".into()),
            effort: Some("high".into()),
        },
        session_id: Some(session.into()),
        transcript_path: Some(format!("/tmp/values-{session}.jsonl")),
        usage: Some(serde_json::from_value(usage).unwrap()),
        active_seconds: Some(seconds),
        ..Default::default()
    }
}

impl T {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let running = llmtodo_server::start(llmtodo_server::Config {
            data_dir: dir.path().to_path_buf(),
            port: 0,
            host: None,
            github_poll: false,
            offline_copy: false,
            database: llmtodo_server::test_database(dir.path()).await,
        })
        .await
        .unwrap();
        let t = T {
            url: running.url(),
            http: reqwest::Client::new(),
            running: Some(running),
            _dir: dir,
        };
        t.ok(
            &owner(),
            "POST",
            "/v1/teams",
            json!({ "key": "ABC", "name": "Acme" }),
        )
        .await;
        t.ok(
            &owner(),
            "POST",
            "/v1/projects",
            json!({ "name": "P", "slug": "p", "teams": ["ABC"] }),
        )
        .await;
        t
    }

    async fn ok(&self, who: &ClientContext, method: &str, path: &str, body: Value) -> Value {
        let ctx = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(who).unwrap());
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
        let v: Value = res.json().await.unwrap_or(Value::Null);
        assert!(status < 300, "{method} {path} -> {status}: {v}");
        v
    }

    async fn create(&self, title: &str, extra: Value) -> String {
        let mut body = json!({ "title": title, "project": "p" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        self.ok(&owner(), "POST", "/v1/issues", body).await["key"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn view(&self, key: &str) -> Value {
        self.ok(&owner(), "GET", &format!("/v1/issues/{key}"), Value::Null)
            .await
    }

    async fn patch(&self, who: &ClientContext, key: &str, body: Value) -> Value {
        self.ok(who, "PATCH", &format!("/v1/issues/{key}"), body)
            .await
    }

    async fn blocked_by(&self, key: &str, blocker: &str) {
        self.ok(
            &owner(),
            "POST",
            &format!("/v1/issues/{key}/relations"),
            json!({ "type": "blocked-by", "issue": blocker }),
        )
        .await;
    }

    /// The keys the query keeps, in key order.
    async fn keys(&self, query: Value) -> Vec<String> {
        let page = self.ok(&owner(), "POST", "/v1/issues/query", query).await;
        let mut keys: Vec<String> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_string())
            .collect();
        keys.sort_by_key(|k| k.rsplit('-').next().unwrap().parse::<u32>().unwrap());
        keys
    }

    /// Each issue's `(depth, open blocker keys, has_open_dependents)`, as
    /// the list gives them.
    async fn deps(&self, keys: &[&str]) -> Vec<(u64, Vec<String>, bool)> {
        let page = self
            .ok(
                &owner(),
                "POST",
                "/v1/issues/query",
                json!({ "keys": keys }),
            )
            .await;
        let items = page["items"].as_array().unwrap();
        keys.iter()
            .map(|k| {
                let i = items.iter().find(|i| i["key"] == *k).unwrap();
                (
                    i["depth"].as_u64().unwrap(),
                    i["open_blockers"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|b| b["key"].as_str().unwrap().to_string())
                        .collect(),
                    i["has_open_dependents"].as_bool().unwrap(),
                )
            })
            .collect()
    }

    async fn stop(mut self) {
        self.running.take().unwrap().stop().await.unwrap();
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[tokio::test(flavor = "multi_thread")]
async fn every_shown_value_matches_the_seeded_data() {
    let t = T::new().await;
    let map = t.create("Map", json!({})).await;
    let a = t.create("A", json!({ "parent": map })).await;
    let b = t.create("B", json!({ "parent": map })).await;
    let c = t.create("C", json!({ "parent": map })).await;
    let d = t
        .create("D", json!({ "parent": map, "priority": "high" }))
        .await;
    let (a, b, c, d) = (a.as_str(), b.as_str(), c.as_str(), d.as_str());

    // Children, in key order.
    let children: Vec<String> = t.view(&map).await["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(children, [a, b, c, d]);

    // A waits for B, B for C, D for C.
    t.blocked_by(a, b).await;
    t.blocked_by(b, c).await;
    t.blocked_by(d, c).await;
    let s = |k: &[&str]| k.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    assert_eq!(
        t.deps(&[a, b, c, d]).await,
        [
            (2, s(&[b]), false),
            (1, s(&[c]), false),
            (0, s(&[]), false),
            (1, s(&[c]), false),
        ]
    );

    // Owner questions: one answered, one open.
    let questions = "Body.\n\n+++ Owner questions\n### Q1. First?\n\n**Answer:** yes\n\n### Q2. Second?\n\n- a) One\n- b) Two\n\n**Answer:**\n+++\n";
    t.patch(&owner(), a, json!({ "body": questions, "force": true }))
        .await;
    assert_eq!(t.view(a).await["open_questions"], 1);
    let open = t.ok(&owner(), "GET", "/v1/questions", Value::Null).await;
    let listed: Vec<(String, u64)> = open["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| {
            (
                q["key"].as_str().unwrap().to_string(),
                q["number"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(listed, [(a.to_string(), 2)]);

    // Usage. Session s1 reports opus usage and 100 s while it writes A,
    // s2 reports sonnet usage and 50 s on A, then s1 moves to D with more.
    let opus = |req: u64, input: u64, output: u64, read: u64| {
        json!({ "claude-opus-5-5": {
            "requests": req, "input": input, "output": output,
            "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": read } })
    };
    let sonnet = json!({ "claude-sonnet-5-5": {
        "requests": 1, "input": 2000, "output": 100,
        "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": 0 } });
    t.patch(
        &agent("s1", opus(2, 1000, 500, 10_000), 100),
        a,
        json!({ "priority": "low" }),
    )
    .await;
    t.patch(&agent("s2", sonnet, 50), a, json!({ "priority": "medium" }))
        .await;
    t.patch(
        &agent("s1", opus(3, 1500, 600, 20_000), 160),
        d,
        json!({ "priority": "urgent" }),
    )
    .await;
    // List prices per million: opus 4 in, 20 out, 0.20 read; sonnet 2 in,
    // 10 out. A: opus (1000*4 + 500*20 + 10000*0.2) / 1e6 = 0.016, sonnet
    // (2000*2 + 100*10) / 1e6 = 0.005. D: opus (500*4 + 100*20 +
    // 10000*0.2) / 1e6 = 0.006.
    let va = t.view(a).await;
    assert!(close(va["cost_usd"].as_f64().unwrap(), 0.021), "{va}");
    assert_eq!(va["active_seconds"], 150);
    assert_eq!(va["usage"]["requests"], 3);
    assert_eq!(
        va["usage"]["total_tokens"],
        1000 + 500 + 10_000 + 2000 + 100
    );
    let session = |v: &Value, id: &str| {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == id)
            .cloned()
            .unwrap()
    };
    let s1 = session(&va, "s1");
    assert!(close(s1["usage"]["cost_usd"].as_f64().unwrap(), 0.016));
    assert_eq!(s1["active_seconds"], 100);
    assert_eq!(s1["actor"]["name"], "claude-code/opus-5.5/high");
    let s2 = session(&va, "s2");
    assert!(close(s2["usage"]["cost_usd"].as_f64().unwrap(), 0.005));
    assert_eq!(s2["active_seconds"], 50);
    let vd = t.view(d).await;
    assert!(close(vd["cost_usd"].as_f64().unwrap(), 0.006), "{vd}");
    assert_eq!(vd["active_seconds"], 60);
    assert_eq!(session(&vd, "s1")["active_seconds"], 60);

    let report = t
        .ok(&owner(), "GET", "/v1/usage?project=p", Value::Null)
        .await;
    assert!(close(report["total"]["cost_usd"].as_f64().unwrap(), 0.027));
    assert_eq!(report["total"]["requests"], 4);
    assert_eq!(report["total_active_seconds"], 210);
    let order: Vec<&str> = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(order, [a, d], "the most expensive first");
    let by_session = t
        .ok(&owner(), "GET", "/v1/usage?session=s2", Value::Null)
        .await;
    assert!(close(
        by_session["total"]["cost_usd"].as_f64().unwrap(),
        0.005
    ));
    assert_eq!(by_session["total_active_seconds"], 50);

    // C is done: its completion time is set, the chains behind it shorten,
    // and it stays held while B and D wait for it.
    let done = t.patch(&owner(), c, json!({ "status": "Done" })).await;
    assert!(done["completed_at"].is_string());
    assert_eq!(
        t.deps(&[a, b, c, d]).await,
        [
            (1, s(&[b]), false),
            (0, s(&[]), false),
            (0, s(&[]), true),
            (0, s(&[]), false),
        ]
    );
    assert_eq!(
        t.keys(json!({ "projects": ["p"], "open": true })).await,
        [map.as_str(), a, b, d]
    );
    assert_eq!(
        t.keys(json!({ "projects": ["p"], "status_types": ["completed"] }))
            .await,
        [c]
    );
    assert_eq!(
        t.keys(json!({ "projects": ["p"], "statuses": ["Done"], "open": false }))
            .await,
        [c]
    );

    // B goes to the Trash: A waits for nothing, and D still holds C.
    t.ok(&owner(), "DELETE", &format!("/v1/issues/{b}"), Value::Null)
        .await;
    assert_eq!(
        t.deps(&[a, c, d]).await,
        [(0, s(&[]), false), (0, s(&[]), true), (0, s(&[]), false)]
    );
    // D is done: nothing open waits for C any more.
    t.patch(&owner(), d, json!({ "status": "Done" })).await;
    assert_eq!(t.deps(&[c]).await, [(0, s(&[]), false)]);

    // A closed issue's questions leave the question list.
    t.patch(&owner(), a, json!({ "status": "Canceled" })).await;
    let open = t.ok(&owner(), "GET", "/v1/questions", Value::Null).await;
    assert_eq!(open["items"], json!([]));

    // Reopened, C loses its completion time.
    let reopened = t.patch(&owner(), c, json!({ "status": "Todo" })).await;
    assert!(reopened["completed_at"].is_null(), "{reopened}");
    t.stop().await;
}
