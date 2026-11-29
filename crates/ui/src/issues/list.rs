//! The issue list: the filter, sorting, grouping, the selection and the
//! rows. It reads issues from the shared `IssueStore` and holds only their
//! IDs, so a snapshot that reorders the store cannot shift a row onto
//! another issue.
//!
//! The list changes its state only when the workspace asks. Clicks, drops
//! and menu items emit a `ViewEvent`, never through `cx.listener` on the
//! list. The workspace then updates the list, the
//! store and the task view in one pass, and no entity is borrowed twice.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{self as ed, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder as _, uniform_list,
};

use crate::issues::columns::{self, Column, cell_with};
use crate::issues::filter::Filter;
use crate::issues::filter_menu;
use crate::issues::rows::{self, BuiltRows, OwnedRowsInput, RowsInput};
use crate::model::data::{Assignee, Issue, IssueId, Label, LlmStatus, Status, hide_cutoff};
use crate::model::scope::Scope;
use crate::model::store::{Connection, IssueStore};
use crate::shell::icons::HasIcon as _;
use crate::shell::motion::Wave;
use crate::shell::tooltip::{Card, with_card};
use crate::shell::view_events::{IssueAction, ViewEvent, ViewEvents};
use crate::shell::widgets::{self, DraggedIssue, label_color};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Key,
    Status,
    Added,
    /// Locked, then Analyzing, then the rest.
    Llm,
    /// Urgent first, no priority last.
    Priority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    None,
    Status,
    Label,
    Assignee,
    /// One group per parent task. Its sub-issues show in their order.
    Parent,
    /// One group per project, by project name, then the tasks with none.
    Project,
    /// One group per level, urgent first, then the tasks with none.
    Priority,
}

impl GroupBy {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" | "off" => Some(Self::None),
            "status" => Some(Self::Status),
            "label" | "labels" => Some(Self::Label),
            "assignee" | "owner" => Some(Self::Assignee),
            "parent" | "epic" => Some(Self::Parent),
            "project" | "projects" => Some(Self::Project),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Status => "Status",
            Self::Label => "Label",
            Self::Assignee => "Assignee",
            Self::Parent => "Parent",
            Self::Project => "Project",
            Self::Priority => "Priority",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::None => Self::Status,
            Self::Status => Self::Label,
            Self::Label => Self::Assignee,
            Self::Assignee => Self::Parent,
            Self::Parent => Self::Project,
            Self::Project => Self::Priority,
            Self::Priority => Self::None,
        }
    }
}

/// One line of the issue list: a group header or an issue.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Header {
        /// Names the group. Under "group by parent", the parent's key.
        title: SharedString,
        /// Under "group by parent", the parent's title.
        subtitle: Option<SharedString>,
        count: usize,
        label: Option<Label>,
        /// Set under "group by status", where a drop moves a task here.
        status: Option<Status>,
        collapsed: bool,
    },
    Issue(IssueId),
}

/// How a click on a task row acts, from the keys held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowClick {
    /// Clears the marks, selects the task and opens it.
    Plain,
    /// Shift: makes the range from the anchor to this task the marked range.
    Range,
    /// Cmd or the row's box: marks this task, or clears its mark.
    Toggle,
}

/// A list animation (LLM-195). Its clock starts at the first frame after
/// the change.
struct ListMotion {
    kind: MotionKind,
    start: Option<std::time::Instant>,
    /// The time of the frame being drawn.
    now: std::time::Instant,
}

enum MotionKind {
    /// Rows fade in top to bottom. `groups` names the groups that just
    /// opened, or None for every group.
    Wave {
        wave: Wave,
        groups: Option<Vec<SharedString>>,
    },
    /// A group closes. `ids` are its first rows, drawn under the header
    /// while the rows below slide up over them. `header` is the header's
    /// row in this frame.
    Close {
        title: SharedString,
        ids: Vec<IssueId>,
        header: Option<usize>,
    },
    /// Close all groups (LLM-218): every group crops at once, as one close
    /// does. An overlay draws the fold over the list, so groups above the
    /// view never make it jump.
    CloseAll {
        folds: Vec<Fold>,
        /// Where the old view's top sits in the folded layout, in pixels.
        /// The fold moves it to the top of the list as it runs.
        top: f32,
        /// A row's height, in pixels.
        row: f32,
    },
}

/// One group in a Close all groups fold.
#[derive(Debug, Clone, PartialEq)]
struct Fold {
    /// The group's header, now closed.
    header: Row,
    /// Whether the group was open, so its chevron turns.
    was_open: bool,
    /// The rows the group keeps drawn under its header while it crops.
    ids: Vec<IssueId>,
}

/// The folds for Close all groups, from the rows before the close, and
/// where the view's top sits among them. `scroll_top` is how far the list
/// is scrolled down. Each group keeps its first rows; the group at the top
/// of the view keeps the rows from the first one shown, so the first frame
/// of the fold looks the same as the list before it.
fn fold_rows(rows: &[Row], scroll_top: f32, row: f32) -> (Vec<Fold>, f32) {
    let first = (scroll_top.max(0.) / row).floor() as usize;
    let into = scroll_top.max(0.) - first as f32 * row;
    let mut folds = Vec::new();
    let mut y = 0.;
    let mut top = 0.;
    let mut ix = 0;
    while ix < rows.len() {
        let Row::Header { collapsed, .. } = &rows[ix] else {
            ix += 1;
            continue;
        };
        let end = rows[ix + 1..]
            .iter()
            .position(|r| matches!(r, Row::Header { .. }))
            .map_or(rows.len(), |p| ix + 1 + p);
        let inside = first > ix && first < end;
        let skip = if inside { first - ix - 1 } else { 0 };
        let ids: Vec<IssueId> = rows[ix + 1 + skip..end]
            .iter()
            .filter_map(|r| match r {
                Row::Issue(id) => Some(*id),
                Row::Header { .. } => None,
            })
            .take(CLOSING_ROWS)
            .collect();
        if first == ix {
            top = y + into;
        } else if inside {
            top = y + row + into;
        }
        let was_open = !collapsed;
        let mut header = rows[ix].clone();
        if let Row::Header { collapsed, .. } = &mut header {
            *collapsed = true;
        }
        y += row * (1 + ids.len()) as f32;
        folds.push(Fold {
            header,
            was_open,
            ids,
        });
        ix = end;
    }
    (folds, top)
}

impl ListMotion {
    fn wave(wave: Wave, groups: Option<Vec<SharedString>>) -> Self {
        Self {
            kind: MotionKind::Wave { wave, groups },
            start: None,
            now: std::time::Instant::now(),
        }
    }

    fn elapsed(&self) -> std::time::Duration {
        self.start.map_or(std::time::Duration::ZERO, |start| {
            self.now.saturating_duration_since(start)
        })
    }

    fn length(&self) -> std::time::Duration {
        match &self.kind {
            MotionKind::Wave { wave, .. } => wave.total(),
            MotionKind::Close { .. } | MotionKind::CloseAll { .. } => crate::shell::motion::CLOSE,
        }
    }
}

/// A row's height, in rem: `h_7`.
const ROW_REM: f32 = 1.75;
/// A closing group keeps at most this many rows drawn, more than fit in a
/// window.
const CLOSING_ROWS: usize = 40;
/// The row numbers of a closing group's rows, far past any real row, so
/// their element IDs never meet a real row's.
const GHOST_ROW: usize = usize::MAX / 2;

/// The height of a closing group's rows, in rem.
fn closing_height(rows: usize) -> f32 {
    rows as f32 * ROW_REM
}

/// The hover group of one task row, for its mark box.
const ROW_GROUP: &str = "issue-row";
/// The hover and press group of a mark box's click target.
const CHECK_GROUP: &str = "issue-row-check";

pub struct IssueList {
    /// The rows' hover fills, drawn under this view (LLM-345).
    pub fill_layer: Entity<crate::shell::motion::FillLayer>,
    /// The store revision this list last looked at, and the issues its
    /// last render drew. A store change to none of them does not draw the
    /// list: a change that moves rows refilters, which draws it (LLM-345).
    store_seen: u64,
    drawn: std::cell::RefCell<HashSet<IssueId>>,
    store: Entity<IssueStore>,
    events: ViewEvents,
    /// The workspace's focus, which is the list's focus.
    focus: FocusHandle,
    pub filter: Entity<InputState>,
    /// The filter text, parsed.
    query: Filter,
    /// The team or project the sidebar picked.
    pub scope: Scope,
    /// Whether the filter panel is open, so its button shows pressed.
    pub filter_panel_open: bool,
    /// The new issue form keeps unsent text for the place a new issue
    /// would go now, so Add ticket shows a dot.
    pub draft_kept: bool,
    /// Hide closed tasks this many days old. None shows them all.
    pub hide_closed_after: Option<u32>,
    /// Experimental: draw a light line through the titles of Done tasks.
    pub strike_done: bool,
    /// The list animation that runs now, with animations on (LLM-195).
    motion: Option<ListMotion>,
    /// What the last frame drew of the cached look, for tests.
    pub(crate) stale_shown: Stale,
    /// The first row the list drew in the last frame, where a sort's wave
    /// starts.
    visible_start: usize,
    /// Whether the list is scrolled down past its first row, so the Scroll
    /// to top button shows (LLM-474).
    away_from_top: bool,
    /// The eased scroll back to the top that runs now, with animations on.
    to_top: Option<ToTop>,
    /// How many tasks the scope and filter would show but that setting hides.
    hidden_closed: usize,
    /// The issues that pass the filter, in sort order.
    visible: Vec<IssueId>,
    /// What the list shows: `visible`, split into groups.
    rows: Vec<Row>,
    /// Under "group by parent", the order line of each row.
    order: Vec<Option<rows::OrderMark>>,
    /// Index into `rows`.
    selected: usize,
    pub group: GroupBy,
    /// Sort key, and whether the order is reversed.
    pub sort: (SortKey, bool),
    /// Collapsed groups, as `grouping:title`.
    pub collapsed: HashSet<String>,
    /// Issues marked with `x` for a bulk action.
    pub marked: HashSet<IssueId>,
    /// Where a shift-click range starts: the last task toggled with `x`,
    /// cmd-click or its box. When None, the next range starts at the
    /// selected row. It stays put across shift-clicks, so a later shift-click
    /// can grow or shrink the same range.
    pub anchor: Option<IssueId>,
    /// The marks outside the current range. A shift-click replaces the range
    /// and keeps these.
    range_base: HashSet<IssueId>,
    scroll: UniformListScrollHandle,
    /// The list's own width after the last layout.
    width: Rc<Cell<Option<Pixels>>>,
    /// The columns that fit that width and the labels width, set at each
    /// render.
    /// Shared with every row, so a row does not copy the column list.
    layout: std::rc::Rc<columns::Layout>,
    /// The columns the owner hid from the column heading menu.
    pub hidden_columns: Vec<Column>,
    /// The columns the last frame planned, once the list knew its width.
    planned_columns: Option<Vec<Column>>,
    /// With animations on, the columns that fade in or out (LLM-219).
    column_fades: crate::shell::motion::Presence<Column>,
    /// Whether the last frame planned the LLM status column narrow.
    planned_llm_compact: Option<bool>,
    /// With animations on, the LLM status column easing between its full
    /// and its narrow width (LLM-236). 1 is the full width.
    llm_width: crate::shell::motion::Presence<()>,
    /// What the titles and labels of `visible` ask of the columns. The
    /// row build measures it with `visible`, off the main thread for a
    /// large list (LLM-350).
    demand: columns::Demand,
    /// From this many issues, builds run on a background task.
    background_from: usize,
    /// The build on a background task, if one is on its way. Dropping it
    /// cancels the build.
    build_task: Option<Task<()>>,
    /// The selection rule for the build on its way.
    pending_keep: Option<Keep>,
    /// Builds the rows again when the next task gets old enough to hide.
    hide_timer: Option<Task<()>>,
    /// Set when the rows changed while a background build was on its way.
    /// Its result is then thrown away, and one more build starts.
    stale: bool,
    /// How many background builds started, for tests.
    #[cfg(test)]
    pub(crate) background_builds: usize,
}

