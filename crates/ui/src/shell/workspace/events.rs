//! How the workspace applies what the API thread hears.

use super::*;
use crate::model::pipeline::FailedSave;

/// The start of the status message while the server is offline.
const OFFLINE_PREFIX: &str = "Offline: ";

/// The start of the status message while the shared database is away.
const DATABASE_DOWN_PREFIX: &str = "Shared database unreachable";

/// The status message while the shared database is away, such as
/// `Shared database unreachable at ep-x.neon.tech/neondb: timed out. Retrying`.
pub(super) fn database_down_message(host: Option<&str>, reason: &str) -> String {
    match host {
        Some(host) => format!("{DATABASE_DOWN_PREFIX} at {host}: {reason}. Retrying"),
        None => format!("{DATABASE_DOWN_PREFIX}: {reason}. Retrying"),
    }
}

/// The status message while the app waits for its first connection.
pub(super) const CONNECTING_MESSAGE: &str = "Connecting to the llmtodo server";

impl Workspace {
    /// Applies one message from the API thread.
    pub fn apply_event(&mut self, event: backend::Event, cx: &mut Context<Self>) {
        // Any answer means the server, and its database, are awake.
        if !matches!(
            event,
            backend::Event::Offline { .. }
                | backend::Event::DatabaseDown { .. }
                | backend::Event::Cached(_)
        ) {
            let now = cx.background_executor().now();
            self.activity.answer(now);
        }
        match event {
            backend::Event::Connected { url, database } => {
                self.activity.set_shared(
                    database
                        .as_ref()
                        .is_some_and(|d| d.backend == llmtodo_api_types::DatabaseBackend::Postgres),
                );
                let sync = database.as_ref().map(|d| d.sync).unwrap_or_default();
                self.store.update(cx, |store, _| store.sync = sync);
                let view = self.settings_view.clone();
                cx.defer(move |cx| view.update(cx, |view, cx| view.set_database(database, cx)));
                self.store.update(cx, |store, _| {
                    store.touch_all();
                    store.server_url = Some(url.clone().into());
                });
                let url = url.trim_start_matches("http://").to_string();
                // The right side of the status bar shows "Live · url", so
                // the left side says nothing. The connection clears the
                // start-up and offline messages.
                if self.message == CONNECTING_MESSAGE
                    || self.message.starts_with(OFFLINE_PREFIX)
                    || self.message.starts_with(DATABASE_DOWN_PREFIX)
                {
                    self.message = SharedString::default();
                }
                self.set_connection(Connection::Online(url.into()), cx);
                self.probe_trackers(cx);
            }
            backend::Event::Teams { data_dir, teams } => self.on_teams(data_dir, teams, cx),
            backend::Event::Sync(sync) => self.store.update(cx, |store, cx| {
                store.touch_all();
                store.sync = sync;
                cx.notify();
            }),
            backend::Event::Offline { reason } => {
                self.message = format!("{OFFLINE_PREFIX}{reason}. Retrying").into();
                self.set_connection(Connection::Offline(reason.into()), cx);
                self.activity.offline();
                self.set_loading(None, cx);
            }
            backend::Event::DatabaseDown { host, reason } => {
                self.message = database_down_message(host.as_deref(), &reason).into();
                self.set_connection(
                    Connection::DatabaseDown {
                        host: host.map(Into::into),
                        reason: reason.into(),
                    },
                    cx,
                );
                self.activity.offline();
                self.set_loading(None, cx);
            }
            backend::Event::Loading { loaded, total } => {
                let now = cx.background_executor().now();
                self.activity.loading(loaded, total, now);
                self.set_loading(Some((loaded, total)), cx);
            }
            backend::Event::Cached(cached) => self.on_cached(*cached, cx),
            backend::Event::Snapshot(snapshot) => {
                // The live data replaces the cache, and edits work again.
                // The list fades back in from now.
                self.live_loaded = true;
                let now = cx.background_executor().now();
                self.store.update(cx, |store, _| {
                    if store.cached {
                        store.refreshed_at = Some(now);
                    }
                    store.cached = false;
                });
                // The API thread already mapped the issues.
                let backend::Loaded {
                    catalog,
                    issues,
                    questions,
                    partial,
                    ..
                } = *snapshot;
                // Open questions sit on open issues only, so a partial
                // snapshot holds every one.
                self.load_questions(&issues, &questions, cx);
                if partial {
                    self.load_open(catalog, issues, cx);
                } else {
                    self.load(catalog, issues, cx);
                    self.activity.loaded();
                    self.set_loading(None, cx);
                }
                self.loaded_tracker(cx);
            }
            backend::Event::SnapshotRest(rest) => {
                self.activity.loaded();
                self.set_loading(None, cx);
                // None after a tracker switch: the rest is the old one's.
                if self.partial_snapshot.is_some() {
                    self.load_rest(rest.issues, cx);
                    self.loaded_tracker(cx);
                }
            }
            // A read from before the app's latest project write would
            // undo the move or color the sidebar already shows. The write's
            // own events bring a fresh one.
            backend::Event::Catalog(data)
                if self
                    .backend
                    .as_ref()
                    .is_some_and(|b| data.project_writes < b.project_writes()) => {}
            backend::Event::Catalog(data) => self.apply_catalog(data.catalog(), cx),
            backend::Event::Issue(issue) => self.receive_rows(vec![*issue], cx),
            // A Trash or a Release: the detail the store holds stays
            // current, so the open task asks for no fetch (LLM-650).
            backend::Event::WriteRow(issue) => {
                let issue = Issue::from_api(&issue, &self.store.read(cx).catalog);
                self.receive_issue(issue, cx);
            }
            backend::Event::Issues(issues) => self.receive_rows(issues, cx),
            backend::Event::IssueDetail(parts) => {
                let backend::DetailParts {
                    issue,
                    relations,
                    reviews,
                    git,
                    sessions,
                    preview_build,
                    attachments,
                } = *parts;
                let issue = Issue::from_api(&issue, &self.store.read(cx).catalog);
                let id = issue.id;
                self.store.update(cx, |store, cx| {
                    store.set_detail(id, relations, reviews, git, sessions);
                    store.set_preview_build(id, preview_build);
                    store.set_attachments(id, attachments);
                    cx.notify();
                });
                self.receive_issue(issue, cx);
                // The API thread sends the open task's history itself,
                // after the live events that change it.
                self.show_sessions(cx);
            }
            backend::Event::ViewIssues { name, ids } => self.on_view_issues(name, ids, cx),
            backend::Event::ViewSaved { name } => self.on_view_saved(name, cx),
            backend::Event::ViewDeleted { name } => self.on_view_deleted(name, cx),
            backend::Event::History { key, history } => self.on_history(key, history, cx),
            backend::Event::Document(doc) => {
                self.doc_view.update(cx, |view, cx| view.set_doc(*doc, cx));
            }
            backend::Event::DocumentSaved(doc) => self.on_document_saved(doc, cx),
            backend::Event::DocumentFailed { id, message, stale } => {
                self.on_document_failed(id, message, stale, cx)
            }
            backend::Event::Primary { primary, holder } => {
                let was = self.not_primary.is_some();
                self.not_primary = (!primary).then(|| holder.map(Into::into));
                if was && primary {
                    self.message = "This machine is the primary copy again".into();
                }
            }
            backend::Event::Created { id, key } => {
                self.message = format!("Created {key}").into();
                self.select_created(id, &key, cx);
            }
            backend::Event::CreateFailed { title, message } => {
                self.message = format!("Could not create \"{title}\": {message}").into();
            }
            backend::Event::ProjectFailed { slug, message } => {
                self.message = format!("Project {slug}: {message}").into();
            }
            backend::Event::ViewFailed { name, message } => {
                self.message = format!("View {name}: {message}").into();
            }
            backend::Event::Dependents(issues) => {
                // A new `has_open_dependents` can hide or show a closed task.
                let held = self.store.update(cx, |store, cx| {
                    let mut held = false;
                    for api in &issues {
                        store.modify(api.id, |issue| {
                            held |= issue.has_open_dependents != api.has_open_dependents;
                            issue.depth = api.depth;
                            issue.open_blockers = crate::model::data::Blocker::from_api(api);
                            issue.has_open_dependents = api.has_open_dependents;
                        });
                    }
                    cx.notify();
                    held
                });
                if held {
                    self.list_do(cx, |list, cx| list.refilter(cx));
                }
            }
            backend::Event::WriteDone { key, kind, version } => {
                self.on_write_done(key, kind, version, cx)
            }
            backend::Event::WriteFailed {
                key,
                kind,
                message,
                stale,
                summary,
            } => self.on_write_failed(key, kind, message, stale, summary, cx),
        }
        self.sync_activity(cx);
        cx.notify();
    }

