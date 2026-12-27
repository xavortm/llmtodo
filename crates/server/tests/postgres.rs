//! Tests for the shared Postgres backend (LLM-450). They run only when
//! `LLMTODO_TEST_POSTGRES_URL` is set, for example against the database in
//! `compose.yaml`:
//!
//! ```sh
//! docker compose up -d --wait postgres
//! LLMTODO_TEST_POSTGRES_URL=postgres://llmtodo:llmtodo@127.0.0.1:54329/llmtodo \
//!     cargo test -p llmtodo-server --test postgres
//! ```
//!
//! Every other server test also runs on Postgres with that variable set.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use llmtodo_api_types::*;
use llmtodo_server::store::backend::{self, Pool};
use serde_json::{Value, json};

fn admin_url() -> Option<String> {
    std::env::var("LLMTODO_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
}

macro_rules! needs_postgres {
    ($admin:ident) => {
        let Some($admin) = admin_url() else {
            eprintln!("skipped: set LLMTODO_TEST_POSTGRES_URL to run the Postgres tests");
            return;
        };
        let _ = &$admin;
    };
}

/// One server on a shared database, with its own data folder.
struct Server {
    url: String,
    http: reqwest::Client,
    running: llmtodo_server::Running,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start(db_url: &str, host: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let running = llmtodo_server::start(llmtodo_server::Config {
            data_dir: dir.path().to_path_buf(),
            port: 0,
            host: Some(host.into()),
            github_poll: false,
            offline_copy: false,
            database: llmtodo_server::Database::Postgres {
                url: db_url.to_string(),
            },
        })
        .await
        .unwrap();
        Server {
            url: running.url(),
            http: reqwest::Client::new(),
            running,
            _dir: dir,
        }
    }

    async fn call(
        &self,
        who: &ClientContext,
        method: &str,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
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
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (s, v) = self.call(&owner(), method, path, body).await;
        assert!(s < 300, "{method} {path} -> {s}: {v}");
        v
    }

    async fn issue(&self, title: &str) -> String {
        self.ok(
            "POST",
            "/v1/issues",
            json!({ "title": title, "estimate_minutes": 5, "estimate_cost_usd": 1.0 }),
        )
        .await["key"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn stop(self) {
        self.running.stop().await.unwrap();
    }
}

fn owner() -> ClientContext {
    ClientContext {
        session_id: Some("owner-session".into()),
        ..Default::default()
    }
}

fn agent(session: &str) -> ClientContext {
    ClientContext {
        actor: ActorInput {
            kind: ActorKind::Agent,
            name: None,
            harness: Some("claude-code".into()),
            model: Some("opus-5.5".into()),
            effort: Some("high".into()),
        },
        session_id: Some(session.into()),
        ..Default::default()
    }
}

/// Two servers on one fresh database, with one team.
async fn pair() -> (Server, Server) {
    let admin = admin_url().unwrap();
    let url = llmtodo_server::db::create_test_database(&admin)
        .await
        .unwrap();
    let a = Server::start(&url, "laptop-a").await;
    let b = Server::start(&url, "laptop-b").await;
    a.ok(
        "POST",
        "/v1/teams",
        json!({ "key": "LLM", "name": "llmtodo" }),
    )
    .await;
    (a, b)
}

/// Table name to its columns, without the search tables, which are FTS5
/// virtual tables on SQLite, and the bookkeeping tables.
async fn tables(pool: &Pool) -> BTreeMap<String, BTreeSet<String>> {
    let rows: Vec<(String, String)> = match pool.backend() {
        backend::Backend::Sqlite => backend::query_as(
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p
             WHERE m.type = 'table'",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
        backend::Backend::Postgres => backend::query_as(
            "SELECT table_name::text, column_name::text FROM information_schema.columns
             WHERE table_schema = current_schema() AND is_generated = 'NEVER'",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
    };
    let skip = |t: &str| {
        t.starts_with("search_fts")
            || t.starts_with("issues_trgm")
            || t.starts_with("sqlite_")
            || t == "_sqlx_migrations"
    };
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (t, c) in rows.into_iter().filter(|(t, _)| !skip(t)) {
        out.entry(t).or_default().insert(c);
    }
    out
}

/// LLM-453: both schemas hold the same tables and columns, so one set of
/// queries and row types serves both.
#[tokio::test]
async fn both_schemas_have_the_same_tables_and_columns() {
    needs_postgres!(admin);
    let dir = tempfile::tempdir().unwrap();
    let sqlite = llmtodo_server::db::open_sqlite_file(&dir.path().join("s.db"))
        .await
        .unwrap();
    let url = llmtodo_server::db::create_test_database(&admin)
        .await
        .unwrap();
    let pg = llmtodo_server::db::open_postgres(&url, None).await.unwrap();
    assert_eq!(tables(&sqlite).await, tables(&pg).await);
}

/// LLM-457: two servers on one database claim one task at the same moment.
/// Exactly one wins, and the other hears that the claim is held.
#[tokio::test]
async fn two_servers_claim_one_task_and_one_wins() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    for round in 0..5 {
        let k = a.issue(&format!("Contested {round}")).await;
        let path = format!("/v1/issues/{k}/claim");
        let (who_a, who_b) = (agent(&format!("a-{round}")), agent(&format!("b-{round}")));
        let (ra, rb) = tokio::join!(
            a.call(&who_a, "POST", &path, json!({})),
            b.call(&who_b, "POST", &path, json!({})),
        );
        let wins = [ra.0, rb.0].iter().filter(|s| **s < 300).count();
        assert_eq!(wins, 1, "round {round}: {ra:?} {rb:?}");
        let loser = if ra.0 < 300 { &rb.1 } else { &ra.1 };
        assert_eq!(loser["error"]["code"], "claim_held", "{loser}");
    }
    a.stop().await;
    b.stop().await;
}

/// LLM-457: issues created on two servers at once never share a key.
#[tokio::test]
async fn two_servers_create_issues_with_unique_keys() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    let mut tasks = Vec::new();
    for n in 0..10 {
        let (a_url, b_url) = (a.url.clone(), b.url.clone());
        tasks.push(tokio::spawn(async move {
            let url = if n % 2 == 0 { a_url } else { b_url };
            let res = reqwest::Client::new()
                .post(format!("{url}/v1/issues"))
                .json(&json!({ "title": format!("Task {n}") }))
                .send()
                .await
                .unwrap();
            assert!(res.status().is_success());
            res.json::<Value>().await.unwrap()["key"]
                .as_str()
                .unwrap()
                .to_string()
        }));
    }
    let mut keys = BTreeSet::new();
    for t in tasks {
        assert!(keys.insert(t.await.unwrap()), "a key repeated");
    }
    assert_eq!(keys.len(), 10);
    a.stop().await;
    b.stop().await;
}

async fn next_event(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("an event within 10 seconds")
            .unwrap()
            .unwrap();
        if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "event" {
                return v;
            }
        }
    }
}

/// LLM-459: a write on one server reaches a live client of the other, in
/// seq order with no gap.
#[tokio::test]
async fn a_write_on_one_server_reaches_live_clients_of_the_other() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    let ws_url = format!("{}/v1/ws", b.url.replacen("http://", "ws://", 1));
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    let k = a.issue("Made on laptop A").await;
    let first = next_event(&mut ws).await;
    assert_eq!(first["event"]["issue"], k);
    let mut last = first["event"]["seq"].as_i64().unwrap();

    // Writes on both servers, interleaved: B's client hears all of them.
    for n in 0..6 {
        let s = if n % 2 == 0 { &a } else { &b };
        s.ok(
            "PATCH",
            &format!("/v1/issues/{k}"),
            json!({ "title": format!("Title {n}") }),
        )
        .await;
    }
    let mut titles = Vec::new();
    while titles.len() < 6 {
        let e = next_event(&mut ws).await;
        let seq = e["event"]["seq"].as_i64().unwrap();
        assert!(seq > last, "seq {seq} after {last}");
        last = seq;
        if e["event"]["field"] == "title" {
            titles.push(e["event"]["new"].as_str().unwrap().to_string());
        }
    }
    let want: Vec<String> = (0..6).map(|n| format!("Title {n}")).collect();
    assert_eq!(titles, want);
    a.stop().await;
    b.stop().await;
}

