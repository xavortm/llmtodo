//! Restart to update and Update to a release: the title bar button and
//! what a click does. `model/update.rs` holds the parts with no GPUI.

use std::time::Duration;

use futures::future::BoxFuture;
use futures::{AsyncReadExt as _, FutureExt as _};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::ButtonCustomVariant;
use gpui_kit::http_client::{self, AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy};
use gpui_kit::{BackgroundExecutor, EventEmitter, Hsla, hsla, px};

use super::*;
use crate::model::install_update::{
    FakeInstall, InstallError, InstallPlan, Installed, check_redirect, check_url,
};
use crate::model::update::{
    self as model, Release, ReleaseSource, Restart, UpdateWatch, is_newer, parse_latest,
    running_version,
};

/// How often the app reads the installed bundle's commit. A publish is
/// rare, so a slow check costs nothing the owner would notice.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(30);
/// How often the app asks GitHub for the latest release. GitHub allows 60
/// calls an hour without a token, so once a day is far below that.
pub(crate) const RELEASE_CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long one call to GitHub may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Gets GitHub's answer for the latest release, as text, or the reason it
/// could not. It runs off the main thread. Tests pass a fake.
pub type ReleaseFetch = Arc<dyn Fn() -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// The fetch for a source. A URL goes through GPUI's HTTP client, with no
/// token; a fixed answer is read from its file.
pub fn release_fetch(source: ReleaseSource, http: Arc<dyn HttpClient>) -> ReleaseFetch {
    Arc::new(move || {
        let (source, http) = (source.clone(), http.clone());
        async move {
            match source {
                ReleaseSource::Answer(path) => std::fs::read_to_string(&path)
                    .map_err(|err| format!("could not read {}: {err}", path.display())),
                ReleaseSource::Url(url) => fetch_url(&url, http.as_ref()).await,
            }
        }
        .boxed()
    })
}

