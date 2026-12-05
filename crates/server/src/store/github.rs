//! Github.

use crate::error::ApiResult;
use crate::store::backend;
use crate::store::backend::Conn;

pub async fn issues_claimed_on_branch(c: &mut Conn, branch: &str) -> ApiResult<Vec<String>> {
    Ok(backend::query_scalar(
        "SELECT DISTINCT issue_id FROM claims WHERE branch = ? AND ended_at IS NULL",
    )
    .bind(branch)
    .fetch_all(&mut *c)
    .await?)
}

pub async fn issues_with_attachment(c: &mut Conn, url: &str) -> ApiResult<Vec<String>> {
    Ok(
        backend::query_scalar("SELECT DISTINCT issue_id FROM attachments WHERE url = ?")
            .bind(url)
            .fetch_all(&mut *c)
            .await?,
    )
}

pub async fn repos(
    c: &mut Conn,
) -> ApiResult<Vec<(String, String, Option<String>, Option<String>)>> {
    Ok(
        backend::query_as::<(String, String, Option<String>, Option<String>)>(
            // A trashed project's repos are not polled (LLM-859).
            "SELECT r.project_id, r.repo, r.etag, r.last_polled_at FROM project_repos r JOIN projects p ON p.id = r.project_id WHERE p.deleted_at IS NULL ORDER BY r.repo",
        )
        .fetch_all(&mut *c)
        .await?,
    )
}

pub async fn attachment_count(c: &mut Conn, issue_id: &str) -> ApiResult<i64> {
    Ok(
        backend::query_scalar("SELECT count(*) FROM attachments WHERE issue_id = ?")
            .bind(issue_id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn has_attachment(c: &mut Conn, issue_id: &str, url: &str) -> ApiResult<Option<i64>> {
    Ok(backend::query_scalar(
        "SELECT CAST(1 AS BIGINT) FROM attachments WHERE issue_id = ? AND url = ?",
    )
    .bind(issue_id)
    .bind(url)
    .fetch_optional(&mut *c)
    .await?)
}

pub async fn save_poll(
    c: &mut Conn,
    etag: &Option<String>,
    started: &str,
    project_id: &str,
    repo: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE project_repos SET etag = ?, last_polled_at = ? WHERE project_id = ? AND repo = ?",
    )
    .bind(etag)
    .bind(started)
    .bind(project_id)
    .bind(repo)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The linked repos: (in live projects, in trashed ones).
pub async fn repo_count(c: &mut Conn) -> ApiResult<(i64, i64)> {
    Ok(backend::query_as(
        "SELECT coalesce(sum(CASE WHEN p.deleted_at IS NULL THEN 1 ELSE 0 END), 0), coalesce(sum(CASE WHEN p.deleted_at IS NULL THEN 0 ELSE 1 END), 0) FROM project_repos r JOIN projects p ON p.id = r.project_id",
    )
        .fetch_one(&mut *c)
        .await?)
}
