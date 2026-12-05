use crate::store::backend::Conn;
use llmtodo_api_types::{Milestone, Project, ProjectState};

use crate::db::{now, parse_ts, parse_ts_opt, parse_uuid};
use crate::error::{ApiError, ApiResult};
use crate::store::backend;

#[derive(sqlx::FromRow, Clone)]
pub struct ProjectRow {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    pub local_path: Option<String>,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub position: i64,
}

const COLS: &str = "id, slug, name, description, state, created_at, updated_at, deleted_at, local_path, icon, color, position";

/// Turns a name into a slug: lower case, words joined by `-`.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Resolves a slug, ID or name: an ID match first, then a slug, then a live
/// project before a trashed one. Trashed projects resolve too.
pub async fn resolve(conn: &mut Conn, r: &str) -> ApiResult<ProjectRow> {
    resolve_preferring(conn, r, false).await
}

/// The live project a ref names, or None: an ID match first, then a slug,
/// then a name. A write that resolved a trashed project by its slug or name
/// takes this one instead, so a new project named like a trashed one still
/// works by its name (LLM-859).
pub async fn live_match(conn: &mut Conn, r: &str) -> ApiResult<Option<ProjectRow>> {
    let r = r.trim();
    Ok(backend::query_as::<ProjectRow>(crate::sql!(
        "SELECT {COLS} FROM projects WHERE deleted_at IS NULL AND (id = ? OR slug = ? COLLATE NOCASE OR name = ? COLLATE NOCASE) ORDER BY (id = ?) DESC, (slug = ? COLLATE NOCASE) DESC LIMIT 1"
    ))
    .bind(r)
    .bind(r)
    .bind(r)
    .bind(r)
    .bind(r)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Refuses a write into a trashed project with not_found and `trashed:
/// true`, as for issues (LLM-859).
pub fn refuse_trashed(p: &ProjectRow) -> ApiResult<()> {
    if p.deleted_at.is_none() {
        return Ok(());
    }
    Err(ApiError::not_found("project", &p.slug)
        .with_details(serde_json::json!({ "kind": "project", "ref": p.slug, "trashed": true }))
        .with_message(format!(
            "project {} is in the trash: restore it with `llmtodo project restore {}` first",
            p.slug, p.slug
        )))
}

/// Resolves a project to restore: a trashed one before a live one when a
/// name matches both.
pub async fn resolve_trashed(conn: &mut Conn, r: &str) -> ApiResult<ProjectRow> {
    resolve_preferring(conn, r, true).await
}

async fn resolve_preferring(conn: &mut Conn, r: &str, trashed: bool) -> ApiResult<ProjectRow> {
    let r = r.trim();
    backend::query_as::<ProjectRow>(crate::sql!(
        "SELECT {COLS} FROM projects WHERE id = ? OR slug = ? COLLATE NOCASE OR name = ? COLLATE NOCASE ORDER BY (id = ?) DESC, (slug = ? COLLATE NOCASE) DESC, (CASE WHEN deleted_at IS NULL THEN 0 ELSE 1 END) = ? DESC LIMIT 1"
    ))
    .bind(r)
    .bind(r)
    .bind(r)
    .bind(r)
    .bind(r)
    .bind(trashed)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ApiError::not_found("project", r))
}

/// The trashed project that holds `slug`, if one does. A trashed project
/// keeps its slug until it is restored (LLM-859).
pub async fn trashed_with_slug(conn: &mut Conn, slug: &str) -> ApiResult<Option<ProjectRow>> {
    Ok(backend::query_as::<ProjectRow>(crate::sql!(
        "SELECT {COLS} FROM projects WHERE slug = ? COLLATE NOCASE AND deleted_at IS NOT NULL"
    ))
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The IDs of projects named by slug, ID or name, in the order of `refs`,
/// in one statement. Picks as [`resolve`] does: an ID match first, then a
/// slug, then a live project before a trashed one. Fails on the first ref
/// that names no project (LLM-651).
pub async fn resolve_ids(conn: &mut Conn, refs: &[String]) -> ApiResult<Vec<String>> {
    let trimmed: Vec<&str> = refs.iter().map(|r| r.trim()).collect();
    let found: Vec<(String, String, String, Option<String>)> = backend::query_as(
        "SELECT r.value, p.id, p.slug, p.deleted_at FROM json_each(?) r JOIN projects p
         ON p.id = r.value OR p.slug = r.value COLLATE NOCASE OR p.name = r.value COLLATE NOCASE",
    )
    .bind(serde_json::to_string(&trimmed)?)
    .fetch_all(&mut *conn)
    .await?;
    trimmed
        .iter()
        .map(|t| {
            found
                .iter()
                .filter(|(v, _, _, _)| v == t)
                .min_by_key(|(v, id, slug, deleted)| {
                    (id != v, !slug.eq_ignore_ascii_case(v), deleted.is_some())
                })
                .map(|(_, id, _, _)| id.clone())
                .ok_or_else(|| ApiError::not_found("project", t))
        })
        .collect()
}

/// The live projects, or with `trashed` only the trash.
pub async fn rows(conn: &mut Conn, trashed: bool) -> ApiResult<Vec<ProjectRow>> {
    Ok(backend::query_as::<ProjectRow>(crate::sql!(
        "SELECT {COLS} FROM projects WHERE (CASE WHEN deleted_at IS NULL THEN 0 ELSE 1 END) = ? ORDER BY position, name COLLATE NOCASE"
    ))
    .bind(trashed)
    .fetch_all(&mut *conn)
    .await?)
}

pub async fn to_api(conn: &mut Conn, p: ProjectRow) -> ApiResult<Project> {
    Ok(all_to_api(conn, vec![p]).await?.remove(0))
}

/// Builds every project from one query for teams and one for repos.
pub async fn all_to_api(conn: &mut Conn, rows: Vec<ProjectRow>) -> ApiResult<Vec<Project>> {
    let ids = serde_json::to_string(&rows.iter().map(|p| &p.id).collect::<Vec<_>>())?;
    let mut teams = grouped(
        backend::query_as("SELECT pt.project_id, t.key FROM project_teams pt JOIN teams t ON t.id = pt.team_id WHERE pt.project_id IN (SELECT value FROM json_each(?)) ORDER BY t.key")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?,
    );
    let mut repos = grouped(
        backend::query_as("SELECT project_id, repo FROM project_repos WHERE project_id IN (SELECT value FROM json_each(?)) ORDER BY repo")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?,
    );
    Ok(rows
        .into_iter()
        .map(|p| Project {
            id: parse_uuid(&p.id),
            teams: teams.remove(&p.id).unwrap_or_default(),
            repos: repos.remove(&p.id).unwrap_or_default(),
            slug: p.slug,
            name: p.name,
            description: p.description,
            local_path: p.local_path,
            icon: p.icon,
            color: p.color,
            position: p.position,
            state: p.state.parse().unwrap_or(ProjectState::Backlog),
            created_at: parse_ts(&p.created_at),
            updated_at: parse_ts(&p.updated_at),
            deleted_at: parse_ts_opt(p.deleted_at),
        })
        .collect())
}

/// Groups `(project_id, value)` pairs by project, keeping their order.
fn grouped(pairs: Vec<(String, String)>) -> std::collections::HashMap<String, Vec<String>> {
    let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
    for (project, value) in pairs {
        out.entry(project).or_default().push(value);
    }
    out
}

#[derive(sqlx::FromRow, Clone)]
pub struct MilestoneRow {
    pub id: String,
    pub project_id: String,
    pub project_slug: String,
    pub name: String,
    pub description: String,
    pub target_date: Option<String>,
    pub position: i64,
}

impl MilestoneRow {
    pub fn to_api(&self) -> Milestone {
        Milestone {
            id: parse_uuid(&self.id),
            project: self.project_slug.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            target_date: self.target_date.clone(),
            position: self.position,
        }
    }
}

const M_COLS: &str =
    "m.id, m.project_id, p.slug AS project_slug, m.name, m.description, m.target_date, m.position";

pub async fn milestones(conn: &mut Conn, project_id: &str) -> ApiResult<Vec<MilestoneRow>> {
    Ok(backend::query_as::<MilestoneRow>(crate::sql!(
        "SELECT {M_COLS} FROM milestones m JOIN projects p ON p.id = m.project_id WHERE m.project_id = ? ORDER BY m.position, m.name"
    ))
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?)
}

pub async fn milestone_by_id(conn: &mut Conn, id: &str) -> ApiResult<MilestoneRow> {
    backend::query_as::<MilestoneRow>(crate::sql!(
        "SELECT {M_COLS} FROM milestones m JOIN projects p ON p.id = m.project_id WHERE m.id = ?"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ApiError::not_found("milestone", id))
}

/// Finds a milestone by ID or by name inside a project.
pub async fn resolve_milestone(
    conn: &mut Conn,
    project_id: Option<&str>,
    r: &str,
) -> ApiResult<MilestoneRow> {
    let r = r.trim();
    if let Ok(m) = milestone_by_id(conn, r).await {
        return Ok(m);
    }
    let Some(pid) = project_id else {
        return Err(ApiError::validation(format!(
            "milestone {r:?} needs a project; set the issue's project first"
        )));
    };
    milestones(conn, pid)
        .await?
        .into_iter()
        .find(|m| m.name.eq_ignore_ascii_case(r))
        .ok_or_else(|| ApiError::not_found("milestone", r))
}

pub fn validate_date(d: &str) -> ApiResult<()> {
    d.parse::<jiff::civil::Date>()
        .map(|_| ())
        .map_err(|_| ApiError::validation(format!("date must be YYYY-MM-DD, got {d:?}")))
}

pub async fn insert(
    c: &mut Conn,
    id: &str,
    slug: &str,
    name: &str,
    description: &str,
    state: &str,
    t: &str,
) -> ApiResult<()> {
    // Until the owner orders projects, every position is 0 and they sort by
    // name. Once they have, a new project goes after every other one.
    backend::query("INSERT INTO projects (id, slug, name, description, state, created_at, updated_at, position) VALUES (?, ?, ?, ?, ?, ?, ?, (SELECT CASE WHEN COALESCE(MAX(position), 0) = 0 THEN 0 ELSE MAX(position) + 1 END FROM projects))")
        .bind(id)
        .bind(slug)
        .bind(name)
        .bind(description)
        .bind(state)
        .bind(t)
        .bind(t)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn add_team(c: &mut Conn, project_id: &str, team_id: String) -> ApiResult<()> {
    backend::query(
        "INSERT INTO project_teams (project_id, team_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(project_id)
    .bind(team_id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn set_name(c: &mut Conn, name: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Sets or clears the project's icon name.
pub async fn set_icon(c: &mut Conn, icon: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET icon = ? WHERE id = ?")
        .bind(icon)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Sets or clears the project's color.
pub async fn set_color(c: &mut Conn, color: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET color = ? WHERE id = ?")
        .bind(color)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Sets a project's place in the order.
pub async fn set_position(c: &mut Conn, position: i64, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET position = ? WHERE id = ?")
        .bind(position)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Sets or clears the project's local folder.
pub async fn set_local_path(c: &mut Conn, path: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET local_path = ? WHERE id = ?")
        .bind(path)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_slug(c: &mut Conn, slug: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET slug = ? WHERE id = ?")
        .bind(slug)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_description(c: &mut Conn, description: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET description = ? WHERE id = ?")
        .bind(description)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_state(c: &mut Conn, state: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET state = ? WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn remove_team(c: &mut Conn, project_id: &str, team_id: String) -> ApiResult<()> {
    backend::query("DELETE FROM project_teams WHERE project_id = ? AND team_id = ?")
        .bind(project_id)
        .bind(team_id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn touch(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Takes a project out of the trash and puts it after the live projects,
/// as a new one goes.
pub async fn untrash(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET deleted_at = NULL, updated_at = ?, position = (SELECT COALESCE(MAX(position), -1) + 1 FROM projects WHERE deleted_at IS NULL) WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn trash(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET deleted_at = ?, updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn link_repo(c: &mut Conn, project_id: &str, repo: &str) -> ApiResult<()> {
    backend::query(
        "INSERT INTO project_repos (project_id, repo) VALUES (?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(project_id)
    .bind(repo)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn unlink_repo(
    c: &mut Conn,
    project_id: &str,
    repo: &str,
) -> ApiResult<crate::store::backend::Done> {
    Ok(
        backend::query("DELETE FROM project_repos WHERE project_id = ? AND repo = ?")
            .bind(project_id)
            .bind(repo)
            .execute(&mut *c)
            .await?,
    )
}

pub async fn next_milestone_position(c: &mut Conn, project_id: &str) -> ApiResult<i64> {
    Ok(backend::query_scalar(
        "SELECT coalesce(max(position), -1) + 1 FROM milestones WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_one(&mut *c)
    .await?)
}

pub async fn insert_milestone(
    c: &mut Conn,
    id: &str,
    project_id: &str,
    name: &str,
    description: &str,
    target_date: &Option<String>,
    position: i64,
) -> ApiResult<()> {
    backend::query("INSERT INTO milestones (id, project_id, name, description, target_date, position, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(project_id)
        .bind(name)
        .bind(description)
        .bind(target_date)
        .bind(position)
        .bind(now())
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_milestone_name(c: &mut Conn, name: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE milestones SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_milestone_description(c: &mut Conn, description: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE milestones SET description = ? WHERE id = ?")
        .bind(description)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_milestone_date(
    c: &mut Conn,
    target_date: Option<&str>,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE milestones SET target_date = ? WHERE id = ?")
        .bind(target_date)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_milestone_position(c: &mut Conn, position: i64, id: &str) -> ApiResult<()> {
    backend::query("UPDATE milestones SET position = ? WHERE id = ?")
        .bind(position)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn delete_milestone(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("DELETE FROM milestones WHERE id = ?")
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn slugify() {
        assert_eq!(super::slugify("Notebook — Web App!"), "notebook-web-app");
        assert_eq!(super::slugify("  GardenPlanner "), "gardenplanner");
    }
}
