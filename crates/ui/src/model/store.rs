//! The issues the app holds, keyed by their stable ID, plus the catalog and
//! the connection state. The list, the task view and the workspace all read
//! this one copy. Only the workspace writes it.
//!
//! Nothing outside this file holds a position in the issue list. Rows,
//! menus, drags and the open task hold an `IssueId`, so a snapshot that
//! reorders the issues, or a team move that changes a key, cannot point
//! them at another issue.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_shared_string::SharedString;

use llmtodo_api_types::{IssueGit, Relation, ReviewAnswer, WorkSession};
use llmtodo_core::Question;

use crate::model::data::{Catalog, Issue, IssueId, Renames};
use crate::model::scope::ViewMembers;
use crate::model::trackers::Tracker;

/// Whether the app talks to a server, and how that is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    /// No server: tests on demo data. Writes stay in memory.
    #[cfg_attr(not(test), allow(dead_code))]
    Local,
    Connecting,
    Online(SharedString),
    Offline(SharedString),
    /// The server answers, but cannot reach its shared database (LLM-470):
    /// its host when known, and the reason.
    DatabaseDown {
        host: Option<SharedString>,
        reason: SharedString,
    },
}

pub struct IssueStore {
    /// In the order the server sent them. The list sorts its own copy of
    /// the IDs, so this order only breaks ties. The list and each issue are
    /// shared, so `snapshot` costs one counter bump and a background task
    /// can read the copy it took while the store changes. The first write
    /// while a snapshot is alive copies the list (LLM-350).
    issues: Arc<Vec<Arc<Issue>>>,
    index: HashMap<IssueId, usize>,
    /// Each issue's ID by its key, so `by_key` is one lookup. The preview
    /// asks it once for each issue key in the text.
    keys: HashMap<SharedString, IssueId>,
    /// Counts up whenever the set of keys changes. A view that turned issue
    /// keys into links keeps its text until this changes.
    keys_revision: u64,
    /// The counts the status bar and the sidebar show, kept up to date on
    /// every write, so a render does not scan the issues.
    tally: Tally,
    /// The git panel per issue. Only a single-issue fetch carries it, so a
    /// snapshot keeps what is here.
    git: HashMap<IssueId, Arc<IssueGit>>,
    /// The relations per issue, for the dependency section. Like the git
    /// panel, only a single-issue fetch carries them.
    relations: HashMap<IssueId, Vec<Relation>>,
    /// The open owner questions per issue, for the inbox. They come from
    /// the server's question list, and from the text whenever the app holds
    /// it. An answer the server has not confirmed yet is already gone.
    questions: HashMap<IssueId, Vec<Question>>,
    /// The review answers per issue. Like the git panel, only a
    /// single-issue fetch carries them.
    reviews: HashMap<IssueId, Vec<ReviewAnswer>>,
    /// Issues whose git panel, relations or reviews may be old: a list copy
    /// came after them. Only the open task gets its detail on live events,
    /// so a task that opens again fetches it when it is here.
    stale_detail: std::collections::HashSet<IssueId>,
    /// The agent sessions per issue, with their commits. Like the git
    /// panel, only a single-issue fetch carries them.
    sessions: HashMap<IssueId, Vec<WorkSession>>,
    /// The preview build per issue, for Try it (LLM-591). Only a
    /// single-issue fetch carries it.
    preview_builds: HashMap<IssueId, llmtodo_api_types::PreviewBuild>,
    /// The images attached to each issue a fetch brought (LLM-976).
    images: HashMap<IssueId, Arc<[llmtodo_api_types::Attachment]>>,
    pub catalog: Catalog,
    pub connection: Connection,
    /// Offline mode on a shared database: offline, syncing, and the changes
    /// that wait (LLM-471).
    pub sync: llmtodo_api_types::SyncState,
    /// The issues of the saved view the list shows, as the server sent
    /// them last.
    pub view: Option<ViewMembers>,
    /// The server's base URL, such as `http://127.0.0.1:7878`, once it
    /// connected. The preview loads stored files from it.
    pub server_url: Option<SharedString>,
    /// The issues whose writes waited long enough to show (LLM-470).
    saving: std::collections::HashSet<IssueId>,
    /// How far the first load got: issues read, and of how many once the
    /// server counted them. `None` once it is done.
    pub loading: Option<(u64, Option<u64>)>,
    /// The app has connected for a second or more without an answer. The
    /// empty list shows a loader then.
    pub slow_connect: bool,
    /// LLM-625: the issues and the catalog are the cache from the last
    /// run, until the live load replaces them. The list shows them dimmed,
    /// and edits wait.
    pub cached: bool,
    /// When the live load replaced the cache. The list fades back in from
    /// then.
    pub refreshed_at: Option<std::time::Instant>,
    /// The trackers the sidebar lists, and which one is open. The workspace
    /// switches between them.
    pub trackers: Vec<Tracker>,
    pub tracker: usize,
    /// Counts up on every recorded change (LLM-345).
    revision: u64,
    /// The latest changes, oldest first: the revision each one made, and
    /// the issue it touched, or None for a change to everything.
    changes: std::collections::VecDeque<(u64, Option<IssueId>)>,
}

