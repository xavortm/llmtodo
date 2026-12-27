//! The bridge between GPUI and the API server.
//!
//! `llmtodo_client` is async on tokio, and reqwest needs a tokio reactor.
//! GPUI runs its own executor, so this module runs one tokio runtime on a
//! background thread. The app sends [`Request`]s over a tokio channel, and
//! the thread sends [`Event`]s back over a `futures` channel, which a GPUI
//! task awaits on the main thread. SPIKE.md records why.
//!
//! The thread finds the server like the CLI does, keeps one WebSocket on
//! `/v1/ws`, and turns activity events into fresh issue copies. After a
//! reconnect it catches up from `/v1/activity?after_seq=<last>`, or loads
//! everything again when the server says the gap is too old.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::channel::mpsc as fmpsc;
use llmtodo_client::types::{
    ActivityEvent, ActivityQuery, ClientContext, ErrorCode, HistoryQuery, Issue, IssueDetail,
    IssueFilter, IssueGit, IssueOrder, IssueQuery, Label, Project, QuestionEntry, QuestionQuery,
    ReleaseRequest, RestoreRequest, StatusType, Team, UpdateIssue,
};
use llmtodo_client::types::{ActivityField, DocumentId, EntityType, IssueId};
use llmtodo_client::types::{
    BodyChange, CreateIssue, CreateRelation, CreateView, Document, History, Relation,
    RemoveRelation, SavedView, UpdateDocument, WorkSession,
};
use llmtodo_client::{Client, ClientError, Connect, live};
use tokio::sync::mpsc as tmpsc;

/// The teams with their statuses, the labels, projects, saved views and
/// documents.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CatalogData {
    pub teams: Vec<Team>,
    pub labels: Vec<Label>,
    pub projects: Vec<Project>,
    pub views: Vec<SavedView>,
    /// Project documents, without their bodies.
    pub documents: Vec<Document>,
    /// How many of the app's project writes the server had answered, or
    /// the thread had refused, when this read began. A read from before
    /// the app's latest one may lack it, so the app skips it. Each project
    /// write asks for a fresh read after it.
    #[serde(skip)]
    pub project_writes: u64,
}

impl CatalogData {
    /// The catalog as the app maps issues to it.
    pub fn catalog(&self) -> crate::model::data::Catalog {
        crate::model::data::Catalog::from_api(
            &self.teams,
            &self.labels,
            &self.projects,
            &self.views,
            &self.documents,
        )
    }
}

/// Everything the list needs, loaded in one go, as the server sent it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub catalog: CatalogData,
    /// Live issues, then the Trash, without their descriptions. The app
    /// fetches the text when a task opens.
    pub issues: Vec<Issue>,
    /// The open owner questions on open issues, for the inbox.
    pub questions: Vec<QuestionEntry>,
}

/// A snapshot with its issues already mapped to the app's catalog. The
/// API thread does the mapping, so a large tracker does not hold up the
/// main thread.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The catalog as the server sent it.
    pub data: CatalogData,
    pub catalog: crate::model::data::Catalog,
    pub issues: Vec<crate::model::data::Issue>,
    pub questions: Vec<QuestionEntry>,
    /// LLM-347: the issues are only the open ones. The closed and trashed
    /// issues follow in [`Event::SnapshotRest`].
    pub partial: bool,
    /// Tests: the snapshot as the server sent it.
    #[cfg(test)]
    pub raw: Snapshot,
}

/// The closed and trashed issues of a snapshot whose open issues came
/// first, mapped to that snapshot's catalog.
#[derive(Debug, Clone)]
pub struct Rest {
    pub issues: Vec<crate::model::data::Issue>,
    /// Tests: the issues as the server sent them.
    #[cfg(test)]
    pub raw: Vec<Issue>,
}

impl Snapshot {
    /// Maps every issue to the app's catalog.
    pub fn load(self) -> Loaded {
        #[cfg(test)]
        let raw = self.clone();
        let catalog = self.catalog.catalog();
        let issues = self
            .issues
            .iter()
            .map(|i| crate::model::data::Issue::from_api(i, &catalog))
            .collect();
        Loaded {
            data: self.catalog,
            catalog,
            issues,
            questions: self.questions,
            partial: false,
            #[cfg(test)]
            raw,
        }
    }
}

/// What a write changes, so the app can word its message and track saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Status,
    Priority,
    Labels,
    Assignee,
    WaitingOn,
    Description,
    /// An answer to an owner question: a patch, so it needs no version.
    Answer,
    UndoAnswer,
    Trash,
    Restore,
    Release,
    Dependency,
    /// A new parent, or none.
    Parent,
    /// A step in the parent's order.
    Order,
    /// Approve or Request changes on a ticket in User review.
    Review,
    AttachImage,
    RemoveImage,
}

#[derive(Debug, Clone)]
pub enum Write {
    Update(Box<UpdateIssue>),
    /// Reopens an answered owner question, such as `Q1`.
    UndoAnswer {
        id: String,
    },
    Trash,
    Restore,
    Release,
    AddRelation(CreateRelation),
    RemoveRelation(RemoveRelation),
    Review(llmtodo_api_types::SubmitReview),
    /// The whole order of the parent's sub-issues. The key is the parent.
    SetOrder(llmtodo_api_types::SetOrder),
    /// Stores an image and attaches it (LLM-976).
    AttachImage(crate::model::images::NamedImage),
    /// Removes an attached image, by its attachment ID.
    RemoveImage {
        id: String,
    },
}

#[derive(Debug, Clone)]
pub enum Request {
    Write {
        key: String,
        write: Write,
        kind: WriteKind,
    },
    /// Review answers on several tickets, sent as one write (LLM-518).
    /// Each ticket gets its own `WriteDone` or `WriteFailed`, of kind
    /// `Review`.
    Reviews(Vec<(String, llmtodo_api_types::SubmitReview)>),
    /// Load everything again.
    Reload,
    /// Send a fresh copy of one issue, trashed or not, with its detail.
    Fetch {
        key: String,
    },
    /// The task the panel shows, or none. Live refreshes fetch the full
    /// detail and run git only for this one.
    Open {
        id: Option<IssueId>,
    },
    /// Send the IDs of the issues a saved view holds.
    ViewIssues {
        name: String,
    },
    CreateView(Box<CreateView>),
    DeleteView {
        name: String,
    },
    /// Set or clear a project's color, as `#rrggbb`. A failure comes back
    /// as `ProjectFailed`. The new color comes back as a catalog change.
    SetProjectColor {
        slug: String,
        color: Option<String>,
    },
    /// Set the order of projects, every live one, first first. `moved`
    /// names the project the owner moved, for a failure's message, which
    /// comes back as `ProjectFailed`. The order comes back as a catalog
    /// change.
    SetProjectOrder {
        moved: String,
        projects: Vec<String>,
    },
    /// Create an issue. The answer is the new issue, then `Created`.
    Create(Box<CreateIssue>),
    /// Create an issue on a tracker the app thinks has no team (LLM-914). When the server has none, it first creates
    /// [`FIRST_TEAM_KEY`] and puts the issue there. The answers are those
    /// of `Create`.
    CreateFirstTeam(Box<CreateIssue>),
    /// Read again whether this machine is the primary copy.
    SyncStatus,
    /// Send one document with its body.
    Document {
        id: DocumentId,
    },
    /// Save a document's body, based on `base`, or over any version.
    SaveDocument {
        id: DocumentId,
        body: String,
        base: i64,
        force: bool,
    },
    /// Send an issue's field changes and description versions.
    History {
        key: String,
    },
    /// Ask the server of another tracker which teams it holds. It never
    /// starts that server. The answer is `Teams`.
    ProbeTeams {
        data_dir: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub enum Event {
    Connected {
        url: String,
        /// The database the server opened, for Settings (LLM-461). `None`
        /// when the health check failed right after connecting.
        database: Option<llmtodo_api_types::DatabaseInfo>,
    },
    /// The server cannot be reached. The thread keeps retrying.
    Offline {
        reason: String,
    },
    /// The server runs, or tried to start, but cannot reach its shared
    /// database (LLM-470). `host` names it when known. The thread keeps
    /// retrying.
    DatabaseDown {
        host: Option<String>,
        reason: String,
    },
    /// The server went offline or online on its shared database, or the
    /// count of changes that wait moved (LLM-471).
    Sync(llmtodo_api_types::SyncState),
    /// The first load runs: `loaded` issues have come so far, of `total`
    /// once the server counted them. [`Event::SnapshotRest`] ends it.
    Loading {
        loaded: u64,
        total: Option<u64>,
    },
    /// LLM-625: the last full load, read from the cache file at start. The
    /// live [`Event::Snapshot`] replaces it.
    Cached(Box<Loaded>),
    /// Everything, or only the open issues when `partial` is set.
    Snapshot(Box<Loaded>),
    /// The closed and trashed issues of the partial snapshot just before.
    SnapshotRest(Box<Rest>),
    /// Statuses, labels, teams, projects, views or documents changed. No
    /// issues come with it: the app maps the issues it holds again.
    Catalog(Box<CatalogData>),
    /// A fresh list copy of one issue, after a write that returns no
    /// detail.
    Issue(Box<Issue>),
    /// A fresh list copy after a Trash or a Release (LLM-650). Those writes
    /// change no part of the detail, so the detail the app holds for the
    /// issue stays current and needs no fetch.
    WriteRow(Box<Issue>),
    /// Fresh list copies of the issues live events touched, with their
    /// text. The open task comes as [`Event::IssueDetail`] instead.
    Issues(Vec<Issue>),
    /// One issue with everything the task panel shows, in one event.
    IssueDetail(Box<DetailParts>),
    /// Fresh copies of the tasks that wait for a task that changed. They
    /// come without descriptions: only depth and open blockers apply.
    Dependents(Vec<Issue>),
    WriteDone {
        key: String,
        kind: WriteKind,
        /// The description version after the write.
        version: i64,
    },
    /// The issues a saved view holds now.
    ViewIssues {
        name: String,
        ids: Vec<IssueId>,
    },
    ViewSaved {
        name: String,
    },
    ViewDeleted {
        name: String,
    },
    /// An issue's field changes and description versions, without their
    /// text. The sessions come with [`Event::IssueDetail`].
    History {
        key: String,
        history: Box<History>,
    },
    /// One document with its body.
    Document(Box<Document>),
    /// The server saved a document. This is its new copy.
    DocumentSaved(Box<Document>),
    /// A document could not be read or saved.
    DocumentFailed {
        id: DocumentId,
        message: String,
        /// A save based on an old version.
        stale: bool,
    },
    /// Whether this machine is the primary copy. Only the primary takes
    /// writes. `holder` is the host that holds the sync lock, if known.
    Primary {
        primary: bool,
        holder: Option<String>,
    },
    /// The server created this issue. Its copy came just before.
    Created {
        id: IssueId,
        key: String,
    },
    CreateFailed {
        title: String,
        message: String,
    },
    /// A project's color could not be saved.
    ProjectFailed {
        slug: String,
        message: String,
    },
    /// A saved view could not be read, saved or deleted.
    ViewFailed {
        name: String,
        message: String,
    },
    /// The team keys of the tracker in `data_dir`, or `None` when its
    /// server does not answer.
    Teams {
        data_dir: PathBuf,
        teams: Option<Vec<String>>,
    },
    WriteFailed {
        key: String,
        kind: WriteKind,
        message: String,
        /// The description changed on the server since the owner opened it.
        stale: bool,
        /// A short line for people that replaces the server's message in
        /// the status bar, such as for a refused move to a review status.
        summary: Option<String>,
    },
}

/// The parts of an issue's detail that the app keeps.
#[derive(Debug, Clone)]
pub struct DetailParts {
    pub issue: Issue,
    /// The relations, for the dependency section.
    pub relations: Vec<Relation>,
    /// The review answers, oldest first.
    pub reviews: Vec<llmtodo_api_types::ReviewAnswer>,
    /// The git panel, with its commits read from the local repo.
    pub git: IssueGit,
    /// The agent sessions. Sessions from this machine carry their commits.
    pub sessions: Vec<WorkSession>,
    /// The recorded preview build, for Try it (LLM-591). A build on this
    /// machine has its staleness read from the local repo.
    pub preview_build: Option<llmtodo_api_types::PreviewBuild>,
    /// The links, files and images attached to the issue.
    pub attachments: Vec<llmtodo_api_types::Attachment>,
}

/// Where the data folder is, and which binary starts a server.
#[derive(Debug, Clone)]
pub struct Target {
    pub data_dir: PathBuf,
    /// Run as `<bin> server run` when no server answers.
    pub spawn: Option<PathBuf>,
    /// Stop a running server older than the app and start `spawn` instead
    /// (LLM-916). Only when `spawn` is the CLI inside the app's own bundle,
    /// and that bundle sits in an `Applications` folder: a `cargo run` app,
    /// a preview and a dev bundle in `target/release` must never stop the
    /// owner's server.
    pub upgrade_old_server: bool,
    /// Read only: the client refuses every write, and the app never starts
    /// a server here, because a start can migrate the database.
    pub read_only: bool,
    /// LLM-625: read the last full load from the cache file at start, and
    /// save each new one there. Never on a read-only tracker.
    pub cache: bool,
    /// Tests: each live refresh waits this long first, to stand in for a
    /// slow one.
    #[cfg(test)]
    pub slow_flush: Duration,
    /// Tests: each `Fetch` waits this long after its read, before it sends
    /// the copy, to stand in for a slow git run.
    #[cfg(test)]
    pub slow_fetch: Duration,
}

impl Target {
    /// The data folder the CLI opens too, from
    /// [`llmtodo_client::data_dir::resolve`]. The server binary is `llmtodo` next to the app, else
    /// the one on `PATH`.
    pub fn from_env() -> Self {
        let exe = std::env::current_exe().ok();
        Self::for_exe(
            llmtodo_client::data_dir::resolve(None),
            exe.as_deref(),
            std::env::var_os("PATH"),
        )
    }

    /// [`Target::from_env`] for the app at `exe`, with `path` as `PATH`.
    /// `upgrade_old_server` is set only when the server binary is the CLI
    /// in the same bundle as `exe`, and the bundle is in an `Applications`
    /// folder, such as `/Applications` or `~/Applications`.
    pub fn for_exe(
        data_dir: PathBuf,
        exe: Option<&std::path::Path>,
        path: Option<std::ffi::OsString>,
    ) -> Self {
        let beside = exe
            .and_then(|exe| exe.parent().map(|d| d.join("llmtodo")))
            .filter(|p| p.is_file());
        let own_bundle = exe.and_then(llmtodo_core::bundle::bundle_of);
        let upgrade_old_server = match (&beside, &own_bundle) {
            (Some(cli), Some(bundle)) => {
                llmtodo_core::bundle::bundle_of(cli).as_ref() == Some(bundle)
                    && bundle
                        .parent()
                        .and_then(|d| d.file_name())
                        .is_some_and(|n| n == "Applications")
            }
            _ => false,
        };
        let on_path = || {
            path.and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|d| d.join("llmtodo"))
                    .find(|p| p.is_file())
            })
        };
        Self {
            data_dir,
            spawn: beside.or_else(on_path),
            upgrade_old_server,
            read_only: false,
            cache: true,
            #[cfg(test)]
            slow_flush: Duration::ZERO,
            #[cfg(test)]
            slow_fetch: Duration::ZERO,
        }
    }
}

