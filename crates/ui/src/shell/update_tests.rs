//! Restart to update: the button shows for a new installed build, and a
//! click keeps the open editor's text before it hands over to the helper.

use std::sync::Mutex;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

use crate::model::install_update::{InstallError, Installed};
use crate::model::update::{Restart, UpdateWatch};
use crate::shell::workspace::{UpdateOffer, Workspace};

static LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record(restart: &Restart) -> std::io::Result<()> {
    LAUNCHED
        .lock()
        .unwrap()
        .push(restart.bundle.display().to_string());
    Ok(())
}

static MENU_LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_menu(restart: &Restart) -> std::io::Result<()> {
    MENU_LAUNCHED
        .lock()
        .unwrap()
        .push(restart.bundle.display().to_string());
    Ok(())
}

fn install(bundle: &std::path::Path, commit: &str) {
    std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
    std::fs::write(bundle.join(llmtodo_core::bundle::COMMIT_FILE), commit).unwrap();
}

#[gpui_kit::test]
fn a_new_build_shows_the_button_and_a_click_keeps_the_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    cx.update(crate::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(window, cx))
            })
        })
        .unwrap();
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.set_update_launcher(record);
    });
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| view.read(cx).update_ready().map(String::from)),
        None
    );

    // A publish installs another commit. The next check finds it, and
    // the watch ends there (LLM-344).
    assert!(cx.read(|cx| view.read(cx).update_watching()));
    install(&bundle, "newer");
    cx.executor()
        .advance_clock(crate::shell::workspace::CHECK_EVERY / 2);
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| view.read(cx).update_ready().map(String::from)),
        None,
        "the check runs only every CHECK_EVERY"
    );
    cx.executor()
        .advance_clock(crate::shell::workspace::CHECK_EVERY);
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| view.read(cx).update_ready().map(String::from))
            .as_deref(),
        Some("newer")
    );
    assert!(!cx.read(|cx| view.read(cx).update_watching()));

    // LLM-104 is free to edit. The owner types, then clicks the button.
    let key = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            // The button is solid gold at rest, not a faint tint.
            let bounds = window
                .find("restart-update")
                .bounds()
                .scale(window.scale_factor());
            let fill = window
                .painted_quads()
                .iter()
                .find(|q| q.bounds == bounds)
                .and_then(|q| q.background.as_solid())
                .expect("a filled quad at the button's bounds");
            assert_eq!(fill, crate::shell::workspace::UPDATE_FILL);
            window.press("j", cx);
            window.press("j", cx);
            window.press("j", cx);
            window.press("enter", cx);
            window.press("e", cx);
            let editor = view.read(cx).editor(cx).clone();
            editor.update(cx, |s, cx| s.set_value("Unsaved owner text.\n", window, cx));
            view.read(cx).open_task_key(cx).unwrap()
        })
        .unwrap();
    view.update(cx, |this, cx| this.restart_to_update(cx));
    cx.run_until_parked();

    let kept = cx.read(|cx| view.read(cx).drafts().get(&key).cloned());
    assert_eq!(kept.as_deref(), Some("Unsaved owner text.\n"));
    let launched = LAUNCHED.lock().unwrap().clone();
    assert_eq!(launched, [bundle.display().to_string()]);
}