/// How many changes the store remembers. A view that saw none of them
/// redraws in full.
const CHANGES_KEPT: usize = 256;

/// What changed in the store since a view last looked (LLM-345). A view
/// that shows only some issues redraws only when one of them changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreChange {
    /// Anything may have changed: the catalog, the connection, the whole
    /// list, or a write the store did not record.
    Everything,
    /// Only these issues, or their detail, changed.
    Issues(std::collections::HashSet<IssueId>),
}

impl StoreChange {
    /// Whether the change may touch any of `ids`.
    pub fn touches(&self, ids: impl IntoIterator<Item = IssueId>) -> bool {
        match self {
            Self::Everything => true,
            Self::Issues(changed) => ids.into_iter().any(|id| changed.contains(&id)),
        }
    }
}

/// Counts over the issues that are not in the Trash.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    /// Issues with a claim.
    claims: usize,
    /// Open questions on issues that are not closed.
    questions: usize,
}

impl Tally {
    fn of(issue: &Issue) -> Self {
        if issue.deleted {
            return Self::default();
        }
        Self {
            claims: usize::from(issue.claim.is_some()),
            questions: if issue.status.is_closed() {
                0
            } else {
                issue.open_questions as usize
            },
        }
    }

    fn add(&mut self, other: Self) {
        self.claims += other.claims;
        self.questions += other.questions;
    }

    fn remove(&mut self, other: Self) {
        self.claims -= other.claims;
        self.questions -= other.questions;
    }
}

impl Default for IssueStore {
    fn default() -> Self {
        Self::new()
    }
}

impl IssueStore {
    /// The open tracker, when the app knows more than one.
    pub fn open_tracker(&self) -> Option<&Tracker> {
        (self.trackers.len() > 1)
            .then(|| self.trackers.get(self.tracker))
            .flatten()
    }

    pub fn new() -> Self {
        Self {
            issues: Arc::default(),
            index: HashMap::new(),
            keys: HashMap::new(),
            keys_revision: 0,
            tally: Tally::default(),
            git: HashMap::new(),
            relations: HashMap::new(),
            questions: HashMap::new(),
            reviews: HashMap::new(),
            stale_detail: Default::default(),
            sessions: HashMap::new(),
            preview_builds: HashMap::new(),
            images: HashMap::new(),
            catalog: Catalog::default(),
            connection: Connection::Connecting,
            sync: Default::default(),
            view: None,
            server_url: None,
            saving: Default::default(),
            loading: None,
            slow_connect: false,
            cached: false,
            refreshed_at: None,
            trackers: Vec::new(),
            tracker: 0,
            revision: 0,
            changes: Default::default(),
        }
    }