impl Target {
    /// The cache file, when this target keeps one.
    fn cache_path(&self) -> Option<PathBuf> {
        (self.cache && !self.read_only).then(|| crate::model::cache::path(&self.data_dir))
    }

    /// Whether `config.toml` sends this folder to the shared database. The
    /// app knows it before any server answers, so the first connect can say
    /// the database is waking (LLM-470).
    pub fn uses_shared_database(&self) -> bool {
        llmtodo_client::database::configured_backend()
            == llmtodo_client::database::Backend::Postgres
            && llmtodo_client::database::applies_to(&self.data_dir)
    }
}

/// The app's handle on the API thread. Cloning it is cheap.
#[derive(Clone)]
pub struct Backend {
    tx: tmpsc::UnboundedSender<Request>,
    /// The project writes sent so far. See [`CatalogData::project_writes`].
    project_writes: Arc<AtomicU64>,
}

impl Backend {
    /// Starts the API thread. Events arrive on the returned receiver until
    /// the last `Backend` clone is dropped.
    pub fn start(target: Target) -> (Self, fmpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = tmpsc::unbounded_channel();
        let (etx, erx) = fmpsc::unbounded();
        let project_writes = Arc::new(AtomicU64::new(0));
        std::thread::Builder::new()
            .name("llmtodo-api".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("tokio runtime for the API client");
                runtime.block_on(run(target, rx, etx));
            })
            .expect("start the API thread");
        (Self { tx, project_writes }, erx)
    }

    /// A backend with no API thread. Tests read what the app sends from
    /// the returned receiver.
    #[cfg(test)]
    pub fn detached() -> (Self, tmpsc::UnboundedReceiver<Request>) {
        let (tx, rx) = tmpsc::unbounded_channel();
        let project_writes = Arc::default();
        (Self { tx, project_writes }, rx)
    }

    pub fn write(&self, key: &str, write: Write, kind: WriteKind) {
        let _ = self.tx.send(Request::Write {
            key: key.to_string(),
            write,
            kind,
        });
    }

    /// Sends review answers on several tickets in one request.
    pub fn reviews(&self, answers: Vec<(String, llmtodo_api_types::SubmitReview)>) {
        let _ = self.tx.send(Request::Reviews(answers));
    }

    pub fn request(&self, request: Request) {
        // Counted on the app's thread, before the request goes, so no
        // catalog read can start after the write and still look older.
        if matches!(
            request,
            Request::SetProjectOrder { .. } | Request::SetProjectColor { .. }
        ) {
            self.project_writes.fetch_add(1, Ordering::SeqCst);
        }
        let _ = self.tx.send(request);
    }

    /// The project writes sent so far.
    pub fn project_writes(&self) -> u64 {
        self.project_writes.load(Ordering::SeqCst)
    }

    pub fn reload(&self) {
        let _ = self.tx.send(Request::Reload);
    }

    pub fn fetch(&self, key: &str) {
        let _ = self.tx.send(Request::Fetch {
            key: key.to_string(),
        });
    }
}

type Events = fmpsc::UnboundedSender<Event>;

fn send(events: &Events, event: Event) {
    let _ = events.unbounded_send(event);
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq)]
enum Lost {
    /// The server is gone, with the reason.
    Server(String),
    /// The server answers, but cannot reach its shared database.
    Database {
        host: Option<String>,
        reason: String,
    },
}

impl From<String> for Lost {
    fn from(reason: String) -> Self {
        Lost::Server(reason)
    }
}

impl Lost {
    /// The session-ending reason for `health`, when its database is away.
    fn from_health(health: &llmtodo_api_types::Health) -> Option<Lost> {
        let db = &health.database;
        let reason = db.unreachable.clone()?;
        (db.backend == llmtodo_api_types::DatabaseBackend::Postgres).then(|| Lost::Database {
            host: db.host.clone(),
            reason,
        })
    }

    /// The session-ending reason for an error from the server.
    fn from_error(e: &ClientError) -> Lost {
        match e.lost_database() {
            Some(host) => Lost::Database {
                host,
                reason: match e {
                    ClientError::Api { detail, .. } => detail.details["reason"]
                        .as_str()
                        .map_or_else(|| detail.message.clone(), str::to_string),
                    e => e.to_string(),
                },
            },
            None => Lost::Server(lost_reason(e)),
        }
    }

    fn event(&self) -> Event {
        match self.clone() {
            Lost::Server(reason) => Event::Offline { reason },
            Lost::Database { host, reason } => Event::DatabaseDown { host, reason },
        }
    }

    /// What a write that waits says when it cannot go out.
    fn nothing_saved(&self) -> &'static str {
        match self {
            Lost::Server(_) => "the server is offline, so nothing was saved",
            Lost::Database { .. } => "the shared database is unreachable, so nothing was saved",
        }
    }
}

/// How every lost-database message starts, from the server or the client.
const DATABASE_UNREACHABLE: &str = "Shared database unreachable";

/// How long the thread waits for the health check after a lost database.
const RECHECK_WAIT: Duration = Duration::from_secs(5);

/// True for an error that ends the session: the server is gone, or its
/// shared database (LLM-470). Other errors fail one request.
fn fatal(e: &ClientError) -> bool {
    matches!(e, ClientError::Unreachable(_)) || e.lost_database().is_some()
}

/// The reason a fatal error gives.
fn lost(e: ClientError) -> String {
    lost_reason(&e)
}

fn lost_reason(e: &ClientError) -> String {
    match e {
        ClientError::Unreachable(m) => m.clone(),
        e => e.to_string(),
    }
}

/// How long to wait for more events before fetching the issues they touch.
/// One write emits several events, such as a status, an assignee and a
/// claim, so this turns them into one fetch.
const SETTLE: Duration = Duration::from_millis(40);

/// How often the thread pings the live connection. A server that sends
/// nothing back for two of these is treated as gone, even when the socket
/// stays open.
const PING_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};

/// The limit for the health check and for opening the live socket, the
/// steps of a connect that have no ping to watch. The server's own health
/// check waits 3 s for its database, so this leaves room for that.
const SETUP_WITHIN: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(10)
};

/// The limit for finding the server. Starting one takes up to 5 s more.
const CONNECT_WITHIN: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(15)
};

/// Runs one step of a connect within `limit`. A step that runs out ends
/// the try as a server that stopped answering.
async fn within<T>(
    limit: Duration,
    step: &str,
    work: impl std::future::Future<Output = T>,
) -> Result<T, Lost> {
    tokio::time::timeout(limit, work).await.map_err(|_| {
        Lost::Server(format!(
            "the server stopped answering during {step} ({} s)",
            limit.as_secs_f32()
        ))
    })
}

/// The wait before a retry after the first failure.
const FIRST_DELAY: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(5);
/// Before the first connect, this many retries stay at [`FIRST_DELAY`], so
/// a server that is still starting is found within about 3 seconds. Later
/// retries back off like after a drop.
const QUICK_TRIES: u32 = 12;

/// How long to wait after starting a server before starting another one.
/// The started server may still be getting ready, and a second one would
/// only fail on the lock file.
const SPAWN_AGAIN_AFTER: Duration = Duration::from_secs(30);

/// The wait between connection tries.
#[derive(Debug)]
struct Backoff {
    delay: Duration,
    /// Quick retries left before the first connect.
    quick_left: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: FIRST_DELAY,
            quick_left: QUICK_TRIES,
        }
    }
}

impl Backoff {
    /// The wait before the next try. A session that connected starts over
    /// at the first delay. Failed tries double the wait up to
    /// [`MAX_DELAY`]. Before the first connect, the first [`QUICK_TRIES`]
    /// stay quick, so a server that is still starting is found soon.
    fn next(&mut self, connected: bool, connected_once: bool) -> Duration {
        if connected {
            self.delay = FIRST_DELAY;
        }
        let wait = self.delay;
        if !connected {
            if !connected_once && self.quick_left > 0 {
                self.quick_left -= 1;
            } else {
                self.delay = (self.delay * 2).min(MAX_DELAY);
            }
        }
        wait
    }
}

async fn run(target: Target, mut requests: tmpsc::UnboundedReceiver<Request>, events: Events) {
    let mut state = State {
        cache: target.cache_path(),
        #[cfg(test)]
        slow_fetch: target.slow_fetch,
        ..Default::default()
    };
    // The cache shows while the thread connects. It is read first, so it
    // always comes before the live snapshot.
    if let Some(path) = state.cache.clone() {
        let read = tokio::task::spawn_blocking(move || {
            crate::model::cache::read(&path).map(Snapshot::load)
        });
        if let Ok(Some(loaded)) = read.await {
            send(&events, Event::Cached(Box::new(loaded)));
        }
    }
    let mut backoff = Backoff::default();
    loop {
        state.connected = false;
        let ended = session(&target, &mut requests, &events, &mut state).await;
        // A flush that the session left running is cut. Its work goes back,
        // so the next connect does it.
        if let Some(work) = state.flushing.take() {
            state.pending.merge(work);
        }
        state.end_session();
        match ended {
            Ok(()) => return,
            Err(reason) => {
                if events.is_closed() {
                    return;
                }
                // A request that failed because the server lost its shared
                // database: the health check names the host, and says
                // whether the database is still away.
                let reason = match reason {
                    Lost::Server(m) if m.starts_with(DATABASE_UNREACHABLE) => {
                        let found = tokio::time::timeout(
                            RECHECK_WAIT,
                            llmtodo_client::find_server(
                                &target.data_dir,
                                &ClientContext::default(),
                            ),
                        )
                        .await
                        .ok()
                        .flatten();
                        match found {
                            Some((_, health)) => {
                                Lost::from_health(&health).unwrap_or(Lost::Server(m))
                            }
                            None => Lost::Server(m),
                        }
                    }
                    reason => reason,
                };
                if let Some(event) = state.offline(reason) {
                    send(&events, event);
                }
            }
        }
        let delay = backoff.next(state.connected, state.connected_once);
        // Wait before the next try. Writes that arrive meanwhile fail at
        // once, so the owner sees it, and the issue is fetched again on
        // reconnect to undo the app's early change.
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                r = requests.recv() => match r {
                    None => return,
                    Some(Request::Reload) => break,
                    Some(request) => refuse(request, &mut state, &events),
                },
            }
        }
    }
}