/// LLM-460: a backup of a Postgres database is a SQLite file with the same
/// rows, which a SQLite server can open.
#[tokio::test]
async fn a_postgres_backup_is_a_sqlite_file_with_every_row() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    b.stop().await;
    for n in 0..3 {
        a.issue(&format!("Kept {n}")).await;
    }
    let path = a.ok("POST", "/v1/server/backup", json!({})).await["path"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(path.ends_with(".db"), "{path}");
    let copy = llmtodo_server::db::open_sqlite_file(std::path::Path::new(&path))
        .await
        .unwrap();
    let n: i64 = backend::query_scalar("SELECT count(*) FROM issues")
        .fetch_one(&copy)
        .await
        .unwrap();
    assert_eq!(n, 3);
    let found: i64 =
        backend::query_scalar("SELECT count(*) FROM search_fts WHERE search_fts MATCH '\"kept\"'")
            .fetch_one(&copy)
            .await
            .unwrap();
    assert_eq!(found, 3, "the copy's search tables are filled");
    copy.close().await;
    a.stop().await;
}

/// A backup copies labels that share a name with a label of another group,
/// or with a group. Written without their groups first, they clashed in
/// `labels_name`, and the backup failed.
#[tokio::test]
async fn a_postgres_backup_keeps_same_named_labels_of_different_groups() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    b.stop().await;
    for body in [
        json!({ "name": "Area", "is_group": true }),
        json!({ "name": "Package", "is_group": true }),
        json!({ "name": "ui", "group": "Area" }),
        json!({ "name": "UI", "group": "Package" }),
        json!({ "name": "app", "group": "Area" }),
        json!({ "name": "App", "is_group": true }),
    ] {
        a.ok("POST", "/v1/labels", body).await;
    }
    let path = a.ok("POST", "/v1/server/backup", json!({})).await["path"]
        .as_str()
        .unwrap()
        .to_string();
    let copy = llmtodo_server::db::open_sqlite_file(std::path::Path::new(&path))
        .await
        .unwrap();
    let mut rows: Vec<(String, Option<String>)> = backend::query_as(
        "SELECT l.name, g.name FROM labels l LEFT JOIN labels g ON g.id = l.group_id",
    )
    .fetch_all(&copy)
    .await
    .unwrap();
    rows.sort();
    let want: Vec<(String, Option<String>)> = vec![
        ("App".into(), None),
        ("Area".into(), None),
        ("Package".into(), None),
        ("UI".into(), Some("Package".into())),
        ("app".into(), Some("Area".into())),
        ("ui".into(), Some("Area".into())),
    ];
    assert_eq!(rows, want);
    copy.close().await;
    a.stop().await;
}