/// The X hides the button until the next start. Check for Updates in the
/// app menu still restarts onto the new build (LLM-564).
#[gpui_kit::test]
fn the_x_hides_the_button_and_the_menu_still_restarts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    cx.update(crate::init);
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(window, cx))
            })
        })
        .unwrap();
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.set_update_launcher(record_menu);
    });
    cx.run_until_parked();

    // No new build: the menu says so and nothing restarts.
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| view.read(cx).message().to_string()),
        "llmtodo is up to date"
    );
    assert!(!cx.read(|cx| view.read(cx).update_restarting()));

    install(&bundle, "newer");
    cx.executor()
        .advance_clock(crate::shell::workspace::CHECK_EVERY * 2);
    cx.run_until_parked();
    assert!(cx.read(|cx| view.read(cx).update_button_shown()));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // One split button: two gold halves of one height, with a 1px gap
        // that shows the title bar between them.
        let restart = window.find("restart-update").bounds();
        let close = window.find("dismiss-update").bounds();
        assert_eq!(close.left() - restart.right(), gpui_kit::px(1.));
        assert_eq!(close.size.height, restart.size.height);
        assert_eq!(close.top(), restart.top());
        let scale = window.scale_factor();
        let fill = |b: gpui_kit::Bounds<gpui_kit::Pixels>| {
            let b = b.scale(scale);
            window
                .painted_quads()
                .iter()
                .find(|q| q.bounds == b)
                .and_then(|q| q.background.as_solid())
        };
        assert_eq!(fill(close), Some(crate::shell::workspace::UPDATE_FILL));
        assert_eq!(fill(restart), Some(crate::shell::workspace::UPDATE_FILL));
        window.click("dismiss-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!cx.read(|cx| view.read(cx).update_button_shown()));
    assert!(!cx.read(|cx| view.read(cx).update_restarting()));

    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    let launched = MENU_LAUNCHED.lock().unwrap().clone();
    assert_eq!(launched, [bundle.display().to_string()]);
}

// Update to a release (LLM-918). The fetch is a fake: no test asks the
// network.

const V010: &str = include_str!("../model/testdata/release-v0.1.0.json");

/// The real v0.1.0 answer, moved to another version.
fn answer(version: &str) -> String {
    let mut value: serde_json::Value = serde_json::from_str(V010).unwrap();
    value["tag_name"] = format!("v{version}").into();
    value["html_url"] =
        format!("https://github.com/xavortm/llmtodo/releases/tag/v{version}").into();
    value["assets"][0]["name"] = crate::model::update::dmg_name(version).into();
    value.to_string()
}

/// A fetch that counts its calls and gives `result` each time.
fn fake(
    result: Result<String, String>,
) -> (
    crate::shell::workspace::ReleaseFetch,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use futures::FutureExt as _;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let fetch: crate::shell::workspace::ReleaseFetch = std::sync::Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        futures::future::ready(result.clone()).boxed()
    });
    (fetch, calls)
}

fn open(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Workspace>) {
    cx.update(crate::init);
    cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
    })
    .unwrap()
}

fn offer(cx: &TestAppContext, view: &gpui_kit::Entity<Workspace>) -> Option<UpdateOffer> {
    cx.read(|cx| view.read(cx).update_offer())
}

fn message(cx: &TestAppContext, view: &gpui_kit::Entity<Workspace>) -> String {
    cx.read(|cx| view.read(cx).message().to_string())
}

fn calls(n: &std::sync::atomic::AtomicUsize) -> usize {
    n.load(std::sync::atomic::Ordering::SeqCst)
}

/// A newer release shows Update to X. A click opens the release page, and
/// the check runs again a day later.
#[gpui_kit::test]
fn a_newer_release_shows_update_to_and_a_click_opens_its_page(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (fetch, n) = fake(Ok(answer("99.0.0")));
    view.update(cx, |this, cx| this.check_releases(fetch, cx));
    cx.run_until_parked();
    assert_eq!(calls(&n), 1, "one check after start");
    assert_eq!(
        offer(cx, &view),
        Some(UpdateOffer::Release("99.0.0".into()))
    );
    // A timed check says nothing in the status line.
    assert_eq!(message(cx, &view), "");

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window
            .find("release-update")
            .bounds()
            .scale(window.scale_factor());
        let fill = window
            .painted_quads()
            .iter()
            .find(|q| q.bounds == bounds)
            .and_then(|q| q.background.as_solid());
        assert_eq!(fill, Some(crate::shell::workspace::UPDATE_FILL));
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/xavortm/llmtodo/releases/tag/v99.0.0")
    );
    assert_eq!(
        message(cx, &view),
        "Download the DMG, quit llmtodo, then drag the new llmtodo into Applications"
    );

    cx.executor()
        .advance_clock(crate::shell::workspace::RELEASE_CHECK_EVERY / 2);
    cx.run_until_parked();
    assert_eq!(calls(&n), 1, "the check runs once a day");
    cx.executor()
        .advance_clock(crate::shell::workspace::RELEASE_CHECK_EVERY);
    cx.run_until_parked();
    assert_eq!(calls(&n), 2);
}

