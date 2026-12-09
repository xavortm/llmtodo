//! Set Up Agents (LLM-917): the app menu, the palette, Settings and the
//! first-run title bar button run the setup, and the status line says how
//! it went. Every test uses fake steps or temporary folders: none touches
//! `/usr/local/bin`, `~/.claude` or a password dialog.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MenuItem, TestAppContext, WindowOptions};

use crate::model::agents::{CliLink, Escalation, SkillInstall};
use crate::settings::{SettingsStore, UiSettings};
use crate::shell::app_menus;
use crate::shell::workspace::{
    AgentOps, AgentSetup, AgentStatus, SetupOutcome, SkillState, Workspace, cli_line, run_setup,
    skill_line,
};

/// What the fake steps answer, and what they were asked.
#[derive(Default)]
struct Fake {
    status: Option<AgentStatus>,
    outcome: Option<SetupOutcome>,
    refresh: Option<Result<Option<SkillInstall>, String>>,
    setups: usize,
    refreshes: usize,
}

type Shared = Arc<Mutex<Fake>>;

fn incomplete() -> AgentStatus {
    AgentStatus {
        link: CliLink::Missing,
        skill: SkillState::NotInstalled,
    }
}

fn complete() -> AgentStatus {
    AgentStatus {
        link: CliLink::Linked,
        skill: SkillState::Installed,
    }
}

fn done(kept: usize) -> SetupOutcome {
    SetupOutcome::Done(SkillInstall {
        written: 2 - kept,
        unchanged: 0,
        kept,
    })
}

/// Fake steps. A setup run makes the status complete, as the real one does.
fn fake(status: AgentStatus) -> (AgentOps, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Fake {
        status: Some(status),
        outcome: Some(done(0)),
        refresh: Some(Ok(None)),
        ..Fake::default()
    }));
    let ops = AgentOps {
        status: Arc::new({
            let shared = shared.clone();
            move |_| shared.lock().unwrap().status.clone().unwrap()
        }),
        setup: Arc::new({
            let shared = shared.clone();
            move |_| {
                let mut fake = shared.lock().unwrap();
                fake.setups += 1;
                let outcome = fake.outcome.clone().unwrap();
                if matches!(outcome, SetupOutcome::Done(_)) {
                    fake.status = Some(complete());
                }
                outcome
            }
        }),
        refresh: Arc::new({
            let shared = shared.clone();
            move |_| {
                let mut fake = shared.lock().unwrap();
                fake.refreshes += 1;
                fake.refresh.clone().unwrap()
            }
        }),
    };
    (ops, shared)
}

fn setup() -> AgentSetup {
    AgentSetup {
        cli: PathBuf::from("/nowhere/llmtodo.app/Contents/MacOS/llmtodo"),
        link: PathBuf::from("/nowhere/bin/llmtodo"),
        claude_dir: Some(PathBuf::from("/nowhere/claude")),
        can_set_up: true,
        temporary: false,
        refresh_at_start: false,
    }
}

fn open_with(
    settings: UiSettings,
    store: SettingsStore,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<Workspace>) {
    cx.update(crate::init);
    cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
            cx.new(|cx| {
                let mut this = Workspace::with_settings(settings, store, window, cx);
                this.set_project_dir(None);
                this.load_demo(cx);
                this
            })
        })
        .unwrap()
    })
}

fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Workspace>) {
    open_with(UiSettings::default(), SettingsStore::memory(), cx)
}

fn start(view: &Entity<Workspace>, setup: AgentSetup, ops: AgentOps, cx: &mut TestAppContext) {
    view.update(cx, |this, cx| this.start_agents_with(setup, ops, cx));
    cx.run_until_parked();
}

fn message(view: &Entity<Workspace>, cx: &TestAppContext) -> String {
    cx.read(|cx| view.read(cx).message().to_string())
}

fn button_shown(view: &Entity<Workspace>, cx: &TestAppContext) -> bool {
    cx.read(|cx| view.read(cx).agents_button_shown())
}