/// A Linear import writes labels as Linear has them, so a group can sit
/// inside a group. A backup still copies a label whose group comes after it,
/// in a later page of the copy.
#[tokio::test]
async fn a_postgres_backup_copies_a_label_in_a_nested_group() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    b.stop().await;
    let pool = a.running.state.pool();
    // The child's ID sorts first among the labels in a group, and 400 more
    // labels push its group into the next page of the copy.
    for (id, name, group, is_group) in [
        ("label-z-top", "Top", None, 1i64),
        ("label-n-nested", "Nested", Some("label-z-top"), 1),
        ("label-a-child", "child", Some("label-n-nested"), 0),
    ] {
        backend::query(
            "INSERT INTO labels (id, name, group_id, is_group, color, created_at)
             VALUES (?, ?, ?, ?, '#8b8d98', '2026-12-09T00:00:00Z')",
        )
        .bind(id)
        .bind(name)
        .bind(group)
        .bind(is_group)
        .execute(&pool)
        .await
        .unwrap();
    }
    backend::query(
        "INSERT INTO labels (id, name, group_id, is_group, color, created_at)
         SELECT 'label-f-' || lpad(n::text, 3, '0'), 'filler ' || n, 'label-z-top', 0,
                '#8b8d98', '2026-12-09T00:00:00Z'
         FROM generate_series(1, 400) AS n",
    )
    .execute(&pool)
    .await
    .unwrap();
    drop(pool);
    let path = a.ok("POST", "/v1/server/backup", json!({})).await["path"]
        .as_str()
        .unwrap()
        .to_string();
    let copy = llmtodo_server::db::open_sqlite_file(std::path::Path::new(&path))
        .await
        .unwrap();
    let group: Option<String> =
        backend::query_scalar("SELECT group_id FROM labels WHERE id = 'label-a-child'")
            .fetch_one(&copy)
            .await
            .unwrap();
    assert_eq!(group.as_deref(), Some("label-n-nested"));
    copy.close().await;
    a.stop().await;
}

