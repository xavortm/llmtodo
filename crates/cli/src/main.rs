//! `llmtodo`: the CLI for agents and people, and the server binary.

// `println!` and `eprintln!` panic on a closed pipe, such as `| head`.
// Write through `output::outln!` and `output::errln!` instead (LLM-839).
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod commands;
mod context;
mod output;

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use llmtodo_client::ClientError;
use llmtodo_client::types::ErrorCode;

use crate::output::{Out, ehprintln, err, errln};

#[derive(Parser)]
#[command(
    name = "llmtodo",
    version,
    about = "Linear-style task tracker for people and LLM agents",
    propagate_version = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Args, Clone)]
pub struct Global {
    /// Print JSON. The default when stdout is not a terminal.
    #[arg(long, global = true, conflicts_with = "human")]
    pub json: bool,
    /// Print tables and text for a person.
    #[arg(long, global = true)]
    pub human: bool,
    /// Keep only these JSON fields, such as `key,title,status.name`.
    #[arg(long, global = true)]
    pub fields: Option<String>,
    /// Fail instead of asking a question.
    #[arg(long, global = true)]
    pub no_input: bool,
    /// Answer yes to confirmations.
    #[arg(short = 'y', long = "yes", global = true)]
    pub yes: bool,
    /// Data folder. Defaults to LLMTODO_DATA_DIR, then the global config,
    /// then ~/Library/Application Support/llmtodo.
    #[arg(long, global = true, env = "LLMTODO_DATA_DIR", hide_env_values = true)]
    pub data_dir: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Set up llmtodo in this repo: write .llmtodo.toml at the git root and
    /// install the agent skill.
    Init(commands::init::InitArgs),
    /// The agent skill in ~/.claude/skills/llmtodo.
    #[command(subcommand)]
    Skill(commands::skill::SkillCmd),
    /// Issues: view, query, create, update, claim and more.
    #[command(subcommand)]
    Issue(commands::issue::IssueCmd),
    /// Agent sessions and their notes.
    #[command(subcommand)]
    Session(commands::sessions::SessionCmd),
    /// Labels and label groups.
    #[command(subcommand)]
    Label(commands::labels::LabelCmd),
    /// Team statuses.
    #[command(subcommand)]
    Status(commands::statuses::StatusCmd),
    /// Projects and their GitHub repos.
    #[command(subcommand)]
    Project(commands::projects::ProjectCmd),
    /// Project milestones.
    #[command(subcommand)]
    Milestone(commands::milestones::MilestoneCmd),
    /// Project documents.
    #[command(subcommand)]
    Doc(commands::documents::DocCmd),
    /// Teams.
    #[command(subcommand)]
    Team(commands::teams::TeamCmd),
    /// Saved issue views.
    #[command(subcommand)]
    View(commands::views::ViewCmd),
    /// Workspace settings.
    #[command(subcommand)]
    Settings(commands::settings::SettingsCmd),
    /// Actors: the owner and the agents.
    #[command(subcommand)]
    Actor(commands::actors::ActorCmd),
    /// Activity events, optionally followed live.
    Activity(commands::activity::ActivityArgs),
    /// Token usage and cost by ticket, from agent transcripts.
    Usage(commands::usage::UsageArgs),
    /// Open the installed desktop app from any folder. It builds nothing.
    App,
    /// Run and manage the local API server.
    #[command(subcommand)]
    Server(commands::server::ServerCmd),
    /// Hand the database to another laptop through a shared folder.
    #[command(subcommand)]
    Sync(commands::sync::SyncCmd),
    /// Choose the database: the local SQLite file, or a shared Postgres
    /// database such as Neon, for several laptops at once.
    #[command(subcommand)]
    Db(commands::db::DbCmd),
    /// GitHub sync: PRs and commits on linked repos.
    #[command(subcommand)]
    Github(commands::github::GithubCmd),
    /// Import from Linear.
    #[command(subcommand)]
    Import(commands::import::ImportCmd),
    /// Stored files, such as images copied from Linear.
    #[command(subcommand)]
    File(commands::files::FileCmd),
    /// Permanently delete trashed issues or old revisions. Owner only.
    Prune(commands::prune::PruneArgs),
    /// Print every command, flag and API shape as JSON.
    Schema,
    /// Send a raw API request, such as `llmtodo api GET /v1/teams`.
    Api(commands::api::ApiArgs),
}