/// Answers a request the thread cannot send, because the server is offline
/// or stopped answering while the request ran. A write fails, so the owner
/// sees it, and its issue is owed: the next connect fetches it again, which
/// undoes the app's early change or shows a change the server did save. A
/// reload is the caller's to handle.
fn refuse(request: Request, state: &mut State, events: &Events) {
    match request {
        Request::Write { key, kind, write } => {
            let summary = image_refusal(&key, image_of(&write).as_deref(), state.nothing_saved());
            send(
                events,
                Event::WriteFailed {
                    key: key.clone(),
                    kind,
                    message: state.nothing_saved().into(),
                    stale: false,
                    summary,
                },
            );
            state.pending.owe(key);
        }
        Request::Reviews(answers) => {
            for (key, _) in answers {
                send(
                    events,
                    Event::WriteFailed {
                        key: key.clone(),
                        kind: WriteKind::Review,
                        message: state.nothing_saved().into(),
                        stale: false,
                        summary: None,
                    },
                );
                state.pending.owe(key);
            }
        }
        Request::Fetch { key } => state.pending.owe(key),
        Request::Open { id } => state.set_open(id),
        Request::ViewIssues { name } | Request::DeleteView { name } => {
            send(
                events,
                Event::ViewFailed {
                    name,
                    message: "the server is offline".into(),
                },
            );
        }
        Request::Reload
        | Request::SyncStatus
        | Request::History { .. }
        | Request::Document { .. } => {}
        Request::ProbeTeams { data_dir } => probe_teams(data_dir, events),
        Request::SaveDocument { id, .. } => {
            send(
                events,
                Event::DocumentFailed {
                    id,
                    message: state.nothing_saved().into(),
                    stale: false,
                },
            );
        }
        Request::Create(c) | Request::CreateFirstTeam(c) => {
            send(
                events,
                Event::CreateFailed {
                    title: c.title,
                    message: "the server is offline, so nothing was created".into(),
                },
            );
        }
        Request::CreateView(c) => {
            send(
                events,
                Event::ViewFailed {
                    name: c.name,
                    message: state.nothing_saved().into(),
                },
            );
        }
        Request::SetProjectColor { slug, .. } | Request::SetProjectOrder { moved: slug, .. } => {
            // The app changed the sidebar already. A fresh read on the
            // next connect puts it back.
            state.project_writes_done += 1;
            state.pending.catalog = true;
            send(
                events,
                Event::ProjectFailed {
                    slug,
                    message: state.nothing_saved().into(),
                },
            );
        }
    }
}

#[derive(Default)]
struct State {
    /// The last activity event seen, for catch-up after a reconnect.
    last_seq: Option<i64>,
    /// Issues to fetch, or a full reload, that the thread owes the app. It
    /// outlives a session: `last_seq` already counts the events behind it,
    /// so catch-up after a reconnect would not find them again.
    pending: Pending,
    connected_once: bool,
    /// The current session reached the server.
    connected: bool,
    /// When this thread last started a server, until a session connects.
    spawned_at: Option<Instant>,
    /// The task the panel shows. Only it gets its full detail and git.
    open: Option<IssueId>,
    /// The reason the app was last told the server is offline, until a
    /// session connects.
    offline_reason: Option<Lost>,
    /// A copy of the work the running flush took from `pending`, until it
    /// finishes.
    flushing: Option<Pending>,
    /// LLM-625: the cache file each full load is saved to.
    cache: Option<PathBuf>,
    /// The project writes the server answered or the thread refused, in
    /// the order the app sent them. Each catalog read notes it.
    project_writes_done: u64,
    /// The open task's key, once a copy of it named it. Live refreshes
    /// then leave it out of the row query (LLM-650).
    open_key: Option<String>,
    /// When a flush last fetched the open task's detail.
    open_refreshed: Option<tokio::time::Instant>,
    /// The open task's refresh, held back because the last one was less
    /// than [`OPEN_GAP`] ago. It runs once the gap is over.
    deferred: Option<Pending>,
    /// Issues whose write the server answered with a copy that holds the
    /// whole detail, and when. The write's own live events on the open task
    /// then fetch no detail (LLM-650).
    answered: std::collections::HashMap<String, tokio::time::Instant>,
    /// Which answer came after which, so an older one never overwrites a
    /// write's answer (LLM-649).
    answers: Answers,
    /// Tests: see [`Target::slow_fetch`].
    #[cfg(test)]
    slow_fetch: Duration,
    /// `Fetch` requests that run on their own task, by key (LLM-649).
    fetches: tokio::task::JoinSet<(String, Result<(), String>)>,
    /// The keys those fetches are for. A `Fetch` for one of them is not
    /// sent again.
    fetching: BTreeSet<String>,
}

/// How long a live refresh of the open task waits after the last one, while
/// an agent writes to it in a stream (LLM-650). The first refresh after a
/// quiet spell runs at once.
const OPEN_GAP: Duration = if cfg!(test) {
    Duration::from_millis(1000)
} else {
    Duration::from_secs(3)
};

/// How long after a write's answer the owner's live events on that issue
/// count as the write's own echo.
const ECHO_WINDOW: Duration = Duration::from_secs(10);

/// The order of the copies the thread sends. A write's answer is newer
/// than any read that started before it, so such a read is sent only when
/// no write on its issue answered meanwhile (LLM-649). Cloning it is cheap.
#[derive(Clone, Default)]
struct Answers(Arc<std::sync::Mutex<AnswerClock>>);

#[derive(Default)]
struct AnswerClock {
    now: u64,
    /// The tick of each issue's last write answer.
    written: std::collections::HashMap<String, u64>,
}

impl Answers {
    /// The tick a read takes before it starts.
    fn mark(&self) -> u64 {
        self.0.lock().map_or(0, |c| c.now)
    }

    /// Sends a write's answer on `keys`.
    fn send_written<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
        events: &Events,
        event: Event,
    ) {
        if let Ok(mut clock) = self.0.lock() {
            clock.now += 1;
            let now = clock.now;
            for key in keys {
                clock.written.insert(key.to_string(), now);
            }
            // Sent under the lock, so a read's check and send cannot fall
            // between the tick and the send.
            send(events, event);
        } else {
            send(events, event);
        }
    }

    /// Sends a read's copy of `key`, unless a write on it answered after
    /// `mark`. Returns whether it sent.
    fn send_read(&self, key: &str, mark: u64, events: &Events, event: Event) -> bool {
        let Ok(clock) = self.0.lock() else {
            send(events, event);
            return true;
        };
        if clock.written.get(key).is_some_and(|&at| at > mark) {
            return false;
        }
        send(events, event);
        true
    }

    /// Sends the rows a read found, without the ones a write answered
    /// after `mark`. Returns the keys it left out.
    fn send_rows(&self, rows: Vec<Issue>, mark: u64, events: &Events) -> Vec<String> {
        let Ok(clock) = self.0.lock() else {
            send(events, Event::Issues(rows));
            return Vec::new();
        };
        let (rows, stale): (Vec<Issue>, Vec<Issue>) = rows.into_iter().partition(|i| {
            clock
                .written
                .get(&i.key.to_string())
                .is_none_or(|&at| at <= mark)
        });
        if !rows.is_empty() {
            send(events, Event::Issues(rows));
        }
        stale.into_iter().map(|i| i.key.to_string()).collect()
    }
}

/// The task the panel shows, as a flush sees it.
#[derive(Clone, Default)]
struct OpenTask {
    id: Option<IssueId>,
    /// Its key, when known.
    key: Option<String>,
}

/// What a flush did, for the session to note.
#[derive(Default)]
struct Flushed {
    /// The task that was open when the flush began.
    open_id: Option<IssueId>,
    /// The open task's key, when the flush touched it.
    open_key: Option<String>,
    /// The flush fetched the open task's detail.
    detail: bool,
    /// Keys whose copy a write answered while the flush read them. They
    /// are read again.
    again: Vec<String>,
}

/// A flush running on its own task. Dropping it stops the task.
struct FlushTask(tokio::task::JoinHandle<Result<Flushed, String>>);

impl Drop for FlushTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl State {
    /// Takes back the work a session left running, so the next connect
    /// does it: the fetches still on their way and a held-back refresh.
    fn end_session(&mut self) {
        self.fetches.abort_all();
        self.fetches.detach_all();
        for key in std::mem::take(&mut self.fetching) {
            self.pending.owe(key);
        }
        if let Some(work) = self.deferred.take() {
            self.pending.merge(work);
        }
    }

    /// Another task opens, or none. A refresh held back for the old one
    /// runs now, as any row does.
    fn set_open(&mut self, id: Option<IssueId>) {
        if self.open == id {
            return;
        }
        self.open = id;
        self.open_key = None;
        self.open_refreshed = None;
        if let Some(work) = self.deferred.take() {
            self.pending.merge(work);
        }
    }

    fn open_task(&self) -> OpenTask {
        OpenTask {
            id: self.open,
            key: self.open_key.clone(),
        }
    }

    /// Notes that a write's answer carried the whole detail of `key`.
    fn note_answered(&mut self, key: &str) {
        let now = tokio::time::Instant::now();
        self.answered.retain(|_, at| now - *at < ECHO_WINDOW);
        self.answered.insert(key.to_string(), now);
    }

    /// Whether `event` is the echo of a write the app made and whose answer
    /// already carried the detail: the owner's event, with no session, on an
    /// issue such an answer came for a moment ago.
    fn is_echo(&self, event: &ActivityEvent) -> bool {
        let Some(key) = &event.issue else {
            return false;
        };
        event.session_id.is_none()
            && event.actor.as_ref().is_some_and(|a| a.is_owner)
            && self
                .answered
                .get(&key.to_string())
                .is_some_and(|at| at.elapsed() < ECHO_WINDOW)
    }

    /// Notes what a finished flush did.
    fn flushed(&mut self, done: Flushed) {
        // A flush that began before another task opened says nothing about
        // the task open now.
        if done.open_id == self.open {
            if let Some(key) = done.open_key {
                self.open_key = Some(key);
            }
            if done.detail {
                self.open_refreshed = Some(tokio::time::Instant::now());
            }
        }
        for key in done.again {
            self.pending.keys.insert(key.clone());
            self.pending.echoes.remove(&key);
        }
    }

    /// Takes the work that is due. The open task's refresh waits when the
    /// last one was less than [`OPEN_GAP`] ago and it brings more than its
    /// own echo. It then waits in `deferred`.
    fn take_due(&mut self) -> Pending {
        let mut work = std::mem::take(&mut self.pending);
        if let Some(key) = self.open_key.clone()
            && work.keys.contains(&key)
            && !work.owed.contains(&key)
            && !work.echoes.contains(&key)
            && self
                .open_refreshed
                .is_some_and(|at| at.elapsed() < OPEN_GAP)
        {
            work.keys.remove(&key);
            let held = self.deferred.get_or_insert_with(Pending::default);
            held.keys.insert(key);
        }
        work
    }

    /// When the held-back refresh of the open task is due.
    fn deferred_due(&self) -> Option<tokio::time::Instant> {
        self.deferred.as_ref()?;
        Some(
            self.open_refreshed
                .map_or_else(tokio::time::Instant::now, |at| at + OPEN_GAP),
        )
    }

    /// The offline event for a failed try, or none when the app already
    /// shows this reason. Each event makes the app redraw.
    fn offline(&mut self, reason: Lost) -> Option<Event> {
        if self.connected {
            self.offline_reason = None;
        }
        if self.offline_reason.as_ref() == Some(&reason) {
            return None;
        }
        let event = reason.event();
        self.offline_reason = Some(reason);
        Some(event)
    }

    /// What a write says while the thread waits to connect again.
    fn nothing_saved(&self) -> &'static str {
        self.offline_reason.as_ref().map_or(
            "the server is offline, so nothing was saved",
            Lost::nothing_saved,
        )
    }

    /// The binary to start a server with on this try. The thread starts at
    /// most one server per [`SPAWN_AGAIN_AFTER`], so retries before the
    /// first connect do not start a new process each time.
    fn spawn(&mut self, target: &Target) -> Option<PathBuf> {
        if target.read_only {
            return None;
        }
        let bin = target.spawn.clone()?;
        if self
            .spawned_at
            .is_some_and(|at| at.elapsed() < SPAWN_AGAIN_AFTER)
        {
            return None;
        }
        self.spawned_at = Some(Instant::now());
        Some(bin)
    }
}