/// LLM-458: a file one server stored is served by the other, from the
/// shared database.
#[tokio::test]
async fn a_file_stored_through_one_server_is_served_by_the_other() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    let bytes = b"\x89PNG not really".to_vec();
    let hash = "ab".repeat(32);
    let mut c = a.running.state.pool().acquire().await.unwrap();
    llmtodo_server::store::files::insert(
        &mut c,
        &hash,
        Some("image/png".into()),
        bytes.len() as i64,
        Some("https://uploads.linear.app/x.png"),
        Some(bytes.clone()),
    )
    .await
    .unwrap();
    drop(c);
    let res = b
        .http
        .get(format!("{}/v1/files/{hash}", b.url))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/png");
    assert_eq!(res.bytes().await.unwrap().to_vec(), bytes);
    a.stop().await;
    b.stop().await;
}

/// LLM-460: one server at a time holds a job lock, such as the GitHub
/// poll's, and another takes it once the first lets go.
#[tokio::test]
async fn one_server_holds_a_job_lock_at_a_time() {
    needs_postgres!(admin);
    let (a, b) = pair().await;
    let (pa, pb) = (a.running.state.pool(), b.running.state.pool());
    let held = pa.try_job_lock(42).await.unwrap();
    assert!(held.is_some());
    assert!(pb.try_job_lock(42).await.unwrap().is_none());
    // Dropping the guard closes its connection. Postgres frees the lock as
    // it sees the close.
    drop(held);
    let mut taken = None;
    for _ in 0..50 {
        taken = pb.try_job_lock(42).await.unwrap();
        if taken.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(taken.is_some(), "the lock never freed");
    drop(taken);
    a.stop().await;
    b.stop().await;
}

/// Every row of every table on a SQLite pool, as text, sorted, without the
/// laptop handoff settings, which stay with their file.
async fn sqlite_rows(pool: &Pool) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<String> = backend::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         AND name NOT LIKE 'search_fts%' AND name NOT LIKE 'issues_trgm%'
         AND name NOT IN ('_sqlx_migrations', 'search_rows', 'dep_graph_token')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = BTreeMap::new();
    for t in tables {
        let cols: Vec<String> = backend::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(&t)
            .fetch_all(pool)
            .await
            .unwrap();
        let expr = cols
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let filter = if t == "settings" {
            " WHERE key NOT LIKE 'sync%'"
        } else {
            ""
        };
        let mut rows: Vec<String> =
            backend::query_scalar(llmtodo_server::sql!("SELECT {expr} FROM {t}{filter}"))
                .fetch_all(pool)
                .await
                .unwrap();
        rows.sort();
        out.insert(t, rows);
    }
    out
}

