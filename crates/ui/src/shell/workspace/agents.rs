//! Set Up Agents (LLM-917): links the bundle's CLI onto the `PATH` and
//! installs the agent skill. The app menu, the palette, Settings and a
//! first-run button in the title bar all run it. At start the app also
//! updates an out-of-date skill. `model/agents.rs` holds the parts with no
//! GPUI.
//!
//! Every step blocks: the password dialog waits for the person, and the
//! skill comes from running the CLI. So each runs off the main thread.

use std::path::Path;

use super::*;
use crate::model::agents::{
    self as model, CliLink, Escalation, LinkError, LinkOutcome, SkillInstall, SkillStatus,
};

/// Where Set Up Agents links from and to. `main` builds it with
/// [`AgentSetup::from_env`]; tests build one with temporary folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSetup {
    /// The CLI the link points to: the one in the app's bundle.
    pub cli: PathBuf,
    /// The link: `/usr/local/bin/llmtodo`, or under `LLMTODO_CLI_LINK_DIR`.
    pub link: PathBuf,
    /// Replaces `~/.claude` for the CLI. `None` in the app.
    pub claude_dir: Option<PathBuf>,
    /// False when the app runs from the DMG or a translocated copy.
    pub can_set_up: bool,
    /// A preview's setup: the link and the skill go to its temporary
    /// folder, and it never asks for a password.
    pub temporary: bool,
    /// Update an out-of-date skill at start. Only for a bundle in an
    /// `Applications` folder, so a preview, a `cargo run` app and a dev
    /// bundle never install anything by themselves.
    pub refresh_at_start: bool,
}

impl AgentSetup {
    /// The setup for the running app, or `None` when it cannot set up.
    pub fn from_env(preview: bool) -> Option<Self> {
        let env = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let exe = std::env::current_exe().ok();
        Self::resolve(
            preview,
            exe.as_deref(),
            env(model::LINK_DIR_ENV),
            env("CLAUDE_CONFIG_DIR"),
        )
    }

    /// [`AgentSetup::from_env`] for the app at `exe`, with the link folder
    /// and the Claude folder from the environment.
    ///
    /// - A preview sets up only when both folders are set, as
    ///   `scripts/preview` does, and links the `llmtodo` beside the app.
    /// - Any other run sets up only from a bundle, and links its CLI.
    pub fn resolve(
        preview: bool,
        exe: Option<&Path>,
        link_dir: Option<PathBuf>,
        claude_dir: Option<PathBuf>,
    ) -> Option<Self> {
        let exe = exe?;
        if preview {
            let (Some(dir), Some(claude)) = (link_dir, claude_dir) else {
                return None;
            };
            let cli = exe.parent()?.join("llmtodo");
            return cli.is_file().then(|| Self {
                cli,
                link: model::link_path(&dir),
                claude_dir: Some(claude),
                can_set_up: true,
                temporary: true,
                refresh_at_start: false,
            });
        }
        let bundle = llmtodo_core::bundle::bundle_of(exe)?;
        let can_set_up = model::can_set_up(&bundle);
        let in_applications = bundle
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "Applications");
        let dir = link_dir.unwrap_or_else(|| PathBuf::from("/usr/local/bin"));
        Some(Self {
            cli: model::cli_in_bundle(&bundle),
            link: model::link_path(&dir),
            claude_dir: None,
            can_set_up,
            temporary: false,
            refresh_at_start: can_set_up && in_applications,
        })
    }
}

/// The skill, as Settings names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillState {
    Installed,
    NotInstalled,
    /// Ours, from an older app, or with a file missing.
    OutOfDate,
    /// The person edited this many files. Setup keeps them.
    Edited(usize),
    /// `skill status` failed, with its reason.
    Unreadable(String),
}

impl SkillState {
    pub fn of(status: Result<SkillStatus, String>) -> Self {
        let status = match status {
            Ok(status) => status,
            Err(err) => return Self::Unreadable(err),
        };
        let count = |state: &str| status.files.iter().filter(|f| f.state == state).count();
        let edited = count("foreign");
        if edited > 0 {
            Self::Edited(edited)
        } else if count("missing") == status.files.len() {
            Self::NotInstalled
        } else if count("current") == status.files.len() {
            Self::Installed
        } else {
            Self::OutOfDate
        }
    }
}

/// The CLI link and the skill, as last read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub link: CliLink,
    pub skill: SkillState,
}

impl AgentStatus {
    /// Setup is done: the CLI links to this app, and the skill is there.
    pub fn complete(&self) -> bool {
        self.link == CliLink::Linked && self.skill != SkillState::NotInstalled
    }
}