async fn fetch_url(url: &str, http: &dyn HttpClient) -> Result<String, String> {
    let request = http_client::Request::builder()
        .uri(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", model::user_agent())
        .timeout(FETCH_TIMEOUT)
        .body(AsyncBody::empty())
        .map_err(|err| err.to_string())?;
    let mut response = http.send(request).await.map_err(|err| err.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GitHub answered {status}"));
    }
    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .map_err(|err| err.to_string())?;
    Ok(body)
}

/// Installs a release in place, or says why it did not. It runs off the
/// main thread. Tests pass a fake.
pub type UpdateInstall =
    Arc<dyn Fn(Release) -> BoxFuture<'static, Result<Installed, InstallError>> + Send + Sync>;

/// How long the whole DMG download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The status line while an install runs and something asks to restart.
const INSTALLING: &str = "An update is installing. Wait until it finishes";
/// How many redirects the download follows. GitHub sends one.
const MAX_REDIRECTS: usize = 10;

/// The installer for the running bundle: it downloads the DMG through
/// GPUI's HTTP client into `<data_dir>/updates`, then `InstallPlan` checks
/// it and swaps the bundle. `own` is the running app's commit: a bundle on
/// disk that is already another build is not replaced.
pub fn release_installer(
    bundle: PathBuf,
    data_dir: &std::path::Path,
    own: String,
    http: Arc<dyn HttpClient>,
) -> UpdateInstall {
    let plan = Arc::new(InstallPlan::new(bundle, data_dir).with_own_commit(own));
    Arc::new(move |release: Release| {
        let (plan, http) = (plan.clone(), http.clone());
        async move {
            let (url, size) = (release.dmg_url.clone(), release.size);
            plan.install(&release, |part| async move {
                download(&url, size, &part, http.as_ref()).await
            })
            .await
        }
        .boxed()
    })
}

/// A preview's installer: it waits two seconds, touches no file, and
/// succeeds or fails as `LLMTODO_UPDATE_INSTALL` says.
pub fn fake_installer(fake: FakeInstall, executor: BackgroundExecutor) -> UpdateInstall {
    Arc::new(move |_| {
        let executor = executor.clone();
        async move {
            executor.timer(Duration::from_secs(2)).await;
            fake.result()
        }
        .boxed()
    })
}

/// Writes the DMG at `url` to `part`. GitHub answers with a redirect to
/// its file host. The client follows no redirect itself: the first URL is
/// checked with `check_url`, and each redirect with `check_redirect`, so
/// none can go to plain HTTP. A body longer than the release says stops
/// the download.
pub(crate) async fn download(
    url: &str,
    size: u64,
    part: &std::path::Path,
    http: &dyn HttpClient,
) -> Result<(), String> {
    use std::io::Write as _;
    let mut current = url.to_string();
    let mut hops = 0;
    check_url(&current)?;
    let mut response = loop {
        let request = http_client::Request::builder()
            .uri(current.as_str())
            .header("User-Agent", model::user_agent())
            .follow_redirects(RedirectPolicy::NoFollow)
            .timeout(DOWNLOAD_TIMEOUT)
            .body(AsyncBody::empty())
            .map_err(|err| err.to_string())?;
        let response = http.send(request).await.map_err(|err| err.to_string())?;
        if !response.status().is_redirection() {
            break response;
        }
        hops += 1;
        if hops > MAX_REDIRECTS {
            return Err("the download redirected too often".into());
        }
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or("the download redirected with no Location")?;
        current = http_client::Url::parse(&current)
            .and_then(|base| base.join(location))
            .map_err(|err| format!("the download redirected to a bad URL: {err}"))?
            .to_string();
        check_redirect(&current)?;
    };
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the download answered {status}"));
    }
    let mut file = std::fs::File::create(part).map_err(|err| err.to_string())?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = response
            .body_mut()
            .read(&mut buf)
            .await
            .map_err(|err| format!("the download stopped: {err}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > size {
            return Err(format!("the download is larger than {size} bytes"));
        }
        file.write_all(&buf[..n])
            .map_err(|err| format!("could not write the download: {err}"))?;
    }
    file.sync_all().map_err(|err| err.to_string())
}

/// What the title bar button offers. A newer local bundle wins over a
/// newer release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOffer {
    /// Restart onto the installed bundle, with its commit.
    Restart(String),
    /// Update to a newer release, with its version.
    Release(String),
}
/// How long a restart waits for saves on their way, in steps of 100 ms.
/// Saves still out after that stay as kept text.
const SAVE_WAIT_STEPS: u32 = 50;
/// The button is solid gold in both themes: the one exception to the
/// monochrome rule. The text stays dark on it.
fn gold(lightness: f32) -> Hsla {
    hsla(45. / 360., 0.92, lightness, 1.)
}

/// The button's fill at rest: solid gold, so it stands out in the title bar.
pub(crate) const UPDATE_FILL: Hsla = Hsla {
    h: 45. / 360.,
    s: 0.92,
    l: 0.60,
    a: 1.,
};

/// The button's text: near black on the gold.
pub(crate) const UPDATE_TEXT: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.1,
    a: 1.,
};

pub struct UpdateState {
    /// The installed bundle to watch. `None` when the app only checks for
    /// releases, as a preview with `LLMTODO_UPDATE_ANSWER` does.
    watch: Option<UpdateWatch>,
    /// The data folder whose server the restart stops.
    data_dir: PathBuf,
    /// The CLI to stop the server with, when the bundle has none.
    cli: Option<PathBuf>,
    /// The installed commit, when it differs from this build.
    ready: Option<String>,
    /// The latest release, when it is newer than this app.
    release: Option<Release>,
    /// How to ask for the latest release. `None` turns the check off.
    fetch: Option<ReleaseFetch>,
    /// A Check for Updates call to GitHub is on its way.
    checking: bool,
    /// Installs a release in place. `None` opens the release page instead.
    install: Option<UpdateInstall>,
    /// An install is on its way. The button says Downloading….
    installing: bool,
    /// An install finished: the button offers Restart to update.
    installed: bool,
    /// The owner closed the button with its X. It stays hidden until the
    /// next start, and Check for Updates in the app menu still works.
    dismissed: bool,
    restarting: bool,
    /// Starts the helper. Tests record the restart instead.
    launch: fn(&Restart) -> std::io::Result<()>,
    /// The title bar button, as its own view, so a change to it draws
    /// only the button and the workspace, not the cached views.
    button: Entity<UpdateButton>,
    _poll: gpui_kit::Task<()>,
    /// The daily release check.
    _releases: gpui_kit::Task<()>,
    _click: gpui_kit::Subscription,
    _dismiss: gpui_kit::Subscription,
}

