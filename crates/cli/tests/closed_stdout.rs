//! A reader that closes stdout early, as `| head` does, ends the run quietly
//! with exit code 0 (LLM-839). `println!` used to panic with exit code 101.
//! A closed stderr keeps the command's own exit code.

use std::process::{Command, Output};

use assert_cmd::cargo::CommandCargoExt as _;

/// Runs the binary with stdout on a pipe whose read end is already closed,
/// so its first write fails with a broken pipe.
fn run_with_closed_stdout(dir: &std::path::Path, args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Command::cargo_bin("llmtodo")
        .unwrap()
        .env_clear()
        .env("HOME", dir)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("LLMTODO_DATA_DIR", dir)
        .env("LLMTODO_SESSION", "closed-stdout")
        .env("LLMTODO_ACTOR", "agent:test-harness/test-model/high")
        .current_dir(dir)
        .args(args)
        .stdout(writer)
        .output()
        .unwrap()
}

#[test]
fn closed_stderr_keeps_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    // A missing argument fails with exit code 2 and an error on stderr.
    let out = Command::cargo_bin("llmtodo")
        .unwrap()
        .env_clear()
        .env("HOME", dir.path())
        .env("LLMTODO_DATA_DIR", dir.path())
        .current_dir(dir.path())
        .args(["--json", "issue", "view"])
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

fn assert_quiet(out: &Output, args: &[&str]) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
    assert!(stderr.is_empty(), "{args:?} wrote to stderr: {stderr}");
}

#[test]
fn closed_stdout_ends_quietly_without_a_server() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["schema"][..],
        &["schema", "--human"],
        &["skill", "print", "SKILL.md"],
    ] {
        let out = run_with_closed_stdout(dir.path(), args);
        assert_quiet(&out, args);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_stdout_ends_quietly_after_a_request() {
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
    let path = dir.path().to_path_buf();
    for args in [&["team", "list"][..], &["issue", "query", "--human"]] {
        let p = path.clone();
        let out = tokio::task::spawn_blocking(move || run_with_closed_stdout(&p, args))
            .await
            .unwrap();
        assert_quiet(&out, args);
    }
    drop(running);
}