/// Where the selection goes once new rows land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// On the first issue row, as after a filter keystroke.
    First,
    /// On this issue, or on the first issue row when it left the list.
    Issue(Option<IssueId>),
    /// On the issue or header selected when the rows land. With `scroll`
    /// off, the list keeps its scroll, and a selected issue that left the
    /// list passes the selection to the row that moves into its place.
    Current { scroll: bool },
}

impl Keep {
    /// The rule for one build that replaces a cancelled build with rule
    /// `self` and its own rule `next`. A rule that names a place wins over
    /// keeping the current row, so a live update during a filter keystroke
    /// still selects the first match.
    fn then(self, next: Keep) -> Keep {
        match (self, next) {
            (Keep::Current { scroll: a }, Keep::Current { scroll: b }) => {
                Keep::Current { scroll: a || b }
            }
            (placed, Keep::Current { .. }) => placed,
            (_, placed) => placed,
        }
    }
}

impl IssueList {
    pub fn new(
        store: Entity<IssueStore>,
        events: ViewEvents,
        focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter: text, status:todo, label:bug, assignee:me")
        });
        // The list is cached, and its rows draw each issue from the store.
        cx.observe(&store, |this: &mut Self, store, cx| {
            let store = store.read(cx);
            let change = store.changes_since(this.store_seen);
            this.store_seen = store.revision();
            if change.touches(this.drawn.borrow().iter().copied()) {
                cx.notify();
            }
        })
        .detach();
        Self {
            store,
            events,
            focus,
            filter,
            query: Filter::default(),
            scope: Scope::All,
            filter_panel_open: false,
            hide_closed_after: None,
            strike_done: true,
            draft_kept: false,
            motion: None,
            stale_shown: Stale::default(),
            fill_layer: cx.new(|_| Default::default()),
            store_seen: 0,
            drawn: Default::default(),
            visible_start: 0,
            away_from_top: false,
            to_top: None,
            hidden_closed: 0,
            visible: Vec::new(),
            rows: Vec::new(),
            order: Vec::new(),
            selected: 0,
            group: GroupBy::None,
            sort: (SortKey::Key, false),
            collapsed: HashSet::new(),
            marked: HashSet::new(),
            range_base: HashSet::new(),
            anchor: None,
            scroll: UniformListScrollHandle::new(),
            width: Rc::default(),
            layout: std::rc::Rc::new(columns::plan(
                None,
                gpui_kit::px(16.),
                &[],
                &columns::Demand::default(),
            )),
            hidden_columns: Vec::new(),
            planned_columns: None,
            column_fades: Default::default(),
            planned_llm_compact: None,
            llm_width: Default::default(),
            demand: columns::Demand::default(),
            background_from: rows::BACKGROUND_FROM,
            build_task: None,
            pending_keep: None,
            hide_timer: None,
            stale: false,
            #[cfg(test)]
            background_builds: 0,
        }
    }

    /// How far the list is scrolled. It is zero or less: below zero means
    /// scrolled down.
    pub fn scroll_offset(&self) -> Pixels {
        self.scroll.0.borrow().base_handle.offset().y
    }

    /// The scroll handle of the list. The benchmarks scroll through it.
    pub fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll
    }

    /// The issues the last render drew.
    #[cfg(test)]
    pub fn drawn(&self) -> HashSet<IssueId> {
        self.drawn.borrow().clone()
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn visible(&self) -> &[IssueId] {
        &self.visible
    }

    /// The issue on the selected row, if it is an issue row.
    pub fn selected_issue(&self) -> Option<IssueId> {
        match self.rows.get(self.selected) {
            Some(Row::Issue(id)) => Some(*id),
            _ => None,
        }
    }

    pub fn row_of(&self, id: IssueId) -> Option<usize> {
        self.rows.iter().position(|r| *r == Row::Issue(id))
    }

    /// Filters, sorts and groups the store's issues again, and puts the
    /// selection on `keep`, or on the first issue.
    pub fn reload(&mut self, keep: Option<IssueId>, cx: &mut Context<Self>) {
        self.recompute(Keep::Issue(keep), cx);
    }

    pub fn set_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.query = Filter::parse(query);
        // The first match is always selected, so Enter picks it.
        self.recompute(Keep::First, cx);
    }

    /// Builds the rows again and then places the selection by `keep`. With
    /// fewer than `background_from` issues the build runs here, at once.
    /// With more, it runs on a background task on a snapshot of the store,
    /// and the list shows the old rows until the result lands.
    ///
    /// One background build runs at a time. A call while one is on its way
    /// marks the rows stale. The build's result is then thrown away, and one
    /// more build starts on a new snapshot, however many calls came. The
    /// selection rule of the skipped calls carries over when it is the
    /// stronger one: see `Keep::then`. The selection is read when the
    /// result lands, by stable ID, so a move made meanwhile counts.
    fn recompute(&mut self, keep: Keep, cx: &mut Context<Self>) {
        let keep = match self.pending_keep.take() {
            Some(pending) => pending.then(keep),
            None => keep,
        };
        let store = self.store.read(cx);
        if self.build_task.is_some() && store.len() >= self.background_from {
            self.pending_keep = Some(keep);
            self.stale = true;
            return;
        }
        self.stale = false;
        let now = jiff::Timestamp::now();
        let cutoff = self.hide_closed_after.map(|days| hide_cutoff(days, now));
        let query = self.query.resolve(&store.catalog);
        let statuses = store.catalog.all_statuses();
        if store.len() < self.background_from {
            self.build_task = None;
            let input = RowsInput {
                scope: &self.scope,
                view: store.view.as_ref(),
                query: &query,
                cutoff,
                now,
                sort: self.sort,
                group: self.group,
                collapsed: &self.collapsed,
                statuses: &statuses,
                labels: &store.catalog.labels,
                projects: &store.catalog.projects,
            };
            let built = rows::build(&input, store.iter());
            self.apply(built, keep, cx);
            return;
        }
        let input = OwnedRowsInput {
            scope: self.scope.clone(),
            view: store.view.clone(),
            query,
            cutoff,
            now,
            sort: self.sort,
            group: self.group,
            collapsed: self.collapsed.clone(),
            statuses,
            labels: store.catalog.labels.clone(),
            projects: store.catalog.projects.clone(),
        };
        let issues = store.snapshot();
        self.pending_keep = Some(keep);
        #[cfg(test)]
        {
            self.background_builds += 1;
        }
        self.build_task = Some(cx.spawn(async move |this, cx| {
            let built = cx
                .background_spawn(async move {
                    rows::build(&input.borrow(), issues.iter().map(|issue| &**issue))
                })
                .await;
            this.update(cx, |list, cx| {
                list.build_task = None;
                let keep = list
                    .pending_keep
                    .take()
                    .unwrap_or(Keep::Current { scroll: false });
                if list.stale {
                    list.recompute(keep, cx);
                } else {
                    list.apply(built, keep, cx);
                }
            })
            .ok();
        }));
    }

    /// Builds the rows again when the next shown task gets old enough for
    /// "Hide old closed tasks", so it hides without any write. A new build
    /// replaces the timer.
    fn schedule_hide(&mut self, at: Option<jiff::Timestamp>, cx: &mut Context<Self>) {
        self.hide_timer = at.map(|at| {
            let wait: std::time::Duration = jiff::Timestamp::now()
                .duration_until(at)
                .try_into()
                .unwrap_or_default();
            // A little late, so the task is past the cutoff when it runs.
            let wait = wait + std::time::Duration::from_secs(1);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update(cx, |list, cx| list.refilter(cx)).ok();
            })
        });
    }

    /// Puts in a finished build and places the selection.
    fn apply(&mut self, built: BuiltRows, keep: Keep, cx: &mut Context<Self>) {
        let held = self.rows.get(self.selected).cloned();
        let old_row = self.selected;
        self.visible = built.visible;
        self.hidden_closed = built.hidden_closed;
        self.schedule_hide(built.next_hide, cx);
        self.rows = built.rows;
        self.order = built.order;
        self.demand = built.demand;
        let kept_row = |list: &Self, cx: &App| match &held {
            Some(Row::Issue(id)) => list.row_of(*id).or_else(|| list.header_of_issue(*id, cx)),
            Some(Row::Header { title, .. }) => list.header_row(title),
            None => None,
        };
        match keep {
            Keep::First => self.select_first(cx),
            Keep::Issue(id) => match id.and_then(|id| self.row_of(id)) {
                Some(row) => self.select(row, cx),
                None => self.select_first(cx),
            },
            // The list keeps its scroll, so a status change that moves the
            // issue to another group does not scroll the list after it.
            Keep::Current { scroll: false } => {
                let row = kept_row(self, cx);
                if !self.rows.is_empty() {
                    self.selected = row.unwrap_or(old_row).min(self.rows.len() - 1);
                }
                cx.notify();
            }
            Keep::Current { scroll: true } => match kept_row(self, cx) {
                Some(row) => self.select(row, cx),
                None => self.select_first(cx),
            },
        }
    }

    /// Whether a build runs on a background task and its result has not
    /// landed yet.
    #[cfg(test)]
    pub fn building(&self) -> bool {
        self.build_task.is_some()
    }

    /// Sets the size from which builds run on a background task.
    #[cfg(test)]
    pub fn set_background_from(&mut self, count: usize) {
        self.background_from = count;
    }

    /// How many tasks the "Hide old closed tasks" setting hides here.
    pub fn hidden_closed(&self) -> usize {
        self.hidden_closed
    }

    /// How many issues pass the filter.
    #[cfg(test)]
    pub fn visible_count(&self) -> usize {
        self.visible.len()
    }

    /// Whether the rows depend on the LLM status, through the filter or
    /// the sort.
    pub fn reads_llm_status(&self) -> bool {
        self.query.llm.is_some() || self.sort.0 == SortKey::Llm
    }

    /// Whether a change from `old` to `new` can change the rows. Filters,
    /// scopes, sorting and grouping read only the fields compared here, so
    /// a new description or cost needs no refilter. A claim or a mark counts
    /// only while the list reads the LLM status. With "Hide old closed
    /// tasks" on, a change counts when it hides or shows the task. A timer
    /// builds the rows again when the next task gets old enough to hide.
    pub fn needs_refilter(&self, old: &Issue, new: &Issue) -> bool {
        let now = jiff::Timestamp::now();
        let cutoff = self.hide_closed_after.map(|days| hide_cutoff(days, now));
        // A new close time moves the hide timer too.
        cutoff
            .is_some_and(|c| old.hidden_by(c) != new.hidden_by(c) || old.closed_at != new.closed_at)
            || (self.reads_llm_status() && old.llm_rank(now) != new.llm_rank(now))
            || old.deleted != new.deleted
            || old.key != new.key
            || old.title != new.title
            || old.team != new.team
            || old.project != new.project
            || old.parent != new.parent
            || old.order_step != new.order_step
            || old.status != new.status
            || old.priority != new.priority
            || old.labels != new.labels
            || old.assignee != new.assignee
            || old.added != new.added
            // LLM-645: an approval keeps the status but moves the task to
            // the "Approved, merging" group.
            || old.approved_waiting() != new.approved_waiting()
    }

    /// Filters again after one issue changed: drops issues that went to the
    /// Trash and picks up new ones. The selection stays on its issue, and
    /// the list keeps its scroll, so a status change that moves the issue
    /// to another group does not scroll the list after it. When the issue
    /// left the list, the row that moves up into its place takes the
    /// selection.
    pub fn refilter(&mut self, cx: &mut Context<Self>) {
        self.recompute(Keep::Current { scroll: false }, cx);
    }

    /// The key that names a group in `collapsed`, such as `status:Done`.
    pub fn group_key(&self, title: &str) -> String {
        rows::group_key(self.group, title)
    }

    /// Re-sorts or re-groups and keeps the selected row selected: the same
    /// issue, or the same group header. When the issue's group is now
    /// collapsed, its header takes the selection.
    pub fn refresh_keeping_selection(&mut self, cx: &mut Context<Self>) {
        self.recompute(Keep::Current { scroll: true }, cx);
    }

    fn header_row(&self, title: &str) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| matches!(r, Row::Header { title: t, .. } if t == title))
    }

    /// The header of the collapsed group that holds `id`, if any.
    fn header_of_issue(&self, id: IssueId, cx: &App) -> Option<usize> {
        let i = self.store.read(cx).get(id)?;
        let title: SharedString = match self.group {
            GroupBy::None => return None,
            GroupBy::Status if i.approved_waiting() => rows::APPROVED_GROUP.into(),
            GroupBy::Status => i.status.name.clone(),
            GroupBy::Label => i
                .labels
                .first()
                .map_or("No label".into(), |l| l.name.clone()),
            GroupBy::Assignee => i
                .assignee
                .as_ref()
                .map_or("Unassigned".into(), Assignee::name),
            GroupBy::Parent => i.parent.clone().unwrap_or_else(|| rows::NO_PARENT.into()),
            GroupBy::Project => {
                rows::project_title(i.project.as_deref(), &self.store.read(cx).catalog.projects)
            }
            GroupBy::Priority => crate::model::data::priority_name(i.priority).into(),
        };
        self.header_row(&title)
    }

    /// The header row of the group that row `row` belongs to.
    fn group_header_above(&self, row: usize) -> Option<usize> {
        (0..=row.min(self.rows.len().saturating_sub(1)))
            .rev()
            .find(|&ix| matches!(self.rows[ix], Row::Header { .. }))
    }

    /// Sorts by `key`. The same key again reverses the order.
    pub fn sort_by(&mut self, key: SortKey, cx: &mut Context<Self>) {
        self.sort = if self.sort.0 == key {
            (key, !self.sort.1)
        } else {
            (key, false)
        };
        self.start_motion(ListMotion::wave(Wave::Sort, None), cx);
        self.refresh_keeping_selection(cx);
    }

    pub fn group_by(&mut self, group: GroupBy, cx: &mut Context<Self>) {
        if self.group != group {
            self.start_motion(ListMotion::wave(Wave::Sort, None), cx);
        }
        self.group = group;
        self.refresh_keeping_selection(cx);
    }

    /// Opens or closes the group with header `title`.
    pub fn set_group_collapsed(&mut self, title: &str, collapsed: bool, cx: &mut Context<Self>) {
        let key = self.group_key(title);
        if collapsed {
            if self.collapsed.insert(key) {
                self.start_close(title, cx);
            }
        } else if self.collapsed.remove(&key) {
            self.start_motion(
                ListMotion::wave(
                    Wave::Open,
                    Some(vec![SharedString::from(title.to_string())]),
                ),
                cx,
            );
        }
        // Keep the header selected while its group opens or closes.
        if let Some(row) = self.header_row(title) {
            self.selected = row;
        }
        self.refresh_keeping_selection(cx);
    }

    /// The group of the selected row: its header title and whether it is
    /// collapsed.
    pub fn current_group(&self) -> Option<(SharedString, bool)> {
        let row = self.group_header_above(self.selected)?;
        match &self.rows[row] {
            Row::Header {
                title, collapsed, ..
            } => Some((title.clone(), *collapsed)),
            Row::Issue(_) => None,
        }
    }

    /// The header on the selected row, if the selection is on one.
    pub fn selected_header(&self) -> Option<(SharedString, bool)> {
        match self.rows.get(self.selected) {
            Some(Row::Header {
                title, collapsed, ..
            }) => Some((title.clone(), *collapsed)),
            _ => None,
        }
    }

    pub fn close_all_groups(&mut self, cx: &mut Context<Self>) {
        self.start_close_all(cx);
        let titles: Vec<_> = self
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Header { title, .. } => Some(title.clone()),
                Row::Issue(_) => None,
            })
            .collect();
        for title in titles {
            self.collapsed.insert(self.group_key(&title));
        }
        self.selected = 0;
        self.refresh_keeping_selection(cx);
    }

    pub fn open_all_groups(&mut self, cx: &mut Context<Self>) {
        let prefix = format!("{}:", self.group.label().to_lowercase());
        let before = self.collapsed.len();
        self.collapsed.retain(|k| !k.starts_with(&prefix));
        if self.collapsed.len() != before {
            self.start_motion(ListMotion::wave(Wave::Open, None), cx);
        }
        self.refresh_keeping_selection(cx);
    }

    /// Starts a list animation, with animations on. Its clock starts at
    /// the next frame, so the work of the change itself does not eat into
    /// it.
    fn start_motion(&mut self, motion: ListMotion, cx: &App) {
        if crate::shell::motion::on(cx) {
            self.motion = Some(motion);
        }
    }

    /// A group closes: its rows stay drawn under the header for a moment,
    /// and the rows below slide up over them. Only the rows that can be on
    /// screen are kept.
    fn start_close(&mut self, title: &str, cx: &App) {
        if !crate::shell::motion::on(cx) {
            return;
        }
        let Some(header) = self.header_row(title) else {
            return;
        };
        let ids: Vec<IssueId> = self.rows[header + 1..]
            .iter()
            .map_while(|row| match row {
                Row::Issue(id) => Some(*id),
                Row::Header { .. } => None,
            })
            .take(CLOSING_ROWS)
            .collect();
        if ids.is_empty() {
            return;
        }
        self.start_motion(
            ListMotion {
                kind: MotionKind::Close {
                    title: title.to_string().into(),
                    ids,
                    header: None,
                },
                start: None,
                now: std::time::Instant::now(),
            },
            cx,
        );
    }

    /// Close all groups, with animations on: the fold starts from the rows
    /// as they are now. The list moves to its top at once, under the fold,
    /// which is where it ends up after the close anyway.
    fn start_close_all(&mut self, cx: &App) {
        if !crate::shell::motion::on(cx) {
            return;
        }
        // The list's last layout: its content is one row high per row.
        let Some(size) = self.scroll.0.borrow().last_item_size else {
            return;
        };
        let row = f32::from(size.contents.height) / self.rows.len().max(1) as f32;
        if row <= 0. {
            return;
        }
        let (folds, top) = fold_rows(&self.rows, -f32::from(self.scroll_offset()), row);
        if !folds.iter().any(|f| f.was_open && !f.ids.is_empty()) {
            return;
        }
        self.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(0.)));
        self.start_motion(
            ListMotion {
                kind: MotionKind::CloseAll { folds, top, row },
                start: None,
                now: std::time::Instant::now(),
            },
            cx,
        );
    }

    /// The Close all groups fold, over the list: each group's header with
    /// its rows cropped from the bottom, and the groups below sliding up.
    /// It draws only what shows in the list's window, and takes no clicks.
    fn render_fold(
        &self,
        list_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let motion = self.motion.as_ref()?;
        let MotionKind::CloseAll { folds, top, row } = &motion.kind else {
            return None;
        };
        let (top, row) = (*top, *row);
        let left = crate::shell::motion::closing_left(motion.elapsed());
        let height = f32::from(self.scroll.0.borrow().base_handle.bounds().size.height);
        let px = gpui_kit::px;
        let at = |y: f32, el: AnyElement| {
            div()
                .absolute()
                .top(px(y))
                .left_0()
                .right_0()
                .child(el)
                .into_any_element()
        };
        let mut children = Vec::new();
        let mut y = -top * left;
        for (i, fold) in folds.iter().enumerate() {
            if y >= height {
                break;
            }
            let crop = fold.ids.len() as f32 * row * left;
            if y + row + crop > 0. {
                let Row::Header {
                    title,
                    subtitle,
                    count,
                    label,
                    status,
                    ..
                } = &fold.header
                else {
                    continue;
                };
                let turn = if fold.was_open { left } else { 0. };
                let mut parts = vec![at(
                    0.,
                    self.render_header_row(
                        i,
                        title.clone(),
                        subtitle.clone(),
                        *count,
                        label.clone(),
                        status.clone(),
                        true,
                        Some(turn),
                        list_focused,
                        window,
                        cx,
                    ),
                )];
                for (k, id) in fold.ids.iter().enumerate() {
                    let below = row * (k + 1) as f32;
                    if row * k as f32 >= crop || y + below >= height {
                        break;
                    }
                    if y + below + row <= 0. {
                        continue;
                    }
                    let ghost = GHOST_ROW + i * CLOSING_ROWS + k;
                    parts.push(at(
                        below,
                        self.render_issue_row(ghost, *id, list_focused, window, cx),
                    ));
                }
                children.push(
                    div()
                        .absolute()
                        .top(px(y))
                        .left_0()
                        .right_0()
                        .h(px(row + crop))
                        .overflow_hidden()
                        .children(parts)
                        .into_any_element(),
                );
            }
            y += row + crop;
        }
        // LLM-570: the overlay hides the rows under it, so it draws the
        // page color and the same background images as the panel.
        let scroll = self.scroll.clone();
        let images = crate::shell::backdrop::layer_over(
            &[
                crate::shell::backdrop::Slot::Window,
                crate::shell::backdrop::Slot::List,
            ],
            Some(std::rc::Rc::new(move || {
                scroll.0.borrow().base_handle.offset()
            })),
            cx,
        );
        Some(
            div()
                .absolute()
                .inset_0()
                .overflow_hidden()
                .bg(cx.theme().background)
                .children(images)
                .children(children)
                .child(div().absolute().inset_0().occlude())
                .into_any_element(),
        )
    }

    /// Where `row` is in a running wave, from 0 to 1. 1 when no wave runs
    /// or the row is not in it.
    fn wave_step(&self, row: usize) -> (Wave, f32) {
        let Some(motion) = &self.motion else {
            return (Wave::Open, 1.);
        };
        let MotionKind::Wave { wave, groups } = &motion.kind else {
            return (Wave::Open, 1.);
        };
        if row >= self.rows.len() {
            return (*wave, 1.);
        }
        let elapsed = motion.elapsed();
        let index = match groups {
            // A sort: from the top of the window.
            _ if *wave == Wave::Sort => row.saturating_sub(self.visible_start),
            groups => {
                let Some(header) = self.group_header_above(row) else {
                    return (*wave, 1.);
                };
                let Row::Header { title, .. } = &self.rows[header] else {
                    return (*wave, 1.);
                };
                if header == row || groups.as_ref().is_some_and(|t| !t.contains(title)) {
                    return (*wave, 1.);
                }
                row - header - 1
            }
        };
        (*wave, wave.step(elapsed, index))
    }

    /// How far `row` sits below its place while a group above it closes,
    /// in rem. 0 when none closes.
    fn closing_shift(&self, row: usize) -> f32 {
        let Some(motion) = &self.motion else {
            return 0.;
        };
        match &motion.kind {
            MotionKind::Close {
                ids,
                header: Some(header),
                ..
            } if row > *header && row < self.rows.len() => {
                closing_height(ids.len()) * crate::shell::motion::closing_left(motion.elapsed())
            }
            _ => 0.,
        }
    }

    /// The rows of a closing group, cropped from the bottom as the rows
    /// below slide up. They sit under the header and take no clicks.
    fn render_closing_rows(
        &self,
        title: &str,
        list_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let motion = self.motion.as_ref()?;
        let MotionKind::Close {
            title: closing,
            ids,
            ..
        } = &motion.kind
        else {
            return None;
        };
        if closing.as_ref() != title || motion.start.is_none() {
            return None;
        }
        let left = crate::shell::motion::closing_left(motion.elapsed());
        let ids = ids.clone();
        let rows: Vec<AnyElement> = ids
            .iter()
            .enumerate()
            .map(|(k, id)| self.render_issue_row(GHOST_ROW + k, *id, list_focused, window, cx))
            .collect();
        Some(
            div()
                .absolute()
                .top(gpui_kit::rems(ROW_REM))
                .left_0()
                .right_0()
                .h(gpui_kit::rems(closing_height(ids.len()) * left))
                .overflow_hidden()
                .children(rows)
                // Over the rows, so a click in the moment they show reaches
                // none of them.
                .child(div().absolute().inset_0().occlude())
                .into_any_element(),
        )
    }

    /// Whether any group in the list is open.
    fn any_group_open(&self) -> bool {
        self.rows.iter().any(|r| {
            matches!(
                r,
                Row::Header {
                    collapsed: false,
                    ..
                }
            )
        })
    }

    /// Selects the first issue row, or the first row when every group is
    /// closed. Filtering uses this, so Enter picks the first match.
    pub fn select_first(&mut self, cx: &mut Context<Self>) {
        let row = self
            .rows
            .iter()
            .position(|r| matches!(r, Row::Issue(_)))
            .unwrap_or(0);
        self.select(row, cx);
    }

    /// Selects `row`. Group headers can be selected too, so the keyboard can
    /// open and close groups.
    pub fn select(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let row = row.min(self.rows.len() - 1);
        self.selected = row;
        // Show the group header above the first issue too.
        let scroll_to = if row == 1 && matches!(self.rows[0], Row::Header { .. }) {
            0
        } else {
            row
        };
        self.scroll
            .scroll_to_item(scroll_to, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// The width at which this list shows every column and fits most of
    /// its titles. The task view beside it grows only past this width.
    pub fn comfortable_width(&self, rem_size: Pixels, cx: &App) -> Pixels {
        // The project column takes no room from the task view: when room is
        // short, the less useful columns hide before it does.
        let mut hidden = self.layout_hidden(cx);
        if !hidden.contains(&Column::Project) {
            hidden.push(Column::Project);
        }
        columns::comfortable_width_for(&self.demand, rem_size, &hidden)
    }

    /// What the titles and labels on the list ask of the columns.
    #[cfg(test)]
    pub(crate) fn demand(&self) -> columns::Demand {
        self.demand
    }

    /// Marks `id`, or clears its mark, and makes it the range anchor.
    pub fn toggle_marked(&mut self, id: IssueId) {
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        self.anchor = Some(id);
        self.range_base = self.marked.clone();
    }

    /// Clears every mark and the range anchor.
    pub fn clear_marks(&mut self) {
        self.marked.clear();
        self.range_base.clear();
        self.anchor = None;
    }

    /// Makes the range from the anchor to `id` the marked range, both ends
    /// included. The anchor stays, so a nearer shift-click shrinks the range
    /// and one past the anchor flips it. Marks made outside the range stay.
    /// Without an anchor in the list, the range starts at the selected row.
    /// Group headers in the range are skipped.
    pub fn mark_range(&mut self, id: IssueId) {
        let Some(to) = self.row_of(id) else {
            return;
        };
        let anchored = self.anchor.and_then(|a| self.row_of(a));
        if anchored.is_none() {
            self.anchor = Some(self.selected_issue().unwrap_or(id));
            self.range_base = self.marked.clone();
        }
        let from = anchored.unwrap_or(self.selected.min(self.rows.len().saturating_sub(1)));
        let (lo, hi) = (from.min(to), from.max(to));
        self.marked = self.range_base.clone();
        for row in &self.rows[lo..=hi] {
            if let Row::Issue(id) = row {
                self.marked.insert(*id);
            }
        }
    }

    pub fn move_down(&mut self, cx: &mut Context<Self>) {
        if self.selected + 1 < self.rows.len() {
            self.select(self.selected + 1, cx);
        }
    }

    pub fn move_up(&mut self, cx: &mut Context<Self>) {
        if self.selected > 0 {
            self.select(self.selected - 1, cx);
        }
    }

    /// What the list says when it shows no rows.
    #[cfg(test)]
    pub(crate) fn empty_text(&self, cx: &App) -> Option<SharedString> {
        self.empty_state(cx).map(|e| match e {
            Empty::Loader(text) | Empty::Note(text) => text,
        })
    }

    /// What the list shows in place of rows. The first connect shows
    /// nothing for [`CONNECT_LOADER_AFTER`], so a fast one never flashes.
    ///
    /// [`CONNECT_LOADER_AFTER`]: crate::model::activity::CONNECT_LOADER_AFTER
    pub(crate) fn empty_state(&self, cx: &App) -> Option<Empty> {
        if !self.rows.is_empty() {
            return None;
        }
        let store = self.store.read(cx);
        Some(Empty::Note(match (&store.connection, &self.scope) {
            // The cache shows while the live load runs (LLM-625). A scope
            // it leaves empty says nothing until that arrives.
            _ if store.cached => return None,
            (Connection::Connecting, _) if store.is_empty() => {
                return store
                    .slow_connect
                    .then(|| Empty::Loader("Connecting to the database…".into()));
            }
            (Connection::Offline(reason), _) if store.is_empty() => {
                format!("Cannot reach the llmtodo server: {reason}").into()
            }
            (Connection::DatabaseDown { host, .. }, _) if store.is_empty() => match host {
                Some(host) => format!("Shared database unreachable at {host}. Retrying").into(),
                None => "Shared database unreachable. Retrying".into(),
            },
            // The first load fills the list in pages (LLM-470).
            (_, _) if store.is_empty() && store.loading.is_some() => {
                let (loaded, total) = store.loading.unwrap_or_default();
                return Some(Empty::Loader(
                    crate::model::activity::loading_text(loaded, total).into(),
                ));
            }
            (_, Scope::Trash) if self.query.is_empty() => "The Trash is empty".into(),
            (_, Scope::View(name)) if store.view.as_ref().is_none_or(|v| v.name != *name) => {
                format!("Loading {name}…").into()
            }
            _ if store.iter().all(|i| i.deleted) => "No issues yet".into(),
            _ if self.query.is_empty() => {
                format!("No issues in {}", self.scope.name(&store.catalog)).into()
            }
            _ => "No issue matches the filter".into(),
        }))
    }

    /// Collapse all, or expand all when every group is closed, like the
    /// button in VS Code's explorer. Only shown while the list is grouped.
    /// Whether the list is wide enough to show `column`.
    /// The columns the layout leaves out: the owner's hidden columns, and
    /// the status while the groups already name it. The status comes back
    /// on its own under another grouping, and the owner's setting stays.
    fn layout_hidden(&self, cx: &App) -> Vec<Column> {
        let mut hidden = self.hidden_columns.clone();
        // Simplify UI keeps only its columns. The owner's own choice stays
        // saved, so turning it off brings the list back as it was.
        for column in Column::ALL {
            if crate::shell::simplify::hides_column(column, cx) && !hidden.contains(&column) {
                hidden.push(column);
            }
        }
        if self.group == GroupBy::Status && !hidden.contains(&Column::Status) {
            hidden.push(Column::Status);
        }
        // The order line belongs to the parent groups.
        if self.group != GroupBy::Parent && !hidden.contains(&Column::Order) {
            hidden.push(Column::Order);
        }
        // A project's own list names its project in the sidebar.
        if !self.scope.mixes_projects() && !hidden.contains(&Column::Project) {
            hidden.push(Column::Project);
        }
        hidden
    }

    /// The slug of the project whose group has header `title`, under
    /// "group by project". None for the tasks with no project.
    fn project_of_title(&self, title: &str, cx: &App) -> Option<SharedString> {
        if title == rows::NO_PROJECT {
            return None;
        }
        let projects = &self.store.read(cx).catalog.projects;
        Some(
            projects
                .iter()
                .find(|p| p.name.as_ref() == title)
                .map_or_else(|| title.to_string().into(), |p| p.key.clone()),
        )
    }

    /// The project cell of a task row: the project's icon and name. Empty
    /// for a task with no project, so a click there opens the task.
    ///
    /// A click on the icon or name opens the project, as its sidebar row
    /// does (LLM-304). The row neither sees the click nor shows as pressed.
    fn project_cell(
        &self,
        row: usize,
        slug: Option<&str>,
        muted: gpui_kit::Hsla,
        cx: &App,
    ) -> AnyElement {
        let Some(slug) = slug else {
            return div().into_any_element();
        };
        let catalog = &self.store.read(cx).catalog;
        let name = rows::project_title(Some(slug), &catalog.projects);
        let icon = crate::shell::icons::project_icon(&catalog.project_style(slug), muted, cx);
        let fg = cx.theme().foreground;
        let events = self.events.clone();
        let scope = Scope::Project(SharedString::from(slug.to_string()));
        let target = h_flex()
            .id(("project", row))
            .test_support()
            .max_w_full()
            .min_w_0()
            // The padding gives the hover fill room. The negative margin
            // keeps the icon in line with the column heading.
            .ml_neg_1()
            .px_1()
            .py_0p5()
            .gap_1p5()
            .rounded_sm()
            .cursor_pointer()
            .text_color(muted)
            .hover(move |s| s.text_color(fg).bg(fg.opacity(0.12)))
            .active(move |s| s.text_color(fg).bg(fg.opacity(0.28)))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                events.emit(ViewEvent::PickScope(scope.clone()), window, cx);
            })
            .child(icon.small().flex_none())
            .child(div().min_w_0().truncate().child(name));
        // On the outside, so the cell still sees the press but the row does
        // not: the row neither shows as pressed nor starts a drag.
        h_flex()
            .w_full()
            .min_w_0()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation()
            })
            .child(target)
            .into_any_element()
    }

    /// Whether the rows draw `column`: it shows, or it fades in or out.
    fn shows(&self, column: Column) -> bool {
        self.layout.draws(column)
    }

    /// With animations on, a column that the list hides or brings back
    /// fades out or in while its width shrinks or grows (LLM-219). A fade
    /// starts only when the set of columns changes, not on every width
    /// change, so a live resize starts one fade per column that crosses
    /// its limit. The list draws again each frame until the fades end.
    ///
    /// The LLM status column eases between its full and its narrow width
    /// the same way, in the same time (LLM-236).
    fn fade_columns(&mut self, layout: &mut columns::Layout, window: &mut Window, cx: &App) {
        // Before the first layout every column shows. Fading out the ones
        // the real width hides would play at each start.
        if self.width.get().is_none() {
            return;
        }
        let before = self.planned_columns.replace(layout.columns.clone());
        let compact = layout.llm_compact();
        let was_compact = self.planned_llm_compact.replace(compact);
        if !crate::shell::motion::on(cx) {
            self.column_fades.clear();
            self.llm_width.clear();
            return;
        }
        let now = cx.background_executor().now();
        if let Some(before) = before {
            for column in Column::ALL {
                let shown = layout.columns.contains(&column);
                if before.contains(&column) != shown {
                    self.column_fades.change(column, shown, now);
                }
            }
        }
        if was_compact.is_some_and(|was| was != compact) {
            self.llm_width.change((), !compact, now);
        }
        let fading = self.column_fades.settle(now);
        let easing = self.llm_width.settle(now);
        if !fading && !easing {
            return;
        }
        layout.fade = self.column_fades.all(now).collect();
        // The labels column fades out at the width it had.
        if !layout.columns.contains(&Column::Labels) && layout.fading(Column::Labels).is_some() {
            layout.labels = self.layout.labels;
        }
        if let Some(full) = self.llm_width.get((), now) {
            let (narrow, wide) = (columns::LLM_COMPACT_REM, columns::LLM_BADGE_REM);
            layout.llm = gpui_kit::rems(narrow + (wide - narrow) * full);
        }
        window.request_animation_frame();
    }

    /// Hides `column`, or shows it again. The title always shows.
    pub fn toggle_column(&mut self, column: Column, cx: &mut Context<Self>) {
        // Simplify UI hides it anyway: a toggle would change the saved
        // choice with nothing to see (LLM-586).
        if column == Column::Title || crate::shell::simplify::hides_column(column, cx) {
            return;
        }
        match self.hidden_columns.iter().position(|c| *c == column) {
            Some(ix) => {
                self.hidden_columns.remove(ix);
            }
            None => self.hidden_columns.push(column),
        }
        cx.notify();
    }

    fn collapse_all_button(&self) -> Option<AnyElement> {
        if self.group == GroupBy::None {
            return None;
        }
        let open = self.any_group_open();
        let events = self.events.clone();
        let card = Card::text(if open {
            "Collapse all groups (zM)"
        } else {
            "Expand all groups (zR)"
        });
        Some(with_card(
            "collapse-all-tip",
            Button::new("collapse-all")
                .ghost()
                .xsmall()
                .icon(if open {
                    IconName::ChevronsDownUp
                } else {
                    IconName::ChevronsUpDown
                })
                .on_click(move |_, window, cx| {
                    events.emit(
                        if open {
                            ViewEvent::CloseAllGroups
                        } else {
                            ViewEvent::OpenAllGroups
                        },
                        window,
                        cx,
                    );
                }),
            card,
        ))
    }

    /// The badge in the LLM status column: `Locked` while an agent holds a
    /// claim, `Analyzing` while one reads or fills in the task. It grows in
    /// when the state starts and shrinks away when it ends. A spring drives
    /// both ways, so a quick change mid-animation reverses smoothly.
    ///
    /// The badge is as wide as the column, `width`. When the list is short
    /// of room the column narrows to the icon, and the age text hides. The
    /// tooltip still shows the full card (LLM-236).
    fn render_llm_badge(
        issue: &Issue,
        width: gpui_kit::Rems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let now = jiff::Timestamp::now();
        let state = issue.llm_status(now);
        let spring = cx.theme().motion_tokens().spring_control;
        // Keyed by ID, so a team move does not restart the animation.
        let target = if state.is_some() { 1.0_f32 } else { 0.0 };
        let progress: f32 = gpui_kit::base::spring(
            widgets::issue_part("llm", issue.id),
            target,
            spring,
            window,
            cx,
        )
        .clamp(0., 1.);
        if progress <= 0.001 {
            return None;
        }
        let theme = cx.theme();
        // The workspace clock redraws the list each minute, so the age
        // counts up and an expired mark goes away.
        let (icon, age, card, bg, fg, kind) = match &state {
            // The state just ended and the badge shrinks away. It keeps a
            // neutral fill and no content for those few frames.
            None => (
                None,
                String::new(),
                crate::shell::tooltip::Card::default(),
                theme.muted,
                theme.muted_foreground,
                "llm-ending",
            ),
            Some(LlmStatus::Locked(claim)) => {
                let (bg, fg) = crate::shell::theme::locked_badge(theme);
                (
                    Some(IconName::Lock),
                    claim.badge(now),
                    crate::shell::tooltip::Card::claim(claim, now),
                    bg,
                    fg,
                    "llm-locked",
                )
            }
            // Analyzing stays monochrome: only Locked has the owner's color.
            Some(LlmStatus::Analyzing(mark)) => (
                Some(IconName::Eye),
                mark.age(now),
                crate::shell::tooltip::Card::analyzing(mark, now),
                theme.muted,
                theme.muted_foreground,
                "llm-analyzing",
            ),
        };
        let age: SharedString = age.into();
        let text = columns::llm_shows_text(width);
        Some(
            div()
                .id(widgets::issue_part(kind, issue.id))
                .test_support()
                .h_5()
                .flex()
                .items_center()
                .overflow_hidden()
                // The full badge is as wide as the column.
                .w(gpui_kit::rems(width.0 * progress))
                .opacity(progress)
                .child(
                    h_flex()
                        .flex_none()
                        .w(width)
                        .overflow_hidden()
                        .h_5()
                        .gap_1()
                        .px_1p5()
                        .rounded(theme.radius)
                        .text_xs()
                        .bg(bg)
                        .text_color(fg)
                        .children(icon.map(|icon| Icon::new(icon).xsmall().flex_none()))
                        .when(text, |this| {
                            this.child(
                                div()
                                    .id(widgets::issue_part("llm-age", issue.id))
                                    .test_support()
                                    .min_w_0()
                                    .truncate()
                                    .child(age),
                            )
                        }),
                )
                .tooltip(card.builder())
                .into_any_element(),
        )
    }

    /// A group header. A click or Enter opens and closes the group. Under
    /// "group by status", dropping a task here moves it to this status.
    #[allow(clippy::too_many_arguments)]
    fn render_header_row(
        &self,
        row: usize,
        title: SharedString,
        subtitle: Option<SharedString>,
        count: usize,
        label: Option<Label>,
        status: Option<Status>,
        collapsed: bool,
        turn: Option<f32>,
        list_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = label.map(|l| label_color(l.color, cx));
        // With animations on, one chevron turns between closed and open.
        // The Close all groups fold sets its turn itself.
        let chevron = if crate::shell::motion::on(cx) {
            let turn = turn.unwrap_or_else(|| {
                crate::shell::motion::turn(
                    gpui_kit::ElementId::Name(
                        format!("group-turn-{}", self.group_key(&title)).into(),
                    ),
                    !collapsed,
                    window,
                    cx,
                )
            });
            Icon::new(IconName::ChevronRight)
                .rotate(gpui_kit::radians(turn * std::f32::consts::FRAC_PI_2))
        } else {
            Icon::new(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
        };
        let theme = cx.theme();
        let selected = row == self.selected;
        let rest = theme.muted.opacity(0.5);
        let hover = theme.muted;
        let pressed = crate::shell::theme::row_pressed(theme);
        let selected_hover = crate::shell::theme::selection_hover(theme);
        let drop = theme.foreground.opacity(0.16);
        let selected_bg = crate::shell::theme::selection_bg(theme, list_focused);
        let toggle_title = title.clone();
        let events = self.events.clone();
        let drop_events = self.events.clone();
        let fill = crate::shell::motion::Fill {
            rest: Some(if selected { selected_bg } else { rest }),
            hover: if selected { selected_hover } else { hover },
            pressed,
        };
        let muted_fg = theme.muted_foreground;
        let fg = theme.foreground;
        let mono = theme.mono_font_family.clone();
        // Under "group by project", the project's icon before its name.
        let project_icon = (self.group == GroupBy::Project)
            .then(|| self.project_of_title(&title, cx))
            .flatten()
            .map(|slug| {
                let style = self.store.read(cx).catalog.project_style(&slug);
                crate::shell::icons::project_icon(&style, muted_fg, cx)
            });
        // Under "group by priority", the level's icon before its name.
        let priority_icon = (self.group == GroupBy::Priority)
            .then(|| {
                crate::shell::icons::PRIORITIES
                    .into_iter()
                    .find(|p| crate::model::data::priority_name(*p) == title.as_ref())
            })
            .flatten()
            .map(|p| Icon::new(p.icon()).small().text_color(muted_fg));
        let success = theme.success;
        let frame = crate::shell::motion::fill_under(
            h_flex().id(("row", row)),
            gpui_kit::ElementId::Name(format!("group-fill-{}", self.group_key(&title)).into()),
            fill,
            gpui_kit::px(0.),
            self.fill_layer(cx),
            window,
            cx,
        );
        let shift = self.closing_shift(row);
        let closing = self.render_closing_rows(&title, list_focused, window, cx);
        frame
            .when(shift > 0., |this| this.top(gpui_kit::rems(shift)))
            .children(closing)
            .test_support()
            .w_full()
            .h_7()
            .px_2()
            .gap_2()
            .text_xs()
            .cursor_pointer()
            .child(chevron.small().text_color(muted_fg))
            .when_some(color, |this, color| {
                this.child(div().size_2().rounded_full().bg(color))
            })
            .when_some(project_icon, |this, icon| this.child(icon.small()))
            .children(priority_icon)
            .when_some(status.clone(), |this, status| {
                this.child(
                    Icon::new(status.icon())
                        .small()
                        .text_color(if status.is_done() { success } else { muted_fg }),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_color(fg)
                    .when(subtitle.is_some(), |this| this.font_family(mono.clone()))
                    .child(title.clone()),
            )
            .when_some(subtitle, |this, subtitle| {
                this.child(div().min_w_0().truncate().text_color(fg).child(subtitle))
            })
            .child(
                div()
                    .flex_none()
                    .text_color(muted_fg)
                    .child(count.to_string()),
            )
            .on_click(move |_, window, cx| {
                events.emit(
                    ViewEvent::ClickHeader {
                        row,
                        title: toggle_title.to_string(),
                        collapsed,
                    },
                    window,
                    cx,
                );
            })
            .when(self.group == GroupBy::Parent, |this| {
                let parent = (title.as_ref() != rows::NO_PARENT).then(|| title.clone());
                let events = self.events.clone();
                this.drag_over::<DraggedIssue>(move |s, _, _, _| s.bg(drop))
                    .on_drop(move |dragged: &DraggedIssue, window, cx| {
                        events.emit(
                            ViewEvent::OnIssue(
                                dragged.issue,
                                IssueAction::SetParent(parent.clone()),
                            ),
                            window,
                            cx,
                        );
                    })
            })
            .when_some(
                status.filter(|_| self.group == GroupBy::Status),
                |this, status| {
                    this.drag_over::<DraggedIssue>(move |s, _, _, _| s.bg(drop))
                        .on_drop(move |dragged: &DraggedIssue, window, cx| {
                            drop_events.emit(
                                ViewEvent::OnIssue(
                                    dragged.issue,
                                    IssueAction::SetStatus(status.clone()),
                                ),
                                window,
                                cx,
                            );
                        })
                },
            )
            .into_any_element()
    }

    fn render_row(
        &self,
        row: usize,
        list_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = match &self.rows[row] {
            Row::Issue(id) => *id,
            Row::Header {
                title,
                subtitle,
                count,
                label,
                status,
                collapsed,
            } => {
                return self.render_header_row(
                    row,
                    title.clone(),
                    subtitle.clone(),
                    *count,
                    label.clone(),
                    status.clone(),
                    *collapsed,
                    None,
                    list_focused,
                    window,
                    cx,
                );
            }
        };
        self.render_issue_row(row, id, list_focused, window, cx)
    }

    /// Where the rows draw their fills: under the list, so a hover fade
    /// does not draw the list (LLM-345). None while a list animation runs or
    /// a drag is on: the rows then move, fade or take the drop color, so
    /// they draw their own fills, as the list draws each frame anyway.
    fn fill_layer(&self, cx: &App) -> Option<&Entity<crate::shell::motion::FillLayer>> {
        (self.motion.is_none() && !cx.has_active_drag()).then_some(&self.fill_layer)
    }

    /// The box that marks a task. It shows on the hovered row, and on every
    /// row while any task is marked. A click toggles the mark and leaves the
    /// open task alone; shift-click marks a range.
    fn mark_box(
        &self,
        row: usize,
        id: IssueId,
        marked: bool,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, page, muted) = (theme.foreground, theme.background, theme.muted_foreground);
        let always = !self.marked.is_empty();
        let events = self.events.clone();
        let square = div()
            .id(("row-check-box", row))
            .size_3p5()
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .map(|this| {
                if marked {
                    this.bg(fg)
                        .group_hover(CHECK_GROUP, move |s| s.bg(fg.opacity(0.8)))
                        .group_active(CHECK_GROUP, move |s| s.bg(fg.opacity(0.6)))
                        .child(Icon::new(IconName::Check).xsmall().text_color(page))
                } else {
                    this.border_1()
                        .border_color(muted)
                        .group_hover(CHECK_GROUP, move |s| {
                            s.border_color(fg).bg(fg.opacity(0.12))
                        })
                        .group_active(CHECK_GROUP, move |s| {
                            s.border_color(fg).bg(fg.opacity(0.28))
                        })
                }
            });
        let target = h_flex()
            .id(("row-check", row))
            .test_support()
            .group(CHECK_GROUP)
            .size_full()
            .justify_center()
            .cursor_pointer()
            .when(!always, |this| {
                this.opacity(0.).group_hover(ROW_GROUP, |s| s.opacity(1.))
            })
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                let click = if event.modifiers().shift {
                    RowClick::Range
                } else {
                    RowClick::Toggle
                };
                events.emit(ViewEvent::ClickRow { id, click }, window, cx);
            })
            .child(square)
            .tooltip(
                Card::text(if marked {
                    "Unselect this task (x)"
                } else {
                    "Select this task (x)"
                })
                .builder(),
            );
        // On the outside, so the box still sees the press but the row does
        // not: the row neither shows as pressed nor starts a drag.
        div()
            .size_full()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation()
            })
            .child(target)
    }

    /// One task's row.
    fn render_issue_row(
        &self,
        row: usize,
        id: IssueId,
        list_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.drawn.borrow_mut().insert(id);
        // A shared copy: one counter bump, not a copy of the issue.
        let Some(issue) = self.store.read(cx).get_shared(id) else {
            return div().id(("row", row)).h_7().into_any_element();
        };
        let selected = row == self.selected;
        let saving = self.store.read(cx).is_saving(id);
        let closed = issue.status.is_closed();
        let struck = self.strike_done && issue.status.is_done();
        let layout = self.layout.clone();
        let llm = Self::render_llm_badge(&issue, layout.llm, window, cx);
        let marked = self.marked.contains(&issue.id);
        let theme = cx.theme();
        let hover = theme.list_hover;
        let pressed = crate::shell::theme::row_pressed(theme);
        let selected_hover = crate::shell::theme::selection_hover(theme);
        // A selection in a list without focus is drawn fainter.
        let selected_bg = crate::shell::theme::selection_bg(theme, list_focused);
        // A claimed row has no tint of its own: the Locked badge in the
        // LLM column marks it.
        let muted = theme.muted_foreground;
        let key = widgets::issue_key(
            ("row-key", row).into(),
            &issue,
            self.events.clone(),
            muted,
            cx,
        )
        .into_any_element();
        let deps = widgets::dependency_badge(&issue, muted, cx);
        // Every marked row is highlighted, also when the list has no focus.
        // The cursor row stays visible inside a run of marked rows.
        let marked_bg = theme.list_active;
        let cursor_on_marked = theme.foreground.opacity(0.13);
        let cursor_on_marked_hover = theme.foreground.opacity(0.16);
        let filled = selected || marked;
        let hover = match (selected && marked, filled) {
            (true, _) => cursor_on_marked_hover,
            (false, true) => selected_hover,
            (false, false) => hover,
        };
        let rest = match (selected, marked) {
            (true, true) => Some(cursor_on_marked),
            (true, false) => Some(selected_bg),
            (false, true) => Some(marked_bg),
            (false, false) => None,
        };
        let check = self.mark_box(row, id, marked, cx);
        let click_events = self.events.clone();
        let frame = crate::shell::motion::fill_under(
            columns::row_frame().id(("row", row)),
            widgets::issue_part("row-fill", issue.id),
            crate::shell::motion::Fill {
                rest,
                hover,
                pressed,
            },
            gpui_kit::px(0.),
            self.fill_layer(cx),
            window,
            cx,
        );
        let (wave, step) = self.wave_step(row);
        let shift = self.closing_shift(row);
        wave.place(frame, step)
            .when(shift > 0., |this| this.top(gpui_kit::rems(shift)))
            .test_support()
            .group(ROW_GROUP)
            .relative()
            .text_sm()
            .cursor_pointer()
            .when(self.shows(Column::Project), |this| {
                let project = self.project_cell(row, issue.project.as_deref(), muted, cx);
                this.child(cell_with(Column::Project, &layout, project))
            })
            .when(self.shows(Column::Check), |this| {
                this.child(cell_with(Column::Check, &layout, check))
            })
            .when(self.shows(Column::Llm), |this| {
                this.child(cell_with(Column::Llm, &layout, div().children(llm)))
            })
            .when(self.shows(Column::Order), |this| {
                let mark = self.order.get(row).copied().flatten();
                this.child(cell_with(Column::Order, &layout, order_cell(mark, cx)))
            })
            .when(self.shows(Column::Priority), |this| {
                this.child(cell_with(
                    Column::Priority,
                    &layout,
                    priority_cell(&issue, muted),
                ))
            })
            .when(self.shows(Column::Status), |this| {
                this.child(cell_with(
                    Column::Status,
                    &layout,
                    status_cell(&issue, muted, cx),
                ))
            })
            .when(self.shows(Column::Key), |this| {
                this.child(cell_with(Column::Key, &layout, key))
            })
            .child(cell_with(Column::Title, &layout, {
                let title = div()
                    .id(if struck { "title-struck" } else { "title" })
                    .test_support()
                    .w_full()
                    .truncate()
                    .when(closed, |this| this.text_color(muted))
                    .when(struck, |mut this| {
                        this.text_style().strikethrough = Some(gpui_kit::StrikethroughStyle {
                            thickness: gpui_kit::px(1.),
                            color: Some(muted.opacity(0.6)),
                        });
                        this
                    })
                    .child(issue.title.clone());
                // The verdict badge follows the title (LLM-593).
                let badge = widgets::review_badge(
                    widgets::issue_part("row-review", issue.id),
                    issue.review_badge(),
                    cx,
                );
                // A write that waits past its delay marks its row, quietly
                // (LLM-470). The status bar says "Saving…" beside it.
                if saving || badge.is_some() {
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .child(title.w_auto().min_w_0())
                        .children(badge)
                        .when(saving, |this| {
                            this.child(
                                div()
                                    .id("row-saving")
                                    .test_support()
                                    .flex_none()
                                    .text_color(muted)
                                    .child(Icon::new(IconName::CloudUpload).xsmall()),
                            )
                        })
                        .into_any_element()
                } else {
                    title.into_any_element()
                }
            }))
            // As many tags as fit, then "+N" for the rest. The last tag
            // shown is cut off if it must be.
            .when(self.shows(Column::Labels), |this| {
                let fit = columns::labels_that_fit(
                    issue.labels.iter().map(|label| label.name.chars().count()),
                    layout.labels,
                );
                let rest = issue.labels.len() - fit;
                let tags = issue.labels.iter().take(fit).map(|l| widgets::tag(l, cx));
                this.child(cell_with(
                    Column::Labels,
                    &layout,
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .children(tags.enumerate().map(|(ix, tag)| {
                            if ix + 1 == fit {
                                tag.min_w_0().truncate()
                            } else {
                                tag.flex_none()
                            }
                        }))
                        .when(rest > 0, |this| {
                            this.child(
                                div()
                                    .id("labels-more")
                                    .test_support()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("+{rest}")),
                            )
                        }),
                ))
            })
            .when(self.shows(Column::Deps), |this| {
                this.child(cell_with(Column::Deps, &layout, div().children(deps)))
            })
            .when(self.shows(Column::Waiting), |this| {
                this.child(cell_with(
                    Column::Waiting,
                    &layout,
                    h_flex()
                        .w_full()
                        .justify_center()
                        .children(widgets::waiting_on(
                            widgets::issue_part("waiting", issue.id),
                            issue.waiting_on,
                            cx,
                        )),
                ))
            })
            .when(self.shows(Column::Assignee), |this| {
                this.child(cell_with(
                    Column::Assignee,
                    &layout,
                    assignee_cell(&issue, muted),
                ))
            })
            .when(self.shows(Column::Cost), |this| {
                this.child(cell_with(
                    Column::Cost,
                    &layout,
                    right_mono_text(muted, cx)
                        .children(issue.cost.map(crate::model::data::format_cost)),
                ))
            })
            .when(self.shows(Column::Time), |this| {
                this.child(cell_with(
                    Column::Time,
                    &layout,
                    right_mono_text(muted, cx).children(
                        issue
                            .active_seconds
                            .map(llmtodo_client::types::format_active_time),
                    ),
                ))
            })
            .when(self.shows(Column::Added), |this| {
                this.child(cell_with(
                    Column::Added,
                    &layout,
                    right_mono_text(muted, cx).child(issue.added.short()),
                ))
            })
            // A click selects the task and opens it to the side. Focus stays
            // in the list, so j / k keep working.
            // Shift-click marks a range; cmd-click marks one task.
            .on_click(move |event, window, cx| {
                let click = row_click(event.modifiers(), cx);
                click_events.emit(ViewEvent::ClickRow { id, click }, window, cx);
            })
            // Under "group by status", drag a task onto another group, or
            // onto any task in it, to change its status.
            .when(self.group == GroupBy::Status, |this| {
                self.with_status_drag(this, &issue, cx)
            })
            // Under "group by parent", drag a task onto another group, or
            // onto any task in it, to give it that parent.
            .when(self.group == GroupBy::Parent, |this| {
                self.with_parent_drag(this, &issue, cx)
            })
            .context_menu(crate::shell::issue_menu::issue_menu(
                self.store.clone(),
                self.events.clone(),
                issue.id,
            ))
            .into_any_element()
    }

    /// A canvas that records the list's width after layout.
    fn measure_width(
        &self,
        rem_size: gpui_kit::Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        // Records the list's width after layout. When the new width fits
        // other columns, the list draws again with them.
        let width = self.width.clone();
        let entity = cx.entity_id();
        let hidden = self.layout_hidden(cx);
        let demand = self.demand;
        gpui_kit::canvas(
            move |bounds, _, cx| {
                let old = width.replace(Some(bounds.size.width));
                if columns::plan(old, rem_size, &hidden, &demand)
                    != columns::plan(Some(bounds.size.width), rem_size, &hidden, &demand)
                {
                    cx.notify(entity);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// The filter field, the grouping menu and the button that folds groups.
    fn render_filter_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let collapse_all = self.collapse_all_button();
        let border = cx.theme().border;
        let (down_events, up_events) = (self.events.clone(), self.events.clone());
        let group_events = self.events.clone();
        let new_events = self.events.clone();
        let list = cx.entity();
        h_flex()
            .key_context("Filter")
            // The filter is a single line, so Up and Down move the
            // list selection instead of the caret.
            .capture_action(move |_: &ed::MoveDown, window, cx| {
                cx.stop_propagation();
                down_events.emit(ViewEvent::MoveDown, window, cx);
            })
            .capture_action(move |_: &ed::MoveUp, window, cx| {
                cx.stop_propagation();
                up_events.emit(ViewEvent::MoveUp, window, cx);
            })
            .id("filter-bar")
            .test_support()
            // The task view's header lines up with this bar.
            .h(crate::shell::widgets::top_bar_height(window))
            .flex_none()
            .items_center()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .child(with_card(
                "add-ticket-tip",
                div()
                    .relative()
                    .child(
                        Button::new("add-ticket")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add ticket")
                            .on_click(move |_, window, cx| {
                                new_events.emit(ViewEvent::NewIssue, window, cx);
                            }),
                    )
                    // Unsent text waits in the form for this place.
                    .when(self.draft_kept, |this| {
                        this.child(
                            div()
                                .id("add-ticket-dot")
                                .test_support()
                                .absolute()
                                .top(gpui_kit::px(2.))
                                .right(gpui_kit::px(2.))
                                .size(gpui_kit::px(6.))
                                .rounded_full()
                                .bg(cx.theme().primary),
                        )
                    }),
                Card::text(if self.draft_kept {
                    "Add a ticket (c). Your unsent text is kept"
                } else {
                    "Add a ticket (c)"
                }),
            ))
            .child(
                crate::shell::widgets::text_input(&self.filter)
                    .prefix(Icon::new(IconName::Search).small()),
            )
            .child(self.filter_button())
            .when_some(self.saved_filter_button(cx), |this, button| {
                this.child(button)
            })
            .child(with_card(
                "group-tip",
                Button::new("group")
                    .ghost()
                    .small()
                    .icon(IconName::LayoutList)
                    .label(format!("Group: {}", self.group.label()))
                    .selected(self.group != GroupBy::None)
                    .dropdown_menu(move |menu, _, cx| {
                        let current = list.read(cx).group;
                        [
                            GroupBy::None,
                            GroupBy::Status,
                            GroupBy::Priority,
                            GroupBy::Label,
                            GroupBy::Assignee,
                            GroupBy::Parent,
                            GroupBy::Project,
                        ]
                        .into_iter()
                        .fold(menu, |menu, group| {
                            let events = group_events.clone();
                            menu.item(
                                PopupMenuItem::new(group.label())
                                    .checked(group == current)
                                    .on_click(move |_, window, cx| {
                                        events.emit(ViewEvent::GroupBy(group), window, cx);
                                    }),
                            )
                        })
                    }),
                Card::text("Change grouping (:group)"),
            ))
            // Next to the grouping it acts on. In the column header
            // it would push the cells out of line with the rows.
            .when_some(collapse_all, |this, button| this.child(button))
    }

    /// The filter panel button. It shows how many filter words are on, and
    /// opens or closes the filter panel.
    fn filter_button(&self) -> AnyElement {
        let words = self.query.word_count();
        let events = self.events.clone();
        let button = Button::new("filter-panel")
            .ghost()
            .small()
            .icon(IconName::ListFilter)
            .when(words > 0, |b| b.label(words.to_string()))
            .selected(words > 0 || self.filter_panel_open)
            .on_click(move |_, window, cx| {
                events.emit(ViewEvent::ToggleFilterPanel, window, cx);
            });
        with_card(
            "filter-panel-tip",
            button,
            Card::text("Filter panel (:filters)"),
        )
    }

    /// The saved filter button, when the server has a saved view. It shows
    /// the open view's name, or only its icon.
    fn saved_filter_button(&self, cx: &App) -> Option<AnyElement> {
        if self.store.read(cx).catalog.views.is_empty() {
            return None;
        }
        let open = filter_menu::open_view(&self.scope);
        let button = Button::new("saved-filters")
            .ghost()
            .small()
            .icon(IconName::Funnel)
            .selected(open.is_some())
            .when_some(open, |b, name| b.label(name))
            .dropdown_menu(filter_menu::saved_filter_menu(
                self.store.clone(),
                self.scope.clone(),
                self.events.clone(),
            ));
        Some(with_card(
            "saved-filters-tip",
            button,
            Card::text("Saved filters (:view <name>)"),
        ))
    }

    /// The column titles. The sortable ones are buttons.
    fn render_column_header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let border = theme.border;
        // A button with an empty label shows only an icon: the arrow when
        // it sorts, the lock otherwise. The narrow LLM status column uses it.
        let sort_header = |id: &'static str, label: &'static str, name: &str, key: SortKey| {
            // An icon-only header shows its column's icon at rest.
            let idle = if key == SortKey::Priority {
                IconName::SignalHigh
            } else {
                IconName::Lock
            };
            let active = self.sort.0 == key;
            let events = self.events.clone();
            let arrow = if self.sort.1 {
                IconName::ArrowDown
            } else {
                IconName::ArrowUp
            };
            let button = Button::new(id).ghost().xsmall();
            let button = if label.is_empty() {
                button.icon(if active { arrow } else { idle })
            } else {
                button.label(label).when(active, |b| b.icon(arrow))
            };
            let button = button.selected(active).on_click(move |_, window, cx| {
                events.emit(ViewEvent::SortBy(key), window, cx);
            });
            with_card(
                format!("{id}-tip"),
                button,
                Card::text(format!("Sort by {name}")),
            )
        };
        let muted = theme.muted_foreground;
        let layout = self.layout.clone();
        let label = move |text: &'static str| div().px_1().text_color(muted).child(text);
        // The same frame and cells as an issue row. The bottom line sits on
        // a wrapper.
        let cells = columns::row_frame()
            .h_full()
            .text_xs()
            .when(self.shows(Column::Project), |this| {
                this.child(cell_with(Column::Project, &layout, label("Project")))
            })
            .when(self.shows(Column::Check), |this| {
                this.child(cell_with(Column::Check, &layout, div()))
            })
            .when(self.shows(Column::Llm), |this| {
                this.child(cell_with(
                    Column::Llm,
                    &layout,
                    sort_header(
                        "sort-llm",
                        if columns::llm_shows_text(layout.llm) {
                            "LLM"
                        } else {
                            ""
                        },
                        "LLM status",
                        SortKey::Llm,
                    ),
                ))
            })
            .when(self.shows(Column::Order), |this| {
                this.child(cell_with(Column::Order, &layout, div()))
            })
            .when(self.shows(Column::Priority), |this| {
                this.child(cell_with(
                    Column::Priority,
                    &layout,
                    sort_header("sort-priority", "", "priority", SortKey::Priority),
                ))
            })
            .when(self.shows(Column::Status), |this| {
                this.child(cell_with(
                    Column::Status,
                    &layout,
                    sort_header("sort-status", "Status", "status", SortKey::Status),
                ))
            })
            .when(self.shows(Column::Key), |this| {
                this.child(cell_with(
                    Column::Key,
                    &layout,
                    sort_header("sort-key", "Key", "key", SortKey::Key),
                ))
            })
            .child(cell_with(Column::Title, &layout, label("Title")))
            .when(self.shows(Column::Labels), |this| {
                this.child(cell_with(Column::Labels, &layout, label("Labels")))
            })
            .when(self.shows(Column::Deps), |this| {
                this.child(cell_with(Column::Deps, &layout, div()))
            })
            .when(self.shows(Column::Waiting), |this| {
                this.child(cell_with(Column::Waiting, &layout, div()))
            })
            .when(self.shows(Column::Assignee), |this| {
                this.child(cell_with(Column::Assignee, &layout, div()))
            })
            .when(self.shows(Column::Cost), |this| {
                this.child(cell_with(
                    Column::Cost,
                    &layout,
                    h_flex().w_full().justify_end().child(label("Cost")),
                ))
            })
            .when(self.shows(Column::Time), |this| {
                this.child(cell_with(
                    Column::Time,
                    &layout,
                    h_flex().w_full().justify_end().child(label("Time")),
                ))
            })
            .when(self.shows(Column::Added), |this| {
                this.child(cell_with(
                    Column::Added,
                    &layout,
                    h_flex().w_full().justify_end().child(sort_header(
                        "sort-added",
                        "Added",
                        "added",
                        SortKey::Added,
                    )),
                ))
            });
        let list = cx.weak_entity();
        div()
            .id("column-header")
            .test_support()
            .flex_none()
            .h_7()
            .border_b_1()
            .border_color(border)
            .child(cells)
            // A checklist of the columns. Each box reads the list as the
            // menu draws, so it follows a click while the menu stays open
            // (LLM-656).
            .context_menu(move |menu, _, cx| {
                let (group, mixed) = list
                    .upgrade()
                    .map(|list| {
                        let list = list.read(cx);
                        (list.group, list.scope.mixes_projects())
                    })
                    .unwrap_or((GroupBy::None, false));
                Column::ALL.into_iter().fold(menu, |menu, column| {
                    // Simplify UI decides these columns (LLM-586), so the
                    // owner's own choice waits until it is off.
                    let simplified = crate::shell::simplify::hides_column(column, cx);
                    // The order line shows only under "group by parent".
                    // A project's own list has no project column.
                    let disabled = column == Column::Title
                        || simplified
                        || (column == Column::Order && group != GroupBy::Parent)
                        || (column == Column::Project && !mixed);
                    let read = list.clone();
                    menu.item(crate::shell::checklist::check_item(
                        ("column-item", column as usize),
                        column.label(),
                        move |cx| {
                            !crate::shell::simplify::hides_column(column, cx)
                                && read
                                    .upgrade()
                                    .is_some_and(|l| !l.read(cx).hidden_columns.contains(&column))
                        },
                        disabled,
                        move |window, cx| {
                            window.dispatch_action(Box::new(columns::ToggleColumn(column)), cx);
                        },
                    ))
                })
            })
    }

    /// Lets a row be dragged onto another group, or onto a task in it, to
    /// change its status.
    fn with_status_drag<E: gpui_kit::StatefulInteractiveElement>(
        &self,
        this: E,
        issue: &Issue,
        cx: &App,
    ) -> E {
        let theme = cx.theme();
        let dragged = DraggedIssue {
            issue: issue.id,
            key: issue.key.clone(),
            title: issue.title.clone(),
        };
        let status = issue.status.clone();
        let drop = theme.foreground.opacity(0.16);
        let events = self.events.clone();
        let store = self.store.clone();
        let this = this.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()));
        // LLM-645: a row in "Approved, merging" is no drop target. Its group
        // stands for no status, so a drop there would move the task to a
        // status the owner does not see.
        if issue.approved_waiting() {
            return this;
        }
        this.drag_over::<DraggedIssue>(move |s, _, _, _| s.bg(drop))
            .on_drop(move |dragged: &DraggedIssue, window, cx| {
                let same = store
                    .read(cx)
                    .get(dragged.issue)
                    .is_some_and(|i| i.status == status);
                if same {
                    return;
                }
                events.emit(
                    ViewEvent::OnIssue(dragged.issue, IssueAction::SetStatus(status.clone())),
                    window,
                    cx,
                );
            })
    }
}