/// What one setup run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupOutcome {
    /// The CLI is linked and the skill installed. `kept` counts the files
    /// the person edited, which stay as they are.
    Done(SkillInstall),
    /// The person closed the password dialog.
    Cancelled,
    /// A program that is not our link sits at this path.
    InTheWay(PathBuf),
    LinkFailed(String),
    SkillFailed(String),
}

/// What the status line says after a setup run.
pub fn setup_message(outcome: &SetupOutcome) -> String {
    match outcome {
        SetupOutcome::Done(install) if install.kept > 0 => {
            install.message().trim_end_matches('.').to_string()
        }
        SetupOutcome::Done(_) => "Agents can use llmtodo now".into(),
        SetupOutcome::Cancelled => "Set up cancelled".into(),
        SetupOutcome::InTheWay(path) => format!(
            "{} is another program. Remove it, then try again",
            path.display()
        ),
        SetupOutcome::LinkFailed(err) => format!("Could not link the command line tool: {err}"),
        SetupOutcome::SkillFailed(err) => format!("Could not install the skill: {err}"),
    }
}

/// The Settings line for the CLI link at `link`.
pub fn cli_line(status: &CliLink, link: &Path) -> String {
    match status {
        CliLink::Linked => format!("Command line tool: {}", link.display()),
        CliLink::Missing => "Command line tool: not on your PATH".into(),
        CliLink::Elsewhere(_) => "Command line tool: links to another copy of llmtodo".into(),
        CliLink::NotALink => format!("Command line tool: {} is another program", link.display()),
    }
}

/// The Settings line for the skill.
pub fn skill_line(skill: &SkillState) -> String {
    let state = match skill {
        SkillState::Installed => "installed".to_string(),
        SkillState::NotInstalled => "not installed".into(),
        SkillState::OutOfDate => "out of date".into(),
        SkillState::Edited(1) => "you edited 1 file".into(),
        SkillState::Edited(n) => format!("you edited {n} files"),
        SkillState::Unreadable(err) => format!("could not read ({err})"),
    };
    format!("Claude Code skill: {state}")
}

pub type StatusFn = Arc<dyn Fn(&AgentSetup) -> AgentStatus + Send + Sync>;
pub type SetupFn = Arc<dyn Fn(&AgentSetup) -> SetupOutcome + Send + Sync>;
pub type RefreshFn = Arc<dyn Fn(&AgentSetup) -> Result<Option<SkillInstall>, String> + Send + Sync>;

/// The blocking steps. The app runs the real ones; tests pass fakes, so no
/// test touches `/usr/local/bin`, `~/.claude` or a password dialog.
#[derive(Clone)]
pub struct AgentOps {
    pub status: StatusFn,
    pub setup: SetupFn,
    pub refresh: RefreshFn,
}

impl AgentOps {
    pub fn real() -> Self {
        Self {
            status: Arc::new(read_status),
            setup: Arc::new(|setup| {
                if setup.temporary {
                    run_setup(setup, no_password)
                } else {
                    run_setup(setup, model::osascript_escalate)
                }
            }),
            refresh: Arc::new(|setup| {
                model::refresh_skill(&setup.cli, setup.claude_dir.as_deref())
            }),
        }
    }
}

/// A preview's privileged step: there is none.
fn no_password(_: &Path, _: &Path) -> Escalation {
    Escalation::Failed("A preview never asks for your password".into())
}

/// Reads the link and the skill.
pub fn read_status(setup: &AgentSetup) -> AgentStatus {
    AgentStatus {
        link: model::cli_link_status(&setup.link, &setup.cli),
        skill: SkillState::of(model::skill_status(&setup.cli, setup.claude_dir.as_deref())),
    }
}

/// Links the CLI, then installs the skill. `escalate` is the privileged
/// step, as for [`model::link_cli`].
pub fn run_setup(
    setup: &AgentSetup,
    escalate: impl FnOnce(&Path, &Path) -> Escalation,
) -> SetupOutcome {
    match model::link_cli(&setup.link, &setup.cli, escalate) {
        Ok(LinkOutcome::Cancelled) => return SetupOutcome::Cancelled,
        Ok(LinkOutcome::AlreadyLinked | LinkOutcome::Linked { .. }) => {}
        Err(LinkError::NotALink(path)) => return SetupOutcome::InTheWay(path),
        Err(LinkError::Failed(err)) => return SetupOutcome::LinkFailed(err),
    }
    match model::install_skill(&setup.cli, setup.claude_dir.as_deref()) {
        Ok(install) => SetupOutcome::Done(install),
        Err(err) => SetupOutcome::SkillFailed(err),
    }
}

