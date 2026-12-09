//! Opening the database, migrations, backups, IDs and timestamps.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use jiff::Timestamp;
use sqlx::sqlite::SqliteConnection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::store::backend;
use crate::store::backend::Pool;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// The Postgres schema. Its first migration matches SQLite's 0020, and each
/// later change needs a migration in both folders.
pub static PG_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations-postgres");

/// A Postgres URL with the password replaced, for logs and errors.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid URL>".into();
    };
    let Some((userinfo, host)) = rest.rsplit_once('@') else {
        return url.to_string();
    };
    let user = userinfo.split(':').next().unwrap_or("");
    format!("{scheme}://{user}:***@{host}")
}

/// The host, port and database name of a Postgres URL, with no user,
/// password or options.
pub fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    rest.split('?').next().unwrap_or(rest).to_string()
}

/// The server could not connect to its shared database, so it did not
/// start (LLM-470). `llmtodo server run` exits with code 7 on it, like a
/// client that cannot reach the server.
#[derive(Debug, thiserror::Error)]
#[error("Shared database unreachable at {host}: {reason}")]
pub struct Unreachable {
    /// The host, port and database name, with no credentials.
    pub host: String,
    pub reason: String,
}

/// How long a request waits for a Postgres connection. The pool retries a
/// refused connection until then, so this is also how long a request takes
/// to fail while the database is away (LLM-470). A database that sleeps
/// wakes well within it.
pub const ACQUIRE_WAIT: Duration = Duration::from_secs(10);

/// How long the server waits at start for its first Postgres connection.
const START_CONNECT_WAIT: Duration = Duration::from_secs(15);

/// The main Postgres pool's size.
const MAX_CONNECTIONS: u32 = 16;

/// Connects to a shared Postgres database and runs pending migrations.
///
/// With a data folder, a backup goes there before a migration of a database
/// that already has a schema, as on SQLite.
pub async fn open_postgres(url: &str, data_dir: Option<&Path>) -> anyhow::Result<Pool> {
    use sqlx::postgres::PgPoolOptions;
    let shown = redact_url(url);
    let unreachable = |e: &sqlx::Error| {
        tracing::warn!(url = %shown, error = %pg_error(e), "cannot reach Postgres");
        anyhow::Error::new(Unreachable {
            host: url_host(url),
            reason: pg_error(e),
        })
    };
    // One plain connection first. The pool would retry a refused
    // connection for its whole acquire timeout, and the server would hang
    // at start instead of saying the database is unreachable. A database
    // that sleeps, as on Neon, wakes within this wait.
    {
        use sqlx::Connection as _;
        match tokio::time::timeout(START_CONNECT_WAIT, sqlx::PgConnection::connect(url)).await {
            Ok(Ok(c)) => {
                c.close().await.ok();
            }
            Ok(Err(e)) => return Err(unreachable(&e)),
            Err(_) => return Err(unreachable(&sqlx::Error::PoolTimedOut)),
        }
    }
    // A ping before each use would cost a round trip per request. Only a
    // connection idle for 30 seconds gets one, because a laptop that slept,
    // or a host such as Neon that suspended an idle database, may have
    // dropped it. One idle for 4 minutes is closed: Neon suspends after 5.
    let options = || {
        PgPoolOptions::new()
            .test_before_acquire(false)
            .before_acquire(|conn, meta| {
                Box::pin(async move {
                    if meta.idle_for < Duration::from_secs(30) {
                        return Ok(true);
                    }
                    use sqlx::Connection as _;
                    Ok(conn.ping().await.is_ok())
                })
            })
            .idle_timeout(Duration::from_secs(4 * 60))
            .acquire_timeout(ACQUIRE_WAIT)
    };
    // Writes have a pool of their own, of one connection (LLM-469). It
    // connects on the first write.
    let writer = options()
        .max_connections(1)
        .connect_lazy(url)
        .map_err(|e| unreachable(&e))?;
    let pg = options()
        .max_connections(MAX_CONNECTIONS)
        .connect(url)
        .await
        .map_err(|e| unreachable(&e))?;
    let pool = Pool::Postgres(
        pg.clone(),
        crate::store::backend::PgSide::new(writer, MAX_CONNECTIONS),
    );
    let newest_known = PG_MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
    let has_table: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&pg)
        .await?;
    if has_table {
        let newest_applied: i64 =
            sqlx::query_scalar("SELECT coalesce(max(version), 0) FROM _sqlx_migrations")
                .fetch_one(&pg)
                .await?;
        if newest_applied > newest_known {
            anyhow::bail!(
                "the Postgres schema {newest_applied} is newer than this build supports ({newest_known}); upgrade llmtodo"
            );
        }
        if let Some(dir) = data_dir
            && newest_applied > 0
            && newest_applied < newest_known
        {
            backup(&pool, dir, "pre-migrate").await?;
        }
    }
    PG_MIGRATOR
        .run(&pg)
        .await
        .context("run the Postgres migrations")?;
    // The pre-migrate backup cached the old schema's columns.
    crate::store::transfer::forget_columns();
    crate::ops::questions::backfill(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("fill the questions table: {}", e.message))?;
    crate::store::revisions::compact(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("store old revisions as deltas: {}", e.message))?;
    Ok(pool)
}

