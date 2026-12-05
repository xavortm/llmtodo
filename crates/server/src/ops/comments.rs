//! Comments on issues.

use llmtodo_api_types::*;

use super::issues::touch_updated;
use super::j;
use crate::db::{new_id, now};
use crate::error::{ApiError, ApiResult};
use crate::state::Write;
use crate::store::revisions::add_revision;
use crate::store::{self, comments, issues};

pub async fn add(w: &mut Write<'_>, r: &str, req: CreateComment) -> ApiResult<String> {
    let ctx = w.ctx;
    if req.body.trim().is_empty() {
        return Err(ApiError::validation("comment body is empty"));
    }

    let row = issues::resolve_live(w.c(), r).await?;
    let parent = match req.parent_id.map(|p| p.to_string()) {
        Some(p) => check_parent(w, &row, p).await?,
        None => None,
    };
    let id = new_id();
    let t = now();
    store::comments::insert(w.c(), &id, &row.id, parent, ctx.actor_id(), &req.body, &t).await?;
    add_revision(
        w.c(),
        "comment",
        &id,
        1,
        &req.body,
        &ctx.actor_id(),
        ctx.session(),
    )
    .await?;
    w.event(
        EntityType::Comment,
        &id,
        Some(&row.id),
        ActivityField::CommentAdded,
        None,
        None,
    )
    .await?;
    touch_updated(w, &row.id).await?;

    Ok(id)
}

/// A reply's parent must be a live comment on the same issue (LLM-858).
/// Offline replay keeps the reply, at the top level, when its parent was
/// deleted in the meantime, as a delete does with replies it finds.
async fn check_parent(
    w: &mut Write<'_>,
    row: &issues::IssueRow,
    parent: String,
) -> ApiResult<Option<String>> {
    match comments::live_issue_of(w.c(), &parent).await? {
        Some(issue) if issue == row.id => Ok(Some(parent)),
        Some(_) => Err(ApiError::validation(format!(
            "comment {parent} is on another issue, not {}; a reply goes on its parent's issue",
            row.key
        ))
        .with_details(serde_json::json!({ "field": "parent_id", "reason": "other_issue" }))),
        // A reply queued offline to a comment deleted meanwhile lands at
        // the top level. A parent the database never had, such as one
        // written offline that replayed with a new ID, is refused, so the
        // outbox shows the failure.
        None if crate::offline::replaying() && comments::exists(w.c(), &parent).await? => Ok(None),
        None => Err(ApiError::validation(format!(
            "comment {parent} does not exist or is deleted, so it cannot take a reply"
        ))
        .with_details(serde_json::json!({ "field": "parent_id", "reason": "deleted" }))),
    }
}

pub async fn update(w: &mut Write<'_>, id: &str, req: UpdateComment) -> ApiResult<()> {
    let ctx = w.ctx;
    if req.body.trim().is_empty() {
        return Err(ApiError::validation("comment body is empty"));
    }

    let (issue_id, cur) = comments::comment_by_id(w.c(), id).await?;
    if cur.body != req.body {
        let v = cur.version + 1;
        store::comments::update_body(w.c(), &req.body, v, id).await?;
        add_revision(
            w.c(),
            "comment",
            id,
            v,
            &req.body,
            &ctx.actor_id(),
            ctx.session(),
        )
        .await?;
        w.event(
            EntityType::Comment,
            id,
            Some(&issue_id),
            ActivityField::CommentEdited,
            j(cur.version),
            j(v),
        )
        .await?;
    }

    Ok(())
}

pub async fn delete(w: &mut Write<'_>, id: &str) -> ApiResult<()> {
    let (issue_id, _) = comments::comment_by_id(w.c(), id).await?;
    store::comments::soft_delete(w.c(), id).await?;
    // Its replies stay, as top-level comments (LLM-858).
    store::comments::detach_replies(w.c(), id).await?;
    w.event(
        EntityType::Comment,
        id,
        Some(&issue_id),
        ActivityField::CommentDeleted,
        None,
        None,
    )
    .await?;

    Ok(())
}
