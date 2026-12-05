//! Issue rules: create, update, trash and restore, status changes, and
//! the reads that carry a rule.

use std::collections::BTreeSet;

use crate::store::backend::Conn;
use llmtodo_api_types::*;
use serde_json::json;

use super::analyzing::end_analyzing;
use super::attachments::attach;
use super::claims::{end_claim, live_claim};
use super::j;
use super::relations;
use super::revisions::apply_body_change;
use crate::db::{new_id, now};
use crate::error::{ApiError, ApiResult};
use crate::state::Write;
use crate::store::issues::{self, IssueRow};
use crate::store::revisions::{self, add_revision};
use crate::store::{self, activity, actors, deps, issue_detail, labels, projects, teams};

/// Runs an issue query. A saved view named in `q` gives the base filters.
/// The statuses and actors load beside the page query, and the first page
/// counts its matches in the same statement, so a page costs two round
/// trips after its filters resolve (LLM-651).
pub async fn query(c: &mut Conn, actor: &Actor, q: IssueQuery) -> ApiResult<Page<Issue>> {
    let ((q, found), lookup) = issues::Lookup::beside(c, async |c: &mut Conn| {
        issues::check_request(c, &q).await?;
        let q = with_view(c, q).await?;
        let found = issues::query(c, actor, &q).await?;
        Ok((q, found))
    })
    .await?;
    let ids: Vec<String> = found.items.iter().map(|(id, _)| id.clone()).collect();
    let mut items = issues::load_with(c, &ids, q.include_description, &lookup).await?;
    for (item, (_, score)) in items.iter_mut().zip(found.items.iter()) {
        item.score = *score;
    }
    Ok(Page {
        items,
        next_cursor: found.next,
        total: found.total,
    })
}

/// The IDs of every issue a query matches, with no paging. The app keeps a
/// saved view exact with it, and reads no full issues to do so.
pub async fn query_ids(c: &mut Conn, actor: &Actor, q: IssueQuery) -> ApiResult<Vec<IssueId>> {
    // This answer has no pages, so a limit means nothing here.
    let q = IssueQuery { limit: None, ..q };
    issues::check_request(c, &q).await?;
    let q = with_view(c, q).await?;
    let ids = issues::query_ids(c, actor, &q).await?;
    Ok(ids.iter().map(|id| crate::db::parse_uuid(id)).collect())
}

/// Puts the saved view named in `q` under its other filters.
async fn with_view(c: &mut Conn, mut q: IssueQuery) -> ApiResult<IssueQuery> {
    let Some(name) = q.view.take() else {
        return Ok(q);
    };
    let stored = store::views::stored_query(c, &name)
        .await?
        .ok_or_else(|| ApiError::not_found("view", &name))?;
    let base: IssueQuery = serde_json::from_str(&stored)?;
    Ok(merge_query(base, q))
}

/// The open, unblocked issues under a root issue or inside a project.
pub async fn frontier(c: &mut Conn, q: &FrontierQuery) -> ApiResult<Vec<Issue>> {
    let (ids, lookup) = issues::Lookup::beside(c, async |c: &mut Conn| {
        let root = match &q.issue {
            Some(r) => Some(issues::resolve_live(c, r).await?.id),
            None => None,
        };
        let project = match &q.project {
            Some(p) => Some(projects::resolve(c, p).await?.id),
            None => None,
        };
        issues::frontier(
            c,
            root.as_deref(),
            project.as_deref(),
            q.depth.unwrap_or(1),
            q.for_executor.as_ref(),
        )
        .await
    })
    .await?;
    issues::load_with(c, &ids, q.include_description, &lookup).await
}

/// The full detail of an issue by key, alias or ID.
pub async fn view(c: &mut Conn, r: &str) -> ApiResult<IssueDetail> {
    // The statuses and actors load beside the key lookup (LLM-651).
    let (id, lookup) =
        issues::Lookup::beside(c, async |c: &mut Conn| issues::resolve_id(c, r).await).await?;
    issue_detail::load_with(c, &id, Some(&lookup)).await
}

/// The dependency tree of an issue.
pub async fn deps(c: &mut Conn, r: &str, open: bool) -> ApiResult<DepNode> {
    let id = issues::resolve_id(c, r).await?;
    deps::tree(c, &id, open).await
}

/// The description revisions and the activity of an issue.
pub async fn history(c: &mut Conn, r: &str, bodies: bool) -> ApiResult<History> {
    let id = issues::resolve_id(c, r).await?;
    let actors = actors::all(c).await?;
    // On Postgres, outside a transaction, the two reads run at once on
    // their own connections, as an issue's detail does (LLM-644).
    let (revisions, activity) = match c.read_pool() {
        Some(pool) => {
            let c = || async { pool.acquire().await.map_err(crate::error::ApiError::from) };
            tokio::try_join!(
                async {
                    revisions::revisions_with(&mut c().await?, "issue", &id, bodies, &actors).await
                },
                async { activity::for_issue_with(&mut c().await?, &id, &actors).await },
            )?
        }
        None => (
            revisions::revisions_with(c, "issue", &id, bodies, &actors).await?,
            activity::for_issue_with(c, &id, &actors).await?,
        ),
    };
    Ok(History {
        revisions,
        activity,
    })
}