/// True when one plain connection to `url` opens within `wait`. Offline
/// mode tries this before it opens a pool again (LLM-471).
pub async fn reachable(url: &str, wait: Duration) -> bool {
    use sqlx::Connection as _;
    match tokio::time::timeout(wait, sqlx::PgConnection::connect(url)).await {
        Ok(Ok(c)) => {
            c.close().await.ok();
            true
        }
        _ => false,
    }
}

/// A connection error without the URL, which sqlx can include.
fn pg_error(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(d) => d.message().to_string(),
        sqlx::Error::Io(e) => e.to_string(),
        sqlx::Error::Tls(e) => format!("TLS: {e}"),
        sqlx::Error::PoolTimedOut => "timed out".into(),
        // sqlx can quote the URL in a configuration error, so the message
        // stays generic.
        sqlx::Error::Configuration(_) => "the connection string is not a valid Postgres URL".into(),
        other => other.to_string(),
    }
}

/// Creates a fresh database next to the one in `admin_url`, and returns
/// its URL. For tests. The database belongs to this test process, and a
/// later sweep drops it once the process has ended.
pub async fn create_test_database(admin_url: &str) -> anyhow::Result<String> {
    create_test_database_for(admin_url, None).await
}

/// The file in a test's data folder that names its test database.
pub const TEST_DATABASE_MARKER: &str = "test-postgres-url";

/// How long a new test database of a folder is safe from the sweep. Its
/// marker is written before the database exists, so this is only a margin.
const TEST_DATABASE_GRACE: jiff::SignedDuration = jiff::SignedDuration::from_secs(10);

/// Creates a test database as [`create_test_database`] does. With `folder`,
/// it belongs to that data folder instead of the process, and its URL is
/// written to the folder's marker before the database exists. A sweep
/// drops it once the marker is gone, which happens when the test's
/// temporary folder is removed, even while the process runs on (LLM-873).
pub async fn create_test_database_for(
    admin_url: &str,
    folder: Option<&Path>,
) -> anyhow::Result<String> {
    use sqlx::Connection as _;
    let owner = match folder {
        // Absolute, so a sweep from another working folder finds it.
        Some(dir) => {
            let dir = std::path::absolute(dir)?;
            anyhow::ensure!(
                dir.to_str().is_some(),
                "the test folder's path is not UTF-8"
            );
            TestOwner::Folder(dir, std::process::id())
        }
        None => TestOwner::Process(std::process::id()),
    };
    let mut c = sqlx::PgConnection::connect(admin_url).await?;
    // Tests never drop their databases, as they may panic. Each new one
    // first drops those whose test has ended.
    sweep_test_databases(&mut c, TEST_DATABASE_GRACE).await?;
    // Named after the sweep, so its age counts from its creation.
    let name = format!("llmtodo_test_{}", uuid::Uuid::now_v7().simple());
    let (base, query) = match admin_url.split_once('?') {
        Some((b, q)) => (b, format!("?{q}")),
        None => (admin_url, String::new()),
    };
    let (prefix, _) = base
        .rsplit_once('/')
        .context("the test URL needs a database name")?;
    let url = format!("{prefix}/{name}{query}");
    if let TestOwner::Folder(dir, _) = &owner {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(TEST_DATABASE_MARKER), &url)?;
    }
    let created = sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut c)
        .await;
    if let Err(e) = created {
        // No marker may name a database that was never made.
        if let TestOwner::Folder(dir, _) = &owner {
            std::fs::remove_file(dir.join(TEST_DATABASE_MARKER)).ok();
        }
        return Err(e.into());
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "COMMENT ON DATABASE {name} IS '{}'",
        owner.to_comment(this_host()).replace('\'', "''")
    )))
    .execute(&mut c)
    .await?;
    c.close().await?;
    Ok(url)
}