/// An error with a stable exit code.
#[derive(Debug)]
pub enum CliError {
    Client(ClientError),
    Usage(String),
    /// A check in the CLI refused the input, such as a label name that
    /// names a workflow state. Exit code 6, like the server's validation.
    Validation(String),
    InputNeeded(String),
    /// A wait with a timeout ended with nothing (LLM-871).
    Timeout(String),
    Other(String),
}

impl CliError {
    fn exit_code(&self) -> i32 {
        match self {
            CliError::Client(e) => e.exit_code(),
            CliError::Usage(_) => 2,
            CliError::Validation(_) => ErrorCode::Validation.exit_code(),
            CliError::InputNeeded(_) => 8,
            CliError::Timeout(_) => ErrorCode::Timeout.exit_code(),
            CliError::Other(_) => 1,
        }
    }

    fn body(&self) -> serde_json::Value {
        match self {
            CliError::Client(e) => serde_json::to_value(e.to_body()).unwrap_or_default(),
            CliError::Usage(m) => error_body(ErrorCode::BadRequest, m),
            CliError::Validation(m) => error_body(ErrorCode::Validation, m),
            CliError::InputNeeded(m) => error_body(ErrorCode::InputNeeded, m),
            CliError::Timeout(m) => error_body(ErrorCode::Timeout, m),
            CliError::Other(m) => error_body(ErrorCode::Internal, m),
        }
    }
}

fn error_body(code: ErrorCode, message: &str) -> serde_json::Value {
    serde_json::json!({ "error": { "code": code, "message": message } })
}

impl From<ClientError> for CliError {
    fn from(e: ClientError) -> Self {
        CliError::Client(e)
    }
}

impl From<anyhow::Error> for CliError {
    fn from(e: anyhow::Error) -> Self {
        CliError::Other(format!("{e:#}"))
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::Other(e.to_string())
    }
}

pub type CliResult<T = ()> = Result<T, CliError>;

/// The file that marks `project` as having a local folder on the server of
/// `data_dir`: `<data_dir>/local-paths/<project>`, with every character
/// outside `[A-Za-z0-9_-]` as `_`, plus a hash of the raw name so two names
/// never share a marker.
fn local_path_marker(data_dir: &std::path::Path, project: &str) -> PathBuf {
    let safe: String = project
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // FNV-1a, so the name stays the same across Rust versions.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in project.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    data_dir
        .join("local-paths")
        .join(format!("{safe}-{:08x}", h as u32))
}

/// Drops every marker of [`local_path_marker`].
pub(crate) fn forget_local_paths(data_dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(data_dir.join("local-paths"));
}

/// Shared state for one run of the CLI.
pub struct App {
    pub global: Global,
    pub out: Out,
    pub detected: context::Detected,
    pub data_dir: PathBuf,
    client: tokio::sync::OnceCell<llmtodo_client::Client>,
}

impl App {
    /// Connects to the server, starting it when it is not running.
    pub async fn client(&self) -> CliResult<&llmtodo_client::Client> {
        let mut fresh = false;
        let c = self
            .client
            .get_or_try_init(|| {
                fresh = true;
                self.connect()
            })
            .await?;
        if fresh {
            self.remember_local_path(c).await;
        }
        Ok(c)
    }

