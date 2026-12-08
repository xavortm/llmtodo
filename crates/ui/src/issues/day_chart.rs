//! LLM-560: a short strip under a project's list. LLM-657 draws it as a
//! contribution grid, as GitHub draws commits: one column per week, Monday
//! on top, oldest on the left. Each day is a cell, and its shape, not a
//! shade, says how busy it was: an outline for a day with nothing, a filled
//! square for a day with tasks created or completed, and a filled square
//! with a thin upright bar through it for a busy day. A hover or a click on
//! a day opens the day's tasks over the window. Enter or a click opens one,
//! and Esc closes the list.
//!
//! The strip is an experiment: if it does not earn its room, remove this
//! file and its two places in the workspace.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, Entity, EventEmitter, FocusHandle, Hsla, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, actions, div, point, prelude::*, px,
};
use jiff::civil;

use crate::issues::list::IssueList;
use crate::model::data::{Issue, IssueId};
use crate::model::scope::Scope;
use crate::model::store::IssueStore;

actions!(day_tasks, [DayDown, DayUp, DayOpen, DayClose]);

pub const CONTEXT: &str = "DayTasks";

/// The strip's sizes at one zoom level. They grow with the app's zoom, as
/// rems do, but each one rounds to whole px, so cells stay sharp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub zoom: f32,
    /// One day's square: 9 px at 100%.
    pub cell: f32,
    /// The space between two cells, across and down.
    pub gap: f32,
    /// The busy mark: an upright bar this wide through the cell's middle.
    pub mark: f32,
    /// The busy mark's offset from the cell's left edge.
    pub mark_left: f32,
    /// The busy mark's space above and below, inside the cell.
    pub mark_inset: f32,
    pub pad_top: f32,
    pub pad_bottom: f32,
    /// The row under the grid that holds month names.
    pub label_row: f32,
    pub label_font: f32,
    /// The seven rows of cells.
    pub grid: f32,
    /// The whole strip.
    pub height: f32,
}

impl Metrics {
    pub fn at(zoom: f32) -> Self {
        let r = |v: f32| (v * zoom).round();
        let gap = r(2.).max(1.);
        let mark = r(1.).max(1.);
        // As many px on each side of the busy mark.
        let cell = r(9.) + (r(9.) - mark).rem_euclid(2.);
        let (pad_top, pad_bottom, label_row) = (r(6.), r(4.), r(13.));
        let grid = cell * 7. + gap * 6.;
        Self {
            zoom,
            cell,
            gap,
            mark,
            mark_left: ((cell - mark) / 2.).floor(),
            mark_inset: r(2.),
            pad_top,
            pad_bottom,
            label_row,
            label_font: 10. * zoom,
            grid,
            height: pad_top + grid + label_row + pad_bottom,
        }
    }

    /// The sizes at the app's zoom now.
    pub fn now(cx: &App) -> Self {
        Self::at(crate::shell::theme::zoom(cx))
    }
}

/// The strip shows at most this many days, the newest kept.
const MAX_DAYS: usize = 730;

/// How long the pointer may climb over the days above a hovered day, on
/// its way to that day's list, before those days take over (LLM-657).
/// AST-151: the window counts from the climb's start and a rise does not
/// start it again, so a slow move up the days still changes the day.
pub const AIM_FOR: std::time::Duration = std::time::Duration::from_millis(200);

pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("j", DayDown, ctx),
        KeyBinding::new("down", DayDown, ctx),
        KeyBinding::new("k", DayUp, ctx),
        KeyBinding::new("up", DayUp, ctx),
        KeyBinding::new("enter", DayOpen, ctx),
        KeyBinding::new("escape", DayClose, ctx),
        KeyBinding::new("q", DayClose, ctx),
    ]);
}

/// One day of a project: the tasks created and the tasks completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Day {
    pub date: civil::Date,
    pub created: Vec<IssueId>,
    pub completed: Vec<IssueId>,
}

fn local_date(ts: jiff::Timestamp) -> civil::Date {
    ts.to_zoned(jiff::tz::TimeZone::system()).date()
}

