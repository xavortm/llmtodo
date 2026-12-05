//! Saved views.

use clap::Subcommand;
use llmtodo_api_types::*;

use crate::{App, CliResult};

#[derive(Subcommand)]
pub enum ViewCmd {
    List,
    /// Save the filters of `issue query` under a name.
    Create {
        name: String,
        #[command(flatten)]
        query: super::issue::QueryArgs,
    },
    Update {
        #[arg(value_name = "VIEW")]
        target: String,
        #[arg(long)]
        name: Option<String>,
        /// Replace the saved filters with these.
        #[arg(long)]
        replace_query: bool,
        #[command(flatten)]
        query: super::issue::QueryArgs,
    },
    Delete {
        view: String,
    },
}

pub async fn run(app: &App, cmd: ViewCmd) -> CliResult {
    let c = app.client().await?;
    match cmd {
        ViewCmd::List => app.out.list(
            &c.views().await?,
            &["NAME", "FILTERS"],
            |v| [v.name.clone(), filters(&v.query)],
            "No saved views.",
        ),
        ViewCmd::Create { name, mut query } => {
            query.check_default_project(app, c).await;
            let mut q = query.into_query(app);
            q.limit = None;
            app.out
                .ser(&c.create_view(&CreateView { name, query: q }).await?)
        }
        ViewCmd::Update {
            target,
            name,
            replace_query,
            mut query,
        } => {
            let q = if replace_query {
                query.check_default_project(app, c).await;
                Some(query.into_query(app))
            } else {
                None
            };
            app.out.ser(
                &c.update_view(&target, &UpdateView { name, query: q })
                    .await?,
            )
        }
        ViewCmd::Delete { view } => app.out.ser(&c.delete_view(&view).await?),
    }
    Ok(())
}

/// The filters a view sets, as `key=value` pairs split by `; `, with list
/// values joined by commas. Empty, false and null ones are left out.
fn filters(q: &IssueQuery) -> String {
    let Ok(serde_json::Value::Object(m)) = serde_json::to_value(q) else {
        return "-".into();
    };
    let set: Vec<String> = m
        .into_iter()
        .filter(|(_, v)| match v {
            serde_json::Value::Null | serde_json::Value::Bool(false) => false,
            serde_json::Value::Array(a) => !a.is_empty(),
            serde_json::Value::Object(o) => !o.is_empty(),
            serde_json::Value::String(s) => !s.is_empty(),
            _ => true,
        })
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => format!("{k}={s}"),
            serde_json::Value::Bool(true) => k,
            serde_json::Value::Array(a) => {
                let items: Vec<String> = a
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
                    .collect();
                format!("{k}={}", items.join(","))
            }
            serde_json::Value::Object(o) => {
                let pairs: Vec<String> = o
                    .iter()
                    .map(|(ok, ov)| {
                        format!(
                            "{ok}={}",
                            ov.as_str().map_or_else(|| ov.to_string(), str::to_string)
                        )
                    })
                    .collect();
                format!("{k}={}", pairs.join(","))
            }
            other => format!("{k}={other}"),
        })
        .collect();
    if set.is_empty() {
        "-".into()
    } else {
        set.join("; ")
    }
}