/// Creates an issue inside a write. `forced_number` is for the Linear
/// import, which keeps the original keys.
pub async fn create(
    w: &mut Write<'_>,
    req: CreateIssue,
    forced_number: Option<i64>,
) -> ApiResult<String> {
    let ctx = w.ctx;
    let title =
        llmtodo_core::single_line("title", &req.title, llmtodo_core::MAX_TITLE)?.to_string();
    if title.is_empty() {
        return Err(ApiError::validation("title is empty"));
    }
    let team = match &req.team {
        Some(t) => w.team(t).await?,
        None => w.default_team().await?,
    };
    let status = match &req.status {
        Some(s) => w.status_by_name(&team.id, s).await?,
        None => match w.first_of_type(&team.id, StatusType::Unstarted).await? {
            Some(s) => s,
            None => w
                .team_statuses(&team.id)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| ApiError::validation("team has no statuses"))?,
        },
    };
    if status.review
        && let Some(e) = super::reviews::section_missing(None, &req.description)
    {
        return Err(e);
    }
    // The same rule as a status change (LLM-862): a duplicate names its
    // original. The relation is added below, after the insert.
    // A create queued offline before this rule still replays.
    if is_duplicate_status(&status)
        && !crate::offline::replaying()
        && req
            .relations
            .get(&RelationInput::Duplicate)
            .is_none_or(|keys| keys.iter().all(|k| k.trim().is_empty()))
    {
        return Err(ApiError::validation(
            "The new issue cannot start as a duplicate without its original. Send a duplicate relation with it (`--duplicate-of <KEY>` in the CLI), or create it in another status first, then run `llmtodo issue relation add <NEW KEY> duplicate <KEY>`",
        )
        .with_details(json!({ "reason": "duplicate_original_missing" })));
    }
    // LLM-865: the parent and the related issues are found before the
    // insert, so the key the new issue is about to take is not found, not
    // read as the new issue itself. Later steps get the IDs.
    let parent = match Change::text(req.parent.clone()) {
        Change::Set(p) => Some(issues::resolve_live(w.c(), &p).await?.id),
        _ => req.parent.clone(),
    };
    let mut relations = Vec::new();
    for (kind, others) in &req.relations {
        for other in others {
            relations.push((*kind, issues::resolve_live(w.c(), other).await?.id));
        }
    }
    let number: i64 = match forced_number {
        Some(n) => {
            store::teams::reserve_number(w.c(), n, &team.id).await?;
            n
        }
        // Offline, the copy's counter may lag the shared one, and the
        // number never shows: the key is provisional (LLM-471).
        None if w.offline() => store::outbox::next_free_number(w.c(), &team.id).await?,
        None => store::teams::allocate_number(w.c(), &team.id).await?,
    };
    // Offline, the shared database gives the real key on replay. Until
    // then the issue has a provisional one, such as `LLM-~1` (LLM-471).
    let key = if w.offline() {
        let n = store::outbox::last_provisional(w.c(), &team.key).await? + 1;
        llmtodo_core::IssueKey::provisional(&team.key, n).to_string()
    } else {
        format!("{}-{number}", team.key)
    };
    // A create made offline keeps its ID when it replays, and its
    // provisional key stays as an alias.
    let replayed = crate::offline::replay_issue();
    let id = replayed.as_ref().map_or_else(new_id, |(id, _)| id.clone());
    let t = now();
    let completed = (!status.kind().is_open()).then(|| t.clone());
    let priority = req.priority.unwrap_or(Priority::None).as_number() as i64;
    let wanted = executor(req.wanted_executor.clone().unwrap_or_default())?;
    let wanted_executor = serde_json::to_string(&wanted)?;
    store::issues::insert(
        w.c(),
        &id,
        &team.id,
        number,
        &key,
        &title,
        &req.description,
        &status.id,
        priority,
        ctx.actor_id(),
        &t,
        completed.clone(),
        wanted_executor.clone(),
        // The insert writes the estimates, and `apply_fields` below checks
        // them and records their events. A bad one fails the write there.
        (
            req.estimate_minutes.filter(|m| *m > 0),
            req.estimate_cost_usd.filter(|c| c.is_finite() && *c > 0.0),
        ),
    )
    .await?;
    // Nothing later in this write reads the key or the revision, so both
    // inserts wait for the end of the write (LLM-469).
    w.defer_insert(store::issues::add_key_query(&key, &id))
        .await?;
    if let Some((_, Some(alias))) = &replayed
        && alias != &key
    {
        w.defer_insert(store::issues::add_alias_query(alias, &id))
            .await?;
    }
    let actor = w.ctx.actor_id();
    let session = w.ctx.session().map(str::to_string);
    w.defer_insert(revisions::first_revision_query(
        "issue",
        &id,
        &req.description,
        &actor,
        session.as_deref(),
    ))
    .await?;
    super::questions::record_created(w.c(), &id, &req.description).await?;
    w.event(
        EntityType::Issue,
        &id,
        Some(&id),
        ActivityField::Created,
        None,
        j(json!({ "key": key, "title": title })),
    )
    .await?;

    // The row as the insert wrote it, with no read. A new issue has no
    // project, milestone, parent, step or assignee yet.
    let row = IssueRow {
        id: id.clone(),
        key,
        team_id: team.id.clone(),
        team_key: team.key.clone(),
        number,
        title,
        description: Some(req.description.clone()),
        description_version: 1,
        status_id: status.id.clone(),
        priority,
        assignee_id: None,
        project_id: None,
        project_slug: None,
        milestone_id: None,
        milestone_name: None,
        parent_id: None,
        parent_key: None,
        order_step: None,
        wanted_executor,
        waiting_on: None,
        estimate_minutes: None,
        estimate_cost_usd: None,
        created_by: Some(ctx.actor_id()),
        created_at: t.clone(),
        updated_at: t,
        completed_at: completed,
        deleted_at: None,
    };
    let update = UpdateIssue {
        assignee: Change::text(req.assignee),
        labels: (!req.labels.is_empty()).then_some(req.labels),
        project: Change::text(req.project),
        milestone: Change::text(req.milestone),
        parent: Change::text(parent),
        // A finished issue waits on no one, as on a status change.
        waiting_on: match req.waiting_on {
            Some(_) if !status.kind().is_open() => Change::Keep,
            Some(wo) => Change::Set(wo),
            None => Change::Keep,
        },
        estimate_minutes: req.estimate_minutes,
        estimate_cost_usd: req.estimate_cost_usd,
        ..Default::default()
    };
    let wait_given = req.waiting_on.is_some();
    apply_fields(w, &row, update, true).await?;
    // A new issue in a review status waits on its reviewer, as a move
    // there does, unless the create names a `waiting_on` (LLM-882). Then
    // `apply_fields` left it unset, so the row as the insert wrote it is
    // current for this, with no read. A finished issue waits on no one.
    if status.review && status.kind().is_open() && !wait_given {
        wait_on_review(w, &row, &status).await?;
    }
    for (kind, other) in relations {
        relations::add(w, &id, kind, &other).await?;
    }
    Ok(id)
}

