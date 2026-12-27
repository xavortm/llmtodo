//! Typed HTTP client for the llmtodo API, used by the CLI and the app.

pub mod config;
pub mod data_dir;
pub mod database;
pub mod git;
pub mod identity;
pub mod live;

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use llmtodo_api_types::routes::{self, Method};
use llmtodo_api_types::*;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use llmtodo_api_types as types;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The server answered with an error body.
    #[error("{}", .detail.message)]
    Api { status: u16, detail: ErrorDetail },
    #[error("cannot reach the llmtodo server: {0}")]
    Unreachable(String),
    #[error("{0}")]
    Other(String),
}

impl ClientError {
    /// The server, or a server that could not start, cannot reach its
    /// shared database (LLM-470). The message names the host when known.
    pub fn database_unreachable(host: Option<&str>, reason: &str) -> Self {
        let message = match host {
            Some(host) => format!("Shared database unreachable at {host}: {reason}"),
            None => format!("Shared database unreachable: {reason}"),
        };
        ClientError::Api {
            status: ErrorCode::DatabaseUnreachable.http_status(),
            detail: ErrorDetail {
                code: ErrorCode::DatabaseUnreachable,
                message,
                details: serde_json::json!({ "database_host": host, "reason": reason }),
            },
        }
    }

    /// For an error about the shared database: its host, when known. The
    /// outer `None` means the error is about something else.
    pub fn lost_database(&self) -> Option<Option<String>> {
        match self {
            ClientError::Api { detail, .. } if detail.code == ErrorCode::DatabaseUnreachable => {
                Some(detail.details["database_host"].as_str().map(str::to_string))
            }
            _ => None,
        }
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            ClientError::Api { detail, .. } => detail.code,
            ClientError::Unreachable(_) => ErrorCode::Unreachable,
            ClientError::Other(_) => ErrorCode::Internal,
        }
    }

    /// The CLI exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            ClientError::Api { detail, .. } => detail.code.exit_code(),
            ClientError::Unreachable(_) => 7,
            ClientError::Other(_) => 1,
        }
    }

    pub fn to_body(&self) -> ErrorBody {
        match self {
            ClientError::Api { detail, .. } => ErrorBody {
                error: detail.clone(),
            },
            ClientError::Unreachable(m) => ErrorBody {
                error: ErrorDetail {
                    code: ErrorCode::Unreachable,
                    message: format!("cannot reach the llmtodo server: {m}"),
                    details: serde_json::json!({ "unreachable": true }),
                },
            },
            ClientError::Other(m) => ErrorBody {
                error: ErrorDetail {
                    code: ErrorCode::Internal,
                    message: m.clone(),
                    details: serde_json::Value::Null,
                },
            },
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// An image in the form the API takes. `name` is its file name, if it has
/// one.
pub fn upload_image(name: Option<String>, bytes: &[u8]) -> UploadImage {
    UploadImage {
        name,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

/// True for requests that may write. The route table owns this fact:
/// query and frontier are reads sent as POST.
pub fn is_write(method: &reqwest::Method, path: &str) -> bool {
    match Method::parse(method.as_str()) {
        Some(m) => routes::is_write(m, path),
        None => true,
    }
}

/// True for requests that carry usage. Usage goes only with writes, since
/// the server counts it against the ticket a write touches.
pub fn sends_usage(method: &reqwest::Method, path: &str) -> bool {
    is_write(method, path)
}

/// The values for the `{name}` segments of an endpoint's path, in order:
/// `()`, `&str`, or a tuple of two or three `&str`.
pub trait PathArgs {
    const COUNT: usize;
    fn values(&self) -> Vec<&str>;
}

impl PathArgs for () {
    const COUNT: usize = 0;
    fn values(&self) -> Vec<&str> {
        Vec::new()
    }
}

impl PathArgs for &str {
    const COUNT: usize = 1;
    fn values(&self) -> Vec<&str> {
        vec![self]
    }
}

impl PathArgs for (&str, &str) {
    const COUNT: usize = 2;
    fn values(&self) -> Vec<&str> {
        vec![self.0, self.1]
    }
}

impl PathArgs for (&str, &str, &str) {
    const COUNT: usize = 3;
    fn values(&self) -> Vec<&str> {
        vec![self.0, self.1, self.2]
    }
}

/// Fills the `{name}` segments of `template` with encoded `values`.
fn fill_path(template: &str, values: &[&str]) -> String {
    let mut values = values.iter();
    template
        .split('/')
        .map(|part| {
            if part.starts_with('{') {
                seg(values.next().expect("one value per path segment"))
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Turns a request into a query string, with a leading `?` when it has any
/// field. Null fields are left out.
fn query_string(req: &serde_json::Value) -> Result<String> {
    let serde_json::Value::Object(fields) = req else {
        return Ok(String::new());
    };
    let mut parts = Vec::new();
    for (k, v) in fields {
        let v = match v {
            serde_json::Value::Null => continue,
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(_) | serde_json::Value::Number(_) => v.to_string(),
            other => {
                return Err(ClientError::Other(format!(
                    "query field {k} cannot be sent: {other}"
                )));
            }
        };
        parts.push(format!("{}={}", seg(k), seg(&v)));
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    })
}

/// The code for an error response without an [`ErrorBody`], such as an
/// axum rejection of a bad JSON body or a 405 from the router. A 4xx is
/// the caller's fault; anything else is the server's.
fn fallback_code(status: u16) -> ErrorCode {
    match status {
        404 => ErrorCode::NotFound,
        400..=499 => ErrorCode::BadRequest,
        _ => ErrorCode::Internal,
    }
}

/// Characters kept as-is in one path segment. Everything else, `/` included,
/// is percent-encoded.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn seg(s: &str) -> String {
    utf8_percent_encode(s, SEGMENT).to_string()
}

/// How long one request may take before the client gives up. A server
/// that accepts the connection but never answers would otherwise hang the
/// caller forever.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The limit for routes that do long work on the server: import, sync,
/// GitHub sync, prune and backup.
pub const LONG_REQUEST_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Computes the caller's cumulative token usage, by model. It can be slow,
/// so the client calls it only for its first write. See [`sends_usage`].
pub type UsageFn = std::sync::Arc<dyn Fn() -> Option<TranscriptTotals> + Send + Sync>;

/// What a transcript has used so far.
pub struct TranscriptTotals {
    /// Usage of the main transcript and its subagent transcripts together.
    pub usage: std::collections::BTreeMap<String, TokenUsage>,
    /// Active working time, in seconds, of all those files on one timeline.
    pub active_seconds: u64,
    /// The same for each file on its own, which the server counts instead
    /// (LLM-921).
    pub files: Option<llmtodo_api_types::TranscriptFiles>,
    /// The caller's model, when its own transcript names another one than
    /// the context carries: a subagent's own file (LLM-921).
    pub model: Option<String>,
    /// Told what the server did with `files`, after a write that succeeds.
    pub ack: Option<UsageAck>,
}

/// What the server did with the transcript files a write carried. See
/// [`llmtodo_api_types::USAGE_HEADER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageAnswer {
    /// It recorded them.
    Recorded,
    /// It needs every file in the next report.
    SendAll,
    /// It recorded nothing, such as on a write that touched no ticket.
    Nothing,
}

impl UsageAnswer {
    pub fn from_header(v: Option<&str>) -> Self {
        match v {
            Some(llmtodo_api_types::USAGE_RECORDED) => UsageAnswer::Recorded,
            Some(llmtodo_api_types::USAGE_SEND_ALL) => UsageAnswer::SendAll,
            _ => UsageAnswer::Nothing,
        }
    }
}

/// Called with the server's answer to a write that carried usage.
pub type UsageAck = std::sync::Arc<dyn Fn(UsageAnswer) + Send + Sync>;

#[derive(Clone)]
pub struct Client {
    base: String,
    http: reqwest::Client,
    /// The encoded context, without usage. GET requests send it.
    context: String,
    raw_context: std::sync::Arc<ClientContext>,
    usage: Option<UsageFn>,
    /// The encoded context with usage, built on the first write, and who
    /// hears the server's answer to it.
    write_context: std::sync::Arc<std::sync::OnceLock<(String, Option<UsageAck>)>>,
    timeout: Duration,
    long_timeout: Duration,
    /// Refuse every write before it leaves this process.
    read_only: bool,
    /// Server version from the last response.
    pub server_version: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl Client {
    pub fn new(base: impl Into<String>, context: &ClientContext) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .expect("http client");
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            http,
            context: encode_context(context),
            raw_context: std::sync::Arc::new(context.clone()),
            usage: None,
            write_context: Default::default(),
            timeout: REQUEST_TIMEOUT,
            long_timeout: LONG_REQUEST_TIMEOUT,
            read_only: false,
            server_version: Default::default(),
        }
    }

    /// Refuses every write from now on, with a `Forbidden` error, before it
    /// reaches the server. Reads still work.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Sets the request limits: `timeout` for normal routes, `long` for
    /// import, sync, GitHub sync, prune and backup.
    pub fn with_timeouts(mut self, timeout: Duration, long: Duration) -> Self {
        self.timeout = timeout;
        self.long_timeout = long;
        self
    }

    /// Sends usage from `f` with every write. Reads never send usage, so
    /// they never pay for computing it.
    pub fn with_usage(mut self, f: UsageFn) -> Self {
        self.usage = Some(f);
        self.write_context = Default::default();
        self
    }

    /// The context header for one request, and who hears the server's
    /// answer to the usage it carries.
    fn context_for(&self, method: &reqwest::Method, path: &str) -> (&str, Option<&UsageAck>) {
        let Some(usage) = self.usage.as_ref().filter(|_| sends_usage(method, path)) else {
            return (&self.context, None);
        };
        let (context, ack) = self.write_context.get_or_init(|| {
            let mut c = (*self.raw_context).clone();
            let mut ack = None;
            if let Some(t) = usage() {
                c.usage = Some(t.usage).filter(|u| !u.is_empty());
                c.active_seconds = Some(t.active_seconds).filter(|s| *s > 0);
                c.transcript_files = t.files;
                if let Some(m) = t.model {
                    c.actor.model = Some(m);
                }
                ack = t.ack;
            }
            (encode_context(&c), ack)
        });
        (context, ack.as_ref())
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Sends one request. `body` is sent as JSON for every method but GET.
    pub async fn request<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let body = body
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| ClientError::Other(e.to_string()))?;
        let bytes = self.send_within(method, path, body, self.timeout).await?;
        typed(&bytes, method, path)
    }

    /// Sends one request and returns the JSON as it came.
    pub async fn raw(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.raw_within(method, path, body, self.timeout).await
    }

    async fn raw_within(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let bytes = self.send_within(method, path, body, timeout).await?;
        Ok(loose_json(&bytes))
    }

    /// Sends one request and returns the body of a success. A status of 400
    /// or more becomes [`ClientError::Api`], from the server's error body.
    async fn send_within(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let m = reqwest::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
            .map_err(|e| ClientError::Other(e.to_string()))?;
        if self.read_only && is_write(&m, path) {
            return Err(ClientError::Api {
                status: 403,
                detail: ErrorDetail {
                    code: ErrorCode::Forbidden,
                    message: "this tracker is read-only here, so nothing changed".into(),
                    details: serde_json::Value::Null,
                },
            });
        }
        let url = format!("{}{}", self.base, path);
        let (context, ack) = self.context_for(&m, path);
        let mut req = self
            .http
            .request(m.clone(), &url)
            .timeout(timeout)
            .header(CONTEXT_HEADER, context);
        if m != reqwest::Method::GET {
            req = req.json(&body.unwrap_or(serde_json::Value::Object(Default::default())));
        }
        let res = req
            .send()
            .await
            .map_err(|e| send_error(e, method, path, timeout))?;
        if let Some(v) = res
            .headers()
            .get(VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
        {
            *self.server_version.lock().unwrap() = Some(v.to_string());
        }
        let status = res.status().as_u16();
        // A write that failed changed nothing, so the next report starts
        // from the same place. A lost answer tells nobody, which is safe.
        if let Some(ack) = ack.filter(|_| status < 400) {
            ack(UsageAnswer::from_header(
                res.headers()
                    .get(llmtodo_api_types::USAGE_HEADER)
                    .and_then(|v| v.to_str().ok()),
            ));
        }
        let bytes = res
            .bytes()
            .await
            .map_err(|e| send_error(e, method, path, timeout))?
            .to_vec();
        if status >= 400 {
            let detail = serde_json::from_slice::<ErrorBody>(&bytes)
                .map(|b| b.error)
                .unwrap_or_else(|_| ErrorDetail {
                    code: fallback_code(status),
                    message: format!("HTTP {status}: {}", loose_json(&bytes)),
                    details: serde_json::Value::Null,
                });
            return Err(ClientError::Api { status, detail });
        }
        Ok(bytes)
    }

    /// Sends one request to endpoint `E`. `args` fills the `{name}` path
    /// segments in order. GET and DELETE send `req` as the query string,
    /// and other methods send it as the JSON body.
    pub async fn call<E: Endpoint, P: PathArgs>(
        &self,
        args: P,
        req: &E::Request,
    ) -> Result<E::Response> {
        const {
            assert!(
                P::COUNT == E::PARAMS,
                "the path arguments do not match the endpoint's path"
            )
        };
        self.call_within::<E, P>(args, req, E::LONG).await
    }

    /// [`Self::call`] with the limit for long work when `long` is set.
    async fn call_within<E: Endpoint, P: PathArgs>(
        &self,
        args: P,
        req: &E::Request,
        long: bool,
    ) -> Result<E::Response> {
        let req = serde_json::to_value(req).map_err(|e| ClientError::Other(e.to_string()))?;
        let mut path = fill_path(E::PATH, &args.values());
        let body = if E::METHOD.has_query() {
            path.push_str(&query_string(&req)?);
            None
        } else {
            Some(req).filter(|v| !v.is_null())
        };
        let timeout = if long {
            self.long_timeout
        } else {
            self.timeout
        };
        let method = E::METHOD.as_str();
        let bytes = self.send_within(method, &path, body, timeout).await?;
        typed(&bytes, method, &path)
    }

    // ------------------------------------------------------------ server

    pub async fn health(&self) -> Result<Health> {
        self.call::<ep::Health, _>((), &()).await
    }
    pub async fn stop_server(&self) -> Result<serde_json::Value> {
        self.call::<ep::StopServer, _>((), &()).await
    }
    pub async fn backup(&self) -> Result<BackupReport> {
        self.call::<ep::Backup, _>((), &()).await
    }
    pub async fn settings(&self) -> Result<Settings> {
        self.call::<ep::Settings, _>((), &()).await
    }
    pub async fn update_settings(&self, u: &UpdateSettings) -> Result<Settings> {
        self.call::<ep::UpdateSettings, _>((), u).await
    }
    pub async fn actors(&self) -> Result<ActorList> {
        self.call::<ep::Actors, _>((), &()).await
    }
    pub async fn me(&self) -> Result<Actor> {
        self.call::<ep::Me, _>((), &()).await
    }

    // ------------------------------------------------------------ teams

    pub async fn teams(&self) -> Result<Vec<Team>> {
        self.call::<ep::Teams, _>((), &()).await
    }
    pub async fn team(&self, r: &str) -> Result<Team> {
        self.call::<ep::Team, _>(r, &()).await
    }
    pub async fn create_team(&self, c: &CreateTeam) -> Result<Team> {
        self.call::<ep::CreateTeam, _>((), c).await
    }
    pub async fn update_team(&self, r: &str, u: &UpdateTeam) -> Result<Team> {
        self.call::<ep::UpdateTeam, _>(r, u).await
    }
    pub async fn create_status(&self, team: &str, c: &CreateStatus) -> Result<Status> {
        self.call::<ep::CreateStatus, _>(team, c).await
    }
    pub async fn update_status(&self, id: &str, u: &UpdateStatus) -> Result<Status> {
        self.call::<ep::UpdateStatus, _>(id, u).await
    }
    pub async fn delete_status(&self, id: &str) -> Result<serde_json::Value> {
        self.call::<ep::DeleteStatus, _>(id, &()).await
    }

    // ------------------------------------------------------------ labels

    pub async fn labels(&self) -> Result<Vec<Label>> {
        self.call::<ep::Labels, _>((), &()).await
    }
    pub async fn create_label(&self, c: &CreateLabel) -> Result<Label> {
        self.call::<ep::CreateLabel, _>((), c).await
    }
    pub async fn update_label(&self, r: &str, u: &UpdateLabel) -> Result<Label> {
        self.call::<ep::UpdateLabel, _>(r, u).await
    }
    pub async fn delete_label(&self, r: &str) -> Result<serde_json::Value> {
        self.call::<ep::DeleteLabel, _>(r, &()).await
    }

    // ------------------------------------------------------------ projects

    pub async fn projects(&self, trashed: bool) -> Result<Vec<Project>> {
        self.call::<ep::Projects, _>((), &ProjectQuery { trashed })
            .await
    }
    pub async fn project(&self, r: &str) -> Result<Project> {
        self.call::<ep::Project, _>(r, &()).await
    }
    pub async fn create_project(&self, c: &CreateProject) -> Result<Project> {
        self.call::<ep::CreateProject, _>((), c).await
    }
    /// Puts the listed projects first, in this order; the rest follow.
    pub async fn set_project_order(&self, projects: Vec<String>) -> Result<Vec<Project>> {
        self.call::<ep::SetProjectOrder, _>((), &ProjectOrder { projects })
            .await
    }
    pub async fn update_project(&self, r: &str, u: &UpdateProject) -> Result<Project> {
        self.call::<ep::UpdateProject, _>(r, u).await
    }
    pub async fn delete_project(&self, r: &str) -> Result<Project> {
        self.call::<ep::DeleteProject, _>(r, &()).await
    }
    pub async fn restore_project(&self, r: &str) -> Result<Project> {
        self.call::<ep::RestoreProject, _>(r, &()).await
    }
    pub async fn link_repo(&self, r: &str, repo: &str) -> Result<Project> {
        let link = RepoLink {
            repo: repo.to_string(),
        };
        self.call::<ep::LinkRepo, _>(r, &link).await
    }
    pub async fn unlink_repo(&self, r: &str, repo: &str) -> Result<Project> {
        let (owner, name) = repo.split_once('/').ok_or_else(|| {
            ClientError::Other(format!("repo must look like owner/name, got {repo:?}"))
        })?;
        self.call::<ep::UnlinkRepo, _>((r, owner, name), &()).await
    }
    pub async fn milestones(&self, project: &str) -> Result<Vec<Milestone>> {
        self.call::<ep::Milestones, _>(project, &()).await
    }
    pub async fn create_milestone(&self, project: &str, c: &CreateMilestone) -> Result<Milestone> {
        self.call::<ep::CreateMilestone, _>(project, c).await
    }
    pub async fn update_milestone(&self, id: &str, u: &UpdateMilestone) -> Result<Milestone> {
        self.call::<ep::UpdateMilestone, _>(id, u).await
    }
    pub async fn delete_milestone(&self, id: &str) -> Result<serde_json::Value> {
        self.call::<ep::DeleteMilestone, _>(id, &()).await
    }

    // ------------------------------------------------------------ documents

    /// Lists documents. `search` keeps only those that match the text,
    /// best match first.
    pub async fn documents(
        &self,
        project: Option<&str>,
        trashed: bool,
        search: Option<&str>,
    ) -> Result<Vec<Document>> {
        let q = DocumentQuery {
            trashed,
            project: project.map(str::to_string),
            search: search.map(str::to_string),
        };
        self.call::<ep::Documents, _>((), &q).await
    }
    pub async fn document(&self, r: &str) -> Result<Document> {
        self.call::<ep::Document, _>(r, &()).await
    }
    pub async fn create_document(&self, c: &CreateDocument) -> Result<Document> {
        self.call::<ep::CreateDocument, _>((), c).await
    }
    pub async fn update_document(&self, r: &str, u: &UpdateDocument) -> Result<Document> {
        self.call::<ep::UpdateDocument, _>(r, u).await
    }
    pub async fn delete_document(&self, r: &str) -> Result<Document> {
        self.call::<ep::DeleteDocument, _>(r, &()).await
    }
    pub async fn document_history(&self, r: &str, q: &HistoryQuery) -> Result<History> {
        self.call::<ep::DocumentHistory, _>(r, q).await
    }
    pub async fn restore_document(&self, r: &str, req: &RestoreRequest) -> Result<Document> {
        self.call::<ep::RestoreDocument, _>(r, req).await
    }

    // ------------------------------------------------------------ issues

    pub async fn query(&self, q: &IssueQuery) -> Result<Page<Issue>> {
        self.call::<ep::QueryIssues, _>((), q).await
    }

    /// The IDs of every issue the query matches, in one request. The server
    /// reads no cursor and no limit for it.
    pub async fn query_ids(&self, q: &IssueQuery) -> Result<Vec<IssueId>> {
        self.call::<ep::QueryIssueIds, _>((), q).await
    }

    /// Fetches every page, or stops at `q.limit` issues when it is set.
    /// Each page is as large as the server allows, so a full list needs few
    /// round trips.
    pub async fn query_all(&self, q: &IssueQuery) -> Result<Vec<Issue>> {
        let mut q = q.clone();
        let want = q.limit;
        let mut out = Vec::new();
        loop {
            let left = want.map_or(u32::MAX, |w| w.saturating_sub(out.len() as u32));
            q.limit = Some(left.clamp(1, MAX_ISSUE_PAGE));
            let page = self.query(&q).await?;
            out.extend(page.items);
            match page.next_cursor {
                Some(c) if want.is_none_or(|w| (out.len() as u32) < w) => q.cursor = Some(c),
                _ => break,
            }
        }
        Ok(out)
    }
    pub async fn frontier(&self, q: &FrontierQuery) -> Result<Vec<Issue>> {
        self.call::<ep::Frontier, _>((), q).await
    }
    pub async fn create_issue(&self, c: &CreateIssue) -> Result<IssueDetail> {
        // Images can take longer than a minute to reach a shared database.
        self.call_within::<ep::CreateIssue, _>((), c, !c.images.is_empty())
            .await
    }
    pub async fn issue(&self, r: &str) -> Result<IssueDetail> {
        self.call::<ep::Issue, _>(r, &()).await
    }
    pub async fn update_issue(&self, r: &str, u: &UpdateIssue) -> Result<IssueDetail> {
        self.call::<ep::UpdateIssue, _>(r, u).await
    }
    pub async fn delete_issue(&self, r: &str) -> Result<Issue> {
        self.call::<ep::DeleteIssue, _>(r, &()).await
    }
    pub async fn restore_issue(&self, r: &str, req: &RestoreRequest) -> Result<IssueDetail> {
        self.call::<ep::RestoreIssue, _>(r, req).await
    }
    pub async fn issue_history(&self, r: &str, q: &HistoryQuery) -> Result<History> {
        self.call::<ep::IssueHistory, _>(r, q).await
    }
    pub async fn claim(&self, r: &str, req: &ClaimRequest) -> Result<ClaimResponse> {
        self.call::<ep::Claim, _>(r, req).await
    }
    /// Every owner question the query matches, across all pages.
    pub async fn questions(&self, q: &QuestionQuery) -> Result<Vec<QuestionEntry>> {
        let mut q = q.clone();
        q.cursor = None;
        let mut out = Vec::new();
        loop {
            let page = self.call::<ep::Questions, _>((), &q).await?;
            out.extend(page.items);
            match page.next_cursor {
                Some(c) => q.cursor = Some(c),
                None => return Ok(out),
            }
        }
    }

    /// Reopens an answered owner question. The server refuses with a
    /// conflict when someone acted on the answer or the question changed.
    pub async fn undo_answer(&self, r: &str, id: &str) -> Result<IssueDetail> {
        self.call::<ep::UndoAnswer, _>((r, id), &()).await
    }
    /// The review section and every review answer of an issue.
    pub async fn review(&self, r: &str) -> Result<ReviewState> {
        self.call::<ep::Review, _>(r, &()).await
    }
    /// Approves an issue in User review, or asks for changes.
    pub async fn submit_review(&self, r: &str, req: &SubmitReview) -> Result<IssueDetail> {
        self.call::<ep::SubmitReview, _>(r, req).await
    }
    /// Answers the reviews of several issues in one write. Each answer is
    /// taken or refused on its own.
    pub async fn submit_reviews(&self, req: &SubmitReviews) -> Result<Vec<ReviewOutcome>> {
        self.call::<ep::SubmitReviews, _>((), req).await
    }
    pub async fn analyze(&self, r: &str, req: &AnalyzeRequest) -> Result<AnalyzeResponse> {
        self.call::<ep::Analyze, _>(r, req).await
    }

    pub async fn release(&self, r: &str, req: &ReleaseRequest) -> Result<Issue> {
        self.call::<ep::Release, _>(r, req).await
    }
    pub async fn deps(&self, r: &str, open: bool) -> Result<DepNode> {
        self.call::<ep::Deps, _>(r, &DepsQuery { open }).await
    }
    pub async fn add_comment(&self, r: &str, c: &CreateComment) -> Result<Comment> {
        self.call::<ep::AddComment, _>(r, c).await
    }
    pub async fn update_comment(&self, id: &str, u: &UpdateComment) -> Result<Comment> {
        self.call::<ep::UpdateComment, _>(id, u).await
    }
    pub async fn delete_comment(&self, id: &str) -> Result<serde_json::Value> {
        self.call::<ep::DeleteComment, _>(id, &()).await
    }
    /// The order of an issue's sub-issues.
    pub async fn order(&self, r: &str) -> Result<OrderView> {
        self.call::<ep::Order, _>(r, &()).await
    }
    /// Writes the whole order of an issue's sub-issues. No steps clears it.
    pub async fn set_order(&self, r: &str, req: &SetOrder) -> Result<OrderView> {
        self.call::<ep::SetOrder, _>(r, req).await
    }
    pub async fn add_relation(&self, r: &str, c: &CreateRelation) -> Result<IssueDetail> {
        self.call::<ep::AddRelation, _>(r, c).await
    }
    pub async fn remove_relation(&self, r: &str, c: &RemoveRelation) -> Result<IssueDetail> {
        self.call::<ep::RemoveRelation, _>(r, c).await
    }
    pub async fn attach(&self, r: &str, c: &CreateAttachment) -> Result<Attachment> {
        self.call::<ep::Attach, _>(r, c).await
    }
    /// Stores an image on the server and attaches it to an issue.
    pub async fn attach_image(&self, r: &str, image: &UploadImage) -> Result<Attachment> {
        self.call::<ep::AttachImage, _>(r, image).await
    }
    pub async fn detach(&self, id: &str) -> Result<serde_json::Value> {
        self.call::<ep::Detach, _>(id, &()).await
    }

    // ------------------------------------------------------------ sessions

    pub async fn session(&self, id: &str) -> Result<SessionView> {
        self.call::<ep::Session, _>(id, &()).await
    }
    pub async fn add_session_note(&self, id: &str, c: &CreateSessionNote) -> Result<SessionNote> {
        self.call::<ep::AddSessionNote, _>(id, c).await
    }

    // ------------------------------------------------------------ activity

    pub async fn usage(&self, q: &UsageQuery) -> Result<UsageReport> {
        self.call::<ep::Usage, _>((), q).await
    }

    pub async fn activity(&self, q: &ActivityQuery) -> Result<ActivityPage> {
        self.call::<ep::Activity, _>((), q).await
    }

    /// The WebSocket URL for live events.
    pub fn ws_url(&self) -> String {
        let base = self.base.replacen("http://", "ws://", 1);
        format!("{base}{}", fill_path(ep::Ws::PATH, &[]))
    }

    pub fn context_header(&self) -> (&'static str, &str) {
        (CONTEXT_HEADER, &self.context)
    }

    // ------------------------------------------------------------ views

    pub async fn views(&self) -> Result<Vec<SavedView>> {
        self.call::<ep::Views, _>((), &()).await
    }
    pub async fn create_view(&self, c: &CreateView) -> Result<SavedView> {
        self.call::<ep::CreateView, _>((), c).await
    }
    pub async fn update_view(&self, r: &str, u: &UpdateView) -> Result<SavedView> {
        self.call::<ep::UpdateView, _>(r, u).await
    }
    pub async fn delete_view(&self, r: &str) -> Result<serde_json::Value> {
        self.call::<ep::DeleteView, _>(r, &()).await
    }

    // ------------------------------------------------------------ outbox

    /// Changes made offline on a shared database (LLM-471).
    pub async fn outbox(&self) -> Result<Outbox> {
        self.call::<ep::Outbox, _>((), &()).await
    }
    pub async fn drop_outbox(&self, id: i64) -> Result<Outbox> {
        self.call::<ep::DropOutbox, _>(id.to_string().as_str(), &())
            .await
    }

    // ------------------------------------------------------------ sync

    pub async fn sync_status(&self) -> Result<SyncStatus> {
        self.call::<ep::SyncStatus, _>((), &()).await
    }
    pub async fn sync_push(&self, r: &SyncPushRequest) -> Result<SyncReport> {
        self.call::<ep::SyncPush, _>((), r).await
    }
    pub async fn sync_pull(&self, r: &SyncPullRequest) -> Result<SyncReport> {
        self.call::<ep::SyncPull, _>((), r).await
    }

    // ------------------------------------------------------------ github

    pub async fn github_status(&self) -> Result<GithubReport> {
        self.call::<ep::GithubStatus, _>((), &()).await
    }
    pub async fn github_sync(&self) -> Result<GithubReport> {
        self.call::<ep::GithubSync, _>((), &()).await
    }

    // ------------------------------------------------------------ import

    pub async fn import_linear(&self, r: &LinearImportRequest) -> Result<ImportReport> {
        self.call::<ep::ImportLinear, _>((), r).await
    }

    /// Downloads a stored file, such as an image attached to an issue. The
    /// answer is bytes, not JSON, so it skips [`Client::call`].
    pub async fn file(&self, hash: &str) -> Result<Vec<u8>> {
        let path = fill_path(ep::File::PATH, &[hash]);
        let url = format!("{}{path}", self.base);
        let res = self
            .http
            .get(&url)
            .timeout(self.timeout)
            .header(CONTEXT_HEADER, &self.context)
            .send()
            .await
            .map_err(|e| send_error(e, "GET", ep::File::PATH, self.timeout))?;
        let status = res.status().as_u16();
        let bytes = res
            .bytes()
            .await
            .map_err(|e| send_error(e, "GET", ep::File::PATH, self.timeout))?;
        if status >= 400 {
            let detail = serde_json::from_slice::<ErrorBody>(&bytes)
                .map(|b| b.error)
                .unwrap_or(ErrorDetail {
                    code: ErrorCode::Internal,
                    message: format!("HTTP {status}"),
                    details: serde_json::Value::Null,
                });
            return Err(ClientError::Api { status, detail });
        }
        Ok(bytes.to_vec())
    }

    // ------------------------------------------------------------ admin

    pub async fn prune(&self, req: &PruneRequest) -> Result<PruneReport> {
        self.call::<ep::Prune, _>((), req).await
    }
}

/// Maps a reqwest error from sending a request or reading its answer. A
/// connect failure, a timeout, or a connection that closes before the whole
/// answer arrives means the server cannot be reached, which is exit 7. A
/// reused keep-alive connection that the server or the network dropped
/// fails as a request error, and a cut body as a body or decode error, so
/// those count too. Only a request this client could not build is another
/// kind of failure.
fn send_error(e: reqwest::Error, method: &str, path: &str, timeout: Duration) -> ClientError {
    if e.is_timeout() {
        ClientError::Unreachable(format!(
            "the server did not answer {method} {path} within {} seconds",
            timeout.as_secs_f32()
        ))
    } else if e.is_builder() || e.is_redirect() {
        ClientError::Other(e.to_string())
    } else {
        ClientError::Unreachable(e.to_string())
    }
}

pub fn encode_context(c: &ClientContext) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(c).unwrap_or_default())
}

/// Reads `server.json` from a data folder.
pub fn read_server_info(data_dir: &Path) -> Option<ServerInfo> {
    let raw = std::fs::read(data_dir.join("server.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// How to find, and if needed start, the server.
pub struct Connect {
    pub data_dir: PathBuf,
    pub context: ClientContext,
    /// Binary to run as `<bin> server run` when no server answers. None means
    /// fail instead.
    pub spawn: Option<PathBuf>,
    /// Restart a running server that is older than this client.
    pub upgrade_old_server: bool,
}

/// Compares dotted versions such as `0.1.10` and `0.1.9`.
pub fn version_older(a: &str, b: &str) -> bool {
    let parse = |v: &str| {
        v.split(['.', '-'])
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parse(a) < parse(b)
}

impl Connect {
    pub async fn connect(self) -> Result<Client> {
        // `find_server` already asked for the health, so reuse it.
        if let Some((c, h)) = find_server(&self.data_dir, &self.context).await {
            if self.upgrade_old_server && self.spawn.is_some() && version_older(&h.version, VERSION)
            {
                let _ = c.stop_server().await;
                wait_gone(&self.data_dir).await;
            } else {
                return Ok(c);
            }
        }
        let Some(bin) = &self.spawn else {
            return Err(ClientError::Unreachable(format!(
                "no server for {}; start one with `llmtodo server run`",
                self.data_dir.display()
            )));
        };
        let log = self.data_dir.join("server-stderr.log");
        let log_start = std::fs::metadata(&log).map_or(0, |m| m.len());
        let mut spawned = spawn_server(bin, &self.data_dir)?;
        // The log's length when the current server was started.
        let mut spawned_at = log_start;
        // 5 seconds for any server to answer, as before LLM-842.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // Set when the started server stopped because another process holds
        // the data folder: another server, which should answer soon, or a
        // `db migrate` or a server that is stopping. It holds the log's
        // offset after that server's own lost-lock line.
        let mut lost_lock_at: Option<u64> = None;
        let mut respawns = 0;
        let mut tick = 0u32;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tick += 1;
            if let Some((c, _)) = find_server(&self.data_dir, &self.context).await {
                return Ok(c);
            }
            // A server that cannot reach its shared database exits at
            // once, and says why on its last line (LLM-470).
            if let Some(e) = database_failure(&log, spawned_at, spawned.pid) {
                return Err(e);
            }
            if let Some(at) = lost_lock_at {
                // The server that holds the lock may fail to start too.
                // Its error is the one to show (LLM-842). Only a failure
                // after this client's server lost the lock counts: an
                // older one came from a server that never held it then.
                let other = logged_error(&log, at, |d| {
                    d.code != ErrorCode::Conflict && d.details["start"] == true
                });
                if let Some((_, detail)) = other {
                    return Err(start_failure(detail));
                }
                // The holder may go away without a server, such as a
                // stopping server or `db migrate`. Each second, start a
                // server again: it takes the free lock and serves, or
                // loses it again and exits. It never stops another server.
                if tick.is_multiple_of(20) && respawns < 2 {
                    respawns += 1;
                    lost_lock_at = None;
                    spawned_at = std::fs::metadata(&log).map_or(0, |m| m.len());
                    // A failed restart keeps the wait, as main had none.
                    if let Ok(again) = spawn_server(bin, &self.data_dir) {
                        spawned = again;
                    }
                }
                continue;
            }
            // A server that cannot start exits at once, and prints its error
            // as the last line of its log (LLM-842). No status means it
            // still runs, or the reaper could not wait on it: either way,
            // keep waiting for an answer.
            if spawned.exited.try_recv().is_err() {
                continue;
            }
            match stopped_at_start(&log, spawned_at, spawned.pid) {
                Stopped::LostLock { after } => lost_lock_at = Some(after),
                Stopped::Failed(e) => return Err(e),
                // Wait as before, for a server that another client starts.
                Stopped::Unknown => {}
            }
        }
        Err(ClientError::Unreachable(if lost_lock_at.is_some() {
            format!(
                "the server could not take the data folder, which another process held, such as a server that does not answer, a stopping server or `llmtodo db migrate`, and no server answered within 5 seconds; see {}",
                log.display()
            )
        } else {
            format!(
                "started the server, but it did not answer within 5 seconds; see {}",
                log.display()
            )
        }))
    }
}

/// Why a started server exited before it answered.
#[derive(Debug)]
enum Stopped {
    /// It could not start: the caller fails with this error.
    Failed(ClientError),
    /// Another process holds the data folder. A server may still answer,
    /// so the caller keeps waiting. `after` is the log's offset after the
    /// server's own lost-lock line.
    LostLock { after: u64 },
    /// It logged no error of its own, as when something stopped it on
    /// purpose, such as `db migrate` or a newer client, or it crashed. The
    /// caller waits for a server, as before LLM-842.
    Unknown,
}

/// Reads why the started server `pid` exited before it answered, from the
/// last error it logged after byte `from` with its pid (LLM-842). Lines
/// of other processes, and lines with no pid, never count: they could
/// name another server's cause.
fn stopped_at_start(log: &Path, from: u64, pid: u32) -> Stopped {
    let mine = logged_error(log, from, |d| {
        d.details["pid"].as_u64() == Some(u64::from(pid))
    });
    match mine {
        Some((after, detail)) if detail.code == ErrorCode::Conflict => Stopped::LostLock { after },
        Some((_, detail)) => Stopped::Failed(start_failure(detail)),
        None => Stopped::Unknown,
    }
}

/// The error for a server that logged `detail` and stopped. A lost
/// database keeps its code and host.
fn start_failure(detail: ErrorDetail) -> ClientError {
    if detail.code == ErrorCode::DatabaseUnreachable {
        return ClientError::Api {
            status: ErrorCode::DatabaseUnreachable.http_status(),
            detail,
        };
    }
    let message = detail.message;
    if message.starts_with("the server could not start") {
        ClientError::Unreachable(message)
    } else {
        ClientError::Unreachable(format!("the server stopped at start: {message}"))
    }
}

/// The last error that `accept` takes and that the server `pid` logged
/// after byte `from`, with the offset after its line. `server run` puts
/// its pid in `details.pid`, because every server for a data folder logs
/// to the same file. When no line has the pid, a line with no pid counts,
/// as from an older `llmtodo`: a lost database was found that way before.
fn own_error(
    log: &Path,
    from: u64,
    pid: u32,
    accept: impl Fn(&ErrorDetail) -> bool,
) -> Option<(u64, ErrorDetail)> {
    let pid_of = |d: &ErrorDetail| d.details["pid"].as_u64();
    logged_error(log, from, |d| {
        pid_of(d) == Some(u64::from(pid)) && accept(d)
    })
    .or_else(|| logged_error(log, from, |d| pid_of(d).is_none() && accept(d)))
}

/// The last error printed to the log after byte `from` that `accept`
/// takes, with the offset after its line, if any. Servers print errors as
/// JSON bodies, because their stdout is not a terminal.
fn logged_error(
    log: &Path,
    from: u64,
    accept: impl Fn(&ErrorDetail) -> bool,
) -> Option<(u64, ErrorDetail)> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(std::io::SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let mut found = None;
    let mut start = 0;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        start += line.len();
        if let Ok(body) = serde_json::from_slice::<ErrorBody>(line.trim_ascii())
            && accept(&body.error)
        {
            found = Some((from + start as u64, body.error));
        }
    }
    found
}

/// The lost-database error that the server `pid` printed to its log after
/// byte `from`, if any.
fn database_failure(log: &Path, from: u64, pid: u32) -> Option<ClientError> {
    own_error(log, from, pid, |d| d.code == ErrorCode::DatabaseUnreachable)
        .map(|(_, d)| start_failure(d))
}

/// Returns a client for the server named in `server.json`, and its health,
/// but only when that server is the one that wrote the file. A crashed server
/// leaves `server.json` behind, and another llmtodo server for another data
/// folder can take its port later.
///
/// When `server.json` is lost, damaged or names no live server, the record
/// that the running server keeps in `server.lock` counts too, so a server
/// never runs without a way to reach or stop it (LLM-841). A server found
/// that way writes `server.json` again.
pub async fn find_server(data_dir: &Path, context: &ClientContext) -> Option<(Client, Health)> {
    let json = read_server_info(data_dir);
    if let Some(info) = &json
        && let Some(found) = check_server(info, data_dir, context).await
    {
        return Some(found);
    }
    let locked = read_lock_info(data_dir)?;
    if json
        .as_ref()
        .is_some_and(|j| j.pid == locked.pid && j.port == locked.port)
    {
        return None;
    }
    // A short wait: a server that stopped answering but still holds its
    // port must not make every lookup wait the full request timeout.
    let found = tokio::time::timeout(LOCK_RECORD_WAIT, check_server(&locked, data_dir, context))
        .await
        .ok()??;
    restore_server_json(data_dir, &locked);
    Some(found)
}

/// How long `find_server` waits for the health answer of a server named
/// only in `server.lock`.
const LOCK_RECORD_WAIT: Duration = Duration::from_secs(1);

/// A client for the server that `info` names, and its health, when that
/// server answers for `data_dir` with the same pid.
async fn check_server(
    info: &ServerInfo,
    data_dir: &Path,
    context: &ClientContext,
) -> Option<(Client, Health)> {
    let c = Client::new(format!("http://127.0.0.1:{}", info.port), context);
    let h = c.health().await.ok()?;
    (h.pid == info.pid && same_dir(Path::new(&h.data_dir), data_dir)).then_some((c, h))
}

/// Reads the record that a running server keeps in `server.lock`. An
/// older server leaves the file empty.
pub fn read_lock_info(data_dir: &Path) -> Option<ServerInfo> {
    let raw = std::fs::read(data_dir.join("server.lock")).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Writes `server.json` again for a server found through `server.lock`,
/// whole or not at all, so other readers find it the usual way. A failure
/// changes nothing: `server.lock` still finds the server.
fn restore_server_json(data_dir: &Path, info: &ServerInfo) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Ok(bytes) = serde_json::to_vec_pretty(info) else {
        return;
    };
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = data_dir.join(format!("server.json.{}-{n}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    // Only while the lock still names this server: the server may have
    // stopped since the lookup, which empties the record. A server that
    // stops and another that starts between this check and the rename
    // leave a stale `server.json`, which lookups check and skip.
    let still = read_lock_info(data_dir).is_some_and(|l| l.pid == info.pid && l.port == info.port);
    if !still || std::fs::rename(&tmp, data_dir.join("server.json")).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Compares two folders after resolving symlinks and relative parts. Falls
/// back to the raw paths when a folder cannot be resolved.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

async fn wait_gone(data_dir: &Path) {
    for _ in 0..60 {
        if read_server_info(data_dir).is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// True when `dir` is `~/Library/Application Support/llmtodo`, the folder the
/// owner's own server uses.
fn is_default_data_dir(dir: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    same_dir(dir, &data_dir::standard_data_dir_in(Path::new(&home)))
}

/// A server process that this client started.
struct Spawned {
    pid: u32,
    /// Gets the exit status once the process ends.
    exited: std::sync::mpsc::Receiver<std::process::ExitStatus>,
}

/// Starts `<bin> server run` for `data_dir`. A detached thread waits on
/// it, so a server that exits does not stay a zombie until the caller
/// quits, and the caller learns that it exited.
fn spawn_server(bin: &Path, data_dir: &Path) -> Result<Spawned> {
    std::fs::create_dir_all(data_dir).map_err(|e| ClientError::Other(e.to_string()))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("server-stderr.log"))
        .map_err(|e| ClientError::Other(e.to_string()))?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["server", "run"]);
    // Only the default folder's server uses the default port. Any other
    // folder takes a free port, since clients read it from `server.json`.
    if std::env::var_os("LLMTODO_PORT").is_none() && !is_default_data_dir(data_dir) {
        cmd.args(["--port", "0"]);
    }
    cmd.env("LLMTODO_DATA_DIR", data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so Ctrl-C in the caller's terminal does not
        // stop the server.
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ClientError::Unreachable(format!("could not start {}: {e}", bin.display())))?;
    let pid = child.id();
    let (tx, exited) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("llmtodo-server-reaper".into())
        .spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = tx.send(status);
            }
        });
    Ok(Spawned { pid, exited })
}

/// A response body read straight into `T`, in one pass. An empty body
/// reads as JSON `null`.
fn typed<T: DeserializeOwned>(bytes: &[u8], method: &str, path: &str) -> Result<T> {
    let bytes = if bytes.is_empty() { b"null" } else { bytes };
    serde_json::from_slice(bytes)
        .map_err(|e| ClientError::Other(format!("unexpected response from {method} {path}: {e}")))
}

/// A response body as JSON. An empty body is `null`, and text that is not
/// JSON is a string.
fn loose_json(bytes: &[u8]) -> serde_json::Value {
    if bytes.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LLM-177: a response reads straight into its type. Empty and non-JSON
    /// bodies keep their old meaning.
    #[test]
    fn response_bodies_read_in_one_pass() {
        let n: Option<u32> = typed(b"", "GET", "/x").unwrap();
        assert_eq!(n, None);
        let v: Vec<u32> = typed(b"[1,2]", "GET", "/x").unwrap();
        assert_eq!(v, [1, 2]);
        let err = typed::<u32>(b"oops", "GET", "/x").unwrap_err();
        assert!(err.to_string().contains("unexpected response from GET /x"));
        assert_eq!(loose_json(b""), serde_json::Value::Null);
        assert_eq!(loose_json(b"oops"), serde_json::json!("oops"));
        assert_eq!(loose_json(br#"{"a":1}"#), serde_json::json!({"a": 1}));
    }

    /// LLM-177: a started server that exits is reaped, not left a zombie.
    #[cfg(unix)]
    #[test]
    fn a_started_server_that_exits_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        // `true server run` exits at once, like a server that fails to start.
        let spawned = spawn_server(Path::new("/usr/bin/true"), dir.path()).unwrap();
        let pid = spawned.pid;
        // The caller learns that it exited (LLM-842).
        let status = spawned
            .exited
            .recv_timeout(Duration::from_secs(5))
            .expect("no exit status");
        assert!(status.success());
        let state = || {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            state().is_empty()
        });
        assert!(gone, "the process is still listed: {}", state());
    }

    #[test]
    fn segments_encode_slashes() {
        assert_eq!(seg("notebook/game-rules"), "notebook%2Fgame-rules");
        assert_eq!(seg("ABC-12"), "ABC-12");
    }

    #[test]
    fn paths_and_queries() {
        assert_eq!(
            fill_path(ep::UnlinkRepo::PATH, &["a b", "o", "n/x"]),
            "/v1/projects/a%20b/repos/o/n%2Fx"
        );
        let q = serde_json::to_value(DocumentQuery {
            trashed: false,
            project: Some("p 1".into()),
            search: None,
        })
        .unwrap();
        // The field order depends on serde_json's `preserve_order` feature.
        let qs = query_string(&q).unwrap();
        let mut parts: Vec<&str> = qs.trim_start_matches('?').split('&').collect();
        parts.sort();
        assert_eq!(parts, ["project=p%201", "trashed=false"]);
        assert_eq!(query_string(&serde_json::Value::Null).unwrap(), "");
    }

    #[test]
    fn versions() {
        assert!(version_older("0.1.9", "0.1.10"));
        assert!(!version_older("0.2.0", "0.1.10"));
        assert!(!version_older("0.1.0", "0.1.0"));
    }

    #[test]
    fn reads_send_no_usage() {
        use reqwest::Method;
        assert!(!sends_usage(&Method::GET, "/v1/issues/LLM-1"));
        assert!(!sends_usage(&Method::POST, "/v1/issues/query"));
        assert!(!sends_usage(&Method::POST, "/v1/issues/frontier"));
        assert!(sends_usage(&Method::POST, "/v1/issues"));
        assert!(sends_usage(&Method::PATCH, "/v1/issues/LLM-1"));
    }

    /// A server that reads the request and closes the connection without
    /// an answer. A reused keep-alive connection fails this way when the
    /// server or the network drops it.
    #[tokio::test]
    async fn a_connection_cut_before_the_answer_is_unreachable() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
            }
        });
        let client = Client::new(
            format!("http://127.0.0.1:{port}"),
            &ClientContext::default(),
        );
        let err = client.health().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Unreachable, "{err}");
    }

    /// The server sends its headers, then closes before the body is done.
    #[tokio::test]
    async fn a_body_cut_short_is_unreachable() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"ok\":";
                let _ = socket.write_all(head.as_bytes()).await;
            }
        });
        let client = Client::new(
            format!("http://127.0.0.1:{port}"),
            &ClientContext::default(),
        );
        let err = client.health().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::Unreachable, "{err}");
    }

    /// An error line as `server run` logs it: a JSON body with the pid.
    fn line(code: &str, message: &str, pid: u32) -> String {
        serde_json::json!({ "error": { "code": code, "message": message, "details": { "pid": pid } } })
            .to_string()
    }

    /// LLM-842: the last JSON error line after the start offset counts, and
    /// only the lines that `accept` takes.
    #[test]
    fn the_last_error_in_the_log_counts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server-stderr.log");
        std::fs::write(&log, line("internal", "old", 7) + "\n").unwrap();
        let start = std::fs::metadata(&log).unwrap().len();
        assert!(logged_error(&log, start, |_| true).is_none());
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write as _;
        writeln!(f, "{}", line("internal", "mine", 7)).unwrap();
        writeln!(f, "{}", line("conflict", "theirs", 8)).unwrap();
        writeln!(f, "2026-12-05 INFO not JSON").unwrap();
        let (end, last) = logged_error(&log, start, |_| true).unwrap();
        assert_eq!(last.message, "theirs");
        // The offset is the end of that line.
        let text = std::fs::read_to_string(&log).unwrap();
        let upto = &text[..end as usize];
        assert!(upto.ends_with('\n'), "{text}");
        assert!(upto.lines().last().unwrap().contains("theirs"), "{text}");
        let (_, mine) = own_error(&log, start, 7, |_| true).unwrap();
        assert_eq!(
            (mine.code, mine.message.as_str()),
            (ErrorCode::Internal, "mine")
        );
        assert!(database_failure(&log, start, 7).is_none());
        // A line with no pid, from an older `llmtodo`, counts only when no
        // line has the pid.
        writeln!(
            f,
            "{}",
            serde_json::json!({ "error": { "code": "internal", "message": "no pid" } })
        )
        .unwrap();
        assert_eq!(
            own_error(&log, start, 7, |_| true).unwrap().1.message,
            "mine"
        );
        assert_eq!(
            own_error(&log, start, 9, |_| true).unwrap().1.message,
            "no pid"
        );
    }

    /// LLM-842: what a started server that exited at once logged decides
    /// the error, or whether to keep waiting. Lines of other servers on the
    /// same log do not count.
    #[test]
    fn a_server_that_stopped_at_start_gives_its_own_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server-stderr.log");
        let with = |lines: &[String]| {
            std::fs::write(&log, lines.join("\n") + "\n").unwrap();
            stopped_at_start(&log, 0, 7)
        };
        let failed = |s: Stopped| match s {
            Stopped::Failed(e) => e,
            other => panic!("not failed: {other:?}"),
        };
        let e = failed(with(&[
            line("internal", "file is not a database", 7),
            line("conflict", "another llmtodo server already runs", 8),
        ]));
        assert_eq!(e.code(), ErrorCode::Unreachable);
        assert!(
            e.to_string()
                .contains("stopped at start: file is not a database"),
            "{e}"
        );
        // A lost database keeps its code and host.
        let lost = ClientError::database_unreachable(Some("db.example.com/llmtodo"), "refused");
        let mut body = serde_json::to_value(lost.to_body()).unwrap();
        body["error"]["details"]["pid"] = 7.into();
        let e = failed(with(&[body.to_string()]));
        assert_eq!(
            e.lost_database(),
            Some(Some("db.example.com/llmtodo".into()))
        );
        // Another process holds the folder: keep waiting, and read the
        // holder's errors from after this server's own line.
        let lines = [
            line("internal", "theirs", 8),
            line("conflict", "another llmtodo server already runs", 7),
        ];
        let Stopped::LostLock { after } = with(&lines) else {
            panic!("not a lost lock");
        };
        let len = std::fs::metadata(&log).unwrap().len();
        assert_eq!(after, len);
        // No line of its own, or a line with no pid from an older
        // `llmtodo`: no cause is known, so the wait goes on, as before.
        let old = serde_json::json!({ "error": { "code": "internal",
            "message": "another llmtodo server already runs on /x" } });
        assert!(matches!(with(&[old.to_string()]), Stopped::Unknown));
        assert!(matches!(
            with(&[
                "2026-12-05 INFO no JSON".into(),
                line("internal", "theirs", 8)
            ]),
            Stopped::Unknown
        ));
    }

    #[test]
    fn a_server_that_lost_its_database_says_so_in_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server-stderr.log");
        std::fs::write(&log, line("database_unreachable", "old", 7) + "\n").unwrap();
        let start = std::fs::metadata(&log).unwrap().len();
        assert!(
            database_failure(&log, start, 7).is_none(),
            "an old line does not count"
        );
        let body = ClientError::database_unreachable(Some("db.example.com/llmtodo"), "refused");
        let mut body = serde_json::to_value(body.to_body()).unwrap();
        body["error"]["details"]["pid"] = 7.into();
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write as _;
        writeln!(f, "2026-11-23 INFO starting").unwrap();
        writeln!(f, "{body}").unwrap();
        // A later line of another server does not hide it.
        writeln!(f, "{}", line("conflict", "another server", 8)).unwrap();
        assert!(database_failure(&log, start, 8).is_none(), "not its line");
        let e = database_failure(&log, start, 7).expect("the new line counts");
        assert_eq!(e.exit_code(), 7);
        assert_eq!(
            e.lost_database(),
            Some(Some("db.example.com/llmtodo".into()))
        );
        assert!(
            e.to_string()
                .contains("Shared database unreachable at db.example.com")
        );
    }

    #[test]
    fn error_codes_match_exit_codes() {
        let e = ClientError::Unreachable("refused".into());
        assert_eq!(e.code(), ErrorCode::Unreachable);
        assert_eq!(e.to_body().error.code.exit_code(), e.exit_code());
        assert_eq!(fallback_code(405), ErrorCode::BadRequest);
        assert_eq!(fallback_code(422), ErrorCode::BadRequest);
        assert_eq!(fallback_code(404), ErrorCode::NotFound);
        assert_eq!(fallback_code(502), ErrorCode::Internal);
    }
}