/// One connection. Returns `Ok` when the app is gone, and `Err` with a
/// reason when the connection drops.
async fn session(
    target: &Target,
    requests: &mut tmpsc::UnboundedReceiver<Request>,
    events: &Events,
    state: &mut State,
) -> Result<(), Lost> {
    let client = Connect {
        data_dir: target.data_dir.clone(),
        // The default context is the human owner.
        context: ClientContext {
            client_version: Some(llmtodo_client::types::VERSION.to_string()),
            ..Default::default()
        },
        spawn: state.spawn(target),
        // Only an app that starts the CLI in its own bundle replaces an
        // older server. A dev or preview app never stops one (LLM-916).
        upgrade_old_server: target.upgrade_old_server && !target.read_only,
    }
    .connect();
    // Each step before the live socket opens has its own limit, since there
    // is no ping to watch yet. Without one, a server that goes silent here
    // holds the app for the client's 60 s request timeout (LLM-476).
    let client = within(CONNECT_WITHIN, "the connect", client)
        .await?
        .map_err(|e| Lost::from_error(&e))?;
    let client = if target.read_only {
        client.read_only()
    } else {
        client
    };

    // A server that lost its shared database answers its health check, and
    // says so. The thread waits for the database like for a server.
    let health = within(SETUP_WITHIN, "the health check", client.health())
        .await?
        .ok();
    if let Some(lost) = health.as_ref().and_then(Lost::from_health) {
        return Err(lost);
    }
    let mut live = within(
        SETUP_WITHIN,
        "opening the live connection",
        live::Connection::open(&client, PING_EVERY),
    )
    .await??;
    // The server subscribes before it says hello, so no event between the
    // hello and the snapshot below is lost.
    let hello_seq = live.hello_seq;

    let database = health.map(|h| h.database);
    send(
        events,
        Event::Connected {
            url: client.base_url().to_string(),
            database,
        },
    );
    state.connected_once = true;
    state.connected = true;
    // The reason the last session ended no longer holds. A request cut in
    // this session says it from scratch.
    state.offline_reason = None;
    state.spawned_at = None;
    // A pull or push on this machine reopens the database, which drops the
    // live connection, so a reconnect is the moment the role can change.
    // The role and the snapshot are read at the same time.
    let open = state.open_task();
    let answers = state.answers.clone();
    let load = async {
        match state.last_seq {
            Some(after) if after <= hello_seq => {
                catch_up(&client, after, &mut state.pending).await?;
            }
            // First connect, or a new database with fewer events.
            _ => state.pending.reload = true,
        }
        flush(
            &client,
            &mut state.pending,
            &open,
            events,
            state.cache.as_deref(),
            state.project_writes_done,
            &answers,
        )
        .await
    };
    // The live socket is watched while the first load runs, so a server
    // that stops answering ends the session within the ping window, not
    // after the client's request timeout (LLM-475). Work the load did not
    // finish stays in `pending` for the next connect.
    let mut held = Held::default();
    let ((), done) = watched(&mut live, &mut held, async {
        tokio::try_join!(primary(&client, events), load)
    })
    .await?
    .map_err(Lost::from)?;
    state.flushed(done);
    state.last_seq = Some(hello_seq);

    // Refreshes run on their own task, so the owner's writes never wait
    // behind them. One runs at a time.
    let mut flushing: Option<FlushTask> = None;
    // When the work in `pending` is due. It is set when the first event
    // arrives and never moved, so a steady stream of events still flushes.
    let mut due: Option<tokio::time::Instant> = None;
    loop {
        // Signals that arrived while a request ran, in order.
        while let Some(signal) = held.signals.pop_front() {
            on_signal(signal, &mut live, &mut held, &client, state, events).await?;
        }
        if let Some(reason) = held.lost.take() {
            return Err(reason.into());
        }
        if state.pending.is_empty() {
            due = None;
        } else if due.is_none() {
            due = Some(tokio::time::Instant::now() + SETTLE);
        }
        let settle = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now));
        let deferred_due = state.deferred_due();
        let held_back =
            tokio::time::sleep_until(deferred_due.unwrap_or_else(tokio::time::Instant::now));
        tokio::select! {
            // The owner's requests come first.
            biased;
            r = requests.recv() => {
                let Some(request) = r else { return Ok(()) };
                // A copy, to answer the request when the server stops
                // answering before it does.
                let copy = request.clone();
                let mut settled = false;
                let ran = watched(
                    &mut live,
                    &mut held,
                    handle(request, &client, state, events, &mut settled),
                )
                .await;
                match ran {
                    Ok(done) => done?,
                    Err(lost) => {
                        // A write that was cut fails and is owed, so it is
                        // never lost without a word. A cut reload runs on
                        // the next connect.
                        if !settled {
                            match copy {
                                Request::Reload => state.pending.reload = true,
                                request => refuse(request, state, events),
                            }
                        }
                        return Err(lost);
                    }
                }
            }
            done = async { (&mut flushing.as_mut().expect("a running flush").0).await },
                if flushing.is_some() =>
            {
                flushing = None;
                match done {
                    // A failed flush leaves its work in `state.flushing`,
                    // and the next connect does it.
                    Ok(Ok(done)) => {
                        state.flushing = None;
                        state.flushed(done);
                    }
                    Ok(Err(e)) => return Err(e.into()),
                    Err(e) => return Err(format!("refresh task: {e}").into()),
                }
            }
            Some(fetched) = state.fetches.join_next(), if !state.fetches.is_empty() => {
                // A fetch that failed still owes its key. One that was cut
                // stays in `fetching` and is owed when the session ends.
                if let Ok((key, result)) = fetched {
                    state.fetching.remove(&key);
                    if result.is_err() {
                        state.pending.owe(key);
                    }
                }
            }
            signal = live.next() => {
                on_signal(signal?, &mut live, &mut held, &client, state, events).await?;
            }
            _ = held_back, if deferred_due.is_some() && flushing.is_none() => {
                if let Some(work) = state.deferred.take() {
                    state.pending.merge(work);
                }
            }
            _ = settle, if due.is_some() && flushing.is_none() => {
                due = None;
                let mut work = state.take_due();
                if work.is_empty() {
                    continue;
                }
                state.flushing = Some(work.clone());
                let (client, events, open) = (client.clone(), events.clone(), state.open_task());
                let cache = state.cache.clone();
                let writes = state.project_writes_done;
                let answers = state.answers.clone();
                #[cfg(test)]
                let slow = target.slow_flush;
                flushing = Some(FlushTask(tokio::spawn(async move {
                    #[cfg(test)]
                    tokio::time::sleep(slow).await;
                    flush(
                        &client,
                        &mut work,
                        &open,
                        &events,
                        cache.as_deref(),
                        writes,
                        &answers,
                    )
                    .await
                })));
            }
        }
    }
}

/// What the live socket said while the thread waited for a request.
#[derive(Default)]
struct Held {
    /// Signals, in order.
    signals: std::collections::VecDeque<live::Signal>,
    /// Why the socket closed, when the request still finished after it.
    /// The session ends with it once the signals before it are handled.
    lost: Option<String>,
}

/// Runs `work` while it reads the live socket, so its ping goes on. The
/// signals that arrive meanwhile wait in `held`. When the server stops
/// answering the ping, the work is cut at once and the reason comes back.
/// Without this, a silent server holds a request until the client's
/// request timeout (LLM-475).
///
/// A socket that closes, such as on a server's restart, gives the work one
/// ping window more: a server that stops gracefully still answers the
/// requests it holds. The reason then waits in `held.lost`.
async fn watched<T>(
    live: &mut live::Connection,
    held: &mut Held,
    work: impl std::future::Future<Output = T>,
) -> Result<T, Lost> {
    if let Some(reason) = held.lost.take() {
        return Err(reason.into());
    }
    tokio::pin!(work);
    let reason = loop {
        tokio::select! {
            // Work that is done wins over a ping that fails at the same time.
            biased;
            out = &mut work => return Ok(out),
            signal = live.next() => match signal {
                Ok(signal) => held.signals.push_back(signal),
                Err(reason) => break reason,
            },
        }
    };
    if live.is_silent() {
        return Err(reason.into());
    }
    match tokio::time::timeout(PING_EVERY * 2, work).await {
        Ok(out) => {
            held.lost = Some(reason);
            Ok(out)
        }
        Err(_) => Err(reason.into()),
    }
}

/// Acts on one live signal. A catch-up read watches the socket too.
async fn on_signal(
    signal: live::Signal,
    live: &mut live::Connection,
    held: &mut Held,
    client: &Client,
    state: &mut State,
    events: &Events,
) -> Result<(), Lost> {
    match signal {
        live::Signal::Event(event) => {
            state.last_seq = Some(event.seq);
            let echo = state.is_echo(&event);
            state.pending.add(&event, echo);
        }
        live::Signal::Reload => state.pending.reload = true,
        live::Signal::Sync(sync) => send(events, Event::Sync(sync)),
        // The server dropped some events for this socket. Read them from
        // the activity log, which costs far less than a full snapshot.
        // Later events on the socket may repeat some of them, and `pending`
        // holds each issue once.
        live::Signal::Lagged => match state.last_seq {
            Some(after) => {
                let last =
                    watched(live, held, catch_up(client, after, &mut state.pending)).await??;
                state.last_seq = Some(last.max(after));
            }
            None => state.pending.reload = true,
        },
    }
    Ok(())
}

/// The key and name of the team the app makes when a person adds the first
/// issue to a tracker with no team, such as a new install (LLM-914).
pub const FIRST_TEAM_KEY: &str = "TASK";
pub const FIRST_TEAM_NAME: &str = "Tasks";