pub async fn update(w: &mut Write<'_>, r: &str, req: UpdateIssue) -> ApiResult<String> {
    // An offline change to an issue trashed meanwhile still applies, so the
    // trash keeps it (LLM-471).
    let replaying = crate::offline::replaying();
    let row = if replaying {
        let id = issues::resolve_id(w.c(), r).await?;
        issues::row(w.c(), &id).await?
    } else {
        issues::resolve_live(w.c(), r).await?
    };
    // LLM-845: an empty answer would open the question again with none of
    // the checks of `undo-answer`, which owns that step. A replay keeps a
    // change that an older client made offline before this rule.
    let empty_answer = req
        .description
        .patches
        .iter()
        .any(|p| matches!(p, Patch::AnswerQuestion { answer, .. } if answer.trim().is_empty()));
    if empty_answer && !replaying {
        return Err(ApiError::validation(
            "an answer needs text. To open an answered question again, run `llmtodo issue undo-answer` as the actor who answered, before anyone else writes to the issue, or edit the description",
        ));
    }
    apply_fields(w, &row, req, false).await?;

    Ok(row.id)
}

pub async fn delete(w: &mut Write<'_>, r: &str) -> ApiResult<String> {
    let row = issues::resolve_live(w.c(), r).await?;
    // Touched first, so the work log counts the write for this issue.
    w.touch(&row.id);
    // A trashed task drops out of its parent's order. Closed tasks keep
    // their step.
    super::order::leave(w, &row).await?;
    store::issues::trash(w.c(), &row.id).await?;
    if let Some((claim_id, _, _)) = live_claim(w, &row.id).await? {
        end_claim(w, &row.id, &claim_id, "deleted").await?;
    }
    end_analyzing(w, &row.id, "deleted").await?;
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Deleted,
        None,
        None,
    )
    .await?;
    // LLM-866: the live children move to the top level, each with an entry
    // in its own activity, after the `deleted` entry, so a restore can tell
    // them from earlier changes. One `order` entry on the trashed issue
    // records the order they leave, and a restore puts it back.
    super::order::release(w, &row).await?;
    for child_id in store::issues::live_children(w.c(), &row.id).await? {
        store::issues::set_parent(w.c(), None, &child_id).await?;
        w.event(
            EntityType::Issue,
            &child_id,
            Some(&child_id),
            ActivityField::Parent,
            j(&row.key),
            None,
        )
        .await?;
        touch_updated(w, &child_id).await?;
    }

    Ok(row.id)
}

pub async fn restore(w: &mut Write<'_>, r: &str, req: RestoreRequest) -> ApiResult<String> {
    let id = issues::resolve_id(w.c(), r).await?;
    let row = issues::row(w.c(), &id).await?;
    match req.revision {
        None => {
            if row.deleted_at.is_none() {
                return Err(ApiError::validation(format!(
                    "{} is not in the trash",
                    row.key
                )));
            }
            store::issues::untrash(w.c(), &id).await?;
            w.touch(&id);
            // The task came back with no step, so the order stays as it
            // is. The rewrite keeps the parent's order edges exact anyway.
            // A parent still in the trash lets it go to the top level, as
            // trashing the parent did for its live children, so restoring
            // that parent takes it back (LLM-866). This comes before the
            // children below, so their cycle check sees the final tree.
            if let Some(parent) = &row.parent_id {
                if issues::row(w.c(), parent).await?.deleted_at.is_some() {
                    store::issues::set_parent(w.c(), None, &id).await?;
                    w.event(
                        EntityType::Issue,
                        &id,
                        Some(&id),
                        ActivityField::Parent,
                        j(&row.parent_key),
                        None,
                    )
                    .await?;
                } else {
                    super::order::rewrite_edges(w, parent).await?;
                }
            } else {
                rejoin_parent(w, &row).await?;
            }
            // LLM-866: the children the trash moved to the top level come
            // back when nobody moved them since and no cycle forms, and so
            // does their order.
            if let Some(deleted) = store::issues::last_event_seq(w.c(), &id, "deleted").await? {
                let key = serde_json::Value::String(row.key.clone()).to_string();
                for child_id in store::issues::detached_by_trash(w.c(), &key, deleted).await? {
                    if child_id == id || issues::is_ancestor(w.c(), &child_id, &id).await? {
                        continue;
                    }
                    store::issues::set_parent(w.c(), Some(id.clone()), &child_id).await?;
                    w.event(
                        EntityType::Issue,
                        &child_id,
                        Some(&child_id),
                        ActivityField::Parent,
                        None,
                        j(&row.key),
                    )
                    .await?;
                    touch_updated(w, &child_id).await?;
                }
                let fresh = issues::row(w.c(), &id).await?;
                super::order::restore_released(w, &fresh).await?;
            }
            w.event(
                EntityType::Issue,
                &id,
                Some(&id),
                ActivityField::Restored,
                None,
                None,
            )
            .await?;
        }
        Some(v) => {
            if row.deleted_at.is_some() {
                return Err(ApiError::validation(format!(
                    "{} is in the trash; restore it first",
                    row.key
                )));
            }
            let body = revisions::revision_body(w.c(), "issue", &id, v).await?;
            let change = BodyChange {
                body: Some(body),
                force: true,
                ..Default::default()
            };
            if change_description(w, &row, &change).await? {
                touch_updated(w, &id).await?;
            }
        }
    }

    Ok(id)
}

/// LLM-866: an issue the trash of its parent moved to the top level, and
/// that was trashed itself before the parent came back, returns to that
/// parent when it is restored. Its last parent change must have happened
/// while the parent was in the trash.
async fn rejoin_parent(w: &mut Write<'_>, row: &IssueRow) -> ApiResult<()> {
    let Some((Some(old), None, seq)) = store::issues::last_parent_change(w.c(), &row.id).await?
    else {
        return Ok(());
    };
    let Ok(key) = serde_json::from_str::<String>(&old) else {
        return Ok(());
    };
    let Ok(parent) = issues::resolve_live(w.c(), &key).await else {
        return Ok(());
    };
    let deleted = store::issues::last_event_seq(w.c(), &parent.id, "deleted").await?;
    let restored = store::issues::last_event_seq(w.c(), &parent.id, "restored").await?;
    if !(deleted.is_some_and(|d| d < seq) && restored.is_some_and(|r| r > seq))
        || issues::is_ancestor(w.c(), &row.id, &parent.id).await?
    {
        return Ok(());
    }
    store::issues::set_parent(w.c(), Some(parent.id.clone()), &row.id).await?;
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Parent,
        None,
        j(&parent.key),
    )
    .await?;
    Ok(())
}

