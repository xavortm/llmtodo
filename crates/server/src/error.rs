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

/// The tables with a unique index: the entity, the field the index guards,
/// and the message for a clash. The longest table that starts the index
/// name wins.
const UNIQUE_TABLES: &[(&str, &str, &str, &str)] = &[
    (
        "saved_views",
        "view",
        "name",
        "a view with that name already exists",
    ),
    (
        "labels",
        "label",
        "name",
        "a label with that name already exists",
    ),
    (
        "statuses",
        "status",
        "name",
        "a status with that name already exists",
    ),
    (
        "projects",
        "project",
        "slug",
        "a project with that slug already exists",
    ),
    (
        "milestones",
        "milestone",
        "name",
        "a milestone with that name already exists",
    ),
    (
        "teams",
        "team",
        "key",
        "a team with that key already exists",
    ),
    (
        "documents",
        "document",
        "slug",
        "a document with that slug already exists",
    ),
    (
        "attachments",
        "attachment",
        "url",
        "an attachment with that URL already exists",
    ),
    (
        "relations",
        "relation",
        "issues",
        "that relation between those issues already exists",
    ),
    (
        "issues",
        "issue",
        "key",
        "an issue with that key already exists",
    ),
    // The trigram search table on Postgres.
    (
        "issues_trgm",
        "search row",
        "id",
        "a search row with that id already exists",
    ),
    (
        "issue_keys",
        "issue",
        "key",
        "an issue with that key already exists",
    ),
    ("actors", "actor", "identity", "that actor already exists"),
    (
        "claims",
        "claim",
        "issue",
        "that issue already has a live claim",
    ),
    (
        "reviews",
        "review",
        "round",
        "that review round already exists",
    ),
    ("files", "file", "content", "that file already exists"),
];

/// What a unique index guards (LLM-860).
struct Duplicate {
    entity: &'static str,
    field: &'static str,
    message: String,
    /// The index or the columns, as the database names them.
    index: String,
}

/// Reads which unique index refused a write. Postgres names the index, such
/// as `labels_name` or `projects_slug_key`. SQLite names it in the message:
/// `UNIQUE constraint failed: index 'labels_name'`, or the columns, as in
/// `statuses.team_id, statuses.name`.
fn duplicate_target(db: &dyn sqlx::error::DatabaseError) -> Duplicate {
    let index = match db.constraint() {
        Some(c) => c.to_string(),
        None => {
            let m = db.message();
            let rest = m.split_once("constraint failed: ").map_or(m, |(_, r)| r);
            rest.strip_prefix("index '")
                .map_or(rest, |r| r.trim_end_matches('\''))
                .to_string()
        }
    };
    // The longest table that starts the name, so `issues_trgm_pkey` is
    // not taken for `issues`.
    let found = UNIQUE_TABLES
        .iter()
        .filter(|(table, ..)| {
            index
                .strip_prefix(table)
                .is_some_and(|r| r.is_empty() || r.starts_with(['_', '.']))
        })
        .max_by_key(|(table, ..)| table.len());
    let Some((table, entity, field, message)) = found else {
        return Duplicate {
            entity: "record",
            field: "value",
            message: "that value already exists".into(),
            index,
        };
    };
    // A clash on the ID or the Linear ID is not the field a person typed.
    // `issue_keys` and `files` have their guarded field as primary key.
    let pk_is_id = !matches!(*table, "issue_keys" | "files");
    let other = if index.contains("linear_id") {
        Some("linear_id")
    } else if (pk_is_id && index.ends_with("_pkey")) || index == format!("{table}.id") {
        Some("id")
    } else {
        None
    };
    match other {
        Some(f) => Duplicate {
            entity,
            field: f,
            message: format!(
                "{} {entity} with that {} already exists",
                if entity.starts_with(['a', 'e', 'i', 'o', 'u']) {
                    "an"
                } else {
                    "a"
                },
                f.replace('_', " ")
            ),
            index,
        },
        None => Duplicate {
            entity,
            field,
            message: message.to_string(),
            index,
        },
    }
}

impl ApiError {
    /// A write that a unique index refused. The message names the entity and
    /// the field, never the database's own text. The index name at its end
    /// is each backend's own. [`OnDuplicate::on_duplicate`] replaces the
    /// message with one that names the value, the same on both backends.
    fn duplicate(d: Duplicate) -> Self {
        // The index name, not the database's text, so a clash outside an
        // entity endpoint, such as in `db migrate`, can still be traced.
        ApiError::conflict(format!("{} (unique index {})", d.message, d.index)).with_details(
            serde_json::json!({
                "reason": "duplicate",
                "entity": d.entity,
                "field": d.field,
                "index": d.index,
            }),
        )
    }

    /// The write clashed with a unique index.
    pub fn is_duplicate(&self) -> bool {
        self.code == ErrorCode::Conflict && self.details["reason"] == "duplicate"
    }
}

/// Names the clashing value in a unique-index error, such as `a label named
/// "bug" already exists in group Kind`. Other errors pass through, and so
/// does a clash on the entity's ID, which is not the value the caller names.
pub trait OnDuplicate<T> {
    fn on_duplicate(self, value: &str, message: impl FnOnce() -> String) -> ApiResult<T>;
}

