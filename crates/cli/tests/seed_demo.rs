//! `scripts/seed-demo` wipes its target folder. These tests check that its
//! guard refuses the real data folder in every spelling, and any folder it did
//! not make. A fake HOME stands in for the owner's home.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/seed-demo")
}

fn seed(home: &Path, target: &str) -> Output {
    Command::new("sh")
        .arg(script())
        .arg(target)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_BIN", "/nonexistent/llmtodo")
        .output()
        .unwrap()
}

/// A fake home with a real-looking data folder that holds a database.
fn home_with_real_folder() -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join("Library/Application Support/llmtodo");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("llmtodo.db"), "owner data").unwrap();
    (home, real)
}

fn assert_refused(out: &Output, db: &Path) {
    assert!(!out.status.success(), "seed-demo did not refuse");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refusing"), "{err}");
    assert_eq!(std::fs::read_to_string(db).unwrap(), "owner data");
}

#[test]
fn refuses_real_folder_with_trailing_slash() {
    let (home, real) = home_with_real_folder();
    let out = seed(home.path(), &format!("{}/", real.display()));
    assert_refused(&out, &real.join("llmtodo.db"));
}

#[test]
fn refuses_real_folder_with_dot() {
    let (home, real) = home_with_real_folder();
    let out = seed(home.path(), &format!("{}/.", real.display()));
    assert_refused(&out, &real.join("llmtodo.db"));
}

#[test]
fn refuses_symlink_to_real_folder() {
    let (home, real) = home_with_real_folder();
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let out = seed(home.path(), link.to_str().unwrap());
    assert_refused(&out, &real.join("llmtodo.db"));
}

#[test]
fn refuses_custom_data_folder_without_marker() {
    let home = tempfile::tempdir().unwrap();
    let custom = home.path().join("custom-data");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::write(custom.join("llmtodo.db"), "owner data").unwrap();
    let out = seed(home.path(), custom.to_str().unwrap());
    assert_refused(&out, &custom.join("llmtodo.db"));
}

#[test]
fn seeds_empty_folder_and_marks_it() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("demo");
    std::fs::create_dir_all(&target).unwrap();
    // The missing binary makes the seed fail after the guard. The guard
    // passed if the marker exists.
    let _ = seed(home.path(), target.to_str().unwrap());
    assert!(target.join(".llmtodo-demo").is_file());
    // A marked folder may be wiped again.
    std::fs::write(target.join("llmtodo.db"), "demo").unwrap();
    let out = seed(home.path(), target.to_str().unwrap());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("refusing"));
    assert!(!target.join("llmtodo.db").exists());
}

// Tests that run the seed for real, and check that no server stays behind.

const CLI: &str = env!("CARGO_BIN_EXE_llmtodo");

fn run_seed(home: &Path, target: &Path, bin: &str) -> Output {
    Command::new("sh")
        .arg(script())
        .arg(target)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_BIN", bin)
        .output()
        .unwrap()
}

/// The PIDs that hold the data folder's server lock.
fn lock_holders(data: &Path) -> String {
    let out = Command::new("/usr/sbin/lsof")
        .arg("-t")
        .arg(data.join("server.lock"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_finished_seed_leaves_no_server() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("demo");
    let out = run_seed(home.path(), &data, CLI);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(data.join("server.lock").exists(), "no server ever ran");
    // Checked at once: the seed must wait until its server has exited.
    assert_eq!(lock_holders(&data), "");
}

#[test]
fn a_failed_seed_leaves_no_server() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("demo");
    let wrapper = home.path().join("fails-midway");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\ncase \"$*\" in *\"label create bug\"*) exit 7 ;; esac\nexec '{CLI}' \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let out = run_seed(home.path(), &data, wrapper.to_str().unwrap());
    assert!(!out.status.success(), "the seed should have failed");
    assert!(data.join("server.lock").exists(), "no server ever ran");
    assert_eq!(lock_holders(&data), "");
}

/// LLM-137: a preview opens on its temporary folder, keeps its settings out
/// of the real data folder, and moves settings that an older preview left there.
#[test]
fn preview_stays_out_of_the_real_folder() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let real = home.path().join("Library/Application Support/llmtodo");
    let old = real.join("preview-config");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("ui.json"), r#"{"zoom":1.5}"#).unwrap();
    std::fs::write(real.join("ui.json"), r#"{"zoom":2.0}"#).unwrap();
    let out = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/preview"))
        .arg("empty")
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", tmp.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_BIN", CLI)
        .env("LLMTODO_PREVIEW_KEEP", "1")
        .env(
            "LLMTODO_PREVIEW_APP",
            "echo \"data=$LLMTODO_DATA_DIR\"; echo \"config=$LLMTODO_CONFIG_DIR\"",
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let data = PathBuf::from(
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("PREVIEW_DATA="))
            .expect("no PREVIEW_DATA line"),
    );
    let log = std::fs::read_to_string(data.join("app.log")).unwrap();
    let value = |name: &str| {
        log.lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {log}"))
            .to_string()
    };
    assert_eq!(PathBuf::from(value("data=")), data);
    assert!(data.starts_with(tmp.path()), "{}", data.display());
    let config = PathBuf::from(value("config="));
    assert!(!config.starts_with(&real), "{}", config.display());
    // The older preview's settings moved, and the real ones stayed.
    assert_eq!(
        std::fs::read_to_string(config.join("ui.json")).unwrap(),
        r#"{"zoom":1.5}"#
    );
    assert!(!old.exists());
    assert_eq!(
        std::fs::read_to_string(real.join("ui.json")).unwrap(),
        r#"{"zoom":2.0}"#
    );
    assert!(
        !real.join("llmtodo.db").exists(),
        "no server ran on real data"
    );
}