/// Who a test database belongs to, as its comment records it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TestOwner {
    /// A test process, by its id.
    Process(u32),
    /// A test's data folder, which holds the marker while the test runs,
    /// and the process that made it, as a killed run leaves its folders.
    Folder(PathBuf, u32),
}

impl TestOwner {
    /// `llmtodo-test host=<host> pid=<pid>` or `... dir=<folder>`.
    fn to_comment(&self, host: &str) -> String {
        match self {
            TestOwner::Process(pid) => format!("llmtodo-test host={host} pid={pid}"),
            TestOwner::Folder(dir, pid) => {
                format!("llmtodo-test host={host} pid={pid} dir={}", dir.display())
            }
        }
    }

    /// The owner and its host, which is `None` in a comment without one.
    fn from_comment(comment: &str) -> Option<(Option<&str>, Self)> {
        let mut rest = comment.strip_prefix("llmtodo-test ")?;
        let mut host = None;
        if let Some(after) = rest.strip_prefix("host=") {
            let (h, tail) = after.split_once(' ')?;
            host = Some(h);
            rest = tail;
        }
        let rest = rest.strip_prefix("pid=")?;
        let owner = match rest.split_once(' ') {
            Some((pid, dir)) => {
                TestOwner::Folder(PathBuf::from(dir.strip_prefix("dir=")?), pid.parse().ok()?)
            }
            None => TestOwner::Process(rest.parse().ok()?),
        };
        Some((host, owner))
    }
}

/// This machine, as test database comments name it. A process id or a
/// folder means something only on the machine, or container, that wrote it.
/// `localhost`, the name of a machine `hostname` cannot name, could be any
/// machine, so its databases are no machine's.
fn this_host() -> &'static str {
    static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        let host = crate::default_host();
        // Kept free of spaces, which end the host in a comment.
        host.replace(' ', "_")
    })
}

/// The comment's host is this machine, and a real name.
fn is_this_host(host: Option<&str>) -> bool {
    let this = this_host();
    this != "localhost" && host.is_none_or(|h| h == this)
}

/// The ids of the processes running on this machine, or `None` when `ps`
/// cannot tell, so no process counts as ended. A list without this very
/// process, or without the first process, which no one may hide, is not
/// the whole machine, so it cannot tell either.
fn live_processes() -> Option<std::collections::HashSet<u32>> {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "pid="])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let live: std::collections::HashSet<u32> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    (live.contains(&std::process::id()) && live.contains(&1)).then_some(live)
}

/// Whether a sweep here can tell which processes run, and which machine
/// this is. Tests of the sweep skip without it.
#[doc(hidden)]
pub fn test_sweep_sees_processes() -> bool {
    live_processes().is_some() && this_host() != "localhost"
}

/// No test runs this long, so a database this old goes whatever its owner
/// says: a run killed before its folder was removed, or a process id the
/// system gave again.
const TEST_DATABASE_MAX_AGE: jiff::SignedDuration = jiff::SignedDuration::from_hours(3);

