//! A server that finds its shared Postgres database one migration behind
//! backs it up before it migrates. Its own test binary, because the copy's
//! column cache is shared by every test in a process, and this test changes
//! the schema under it. Runs only with `LLMTODO_TEST_POSTGRES_URL` set, like
//! `tests/postgres.rs`.

use llmtodo_server::store::backend;

/// The newest Postgres migration and the tables it creates. Point these at
/// the newest one when a migration is added; the test fails until then.
const NEWEST: i64 = 7;
const NEWEST_TABLES: &[&str] = &["transcript_file_usage_seen", "transcript_file_seen"];

async fn start(url: &str, dir: &std::path::Path) -> anyhow::Result<llmtodo_server::Running> {
    llmtodo_server::start(llmtodo_server::Config {
        data_dir: dir.to_path_buf(),
        port: 0,
        host: Some("laptop-a".into()),
        github_poll: false,
        offline_copy: false,
        database: llmtodo_server::Database::Postgres {
            url: url.to_string(),
        },
    })
    .await
}

/// The pre-migrate backup copies a database that lacks the newest tables.
/// It failed with "table … is missing", and the server did not start.
#[tokio::test]
async fn a_server_backs_up_and_migrates_a_database_one_migration_behind() {
    let Some(admin) = std::env::var("LLMTODO_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipped: set LLMTODO_TEST_POSTGRES_URL to run the Postgres tests");
        return;
    };
    let url = llmtodo_server::db::create_test_database(&admin)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();

    // Migrate fully, then roll the newest migration back by hand.
    let first = start(&url, dir.path()).await.unwrap();
    let pool = first.state.pool();
    let newest: i64 = backend::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(newest, NEWEST, "point NEWEST at the newest migration");
    for table in NEWEST_TABLES {
        backend::query(llmtodo_server::sql!("DROP TABLE {table}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    // Any other copy refuses a database that lacks a table.
    let err = llmtodo_server::db::backup(&pool, dir.path(), "daily")
        .await
        .expect_err("a daily backup of a database that lacks a table fails");
    assert!(err.to_string().contains("is missing"), "{err}");
    backend::query("DELETE FROM _sqlx_migrations WHERE version = ?")
        .bind(NEWEST)
        .execute(&pool)
        .await
        .unwrap();
    drop(pool);
    first.stop().await.unwrap();

    let second = start(&url, dir.path())
        .await
        .expect("the server backs up and migrates the database");
    let backups: Vec<String> = std::fs::read_dir(dir.path().join("backups"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        backups
            .iter()
            .any(|n| n.starts_with("llmtodo-pre-migrate-") && n.ends_with(".db")),
        "{backups:?}"
    );
    let pool = second.state.pool();
    for table in NEWEST_TABLES {
        let n: i64 = backend::query_scalar(llmtodo_server::sql!("SELECT count(*) FROM {table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "{table} exists again");
    }
    drop(pool);
    second.stop().await.unwrap();
}