/// Runs `scripts/preview` with a command in place of the app. The command is a
/// client, so it starts a server when it finds none, as the app does.
#[test]
fn preview_leaves_no_server() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/preview"))
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", tmp.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_BIN", CLI)
        .env("LLMTODO_PREVIEW_KEEP", "1")
        .env(
            "LLMTODO_PREVIEW_APP",
            "sleep 0.3; \"$LLMTODO_BIN\" --json --no-input team list",
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(!stderr.contains("LEFTOVER"), "{stderr}");
    let data = PathBuf::from(
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("PREVIEW_DATA="))
            .expect("no PREVIEW_DATA line"),
    );
    assert_eq!(lock_holders(&data), "");
    let server_log = std::fs::read_to_string(data.join("server.out")).unwrap();
    assert!(!server_log.contains("already runs"), "{server_log}");
    let app_log = std::fs::read_to_string(data.join("app.log")).unwrap();
    assert!(app_log.contains("DEMO"), "{app_log}");
}

/// LLM-880: a preview removes its temporary folder when it ends, whether the
/// app succeeds or fails. Only the last preview's logs stay, in one folder
/// each preview replaces, and a failed app's panic and last lines reach stderr.
#[test]
fn preview_leaves_no_temporary_folder() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let panic = "echo \"thread 'main' panicked at src/view.rs:1:1:\"; echo the app broke; \
                 for i in $(seq 1 40); do echo \"  frame $i\"; done; exit 3";
    for (mode, app, code) in [
        ("empty", "\"$LLMTODO_BIN\" --json --no-input team list", 0),
        ("empty", panic, 3),
        ("demo", "echo demo ran", 0),
    ] {
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/preview"))
            .arg(mode)
            .env_clear()
            .env("HOME", home.path())
            .env("TMPDIR", tmp.path())
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("LLMTODO_BIN", CLI)
            .env("LLMTODO_PREVIEW_APP", app)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{app}: {stdout}\n{stderr}");
        assert!(!stderr.contains("LEFTOVER"), "{stderr}");
        assert!(!stderr.contains("kept "), "{stderr}");
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["llmtodo-preview-logs"], "{app}");
        let app_log = stdout
            .lines()
            .find_map(|l| l.strip_prefix("PREVIEW_APP_LOG="))
            .expect("no PREVIEW_APP_LOG line");
        let logged = std::fs::read_to_string(app_log).unwrap();
        if code != 0 {
            assert!(logged.contains("the app broke"), "{logged}");
            // The panic's message, though the backtrace pushes it out of the tail.
            assert!(stderr.contains("the app broke"), "{stderr}");
            let last = stderr.lines().last().unwrap_or("");
            assert!(last.starts_with("the app exited with 3; log: "), "{stderr}");
        } else if mode == "demo" {
            assert_eq!(logged.trim(), "demo ran");
        }
    }
}

/// Runs `scripts/preview <source>` with `app` in place of the app, and returns
/// its output.
fn preview_folder(home: &Path, tmp: &Path, source: &Path, app: &str) -> Output {
    Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/preview"))
        .arg(source)
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", tmp)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_BIN", CLI)
        .env("LLMTODO_PREVIEW_KEEP", "1")
        .env("LLMTODO_PREVIEW_APP", app)
        .output()
        .unwrap()
}

/// Demo data in `dir/<file>`.
fn demo_db(home: &Path, dir: &Path, file: &str) {
    let seeded = home.join("seeded");
    let out = run_seed(home, &seeded, CLI);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::create_dir_all(dir).unwrap();
    // A backup, so rows still in the write-ahead log come along.
    sqlite(
        &seeded.join("llmtodo.db"),
        &format!(".backup '{}'", dir.join(file).display()),
    );
    std::fs::remove_dir_all(&seeded).unwrap();
}