/// Sends one of the owner's requests. `settled` turns true once the app
/// has heard how a write or a create ended, so a cut after that point
/// does not report it again.
async fn handle(
    request: Request,
    client: &Client,
    state: &mut State,
    events: &Events,
    settled: &mut bool,
) -> Result<(), Lost> {
    match request {
        // A reload runs as a flush, on its own task (LLM-649). Reloads that
        // queue up, and the one a live signal asks for, make one snapshot.
        Request::Reload => state.pending.reload = true,
        Request::Fetch { key } => {
            // Its own task, so a slow detail or git run does not hold up
            // the owner's writes (LLM-649). A key already on its way is not
            // fetched twice.
            if state.fetching.insert(key.clone()) {
                let (client, events, answers) =
                    (client.clone(), events.clone(), state.answers.clone());
                #[cfg(test)]
                let slow = state.slow_fetch;
                #[cfg(not(test))]
                let slow = Duration::ZERO;
                state.fetches.spawn(async move {
                    let result = fetch(&client, &key, &events, &answers, slow).await;
                    (key, result)
                });
            }
        }
        Request::Open { id } => state.set_open(id),
        Request::Write { key, write, kind } => {
            let open = state.open_task();
            let answers = state.answers.clone();
            match apply_write(client, &key, write, kind, &open, events, settled, &answers).await {
                Ok(Some(open_key)) => {
                    state.open_key = Some(open_key.clone());
                    state.note_answered(&open_key);
                }
                Ok(None) => {}
                Err(e) => {
                    state.pending.owe(key);
                    return Err(e.into());
                }
            }
        }
        Request::Reviews(answers) => {
            let keys: Vec<String> = answers.iter().map(|(k, _)| k.clone()).collect();
            let open = state.open_task();
            let clock = state.answers.clone();
            match apply_reviews(client, answers, &open, events, settled, &clock).await {
                Ok(Some(open_key)) => {
                    state.open_key = Some(open_key.clone());
                    state.note_answered(&open_key);
                }
                Ok(None) => {}
                Err(e) => {
                    for key in keys {
                        state.pending.owe(key);
                    }
                    return Err(e.into());
                }
            }
        }
        Request::ViewIssues { name } => {
            // Its own task, like a fetch. A lost connection ends the
            // session through the live socket.
            let (client, events) = (client.clone(), events.clone());
            tokio::spawn(async move {
                if view_issues(&client, name.clone(), &events).await.is_err() {
                    send(
                        &events,
                        Event::ViewFailed {
                            name,
                            message: "the server is offline".into(),
                        },
                    );
                }
            });
        }
        Request::ProbeTeams { data_dir } => probe_teams(data_dir, events),
        Request::SyncStatus => primary(client, events).await?,
        Request::Document { id } => match client.document(&id.to_string()).await {
            Ok(doc) => send(events, Event::Document(Box::new(doc))),
            Err(e) if fatal(&e) => return Err(lost(e).into()),
            Err(e) => send(
                events,
                Event::DocumentFailed {
                    id,
                    message: e.to_string(),
                    stale: false,
                },
            ),
        },
        Request::SaveDocument {
            id,
            body,
            base,
            force,
        } => {
            let update = UpdateDocument {
                title: None,
                body: BodyChange {
                    body: Some(body),
                    base_version: (!force).then_some(base),
                    force,
                    patches: Vec::new(),
                },
            };
            match client.update_document(&id.to_string(), &update).await {
                Ok(doc) => send(events, Event::DocumentSaved(Box::new(doc))),
                Err(e) if fatal(&e) => {
                    let e = lost(e);
                    send(
                        events,
                        Event::DocumentFailed {
                            id,
                            message: "the server is offline, so nothing was saved".into(),
                            stale: false,
                        },
                    );
                    return Err(e.into());
                }
                Err(e) => send(
                    events,
                    Event::DocumentFailed {
                        id,
                        stale: e.code() == ErrorCode::StaleVersion,
                        message: e.to_string(),
                    },
                ),
            }
        }
        Request::History { key } => {
            let (client, events) = (client.clone(), events.clone());
            // Its own task, like a flush. A lost connection ends
            // the session through the live socket.
            tokio::spawn(async move { history(&client, key, &events).await });
        }
        Request::CreateFirstTeam(mut c) => {
            // The app's catalog can be behind, so the server decides: only
            // a tracker with no team gets one. Otherwise this is a plain
            // create in the default team.
            let team = llmtodo_client::types::CreateTeam {
                key: FIRST_TEAM_KEY.into(),
                name: FIRST_TEAM_NAME.into(),
            };
            let made = match client.teams().await {
                Ok(teams) if !teams.is_empty() => Ok(false),
                Ok(_) => match client.create_team(&team).await {
                    Ok(_) => Ok(true),
                    Err(e) if e.code() == ErrorCode::Conflict => Ok(true),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            match made {
                Ok(true) => c.team = Some(FIRST_TEAM_KEY.into()),
                Ok(false) => {}
                Err(e) => {
                    let lost_it = fatal(&e);
                    *settled = true;
                    send(
                        events,
                        Event::CreateFailed {
                            title: c.title.clone(),
                            message: if lost_it {
                                "the server is offline, so nothing was created".into()
                            } else {
                                e.to_string()
                            },
                        },
                    );
                    if lost_it {
                        return Err(lost(e).into());
                    }
                    if e.code() == ErrorCode::NotPrimary {
                        primary(client, events).await?;
                    }
                    return Ok(());
                }
            }
            Box::pin(handle(Request::Create(c), client, state, events, settled)).await?;
        }
        Request::Create(c) => {
            let created = client.create_issue(&c).await;
            *settled = true;
            match created {
                Ok(detail) => {
                    // No await between the create and these two events, so
                    // a server that goes silent now cannot leave the app
                    // with neither Created nor CreateFailed (LLM-476). A new
                    // issue has no sessions, so it has no commits to read.
                    let (id, key) = (detail.issue.id, detail.issue.key.to_string());
                    send(events, Event::IssueDetail(Box::new(detail_parts(detail))));
                    send(events, Event::Created { id, key });
                }
                Err(e) if fatal(&e) => {
                    let e = lost(e);
                    send(
                        events,
                        Event::CreateFailed {
                            title: c.title.clone(),
                            message: "the server is offline, so nothing was created".into(),
                        },
                    );
                    return Err(e.into());
                }
                Err(e) => {
                    let not_primary = e.code() == ErrorCode::NotPrimary;
                    send(
                        events,
                        Event::CreateFailed {
                            title: c.title.clone(),
                            message: e.to_string(),
                        },
                    );
                    if not_primary {
                        primary(client, events).await?;
                    }
                }
            }
        }
        Request::CreateView(c) => {
            let name = c.name.clone();
            let event = match client.create_view(&c).await {
                Ok(_) => Event::ViewSaved { name },
                Err(e) if fatal(&e) => return Err(lost(e).into()),
                Err(e) => Event::ViewFailed {
                    name,
                    message: e.to_string(),
                },
            };
            send(events, event);
        }
        Request::DeleteView { name } => {
            let event = match client.delete_view(&name).await {
                Ok(_) => Event::ViewDeleted { name },
                Err(e) if fatal(&e) => return Err(lost(e).into()),
                Err(e) => Event::ViewFailed {
                    name,
                    message: e.to_string(),
                },
            };
            send(events, event);
        }
        Request::SetProjectOrder { moved, projects } => {
            // The app skips catalog reads from before this write, so one
            // read follows it, even when the write fails or changes nothing.
            state.pending.catalog = true;
            let sent = client.set_project_order(projects).await;
            state.project_writes_done += 1;
            *settled = true;
            match sent {
                Ok(_) => {}
                Err(e) if fatal(&e) => return Err(lost(e).into()),
                Err(e) => {
                    send(
                        events,
                        Event::ProjectFailed {
                            slug: moved,
                            message: e.to_string(),
                        },
                    );
                }
            }
        }
        Request::SetProjectColor { slug, color } => {
            let update = llmtodo_client::types::UpdateProject {
                color: Some(color.unwrap_or_default()),
                ..Default::default()
            };
            // See SetProjectOrder.
            state.pending.catalog = true;
            let sent = client.update_project(&slug, &update).await;
            state.project_writes_done += 1;
            *settled = true;
            match sent {
                Ok(_) => {}
                Err(e) if fatal(&e) => return Err(lost(e).into()),
                Err(e) => {
                    send(
                        events,
                        Event::ProjectFailed {
                            slug,
                            message: e.to_string(),
                        },
                    );
                }
            }
        }
    }
    Ok(())
}

/// Sends an issue's field changes and description versions, without the
/// text of each version. A trashed or moved issue sends nothing: the next
/// open asks again.
async fn history(client: &Client, key: String, events: &Events) {
    #[cfg(test)]
    counts::bump(client, |c| c.history += 1);
    if let Ok(history) = client.issue_history(&key, &HistoryQuery::default()).await {
        send(
            events,
            Event::History {
                key,
                history: Box::new(history),
            },
        );
    }
}

/// Asks the server of the tracker in `data_dir` for its teams, on its own
/// task, so a slow server does not hold up this one.
fn probe_teams(data_dir: PathBuf, events: &Events) {
    let events = events.clone();
    tokio::spawn(async move {
        let context = ClientContext {
            client_version: Some(llmtodo_client::types::VERSION.to_string()),
            ..Default::default()
        };
        let teams = match llmtodo_client::find_server(&data_dir, &context).await {
            Some((client, _)) => client
                .teams()
                .await
                .ok()
                .map(|teams| teams.into_iter().map(|t| t.key).collect()),
            None => None,
        };
        send(&events, Event::Teams { data_dir, teams });
    });
}

/// The activity fields that change what a dependent task shows.
const CHANGES_DEPENDENTS: &[ActivityField] = &[
    ActivityField::Status,
    ActivityField::Title,
    ActivityField::Deleted,
    ActivityField::Restored,
    ActivityField::RelationAdded,
    ActivityField::RelationRemoved,
];

/// Issues touched by events that arrived close together.

#[derive(Default, Clone)]
struct Pending {
    keys: BTreeSet<String>,
    /// The keys in `keys` that the app asked for, or whose write failed. A
    /// reload does not settle them: its snapshot carries no text, so the
    /// app would keep its early change. They are fetched after it.
    owed: BTreeSet<String>,
    /// Issues whose change can move the depth of the tasks that wait for
    /// them. Those tasks get no event of their own.
    dependents_of: BTreeSet<String>,
    /// Parents whose order changed. Their sub-issues get a new step and
    /// new order edges but no event of their own.
    children_of: BTreeSet<String>,
    /// Statuses, labels, teams, projects or views changed.
    catalog: bool,
    /// Only documents changed. A catalog read already covers them.
    documents: bool,
    reload: bool,
    /// The keys in `keys` that only the echo of the app's own writes put
    /// there. See [`State::is_echo`].
    echoes: BTreeSet<String>,
}

impl Pending {
    /// Adds the work of one event. `echo` marks the echo of the app's own
    /// write: a key that only echoes touched fetches no detail.
    fn add(&mut self, event: &ActivityEvent, echo: bool) {
        match (&event.issue, &event.entity_type) {
            (Some(key), _) => {
                let key_s = key.to_string();
                if echo {
                    if !self.keys.contains(&key_s) {
                        self.echoes.insert(key_s);
                    }
                } else {
                    self.echoes.remove(&key_s);
                }
                self.keys.insert(key.to_string());
                if CHANGES_DEPENDENTS.contains(&event.field) {
                    self.dependents_of.insert(key.to_string());
                }
                if event.field == ActivityField::Order {
                    self.children_of.insert(key.to_string());
                }
            }
            // Statuses, labels and teams change how every issue shows.
            // Projects and saved views change the sidebar.
            (
                None,
                EntityType::Team
                | EntityType::Status
                | EntityType::Label
                | EntityType::Project
                | EntityType::View,
            ) => self.catalog = true,
            // A document changes only the documents list (LLM-651).
            (None, EntityType::Document) => self.documents = true,
            _ => {}
        }
    }

    /// An issue the app must get a fresh copy of, with its text, even
    /// when a reload comes first.
    fn owe(&mut self, key: String) {
        self.owed.insert(key.clone());
        self.echoes.remove(&key);
        self.keys.insert(key);
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty()
            && self.owed.is_empty()
            && self.dependents_of.is_empty()
            && self.children_of.is_empty()
            && !self.catalog
            && !self.documents
            && !self.reload
    }

    /// Adds the work in `other`.
    fn merge(&mut self, other: Pending) {
        // A key stays an echo only when neither side has it for another
        // reason.
        let fresh =
            |p: &Pending| -> BTreeSet<String> { p.keys.difference(&p.echoes).cloned().collect() };
        let (mine, theirs) = (fresh(self), fresh(&other));
        self.echoes.extend(other.echoes);
        self.echoes
            .retain(|k| !mine.contains(k) && !theirs.contains(k));
        self.keys.extend(other.keys);
        self.owed.extend(other.owed);
        self.dependents_of.extend(other.dependents_of);
        self.children_of.extend(other.children_of);
        self.catalog |= other.catalog;
        self.documents |= other.documents;
        self.reload |= other.reload;
    }
}

/// Reads the events missed while offline, or dropped while the socket lagged,
/// into `pending`. Asks for a full reload when the gap is too old. Returns
/// the seq of the last event read, or `after` when there was none.
async fn catch_up(client: &Client, after: i64, pending: &mut Pending) -> Result<i64, String> {
    let mut q = ActivityQuery {
        after_seq: Some(after),
        issue: None,
        limit: None,
    };
    live::catch_up(client, &mut q, |caught| match caught {
        live::Caught::Pruned => {
            pending.reload = true;
            ControlFlow::Break(())
        }
        live::Caught::Event(event) => {
            pending.add(event, false);
            ControlFlow::Continue(())
        }
    })
    .await
    .map(|_stopped| q.after_seq.unwrap_or(after))
    .map_err(|e| e.to_string())
}

/// Tests: how many details, git runs, history and catalog reads the thread made, by
/// server URL, so parallel tests each count their own (LLM-650).
#[cfg(test)]
pub(crate) mod counts {
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Counts {
        /// Issue details read with `GET /v1/issues/<key>`.
        pub detail: u32,
        /// Git runs for the git panel.
        pub git: u32,
        /// History reads.
        pub history: u32,
        /// Whole catalog reads: teams, labels, projects, views, documents.
        pub catalog: u32,
        /// Reads of the documents list alone.
        pub documents: u32,
    }

    static COUNTS: Mutex<Option<HashMap<String, Counts>>> = Mutex::new(None);

    pub(super) fn bump(client: &llmtodo_client::Client, f: impl FnOnce(&mut Counts)) {
        if let Ok(mut all) = COUNTS.lock() {
            f(all
                .get_or_insert_with(Default::default)
                .entry(client.base_url().to_string())
                .or_default());
        }
    }

    /// The counts for the server at `url`, as `Client::base_url` names it.
    pub fn get(url: &str) -> Counts {
        COUNTS
            .lock()
            .ok()
            .and_then(|all| all.as_ref()?.get(url).copied())
            .unwrap_or_default()
    }
}

/// Sends what `pending` asks for. Work is removed only once it is done, so
/// a failure partway leaves the rest for the next connect.
async fn flush(
    client: &Client,
    pending: &mut Pending,
    open: &OpenTask,
    events: &Events,
    cache: Option<&std::path::Path>,
    project_writes: u64,
    answers: &Answers,
) -> Result<Flushed, String> {
    let mut done = Flushed {
        open_id: open.id,
        ..Default::default()
    };
    if pending.reload {
        snapshot(client, events, cache).await?;
        pending.reload = false;
        pending.catalog = false;
        pending.documents = false;
        // The snapshot settles every other key. The owed ones still need
        // their text, so they refresh below.
        pending.keys = pending.owed.clone();
        pending.echoes.clear();
        pending.dependents_of.clear();
        pending.children_of.clear();
    }
    if pending.catalog {
        catalog(client, events, project_writes).await?;
        pending.catalog = false;
        pending.documents = false;
    }
    if pending.documents {
        documents(client, events, project_writes).await?;
        pending.documents = false;
    }
    // An order change gives the parent's sub-issues new steps, depths and
    // open blockers. Each one then refreshes like a touched issue, and the
    // tasks that wait for it follow.
    while let Some(parent) = pending.children_of.first().cloned() {
        for key in children(client, &parent).await? {
            pending.echoes.remove(&key);
            pending.keys.insert(key.clone());
            pending.dependents_of.insert(key);
        }
        pending.children_of.remove(&parent);
    }
    if !pending.keys.is_empty() {
        let keys: Vec<String> = pending.keys.iter().cloned().collect();
        // The open task's detail came with the write's answer, so its echo
        // needs none (LLM-650).
        let echo = open
            .key
            .as_ref()
            .is_some_and(|k| pending.echoes.contains(k));
        let rows = refresh_rows(client, keys, open, echo, events, answers).await?;
        pending.keys.clear();
        pending.owed.clear();
        pending.echoes.clear();
        done.detail = rows.detail;
        done.again = rows.again;
        // Every event on an issue shows in its history, so the open task's
        // history follows each refresh of it, once per batch of events.
        if let Some(key) = rows.open_key {
            done.open_key = Some(key.clone());
            history(client, key, events).await;
        }
    }
    // One query covers every key, so a burst of fifty touched issues costs
    // what one does (LLM-648). The set clears only once the copies are sent.
    if !pending.dependents_of.is_empty() {
        let keys: Vec<String> = pending.dependents_of.iter().cloned().collect();
        let issues = dependents(client, keys).await?;
        if !issues.is_empty() {
            send(events, Event::Dependents(issues));
        }
        pending.dependents_of.clear();
    }
    Ok(done)
}

/// The keys of the live sub-issues of `parent`. An unknown key has none.
async fn children(client: &Client, parent: &str) -> Result<Vec<String>, String> {
    let query = IssueQuery {
        parent: Some(parent.to_string()),
        order: Some(IssueOrder::Id),
        ..Default::default()
    };
    match client.query_all(&query).await {
        Ok(issues) => Ok(issues.into_iter().map(|i| i.key.to_string()).collect()),
        Err(e) if fatal(&e) => Err(lost(e)),
        Err(_) => Ok(Vec::new()),
    }
}

/// Fresh copies of the tasks that wait for any of `keys`, and of the closed
/// tasks that any of them waits for through closed tasks. A change to a key
/// can move the depth of the first and the `has_open_dependents` of the
/// second (LLM-214). Unknown keys have none.
async fn dependents(client: &Client, keys: Vec<String>) -> Result<Vec<Issue>, String> {
    let query = IssueQuery {
        dependents_of: keys,
        ..Default::default()
    };
    match client.query_all(&query).await {
        Ok(issues) => Ok(issues),
        Err(e) if fatal(&e) => Err(lost(e)),
        Err(_) => Ok(Vec::new()),
    }
}

/// Sends the open issues first, so the list shows before the closed and
/// trashed issues load (LLM-347). Those follow as [`Event::SnapshotRest`].
/// Both reads start at once, and live events wait until both are sent.
/// A full load is saved to `cache`, when there is one (LLM-625).
async fn snapshot(
    client: &Client,
    events: &Events,
    cache: Option<&std::path::Path>,
) -> Result<(), String> {
    // ID order: a write between two pages never moves an issue across the
    // page edge. The app sorts the list itself. Descriptions stay out: they
    // are most of a snapshot's size, and the app fetches one when a task
    // opens.
    let by_id = IssueQuery {
        order: Some(IssueOrder::Id),
        ..Default::default()
    };
    let open = IssueQuery {
        filter: IssueFilter {
            open: true,
            ..Default::default()
        },
        ..by_id.clone()
    };
    // Open and closed together hold every live issue. An issue that opens
    // or closes between the two reads comes again with the live events.
    let closed = IssueQuery {
        filter: IssueFilter {
            status_types: vec![StatusType::Completed, StatusType::Canceled],
            ..Default::default()
        },
        ..by_id.clone()
    };
    let trash = IssueQuery {
        trashed: true,
        ..by_id
    };
    let open_questions = QuestionQuery::default();
    // The app shows how far the load got (LLM-470).
    let progress = Progress::default();
    progress.report(events);
    let first = async {
        let (catalog, issues, questions) = tokio::try_join!(
            catalog_data(client),
            query_counted(client, &open, 0, &progress, events),
            client.questions(&open_questions)
        )?;
        let snapshot = Snapshot {
            catalog,
            issues,
            questions,
        };
        // The open issues go to the app, and a copy waits for the rest
        // to make the cache.
        let saved = cache.map(|_| snapshot.clone());
        let mut loaded = snapshot.load();
        loaded.partial = true;
        let catalog = loaded.catalog.clone();
        send(events, Event::Snapshot(Box::new(loaded)));
        Ok((catalog, saved))
    };
    let rest = async {
        let (mut issues, trashed) = tokio::try_join!(
            query_counted(client, &closed, 1, &progress, events),
            query_counted(client, &trash, 2, &progress, events)
        )?;
        issues.extend(trashed);
        Ok(last_copy_of_each(issues, |i| i.key.to_string()))
    };
    let ((catalog, saved), rest) =
        tokio::try_join!(first, rest).map_err(|e: ClientError| e.to_string())?;
    let issues = rest
        .iter()
        .map(|i| crate::model::data::Issue::from_api(i, &catalog))
        .collect();
    if let (Some(path), Some(mut saved)) = (cache, saved) {
        saved.issues.extend(rest.iter().cloned());
        let path = path.to_path_buf();
        // A cache that fails to save only costs the next start its head
        // start.
        tokio::task::spawn_blocking(move || crate::model::cache::write(&path, saved));
    }
    send(
        events,
        Event::SnapshotRest(Box::new(Rest {
            issues,
            #[cfg(test)]
            raw: rest,
        })),
    );
    Ok(())
}

/// How many issues the first load has read, of how many. The open, the
/// closed and the trashed issues load at once, and each query counts its
/// own total on its first page.
#[derive(Default)]
struct Progress {
    loaded: std::sync::atomic::AtomicU64,
    totals: std::sync::Mutex<[Option<u64>; 3]>,
}

impl Progress {
    fn add(&self, slot: usize, items: usize, total: Option<u64>) {
        self.loaded
            .fetch_add(items as u64, std::sync::atomic::Ordering::Relaxed);
        if let Some(total) = total
            && let Ok(mut totals) = self.totals.lock()
        {
            totals[slot] = Some(total);
        }
    }

    /// Tells the app. The total is known once every query counted.
    fn report(&self, events: &Events) {
        let total = self
            .totals
            .lock()
            .ok()
            .and_then(|t| t.iter().copied().sum::<Option<u64>>());
        send(
            events,
            Event::Loading {
                loaded: self.loaded.load(std::sync::atomic::Ordering::Relaxed),
                total,
            },
        );
    }
}

/// Every page of `q`, like `query_all`, telling the app after each page.
async fn query_counted(
    client: &Client,
    q: &IssueQuery,
    slot: usize,
    progress: &Progress,
    events: &Events,
) -> llmtodo_client::Result<Vec<Issue>> {
    let mut q = IssueQuery {
        with_total: true,
        limit: Some(llmtodo_client::types::MAX_ISSUE_PAGE),
        cursor: None,
        ..q.clone()
    };
    let mut out = Vec::new();
    loop {
        let page = client.query(&q).await?;
        progress.add(slot, page.items.len(), page.total);
        progress.report(events);
        out.extend(page.items);
        match page.next_cursor {
            Some(cursor) => q.cursor = Some(cursor),
            None => return Ok(out),
        }
    }
}

async fn catalog_data(client: &Client) -> llmtodo_client::Result<CatalogData> {
    #[cfg(test)]
    counts::bump(client, |c| c.catalog += 1);
    let (teams, labels, projects, views, documents) = tokio::try_join!(
        client.teams(),
        client.labels(),
        client.projects(false),
        client.views(),
        client.documents(None, false, None),
    )?;
    remember_folders(client, &projects);
    let data = CatalogData {
        teams,
        labels,
        projects,
        views,
        documents,
        project_writes: 0,
    };
    remember_catalog(client, &data);
    Ok(data)
}

/// The catalog this process read last, by server URL. A change to
/// documents alone then reads only the documents (LLM-651).
static CATALOGS: std::sync::Mutex<Option<std::collections::HashMap<String, CatalogData>>> =
    std::sync::Mutex::new(None);

fn remember_catalog(client: &Client, data: &CatalogData) {
    if let Ok(mut all) = CATALOGS.lock() {
        all.get_or_insert_with(Default::default)
            .insert(client.base_url().to_string(), data.clone());
    }
}

fn known_catalog(client: &Client) -> Option<CatalogData> {
    let all = CATALOGS.lock().ok()?;
    all.as_ref()?.get(client.base_url()).cloned()
}

/// Sends the catalog with fresh documents. With no catalog read yet, it
/// reads the whole catalog.
async fn documents(client: &Client, events: &Events, project_writes: u64) -> Result<(), String> {
    let Some(mut data) = known_catalog(client) else {
        return catalog(client, events, project_writes).await;
    };
    #[cfg(test)]
    counts::bump(client, |c| c.documents += 1);
    data.documents = client
        .documents(None, false, None)
        .await
        .map_err(|e| e.to_string())?;
    remember_catalog(client, &data);
    data.project_writes = project_writes;
    send(events, Event::Catalog(Box::new(data)));
    Ok(())
}

/// Each project's local folder, by server URL and then project slug, from
/// the catalog this process read last. A live event on the open task then
/// finds the git panel's folder without a project read.
type Folders = std::collections::HashMap<String, std::collections::HashMap<String, Option<String>>>;
static FOLDERS: std::sync::Mutex<Option<Folders>> = std::sync::Mutex::new(None);

fn remember_folders(client: &Client, projects: &[Project]) {
    let folders = projects
        .iter()
        .map(|p| (p.slug.clone(), p.local_path.clone()))
        .collect();
    if let Ok(mut all) = FOLDERS.lock() {
        all.get_or_insert_with(Default::default)
            .insert(client.base_url().to_string(), folders);
    }
}

/// The folder [`remember_folders`] holds for `slug`: `Some(None)` for a
/// known project with no folder, `None` when the catalog does not name it.
fn known_folder(client: &Client, slug: &str) -> Option<Option<String>> {
    let all = FOLDERS.lock().ok()?;
    all.as_ref()?.get(client.base_url())?.get(slug).cloned()
}

/// Sends the catalog alone. The app maps the issues it holds again.
async fn catalog(client: &Client, events: &Events, project_writes: u64) -> Result<(), String> {
    let mut data = catalog_data(client).await.map_err(|e| e.to_string())?;
    data.project_writes = project_writes;
    send(events, Event::Catalog(Box::new(data)));
    Ok(())
}

/// Sends whether this machine is the primary copy. A server that cannot
/// say, such as one with a broken sync folder, counts as the primary: the
/// writes themselves still fail with the reason.
async fn primary(client: &Client, events: &Events) -> Result<(), String> {
    let event = match client.sync_status().await {
        Ok(status) => Event::Primary {
            primary: status.is_primary,
            holder: status
                .remote
                .and_then(|m| m.owner_host)
                .filter(|h| *h != status.host),
        },
        Err(e) if fatal(&e) => return Err(lost(e)),
        Err(_) => Event::Primary {
            primary: true,
            holder: None,
        },
    };
    send(events, event);
    Ok(())
}

/// Sends the IDs of the issues a saved view holds, or why it failed. One
/// request reads every ID and no full issue, so the refresh after each issue
/// change stays cheap on a large view.
async fn view_issues(client: &Client, name: String, events: &Events) -> Result<(), String> {
    let query = IssueQuery {
        view: Some(name.clone()),
        ..Default::default()
    };
    let event = match client.query_ids(&query).await {
        Ok(ids) => Event::ViewIssues { name, ids },
        Err(e) if fatal(&e) => return Err(lost(e)),
        Err(e) => Event::ViewFailed {
            name,
            message: e.to_string(),
        },
    };
    send(events, event);
    Ok(())
}

/// Keeps one copy of each key, the one fetched last, in the original order.
fn last_copy_of_each<T, K: std::hash::Hash + Eq>(items: Vec<T>, key: impl Fn(&T) -> K) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<T> = items
        .into_iter()
        .rev()
        .filter(|i| seen.insert(key(i)))
        .collect();
    out.reverse();
    out
}

/// The host name the CLI stores with claims and work sessions, so the app
/// reads commits only for sessions that ran on this machine.
pub(crate) fn local_host() -> Option<String> {
    llmtodo_client::identity::local_host()
}

/// The issue with its relations, reviews and git panel. The commits come
/// from each session's worktree, or from the project folder once a worktree
/// is gone. Git runs off the async runtime.
async fn full_detail(client: &Client, detail: IssueDetail) -> DetailParts {
    #[cfg(test)]
    counts::bump(client, |c| c.git += 1);
    let fallback = project_folder(client, &detail).await;
    let detail = with_commits(detail, fallback).await;
    detail_parts(detail)
}

/// The name of the image a write attaches.
fn image_of(write: &Write) -> Option<String> {
    match write {
        Write::AttachImage(image) => Some(image.name.clone()),
        _ => None,
    }
}

/// What the owner reads when an image did not reach the server. Its link is
/// already in the text, so the line says what to do with it.
fn image_refusal(key: &str, image: Option<&str>, why: &str) -> Option<String> {
    let image = image?;
    Some(format!(
        "Could not attach {image} to {key}: {why}. Delete its link and paste the image again"
    ))
}

/// How a copy goes to the app.
#[derive(Clone, Copy)]
enum Deliver {
    /// It is a write's answer, newer than any read before it.
    Written,
    /// It is a read that began at this tick. A write that answered since
    /// holds a newer copy, so it is dropped.
    Read(u64),
}

impl Deliver {
    /// Sends `event` about `key`. Returns whether it went.
    fn send(self, answers: &Answers, key: &str, events: &Events, event: Event) -> bool {
        match self {
            Deliver::Written => {
                answers.send_written([key], events, event);
                true
            }
            Deliver::Read(mark) => answers.send_read(key, mark, events, event),
        }
    }
}

fn detail_parts(detail: IssueDetail) -> DetailParts {
    DetailParts {
        issue: detail.issue,
        relations: detail.relations,
        reviews: detail.reviews,
        git: detail.git,
        sessions: detail.sessions,
        preview_build: detail.preview_build,
        attachments: detail.attachments,
    }
}

/// The folder the git panel reads once a session's worktree is gone:
/// `LLMTODO_PROJECT_DIR` for a development run, else the local folder the
/// CLI saved on the issue's project. The app's working folder never
/// counts: an app started from the Dock runs in `/`.
async fn project_folder(client: &Client, detail: &IssueDetail) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LLMTODO_PROJECT_DIR") {
        return Some(PathBuf::from(dir));
    }
    let slug = detail.issue.project.as_deref()?;
    let path = match known_folder(client, slug) {
        Some(known) => known?,
        // A project newer than the catalog, or none read yet.
        None => client.project(slug).await.ok()?.local_path?,
    };
    Some(PathBuf::from(path))
}

