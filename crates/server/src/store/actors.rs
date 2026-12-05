use std::collections::HashMap;

use crate::store::backend::{Conn, Pool};
use llmtodo_api_types::{Actor, ActorInput, ActorKind};

use crate::db::{new_id, now, parse_uuid};
use crate::error::{ApiError, ApiResult};
use crate::store::backend;

pub const OWNER_NAME: &str = "owner";

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    kind: String,
    name: String,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    is_owner: i64,
}

fn to_actor(r: Row) -> Actor {
    Actor {
        id: parse_uuid(&r.id),
        kind: r.kind.parse().unwrap_or(ActorKind::Human),
        name: r.name,
        harness: r.harness,
        model: r.model,
        effort: r.effort,
        is_owner: r.is_owner == 1,
    }
}

const COLS: &str = "id, kind, name, harness, model, effort, is_owner";

pub fn agent_name(harness: Option<&str>, model: Option<&str>, effort: Option<&str>) -> String {
    let parts: Vec<&str> = [harness, model, effort]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        "agent".into()
    } else {
        parts.join("/")
    }
}

/// Makes sure the owner and the built-in system actors exist.
pub async fn seed(pool: &Pool) -> anyhow::Result<()> {
    backend::query("INSERT INTO actors (id, kind, name, is_owner, created_at) VALUES (?, 'human', ?, 1, ?) ON CONFLICT DO NOTHING")
        .bind(new_id())
        .bind(OWNER_NAME)
        .bind(now())
        .execute(pool)
        .await?;
    for name in ["github", "linear-import", "migration"] {
        backend::query("INSERT INTO actors (id, kind, name, created_at) VALUES (?, 'system', ?, ?) ON CONFLICT DO NOTHING")
            .bind(new_id())
            .bind(name)
            .bind(now())
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Finds or creates the actor a request names. With `store` false, as for
/// a read, a new actor is not stored: it comes back with a nil ID until its
/// first write (LLM-854).
pub async fn resolve_input(pool: &Pool, input: &ActorInput, store: bool) -> ApiResult<Actor> {
    // Each part is one short line, as the app and tables show it (LLM-847).
    // The client detects most parts on its own, so a bad one is cleaned, not
    // refused: refusing would lock the caller out of every command.
    let clean = |s: &Option<String>, max: usize| {
        s.as_deref()
            .map(|s| llmtodo_core::clean_line(s, max))
            .filter(|s| !s.is_empty())
    };
    match input.kind {
        ActorKind::Agent => {
            let (h, m, e) = (
                clean(&input.harness, llmtodo_core::MAX_ACTOR_PART),
                clean(&input.model, llmtodo_core::MAX_ACTOR_PART),
                clean(&input.effort, llmtodo_core::MAX_ACTOR_PART),
            );
            let found = backend::query_as::<Row>(crate::sql!(
                "SELECT {COLS} FROM actors WHERE kind = 'agent' AND coalesce(harness, '') = coalesce(?, '') AND coalesce(model, '') = coalesce(?, '') AND coalesce(effort, '') = coalesce(?, '')"
            ))
            .bind(&h)
            .bind(&m)
            .bind(&e)
            .fetch_optional(pool)
            .await?;
            if let Some(r) = found {
                return Ok(to_actor(r));
            }
            let name = agent_name(h.as_deref(), m.as_deref(), e.as_deref());
            if !store {
                return Ok(unstored(ActorKind::Agent, name, h, m, e));
            }
            backend::query("INSERT INTO actors (id, kind, name, harness, model, effort, created_at) VALUES (?, 'agent', ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING")
                .bind(new_id())
                .bind(&name)
                .bind(&h)
                .bind(&m)
                .bind(&e)
                .bind(now())
                .execute(pool)
                .await?;
            Box::pin(resolve_input(pool, input, store)).await
        }
        ActorKind::Human => match clean(&input.name, llmtodo_core::MAX_NAME) {
            None => owner(pool).await,
            Some(name) if name.eq_ignore_ascii_case(OWNER_NAME) => owner(pool).await,
            Some(name) => {
                if let Some(r) = backend::query_as::<Row>(crate::sql!(
                    "SELECT {COLS} FROM actors WHERE kind = 'human' AND name = ?"
                ))
                .bind(&name)
                .fetch_optional(pool)
                .await?
                {
                    return Ok(to_actor(r));
                }
                if !store {
                    return Ok(unstored(ActorKind::Human, name, None, None, None));
                }
                backend::query("INSERT INTO actors (id, kind, name, created_at) VALUES (?, 'human', ?, ?) ON CONFLICT DO NOTHING")
                    .bind(new_id())
                    .bind(&name)
                    .bind(now())
                    .execute(pool)
                    .await?;
                Box::pin(resolve_input(pool, input, store)).await
            }
        },
        ActorKind::System => Err(ApiError::forbidden("clients cannot act as a system actor")),
    }
}

/// An actor a read named that is not stored yet: its ID is nil, so it owns
/// no claims or work.
fn unstored(
    kind: ActorKind,
    name: String,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
) -> Actor {
    Actor {
        id: llmtodo_api_types::ActorId::nil(),
        kind,
        name,
        harness,
        model,
        effort,
        is_owner: false,
    }
}

pub async fn owner(pool: &Pool) -> ApiResult<Actor> {
    let r = backend::query_as::<Row>(crate::sql!("SELECT {COLS} FROM actors WHERE is_owner = 1"))
        .fetch_one(pool)
        .await?;
    Ok(to_actor(r))
}

pub async fn system(pool: &Pool, name: &str) -> ApiResult<Actor> {
    let r = backend::query_as::<Row>(crate::sql!(
        "SELECT {COLS} FROM actors WHERE kind = 'system' AND name = ?"
    ))
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(to_actor(r))
}

pub async fn all(conn: &mut Conn) -> ApiResult<HashMap<String, Actor>> {
    let rows =
        backend::query_as::<Row>(crate::sql!("SELECT {COLS} FROM actors ORDER BY created_at"))
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.id.clone(), to_actor(r)))
        .collect())
}

/// The IDs of the actors whose name holds `part`, ignoring case.
pub async fn ids_with_name_containing(conn: &mut Conn, part: &str) -> ApiResult<Vec<String>> {
    Ok(
        backend::query_scalar("SELECT id FROM actors WHERE instr(lower(name), lower(?)) > 0")
            .bind(part)
            .fetch_all(&mut *conn)
            .await?,
    )
}

/// Resolves `me`, `owner`, an ID or a name. Returns the actor ID.
pub async fn resolve_ref(conn: &mut Conn, me: &Actor, r: &str) -> ApiResult<String> {
    let r = r.trim();
    if r.eq_ignore_ascii_case("me") || r == "@me" {
        return Ok(me.id.to_string());
    }
    let row: Option<String> = if r.eq_ignore_ascii_case(OWNER_NAME) {
        backend::query_scalar("SELECT id FROM actors WHERE is_owner = 1")
            .fetch_optional(&mut *conn)
            .await?
    } else {
        backend::query_scalar("SELECT id FROM actors WHERE id = ? OR name = ? COLLATE NOCASE ORDER BY is_owner DESC LIMIT 1")
            .bind(r)
            .bind(r)
            .fetch_optional(&mut *conn)
            .await?
    };
    row.ok_or_else(|| ApiError::not_found("actor", r))
}
