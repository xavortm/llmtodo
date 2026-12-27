//! Links and files attached to issues.

use llmtodo_api_types::*;
use serde_json::json;

use super::issues::touch_updated;
use super::j;
use crate::db::new_id;
use crate::error::{ApiError, ApiResult};
use crate::state::Write;
use crate::store::{self, attachments, issues};

/// The longest attachment URL, in characters.
const MAX_URL: usize = 4096;

/// Checks a URL a person attaches: an http or https link, a `file://` URL,
/// or an absolute path. Other schemes, such as `javascript:` or `data:`,
/// and bare words are refused, since the app opens these links (LLM-856).
pub fn check_url(url: &str) -> ApiResult<()> {
    let url = llmtodo_core::single_line("attachment URL", url, MAX_URL)?;
    if url.is_empty() {
        return Err(ApiError::validation("attachment URL is empty"));
    }
    let scheme = url.split_once(':').filter(|(s, _)| {
        s.len() > 1
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    // An allowed scheme also needs `//` and something after it, so
    // `https:` or `file:/etc/passwd` are refused.
    let ok = match scheme {
        Some((s, rest)) => {
            ["http", "https", "file"].contains(&s.to_ascii_lowercase().as_str())
                && rest.strip_prefix("//").is_some_and(|t| !t.is_empty())
        }
        // `//host/x` is a URL with no scheme, not a path.
        None => (url.starts_with('/') && !url.starts_with("//")) || url.starts_with("~/"),
    };
    if !ok {
        return Err(ApiError::validation(format!(
            "attachment URL must be an http or https link, a file:// URL or an absolute path, got {url:?}"
        ))
        .with_details(json!({ "field": "url", "rule": "url_scheme" })));
    }
    Ok(())
}

pub async fn add(w: &mut Write<'_>, r: &str, req: CreateAttachment) -> ApiResult<String> {
    let row = issues::resolve_live(w.c(), r).await?;
    // The form `--pr` and the GitHub sync store, so the same PR matches.
    let url = store::attachments::canonical_web(req.url.trim());
    check_url(&url)?;
    // A URL is attached once per issue by hand. Attaching one that `--pr`
    // or the GitHub sync attached makes it the person's; the same URL with
    // a title renames it; a replayed offline add is done.
    if let Some(id) = store::attachments::id_by_url(w.c(), &row.id, &url).await? {
        let (_, existing) = attachments::attachment_by_id(w.c(), &id).await?;
        if existing.source != "manual" || req.title.is_some() || crate::offline::replaying() {
            return attach(
                w,
                &row.id,
                &url,
                req.title.as_deref(),
                None,
                "manual",
                serde_json::Value::Object(Default::default()),
            )
            .await;
        }
        return Err(ApiError::conflict(format!(
            "{} already has an attachment with the URL {url:?}",
            row.key
        ))
        .with_details(json!({ "reason": "duplicate", "entity": "attachment", "field": "url", "value": url, "id": id })));
    }
    let id = attach(
        w,
        &row.id,
        &url,
        req.title.as_deref(),
        req.kind,
        "manual",
        serde_json::Value::Object(Default::default()),
    )
    .await?;

    Ok(id)
}

/// Adds an attachment, or updates the title and metadata of the one with the
/// same URL. Returns its ID.
pub async fn attach(
    w: &mut Write<'_>,
    issue_id: &str,
    url: &str,
    title: Option<&str>,
    kind: Option<AttachmentKind>,
    source: &str,
    metadata: serde_json::Value,
) -> ApiResult<String> {
    let ctx = w.ctx;
    let kind = kind.unwrap_or_else(|| attachments::guess_kind(url));
    let existing: Option<String> = store::attachments::id_by_url(w.c(), issue_id, url).await?;
    if let Some(id) = existing {
        store::attachments::update_title_metadata(w.c(), title, metadata.to_string(), &id).await?;
        // A PR `--pr` attached that a person attaches again is theirs, so a
        // later `--pr` keeps it. A sync refresh does not take it over, so
        // `--pr` still replaces its own.
        if source == "manual" {
            store::attachments::claim_from_pr(w.c(), source, &id).await?;
        }
        return Ok(id);
    }
    let id = if url.starts_with(llmtodo_core::images::FILES_PATH) {
        super::files::attachment_id(issue_id, url)
    } else {
        new_id()
    };
    store::attachments::insert(
        w.c(),
        &id,
        issue_id,
        kind.as_str(),
        url,
        title,
        source,
        metadata.to_string(),
        ctx.actor_id(),
    )
    .await?;
    w.event(
        EntityType::Attachment,
        &id,
        Some(issue_id),
        ActivityField::Attached,
        None,
        // A stored image has a name, which says more than its hash.
        j(match (kind, title) {
            (AttachmentKind::File, Some(title)) => {
                json!({ "url": url, "kind": kind, "title": title })
            }
            _ => json!({ "url": url, "kind": kind }),
        }),
    )
    .await?;
    touch_updated(w, issue_id).await?;
    Ok(id)
}

pub async fn detach(w: &mut Write<'_>, id: &str) -> ApiResult<()> {
    let (issue_id, a) = attachments::attachment_by_id(w.c(), id).await?;
    store::attachments::delete(w.c(), id).await?;
    w.event(
        EntityType::Attachment,
        id,
        Some(&issue_id),
        ActivityField::Detached,
        j(json!({ "url": a.url })),
        None,
    )
    .await?;
    touch_updated(w, &issue_id).await?;

    Ok(())
}