/// Fills in the commits of each session that ran on this machine, from its
/// worktree, or from `fallback` once the worktree is gone. Git runs off
/// the async runtime. A failed git run leaves the commits empty.
async fn with_commits(detail: IssueDetail, fallback: Option<PathBuf>) -> IssueDetail {
    let plain = detail.clone();
    tokio::task::spawn_blocking(move || {
        let mut detail = detail;
        llmtodo_client::git::fill_commits(
            &mut detail,
            local_host().as_deref(),
            fallback.as_deref(),
        );
        detail
    })
    .await
    .unwrap_or(plain)
}

/// Sends a fresh copy of one issue with its detail. An unknown key is
/// skipped. Returns false when a write answered while it read, so the copy
/// was not sent.
async fn refresh(
    client: &Client,
    key: &str,
    events: &Events,
    answers: &Answers,
    deliver: Deliver,
) -> Result<bool, String> {
    #[cfg(test)]
    counts::bump(client, |c| c.detail += 1);
    match client.issue(key).await {
        Ok(detail) => {
            let parts = full_detail(client, detail).await;
            Ok(deliver.send(answers, key, events, Event::IssueDetail(Box::new(parts))))
        }
        Err(e) if fatal(&e) => Err(lost(e)),
        Err(_) => Ok(true),
    }
}