/// The X hides Update to X until the next start.
#[gpui_kit::test]
fn the_x_hides_the_release_button(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    view.update(cx, |this, cx| this.check_releases(fetch, cx));
    cx.run_until_parked();
    assert!(offer(cx, &view).is_some());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("dismiss-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), None);
    // The next daily check does not bring it back.
    cx.executor()
        .advance_clock(crate::shell::workspace::RELEASE_CHECK_EVERY * 2);
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), None);
    assert_eq!(cx.opened_url(), None);
}

/// The same version, or an older one, shows nothing. Check for Updates
/// asks again and says the app is up to date.
#[gpui_kit::test]
fn an_equal_or_older_release_shows_nothing(cx: &mut TestAppContext) {
    let running = crate::model::update::running_version();
    for version in [running, "0.0.1"] {
        let (handle, view) = open(cx);
        let (fetch, n) = fake(Ok(answer(version)));
        view.update(cx, |this, cx| this.check_releases(fetch, cx));
        cx.run_until_parked();
        assert_eq!(offer(cx, &view), None, "{version}");

        cx.update_window(handle, |_, window, cx| {
            window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
        })
        .unwrap();
        assert_eq!(message(cx, &view), "Checking for updates…");
        cx.run_until_parked();
        assert_eq!(calls(&n), 2, "the menu asks GitHub now");
        assert_eq!(
            message(cx, &view),
            format!("llmtodo {running} is up to date")
        );
        assert_eq!(offer(cx, &view), None);
    }
}

/// A timed check that fails stays silent. Check for Updates shows why it
/// failed.
#[gpui_kit::test]
fn a_manual_check_that_fails_shows_the_reason(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (fetch, n) = fake(Err("GitHub answered 403 Forbidden".into()));
    view.update(cx, |this, cx| this.check_releases(fetch, cx));
    cx.run_until_parked();
    assert_eq!(calls(&n), 1);
    assert_eq!(message(cx, &view), "");
    assert_eq!(offer(cx, &view), None);

    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        message(cx, &view),
        "Could not check for updates: GitHub answered 403 Forbidden"
    );

    // An answer with no DMG for this Mac fails too.
    let mut value: serde_json::Value = serde_json::from_str(&answer("99.0.0")).unwrap();
    value["assets"] = serde_json::json!([]);
    let (fetch, _) = fake(Ok(value.to_string()));
    view.update(cx, |this, cx| this.check_releases(fetch, cx));
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), None);
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        message(cx, &view),
        "Could not check for updates: the latest release has no DMG for this Mac"
    );
}

/// A newer local bundle shows Restart to update in place of Update to X,
/// and Check for Updates restarts onto it without asking GitHub.
#[gpui_kit::test]
fn a_newer_local_bundle_wins_over_a_release(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    let (handle, view) = open(cx);
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    let (fetch, n) = fake(Ok(answer("99.0.0")));
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.check_releases(fetch, cx);
        this.set_update_launcher(record_local);
    });
    cx.run_until_parked();
    assert_eq!(
        offer(cx, &view),
        Some(UpdateOffer::Release("99.0.0".into()))
    );

    install(&bundle, "newer");
    cx.executor()
        .advance_clock(crate::shell::workspace::CHECK_EVERY * 2);
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), Some(UpdateOffer::Restart("newer".into())));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("restart-update").is_some());
        assert!(window.try_find("release-update").is_none());
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(calls(&n), 1, "a local build needs no call to GitHub");
    assert_eq!(cx.opened_url(), None);
    let launched = LOCAL_LAUNCHED.lock().unwrap().clone();
    assert_eq!(launched, [bundle.display().to_string()]);
}

static LOCAL_LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_local(restart: &Restart) -> std::io::Result<()> {
    LOCAL_LAUNCHED
        .lock()
        .unwrap()
        .push(restart.bundle.display().to_string());
    Ok(())
}

