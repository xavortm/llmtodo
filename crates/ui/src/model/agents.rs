//! Set Up Agents, the model side (LLM-915). A person who downloads the app
//! has `llmtodo` only inside the bundle. This module links the bundle's CLI
//! onto the `PATH` and installs the agent skill with that CLI. LLM-917 adds
//! the button that calls it.
//!
//! The link is a symlink, `/usr/local/bin/llmtodo` to
//! `<bundle>/Contents/MacOS/llmtodo`, so it follows the bundle through
//! updates. The skill comes from the bundle's own CLI (`skill install`), so
//! the skill files stay embedded in one place.
//!
//! Every path and the privileged step are inputs, so tests never touch the
//! real `/usr/local/bin`, the real `~/.claude` or a real password dialog.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

/// Replaces `/usr/local/bin` for the link folder, for tests and previews.
pub const LINK_DIR_ENV: &str = "LLMTODO_CLI_LINK_DIR";

/// What the app says when the bundle cannot set itself up.
pub const MOVE_TO_APPLICATIONS: &str = "Move llmtodo to Applications first.";

/// The CLI's path inside a bundle.
pub fn cli_in_bundle(bundle: &Path) -> PathBuf {
    bundle.join("Contents/MacOS/llmtodo")
}

/// The folder that holds the link: `LLMTODO_CLI_LINK_DIR`, else
/// `/usr/local/bin`.
pub fn link_dir() -> PathBuf {
    std::env::var_os(LINK_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin"))
}

/// The link's path in `dir`.
pub fn link_path(dir: &Path) -> PathBuf {
    dir.join("llmtodo")
}

/// False when the bundle is under `/Volumes/` (opened from the DMG), or
/// macOS ran a quarantined copy from `/AppTranslocation/`. The app then
/// says [`MOVE_TO_APPLICATIONS`].
pub fn can_set_up(bundle: &Path) -> bool {
    let text = bundle.to_string_lossy();
    !(text.starts_with("/Volumes/") || text.contains("/AppTranslocation/"))
}

// ---- the CLI link ----

/// The state of the CLI link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliLink {
    /// A symlink to this bundle's CLI.
    Linked,
    /// Nothing at the link path.
    Missing,
    /// A symlink to another path, such as an older bundle.
    Elsewhere(PathBuf),
    /// A file that is not a symlink, such as a Homebrew or cargo copy.
    NotALink,
}

/// Reads the link at `link` against the CLI path `target`.
pub fn cli_link_status(link: &Path, target: &Path) -> CliLink {
    match std::fs::symlink_metadata(link) {
        Err(_) => CliLink::Missing,
        Ok(m) if m.file_type().is_symlink() => match std::fs::read_link(link) {
            Ok(to) if to == target => CliLink::Linked,
            Ok(to) => CliLink::Elsewhere(to),
            Err(_) => CliLink::Missing,
        },
        Ok(_) => CliLink::NotALink,
    }
}

/// What the privileged step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Escalation {
    Done,
    /// The person closed the password dialog.
    Cancelled,
    Failed(String),
}

/// What [`link_cli`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOutcome {
    /// The link was already right. Nothing changed.
    AlreadyLinked,
    /// The link was made. `privileged` says whether it needed `escalate`.
    Linked { privileged: bool },
    /// The person cancelled the password dialog. Not an error.
    Cancelled,
}

/// Why [`link_cli`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// A file that is not a symlink sits at the path. It is never replaced.
    NotALink(PathBuf),
    Failed(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::NotALink(p) => write!(
                f,
                "{} is a file that llmtodo did not link. Remove it to link the app's CLI.",
                p.display()
            ),
            LinkError::Failed(m) => f.write_str(m),
        }
    }
}

/// Links `link` to `target`. `escalate(link, target)` is the privileged
/// step: [`osascript_escalate`] in the app, a fake in tests.
///
/// - A symlink to `target` already: nothing changes.
/// - A file that is not a symlink: refused, and never replaced.
/// - Missing, or a symlink elsewhere: replaced with no privileges first.
/// - When that fails for lack of permission, or the folder is missing:
///   `escalate` runs.
///
/// After a new link, the quarantine flag leaves `target`, because the person
/// already approved the app and a quarantined CLI can show a Gatekeeper
/// dialog from a terminal.
pub fn link_cli(
    link: &Path,
    target: &Path,
    escalate: impl FnOnce(&Path, &Path) -> Escalation,
) -> Result<LinkOutcome, LinkError> {
    match cli_link_status(link, target) {
        CliLink::Linked => return Ok(LinkOutcome::AlreadyLinked),
        CliLink::NotALink => return Err(LinkError::NotALink(link.to_path_buf())),
        CliLink::Missing | CliLink::Elsewhere(_) => {}
    }
    let privileged = match replace_link(link, target) {
        Ok(()) => false,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
            ) =>
        {
            match escalate(link, target) {
                Escalation::Done => true,
                Escalation::Cancelled => return Ok(LinkOutcome::Cancelled),
                Escalation::Failed(m) => return Err(LinkError::Failed(m)),
            }
        }
        Err(e) => {
            return Err(LinkError::Failed(format!(
                "Could not link {}: {e}",
                link.display()
            )));
        }
    };
    if cli_link_status(link, target) != CliLink::Linked {
        return Err(LinkError::Failed(format!(
            "{} does not point to {} after linking",
            link.display(),
            target.display()
        )));
    }
    remove_quarantine(target);
    Ok(LinkOutcome::Linked { privileged })
}

