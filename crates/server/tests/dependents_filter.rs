//! LLM-648: `dependents_of` finds what `depends_on` and `closed_blockers_of`
//! find for each of its keys, in one query that costs the same statements
//! for twenty keys as for one. Its own test binary, so no other test moves
//! the statement counter.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use llmtodo_server::store::backend::STATEMENTS;
use serde_json::{Value, json};

#[tokio::test]
async fn dependents_of_many_keys_matches_each_key_and_costs_one() {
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
    let url = running.url();
    let http = reqwest::Client::new();
    let send = |method: reqwest::Method, path: &str, body: Value| {
        let req = http.request(method, format!("{url}{path}")).json(&body);
        async move {
            let res = req.send().await.unwrap();
            assert!(res.status().is_success(), "{}", res.status());
            res.json::<Value>().await.unwrap()
        }
    };
    let post = |path: &str, body: Value| send(reqwest::Method::POST, path, body);
    let issue = async |title: String, blocked_by: Vec<&str>| -> String {
        let body = json!({ "title": title, "relations": { "blocked-by": blocked_by } });
        post("/v1/issues", body).await["key"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let done = async |key: &str| {
        send(
            reqwest::Method::PATCH,
            &format!("/v1/issues/{key}"),
            json!({ "status": "Done" }),
        )
        .await;
    };
    post("/v1/teams", json!({ "key": "ALX", "name": "Alex" })).await;

    // Each start waits for a closed task and has an open task waiting for
    // it. The first start's dependent has a dependent of its own.
    let mut starts = Vec::new();
    for n in 0..20 {
        let closed = issue(format!("Closed {n}"), vec![]).await;
        let start = issue(format!("Start {n}"), vec![&closed]).await;
        let dependent = issue(format!("Dependent {n}"), vec![&start]).await;
        if n == 0 {
            issue("Second level".into(), vec![&dependent]).await;
        }
        done(&closed).await;
        starts.push(start);
    }
    // A trashed start sits outside the graph. Its edges still count.
    let closed = issue("Trashed's blocker".into(), vec![]).await;
    let trashed = issue("Trashed".into(), vec![&closed]).await;
    issue("Trashed's dependent".into(), vec![&trashed]).await;
    done(&closed).await;
    send(
        reqwest::Method::DELETE,
        &format!("/v1/issues/{trashed}"),
        json!({}),
    )
    .await;
    let first_id = post("/v1/issues/query", json!({ "keys": [starts[0]] })).await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let keys_of = |page: &Value| -> BTreeSet<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_string())
            .collect()
    };
    // What the two filters find, key by key.
    let mut each = BTreeSet::new();
    for key in starts.iter().chain([&trashed]) {
        for filter in ["depends_on", "closed_blockers_of"] {
            let page = post("/v1/issues/query", json!({ filter: key, "limit": 500 })).await;
            each.extend(keys_of(&page));
        }
    }
    // 20 closed and 20 open, one more level, and the trashed start's two.
    assert_eq!(each.len(), 43, "{each:?}");

    let statements = |body: Value| {
        let page = post("/v1/issues/query", body);
        async move {
            let before = STATEMENTS.load(Ordering::SeqCst);
            let page = page.await;
            (STATEMENTS.load(Ordering::SeqCst) - before, page)
        }
    };
    // An unknown key, an issue ID in place of a key, and the trashed start.
    let mut many: Vec<Value> = starts[1..].iter().map(|k| json!(k)).collect();
    many.extend([json!("ALX-999"), json!(first_id), json!(trashed)]);
    let (_, page) = statements(json!({ "dependents_of": many, "limit": 500 })).await;
    assert_eq!(keys_of(&page), each);

    // Only unknown keys find nothing.
    let (_, page) = statements(json!({ "dependents_of": ["ALX-999"] })).await;
    assert!(page["items"].as_array().unwrap().is_empty());

    // Starts in the graph: twenty cost what one does.
    let (one, page) = statements(json!({ "dependents_of": [starts[0]] })).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 3);
    let (twenty, _) = statements(json!({ "dependents_of": starts, "limit": 500 })).await;
    assert_eq!(
        twenty, one,
        "twenty keys ran {twenty} statements, one key {one}"
    );
    // A trashed start costs one more statement, however many come with it.
    let (one_trashed, _) =
        statements(json!({ "dependents_of": [starts[0], trashed], "limit": 500 })).await;
    let (all_trashed, _) = statements(json!({ "dependents_of": many, "limit": 500 })).await;
    assert_eq!(all_trashed, one_trashed);
    assert_eq!(one_trashed, one + 1);

    running.stop().await.unwrap();
}
