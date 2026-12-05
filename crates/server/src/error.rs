use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use llmtodo_api_types::{ErrorBody, ErrorCode, ErrorDetail};
use serde_json::Value;

/// An error that becomes `{"error": {"code", "message", "details"}}`.
#[derive(Debug)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Value,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Value::Null,
        }
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, m)
    }

    pub fn not_found(what: &str, reference: &str) -> Self {
        Self::new(
            ErrorCode::NotFound,
            format!("{what} {reference:?} not found"),
        )
        .with_details(serde_json::json!({ "kind": what, "ref": reference }))
    }

    pub fn validation(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Validation, m)
    }

    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, m)
    }

    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, m)
    }

    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, m)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.code == ErrorCode::Internal {
            tracing::error!(message = %self.message, "internal error");
        }
        let status = StatusCode::from_u16(self.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let lost = (self.code == ErrorCode::DatabaseUnreachable).then(|| LostDatabase {
            reason: self.details["reason"]
                .as_str()
                .unwrap_or(&self.message)
                .to_string(),
            commit_unknown: self.details["commit_unknown"].as_bool().unwrap_or(false),
        });
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code,
                message: self.message,
                details: self.details,
            },
        };
        let mut res = (status, Json(body)).into_response();
        if let Some(lost) = lost {
            res.extensions_mut().insert(lost);
        }
        res
    }
}

/// Marks a response whose request lost the database. The router reads it
/// to name the database host, which the error does not know.
#[derive(Debug, Clone)]
pub struct LostDatabase {
    pub reason: String,
    /// The connection dropped during the commit, so the write may have
    /// landed. Offline mode must not run it again on the copy (LLM-471).
    pub commit_unknown: bool,
}

/// The reason a database error means the server lost its database, or
/// `None` for an error in the query itself (LLM-470). The network is down,
/// the host refused the connection, the pool waited too long, or Postgres
/// closed the connection, as Neon does when it suspends.
pub fn lost_database(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Io(e) => Some(e.to_string()),
        sqlx::Error::Tls(e) => Some(format!("TLS: {e}")),
        sqlx::Error::PoolTimedOut => Some(format!(
            "no connection within {} seconds",
            crate::db::ACQUIRE_WAIT.as_secs()
        )),
        sqlx::Error::PoolClosed => Some("the connection pool is closed".into()),
        sqlx::Error::WorkerCrashed => Some("the database connection crashed".into()),
        sqlx::Error::Protocol(m) => Some(m.clone()),
        // SQLSTATE class 08 is a connection error, and 57P01 to 57P03 mean
        // the server shut down or cannot take connections yet.
        sqlx::Error::Database(db) => db
            .code()
            .filter(|c| c.starts_with("08") || matches!(c.as_ref(), "57P01" | "57P02" | "57P03"))
            .map(|_| db.message().to_string()),
        _ => None,
    }
}

impl ApiError {
    /// The server cannot reach its shared database. The router adds the
    /// host, which this layer does not know.
    pub fn database_unreachable(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::new(
            ErrorCode::DatabaseUnreachable,
            format!("Shared database unreachable: {reason}"),
        )
        .with_details(serde_json::json!({ "reason": reason }))
    }
}

/// The tables with a unique index, each with the entity and the field that
/// index guards. Checked in order, by the table that starts the index name.
const UNIQUE_TABLES: &[(&str, &str, &str)] = &[
    ("saved_views", "view", "name"),
    ("labels", "label", "name"),
    ("statuses", "status", "name"),
    ("projects", "project", "slug"),
    ("milestones", "milestone", "name"),
    ("teams", "team", "key"),
    ("documents", "document", "slug"),
    ("attachments", "attachment", "url"),
    ("relations", "relation", "issues"),
    ("issues", "issue", "key"),
    ("issue_keys", "issue", "key"),
    ("actors", "actor", "identity"),
    ("claims", "claim", "issue"),
    ("reviews", "review", "round"),
    ("files", "file", "url"),
];

