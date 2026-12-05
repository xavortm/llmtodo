//! Loading, resolving and querying issues.

use std::collections::HashMap;

use crate::store::backend::Row as DbRow;
use crate::store::backend::{Backend, Conn, Pool, QueryBuilder};
use base64::Engine;
use llmtodo_api_types::{
    ANALYZING_EXPIRY_SECS, Actor, AnalyzingSummary, ClaimSummary, Issue, IssueKey, IssueLink,
    IssueQuery, Priority, WaitingOn, WantedExecutor,
};
use serde_json::Value;

use crate::db::{now, parse_ts, parse_ts_opt, parse_uuid};
use crate::error::{ApiError, ApiResult};
use crate::store::backend;
use crate::store::{actors, deps, filter, projects, teams};

/// Resolves a key (current or old) or an ID. Trashed issues resolve too;
/// callers that need a live issue check `deleted_at`.
pub async fn resolve_id(conn: &mut Conn, r: &str) -> ApiResult<String> {
    let r = r.trim();
    if let Ok(key) = r.parse::<IssueKey>() {
        let id: Option<String> =
            backend::query_scalar("SELECT issue_id FROM issue_keys WHERE key = ?")
                .bind(key.to_string())
                .fetch_optional(&mut *conn)
                .await?;
        return id.ok_or_else(|| ApiError::not_found("issue", r));
    }
    let id: Option<String> = backend::query_scalar("SELECT id FROM issues WHERE id = ?")
        .bind(r)
        .fetch_optional(&mut *conn)
        .await?;
    id.ok_or_else(|| ApiError::not_found("issue", r))
}

/// Like [`resolve_id`], but a trashed issue counts as not found. One
/// statement finds the key and reads the row (LLM-469).
pub async fn resolve_live(conn: &mut Conn, r: &str) -> ApiResult<IssueRow> {
    let trimmed = r.trim();
    let row = match trimmed.parse::<IssueKey>() {
        Ok(key) => backend::query_as::<IssueRow>(crate::sql!(
            "{SELECT} WHERE i.id = (SELECT issue_id FROM issue_keys WHERE key = ?)"
        ))
        .bind(true)
        .bind(key.to_string()),
        Err(_) => backend::query_as::<IssueRow>(crate::sql!("{SELECT} WHERE i.id = ?"))
            .bind(true)
            .bind(trimmed),
    }
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ApiError::not_found("issue", trimmed))?;
    if row.deleted_at.is_some() {
        return Err(ApiError::not_found("issue", r)
            .with_details(serde_json::json!({ "ref": r, "trashed": true })));
    }
    Ok(row)
}

#[derive(sqlx::FromRow, Clone)]
pub struct IssueRow {
    pub id: String,
    pub key: String,
    pub team_id: String,
    pub team_key: String,
    pub number: i64,
    pub title: String,
    pub description: Option<String>,
    pub description_version: i64,
    pub status_id: String,
    pub priority: i64,
    pub assignee_id: Option<String>,
    pub project_id: Option<String>,
    pub project_slug: Option<String>,
    pub milestone_id: Option<String>,
    pub milestone_name: Option<String>,
    pub parent_id: Option<String>,
    pub parent_key: Option<String>,
    pub order_step: Option<i64>,
    pub wanted_executor: String,
    pub waiting_on: Option<String>,
    pub estimate_minutes: Option<i64>,
    pub estimate_cost_usd: Option<f64>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub deleted_at: Option<String>,
}

impl IssueRow {
    pub fn executor(&self) -> WantedExecutor {
        serde_json::from_str(&self.wanted_executor).unwrap_or_default()
    }
}

const SELECT: &str = "SELECT i.id, i.key, i.team_id, t.key AS team_key, i.number, i.title,
    CASE WHEN ? = 1 THEN i.description END AS description, i.description_version, i.status_id, i.priority, i.assignee_id,
    i.project_id, p.slug AS project_slug, i.milestone_id, m.name AS milestone_name, i.parent_id, par.key AS parent_key,
    i.order_step, i.wanted_executor, i.waiting_on, i.estimate_minutes, i.estimate_cost_usd, i.created_by, i.created_at, i.updated_at, i.completed_at, i.deleted_at
    FROM issues i
    JOIN teams t ON t.id = i.team_id
    LEFT JOIN projects p ON p.id = i.project_id
    LEFT JOIN milestones m ON m.id = i.milestone_id
    LEFT JOIN issues par ON par.id = i.parent_id";

pub async fn row(conn: &mut Conn, id: &str) -> ApiResult<IssueRow> {
    backend::query_as::<IssueRow>(crate::sql!("{SELECT} WHERE i.id = ?"))
        .bind(true)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ApiError::not_found("issue", id))
}

async fn rows(conn: &mut Conn, ids: &[String], with_description: bool) -> ApiResult<Vec<IssueRow>> {
    let json = serde_json::to_string(ids)?;
    Ok(backend::query_as::<IssueRow>(crate::sql!(
        "{SELECT} WHERE i.id IN (SELECT value FROM json_each(?))"
    ))
    .bind(with_description)
    .bind(json)
    .fetch_all(&mut *conn)
    .await?)
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    issue_id: String,
    actor_id: String,
    session_id: String,
    host: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    herdr_pane: Option<String>,
    created_at: String,
}

pub async fn live_claims(
    conn: &mut Conn,
    ids: &[String],
    actors: &HashMap<String, Actor>,
) -> ApiResult<HashMap<String, ClaimSummary>> {
    let json = serde_json::to_string(ids)?;
    let rows = backend::query_as::<ClaimRow>(
        "SELECT issue_id, actor_id, session_id, host, worktree, branch, herdr_pane, created_at FROM claims
         WHERE ended_at IS NULL AND issue_id IN (SELECT value FROM json_each(?))",
    )
    .bind(json)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let actor = actors.get(&r.actor_id)?.clone();
            Some((
                r.issue_id,
                ClaimSummary {
                    actor,
                    session_id: r.session_id,
                    host: r.host,
                    worktree: r.worktree,
                    branch: r.branch,
                    herdr_pane: r.herdr_pane,
                    claimed_at: parse_ts(&r.created_at),
                },
            ))
        })
        .collect())
}

/// The oldest `seen_at` a live Analyzing mark may have now.
pub fn analyzing_cutoff() -> String {
    let t = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(ANALYZING_EXPIRY_SECS);
    crate::db::ts(t)
}

/// Live Analyzing marks by issue ID. Expired marks are left out.
pub async fn live_analyzing(
    conn: &mut Conn,
    ids: &[String],
    actors: &HashMap<String, Actor>,
) -> ApiResult<HashMap<String, AnalyzingSummary>> {
    let json = serde_json::to_string(ids)?;
    let rows: Vec<(String, String, String, String, String)> = backend::query_as(
        "SELECT issue_id, actor_id, session_id, started_at, seen_at FROM analyzing
         WHERE seen_at >= ? AND issue_id IN (SELECT value FROM json_each(?))",
    )
    .bind(analyzing_cutoff())
    .bind(json)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(issue, actor, session_id, started, seen)| {
            let actor = actors.get(&actor)?.clone();
            let seen_at = parse_ts(&seen);
            Some((
                issue,
                AnalyzingSummary {
                    actor,
                    session_id,
                    started_at: parse_ts(&started),
                    seen_at,
                    expires_at: seen_at + jiff::SignedDuration::from_secs(ANALYZING_EXPIRY_SECS),
                },
            ))
        })
        .collect())
}

