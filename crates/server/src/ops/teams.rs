//! Teams and their statuses.

use llmtodo_api_types::*;

use super::j;
use crate::error::{ApiError, ApiResult, OnDuplicate};
use crate::state::Write;
use crate::store::{self, teams};

use super::check_color;
use crate::db::new_id;

pub async fn create(w: &mut Write<'_>, req: CreateTeam) -> ApiResult<String> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    let key = llmtodo_core::normalize_team_key(&req.key)
        .map_err(|e| ApiError::validation(e.to_string()))?;
    // Checked here, not in the store: the Linear import shares the store's
    // create and keeps Linear's names as they are.
    let name = llmtodo_core::single_line("team name", &req.name, llmtodo_core::MAX_NAME)?;
    if name.is_empty() {
        return Err(ApiError::validation("team name is empty"));
    }
    let id = teams::create(w.c(), &key, name, None)
        .await
        .on_duplicate(&key, || format!("a team with key {key:?} already exists"))?;
    w.event(
        EntityType::Team,
        &id,
        None,
        ActivityField::Created,
        None,
        j(&key),
    )
    .await?;

    Ok(id)
}

pub async fn update(w: &mut Write<'_>, r: &str, req: UpdateTeam) -> ApiResult<String> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    let t = teams::team_row(w.c(), r).await?;
    if let Some(name) = req.name.as_deref() {
        let name = llmtodo_core::single_line("team name", name, llmtodo_core::MAX_NAME)?;
        if name.is_empty() {
            return Err(ApiError::validation("team name is empty"));
        }
        store::teams::set_name(w.c(), name, &t.id).await?;
        w.event(
            EntityType::Team,
            &t.id,
            None,
            ActivityField::Name,
            j(&t.name),
            j(name),
        )
        .await?;
    }
    for (column, field, value) in [
        (
            "pr_open_status_id",
            ActivityField::PrOpenStatus,
            &req.pr_open_status,
        ),
        (
            "pr_merged_status_id",
            ActivityField::PrMergedStatus,
            &req.pr_merged_status,
        ),
    ] {
        if let Some(v) = value {
            let sid = if v.trim().is_empty() {
                None
            } else {
                Some(teams::status_by_name(w.c(), &t.id, v).await?.id)
            };
            store::teams::set_pr_status(w.c(), column, sid, &t.id).await?;
            w.event(EntityType::Team, &t.id, None, field, None, j(v))
                .await?;
        }
    }

    Ok(t.id)
}

pub async fn create_status(w: &mut Write<'_>, r: &str, req: CreateStatus) -> ApiResult<String> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    let t = teams::team_row(w.c(), r).await?;
    let name = llmtodo_core::single_line("status name", &req.name, llmtodo_core::MAX_NAME)?;
    if name.is_empty() {
        return Err(ApiError::validation("status name is empty"));
    }
    let color = check_color(req.color.as_deref().unwrap_or("#95a2b3"))?;
    let pos = match req.position {
        Some(p) => p,
        None => store::teams::next_status_position(w.c(), &t.id).await?,
    };
    let id = new_id();
    check_review_flags(req.review, req.review_role)?;
    let review = req.review.unwrap_or(false) || req.review_role.is_some();
    let review_role = review.then(|| req.review_role.unwrap_or(ReviewRole::Owner));
    if let Some(role) = review_role {
        check_review_status(w, &t.id, None, name, req.kind, role).await?;
    }
    store::teams::insert_status(
        w.c(),
        &id,
        &t.id,
        name,
        req.kind.as_str(),
        &color,
        pos,
        review,
        review_role,
    )
    .await
    .on_duplicate(name, || status_clash(&t.key, name))?;
    w.event(
        EntityType::Status,
        &id,
        None,
        ActivityField::Created,
        None,
        j(name),
    )
    .await?;

    Ok(id)
}

fn status_clash(team: &str, name: &str) -> String {
    format!("team {team} already has a status named {name:?}")
}

/// A review status must be a started status, and a team has at most one
/// status with the agent review role, so a move to the reviewer has one
/// place to go (LLM-861). Several owner statuses stay allowed: a pass goes
/// to the first one, and a new team's In Review is an owner status until
/// the owner adds User review and gives In Review the agent role. `id` is
/// the status being changed, which may keep its own role.
async fn check_review_status(
    w: &mut Write<'_>,
    team_id: &str,
    id: Option<&str>,
    name: &str,
    kind: StatusType,
    role: ReviewRole,
) -> ApiResult<()> {
    if kind != StatusType::Started {
        return Err(ApiError::validation(format!(
            "status {name:?} is {}: only a started status can be a review status",
            kind.as_str()
        ))
        .with_details(serde_json::json!({ "reason": "review_needs_started" })));
    }
    if role != ReviewRole::Agent {
        return Ok(());
    }
    let taken = teams::statuses(w.c(), Some(team_id))
        .await?
        .into_iter()
        .find(|s| Some(s.id.as_str()) != id && s.role() == Some(role));
    if let Some(other) = taken {
        return Err(ApiError::validation(
            format!(
                "status {:?} already has the agent review role, and a team has one reviewer-agent status. Give that status the owner role, or clear its review flag, first",
                other.name
            ),
        )
        .with_details(serde_json::json!({ "reason": "review_role_taken", "status": other.name })));
    }
    Ok(())
}