impl IssueList {
    /// Lets a row be dragged onto another parent group, or onto a task in
    /// it, to give it that parent.
    fn with_parent_drag<E: gpui_kit::StatefulInteractiveElement>(
        &self,
        this: E,
        issue: &Issue,
        cx: &App,
    ) -> E {
        let dragged = DraggedIssue {
            issue: issue.id,
            key: issue.key.clone(),
            title: issue.title.clone(),
        };
        let parent = issue.parent.clone();
        let drop = cx.theme().foreground.opacity(0.16);
        let events = self.events.clone();
        let store = self.store.clone();
        this.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .drag_over::<DraggedIssue>(move |s, _, _, _| s.bg(drop))
            .on_drop(move |dragged: &DraggedIssue, window, cx| {
                let same = store
                    .read(cx)
                    .get(dragged.issue)
                    .is_some_and(|i| i.parent == parent);
                if same {
                    return;
                }
                events.emit(
                    ViewEvent::OnIssue(dragged.issue, IssueAction::SetParent(parent.clone())),
                    window,
                    cx,
                );
            })
    }
}

/// The order line in one row: a line through the row, cut at the first
/// and last ordered rows, and a dot on the first row of each step. A
/// filled dot means every task of the step is done or canceled. When the
/// order has more than one step, the dot is larger and shows the step
/// number. A row with no step draws nothing.
fn order_cell(mark: Option<rows::OrderMark>, cx: &App) -> AnyElement {
    let Some(mark) = mark else {
        return div().into_any_element();
    };
    let theme = cx.theme();
    let line = theme.muted_foreground.opacity(0.6);
    let fg = theme.muted_foreground;
    let page = theme.background;
    let segment = |show: bool| {
        div()
            .flex_1()
            .w(gpui_kit::px(1.5))
            .when(show, |this| this.bg(line))
    };
    v_flex()
        .id("order-mark")
        .test_support()
        .relative()
        .size_full()
        .items_center()
        .child(segment(mark.up))
        .child(segment(mark.down))
        .children(mark.dot.map(|filled| {
            // Fits two digits and stays inside the row.
            let size = if mark.number.is_some() { 14. } else { 8. };
            div()
                .id(if filled {
                    "order-dot-done"
                } else {
                    "order-dot"
                })
                .test_support()
                .absolute()
                .top(gpui_kit::relative(0.5))
                .mt(gpui_kit::px(-size / 2.))
                .size(gpui_kit::px(size))
                .rounded_full()
                .border_1()
                .border_color(fg)
                .bg(if filled { fg } else { page })
                .flex()
                .items_center()
                .justify_center()
                .when_some(mark.number, |this, number| {
                    // The number takes the colour the dot is not filled
                    // with, so it reads on both kinds in every theme.
                    this.child(
                        div()
                            .id("order-number")
                            .test_support()
                            .text_size(gpui_kit::px(8.5))
                            .line_height(gpui_kit::px(8.5))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(if filled { page } else { fg })
                            .child(number.to_string()),
                    )
                })
        }))
        .into_any_element()
}

