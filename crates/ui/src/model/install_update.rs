//! Update in place (LLM-919). A click on "Update to <version>" downloads
//! the release's DMG, checks it, copies the app out of it and swaps it with
//! the running bundle. The title bar then offers Restart to update.
//!
//! The app writes the download itself, so the file carries no
//! `com.apple.quarantine` flag and Gatekeeper does not ask again. So the
//! app must check what it got, and the trust rests on one thing: the
//! SHA-256 in GitHub's answer, which comes over HTTPS. Releases are ad-hoc
//! signed (SPEC decision 55), and `codesign --verify` passes for any ad-hoc
//! signature, so the signature check proves only that the copy is whole,
//! not who built it. When the running app carries a real Team ID, the copy
//! must carry the same one. The bundle ID and the version are checked too.
//! Any failure leaves the running bundle untouched, and the app falls back
//! to the release page.
//!
//! This file has no GPUI and no network: the caller passes the download.

use std::ffi::{CString, OsStr};
use std::future::Future;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use llmtodo_core::bundle;
use sha2::Digest as _;

use crate::model::update::{Release, UpdateWatch, dmg_name};

/// The bundle ID a release must carry, as `scripts/bundle-macos` writes it.
pub const BUNDLE_ID: &str = "dev.llmtodo.app";
/// The app's folder inside the DMG, as `scripts/release` builds it.
pub const APP_IN_DMG: &str = "llmtodo.app";
/// The folder in the data folder that holds a download while it runs.
pub const UPDATES_DIR: &str = "updates";
/// The new copy's name beside the bundle, followed by the app's pid. The
/// copy sits in the same folder, so the swap is a rename on one disk.
pub const COPY_PREFIX: &str = ".llmtodo.app.update.";
/// `LLMTODO_UPDATE_INSTALL=ok` or `fail` replaces the installer with a fake
/// that touches no file, so a preview can show each state.
pub const FAKE_ENV: &str = "LLMTODO_UPDATE_INSTALL";

/// Why the app may not replace `bundle` in place, or `Ok` when it may. It
/// must be a `.app` in an `Applications` folder, not on a disk image and not
/// a translocated copy, and the app must be able to write the bundle and its
/// folder.
pub fn can_update_in_place(bundle: &Path) -> Result<(), String> {
    if bundle.starts_with("/Volumes") {
        return Err("the app runs from a disk image; drag it into Applications first".into());
    }
    if bundle
        .components()
        .any(|c| c.as_os_str() == "AppTranslocation")
    {
        return Err("macOS runs the app from a temporary copy; move it into Applications".into());
    }
    if bundle.extension().is_none_or(|e| e != "app") {
        return Err(format!("{} is not an app bundle", bundle.display()));
    }
    let Some(parent) = bundle.parent() else {
        return Err(format!("{} has no folder", bundle.display()));
    };
    if parent.file_name().is_none_or(|n| n != "Applications") {
        return Err("the app is not in an Applications folder".into());
    }
    for path in [bundle, parent] {
        if !writable(path) {
            return Err(format!("the app cannot write {}", path.display()));
        }
    }
    Ok(())
}

fn writable(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid C string for the length of the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// The bundle to replace for this watch: the running bundle, when the watch
/// follows it. `None` for an app run from `target`, or one that watches
/// another bundle through `LLMTODO_APP_BUNDLE`.
pub fn in_place_bundle(watch: &UpdateWatch) -> Option<PathBuf> {
    let running = bundle::running_bundle()?;
    let watched = watch.bundle.canonicalize().ok()?;
    (running == watched).then_some(running)
}

/// A finished install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The new bundle's commit.
    pub commit: String,
    /// The old bundle, when it could not be deleted after the swap. The
    /// next install's sweep removes it.
    pub leftover: Option<PathBuf>,
}

/// Why an install did not swap the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// A step failed. The app opens the release page.
    Failed(String),
    /// The bundle changed while the update downloaded, for example because
    /// `scripts/publish` ran. Nothing was swapped, and the update watch
    /// offers Restart to update for what is there now.
    BundleChanged,
}

impl From<String> for InstallError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// The preview's fake installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeInstall {
    Succeed,
    Fail,
}

impl FakeInstall {
    pub fn from_env() -> Option<Self> {
        Self::parse(&std::env::var(FAKE_ENV).ok()?)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "ok" => Some(Self::Succeed),
            "fail" => Some(Self::Fail),
            _ => None,
        }
    }

    /// What the fake reports: a made-up commit, or a reason.
    pub fn result(self) -> Result<Installed, InstallError> {
        match self {
            Self::Succeed => Ok(Installed {
                commit: "preview".into(),
                leftover: None,
            }),
            Self::Fail => Err(InstallError::Failed("the fake installer failed".into())),
        }
    }
}