impl UpdateState {
    fn offer(&self) -> Option<UpdateOffer> {
        match (&self.ready, &self.release) {
            (Some(commit), _) => Some(UpdateOffer::Restart(commit.clone())),
            (None, Some(release)) => Some(UpdateOffer::Release(release.version.clone())),
            (None, None) => None,
        }
    }
}

/// The update button, with an X on its right that hides it. It says
/// Restart to update or Update to <version>. The workspace owns its state
/// and copies it here with `set`. A click emits `UpdateClicked`, and the X
/// emits `UpdateDismissed`.
pub struct UpdateButton {
    offer: Option<UpdateOffer>,
    restarting: bool,
    installing: bool,
    /// Update to X installs in place, rather than opening the page.
    in_place: bool,
}

pub struct UpdateClicked;

impl EventEmitter<UpdateClicked> for UpdateButton {}

pub struct UpdateDismissed;

impl EventEmitter<UpdateDismissed> for UpdateButton {}

impl UpdateButton {
    fn set(
        &mut self,
        offer: Option<UpdateOffer>,
        restarting: bool,
        installing: bool,
        in_place: bool,
        cx: &mut Context<Self>,
    ) {
        if self.offer != offer
            || self.restarting != restarting
            || self.installing != installing
            || self.in_place != in_place
        {
            self.offer = offer;
            self.restarting = restarting;
            self.installing = installing;
            self.in_place = in_place;
            cx.notify();
        }
    }

    /// The button's text.
    pub(crate) fn label(&self) -> Option<String> {
        Some(match self.offer.as_ref()? {
            UpdateOffer::Restart(_) if self.restarting => "Restarting…".into(),
            UpdateOffer::Restart(_) => "Restart to update".into(),
            UpdateOffer::Release(_) if self.installing => "Downloading…".into(),
            UpdateOffer::Release(version) => format!("Update to {version}"),
        })
    }
}

fn spawn_helper(restart: &Restart) -> std::io::Result<()> {
    restart.command().spawn().map(|_| ())
}

impl Workspace {
    /// Starts watching the installed bundle. `main` calls this only for the
    /// owner's real app, so a preview or a test never shows the button.
    pub fn watch_for_updates(
        &mut self,
        watch: UpdateWatch,
        data_dir: PathBuf,
        cli: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        // The file read runs off the main thread. Once a new build is
        // found, the watch ends: the button stays until the restart.
        let poll = cx.spawn({
            let watch = watch.clone();
            async move |this, cx| {
                loop {
                    let newer = cx.background_spawn({
                        let watch = watch.clone();
                        async move { watch.newer() }
                    });
                    let newer = newer.await;
                    let found = newer.is_some();
                    let alive = this.update(cx, |this, cx| this.found_update(newer, cx));
                    if alive.is_err() || found {
                        break;
                    }
                    cx.background_executor().timer(CHECK_EVERY).await;
                }
            }
        });
        let state = self.update_state(cx);
        state.watch = Some(watch);
        state.data_dir = data_dir;
        state.cli = cli;
        state._poll = poll;
    }

