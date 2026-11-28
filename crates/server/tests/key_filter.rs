//! LLM-644: a query by keys, which the app sends for every burst of live
//! events, costs the same statements for forty keys as for one. Its own
//! test binary, so no other test moves the statement counter.

use std::sync::atomic::Ordering;

use llmtodo_server::store::backend::STATEMENTS;
use serde_json::{Value, json};

#[tokio::test]
async fn many_keys_cost_no_more_statements_than_one() {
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
    let post = |path: &str, body: Value| {
        let req = http.post(format!("{url}{path}")).json(&body);
        async move {
            let res = req.send().await.unwrap();
            assert!(res.status().is_success(), "{}", res.status());
            res.json::<Value>().await.unwrap()
        }
    };
    post("/v1/teams", json!({ "key": "ALX", "name": "Alex" })).await;
    let mut keys = Vec::new();
    for n in 0..40 {
        let issue = post("/v1/issues", json!({ "title": format!("Task {n}") })).await;
        keys.push(issue["key"].as_str().unwrap().to_string());
    }
    let first_id = post("/v1/issues/query", json!({ "keys": [keys[0]] })).await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let statements = |body: Value| {
        let page = post("/v1/issues/query", body);
        async move {
            let before = STATEMENTS.load(Ordering::SeqCst);
            let page = page.await;
            (STATEMENTS.load(Ordering::SeqCst) - before, page)
        }
    };
    let (one, page) = statements(json!({ "keys": [keys[0]] })).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    // An ID alone, and only unknown keys.
    let (_, page) = statements(json!({ "keys": [first_id] })).await;
    assert_eq!(page["items"][0]["key"], keys[0].as_str());
    let (_, page) = statements(json!({ "keys": ["ALX-999"] })).await;
    assert!(page["items"].as_array().unwrap().is_empty());
    // Every key, one that names no issue, and an issue ID, which a key
    // list may hold too.
    // The first issue comes by its ID alone, so the ID path counts.
    let mut many: Vec<Value> = keys[1..].iter().map(|k| json!(k)).collect();
    many.push(json!("ALX-999"));
    many.push(json!(first_id));
    let (forty, page) = statements(json!({ "keys": many, "limit": 100 })).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 40);
    assert_eq!(
        forty, one,
        "forty keys ran {forty} statements, one key {one}"
    );

    running.stop().await.unwrap();
}