/// Where one install reads and writes.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    bundle: PathBuf,
    updates: PathBuf,
    /// The running app's own commit. `None` skips the check.
    own: Option<String>,
}

impl InstallPlan {
    /// Replaces `bundle`, and downloads into `<data_dir>/updates`.
    pub fn new(bundle: PathBuf, data_dir: &Path) -> Self {
        Self {
            bundle,
            updates: data_dir.join(UPDATES_DIR),
            own: None,
        }
    }

    /// The running app's commit. When the bundle on disk is already
    /// another build, such as one `scripts/publish` swapped in just before
    /// the click, the install stops with `BundleChanged` before it
    /// downloads anything.
    pub fn with_own_commit(mut self, own: String) -> Self {
        self.own = Some(own);
        self
    }

    pub fn bundle(&self) -> &Path {
        &self.bundle
    }

    /// Installs `release` over the bundle. `download` writes the DMG to the
    /// path it gets. The download and the mount are gone afterwards, on
    /// success and on failure. It first sweeps what earlier installs left.
    pub async fn install<F, Fut>(
        &self,
        release: &Release,
        download: F,
    ) -> Result<Installed, InstallError>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        can_update_in_place(&self.bundle)?;
        check_url(&release.dmg_url)?;
        let sha256 = expected_sha256(release)?;
        check_version(&release.version)?;
        std::fs::create_dir_all(&self.updates)
            .map_err(|err| format!("could not create {}: {err}", self.updates.display()))?;
        let on_disk = bundle::bundle_commit(&self.bundle);
        if let Some(own) = &self.own
            && on_disk.as_ref() != Some(own)
        {
            return Err(InstallError::BundleChanged);
        }
        self.sweep(llmtodo_alive);
        let expect = Expect {
            commit: on_disk,
            team: team_id(&self.bundle),
        };
        // The pid keeps two apps on one data folder from sharing a file.
        let pid = std::process::id();
        let dmg = self
            .updates
            .join(format!("{pid}.{}", dmg_name(&release.version)));
        let part = self
            .updates
            .join(format!("{pid}.{}.part", dmg_name(&release.version)));
        let clean = || {
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&dmg);
        };
        clean();
        let result: Result<Installed, InstallError> = async {
            download(part.clone()).await?;
            std::fs::rename(&part, &dmg)
                .map_err(|err| format!("could not keep the download: {err}"))?;
            check_download(&dmg, release.size, &sha256)?;
            install_dmg(&dmg, &self.bundle, &release.version, &expect)
        }
        .await;
        clean();
        result
    }

    /// Removes what an install left when its app quit or crashed during
    /// it: a copy beside the bundle, a mount, a download. Each name holds
    /// the pid of the app that made it; only those whose app is gone, or
    /// this app's own, go. `alive` says whether a pid is a running llmtodo
    /// app. A stale mount is detached first, and a mount folder is never
    /// deleted recursively.
    pub fn sweep(&self, alive: impl Fn(u32) -> bool) {
        let own = std::process::id();
        let stale = |pid: u32| pid == own || !alive(pid);
        if let Some(parent) = self.bundle.parent() {
            for (name, path) in entries(parent) {
                let pid = name.strip_prefix(COPY_PREFIX).and_then(|p| p.parse().ok());
                if pid.is_some_and(stale) {
                    remove_tree(&path);
                }
            }
        }
        for (name, path) in entries(&self.updates) {
            if let Some(pid) = name.strip_prefix("mount.").and_then(|p| p.parse().ok()) {
                if stale(pid) {
                    if is_mounted(&path) {
                        detach_mount(&path);
                    }
                    if !is_mounted(&path) {
                        let _ = std::fs::remove_dir(&path);
                    }
                }
                continue;
            }
            let pid = name
                .split_once('.')
                .filter(|(_, rest)| rest.starts_with("llmtodo-"))
                .and_then(|(pid, _)| pid.parse().ok());
            if pid.is_some_and(stale) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// The sweep at app start: what an earlier install left, for a bundle that
/// can update in place. It runs commands and reads folders, so the caller
/// runs it off the UI thread.
pub fn sweep_leftovers(bundle: &Path, data_dir: &Path) {
    if can_update_in_place(bundle).is_ok() {
        InstallPlan::new(bundle.to_path_buf(), data_dir).sweep(llmtodo_alive);
    }
}

/// The names and paths in a folder. Empty when it cannot be read.
fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read.flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect()
}

/// Whether `pid` is a running llmtodo process: its executable's name starts
/// with `llmtodo`.
#[cfg(target_os = "macos")]
pub fn llmtodo_alive(pid: u32) -> bool {
    let Ok(pid) = libc::c_int::try_from(pid) else {
        return false;
    };
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is writable for the length passed.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let Ok(n) = usize::try_from(n) else {
        return false;
    };
    n > 0
        && Path::new(OsStr::from_bytes(&buf[..n]))
            .file_name()
            .is_some_and(|name| name.as_bytes().starts_with(b"llmtodo"))
}

/// Elsewhere every pid counts as alive, so the sweep removes nothing.
#[cfg(not(target_os = "macos"))]
pub fn llmtodo_alive(_pid: u32) -> bool {
    true
}

/// What the running bundle was when the install began.
#[derive(Debug, Clone, Default)]
pub struct Expect {
    /// Its commit. The swap waits for it to be the same.
    pub commit: Option<String>,
    /// Its Team ID, when it has a real signature.
    pub team: Option<String>,
}

/// The DMG comes over HTTPS. Plain HTTP only from this Mac, for a manual
/// test with a local server, and only for the first URL: every redirect
/// goes through `check_redirect`.
pub fn check_url(url: &str) -> Result<(), String> {
    check_hop(url, true)
}

/// A redirect of the download must be HTTPS, local or not.
pub fn check_redirect(url: &str) -> Result<(), String> {
    check_hop(url, false)
}

fn check_hop(url: &str, local_http: bool) -> Result<(), String> {
    let parsed =
        url::Url::parse(url).map_err(|err| format!("the download URL is not valid: {err}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("the download URL holds a user name: {url}"));
    }
    let local = match parsed.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match parsed.scheme() {
        "https" if parsed.host().is_some() => Ok(()),
        "http" if local && local_http => Ok(()),
        _ => Err(format!("the download is not HTTPS: {url}")),
    }
}

/// The SHA-256 the download must have. A release without one is refused:
/// the app installs nothing it cannot check.
fn expected_sha256(release: &Release) -> Result<String, String> {
    let sha = release
        .sha256
        .as_deref()
        .ok_or("the release has no SHA-256 to check the download against")?
        .to_ascii_lowercase();
    if sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(sha)
    } else {
        Err(format!("the release's SHA-256 is not valid: {sha}"))
    }
}

/// A version goes into file names, so it holds only plain characters.
fn check_version(version: &str) -> Result<(), String> {
    let plain = version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if plain && !version.is_empty() && !version.starts_with('.') {
        Ok(())
    } else {
        Err(format!("the release version is not valid: {version}"))
    }
}

/// The download has the size and the SHA-256 the release reports.
pub fn check_download(path: &Path, size: u64, sha256: &str) -> Result<(), String> {
    let len = std::fs::metadata(path)
        .map_err(|err| format!("could not read the download: {err}"))?
        .len();
    if len != size {
        return Err(format!("the download is {len} bytes, not {size}"));
    }
    let got = sha256_file(path).map_err(|err| format!("could not read the download: {err}"))?;
    if !got.eq_ignore_ascii_case(sha256) {
        return Err("the download's SHA-256 does not match the release".into());
    }
    Ok(())
}

/// The SHA-256 of a file, in lowercase hex.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Copies the app out of `dmg` beside `bundle`, checks the copy, then swaps
/// it in. Right before the swap, the bundle must still be the one the
/// install began with. The copy, which holds the old bundle after the swap,
/// is removed on every path; when that fails, `Installed::leftover` names
/// it and the next sweep removes it.
pub fn install_dmg(
    dmg: &Path,
    bundle: &Path,
    version: &str,
    expect: &Expect,
) -> Result<Installed, InstallError> {
    let parent = bundle
        .parent()
        .ok_or_else(|| format!("{} has no folder", bundle.display()))?;
    let pid = std::process::id();
    let copy = parent.join(format!("{COPY_PREFIX}{pid}"));
    let mount = dmg.with_file_name(format!("mount.{pid}"));
    remove_tree(&copy);
    let result = (|| {
        copy_out(dmg, &mount, &copy)?;
        let commit = check_copy(&copy, version, expect.team.as_deref())?;
        if bundle::bundle_commit(bundle) != expect.commit {
            return Err(InstallError::BundleChanged);
        }
        swap(&copy, bundle)?;
        Ok(commit)
    })();
    let leftover = (!remove_tree(&copy)).then(|| copy.clone());
    result.map(|commit| Installed { commit, leftover })
}

/// Deletes a folder tree. Whether it is gone.
fn remove_tree(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err() || std::fs::remove_dir_all(path).is_ok()
}

/// Mounts the DMG read-only, copies its app to `copy`, and always detaches.
fn copy_out(dmg: &Path, mount: &Path, copy: &Path) -> Result<(), String> {
    std::fs::create_dir_all(mount)
        .map_err(|err| format!("could not create {}: {err}", mount.display()))?;
    let attached = run(Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(mount)
        .arg(dmg));
    // The image's whole disk, from attach's first line. Detaching it
    // detaches every volume; a detach by mount point can unmount the
    // volume and leave the image attached.
    let device = attached.as_deref().ok().and_then(whole_disk);
    let result = attached.and_then(|_| {
        let app = mount.join(APP_IN_DMG);
        let real_dir = std::fs::symlink_metadata(&app).is_ok_and(|m| m.is_dir());
        if !real_dir {
            return Err(format!("the DMG holds no {APP_IN_DMG}"));
        }
        run(Command::new("/usr/bin/ditto").arg(&app).arg(copy)).map(|_| ())
    });
    match device {
        Some(device) => detach(&device),
        None => detach_mount(mount),
    }
    // Never a recursive delete here: a mount that would not detach must
    // keep its files.
    if !is_mounted(mount) {
        let _ = std::fs::remove_dir(mount);
    }
    result
}

/// The first `/dev/disk…` in `hdiutil` output: the image's whole disk.
fn whole_disk(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find(|dev| dev.starts_with("/dev/disk"))
        .map(str::to_string)
}

/// Detaches an image by its device. A busy image gets two more tries,
/// then a forced detach.
fn detach(device: &str) {
    for _ in 0..3 {
        if run(Command::new("/usr/bin/hdiutil").arg("detach").arg(device)).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let _ = run(Command::new("/usr/bin/hdiutil")
        .args(["detach", "-force"])
        .arg(device));
}

/// Detaches whatever image is mounted at `mount`, found in `hdiutil info`.
fn detach_mount(mount: &Path) {
    let Ok(info) = run(Command::new("/usr/bin/hdiutil").arg("info")) else {
        return;
    };
    let suffix = format!("\t{}", mount.display());
    for image in info.split("\n=") {
        if image.lines().any(|line| line.trim_end().ends_with(&suffix))
            && let Some(device) = whole_disk(image.trim_start_matches('='))
        {
            detach(&device);
        }
    }
}

/// Whether something is mounted at `mount`: its device differs from its
/// folder's.
fn is_mounted(mount: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    match (dev(mount), mount.parent().and_then(dev)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The copy is signed, is llmtodo, and is the release's version. Returns its
/// commit.
///
/// `codesign --verify` passes for any ad-hoc signature, and releases are
/// ad-hoc signed, so this proves the copy is whole, not who built it. The
/// SHA-256 from GitHub's HTTPS answer is what ties it to the release. When
/// the running app has a real Team ID (`team`), the copy must have it too.
fn check_copy(copy: &Path, version: &str, team: Option<&str>) -> Result<String, String> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--deep"])
        .arg(copy))
    .map_err(|err| format!("the new app's signature is not valid: {err}"))?;
    check_team(team, team_id(copy).as_deref())?;
    let plist = copy.join("Contents/Info.plist");
    let id = plist_value(&plist, "CFBundleIdentifier")?;
    if id != BUNDLE_ID {
        return Err(format!("the new app is {id}, not {BUNDLE_ID}"));
    }
    let found = plist_value(&plist, "CFBundleShortVersionString")?;
    if found != version {
        return Err(format!("the new app is version {found}, not {version}"));
    }
    bundle::bundle_commit(copy).ok_or_else(|| "the new app has no build commit".into())
}

/// The Team ID a bundle is signed with. `None` for an ad-hoc signature or
/// no signature.
pub fn team_id(bundle: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=2"])
        .arg(bundle)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    // codesign prints the details on stderr.
    let details = String::from_utf8_lossy(&out.stderr);
    details
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|team| !team.is_empty() && *team != "not set")
        .map(str::to_string)
}

/// A running app with a Team ID takes an update only from the same team.
/// An ad-hoc running app takes any signature that verifies.
pub fn check_team(running: Option<&str>, copy: Option<&str>) -> Result<(), String> {
    match running {
        Some(team) if copy != Some(team) => Err(format!(
            "the new app is not signed by the same team ({team}) as this one"
        )),
        _ => Ok(()),
    }
}

fn plist_value(plist: &Path, key: &str) -> Result<String, String> {
    run(Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist))
    .map(|out| out.trim().to_string())
    .map_err(|err| format!("could not read {key} from the new app: {err}"))
}