    /// Asks for the latest release now, then every `RELEASE_CHECK_EVERY`.
    /// `main` calls this only when `ReleaseSource::from_env` allows it, so a
    /// preview or a test window never asks the network. A failed timed
    /// check stays silent.
    pub fn check_releases(&mut self, fetch: ReleaseFetch, cx: &mut Context<Self>) {
        let releases = cx.spawn(async move |this, cx| {
            loop {
                let fetch = this.update(cx, |this, _| this.update.as_ref()?.fetch.clone());
                let Ok(Some(fetch)) = fetch else {
                    break;
                };
                let answer = cx.background_spawn(fetch()).await;
                if this
                    .update(cx, |this, cx| this.found_release(answer, false, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(RELEASE_CHECK_EVERY).await;
            }
        });
        let state = self.update_state(cx);
        state.fetch = Some(fetch);
        state._releases = releases;
    }

    /// The update state, made on first use with nothing to watch or ask.
    fn update_state(&mut self, cx: &mut Context<Self>) -> &mut UpdateState {
        if self.update.is_none() {
            let button = cx.new(|_| UpdateButton {
                offer: None,
                restarting: false,
                installing: false,
                in_place: false,
            });
            let click = cx.subscribe(&button, |this, _, _: &UpdateClicked, cx| {
                this.update_clicked(cx)
            });
            let dismiss = cx.subscribe(&button, |this, _, _: &UpdateDismissed, cx| {
                this.dismiss_update(cx)
            });
            self.update = Some(UpdateState {
                watch: None,
                data_dir: PathBuf::new(),
                cli: None,
                ready: None,
                release: None,
                fetch: None,
                checking: false,
                install: None,
                installing: false,
                installed: false,
                dismissed: false,
                restarting: false,
                launch: spawn_helper,
                button,
                _poll: gpui_kit::Task::ready(()),
                _releases: gpui_kit::Task::ready(()),
                _click: click,
                _dismiss: dismiss,
            });
        }
        self.update.as_mut().expect("set above")
    }

    /// Takes GitHub's answer. A Check for Updates call (`manual`) says
    /// what it found in the status line; a timed check stays silent.
    fn found_release(
        &mut self,
        answer: Result<String, String>,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &mut self.update else {
            return;
        };
        let parsed = answer.and_then(|json| {
            parse_latest(&json).ok_or_else(|| "the latest release has no DMG for this Mac".into())
        });
        let app = app_menus::APP_NAME;
        let running = running_version();
        let message = match parsed {
            Ok(release) if is_newer(running, &release) => {
                let message = format!("{app} {} is available", release.version);
                state.release = Some(release);
                message
            }
            Ok(_) => {
                state.release = None;
                format!("{app} {running} is up to date")
            }
            Err(reason) => format!("Could not check for updates: {reason}"),
        };
        if manual {
            state.checking = false;
            state.dismissed = false;
            self.message = message.into();
        }
        self.sync_update_button(cx);
        cx.notify();
    }

    /// A click on the button: restart onto a newer local bundle, or update
    /// to the newer release.
    fn update_clicked(&mut self, cx: &mut Context<Self>) {
        match self.update.as_ref().and_then(UpdateState::offer) {
            Some(UpdateOffer::Restart(_)) => self.restart_to_update(cx),
            Some(UpdateOffer::Release(_)) => self.update_to_release(cx),
            None => {}
        }
    }

    /// Installs the update in place: `main` sets this for an installed
    /// app that runs from its bundle, and a preview gets a fake.
    pub fn set_update_installer(&mut self, install: UpdateInstall, cx: &mut Context<Self>) {
        self.update_state(cx).install = Some(install);
        self.sync_update_button(cx);
    }

    /// Update to <version>. With an installer, it downloads the release and
    /// swaps the bundle in place, then offers Restart to update (LLM-919).
    /// Without one, or when any step fails, it opens the release page.
    pub fn update_to_release(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.update else {
            return;
        };
        let Some(release) = state.release.clone() else {
            return;
        };
        if state.installing || state.restarting {
            return;
        }
        let Some(install) = state.install.clone() else {
            self.open_release_page(&release, None, cx);
            return;
        };
        state.installing = true;
        self.message = format!("Downloading {} {}…", app_menus::APP_NAME, release.version).into();
        self.sync_update_button(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(install(release.clone())).await;
            this.update(cx, |this, cx| this.release_installed(result, &release, cx))
                .ok();
        })
        .detach();
    }

    /// The install's result: hand over to Restart to update at once, or
    /// say why it failed and open the release page.
    fn release_installed(
        &mut self,
        result: Result<Installed, InstallError>,
        release: &Release,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &mut self.update else {
            return;
        };
        state.installing = false;
        let app = app_menus::APP_NAME;
        match result {
            Ok(installed) => {
                // The watch reads the new bundle now, with no wait for its
                // next check. A preview has no watch, so the fake's commit
                // stands in.
                let newer = state.watch.as_ref().and_then(UpdateWatch::newer);
                state.installed = true;
                state.dismissed = false;
                self.found_update(Some(newer.unwrap_or(installed.commit)), cx);
                self.sync_update_button(cx);
                let mut message =
                    format!("{app} {} is installed. Restart to update", release.version);
                if let Some(old) = installed.leftover {
                    message.push_str(&format!(
                        ". The old app at {} could not be deleted; the next update deletes it",
                        old.display()
                    ));
                }
                self.message = message.into();
                cx.notify();
            }
            Err(InstallError::BundleChanged) => {
                // Another build landed in the bundle meanwhile, such as
                // from `scripts/publish`. Offer a restart onto it, not the
                // release page.
                let newer = state.watch.as_ref().and_then(UpdateWatch::newer);
                state.dismissed = false;
                self.found_update(newer, cx);
                self.sync_update_button(cx);
                self.message =
                    format!("A new {app} build was installed while the update downloaded").into();
                cx.notify();
            }
            Err(InstallError::Failed(reason)) => {
                self.sync_update_button(cx);
                self.open_release_page(release, Some(&reason), cx);
            }
        }
    }

    /// Opens the release page. `reason` says why the update in place
    /// failed.
    fn open_release_page(
        &mut self,
        release: &Release,
        reason: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        cx.open_url(&release.page_url);
        let steps = format!(
            "Download the DMG, quit {app}, then drag the new {app} into Applications",
            app = app_menus::APP_NAME
        );
        self.message = match reason {
            Some(reason) => format!("Could not update in place: {reason}. {steps}"),
            None => steps,
        }
        .into();
        cx.notify();
    }

    fn found_update(&mut self, newer: Option<String>, cx: &mut Context<Self>) {
        let Some(state) = &mut self.update else {
            return;
        };
        // After an install, a watch read from before the swap must not
        // take Restart to update away.
        if newer.is_none() && state.installed {
            return;
        }
        if newer != state.ready {
            state.ready = newer;
            self.sync_update_button(cx);
            // The button comes or goes in the title bar.
            cx.notify();
        }
    }

    /// Copies the update state into the button view.
    fn sync_update_button(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.update else {
            return;
        };
        let (offer, restarting, installing) = (state.offer(), state.restarting, state.installing);
        let in_place = state.install.is_some();
        state.button.update(cx, |button, cx| {
            button.set(offer, restarting, installing, in_place, cx)
        });
    }

    /// Hides the button until the next start.
    pub fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.update else {
            return;
        };
        if !state.dismissed {
            state.dismissed = true;
            cx.notify();
        }
    }