    /// Saves the repo's main checkout as the project's local folder, when
    /// this call runs in a repo whose `.llmtodo.toml` names a project that
    /// has no folder yet. It runs once per process, on the first request,
    /// whether or not that request started the server. The check costs one
    /// project read. The app shows the folder and reads gone worktrees'
    /// commits from it. A failure here never fails the command.
    ///
    /// Once the project has a folder, a marker file in the data folder says
    /// so, and later calls skip the project read.
    async fn remember_local_path(&self, c: &llmtodo_client::Client) {
        let (Some(project), Some(root)) = (&self.detected.repo.project, &self.detected.repo_root)
        else {
            return;
        };
        let marker = local_path_marker(&self.data_dir, project);
        if marker.is_file() {
            return;
        }
        let Ok(p) = c.project(project).await else {
            return;
        };
        let known = if p.local_path.is_some() {
            true
        } else if let Some(main) = llmtodo_client::git::main_checkout_root(root) {
            let update = llmtodo_api_types::UpdateProject {
                local_path: Some(main.to_string_lossy().into_owned()),
                ..Default::default()
            };
            c.update_project(&p.slug, &update).await.is_ok()
        } else {
            false
        };
        if known && let Some(dir) = marker.parent() {
            let _ = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&marker, b""));
        }
    }

    /// A new connection, for a caller that outlives a server restart. The
    /// server may come back on another port.
    pub async fn connect(&self) -> CliResult<llmtodo_client::Client> {
        let spawn = std::env::current_exe().ok();
        llmtodo_client::Connect {
            data_dir: self.data_dir.clone(),
            context: self.detected.identity.context.clone(),
            spawn,
            upgrade_old_server: true,
        }
        .connect()
        .await
        .map(
            |c| match self.detected.identity.usage_source(&self.data_dir) {
                Some(f) => c.with_usage(f),
                None => c,
            },
        )
        .map_err(CliError::from)
    }

    pub fn interactive(&self) -> bool {
        !self.global.no_input && std::io::stdin().is_terminal()
    }

    /// Asks before a destructive step, unless `-y` is set.
    pub fn confirm(&self, question: &str) -> CliResult {
        if self.global.yes {
            return Ok(());
        }
        if !self.interactive() {
            return Err(CliError::InputNeeded(format!(
                "{question} Pass -y to confirm without a prompt."
            )));
        }
        err!("{} [y/N] ", crate::output::safe(question));
        let answer = read_stdin_line()?;
        if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            Ok(())
        } else {
            Err(CliError::Other("cancelled".into()))
        }
    }

    /// The team to use: a flag, then `.llmtodo.toml`.
    pub fn team(&self, flag: Option<String>) -> Option<String> {
        flag.or_else(|| self.detected.repo.team.clone())
    }

    pub fn project(&self, flag: Option<String>) -> Option<String> {
        flag.or_else(|| self.detected.repo.project.clone())
    }

    /// Whether the default project from `.llmtodo.toml` may be used with
    /// the teams given by `--team` (LLM-870). It may when no team is given,
    /// when they are the repo's own team, or when the project is in one of
    /// them. Otherwise a note on stderr says it is left out.
    pub async fn default_project_fits(&self, c: &llmtodo_client::Client, teams: &[String]) -> bool {
        let Some(project) = &self.detected.repo.project else {
            return true;
        };
        let own = self.detected.repo.team.as_deref();
        if teams.is_empty()
            || teams
                .iter()
                .all(|t| own.is_some_and(|o| o.eq_ignore_ascii_case(t)))
        {
            return true;
        }
        // A project that cannot be read is kept, so the command reports
        // its own error, such as a typo in the project name.
        let Ok(p) = c.project(project).await else {
            return true;
        };
        // A project with no teams is open to every team.
        if p.teams.is_empty() {
            return true;
        }
        let has = |key: &str| p.teams.iter().any(|k| k.eq_ignore_ascii_case(key));
        // The project is kept only when every given team is one of its
        // teams (the ticket's rule). A team is looked up only when its key
        // does not match. One that cannot be read counts as fitting, so the
        // command reports its own error.
        let mut outside = Vec::new();
        for t in teams {
            if has(t) {
                continue;
            }
            if let Ok(team) = c.team(t).await
                && !has(&team.key)
            {
                outside.push(t.as_str());
            }
        }
        if outside.is_empty() {
            return true;
        }
        ehprintln!(
            "note: not using project {project}, the default from .llmtodo.toml: it is not in team {}; pass --project to choose one",
            outside.join(", ")
        );
        false
    }
}

