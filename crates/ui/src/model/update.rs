//! Restart to update. The app knows the commit it was built from, and
//! `scripts/publish` writes the commit of the installed bundle into it. When
//! the two differ, the title bar offers a restart onto the installed bundle.
//!
//! Update to a release (LLM-918). The app also asks GitHub for the latest
//! release, and offers a newer one. The parts with no network are here: the
//! answer's parser, the version check and where the answer comes from.
//!
//! The restart runs a small shell helper that outlives the app. It waits
//! until the app has quit, stops the server so the next start uses the new
//! binary, and opens the bundle. The app cannot stop the server itself: its
//! API thread would start the old binary again before the app quits.

use std::path::{Path, PathBuf};
use std::process::Command;

use llmtodo_core::bundle;

/// The commit this app was built from, from `build.rs`.
pub const BUILD_COMMIT: &str = env!("LLMTODO_BUILD_COMMIT");

/// What the app compares to find a new build.
#[derive(Debug, Clone)]
pub struct UpdateWatch {
    pub bundle: PathBuf,
    pub own: String,
}

impl UpdateWatch {
    /// The watch for this process, or `None` for a preview or demo window.
    pub fn from_env(data_dir: &Path) -> Option<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let exe = std::env::current_exe().ok();
        let bundle = bundle::installed_bundle();
        enabled(data_dir, home.as_deref(), exe.as_deref(), &bundle).then(|| Self {
            bundle,
            own: BUILD_COMMIT.to_string(),
        })
    }

    /// The installed bundle's commit, when it differs from this build.
    pub fn newer(&self) -> Option<String> {
        bundle::bundle_commit(&self.bundle).filter(|c| *c != self.own)
    }
}

/// The button shows only for the owner's real app: one on the real data
/// folder, or one that runs from the installed bundle.
pub fn enabled(data_dir: &Path, home: Option<&Path>, exe: Option<&Path>, bundle: &Path) -> bool {
    let real = home.is_some_and(|h| {
        let real = crate::model::trackers::real_dir(h);
        match (real.canonicalize(), data_dir.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => real == data_dir,
        }
    });
    real || exe.is_some_and(|e| bundle::runs_from(e, bundle))
}

/// The helper that finishes a restart after the app quits.
#[derive(Debug, Clone)]
pub struct Restart {
    /// The app's process. The helper waits until it is gone.
    pub pid: u32,
    pub data_dir: PathBuf,
    pub bundle: PathBuf,
    /// The CLI that stops the server. The bundle's own copy when it has one.
    pub cli: Option<PathBuf>,
    /// `open` on macOS. Tests pass another command.
    pub open: String,
}

/// Waits for the app, stops the folder's server, waits until the server
/// lets go of its lock, then opens the bundle.
const HELPER: &str = r#"
pid=$1 data=$2 bundle=$3 cli=$4 open=$5
while kill -0 "$pid" 2>/dev/null; do sleep 0.1; done
if [ -n "$cli" ]; then
  LLMTODO_DATA_DIR="$data" "$cli" server stop --no-input --json || true
  i=0
  while /usr/sbin/lsof -t "$data/server.lock" >/dev/null 2>&1 && [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
  done
fi
$open "$bundle"
"#;

impl Restart {
    pub fn new(data_dir: &Path, bundle: &Path, fallback_cli: Option<PathBuf>) -> Self {
        let inside = bundle.join("Contents/MacOS/llmtodo");
        Self {
            pid: std::process::id(),
            data_dir: data_dir.to_path_buf(),
            bundle: bundle.to_path_buf(),
            cli: Some(inside).filter(|p| p.is_file()).or(fallback_cli),
            open: std::env::var("LLMTODO_OPEN_COMMAND").unwrap_or_else(|_| "open".into()),
        }
    }

    /// The helper command. Its output goes to `restart.log` in the data
    /// folder. It runs in its own process group, so a Ctrl-C in the
    /// terminal of a `cargo run` app cannot stop it halfway.
    pub fn command(&self) -> Command {
        let mut c = Command::new("/bin/sh");
        c.arg("-c")
            .arg(HELPER)
            .arg("llmtodo-restart")
            .arg(self.pid.to_string())
            .arg(&self.data_dir)
            .arg(&self.bundle)
            .arg(self.cli.as_deref().unwrap_or(Path::new("")))
            .arg(&self.open)
            .stdin(std::process::Stdio::null());
        if let Ok(log) = std::fs::File::create(self.data_dir.join("restart.log"))
            && let Ok(err) = log.try_clone()
        {
            c.stdout(log).stderr(err);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c
    }
}

/// The newest release on GitHub. The app asks for it once a day.
pub const LATEST_URL: &str = "https://api.github.com/repos/xavortm/llmtodo/releases/latest";

/// `LLMTODO_NO_UPDATE_CHECK=1` turns the GitHub check off.
pub const NO_CHECK_ENV: &str = "LLMTODO_NO_UPDATE_CHECK";
/// Another URL to ask instead of `LATEST_URL`, such as a local fake.
pub const URL_ENV: &str = "LLMTODO_UPDATE_URL";
/// A file that holds GitHub's answer. The app reads it instead of asking
/// the network, so a preview can show a newer release.
pub const ANSWER_ENV: &str = "LLMTODO_UPDATE_ANSWER";

/// A published release with a DMG for this Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The version without the `v`, such as `0.2.0`.
    pub version: String,
    /// The release page on GitHub.
    pub page_url: String,
    pub dmg_url: String,
    pub size: u64,
    /// The DMG's SHA-256 in hex, when GitHub reports one.
    pub sha256: Option<String>,
}

/// The DMG asset name for a version, as `scripts/release` writes it.
pub fn dmg_name(version: &str) -> String {
    format!("llmtodo-{version}-arm64.dmg")
}

/// Reads GitHub's answer to `GET /repos/{owner}/{repo}/releases/latest`.
/// `None` when the answer is not a release, or has no DMG for this Mac.
pub fn parse_latest(json: &str) -> Option<Release> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = value.get("tag_name")?.as_str()?;
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let page_url = value.get("html_url")?.as_str()?.to_string();
    let name = dmg_name(&version);
    let asset = value
        .get("assets")?
        .as_array()?
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))?;
    Some(Release {
        version,
        page_url,
        dmg_url: asset.get("browser_download_url")?.as_str()?.to_string(),
        size: asset.get("size")?.as_u64()?,
        sha256: asset
            .get("digest")
            .and_then(|d| d.as_str())
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_string),
    })
}