/// A role makes a status a review status, so `review: false` with a role
/// contradicts itself.
fn check_review_flags(review: Option<bool>, role: Option<ReviewRole>) -> ApiResult<()> {
    if review == Some(false) && role.is_some() {
        return Err(ApiError::validation(
            "review_role needs a review status: drop review false or the role",
        ));
    }
    Ok(())
}

pub async fn update_status(w: &mut Write<'_>, id: &str, req: UpdateStatus) -> ApiResult<()> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    let s = teams::status_by_id(w.c(), id).await?;
    check_review_flags(req.review, req.review_role)?;
    if let Some(name) = req.name.as_deref() {
        let name = llmtodo_core::single_line("status name", name, llmtodo_core::MAX_NAME)?;
        if name.is_empty() {
            return Err(ApiError::validation("status name is empty"));
        }
        store::teams::set_status_name(w.c(), name, id)
            .await
            .on_duplicate(name, || status_clash(&s.team_key, name))?;
        w.event(
            EntityType::Status,
            id,
            None,
            ActivityField::Name,
            j(&s.name),
            j(name),
        )
        .await?;
    }
    if let Some(color) = &req.color {
        let color = check_color(color)?;
        store::teams::set_status_color(w.c(), &color, id).await?;
    }
    if let Some(p) = req.position {
        store::teams::set_status_position(w.c(), p, id).await?;
    }
    // Setting a role also sets the review flag. A review status always
    // stores its role, `owner` unless told otherwise; a status that is not
    // a review status stores none.
    let review = if req.review_role.is_some() {
        true
    } else {
        req.review.unwrap_or(s.review)
    };
    let role = review.then(|| req.review_role.or(s.role()).unwrap_or(ReviewRole::Owner));
    // Only a change to the review flag or role is checked, so a status
    // stored before LLM-861 can still be renamed or recolored.
    if let Some(r) = role
        && (role != s.role() || !s.review)
    {
        // The name this request gives it, when it renames the status too.
        let name = req.name.as_deref().map(str::trim).unwrap_or(&s.name);
        check_review_status(w, &s.team_id, Some(id), name, s.kind(), r).await?;
    }
    if role != s.role() || (review && s.review_role.is_none()) {
        store::teams::set_status_review_role(w.c(), role, id).await?;
    }
    if role != s.role() {
        w.event(
            EntityType::Status,
            id,
            None,
            ActivityField::ReviewRole,
            j(s.role()),
            j(role),
        )
        .await?;
    }
    if review != s.review {
        store::teams::set_status_review(w.c(), review, id).await?;
        w.event(
            EntityType::Status,
            id,
            None,
            ActivityField::Review,
            j(s.review),
            j(review),
        )
        .await?;
        if review {
            super::claims::end_review_claims(w, Some(id)).await?;
        }
    }

    Ok(())
}

pub async fn delete_status(w: &mut Write<'_>, id: &str) -> ApiResult<()> {
    // Statuses, teams and the default team are cached per write.
    w.catalog_changed();
    let s = teams::status_by_id(w.c(), id).await?;
    let used: i64 = store::teams::count_issues_with_status(w.c(), id).await?;
    if used > 0 {
        return Err(ApiError::validation(format!(
            "status {:?} is used by {used} issues (trash included); move them first",
            s.name
        )));
    }
    // A team's PR statuses point at a status by ID. Deleting one would
    // quietly turn off the PR move (LLM-861).
    let t = teams::team_row(w.c(), &s.team_id).await?;
    for (sid, what, flag) in [
        (&t.pr_open_status_id, "PR-open", "--pr-open-status"),
        (&t.pr_merged_status_id, "PR-merged", "--pr-merged-status"),
    ] {
        if sid.as_deref() == Some(id) {
            return Err(ApiError::validation(
                format!(
                    "status {:?} is team {}'s {what} status; pick another with `llmtodo team update {} {flag} <STATUS>`, or turn it off with `{flag} none`, first",
                    s.name, t.key, t.key
                ),
            )
            .with_details(serde_json::json!({ "reason": "pr_status_in_use" })));
        }
    }
    store::teams::delete_status(w.c(), id).await?;
    w.event(
        EntityType::Status,
        id,
        None,
        ActivityField::Deleted,
        j(&s.name),
        None,
    )
    .await?;

    Ok(())
}