/// Every day from the project's first task to `today`, oldest first.
/// Trashed tasks count nowhere. A task counts as completed on the day it
/// closed with a completed status, so canceled work does not count.
pub fn days<'a>(
    issues: impl IntoIterator<Item = &'a Issue>,
    slug: &str,
    today: civil::Date,
) -> Vec<Day> {
    let mut created: Vec<(civil::Date, IssueId)> = Vec::new();
    let mut completed: Vec<(civil::Date, IssueId)> = Vec::new();
    for issue in issues {
        if issue.deleted || issue.project.as_deref() != Some(slug) {
            continue;
        }
        let added = issue.added;
        if let Ok(date) = civil::Date::new(added.year, added.month, added.day) {
            created.push((date, issue.id));
        }
        if issue.status.is_done()
            && let Some(at) = issue.closed_at
        {
            completed.push((local_date(at), issue.id));
        }
    }
    let Some(first) = created.iter().chain(&completed).map(|(d, _)| *d).min() else {
        return Vec::new();
    };
    let span = (today - first).get_days().max(0) as usize + 1;
    let start = if span > MAX_DAYS {
        today
            .checked_sub(jiff::Span::new().days(MAX_DAYS as i64 - 1))
            .unwrap_or(first)
    } else {
        first
    };
    let count = ((today - start).get_days().max(0) as usize + 1).min(MAX_DAYS);
    let mut out: Vec<Day> = (0..count)
        .filter_map(|n| start.checked_add(jiff::Span::new().days(n as i64)).ok())
        .map(|date| Day {
            date,
            created: Vec::new(),
            completed: Vec::new(),
        })
        .collect();
    let len = out.len();
    let slot = |date: civil::Date| -> Option<usize> {
        let n = (date - start).get_days();
        (n >= 0 && (n as usize) < len).then_some(n as usize)
    };
    for (date, id) in created {
        if let Some(ix) = slot(date) {
            out[ix].created.push(id);
        }
    }
    for (date, id) in completed {
        if let Some(ix) = slot(date) {
            out[ix].completed.push(id);
        }
    }
    out
}

/// `Tue Nov 24`, the day as the tooltip and the list title show it.
pub fn day_label(date: civil::Date) -> String {
    date.strftime("%a %b %-d").to_string()
}

pub enum DayChartEvent {
    /// The owner clicked this day, at this point in the window.
    Pick(civil::Date, gpui_kit::Point<gpui_kit::Pixels>),
    /// The pointer moved onto a day with tasks, or off every such day.
    Hover(Option<(civil::Date, gpui_kit::Point<gpui_kit::Pixels>)>),
}

/// The project slug the list shows, or `None` in any other scope.
pub fn project_of(list: &Entity<IssueList>, cx: &App) -> Option<SharedString> {
    match &list.read(cx).scope {
        Scope::Project(slug) => Some(slug.clone()),
        _ => None,
    }
}

/// The strip. It draws from the store, for the project the list shows.
pub struct DayChart {
    store: Entity<IssueStore>,
    list: Entity<IssueList>,
    /// The project at the last draw, so a list change that keeps the
    /// project does not draw the strip again.
    shown: Option<SharedString>,
    scroll: ScrollHandle,
    /// The day count at the last draw. A new day scrolls the strip to its
    /// newest end, as a new project does.
    drawn: Option<(SharedString, usize)>,
    /// The day under the pointer, by index. The readout shows it.
    hovered: Option<usize>,
    /// The hovered day while its list shows. The list opens on the strip's
    /// top edge, so the pointer climbs over the days above to reach it,
    /// and they wait (LLM-657).
    aim: Option<Aim>,
    /// The day, or no day, the pointer reached while climbing, with the
    /// pointer's x. It takes over [`AIM_FOR`] after the climb started.
    pending: Option<(Option<usize>, gpui_kit::Pixels)>,
    settle: Option<gpui_kit::Task<()>>,
    /// The strip's bounds at the last paint. The day list opens on its top
    /// edge.
    bounds: std::rc::Rc<std::cell::Cell<gpui_kit::Bounds<gpui_kit::Pixels>>>,
    /// LLM-652: the days by store revision, project and date, so a hover
    /// or any other redraw does not count the whole store again.
    cache: std::cell::RefCell<Option<DaysCache>>,
    /// How often the strip counted its days from the store, for tests.
    #[cfg(test)]
    pub builds: std::cell::Cell<usize>,
}

/// Where the pointer climbs to the open list from.
#[derive(Debug, Clone, Copy)]
struct Aim {
    /// The top of the hovered day's cell.
    top: gpui_kit::Pixels,
    /// The pointer's x when the list opened, which the list centers on.
    x: gpui_kit::Pixels,
    /// How far either side of `x` a climb may stray: two days.
    reach: gpui_kit::Pixels,
    /// The highest the pointer has been on this climb.
    y: gpui_kit::Pixels,
}

impl Aim {
    /// The pointer is above the day, near the line up to the list.
    fn climbing(&self, at: gpui_kit::Point<gpui_kit::Pixels>) -> bool {
        at.y < self.top && (at.x - self.x).abs() < self.reach
    }
}

struct DaysCache {
    revision: u64,
    slug: SharedString,
    today: civil::Date,
    days: std::rc::Rc<Vec<Day>>,
}