/// Reads one line of stdin. Text that is not UTF-8 is a usage error, as in
/// [`read_text`].
pub fn read_stdin_line() -> CliResult<String> {
    use std::io::BufRead;
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_until(b'\n', &mut bytes)?;
    utf8(bytes, "stdin")
}

/// Text that is not UTF-8 is bad input, so it is a usage error that names
/// where it came from (LLM-853).
fn utf8(bytes: Vec<u8>, from: &str) -> CliResult<String> {
    String::from_utf8(bytes).map_err(|_| CliError::Usage(format!("{from} is not valid UTF-8 text")))
}

/// Reads text from a flag, or from a file, or from stdin when the file is `-`.
pub fn read_text(inline: Option<String>, file: Option<PathBuf>) -> CliResult<Option<String>> {
    match (inline, file) {
        (Some(_), Some(_)) => Err(CliError::Usage("pass the text or a file, not both".into())),
        (Some(t), None) => Ok(Some(t)),
        (None, Some(f)) if f.as_os_str() == "-" => {
            let mut bytes = Vec::new();
            std::io::stdin().read_to_end(&mut bytes)?;
            utf8(bytes, "stdin").map(Some)
        }
        (None, Some(f)) => {
            let bytes = std::fs::read(&f)
                .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", f.display())))?;
            utf8(bytes, &f.display().to_string()).map(Some)
        }
        (None, None) => Ok(None),
    }
}

fn data_dir(global: &Global) -> PathBuf {
    // Clap already read `LLMTODO_DATA_DIR` into the flag.
    llmtodo_client::data_dir::resolve(global.data_dir.as_deref())
}

/// Whether output is JSON, decided from the raw arguments. Clap errors
/// happen before the flags are parsed, so they cannot use [`Out`].
fn wants_json(args: &[std::ffi::OsString]) -> bool {
    let has = |flag: &str| args.iter().skip(1).any(|a| a == flag);
    if has("--json") {
        true
    } else if has("--human") {
        false
    } else {
        !std::io::stdout().is_terminal()
    }
}

/// A clap error as the JSON error body. The message keeps clap's text
/// before the usage block on one line, so it names the missing arguments
/// and any tip. Missing arguments also go in `details.missing`, with
/// `details.reason` set to `missing_arguments` (LLM-851).
fn clap_error_body(e: &clap::Error) -> serde_json::Value {
    let missing = match e.get(clap::error::ContextKind::InvalidArg) {
        Some(clap::error::ContextValue::Strings(m))
            if e.kind() == clap::error::ErrorKind::MissingRequiredArgument =>
        {
            Some(m.clone())
        }
        _ => None,
    };
    let message = match &missing {
        Some(m) => format!(
            "the following required arguments were not provided: {}",
            m.join(", ")
        ),
        None => {
            let text = e.render().to_string();
            let lines: Vec<&str> = text
                .lines()
                .take_while(|l| !l.starts_with("Usage:") && !l.starts_with("For more information"))
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            lines.join("; ").trim_start_matches("error: ").to_string()
        }
    };
    let mut body = error_body(
        ErrorCode::BadRequest,
        if message.is_empty() {
            "bad arguments"
        } else {
            &message
        },
    );
    if let Some(m) = missing {
        body["error"]["details"] =
            serde_json::json!({ "reason": "missing_arguments", "missing": m });
    }
    body
}