/// Drops the test databases whose test has ended, and returns their names:
/// those of a process that no longer runs, and those of a data folder with
/// no marker left, both of this machine. A folder's database younger than
/// `grace` stays. A database of another
/// machine, or with no owner, stays for 30 minutes, and any other for
/// [`TEST_DATABASE_MAX_AGE`] at most. A folder that cannot be read keeps
/// its database.
#[doc(hidden)]
pub async fn sweep_test_databases(
    c: &mut sqlx::PgConnection,
    grace: jiff::SignedDuration,
) -> anyhow::Result<Vec<String>> {
    let found: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT datname::text, shobj_description(oid, 'pg_database') FROM pg_database \
         WHERE datname LIKE 'llmtodo\\_test\\_%'",
    )
    .fetch_all(&mut *c)
    .await?;
    let now = Timestamp::now();
    // `ps` runs once a sweep, off the async thread, and only when a
    // process owns a database.
    let live = if found
        .iter()
        .any(|(_, c)| c.as_deref().is_some_and(|c| c.contains(" pid=")))
    {
        tokio::task::spawn_blocking(live_processes)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    // Whether the process has ended, or `None` when `ps` cannot tell.
    let process_ended = |pid: u32| live.as_ref().map(|live| !live.contains(&pid));
    let mut dropped = Vec::new();
    for (db, comment) in found {
        let Some(made) = uuid::Uuid::try_parse(db.trim_start_matches("llmtodo_test_"))
            .ok()
            .and_then(|u| u.get_timestamp())
            .and_then(|t| {
                let (secs, nanos) = t.to_unix();
                Timestamp::new(secs as i64, nanos as i32).ok()
            })
        else {
            continue;
        };
        let age = now.duration_since(made);
        let owner = comment
            .as_deref()
            .and_then(TestOwner::from_comment)
            .filter(|(h, _)| is_this_host(*h))
            .map(|(_, owner)| owner);
        let ended = match owner {
            Some(_) if age > TEST_DATABASE_MAX_AGE => true,
            Some(TestOwner::Process(pid)) => {
                process_ended(pid).unwrap_or(age > jiff::SignedDuration::from_mins(30))
            }
            // Ended with its process, or when the marker is gone or names
            // another database.
            Some(TestOwner::Folder(dir, pid)) => {
                process_ended(pid) == Some(true)
                    || age > grace
                        && match std::fs::read_to_string(dir.join(TEST_DATABASE_MARKER)) {
                            Ok(url) => !url.contains(&db),
                            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                        }
            }
            None => age > jiff::SignedDuration::from_mins(30),
        };
        if ended
            && sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {db} WITH (FORCE)"
            )))
            .execute(&mut *c)
            .await
            .is_ok()
        {
            dropped.push(db);
        }
    }
    Ok(dropped)
}

/// Days of daily backups to keep, and copies of each event backup kind.
pub const KEEP_BACKUPS: usize = 14;

pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Fixed-width UTC text, so text order is time order.
pub fn ts(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// The time of this write. A change made offline keeps its own time when
/// it replays on the shared database (LLM-471).
pub fn now() -> String {
    crate::offline::replay_time().unwrap_or_else(|| ts(Timestamp::now()))
}

pub fn parse_ts(s: &str) -> Timestamp {
    Timestamp::from_str(s).unwrap_or(Timestamp::UNIX_EPOCH)
}

pub fn parse_ts_opt(s: Option<String>) -> Option<Timestamp> {
    s.as_deref().map(parse_ts)
}

/// Reads a stored ID as a UUID or as one of the ID types in core.
pub fn parse_uuid<T: From<uuid::Uuid>>(s: &str) -> T {
    T::from(uuid::Uuid::parse_str(s).unwrap_or_default())
}

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("llmtodo.db")
}

fn options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(15))
        // 32 MB page cache per connection and 256 MB of memory-mapped reads,
        // so repeated list and search reads skip the read syscalls (LLM-342).
        .pragma("cache_size", "-32000")
        .pragma("mmap_size", "268435456")
}

/// Refuses to open an empty `llmtodo.db` that lost its data (LLM-843).
/// SQLite takes a 0-byte file for a new database, so a file truncated by a
/// full disk or a bad copy would start as an empty tracker and hide the
/// loss. It counts as lost when `backups/` holds a backup, or when the
/// `-wal` file holds pages: SQLite writes the header to the main file when
/// it turns WAL on, so only a truncation leaves an empty file beside a
/// WAL, and opening it would delete the WAL. A new folder has neither.
pub fn refuse_empty(data_dir: &Path) -> anyhow::Result<()> {
    let path = db_path(data_dir);
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    if len(&path) != Some(0) {
        return Ok(());
    }
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    let wal_pages = len(Path::new(&wal)).is_some_and(|l| l > 0);
    let restore = match newest_backup(data_dir) {
        Some(b) => format!(
            "stop every llmtodo server, move it aside with its -wal and -shm files, and copy the newest backup, {}, in its place",
            b.display()
        ),
        None if wal_pages => {
            "stop every llmtodo server and move it aside with its -wal and -shm files, and keep them"
                .to_string()
        }
        None => return Ok(()),
    };
    let why = if wal_pages {
        "a -wal file lies beside it, which opening it would delete; the -wal may hold changes newer than any backup"
    } else {
        "backups exist, so its data may be lost"
    };
    anyhow::bail!(
        "{} is empty (0 bytes) while {why}; {restore}. To start an empty tracker instead, only move the files aside",
        path.display(),
    )
}

