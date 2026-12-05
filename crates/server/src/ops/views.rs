//! Saved views.

use llmtodo_api_types::*;
use serde_json::json;

use crate::db::{new_id, now};
use crate::error::{ApiError, ApiResult, OnDuplicate};
use crate::state::Write;
use crate::store::{self, views};

/// The query a view stores. A view does not start from another view: it
/// would hide that view's filters, and a view could name itself (LLM-863).
/// Its filters are checked as a query checks them, so a typo in a status
/// or label fails now, not each time the view runs.
async fn view_query(w: &mut Write<'_>, mut q: IssueQuery) -> ApiResult<IssueQuery> {
    if let Some(v) = &q.view {
        return Err(ApiError::bad_request(format!(
            "a view cannot start from another view ({v}); give its filters instead"
        )));
    }
    // A view stores filters, not a page: the CLI drops the limit too.
    q.cursor = None;
    q.limit = None;
    let actor = w.ctx.actor.clone();
    store::issues::check_filters(w.c(), &actor, &q).await?;
    Ok(q)
}

fn view_clash(name: &str) -> String {
    format!("a view named {name:?} already exists")
}

pub async fn create(w: &mut Write<'_>, req: CreateView) -> ApiResult<String> {
    let name = llmtodo_core::single_line("view name", &req.name, llmtodo_core::MAX_NAME)?;
    if name.is_empty() {
        return Err(ApiError::validation("view name is empty"));
    }

    let query = view_query(w, req.query).await?;
    let id = new_id();
    let t = now();
    store::views::insert(w.c(), &id, name, serde_json::to_string(&query)?, &t)
        .await
        .on_duplicate(name, || view_clash(name))?;
    w.event(
        EntityType::View,
        &id,
        None,
        ActivityField::Created,
        None,
        Some(json!(name)),
    )
    .await?;

    Ok(id)
}

pub async fn update(w: &mut Write<'_>, r: &str, req: UpdateView) -> ApiResult<String> {
    let v = views::row(w.c(), r).await?;
    if let Some(name) = req.name.as_deref() {
        let name = llmtodo_core::single_line("view name", name, llmtodo_core::MAX_NAME)?;
        if name.is_empty() {
            return Err(ApiError::validation("view name is empty"));
        }
        store::views::set_name(w.c(), name, &v.id)
            .await
            .on_duplicate(name, || view_clash(name))?;
    }
    if let Some(q) = req.query {
        let q = view_query(w, q).await?;
        store::views::set_query(w.c(), serde_json::to_string(&q)?, &v.id).await?;
    }
    store::views::touch(w.c(), &v.id).await?;
    w.event(
        EntityType::View,
        &v.id,
        None,
        ActivityField::Updated,
        None,
        None,
    )
    .await?;

    Ok(v.id)
}

pub async fn delete(w: &mut Write<'_>, r: &str) -> ApiResult<String> {
    let v = views::row(w.c(), r).await?;
    store::views::delete(w.c(), &v.id).await?;
    w.event(
        EntityType::View,
        &v.id,
        None,
        ActivityField::Deleted,
        Some(json!(v.name)),
        None,
    )
    .await?;

    Ok(v.id)
}