/// An empty tracker in `dir/<file>`, with no teams.
fn empty_db(dir: &Path, file: &str) {
    let made = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| {
        let out = Command::new(CLI)
            .args(args)
            .current_dir(made.path())
            .env_clear()
            .env("HOME", made.path())
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("LLMTODO_NO_GITHUB", "1")
            .env("LLMTODO_DATA_DIR", made.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    cli(&["--json", "--no-input", "team", "list"]);
    cli(&["server", "stop"]);
    let start = std::time::Instant::now();
    while made.path().join("server.json").exists() || !lock_holders(made.path()).is_empty() {
        assert!(start.elapsed().as_secs() < 10, "the server did not stop");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::fs::create_dir_all(dir).unwrap();
    sqlite(
        &made.path().join("llmtodo.db"),
        &format!(".backup '{}'", dir.join(file).display()),
    );
}

/// Runs a preview of `source` whose app lists the teams, and returns the
/// preview's data folder and the list.
fn preview_teams(home: &Path, source: &Path) -> (PathBuf, String) {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let out = preview_folder(
        home,
        &tmp,
        source,
        "\"$LLMTODO_BIN\" --json --no-input team list",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let data = PathBuf::from(
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("PREVIEW_DATA="))
            .expect("no PREVIEW_DATA line"),
    );
    assert_eq!(lock_holders(&data), "");
    let teams = std::fs::read_to_string(data.join("app.log")).unwrap();
    (data, teams)
}

fn sqlite(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// LLM-658: a data folder on a shared Postgres database keeps its data in
/// `mirror.db`. A preview of it copies that file, without the outbox of
/// writes that wait for Postgres.
#[test]
fn preview_copies_the_mirror_of_a_postgres_folder() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("source");
    demo_db(home.path(), &source, "mirror.db");
    sqlite(
        &source.join("mirror.db"),
        "CREATE TABLE outbox (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO outbox (body) VALUES ('waits')",
    );
    let (data, teams) = preview_teams(home.path(), &source);
    assert!(teams.contains("DEMO"), "{teams}");
    assert_eq!(
        sqlite(
            &data.join("llmtodo.db"),
            "SELECT count(*) FROM sqlite_master WHERE name = 'outbox'"
        ),
        "0"
    );
    // The source keeps its outbox.
    assert_eq!(
        sqlite(&source.join("mirror.db"), "SELECT body FROM outbox"),
        "waits"
    );
}

/// LLM-658: a folder back on SQLite keeps its old `mirror.db`. A preview
/// copies `llmtodo.db`, even when the mirror is newer.
#[test]
fn preview_of_a_folder_with_both_files_copies_llmtodo_db() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("source");
    demo_db(home.path(), &source, "llmtodo.db");
    empty_db(&source, "mirror.db");
    let (_, teams) = preview_teams(home.path(), &source);
    assert!(teams.contains("DEMO"), "{teams}");
}

/// LLM-658: when config.toml puts the real tracker on Postgres, `scripts/preview
/// real` copies its `mirror.db`, even beside an old `llmtodo.db`. Without that
/// config, `llmtodo.db` is the live file.
#[test]
fn preview_real_on_postgres_copies_the_mirror() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join("Library/Application Support/llmtodo");
    demo_db(home.path(), &real, "mirror.db");
    empty_db(&real, "llmtodo.db");
    let config = home.path().join(".config/llmtodo");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[database]\nbackend = 'postgres'\n",
    )
    .unwrap();
    let (_, teams) = preview_teams(home.path(), Path::new("real"));
    assert!(teams.contains("DEMO"), "{teams}");
    std::fs::remove_file(config.join("config.toml")).unwrap();
    let (_, teams) = preview_teams(home.path(), Path::new("real"));
    assert!(!teams.contains("DEMO"), "{teams}");
}

/// LLM-658: a preview copies the folder of a running server, read-only, and
/// leaves that server running.
#[test]
fn preview_copies_a_folder_whose_server_runs() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("source");
    demo_db(home.path(), &source, "llmtodo.db");
    let cli = |args: &[&str]| {
        Command::new(CLI)
            .args(args)
            .current_dir(&source)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("LLMTODO_NO_GITHUB", "1")
            .env("LLMTODO_DATA_DIR", &source)
            .output()
            .unwrap()
    };
    assert!(
        cli(&["--json", "--no-input", "team", "list"])
            .status
            .success()
    );
    let running = lock_holders(&source);
    assert_ne!(running, "", "no server runs on the source");
    let (_, teams) = preview_teams(home.path(), &source);
    assert!(teams.contains("DEMO"), "{teams}");
    assert_eq!(lock_holders(&source), running, "the source's server stays");
    cli(&["server", "stop"]);
}

/// LLM-658: a source folder with no database fails the preview, instead of
/// opening an empty one.
#[test]
fn preview_of_a_folder_with_no_database_fails() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let source = home.path().join("empty-source");
    std::fs::create_dir_all(&source).unwrap();
    let out = preview_folder(home.path(), tmp.path(), &source, "true");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    assert!(stderr.contains("no llmtodo.db or mirror.db"), "{stderr}");
    assert!(!stdout.contains("PREVIEW_DATA="), "{stdout}");
    // The failed preview leaves no folder behind.
    let left: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}