/// The scroll back to the top: where it started, and the offset it set in
/// the last frame. A wheel scroll that moves the list away from that
/// offset ends it, so the owner's own scroll always wins.
struct ToTop {
    start: Option<std::time::Instant>,
    from: Pixels,
    last: Pixels,
}

/// How long the scroll back to the top takes, from any distance.
const TO_TOP: std::time::Duration = std::time::Duration::from_millis(320);

impl IssueList {
    /// Scrolls the list to its first row. With animations on, it eases
    /// there. Off, it jumps.
    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        let handle = &self.scroll.0.borrow().base_handle;
        let from = handle.offset().y;
        if crate::shell::motion::on(cx) && from < gpui_kit::px(0.) {
            self.to_top = Some(ToTop {
                start: None,
                from,
                last: from,
            });
        } else {
            self.to_top = None;
            handle.set_offset(gpui_kit::point(handle.offset().x, gpui_kit::px(0.)));
        }
        cx.notify();
    }

    /// Moves the scroll back to the top one frame further.
    fn step_to_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(to_top) = &mut self.to_top else {
            return;
        };
        let handle = self.scroll.0.borrow().base_handle.clone();
        let offset = handle.offset();
        if offset.y != to_top.last {
            // The owner scrolled meanwhile.
            self.to_top = None;
            return;
        }
        let now = cx.background_executor().now();
        let start = *to_top.start.get_or_insert(now);
        let t = (now.saturating_duration_since(start).as_secs_f32() / TO_TOP.as_secs_f32()).min(1.);
        // Ease-out cubic, as the other animations.
        let eased = 1. - (1. - t).powi(3);
        let y = to_top.from * (1. - eased);
        handle.set_offset(gpui_kit::point(offset.x, y));
        to_top.last = y;
        if t >= 1. {
            self.to_top = None;
        } else {
            window.request_animation_frame();
        }
    }

    /// The Scroll to top button. It slides down from the list's top edge
    /// once the list scrolls past its first row, and back up when it
    /// returns.
    fn render_to_top(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown =
            crate::shell::motion::panel_open("list-to-top-motion", self.away_from_top, window, cx);
        if shown <= 0. {
            return None;
        }
        let rem = window.rem_size();
        let button = Button::new("list-to-top")
            .small()
            .icon(IconName::ArrowUp)
            .on_click(cx.listener(|this, _, _, cx| this.scroll_to_top(cx)));
        Some(
            h_flex()
                .absolute()
                .left_0()
                .right_0()
                // From just above the edge to a little below it.
                .top(rem * (0.5 - 2.5 * (1. - shown)))
                .opacity(shown)
                .justify_center()
                .child(
                    div()
                        .id("list-to-top-frame")
                        // A click must not reach the row under the button,
                        // which would select it and scroll to it.
                        .occlude()
                        .rounded(cx.theme().radius)
                        .shadow_md()
                        .child(with_card(
                            "list-to-top-tip",
                            button,
                            Card::text("Scroll to top"),
                        )),
                )
                .into_any_element(),
        )
    }
}