/// A command with no subcommand, such as `llmtodo --json issue`. Clap shows
/// the help there, or a message whose list has `help` in it. Name the
/// command and its subcommands instead.
fn missing_subcommand_body(args: &[std::ffi::OsString]) -> serde_json::Value {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    cmd.build();
    let mut path = vec![cmd.get_name().to_string()];
    // Walk the subcommand words. A flag's value, such as the `status` of
    // `--fields status`, is no subcommand, and the first other word ends
    // the walk.
    let mut words = args.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if word.starts_with('-') {
            let takes_value = !word.contains('=')
                && cmd.get_arguments().any(|a| {
                    a.get_action().takes_values()
                        && (a.get_long().is_some_and(|l| word == format!("--{l}"))
                            || a.get_short().is_some_and(|c| word == format!("-{c}")))
                });
            if takes_value {
                words.next();
            }
            continue;
        }
        let Some(sub) = cmd.find_subcommand(word).cloned() else {
            break;
        };
        path.push(sub.get_name().to_string());
        cmd = sub;
    }
    let subs: Vec<&str> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set() && s.get_name() != "help")
        .map(clap::Command::get_name)
        .collect();
    let (message, missing) = if subs.is_empty() {
        let required: Vec<String> = cmd
            .get_arguments()
            .filter(|a| a.is_required_set())
            .map(|a| {
                a.get_long().map_or_else(
                    || format!("<{}>", a.get_id().as_str().to_uppercase()),
                    |l| format!("--{l}"),
                )
            })
            .collect();
        (
            format!(
                "'{}' needs arguments; run it with --help to see them",
                path.join(" ")
            ),
            required,
        )
    } else {
        (
            format!(
                "'{}' requires a subcommand: {}",
                path.join(" "),
                subs.join(", ")
            ),
            vec!["<COMMAND>".to_string()],
        )
    };
    let mut body = error_body(ErrorCode::BadRequest, &message);
    if !missing.is_empty() {
        body["error"]["details"] =
            serde_json::json!({ "reason": "missing_arguments", "missing": missing });
    }
    body
}

fn parse() -> Result<Cli, ExitCode> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    match Cli::try_parse_from(&args) {
        Ok(cli) => Ok(cli),
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            e.exit()
        }
        Err(e) if wants_json(&args) => {
            let body = if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                    | clap::error::ErrorKind::MissingSubcommand
            ) {
                missing_subcommand_body(&args)
            } else {
                clap_error_body(&e)
            };
            errln!("{body}");
            Err(ExitCode::from(ErrorCode::BadRequest.exit_code() as u8))
        }
        Err(e) => e.exit(),
    }
}

fn main() -> ExitCode {
    let cli = match parse() {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    let out = Out::new(cli.global.json, cli.global.human, cli.global.fields.clone());
    output::set_json_errors(out.json);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = runtime.block_on(run(cli, out.clone()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if out.json {
                errln!("{}", e.body());
            } else {
                let msg = e.body()["error"]["message"]
                    .as_str()
                    .unwrap_or("error")
                    .to_string();
                ehprintln!("error: {msg}");
            }
            ExitCode::from(e.exit_code() as u8)
        }
    }
}

/// Stdin can be read once, so two file flags given `-` would leave the
/// second with empty text and no error (LLM-878). Refuses that from the raw
/// arguments, which still name the flags as typed.
fn check_stdin_once(args: &[std::ffi::OsString]) -> CliResult<()> {
    let mut readers: Vec<String> = Vec::new();
    let mut it = args.iter().skip(1).map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        let Some(flag) = a.strip_prefix("--") else {
            continue;
        };
        match flag.split_once('=') {
            Some((name, "-")) if name.ends_with("-file") => readers.push(format!("--{name}")),
            // A `*-file` flag takes the next word as its value.
            None if flag.ends_with("-file") && it.next().is_some_and(|v| v == "-") => {
                readers.push(a.to_string());
            }
            _ => {}
        }
    }
    if readers.len() > 1 {
        return Err(CliError::Usage(format!(
            "stdin can be read only once, but {} all name -: give a file for all but one",
            readers.join(", ")
        )));
    }
    Ok(())
}

