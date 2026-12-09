//! Token usage: attribution on write, totals and prices.

use std::collections::{BTreeMap, HashMap};

use crate::store::backend::Conn;
use llmtodo_api_types::{
    ModelPrice, TokenUsage, TranscriptFileTotals, TranscriptFiles, USAGE_RECORDED, USAGE_SEND_ALL,
    UsageSummary,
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

/// Gives what is new in the caller's transcripts to `issue_id`'s work
/// session, and marks it as seen. Run it after the work session row exists.
/// Returns the answer for the usage header, [`USAGE_RECORDED`] or
/// [`USAGE_SEND_ALL`], when the caller reported files one by one.
///
/// A current client reports each transcript file on its own (LLM-921). A
/// subagent with its own session counts only its own file. The main agent
/// counts the main transcript and each subagent file that no other session
/// reports as its own. Each file keeps its own marks, so parallel agents
/// never take each other's new time and tokens, and their time adds up. A
/// file the report leaves out has not changed.
pub async fn attribute_all(
    conn: &mut Conn,
    ctx: &Ctx,
    session: &str,
    issue_id: &str,
) -> ApiResult<Option<&'static str>> {
    let ws_id: String =
        backend::query_scalar("SELECT id FROM work_sessions WHERE session_id = ? AND issue_id = ?")
            .bind(session)
            .bind(issue_id)
            .fetch_one(&mut *conn)
            .await?;
    let c = &ctx.client;
    let Some(report) = &c.transcript_files else {
        // A client from before LLM-921: one mark for the whole transcript.
        // Once a newer client counts its files one by one, the old marks
        // stand still, so an old report would count that work again. It
        // counts nothing then; the next report per file counts the work.
        if let Some(t) = &c.transcript_path
            && !marks_of(conn, t).await?.0
        {
            attribute_whole(conn, &ws_id, t, c.usage.as_ref(), c.active_seconds).await?;
        }
        return Ok(None);
    };
    let (per_file, whole) = marks_of(conn, &report.main).await?;
    if whole && !per_file {
        // The first report per file of a transcript that has marks from
        // before LLM-921. What is new since those marks counts the old way,
        // once, so nothing counts twice and nothing is lost. Then each file
        // starts from what it holds now, which needs every file.
        attribute_whole(
            conn,
            &ws_id,
            &report.main,
            c.usage.as_ref(),
            c.active_seconds,
        )
        .await?;
        if !report.complete {
            return Ok(Some(USAGE_SEND_ALL));
        }
        let mut files: Vec<&TranscriptFileTotals> = report.files.iter().collect();
        let empty_main = TranscriptFileTotals {
            path: report.main.clone(),
            ..TranscriptFileTotals::default()
        };
        if !report.files.iter().any(|f| f.path == report.main) {
            files.push(&empty_main);
        }
        let time: Vec<(&str, u64)> = files
            .iter()
            .map(|f| (f.path.as_str(), f.active_seconds))
            .collect();
        let usage: Vec<(&str, &str, TokenUsage)> = files
            .iter()
            .flat_map(|f| {
                f.usage
                    .iter()
                    .filter(|(_, u)| plausible(u))
                    .map(|(m, u)| (f.path.as_str(), m.as_str(), *u))
            })
            .collect();
        write_marks(conn, &time, &usage).await?;
    } else {
        attribute_files(conn, &ws_id, report, session).await?;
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
    Ok(Some(USAGE_RECORDED))
}

/// Whether `main` has marks per file, for itself or any file in its
/// folder, and whether it has marks from before LLM-921 for the whole
/// transcript. Once a file has a mark per file, the old marks no longer
/// count anything.
async fn marks_of(conn: &mut Conn, main: &str) -> ApiResult<(bool, bool)> {
    let folder = format!("{}/", main.strip_suffix(".jsonl").unwrap_or(main));
    Ok(backend::query_as(
        "SELECT EXISTS (SELECT 1 FROM transcript_file_seen WHERE path = ? OR substr(path, 1, ?) = ?),
                EXISTS (SELECT 1 FROM transcript_time_seen WHERE transcript = ?)
             OR EXISTS (SELECT 1 FROM transcript_usage_seen WHERE transcript = ?)",
    )
    .bind(main)
    .bind(folder.chars().count() as i64)
    .bind(&folder)
    .bind(main)
    .bind(main)
    .fetch_one(&mut *conn)
    .await?)
}

/// True for usage that a request can really use (LLM-840).
fn plausible(u: &TokenUsage) -> bool {
    u.is_plausible() && u.requests <= MAX_REQUESTS
}

type FileUsageRow = (String, String, i64, i64, i64, i64, i64, i64);

/// Counts what is new in the files the caller counts, with one read of
/// their marks and one write of the marks that changed.
async fn attribute_files(
    conn: &mut Conn,
    ws_id: &str,
    report: &TranscriptFiles,
    session: &str,
) -> ApiResult<()> {
    if report.files.is_empty() {
        return Ok(());
    }
    let paths: Vec<&str> = report.files.iter().map(|f| f.path.as_str()).collect();
    let paths = serde_json::to_string(&paths)?;
    let seen: Vec<(String, i64, Option<String>)> = backend::query_as(
        "SELECT path, active_seconds, owner_session FROM transcript_file_seen
         WHERE path IN (SELECT value FROM json_each(?))",
    )
    .bind(&paths)
    .fetch_all(&mut *conn)
    .await?;
    let seen: HashMap<String, (u64, Option<String>)> = seen
        .into_iter()
        .map(|(p, s, o)| (p, (s.max(0) as u64, o)))
        .collect();
    let seen_usage: Vec<FileUsageRow> = backend::query_as(
        "SELECT path, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read FROM transcript_file_usage_seen
         WHERE path IN (SELECT value FROM json_each(?))",
    )
    .bind(&paths)
    .fetch_all(&mut *conn)
    .await?;
    let seen_usage: HashMap<(String, String), TokenUsage> = seen_usage
        .into_iter()
        .map(|(p, m, a, b, c, d, e, f)| {
            let u = to_usage(&(m.clone(), a, b, c, d, e, f));
            ((p, m), u)
        })
        .collect();

    let mut time = 0;
    let mut usage: BTreeMap<String, TokenUsage> = BTreeMap::new();
    let mut time_marks: Vec<(&str, u64)> = Vec::new();
    let mut usage_marks: Vec<(&str, &str, TokenUsage)> = Vec::new();
    for f in &report.files {
        let mark = seen.get(&f.path);
        let counted = match &report.own {
            Some(own) => &f.path == own,
            None => {
                f.path == report.main
                    || mark
                        .and_then(|m| m.1.as_deref())
                        .is_none_or(|owner| owner == session)
            }
        };
        if !counted {
            continue;
        }
        if mark.map(|m| m.0) != Some(f.active_seconds) {
            // A lower total adds nothing: never invent time.
            time += f.active_seconds.saturating_sub(mark.map_or(0, |m| m.0));
            time_marks.push((&f.path, f.active_seconds));
        }
        for (model, now) in &f.usage {
            // A damaged or made-up count is neither counted nor marked, so
            // the next sane report counts from the last sane one (LLM-840).
            if !plausible(now) {
                tracing::warn!(path = %f.path, %model, ?now, "ignored implausible token usage");
                continue;
            }
            let before = seen_usage.get(&(f.path.clone(), model.clone()));
            if before == Some(now) {
                continue;
            }
            // Counts that went down mean a new file under the same path:
            // start over from it.
            let delta = match before {
                None => *now,
                Some(s) => now.since(s).unwrap_or(*now),
            };
            usage.entry(model.clone()).or_default().add(&delta);
            usage_marks.push((&f.path, model, *now));
        }
    }
    add_time(conn, ws_id, time).await?;
    let usage: Vec<(&String, &TokenUsage)> = usage.iter().filter(|(_, u)| !u.is_zero()).collect();
    if !usage.is_empty() {
        let mut b = backend::QueryBuilder::new(
            "INSERT INTO work_session_usage (work_session_id, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read) VALUES ",
        );
        for (i, (model, u)) in usage.iter().enumerate() {
            if i > 0 {
                b.push(", ");
            }
            b.push("(").push_bind(ws_id).push(", ").push_bind(*model);
            push_counts(&mut b, u);
            b.push(")");
        }
        b.push(
            " ON CONFLICT (work_session_id, model) DO UPDATE SET requests = work_session_usage.requests + excluded.requests, input = work_session_usage.input + excluded.input, output = work_session_usage.output + excluded.output,
             cache_write_5m = work_session_usage.cache_write_5m + excluded.cache_write_5m, cache_write_1h = work_session_usage.cache_write_1h + excluded.cache_write_1h, cache_read = work_session_usage.cache_read + excluded.cache_read",
        );
        b.build().execute(&mut *conn).await?;
    }
    write_marks(conn, &time_marks, &usage_marks).await
}

/// Appends `, requests, input, …` as bound values.
fn push_counts(b: &mut backend::QueryBuilder, u: &TokenUsage) {
    for n in [
        u.requests,
        u.input,
        u.output,
        u.cache_write_5m,
        u.cache_write_1h,
        u.cache_read,
    ] {
        b.push(", ").push_bind(n as i64);
    }
}

/// Sets the time marks and the usage marks of files, in one statement
/// each.
async fn write_marks(
    conn: &mut Conn,
    time: &[(&str, u64)],
    usage: &[(&str, &str, TokenUsage)],
) -> ApiResult<()> {
    if !time.is_empty() {
        let mut b = backend::QueryBuilder::new(
            "INSERT INTO transcript_file_seen (path, active_seconds) VALUES ",
        );
        for (i, (path, s)) in time.iter().enumerate() {
            if i > 0 {
                b.push(", ");
            }
            b.push("(")
                .push_bind(*path)
                .push(", ")
                .push_bind(*s as i64)
                .push(")");
        }
        b.push(" ON CONFLICT (path) DO UPDATE SET active_seconds = excluded.active_seconds");
        b.build().execute(&mut *conn).await?;
    }
    if !usage.is_empty() {
        let mut b = backend::QueryBuilder::new(
            "INSERT INTO transcript_file_usage_seen (path, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read) VALUES ",
        );
        for (i, (path, model, u)) in usage.iter().enumerate() {
            if i > 0 {
                b.push(", ");
            }
            b.push("(").push_bind(*path).push(", ").push_bind(*model);
            push_counts(&mut b, u);
            b.push(")");
        }
        b.push(
            " ON CONFLICT (path, model) DO UPDATE SET requests = excluded.requests, input = excluded.input, output = excluded.output,
             cache_write_5m = excluded.cache_write_5m, cache_write_1h = excluded.cache_write_1h, cache_read = excluded.cache_read",
        );
        b.build().execute(&mut *conn).await?;
    }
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
        add_usage(conn, ws_id, transcript, usage).await?;
    }
    Ok(())
}

/// Adds what is new in `cumulative` to the work session `ws_id`, and marks
/// it as seen under `key`.
async fn add_usage(
    conn: &mut Conn,
    ws_id: &str,
    key: &str,
    cumulative: &BTreeMap<String, TokenUsage>,
) -> ApiResult<()> {
    for (model, now) in cumulative {
        let seen: Option<Row> = backend::query_as(
            "SELECT model, requests, input, output, cache_write_5m, cache_write_1h, cache_read FROM transcript_usage_seen WHERE transcript = ? AND model = ?",
        )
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
        if !plausible(now) {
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
        backend::query(
            "INSERT INTO transcript_usage_seen (transcript, model, requests, input, output, cache_write_5m, cache_write_1h, cache_read) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (transcript, model) DO UPDATE SET requests = excluded.requests, input = excluded.input, output = excluded.output,
             cache_write_5m = excluded.cache_write_5m, cache_write_1h = excluded.cache_write_1h, cache_read = excluded.cache_read",
        )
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
    }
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