impl Render for IssueList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::render_count::bump::<Self>();
        self.fill_layer.update(cx, |layer, _| layer.start_frame());
        self.drawn.borrow_mut().clear();
        // A list animation draws the list each frame until it ends.
        if let Some(motion) = &mut self.motion {
            let now = cx.background_executor().now();
            let start = *motion.start.get_or_insert(now);
            motion.now = now;
            if let MotionKind::Close { title, header, .. } = &mut motion.kind {
                let title = title.clone();
                *header = (0..self.rows.len()).find(
                    |&ix| matches!(&self.rows[ix], Row::Header { title: t, .. } if *t == title),
                );
            }
            let done = now.saturating_duration_since(start) >= motion.length();
            if done {
                self.motion = None;
            } else {
                window.request_animation_frame();
            }
        }
        let stale = self.stale(window, cx);
        self.stale_shown = stale;
        self.step_to_top(window, cx);
        let rem_size = window.rem_size();
        let demand = self.demand;
        let mut layout =
            columns::plan(self.width.get(), rem_size, &self.layout_hidden(cx), &demand);
        self.fade_columns(&mut layout, window, cx);
        if *self.layout != layout {
            self.layout = std::rc::Rc::new(layout);
        }
        let measure = self.measure_width(rem_size, cx);
        let filter_bar = self.render_filter_bar(window, cx);
        let header = self.render_column_header(cx);
        let fold = self.render_fold(self.focus.is_focused(window), window, cx);
        let (loader, note) = match self.empty_state(cx) {
            Some(Empty::Loader(text)) => (Some(render_loader(text, cx)), None),
            Some(Empty::Note(text)) => (None, Some(text)),
            None => (None, None),
        };
        v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            // The workspace draws this view cached, so GPUI lays it out as
            // its own root, where `flex_1` does nothing. It fills by size.
            .size_full()
            .child(measure)
            .child(filter_bar)
            .child(header)
            .when_some(note, |this, text| {
                this.child(
                    div()
                        .p_4()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(text),
                )
            })
            .child(
                // The Close all groups fold draws over the list's window.
                v_flex()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            "issues",
                            self.rows.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                                let list_focused = this.focus.is_focused(window);
                                this.visible_start = range.start;
                                let away = range.start > 0;
                                if away != this.away_from_top {
                                    this.away_from_top = away;
                                    cx.notify();
                                }
                                range
                                    .map(|row| this.render_row(row, list_focused, window, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .flex_1()
                        .opacity(stale.opacity()),
                    )
                    .child(crate::shell::scrollbar::scrollbar(
                        "issues-scrollbar",
                        &self.scroll,
                        cx,
                    ))
                    .when(stale.sweep > 0., |this| {
                        this.child(render_sweep(stale.sweep, cx))
                    })
                    .children(self.render_to_top(window, cx))
                    .children(fold)
                    .children(loader),
            )
    }
}