/// The labels of each issue in `ids`, as `(issue, name, group)`, by group
/// and name.
async fn label_rows(
    conn: &mut Conn,
    ids: &[String],
) -> ApiResult<Vec<(String, String, Option<String>)>> {
    Ok(backend::query_as(
        "SELECT il.issue_id, l.name, g.name FROM issue_labels il JOIN labels l ON l.id = il.label_id LEFT JOIN labels g ON g.id = l.group_id
         WHERE il.issue_id IN (SELECT value FROM json_each(?)) ORDER BY coalesce(g.name, l.name) COLLATE NOCASE, l.name COLLATE NOCASE",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&mut *conn)
    .await?)
}

/// The statuses and actors that issue rows point at. A request that builds
/// issues in several steps loads them once and passes them down.
pub struct Lookup {
    pub statuses: HashMap<String, teams::StatusRow>,
    pub actors: HashMap<String, Actor>,
}

impl Lookup {
    pub async fn load(conn: &mut Conn) -> ApiResult<Self> {
        if let Some(pool) = conn.read_pool() {
            return Self::load_from(&pool).await;
        }
        Ok(Self {
            statuses: teams::status_map(conn).await?,
            actors: actors::all(conn).await?,
        })
    }

    /// Loads both parts at once on connections of `pool`. A read starts it
    /// beside its first query, so it costs no round trip of its own
    /// (LLM-651).
    pub async fn load_from(pool: &Pool) -> ApiResult<Self> {
        let (statuses, actors) = tokio::try_join!(
            async { teams::status_map(&mut pool.acquire().await?).await },
            async { actors::all(&mut pool.acquire().await?).await },
        )?;
        Ok(Self { statuses, actors })
    }

    /// Runs `first` on `conn` and loads the lookup at the same time, on
    /// Postgres outside a transaction. Elsewhere it runs them in turn.
    pub async fn beside<T>(
        conn: &mut Conn,
        first: impl AsyncFnOnce(&mut Conn) -> ApiResult<T>,
    ) -> ApiResult<(T, Self)> {
        match conn.read_pool() {
            Some(pool) => tokio::try_join!(first(conn), Self::load_from(&pool)),
            None => {
                let t = first(conn).await?;
                Ok((t, Self::load(conn).await?))
            }
        }
    }
}

/// Loads issues in the order of `ids`.
pub async fn load(
    conn: &mut Conn,
    ids: &[String],
    with_description: bool,
) -> ApiResult<Vec<Issue>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let lookup = Lookup::load(conn).await?;
    load_with(conn, ids, with_description, &lookup).await
}

/// Loads issues in the order of `ids`, with statuses and actors given.
pub async fn load_with(
    conn: &mut Conn,
    ids: &[String],
    with_description: bool,
    lookup: &Lookup,
) -> ApiResult<Vec<Issue>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let statuses = &lookup.statuses;
    let actors = &lookup.actors;
    // Each part reads only by `ids`. On Postgres, outside a transaction,
    // they run at once on their own connections, so a page costs about
    // one round trip instead of nine (LLM-465).
    let (
        rows,
        claims,
        analyzing,
        blockers,
        mut costs,
        open_questions,
        mut times,
        label_rows,
        mut reviews,
    ) = match conn.read_pool() {
        Some(pool) => {
            let c = || async { pool.acquire().await.map_err(ApiError::from) };
            tokio::try_join!(
                async { rows(&mut c().await?, ids, with_description).await },
                async { live_claims(&mut c().await?, ids, actors).await },
                async { live_analyzing(&mut c().await?, ids, actors).await },
                async { deps::Blockers::load(&mut c().await?, ids, statuses).await },
                async { crate::store::usage::cost_by_issue(&mut c().await?, ids).await },
                async { crate::store::questions::open_counts(&mut c().await?, ids).await },
                async { crate::store::usage::active_seconds_by_issue(&mut c().await?, ids).await },
                async { label_rows(&mut c().await?, ids).await },
                async { crate::store::reviews::last_by_issue(&mut c().await?, ids, actors).await },
            )?
        }
        None => (
            rows(conn, ids, with_description).await?,
            live_claims(conn, ids, actors).await?,
            live_analyzing(conn, ids, actors).await?,
            deps::Blockers::load(conn, ids, statuses).await?,
            crate::store::usage::cost_by_issue(conn, ids).await?,
            crate::store::questions::open_counts(conn, ids).await?,
            crate::store::usage::active_seconds_by_issue(conn, ids).await?,
            label_rows(conn, ids).await?,
            crate::store::reviews::last_by_issue(conn, ids, actors).await?,
        ),
    };
    // A lookup loaded earlier, such as by the write that just committed,
    // may miss a status or an actor added since. Load it again then.
    let missing = rows.iter().any(|r| {
        !statuses.contains_key(&r.status_id)
            || [&r.assignee_id, &r.created_by]
                .into_iter()
                .flatten()
                .any(|a| !actors.contains_key(a))
    });
    if missing {
        return Box::pin(load(conn, ids, with_description)).await;
    }
    let mut labels_by: HashMap<String, Vec<String>> = HashMap::new();
    for (issue, name, group) in label_rows {
        labels_by.entry(issue).or_default().push(match group {
            Some(g) => format!("{g}/{name}"),
            None => name,
        });
    }
    let mut by_id: HashMap<String, Issue> = HashMap::new();
    for r in rows {
        let status = statuses
            .get(&r.status_id)
            .map(super::teams::StatusRow::to_ref)
            .ok_or_else(|| ApiError::internal("issue has an unknown status"))?;
        let key: IssueKey = r
            .key
            .parse()
            .map_err(|_| ApiError::internal(format!("bad key {}", r.key)))?;
        let issue = Issue {
            id: parse_uuid(&r.id),
            key,
            team: r.team_key.clone(),
            title: r.title.clone(),
            status,
            priority: Priority::from_number(r.priority).unwrap_or(Priority::None),
            assignee: r.assignee_id.as_ref().and_then(|a| actors.get(a)).cloned(),
            labels: labels_by.remove(&r.id).unwrap_or_default(),
            project: r.project_slug.clone(),
            milestone: r.milestone_name.clone(),
            parent: r.parent_key.as_deref().and_then(|k| k.parse().ok()),
            order_step: r.order_step.map(|s| s as u32),
            wanted_executor: r.executor(),
            waiting_on: r.waiting_on.as_deref().and_then(|w| w.parse().ok()),
            description: r.description.clone(),
            description_version: r.description_version,
            claim: claims.get(&r.id).cloned(),
            analyzing: analyzing.get(&r.id).cloned(),
            depth: blockers.depth(&r.id),
            open_blockers: blockers.open_blockers(&r.id),
            has_open_dependents: blockers.has_open_dependents(&r.id),
            cost_usd: costs.remove(&r.id),
            open_questions: open_questions.get(&r.id).copied().unwrap_or(0),
            last_review: reviews.remove(&r.id),
            active_seconds: times.remove(&r.id),
            estimate_minutes: r.estimate_minutes.map(|m| m as u32),
            estimate_cost_usd: r.estimate_cost_usd,
            created_by: r.created_by.as_ref().and_then(|a| actors.get(a)).cloned(),
            created_at: parse_ts(&r.created_at),
            updated_at: parse_ts(&r.updated_at),
            completed_at: parse_ts_opt(r.completed_at.clone()),
            deleted_at: parse_ts_opt(r.deleted_at.clone()),
            score: None,
        };
        by_id.insert(r.id, issue);
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

pub async fn load_one(conn: &mut Conn, id: &str, with_description: bool) -> ApiResult<Issue> {
    load(conn, &[id.to_string()], with_description)
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found("issue", id))
}

pub async fn load_one_with(
    conn: &mut Conn,
    id: &str,
    with_description: bool,
    lookup: &Lookup,
) -> ApiResult<Issue> {
    load_with(conn, &[id.to_string()], with_description, lookup)
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found("issue", id))
}

/// Short forms of issues, by issue ID. It runs no blocker query, so the
/// blocker code can call it.
pub async fn link_map(conn: &mut Conn, ids: &[String]) -> ApiResult<HashMap<String, IssueLink>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let statuses = teams::status_map(conn).await?;
    link_map_with(conn, ids, &statuses).await
}

/// Short forms of issues, by issue ID, with the statuses given.
pub async fn link_map_with(
    conn: &mut Conn,
    ids: &[String],
    statuses: &HashMap<String, teams::StatusRow>,
) -> ApiResult<HashMap<String, IssueLink>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out = HashMap::with_capacity(ids.len());
    for r in rows(conn, ids, false).await? {
        let status = statuses
            .get(&r.status_id)
            .map(super::teams::StatusRow::to_ref)
            .ok_or_else(|| ApiError::internal("issue has an unknown status"))?;
        let key = r
            .key
            .parse()
            .map_err(|_| ApiError::internal(format!("bad key {}", r.key)))?;
        out.insert(
            r.id,
            IssueLink {
                key,
                title: r.title,
                status,
                deleted: r.deleted_at.is_some(),
            },
        );
    }
    Ok(out)
}

/// Short forms of issues, in the order of `ids`.
pub async fn links(
    conn: &mut Conn,
    ids: &[String],
    statuses: &HashMap<String, teams::StatusRow>,
) -> ApiResult<Vec<IssueLink>> {
    let mut map = link_map_with(conn, ids, statuses).await?;
    Ok(ids.iter().filter_map(|id| map.remove(id)).collect())
}