    /// Check for Updates in the app menu. It reads the installed bundle
    /// now, and restarts onto it when it is a new build. Otherwise it asks
    /// GitHub for the latest release.
    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.update else {
            self.message = "Updates work only in the installed app".into();
            cx.notify();
            return;
        };
        // A restart now would quit halfway through the install.
        if state.installing {
            self.message = INSTALLING.into();
            cx.notify();
            return;
        }
        // One small file read, so it runs here and the menu answers at once.
        let newer = (state.watch.as_ref())
            .and_then(UpdateWatch::newer)
            .or_else(|| state.ready.clone());
        if let Some(newer) = newer {
            state.dismissed = false;
            self.found_update(Some(newer), cx);
            self.restart_to_update(cx);
            return;
        }
        let Some(fetch) = state.fetch.clone() else {
            self.message = format!("{} is up to date", app_menus::APP_NAME).into();
            cx.notify();
            return;
        };
        if state.checking {
            return;
        }
        state.checking = true;
        self.message = "Checking for updates…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_spawn(fetch()).await;
            this.update(cx, |this, cx| this.found_release(answer, true, cx))
                .ok();
        })
        .detach();
    }

    /// Whether the button shows in the title bar.
    #[cfg(test)]
    pub fn update_button_shown(&self) -> bool {
        self.update_button().is_some()
    }

    /// Whether the update watch still reads the bundle.
    #[cfg(test)]
    pub fn update_watching(&self) -> bool {
        self.update.as_ref().is_some_and(|s| !s._poll.is_ready())
    }

    #[cfg(test)]
    pub fn update_restarting(&self) -> bool {
        self.update.as_ref().is_some_and(|s| s.restarting)
    }

    #[cfg(test)]
    pub fn set_update_launcher(&mut self, launch: fn(&Restart) -> std::io::Result<()>) {
        if let Some(state) = &mut self.update {
            state.launch = launch;
        }
    }

    #[cfg(test)]
    pub fn update_installing(&self) -> bool {
        self.update.as_ref().is_some_and(|s| s.installing)
    }

    /// The title bar button's text, when it shows.
    #[cfg(test)]
    pub fn update_button_label(&self, cx: &App) -> Option<String> {
        self.update_button()?.read(cx).label()
    }

    /// The installed commit when a restart would change the build.
    #[cfg(test)]
    pub fn update_ready(&self) -> Option<&str> {
        self.update.as_ref()?.ready.as_deref()
    }

    /// What the title bar button offers, when it shows.
    #[cfg(test)]
    pub fn update_offer(&self) -> Option<UpdateOffer> {
        self.update_button()?;
        self.update.as_ref()?.offer()
    }

    /// Saves what it can, keeps the rest as drafts, then hands over to the
    /// helper that stops the server and opens the installed bundle.
    pub fn restart_to_update(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.update else {
            return;
        };
        if state.installing {
            self.message = INSTALLING.into();
            cx.notify();
            return;
        }
        if state.watch.is_none() && state.installed {
            // A preview's fake install: there is no bundle to restart onto.
            self.message = "A preview does not restart".into();
            cx.notify();
            return;
        }
        if state.restarting || state.ready.is_none() || state.watch.is_none() {
            return;
        }
        if self.doc_view.read(cx).editing {
            self.message = "Save or leave the document editor first".into();
            cx.notify();
            return;
        }
        if !self.external.is_empty() {
            self.message = "Close the descriptions open in $EDITOR first".into();
            cx.notify();
            return;
        }
        self.keep_editor_text(cx);
        if let Some(state) = &mut self.update {
            state.restarting = true;
        }
        self.sync_update_button(cx);
        self.message = "Restarting to update".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            for _ in 0..SAVE_WAIT_STEPS {
                let busy = this.update(cx, |this, _| this.pipeline.is_busy());
                if !matches!(busy, Ok(true)) {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            this.update(cx, |this, cx| this.finish_restart(cx)).ok();
        })
        .detach();
    }

    /// Keeps the open editor's unsaved text, so the next start offers it.
    fn keep_editor_text(&mut self, cx: &mut Context<Self>) {
        let task = self.task.read(cx);
        if !task.editing() {
            return;
        }
        let Some(id) = task.detail().map(|d| d.issue) else {
            return;
        };
        let text = task.editor.read(cx).value().to_string();
        let Some(issue) = self.store.read(cx).get(id) else {
            return;
        };
        let key = issue.key.clone();
        let changed = text != *issue.description;
        let queued = self.pipeline.drop_queued(&key);
        if changed || queued || self.pipeline.has_conflict(&key) {
            self.pipeline.keep_after_lock(key, text);
        }
    }

    fn finish_restart(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.update else {
            return;
        };
        let Some(watch) = &state.watch else {
            return;
        };
        self.pipeline.keep_unsent();
        // The new app reads the kept text, so it must be on disk first.
        crate::model::drafts::flush();
        let restart = Restart::new(&state.data_dir, &watch.bundle, state.cli.clone());
        match (state.launch)(&restart) {
            Ok(_) => cx.quit(),
            Err(err) => {
                state.restarting = false;
                self.sync_update_button(cx);
                self.message = format!("Could not restart: {err}").into();
                cx.notify();
            }
        }
    }

    /// The title bar button. It shows when a new build is installed, or a
    /// newer release is out.
    pub(super) fn update_button(&self) -> Option<Entity<UpdateButton>> {
        let state = self.update.as_ref()?;
        if state.dismissed {
            return None;
        }
        match state.offer()? {
            // A preview is not the installed app (LLM-592). Only its fake
            // install offers Restart to update.
            UpdateOffer::Restart(_) if self.preview.is_some() && !state.installed => None,
            // A preview gets a release only from `LLMTODO_UPDATE_ANSWER`.
            _ => Some(state.button.clone()),
        }
    }
}