/// The entity and the field a unique index guards (LLM-860). Postgres names
/// the index, such as `labels_name` or `projects_slug_key`. SQLite names it
/// in the message: `UNIQUE constraint failed: index 'labels_name'`, or the
/// columns, as in `statuses.team_id, statuses.name`.
fn duplicate_target(db: &dyn sqlx::error::DatabaseError) -> (&'static str, &'static str) {
    let target = match db.constraint() {
        Some(c) => c.to_string(),
        None => {
            let m = db.message();
            let rest = m.split_once("constraint failed: ").map_or(m, |(_, r)| r);
            rest.strip_prefix("index '")
                .map_or(rest, |r| r.trim_end_matches('\''))
                .to_string()
        }
    };
    let found = UNIQUE_TABLES.iter().find(|(table, ..)| {
        target
            .strip_prefix(table)
            .is_some_and(|r| r.is_empty() || r.starts_with(['_', '.']))
    });
    match found {
        Some((_, entity, _)) if target.contains("linear_id") => (entity, "linear_id"),
        Some((_, entity, field)) => (entity, field),
        None => ("record", "value"),
    }
}

impl ApiError {
    /// A write that a unique index refused. The message names the entity and
    /// the field, never the database's own text, so it reads the same on
    /// both backends. [`OnDuplicate::on_duplicate`] names the value too.
    fn duplicate((entity, field): (&str, &str)) -> Self {
        let article = if entity.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        ApiError::conflict(format!(
            "{article} {entity} with that {field} already exists"
        ))
        .with_details(serde_json::json!({
            "reason": "duplicate",
            "entity": entity,
            "field": field,
        }))
    }

    /// The write clashed with a unique index.
    pub fn is_duplicate(&self) -> bool {
        self.code == ErrorCode::Conflict && self.details["reason"] == "duplicate"
    }
}

/// Names the clashing value in a unique-index error, such as `a label named
/// "bug" already exists in group Kind`. Other errors pass through.
pub trait OnDuplicate<T> {
    fn on_duplicate(self, value: &str, message: impl FnOnce() -> String) -> ApiResult<T>;
}

impl<T> OnDuplicate<T> for ApiResult<T> {
    fn on_duplicate(self, value: &str, message: impl FnOnce() -> String) -> ApiResult<T> {
        self.map_err(|mut e| {
            if e.is_duplicate() {
                e.message = message();
                e.details["value"] = value.into();
            }
            e
        })
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        if let Some(reason) = lost_database(&e) {
            return ApiError::database_unreachable(reason);
        }
        if let sqlx::Error::Database(db) = &e {
            if db.kind() == sqlx::error::ErrorKind::UniqueViolation {
                return ApiError::duplicate(duplicate_target(db.as_ref()));
            }
            let msg = db.message();
            if msg.contains("FOREIGN KEY constraint failed") {
                return ApiError::validation(format!("still in use or missing a reference: {msg}"));
            }
            if msg.contains("CHECK constraint failed") {
                return ApiError::validation(msg.to_string());
            }
        }
        ApiError::internal(format!("database error: {e}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        if let Some(reason) = e.downcast_ref::<sqlx::Error>().and_then(lost_database) {
            return ApiError::database_unreachable(reason);
        }
        ApiError::internal(format!("{e:#}"))
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::internal(format!("json error: {e}"))
    }
}

impl From<llmtodo_core::PatchError> for ApiError {
    fn from(e: llmtodo_core::PatchError) -> Self {
        match e {
            llmtodo_core::PatchError::Question(m) => ApiError::validation(m),
            e => ApiError::new(ErrorCode::PatchMismatch, e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_connection_is_an_unreachable_database() {
        let e = ApiError::from(sqlx::Error::PoolTimedOut);
        assert_eq!(e.code, ErrorCode::DatabaseUnreachable);
        assert_eq!(e.code.exit_code(), 7);
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let e = ApiError::from(sqlx::Error::Io(io));
        assert_eq!(e.code, ErrorCode::DatabaseUnreachable);
        assert!(
            e.message.starts_with("Shared database unreachable"),
            "{}",
            e.message
        );
    }

    #[test]
    fn a_bad_query_stays_an_internal_error() {
        let e = ApiError::from(sqlx::Error::RowNotFound);
        assert_eq!(e.code, ErrorCode::Internal);
    }
}
