//! Token usage: attribution on write, totals and prices.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::store::backend::Conn;
use llmtodo_api_types::{
    ModelPrice, TokenUsage, TranscriptFileTotals, TranscriptFiles, UsageSummary,
};

use crate::error::ApiResult;
use crate::state::Ctx;
use crate::store::backend;

/// Anthropic list prices in USD per million tokens, from 2026-11. Cache
/// writes are 1.25x input for the 5-minute TTL and 2x for 1 hour. Fast mode
/// on Opus 5.5 costs twice the standard rate. `settings set --model-price`
/// overrides any of them.
pub fn default_prices() -> BTreeMap<String, ModelPrice> {
    let p = |input: f64, output: f64, read: f64| ModelPrice {
        input,
        output,
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 2.0,
        cache_read: read,
    };
    BTreeMap::from([
        ("claude-fable-5-2".to_string(), p(8.0, 40.0, 0.20)),
        ("claude-fable-5-2:fast".to_string(), p(16.0, 80.0, 0.40)),
        ("claude-opus-5-5".to_string(), p(4.0, 20.0, 0.20)),
        ("claude-opus-5-5:fast".to_string(), p(8.0, 40.0, 0.40)),
        ("claude-sonnet-5-5".to_string(), p(2.0, 10.0, 0.10)),
        // Haiku 5.5 doubles past 100K prompt tokens; this is the lower tier.
        ("claude-haiku-5-5".to_string(), p(0.10, 0.50, 0.01)),
    ])
}

pub async fn prices(conn: &mut Conn) -> ApiResult<BTreeMap<String, ModelPrice>> {
    let mut all = default_prices();
    let raw: Option<String> =
        backend::query_scalar("SELECT value FROM settings WHERE key = 'model_prices'")
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(raw) = raw
        && let Ok(over) = serde_json::from_str::<BTreeMap<String, ModelPrice>>(&raw)
    {
        // A price out of range, saved before LLM-875, is ignored, so the
        // model shows as unpriced and its cost does not turn null.
        all.extend(over.into_iter().filter(|(_, p)| p.in_range()));
    }
    Ok(all)
}

pub type WorkSessionRow = (String, String, String, i64);

/// The most API requests one transcript can report. Far above any real
/// session, and low enough that stored sums stay far from overflow.
const MAX_REQUESTS: u64 = 10_000_000;

type Row = (String, i64, i64, i64, i64, i64, i64);

fn to_usage(r: &Row) -> TokenUsage {
    TokenUsage {
        requests: r.1 as u64,
        input: r.2 as u64,
        output: r.3 as u64,
        cache_write_5m: r.4 as u64,
        cache_write_1h: r.5 as u64,
        cache_read: r.6 as u64,
    }
}

/// True when the caller reported token usage or active time, so
/// [`attribute_all`] has something to record.
pub fn reported(ctx: &Ctx) -> bool {
    ctx.client.transcript_files.is_some()
        || (ctx.client.transcript_path.is_some()
            && (ctx.client.usage.is_some() || ctx.client.active_seconds.is_some()))
}

/// Where the seen marks of one kind of report live.
#[derive(Clone, Copy)]
enum Marks {
    /// One mark for a main transcript and its subagent files together, as
    /// clients before LLM-921 report.
    Whole,
    /// One mark for each transcript file (LLM-921).
    File,
}

impl Marks {
    fn usage_table(self) -> (&'static str, &'static str) {
        match self {
            Marks::Whole => ("transcript_usage_seen", "transcript"),
            Marks::File => ("transcript_file_usage_seen", "path"),
        }
    }
}