impl Render for UpdateButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::render_count::bump::<Self>();
        let Some(offer) = &self.offer else {
            return div().into_any_element();
        };
        let label = self.label().unwrap_or_default();
        let app = app_menus::APP_NAME;
        let (id, icon, tip) = match offer {
            UpdateOffer::Restart(commit) => {
                let short: String = commit.chars().take(7).collect();
                (
                    "restart-update",
                    IconName::RefreshCw,
                    format!("A new build is installed ({short}). Your unsaved text is kept"),
                )
            }
            UpdateOffer::Release(version) => (
                "release-update",
                IconName::Download,
                if self.installing {
                    format!("Downloading and checking {app} {version}")
                } else if self.in_place {
                    format!("{app} {version} is out. Installs it, then asks to restart")
                } else {
                    format!("{app} {version} is out. Opens the release page")
                },
            ),
        };
        let busy = self.restarting || self.installing;
        // GPUI Kit fills a custom button at rest with only a faint tint of
        // its color, which left the dark text hard to read. The rest fill
        // is set to full gold here, and hover goes a little lighter.
        let style = || {
            ButtonCustomVariant::new(cx)
                .color(gold(0.55))
                .foreground(UPDATE_TEXT)
                .hover(gold(0.66))
                .active(gold(0.50))
        };
        let button = Button::new(id)
            .custom(style())
            .bg(UPDATE_FILL)
            .xsmall()
            // The X joins on the right, so the inner corners are square.
            .rounded_r(px(0.))
            .icon(icon)
            .label(label)
            .loading(self.installing)
            .disabled(busy)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(UpdateClicked)));
        let close = Button::new("dismiss-update")
            .custom(style())
            .bg(UPDATE_FILL)
            .xsmall()
            .rounded_l(px(0.))
            .icon(IconName::X)
            .disabled(busy)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(UpdateDismissed)));
        // A 1px gap between the two halves lets the title bar show
        // through as the divider line, as in Zed's split buttons.
        h_flex()
            .gap(px(1.))
            .child(crate::shell::tooltip::with_card(
                "update-tip",
                button,
                crate::shell::tooltip::Card::text(tip),
            ))
            .child(crate::shell::tooltip::with_card(
                "dismiss-update-tip",
                close,
                crate::shell::tooltip::Card::text("Hide until the next start"),
            ))
            .into_any_element()
    }
}