/// Answers a `Fetch` on its own task (LLM-649). A write that answers while
/// the fetch reads holds a newer copy, so the fetch reads again rather
/// than send an older one after it. `slow` is a test's wait after the read.
async fn fetch(
    client: &Client,
    key: &str,
    events: &Events,
    answers: &Answers,
    slow: Duration,
) -> Result<(), String> {
    loop {
        let mark = answers.mark();
        #[cfg(test)]
        counts::bump(client, |c| c.detail += 1);
        let detail = match client.issue(key).await {
            Ok(detail) => detail,
            Err(e) if fatal(&e) => return Err(lost(e)),
            Err(_) => return Ok(()),
        };
        if !slow.is_zero() {
            tokio::time::sleep(slow).await;
        }
        let parts = full_detail(client, detail).await;
        if answers.send_read(key, mark, events, Event::IssueDetail(Box::new(parts))) {
            return Ok(());
        }
    }
}

/// What [`refresh_rows`] did.
#[derive(Default)]
struct Rows {
    /// The open task's key, when it was among the keys.
    open_key: Option<String>,
    /// It fetched the open task's detail.
    detail: bool,
    /// Keys a write answered while they were read. They were not sent.
    again: Vec<String>,
}

/// Sends fresh list copies of the issues `keys` name, live or trashed, in
/// one query each. They carry their text, so the inbox reads new questions.
/// The open task gets its full detail instead, and stays out of the query
/// once its key is known (LLM-650). `echo` says the open task's events are
/// only the echo of a write whose answer carried its detail, so it gets
/// none. Unknown keys are skipped.
async fn refresh_rows(
    client: &Client,
    mut keys: Vec<String>,
    open: &OpenTask,
    echo: bool,
    events: &Events,
    answers: &Answers,
) -> Result<Rows, String> {
    let mark = answers.mark();
    let mut out = Rows::default();
    if let Some(key) = &open.key
        && let Some(at) = keys.iter().position(|k| k == key)
    {
        keys.remove(at);
        out.open_key = Some(key.clone());
    }
    if !keys.is_empty() {
        let live = IssueQuery {
            keys,
            include_description: true,
            order: Some(IssueOrder::Id),
            ..Default::default()
        };
        let trash = IssueQuery {
            trashed: true,
            ..live.clone()
        };
        let (mut rows, trashed) =
            match tokio::try_join!(client.query_all(&live), client.query_all(&trash)) {
                Ok(found) => found,
                Err(e) if fatal(&e) => return Err(lost(e)),
                Err(_) => (Vec::new(), Vec::new()),
            };
        rows.extend(trashed);
        // The open task under a key the thread did not know, such as after
        // a move to another team.
        rows.retain(|issue| {
            let is_open = open.id.is_some() && Some(issue.id) == open.id;
            if is_open {
                out.open_key = Some(issue.key.to_string());
            }
            !is_open
        });
        out.again = answers.send_rows(rows, mark, events);
    }
    if let Some(key) = &out.open_key
        && !echo
    {
        out.detail = true;
        if !refresh(client, key, events, answers, Deliver::Read(mark)).await? {
            out.again.push(key.clone());
        }
    }
    Ok(out)
}

/// A short line for people when the server refuses a write for a reason the
/// app knows. The server's own message stays as it is, because agents read
/// it: for a refused review move it holds a CLI command and the Markdown
/// format.
pub(crate) fn refusal_summary(
    key: &str,
    status: Option<&str>,
    err: &ClientError,
) -> Option<String> {
    let ClientError::Api { detail, .. } = err else {
        return None;
    };
    if detail.details.get("reason").and_then(|r| r.as_str()) != Some("review_section_missing") {
        return None;
    }
    let missing: Vec<&str> = detail
        .details
        .get("missing")
        .and_then(|m| m.as_array())
        .map(|m| m.iter().filter_map(|h| h.as_str()).collect())
        .unwrap_or_default();
    let steps = missing
        .iter()
        .any(|h| h.eq_ignore_ascii_case(llmtodo_core::review::STEPS_HEADING));
    let checks = missing
        .iter()
        .any(|h| h.eq_ignore_ascii_case(llmtodo_core::review::CHECKS_HEADING));
    let needs = match (steps, checks) {
        (true, false) => "review steps",
        (false, true) => "review checks",
        _ => "review steps and checks",
    };
    let target = status.unwrap_or("a review status");
    Some(format!("{key} needs {needs} before {target}."))
}

/// Sends review answers on several tickets in one request (LLM-518), then
/// one done or failed event per ticket, as [`apply_write`] does for one.
///
/// Returns the open task's key when its detail went with the answer.
async fn apply_reviews(
    client: &Client,
    answers: Vec<(String, llmtodo_api_types::SubmitReview)>,
    open: &OpenTask,
    events: &Events,
    settled: &mut bool,
    clock: &Answers,
) -> Result<Option<String>, String> {
    use llmtodo_api_types::{ReviewItem, SubmitReviews};
    let keys: Vec<String> = answers.iter().map(|(k, _)| k.clone()).collect();
    let req = SubmitReviews {
        answers: answers
            .into_iter()
            .map(|(issue, review)| ReviewItem { issue, review })
            .collect(),
    };
    let outcomes = match client.submit_reviews(&req).await {
        Ok(outcomes) => outcomes,
        Err(err) => {
            let unreachable = fatal(&err);
            *settled = true;
            for key in &keys {
                send(
                    events,
                    Event::WriteFailed {
                        key: key.clone(),
                        kind: WriteKind::Review,
                        message: err.to_string(),
                        stale: false,
                        summary: None,
                    },
                );
            }
            if unreachable {
                return Err(err.to_string());
            }
            if err.code() == ErrorCode::NotPrimary {
                primary(client, events).await?;
            }
            return refresh_rows(client, keys, open, false, events, clock)
                .await
                .map(|_| None);
        }
    };
    *settled = true;
    let mut taken = Vec::new();
    let mut results = Vec::new();
    let mut refused = Vec::new();
    let mut open_key = None;
    for outcome in outcomes {
        match (outcome.result, outcome.error) {
            (Some(issue), _) => {
                if Some(issue.id) == open.id {
                    open_key = Some(issue.key.to_string());
                }
                results.push(Event::WriteDone {
                    key: outcome.issue,
                    kind: WriteKind::Review,
                    version: issue.description_version,
                });
                taken.push(issue);
            }
            (None, error) => {
                let message =
                    error.map_or_else(|| "the server sent no answer".to_string(), |e| e.message);
                results.push(Event::WriteFailed {
                    key: outcome.issue.clone(),
                    kind: WriteKind::Review,
                    message,
                    stale: false,
                    summary: None,
                });
                refused.push(outcome.issue);
            }
        }
    }
    // The fresh copies come before the done events, as for one write. Only
    // the open task needs its detail and a git run.
    if !taken.is_empty() {
        let written: Vec<String> = taken.iter().map(|i| i.key.to_string()).collect();
        clock.send_written(
            written.iter().map(String::as_str),
            events,
            Event::Issues(taken),
        );
    }
    if let Some(key) = &open_key {
        refresh(client, key, events, clock, Deliver::Written).await?;
    }
    for event in results {
        send(events, event);
    }
    // Undo the app's early change on each refused ticket.
    if !refused.is_empty() {
        refresh_rows(client, refused, open, false, events, clock).await?;
    }
    Ok(open_key)
}