/// Combining marks from the blocks that hold marks for any script, such as
/// U+0301 COMBINING ACUTE ACCENT. A mark belongs to the letter before it, so
/// it never splits a word (LLM-868).
fn is_combining_mark(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    )
}

/// Letters of scripts written without spaces between words, such as Chinese
/// and Japanese. The tokenizers of both backends take a whole run of them as
/// one word, so a word inside such a run is found as a substring instead
/// (LLM-868). Korean is here too, since its particles join the word before
/// them.
fn is_unspaced_letter(c: char) -> bool {
    matches!(
        c as u32,
        0x0E00..=0x0EFF // Thai, Lao
            | 0x1000..=0x109F // Myanmar
            | 0x1100..=0x11FF // Hangul Jamo
            | 0x1780..=0x17FF // Khmer
            | 0x2E80..=0x2FDF // CJK and Kangxi radicals
            | 0x3040..=0x30FF // Hiragana, Katakana
            | 0x3100..=0x31FF // Bopomofo, Hangul Jamo, Katakana extensions
            | 0x3400..=0x4DBF // Han extension A
            | 0x4E00..=0x9FFF // Han
            | 0xA960..=0xA97F // Hangul Jamo extension A
            | 0xAC00..=0xD7FF // Hangul syllables, Hangul Jamo extension B
            | 0xF900..=0xFAFF // Han compatibility
            | 0xFF66..=0xFF9F // halfwidth Katakana
            | 0x20000..=0x323AF // Han extensions B to H
    )
}

/// Emoji and the symbols that can show as emoji. Neither tokenizer indexes
/// them, so they too are found as substrings. A zero-width joiner and the
/// emoji variation selector keep a sequence such as 👩‍💻 together.
fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x00A9 | 0x00AE // ©, ®
            | 0x200D // zero-width joiner
            | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x24C2
            | 0x2190..=0x21FF // arrows
            | 0x2300..=0x23FF // technical symbols, such as ⌛ and ⏰
            | 0x25A0..=0x27BF // shapes, symbols and dingbats
            | 0x2900..=0x297F // supplemental arrows
            | 0x2B00..=0x2BFF // symbols and arrows, such as ⭐
            | 0x3030 | 0x303D | 0x3297 | 0x3299
            | 0xFE0F // emoji variation selector
            | 0x1F000..=0x1FAFF // emoji
    )
}

/// Characters found as substrings, not through the full-text index.
fn is_unspaced(c: char) -> bool {
    is_unspaced_letter(c) || is_emoji(c)
}

/// The words of free text that a search uses: runs of letters, digits,
/// combining marks, `_`, inner `-`, and the characters of [`is_unspaced`],
/// with at least `min_len` characters that are not marks. An emoji next to
/// a letter starts a new word, so `🐛Fix` searches `🐛` and `Fix`.
pub fn search_words(text: &str, min_len: usize) -> Vec<String> {
    let word_char = |c: char| {
        c.is_alphanumeric() || c == '_' || c == '-' || is_combining_mark(c) || is_unspaced(c)
    };
    let mut words = Vec::new();
    for run in text.split(|c: char| !word_char(c)) {
        // Splits where emoji meet other characters. A mark stays with the
        // character before it.
        let mut start = 0;
        let mut last: Option<bool> = None;
        for (i, c) in run.char_indices() {
            if is_combining_mark(c) {
                continue;
            }
            let emoji = is_emoji(c);
            if last.is_some_and(|l| l != emoji) {
                words.push(&run[start..i]);
                start = i;
            }
            last = Some(emoji);
        }
        words.push(&run[start..]);
    }
    words
        .into_iter()
        .map(|w| {
            w.trim_start_matches(|c: char| c == '-' || c == '\u{200D}' || is_combining_mark(c))
                .trim_end_matches(['-', '\u{200D}'])
        })
        .filter(|w| {
            w.chars()
                .filter(|c| !is_combining_mark(*c) && *c != '\u{200D}' && *c != '\u{FE0F}')
                .count()
                >= min_len
        })
        .map(str::to_string)
        .collect()
}

/// Quotes each word as an FTS5 term, so punctuation in a word never breaks
/// the query syntax.
fn fts_query(words: &[String], joiner: &str) -> Option<String> {
    let terms: Vec<String> = words
        .iter()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(joiner))
}

/// Turns free text into an FTS5 query of quoted terms.
#[cfg(test)]
fn fts_terms(text: &str, min_len: usize, joiner: &str) -> Option<String> {
    fts_query(&search_words(text, min_len), joiner)
}

/// A search the user asked for, as each backend runs it (LLM-455).
pub struct Search {
    /// SQLite: the FTS5 query, or None when every word is a substring.
    fts: Option<String>,
    /// Postgres: the words for `plainto_tsquery`, or each word on its own
    /// for duplicate search.
    words: Vec<String>,
    /// Text search: the words of [`is_unspaced`] characters. Each must
    /// appear inside the title or the body (LLM-868).
    substrings: Vec<String>,
}

impl Search {
    /// Full-text search: every word must appear.
    pub fn text(text: &str) -> Option<Self> {
        let (substrings, words): (Vec<String>, Vec<String>) = search_words(text, 1)
            .into_iter()
            .partition(|w| w.chars().any(is_unspaced));
        if words.is_empty() && substrings.is_empty() {
            return None;
        }
        Some(Search {
            fts: fts_query(&words, " "),
            words,
            substrings,
        })
    }

    /// Duplicate search: any word of 3 or more characters may appear inside
    /// a longer word.
    pub fn similar(text: &str) -> Option<Self> {
        let words = search_words(text, 3);
        Some(Search {
            fts: Some(fts_query(&words, " OR ")?),
            words,
            substrings: Vec::new(),
        })
    }
}

