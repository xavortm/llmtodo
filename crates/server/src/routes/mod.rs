pub mod activity;
pub mod actors;
pub mod analyzing;
pub mod attachments;
pub mod claims;
pub mod comments;
pub mod documents;
pub mod github;
pub mod import;
pub mod issues;
pub mod labels;
pub mod live;
pub mod outbox;
pub mod projects;
pub mod prune;
pub mod questions;
pub mod relations;
pub mod reviews;
pub mod server;
pub mod sessions;
pub mod settings;
pub mod sync;
pub mod teams;
pub mod usage;
pub mod views;

use axum::Router;
use axum::extract::Request;
use axum::handler::Handler;
use axum::http::{HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use llmtodo_api_types::routes::{Endpoint, Method, ROUTES, ep};
use llmtodo_api_types::{ErrorCode, IssueDetail, USAGE_HEADER, VERSION, VERSION_HEADER};

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store;

/// The response most issue writes return.
async fn issue_detail(st: &AppState, id: &str) -> ApiResult<axum::Json<IssueDetail>> {
    issue_detail_with(st, id, None).await
}

/// [`issue_detail`] after a write, with the statuses and actors the write
/// loaded, which saves a round trip on a shared database (LLM-469).
async fn issue_detail_with(
    st: &AppState,
    id: &str,
    catalog: Option<std::sync::Arc<crate::state::Catalog>>,
) -> ApiResult<axum::Json<IssueDetail>> {
    let mut c = st.pool().acquire().await?;
    let lookup = catalog.as_ref().map(|c| &c.lookup);
    Ok(axum::Json(
        store::issue_detail::load_with(&mut c, id, lookup).await?,
    ))
}

/// Every handler, keyed by its endpoint type.
fn handlers() -> Vec<(Method, &'static str, MethodRouter<AppState>)> {
    vec![
        on::<ep::Health, _>(server::health),
        on::<ep::StopServer, _>(server::stop),
        on::<ep::Backup, _>(server::backup),
        on::<ep::Settings, _>(settings::get_settings),
        on::<ep::UpdateSettings, _>(settings::update_settings),
        on::<ep::Actors, _>(actors::list_actors),
        on::<ep::Me, _>(actors::me),
        on::<ep::Teams, _>(teams::list_teams),
        on::<ep::CreateTeam, _>(teams::create_team),
        on::<ep::Team, _>(teams::view_team),
        on::<ep::UpdateTeam, _>(teams::update_team),
        on::<ep::CreateStatus, _>(teams::create_status),
        on::<ep::UpdateStatus, _>(teams::update_status),
        on::<ep::DeleteStatus, _>(teams::delete_status),
        on::<ep::Labels, _>(labels::list_labels),
        on::<ep::CreateLabel, _>(labels::create_label),
        on::<ep::UpdateLabel, _>(labels::update_label),
        on::<ep::DeleteLabel, _>(labels::delete_label),
        on::<ep::Projects, _>(projects::list_projects),
        on::<ep::CreateProject, _>(projects::create_project),
        on::<ep::SetProjectOrder, _>(projects::set_project_order),
        on::<ep::Project, _>(projects::view_project),
        on::<ep::UpdateProject, _>(projects::update_project),
        on::<ep::DeleteProject, _>(projects::delete_project),
        on::<ep::RestoreProject, _>(projects::restore_project),
        on::<ep::LinkRepo, _>(projects::link_repo),
        on::<ep::UnlinkRepo, _>(projects::unlink_repo),
        on::<ep::Milestones, _>(projects::list_milestones),
        on::<ep::CreateMilestone, _>(projects::create_milestone),
        on::<ep::UpdateMilestone, _>(projects::update_milestone),
        on::<ep::DeleteMilestone, _>(projects::delete_milestone),
        on::<ep::Documents, _>(documents::list_documents),
        on::<ep::CreateDocument, _>(documents::create_document),
        on::<ep::Document, _>(documents::view_document),
        on::<ep::UpdateDocument, _>(documents::update_document),
        on::<ep::DeleteDocument, _>(documents::delete_document),
        on::<ep::DocumentHistory, _>(documents::document_history),
        on::<ep::RestoreDocument, _>(documents::restore_document),
        on::<ep::QueryIssues, _>(issues::query),
        on::<ep::QueryIssueIds, _>(issues::query_ids),
        on::<ep::Frontier, _>(issues::frontier),
        with_images(on::<ep::CreateIssue, _>(issues::create)),
        on::<ep::Issue, _>(issues::view),
        on::<ep::UpdateIssue, _>(issues::update),
        on::<ep::DeleteIssue, _>(issues::delete),
        on::<ep::RestoreIssue, _>(issues::restore),
        on::<ep::IssueHistory, _>(issues::history),
        on::<ep::Deps, _>(issues::deps),
        on::<ep::Claim, _>(claims::claim),
        on::<ep::Release, _>(claims::release),
        on::<ep::Review, _>(reviews::state),
        on::<ep::SubmitReview, _>(reviews::submit),
        on::<ep::SubmitReviews, _>(reviews::submit_many),
        on::<ep::Analyze, _>(analyzing::analyze),
        on::<ep::Questions, _>(questions::list),
        on::<ep::UndoAnswer, _>(questions::undo_answer),
        on::<ep::AddComment, _>(comments::add),
        on::<ep::UpdateComment, _>(comments::update),
        on::<ep::DeleteComment, _>(comments::delete),
        on::<ep::Order, _>(issues::order),
        on::<ep::SetOrder, _>(issues::set_order),
        on::<ep::AddRelation, _>(relations::add_relation),
        on::<ep::RemoveRelation, _>(relations::remove_relation),
        on::<ep::Attach, _>(attachments::attach),
        with_images(on::<ep::AttachImage, _>(attachments::attach_image)),
        on::<ep::Detach, _>(attachments::detach),
        on::<ep::Session, _>(sessions::show_session),
        on::<ep::AddSessionNote, _>(sessions::add_session_note),
        on::<ep::Usage, _>(usage::usage),
        on::<ep::Activity, _>(activity::list_activity),
        on::<ep::Ws, _>(live::ws),
        on::<ep::Views, _>(views::list_views),
        on::<ep::CreateView, _>(views::create_view),
        on::<ep::UpdateView, _>(views::update_view),
        on::<ep::DeleteView, _>(views::delete_view),
        on::<ep::SyncStatus, _>(sync::status),
        on::<ep::SyncPush, _>(sync::push),
        on::<ep::SyncPull, _>(sync::pull),
        on::<ep::GithubStatus, _>(github::status),
        on::<ep::GithubSync, _>(github::sync_now),
        on::<ep::ImportLinear, _>(import::linear),
        on::<ep::File, _>(import::file),
        on::<ep::Outbox, _>(outbox::list),
        on::<ep::DropOutbox, _>(outbox::drop_row),
        on::<ep::Prune, _>(prune::prune),
    ]
}

/// Mounts `h` at the method and path of endpoint `E`.
fn on<E: Endpoint, T: 'static>(
    h: impl Handler<T, AppState>,
) -> (Method, &'static str, MethodRouter<AppState>) {
    let m = match E::METHOD {
        Method::Get => get(h),
        Method::Post => post(h),
        Method::Put => put(h),
        Method::Patch => patch(h),
        Method::Delete => delete(h),
    };
    (E::METHOD, E::PATH, m)
}