    /// LLM-625: the last run's data, shown while the app connects. It
    /// loads only into an empty store, before any live snapshot.
    fn on_cached(&mut self, cached: backend::Loaded, cx: &mut Context<Self>) {
        if self.live_loaded || !self.store.read(cx).is_empty() {
            return;
        }
        let backend::Loaded {
            catalog,
            issues,
            questions,
            ..
        } = cached;
        // Marked first, so the load keeps what the cache lacks.
        self.store.update(cx, |store, _| store.cached = true);
        self.load_questions(&issues, &questions, cx);
        self.load(catalog, issues, cx);
        self.loaded_tracker(cx);
    }

    /// Starts over for a new connection: the app waits for its server.
    pub(super) fn start_activity(&mut self, cx: &mut Context<Self>) {
        let data_dir = {
            let store = self.store.read(cx);
            store
                .trackers
                .get(store.tracker)
                .map(|t| t.data_dir.clone())
        };
        let shared = match (&self.shared_dir, data_dir) {
            (Some(shared), Some(open)) => *shared == open,
            (Some(_), None) => true,
            (None, _) => false,
        };
        self.activity = Default::default();
        self.activity.set_shared(shared);
        let now = cx.background_executor().now();
        self.activity.connecting(now);
        self.set_loading(None, cx);
        self.sync_activity(cx);
    }