/// LLM-462: a workspace copied from SQLite to Postgres and back keeps every
/// row of every table, with the same IDs, keys and seqs, and the copy on
/// Postgres keeps working: new seqs follow the copied ones, and search
/// finds the copied text.
#[tokio::test]
async fn a_round_trip_through_postgres_keeps_every_row() {
    needs_postgres!(admin);
    // A SQLite server with a bit of everything.
    let dir = tempfile::tempdir().unwrap();
    let running = llmtodo_server::start(llmtodo_server::Config {
        data_dir: dir.path().to_path_buf(),
        port: 0,
        host: None,
        github_poll: false,
        offline_copy: false,
        database: llmtodo_server::Database::Sqlite,
    })
    .await
    .unwrap();
    let s = Server {
        url: running.url(),
        http: reqwest::Client::new(),
        running,
        _dir: tempfile::tempdir().unwrap(),
    };
    s.ok(
        "POST",
        "/v1/teams",
        json!({ "key": "LLM", "name": "llmtodo" }),
    )
    .await;
    s.ok(
        "POST",
        "/v1/labels",
        json!({ "name": "Area", "is_group": true }),
    )
    .await;
    s.ok(
        "POST",
        "/v1/labels",
        json!({ "name": "server", "group": "Area" }),
    )
    .await;
    let parent = s.issue("Parent epic").await;
    let child = s
        .ok(
            "POST",
            "/v1/issues",
            json!({ "title": "Child task", "description": "Searchable zebra text.",
                    "estimate_minutes": 5, "estimate_cost_usd": 1.0 }),
        )
        .await["key"]
        .as_str()
        .unwrap()
        .to_string();
    s.ok(
        "PATCH",
        &format!("/v1/issues/{child}"),
        json!({ "parent": parent, "labels": ["Area/server"] }),
    )
    .await;
    // The parent points at a later issue, so the copy needs its second pass.
    let later = s.issue("Made later").await;
    s.ok(
        "PATCH",
        &format!("/v1/issues/{parent}"),
        json!({ "parent": later }),
    )
    .await;
    s.ok(
        "POST",
        &format!("/v1/issues/{child}/relations"),
        json!({ "type": "blocked-by", "issue": parent }),
    )
    .await;
    s.ok(
        "POST",
        &format!("/v1/issues/{child}/comments"),
        json!({ "body": "A comment." }),
    )
    .await;
    let (code, v) = s
        .call(
            &agent("copy-agent"),
            "POST",
            &format!("/v1/issues/{child}/claim"),
            json!({}),
        )
        .await;
    assert!(code < 300, "{v}");
    let src = s.running.state.pool();
    let before = sqlite_rows(&src).await;
    let max_seq: i64 = backend::query_scalar("SELECT max(seq) FROM activity")
        .fetch_one(&src)
        .await
        .unwrap();
    s.stop().await;

    // SQLite to Postgres.
    let src = llmtodo_server::db::open(dir.path()).await.unwrap();
    let url = llmtodo_server::db::create_test_database(&admin)
        .await
        .unwrap();
    let pg = llmtodo_server::db::open_postgres(&url, None).await.unwrap();
    llmtodo_server::db::copy_database(&src, &pg, Some(&dir.path().join("files")), false)
        .await
        .unwrap();
    let again = llmtodo_server::db::copy_database(&src, &pg, None, false).await;
    assert!(
        again.unwrap_err().to_string().contains("--replace"),
        "a second copy needs --replace"
    );
    src.close().await;
    pg.close().await;

    // The Postgres copy works as a server.
    let b = Server::start(&url, "laptop-b").await;
    let found = b
        .ok("POST", "/v1/issues/query", json!({ "text": "zebra" }))
        .await;
    assert_eq!(found["items"][0]["key"], child, "{found}");
    // Back into a new SQLite file, before anything else writes.
    let back_dir = tempfile::tempdir().unwrap();
    let back = llmtodo_server::db::open_sqlite_file(&back_dir.path().join("llmtodo.db"))
        .await
        .unwrap();
    llmtodo_server::db::copy_database(&b.running.state.pool(), &back, None, false)
        .await
        .unwrap();
    // New seqs follow the copied ones.
    let k = b.issue("After the move").await;
    let page = b
        .ok(
            "GET",
            &format!("/v1/activity?after_seq={max_seq}"),
            Value::Null,
        )
        .await;
    assert!(
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["issue"] == k.as_str()),
        "new seqs follow the copied ones: {page}"
    );
    b.stop().await;
    let after = sqlite_rows(&back).await;
    for (table, rows) in &before {
        assert_eq!(after.get(table), Some(rows), "table {table} changed");
    }
    back.close().await;
}

