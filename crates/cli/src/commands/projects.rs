//! Projects.

use clap::Subcommand;
use llmtodo_api_types::*;

use crate::output::{or_dash, outln, wire};
use crate::{App, CliError, CliResult};

#[derive(Subcommand)]
pub enum ProjectCmd {
    List {
        /// List the projects in the trash instead of the live ones.
        #[arg(long)]
        trashed: bool,
    },
    View {
        project: String,
    },
    Create {
        name: String,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long, short = 'd')]
        description: Option<String>,
        #[arg(long)]
        state: Option<ProjectState>,
        #[arg(long)]
        team: Vec<String>,
        /// A Lucide icon name, such as `rocket`. `llmtodo project icons`
        /// lists the valid names.
        #[arg(long)]
        icon: Option<String>,
        /// The icon's color as `#rrggbb`.
        #[arg(long)]
        color: Option<String>,
    },
    Update {
        project: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long, short = 'd')]
        description: Option<String>,
        #[arg(long)]
        state: Option<ProjectState>,
        #[arg(long)]
        add_team: Vec<String>,
        #[arg(long)]
        remove_team: Vec<String>,
        /// The project's local folder, which the app shows when the
        /// project has no linked repo. `""` clears it. `llmtodo init` and
        /// calls from the repo set it on their own.
        #[arg(long)]
        local_path: Option<String>,
        /// A Lucide icon name, such as `rocket`. `llmtodo project icons`
        /// lists the valid names. `none` clears it.
        #[arg(long)]
        icon: Option<String>,
        /// The icon's color as `#rrggbb`. `none` clears it.
        #[arg(long)]
        color: Option<String>,
    },
    /// List the icon names a project can use. It needs no server.
    Icons {
        /// Keep only names that contain this text, such as `rocket`.
        filter: Option<String>,
    },
    /// Set the order of projects, as the app's sidebar shows them. The
    /// listed ones come first, in this order. The rest keep their order
    /// after them.
    Order {
        /// Project slugs, IDs or names, first first.
        #[arg(required = true)]
        projects: Vec<String>,
    },
    /// Move a project to the trash.
    Delete {
        project: String,
    },
    /// Take a project out of the trash.
    Restore {
        project: String,
    },
    /// Link a GitHub repo (`owner/name`) to a project.
    LinkRepo {
        repo: String,
        #[arg(long)]
        project: Option<String>,
    },
    UnlinkRepo {
        repo: String,
        #[arg(long)]
        project: Option<String>,
    },
}

pub async fn run(app: &App, cmd: ProjectCmd) -> CliResult {
    if let ProjectCmd::Icons { filter } = &cmd {
        let filter = filter.as_deref().unwrap_or("").trim().to_lowercase();
        let names: Vec<&str> = llmtodo_core::project_style::icon_names()
            .filter(|n| n.contains(filter.as_str()))
            .collect();
        if app.out.json || app.out.fields.is_some() {
            app.out.ser(&names);
        } else if names.is_empty() {
            outln!("No icons match.");
        } else {
            outln!("{}", names.join("\n"));
        }
        return Ok(());
    }
    let c = app.client().await?;
    let need = |p: Option<String>| {
        app.project(p)
            .ok_or_else(|| CliError::Usage("pass --project or set project in .llmtodo.toml".into()))
    };
    match cmd {
        ProjectCmd::List { trashed } => app.out.list(
            &c.projects(trashed).await?,
            &["SLUG", "STATE", "TEAMS", "NAME"],
            |p| {
                [
                    p.slug.clone(),
                    wire(&p.state),
                    or_dash(Some(p.teams.join(", ").as_str())),
                    p.name.clone(),
                ]
            },
            "No projects.",
        ),
        ProjectCmd::View { project } => app.out.ser(&c.project(&project).await?),
        ProjectCmd::Create {
            name,
            slug,
            description,
            state,
            team,
            icon,
            color,
        } => app.out.ser(
            &c.create_project(&CreateProject {
                name,
                slug,
                description: description.unwrap_or_default(),
                state,
                teams: team,
                icon,
                color,
            })
            .await?,
        ),
        ProjectCmd::Update {
            project,
            name,
            slug,
            description,
            state,
            add_team,
            remove_team,
            local_path,
            icon,
            color,
        } => {
            let local_path = local_path.map(|p| absolute(&p)).transpose()?;
            if local_path.is_some() {
                // A changed folder may be a cleared one, so later calls
                // check the project again.
                crate::forget_local_paths(&app.data_dir);
            }
            let u = UpdateProject {
                name,
                slug,
                description,
                state,
                add_teams: (!add_team.is_empty()).then_some(add_team),
                remove_teams: (!remove_team.is_empty()).then_some(remove_team),
                local_path,
                icon: icon.map(none_clears),
                color: color.map(none_clears),
            };
            app.out.ser(&c.update_project(&project, &u).await?)
        }
        ProjectCmd::Order { projects } => app.out.ser(&c.set_project_order(projects).await?),
        ProjectCmd::Delete { project } => {
            app.confirm(&format!("Move project {project} to the trash?"))?;
            app.out.ser(&c.delete_project(&project).await?)
        }
        ProjectCmd::Restore { project } => app.out.ser(&c.restore_project(&project).await?),
        ProjectCmd::LinkRepo { repo, project } => {
            app.out.ser(&c.link_repo(&need(project)?, &repo).await?)
        }
        ProjectCmd::UnlinkRepo { repo, project } => {
            app.out.ser(&c.unlink_repo(&need(project)?, &repo).await?)
        }
        ProjectCmd::Icons { .. } => unreachable!("handled before the server starts"),
    }
    Ok(())
}

/// `none` on the command line clears a field, which the API spells as an
/// empty string.
fn none_clears(value: String) -> String {
    if value.trim().eq_ignore_ascii_case("none") {
        String::new()
    } else {
        value
    }
}

/// Makes a folder given on the command line absolute. An empty one stays
/// empty: it clears the folder.
fn absolute(path: &str) -> CliResult<String> {
    if path.trim().is_empty() {
        return Ok(String::new());
    }
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}