fn menu(handle: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(app_menus::MenuSetUpAgents), cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn palette(handle: AnyWindowHandle, view: &Entity<Workspace>, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.run_command("set up agents", window, cx));
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_app_menu_lists_set_up_agents_after_check_for_updates(cx: &mut TestAppContext) {
    cx.update(crate::init);
    let app = app_menus::menus().into_iter().next().unwrap();
    let names: Vec<String> = app
        .items
        .iter()
        .filter_map(|i| match i {
            MenuItem::Action { name, .. } => Some(name.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(names[..2], ["Check for Updates…", "Set Up Agents…"]);
}

/// The menu action and the palette command each run the setup and show
/// each result in the status line.
#[gpui_kit::test]
fn the_menu_and_the_palette_run_the_setup_and_say_how_it_went(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (ops, shared) = fake(incomplete());
    start(&view, setup(), ops, cx);

    let cases = [
        (done(0), "Agents can use llmtodo now"),
        (SetupOutcome::Cancelled, "Set up cancelled"),
        (
            SetupOutcome::InTheWay(PathBuf::from("/usr/local/bin/llmtodo")),
            "/usr/local/bin/llmtodo is another program. Remove it, then try again",
        ),
        (done(2), "Skill installed, kept 2 files you edited"),
    ];
    let mut runs = 0;
    for (outcome, said) in cases {
        for by_menu in [true, false] {
            shared.lock().unwrap().outcome = Some(outcome.clone());
            if by_menu {
                menu(handle, cx);
            } else {
                palette(handle, &view, cx);
            }
            runs += 1;
            assert_eq!(shared.lock().unwrap().setups, runs);
            assert_eq!(message(&view, cx), said, "{outcome:?}, menu: {by_menu}");
            assert!(!cx.read(|cx| view.read(cx).agent_setup_running()));
        }
    }
}

/// From the DMG or a translocated copy, the setup never runs.
#[gpui_kit::test]
fn an_app_outside_applications_asks_to_be_moved_first(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (ops, shared) = fake(incomplete());
    let setup = AgentSetup {
        can_set_up: false,
        ..setup()
    };
    start(&view, setup, ops, cx);
    assert!(!button_shown(&view, cx), "no first-run button from the DMG");
    menu(handle, cx);
    assert_eq!(message(&view, cx), "Move llmtodo to Applications first");
    palette(handle, &view, cx);
    assert_eq!(message(&view, cx), "Move llmtodo to Applications first");
    assert_eq!(shared.lock().unwrap().setups, 0);
}

/// An app with no setup, such as `cargo run`, says so and shows nothing.
#[gpui_kit::test]
fn an_app_without_a_bundle_cannot_set_up(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    menu(handle, cx);
    assert_eq!(message(&view, cx), "Set up works only in the installed app");
    assert!(!button_shown(&view, cx));
    let shown = cx.read(|cx| view.read(cx).settings_view().read(cx).agents().is_some());
    assert!(!shown, "no Agents section in Settings");
}

/// The button shows only while setup is not done. A click runs the setup,
/// and the button goes once it is done.
#[gpui_kit::test]
fn the_button_shows_only_while_setup_is_not_done(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (ops, _) = fake(complete());
    start(&view, setup(), ops, cx);
    assert!(!button_shown(&view, cx), "setup is done");

    for status in [
        incomplete(),
        AgentStatus {
            link: CliLink::Elsewhere(PathBuf::from("/old/llmtodo")),
            skill: SkillState::Installed,
        },
        AgentStatus {
            link: CliLink::Linked,
            skill: SkillState::NotInstalled,
        },
    ] {
        let (ops, _) = fake(status.clone());
        start(&view, setup(), ops, cx);
        assert!(button_shown(&view, cx), "{status:?}");
    }
    // An edited or out-of-date skill is no reason to nag.
    for skill in [SkillState::Edited(1), SkillState::OutOfDate] {
        let (ops, _) = fake(AgentStatus {
            link: CliLink::Linked,
            skill,
        });
        start(&view, setup(), ops, cx);
        assert!(!button_shown(&view, cx));
    }

    let (ops, shared) = fake(incomplete());
    start(&view, setup(), ops, cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("agents-setup").is_some());
        window.click("set-up-agents", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(shared.lock().unwrap().setups, 1);
    assert_eq!(message(&view, cx), "Agents can use llmtodo now");
    assert!(!button_shown(&view, cx));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("agents-setup").is_none());
    })
    .unwrap();
}

/// The X hides the button and saves the choice, so it stays hidden after
/// a restart.
#[gpui_kit::test]
fn the_x_hides_the_button_for_good(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-state.json");
    let (handle, view) = open_with(UiSettings::default(), SettingsStore::at(path.clone()), cx);
    let (ops, shared) = fake(incomplete());
    start(&view, setup(), ops.clone(), cx);
    assert!(button_shown(&view, cx));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("dismiss-set-up-agents", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!button_shown(&view, cx));
    assert_eq!(shared.lock().unwrap().setups, 0, "the X runs nothing");
    let config = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        config.contains("[app]") && config.contains("agent_setup_dismissed = true"),
        "{config}"
    );

    // The next start reads the flag.
    let saved = SettingsStore::at(path.clone()).load();
    assert!(saved.agent_setup_dismissed);
    let (_, again) = open_with(saved, SettingsStore::at(path), cx);
    start(&again, setup(), ops, cx);
    assert!(!button_shown(&again, cx));
}

/// A preview never shows the button, unless its setup goes to the
/// preview's own temporary folders.
#[gpui_kit::test]
fn no_button_in_a_preview(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    view.update(cx, |this, cx| {
        this.set_preview_ticket(Some("LLM-917".into()), cx)
    });
    let (ops, _) = fake(incomplete());
    start(&view, setup(), ops, cx);
    assert!(!button_shown(&view, cx));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("agents-setup").is_none());
    })
    .unwrap();

    let (ops, _) = fake(incomplete());
    let temporary = AgentSetup {
        temporary: true,
        ..setup()
    };
    start(&view, temporary, ops, cx);
    assert!(button_shown(&view, cx));
}