/// Writes the owner of `name`. A sweep from another test may drop a
/// database between its CREATE and this, but only one it would drop anyway.
async fn comment_db(c: &mut sqlx::PgConnection, name: String, owner: String) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "COMMENT ON DATABASE {name} IS 'llmtodo-test {owner}'"
    )))
    .execute(c)
    .await
    .ok();
}

async fn db_exists(c: &mut sqlx::PgConnection, name: String) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name)
        .fetch_one(c)
        .await
        .unwrap()
}

/// LLM-873: a test database goes once its test has ended: a process that no
/// longer runs, or a data folder with no marker left. A database of a
/// running test stays, and so does a folder's database in its first
/// moments, before its marker is written. Any goes after three hours. Other
/// test processes sweep too, so the test looks at which databases are left.
#[tokio::test]
async fn the_sweep_drops_databases_of_ended_tests() {
    use sqlx::Connection as _;
    needs_postgres!(admin);
    if !llmtodo_server::db::test_sweep_sees_processes() {
        eprintln!("skipped: the sweep needs ps to tell which processes run");
        return;
    }
    let marker = llmtodo_server::db::TEST_DATABASE_MARKER;
    let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
    // Above any system's highest process id, so never a live one.
    let ended_pid = u32::MAX - 1;
    // A folder's database: its marker holds the URL before the database
    // exists, so no sweep finds it without one.
    let folder = tempfile::tempdir().unwrap();
    let fresh = llmtodo_server::db::create_test_database_for(&admin, Some(folder.path()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(folder.path().join(marker)).unwrap(),
        fresh
    );
    let fresh = fresh.rsplit('/').next().unwrap().to_string();

    // Names from the past: five minutes is past the sweep's grace.
    let aged = |by: jiff::SignedDuration| {
        let t = jiff::Timestamp::now() - by;
        let ts = uuid::Timestamp::from_unix(
            uuid::NoContext,
            t.as_second() as u64,
            t.subsec_nanosecond() as u32,
        );
        format!("llmtodo_test_{}", uuid::Uuid::new_v7(ts).simple())
    };
    let old = || aged(jiff::SignedDuration::from_mins(5));
    let running = tempfile::tempdir().unwrap();
    let running_db = old();
    std::fs::write(
        running.path().join(marker),
        format!("postgres://x/{running_db}"),
    )
    .unwrap();
    let removed = tempfile::tempdir().unwrap().path().to_path_buf();
    let killed = tempfile::tempdir().unwrap();
    let killed_db = old();
    std::fs::write(
        killed.path().join(marker),
        format!("postgres://x/{killed_db}"),
    )
    .unwrap();
    // A folder whose marker now names another database.
    let moved_on = tempfile::tempdir().unwrap();
    std::fs::write(
        moved_on.path().join(marker),
        "postgres://x/llmtodo_test_other",
    )
    .unwrap();
    let me = std::process::id();
    let cases = [
        (old(), format!("pid={me}"), true),
        (old(), format!("pid={ended_pid}"), false),
        (
            running_db,
            format!("pid={me} dir={}", running.path().display()),
            true,
        ),
        (old(), format!("pid={me} dir={}", removed.display()), false),
        (
            old(),
            format!("pid={me} dir={}", moved_on.path().display()),
            false,
        ),
        // A killed run leaves its folder and marker, but not its process.
        (
            killed_db,
            format!("pid={ended_pid} dir={}", killed.path().display()),
            false,
        ),
        // Another machine's process: its ids mean nothing here, so only
        // age counts.
        (old(), format!("host=elsewhere pid={ended_pid}"), true),
        // Past three hours, even a running process's database goes.
        (
            aged(jiff::SignedDuration::from_hours(4)),
            format!("pid={}", std::process::id()),
            false,
        ),
    ];
    // A database the test expects to stay is held open, as a running
    // test's is, so that a cleanup of idle databases outside the test, such
    // as a janitor on a shared container, leaves it alone.
    let mut held = Vec::new();
    for (name, owner, kept) in &cases {
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&mut c)
            .await
            .unwrap();
        if *kept {
            let (base, query) = admin.split_once('?').unwrap_or((&admin, ""));
            let (prefix, _) = base.rsplit_once('/').unwrap();
            let url = format!("{prefix}/{name}?{query}");
            held.push(
                sqlx::PgConnection::connect(url.trim_end_matches('?'))
                    .await
                    .unwrap(),
            );
        }
        comment_db(&mut c, name.clone(), owner.clone()).await;
    }
    let grace = jiff::SignedDuration::from_mins(1);
    // A fresh database of an ended process goes at once.
    let gone = llmtodo_server::db::create_test_database(&admin)
        .await
        .unwrap();
    let gone = gone.rsplit('/').next().unwrap().to_string();
    comment_db(&mut c, gone.clone(), format!("pid={ended_pid}")).await;
    llmtodo_server::db::sweep_test_databases(&mut c, grace)
        .await
        .unwrap();
    for (name, owner, kept) in &cases {
        assert_eq!(db_exists(&mut c, name.clone()).await, *kept, "{owner}");
    }
    assert!(
        db_exists(&mut c, fresh.clone()).await,
        "a marked folder's stays"
    );
    assert!(
        !db_exists(&mut c, gone).await,
        "an ended process needs no grace"
    );

    for conn in held {
        conn.close().await.ok();
    }
    // The running test's folder goes, and its database with it.
    drop(running);
    llmtodo_server::db::sweep_test_databases(&mut c, grace)
        .await
        .unwrap();
    assert!(!db_exists(&mut c, cases[2].0.clone()).await);
    for name in [&cases[0].0, &cases[6].0, &fresh] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name}"
        )))
        .execute(&mut c)
        .await
        .unwrap();
    }
}

