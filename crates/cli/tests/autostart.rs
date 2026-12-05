//! The CLI starts a server for a data folder that has none. For a folder other
//! than the default one, that server must not need the default port, because
//! the owner's own server usually holds it.

use std::path::Path;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use llmtodo_api_types::DEFAULT_PORT;

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("llmtodo")
        .unwrap()
        .env_clear()
        .env("HOME", dir)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_DATA_DIR", dir)
        .env("LLMTODO_ACTOR", "human")
        .env("LLMTODO_NO_GITHUB", "1")
        .current_dir(dir)
        .args(["--json", "--no-input"])
        .args(args)
        .output()
        .unwrap()
}

/// The `error.message` of a failed command's JSON error.
fn error_message(out: &std::process::Output) -> String {
    let body: serde_json::Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|_| panic!("stderr: {}", String::from_utf8_lossy(&out.stderr)));
    body["error"]["message"].as_str().unwrap().to_string()
}

/// LLM-843: an empty `llmtodo.db` with backups beside it lost its data. The
/// server refuses it and names the backup, instead of starting an empty
/// tracker. A new folder still starts.
#[test]
fn an_empty_database_with_backups_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["team", "create", "ABC", "Alpha"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(dir.path(), &["server", "backup"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stop_and_wait(dir.path());
    // A daily backup can follow the manual one under load. The server names
    // the newest.
    let backup = llmtodo_server::db::newest_backup(dir.path()).unwrap();
    std::fs::write(dir.path().join("llmtodo.db"), b"").unwrap();

    let out = run(dir.path(), &["team", "list"]);
    assert_eq!(out.status.code(), Some(7));
    let message = error_message(&out);
    assert!(message.contains("is empty"), "{message}");
    assert!(message.contains(&backup.display().to_string()), "{message}");
    assert_eq!(
        std::fs::metadata(dir.path().join("llmtodo.db"))
            .unwrap()
            .len(),
        0
    );
}

/// Stops the folder's server and waits until it has let go of the lock, so
/// its last checkpoint is done.
fn stop_and_wait(dir: &Path) {
    let out = run(dir, &["server", "stop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = std::fs::File::open(dir.join("server.lock")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while lock.try_lock().is_err() {
        assert!(Instant::now() < deadline, "the server still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// LLM-842: a server that cannot open its database exits at once. The CLI
/// stops waiting then, and shows the server's own error, with the newest
/// backup to restore.
#[test]
fn a_server_that_cannot_start_fails_fast_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("llmtodo.db"), b"garbage, not a SQLite file").unwrap();
    let started = Instant::now();
    let out = run(dir.path(), &["team", "list"]);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(out.status.code(), Some(7));
    let message = error_message(&out);
    assert!(message.contains("not a SQLite database"), "{message}");
    assert!(message.contains("no backup exists"), "{message}");

    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let backup = backups.join("llmtodo-daily-20261201T000000.000Z.db");
    std::fs::write(&backup, b"").unwrap();
    let out = run(dir.path(), &["team", "list"]);
    let message = error_message(&out);
    assert!(message.contains(&backup.display().to_string()), "{message}");
}

/// LLM-842: a started server that stops because another server holds the
/// data folder does not end the wait: the other server may answer.
#[test]
fn a_server_that_lost_the_lock_keeps_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let lock = std::fs::File::create(dir.path().join("server.lock")).unwrap();
    lock.try_lock().unwrap();
    let started = Instant::now();
    let out = run(dir.path(), &["team", "list"]);
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "it gave up early"
    );
    assert_eq!(out.status.code(), Some(7));
    // A restarted server still starting at the deadline gives the generic
    // message instead.
    let message = error_message(&out);
    assert!(
        message.contains("which another process held") || message.contains("did not answer"),
        "{message}"
    );
}

#[test]
fn autostart_works_while_default_port_is_taken() {
    // Hold the default port, unless another server holds it already.
    let _held = std::net::TcpListener::bind(("127.0.0.1", DEFAULT_PORT));
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| run(dir.path(), args);
    let out = run(&["team", "list"]);
    let stopped = run(&["server", "stop"]);
    assert!(
        out.status.success(),
        "auto-start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stopped.status.success());
}

/// LLM-842: when the process that held the lock lets it go without a
/// server, such as a server that was stopping, the CLI starts one again.
#[test]
fn a_freed_lock_starts_the_server_again() {
    let dir = tempfile::tempdir().unwrap();
    let lock = std::fs::File::create(dir.path().join("server.lock")).unwrap();
    lock.try_lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        drop(lock);
    });
    let out = run(dir.path(), &["team", "list"]);
    release.join().unwrap();
    let stopped = run(dir.path(), &["server", "stop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stopped.status.success());
}

/// LLM-842: when the process that holds the lock is a server that fails to
/// start, the CLI shows that server's error instead of waiting.
#[test]
fn the_lock_holders_start_error_ends_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    // The lock stays held until the command ends, so the CLI cannot start
    // a server of its own.
    let lock = std::fs::File::create(dir.path().join("server.lock")).unwrap();
    lock.try_lock().unwrap();
    let log = dir.path().join("server-stderr.log");
    let holder = std::thread::spawn(move || {
        // After the CLI's own server lost the lock and said so.
        let give_up = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&log).is_ok_and(|t| t.contains("\"conflict\"")) {
            assert!(
                Instant::now() < give_up,
                "the CLI's server never lost the lock"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        let line = serde_json::json!({ "error": { "code": "internal",
            "message": "the server could not start: disk on fire",
            "details": { "pid": 1, "start": true } } });
        writeln!(f, "{line}").unwrap();
    });
    let started = Instant::now();
    let out = run(dir.path(), &["team", "list"]);
    holder.join().unwrap();
    drop(lock);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "it waited it out"
    );
    assert_eq!(out.status.code(), Some(7));
    let message = error_message(&out);
    assert!(message.contains("disk on fire"), "{message}");
}