impl EventEmitter<DayChartEvent> for DayChart {}

impl DayChart {
    pub fn new(store: Entity<IssueStore>, list: Entity<IssueList>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        cx.observe(&list, |this: &mut Self, list, cx| {
            if project_of(&list, cx) != this.shown {
                cx.notify();
            }
        })
        .detach();
        Self {
            store,
            list,
            shown: None,
            scroll: ScrollHandle::new(),
            drawn: None,
            hovered: None,
            aim: None,
            pending: None,
            settle: None,
            bounds: Default::default(),
            cache: Default::default(),
            #[cfg(test)]
            builds: Default::default(),
        }
    }

    pub fn slug(&self, cx: &App) -> Option<SharedString> {
        project_of(&self.list, cx)
    }

    /// The project's days, counted again only after a store change, for
    /// another project, or on a new day.
    pub fn days(&self, cx: &App) -> std::rc::Rc<Vec<Day>> {
        let Some(slug) = self.slug(cx) else {
            return Default::default();
        };
        let today = local_date(jiff::Timestamp::now());
        let store = self.store.read(cx);
        let revision = store.revision();
        if let Some(c) = &*self.cache.borrow()
            && c.revision == revision
            && c.slug == slug
            && c.today == today
        {
            return c.days.clone();
        }
        #[cfg(test)]
        self.builds.set(self.builds.get() + 1);
        let days = std::rc::Rc::new(days(store.iter(), &slug, today));
        *self.cache.borrow_mut() = Some(DaysCache {
            revision,
            slug,
            today,
            days: days.clone(),
        });
        days
    }

    /// The pointer moved onto day `next`, or off every day. While a day's
    /// list shows and the pointer climbs above that day toward the list,
    /// the move waits, and takes over [`AIM_FOR`] after the climb started.
    /// Any other move takes over at once.
    fn point_at(
        &mut self,
        next: Option<usize>,
        pointer: gpui_kit::Point<gpui_kit::Pixels>,
        cx: &mut Context<Self>,
    ) {
        if let Some(aim) = self.aim.as_mut()
            && aim.climbing(pointer)
        {
            aim.y = aim.y.min(pointer.y);
            self.pending = Some((next, pointer.x));
            // AST-151: one window per climb. A rise does not start it
            // again, or a steady move up would never change the day.
            if self.settle.is_none() {
                self.wait(cx);
            }
            return;
        }
        self.pending = None;
        self.settle = None;
        self.show(next, pointer.x, cx);
    }

    /// The pointer moved within the strip. A climb that keeps rising waits
    /// out its window; a move down or aside ends it, and the day the
    /// pointer is on takes over.
    fn pointer_moved(
        &mut self,
        pointer: gpui_kit::Point<gpui_kit::Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_none() {
            return;
        }
        let Some(aim) = self.aim.as_mut() else {
            return;
        };
        if let Some((_, x)) = self.pending.as_mut() {
            // The day's list opens where the pointer is now.
            *x = pointer.x;
        }
        // A dip of a px or two is the hand's jitter, not a move down.
        let slack = px((2. * crate::shell::theme::zoom(cx)).round());
        if aim.climbing(pointer) && pointer.y <= aim.y + slack {
            aim.y = aim.y.min(pointer.y);
            return;
        }
        self.settle = None;
        self.take_pending(cx);
    }

    /// Starts the wait for a climbing pointer.
    fn wait(&mut self, cx: &mut Context<Self>) {
        self.settle = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AIM_FOR).await;
            this.update(cx, |this, cx| this.take_pending(cx)).ok();
        }));
    }

    /// The day the climbing pointer is on takes over.
    fn take_pending(&mut self, cx: &mut Context<Self>) {
        self.settle = None;
        if let Some((next, x)) = self.pending.take() {
            self.aim = None;
            self.show(next, x, cx);
        }
    }

    /// Makes day `next` the hovered one, and shows its list when it has
    /// tasks.
    fn show(&mut self, next: Option<usize>, x: gpui_kit::Pixels, cx: &mut Context<Self>) {
        if next == self.hovered {
            return;
        }
        self.hovered = next;
        cx.notify();
        let days = self.days(cx);
        let day = next.and_then(|ix| days.get(ix));
        let shown = day.filter(|d| !d.created.is_empty() || !d.completed.is_empty());
        let strip = self.bounds.get();
        self.aim = shown.and(next).map(|ix| {
            let m = Metrics::now(cx);
            let lead = days
                .first()
                .map_or(0, |d| d.date.weekday().to_monday_zero_offset() as usize);
            let row = (lead + ix) % 7;
            let top = strip.top() + px(m.pad_top + row as f32 * (m.cell + m.gap));
            Aim {
                top,
                x,
                reach: px(2. * (m.cell + m.gap)),
                y: top,
            }
        });
        // The list opens above the pointer, on the strip's top edge.
        let at = point(x, strip.top() - px(1.));
        cx.emit(DayChartEvent::Hover(shown.map(|d| (d.date, at))));
    }
}