/// A preview gets Update to X from `LLMTODO_UPDATE_ANSWER`, which reads a
/// file and asks no network, but never Restart to update.
#[gpui_kit::test]
fn a_preview_shows_a_release_from_a_fixed_answer(cx: &mut TestAppContext) {
    let (_handle, view) = open(cx);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), answer("99.0.0")).unwrap();
    let source = crate::model::update::ReleaseSource::choose(
        false,
        None,
        Some(file.path().to_path_buf()),
        None,
    )
    .unwrap();
    let http = cx.update(|cx| cx.http_client());
    let fetch = crate::shell::workspace::release_fetch(source, http);
    view.update(cx, |this, cx| {
        this.set_preview_ticket(Some("LLM-918".into()), cx);
        this.check_releases(fetch, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        offer(cx, &view),
        Some(UpdateOffer::Release("99.0.0".into()))
    );
}

// Update in place (LLM-919). The installer is a fake: no test downloads
// or swaps a real bundle here. `model/install_update.rs` tests the real one
// on temp folders.

/// An installer that waits until the test sends its result. On success it
/// writes `commit` into `bundle`, as a real swap would.
fn gated_installer(
    bundle: Option<std::path::PathBuf>,
) -> (
    crate::shell::workspace::UpdateInstall,
    futures::channel::oneshot::Sender<Result<String, InstallError>>,
) {
    use futures::FutureExt as _;
    let (send, receive) = futures::channel::oneshot::channel::<Result<String, InstallError>>();
    let receive = std::sync::Arc::new(Mutex::new(Some(receive)));
    let install: crate::shell::workspace::UpdateInstall = std::sync::Arc::new(move |_| {
        let receive = receive.lock().unwrap().take();
        let bundle = bundle.clone();
        async move {
            let receive = receive.ok_or_else(|| "installed twice".to_string())?;
            let commit = receive.await.map_err(|e| e.to_string())??;
            if let Some(bundle) = bundle {
                install(&bundle, &commit);
            }
            Ok(Installed {
                commit,
                leftover: None,
            })
        }
        .boxed()
    });
    (install, send)
}

fn label(cx: &TestAppContext, view: &gpui_kit::Entity<Workspace>) -> Option<String> {
    cx.read(|cx| view.read(cx).update_button_label(cx))
}

static INSTALL_LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_install(restart: &Restart) -> std::io::Result<()> {
    INSTALL_LAUNCHED
        .lock()
        .unwrap()
        .push(restart.bundle.display().to_string());
    Ok(())
}

/// A click shows Downloading…, then Restart to update as soon as the
/// install ends, with no wait for the watch's next check.
#[gpui_kit::test]
fn a_click_installs_in_place_then_offers_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    let (handle, view) = open(cx);
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    let (installer, send) = gated_installer(Some(bundle.clone()));
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.check_releases(fetch, cx);
        this.set_update_installer(installer, cx);
        this.set_update_launcher(record_install);
    });
    cx.run_until_parked();
    assert_eq!(label(cx, &view).as_deref(), Some("Update to 99.0.0"));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(label(cx, &view).as_deref(), Some("Downloading…"));
    assert!(cx.read(|cx| view.read(cx).update_installing()));
    assert_eq!(message(cx, &view), "Downloading llmtodo 99.0.0…");
    // A second click while it runs starts nothing.
    view.update(cx, |this, cx| this.update_to_release(cx));
    cx.run_until_parked();

    send.send(Ok("newer".into())).unwrap();
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), Some(UpdateOffer::Restart("newer".into())));
    assert_eq!(label(cx, &view).as_deref(), Some("Restart to update"));
    assert_eq!(
        message(cx, &view),
        "llmtodo 99.0.0 is installed. Restart to update"
    );
    assert_eq!(cx.opened_url(), None);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("restart-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let launched = INSTALL_LAUNCHED.lock().unwrap().clone();
    assert_eq!(launched, [bundle.display().to_string()]);
}