/// SQLite's primary result codes for a file that is not a database (26)
/// or whose pages are damaged (11). sqlx reports extended codes, such as
/// 779 for a damaged index, whose low byte is the primary code.
const SQLITE_NOTADB: i64 = 26;
const SQLITE_CORRUPT: i64 = 11;

/// Adds what to do to an error about a damaged database file in the data
/// folder: name the newest backup, or say that there is none (LLM-842).
/// Only the server's start uses it: other callers of [`open`], such as a
/// sync staging copy, open files that are no live database.
pub fn explain_damaged(e: anyhow::Error, data_dir: &Path) -> anyhow::Error {
    // Some steps keep only the error's text, so the text counts too.
    let damaged = e.chain().any(|cause| {
        cause
            .downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|d| d.code())
            .is_some_and(|c| damaged_code(&c))
    }) || {
        let text = format!("{e:#}");
        text.contains("file is not a database") || text.contains("database disk image is malformed")
    };
    if !damaged {
        return e;
    }
    let path = db_path(data_dir);
    let advice = match newest_backup(data_dir) {
        Some(b) => format!(
            "stop every llmtodo server, move it aside with its -wal and -shm files, and copy the newest backup, {}, in its place",
            b.display()
        ),
        None => format!("no backup exists in {}", data_dir.join("backups").display()),
    };
    e.context(format!(
        "{} is damaged or not a SQLite database; {advice}",
        path.display()
    ))
}

/// Whether a SQLite result code, primary or extended, says the file is
/// damaged or not a database.
fn damaged_code(code: &str) -> bool {
    code.parse::<i64>()
        .is_ok_and(|c| matches!(c & 0xff, SQLITE_NOTADB | SQLITE_CORRUPT))
}

/// Opens the pool and runs pending migrations. A backup is written before any
/// migration of an existing database.
pub async fn open(data_dir: &Path) -> anyhow::Result<Pool> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("create data folder {}", data_dir.display()))?;
    let path = db_path(data_dir);
    let existed = path.exists();
    let sqlite = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options(&path))
        .await
        .with_context(|| format!("open database {}", path.display()))?;
    let pool = Pool::Sqlite(sqlite.clone());

    if existed {
        let applied: i64 =
            backend::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE success")
                .fetch_one(&pool)
                .await
                .unwrap_or(0);
        let pending = MIGRATOR
            .iter()
            .filter(|m| m.migration_type.is_up_migration())
            .count() as i64
            > applied;
        if pending && applied > 0 {
            backup(&pool, data_dir, "pre-migrate").await?;
        }
        let newest_known = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
        let newest_applied: i64 =
            backend::query_scalar("SELECT coalesce(max(version), 0) FROM _sqlx_migrations")
                .fetch_one(&pool)
                .await
                .unwrap_or(0);
        if newest_applied > newest_known {
            anyhow::bail!(
                "database schema {newest_applied} is newer than this build supports ({newest_known}); upgrade llmtodo"
            );
        }
    }
    MIGRATOR.run(&sqlite).await.context("run migrations")?;
    crate::ops::questions::backfill(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("fill the questions table: {}", e.message))?;
    crate::store::revisions::compact(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("store old revisions as deltas: {}", e.message))?;
    Ok(pool)
}

pub async fn schema_version(pool: &Pool) -> i64 {
    try_schema_version(pool).await.unwrap_or(0)
}

/// The schema version, or the error that kept the query from running.
pub async fn try_schema_version(pool: &Pool) -> Result<i64, sqlx::Error> {
    // Both migrators record their versions in _sqlx_migrations.
    backend::query_scalar("SELECT coalesce(max(version), 0) FROM _sqlx_migrations WHERE success")
        .fetch_one(pool)
        .await
}