/// Filters set in `extra` narrow the saved `base` query.
fn merge_query(mut base: IssueQuery, extra: IssueQuery) -> IssueQuery {
    base.keys.extend(extra.keys);
    base.dependents_of.extend(extra.dependents_of);
    base.teams.extend(extra.teams);
    base.projects.extend(extra.projects);
    base.filter.narrow(extra.filter);
    base.trashed |= extra.trashed;
    base.include_description |= extra.include_description;
    base.with_total |= extra.with_total;
    macro_rules! take {
        ($($f:ident),*) => { $( if extra.$f.is_some() { base.$f = extra.$f; } )* };
    }
    take!(
        parent,
        milestone,
        priority,
        for_executor,
        waiting_on,
        depends_on,
        closed_blockers_of,
        text,
        similar,
        updated_after,
        order,
        cursor,
        limit
    );
    base
}

pub(super) async fn touch_updated(w: &mut Write<'_>, issue_id: &str) -> ApiResult<()> {
    w.touch_updated(issue_id);
    Ok(())
}

/// Sets the branch, worktree and PR fields of an update. A worktree takes
/// the caller's host. A PR is attached too, so the GitHub sync follows it.
/// Returns whether anything changed.
async fn apply_git(w: &mut Write<'_>, id: &str, req: &UpdateIssue) -> ApiResult<bool> {
    let (branch, worktree, host, pr): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = store::issues::git_fields(w.c(), id).await?;
    let mut changed = false;
    if let Some(b) = req.branch.as_deref() {
        let new = b
            .map(|b| llmtodo_core::single_line("branch", b, llmtodo_core::MAX_BRANCH))
            .transpose()?
            .filter(|b| !b.is_empty())
            .map(str::to_string);
        if new != branch {
            store::issues::set_git_branch(w.c(), new.as_deref(), id).await?;
            w.event(
                EntityType::Issue,
                id,
                Some(id),
                ActivityField::GitBranch,
                j(&branch),
                j(&new),
            )
            .await?;
            changed = true;
        }
    }
    if let Some(wt) = req.worktree.as_deref() {
        let new = wt
            .map(|wt| llmtodo_core::absolute_path("worktree", wt))
            .transpose()?
            .filter(|wt| !wt.is_empty())
            .map(str::to_string);
        let new_host = new.as_ref().and(w.ctx.client.host.clone());
        if new != worktree || new_host != host {
            store::issues::set_git_worktree(w.c(), new.as_deref(), new_host.as_deref(), id).await?;
            if new != worktree {
                w.event(
                    EntityType::Issue,
                    id,
                    Some(id),
                    ActivityField::GitWorktree,
                    j(&worktree),
                    j(&new),
                )
                .await?;
            }
            changed = true;
        }
    }
    if let Some(p) = req.pr.as_deref() {
        let new = match p {
            None => None,
            Some(url) => {
                let url = llmtodo_core::single_line("pr", url, llmtodo_core::MAX_PATH)?;
                Some(store::attachments::canonical_web(url))
            }
        };
        if let Some(url) = &new {
            let web = url
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                || url
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
            if !web {
                return Err(ApiError::validation(format!(
                    "the PR must be a web URL, got {url:?}"
                )));
            }
            super::attachments::check_url(url)?;
        }
        if new != pr {
            // The new PR replaces the attachment the old `--pr` made, so
            // the issue no longer lists it (LLM-856). One a person or the
            // GitHub sync attached stays, and so does one the sync saw
            // merged: it records the work that landed.
            if let Some(old) = &pr
                && let Some(old_id) = store::attachments::pr_attachment(w.c(), id, old).await?
            {
                let (_, a) = store::attachments::attachment_by_id(w.c(), &old_id).await?;
                if a.metadata["state"] != "merged" {
                    super::attachments::detach(w, &old_id).await?;
                }
            }
        }
        if let Some(url) = &new {
            // Only a real GitHub PR URL is a pull request; any other web
            // URL is a link.
            attach(
                w,
                id,
                url,
                None,
                Some(store::attachments::guess_kind(url)),
                "pr",
                serde_json::Value::Object(Default::default()),
            )
            .await?;
        }
        if new != pr {
            store::issues::set_git_pr(w.c(), new.as_deref(), id).await?;
            w.event(
                EntityType::Issue,
                id,
                Some(id),
                ActivityField::GitPr,
                j(&pr),
                j(&new),
            )
            .await?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Records or clears the preview build of an issue (LLM-590). A build takes
/// the caller's host, because its path is only good on that machine.
async fn apply_preview_build(
    w: &mut Write<'_>,
    id: &str,
    change: &Change<SetPreviewBuild>,
) -> ApiResult<bool> {
    let (path, commit, host, _) = store::issues::preview_build(w.c(), id).await?;
    let new = match change {
        Change::Keep => return Ok(false),
        Change::Clear => None,
        Change::Set(b) => {
            let p = b.path.trim();
            let c = b.commit.trim().to_ascii_lowercase();
            if p.is_empty() {
                return Err(ApiError::validation("the preview build needs a path"));
            }
            if !matches!(c.len(), 40 | 64) || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ApiError::validation(format!(
                    "the preview build commit must be a full commit hash, got {:?}",
                    b.commit
                )));
            }
            Some((p.to_string(), c))
        }
    };
    let new_host = new.as_ref().and(w.ctx.client.host.clone());
    // A rebuild of the same commit still counts: the build time moves on.
    if new.is_none() && path.is_none() {
        return Ok(false);
    }
    let old = path
        .as_ref()
        .map(|p| serde_json::json!({"path": p, "commit": commit, "host": host}));
    let next = new
        .as_ref()
        .map(|(p, c)| serde_json::json!({"path": p, "commit": c, "host": new_host}));
    store::issues::set_preview_build(
        w.c(),
        new.as_ref()
            .map(|(p, c)| (p.as_str(), c.as_str(), new_host.as_deref())),
        &crate::db::now(),
        id,
    )
    .await?;
    w.event(
        EntityType::Issue,
        id,
        Some(id),
        ActivityField::PreviewBuild,
        old,
        next,
    )
    .await?;
    Ok(true)
}

/// Applies every set field of an update, in a fixed order: team move first,
/// so statuses resolve in the new team.
pub async fn apply_fields(
    w: &mut Write<'_>,
    row: &IssueRow,
    req: UpdateIssue,
    creating: bool,
) -> ApiResult<()> {
    let mut row = row.clone();
    let mut changed = false;
    let waiting_on_kept = req.waiting_on.is_keep();
    // Before any field changes: a new assignee in the same update would end
    // the claim first and hide it from the guard (LLM-857). With a team
    // move, the status is the new team's.
    if let Some(s) = &req.status
        && !creating
        && !req.description.force
    {
        let team_id = match &req.team {
            Some(t) => teams::team_row(w.c(), t).await?.id,
            None => row.team_id.clone(),
        };
        let status = w.status_by_name(&team_id, s).await?;
        guard_claim_end(w, &row, &status, "pass --force to move it anyway").await?;
    }

    if let Some(team) = &req.team {
        changed |= apply_team(w, &mut row, team).await?;
    }
    if let Some(title) = &req.title {
        changed |= apply_title(w, &row, title).await?;
    }
    if let Some(p) = req.priority {
        changed |= apply_priority(w, &row, p).await?;
    }
    if let Some(wo) = req.waiting_on.clone().into_option() {
        changed |= apply_waiting_on(w, &row, wo, creating).await?;
    }
    if !(req.branch.is_keep() && req.worktree.is_keep() && req.pr.is_keep()) {
        changed |= apply_git(w, &row.id, &req).await?;
    }
    if !req.preview_build.is_keep() {
        changed |= apply_preview_build(w, &row.id, &req.preview_build).await?;
    }
    changed |= apply_estimates(w, &row, &req, creating).await?;
    if let Some(we) = &req.wanted_executor {
        changed |= apply_executor(w, &row, we).await?;
    }
    if let Some(p) = req.project.as_deref() {
        changed |= apply_project(w, &mut row, p, !req.milestone.is_keep(), creating).await?;
    }
    if let Some(m) = req.milestone.as_deref() {
        changed |= apply_milestone(w, &row, m).await?;
    }
    if let Some(p) = req.parent.as_deref() {
        changed |= apply_parent(w, &row, p).await?;
    }
    if let Some(step) = req.order_step.clone().into_option() {
        // Read the row again: a parent change above cleared the step.
        let fresh = issues::row(w.c(), &row.id).await?;
        changed |= super::order::move_one(w, &fresh, step).await?;
    }
    if req.labels.is_some() || !req.add_labels.is_empty() || !req.remove_labels.is_empty() {
        changed |= apply_labels(w, &row.id, &req).await?;
    }
    if let Some(a) = req.assignee.as_deref() {
        changed |= apply_assignee(w, &row, a).await?;
    }
    // The description goes before the status, so one update can add the
    // review section and move the issue to User review.
    if !req.description.is_empty() {
        changed |= apply_description(w, &row, &req).await?;
    }
    if let Some(s) = &req.status {
        let status = w.status_by_name(&row.team_id, s).await?;
        // No step above changes the status, and a team move reads the row
        // again, so `row` holds the current one.
        let moved = set_status_fresh(w, &row, &status).await?;
        // An issue in a review status waits on its reviewer: a reviewer
        // agent, or the owner. The update can say otherwise.
        if moved && waiting_on_kept && status.review {
            let fresh = issues::row(w.c(), &row.id).await?;
            wait_on_review(w, &fresh, &status).await?;
        }
        changed |= moved;
    }
    if changed && !creating {
        touch_updated(w, &row.id).await?;
    }
    Ok(())
}

/// An agent's status change that would end another session's live claim
/// needs `force`, as `issue release` does (LLM-857). A move to a closed or
/// review status ends the claim. A human, such as the owner in the app, is
/// not blocked, nor is the session that holds the claim, nor an offline
/// write that replays. An agent with no session of its own (a new `gen-`
/// session each call) still moves a ticket its own actor claimed from a
/// generated session too. `how`
/// tells the caller how to go ahead anyway.
pub(crate) async fn guard_claim_end(
    w: &mut Write<'_>,
    row: &IssueRow,
    status: &teams::StatusRow,
    how: &str,
) -> ApiResult<()> {
    let ends_claim = !status.kind().is_open() || status.review;
    if w.ctx.actor.kind != ActorKind::Agent
        || !ends_claim
        || status.id == row.status_id
        || crate::offline::replaying()
    {
        return Ok(());
    }
    let Some((_, holder_actor, holder_session)) = live_claim(w, &row.id).await? else {
        return Ok(());
    };
    let generated = w.ctx.client.session_generated;
    if w.ctx.session() == Some(holder_session.as_str())
        || (generated && holder_session.starts_with("gen-") && holder_actor == w.ctx.actor_id())
    {
        return Ok(());
    }
    let tip = if generated {
        ". Set LLMTODO_SESSION so your calls share one session"
    } else {
        ""
    };
    Err(ApiError::new(
        ErrorCode::ClaimHeld,
        format!(
            "{} is claimed by another session ({holder_session}), and moving it to {} would end that claim; {how}{tip}",
            row.key, status.name
        ),
    )
    .with_details(json!({ "session_id": holder_session, "reason": "claim_held_by_other_session" })))
}

/// Sets the estimates of an update. Filling in an empty estimate is free.
/// Changing one that is set needs a reason, and the activity log records
/// the old value, the new value and that reason.
async fn apply_estimates(
    w: &mut Write<'_>,
    row: &IssueRow,
    req: &UpdateIssue,
    creating: bool,
) -> ApiResult<bool> {
    let reason = req
        .estimate_reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if req.estimate_minutes.is_none() && req.estimate_cost_usd.is_none() {
        if req.estimate_reason.is_some() {
            return Err(ApiError::validation(
                "an estimate reason needs a new estimate; pass --estimate-minutes or --estimate-cost",
            ));
        }
        return Ok(false);
    }
    if req.estimate_minutes == Some(0) {
        return Err(ApiError::validation("estimate_minutes must be above 0"));
    }
    if let Some(usd) = req.estimate_cost_usd
        && !(usd.is_finite() && usd > 0.0)
    {
        return Err(ApiError::validation("estimate_cost_usd must be above 0"));
    }
    let new_minutes = req
        .estimate_minutes
        .filter(|m| Some(i64::from(*m)) != row.estimate_minutes);
    let new_cost = req.estimate_cost_usd.filter(|usd| {
        row.estimate_cost_usd
            .is_none_or(|old| (old - usd).abs() > 1e-9)
    });
    let replaces_set_value = (new_minutes.is_some() && row.estimate_minutes.is_some())
        || (new_cost.is_some() && row.estimate_cost_usd.is_some());
    if replaces_set_value && reason.is_none() {
        return Err(ApiError::validation(format!(
            "{} already has estimates, and they change only when the spec changes. Pass --estimate-reason \"<what changed in the spec>\" to change them.",
            row.key
        ))
        .with_details(json!({
            "reason": "estimate_frozen",
            "estimate_minutes": row.estimate_minutes,
            "estimate_cost_usd": row.estimate_cost_usd,
        })));
    }
    // A new issue's insert wrote them already.
    if (new_minutes.is_some() || new_cost.is_some()) && !creating {
        store::issues::set_estimates(w.c(), new_minutes, new_cost, &row.id).await?;
    }
    if let Some(m) = new_minutes {
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::EstimateMinutes,
            j(row.estimate_minutes),
            j(m),
        )
        .await?;
    }
    if let Some(usd) = new_cost {
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::EstimateCostUsd,
            j(row.estimate_cost_usd),
            j(usd),
        )
        .await?;
    }
    if replaces_set_value {
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::EstimateReason,
            None,
            j(reason),
        )
        .await?;
    }
    Ok(new_minutes.is_some() || new_cost.is_some())
}