/// Gives what is new in the caller's transcripts to `issue_id`'s work
/// session, and marks it as seen. Run it after the work session row exists.
///
/// A current client reports each transcript file on its own (LLM-921). A
/// subagent with its own session counts only its own file. The main agent
/// counts the main transcript and each subagent file that no other session
/// reports as its own. Each file keeps its own marks, so parallel agents
/// never take each other's new time and tokens, and their time adds up.
pub async fn attribute_all(
    conn: &mut Conn,
    ctx: &Ctx,
    session: &str,
    issue_id: &str,
) -> ApiResult<()> {
    let ws_id: String =
        backend::query_scalar("SELECT id FROM work_sessions WHERE session_id = ? AND issue_id = ?")
            .bind(session)
            .bind(issue_id)
            .fetch_one(&mut *conn)
            .await?;
    let c = &ctx.client;
    let Some(report) = &c.transcript_files else {
        // A client from before LLM-921: one mark for the whole transcript.
        if let Some(t) = &c.transcript_path {
            attribute_whole(conn, &ws_id, t, c.usage.as_ref(), c.active_seconds).await?;
        }
        return Ok(());
    };
    if has_whole_marks(conn, &report.main).await? {
        // The first report per file of a transcript that has marks from
        // before LLM-921. What is new since those marks counts the old way,
        // once, so nothing counts twice and nothing is lost. Then each file
        // starts from what it holds now.
        attribute_whole(
            conn,
            &ws_id,
            &report.main,
            c.usage.as_ref(),
            c.active_seconds,
        )
        .await?;
        let mut main_listed = false;
        for f in &report.files {
            main_listed |= f.path == report.main;
            mark_file(conn, &f.path, &f.usage, f.active_seconds).await?;
        }
        if !main_listed {
            mark_file(conn, &report.main, &BTreeMap::new(), 0).await?;
        }
    } else {
        let others = match report.own {
            Some(_) => HashSet::new(),
            None => owned_by_others(conn, report, session).await?,
        };
        let counted = report.files.iter().filter(|f| match &report.own {
            Some(own) => &f.path == own,
            None => f.path == report.main || !others.contains(&f.path),
        });
        for f in counted {
            attribute_file(conn, &ws_id, f).await?;
        }
    }
    if let Some(own) = &report.own {
        backend::query(
            "INSERT INTO transcript_file_seen (path, active_seconds, owner_session) VALUES (?, 0, ?)
             ON CONFLICT (path) DO UPDATE SET owner_session = excluded.owner_session",
        )
        .bind(own)
        .bind(session)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// True when `main` has marks from before LLM-921 and no marks per file
/// yet. Every report per file marks the main transcript, so this holds only
/// until the first one.
async fn has_whole_marks(conn: &mut Conn, main: &str) -> ApiResult<bool> {
    Ok(backend::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM transcript_file_seen WHERE path = ?)
           AND (EXISTS (SELECT 1 FROM transcript_time_seen WHERE transcript = ?)
             OR EXISTS (SELECT 1 FROM transcript_usage_seen WHERE transcript = ?))",
    )
    .bind(main)
    .bind(main)
    .bind(main)
    .fetch_one(&mut *conn)
    .await?)
}

/// The subagent files of `report` that another session reports as its own.
async fn owned_by_others(
    conn: &mut Conn,
    report: &TranscriptFiles,
    session: &str,
) -> ApiResult<HashSet<String>> {
    let paths: Vec<&str> = report
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| *p != report.main)
        .collect();
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<String> = backend::query_scalar(
        "SELECT path FROM transcript_file_seen
         WHERE path IN (SELECT value FROM json_each(?)) AND owner_session IS NOT NULL AND owner_session <> ?",
    )
    .bind(serde_json::to_string(&paths)?)
    .bind(session)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Counts what is new in one file for the work session `ws_id`.
async fn attribute_file(conn: &mut Conn, ws_id: &str, f: &TranscriptFileTotals) -> ApiResult<()> {
    let seen: Option<i64> =
        backend::query_scalar("SELECT active_seconds FROM transcript_file_seen WHERE path = ?")
            .bind(&f.path)
            .fetch_optional(&mut *conn)
            .await?;
    // A lower total adds nothing: never invent time.
    let delta = f
        .active_seconds
        .saturating_sub(seen.unwrap_or(0).max(0) as u64);
    add_time(conn, ws_id, delta).await?;
    add_usage(conn, Marks::File, ws_id, &f.path, &f.usage).await?;
    mark_file_time(conn, &f.path, f.active_seconds).await
}