/// How busy a day was, as its cell's shape shows it (LLM-657).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Nothing created or completed: an outline.
    Empty,
    /// Some tasks: a filled square.
    Some,
    /// Many tasks: a filled square with a thin upright bar through it.
    Busy,
}

/// A day is busy with at least 3 tasks and at least half as many as the
/// project's busiest day, so the mark stays for the busier days of each
/// project. One very large day raises the bar for every other day.
pub fn level(day: &Day, busiest: usize) -> Level {
    let n = day.created.len() + day.completed.len();
    if n == 0 {
        Level::Empty
    } else if n >= 3.max(busiest.div_ceil(2)) {
        Level::Busy
    } else {
        Level::Some
    }
}

/// The task count of the project's busiest day.
pub fn busiest(days: &[Day]) -> usize {
    days.iter()
        .map(|d| d.created.len() + d.completed.len())
        .max()
        .unwrap_or(0)
}

/// One cell, drawn for `level`. `fill` is the filled color, `line` the
/// outline of an empty day, and `cut` the busy mark's color. The outline
/// is a border, so an empty cell stays see-through over a backdrop image.
fn cell(level: Level, m: Metrics, fill: Hsla, line: Hsla, cut: Hsla) -> gpui_kit::Div {
    let base = div().relative().flex_none().size(px(m.cell));
    match level {
        // As thick as the mark, so it grows with the zoom.
        Level::Empty => if m.mark >= 2. {
            base.border_2()
        } else {
            base.border_1()
        }
        .border_color(line),
        Level::Some => base.bg(fill),
        Level::Busy => base.bg(fill).child(
            div()
                .absolute()
                .left(px(m.mark_left))
                .top(px(m.mark_inset))
                .w(px(m.mark))
                .h(px(m.cell - 2. * m.mark_inset))
                .bg(cut),
        ),
    }
}

/// The month each week's column names under it, by column: a week whose
/// Monday falls in a month's first seven days. The first column names its
/// month too, unless the next name is under three columns away, where the
/// two would overlap. The last column names none, as today's date beside
/// it names the month. `lead` is the blank days before the first day in
/// its week.
pub fn month_labels(days: &[Day], lead: usize) -> Vec<Option<civil::Date>> {
    let weeks = (lead + days.len()).div_ceil(7);
    let mut out: Vec<Option<civil::Date>> = (0..weeks)
        .map(|n| {
            let monday = (n * 7).checked_sub(lead).and_then(|ix| days.get(ix))?;
            (monday.date.day() <= 7).then_some(monday.date)
        })
        .collect();
    if let Some(last) = out.last_mut() {
        *last = None;
    }
    if out.len() > 1 && out[0].is_none() {
        let next = out.iter().skip(1).position(Option::is_some).map(|p| p + 1);
        if next.is_none_or(|n| n >= 3) {
            out[0] = days.first().map(|d| d.date);
        }
    }
    out
}

/// The icon for created or completed tasks, in the readout and the day
/// list.
fn kind_icon(created: bool) -> gpui_kit::component::Icon {
    use gpui_kit::component::Sizable as _;
    gpui_kit::component::Icon::new(if created {
        gpui_kit::assets::IconName::CirclePlus
    } else {
        gpui_kit::assets::IconName::CircleCheck
    })
    .xsmall()
}

/// What the readout shows: the hovered day, or the last seven days when
/// no day is hovered.
pub fn readout(days: &[Day], hovered: Option<usize>) -> (String, usize, usize) {
    match hovered.and_then(|ix| days.get(ix)) {
        Some(day) => (day_label(day.date), day.created.len(), day.completed.len()),
        None => {
            let week = &days[days.len().saturating_sub(7)..];
            (
                "Last 7 days".to_string(),
                week.iter().map(|d| d.created.len()).sum(),
                week.iter().map(|d| d.completed.len()).sum(),
            )
        }
    }
}