    /// Counts up on every recorded change. A view caches what it computed
    /// from the store by this number.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// What changed after revision `seen`. Every write to a public field,
    /// such as the catalog, the connection or the view, must call
    /// [`Self::touch_all`]. A notify with no recorded change counts as a
    /// change to everything, so a write that forgets still redraws.
    pub fn changes_since(&self, seen: u64) -> StoreChange {
        if seen >= self.revision {
            return StoreChange::Everything;
        }
        // The change right after `seen` must still be here.
        if self.changes.front().is_none_or(|(rev, _)| *rev > seen + 1) {
            return StoreChange::Everything;
        }
        let mut ids = std::collections::HashSet::new();
        for (rev, id) in self.changes.iter().rev() {
            if *rev <= seen {
                break;
            }
            match id {
                Some(id) => {
                    ids.insert(*id);
                }
                None => return StoreChange::Everything,
            }
        }
        StoreChange::Issues(ids)
    }

    /// Whether the row of `id` shows that its writes are saving.
    pub fn is_saving(&self, id: IssueId) -> bool {
        self.saving.contains(&id)
    }

    /// Sets which rows show that they are saving. Only the rows that change
    /// redraw.
    pub fn set_saving(&mut self, ids: impl IntoIterator<Item = IssueId>) {
        let ids: std::collections::HashSet<IssueId> = ids.into_iter().collect();
        if ids == self.saving {
            return;
        }
        let changed: Vec<IssueId> = ids.symmetric_difference(&self.saving).copied().collect();
        self.saving = ids;
        for id in changed {
            self.note(Some(id));
        }
    }

    /// Records a change to everything: the catalog, the connection, the
    /// trackers, the view or the server address.
    pub fn touch_all(&mut self) {
        self.note(None);
    }

    fn note(&mut self, id: Option<IssueId>) {
        self.revision += 1;
        self.changes.push_back((self.revision, id));
        if self.changes.len() > CHANGES_KEPT {
            self.changes.pop_front();
        }
    }

    pub fn get(&self, id: IssueId) -> Option<&Issue> {
        self.index.get(&id).map(|&ix| &*self.issues[ix])
    }

    /// A shared copy of one issue. It costs one counter bump.
    pub fn get_shared(&self, id: IssueId) -> Option<Arc<Issue>> {
        self.index.get(&id).map(|&ix| self.issues[ix].clone())
    }

    /// Changes one issue in place. Returns None when the store lacks it.
    /// New text counts as held text, and its questions replace the old.
    pub fn modify<R>(&mut self, id: IssueId, f: impl FnOnce(&mut Issue) -> R) -> Option<R> {
        let ix = *self.index.get(&id)?;
        self.note(Some(id));
        let before = self.issues[ix].description.clone();
        let key_before = self.issues[ix].key.clone();
        self.tally.remove(Tally::of(&self.issues[ix]));
        let issue = Arc::make_mut(&mut Arc::make_mut(&mut self.issues)[ix]);
        let out = f(issue);
        if issue.description != before {
            issue.description_loaded = true;
            let open = llmtodo_core::open_questions(&issue.description);
            issue.open_questions = open.len() as u32;
            Self::set_questions(&mut self.questions, id, open);
        }
        self.tally.add(Tally::of(&self.issues[ix]));
        let key = self.issues[ix].key.clone();
        if key != key_before {
            self.rekey(&key_before, key, id);
        }
        Some(out)
    }

    /// Moves `id` from its old key to its new one.
    fn rekey(&mut self, old: &SharedString, new: SharedString, id: IssueId) {
        if self.keys.get(old) == Some(&id) {
            self.keys.remove(old);
        }
        self.keys.insert(new, id);
        self.keys_revision += 1;
    }

    fn set_questions(map: &mut HashMap<IssueId, Vec<Question>>, id: IssueId, open: Vec<Question>) {
        if open.is_empty() {
            map.remove(&id);
        } else {
            map.insert(id, open);
        }
    }

    /// Reads the questions from the text, when the issue carries it.
    /// The server's count says when there is nothing to read.
    fn questions_from_text(&mut self, issue: &Issue) {
        if !issue.description_loaded {
            return;
        }
        let open = if issue.open_questions == 0 {
            Vec::new()
        } else {
            llmtodo_core::open_questions(&issue.description)
        };
        Self::set_questions(&mut self.questions, issue.id, open);
    }