/// Moves the issue to another team and reloads `row` with its new key.
async fn apply_team(w: &mut Write<'_>, row: &mut IssueRow, team: &str) -> ApiResult<bool> {
    let target = teams::team_row(w.c(), team).await?;
    if target.id != row.team_id {
        move_team(w, row, &target).await?;
        *row = issues::row(w.c(), &row.id).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn apply_title(w: &mut Write<'_>, row: &IssueRow, title: &str) -> ApiResult<bool> {
    let title = llmtodo_core::single_line("title", title, llmtodo_core::MAX_TITLE)?;
    if title.is_empty() {
        return Err(ApiError::validation("title is empty"));
    }
    if title != row.title {
        store::issues::set_title(w.c(), title, &row.id).await?;
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::Title,
            j(&row.title),
            j(title),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

async fn apply_priority(w: &mut Write<'_>, row: &IssueRow, p: Priority) -> ApiResult<bool> {
    let old = Priority::from_number(row.priority).unwrap_or(Priority::None);
    if p != old {
        store::issues::set_priority(w.c(), p.as_number() as i64, &row.id).await?;
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::Priority,
            j(old),
            j(p),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) async fn apply_waiting_on(
    w: &mut Write<'_>,
    row: &IssueRow,
    new: Option<WaitingOn>,
    creating: bool,
) -> ApiResult<bool> {
    let old: Option<WaitingOn> = row.waiting_on.as_deref().and_then(|w| w.parse().ok());
    if new != old {
        store::issues::set_waiting_on(
            w.c(),
            new.map(llmtodo_api_types::WaitingOn::as_str),
            &row.id,
        )
        .await?;
        if !creating || new.is_some() {
            w.event(
                EntityType::Issue,
                &row.id,
                Some(&row.id),
                ActivityField::WaitingOn,
                j(old),
                j(new),
            )
            .await?;
        }
        return Ok(true);
    }
    Ok(false)
}

/// Sets an issue in a review status to wait on that status's reviewer: a
/// reviewer agent, or the owner. For a move from outside an update, such as
/// the GitHub sync.
pub(crate) async fn wait_on_review(
    w: &mut Write<'_>,
    row: &IssueRow,
    status: &teams::StatusRow,
) -> ApiResult<()> {
    let who = if status.agent_review() {
        WaitingOn::Reviewer
    } else if status.owner_review() {
        WaitingOn::Owner
    } else {
        return Ok(());
    };
    apply_waiting_on(w, row, Some(who), false).await?;
    Ok(())
}

/// A wanted executor as stored: checked and normalized (LLM-854). A change
/// queued offline before the check, which it would refuse, replays as it
/// was sent.
fn executor(we: WantedExecutor) -> ApiResult<WantedExecutor> {
    match we.normalized() {
        Ok(n) => Ok(n),
        Err(_) if crate::offline::replaying() => Ok(we),
        Err(e) => Err(ApiError::validation(e)),
    }
}

async fn apply_executor(w: &mut Write<'_>, row: &IssueRow, we: &WantedExecutor) -> ApiResult<bool> {
    let old = row.executor();
    // Sending the stored value again is no change, even one stored before
    // the check.
    if *we == old {
        return Ok(false);
    }
    let we = &executor(we.clone())?;
    if *we != old {
        store::issues::set_executor(w.c(), serde_json::to_string(we)?, &row.id).await?;
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::WantedExecutor,
            j(old.to_string()),
            j(we.to_string()),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

/// Sets the project and records it on `row`, so a milestone in the same
/// update resolves in the new project.
async fn apply_project(
    w: &mut Write<'_>,
    row: &mut IssueRow,
    p: Option<&str>,
    keep_milestone: bool,
    creating: bool,
) -> ApiResult<bool> {
    let new = match p {
        Some(p) => Some(projects::resolve(w.c(), p).await?),
        None => None,
    };
    if new.as_ref().map(|p| &p.id) != row.project_id.as_ref() {
        // A move into a trashed project is refused. Naming the project the
        // issue already has is not a move (LLM-859).
        if let Some(p) = &new
            && !crate::offline::replaying()
        {
            super::projects::refuse_trashed(p)?;
        }
        store::issues::set_project(
            w.c(),
            new.as_ref().map(|p| p.id.clone()),
            keep_milestone,
            &row.id,
        )
        .await?;
        if !creating {
            w.event(
                EntityType::Issue,
                &row.id,
                Some(&row.id),
                ActivityField::Project,
                j(&row.project_slug),
                j(new.as_ref().map(|p| &p.slug)),
            )
            .await?;
        }
        row.project_id = new.map(|p| p.id);
        return Ok(true);
    }
    Ok(false)
}

async fn apply_milestone(w: &mut Write<'_>, row: &IssueRow, m: Option<&str>) -> ApiResult<bool> {
    let new = match m {
        Some(m) => {
            let ms = projects::resolve_milestone(w.c(), row.project_id.as_deref(), m).await?;
            if row.project_id.as_deref() != Some(ms.project_id.as_str()) {
                return Err(ApiError::validation(format!(
                    "milestone {:?} belongs to project {:?}, not this issue's project",
                    ms.name, ms.project_slug
                )));
            }
            Some(ms)
        }
        None => None,
    };
    if new.as_ref().map(|m| &m.id) != row.milestone_id.as_ref() {
        // A milestone change in a trashed project is refused (LLM-859).
        if let Some(p) = &row.project_id {
            super::projects::live(w, p).await?;
        }
        store::issues::set_milestone(w.c(), new.as_ref().map(|m| m.id.clone()), &row.id).await?;
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::Milestone,
            j(&row.milestone_name),
            j(new.as_ref().map(|m| &m.name)),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

async fn apply_parent(w: &mut Write<'_>, row: &IssueRow, p: Option<&str>) -> ApiResult<bool> {
    let new = match p {
        Some(p) => {
            let parent = issues::resolve_live(w.c(), p).await?;
            if issues::is_ancestor(w.c(), &row.id, &parent.id).await? {
                return Err(ApiError::validation(format!(
                    "{} cannot be the parent of {}: that makes a cycle",
                    parent.key, row.key
                )));
            }
            Some(parent)
        }
        None => None,
    };
    if new.as_ref().map(|p| &p.id) != row.parent_id.as_ref() {
        // A step belongs to one parent, so the task leaves the old order.
        super::order::leave(w, row).await?;
        store::issues::set_parent(w.c(), new.as_ref().map(|p| p.id.clone()), &row.id).await?;
        w.event(
            EntityType::Issue,
            &row.id,
            Some(&row.id),
            ActivityField::Parent,
            j(&row.parent_key),
            j(new.as_ref().map(|p| &p.key)),
        )
        .await?;
        if let Some(p) = &new {
            w.touch(&p.id);
        }
        return Ok(true);
    }
    Ok(false)
}

async fn apply_assignee(w: &mut Write<'_>, row: &IssueRow, a: Option<&str>) -> ApiResult<bool> {
    let new = match a {
        Some(a) => {
            let ctx = w.ctx;
            Some(actors::resolve_ref(w.c(), &ctx.actor, a).await?)
        }
        None => None,
    };
    set_assignee(w, row, new).await
}

/// Changes the description. An answer to the last open owner question hands
/// the issue back to the agents, unless the update also sets `waiting_on`.
async fn apply_description(
    w: &mut Write<'_>,
    row: &IssueRow,
    req: &UpdateIssue,
) -> ApiResult<bool> {
    let before: String = store::issues::description(w.c(), &row.id).await?;
    if !change_description(w, row, &req.description).await? {
        return Ok(false);
    }
    if req.waiting_on.is_keep() {
        hand_back(w, &row.id, &before).await?;
    }
    Ok(true)
}

async fn apply_labels(w: &mut Write<'_>, id: &str, req: &UpdateIssue) -> ApiResult<bool> {
    let current = labels::for_issue(w.c(), id).await?;
    let mut next: Vec<labels::LabelRow> = match &req.labels {
        Some(all) => {
            let mut v = Vec::new();
            for l in all {
                v.push(labels::resolve(w.c(), l).await?);
            }
            v
        }
        None => current.clone(),
    };
    for l in &req.remove_labels {
        let label = labels::resolve(w.c(), l).await?;
        next.retain(|x| x.id != label.id);
    }
    for l in &req.add_labels {
        let label = labels::resolve(w.c(), l).await?;
        if !next.iter().any(|x| x.id == label.id) {
            next.push(label);
        }
    }
    labels::check_groups(&next)?;
    let old: BTreeSet<String> = current.iter().map(|l| l.id.clone()).collect();
    let new: BTreeSet<String> = next.iter().map(|l| l.id.clone()).collect();
    if old == new {
        return Ok(false);
    }
    for gone in old.difference(&new) {
        store::labels::remove_from_issue(w.c(), id, gone).await?;
    }
    for added in new.difference(&old) {
        store::labels::add_to_issue(w.c(), id, added).await?;
    }
    let names = |v: &[labels::LabelRow]| {
        let mut n: Vec<String> = v
            .iter()
            .map(super::super::store::labels::LabelRow::full_name)
            .collect();
        n.sort();
        n
    };
    w.event(
        EntityType::Issue,
        id,
        Some(id),
        ActivityField::Labels,
        j(names(&current)),
        j(names(&next)),
    )
    .await?;
    Ok(true)
}

pub(super) async fn set_assignee(
    w: &mut Write<'_>,
    row: &IssueRow,
    new: Option<String>,
) -> ApiResult<bool> {
    let cur: Option<String> = store::issues::assignee(w.c(), &row.id).await?;
    if cur == new {
        return Ok(false);
    }
    store::issues::set_assignee(w.c(), new.as_deref(), &row.id).await?;
    let ids: Vec<&str> = [&cur, &new]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let catalog = w.actors(&ids).await?;
    let all = &catalog.lookup.actors;
    let name = |id: &Option<String>| id.as_ref().and_then(|i| all.get(i)).map(|a| a.name.clone());
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Assignee,
        j(name(&cur)),
        j(name(&new)),
    )
    .await?;
    if let Some((claim_id, claim_actor, _)) = live_claim(w, &row.id).await?
        && new.as_deref() != Some(claim_actor.as_str())
    {
        end_claim(w, &row.id, &claim_id, "reassigned").await?;
    }
    Ok(true)
}

pub(super) fn is_duplicate_status(s: &teams::StatusRow) -> bool {
    llmtodo_core::is_duplicate_status_name(&s.name)
}

pub(crate) async fn set_status(
    w: &mut Write<'_>,
    row: &IssueRow,
    status: &teams::StatusRow,
) -> ApiResult<bool> {
    let cur_id: String = store::issues::status_id(w.c(), &row.id).await?;
    set_status_from(w, row, &cur_id, status).await
}

/// Like [`set_status`], for a caller that read `row` in this write and
/// changed no status since, so `row.status_id` is current. It saves a read.
pub(crate) async fn set_status_fresh(
    w: &mut Write<'_>,
    row: &IssueRow,
    status: &teams::StatusRow,
) -> ApiResult<bool> {
    set_status_from(w, row, &row.status_id.clone(), status).await
}

async fn set_status_from(
    w: &mut Write<'_>,
    row: &IssueRow,
    cur_id: &str,
    status: &teams::StatusRow,
) -> ApiResult<bool> {
    if cur_id == status.id {
        return Ok(false);
    }
    if status.team_id != row.team_id {
        return Err(ApiError::validation(format!(
            "status {:?} belongs to another team",
            status.name
        )));
    }
    if is_duplicate_status(status) {
        let has: Option<i64> = store::relations::first_duplicate_of(w.c(), &row.id).await?;
        if has.is_none() {
            return Err(ApiError::validation(format!(
                "{} needs a duplicate relation to the original first: `llmtodo issue relation add {} duplicate <KEY>`",
                row.key, row.key
            ))
            .with_details(json!({ "reason": "duplicate_original_missing" })));
        }
    }
    if status.review {
        let description = store::issues::description(w.c(), &row.id).await?;
        if let Some(e) = super::reviews::section_missing(Some(&row.key), &description) {
            return Err(e);
        }
    }
    let cur = w.status(cur_id).await?;
    let completed = (!status.kind().is_open()).then(now);
    if !status.kind().is_open() {
        // A finished issue waits on no one.
        let waited: Option<String> = store::issues::waiting_on(w.c(), &row.id).await?;
        if waited.is_some() {
            store::issues::clear_waiting_on(w.c(), &row.id).await?;
            w.event(
                EntityType::Issue,
                &row.id,
                Some(&row.id),
                ActivityField::WaitingOn,
                j(waited),
                None,
            )
            .await?;
        }
    }
    store::issues::set_status(w.c(), &status.id, completed, &row.id).await?;
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Status,
        j(&cur.name),
        j(&status.name),
    )
    .await?;
    if !status.kind().is_open()
        && let Some((claim_id, _, _)) = live_claim(w, &row.id).await?
    {
        end_claim(w, &row.id, &claim_id, "completed").await?;
    }
    if !status.kind().is_open() {
        end_analyzing(w, &row.id, "completed").await?;
    }
    // A review status hands the ticket to the owner, so the agent's claim
    // ends and the app does not show it as locked.
    if status.review
        && let Some((claim_id, _, _)) = live_claim(w, &row.id).await?
    {
        end_claim(w, &row.id, &claim_id, super::claims::REVIEW_END_REASON).await?;
    }
    Ok(true)
}

/// Hands an issue back to the agents when its last open owner question got
/// an answer: `waiting_on` moves from `owner` to `agent`.
async fn hand_back(w: &mut Write<'_>, id: &str, before: &str) -> ApiResult<()> {
    if llmtodo_core::open_questions(before).is_empty() {
        return Ok(());
    }
    let (after, waiting): (String, Option<String>) =
        store::issues::description_and_waiting_on(w.c(), id).await?;
    let qs = llmtodo_core::questions(&after);
    if qs.is_empty()
        || qs.iter().any(llmtodo_core::Question::is_open)
        || waiting.as_deref() != Some("owner")
    {
        return Ok(());
    }
    store::issues::hand_to_agent(w.c(), id).await?;
    w.event(
        EntityType::Issue,
        id,
        Some(id),
        ActivityField::WaitingOn,
        j(WaitingOn::Owner),
        j(WaitingOn::Agent),
    )
    .await?;
    Ok(())
}

async fn change_description(
    w: &mut Write<'_>,
    row: &IssueRow,
    change: &BodyChange,
) -> ApiResult<bool> {
    let (current, version): (String, i64) =
        store::issues::description_and_version(w.c(), &row.id).await?;
    let next = apply_body_change(&current, version, change)?;
    if next == current {
        return Ok(false);
    }
    let v = version + 1;
    store::issues::set_description(w.c(), &next, v, &row.id).await?;
    let actor = w.ctx.actor_id();
    let session = w.ctx.session().map(str::to_string);
    add_revision(
        w.c(),
        "issue",
        &row.id,
        v,
        &next,
        &actor,
        session.as_deref(),
    )
    .await?;
    super::questions::record_changed(w.c(), &row.id, &next, v, &actor).await?;
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Description,
        j(version),
        j(v),
    )
    .await?;
    Ok(true)
}

async fn move_team(w: &mut Write<'_>, row: &IssueRow, target: &teams::TeamRow) -> ApiResult<()> {
    let number: i64 = store::teams::allocate_number(w.c(), &target.id).await?;
    let key = format!("{}-{number}", target.key);
    let cur = teams::status_by_id(w.c(), &row.status_id).await?;
    let all = teams::statuses(w.c(), Some(&target.id)).await?;
    let status = all
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&cur.name))
        .or_else(|| all.iter().find(|s| s.kind() == cur.kind()))
        .or(all.first())
        .ok_or_else(|| ApiError::validation("target team has no statuses"))?
        .clone();
    store::issues::move_team(w.c(), &target.id, number, &key, &status.id, &row.id).await?;
    store::issues::add_key(w.c(), &key, &row.id).await?;
    w.event(
        EntityType::Issue,
        &row.id,
        Some(&row.id),
        ActivityField::Key,
        j(&row.key),
        j(&key),
    )
    .await?;
    Ok(())
}