/// Whether the release is a newer version than the running app.
pub fn is_newer(running: &str, release: &Release) -> bool {
    llmtodo_client::version_older(running, &release.version)
}

/// The version of the running app.
pub fn running_version() -> &'static str {
    llmtodo_client::types::VERSION
}

/// The `User-Agent` GitHub asks every API call to send.
pub fn user_agent() -> String {
    format!("llmtodo/{}", running_version())
}

/// Where the app reads the latest release from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseSource {
    /// Ask this URL over the network.
    Url(String),
    /// Read GitHub's answer from this file. No network.
    Answer(PathBuf),
}

impl ReleaseSource {
    /// The source for this process, or `None` when the app must not check.
    /// `watched` says whether the app has an `UpdateWatch`.
    pub fn from_env(watched: bool) -> Option<Self> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        Self::choose(
            watched,
            var(NO_CHECK_ENV).as_deref(),
            var(ANSWER_ENV).map(PathBuf::from),
            var(URL_ENV),
        )
    }

    /// `LLMTODO_NO_UPDATE_CHECK=1` turns every check off. A fixed answer
    /// needs no network, so it works in a preview too. A network check runs
    /// only for the installed app: one with an `UpdateWatch`, which a
    /// preview and a test window never have.
    pub fn choose(
        watched: bool,
        no_check: Option<&str>,
        answer: Option<PathBuf>,
        url: Option<String>,
    ) -> Option<Self> {
        if no_check.is_some_and(|v| v.trim() == "1") {
            return None;
        }
        if let Some(path) = answer {
            return Some(Self::Answer(path));
        }
        watched.then(|| Self::Url(url.unwrap_or_else(|| LATEST_URL.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V010: &str = include_str!("testdata/release-v0.1.0.json");

    #[test]
    fn parse_latest_reads_the_real_v0_1_0_answer() {
        let release = parse_latest(V010).unwrap();
        assert_eq!(
            release,
            Release {
                version: "0.1.0".into(),
                page_url: "https://github.com/xavortm/llmtodo/releases/tag/v0.1.0".into(),
                dmg_url: "https://github.com/xavortm/llmtodo/releases/download/v0.1.0/llmtodo-0.1.0-arm64.dmg".into(),
                size: 41996110,
                sha256: Some(
                    "0e93380176788162f84e749af4564b0e8b001808f1a999be14c2fd6b1e83adfe".into()
                ),
            }
        );
    }

    #[test]
    fn a_release_without_the_dmg_is_none() {
        let mut value: serde_json::Value = serde_json::from_str(V010).unwrap();
        value["assets"][0]["name"] = "llmtodo-0.1.0-x86_64.dmg".into();
        assert_eq!(parse_latest(&value.to_string()), None);
        value["assets"] = serde_json::json!([]);
        assert_eq!(parse_latest(&value.to_string()), None);
        assert_eq!(parse_latest("{\"message\":\"Not Found\"}"), None);
        assert_eq!(parse_latest("not json"), None);
    }

    #[test]
    fn a_release_without_a_digest_has_no_sha256() {
        let mut value: serde_json::Value = serde_json::from_str(V010).unwrap();
        value["assets"][0].as_object_mut().unwrap().remove("digest");
        assert_eq!(parse_latest(&value.to_string()).unwrap().sha256, None);
    }

    #[test]
    fn only_a_higher_version_is_newer() {
        let release = |v: &str| Release {
            version: v.into(),
            ..parse_latest(V010).unwrap()
        };
        assert!(is_newer("0.1.0", &release("0.2.0")));
        assert!(is_newer("0.1.9", &release("0.1.10")));
        assert!(!is_newer("0.1.0", &release("0.1.0")));
        assert!(!is_newer("0.2.0", &release("0.1.0")));
        assert!(!is_newer("0.1.10", &release("0.1.9")));
    }

    #[test]
    fn the_preview_fixture_is_newer_than_this_build() {
        let fake = parse_latest(include_str!("testdata/release-preview.json")).unwrap();
        assert!(
            is_newer(running_version(), &fake),
            "bump the preview fixture"
        );
    }

    /// No network check in a preview or a test window, or with
    /// `LLMTODO_NO_UPDATE_CHECK=1`.
    #[test]
    fn the_check_runs_only_where_it_should() {
        let answer = || Some(PathBuf::from("/fake/answer.json"));
        assert_eq!(
            ReleaseSource::choose(true, None, None, None),
            Some(ReleaseSource::Url(LATEST_URL.into()))
        );
        assert_eq!(
            ReleaseSource::choose(true, None, None, Some("http://127.0.0.1:1/x".into())),
            Some(ReleaseSource::Url("http://127.0.0.1:1/x".into()))
        );
        // A preview or a test window has no UpdateWatch.
        assert_eq!(ReleaseSource::choose(false, None, None, None), None);
        assert_eq!(
            ReleaseSource::choose(false, None, None, Some("http://x".into())),
            None
        );
        assert_eq!(ReleaseSource::choose(true, Some("1"), None, None), None);
        assert_eq!(ReleaseSource::choose(true, Some("1"), answer(), None), None);
        assert_eq!(
            ReleaseSource::choose(true, Some("0"), None, None),
            Some(ReleaseSource::Url(LATEST_URL.into()))
        );
        // A fixed answer reads a file, so a preview may use it.
        assert_eq!(
            ReleaseSource::choose(false, None, answer(), None),
            Some(ReleaseSource::Answer("/fake/answer.json".into()))
        );
    }

    #[test]
    fn only_the_real_folder_or_the_bundle_offers_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let real = crate::model::trackers::real_dir(home.path());
        std::fs::create_dir_all(&real).unwrap();
        let bundle = home.path().join("Applications/llmtodo.app");
        let in_bundle = bundle.join("Contents/MacOS/llmtodo-app");
        std::fs::create_dir_all(in_bundle.parent().unwrap()).unwrap();
        std::fs::write(&in_bundle, "").unwrap();
        let preview = tempfile::tempdir().unwrap();
        let debug = Path::new("/repo/target/debug/llmtodo-app");

        assert!(enabled(&real, Some(home.path()), Some(debug), &bundle));
        assert!(enabled(
            preview.path(),
            Some(home.path()),
            Some(&in_bundle),
            &bundle
        ));
        assert!(!enabled(
            preview.path(),
            Some(home.path()),
            Some(debug),
            &bundle
        ));
        assert!(!enabled(preview.path(), None, None, &bundle));
    }

    #[test]
    fn a_different_installed_commit_is_newer() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("llmtodo.app");
        let watch = UpdateWatch {
            bundle: bundle.clone(),
            own: "aaa".into(),
        };
        assert_eq!(watch.newer(), None);
        std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        std::fs::write(bundle.join(bundle::COMMIT_FILE), "aaa\n").unwrap();
        assert_eq!(watch.newer(), None);
        std::fs::write(bundle.join(bundle::COMMIT_FILE), "bbb\n").unwrap();
        assert_eq!(watch.newer().as_deref(), Some("bbb"));
    }

    /// The helper waits for the app, stops the server with the CLI and
    /// opens the bundle, in that order.
    #[test]
    fn the_helper_waits_then_stops_then_opens() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("steps");
        let fake = |name: &str, line: &str| {
            let path = dir.path().join(name);
            std::fs::write(
                &path,
                format!("#!/bin/sh\necho \"{line} $*\" >> '{}'\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            path
        };
        let cli = fake("cli", "stop");
        let open = fake("open", "open");
        let mut app = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let restart = Restart {
            pid: app.id(),
            data_dir: dir.path().to_path_buf(),
            bundle: dir.path().join("llmtodo.app"),
            cli: Some(cli),
            open: open.display().to_string(),
        };
        let mut helper = restart.command().spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!log.exists(), "the helper ran before the app quit");
        app.wait().unwrap();
        assert!(helper.wait().unwrap().success());
        let steps = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = steps.lines().collect();
        assert_eq!(lines.len(), 2, "{steps}");
        assert!(lines[0].starts_with("stop server stop"), "{steps}");
        assert!(
            lines[1].starts_with("open ") && lines[1].ends_with("llmtodo.app"),
            "{steps}"
        );
    }
}