/// Writes a consistent copy with `VACUUM INTO` and trims old copies of the
/// same kind.
pub async fn backup(pool: &Pool, data_dir: &Path, reason: &str) -> anyhow::Result<PathBuf> {
    let dir = data_dir.join("backups");
    std::fs::create_dir_all(&dir)?;
    let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%S%.3fZ");
    let path = dir.join(format!("llmtodo-{reason}-{stamp}.db"));
    // The copy gets its real name only once it is whole. A copy cut short by
    // a crash keeps the `.partial` name, so it never counts as a backup.
    let partial = path.with_extension("db.partial");
    match pool {
        Pool::Sqlite(_) => vacuum_into(pool, &partial).await?,
        Pool::Postgres(..) => {
            if let Err(e) = export_to_sqlite(pool, &partial, reason == "pre-migrate").await {
                std::fs::remove_file(&partial).ok();
                return Err(e);
            }
        }
    }
    if let Err(e) = std::fs::rename(&partial, &path) {
        std::fs::remove_file(&partial).ok();
        return Err(e).context("name the backup");
    }
    trim_backups(&dir, reason)?;
    tracing::info!(path = %path.display(), "backup written");
    Ok(path)
}

/// Opens a SQLite file outside the data folder and runs the migrations, for
/// backups of a Postgres database and for `db migrate`.
pub async fn open_sqlite_file(path: &Path) -> anyhow::Result<Pool> {
    let sqlite = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options(path))
        .await
        .with_context(|| format!("open database {}", path.display()))?;
    MIGRATOR.run(&sqlite).await.context("run migrations")?;
    Ok(Pool::Sqlite(sqlite))
}

/// Opens the offline copy of a shared database, a SQLite file with the
/// same schema plus the outbox (LLM-471). It serves every request while
/// the server is offline, so it gets a full pool.
pub async fn open_mirror_file(path: &Path) -> anyhow::Result<Pool> {
    let sqlite = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options(path))
        .await
        .with_context(|| format!("open the offline copy {}", path.display()))?;
    MIGRATOR
        .run(&sqlite)
        .await
        .context("run migrations on the offline copy")?;
    let pool = Pool::Sqlite(sqlite);
    let mut c = pool.acquire().await?;
    crate::store::outbox::create_table(&mut c)
        .await
        .map_err(|e| anyhow::anyhow!("create the outbox: {}", e.message))?;
    Ok(pool)
}

/// Copies a whole database into a new SQLite file at `path`. A Postgres
/// backup is such a file, so it also restores into local SQLite.
/// `older_source` is for the pre-migrate backup; see
/// [`crate::store::transfer::copy_workspace`].
pub async fn export_to_sqlite(pool: &Pool, path: &Path, older_source: bool) -> anyhow::Result<()> {
    let file = open_sqlite_file(path).await?;
    let copied = async {
        let mut from = pool.begin().await?;
        let mut to = file.begin_write().await?;
        crate::store::transfer::copy_workspace(&mut from, &mut to, None, older_source)
            .await
            .map_err(|e| anyhow::anyhow!("copy the database: {}", e.message))?;
        to.commit().await?;
        from.rollback().await?;
        anyhow::Ok(())
    }
    .await;
    file.close().await;
    copied
}