/// The workspace's Set Up Agents state.
pub struct AgentState {
    setup: AgentSetup,
    ops: AgentOps,
    /// `None` until the first read ends.
    status: Option<AgentStatus>,
    /// A setup run is on its way.
    running: bool,
    _read: gpui_kit::Task<()>,
}

impl Workspace {
    /// Starts Set Up Agents with the real steps. `main` calls it only when
    /// [`AgentSetup::from_env`] finds a setup, so a test never shows it.
    pub fn start_agents(&mut self, setup: AgentSetup, cx: &mut Context<Self>) {
        self.start_agents_with(setup, AgentOps::real(), cx);
    }

    /// [`Workspace::start_agents`] with `ops` in place of the real steps.
    /// Off the main thread, it updates an out-of-date skill when the setup
    /// allows it, then reads the status. The update stays silent unless it
    /// fails.
    pub fn start_agents_with(&mut self, setup: AgentSetup, ops: AgentOps, cx: &mut Context<Self>) {
        let read = cx.spawn({
            let (setup, ops) = (setup.clone(), ops.clone());
            async move |this, cx| {
                let found = cx
                    .background_spawn(async move {
                        let refreshed = setup.refresh_at_start.then(|| (ops.refresh)(&setup));
                        ((ops.status)(&setup), refreshed)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    let (status, refreshed) = found;
                    if let Some(Err(err)) = refreshed {
                        this.message = format!("Could not update the agent skill: {err}").into();
                    }
                    this.found_agent_status(status, cx);
                })
                .ok();
            }
        });
        self.agents = Some(AgentState {
            setup,
            ops,
            status: None,
            running: false,
            _read: read,
        });
        self.sync_agents(cx);
    }

    fn found_agent_status(&mut self, status: AgentStatus, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.agents {
            state.status = Some(status);
        }
        self.sync_agents(cx);
        cx.notify();
    }

    /// Set Up Agents from the app menu, the palette, Settings or the title
    /// bar: links the CLI, then installs the skill. The status line says
    /// how it went.
    pub fn set_up_agents(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.agents else {
            self.message = "Set up works only in the installed app".into();
            cx.notify();
            return;
        };
        if state.running {
            return;
        }
        if !state.setup.can_set_up {
            self.message = model::MOVE_TO_APPLICATIONS.trim_end_matches('.').into();
            cx.notify();
            return;
        }
        state.running = true;
        let (setup, ops) = (state.setup.clone(), state.ops.clone());
        self.message = "Setting up agents…".into();
        self.sync_agents(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (outcome, status) = cx
                .background_spawn(async move {
                    let outcome = (ops.setup)(&setup);
                    (outcome, (ops.status)(&setup))
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(state) = &mut this.agents {
                    state.running = false;
                }
                this.message = setup_message(&outcome).into();
                this.found_agent_status(status, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The X on the first-run button. The choice goes to `config.toml`, so
    /// the button stays hidden after a restart.
    pub fn dismiss_agent_setup(&mut self, cx: &mut Context<Self>) {
        if self.agent_setup_dismissed {
            return;
        }
        self.agent_setup_dismissed = true;
        cx.notify();
        self.persist(cx);
    }

    /// The first-run button shows, with whether a run is on its way. It
    /// shows while setup is not done and the person has not closed it, and
    /// in a preview only when its setup goes to the preview's folders.
    pub(super) fn agents_button(&self) -> Option<bool> {
        let state = self.agents.as_ref()?;
        let shown = state.setup.can_set_up
            && !self.agent_setup_dismissed
            && (self.preview.is_none() || state.setup.temporary)
            && state.status.as_ref().is_some_and(|s| !s.complete());
        shown.then_some(state.running)
    }

    /// Copies the state into the Settings section.
    fn sync_agents(&mut self, cx: &mut Context<Self>) {
        let info = self.agents.as_ref().and_then(|state| {
            let status = state.status.as_ref()?;
            Some(crate::settings::view::AgentsInfo {
                cli: cli_line(&status.link, &state.setup.link).into(),
                skill: skill_line(&status.skill).into(),
                running: state.running,
            })
        });
        self.settings_view
            .update(cx, |view, cx| view.set_agents(info, cx));
    }

    /// Whether the first-run button shows in the title bar.
    #[cfg(test)]
    pub fn agents_button_shown(&self) -> bool {
        self.agents_button().is_some()
    }

    #[cfg(test)]
    pub fn agent_setup_running(&self) -> bool {
        self.agents.as_ref().is_some_and(|s| s.running)
    }
}
