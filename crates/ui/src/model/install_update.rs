//! Update in place (LLM-919). A click on "Update to <version>" downloads
//! the release's DMG, checks it, copies the app out of it and swaps it with
//! the running bundle. The title bar then offers Restart to update.
//!
//! The app writes the download itself, so the file carries no
//! `com.apple.quarantine` flag and Gatekeeper does not ask again. That is
//! only safe because every step checks what it got: the size and SHA-256
//! GitHub reports, the code signature, the bundle ID and the version. Any
//! failure leaves the running bundle untouched, and the app falls back to
//! the release page.
//!
//! This file has no GPUI and no network: the caller passes the download.

use std::ffi::CString;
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
    pub fn result(self) -> Result<String, String> {
        match self {
            Self::Succeed => Ok("preview".into()),
            Self::Fail => Err("the fake installer failed".into()),
        }
    }
}

/// Where one install reads and writes.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    bundle: PathBuf,
    updates: PathBuf,
}

impl InstallPlan {
    /// Replaces `bundle`, and downloads into `<data_dir>/updates`.
    pub fn new(bundle: PathBuf, data_dir: &Path) -> Self {
        Self {
            bundle,
            updates: data_dir.join(UPDATES_DIR),
        }
    }

    pub fn bundle(&self) -> &Path {
        &self.bundle
    }

    /// Installs `release` over the bundle and returns the new bundle's
    /// commit. `download` writes the DMG to the path it gets. The download
    /// and the mount are gone afterwards, on success and on failure.
    pub async fn install<F, Fut>(&self, release: &Release, download: F) -> Result<String, String>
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
        let dmg = self.updates.join(dmg_name(&release.version));
        let part = self
            .updates
            .join(format!("{}.part", dmg_name(&release.version)));
        let clean = || {
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&dmg);
        };
        clean();
        let result = async {
            download(part.clone()).await?;
            std::fs::rename(&part, &dmg)
                .map_err(|err| format!("could not keep the download: {err}"))?;
            check_download(&dmg, release.size, &sha256)?;
            install_dmg(&dmg, &self.bundle, &release.version)
        }
        .await;
        clean();
        result
    }
}

/// The DMG comes over HTTPS. Plain HTTP only from this Mac, for a manual
/// test with a local server.
pub fn check_url(url: &str) -> Result<(), String> {
    let local = [
        "http://127.0.0.1:",
        "http://127.0.0.1/",
        "http://localhost:",
        "http://localhost/",
    ];
    if url.starts_with("https://") || local.iter().any(|p| url.starts_with(p)) {
        Ok(())
    } else {
        Err(format!("the download is not HTTPS: {url}"))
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
/// it in. Returns the new bundle's commit. The copy, which holds the old
/// bundle after the swap, is removed on every path.
pub fn install_dmg(dmg: &Path, bundle: &Path, version: &str) -> Result<String, String> {
    let parent = bundle
        .parent()
        .ok_or_else(|| format!("{} has no folder", bundle.display()))?;
    let pid = std::process::id();
    let copy = parent.join(format!("{COPY_PREFIX}{pid}"));
    let mount = dmg.with_file_name(format!("mount.{pid}"));
    remove_tree(&copy);
    let result = copy_out(dmg, &mount, &copy)
        .and_then(|()| check_copy(&copy, version))
        .and_then(|commit| swap(&copy, bundle).map(|()| commit));
    remove_tree(&copy);
    result
}

fn remove_tree(path: &Path) {
    if std::fs::symlink_metadata(path).is_ok() {
        let _ = std::fs::remove_dir_all(path);
    }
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
    let result = attached.and_then(|_| {
        let app = mount.join(APP_IN_DMG);
        let real_dir = std::fs::symlink_metadata(&app).is_ok_and(|m| m.is_dir());
        if !real_dir {
            return Err(format!("the DMG holds no {APP_IN_DMG}"));
        }
        run(Command::new("/usr/bin/ditto").arg(&app).arg(copy)).map(|_| ())
    });
    detach(mount);
    // Never a recursive delete here: a mount that would not detach must
    // keep its files.
    let _ = std::fs::remove_dir(mount);
    result
}

fn detach(mount: &Path) {
    let detached = run(Command::new("/usr/bin/hdiutil").arg("detach").arg(mount));
    if detached.is_err() && is_mounted(mount) {
        let _ = run(Command::new("/usr/bin/hdiutil")
            .args(["detach", "-force"])
            .arg(mount));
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
fn check_copy(copy: &Path, version: &str) -> Result<String, String> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--deep"])
        .arg(copy))
    .map_err(|err| format!("the new app's signature is not valid: {err}"))?;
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

    /// A DMG at `root/<name>` that holds a fake llmtodo.app.
    fn make_dmg(root: &Path, name: &str, version: &str, commit: &str, sign: bool) -> PathBuf {
        let stage = root.join(format!("stage-{name}"));
        fake_app(&stage.join(APP_IN_DMG), BUNDLE_ID, version, commit, sign);
        let dmg = root.join(name);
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
    fn install(s: &Setup, release: &Release, dmg: &Path) -> Result<String, String> {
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

    #[test]
    fn a_good_dmg_replaces_the_running_bundle() {
        let s = setup();
        let dmg = make_dmg(&s.root, "good.dmg", "0.2.0", "new", true);
        let release = release_for(&dmg, "0.2.0");
        assert_eq!(install(&s, &release, &dmg).as_deref(), Ok("new"));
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
        let err = install(&s, &wrong_sha, &dmg).unwrap_err();
        assert!(err.contains("SHA-256 does not match"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        let no_sha = Release {
            sha256: None,
            ..good.clone()
        };
        let err = install(&s, &no_sha, &dmg).unwrap_err();
        assert!(err.contains("no SHA-256"), "{err}");

        let wrong_size = Release {
            size: good.size + 1,
            ..good.clone()
        };
        let err = install(&s, &wrong_size, &dmg).unwrap_err();
        assert!(err.contains("bytes, not"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        // The DMG holds 0.3.0, but the release says 0.2.0.
        let other = make_dmg(&s.root, "other.dmg", "0.3.0", "new", true);
        let err = install(&s, &release_for(&other, "0.2.0"), &other).unwrap_err();
        assert!(err.contains("version 0.3.0, not 0.2.0"), "{err}");
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);

        let failed = futures::executor::block_on(s.plan.install(&good, |_| async {
            Err("the network went away".to_string())
        }));
        assert_eq!(failed, Err("the network went away".into()));
        assert_eq!(commit(&s).as_deref(), Some("old"));
        assert_clean(&s);
    }

    #[test]
    fn an_unsigned_app_is_refused() {
        let s = setup();
        let dmg = make_dmg(&s.root, "unsigned.dmg", "0.2.0", "new", false);
        let err = install(&s, &release_for(&dmg, "0.2.0"), &dmg).unwrap_err();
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
}