/// Lets a route read a body with images in it. The other routes keep axum's
/// limit of 2 MB.
fn with_images(
    (method, path, h): (Method, &'static str, MethodRouter<AppState>),
) -> (Method, &'static str, MethodRouter<AppState>) {
    let limit = axum::extract::DefaultBodyLimit::max(crate::offline::BODY_LIMIT);
    (method, path, h.layer(limit))
}

pub fn router(state: AppState) -> Router {
    let hs = handlers();
    // The route table and the handlers must agree, so the CLI coverage test
    // and `llmtodo schema` describe what the server really serves.
    for r in ROUTES {
        assert!(
            hs.iter().any(|(m, p, _)| *m == r.method && *p == r.path),
            "route table entry has no handler: {} {}",
            r.method.as_str(),
            r.path
        );
    }
    for (m, p, _) in &hs {
        assert!(
            ROUTES.iter().any(|r| r.method == *m && r.path == *p),
            "handler missing from the route table: {} {p}",
            m.as_str()
        );
    }
    let mut router: Router<AppState> = Router::new();
    let mut merged: std::collections::BTreeMap<&str, MethodRouter<AppState>> =
        std::collections::BTreeMap::new();
    for (_, path, h) in hs {
        let entry = merged.remove(path);
        merged.insert(
            path,
            match entry {
                Some(prev) => prev.merge(h),
                None => h,
            },
        );
    }
    for (path, h) in merged {
        router = router.route(path, h);
    }
    router
        .fallback(|| async {
            ApiError::new(
                ErrorCode::NotFound,
                "no such endpoint; see `llmtodo schema`",
            )
        })
        // Innermost, so the other layers still shape the 500.
        .layer(middleware::from_fn(catch_panic))
        .layer(middleware::from_fn_with_state(state.clone(), record_route))
        .layer(middleware::from_fn_with_state(state.clone(), offline))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            name_lost_database,
        ))
        .layer(middleware::from_fn(guard))
        .with_state(state)
}

