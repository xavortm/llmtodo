//! LLM-913: the downloaded app starts its server with `llmtodo server run`.
//! On a Mac without the Xcode command line tools, `/usr/bin/git` asks the
//! user to install them, so `server run` must never call git.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CLI: &str = env!("CARGO_BIN_EXE_llmtodo");

/// A folder with a `git` that records each call in `git-called` and fails.
fn git_stub(dir: &Path) -> std::path::PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let git = bin.join("git");
    std::fs::write(
        &git,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n",
            dir.join("git-called").display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn cli(dir: &Path, bin: &Path) -> Command {
    let mut cmd = Command::new(CLI);
    cmd.env_clear()
        .env("HOME", dir)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LLMTODO_DATA_DIR", dir.join("data"))
        .env("LLMTODO_NO_GITHUB", "1")
        .current_dir(dir);
    cmd
}

#[test]
fn server_run_never_calls_git() {
    let dir = tempfile::tempdir().unwrap();
    let bin = git_stub(dir.path());

    // Another command does call git, so the stub is the git the CLI finds.
    // A broken `.llmtodo.toml` stops `init` before it starts a server.
    std::fs::write(dir.path().join(".llmtodo.toml"), "team = [").unwrap();
    cli(dir.path(), &bin)
        .args(["--json", "--no-input", "init"])
        .output()
        .unwrap();
    std::fs::remove_file(dir.path().join(".llmtodo.toml")).unwrap();
    let marker = dir.path().join("git-called");
    assert!(marker.exists(), "the git stub was not used");
    std::fs::remove_file(&marker).unwrap();

    let mut server = cli(dir.path(), &bin)
        .args(["server", "run", "--port", "0", "--no-github"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let info = dir.path().join("data/server.json");
    let start = Instant::now();
    while !info.exists() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let started = info.exists();
    server.kill().unwrap();
    server.wait().unwrap();

    assert!(started, "the server did not start");
    assert!(
        !marker.exists(),
        "server run called git: {}",
        std::fs::read_to_string(&marker).unwrap_or_default()
    );
}
