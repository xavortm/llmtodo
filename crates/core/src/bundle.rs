//! The installed app bundle. `scripts/publish` writes it, `llmtodo app`
//! opens it, and the running app compares its own build with it.
//!
//! [`installed_bundle`] picks the bundle: `LLMTODO_APP_BUNDLE`, so tests can
//! publish into a temporary folder; else the bundle that holds the running
//! executable; else the first of `~/Applications/llmtodo.app` and
//! `/Applications/llmtodo.app` that exists.

use std::path::{Path, PathBuf};

/// The file inside the bundle that holds the git commit it was built from.
pub const COMMIT_FILE: &str = "Contents/Resources/build-commit";

/// The marker after a commit when the tree had changes at build time.
pub const DIRTY_SUFFIX: &str = "-dirty";

/// Where a downloaded app comes from.
pub const DOWNLOAD_URL: &str = "https://github.com/xavortm/llmtodo/releases/latest";

/// The bundle path, in this order: `LLMTODO_APP_BUNDLE`, the bundle that
/// holds the running executable, the first of [`candidates`] that exists,
/// else `~/Applications/llmtodo.app`.
pub fn installed_bundle() -> PathBuf {
    let env = std::env::var_os("LLMTODO_APP_BUNDLE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    choose_bundle(env, exe.as_deref(), &candidates())
}

/// The folders a bundle is installed in: `~/Applications/llmtodo.app`, then
/// `/Applications/llmtodo.app`.
pub fn candidates() -> [PathBuf; 2] {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    [
        home.join("Applications/llmtodo.app"),
        PathBuf::from("/Applications/llmtodo.app"),
    ]
}

/// [`installed_bundle`] without the environment: `env` is
/// `LLMTODO_APP_BUNDLE`, `exe` the running executable, and `candidates` the
/// install folders in order. With no candidate that exists, the first.
pub fn choose_bundle(env: Option<PathBuf>, exe: Option<&Path>, candidates: &[PathBuf]) -> PathBuf {
    if let Some(path) = env {
        return path;
    }
    if let Some(bundle) = exe.and_then(bundle_of) {
        return bundle;
    }
    candidates
        .iter()
        .find(|c| c.is_dir())
        .or_else(|| candidates.first())
        .cloned()
        .unwrap_or_default()
}

/// The bundle that holds the running executable, or `None` when it runs
/// from elsewhere, such as `target/debug`.
pub fn running_bundle() -> Option<PathBuf> {
    bundle_of(&std::env::current_exe().ok()?)
}

/// The `.app` folder that holds `exe` as `<name>.app/Contents/MacOS/<exe>`.
/// The path is canonicalized first: the CLI on the `PATH` can be a symlink
/// into the bundle, and `current_exe()` on macOS returns the symlink's path.
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let exe = exe.canonicalize().ok()?;
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app")
        .then(|| app.to_path_buf())
}

/// The commit the bundle at `bundle` was built from. `None` when no bundle
/// is there, or its commit file is missing or empty.
pub fn bundle_commit(bundle: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(bundle.join(COMMIT_FILE)).ok()?;
    let commit = raw.trim();
    (!commit.is_empty()).then(|| commit.to_string())
}

/// Whether `exe` runs from inside the bundle at `bundle`.
pub fn runs_from(exe: &Path, bundle: &Path) -> bool {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canon(exe).starts_with(canon(bundle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_commit_and_ignores_whitespace() {
        let dir = std::env::temp_dir().join(format!("llmtodo-bundle-{}", std::process::id()));
        let bundle = dir.join("llmtodo.app");
        assert_eq!(bundle_commit(&bundle), None);
        std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        std::fs::write(bundle.join(COMMIT_FILE), "  \n").unwrap();
        assert_eq!(bundle_commit(&bundle), None);
        std::fs::write(bundle.join(COMMIT_FILE), "abc123\n").unwrap();
        assert_eq!(bundle_commit(&bundle).as_deref(), Some("abc123"));
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/llmtodo-app"), "").unwrap();
        assert!(runs_from(
            &bundle.join("Contents/MacOS/llmtodo-app"),
            &bundle
        ));
        assert!(!runs_from(&dir.join("other"), &bundle));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fresh temp folder, removed on drop. Its path is the real one,
    /// since `/var` is a symlink on macOS.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("llmtodo-bundle-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A bundle at `app` with the CLI in it. Returns the CLI's path.
    fn make_bundle(app: &Path) -> PathBuf {
        let macos = app.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let cli = macos.join("llmtodo");
        std::fs::write(&cli, "").unwrap();
        cli
    }

    #[test]
    fn an_exe_through_a_symlink_gives_the_bundle_it_points_into() {
        let t = Temp::new("symlink");
        let app = t.0.join("Applications/llmtodo.app");
        let cli = make_bundle(&app);
        let bin = t.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let link = bin.join("llmtodo");
        std::os::unix::fs::symlink(&cli, &link).unwrap();
        let other = t.0.join("home/Applications/llmtodo.app");
        make_bundle(&other);
        assert_eq!(bundle_of(&link), Some(app.clone()));
        assert_eq!(
            choose_bundle(None, Some(&link), std::slice::from_ref(&other)),
            app
        );
    }

    #[test]
    fn an_exe_outside_a_bundle_gives_the_first_candidate_that_exists() {
        let t = Temp::new("outside");
        let exe = t.0.join("target/debug/llmtodo");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        assert_eq!(bundle_of(&exe), None);
        let home = t.0.join("home/Applications/llmtodo.app");
        let system = t.0.join("Applications/llmtodo.app");
        make_bundle(&system);
        let candidates = [home.clone(), system.clone()];
        assert_eq!(choose_bundle(None, Some(&exe), &candidates), system);
        make_bundle(&home);
        assert_eq!(choose_bundle(None, Some(&exe), &candidates), home);
    }

    #[test]
    fn no_candidate_gives_the_first_one() {
        let t = Temp::new("none");
        let home = t.0.join("home/Applications/llmtodo.app");
        let system = t.0.join("Applications/llmtodo.app");
        assert_eq!(choose_bundle(None, None, &[home.clone(), system]), home);
        // An exe that does not exist names no bundle.
        let gone = t.0.join("gone.app/Contents/MacOS/llmtodo");
        assert_eq!(bundle_of(&gone), None);
    }

    #[test]
    fn the_env_bundle_wins_over_all() {
        let t = Temp::new("env");
        let app = t.0.join("llmtodo.app");
        let cli = make_bundle(&app);
        let system = t.0.join("Applications/llmtodo.app");
        make_bundle(&system);
        let env = t.0.join("test/llmtodo.app");
        assert_eq!(choose_bundle(Some(env.clone()), Some(&cli), &[system]), env);
    }

    #[test]
    fn only_contents_macos_inside_an_app_counts() {
        let t = Temp::new("layout");
        let loose = t.0.join("llmtodo.app/llmtodo");
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, "").unwrap();
        assert_eq!(bundle_of(&loose), None);
        let not_app = t.0.join("folder/Contents/MacOS/llmtodo");
        std::fs::create_dir_all(not_app.parent().unwrap()).unwrap();
        std::fs::write(&not_app, "").unwrap();
        assert_eq!(bundle_of(&not_app), None);
    }
}