/// A failed install says why in the status line and opens the release
/// page. The button offers the update again.
#[gpui_kit::test]
fn a_failed_install_shows_the_reason_and_opens_the_page(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    let (installer, send) = gated_installer(None);
    view.update(cx, |this, cx| {
        this.check_releases(fetch, cx);
        this.set_update_installer(installer, cx);
    });
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(label(cx, &view).as_deref(), Some("Downloading…"));
    assert_eq!(cx.opened_url(), None);

    send.send(Err(InstallError::Failed(
        "the download's SHA-256 does not match the release".into(),
    )))
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/xavortm/llmtodo/releases/tag/v99.0.0")
    );
    assert_eq!(
        message(cx, &view),
        "Could not update in place: the download's SHA-256 does not match the release. \
         Download the DMG, quit llmtodo, then drag the new llmtodo into Applications"
    );
    assert_eq!(label(cx, &view).as_deref(), Some("Update to 99.0.0"));
    assert!(!cx.read(|cx| view.read(cx).update_installing()));
}

/// A preview runs the fake installer from `LLMTODO_UPDATE_INSTALL`: it
/// shows Downloading…, then Restart to update, which does not restart.
#[gpui_kit::test]
fn a_preview_shows_each_state_with_the_fake_installer(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    let fake_install = crate::shell::workspace::fake_installer(
        crate::model::install_update::FakeInstall::Succeed,
        cx.executor(),
    );
    view.update(cx, |this, cx| {
        this.set_preview_ticket(Some("LLM-919".into()), cx);
        this.check_releases(fetch, cx);
        this.set_update_installer(fake_install, cx);
    });
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(label(cx, &view).as_deref(), Some("Downloading…"));
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(label(cx, &view).as_deref(), Some("Restart to update"));
    view.update(cx, |this, cx| this.restart_to_update(cx));
    assert_eq!(message(cx, &view), "A preview does not restart");
    assert!(!cx.read(|cx| view.read(cx).update_restarting()));
}

/// A fake HTTP client that answers each URL from `routes`: a redirect to
/// another URL, or a body.
fn routes(
    routes: &'static [(&'static str, Result<&'static str, &'static str>)],
) -> std::sync::Arc<dyn gpui_kit::http_client::HttpClient> {
    use gpui_kit::http_client::{AsyncBody, FakeHttpClient, Response};
    FakeHttpClient::create(move |request| {
        let url = request.uri().to_string();
        async move {
            let answer = routes.iter().find(|(from, _)| *from == url).map(|r| r.1);
            Ok(match answer {
                Some(Ok(body)) => Response::builder()
                    .status(200)
                    .body(AsyncBody::from(body.to_string()))
                    .unwrap(),
                Some(Err(location)) => Response::builder()
                    .status(302)
                    .header("location", location)
                    .body(AsyncBody::empty())
                    .unwrap(),
                None => Response::builder()
                    .status(404)
                    .body(AsyncBody::empty())
                    .unwrap(),
            })
        }
    })
}