/// Sets one file's marks to what it holds now, and counts nothing.
async fn mark_file(
    conn: &mut Conn,
    path: &str,
    usage: &BTreeMap<String, TokenUsage>,
    active_seconds: u64,
) -> ApiResult<()> {
    mark_file_time(conn, path, active_seconds).await?;
    for (model, now) in usage {
        if now.is_plausible() && now.requests <= MAX_REQUESTS {
            set_usage_mark(conn, Marks::File, path, model, now).await?;
        }
    }
    Ok(())
}

async fn mark_file_time(conn: &mut Conn, path: &str, active_seconds: u64) -> ApiResult<()> {
    backend::query(
        "INSERT INTO transcript_file_seen (path, active_seconds) VALUES (?, ?)
         ON CONFLICT (path) DO UPDATE SET active_seconds = excluded.active_seconds",
    )
    .bind(path)
    .bind(active_seconds as i64)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Counts what is new in a whole transcript, as before LLM-921: one mark
/// for a main transcript and its subagent files together.
async fn attribute_whole(
    conn: &mut Conn,
    ws_id: &str,
    transcript: &str,
    usage: Option<&BTreeMap<String, TokenUsage>>,
    active_seconds: Option<u64>,
) -> ApiResult<()> {
    // Time first: a transcript that reported usage before time tracking
    // existed starts from the time it reports now.
    if let Some(now) = active_seconds {
        attribute_whole_time(conn, ws_id, transcript, now).await?;
    }
    if let Some(usage) = usage {
        add_usage(conn, Marks::Whole, ws_id, transcript, usage).await?;
    }
    Ok(())
}

/// Adds what is new in `cumulative` to the work session `ws_id`, and marks
/// it as seen under `key`.
async fn add_usage(
    conn: &mut Conn,
    marks: Marks,
    ws_id: &str,
    key: &str,
    cumulative: &BTreeMap<String, TokenUsage>,
) -> ApiResult<()> {
    let (table, col) = marks.usage_table();
    for (model, now) in cumulative {
        let seen: Option<Row> = backend::query_as(crate::sql!(
            "SELECT model, requests, input, output, cache_write_5m, cache_write_1h, cache_read FROM {table} WHERE {col} = ? AND model = ?"
        ))
        .bind(key)
        .bind(model)
        .fetch_optional(&mut *conn)
        .await?;
        // Counts that went down mean a new transcript under the same path:
        // start over from it.
        let delta = match &seen {
            None => *now,
            Some(s) => now.since(&to_usage(s)).unwrap_or(*now),
        };
        // A damaged or made-up transcript reports counts that no request
        // can use. They are neither counted nor marked seen, so the next
        // sane report counts from the last sane one (LLM-840). The check is
        // on the whole transcript: a delta can add tokens to a request that
        // an earlier report already counted.
        if !(now.is_plausible() && now.requests <= MAX_REQUESTS) {
            tracing::warn!(%key, %model, ?now, "ignored implausible token usage");
            continue;
        }
        if !delta.is_zero() {
            backend::query(
                "INSERT INTO work_session_usage (work_session_id, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (work_session_id, model) DO UPDATE SET requests = work_session_usage.requests + excluded.requests, input = work_session_usage.input + excluded.input, output = work_session_usage.output + excluded.output,
                 cache_write_5m = work_session_usage.cache_write_5m + excluded.cache_write_5m, cache_write_1h = work_session_usage.cache_write_1h + excluded.cache_write_1h, cache_read = work_session_usage.cache_read + excluded.cache_read",
            )
            .bind(ws_id)
            .bind(model)
            .bind(delta.requests as i64)
            .bind(delta.input as i64)
            .bind(delta.output as i64)
            .bind(delta.cache_write_5m as i64)
            .bind(delta.cache_write_1h as i64)
            .bind(delta.cache_read as i64)
            .execute(&mut *conn)
            .await?;
        }
        set_usage_mark(conn, marks, key, model, now).await?;
    }
    Ok(())
}

async fn set_usage_mark(
    conn: &mut Conn,
    marks: Marks,
    key: &str,
    model: &str,
    now: &TokenUsage,
) -> ApiResult<()> {
    let (table, col) = marks.usage_table();
    backend::query(crate::sql!(
        "INSERT INTO {table} ({col}, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT ({col}, model) DO UPDATE SET requests = excluded.requests, input = excluded.input, output = excluded.output,
         cache_write_5m = excluded.cache_write_5m, cache_write_1h = excluded.cache_write_1h, cache_read = excluded.cache_read"
    ))
    .bind(key)
    .bind(model)
    .bind(now.requests as i64)
    .bind(now.input as i64)
    .bind(now.output as i64)
    .bind(now.cache_write_5m as i64)
    .bind(now.cache_write_1h as i64)
    .bind(now.cache_read as i64)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn add_time(conn: &mut Conn, ws_id: &str, delta: u64) -> ApiResult<()> {
    if delta > 0 {
        backend::query("UPDATE work_sessions SET active_seconds = active_seconds + ? WHERE id = ?")
            .bind(delta as i64)
            .bind(ws_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Adds what is new in a whole transcript's active time. A transcript that
/// already reported usage before time tracking existed starts from what it
/// reports now, so past work gets no invented time.
async fn attribute_whole_time(
    conn: &mut Conn,
    ws_id: &str,
    transcript: &str,
    now: u64,
) -> ApiResult<()> {
    let seen: Option<i64> = backend::query_scalar(
        "SELECT active_seconds FROM transcript_time_seen WHERE transcript = ?",
    )
    .bind(transcript)
    .fetch_optional(&mut *conn)
    .await?;
    let delta = match seen {
        // A lower total adds nothing: never invent time.
        Some(s) => now.saturating_sub(s as u64),
        None => {
            let older: bool = backend::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM transcript_usage_seen WHERE transcript = ?)",
            )
            .bind(transcript)
            .fetch_one(&mut *conn)
            .await?;
            if older { 0 } else { now }
        }
    };
    add_time(conn, ws_id, delta).await?;
    backend::query(
        "INSERT INTO transcript_time_seen (transcript, active_seconds) VALUES (?, ?)
         ON CONFLICT (transcript) DO UPDATE SET active_seconds = excluded.active_seconds",
    )
    .bind(transcript)
    .bind(now as i64)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Usage by model for each work session ID.
pub async fn by_work_session(
    conn: &mut Conn,
    ids: &[String],
) -> ApiResult<BTreeMap<String, BTreeMap<String, TokenUsage>>> {
    let rows: Vec<WsRow> = backend::query_as(
        "SELECT work_session_id, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read FROM work_session_usage
         WHERE work_session_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&mut *conn)
    .await?;
    Ok(by_work_session_rows(rows))
}

/// The usage of each work session on one issue, as [`by_work_session`]
/// gives it, with no list of sessions needed first.
pub async fn by_issue_sessions(
    conn: &mut Conn,
    issue_id: &str,
) -> ApiResult<BTreeMap<String, BTreeMap<String, TokenUsage>>> {
    let rows: Vec<WsRow> = backend::query_as(
        "SELECT work_session_id, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read FROM work_session_usage
         WHERE work_session_id IN (SELECT id FROM work_sessions WHERE issue_id = ?)",
    )
    .bind(issue_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(by_work_session_rows(rows))
}

type WsRow = (String, String, i64, i64, i64, i64, i64, i64);

fn by_work_session_rows(rows: Vec<WsRow>) -> BTreeMap<String, BTreeMap<String, TokenUsage>> {
    let mut out: BTreeMap<String, BTreeMap<String, TokenUsage>> = BTreeMap::new();
    for (ws, model, a, b, c, d, e, f) in rows {
        out.entry(ws)
            .or_default()
            .insert(model.clone(), to_usage(&(model, a, b, c, d, e, f)));
    }
    out
}

/// The cost of each issue in USD, in one query for the whole page. An issue
/// is left out when it has no usage, or when none of its models has a price.
pub async fn cost_by_issue(conn: &mut Conn, ids: &[String]) -> ApiResult<HashMap<String, f64>> {
    type CostRow = (String, String, i64, i64, i64, i64, i64, i64);
    let rows: Vec<CostRow> = backend::query_as(
        "SELECT ws.issue_id, u.model, CAST(SUM(u.requests) AS BIGINT), CAST(SUM(u.input) AS BIGINT), CAST(SUM(u.output) AS BIGINT), CAST(SUM(u.cache_write_5m) AS BIGINT), CAST(SUM(u.cache_write_1h) AS BIGINT), CAST(SUM(u.cache_read) AS BIGINT)
         FROM json_each(?) page
         CROSS JOIN work_sessions ws ON ws.issue_id = page.value
         CROSS JOIN work_session_usage u ON u.work_session_id = ws.id
         GROUP BY ws.issue_id, u.model",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let prices = prices(conn).await?;
    let mut by_issue: HashMap<String, BTreeMap<String, TokenUsage>> = HashMap::new();
    for (issue, model, a, b, c, d, e, f) in rows {
        by_issue
            .entry(issue)
            .or_default()
            .insert(model.clone(), to_usage(&(model, a, b, c, d, e, f)));
    }
    Ok(by_issue
        .into_iter()
        .filter_map(|(issue, by_model)| {
            let cost = summary(by_model, &prices).cost_usd?;
            (cost > 0.0).then_some((issue, cost))
        })
        .collect())
}

/// The active time of each issue over all its sessions, in one query for
/// the whole page. An issue with no time data is left out.
pub async fn active_seconds_by_issue(
    conn: &mut Conn,
    ids: &[String],
) -> ApiResult<HashMap<String, u64>> {
    let rows: Vec<(String, i64)> = backend::query_as(
        "SELECT ws.issue_id, CAST(SUM(ws.active_seconds) AS BIGINT)
         FROM json_each(?) page
         CROSS JOIN work_sessions ws ON ws.issue_id = page.value
         GROUP BY ws.issue_id
         HAVING SUM(ws.active_seconds) > 0",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|(i, s)| (i, s as u64)).collect())
}

pub fn merge(into: &mut BTreeMap<String, TokenUsage>, from: &BTreeMap<String, TokenUsage>) {
    for (m, u) in from {
        into.entry(m.clone()).or_default().add(u);
    }
}

pub fn summary(
    by_model: BTreeMap<String, TokenUsage>,
    prices: &BTreeMap<String, ModelPrice>,
) -> UsageSummary {
    UsageSummary::build(by_model, prices)
}

pub async fn work_session_rows(
    c: &mut Conn,
    project: Option<&str>,
    issue: Option<&str>,
    session: Option<&str>,
) -> ApiResult<Vec<WorkSessionRow>> {
    Ok(backend::query_as(
        "SELECT w.id, i.key, i.title, w.active_seconds FROM work_sessions w JOIN issues i ON i.id = w.issue_id
         WHERE (? IS NULL OR i.project_id = ?) AND (? IS NULL OR i.id = ?) AND (? IS NULL OR w.session_id = ?)",
    )
        .bind(project)
        .bind(project)
        .bind(issue)
        .bind(issue)
        .bind(session)
        .bind(session)
        .fetch_all(&mut *c)
        .await?)
}