/// Copies a whole workspace from `from` to `to` for `llmtodo db migrate`
/// (LLM-462), then checks that every table holds as many rows as the copy
/// wrote. No server may write to either database meanwhile.
///
/// `to` must hold no issues unless `replace` is set; its rows go first
/// either way. `files_dir` is the source's `files/` folder.
pub async fn copy_database(
    from: &Pool,
    to: &Pool,
    files_dir: Option<&Path>,
    replace: bool,
) -> anyhow::Result<crate::store::transfer::Report> {
    use crate::store::transfer;
    let mut tx = to.begin_write().await?;
    let existing = transfer::issue_count(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    if existing > 0 && !replace {
        anyhow::bail!(
            "the target database already holds {existing} issues; pass --replace to write over them"
        );
    }
    if existing > 0 {
        // copy_workspace refuses a target with issues, so they go first.
        crate::store::backend::query("DELETE FROM issues")
            .execute(&mut tx)
            .await?;
    }
    let mut src = from.begin().await?;
    let report = transfer::copy_workspace(&mut src, &mut tx, files_dir, false)
        .await
        .map_err(|e| anyhow::anyhow!("copy the database: {}", e.message))?;
    src.rollback().await?;
    let counts = transfer::counts(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    for (table, n) in &counts {
        let copied = report.rows(table);
        if *n != copied {
            anyhow::bail!(
                "{table}: copied {copied} rows but the target holds {n}; nothing was changed"
            );
        }
    }
    tx.commit().await?;
    Ok(report)
}

pub async fn vacuum_into(pool: &Pool, path: &Path) -> anyhow::Result<()> {
    let pool = pool
        .sqlite()
        .context("VACUUM INTO needs a SQLite database")?;
    let mut conn = pool.acquire().await?;
    vacuum_into_conn(&mut conn, path).await
}

pub async fn vacuum_into_conn(conn: &mut SqliteConnection, path: &Path) -> anyhow::Result<()> {
    let target = path.to_str().context("backup path is not UTF-8")?;
    let done = sqlx::query("VACUUM INTO ?")
        .bind(target)
        .execute(&mut *conn)
        .await;
    if let Err(e) = done {
        // A failed copy, such as on a full disk, can leave part of a file.
        std::fs::remove_file(path).ok();
        let mut journal = path.as_os_str().to_owned();
        journal.push("-journal");
        std::fs::remove_file(journal).ok();
        return Err(e).context("VACUUM INTO");
    }
    Ok(())
}

fn trim_backups(dir: &Path, reason: &str) -> anyhow::Result<()> {
    let prefix = format!("llmtodo-{reason}-");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".db"))
        })
        .collect();
    files.sort();
    while files.len() > KEEP_BACKUPS {
        let old = files.remove(0);
        std::fs::remove_file(&old).ok();
    }
    Ok(())
}

/// The kinds of whole copies that [`backup`] writes. `db use` and
/// `db migrate` also set files aside in `backups/`, such as a failed
/// copy, which are no backups to restore.
const BACKUP_KINDS: [&str; 7] = [
    "daily",
    "manual",
    "pre-migrate",
    "pre-import",
    "pre-pull",
    "pre-prune",
    "pre-db-migrate",
];

/// The newest whole backup that [`backup`] wrote, by its modified time,
/// or None when there is none.
pub fn newest_backup(data_dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(data_dir.join("backups"))
        .ok()?
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".db")
                && BACKUP_KINDS
                    .iter()
                    .any(|k| name.starts_with(&format!("llmtodo-{k}-")))
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .map(|(_, p)| p)
}