    /// The open questions of one issue, in the order the agent asked them.
    pub fn open_questions_of(&self, id: IssueId) -> &[Question] {
        self.questions.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Replaces the open questions with the server's list. Issues for which
    /// `keep` is true keep what the app shows, because writes for them are
    /// on their way.
    pub fn set_open_questions(
        &mut self,
        list: HashMap<IssueId, Vec<Question>>,
        keep: impl Fn(IssueId) -> bool,
    ) {
        let mut next: HashMap<IssueId, Vec<Question>> =
            list.into_iter().filter(|(id, _)| !keep(*id)).collect();
        for (id, qs) in self.questions.drain() {
            if keep(id) {
                next.insert(id, qs);
            }
        }
        let old = std::mem::replace(&mut self.questions, next);
        let changed: Vec<IssueId> = old
            .iter()
            .filter(|(id, qs)| self.questions.get(id) != Some(qs))
            .map(|(id, _)| *id)
            .chain(
                self.questions
                    .keys()
                    .filter(|id| !old.contains_key(id))
                    .copied(),
            )
            .collect();
        for id in changed {
            self.note(Some(id));
        }
    }

    /// Takes question `number` of `id` off the open list, for an answer on
    /// its way to the server. Returns how many open questions are left, or
    /// None when the question is not open.
    pub fn take_open_question(&mut self, id: IssueId, number: u32) -> Option<usize> {
        let open = self.questions.get_mut(&id)?;
        let ix = open.iter().position(|q| q.number == number)?;
        self.note(Some(id));
        let open = self.questions.get_mut(&id)?;
        open.remove(ix);
        let left = open.len();
        if left == 0 {
            self.questions.remove(&id);
        }
        if let Some(&ix) = self.index.get(&id) {
            self.tally.remove(Tally::of(&self.issues[ix]));
            let issue = Arc::make_mut(&mut Arc::make_mut(&mut self.issues)[ix]);
            issue.open_questions = issue.open_questions.saturating_sub(1);
            self.tally.add(Tally::of(&self.issues[ix]));
        }
        Some(left)
    }

    /// Puts in a new catalog and maps every issue to it. Returns the names
    /// that changed.
    pub fn remap(&mut self, catalog: Catalog) -> Renames {
        self.touch_all();
        let renames = catalog.renames_from(&self.catalog);
        for issue in Arc::make_mut(&mut self.issues) {
            self.tally.remove(Tally::of(issue));
            Arc::make_mut(issue).remap(&catalog, &renames);
            self.tally.add(Tally::of(issue));
        }
        self.catalog = catalog;
        renames
    }

    /// The git panel of an issue, once a fetch brought it.
    pub fn git(&self, id: IssueId) -> Option<&IssueGit> {
        self.git.get(&id).map(|g| &**g)
    }

    /// A shared copy of the git panel of an issue. It costs one counter
    /// bump, so a render can hold it while it takes `cx` (LLM-345).
    pub fn git_shared(&self, id: IssueId) -> Option<Arc<IssueGit>> {
        self.git.get(&id).cloned()
    }

    pub fn set_git(&mut self, id: IssueId, git: IssueGit) {
        self.note(Some(id));
        self.git.insert(id, Arc::new(git));
    }

    /// The relations of an issue, once a fetch brought them.
    pub fn relations(&self, id: IssueId) -> Option<&[Relation]> {
        self.relations.get(&id).map(Vec::as_slice)
    }

    /// Tests put in relations as a fetch would.
    #[cfg(test)]
    pub fn set_relations(&mut self, id: IssueId, relations: Vec<Relation>) {
        self.note(Some(id));
        self.relations.insert(id, relations);
    }

    /// Marks the detail of `id` as possibly old, when the store holds one.
    pub fn mark_detail_stale(&mut self, id: IssueId) {
        if self.git.contains_key(&id) {
            self.stale_detail.insert(id);
        }
    }

    /// Whether the detail of `id` may be old. Returns true once, and the
    /// caller fetches it.
    pub fn take_stale_detail(&mut self, id: IssueId) -> bool {
        self.stale_detail.remove(&id)
    }

    /// Puts in the relations, reviews, git panel and sessions of one fetch.
    pub fn set_detail(
        &mut self,
        id: IssueId,
        relations: Vec<Relation>,
        reviews: Vec<ReviewAnswer>,
        git: IssueGit,
        sessions: Vec<WorkSession>,
    ) {
        self.note(Some(id));
        self.relations.insert(id, relations);
        self.reviews.insert(id, reviews);
        self.git.insert(id, Arc::new(git));
        self.sessions.insert(id, sessions);
        self.stale_detail.remove(&id);
    }

    /// Puts in the preview build of one fetch (LLM-591).
    pub fn set_preview_build(
        &mut self,
        id: IssueId,
        build: Option<llmtodo_api_types::PreviewBuild>,
    ) {
        self.note(Some(id));
        match build {
            Some(build) => self.preview_builds.insert(id, build),
            None => self.preview_builds.remove(&id),
        };
    }

    /// The preview build recorded on an issue, once a fetch brought it.
    pub fn preview_build(&self, id: IssueId) -> Option<&llmtodo_api_types::PreviewBuild> {
        self.preview_builds.get(&id)
    }

    /// Puts in the images among the attachments of one fetch, oldest first.
    pub fn set_attachments(&mut self, id: IssueId, all: Vec<llmtodo_api_types::Attachment>) {
        self.note(Some(id));
        let images: Arc<[_]> = all.into_iter().filter(|a| a.is_image()).collect();
        if images.is_empty() {
            self.images.remove(&id);
        } else {
            self.images.insert(id, images);
        }
    }

    /// The images attached to an issue, once a fetch brought them.
    pub fn images(&self, id: IssueId) -> Arc<[llmtodo_api_types::Attachment]> {
        self.images.get(&id).cloned().unwrap_or_default()
    }

    /// Takes one image off an issue, before the server answers.
    pub fn remove_image(
        &mut self,
        id: IssueId,
        image: llmtodo_api_types::AttachmentId,
    ) -> Option<llmtodo_api_types::Attachment> {
        let mut left = self.images.get(&id)?.to_vec();
        let ix = left.iter().position(|a| a.id == image)?;
        let removed = left.remove(ix);
        self.set_attachments(id, left);
        Some(removed)
    }

    /// The agent sessions of an issue, once a fetch brought them.
    pub fn sessions(&self, id: IssueId) -> Option<&[WorkSession]> {
        self.sessions.get(&id).map(Vec::as_slice)
    }

    /// The review answers of an issue, oldest first, once a fetch brought
    /// them.
    pub fn reviews(&self, id: IssueId) -> &[ReviewAnswer] {
        self.reviews.get(&id).map_or(&[], Vec::as_slice)
    }

    /// The open issues in a review status that wait on the owner, oldest
    /// first. A ticket that a reviewer agent reviews first, in a status
    /// such as In Review, is not the owner's yet (LLM-593).
    pub fn waiting_for_review(&self) -> Vec<&Issue> {
        use crate::model::data::WaitingOn;
        let mut out: Vec<&Issue> = self
            .iter()
            .filter(|i| {
                !i.deleted
                    && i.status.review
                    && !i.status.agent_review
                    && !matches!(i.waiting_on, Some(WaitingOn::Agent | WaitingOn::Reviewer))
            })
            .collect();
        out.sort_by(|a, b| a.added.cmp(&b.added).then_with(|| a.key.cmp(&b.key)));
        out
    }

    pub fn by_key(&self, key: &str) -> Option<&Issue> {
        self.keys.get(key).and_then(|&id| self.get(id))
    }

    /// Counts up whenever an issue key starts or stops naming an issue.
    pub fn keys_revision(&self) -> u64 {
        self.keys_revision
    }

    /// How many tasks outside the Trash hold a claim.
    pub fn claim_count(&self) -> usize {
        self.tally.claims
    }

    pub fn iter(&self) -> impl Iterator<Item = &Issue> {
        self.issues.iter().map(|issue| &**issue)
    }

    /// A shared copy of every issue, in store order. It costs one counter
    /// bump, and later writes to the store leave it alone.
    pub fn snapshot(&self) -> Arc<Vec<Arc<Issue>>> {
        self.issues.clone()
    }

    pub fn len(&self) -> usize {
        self.issues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }

    /// How many open questions the open issues hold.
    pub fn open_question_count(&self) -> usize {
        self.tally.questions
    }

    /// The issues that are neither closed nor in the Trash and have open
    /// questions, with how many they have.
    pub fn with_open_questions(&self) -> impl Iterator<Item = (&Issue, u32)> {
        self.iter()
            .filter(|issue| issue.open_questions > 0 && !issue.deleted && !issue.status.is_closed())
            .map(|issue| (issue, issue.open_questions))
    }

    /// Replaces every issue. A later copy of the same ID wins. A copy that
    /// came without text keeps the text the store holds for its version.
    pub fn replace_all(&mut self, issues: Vec<Issue>) {
        self.touch_all();
        let old = std::mem::take(&mut self.issues);
        let old_index = std::mem::take(&mut self.index);
        let old_keys = std::mem::take(&mut self.keys);
        let revision = self.keys_revision;
        self.tally = Tally::default();
        for mut issue in issues {
            if let Some(&ix) = old_index.get(&issue.id) {
                issue.keep_text_of(&old[ix]);
            }
            self.upsert(issue);
        }
        // Per-issue caches drop issues the new list lacks, such as purged
        // ones or those of another tracker.
        let index = &self.index;
        self.questions.retain(|id, _| index.contains_key(id));
        self.git.retain(|id, _| index.contains_key(id));
        self.relations.retain(|id, _| index.contains_key(id));
        self.reviews.retain(|id, _| index.contains_key(id));
        self.preview_builds.retain(|id, _| index.contains_key(id));
        self.images.retain(|id, _| index.contains_key(id));
        self.sessions.retain(|id, _| index.contains_key(id));
        self.stale_detail.retain(|id| index.contains_key(id));
        // The same keys keep the old revision, so prepared text stays.
        self.keys_revision = if self.keys == old_keys {
            revision
        } else {
            revision + 1
        };
    }

    /// Puts a fresh copy in place by ID, or adds it. A team move changes the
    /// key, and the copy replaces the old one under its new key. Returns the
    /// copy it replaced. A copy without text keeps the text of the copy it
    /// replaces, when the versions match.
    pub fn upsert(&mut self, mut issue: Issue) -> Option<Issue> {
        self.note(Some(issue.id));
        if let Some(&ix) = self.index.get(&issue.id) {
            issue.keep_text_of(&self.issues[ix]);
        }
        self.questions_from_text(&issue);
        self.tally.add(Tally::of(&issue));
        match self.index.get(&issue.id) {
            Some(&ix) => {
                let issues = Arc::make_mut(&mut self.issues);
                let old = std::mem::replace(&mut issues[ix], Arc::new(issue));
                self.tally.remove(Tally::of(&old));
                if old.key != self.issues[ix].key {
                    let (key, id) = (self.issues[ix].key.clone(), old.id);
                    self.rekey(&old.key, key, id);
                }
                Some(Arc::unwrap_or_clone(old))
            }
            None => {
                self.index.insert(issue.id, self.issues.len());
                self.rekey(&SharedString::default(), issue.key.clone(), issue.id);
                Arc::make_mut(&mut self.issues).push(Arc::new(issue));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> IssueId {
        IssueId::from_u128(n)
    }

    /// LLM-345: the store says which issues changed since a revision, and
    /// anything else counts as a change to everything.
    #[test]
    fn the_store_records_which_issues_changed() {
        let mut store = IssueStore::new();
        let seen = store.revision();
        assert_eq!(store.changes_since(seen), StoreChange::Everything);
        store.set_git(id(1), IssueGit::default());
        store.set_git(id(2), IssueGit::default());
        let change = store.changes_since(seen);
        assert!(change.touches([id(2)]));
        assert!(!change.touches([id(3)]));
        let seen = store.revision();
        store.touch_all();
        assert_eq!(store.changes_since(seen), StoreChange::Everything);
        // Too old: the log forgot what came after it.
        let seen = store.revision();
        for _ in 0..=CHANGES_KEPT {
            store.set_git(id(1), IssueGit::default());
        }
        assert_eq!(store.changes_since(seen), StoreChange::Everything);
        assert!(!store.changes_since(seen + 1).touches([id(2)]));
    }

    /// LLM-345: the task view holds the git panel while it renders. It
    /// shares the store's copy instead of copying it each frame.
    #[test]
    fn the_git_panel_is_shared_not_copied() {
        let mut store = IssueStore::new();
        store.set_git(id(1), IssueGit::default());
        let a = store.git_shared(id(1)).unwrap();
        let b = store.git_shared(id(1)).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(store.git(id(1)), Some(&*a));
    }

    /// LLM-171: a list copy makes a held detail old, so the task fetches it
    /// once when it opens again. A fetch makes it fresh.
    #[test]
    fn a_list_copy_marks_a_held_detail_as_old_once() {
        let mut store = IssueStore::new();
        // No detail held: nothing to refetch.
        store.mark_detail_stale(id(1));
        assert!(!store.take_stale_detail(id(1)));

        store.set_detail(
            id(1),
            Vec::new(),
            Vec::new(),
            IssueGit::default(),
            Vec::new(),
        );
        store.mark_detail_stale(id(1));
        assert!(store.take_stale_detail(id(1)));
        assert!(!store.take_stale_detail(id(1)));

        store.mark_detail_stale(id(1));
        store.set_detail(
            id(1),
            Vec::new(),
            Vec::new(),
            IssueGit::default(),
            Vec::new(),
        );
        assert!(!store.take_stale_detail(id(1)));
    }

    /// LLM-177: a full load drops the cached detail of issues it lacks.
    #[test]
    fn a_full_load_drops_the_detail_of_missing_issues() {
        let mut store = IssueStore::new();
        let demo = crate::model::demo::issues(&crate::model::demo::catalog());
        let (kept, gone) = (demo[0].id, demo[1].id);
        store.replace_all(demo.clone());
        for id in [kept, gone] {
            let git = IssueGit::default();
            store.set_detail(id, Vec::new(), Vec::new(), git, Vec::new());
            store.mark_detail_stale(id);
        }
        store.replace_all(demo.into_iter().filter(|i| i.id != gone).collect());
        assert!(store.git(kept).is_some());
        assert!(store.relations(kept).is_some());
        assert!(store.sessions(kept).is_some());
        assert!(store.git(gone).is_none());
        assert!(store.relations(gone).is_none());
        assert!(store.sessions(gone).is_none());
        assert!(!store.reviews.contains_key(&gone));
        assert!(!store.take_stale_detail(gone));
    }

    /// LLM-350: a snapshot shares the store's list, and keeps what it saw
    /// while the store changes after it.
    #[test]
    fn a_snapshot_keeps_its_copy_while_the_store_changes() {
        let mut store = IssueStore::new();
        let demo = crate::model::demo::issues(&crate::model::demo::catalog());
        store.replace_all(demo.clone());
        let names = |issues: &mut dyn Iterator<Item = &Issue>| -> Vec<(IssueId, String)> {
            issues
                .map(|i| (i.id, format!("{} {}", i.key, i.title)))
                .collect()
        };
        let before = names(&mut store.iter());
        let snapshot = store.snapshot();
        assert!(Arc::ptr_eq(&snapshot, &store.snapshot()), "no copy yet");

        let first = demo[0].id;
        store.modify(first, |i| i.title = "Renamed".into());
        let mut copy = demo[1].clone();
        copy.title = "Upserted".into();
        store.upsert(copy);
        let mut new = demo[2].clone();
        new.id = id(999_999);
        new.key = "NEW-1".into();
        store.upsert(new);
        store.remap(store.catalog.clone());

        assert_eq!(names(&mut snapshot.iter().map(|i| &**i)), before);
        assert_eq!(store.get(first).unwrap().title.as_ref(), "Renamed");
        assert_eq!(store.len(), before.len() + 1);
    }
}