impl Render for DayChart {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let days = self.days(cx);
        self.shown = self.slug(cx);
        let Some(slug) = self.shown.clone() else {
            return div().into_any_element();
        };
        if self.drawn.as_ref() != Some(&(slug.clone(), days.len())) {
            self.drawn = Some((slug, days.len()));
            self.hovered = None;
            self.aim = None;
            self.pending = None;
            self.settle = None;
            // The offset clamps at layout, so this lands on the newest week.
            self.scroll.set_offset(point(px(-1e6), px(0.)));
        }
        let theme = cx.theme();
        let fill = theme.primary;
        // Opaque, so the busy mark shows over any backdrop.
        let cut = theme.primary_foreground;
        let line = theme.foreground.opacity(0.28);
        let ring = theme.foreground;
        let muted = theme.muted_foreground;
        let background = crate::shell::backdrop::surface(
            theme.background,
            &[
                crate::shell::backdrop::Slot::Window,
                crate::shell::backdrop::Slot::List,
            ],
            cx,
        );
        let hovered = self.hovered;
        let most = busiest(&days);
        let m = Metrics::now(cx);
        let (label, made, done) = readout(&days, hovered);
        // One column per week, Monday on top. The first week starts on the
        // Monday before the first day, so its earlier rows stay blank.
        let lead = days
            .first()
            .map_or(0, |d| d.date.weekday().to_monday_zero_offset() as usize);
        let mut weeks: Vec<Vec<Option<usize>>> = Vec::new();
        for slot in 0..lead + days.len() {
            if slot % 7 == 0 {
                weeks.push(Vec::with_capacity(7));
            }
            let ix = slot.checked_sub(lead);
            weeks.last_mut().expect("a week").push(ix);
        }
        // Each day's slot takes its cell and the gap after it, so the
        // pointer never falls between two days.
        let slot = m.cell + m.gap;
        let day_cell = |ix: usize, cx: &Context<Self>| {
            let day = &days[ix];
            let date = day.date;
            let empty = day.created.is_empty() && day.completed.is_empty();
            let is_hovered = hovered == Some(ix);
            let this_level = level(day, most);
            let visual = cell(this_level, m, fill, line, cut);
            div()
                .id(SharedString::from(format!("day-{date}")))
                .test_support()
                .relative()
                .flex_none()
                .size(px(slot))
                // The hovered day gets a ring just outside its cell, a
                // border, so an empty cell stays an outline inside it.
                .when(is_hovered, |this| {
                    this.child(
                        div()
                            .id("day-ring")
                            .test_support()
                            .absolute()
                            .top(px(-1.))
                            .left(px(-1.))
                            .size(px(m.cell + 2.))
                            .border_1()
                            .border_color(ring),
                    )
                })
                .child(if this_level == Level::Busy {
                    visual
                        .id(SharedString::from(format!("day-busy-{date}")))
                        .test_support()
                        .into_any_element()
                } else {
                    visual.into_any_element()
                })
                .on_hover(cx.listener(move |this, over: &bool, window, cx| {
                    // Climbing over days, the target is the last one
                    // entered, not the one being left.
                    let current = this.pending.map_or(this.hovered, |(p, _)| p);
                    let next = if *over {
                        Some(ix)
                    } else if current == Some(ix) {
                        None
                    } else {
                        return;
                    };
                    this.point_at(next, window.mouse_position(), cx);
                }))
                .when(!empty, |this| {
                    this.cursor_pointer().on_click(cx.listener(
                        move |this, event: &gpui_kit::ClickEvent, _, cx| {
                            // Centered on the pointer, on the strip's top edge.
                            // The bounds sit inside the 1 px top border.
                            let top = this.bounds.get().top() - px(1.);
                            let at = point(event.position().x, top);
                            // The clicked day is the hovered one, even mid
                            // climb, and a pinned list ignores the pointer,
                            // so no climb waits for it.
                            this.pending = None;
                            this.settle = None;
                            this.aim = None;
                            this.hovered = Some(ix);
                            cx.notify();
                            cx.emit(DayChartEvent::Pick(date, at));
                        },
                    ))
                })
                .into_any_element()
        };
        let months = month_labels(&days, lead);
        let mut columns: Vec<gpui_kit::AnyElement> = Vec::with_capacity(weeks.len());
        for (n, week) in weeks.iter().enumerate() {
            let month = months.get(n).copied().flatten();
            let mut column = v_flex()
                .relative()
                .flex_none()
                .w(px(slot))
                .h_full()
                .pt(px(m.pad_top));
            for day in week {
                column = column.child(match day {
                    Some(ix) => day_cell(*ix, cx),
                    None => div().flex_none().size(px(slot)).into_any_element(),
                });
            }
            if let Some(d) = month {
                column = column.child(
                    div()
                        .absolute()
                        .left_0()
                        .bottom(px(m.pad_bottom))
                        .h(px(m.label_row))
                        .flex()
                        .items_end()
                        .text_size(px(m.label_font))
                        .line_height(px(m.label_font))
                        .whitespace_nowrap()
                        .text_color(muted)
                        .child(d.strftime("%b").to_string()),
                );
            }
            columns.push(column.into_any_element());
        }
        let count = |n: usize, word: &'static str, created: bool| {
            h_flex()
                .id(word)
                .test_support()
                .gap_1p5()
                .items_center()
                .child(kind_icon(created).text_color(muted))
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.foreground)
                        .child(n.to_string()),
                )
                .child(div().text_color(muted).child(word))
        };
        // The three shapes, so the grid reads without a hover.
        let key = |level_: Level, word: &'static str| {
            h_flex()
                .gap_1()
                .items_center()
                .child(cell(level_, m, fill, line, cut))
                .child(div().text_color(muted).child(word))
        };
        let legend = h_flex()
            .id("day-chart-legend")
            .test_support()
            .gap_2()
            .child(key(Level::Empty, "none"))
            .child(key(Level::Some, "some"))
            .child(key(Level::Busy, "busy"));
        let today = days.last().map(|d| d.date.strftime("%b %-d").to_string());
        let bounds = self.bounds.clone();
        h_flex()
            .id("day-chart")
            .test_support()
            .relative()
            .size_full()
            // Leaving the strip lets the day go, even one the pointer was
            // aiming past.
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    this.pointer_moved(event.position, cx);
                }),
            )
            .on_hover(cx.listener(|this, over: &bool, window, cx| {
                if !*over {
                    this.aim = None;
                    this.pending = None;
                    this.settle = None;
                    this.show(None, window.mouse_position().x, cx);
                }
            }))
            .border_t_1()
            .border_color(theme.border)
            .bg(background)
            .child(
                gpui_kit::canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                v_flex()
                    .id("day-chart-readout")
                    .test_support()
                    .flex_none()
                    // A fixed width, so a hover never moves the strip
                    // beside it.
                    .w(gpui_kit::rems(11.))
                    .h_full()
                    .px_4()
                    .justify_center()
                    .gap_1()
                    .text_xs()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .border_r_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_color(theme.foreground)
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(label),
                    )
                    .child(count(made, "created", true))
                    .child(count(done, "completed", false))
                    .child(legend),
            )
            .child(
                h_flex()
                    .id("day-chart-days")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_3()
                    .overflow_x_scroll()
                    .track_scroll(&self.scroll)
                    .children(columns)
                    // Today's date ends the grid on the right, in the
                    // month row.
                    .children(today.map(|today| {
                        div()
                            .id("day-chart-today")
                            .test_support()
                            .flex_none()
                            .h_full()
                            .pl_1p5()
                            .pb(px(m.pad_bottom))
                            .flex()
                            .flex_col()
                            .justify_end()
                            .child(
                                div()
                                    .h(px(m.label_row))
                                    .flex()
                                    .items_end()
                                    .text_size(px(m.label_font))
                                    .line_height(px(m.label_font))
                                    .whitespace_nowrap()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(today),
                            )
                    })),
            )
            .into_any_element()
    }
}