/// Swaps the two folders in one step, so the bundle path is never missing
/// or half written. macOS's App Management protection may refuse it.
#[cfg(target_os = "macos")]
fn swap(copy: &Path, bundle: &Path) -> Result<(), String> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|err| err.to_string());
    let (from, to) = (c(copy)?, c(bundle)?);
    // SAFETY: both are valid C strings for the length of the call.
    let done = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if done == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EPERM) {
        Err("macOS did not let the app replace itself (App Management)".into())
    } else {
        Err(format!("could not replace the app: {err}"))
    }
}

#[cfg(not(target_os = "macos"))]
fn swap(_copy: &Path, _bundle: &Path) -> Result<(), String> {
    Err("updates install in place only on macOS".into())
}

/// Runs a tool with no input. Its stdout, or why it failed.
fn run(command: &mut Command) -> Result<String, String> {
    let name = Path::new(command.get_program())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let out = command
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("could not run {name}: {err}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{name} failed: {}", err.trim()))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// A temp folder at its real path, since `/var` is a symlink on macOS.
    fn temp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn ok(command: &mut Command) {
        let out = command.output().unwrap();
        assert!(out.status.success(), "{command:?}: {out:?}");
    }

    /// A small llmtodo.app at `dir`: an Info.plist, a build-commit and a
    /// copy of `/usr/bin/true` as its executable, ad-hoc signed when `sign`.
    fn fake_app(app: &Path, id: &str, version: &str, commit: &str, sign: bool) {
        let contents = app.join("Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        std::fs::copy("/usr/bin/true", contents.join("MacOS/llmtodo-app")).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{id}</string>
  <key>CFBundleExecutable</key><string>llmtodo-app</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>
"#
            ),
        )
        .unwrap();
        std::fs::write(app.join(bundle::COMMIT_FILE), format!("{commit}\n")).unwrap();
        if sign {
            ok(Command::new("/usr/bin/codesign")
                .args(["--force", "-s", "-"])
                .arg(app));
        }
    }

    /// One `hdiutil create` at a time: on this macOS, several at once can
    /// leave their images attached.
    static CREATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A DMG at `root/<name>` that holds a fake llmtodo.app.
    fn make_dmg(root: &Path, name: &str, version: &str, commit: &str, sign: bool) -> PathBuf {
        let stage = root.join(format!("stage-{name}"));
        fake_app(&stage.join(APP_IN_DMG), BUNDLE_ID, version, commit, sign);
        let dmg = root.join(name);
        let _one = CREATE.lock().unwrap_or_else(|e| e.into_inner());
        ok(Command::new("/usr/bin/hdiutil")
            .args([
                "create",
                "-quiet",
                "-ov",
                "-volname",
                "llmtodo",
                "-format",
                "UDZO",
                "-srcfolder",
            ])
            .arg(&stage)
            .arg(&dmg));
        std::fs::remove_dir_all(&stage).unwrap();
        dmg
    }

    struct Setup {
        _dir: tempfile::TempDir,
        root: PathBuf,
        bundle: PathBuf,
        plan: InstallPlan,
    }

    /// A running bundle at version 0.1.0, commit `old`, in a temp
    /// Applications folder, and a temp data folder.
    fn setup() -> Setup {
        let (dir, root) = temp();
        let bundle = root.join("Applications/llmtodo.app");
        fake_app(&bundle, BUNDLE_ID, "0.1.0", "old", true);
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let plan = InstallPlan::new(bundle.clone(), &data);
        Setup {
            _dir: dir,
            root,
            bundle,
            plan,
        }
    }

    fn release_for(dmg: &Path, version: &str) -> Release {
        Release {
            version: version.into(),
            page_url: "https://github.com/xavortm/llmtodo/releases/tag/v0".into(),
            dmg_url: "https://example.invalid/llmtodo.dmg".into(),
            size: std::fs::metadata(dmg).unwrap().len(),
            sha256: Some(sha256_file(dmg).unwrap()),
        }
    }

    /// The fake download: copies the local DMG. No test asks the network.
    fn install(s: &Setup, release: &Release, dmg: &Path) -> Result<Installed, InstallError> {
        let dmg = dmg.to_path_buf();
        futures::executor::block_on(s.plan.install(release, |part| async move {
            std::fs::copy(&dmg, &part)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }))
    }

    /// Nothing is left: no copy beside the bundle, no download, no mount.
    fn assert_clean(s: &Setup) {
        let leftovers: Vec<_> = std::fs::read_dir(s.bundle.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "llmtodo.app")
            .collect();
        assert!(
            leftovers.is_empty(),
            "left beside the bundle: {leftovers:?}"
        );
        let updates = s.root.join("data").join(UPDATES_DIR);
        if updates.exists() {
            let left: Vec<_> = std::fs::read_dir(&updates).unwrap().collect();
            assert!(left.is_empty(), "left in updates: {left:?}");
        }
        let info = Command::new("/usr/bin/hdiutil")
            .arg("info")
            .output()
            .unwrap();
        let info = String::from_utf8_lossy(&info.stdout);
        assert!(
            !info.contains(&*s.root.to_string_lossy()),
            "a mount from the test is still attached:\n{info}"
        );
    }

    fn commit(s: &Setup) -> Option<String> {
        bundle::bundle_commit(&s.bundle)
    }

    /// The reason of a failed install.
    fn reason(result: Result<Installed, InstallError>) -> String {
        match result {
            Err(InstallError::Failed(reason)) => reason,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_good_dmg_replaces_the_running_bundle() {
        let s = setup();
        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let release = release_for(&dmg, "0.2.0");
        assert_eq!(
            install(&s, &release, &dmg),
            Ok(Installed {
                commit: "new".into(),
                leftover: None
            })
        );
        assert_eq!(commit(&s).as_deref(), Some("new"));
        let version = plist_value(
            &s.bundle.join("Contents/Info.plist"),
            "CFBundleShortVersionString",
        );
        assert_eq!(version.as_deref(), Ok("0.2.0"));
        assert_clean(&s);
    }

    #[test]
    fn a_wrong_sha256_size_or_version_leaves_the_bundle() {
        let s = setup();
        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let good = release_for(&dmg, "0.2.0");

        let wrong_sha = Release {
            sha256: Some("0".repeat(64)),
            ..good.clone()
        };
        let err = reason(install(&s, &wrong_sha, &dmg));
        assert!(err.contains("SHA-256 does not match"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        let no_sha = Release {
            sha256: None,
            ..good.clone()
        };
        let err = reason(install(&s, &no_sha, &dmg));
        assert!(err.contains("no SHA-256"), "{err}");

        let wrong_size = Release {
            size: good.size + 1,
            ..good.clone()
        };
        let err = reason(install(&s, &wrong_size, &dmg));
        assert!(err.contains("bytes, not"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        // The DMG holds 0.3.0, but the release says 0.2.0.
        let other = make_dmg(&s.root, "other.dmg", "0.3.0", "new", true);
        let err = reason(install(&s, &release_for(&other, "0.2.0"), &other));
        assert!(err.contains("version 0.3.0, not 0.2.0"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        let failed = futures::executor::block_on(s.plan.install(&good, |_| async {
            Err("the network went away".to_string())
        }));
        assert_eq!(
            failed,
            Err(InstallError::Failed("the network went away".into()))
        );
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);
    }

    #[test]
    fn an_unsigned_app_is_refused() {
        let s = setup();
        let dmg = make_dmg(&s.root, "unsigned.dmg", "0.2.0", "new", false);
        let err = reason(install(&s, &release_for(&dmg, "0.2.0"), &dmg));
        assert!(err.contains("signature is not valid"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);
    }

    #[test]
    fn only_a_writable_bundle_in_applications_updates_in_place() {
        let (_dir, root) = temp();
        let apps = root.join("Applications");
        let bundle = apps.join("llmtodo.app");
        std::fs::create_dir_all(&bundle).unwrap();
        assert_eq!(can_update_in_place(&bundle), Ok(()));

        let set_mode = |mode| {
            std::fs::set_permissions(&apps, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap()
        };
        set_mode(0o555);
        let locked = can_update_in_place(&bundle);
        set_mode(0o755);
        assert!(locked.unwrap_err().contains("cannot write"));

        assert!(can_update_in_place(Path::new("/Volumes/llmtodo/llmtodo.app")).is_err());
        let translocated =
            Path::new("/private/var/folders/xy/T/AppTranslocation/0A1B/d/Applications/llmtodo.app");
        assert!(
            can_update_in_place(translocated)
                .unwrap_err()
                .contains("temporary copy")
        );
        // A dev bundle in target/release is not an install.
        let dev = root.join("target/release/llmtodo.app");
        std::fs::create_dir_all(&dev).unwrap();
        assert!(
            can_update_in_place(&dev)
                .unwrap_err()
                .contains("Applications")
        );
    }

    #[test]
    fn the_download_must_be_https_or_this_mac() {
        assert!(check_url("https://github.com/x.dmg").is_ok());
        assert!(check_url("http://127.0.0.1:8000/x.dmg").is_ok());
        assert!(check_url("http://localhost/x.dmg").is_ok());
        assert!(check_url("http://github.com/x.dmg").is_err());
        assert!(check_url("http://127.0.0.1.evil.com/x.dmg").is_err());
        assert!(check_url("file:///tmp/x.dmg").is_err());
        // A user name before the host does not make the host local.
        assert!(check_url("http://localhost:@evil.example/x.dmg").is_err());
        assert!(check_url("http://127.0.0.1@evil.example/x.dmg").is_err());
        assert!(check_url("https://user@github.com/x.dmg").is_err());
        assert!(check_url("http://[::1]:8000/x.dmg").is_ok());
        assert!(check_url("not a url").is_err());
        // A redirect must be HTTPS, even to this Mac.
        assert!(check_redirect("https://objects.example/x.dmg").is_ok());
        assert!(check_redirect("http://127.0.0.1:8000/x.dmg").is_err());
        assert!(check_redirect("http://localhost/x.dmg").is_err());
    }

    #[test]
    fn a_version_with_a_path_in_it_is_refused() {
        assert!(check_version("0.2.0").is_ok());
        assert!(check_version("0.2.0-rc.1").is_ok());
        assert!(check_version("../x").is_err());
        assert!(check_version("a/b").is_err());
        assert!(check_version("").is_err());
    }

    #[test]
    fn the_fake_installer_reads_ok_or_fail() {
        assert_eq!(FakeInstall::parse("ok"), Some(FakeInstall::Succeed));
        assert_eq!(FakeInstall::parse("fail"), Some(FakeInstall::Fail));
        assert_eq!(FakeInstall::parse(""), None);
        assert!(FakeInstall::Fail.result().is_err());
    }

    /// A pid that no process has: a child that has exited and been waited.
    fn dead_pid() -> u32 {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// A running process whose executable is named `llmtodo-app`: a copy
    /// of `sleep`, signed again, since macOS kills a moved Apple binary.
    /// Killed on drop.
    struct FakeLlmtodo(std::process::Child);

    impl FakeLlmtodo {
        fn start(dir: &Path) -> Self {
            let exe = dir.join("llmtodo-app");
            std::fs::copy("/bin/sleep", &exe).unwrap();
            ok(Command::new("/usr/bin/codesign")
                .args(["--force", "-s", "-"])
                .arg(&exe));
            let app = Self(Command::new(&exe).arg("60").spawn().unwrap());
            // Give exec a moment, so the process path is the copy's.
            std::thread::sleep(std::time::Duration::from_millis(200));
            app
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for FakeLlmtodo {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn only_a_running_llmtodo_counts_as_alive() {
        let (_dir, root) = temp();
        let app = FakeLlmtodo::start(&root);
        assert!(llmtodo_alive(app.pid()));
        let mut other = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        assert!(!llmtodo_alive(other.id()));
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(!llmtodo_alive(dead_pid()));
    }

    /// An install that quit halfway left a copy, a download and a mount.
    /// The next install sweeps them, but keeps what a running app is using.
    #[test]
    fn an_install_sweeps_what_a_dead_app_left_and_keeps_a_live_ones() {
        let s = setup();
        let apps = s.bundle.parent().unwrap();
        let updates = s.root.join("data").join(UPDATES_DIR);
        std::fs::create_dir_all(&updates).unwrap();
        let dead = dead_pid();
        let live = FakeLlmtodo::start(&s.root);

        let dead_copy = apps.join(format!("{COPY_PREFIX}{dead}"));
        fake_app(&dead_copy, BUNDLE_ID, "0.2.0", "half", false);
        let live_copy = apps.join(format!("{COPY_PREFIX}{}", live.pid()));
        std::fs::create_dir_all(&live_copy).unwrap();
        let dead_part = updates.join(format!("{dead}.llmtodo-0.2.0-arm64.dmg.part"));
        std::fs::write(&dead_part, "half").unwrap();
        let dead_dmg = updates.join(format!("{dead}.llmtodo-0.2.0-arm64.dmg"));
        std::fs::write(&dead_dmg, "whole").unwrap();
        // Another app on the same data folder downloads the same version.
        let live_part = updates.join(format!("{}.llmtodo-0.2.0-arm64.dmg.part", live.pid()));
        std::fs::write(&live_part, "other app").unwrap();
        // A mount the dead app never detached.
        let stale = make_dmg(&s.root, "stale.dmg", "0.2.0", "stale", true);
        let dead_mount = updates.join(format!("mount.{dead}"));
        std::fs::create_dir_all(&dead_mount).unwrap();
        ok(Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&dead_mount)
            .arg(&stale));
        assert!(is_mounted(&dead_mount));
        assert!(dead_mount.join(APP_IN_DMG).exists());

        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let installed = install(&s, &release_for(&dmg, "0.2.0"), &dmg).unwrap();
        assert_eq!(installed.commit, "new");

        assert!(!dead_copy.exists());
        assert!(!dead_part.exists());
        assert!(!dead_dmg.exists());
        assert!(
            !dead_mount.exists(),
            "the stale mount was detached and removed"
        );
        assert!(live_copy.exists(), "a running app's copy stays");
        assert_eq!(std::fs::read_to_string(&live_part).unwrap(), "other app");

        drop(live);
        s.plan.sweep(llmtodo_alive);
        assert_clean(&s);
    }

    /// The old bundle could not be deleted after the swap: the install
    /// says so, and the next sweep deletes it.
    #[test]
    fn an_old_bundle_that_will_not_delete_is_named_and_swept_later() {
        let s = setup();
        let locked = s.bundle.join("Contents/Locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        let set_mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap()
        };
        set_mode(&locked, 0o555);

        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let installed = install(&s, &release_for(&dmg, "0.2.0"), &dmg).unwrap();
        assert_eq!(commit(&s).as_deref(), Some("new"));
        let old = installed.leftover.expect("the old bundle is named");
        assert!(old.join("Contents/Locked/file").exists());
        assert!(
            old.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(COPY_PREFIX)
        );

        set_mode(&old.join("Contents/Locked"), 0o755);
        s.plan.sweep(llmtodo_alive);
        assert!(!old.exists());
        assert_clean(&s);
    }

    /// `scripts/publish` swapped in another build while the update
    /// downloaded. The install does not swap over it.
    #[test]
    fn a_bundle_that_changed_during_the_download_is_not_replaced() {
        let s = setup();
        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let release = release_for(&dmg, "0.2.0");
        let bundle = s.bundle.clone();
        let result = futures::executor::block_on(s.plan.install(&release, |part| async move {
            std::fs::write(bundle.join(bundle::COMMIT_FILE), "published\n").unwrap();
            std::fs::copy(&dmg, &part)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }));
        assert_eq!(result, Err(InstallError::BundleChanged));
        assert_eq!(commit(&s).as_deref(), Some("published"));
        assert_clean(&s);
    }

    /// An ad-hoc app has no Team ID. A running app with one takes only a
    /// copy with the same one.
    #[test]
    fn a_team_id_must_match_only_when_the_running_app_has_one() {
        let (_dir, root) = temp();
        let app = root.join("llmtodo.app");
        fake_app(&app, BUNDLE_ID, "0.1.0", "old", true);
        assert_eq!(team_id(&app), None);
        assert_eq!(check_team(None, None), Ok(()));
        assert_eq!(check_team(None, Some("ABCDE12345")), Ok(()));
        assert_eq!(check_team(Some("ABCDE12345"), Some("ABCDE12345")), Ok(()));
        assert!(check_team(Some("ABCDE12345"), None).is_err());
        assert!(check_team(Some("ABCDE12345"), Some("ZZZZZ99999")).is_err());
    }

    /// `scripts/publish` swapped in another build just before the click:
    /// the bundle on disk is no longer the running app's. Nothing is
    /// downloaded.
    #[test]
    fn a_bundle_that_is_not_the_running_build_stops_before_the_download() {
        let s = setup();
        let plan = s.plan.clone().with_own_commit("running".into());
        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let release = release_for(&dmg, "0.2.0");
        let downloaded = std::cell::Cell::new(false);
        let result = futures::executor::block_on(plan.install(&release, |_| {
            downloaded.set(true);
            async { Ok(()) }
        }));
        assert_eq!(result, Err(InstallError::BundleChanged));
        assert!(!downloaded.get());
        assert_eq!(commit(&s).as_deref(), Some("old"));

        // The same build on disk installs as usual.
        let plan = s.plan.clone().with_own_commit("old".into());
        let dmg_path = dmg.clone();
        let result = futures::executor::block_on(plan.install(&release, |part| async move {
            std::fs::copy(&dmg_path, &part)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }));
        assert_eq!(result.map(|i| i.commit), Ok("new".into()));
        assert_clean(&s);
    }

    /// At app start, the sweep runs only for a bundle that can update in
    /// place.
    #[test]
    fn the_start_sweep_runs_only_for_an_in_place_bundle() {
        let s = setup();
        let data = s.root.join("data");
        let debris = s
            .bundle
            .parent()
            .unwrap()
            .join(format!("{COPY_PREFIX}{}", dead_pid()));
        std::fs::create_dir_all(&debris).unwrap();
        let dev = s.root.join("target/release/llmtodo.app");
        std::fs::create_dir_all(&dev).unwrap();
        let dev_debris = s
            .root
            .join(format!("target/release/{COPY_PREFIX}{}", dead_pid()));
        std::fs::create_dir_all(&dev_debris).unwrap();

        sweep_leftovers(&dev, &data);
        assert!(dev_debris.exists(), "a dev bundle's folder is not swept");
        sweep_leftovers(&s.bundle, &data);
        assert!(!debris.exists());
    }
}