impl IssueList {
    /// LLM-625: how the rows show the cache from the last run. They are
    /// dimmed under a sweep until the live load arrives, then fade back to
    /// full strength.
    fn stale(&self, window: &mut Window, cx: &App) -> Stale {
        let store = self.store.read(cx);
        let motion = crate::shell::motion::on(cx);
        if store.cached {
            return Stale {
                dim: 1.,
                sweep: if motion { 1. } else { 0. },
            };
        }
        // The fade runs from when the live load arrived, so a list that
        // was hidden then does not play it later.
        let Some(at) = store.refreshed_at.filter(|_| motion) else {
            return Stale::default();
        };
        let t = cx
            .background_executor()
            .now()
            .saturating_duration_since(at)
            .as_secs_f32()
            / REFRESH_FADE.as_secs_f32();
        if t >= 1. {
            return Stale::default();
        }
        window.request_animation_frame();
        let left = 1. - gpui_kit::ease_in_out(t);
        Stale {
            dim: left,
            sweep: left,
        }
    }
}

/// How dim the cached rows are: their opacity while the cache shows.
const CACHED_OPACITY: f32 = 0.5;
/// How long the rows take to come back to full strength.
const REFRESH_FADE: std::time::Duration = std::time::Duration::from_millis(300);
/// One pass of the sweep, top to bottom.
const SWEEP: std::time::Duration = std::time::Duration::from_millis(1600);