/// Turns a panic in a handler into a 500 with the JSON error shape, so a
/// client sees the server's error instead of a dropped connection, which it
/// would report as an unreachable server (LLM-840).
async fn catch_panic(req: Request, next: Next) -> Response {
    use futures_util::FutureExt;
    match std::panic::AssertUnwindSafe(next.run(req))
        .catch_unwind()
        .await
    {
        Ok(res) => res,
        Err(panic) => {
            let what = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            ApiError::internal(format!(
                "the server hit a bug and dropped this request: {what}"
            ))
            .into_response()
        }
    }
}

/// Adds the request's route to `route_log` while a test records.
async fn record_route(
    axum::extract::State(st): axum::extract::State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(log) = st.route_log.lock().unwrap().as_mut()
        && let Some(path) = req.extensions().get::<axum::extract::MatchedPath>()
    {
        log.push(format!("{} {}", req.method(), path.as_str()));
    }
    next.run(req).await
}

/// Offline mode on a shared database (LLM-471): see `offline::layer`.
async fn offline(
    axum::extract::State(st): axum::extract::State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    crate::offline::layer(st, req, next).await
}

/// Names the shared database's host in a lost-database error, so the CLI
/// and the app can say which one (LLM-470). The SQLite file has no host and
/// no network, so on SQLite the same error is an internal one.
async fn name_lost_database(
    axum::extract::State(st): axum::extract::State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let res = next.run(req).await;
    let Some(lost) = res
        .extensions()
        .get::<crate::error::LostDatabase>()
        .cloned()
    else {
        return res;
    };
    match &st.database_host {
        None => ApiError::internal(format!("database error: {}", lost.reason)).into_response(),
        Some(host) => {
            let mut res = ApiError::new(
                ErrorCode::DatabaseUnreachable,
                format!("Shared database unreachable at {host}: {}", lost.reason),
            )
            .with_details(serde_json::json!({ "database_host": host, "reason": lost.reason }))
            .into_response();
            // The new response must not be named again.
            res.extensions_mut().remove::<crate::error::LostDatabase>();
            res
        }
    }
}

/// Rejects requests a web page could make, and stamps the version header.
async fn guard(req: Request, next: Next) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| {
            let name = h.rsplit_once(':').map_or(h, |(n, port)| {
                if port.bytes().all(|b| b.is_ascii_digit()) {
                    n
                } else {
                    h
                }
            });
            matches!(name, "127.0.0.1" | "localhost" | "[::1]")
        })
        .unwrap_or(false);
    if !host_ok {
        return ApiError::forbidden("requests must use Host 127.0.0.1 or localhost")
            .into_response();
    }
    if req.headers().contains_key(header::ORIGIN) {
        return ApiError::forbidden("browser requests are not allowed").into_response();
    }
    let note = crate::state::UsageNote::default();
    let mut req = req;
    req.extensions_mut().insert(note.clone());
    let mut res = next.run(req).await;
    res.headers_mut()
        .insert(VERSION_HEADER, HeaderValue::from_static(VERSION));
    if let Some(answer) = note.get() {
        res.headers_mut()
            .insert(USAGE_HEADER, HeaderValue::from_static(answer));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    /// LLM-840: a handler that panics answers 500 with the JSON error shape.
    #[tokio::test]
    async fn a_panic_answers_with_a_json_error() {
        let app: Router = Router::new()
            .route(
                "/boom",
                get(|| async {
                    let n: Vec<u64> = Vec::new();
                    n[3].to_string()
                }),
            )
            .layer(middleware::from_fn(catch_panic));
        let req = Request::builder()
            .uri("/boom")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), 500);
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["code"], "internal", "{v}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains("index out of bounds"), "{message}");
    }
}