/// Sends one write and its answer. Returns the open task's key when the
/// answer left the app with its whole detail, so the write's own live
/// events need not fetch it again (LLM-650).
#[allow(clippy::too_many_arguments)]
async fn apply_write(
    client: &Client,
    key: &str,
    write: Write,
    kind: WriteKind,
    open: &OpenTask,
    events: &Events,
    settled: &mut bool,
    answers: &Answers,
) -> Result<Option<String>, String> {
    // A failed order write undoes the app's early steps on every task in it.
    let mut undo = vec![key.to_string()];
    if let Write::SetOrder(order) = &write {
        undo.extend(order.steps.iter().flatten().map(ToString::to_string));
    }
    let status = match &write {
        Write::Update(update) => update.status.clone(),
        _ => None,
    };
    let image = image_of(&write);
    let mut detail = None;
    let mut keep = |d: IssueDetail| {
        let issue = d.issue.clone();
        detail = Some(d);
        issue
    };
    let result = match write {
        Write::Update(update) => client.update_issue(key, &update).await.map(&mut keep),
        Write::UndoAnswer { id } => client.undo_answer(key, &id).await.map(&mut keep),
        Write::Review(review) => client.submit_review(key, &review).await.map(&mut keep),
        Write::AddRelation(relation) => client.add_relation(key, &relation).await.map(&mut keep),
        Write::RemoveRelation(relation) => {
            client.remove_relation(key, &relation).await.map(&mut keep)
        }
        // The live order event refreshes the sub-issues.
        Write::SetOrder(order) => match client.set_order(key, &order).await {
            Ok(_) => client.issue(key).await.map(&mut keep),
            Err(err) => Err(err),
        },
        Write::AttachImage(image) => {
            let upload = llmtodo_client::upload_image(Some(image.name), &image.bytes);
            match client.attach_image(key, &upload).await {
                Ok(_) => client.issue(key).await.map(&mut keep),
                Err(err) => Err(err),
            }
        }
        Write::RemoveImage { id } => match client.detach(&id).await {
            Ok(_) => client.issue(key).await.map(&mut keep),
            Err(err) => Err(err),
        },
        Write::Trash => client.delete_issue(key).await,
        Write::Restore => client
            .restore_issue(key, &RestoreRequest::default())
            .await
            .map(&mut keep),
        // The owner frees a task an agent holds. Claims never time out, so
        // this is how a stale one ends.
        Write::Release => {
            client
                .release(
                    key,
                    &ReleaseRequest {
                        status: None,
                        force: true,
                    },
                )
                .await
        }
    };
    match result {
        Ok(issue) => {
            let version = issue.description_version;
            let is_open = open.id.is_some() && Some(issue.id) == open.id;
            let issue_key = issue.key.to_string();
            let written = [key, issue_key.as_str()];
            // Only the open task needs its detail and a git run. A Trash or
            // a Release changes no part of the detail, so the app keeps the
            // one it holds.
            let whole = match detail {
                Some(d) if is_open => {
                    let parts = full_detail(client, d).await;
                    answers.send_written(written, events, Event::IssueDetail(Box::new(parts)));
                    true
                }
                _ if matches!(kind, WriteKind::Trash | WriteKind::Release) => {
                    answers.send_written(written, events, Event::WriteRow(Box::new(issue)));
                    is_open
                }
                _ => {
                    answers.send_written(written, events, Event::Issue(Box::new(issue)));
                    false
                }
            };
            *settled = true;
            send(
                events,
                Event::WriteDone {
                    key: key.to_string(),
                    kind,
                    version,
                },
            );
            Ok(whole.then_some(issue_key))
        }
        Err(err) => {
            let unreachable = fatal(&err);
            *settled = true;
            send(
                events,
                Event::WriteFailed {
                    key: key.to_string(),
                    kind,
                    message: err.to_string(),
                    stale: err.code() == ErrorCode::StaleVersion,
                    summary: image_refusal(key, image.as_deref(), &err.to_string())
                        .or_else(|| refusal_summary(key, status.as_deref(), &err)),
                },
            );
            if unreachable {
                return Err(err.to_string());
            }
            if err.code() == ErrorCode::NotPrimary {
                primary(client, events).await?;
            }
            // Undo the app's early change with the server's copy.
            refresh_rows(client, undo, open, false, events, answers)
                .await
                .map(|_| None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_keeps_the_last_copy_of_a_repeated_issue() {
        let pages = vec![("LLM-1", 1), ("LLM-2", 1), ("LLM-1", 2), ("LLM-3", 1)];
        let kept = last_copy_of_each(pages, |p| p.0);
        assert_eq!(kept, [("LLM-2", 1), ("LLM-1", 2), ("LLM-3", 1)]);
    }

    /// LLM-650: a key stays an echo only while nothing but the app's own
    /// writes touched it.
    #[test]
    fn a_key_is_an_echo_only_when_only_echoes_touched_it() {
        let mut echo = Pending::default();
        echo.keys.insert("LLM-1".into());
        echo.echoes.insert("LLM-1".into());
        let mut other = echo.clone();
        other.merge(echo.clone());
        assert!(other.echoes.contains("LLM-1"));

        let mut fresh = Pending::default();
        fresh.keys.insert("LLM-1".into());
        let mut merged = echo.clone();
        merged.merge(fresh.clone());
        assert!(!merged.echoes.contains("LLM-1"));
        fresh.merge(echo.clone());
        assert!(!fresh.echoes.contains("LLM-1"));

        let mut owed = echo;
        owed.owe("LLM-1".into());
        assert!(owed.echoes.is_empty());
    }

    #[test]
    fn backoff_stays_quick_for_a_few_tries_and_then_slows_down() {
        let mut b = Backoff::default();
        // A server that is still starting is found quickly.
        for _ in 0..QUICK_TRIES {
            assert_eq!(b.next(false, false), FIRST_DELAY);
        }
        // With no server at all, the wait grows to the longest one and
        // stays there, instead of 4 tries a second forever.
        let waits: Vec<Duration> = (0..8).map(|_| b.next(false, false)).collect();
        assert_eq!(waits[0], FIRST_DELAY);
        assert_eq!(waits[1], FIRST_DELAY * 2);
        assert!(waits.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*waits.last().unwrap(), MAX_DELAY);
        // The first connect still starts over.
        assert_eq!(b.next(true, true), FIRST_DELAY);
    }

    fn server(reason: &str) -> Lost {
        Lost::Server(reason.into())
    }

    #[test]
    fn the_app_hears_an_offline_reason_once() {
        let mut state = State::default();
        assert!(state.offline(server("refused")).is_some());
        assert!(state.offline(server("refused")).is_none());
        assert!(state.offline(server("timed out")).is_some());
        // After a connect, the same reason counts as news again.
        state.connected = true;
        assert!(state.offline(server("timed out")).is_some());
        state.connected = false;
        assert!(state.offline(server("timed out")).is_none());
    }

    #[test]
    fn a_lost_database_is_not_an_offline_server() {
        let mut state = State::default();
        let lost = Lost::Database {
            host: Some("ep-calm.neon.tech/neondb".into()),
            reason: "timed out".into(),
        };
        match state.offline(lost.clone()) {
            Some(Event::DatabaseDown { host, reason }) => {
                assert_eq!(host.as_deref(), Some("ep-calm.neon.tech/neondb"));
                assert_eq!(reason, "timed out");
            }
            other => panic!("expected DatabaseDown, got {other:?}"),
        }
        assert!(state.offline(lost).is_none(), "once");
        assert_eq!(
            state.nothing_saved(),
            "the shared database is unreachable, so nothing was saved"
        );
        // The server going away is news.
        assert!(matches!(
            state.offline(server("refused")),
            Some(Event::Offline { .. })
        ));
        assert_eq!(
            state.nothing_saved(),
            "the server is offline, so nothing was saved"
        );
    }

    #[test]
    fn a_health_check_on_a_lost_shared_database_ends_the_session() {
        use llmtodo_api_types::{DatabaseBackend, DatabaseInfo, Health};
        let mut health = Health {
            version: "0".into(),
            pid: 1,
            data_dir: "/x".into(),
            schema_version: 1,
            is_primary: true,
            started_at: jiff::Timestamp::UNIX_EPOCH,
            database: DatabaseInfo {
                backend: DatabaseBackend::Postgres,
                host: Some("db.example.com/llmtodo".into()),
                round_trip_ms: 1.0,
                unreachable: None,
                sync: Default::default(),
            },
        };
        assert_eq!(Lost::from_health(&health), None);
        health.database.unreachable = Some("refused".into());
        assert_eq!(
            Lost::from_health(&health),
            Some(Lost::Database {
                host: Some("db.example.com/llmtodo".into()),
                reason: "refused".into()
            })
        );
        // The local file has no network to lose.
        health.database.backend = DatabaseBackend::Sqlite;
        assert_eq!(Lost::from_health(&health), None);
        let e = ClientError::database_unreachable(Some("db.example.com/llmtodo"), "refused");
        assert!(fatal(&e));
        assert_eq!(
            Lost::from_error(&e),
            Lost::Database {
                host: Some("db.example.com/llmtodo".into()),
                reason: "refused".into()
            }
        );
    }

    #[test]
    fn backoff_starts_over_after_a_connect() {
        let mut b = Backoff::default();
        // Before the first connect, retries stay quick.
        assert_eq!(b.next(false, false), FIRST_DELAY);
        assert_eq!(b.next(false, false), FIRST_DELAY);
        // Short drops after a connect double the wait.
        assert_eq!(b.next(true, true), FIRST_DELAY);
        for _ in 0..6 {
            b.next(false, true);
        }
        assert_eq!(b.next(false, true), MAX_DELAY);
        // A session that connects again resets it.
        assert_eq!(b.next(true, true), FIRST_DELAY);
        assert_eq!(b.next(false, true), FIRST_DELAY);
    }

    #[test]
    fn retries_start_one_server_until_a_connect() {
        let target = Target {
            data_dir: PathBuf::from("/nowhere"),
            spawn: Some(PathBuf::from("/bin/llmtodo")),
            upgrade_old_server: false,
            read_only: false,
            cache: false,
            slow_flush: Duration::ZERO,
            slow_fetch: Duration::ZERO,
        };
        let mut state = State::default();
        assert!(state.spawn(&target).is_some());
        assert!(state.spawn(&target).is_none());
        assert!(state.spawn(&target).is_none());
        // After a connect, a later crash may start a server again.
        state.spawned_at = None;
        assert!(state.spawn(&target).is_some());
    }

    #[test]
    fn a_read_only_target_never_starts_a_server() {
        let target = Target {
            data_dir: PathBuf::from("/nowhere"),
            spawn: Some(PathBuf::from("/bin/llmtodo")),
            upgrade_old_server: false,
            read_only: true,
            cache: false,
            slow_flush: Duration::ZERO,
            slow_fetch: Duration::ZERO,
        };
        assert!(State::default().spawn(&target).is_none());
    }

    /// LLM-916: only an app that starts the CLI in its own bundle replaces
    /// an older server. A `cargo run` app, a preview build and an app that
    /// falls back to the CLI on `PATH` leave the running server alone.
    #[test]
    fn only_the_bundle_cli_upgrades_an_old_server() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let touch = |p: &std::path::Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        let target = |exe: &std::path::Path, path: Option<&std::path::Path>| {
            Target::for_exe(
                root.join("data"),
                Some(exe),
                path.map(|p| p.as_os_str().to_owned()),
            )
        };

        // A bundle with the CLI in it.
        let macos = root.join("Applications/llmtodo.app/Contents/MacOS");
        touch(&macos.join("llmtodo-app"));
        touch(&macos.join("llmtodo"));
        let t = target(&macos.join("llmtodo-app"), None);
        assert_eq!(t.spawn, Some(macos.join("llmtodo")));
        assert!(t.upgrade_old_server);

        // A dev bundle from `scripts/bundle-macos`, opened from `target`.
        let dev = root.join("target/release/llmtodo.app/Contents/MacOS");
        touch(&dev.join("llmtodo-app"));
        touch(&dev.join("llmtodo"));
        let t = target(&dev.join("llmtodo-app"), None);
        assert_eq!(t.spawn, Some(dev.join("llmtodo")));
        assert!(!t.upgrade_old_server);

        // `cargo run`: the CLI sits beside the app, but in no bundle.
        let debug = root.join("target/debug");
        touch(&debug.join("llmtodo-app"));
        touch(&debug.join("llmtodo"));
        let t = target(&debug.join("llmtodo-app"), None);
        assert_eq!(t.spawn, Some(debug.join("llmtodo")));
        assert!(!t.upgrade_old_server);

        // A bundle without its CLI starts the one on `PATH`.
        let bare = root.join("Bare/Applications/llmtodo.app/Contents/MacOS");
        touch(&bare.join("llmtodo-app"));
        let t = target(&bare.join("llmtodo-app"), Some(&debug));
        assert_eq!(t.spawn, Some(debug.join("llmtodo")));
        assert!(!t.upgrade_old_server);

        // A bundle CLI that is a link to another CLI is not its own.
        let linked = root.join("Linked/Applications/llmtodo.app/Contents/MacOS");
        touch(&linked.join("llmtodo-app"));
        std::os::unix::fs::symlink(debug.join("llmtodo"), linked.join("llmtodo")).unwrap();
        assert!(!target(&linked.join("llmtodo-app"), None).upgrade_old_server);

        // No CLI at all.
        let t = target(&bare.join("llmtodo-app"), None);
        assert_eq!(t.spawn, None);
        assert!(!t.upgrade_old_server);
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    fn refused(details: serde_json::Value) -> ClientError {
        ClientError::Api {
            status: 422,
            detail: llmtodo_api_types::ErrorDetail {
                code: ErrorCode::Validation,
                message: "LLM-9 cannot move to a review status:\n\n+++ Review\n+++".into(),
                details,
            },
        }
    }

    #[test]
    fn a_refused_review_move_names_what_is_missing() {
        let both = refused(serde_json::json!({
            "reason": "review_section_missing",
            "missing": ["Steps to reproduce", "What to check"],
        }));
        assert_eq!(
            refusal_summary("LLM-9", Some("User review"), &both).as_deref(),
            Some("LLM-9 needs review steps and checks before User review.")
        );
        let checks = refused(serde_json::json!({
            "reason": "review_section_missing",
            "missing": ["What to check"],
        }));
        assert_eq!(
            refusal_summary("LLM-9", None, &checks).as_deref(),
            Some("LLM-9 needs review checks before a review status.")
        );
    }

    #[test]
    fn other_refusals_keep_the_server_message() {
        let other = refused(serde_json::json!({ "reason": "estimate_missing" }));
        assert_eq!(refusal_summary("LLM-9", Some("Done"), &other), None);
        assert_eq!(
            refusal_summary("LLM-9", None, &refused(serde_json::Value::Null)),
            None
        );
    }
}