/// The download follows GitHub's redirect to its file host, but no
/// redirect may end on plain HTTP or carry a user name.
#[test]
fn the_download_checks_every_redirect() {
    use crate::shell::workspace::download;
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("x.part");
    let get = |http, url: &str| futures::executor::block_on(download(url, 3, &part, http));

    let http = routes(&[
        (
            "https://github.com/a.dmg",
            Err("https://objects.example/a.dmg"),
        ),
        ("https://objects.example/a.dmg", Ok("abc")),
    ]);
    assert_eq!(get(http.as_ref(), "https://github.com/a.dmg"), Ok(()));
    assert_eq!(std::fs::read_to_string(&part).unwrap(), "abc");

    let http = routes(&[(
        "https://github.com/a.dmg",
        Err("http://objects.example/a.dmg"),
    )]);
    let err = get(http.as_ref(), "https://github.com/a.dmg").unwrap_err();
    assert!(err.contains("not HTTPS"), "{err}");

    let http = routes(&[(
        "https://github.com/a.dmg",
        Err("http://localhost:@evil.example/a.dmg"),
    )]);
    let err = get(http.as_ref(), "https://github.com/a.dmg").unwrap_err();
    assert!(err.contains("user name"), "{err}");

    // Plain HTTP to this Mac only for the first URL, never for a redirect.
    let http = routes(&[("http://127.0.0.1:8000/a.dmg", Ok("abc"))]);
    assert_eq!(get(http.as_ref(), "http://127.0.0.1:8000/a.dmg"), Ok(()));
    let http = routes(&[(
        "https://github.com/a.dmg",
        Err("http://127.0.0.1:8000/a.dmg"),
    )]);
    let err = get(http.as_ref(), "https://github.com/a.dmg").unwrap_err();
    assert!(err.contains("not HTTPS"), "{err}");

    // A relative Location resolves against the URL it came from.
    let http = routes(&[
        ("https://github.com/a.dmg", Err("/b.dmg")),
        ("https://github.com/b.dmg", Ok("abc")),
    ]);
    assert_eq!(get(http.as_ref(), "https://github.com/a.dmg"), Ok(()));

    let http = routes(&[("https://github.com/a.dmg", Err("https://github.com/a.dmg"))]);
    let err = get(http.as_ref(), "https://github.com/a.dmg").unwrap_err();
    assert!(err.contains("too often"), "{err}");

    let http = routes(&[("https://github.com/a.dmg", Ok("abcd"))]);
    let err = get(http.as_ref(), "https://github.com/a.dmg").unwrap_err();
    assert!(err.contains("larger than 3 bytes"), "{err}");
}

/// `scripts/publish` swapped in a new build while the update downloaded:
/// the app offers Restart to update for that build, and opens no page.
#[gpui_kit::test]
fn a_build_published_during_the_download_offers_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    let (handle, view) = open(cx);
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    let (installer, send) = gated_installer(None);
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.check_releases(fetch, cx);
        this.set_update_installer(installer, cx);
    });
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    install(&bundle, "published");
    send.send(Err(InstallError::BundleChanged)).unwrap();
    cx.run_until_parked();
    assert_eq!(
        offer(cx, &view),
        Some(UpdateOffer::Restart("published".into()))
    );
    assert_eq!(cx.opened_url(), None);
    assert_eq!(
        message(cx, &view),
        "A new llmtodo build was installed while the update downloaded"
    );
}

static GUARD_LAUNCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_guard(restart: &Restart) -> std::io::Result<()> {
    GUARD_LAUNCHED
        .lock()
        .unwrap()
        .push(restart.bundle.display().to_string());
    Ok(())
}

/// While an install runs, neither Restart to update nor Check for Updates
/// restarts the app, even once the new bundle is on disk.
#[gpui_kit::test]
fn nothing_restarts_while_an_install_runs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("llmtodo.app");
    install(&bundle, "own");
    let (handle, view) = open(cx);
    let watch = UpdateWatch {
        bundle: bundle.clone(),
        own: "own".into(),
    };
    let (fetch, _) = fake(Ok(answer("99.0.0")));
    let (installer, send) = gated_installer(None);
    view.update(cx, |this, cx| {
        this.watch_for_updates(watch, dir.path().to_path_buf(), None, cx);
        this.check_releases(fetch, cx);
        this.set_update_installer(installer, cx);
        this.set_update_launcher(record_guard);
    });
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("release-update", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(cx.read(|cx| view.read(cx).update_installing()));

    // The swap is done on disk, but the install has not returned yet.
    install(&bundle, "newer");
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuCheckForUpdates), cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        message(cx, &view),
        "An update is installing. Wait until it finishes"
    );
    view.update(cx, |this, cx| this.restart_to_update(cx));
    cx.run_until_parked();
    assert!(!cx.read(|cx| view.read(cx).update_restarting()));
    assert!(GUARD_LAUNCHED.lock().unwrap().is_empty());

    send.send(Ok("newer".into())).unwrap();
    cx.run_until_parked();
    assert_eq!(offer(cx, &view), Some(UpdateOffer::Restart("newer".into())));
    view.update(cx, |this, cx| this.restart_to_update(cx));
    cx.run_until_parked();
    assert_eq!(
        GUARD_LAUNCHED.lock().unwrap().clone(),
        [bundle.display().to_string()]
    );
}