/// Settings shows one line for the CLI link and one for the skill. Its
/// Set up button runs the same setup.
#[gpui_kit::test]
fn settings_shows_the_state_and_its_button_runs_the_setup(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let (ops, shared) = fake(incomplete());
    start(&view, setup(), ops, cx);
    let agents = |cx: &TestAppContext| {
        cx.read(|cx| {
            view.read(cx)
                .settings_view()
                .read(cx)
                .agents()
                .cloned()
                .unwrap()
        })
    };
    let info = agents(cx);
    assert_eq!(info.cli, "Command line tool: not on your PATH");
    assert_eq!(info.skill, "Claude Code skill: not installed");

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.show_settings(window, cx));
        window.render_frame(cx);
        // The section sits at the end of the form.
        view.read(cx).settings_view().read(cx).scroll_to_end();
        window.render_frame(cx);
        assert!(window.try_find("settings-agents").is_some());
        window.click("settings-set-up-agents", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(shared.lock().unwrap().setups, 1);
    let info = agents(cx);
    assert_eq!(info.cli, "Command line tool: /nowhere/bin/llmtodo");
    assert_eq!(info.skill, "Claude Code skill: installed");
    assert!(!info.running);
}

#[test]
fn the_settings_lines_name_each_state() {
    let link = Path::new("/usr/local/bin/llmtodo");
    assert_eq!(
        cli_line(&CliLink::Linked, link),
        "Command line tool: /usr/local/bin/llmtodo"
    );
    assert_eq!(
        cli_line(&CliLink::Missing, link),
        "Command line tool: not on your PATH"
    );
    assert_eq!(
        cli_line(&CliLink::Elsewhere("/old".into()), link),
        "Command line tool: links to another copy of llmtodo"
    );
    assert_eq!(
        cli_line(&CliLink::NotALink, link),
        "Command line tool: /usr/local/bin/llmtodo is another program"
    );
    for (skill, line) in [
        (SkillState::Installed, "Claude Code skill: installed"),
        (SkillState::NotInstalled, "Claude Code skill: not installed"),
        (SkillState::OutOfDate, "Claude Code skill: out of date"),
        (
            SkillState::Edited(1),
            "Claude Code skill: you edited 1 file",
        ),
        (
            SkillState::Edited(2),
            "Claude Code skill: you edited 2 files",
        ),
    ] {
        assert_eq!(skill_line(&skill), line);
    }
}

#[test]
fn the_skill_state_comes_from_skill_status() {
    use crate::model::agents::{SkillFile, SkillStatus};
    let of = |states: &[&str]| {
        SkillState::of(Ok(SkillStatus {
            files: states
                .iter()
                .map(|s| SkillFile {
                    file: "f".into(),
                    state: (*s).into(),
                })
                .collect(),
        }))
    };
    assert_eq!(of(&["current", "current"]), SkillState::Installed);
    assert_eq!(of(&["missing", "missing"]), SkillState::NotInstalled);
    assert_eq!(of(&["outdated", "current"]), SkillState::OutOfDate);
    assert_eq!(of(&["missing", "current"]), SkillState::OutOfDate);
    assert_eq!(of(&["foreign", "outdated"]), SkillState::Edited(1));
    assert_eq!(of(&["foreign", "foreign"]), SkillState::Edited(2));
    assert_eq!(
        SkillState::of(Err("boom".into())),
        SkillState::Unreadable("boom".into())
    );
}

/// At start, the app updates an out-of-date skill only when its setup
/// allows it. It says nothing unless the update fails.
#[gpui_kit::test]
fn the_start_refreshes_the_skill_only_when_allowed(cx: &mut TestAppContext) {
    let (_, view) = open(cx);
    let (ops, shared) = fake(complete());
    start(&view, setup(), ops, cx);
    assert_eq!(shared.lock().unwrap().refreshes, 0, "a preview or dev run");

    let allowed = AgentSetup {
        refresh_at_start: true,
        ..setup()
    };
    let (ops, shared) = fake(complete());
    shared.lock().unwrap().refresh = Some(Ok(Some(SkillInstall {
        written: 1,
        unchanged: 1,
        kept: 0,
    })));
    start(&view, allowed.clone(), ops, cx);
    assert_eq!(shared.lock().unwrap().refreshes, 1);
    assert_eq!(message(&view, cx), "", "a refresh is silent");

    let (ops, shared) = fake(complete());
    shared.lock().unwrap().refresh = Some(Err("disk full".into()));
    start(&view, allowed, ops, cx);
    assert_eq!(shared.lock().unwrap().refreshes, 1);
    assert_eq!(
        message(&view, cx),
        "Could not update the agent skill: disk full"
    );
}

