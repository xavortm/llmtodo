//! Links and files attached to issues.

use crate::store::backend::Conn;
use llmtodo_api_types::{Attachment, AttachmentKind};

use crate::db::{now, parse_ts, parse_uuid};
use crate::error::{ApiError, ApiResult};
use crate::store::backend;

#[derive(sqlx::FromRow)]
struct AttachmentRow {
    id: String,
    kind: String,
    url: String,
    title: Option<String>,
    subtitle: Option<String>,
    source: String,
    metadata: String,
    created_at: String,
}

fn attachment(r: AttachmentRow) -> Attachment {
    Attachment {
        id: parse_uuid(&r.id),
        kind: r.kind.parse().unwrap_or(AttachmentKind::Link),
        url: r.url,
        title: r.title,
        subtitle: r.subtitle,
        source: r.source,
        metadata: serde_json::from_str(&r.metadata).unwrap_or(serde_json::Value::Null),
        created_at: parse_ts(&r.created_at),
    }
}

pub async fn attachments(conn: &mut Conn, issue_id: &str) -> ApiResult<Vec<Attachment>> {
    let rows = backend::query_as::<AttachmentRow>("SELECT id, kind, url, title, subtitle, source, metadata, created_at FROM attachments WHERE issue_id = ? ORDER BY created_at")
        .bind(issue_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.into_iter().map(attachment).collect())
}

pub async fn attachment_by_id(conn: &mut Conn, id: &str) -> ApiResult<(String, Attachment)> {
    let issue_id: String = backend::query_scalar("SELECT issue_id FROM attachments WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ApiError::not_found("attachment", id))?;
    let r = backend::query_as::<AttachmentRow>("SELECT id, kind, url, title, subtitle, source, metadata, created_at FROM attachments WHERE id = ?")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    Ok((issue_id, attachment(r)))
}

/// The number of a GitHub pull request URL, such as
/// `https://github.com/o/r/pull/12`, or None for any other URL (LLM-856).
/// A web URL with its scheme and host in lowercase, and `www.github.com`
/// as `https://github.com`, the form the GitHub sync attaches. The path
/// keeps its case. Any other URL comes back as it is.
pub fn canonical_web(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return url.to_string();
    }
    let (host, path) = match rest.find(['/', '?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let host = host.to_ascii_lowercase();
    if host == "github.com" || host == "www.github.com" {
        return format!("https://github.com{path}");
    }
    format!("{scheme}://{host}{path}")
}

pub fn pr_number(url: &str) -> Option<u64> {
    // Scheme and host ignore case; the number is digits either way.
    let u = url.trim().to_ascii_lowercase();
    let u = u.as_str();
    let rest = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))?;
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = rest.strip_prefix("github.com/")?;
    let mut parts = rest.splitn(5, '/');
    let (owner, repo, pull, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() || pull != "pull" {
        return None;
    }
    let digits = number.split(['?', '#']).next().unwrap_or_default();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Guesses the kind of an attachment from its URL.
pub fn guess_kind(url: &str) -> AttachmentKind {
    let lower = url.trim().to_ascii_lowercase();
    let u = url.trim();
    if pr_number(u).is_some() {
        AttachmentKind::PullRequest
    } else if lower.contains("github.com/") && lower.contains("/commit/") {
        AttachmentKind::Commit
    } else if u.starts_with('/')
        || u.starts_with("~/")
        || u.get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
        || u.starts_with("./")
    {
        AttachmentKind::Path
    } else {
        AttachmentKind::Link
    }
}

/// The attachment `issue update --pr` made for a URL, if it is still there.
/// The source `pr` tells it from one a person or the GitHub sync attached.
pub async fn pr_attachment(c: &mut Conn, issue_id: &str, url: &str) -> ApiResult<Option<String>> {
    Ok(backend::query_scalar(
        "SELECT id FROM attachments WHERE issue_id = ? AND url = ? AND source = 'pr'",
    )
    .bind(issue_id)
    .bind(url)
    .fetch_optional(&mut *c)
    .await?)
}

/// Gives an attachment `--pr` made to a person.
pub async fn claim_from_pr(c: &mut Conn, source: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE attachments SET source = ? WHERE id = ? AND source = 'pr'")
        .bind(source)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn id_by_url(c: &mut Conn, issue_id: &str, url: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT id FROM attachments WHERE issue_id = ? AND url = ?")
            .bind(issue_id)
            .bind(url)
            .fetch_optional(&mut *c)
            .await?,
    )
}

pub async fn update_title_metadata(
    c: &mut Conn,
    title: Option<&str>,
    metadata: String,
    id: &str,
) -> ApiResult<()> {
    // Skips the row when nothing differs, so a PR read again counts as no
    // change. `IS DISTINCT FROM`, not SQLite's `IS NOT`: Postgres has only
    // the first (LLM-812).
    backend::query(
        "UPDATE attachments SET title = coalesce(?1, title),
             metadata = CASE WHEN ?2 = '{}' THEN metadata ELSE ?2 END
         WHERE id = ?3
           AND (title IS DISTINCT FROM coalesce(?1, title)
                OR metadata IS DISTINCT FROM CASE WHEN ?2 = '{}' THEN metadata ELSE ?2 END)",
    )
    .bind(title)
    .bind(&metadata)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    c: &mut Conn,
    id: &str,
    issue_id: &str,
    kind: &str,
    url: &str,
    title: Option<&str>,
    source: &str,
    metadata: String,
    actor_id: String,
) -> ApiResult<()> {
    backend::query("INSERT INTO attachments (id, issue_id, kind, url, title, source, metadata, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(issue_id)
        .bind(kind)
        .bind(url)
        .bind(title)
        .bind(source)
        .bind(metadata)
        .bind(actor_id)
        .bind(now())
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn delete(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("DELETE FROM attachments WHERE id = ?")
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_urls_have_a_lowercase_scheme_and_host() {
        assert_eq!(
            canonical_web("HTTPS://WWW.GitHub.com/Owner/Repo/pull/10"),
            "https://github.com/Owner/Repo/pull/10"
        );
        assert_eq!(
            canonical_web("http://GitHub.com/o/r/pull/1"),
            "https://github.com/o/r/pull/1"
        );
        assert_eq!(canonical_web("HTTP://Ghe.Corp/O/r"), "http://ghe.corp/O/r");
        assert_eq!(canonical_web("https://x.io?Q=1"), "https://x.io?Q=1");
        assert_eq!(canonical_web("/Users/A/b"), "/Users/A/b");
    }

    #[test]
    fn only_github_pull_urls_have_a_pr_number() {
        assert_eq!(pr_number("https://github.com/o/r/pull/12"), Some(12));
        assert_eq!(pr_number("https://github.com/o/r/pull/12/files"), Some(12));
        assert_eq!(pr_number("https://www.github.com/o/r/pull/3#x"), Some(3));
        assert_eq!(pr_number("https://evil.example/pull/1"), None);
        assert_eq!(pr_number("https://github.com/o/r/issues/1"), None);
        assert_eq!(pr_number("https://github.com/o/r/pull/abc"), None);
        assert_eq!(pr_number("https://notgithub.com/o/r/pull/1"), None);
        assert_eq!(pr_number("HTTPS://GitHub.com/o/r/pull/9"), Some(9));
        assert_eq!(guess_kind("FILE:///tmp/x"), AttachmentKind::Path);
    }
}