    /// Names the data folder whose tracker uses the shared database, from
    /// the config, so the first connect can say the database is waking.
    pub fn set_shared_dir(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        self.shared_dir = dir;
        if self.backend.is_some() {
            self.start_activity(cx);
        }
    }

    /// The first load's progress for the empty list. Only the empty list
    /// shows it, so only then does a change redraw the rows.
    fn set_loading(&mut self, loading: Option<(u64, Option<u64>)>, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            if store.loading == loading {
                return;
            }
            let shows = store.is_empty() || loading.is_none() || store.loading.is_none();
            store.loading = loading;
            if shows {
                store.touch_all();
                cx.notify();
            }
        });
    }

    /// Marks the rows whose writes waited past the delay, and draws again
    /// when the next wait reaches it.
    pub(super) fn sync_activity(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let slow: Vec<IssueId> = self.activity.slow_writes(now).collect();
        let slow_connect = self.activity.slow_connect(now);
        self.store.update(cx, |store, cx| {
            let before = store.revision();
            store.set_saving(slow);
            if store.slow_connect != slow_connect {
                store.slow_connect = slow_connect;
                store.touch_all();
            }
            if store.revision() != before {
                cx.notify();
            }
        });
        if self.activity_timer.is_some() {
            return;
        }
        let Some(wait) = self.activity.next_change(now) else {
            return;
        };
        self.activity_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                this.activity_timer = None;
                this.sync_activity(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Puts in list copies of issues. They carry no detail, so the detail
    /// the store holds for them may be old now.
    fn receive_rows(&mut self, rows: Vec<llmtodo_client::types::Issue>, cx: &mut Context<Self>) {
        let issues: Vec<Issue> = {
            let catalog = &self.store.read(cx).catalog;
            rows.iter().map(|i| Issue::from_api(i, catalog)).collect()
        };
        self.store.update(cx, |store, _| {
            for issue in &issues {
                store.mark_detail_stale(issue.id);
            }
        });
        for issue in issues {
            self.receive_issue(issue, cx);
        }
    }

    /// Shows the open task's agent sessions, once a fetch brought them.
    pub(super) fn show_sessions(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.history_for else {
            return;
        };
        let Some(sessions) = self.store.read(cx).sessions(id) else {
            return;
        };
        let costs = crate::task::history::cost_breakdown(sessions);
        let sessions = crate::task::history::sessions_markdown(sessions);
        self.task.update(cx, |task, cx| {
            task.set_sessions(id, sessions, costs, cx);
        });
    }

    /// An answer about another tracker's teams.
    fn on_teams(&mut self, data_dir: PathBuf, teams: Option<Vec<String>>, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.touch_all();
            let open = store.tracker;
            for (ix, tracker) in store.trackers.iter_mut().enumerate() {
                // The open tracker's teams come from its snapshot.
                if ix != open && tracker.data_dir == data_dir {
                    tracker.teams = teams
                        .clone()
                        .map(|t| t.into_iter().map(SharedString::from).collect());
                }
            }
            cx.notify();
        });
    }

    /// Stores which issues a saved view holds, when that view is open.
    fn on_view_issues(&mut self, name: String, ids: Vec<IssueId>, cx: &mut Context<Self>) {
        let name: SharedString = name.into();
        if self.list.read(cx).scope == Scope::View(name.clone()) {
            self.store.update(cx, |store, cx| {
                store.touch_all();
                store.view = Some(ViewMembers {
                    name,
                    ids: ids.into_iter().collect(),
                });
                cx.notify();
            });
            if std::mem::take(&mut self.check_view_task) {
                let scope = self.list.read(cx).scope.clone();
                self.close_task_outside(&scope, cx);
            }
            self.list_do(cx, |list, cx| list.refilter(cx));
        }
    }

    /// The server saved a view: list it and show it.
    fn on_view_saved(&mut self, name: String, cx: &mut Context<Self>) {
        let name: SharedString = name.into();
        self.store.update(cx, |store, cx| {
            cx.notify();
            store.touch_all();
            let views = &mut store.catalog.views;
            if !views.iter().any(|v| v.key == name) {
                views.push(crate::model::data::Place {
                    key: name.clone(),
                    name: name.clone(),
                });
                views.sort_by_key(|v| v.name.to_lowercase());
            }
        });
        self.rebuild_commands(cx);
        self.set_scope(Scope::View(name.clone()), cx);
        self.message = format!("Saved the view {name}").into();
    }

    /// The server deleted a view. The list leaves it when it was open.
    fn on_view_deleted(&mut self, name: String, cx: &mut Context<Self>) {
        let name: SharedString = name.into();
        self.store.update(cx, |store, cx| {
            cx.notify();
            store.touch_all();
            store.catalog.views.retain(|v| v.key != name);
        });
        self.rebuild_commands(cx);
        if self.list.read(cx).scope == Scope::View(name.clone()) {
            self.set_scope(Scope::All, cx);
        }
        self.message = format!("Deleted the view {name}").into();
    }

    /// Shows a task's history, when that task is still the open one.
    fn on_history(
        &mut self,
        key: String,
        history: Box<llmtodo_client::types::History>,
        cx: &mut Context<Self>,
    ) {
        let id = self.store.read(cx).by_key(&key).map(|i| i.id);
        if let Some(id) = id
            && Some(id) == self.history_for
        {
            let activity = crate::task::history::activity_markdown(&history);
            self.task
                .update(cx, |task, cx| task.set_activity(id, activity, cx));
        }
    }

    /// The server saved a document.
    fn on_document_saved(
        &mut self,
        doc: Box<llmtodo_client::types::Document>,
        cx: &mut Context<Self>,
    ) {
        let title = doc.title.clone();
        let version = doc.version;
        self.doc_draft = None;
        self.doc_stale = false;
        self.doc_view.update(cx, |view, cx| {
            if view.editing {
                view.base = version;
            }
            view.set_doc(*doc, cx);
        });
        self.message = format!("Saved {title}").into();
    }

    /// The server refused a document save, or the save failed.
    fn on_document_failed(
        &mut self,
        id: llmtodo_core::DocumentId,
        message: String,
        stale: bool,
        cx: &mut Context<Self>,
    ) {
        let open = self.doc_view.read(cx).open == Some(id);
        self.doc_stale |= stale;
        self.message = if stale {
            "The document changed on the server while you edited it, so your text was not saved. \
             It is kept: press e to get it back, then :w! to overwrite the other version"
                .to_string()
        } else {
            format!("Document: {message}")
        }
        .into();
        if open && stale {
            // Show the server's text in the preview; E brings the
            // owner's text back.
            self.request(backend::Request::Document { id });
        }
    }

    /// A write reached the server. A description save moves the versions
    /// that later saves build on, and sends the save queued behind it.
    fn on_write_done(
        &mut self,
        key: String,
        kind: WriteKind,
        version: i64,
        cx: &mut Context<Self>,
    ) {
        let key: SharedString = key.into();
        self.write_returned(&key, cx);
        if kind == WriteKind::UndoAnswer {
            self.undo_answer_done(&key, cx);
        }
        if kind == WriteKind::Answer {
            self.answers.update(cx, |a, _| a.taken(&key));
        }
        if kind == WriteKind::Review {
            self.review_done(&key, cx);
        }
        if kind == WriteKind::AttachImage {
            self.message = format!("Attached the image to {key}").into();
        }
        if kind == WriteKind::Description {
            let id = self.store.read(cx).by_key(&key).map(|i| i.id);
            let saved = self.pipeline.description_saved(&key, id, version);
            self.external.saved(&key, saved.sent.as_deref(), version);
            if let Some(next) = saved.next
                && let Some(id) = id
            {
                self.send_description(id, next.text, version, next.force, cx);
            }
        }
    }

    /// A write failed. A failed description save keeps the owner's text.
    /// A `summary` from the backend replaces the server's message.
    fn on_write_failed(
        &mut self,
        key: String,
        kind: WriteKind,
        message: String,
        stale: bool,
        summary: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key: SharedString = key.into();
        self.write_returned(&key, cx);
        match kind {
            WriteKind::UndoAnswer => {
                self.undoing = None;
                self.message = format!("Could not undo: {message}").into();
                return;
            }
            WriteKind::Answer => {
                self.drop_answer_undo_for(&key, cx);
                // The typed text comes back to its field, with the reason.
                let error = format!("Could not answer: {message}").into();
                self.answers.update(cx, |a, cx| a.refused(&key, error, cx));
            }
            WriteKind::Review => {
                self.review_failed(&key, message, cx);
                return;
            }
            _ => {}
        }
        let outcome = if kind == WriteKind::Description {
            self.pipeline.description_failed(&key, stale)
        } else {
            FailedSave::NothingKept
        };
        match outcome {
            FailedSave::NewerTextKept => {
                self.message = format!(
                    "Could not save {key}: {message}. \
                     Your latest text is kept: press e after the claim ends"
                )
                .into();
            }
            FailedSave::Conflict => {
                // The backend fetches the server's copy after a
                // refused write. An open editor on this task turns
                // into the conflict view, with that copy beside it.
                let open_here = self.task.read(cx).editing()
                    && self
                        .detail(cx)
                        .and_then(|d| self.store.read(cx).get(d.issue))
                        .is_some_and(|i| i.key == key);
                self.message = if open_here {
                    self.task.update(cx, |task, cx| task.set_conflict(true, cx));
                    conflict_help(&key)
                } else {
                    format!(
                        "{key} changed on the server while you edited it, so your text was not saved. \
                         It is kept: press e to compare both versions"
                    )
                }
                .into();
            }
            FailedSave::TextKept => {
                self.message = format!(
                    "Could not save {key}: {message}. \
                     Your text is kept: press e to get it back, then :w to try again"
                )
                .into();
            }
            FailedSave::NothingKept => {
                self.message = summary
                    .unwrap_or_else(|| format!("Could not save {key}: {message}"))
                    .into();
            }
        }
    }

    /// Puts in the server's open questions for a snapshot of `issues`.
    /// Issues with writes on their way keep the questions the app shows.
    fn load_questions(
        &mut self,
        issues: &[Issue],
        entries: &[llmtodo_client::types::QuestionEntry],
        cx: &mut Context<Self>,
    ) {
        let ids: std::collections::HashMap<String, IssueId> =
            issues.iter().map(|i| (i.key.to_string(), i.id)).collect();
        let mut list: std::collections::HashMap<IssueId, Vec<llmtodo_core::Question>> =
            Default::default();
        for e in entries {
            if let Some(id) = ids.get(&e.key.to_string()) {
                list.entry(*id).or_default().push(e.question.clone());
            }
        }
        let pipeline = &self.pipeline;
        self.store.update(cx, |store, cx| {
            cx.notify();
            store.set_open_questions(list, |id| pipeline.has_writes(id));
        });
    }
}