/// LLM-873: a test's database goes with its data folder.
#[tokio::test]
async fn a_test_database_belongs_to_its_data_folder() {
    use sqlx::Connection as _;
    needs_postgres!(admin);
    let dir = tempfile::tempdir().unwrap();
    let llmtodo_server::Database::Postgres { url } =
        llmtodo_server::test_database(dir.path()).await
    else {
        panic!("a Postgres test database");
    };
    let name = url.rsplit('/').next().unwrap().to_string();
    let mut c = sqlx::PgConnection::connect(&admin).await.unwrap();
    let comment: Option<String> = sqlx::query_scalar(
        "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = $1",
    )
    .bind(&name)
    .fetch_one(&mut c)
    .await
    .unwrap();
    let comment = comment.unwrap();
    assert!(
        comment.starts_with("llmtodo-test host=")
            && comment.ends_with(&format!(" dir={}", dir.path().display())),
        "{comment}"
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&mut c)
        .await
        .unwrap();
}

/// LLM-976: a slow upload does not keep other laptops waiting. The bytes
/// are stored before the write takes the lock that all servers share.
#[tokio::test]
async fn an_image_is_stored_before_its_write_takes_the_lock() {
    use base64::Engine as _;
    needs_postgres!(admin);
    let (a, b) = pair().await;
    let issue = a
        .ok("POST", "/v1/issues", json!({ "title": "Has an image" }))
        .await;
    let path = format!("/v1/issues/{}/images", issue["key"].as_str().unwrap());
    let stored = async || -> i64 {
        backend::query_scalar("SELECT count(*) FROM files")
            .fetch_one(&b.running.state.pool())
            .await
            .unwrap()
    };
    assert_eq!(stored().await, 0);

    // B writes, so no other write can start.
    let writing = b.running.state.pool().begin_write().await.unwrap();
    let data = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n");
    let mut upload = Box::pin(a.ok("POST", &path, json!({ "data": data })));
    let mut done = false;
    for _ in 0..100 {
        tokio::select! {
            _ = &mut upload => panic!("the write did not wait for the lock"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        done = stored().await == 1;
        if done {
            break;
        }
    }
    assert!(done, "the bytes wait for the lock");
    drop(writing);
    assert_eq!(upload.as_mut().await["title"], "image-1.png");
    drop(upload);
    a.stop().await;
    b.stop().await;
}