pub enum DayTasksEvent {
    /// Open this task. The list is already closed.
    Open(IssueId),
}

/// One task of the picked day, as the list shows it.
#[derive(Debug, Clone)]
pub struct DayRow {
    pub id: IssueId,
    pub key: SharedString,
    pub title: SharedString,
    pub completed: bool,
}

/// The picked day's tasks over the window: created first, then completed.
pub struct DayTasks {
    store: Entity<IssueStore>,
    focus: FocusHandle,
    open: Option<(SharedString, civil::Date)>,
    /// Where the owner clicked. The list opens above it, centered on it.
    at: gpui_kit::Point<gpui_kit::Pixels>,
    selected: usize,
    return_to: Option<FocusHandle>,
    fallback: FocusHandle,
    /// Opened by a click: it holds the keyboard and stays until Esc or a
    /// click outside. A list opened by hover follows the pointer instead.
    pinned: bool,
    /// The pointer is over the list, so a hover list stays open.
    inside: bool,
    /// Closes a hover list a moment after the pointer leaves, so the
    /// pointer can cross from the strip onto the list.
    closing: Option<gpui_kit::Task<()>>,
    /// The content's height at the last paint, or 0 before the first. The
    /// card glides to it when the day changes.
    measured: std::rc::Rc<std::cell::Cell<gpui_kit::Pixels>>,
    /// The day the list opened on. Later days fade in once the card fits.
    first_day: Option<civil::Date>,
}

/// How long a hover list waits after the pointer leaves before it closes.
/// The gap the day tasks card keeps from each window edge.
const WINDOW_MARGIN: gpui_kit::Pixels = px(8.);
const HOVER_CLOSE_AFTER: std::time::Duration = std::time::Duration::from_millis(250);