/// Where the setup comes from: a bundle, or a preview with temporary
/// folders. A `cargo run` app and a preview without them get none.
#[test]
fn the_setup_comes_from_a_bundle_or_a_safe_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let app = |parent: &str| {
        let macos = root.join(parent).join("llmtodo.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        for exe in ["llmtodo-app", "llmtodo"] {
            std::fs::write(macos.join(exe), "").unwrap();
        }
        macos.join("llmtodo-app")
    };
    let installed = app("Applications");
    let s = AgentSetup::resolve(false, Some(&installed), None, None).unwrap();
    assert_eq!(s.cli, installed.with_file_name("llmtodo"));
    assert_eq!(s.link, Path::new("/usr/local/bin/llmtodo"));
    assert!(s.can_set_up && s.refresh_at_start && !s.temporary);
    assert_eq!(s.claude_dir, None);

    // A dev bundle in target/release may set up, but updates nothing by
    // itself.
    let dev = app("target/release");
    let s = AgentSetup::resolve(false, Some(&dev), Some(root.join("bin")), None).unwrap();
    assert!(s.can_set_up && !s.refresh_at_start);
    assert_eq!(s.link, root.join("bin/llmtodo"));

    // `cargo run`: no bundle.
    let bare = root.join("target/debug");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::write(bare.join("llmtodo-app"), "").unwrap();
    std::fs::write(bare.join("llmtodo"), "").unwrap();
    let exe = bare.join("llmtodo-app");
    assert_eq!(AgentSetup::resolve(false, Some(&exe), None, None), None);

    // A preview needs both temporary folders, and never refreshes.
    let (bin, claude) = (root.join("p/bin"), root.join("p/claude"));
    assert_eq!(AgentSetup::resolve(true, Some(&exe), None, None), None);
    assert_eq!(
        AgentSetup::resolve(true, Some(&exe), Some(bin.clone()), None),
        None
    );
    assert_eq!(
        AgentSetup::resolve(true, Some(&installed), None, None),
        None,
        "a preview never uses the real folders"
    );
    let s = AgentSetup::resolve(true, Some(&exe), Some(bin.clone()), Some(claude.clone())).unwrap();
    assert_eq!(s.cli, bare.join("llmtodo"));
    assert_eq!(s.link, bin.join("llmtodo"));
    assert_eq!(s.claude_dir, Some(claude));
    assert!(s.temporary && s.can_set_up && !s.refresh_at_start);
}

/// The real setup steps, on temporary folders with a fake CLI and a fake
/// password step.
#[test]
fn the_real_setup_links_then_installs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cli = root.join("llmtodo");
    let log = root.join("calls");
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\necho \"$2 $CLAUDE_CONFIG_DIR\" >> '{}'\necho '{}'\n",
            log.display(),
            r#"{"dir":"/x","files":[{"file":"SKILL.md","action":"installed"}]}"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(root.join("bin")).unwrap();
    let setup = AgentSetup {
        cli: cli.clone(),
        link: root.join("bin/llmtodo"),
        claude_dir: Some(root.join("claude")),
        can_set_up: true,
        temporary: true,
        refresh_at_start: false,
    };
    let never = |_: &Path, _: &Path| -> Escalation { panic!("no password step") };
    let installed = SkillInstall {
        written: 1,
        unchanged: 0,
        kept: 0,
    };
    assert_eq!(run_setup(&setup, never), SetupOutcome::Done(installed));
    assert_eq!(std::fs::read_link(&setup.link).unwrap(), cli);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls,
        format!("install {}\n", root.join("claude").display())
    );

    // A cancelled password dialog stops before the skill.
    let locked = AgentSetup {
        link: root.join("missing/llmtodo"),
        ..setup.clone()
    };
    let cancel = |_: &Path, _: &Path| Escalation::Cancelled;
    assert_eq!(run_setup(&locked, cancel), SetupOutcome::Cancelled);

    // Another program in the way is never replaced.
    let other = root.join("bin/other");
    std::fs::write(&other, "brew").unwrap();
    let in_the_way = AgentSetup {
        link: other.clone(),
        ..setup
    };
    assert_eq!(
        run_setup(&in_the_way, never),
        SetupOutcome::InTheWay(other.clone())
    );
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "brew");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), calls, "no install");
}
