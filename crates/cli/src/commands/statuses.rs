//! Statuses.

use clap::Subcommand;
use llmtodo_api_types::*;

use crate::output::wire;
use crate::{App, CliResult};

#[derive(Subcommand)]
pub enum StatusCmd {
    /// List statuses of one team, or of every team.
    List {
        #[arg(long)]
        team: Option<String>,
    },
    Create {
        team: String,
        name: String,
        #[arg(long = "type")]
        kind: StatusType,
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        position: Option<i64>,
        /// Mark it a review status: tickets here wait for a review, and a
        /// move here ends the agent's claim.
        #[arg(long)]
        review: bool,
        /// Who reviews here: `agent` for a reviewer agent that passes
        /// tickets on to the owner, or `owner`. Implies `--review`. The
        /// owner when left out.
        #[arg(long)]
        review_role: Option<ReviewRole>,
    },
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        position: Option<i64>,
        /// Set or clear the review flag. `true` also ends the claims on
        /// issues in this status.
        #[arg(long)]
        review: Option<bool>,
        /// Who reviews here: `agent` or `owner`. Also sets the review flag.
        #[arg(long)]
        review_role: Option<ReviewRole>,
    },
    /// Delete a status no issue uses.
    Delete { id: String },
}

pub async fn run(app: &App, cmd: StatusCmd) -> CliResult {
    let c = app.client().await?;
    match cmd {
        StatusCmd::List { team } => {
            let teams = match app.team(team) {
                Some(t) => vec![c.team(&t).await?],
                None => c.teams().await?,
            };
            let all: Vec<Status> = teams.into_iter().flat_map(|t| t.statuses).collect();
            app.out.list(
                &all,
                &["ID", "TEAM", "POSITION", "NAME", "TYPE", "REVIEW", "COLOR"],
                |s| {
                    [
                        s.id.to_string(),
                        s.team.clone(),
                        s.position.to_string(),
                        s.name.clone(),
                        wire(&s.kind),
                        match (s.review, &s.review_role) {
                            (false, _) => "-".into(),
                            (true, None) => "yes".into(),
                            (true, Some(r)) => wire(r),
                        },
                        s.color.clone(),
                    ]
                },
                "No statuses.",
            );
        }
        StatusCmd::Create {
            team,
            name,
            kind,
            color,
            position,
            review,
            review_role,
        } => app.out.ser(
            &c.create_status(
                &team,
                &CreateStatus {
                    name,
                    kind,
                    color,
                    position,
                    // `--review-role` implies the flag, so send no false
                    // beside a role.
                    review: Some(review || review_role.is_some()),
                    review_role,
                },
            )
            .await?,
        ),
        StatusCmd::Update {
            id,
            name,
            color,
            position,
            review,
            review_role,
        } => app.out.ser(
            &c.update_status(
                &id,
                &UpdateStatus {
                    name,
                    color,
                    position,
                    review,
                    review_role,
                },
            )
            .await?,
        ),
        StatusCmd::Delete { id } => app.out.ser(&c.delete_status(&id).await?),
    }
    Ok(())
}