/// The newest daily backup's age, or None when there is none.
pub fn newest_daily_backup(data_dir: &Path) -> Option<std::time::SystemTime> {
    let dir = data_dir.join("backups");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("llmtodo-daily-")
                && e.file_name().to_string_lossy().ends_with(".db")
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

pub async fn get_setting(pool: &Pool, key: &str) -> anyhow::Result<Option<String>> {
    Ok(
        backend::query_scalar("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set_setting(
    conn: &mut crate::store::backend::Conn,
    key: &str,
    value: &str,
) -> anyhow::Result<()> {
    backend::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Listens for writes by other servers on the shared Postgres database and
/// sends their events to this server's clients (LLM-459). It holds one
/// connection of its own, which must not go through a transaction pooler
/// such as PgBouncer.
///
/// It listens only while a client, such as the app, follows the live
/// events. A host such as Neon suspends an idle database and drops the
/// connection, and a listener that always reconnected would keep waking it
/// (LLM-465). Each start catches up from the last seq sent, so no event is
/// lost across a pause.
pub async fn listen_loop(state: crate::state::AppState) {
    use sqlx::postgres::PgListener;
    // Enabled now, so a stop that comes while this loop sends still ends it.
    let shutdown = state.shutdown.notified();
    tokio::pin!(shutdown);
    shutdown.as_mut().enable();
    let mut pause = Duration::from_millis(500);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        // Offline, nothing listens. The pool is replaced when the network
        // comes back, so the loop picks up the new one (LLM-471).
        let Some(pg) = state.postgres_pool().and_then(|p| p.postgres().cloned()) else {
            if state.shared.is_none() {
                return;
            }
            tokio::select! {
                _ = tick.tick() => continue,
                _ = &mut shutdown => return,
            }
        };
        if state.is_offline() || pg.is_closed() {
            if state.shared.is_none() {
                return;
            }
            tokio::select! {
                _ = tick.tick() => continue,
                _ = &mut shutdown => return,
            }
        }
        // Wait for a live client.
        if state.events.receiver_count() == 0 {
            tokio::select! {
                _ = tick.tick() => continue,
                _ = &mut shutdown => return,
            }
        }
        let listener = async {
            let mut l = PgListener::connect_with(&pg).await?;
            l.listen(crate::store::activity::CHANNEL).await?;
            Ok::<_, sqlx::Error>(l)
        }
        .await;
        match listener {
            Ok(mut l) => {
                pause = Duration::from_millis(500);
                // Writes made while no connection listened.
                crate::state::send_remote(&state).await;
                // How long the last client has been gone.
                let mut alone = Duration::ZERO;
                loop {
                    tokio::select! {
                        n = l.recv() => match n {
                            Ok(_) => crate::state::send_remote(&state).await,
                            Err(e) => {
                                tracing::info!(error = %pg_error(&e), "the Postgres listen connection dropped");
                                break;
                            }
                        },
                        // The stop closes the pool, and an open listener
                        // would keep that close waiting.
                        _ = tick.tick() => {
                            if pg.is_closed() || state.is_offline() {
                                if state.shared.is_none() {
                                    return;
                                }
                                break;
                            }
                            if state.events.receiver_count() == 0 {
                                alone += Duration::from_millis(250);
                                if alone >= LISTEN_GRACE {
                                    break;
                                }
                            } else {
                                alone = Duration::ZERO;
                            }
                        }
                        _ = &mut shutdown => return,
                    }
                }
            }
            Err(e) => tracing::warn!(error = %pg_error(&e), "could not listen on Postgres"),
        }
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = &mut shutdown => return,
        }
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}

/// How long the listener stays after the last live client leaves, so an
/// app that reconnects finds it still there.
const LISTEN_GRACE: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::*;

    /// LLM-843: an empty file is refused when a backup or the WAL shows it
    /// lost data.
    #[test]
    fn an_empty_database_is_refused_when_it_lost_data() {
        let dir = tempfile::tempdir().unwrap();
        assert!(refuse_empty(dir.path()).is_ok(), "a new folder");
        std::fs::write(db_path(dir.path()), b"").unwrap();
        assert!(refuse_empty(dir.path()).is_ok(), "no backups yet");
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let backup = backups.join("llmtodo-daily-20261201T000000.000Z.db");
        std::fs::write(&backup, b"x").unwrap();
        let e = refuse_empty(dir.path()).unwrap_err().to_string();
        assert!(e.contains(&backup.display().to_string()), "{e}");
        let wal = dir.path().join("llmtodo.db-wal");
        std::fs::write(&wal, b"pages").unwrap();
        assert!(refuse_empty(dir.path()).is_err(), "a WAL with a backup");
        std::fs::remove_dir_all(&backups).unwrap();
        let e = refuse_empty(dir.path()).unwrap_err().to_string();
        assert!(e.contains("a -wal file lies beside it"), "{e}");
        std::fs::write(&wal, b"").unwrap();
        assert!(refuse_empty(dir.path()).is_ok(), "an empty WAL, no backups");
        std::fs::write(db_path(dir.path()), b"SQLite format 3").unwrap();
        assert!(refuse_empty(dir.path()).is_ok(), "a file with data");
    }

    /// LLM-842: extended codes, such as 779 for a damaged index, count.
    #[test]
    fn damaged_codes_include_extended_ones() {
        for code in ["26", "11", "779", "267", "523"] {
            assert!(damaged_code(code), "{code}");
        }
        for code in ["8", "5", "2067", "x"] {
            assert!(!damaged_code(code), "{code}");
        }
    }

    #[test]
    fn the_newest_backup_is_named() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(newest_backup(dir.path()), None);
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let old = backups.join("llmtodo-daily-20261201T000000.000Z.db");
        let new = backups.join("llmtodo-pre-migrate-20261202T000000.000Z.db");
        std::fs::write(&old, b"").unwrap();
        std::fs::write(backups.join("llmtodo-daily-x.db.partial"), b"").unwrap();
        // A file set aside by `db migrate` is no backup.
        std::fs::write(
            backups.join("llmtodo-failed-copy-20261203T000000.000Z.db"),
            b"",
        )
        .unwrap();
        std::fs::write(&new, b"").unwrap();
        let t = std::time::SystemTime::now();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(t - Duration::from_secs(3600))
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&new)
            .unwrap()
            .set_modified(t)
            .unwrap();
        assert_eq!(newest_backup(dir.path()), Some(new));
    }
}