impl EventEmitter<DayTasksEvent> for DayTasks {}

impl DayTasks {
    pub fn new(store: Entity<IssueStore>, fallback: FocusHandle, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            focus: cx.focus_handle(),
            open: None,
            at: point(px(0.), px(0.)),
            selected: 0,
            return_to: None,
            fallback,
            pinned: false,
            inside: false,
            closing: None,
            measured: Default::default(),
            first_day: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn rows(&self, cx: &App) -> Vec<DayRow> {
        let Some((slug, date)) = &self.open else {
            return Vec::new();
        };
        let store = self.store.read(cx);
        let Some(day) = days(store.iter(), slug, *date)
            .pop()
            .filter(|d| d.date == *date)
        else {
            return Vec::new();
        };
        let row = |id: &IssueId, completed: bool| {
            store.get(*id).map(|i| DayRow {
                id: i.id,
                key: i.key.clone(),
                title: i.title.clone(),
                completed,
            })
        };
        day.created
            .iter()
            .filter_map(|id| row(id, false))
            .chain(day.completed.iter().filter_map(|id| row(id, true)))
            .collect()
    }

    pub fn show(
        &mut self,
        slug: SharedString,
        date: civil::Date,
        at: gpui_kit::Point<gpui_kit::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pinned {
            self.return_to = window.focused(cx);
        }
        self.pinned = true;
        self.closing = None;
        if self.open.is_none() {
            self.fresh(date);
        }
        self.open = Some((slug, date));
        self.at = at;
        self.selected = 0;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The pointer is on a day with tasks: show them, without taking the
    /// keyboard. A list opened by a click stays as it is.
    pub fn peek(
        &mut self,
        slug: SharedString,
        date: civil::Date,
        at: gpui_kit::Point<gpui_kit::Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.pinned {
            return;
        }
        self.closing = None;
        if self.open.as_ref().map(|(_, d)| *d) != Some(date) {
            self.selected = 0;
        }
        if self.open.is_none() {
            self.fresh(date);
        }
        self.open = Some((slug, date));
        self.at = at;
        cx.notify();
    }

    /// The pointer left the days with tasks: a hover list closes soon,
    /// unless the pointer reaches it first.
    pub fn leave(&mut self, cx: &mut Context<Self>) {
        if self.pinned || self.open.is_none() || self.inside {
            return;
        }
        self.closing = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_CLOSE_AFTER).await;
            this.update(cx, |this, cx| {
                if !this.pinned && !this.inside {
                    this.open = None;
                    this.first_day = None;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// A list that was closed opens: its card takes its first height at
    /// once, with no glide.
    fn fresh(&mut self, date: civil::Date) {
        self.measured.set(px(0.));
        self.first_day = Some(date);
    }

    /// Opened by a click, so it holds the keyboard.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closing = None;
        self.inside = false;
        self.first_day = None;
        if self.open.take().is_none() {
            return;
        }
        if !std::mem::take(&mut self.pinned) {
            // A hover list never took the keyboard, so it gives none back.
            cx.notify();
            return;
        }
        let handle = self.return_to.take().unwrap_or(self.fallback.clone());
        window.focus(&handle, cx);
        cx.notify();
    }

    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        let count = self.rows(cx).len();
        self.selected = if down {
            (self.selected + 1).min(count.saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
        cx.notify();
    }

    fn open_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows(cx).into_iter().nth(ix) else {
            return;
        };
        self.close(window, cx);
        cx.emit(DayTasksEvent::Open(row.id));
    }
}

impl Render for DayTasks {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((_, date)) = self.open.clone() else {
            return div().into_any_element();
        };
        let rows = self.rows(cx);
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        let theme = cx.theme();
        let hover = theme.list_hover;
        let pressed = theme.foreground.opacity(0.12);
        let active_bg = theme.list_active;
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        let made = rows.iter().filter(|r| !r.completed).count();
        let title = format!(
            "{} · {made} created · {} completed",
            day_label(date),
            rows.len() - made
        );
        let body = if rows.is_empty() {
            div()
                .px_2()
                .py_3()
                .text_sm()
                .text_color(muted)
                .child("No task was created or completed that day.")
                .into_any_element()
        } else {
            // A line between the created tasks and the completed ones,
            // when the day has both.
            let split = rows.iter().position(|r| r.completed).filter(|&ix| ix > 0);
            let line = theme.border;
            v_flex()
                .gap_px()
                .children(rows.into_iter().enumerate().flat_map(|(ix, row)| {
                    let selected = ix == self.selected;
                    let divider = (split == Some(ix)).then(|| {
                        div()
                            .id("day-tasks-divider")
                            .test_support()
                            .mx_2()
                            .my_1()
                            .h(px(1.))
                            .bg(line)
                            .into_any_element()
                    });
                    let word = if row.completed {
                        "Completed"
                    } else {
                        "Created"
                    };
                    let item = h_flex()
                        .id(SharedString::from(format!("day-task-{}-{ix}", row.key)))
                        .test_support()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .text_sm()
                        .rounded(theme.radius)
                        .cursor_pointer()
                        .when(selected, |this| this.bg(active_bg))
                        .when(!selected, |this| this.hover(move |s| s.bg(hover)))
                        .active(move |s| s.bg(pressed))
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono.clone())
                                .child(row.key.clone()),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(row.title))
                        .child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .text_xs()
                                .text_color(muted)
                                .child(kind_icon(!row.completed))
                                .child(word),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_row(ix, window, cx);
                        }));
                    divider
                        .into_iter()
                        .chain(std::iter::once(item.into_any_element()))
                }))
                .into_any_element()
        };
        let content = v_flex()
            .p_1()
            .gap_1()
            .child(
                h_flex()
                    .px_2()
                    .pt_1()
                    .gap_2()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .child(div().flex_none().child("Enter opens · Esc closes")),
            )
            .child(body);
        // In rems, so it grows with zoom.
        let content = div()
            .id("day-tasks-content")
            .max_h(gpui_kit::rems(26.))
            .overflow_y_scroll()
            .child(content);
        // Measures the content each paint. A new height draws again, so
        // the card glides to it.
        let measured = self.measured.clone();
        let measure = gpui_kit::canvas(
            move |bounds, window, _| {
                if measured.get() != bounds.size.height {
                    measured.set(bounds.size.height);
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let known = self.measured.get() > px(0.);
        // A later day's content waits for the card to fit it, then fades in.
        let content = div().relative().child(content).child(measure);
        let content = if self.first_day != Some(date) {
            crate::shell::motion::fade_in_after_glide(
                content,
                SharedString::from(format!("day-tasks-fade-{date}")),
                cx,
            )
        } else {
            content.into_any_element()
        };
        let border = px(1.);
        let height = known.then(|| {
            let target = f32::from(self.measured.get() + border * 2.);
            px(crate::shell::motion::glide(
                "day-tasks-height",
                target,
                window,
                cx,
            ))
        });
        let theme = cx.theme();
        let panel = div().child(
            v_flex()
                .id("day-tasks")
                .test_support()
                .key_context(CONTEXT)
                .track_focus(&self.focus)
                .on_action(cx.listener(|this, _: &DayDown, _, cx| this.step(true, cx)))
                .on_action(cx.listener(|this, _: &DayUp, _, cx| this.step(false, cx)))
                .on_action(cx.listener(|this, _: &DayOpen, window, cx| {
                    let ix = this.selected;
                    this.open_row(ix, window, cx);
                }))
                .on_action(cx.listener(|this, _: &DayClose, window, cx| this.close(window, cx)))
                // The list under it takes no hover or click.
                .occlude()
                .on_hover(cx.listener(|this, over: &bool, _, cx| {
                    this.inside = *over;
                    if *over {
                        this.closing = None;
                    } else {
                        this.leave(cx);
                    }
                }))
                .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close(window, cx)))
                .w(gpui_kit::rems(30.))
                // Never wider than the window less its 8 px margins, so
                // the snap below keeps both edges inside.
                .max_w(window.viewport_size().width - WINDOW_MARGIN * 2.)
                .relative()
                .overflow_hidden()
                .bg(theme.popover)
                .text_color(theme.popover_foreground)
                .border(border)
                .border_color(theme.border)
                .rounded(theme.radius)
                .shadow_lg()
                .map(|this| match height {
                    // The card's height glides; the content sits on top of
                    // it at its own height, clipped while the card grows.
                    Some(h) => this
                        .h(h)
                        .child(div().absolute().top_0().left_0().right_0().child(content)),
                    // Its first paint: the content's own height.
                    None => this.child(content),
                }),
        );
        // On the strip's top edge, over the pointer, and kept 8 px inside
        // the window. It glides along as the pointer moves between days.
        let x = crate::shell::motion::glide("day-tasks-x", f32::from(self.at.x), window, cx);
        let at = point(px(x), self.at.y);
        gpui_kit::deferred(
            gpui_kit::anchored()
                .position(at)
                .anchor(gpui_kit::Anchor::BottomCenter)
                .snap_to_window_with_margin(WINDOW_MARGIN)
                .child(crate::shell::motion::rise(panel, "day-tasks-enter", cx)),
        )
        .with_priority(1)
        .into_any_element()
    }
}