/// Escapes `LIKE` wildcards and the escape character, `\`.
fn like_pattern(word: &str) -> String {
    format!(
        "%{}%",
        word.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

/// An emoji may come with or without a variation selector (U+FE0E,
/// U+FE0F), in the text or in the query, so a substring match leaves them
/// out of both.
fn is_selector(c: char) -> bool {
    matches!(c, '\u{FE0E}' | '\u{FE0F}')
}

/// The `LIKE` pattern for a substring word, with no variation selectors.
fn substring_pattern(word: &str) -> String {
    let word: String = word.chars().filter(|&c| !is_selector(c)).collect();
    like_pattern(&word)
}

/// `column` with its variation selectors removed, for a substring match.
fn without_selectors(backend: Backend, column: &str) -> String {
    let (fe0e, fe0f) = match backend {
        Backend::Sqlite => ("char(65038)", "char(65039)"),
        Backend::Postgres => ("chr(65038)", "chr(65039)"),
    };
    format!("replace(replace({column}, {fe0f}, ''), {fe0e}, '')")
}

/// Pushes the `fts` common table for full-text search over `search_fts`,
/// with `key` as its first column and a score that is higher for better
/// matches. `filter` adds a condition on the matched rows. A search of
/// substrings only scores every row the same, so the caller's next sort
/// key orders them.
pub fn push_text_matches(
    b: &mut QueryBuilder,
    backend: Backend,
    key: &str,
    s: &Search,
    filter: &str,
) {
    let like = match backend {
        Backend::Sqlite => {
            match &s.fts {
                Some(fts) => {
                    b.push(format_args!(
                        "WITH fts AS MATERIALIZED (SELECT {key}, -rank AS score FROM search_fts WHERE search_fts MATCH "
                    ))
                    .push_bind(fts.clone());
                }
                None => {
                    b.push(format_args!(
                        "WITH fts AS MATERIALIZED (SELECT {key}, 0.0 AS score FROM search_fts WHERE 1 = 1"
                    ));
                }
            }
            "LIKE"
        }
        Backend::Postgres => {
            if s.words.is_empty() {
                b.push(format_args!(
                    "WITH fts AS MATERIALIZED (SELECT {key}, CAST(0 AS DOUBLE PRECISION) AS score \
                     FROM search_fts WHERE 1 = 1"
                ));
            } else {
                b.push(format_args!(
                    "WITH fts AS MATERIALIZED (SELECT {key}, CAST(ts_rank(tsv, q) AS DOUBLE PRECISION) AS score \
                     FROM search_fts, plainto_tsquery('simple', search_fold("
                ))
                .push_bind(s.words.join(" "))
                .push(")) q WHERE tsv @@ q");
            }
            "ILIKE"
        }
    };
    let (title, body) = (
        without_selectors(backend, "title"),
        without_selectors(backend, "body"),
    );
    for w in &s.substrings {
        let pattern = substring_pattern(w);
        b.push(format_args!(" AND ({title} {like} "))
            .push_bind(pattern.clone())
            .push(format_args!(" ESCAPE '\\' OR {body} {like} "))
            .push_bind(pattern)
            .push(" ESCAPE '\\')");
    }
    b.push(format_args!("{filter}) "));
}

/// Pushes the `fts` common table for duplicate search over `issues_trgm`.
/// On Postgres a row matches when any word appears in it, and scores one
/// per word it holds, plus pg_trgm's word similarity to break ties.
fn push_similar_matches(b: &mut QueryBuilder, backend: Backend, s: &Search) {
    match backend {
        Backend::Sqlite => {
            b.push("WITH fts AS MATERIALIZED (SELECT issue_id, -rank AS score FROM issues_trgm WHERE issues_trgm MATCH ")
                .push_bind(s.fts.clone().unwrap_or_default())
                .push(") ");
        }
        Backend::Postgres => {
            b.push("WITH fts AS MATERIALIZED (SELECT issue_id, CAST(");
            for w in &s.words {
                b.push("(CASE WHEN doc ILIKE ")
                    .push_bind(like_pattern(w))
                    .push(" THEN 1 ELSE 0 END) + ");
            }
            b.push("word_similarity(")
                .push_bind(s.words.join(" "))
                .push(", doc) AS DOUBLE PRECISION) AS score FROM issues_trgm WHERE ");
            for (i, w) in s.words.iter().enumerate() {
                if i > 0 {
                    b.push(" OR ");
                }
                b.push("doc ILIKE ").push_bind(like_pattern(w));
            }
            b.push(") ");
        }
    }
}

const SORT_PRIORITY: &str = "CASE WHEN i.priority = 0 THEN 5 ELSE i.priority END";
/// The text-search score of an issue. Higher is better.
const SCORE: &str = "(SELECT max(score) FROM fts WHERE fts.issue_id = i.id)";

#[derive(Clone, Copy)]
enum KeyKind {
    Int,
    Real,
    Text,
}

/// One sort column of an issue query. The issue ID always breaks ties.
struct SortKey {
    expr: &'static str,
    desc: bool,
    kind: KeyKind,
}

fn sort_keys(ranked: bool, q: &IssueQuery) -> Vec<SortKey> {
    use KeyKind::*;
    let key = |expr, desc, kind| SortKey { expr, desc, kind };
    if q.order == Some(llmtodo_api_types::IssueOrder::Id) {
        Vec::new()
    } else if ranked {
        vec![key(SCORE, true, Real), key("i.updated_at", true, Text)]
    } else if q.trashed {
        vec![key("i.deleted_at", true, Text)]
    } else {
        vec![
            key(SORT_PRIORITY, false, Int),
            key("i.updated_at", true, Text),
        ]
    }
}

/// A keyset cursor: the sort values and the ID of the last issue on a page.
/// The next page starts right after it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Cursor {
    keys: Vec<Value>,
    id: String,
}

impl Cursor {
    fn of(row: &DbRow, keys: &[SortKey]) -> ApiResult<Self> {
        let mut values = Vec::with_capacity(keys.len());
        for (n, k) in keys.iter().enumerate() {
            let col = format!("k{n}");
            values.push(match k.kind {
                KeyKind::Int => Value::from(row.try_get::<i64>(col.as_str())?),
                KeyKind::Real => Value::from(row.try_get::<f64>(col.as_str())?),
                KeyKind::Text => Value::from(row.try_get::<String>(col.as_str())?),
            });
        }
        Ok(Cursor {
            keys: values,
            id: row.try_get("id")?,
        })
    }

    fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    }

    fn decode(s: &str) -> ApiResult<Self> {
        let bad = || ApiError::bad_request("bad cursor");
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| bad())?;
        serde_json::from_slice(&json).map_err(|_| bad())
    }
}

/// Pushes the condition "this row sorts after the cursor", one key at a
/// time: a greater first key, or an equal first key and a greater rest.
fn push_after(b: &mut QueryBuilder, keys: &[SortKey], n: usize, c: &Cursor) -> ApiResult<()> {
    let Some(k) = keys.get(n) else {
        b.push("id > ").push_bind(c.id.clone());
        return Ok(());
    };
    let op = if k.desc { "<" } else { ">" };
    b.push(format_args!("(k{n} {op} "));
    push_key(b, k.kind, &c.keys[n])?;
    b.push(format_args!(" OR (k{n} = "));
    push_key(b, k.kind, &c.keys[n])?;
    b.push(" AND ");
    push_after(b, keys, n + 1, c)?;
    b.push("))");
    Ok(())
}

fn push_key(b: &mut QueryBuilder, kind: KeyKind, v: &Value) -> ApiResult<()> {
    let bad = || ApiError::bad_request("bad cursor");
    match kind {
        KeyKind::Int => b.push_bind(v.as_i64().ok_or_else(bad)?),
        KeyKind::Real => b.push_bind(v.as_f64().ok_or_else(bad)?),
        KeyKind::Text => b.push_bind(v.as_str().ok_or_else(bad)?.to_string()),
    };
    Ok(())
}

/// The text and duplicate searches, when the query has them.
fn search_terms(q: &IssueQuery) -> ApiResult<(Option<Search>, Option<Search>)> {
    let ranked_text = q.text.as_deref().and_then(Search::text);
    let ranked_similar = q.similar.as_deref().and_then(Search::similar);
    if q.text.is_some() && ranked_text.is_none() {
        return Err(ApiError::bad_request("text search needs at least one word"));
    }
    if q.similar.is_some() && ranked_similar.is_none() {
        return Err(ApiError::bad_request(
            "similar search needs a word of 3 or more characters",
        ));
    }
    Ok((ranked_text, ranked_similar))
}

/// Pushes the `fts` common table. FTS5 ranks only inside a direct MATCH
/// query, so the matches are collected first. `rank` is lower for better
/// matches, so the score is its negative.
fn push_matches(
    b: &mut QueryBuilder,
    backend: Backend,
    text: Option<&Search>,
    similar: Option<&Search>,
) {
    if let Some(t) = text {
        push_text_matches(b, backend, "issue_id", t, "");
    } else if let Some(s) = similar {
        push_similar_matches(b, backend, s);
    }
}

/// Pushes the start of the two nested selects. The inner query filters. The
/// outer one pages by the sort keys, so a write between two pages never
/// shifts the rows after the cursor.
/// With `total`, each row also carries the count of every matched row,
/// before paging (LLM-651).
fn push_select(b: &mut QueryBuilder, keys: &[SortKey], ranked: bool, trashed: bool, total: bool) {
    b.push("SELECT id, score");
    for n in 0..keys.len() {
        b.push(format_args!(", k{n}"));
    }
    if total {
        b.push(", count(*) OVER () AS total");
    }
    b.push(" FROM (SELECT i.id AS id, ");
    b.push(if ranked { SCORE } else { "NULL" });
    b.push(" AS score");
    for (n, k) in keys.iter().enumerate() {
        b.push(format_args!(", {} AS k{n}", k.expr));
    }
    b.push(" FROM issues i JOIN statuses s ON s.id = i.status_id WHERE ");
    b.push(if trashed {
        "i.deleted_at IS NOT NULL"
    } else {
        "i.deleted_at IS NULL"
    });
}

