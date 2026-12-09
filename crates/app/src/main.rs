//! llmtodo desktop app. It opens the window on the views and the model in
//! `llmtodo-ui`, which talks to the local API server through
//! `model/backend.rs`. SPIKE.md records how the GPUI parts work.

use gpui_kit::assets::AllAssets;
use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};

use llmtodo_ui::model::{backend, drafts, install_update, preview, trackers, update};
use llmtodo_ui::settings;
use llmtodo_ui::shell::workspace::{self, Workspace};
use llmtodo_ui::shell::{app_icon, app_menus, theme};

fn main() {
    // A panic goes to logs/app-panic.log in the data folder.
    llmtodo_ui::crash_log::install();
    // AllAssets bundles every Lucide icon, so the app can draw any project
    // icon an agent picks. It adds 0.9 MiB to the release binary (LLM-196).
    gpui_kit::application().with_assets(AllAssets).run(|cx| {
        llmtodo_ui::init_without_theme(cx);
        // GPUI loads remote images in the Markdown preview through this.
        match reqwest_client::ReqwestClient::user_agent("llmtodo") {
            Ok(client) => cx.set_http_client(std::sync::Arc::new(client)),
            Err(err) => eprintln!("llmtodo: no HTTP client for images: {err}"),
        }
        // A preview build of a ticket gets a gray icon with its key, and no
        // Restart to update: it is not the installed app (LLM-592).
        let preview = preview::ticket_from_env();
        match &preview {
            Some(key) => app_icon::set_preview_dock_icon(key),
            None => app_icon::set_dock_icon(),
        }
        let store = settings::SettingsStore::default_location();
        let saved = store.load();
        // The theme is built once, in its final mode. Auto reads macOS's
        // appearance before the window opens, so the first frame already
        // has the right mode.
        let color_theme = theme::ColorTheme::from_id(&saved.color_theme).unwrap_or_default();
        let appearance = theme::Appearance::from_id(&saved.theme).unwrap_or_default();
        theme::start(color_theme, appearance, cx.window_appearance(), cx);
        app_menus::set_menus(cx);
        // Reopen where the window was, at its last size.
        let bounds = match saved.window {
            Some([x, y, w, h]) if w >= 480. && h >= 320. => {
                Bounds::new(gpui_kit::point(px(x), px(y)), size(px(w), px(h)))
            }
            _ => Bounds::centered(None, size(px(1200.), px(760.)), cx),
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..TitleBar::window_options()
        };
        // The API runs on its own tokio thread; see backend.rs.
        let target = backend::Target::from_env();
        let trackers = trackers::from_env(&target.data_dir);
        let drafts = drafts::DraftStore::open(&target.data_dir);
        let update = update::UpdateWatch::from_env(&target.data_dir).filter(|_| preview.is_none());
        // GitHub's latest release, once a day, only for the installed app.
        // `LLMTODO_UPDATE_ANSWER` gives a preview a fixed answer instead
        // (LLM-918).
        let releases = update::ReleaseSource::from_env(update.is_some())
            .map(|source| workspace::release_fetch(source, cx.http_client()));
        // Update to X installs in place when the app runs from the bundle it
        // watches (LLM-919). A window with no watch, such as a preview, may
        // get a fake installer from `LLMTODO_UPDATE_INSTALL`.
        let installer = match &update {
            Some(watch) => install_update::in_place_bundle(watch).map(|bundle| {
                // What an install left when the app quit during it goes now,
                // off the UI thread.
                let (sweep, data) = (bundle.clone(), target.data_dir.clone());
                cx.background_spawn(async move { install_update::sweep_leftovers(&sweep, &data) })
                    .detach();
                workspace::release_installer(
                    bundle,
                    &target.data_dir,
                    watch.own.clone(),
                    cx.http_client(),
                )
            }),
            None => install_update::FakeInstall::from_env()
                .map(|fake| workspace::fake_installer(fake, cx.background_executor().clone())),
        };
        // LLM-917: Set Up Agents, for an app run from a bundle, or a preview
        // whose link and skill go to its temporary folder.
        let agents = workspace::AgentSetup::from_env(preview.is_some());
        let update_dir = target.data_dir.clone();
        let update_cli = target.spawn.clone();
        let shared_dir = target
            .uses_shared_database()
            .then(|| target.data_dir.clone());
        let (backend, events) = backend::Backend::start(target.clone());
        // Another tracker gets its own API thread, which starts its server
        // with the same binary when none answers. A read-only tracker never
        // starts one.
        let starter: workspace::Starter = std::sync::Arc::new(move |tracker| {
            backend::Backend::start(backend::Target {
                data_dir: tracker.data_dir.clone(),
                spawn: target.spawn.clone(),
                upgrade_old_server: target.upgrade_old_server && !tracker.read_only,
                read_only: tracker.read_only,
                cache: !tracker.read_only,
            })
        });
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                let mut workspace = Workspace::with_settings(saved, store, window, cx);
                workspace.set_trackers(trackers, starter, cx);
                workspace.set_drafts(drafts);
                workspace.set_shared_dir(shared_dir, cx);
                workspace.connect(backend, events, cx);
                if let Some(watch) = update {
                    workspace.watch_for_updates(watch, update_dir, update_cli, cx);
                }
                if let Some(install) = installer {
                    workspace.set_update_installer(install, cx);
                }
                if let Some(fetch) = releases {
                    workspace.check_releases(fetch, cx);
                }
                if let Some(setup) = agents {
                    workspace.start_agents(setup, cx);
                }
                workspace
            })
        })
        .expect("open main window");
        cx.activate(true);
    });
}