/// How much of the cached look the rows still show, from 0 to 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Stale {
    /// 1 while the cache shows, down to 0 as the rows fade back in.
    pub dim: f32,
    /// The sweep's strength. 0 with Animations off.
    pub sweep: f32,
}

impl Stale {
    /// The rows' opacity.
    pub fn opacity(self) -> f32 {
        1. - (1. - CACHED_OPACITY) * self.dim
    }
}

/// A soft light band that moves down the list again and again, so the
/// cached rows read as loading. It sits over the rows and takes no clicks.
fn render_sweep(strength: f32, cx: &App) -> impl IntoElement + use<> {
    use gpui_kit::{Animation, AnimationExt as _, linear_color_stop, linear_gradient, relative};
    let light = cx.theme().foreground.opacity(0.07 * strength);
    let clear = light.opacity(0.);
    // The band is as tall as 40% of the list. It starts above the top and
    // ends below the bottom, so each pass enters and leaves softly.
    const BAND: f32 = 0.4;
    let half = |from, to| {
        div().w_full().h(relative(0.5)).bg(linear_gradient(
            180.,
            linear_color_stop(from, 0.),
            linear_color_stop(to, 1.),
        ))
    };
    div()
        .id("list-sweep")
        .test_support()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .child(
            v_flex()
                .absolute()
                .left_0()
                .w_full()
                .h(relative(BAND))
                .child(half(clear, light))
                .child(half(light, clear))
                .with_animation(
                    "list-sweep-band",
                    Animation::new(SWEEP)
                        .repeat()
                        .with_easing(gpui_kit::ease_in_out),
                    |band, t| band.top(relative(t * (1. + BAND) - BAND)),
                ),
        )
}

