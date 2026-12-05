//! Documents.

use llmtodo_api_types::*;

use super::j;
use crate::error::{ApiError, ApiResult, OnDuplicate};
use crate::state::Write;
use crate::store::{self, activity, documents, projects, revisions};

use crate::store::backend::Conn;

use super::revisions::apply_body_change;
use crate::db::{new_id, now};
use crate::store::revisions::add_revision;

/// Lists documents. `search` ranks by text match, best first.
pub async fn list(
    c: &mut Conn,
    project: Option<&str>,
    trashed: bool,
    search: Option<&str>,
) -> ApiResult<Vec<Document>> {
    let pid = match project {
        Some(r) => Some(projects::resolve(c, r).await?.id),
        None => None,
    };
    let rows = match search {
        Some(text) => {
            let search = store::issues::Search::text(text)
                .ok_or_else(|| ApiError::bad_request("text search needs at least one word"))?;
            documents::search_documents(c, pid.as_deref(), trashed, &search).await?
        }
        None => documents::documents(c, pid.as_deref(), trashed).await?,
    };
    Ok(rows.iter().map(|d| d.to_api(false)).collect())
}

/// The revisions and the activity of a document.
pub async fn history(c: &mut Conn, r: &str, bodies: bool) -> ApiResult<History> {
    let d = documents::resolve(c, r).await?;
    Ok(History {
        revisions: revisions::revisions(c, "document", &d.id, bodies).await?,
        activity: activity::for_entity(c, &d.id).await?,
    })
}

pub async fn create(w: &mut Write<'_>, req: CreateDocument) -> ApiResult<String> {
    let ctx = w.ctx;

    let p = super::projects::live(w, &req.project).await?;
    let title = llmtodo_core::single_line("document title", &req.title, llmtodo_core::MAX_TITLE)?;
    if title.is_empty() {
        return Err(ApiError::validation("document title is empty"));
    }
    let slug = projects::slugify(req.slug.as_deref().unwrap_or(title));
    if req.slug.is_some() {
        llmtodo_core::single_line("document slug", &slug, llmtodo_core::MAX_NAME)?;
    }
    if slug.is_empty() {
        return Err(ApiError::validation(
            "document slug is empty: give a title or --slug with letters or digits",
        ));
    }
    // A trashed document keeps its slug. Checked before the insert, since
    // Postgres reads nothing more in a transaction after a failed
    // statement (LLM-859).
    if documents::trashed_with_slug(w.c(), &p.id, &slug).await? {
        let doc = format!("{}/{slug}", p.slug);
        return Err(ApiError::conflict(format!(
            "document {doc} is in the trash and holds its slug: restore it with `llmtodo doc restore {doc}`, or pick another slug"
        ))
        .with_details(serde_json::json!({
            "reason": "duplicate",
            "entity": "document",
            "field": "slug",
            "value": slug,
            "trashed": true,
        })));
    }
    let id = new_id();
    let t = now();
    store::documents::insert(
        w.c(),
        &id,
        &p.id,
        &slug,
        title,
        &req.body,
        ctx.actor_id(),
        &t,
    )
    .await
    .on_duplicate(&slug, || {
        format!(
            "project {} already has a document with slug {slug:?}",
            p.slug
        )
    })?;
    add_revision(
        w.c(),
        "document",
        &id,
        1,
        &req.body,
        &ctx.actor_id(),
        ctx.session(),
    )
    .await?;
    w.event(
        EntityType::Document,
        &id,
        None,
        ActivityField::Created,
        None,
        j(format!("{}/{slug}", p.slug)),
    )
    .await?;

    Ok(id)
}

pub async fn update(w: &mut Write<'_>, r: &str, req: UpdateDocument) -> ApiResult<String> {
    let ctx = w.ctx;

    let d = documents::resolve(w.c(), r).await?;
    if d.deleted_at.is_some() {
        return Err(ApiError::validation(
            "document is in the trash; restore it first",
        ));
    }
    super::projects::live(w, &d.project_id).await?;
    let mut changed = false;
    if let Some(title) = req.title.as_deref() {
        let title = llmtodo_core::single_line("document title", title, llmtodo_core::MAX_TITLE)?;
        if title.is_empty() {
            return Err(ApiError::validation("document title is empty"));
        }
        if title != d.title {
            store::documents::set_title(w.c(), title, &d.id).await?;
            w.event(
                EntityType::Document,
                &d.id,
                None,
                ActivityField::Title,
                j(&d.title),
                j(title),
            )
            .await?;
            changed = true;
        }
    }
    if !req.body.is_empty() {
        let next = apply_body_change(&d.body, d.version, &req.body)?;
        if next != d.body {
            let v = d.version + 1;
            store::documents::set_body(w.c(), &next, v, &d.id).await?;
            add_revision(
                w.c(),
                "document",
                &d.id,
                v,
                &next,
                &ctx.actor_id(),
                ctx.session(),
            )
            .await?;
            w.event(
                EntityType::Document,
                &d.id,
                None,
                ActivityField::Body,
                j(d.version),
                j(v),
            )
            .await?;
            changed = true;
        }
    }
    if changed {
        store::documents::touch(w.c(), &d.id).await?;
    }

    Ok(d.id)
}

pub async fn delete(w: &mut Write<'_>, r: &str) -> ApiResult<String> {
    let d = documents::resolve(w.c(), r).await?;
    store::documents::trash(w.c(), &d.id).await?;
    w.event(
        EntityType::Document,
        &d.id,
        None,
        ActivityField::Deleted,
        None,
        None,
    )
    .await?;

    Ok(d.id)
}

pub async fn restore(w: &mut Write<'_>, r: &str, req: RestoreRequest) -> ApiResult<String> {
    let ctx = w.ctx;

    let d = documents::resolve(w.c(), r).await?;
    // A document comes back, or changes, only in a live project (LLM-859).
    super::projects::live(w, &d.project_id).await?;
    match req.revision {
        None => {
            if d.deleted_at.is_none() {
                return Err(ApiError::validation("document is not in the trash"));
            }
            store::documents::untrash(w.c(), &d.id).await?;
            w.event(
                EntityType::Document,
                &d.id,
                None,
                ActivityField::Restored,
                None,
                None,
            )
            .await?;
        }
        Some(v) => {
            let body = revisions::revision_body(w.c(), "document", &d.id, v).await?;
            if body != d.body {
                let nv = d.version + 1;
                store::documents::restore_body(w.c(), &body, nv, &d.id).await?;
                add_revision(
                    w.c(),
                    "document",
                    &d.id,
                    nv,
                    &body,
                    &ctx.actor_id(),
                    ctx.session(),
                )
                .await?;
                w.event(
                    EntityType::Document,
                    &d.id,
                    None,
                    ActivityField::Body,
                    j(d.version),
                    j(nv),
                )
                .await?;
            }
        }
    }

    Ok(d.id)
}