impl<T> OnDuplicate<T> for ApiResult<T> {
    fn on_duplicate(self, value: &str, message: impl FnOnce() -> String) -> ApiResult<T> {
        self.map_err(|mut e| {
            let named = !matches!(
                e.details["field"].as_str(),
                Some("id" | "linear_id" | "value")
            );
            if e.is_duplicate() && named {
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
                // The error leaves the database's text out, so the log keeps
                // it for a clash nobody expects, such as in `db migrate`.
                tracing::info!(message = %db.message(), "unique index refused a write");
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

impl From<llmtodo_core::LineError> for ApiError {
    /// A title, name, branch or path that is not one short line (LLM-847).
    fn from(e: llmtodo_core::LineError) -> Self {
        let mut details = serde_json::json!({ "field": e.field(), "rule": e.rule() });
        if let llmtodo_core::LineError::TooLong { max, .. } = &e {
            details["max"] = (*max).into();
        }
        ApiError::validation(e.to_string()).with_details(details)
    }
}

impl From<llmtodo_core::PatchError> for ApiError {
    fn from(e: llmtodo_core::PatchError) -> Self {
        match e {
            llmtodo_core::PatchError::Question(m) | llmtodo_core::PatchError::Structure(m) => {
                ApiError::validation(m)
            }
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

    /// A database error as SQLite (no constraint, the index in the message)
    /// or Postgres (the constraint name) reports a unique violation.
    #[derive(Debug)]
    struct Unique {
        message: String,
        constraint: Option<&'static str>,
    }

    impl std::fmt::Display for Unique {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl std::error::Error for Unique {}

    impl sqlx::error::DatabaseError for Unique {
        fn message(&self) -> &str {
            &self.message
        }
        fn constraint(&self) -> Option<&str> {
            self.constraint
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::UniqueViolation
        }
    }

    fn clash(message: &str, constraint: Option<&'static str>) -> ApiError {
        ApiError::from(sqlx::Error::Database(Box::new(Unique {
            message: message.into(),
            constraint,
        })))
    }

    /// LLM-860: both backends' index names map to the same entity and
    /// field, and no message holds the database's text.
    #[test]
    fn unique_violations_name_the_entity_and_field() {
        let cases = [
            (
                "UNIQUE constraint failed: index 'labels_name'",
                None,
                "label",
                "name",
            ),
            (
                "duplicate key value violates unique constraint \"labels_name\"",
                Some("labels_name"),
                "label",
                "name",
            ),
            (
                "UNIQUE constraint failed: statuses.team_id, statuses.name",
                None,
                "status",
                "name",
            ),
            ("x", Some("statuses_team_name"), "status", "name"),
            (
                "UNIQUE constraint failed: projects.slug",
                None,
                "project",
                "slug",
            ),
            ("x", Some("projects_slug_key"), "project", "slug"),
            ("x", Some("saved_views_name_key"), "view", "name"),
            (
                "UNIQUE constraint failed: labels.linear_id",
                None,
                "label",
                "linear_id",
            ),
            ("UNIQUE constraint failed: labels.id", None, "label", "id"),
            ("x", Some("labels_pkey"), "label", "id"),
            ("x", Some("issue_keys_pkey"), "issue", "key"),
            (
                "UNIQUE constraint failed: issue_keys.key",
                None,
                "issue",
                "key",
            ),
            ("x", Some("issues_trgm_pkey"), "search row", "id"),
            (
                "UNIQUE constraint failed: attachments.linear_id",
                None,
                "attachment",
                "linear_id",
            ),
            (
                "UNIQUE constraint failed: relations.type, relations.from_id, relations.to_id",
                None,
                "relation",
                "issues",
            ),
            (
                "UNIQUE constraint failed: mystery.thing",
                None,
                "record",
                "value",
            ),
        ];
        for (message, constraint, entity, field) in cases {
            let e = clash(message, constraint);
            assert_eq!(e.code, ErrorCode::Conflict, "{message}");
            assert!(e.is_duplicate());
            assert_eq!(
                (e.details["entity"].as_str(), e.details["field"].as_str()),
                (Some(entity), Some(field)),
                "{message} {constraint:?}"
            );
            assert!(!e.message.contains("UNIQUE"), "{}", e.message);
            assert!(!e.message.contains("duplicate key"), "{}", e.message);
        }
        let e = clash(
            "UNIQUE constraint failed: relations.type, relations.from_id, relations.to_id",
            None,
        );
        assert_eq!(
            e.message,
            "that relation between those issues already exists (unique index relations.type, relations.from_id, relations.to_id)"
        );
        let e = clash("UNIQUE constraint failed: attachments.linear_id", None);
        assert!(
            e.message.starts_with("an attachment with that linear id"),
            "{}",
            e.message
        );
        let e = clash("UNIQUE constraint failed: mystery.thing", None);
        assert!(e.message.contains("mystery.thing"), "{}", e.message);
    }

    /// A clash on an ID keeps its own message: the caller's value is not
    /// what clashed.
    #[test]
    fn on_duplicate_names_only_the_field_it_guards() {
        let r: ApiResult<()> = Err(clash("UNIQUE constraint failed: labels.id", None));
        let e = r
            .on_duplicate("bug", || "a label named bug".into())
            .unwrap_err();
        assert_eq!(
            e.message,
            "a label with that id already exists (unique index labels.id)"
        );
        let r: ApiResult<()> = Err(clash("UNIQUE constraint failed: index 'labels_name'", None));
        let e = r
            .on_duplicate("bug", || "a label named bug".into())
            .unwrap_err();
        assert_eq!(e.message, "a label named bug");
        assert_eq!(e.details["value"], "bug");
    }

    #[test]
    fn a_bad_query_stays_an_internal_error() {
        let e = ApiError::from(sqlx::Error::RowNotFound);
        assert_eq!(e.code, ErrorCode::Internal);
    }
}