/// What the list shows in place of rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Empty {
    /// A wait at start: a spinner and its text in the middle of the list.
    Loader(SharedString),
    /// A short note at the top of the list.
    Note(SharedString),
}

/// The start-up load state: a spinner over its text, in the middle of the
/// list's body.
fn render_loader(text: SharedString, cx: &App) -> impl IntoElement + use<> {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .id("list-loader")
        .test_support()
        .absolute()
        .inset_0()
        .items_center()
        .justify_center()
        .gap_2()
        .text_sm()
        .text_color(muted)
        .child(
            gpui_kit::component::spinner::Spinner::new()
                .large()
                .color(muted),
        )
        .child(text)
}

/// The status cell of a row.
fn status_cell(issue: &Issue, muted: gpui_kit::Hsla, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let done = issue.status.is_done();
    h_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .text_xs()
        .text_color(muted)
        .child(Icon::new(issue.status.icon()).small().text_color(if done {
            theme.success
        } else {
            muted
        }))
        .child(div().truncate().child(issue.status.name.clone()))
}

/// The priority cell of a row: the level's icon, with its name on hover.
/// A task with no priority shows nothing.
fn priority_cell(issue: &Issue, muted: gpui_kit::Hsla) -> impl IntoElement + use<> {
    let priority = issue.priority;
    h_flex().w_full().justify_center().when(
        priority != crate::model::data::Priority::None,
        |this| {
            this.child(with_card(
                widgets::issue_part("priority", issue.id),
                Icon::new(priority.icon()).small().text_color(muted),
                Card::text(format!(
                    "Priority: {}",
                    crate::model::data::priority_name(priority)
                )),
            ))
        },
    )
}

/// The assignee cell of a row: an agent's icon or a person's name.
fn assignee_cell(issue: &Issue, muted: gpui_kit::Hsla) -> impl IntoElement + use<> {
    h_flex()
        .w_full()
        .justify_center()
        .text_xs()
        .text_color(muted)
        .map(|this| match &issue.assignee {
            Some(Assignee::Agent(agent)) => this.child(with_card(
                widgets::issue_part("assignee", issue.id),
                Icon::new(agent.icon()).small().text_color(muted),
                Card::text(format!("Assigned to {}", agent.label())),
            )),
            Some(Assignee::Person(name)) => this.child(name.clone()),
            None => this,
        })
}

/// Small right-aligned monospace text, for the cost and date columns.
fn right_mono_text(muted: gpui_kit::Hsla, cx: &App) -> gpui_kit::Div {
    div()
        .w_full()
        .text_right()
        .text_xs()
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(muted)
}

/// What a click on a row does, from the keys held during the click.
fn row_click(modifiers: gpui_kit::Modifiers, cx: &App) -> RowClick {
    if modifiers.shift {
        RowClick::Range
    } else if modifiers.secondary(cx) {
        RowClick::Toggle
    } else {
        RowClick::Plain
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;

    fn header(title: &str, collapsed: bool) -> Row {
        Row::Header {
            title: title.to_string().into(),
            subtitle: None,
            count: 0,
            label: None,
            status: None,
            collapsed,
        }
    }

    /// Four groups: open with 3 tasks, closed, open with 50, open with 2.
    fn rows() -> Vec<Row> {
        let mut n = 0u128;
        let mut issues = |count: usize| {
            (0..count)
                .map(|_| {
                    n += 1;
                    Row::Issue(IssueId::from_u128(n))
                })
                .collect::<Vec<_>>()
        };
        let mut rows = vec![header("A", false)];
        rows.extend(issues(3));
        rows.push(header("B", true));
        rows.push(header("C", false));
        rows.extend(issues(50));
        rows.push(header("D", false));
        rows.extend(issues(2));
        rows
    }

    const ROW: f32 = 28.;

    /// Where each group's header sits in the fold, `left` of the way
    /// through it, from the top of the list's window.
    fn header_tops(folds: &[Fold], top: f32, left: f32) -> Vec<f32> {
        let mut y = -top * left;
        folds
            .iter()
            .map(|fold| {
                let at = y;
                y += ROW + fold.ids.len() as f32 * ROW * left;
                at
            })
            .collect()
    }

    #[test]
    fn every_group_folds_and_keeps_at_most_its_first_rows() {
        let (folds, top) = fold_rows(&rows(), 0., ROW);
        assert_eq!(top, 0.);
        let lens: Vec<_> = folds.iter().map(|f| f.ids.len()).collect();
        assert_eq!(lens, [3, 0, CLOSING_ROWS, 2]);
        let open: Vec<_> = folds.iter().map(|f| f.was_open).collect();
        assert_eq!(open, [true, false, true, true]);
        assert!(folds.iter().all(|f| matches!(
            f.header,
            Row::Header {
                collapsed: true,
                ..
            }
        )));
        assert_eq!(folds[0].ids[0], IssueId::from_u128(1));
    }

    /// Scrolled into the middle of a big group: the fold starts where the
    /// view was, so the groups above it do not make the list jump.
    #[test]
    fn the_first_frame_matches_the_view_before_the_close() {
        let rows = rows();
        // Group C's header is row 5. Show its 11th task at the top, 5 px up.
        let first = 5 + 1 + 10;
        let (folds, top) = fold_rows(&rows, first as f32 * ROW + 5., ROW);
        let Row::Issue(shown) = rows[first] else {
            panic!("a task row");
        };
        assert_eq!(folds[2].ids[0], shown);
        let tops = header_tops(&folds, top, 1.);
        assert_eq!(tops[2] + ROW, -5., "the task sits where it did");
        // At the end, the headers stack from the top of the list.
        let tops = header_tops(&folds, top, 0.);
        assert_eq!(tops, [0., ROW, 2. * ROW, 3. * ROW]);
    }

    #[test]
    fn a_header_at_the_top_stays_at_the_top() {
        let (folds, top) = fold_rows(&rows(), 4. * ROW, ROW);
        assert_eq!(header_tops(&folds, top, 1.)[1], 0.);
    }
}