/// Whether a command never reads the repo, so it can run without git.
fn needs_no_repo(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Server(_) | Cmd::Skill(_) | Cmd::App | Cmd::Schema)
}

async fn run(cli: Cli, out: Out) -> CliResult {
    check_stdin_once(&std::env::args_os().collect::<Vec<_>>())?;
    let cwd = std::env::current_dir()?;
    // Commands that never use a repo skip git. On a Mac without the Xcode
    // command line tools, `/usr/bin/git` asks to install them, and the app
    // runs `server run`, `server stop` and the skill commands (LLM-913,
    // LLM-916).
    let detected = if needs_no_repo(&cli.command) {
        context::detect_without_repo(&cwd)
    } else {
        context::detect(&cwd)
    }
    .map_err(CliError::Usage)?;
    let dir = data_dir(&cli.global);
    let app = App {
        global: cli.global,
        out,
        detected,
        data_dir: dir,
        client: tokio::sync::OnceCell::new(),
    };
    match cli.command {
        Cmd::Init(a) => commands::init::run(&app, a).await,
        Cmd::Skill(c) => commands::skill::run(&app, c).await,
        Cmd::Issue(c) => commands::issue::run(&app, c).await,
        Cmd::Session(c) => commands::sessions::run(&app, c).await,
        Cmd::Label(c) => commands::labels::run(&app, c).await,
        Cmd::Status(c) => commands::statuses::run(&app, c).await,
        Cmd::Project(c) => commands::projects::run(&app, c).await,
        Cmd::Milestone(c) => commands::milestones::run(&app, c).await,
        Cmd::Doc(c) => commands::documents::run(&app, c).await,
        Cmd::Team(c) => commands::teams::run(&app, c).await,
        Cmd::View(c) => commands::views::run(&app, c).await,
        Cmd::Settings(c) => commands::settings::run(&app, c).await,
        Cmd::Actor(c) => commands::actors::run(&app, c).await,
        Cmd::Usage(a) => commands::usage::run(&app, a).await,
        Cmd::Activity(a) => commands::activity::run(&app, a).await,
        Cmd::App => commands::app::run(&app),
        Cmd::Server(c) => commands::server::run(&app, c).await,
        Cmd::Sync(c) => commands::sync::run(&app, c).await,
        Cmd::Db(c) => commands::db::run(&app, c).await,
        Cmd::Github(c) => commands::github::run(&app, c).await,
        Cmd::Import(c) => commands::import::run(&app, c).await,
        Cmd::File(c) => commands::files::run(&app, c).await,
        Cmd::Prune(a) => commands::prune::run(&app, a).await,
        Cmd::Schema => {
            app.out.value(commands::schema::schema());
            Ok(())
        }
        Cmd::Api(a) => commands::api::run(&app, a).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(args: &[&str]) -> CliResult<()> {
        let args: Vec<std::ffi::OsString> = std::iter::once("llmtodo")
            .chain(args.iter().copied())
            .map(Into::into)
            .collect();
        check_stdin_once(&args)
    }

    #[test]
    fn stdin_is_read_by_one_flag_only() {
        assert!(check(&["issue", "comment", "A-1", "--body-file", "-"]).is_ok());
        assert!(
            check(&[
                "doc",
                "update",
                "x",
                "--body-file",
                "a.md",
                "--section-body-file",
                "-"
            ])
            .is_ok()
        );
        for args in [
            &[
                "doc",
                "update",
                "x",
                "--section-body-file",
                "-",
                "--body-file",
                "-",
            ][..],
            &[
                "issue",
                "update",
                "A-1",
                "--description-file=-",
                "--body-file",
                "-",
            ][..],
        ] {
            let Err(CliError::Usage(m)) = check(args) else {
                panic!("{args:?} passed");
            };
            assert!(m.contains("stdin"), "{m}");
        }
        // After `--`, words are values, not flags.
        assert!(check(&["api", "--body-file", "-", "--", "--x-file", "-"]).is_ok());
    }
}