/// Pushes every filter of the query, in a fixed order.
async fn push_filters(
    b: &mut QueryBuilder,
    conn: &mut Conn,
    me: &Actor,
    q: &IssueQuery,
) -> ApiResult<()> {
    let refs = Refs::resolve(conn, q).await?;
    push_key_filter(b, q)?;
    push_org_filters(b, &refs)?;
    filter::push(b, conn, me, &q.filter, &refs.labels, &refs.statuses).await?;
    push_link_filters(b, conn, q).await?;
    push_waiting_on(b, q)?;
    if let Some(d) = &q.depends_on {
        let start = resolve_id(conn, d).await?;
        let ids = deps::dependents(conn, &start).await?;
        b.push(" AND i.id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&ids)?)
            .push("))");
    }
    if let Some(d) = &q.closed_blockers_of {
        let start = resolve_id(conn, d).await?;
        let ids = deps::closed_blockers(conn, &start).await?;
        b.push(" AND i.id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&ids)?)
            .push("))");
    }
    if !q.dependents_of.is_empty() {
        let ids = deps::dependents_of(conn, &q.dependents_of).await?;
        b.push(" AND i.id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&ids)?)
            .push("))");
    }
    push_field_filters(b, q)?;
    Ok(())
}

/// Checks the filters a caller sent, before a saved view is merged in, so
/// a status renamed after a view was saved does not break the view
/// (LLM-863). A limit of 0 is refused, and so is a status that no team has,
/// as an unknown label is, so a typo is not an empty list. A name any team
/// has is fine, since the app sends every team's names for a status type.
pub async fn check_request(conn: &mut Conn, q: &IssueQuery) -> ApiResult<()> {
    if q.limit == Some(0) {
        return Err(ApiError::bad_request("limit must be 1 or more"));
    }
    if q.filter.statuses.is_empty() {
        return Ok(());
    }
    let all = all_statuses(conn).await?;
    for n in &q.filter.statuses {
        if status_ids(&all, std::slice::from_ref(n)).is_empty() {
            return Err(ApiError::not_found("status", n.trim()));
        }
    }
    Ok(())
}

async fn all_statuses(conn: &mut Conn) -> ApiResult<Vec<(String, String)>> {
    Ok(backend::query_as("SELECT id, name FROM statuses")
        .fetch_all(&mut *conn)
        .await?)
}

/// The IDs of the statuses `names` give, by ID or by name in any case.
/// Names fold in Rust, the same on both backends: SQLite's `lower()` folds
/// only ASCII, so "Écrit" never matched there (LLM-883).
fn status_ids(all: &[(String, String)], names: &[String]) -> Vec<String> {
    let wanted: Vec<(&str, String)> = names
        .iter()
        .map(|n| (n.trim(), n.trim().to_lowercase()))
        .collect();
    all.iter()
        .filter(|(id, name)| {
            let name = name.to_lowercase();
            wanted.iter().any(|(n, lower)| id == n || name == *lower)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Keeps only the issues named in `q.keys`. A key that names no issue is
/// skipped, so a list of keys from live events never fails on one that
/// went away. The keys resolve inside the query, so a long list costs no
/// round trip per key (LLM-644).
fn push_key_filter(b: &mut QueryBuilder, q: &IssueQuery) -> ApiResult<()> {
    if q.keys.is_empty() {
        return Ok(());
    }
    // Each entry is a key or an issue ID, as `resolve_id` takes them.
    let (mut keys, mut ids) = (Vec::new(), Vec::new());
    for k in &q.keys {
        let k = k.trim();
        match k.parse::<IssueKey>() {
            Ok(key) => keys.push(key.to_string()),
            Err(_) => ids.push(k.to_string()),
        }
    }
    // One `IN`, so the planner can join it on the primary key. An `OR` of
    // two would make it read both subqueries for each issue.
    b.push(" AND i.id IN (");
    if !keys.is_empty() {
        b.push("SELECT issue_id FROM issue_keys WHERE key IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&keys)?)
            .push("))");
    }
    if !keys.is_empty() && !ids.is_empty() {
        b.push(" UNION ");
    }
    if !ids.is_empty() {
        b.push("SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&ids)?)
            .push(")");
    }
    b.push(")");
    Ok(())
}

/// The team, project, label and status IDs a query names. Each list resolves in
/// one statement, and on Postgres the lists resolve at once on their own
/// connections (LLM-651).
struct Refs {
    teams: Vec<String>,
    projects: Vec<String>,
    labels: Vec<String>,
    statuses: Vec<String>,
}

impl Refs {
    async fn resolve(conn: &mut Conn, q: &IssueQuery) -> ApiResult<Self> {
        let labels_of = async |c: &mut Conn| -> ApiResult<Vec<String>> {
            let all = crate::store::labels::all(c).await?;
            q.filter
                .labels
                .iter()
                .map(|l| crate::store::labels::resolve_in(&all, l).map(|l| l.id))
                .collect()
        };
        let statuses_of = async |c: &mut Conn| -> ApiResult<Vec<String>> {
            Ok(status_ids(&all_statuses(c).await?, &q.filter.statuses))
        };
        let lists = [
            !q.teams.is_empty(),
            !q.projects.is_empty(),
            !q.filter.labels.is_empty(),
            !q.filter.statuses.is_empty(),
        ];
        let pool = match lists.iter().filter(|x| **x).count() {
            0 => {
                return Ok(Self {
                    teams: Vec::new(),
                    projects: Vec::new(),
                    labels: Vec::new(),
                    statuses: Vec::new(),
                });
            }
            1 => None,
            _ => conn.read_pool(),
        };
        // Every list finishes before the errors are read, so a query with
        // several bad names fails on the same one each time.
        let (teams, projects, labels, statuses) = match pool {
            Some(pool) => {
                let c = || async { pool.acquire().await.map_err(ApiError::from) };
                tokio::join!(
                    async {
                        match lists[0] {
                            true => teams::team_ids(&mut c().await?, &q.teams).await,
                            false => Ok(Vec::new()),
                        }
                    },
                    async {
                        match lists[1] {
                            true => projects::resolve_ids(&mut c().await?, &q.projects).await,
                            false => Ok(Vec::new()),
                        }
                    },
                    async {
                        match lists[2] {
                            true => labels_of(&mut c().await?).await,
                            false => Ok(Vec::new()),
                        }
                    },
                    async {
                        match lists[3] {
                            true => statuses_of(&mut c().await?).await,
                            false => Ok(Vec::new()),
                        }
                    },
                )
            }
            None => (
                match lists[0] {
                    true => teams::team_ids(conn, &q.teams).await,
                    false => Ok(Vec::new()),
                },
                match lists[1] {
                    true => projects::resolve_ids(conn, &q.projects).await,
                    false => Ok(Vec::new()),
                },
                match lists[2] {
                    true => labels_of(conn).await,
                    false => Ok(Vec::new()),
                },
                match lists[3] {
                    true => statuses_of(conn).await,
                    false => Ok(Vec::new()),
                },
            ),
        };
        Ok(Self {
            teams: teams?,
            projects: projects?,
            labels: labels?,
            statuses: statuses?,
        })
    }
}

fn push_org_filters(b: &mut QueryBuilder, refs: &Refs) -> ApiResult<()> {
    if !refs.teams.is_empty() {
        b.push(" AND i.team_id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&refs.teams)?)
            .push("))");
    }
    if !refs.projects.is_empty() {
        b.push(" AND i.project_id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::to_string(&refs.projects)?)
            .push("))");
    }
    Ok(())
}

async fn push_link_filters(b: &mut QueryBuilder, conn: &mut Conn, q: &IssueQuery) -> ApiResult<()> {
    if let Some(p) = &q.parent {
        if p.eq_ignore_ascii_case("none") {
            b.push(" AND i.parent_id IS NULL");
        } else {
            let id = resolve_id(conn, p).await?;
            b.push(" AND i.parent_id = ").push_bind(id);
        }
    }
    if let Some(m) = &q.milestone {
        b.push(" AND i.milestone_id IN (SELECT m.id FROM milestones m WHERE m.id = ")
            .push_bind(m.clone())
            .push(" OR m.name = ")
            .push_bind(m.clone())
            .push(" COLLATE NOCASE)");
    }
    Ok(())
}

fn push_waiting_on(b: &mut QueryBuilder, q: &IssueQuery) -> ApiResult<()> {
    if let Some(w) = q.waiting_on.as_deref().map(str::trim) {
        if w.is_empty() || w.eq_ignore_ascii_case("none") {
            b.push(" AND i.waiting_on IS NULL");
        } else {
            let who = w.parse::<WaitingOn>().map_err(|_| {
                ApiError::bad_request(format!(
                    "waiting_on must be agent, owner, reviewer or none, got {w:?}"
                ))
            })?;
            b.push(" AND i.waiting_on = ").push_bind(who.as_str());
        }
    }
    Ok(())
}

fn push_field_filters(b: &mut QueryBuilder, q: &IssueQuery) -> ApiResult<()> {
    if let Some(p) = q.priority {
        b.push(" AND i.priority = ").push_bind(p.as_number() as i64);
    }
    if let Some(t) = q.updated_after {
        b.push(" AND i.updated_at > ").push_bind(crate::db::ts(t));
    }
    if let Some(want) = &q.for_executor {
        // Every filter the issue wants must appear in the query with the
        // same value, ignoring case. This matches
        // `WantedExecutor::satisfied_by`, and runs before paging.
        b.push(" AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(i.wanted_executor) THEN i.wanted_executor ELSE '{}' END) w WHERE lower(w.value) IS DISTINCT FROM lower(json_extract(")
            .push_bind(serde_json::to_string(want)?)
            .push(", '$.\"' || w.key || '\"')))");
    }
    Ok(())
}

/// Pushes the cursor condition and the order.
fn push_page(b: &mut QueryBuilder, keys: &[SortKey], after: Option<&Cursor>) -> ApiResult<()> {
    if let Some(c) = after {
        b.push(" WHERE ");
        push_after(b, keys, 0, c)?;
    }
    b.push(" ORDER BY ");
    for (n, k) in keys.iter().enumerate() {
        b.push(format_args!(
            "k{n} {}, ",
            if k.desc { "DESC" } else { "ASC" }
        ));
    }
    b.push("id ASC");
    Ok(())
}

/// One page of an issue query.
pub struct Found {
    /// IDs and scores, in the query's order.
    pub items: Vec<(String, Option<f64>)>,
    pub next: Option<String>,
    /// How many issues all pages hold, when the query asked for it on its
    /// first page.
    pub total: Option<u64>,
}

/// Runs an issue query. The first page with `with_total` counts every match
/// in the same statement, so the count costs no second round trip and no
/// second pass over the filters (LLM-651).
pub async fn query(conn: &mut Conn, me: &Actor, q: &IssueQuery) -> ApiResult<Found> {
    let with_total = q.with_total && q.cursor.is_none();
    let (mut b, keys, limit) = build_query(conn, me, q, "", true, with_total).await?;
    let rows: Vec<DbRow> = b.build().fetch_all(&mut *conn).await?;
    let total = match rows.first() {
        Some(r) if with_total => Some(r.try_get::<i64>("total")?.max(0) as u64),
        _ => with_total.then_some(0),
    };
    let more = rows.len() as i64 > limit;
    let rows = &rows[..rows.len().min(limit as usize)];
    let next = match rows.last() {
        Some(last) if more => Some(Cursor::of(last, &keys)?.encode()),
        _ => None,
    };
    let mut items: Vec<(String, Option<f64>)> = Vec::with_capacity(rows.len());
    for r in rows {
        items.push((r.try_get("id")?, r.try_get("score")?));
    }
    Ok(Found { items, next, total })
}

/// The IDs of every issue a query matches, in the query's order, in one SQL
/// statement. It reads no cursor and no limit.
pub async fn query_ids(conn: &mut Conn, me: &Actor, q: &IssueQuery) -> ApiResult<Vec<String>> {
    let q = IssueQuery {
        cursor: None,
        limit: None,
        ..q.clone()
    };
    let (mut b, _, _) = build_query(conn, me, &q, "", false, false).await?;
    let rows: Vec<DbRow> = b.build().fetch_all(&mut *conn).await?;
    rows.iter()
        .map(|r| r.try_get("id").map_err(Into::into))
        .collect()
}

/// Checks a query's filters as a run would, without running it: an unknown
/// team, project, label, status or assignee is an error. A saved view is
/// checked so on create and update (LLM-863).
pub async fn check_filters(conn: &mut Conn, me: &Actor, q: &IssueQuery) -> ApiResult<()> {
    check_request(conn, q).await?;
    build_query(conn, me, q, "", false, false).await.map(|_| ())
}

/// Builds the SQL of an issue query after `prefix`. Returns it with the sort
/// keys and the page size. Without `paged`, the SQL has no limit. With
/// `total`, each row carries the count of every match.
async fn build_query(
    conn: &mut Conn,
    me: &Actor,
    q: &IssueQuery,
    prefix: &str,
    paged: bool,
    total: bool,
) -> ApiResult<(QueryBuilder, Vec<SortKey>, i64)> {
    let (ranked_text, ranked_similar) = search_terms(q)?;
    let mut b: QueryBuilder = QueryBuilder::new(prefix);
    let ranked = ranked_text.is_some() || ranked_similar.is_some();
    push_matches(
        &mut b,
        conn.backend(),
        ranked_text.as_ref(),
        ranked_similar.as_ref(),
    );
    let keys = sort_keys(ranked, q);
    let after = q.cursor.as_deref().map(Cursor::decode).transpose()?;
    if let Some(c) = &after
        && c.keys.len() != keys.len()
    {
        return Err(ApiError::bad_request("bad cursor"));
    }
    push_select(&mut b, &keys, ranked, q.trashed, total);
    push_filters(&mut b, conn, me, q).await?;
    if ranked {
        b.push(" AND i.id IN (SELECT issue_id FROM fts)");
    }
    b.push(") AS q");
    push_page(&mut b, &keys, after.as_ref())?;
    let limit = q
        .limit
        .unwrap_or(100)
        .clamp(1, llmtodo_api_types::MAX_ISSUE_PAGE) as i64;
    if paged {
        b.push(" LIMIT ").push_bind(limit + 1);
    }
    Ok((b, keys, limit))
}

async fn executor_ok(
    conn: &mut Conn,
    ids: &[String],
    want: &WantedExecutor,
) -> ApiResult<std::collections::HashSet<String>> {
    let json = serde_json::to_string(ids)?;
    let rows: Vec<(String, String)> = backend::query_as(
        "SELECT id, wanted_executor FROM issues WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(json)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, w)| {
            serde_json::from_str::<WantedExecutor>(w)
                .unwrap_or_default()
                .satisfied_by(want)
        })
        .map(|(id, _)| id)
        .collect())
}

/// Open, live, unassigned issues with no open blocker, under a map issue
/// (to `depth` levels) or in a project. Issues that wait on the owner or a
/// reviewer agent are left out. An issue in a review status shows only when
/// it waits on an agent, as after an approval with an open PR. Sorted by
/// priority, then key.
pub async fn frontier(
    conn: &mut Conn,
    root: Option<&str>,
    project: Option<&str>,
    depth: u32,
    want: Option<&WantedExecutor>,
) -> ApiResult<Vec<String>> {
    let base = "SELECT i.id FROM issues i JOIN statuses s ON s.id = i.status_id JOIN teams t ON t.id = i.team_id
        WHERE i.deleted_at IS NULL AND i.assignee_id IS NULL AND s.type NOT IN ('completed', 'canceled')
        AND (i.waiting_on IS NULL OR i.waiting_on = 'agent')
        AND (s.review = 0 OR i.waiting_on IS NOT DISTINCT FROM 'agent')
        AND NOT EXISTS (
            SELECT 1 FROM relations r JOIN issues b ON b.id = r.from_id JOIN statuses bs ON bs.id = b.status_id
            WHERE r.type = 'blocks' AND r.to_id = i.id AND b.deleted_at IS NULL AND bs.type NOT IN ('completed', 'canceled')
        )";
    let order = format!(" ORDER BY {SORT_PRIORITY}, t.key, i.number");
    let ids: Vec<String> = match (root, project) {
        (Some(root), _) => {
            let sql = format!(
                "WITH RECURSIVE tree(id, depth) AS (
                    SELECT id, 1 FROM issues WHERE parent_id = ?
                    UNION ALL
                    SELECT c.id, tree.depth + 1 FROM issues c JOIN tree ON c.parent_id = tree.id WHERE tree.depth < ?
                 ) {base} AND i.id IN (SELECT id FROM tree){order}"
            );
            backend::query_scalar(crate::store::backend::Sql::assert_safe(sql))
                .bind(root)
                .bind(depth.max(1) as i64)
                .fetch_all(&mut *conn)
                .await?
        }
        (None, Some(project)) => {
            let sql = format!("{base} AND i.project_id = ?{order}");
            backend::query_scalar(crate::store::backend::Sql::assert_safe(sql))
                .bind(project)
                .fetch_all(&mut *conn)
                .await?
        }
        (None, None) => {
            return Err(ApiError::bad_request(
                "frontier needs a map issue or a project",
            ));
        }
    };
    match want {
        None => Ok(ids),
        Some(w) => {
            let ok = executor_ok(conn, &ids, w).await?;
            Ok(ids.into_iter().filter(|id| ok.contains(id)).collect())
        }
    }
}

/// True when `ancestor` is `id` or one of its parents.
pub async fn is_ancestor(conn: &mut Conn, ancestor: &str, id: &str) -> ApiResult<bool> {
    let found: Option<i64> = backend::query_scalar(
        "WITH RECURSIVE up(id) AS (SELECT ? UNION SELECT i.parent_id FROM issues i JOIN up ON i.id = up.id WHERE i.parent_id IS NOT NULL)
         SELECT CAST(1 AS BIGINT) FROM up WHERE id = ? LIMIT 1",
    )
    .bind(id)
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

pub async fn touch_updated(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// One statement that moves `updated_at` of every issue in `ids` to `t`.
/// A write runs it at commit (LLM-469).
pub fn touch_updated_query(t: &str, ids: &[String]) -> ApiResult<backend::Query> {
    Ok(backend::query(
        "UPDATE issues SET updated_at = ? WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(t)
    .bind(serde_json::to_string(ids)?))
}

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    c: &mut Conn,
    id: &str,
    team_id: &str,
    number: i64,
    key: &str,
    title: &str,
    description: &str,
    status_id: &str,
    priority: i64,
    actor_id: String,
    t: &str,
    completed: Option<String>,
    executor: String,
    estimates: (Option<u32>, Option<f64>),
) -> ApiResult<()> {
    backend::query(
        "INSERT INTO issues (id, team_id, number, key, title, description, status_id, priority, created_by, created_at, updated_at, completed_at, wanted_executor, estimate_minutes, estimate_cost_usd)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
        .bind(id)
        .bind(team_id)
        .bind(number)
        .bind(key)
        .bind(title)
        .bind(description)
        .bind(status_id)
        .bind(priority)
        .bind(actor_id)
        .bind(t)
        .bind(t)
        .bind(completed)
        .bind(executor)
        .bind(estimates.0.map(i64::from))
        .bind(estimates.1)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn add_key(c: &mut Conn, key: &str, id: &str) -> ApiResult<()> {
    add_key_query(key, id).execute(&mut *c).await?;
    Ok(())
}

/// The statement of [`add_key`].
/// Keeps another key for an issue, unless some issue already has it.
pub fn add_alias_query(key: &str, id: &str) -> backend::Query {
    backend::query(
        "INSERT INTO issue_keys (key, issue_id) VALUES (?, ?) ON CONFLICT (key) DO NOTHING",
    )
    .bind(key)
    .bind(id)
}

pub fn add_key_query(key: &str, id: &str) -> backend::Query {
    backend::query("INSERT INTO issue_keys (key, issue_id) VALUES (?, ?)")
        .bind(key)
        .bind(id)
}

pub async fn git_fields(
    c: &mut Conn,
    id: &str,
) -> ApiResult<(
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    Ok(backend::query_as(
        "SELECT git_branch, git_worktree, git_host, git_pr FROM issues WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&mut *c)
    .await?)
}

pub async fn set_git_branch(c: &mut Conn, branch: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET git_branch = ? WHERE id = ?")
        .bind(branch)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_git_worktree(
    c: &mut Conn,
    worktree: Option<&str>,
    host: Option<&str>,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE issues SET git_worktree = ?, git_host = ? WHERE id = ?")
        .bind(worktree)
        .bind(host)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_git_pr(c: &mut Conn, pr: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET git_pr = ? WHERE id = ?")
        .bind(pr)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// The preview build of an issue: path, commit, host and build time.
pub type PreviewBuildRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub async fn preview_build(c: &mut Conn, id: &str) -> ApiResult<PreviewBuildRow> {
    Ok(backend::query_as(
        "SELECT preview_build_path, preview_build_commit, preview_build_host, preview_build_at
         FROM issues WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&mut *c)
    .await?)
}

/// Sets or, with `None`, clears the preview build: path, commit and host.
/// It is stamped with `at`.
pub async fn set_preview_build(
    c: &mut Conn,
    build: Option<(&str, &str, Option<&str>)>,
    at: &str,
    id: &str,
) -> ApiResult<()> {
    let (path, commit, host) = match build {
        Some((p, c, h)) => (Some(p), Some(c), h),
        None => (None, None, None),
    };
    backend::query(
        "UPDATE issues SET preview_build_path = ?, preview_build_commit = ?,
         preview_build_host = ?, preview_build_at = ? WHERE id = ?",
    )
    .bind(path)
    .bind(commit)
    .bind(host)
    .bind(build.map(|_| at))
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn set_title(c: &mut Conn, title: &str, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET title = ? WHERE id = ?")
        .bind(title)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_priority(c: &mut Conn, priority: i64, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET priority = ? WHERE id = ?")
        .bind(priority)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_waiting_on(c: &mut Conn, waiting_on: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET waiting_on = ? WHERE id = ?")
        .bind(waiting_on)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_executor(c: &mut Conn, executor: String, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET wanted_executor = ? WHERE id = ?")
        .bind(executor)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_project(
    c: &mut Conn,
    project_id: Option<String>,
    keep_milestone: bool,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE issues SET project_id = ?, milestone_id = CASE WHEN ? = 1 THEN milestone_id ELSE NULL END WHERE id = ?")
        .bind(project_id)
        .bind(keep_milestone)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_milestone(c: &mut Conn, milestone_id: Option<String>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET milestone_id = ? WHERE id = ?")
        .bind(milestone_id)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_parent(c: &mut Conn, parent_id: Option<String>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET parent_id = ? WHERE id = ?")
        .bind(parent_id)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn description(c: &mut Conn, id: &str) -> ApiResult<String> {
    Ok(
        backend::query_scalar("SELECT description FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn assignee(c: &mut Conn, id: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT assignee_id FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn set_assignee(c: &mut Conn, assignee_id: Option<&str>, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET assignee_id = ? WHERE id = ?")
        .bind(assignee_id)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Sets the assignee, the status, or both, in one statement, for a claim
/// (LLM-469). A status given is an open one, so `completed_at` clears.
pub async fn set_assignee_and_status(
    c: &mut Conn,
    assignee_id: Option<&str>,
    status_id: Option<&str>,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE issues SET assignee_id = CASE WHEN ? = 1 THEN ? ELSE assignee_id END,
         status_id = coalesce(?, status_id),
         completed_at = CASE WHEN ? = 1 THEN NULL ELSE completed_at END
         WHERE id = ?",
    )
    .bind(assignee_id.is_some())
    .bind(assignee_id)
    .bind(status_id)
    .bind(status_id.is_some())
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

pub async fn status_id(c: &mut Conn, id: &str) -> ApiResult<String> {
    Ok(
        backend::query_scalar("SELECT status_id FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn waiting_on(c: &mut Conn, id: &str) -> ApiResult<Option<String>> {
    Ok(
        backend::query_scalar("SELECT waiting_on FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn clear_waiting_on(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET waiting_on = NULL WHERE id = ?")
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn set_status(
    c: &mut Conn,
    status_id: &str,
    completed: Option<String>,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE issues SET status_id = ?, completed_at = ? WHERE id = ?")
        .bind(status_id)
        .bind(completed)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn description_and_waiting_on(
    c: &mut Conn,
    id: &str,
) -> ApiResult<(String, Option<String>)> {
    Ok(
        backend::query_as("SELECT description, waiting_on FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn hand_to_agent(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET waiting_on = 'agent' WHERE id = ?")
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn description_and_version(c: &mut Conn, id: &str) -> ApiResult<(String, i64)> {
    Ok(
        backend::query_as("SELECT description, description_version FROM issues WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *c)
            .await?,
    )
}

pub async fn set_description(c: &mut Conn, text: &str, version: i64, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET description = ?, description_version = ? WHERE id = ?")
        .bind(text)
        .bind(version)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn move_team(
    c: &mut Conn,
    team_id: &str,
    number: i64,
    key: &str,
    status_id: &str,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE issues SET team_id = ?, number = ?, key = ?, status_id = ? WHERE id = ?",
    )
    .bind(team_id)
    .bind(number)
    .bind(key)
    .bind(status_id)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The IDs of an issue's live children.
pub async fn live_children(c: &mut Conn, parent_id: &str) -> ApiResult<Vec<String>> {
    Ok(backend::query_scalar(
        "SELECT id FROM issues WHERE parent_id = ? AND deleted_at IS NULL ORDER BY number",
    )
    .bind(parent_id)
    .fetch_all(&mut *c)
    .await?)
}

/// Top-level issues, trashed or not, whose last parent change cleared `parent_key` (a
/// JSON string, as the activity stores it) after the activity entry `after`:
/// the children a trash moved to the top level and nobody moved since
/// (LLM-866). Entries are compared by `seq`, not by clock, so servers with
/// different clocks agree.
pub async fn detached_by_trash(
    c: &mut Conn,
    parent_key: &str,
    after: i64,
) -> ApiResult<Vec<String>> {
    // It starts from the activity after the trash, a range of the primary
    // key, so it reads only what happened since.
    Ok(backend::query_scalar(
        "SELECT i.id FROM activity a JOIN issues i ON i.id = a.issue_id
         WHERE a.seq > ? AND a.field = 'parent' AND a.entity_id = a.issue_id
           AND a.old = ? AND a.new IS NULL AND i.parent_id IS NULL
           AND a.seq = (SELECT max(b.seq) FROM activity b
                        WHERE b.issue_id = a.issue_id AND b.entity_id = a.issue_id
                          AND b.field = 'parent')
         ORDER BY i.number",
    )
    .bind(after)
    .bind(parent_key)
    .fetch_all(&mut *c)
    .await?)
}

/// The `seq` of an issue's last activity entry for `field`, such as
/// `deleted`.
pub async fn last_event_seq(c: &mut Conn, id: &str, field: &str) -> ApiResult<Option<i64>> {
    Ok(backend::query_scalar(
        "SELECT max(seq) FROM activity WHERE issue_id = ? AND entity_id = ? AND field = ?",
    )
    .bind(id)
    .bind(id)
    .bind(field)
    .fetch_one(&mut *c)
    .await?)
}

/// An issue's last parent change: the old and new value, as JSON text, and
/// its `seq`.
pub async fn last_parent_change(
    c: &mut Conn,
    id: &str,
) -> ApiResult<Option<(Option<String>, Option<String>, i64)>> {
    Ok(backend::query_as(
        "SELECT old, new, seq FROM activity
         WHERE issue_id = ? AND entity_id = ? AND field = 'parent'
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(id)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?)
}

/// An issue's last order change: the old and new value, as JSON text, and
/// its `seq`.
pub async fn last_order_change(
    c: &mut Conn,
    id: &str,
) -> ApiResult<Option<(Option<String>, Option<String>, i64)>> {
    Ok(backend::query_as(
        "SELECT old, new, seq FROM activity
         WHERE issue_id = ? AND entity_id = ? AND field = 'order'
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(id)
    .bind(id)
    .fetch_optional(&mut *c)
    .await?)
}

pub async fn trash(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET deleted_at = ?, updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn untrash(c: &mut Conn, id: &str) -> ApiResult<()> {
    backend::query("UPDATE issues SET deleted_at = NULL, updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn merge_claim_git(
    c: &mut Conn,
    branch: Option<&str>,
    worktree: Option<&str>,
    host: Option<&str>,
    id: &str,
) -> ApiResult<()> {
    backend::query("UPDATE issues SET git_branch = coalesce(?, git_branch), git_worktree = coalesce(?, git_worktree), git_host = CASE WHEN ? IS NULL THEN git_host ELSE ? END WHERE id = ?")
        .bind(branch)
        .bind(worktree)
        .bind(worktree)
        .bind(host)
        .bind(id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// The children lose their parent, and with it their order: their steps
/// and order edges go too.
pub async fn clear_parent(c: &mut Conn, parent_id: &str) -> ApiResult<()> {
    crate::store::order::delete_edges(c, parent_id).await?;
    backend::query("UPDATE issues SET parent_id = NULL, order_step = NULL WHERE parent_id = ?")
        .bind(parent_id)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn delete_if_trashed_before(
    c: &mut Conn,
    id: &str,
    before: Option<&str>,
) -> ApiResult<()> {
    backend::query("DELETE FROM issues WHERE id = ? AND deleted_at IS NOT NULL AND deleted_at < ?")
        .bind(id)
        .bind(before)
        .execute(&mut *c)
        .await?;
    Ok(())
}

pub async fn trashed_before(c: &mut Conn, before: String) -> ApiResult<Vec<(String, String)>> {
    Ok(backend::query_as(
        "SELECT id, key FROM issues WHERE deleted_at IS NOT NULL AND deleted_at < ? ORDER BY key",
    )
    .bind(before)
    .fetch_all(&mut *c)
    .await?)
}

pub async fn count_all(c: &mut Conn) -> ApiResult<i64> {
    Ok(backend::query_scalar("SELECT count(*) FROM issues")
        .fetch_one(&mut *c)
        .await?)
}

/// Sets the estimates given, and keeps the others, in one statement.
pub async fn set_estimates(
    c: &mut Conn,
    minutes: Option<u32>,
    usd: Option<f64>,
    id: &str,
) -> ApiResult<()> {
    backend::query(
        "UPDATE issues SET estimate_minutes = coalesce(?, estimate_minutes),
         estimate_cost_usd = coalesce(?, estimate_cost_usd) WHERE id = ?",
    )
    .bind(minutes.map(i64::from))
    .bind(usd)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use llmtodo_api_types::IssueQuery;

    async fn plan(
        c: &mut crate::store::backend::Conn,
        me: &llmtodo_api_types::Actor,
        q: IssueQuery,
    ) -> String {
        let (mut b, _, _) = super::build_query(c, me, &q, "EXPLAIN QUERY PLAN ", true, false)
            .await
            .unwrap();
        let rows = b.build().fetch_all(&mut *c).await.unwrap();
        rows.iter()
            .map(|r| r.try_get::<String>("detail").unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// LLM-180: the default sort reads the issues in index order, with no
    /// scan of the whole table and no sort, on every page.
    #[tokio::test]
    async fn the_default_sort_uses_its_index() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(dir.path()).await.unwrap();
        crate::store::actors::seed(&pool).await.unwrap();
        let me = crate::store::actors::owner(&pool).await.unwrap();
        let mut c = pool.acquire().await.unwrap();
        let first = plan(&mut c, &me, IssueQuery::default()).await;
        assert!(first.contains("USING INDEX issues_default_sort"), "{first}");
        assert!(!first.contains("TEMP B-TREE"), "{first}");
        let cursor = super::Cursor {
            keys: vec![2.into(), "2026-11-12T00:00:00Z".into()],
            id: "x".into(),
        };
        let next = plan(
            &mut c,
            &me,
            IssueQuery {
                cursor: Some(cursor.encode()),
                ..Default::default()
            },
        )
        .await;
        assert!(next.contains("USING INDEX issues_default_sort"), "{next}");
        assert!(!next.contains("TEMP B-TREE"), "{next}");
    }

    #[test]
    fn fts_terms_quote_words() {
        assert_eq!(
            super::fts_terms("fix: \"login\" bug", 1, " ").unwrap(),
            "\"fix\" \"login\" \"bug\""
        );
        assert_eq!(
            super::fts_terms("a bc defg", 3, " OR ").unwrap(),
            "\"defg\""
        );
        assert!(super::fts_terms("  ", 1, " ").is_none());
    }

    /// LLM-868: combining marks stay in their word, and words of scripts
    /// written without spaces, or emoji, are matched as substrings.
    #[test]
    fn search_words_keep_marks_and_find_unspaced_runs() {
        assert_eq!(
            super::search_words("Z\u{337}a\u{336}lgo, nai\u{308}ve", 1),
            ["Z\u{337}a\u{336}lgo", "nai\u{308}ve"]
        );
        // A mark with no letter before it starts no word.
        assert_eq!(super::search_words("\u{301}abc -x-", 1), ["abc", "x"]);
        assert_eq!(
            super::search_words("日本語。タスク 🚀", 1),
            ["日本語", "タスク", "🚀"]
        );
        // Marks do not count toward the length.
        assert!(super::search_words("ab\u{301}", 3).is_empty());
        // An emoji next to a letter is its own word; a joined sequence and
        // the symbols that show as emoji stay whole.
        assert_eq!(
            super::search_words("🐛Fix login", 1),
            ["🐛", "Fix", "login"]
        );
        assert_eq!(
            super::search_words("👩\u{200D}💻 ⭐ ⏰", 1),
            ["👩\u{200D}💻", "⭐", "⏰"]
        );
        assert_eq!(super::search_words("API日本語", 1), ["API日本語"]);

        let s = super::Search::text("Straße 日本語 🚀").unwrap();
        assert_eq!(s.fts.as_deref(), Some("\"Straße\""));
        assert_eq!(s.words, ["Straße"]);
        assert_eq!(s.substrings, ["日本語", "🚀"]);
        let s = super::Search::text("タスク").unwrap();
        assert_eq!(s.fts, None);
        assert!(s.words.is_empty());
        assert!(super::Search::text("!!").is_none());
    }
}
