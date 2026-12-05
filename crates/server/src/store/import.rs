//! Import.

use crate::db::new_id;
use crate::db::now;
use crate::error::ApiResult;
use crate::store::backend;
use crate::store::backend::Conn;

pub async fn source_hash(c: &mut Conn, url: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT hash FROM file_sources WHERE url = ?")
            .bind(url)
            .fetch_optional(&mut *c)
            .await?,
    )
}

/// Records a file. `content` holds its bytes on a shared database, so every
/// server can serve it, and is `None` on SQLite, which keeps them in the
/// data folder's `files/`.
pub async fn insert_file(
    c: &mut Conn,
    hash: &str,
    mime: Option<String>,
    size: i64,
    url: &str,
    content: Option<Vec<u8>>,
) -> ApiResult<()> {
    backend::query("INSERT INTO files (hash, mime, size, original_url, created_at, content) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (hash) DO UPDATE SET original_url = coalesce(files.original_url, excluded.original_url), content = coalesce(files.content, excluded.content)")
        .bind(hash)
        .bind(mime)
        .bind(size)
        .bind(url)
        .bind(now())
        .bind(content)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn link_file_source(c: &mut Conn, url: &str, hash: &str) -> ApiResult<()> {
    backend::query("INSERT INTO file_sources (url, hash) VALUES (?, ?) ON CONFLICT (url) DO UPDATE SET hash = excluded.hash")
        .bind(url)
        .bind(hash)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn find_linear(c: &mut Conn, table: &str, linear_id: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar(crate::sql!("SELECT id FROM {table} WHERE linear_id = ?"))
            .bind(linear_id)
            .fetch_optional(&mut *c)
            .await?,
    )
}

pub async fn owner_id(c: &mut Conn) -> ApiResult<String> {
    Ok(
        backend::query_scalar("SELECT id FROM actors WHERE is_owner = 1")
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn actor_linear_id(c: &mut Conn, owner: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT linear_id FROM actors WHERE id = ?")
            .bind(owner)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn clear_actor_linear_id(c: &mut Conn, lid: &str) -> ApiResult<()> {
    backend::query("UPDATE actors SET linear_id = NULL WHERE linear_id = ?")
        .bind(lid)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_actor_linear_id(c: &mut Conn, lid: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE actors SET linear_id = ? WHERE id = ?")
        .bind(lid)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn find_human_unlinked(c: &mut Conn, name: &str) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar("SELECT id FROM actors WHERE kind = 'human' AND name = ? AND linear_id IS NULL AND is_owner = 0")
        .bind(name)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn human_name_exists(c: &mut Conn, name: &str) -> ApiResult<Option<i64>> {
    Ok(backend::query_scalar(
        "SELECT CAST(1 AS BIGINT) FROM actors WHERE kind = 'human' AND name = ?",
    )
    .bind(name)
    .fetch_optional(&mut *c)
    .await?)
}

pub async fn insert_actor(c: &mut Conn, id: &str, name: &str, lid: &str) -> ApiResult<()> {
    backend::query(
        "INSERT INTO actors (id, kind, name, linear_id, created_at) VALUES (?, 'human', ?, ?, ?)",
    )
    .bind(id)
    .bind(name)
    .bind(lid)
    .bind(now())
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn team_by_key(c: &mut Conn, key: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT id FROM teams WHERE key = ? COLLATE NOCASE")
            .bind(key)
            .fetch_optional(&mut *c)
            .await?,
    )
}

pub async fn update_team(c: &mut Conn, lid: &str, name: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE teams SET linear_id = ?, name = ?, updated_at = ? WHERE id = ?")
        .bind(lid)
        .bind(name)
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn find_status(c: &mut Conn, team_id: &str, name: &str) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar("SELECT id FROM statuses WHERE team_id = ? AND name = ? COLLATE NOCASE AND linear_id IS NULL")
        .bind(team_id)
        .bind(name)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn status_name_type(c: &mut Conn, id: &str) -> ApiResult<(String, String)> {
    Ok(
        backend::query_as("SELECT name, type FROM statuses WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn update_status(
    c: &mut Conn,
    lid: &str,
    name: &str,
    color: String,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE statuses SET linear_id = ?, name = ?, color = ? WHERE id = ?")
        .bind(lid)
        .bind(name)
        .bind(color)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_status(
    c: &mut Conn,
    id: &str,
    team_id: &str,
    name: &str,
    kind: &str,
    color: String,
    position: i64,
    lid: &str,
) -> ApiResult<()> {
    // Only a started status can be a review status (LLM-861).
    let review = llmtodo_core::is_default_review_status(name) && kind == "started";
    backend::query("INSERT INTO statuses (id, team_id, name, type, color, position, linear_id, review, review_role) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(team_id)
        .bind(name)
        .bind(kind)
        .bind(color)
        .bind(position)
        .bind(lid)
        .bind(review)
        .bind(review.then_some("owner"))
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn find_label(
    c: &mut Conn,
    group: &Option<String>,
    name: &str,
) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar("SELECT id FROM labels WHERE coalesce(group_id, '') = coalesce(?, '') AND name = ? COLLATE NOCASE AND linear_id IS NULL")
        .bind(group)
        .bind(name)
        .fetch_optional(&mut *c)
        .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_label(
    c: &mut Conn,
    lid: &str,
    name: &str,
    color: String,
    description: Option<String>,
    group: &Option<String>,
    is_group: bool,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE labels SET linear_id = ?, name = ?, color = ?, description = ?, group_id = ?, is_group = ? WHERE id = ?")
        .bind(lid)
        .bind(name)
        .bind(color)
        .bind(description)
        .bind(group)
        .bind(is_group)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_label(
    c: &mut Conn,
    id: &str,
    name: &str,
    group: &Option<String>,
    is_group: bool,
    color: String,
    description: Option<String>,
    lid: &str,
) -> ApiResult<()> {
    backend::query("INSERT INTO labels (id, name, group_id, is_group, color, description, linear_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(name)
        .bind(group)
        .bind(is_group)
        .bind(color)
        .bind(description)
        .bind(lid)
        .bind(now())
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn update_project(
    c: &mut Conn,
    name: &str,
    description: &str,
    state: &str,
    deleted: Option<String>,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE projects SET name = ?, description = ?, state = ?, deleted_at = ? WHERE id = ?",
    )
    .bind(name)
    .bind(description)
    .bind(state)
    .bind(deleted)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn find_project_by_name(c: &mut Conn, name: &str) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar(
        "SELECT id FROM projects WHERE name = ? COLLATE NOCASE AND linear_id IS NULL",
    )
    .bind(name)
    .fetch_optional(&mut *c)
    .await?)
}

pub async fn set_project_linear_id(c: &mut Conn, lid: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE projects SET linear_id = ? WHERE id = ?")
        .bind(lid)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn project_slug_taken(c: &mut Conn, slug: &str) -> ApiResult<Option<i64>> {
    Ok(
        backend::query_scalar("SELECT CAST(1 AS BIGINT) FROM projects WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&mut *c)
            .await?,
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_project(
    c: &mut Conn,
    id: &str,
    slug: &str,
    name: &str,
    description: &str,
    state: &str,
    lid: &str,
    created: String,
    updated: String,
    deleted: Option<String>,
) -> ApiResult<()> {
    backend::query("INSERT INTO projects (id, slug, name, description, state, linear_id, created_at, updated_at, deleted_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(slug)
        .bind(name)
        .bind(description)
        .bind(state)
        .bind(lid)
        .bind(created)
        .bind(updated)
        .bind(deleted)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn update_milestone(
    c: &mut Conn,
    name: &str,
    description: String,
    target_date: Option<String>,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE milestones SET name = ?, description = ?, target_date = ? WHERE id = ?")
        .bind(name)
        .bind(description)
        .bind(target_date)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_milestone(
    c: &mut Conn,
    id: &str,
    project_id: &str,
    name: &str,
    description: String,
    target_date: Option<String>,
    position: i64,
    lid: &str,
) -> ApiResult<()> {
    backend::query("INSERT INTO milestones (id, project_id, name, description, target_date, position, linear_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(project_id)
        .bind(name)
        .bind(description)
        .bind(target_date)
        .bind(position)
        .bind(lid)
        .bind(now())
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn document_body(c: &mut Conn, id: &str) -> ApiResult<(String, i64)> {
    Ok(
        backend::query_as("SELECT body, version FROM documents WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn update_document(
    c: &mut Conn,
    title: &str,
    body: &str,
    version: i64,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE documents SET title = ?, body = ?, version = ?, updated_at = ? WHERE id = ?",
    )
    .bind(title)
    .bind(body)
    .bind(version)
    .bind(now())
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn document_slug_taken(
    c: &mut Conn,
    project_id: &str,
    slug: &str,
) -> ApiResult<Option<i64>> {
    Ok(backend::query_scalar(
        "SELECT CAST(1 AS BIGINT) FROM documents WHERE project_id = ? AND slug = ?",
    )
    .bind(project_id)
    .bind(slug)
    .fetch_optional(&mut *c)
    .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_document(
    c: &mut Conn,
    id: &str,
    project_id: &str,
    slug: &str,
    title: &str,
    body: &str,
    lid: &str,
    actor_id: String,
    created: String,
    updated: String,
    deleted: Option<String>,
) -> ApiResult<()> {
    backend::query("INSERT INTO documents (id, project_id, slug, title, body, linear_id, created_by, created_at, updated_at, deleted_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(project_id)
        .bind(slug)
        .bind(title)
        .bind(body)
        .bind(lid)
        .bind(actor_id)
        .bind(created)
        .bind(updated)
        .bind(deleted)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_parent(c: &mut Conn, parent: &Option<String>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET parent_id = ? WHERE id = ? AND parent_id IS DISTINCT FROM ?")
        .bind(parent)
        .bind(id)
        .bind(parent)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn find_relation(
    c: &mut Conn,
    kind: &str,
    a: &str,
    b: &str,
) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar(
        "SELECT id FROM relations WHERE type = ? AND ((from_id = ? AND to_id = ?) OR (? = 'related' AND from_id = ? AND to_id = ?))",
    )
        .bind(kind)
        .bind(a)
        .bind(b)
        .bind(kind)
        .bind(b)
        .bind(a)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn link_relation(c: &mut Conn, lid: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE relations SET linear_id = coalesce(linear_id, ?) WHERE id = ?")
        .bind(lid)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn insert_relation(
    c: &mut Conn,
    kind: &str,
    from: &str,
    to: &str,
    lid: &str,
    actor_id: String,
) -> ApiResult<()> {
    backend::query("INSERT INTO relations (id, type, from_id, to_id, linear_id, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(new_id())
        .bind(kind)
        .bind(from)
        .bind(to)
        .bind(lid)
        .bind(actor_id)
        .bind(now())
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn changed_here(c: &mut Conn, issue_id: &str, actor: &str) -> ApiResult<Option<i64>> {
    Ok(backend::query_scalar(
        "SELECT CAST(1 AS BIGINT) FROM activity WHERE issue_id = ?1 AND actor_id IS DISTINCT FROM ?2
         AND seq > coalesce((SELECT max(seq) FROM activity WHERE issue_id = ?1 AND actor_id = ?2), 0) LIMIT 1",
    )
        .bind(issue_id)
        .bind(actor)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn team_key(c: &mut Conn, team_id: &str) -> ApiResult<String> {
    Ok(backend::query_scalar("SELECT key FROM teams WHERE id = ?")
        .bind(team_id)
        .fetch_one(&mut *c)
        .await?)
}

pub async fn issue_by_key(c: &mut Conn, key: &str) -> ApiResult<Option<(String, Option<String>)>> {
    Ok(backend::query_as("SELECT i.id, i.linear_id FROM issue_keys k JOIN issues i ON i.id = k.issue_id WHERE k.key = ?")
        .bind(key)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn issue_fields(
    c: &mut Conn,
    id: &str,
) -> ApiResult<(
    String,
    String,
    i64,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    Ok(backend::query_as("SELECT title, description, description_version, status_id, priority, assignee_id, project_id, milestone_id, deleted_at FROM issues WHERE id = ?")
        .bind(id)
        .fetch_one(&mut *c)
        .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_issue(
    c: &mut Conn,
    lid: &str,
    title: &str,
    description: &str,
    version: i64,
    status_id: &str,
    priority: i64,
    assignee: &Option<String>,
    project: &Option<String>,
    milestone: &Option<String>,
    completed: &Option<String>,
    deleted: &Option<String>,
    same: bool,
    updated: &str,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE issues SET linear_id = ?, title = ?, description = ?, description_version = ?, status_id = ?, priority = ?, assignee_id = ?,
                 project_id = ?, milestone_id = ?, completed_at = ?, deleted_at = ?, updated_at = CASE WHEN ? = 1 THEN updated_at ELSE ? END WHERE id = ?",
    )
        .bind(lid)
        .bind(title)
        .bind(description)
        .bind(version)
        .bind(status_id)
        .bind(priority)
        .bind(assignee)
        .bind(project)
        .bind(milestone)
        .bind(completed)
        .bind(deleted)
        .bind(same)
        .bind(updated)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_issue(
    c: &mut Conn,
    id: &str,
    team_id: &str,
    number: i64,
    key: &str,
    title: &str,
    description: &str,
    status_id: &str,
    priority: i64,
    assignee: &Option<String>,
    project: &Option<String>,
    milestone: &Option<String>,
    lid: &str,
    creator: String,
    created: &str,
    updated: &str,
    completed: &Option<String>,
    deleted: &Option<String>,
) -> ApiResult<()> {
    backend::query(
        "INSERT INTO issues (id, team_id, number, key, title, description, status_id, priority, assignee_id, project_id, milestone_id,
                 linear_id, created_by, created_at, updated_at, completed_at, deleted_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
        .bind(id)
        .bind(team_id)
        .bind(number)
        .bind(key)
        .bind(title)
        .bind(description)
        .bind(status_id)
        .bind(priority)
        .bind(assignee)
        .bind(project)
        .bind(milestone)
        .bind(lid)
        .bind(creator)
        .bind(created)
        .bind(updated)
        .bind(completed)
        .bind(deleted)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn add_issue_key(c: &mut Conn, key: &str, id: &str) -> ApiResult<()> {
    backend::query("INSERT INTO issue_keys (key, issue_id) VALUES (?, ?) ON CONFLICT DO NOTHING")
        .bind(key)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn finished_status_type(c: &mut Conn, id: &str) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar("SELECT s.type FROM issues i JOIN statuses s ON s.id = i.status_id WHERE i.id = ? AND s.type IN ('completed', 'canceled')")
        .bind(id)
        .fetch_optional(&mut *c)
        .await?)
}

pub async fn set_waiting_on(c: &mut Conn, waiting: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET waiting_on = ? WHERE id = ?")
        .bind(waiting)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn clear_issue_labels(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("DELETE FROM issue_labels WHERE issue_id = ?")
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn add_issue_label(c: &mut Conn, id: &str, label_id: &str) -> ApiResult<()> {
    backend::query(
        "INSERT INTO issue_labels (issue_id, label_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(label_id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn update_attachment(
    c: &mut Conn,
    lid: &str,
    title: Option<String>,
    subtitle: Option<String>,
    metadata: String,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE attachments SET linear_id = ?, title = ?, subtitle = ?, metadata = ? WHERE id = ?",
    )
    .bind(lid)
    .bind(title)
    .bind(subtitle)
    .bind(metadata)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_attachment(
    c: &mut Conn,
    issue_id: &str,
    kind: &str,
    url: &str,
    title: Option<String>,
    subtitle: Option<String>,
    metadata: String,
    lid: &str,
    actor_id: String,
    created: String,
) -> ApiResult<()> {
    backend::query("INSERT INTO attachments (id, issue_id, kind, url, title, subtitle, source, metadata, linear_id, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, 'linear', ?, ?, ?, ?)")
        .bind(new_id())
        .bind(issue_id)
        .bind(kind)
        .bind(url)
        .bind(title)
        .bind(subtitle)
        .bind(metadata)
        .bind(lid)
        .bind(actor_id)
        .bind(created)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn comment_body(c: &mut Conn, id: &str) -> ApiResult<(String, i64)> {
    Ok(
        backend::query_as("SELECT body, version FROM comments WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn update_comment(
    c: &mut Conn,
    body: &str,
    version: i64,
    updated: String,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE comments SET body = ?, version = ?, updated_at = ? WHERE id = ?")
        .bind(body)
        .bind(version)
        .bind(updated)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_comment(
    c: &mut Conn,
    id: &str,
    issue_id: &str,
    parent: Option<String>,
    author: Option<String>,
    body: &str,
    lid: &str,
    created: String,
    updated: String,
) -> ApiResult<()> {
    backend::query("INSERT INTO comments (id, issue_id, parent_id, author_id, body, linear_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(issue_id)
        .bind(parent)
        .bind(author)
        .bind(body)
        .bind(lid)
        .bind(created)
        .bind(updated)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// A file's bytes, when the database holds them.
pub async fn file_content(c: &mut Conn, hash: &str) -> ApiResult<Option<Vec<u8>>> {
    Ok(
        backend::query_scalar::<Option<Vec<u8>>>("SELECT content FROM files WHERE hash = ?")
            .bind(hash)
            .fetch_optional(&mut *c)
            .await?
            .flatten(),
    )
}

pub async fn file_mime(c: &mut Conn, hash: &str) -> ApiResult<Option<Option<String>>> {
    Ok(
        backend::query_scalar("SELECT mime FROM files WHERE hash = ?")
            .bind(hash)
            .fetch_optional(&mut *c)
            .await?,
    )
}
