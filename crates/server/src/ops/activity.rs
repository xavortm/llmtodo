//! The activity feed.

use crate::store::backend::Conn;
use llmtodo_api_types::*;

use crate::error::ApiResult;
use crate::store::{activity, issues};

/// One page of events. `reload` tells a client that its seq was pruned.
pub async fn page(c: &mut Conn, q: &ActivityQuery) -> ApiResult<ActivityPage> {
    let issue_id = match &q.issue {
        Some(r) => Some(issues::resolve_id(c, r).await?),
        None => None,
    };
    let after = q.after_seq.unwrap_or(0);
    let limit = q.limit.unwrap_or(500).clamp(1, MAX_ACTIVITY_PAGE) as i64;
    let page = activity::page(c, after, issue_id.as_deref(), limit).await?;
    let first = page.first_seq;
    let reload = q.after_seq.is_some() && first > 0 && after < first - 1;
    Ok(ActivityPage {
        events: page.events,
        last_seq: page.last_seq,
        reload,
    })
}