/// Makes a temporary symlink next to `link`, then renames it over `link`,
/// so `link` never goes missing half way.
fn replace_link(link: &Path, target: &Path) -> std::io::Result<()> {
    let tmp = link.with_file_name(format!(".llmtodo-link-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    std::fs::rename(&tmp, link).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `xattr -d com.apple.quarantine <target>`. A failure is ignored: the flag
/// is often not there.
fn remove_quarantine(target: &Path) {
    let _ = Command::new("/usr/bin/xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(target)
        .output();
}

/// Quotes `s` as one word for `/bin/sh`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The privileged command: makes the folder and the link.
pub fn link_shell_command(link: &Path, target: &Path) -> String {
    let dir = link.parent().unwrap_or(Path::new("/"));
    format!(
        "mkdir -p {} && ln -sfn {} {}",
        shell_quote(&dir.to_string_lossy()),
        shell_quote(&target.to_string_lossy()),
        shell_quote(&link.to_string_lossy()),
    )
}

/// The AppleScript that runs `command` with an administrator password
/// dialog. `\` and `"` are escaped for the AppleScript string.
pub fn admin_script(command: &str) -> String {
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    format!("do shell script \"{escaped}\" with administrator privileges")
}

/// The real privileged step. macOS shows its own password dialog. It is
/// not run by any test.
pub fn osascript_escalate(link: &Path, target: &Path) -> Escalation {
    let script = admin_script(&link_shell_command(link, target));
    match Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .output()
    {
        Err(e) => Escalation::Failed(format!("Could not run osascript: {e}")),
        Ok(out) if out.status.success() => Escalation::Done,
        Ok(out) => classify_osascript_failure(&String::from_utf8_lossy(&out.stderr)),
    }
}

/// osascript's "User canceled." (error -128) is a cancel, not an error.
pub fn classify_osascript_failure(stderr: &str) -> Escalation {
    if stderr.contains("User canceled") || stderr.contains("(-128)") {
        Escalation::Cancelled
    } else {
        Escalation::Failed(stderr.trim().to_string())
    }
}

// ---- the skill ----

/// The state of the skill files, from `skill status`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SkillStatus {
    pub files: Vec<SkillFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SkillFile {
    pub file: String,
    /// `missing`, `current`, `outdated` or `foreign`.
    pub state: String,
}

impl SkillStatus {
    pub fn outdated(&self) -> usize {
        self.files.iter().filter(|f| f.state == "outdated").count()
    }
}

/// What `skill install` did, counted by action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillInstall {
    /// Files written for the first time or updated or replaced.
    pub written: usize,
    pub unchanged: usize,
    /// Files the person edited, which the CLI keeps.
    pub kept: usize,
}

impl SkillInstall {
    /// The line for the person, such as "kept 1 file you edited".
    pub fn message(&self) -> String {
        if self.kept == 0 {
            "Skill installed.".to_string()
        } else {
            let files = if self.kept == 1 { "file" } else { "files" };
            format!("Skill installed, kept {} {files} you edited.", self.kept)
        }
    }
}

#[derive(Deserialize)]
struct Report {
    files: Vec<ReportFile>,
}

#[derive(Deserialize)]
struct ReportFile {
    action: String,
}

fn cli_command(cli: &Path, claude_config_dir: Option<&Path>, args: &[&str]) -> Command {
    let mut c = Command::new(cli);
    c.args(args).arg("--no-input").arg("--json");
    if let Some(dir) = claude_config_dir {
        c.env("CLAUDE_CONFIG_DIR", dir);
    }
    c
}

/// Runs `<cli> skill status --json`. `claude_config_dir` replaces
/// `~/.claude` for the CLI, for tests.
pub fn skill_status(cli: &Path, claude_config_dir: Option<&Path>) -> Result<SkillStatus, String> {
    let out = cli_command(cli, claude_config_dir, &["skill", "status"])
        .output()
        .map_err(|e| format!("Could not run {}: {e}", cli.display()))?;
    if !out.status.success() {
        return Err(failure_text(&out));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("Unreadable skill status: {e}"))
}

/// Runs `<cli> skill install --json`. Exit code 1 with kept files is a
/// partial success, so it returns `Ok` with `kept` set.
pub fn install_skill(cli: &Path, claude_config_dir: Option<&Path>) -> Result<SkillInstall, String> {
    let out = cli_command(cli, claude_config_dir, &["skill", "install"])
        .output()
        .map_err(|e| format!("Could not run {}: {e}", cli.display()))?;
    let code = out.status.code();
    if code != Some(0) && code != Some(1) {
        return Err(failure_text(&out));
    }
    let Ok(report) = serde_json::from_slice::<Report>(&out.stdout) else {
        return Err(failure_text(&out));
    };
    let count = |f: fn(&str) -> bool| report.files.iter().filter(|r| f(&r.action)).count();
    let install = SkillInstall {
        written: count(|a| matches!(a, "installed" | "updated" | "replaced")),
        unchanged: count(|a| a == "unchanged"),
        kept: count(|a| a == "kept"),
    };
    if code == Some(1) && install.kept == 0 {
        return Err(failure_text(&out));
    }
    Ok(install)
}

/// Installs the skill only when `skill status` shows an outdated file, so
/// an app update also updates the skill. `Ok(None)` means nothing was
/// outdated. The CLI keeps files the person edited.
pub fn refresh_skill(
    cli: &Path,
    claude_config_dir: Option<&Path>,
) -> Result<Option<SkillInstall>, String> {
    if skill_status(cli, claude_config_dir)?.outdated() == 0 {
        return Ok(None);
    }
    install_skill(cli, claude_config_dir).map(Some)
}

fn failure_text(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err.trim();
    if err.is_empty() {
        format!("The llmtodo CLI failed with {}", out.status)
    } else {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    fn target(dir: &Path) -> PathBuf {
        let t = dir.join("bundle/Contents/MacOS/llmtodo");
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(&t, "#!/bin/sh\n").unwrap();
        t
    }

    fn never(_: &Path, _: &Path) -> Escalation {
        panic!("escalate must not run");
    }

    #[test]
    fn a_missing_link_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("bin-llmtodo");
        let out = link_cli(&link, &t, never).unwrap();
        assert_eq!(out, LinkOutcome::Linked { privileged: false });
        assert_eq!(std::fs::read_link(&link).unwrap(), t);
    }

    #[test]
    fn a_stale_symlink_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("llmtodo");
        std::os::unix::fs::symlink("/nowhere/old", &link).unwrap();
        assert_eq!(
            cli_link_status(&link, &t),
            CliLink::Elsewhere(PathBuf::from("/nowhere/old"))
        );
        link_cli(&link, &t, never).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), t);
    }

    #[test]
    fn a_correct_symlink_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("llmtodo");
        std::os::unix::fs::symlink(&t, &link).unwrap();
        assert_eq!(cli_link_status(&link, &t), CliLink::Linked);
        assert_eq!(
            link_cli(&link, &t, never).unwrap(),
            LinkOutcome::AlreadyLinked
        );
    }

    #[test]
    fn a_regular_file_is_refused_and_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("llmtodo");
        std::fs::write(&link, "cargo copy").unwrap();
        assert_eq!(cli_link_status(&link, &t), CliLink::NotALink);
        let err = link_cli(&link, &t, never).unwrap_err();
        assert_eq!(err, LinkError::NotALink(link.clone()));
        assert!(err.to_string().contains(&*link.to_string_lossy()));
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "cargo copy");
    }

    #[test]
    fn a_folder_with_mode_555_calls_escalate() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let link = dir.join("llmtodo");
        let calls = Cell::new(0);
        let out = link_cli(&link, &t, |l, tg| {
            calls.set(calls.get() + 1);
            assert_eq!((l, tg), (link.as_path(), t.as_path()));
            // The fake does what the privileged shell command would do.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(tg, l).unwrap();
            Escalation::Done
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(out.unwrap(), LinkOutcome::Linked { privileged: true });
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_missing_folder_calls_escalate() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("no/such/dir/llmtodo");
        let out = link_cli(&link, &t, |_, _| Escalation::Failed("no".into()));
        assert_eq!(out, Err(LinkError::Failed("no".into())));
    }

    #[test]
    fn user_canceled_is_a_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let t = target(tmp.path());
        let link = tmp.path().join("no-dir/llmtodo");
        let out = link_cli(&link, &t, |_, _| {
            classify_osascript_failure("execution error: User canceled. (-128)")
        });
        assert_eq!(out.unwrap(), LinkOutcome::Cancelled);
        assert_eq!(
            classify_osascript_failure("execution error: boom (1)"),
            Escalation::Failed("execution error: boom (1)".into())
        );
    }

    #[test]
    fn the_shell_command_links_a_path_with_a_space_a_quote_and_a_double_quote() {
        let tmp = tempfile::tempdir().unwrap();
        let weird = tmp.path().join("my app's \"best\" llmtodo.app");
        let t = weird.join("Contents/MacOS/llmtodo");
        std::fs::create_dir_all(t.parent().unwrap()).unwrap();
        std::fs::write(&t, "x").unwrap();
        let link = tmp.path().join("new dir/llmtodo");
        let cmd = link_shell_command(&link, &t);
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_link(&link).unwrap(), t);
    }

    #[test]
    fn the_applescript_string_escapes_backslash_and_double_quote() {
        assert_eq!(
            admin_script(r#"echo 'a\b' "c""#),
            r#"do shell script "echo 'a\\b' \"c\"" with administrator privileges"#
        );
    }

    #[test]
    fn can_set_up_refuses_a_dmg_and_a_translocated_copy() {
        assert!(!can_set_up(Path::new("/Volumes/llmtodo/llmtodo.app")));
        assert!(!can_set_up(Path::new(
            "/private/var/folders/x/AppTranslocation/ABC/d/llmtodo.app"
        )));
        assert!(can_set_up(Path::new("/Applications/llmtodo.app")));
        assert!(can_set_up(Path::new("/Users/a/Applications/llmtodo.app")));
    }

    /// A fake CLI: prints `body` and exits with `code`.
    fn fake_cli(dir: &Path, name: &str, body: &str, code: i32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncat <<'EOF'\n{body}\nEOF\nexit {code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    const REPORT: &str = r#"{"dir":"/x","files":[{"file":"SKILL.md","action":"installed"},{"file":"guide.md","action":"unchanged"}]}"#;
    const KEPT: &str = r#"{"dir":"/x","files":[{"file":"SKILL.md","action":"kept"},{"file":"guide.md","action":"updated"}]}"#;

    #[test]
    fn install_skill_counts_the_report() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = fake_cli(tmp.path(), "ok", REPORT, 0);
        let r = install_skill(&cli, None).unwrap();
        assert_eq!(
            r,
            SkillInstall {
                written: 1,
                unchanged: 1,
                kept: 0
            }
        );
        assert_eq!(r.message(), "Skill installed.");
    }

    #[test]
    fn install_skill_with_kept_files_is_a_partial_success() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = fake_cli(tmp.path(), "kept", KEPT, 1);
        let r = install_skill(&cli, None).unwrap();
        assert_eq!(r.kept, 1);
        assert_eq!(r.message(), "Skill installed, kept 1 file you edited.");
    }

    #[test]
    fn install_skill_fails_on_a_real_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = fake_cli(tmp.path(), "bad", "not json", 1);
        assert!(install_skill(&bad, None).is_err());
        let crash = fake_cli(tmp.path(), "crash", "", 2);
        assert!(install_skill(&crash, None).is_err());
        assert!(install_skill(&tmp.path().join("missing"), None).is_err());
    }

    #[test]
    fn refresh_skill_installs_only_when_a_file_is_outdated() {
        let tmp = tempfile::tempdir().unwrap();
        // One script that answers `status` or `install` and logs the call.
        let log = tmp.path().join("calls");
        let make = |name: &str, state: &str| {
            let path = tmp.path().join(name);
            let status =
                format!(r#"{{"dir":"/x","files":[{{"file":"SKILL.md","state":"{state}"}}]}}"#);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho \"$2\" >> {log}\nif [ \"$2\" = status ]; then echo '{status}'; else echo '{REPORT}'; fi\n",
                    log = shell_quote(&log.to_string_lossy()),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        for state in ["current", "foreign", "missing"] {
            assert_eq!(refresh_skill(&make("a", state), None).unwrap(), None);
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "status\n".repeat(3));
        let r = refresh_skill(&make("b", "outdated"), None).unwrap();
        assert_eq!(r.unwrap().written, 1);
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .ends_with("status\ninstall\n")
        );
    }

    #[test]
    fn the_claude_config_dir_reaches_the_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("env-cli");
        std::fs::write(
            &path,
            "#!/bin/sh\necho \"{\\\"files\\\":[{\\\"file\\\":\\\"$CLAUDE_CONFIG_DIR\\\",\\\"state\\\":\\\"current\\\"}]}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = skill_status(&path, Some(Path::new("/tmp/cfg"))).unwrap();
        assert_eq!(s.files[0].file, "/tmp/cfg");
    }
}
