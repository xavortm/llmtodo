//! LLM-560: the per-day strip under a project's list, and the day's tasks.
//! LLM-657: the strip draws as a contribution grid.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, WindowOptions};
use jiff::civil::date;

use crate::issues::day_chart::days;
use crate::model::data::{Date, Issue, IssueId, Status, StatusType};
use crate::model::scope::Scope;
use crate::shell::workspace::Workspace;

fn issue(n: u128, project: &str, added: (i8, i8), done: Option<&str>) -> Issue {
    let mut issue = crate::model::demo::issues(&crate::model::demo::catalog())
        .into_iter()
        .next()
        .unwrap();
    issue.id = IssueId::from_u128(n);
    issue.project = Some(project.into());
    issue.added = Date {
        year: 2026,
        month: added.0,
        day: added.1,
        hour: 12,
        minute: 0,
    };
    issue.status = Status::new("Todo", StatusType::Unstarted, 0);
    if let Some(at) = done {
        issue.status = Status::new("Done", StatusType::Completed, 0);
        issue.closed_at = Some(
            date(2026, 11, at.parse().unwrap())
                .at(12, 0, 0, 0)
                .to_zoned(jiff::tz::TimeZone::system())
                .unwrap()
                .timestamp(),
        );
    }
    issue
}

#[test]
fn days_count_created_and_completed_from_the_first_task_to_today() {
    let mut canceled = issue(4, "app", (11, 21), Some("22"));
    canceled.status = Status::new("Canceled", StatusType::Canceled, 0);
    let mut trashed = issue(5, "app", (11, 20), None);
    trashed.deleted = true;
    let issues = [
        issue(1, "app", (11, 21), Some("23")),
        issue(2, "app", (11, 21), None),
        issue(3, "server", (11, 1), None),
        canceled,
        trashed,
    ];
    let out = days(&issues, "app", date(2026, 11, 24));
    let shape: Vec<_> = out
        .iter()
        .map(|d| (d.date.day(), d.created.len(), d.completed.len()))
        .collect();
    // From Nov 21, the first App task. A canceled task is not completed,
    // and the trashed one and the Server one count nowhere.
    assert_eq!(shape, [(21, 3, 0), (22, 0, 0), (23, 0, 1), (24, 0, 0)]);
    assert_eq!(out[2].completed, [IssueId::from_u128(1)]);
    assert!(days(&issues, "nothing", date(2026, 11, 24)).is_empty());
}

fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Workspace>) {
    cx.update(crate::init);
    cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .unwrap()
    })
}

#[gpui_kit::test]
fn a_project_shows_the_strip_and_a_day_click_lists_its_tasks(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("day-chart").is_none(),
            "All issues has no strip"
        );
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find("day-chart").is_some(), "a project has one");

        // The demo adds LLM-101, in App, on Nov 10.
        window.click("day-2026-11-10", cx);
    })
    .unwrap();
    // The click's event reaches the workspace when the update ends.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let tasks = view.read(cx).day_tasks().clone();
        assert!(tasks.read(cx).is_open());
        // It opens on the strip's top edge, not over the strip.
        window.render_frame(cx);
        let list = window.find("day-tasks").bounds();
        let strip = window.find("day-chart").bounds();
        assert_eq!(list.bottom(), strip.top(), "the list touches the strip");
        let day = window.find("day-2026-11-10").bounds();
        assert!(
            (list.center().x - day.center().x).abs() < gpui_kit::px(10.)
                || list.left() == gpui_kit::px(8.),
            "centered on the click, or kept inside the window"
        );
        let keys: Vec<String> = tasks
            .read(cx)
            .rows(cx)
            .into_iter()
            .map(|r| r.key.to_string())
            .collect();
        assert_eq!(keys, ["LLM-101"]);
        // Only created tasks that day, so no line between two sets.
        assert!(window.try_find("day-tasks-divider").is_none());

        window.press("enter", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).day_tasks().read(cx).is_open());
        let open = view
            .read(cx)
            .detail(cx)
            .map(|d| view.read(cx).issue(d.issue, cx).key.to_string());
        assert_eq!(open.as_deref(), Some("LLM-101"));
    })
    .unwrap();
}

#[test]
fn the_readout_shows_the_hovered_day_or_the_last_seven_days() {
    use crate::issues::day_chart::readout;
    let issues: Vec<Issue> = (1..=9)
        .map(|n| issue(n, "app", (11, 10 + n as i8), Some("20")))
        .collect();
    let out = days(&issues, "app", date(2026, 11, 20));
    // Nov 11 to Nov 20. The last seven days are Nov 14 to Nov 20: six
    // created, and all nine completed on Nov 20.
    assert_eq!(readout(&out, None), ("Last 7 days".to_string(), 6, 9));
    assert_eq!(readout(&out, Some(0)), ("Wed Nov 11".to_string(), 1, 0));
}

/// A day's shape says how busy it was: nothing, some, or busy. A busy day
/// has at least 3 tasks and at least half as many as the busiest day.
#[test]
fn a_days_level_follows_its_task_count() {
    use crate::issues::day_chart::{Day, Level, busiest, level};
    let day = |created: u128, completed: u128| Day {
        date: date(2026, 11, 10),
        created: (0..created).map(IssueId::from_u128).collect(),
        completed: (100..100 + completed).map(IssueId::from_u128).collect(),
    };
    assert_eq!(level(&day(0, 0), 10), Level::Empty);
    assert_eq!(level(&day(1, 0), 1), Level::Some, "one task is never busy");
    assert_eq!(level(&day(1, 1), 2), Level::Some);
    assert_eq!(
        level(&day(2, 1), 3),
        Level::Busy,
        "created and completed add up"
    );
    assert_eq!(level(&day(2, 2), 10), Level::Some, "under half the busiest");
    assert_eq!(level(&day(3, 2), 10), Level::Busy);
    assert_eq!(busiest(&[day(1, 2), day(4, 0), day(0, 0)]), 4);
    assert_eq!(busiest(&[]), 0);
}

/// Each week's column names its month when its Monday is in the month's
/// first seven days. The first column names its month too, unless a name
/// follows close enough to overlap it.
#[test]
fn the_grid_names_each_month_once() {
    use crate::issues::day_chart::{Day, month_labels};
    let span = |from: jiff::civil::Date, n: i64| -> Vec<Day> {
        (0..n)
            .map(|i| Day {
                date: from.checked_add(jiff::Span::new().days(i)).unwrap(),
                created: Vec::new(),
                completed: Vec::new(),
            })
            .collect()
    };
    // Wed Oct 14 to Fri Dec 4, 2026: two blank days lead the first week.
    let days = span(date(2026, 10, 14), 52);
    let labels: Vec<Option<String>> = month_labels(&days, 2)
        .into_iter()
        .map(|d| d.map(|d| d.strftime("%b %-d").to_string()))
        .collect();
    let at = |n: usize| labels[n].as_deref();
    assert_eq!(labels.len(), 8);
    assert_eq!(at(0), Some("Oct 14"), "the first column names its month");
    // Mondays Oct 19 and 26, then Nov 2, Nov 9 ..., Nov 30 and no Dec name.
    assert_eq!(
        (at(1), at(2), at(3), at(4)),
        (None, None, Some("Nov 2"), None)
    );
    assert_eq!(at(7), None, "Nov 30 is past the first seven days");
    // Up to Mon Dec 7: its week is the last column, which today's date
    // names, so it names no month.
    let days = span(date(2026, 10, 14), 55);
    assert_eq!(month_labels(&days, 2)[8], None);
    // Two columns: the second, the last, names none, so the first does.
    let days = span(date(2026, 10, 28), 12);
    assert_eq!(month_labels(&days, 2), [Some(date(2026, 10, 28)), None]);
    // A project younger than a week has one column and no month name.
    assert_eq!(month_labels(&span(date(2026, 12, 1), 3), 1), [None]);
    // Starting Fri Oct 30, Nov 2 is the next column: the first stays blank.
    let days = span(date(2026, 10, 30), 17);
    let labels = month_labels(&days, 4);
    assert_eq!(labels[0], None);
    assert_eq!(labels[1], Some(date(2026, 11, 2)));
    assert!(month_labels(&[], 0).is_empty());
}

/// The grid puts a week in a column, Monday on top, and the next week in
/// the next column. Every day is a square cell, and a busy day shows its
/// mark. All seven rows fit inside the strip.
#[gpui_kit::test]
fn the_strip_draws_weeks_as_columns_of_days(cx: &mut TestAppContext) {
    use crate::issues::day_chart::{Level, busiest, level};
    let (handle, view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            // Nov 10 holds four tasks, so it is busy.
            this.store().update(cx, |store, cx| {
                for n in [103, 107, 109] {
                    store.modify(IssueId::from_u128(n), |i| i.added.day = 10);
                }
                cx.notify();
            });
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        window.render_frame(cx);
        let cell = |d: &str| window.find(format!("day-2026-11-{d}")).bounds();
        // Mon Nov 9, Tue Nov 10, Sun Nov 15, Mon Nov 16.
        let (mon, tue, sun, next) = (cell("09"), cell("10"), cell("15"), cell("16"));
        assert_eq!(mon.size.width, mon.size.height, "a square");
        assert_eq!(
            (tue.left(), sun.left()),
            (mon.left(), mon.left()),
            "one column"
        );
        assert!(tue.bottom() < sun.top());
        // The days touch, so the pointer never falls between two.
        assert_eq!(mon.bottom(), tue.top(), "no gap down");
        assert_eq!(next.top(), mon.top(), "Monday on top again");
        assert_eq!(next.left(), mon.right(), "the next week to the right");
        let strip = window.find("day-chart").bounds();
        assert!(strip.top() < mon.top() && sun.bottom() < strip.bottom());

        let chart = view.read(cx).day_chart().clone();
        let days = chart.read(cx).days(cx);
        let most = busiest(&days);
        let nov_10 = days.iter().find(|d| d.date == date(2026, 11, 10)).unwrap();
        assert_eq!(level(nov_10, most), Level::Busy);
        for day in days.iter() {
            let mark = window.try_find(format!("day-busy-{}", day.date)).is_some();
            assert_eq!(mark, level(day, most) == Level::Busy, "{}", day.date);
        }
        // The readout keeps its three shapes under the counts.
        let legend = window.find("day-chart-legend").bounds();
        assert!(legend.bottom() <= strip.bottom());
    })
    .unwrap();
}

/// A day with both kinds lists created tasks, a line, then completed ones.
#[gpui_kit::test]
fn a_line_splits_created_from_completed(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        // LLM-103, in App and added on Nov 8, closes on Nov 10, the day
        // LLM-101 was added.
        view.update(cx, |this, cx| {
            this.store().update(cx, |store, cx| {
                let done = issue(103, "app", (11, 8), Some("10"));
                store.modify(IssueId::from_u128(103), |i| {
                    i.status = done.status.clone();
                    i.closed_at = done.closed_at;
                });
                cx.notify();
            });
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        window.click("day-2026-11-10", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let rows: Vec<(String, bool)> = view
            .read(cx)
            .day_tasks()
            .read(cx)
            .rows(cx)
            .into_iter()
            .map(|r| (r.key.to_string(), r.completed))
            .collect();
        assert_eq!(
            rows,
            [
                ("LLM-101".to_string(), false),
                ("LLM-103".to_string(), true)
            ]
        );
        let line = window.find("day-tasks-divider").bounds();
        let created = window.find("day-task-LLM-101-0").bounds();
        let completed = window.find("day-task-LLM-103-1").bounds();
        assert!(created.bottom() <= line.top() && line.bottom() <= completed.top());
    })
    .unwrap();
}

/// At 100% a cell is 9 px with 2 px between cells, and the strip is 98 px
/// in all. Every zoom step rounds each size to whole px.
#[test]
fn the_strip_sizes_follow_the_zoom_in_whole_px() {
    use crate::issues::day_chart::Metrics;
    let m = Metrics::at(1.);
    assert_eq!(
        (m.cell, m.gap, m.mark, m.mark_left, m.height),
        (9., 2., 1., 4., 98.)
    );
    for &zoom in crate::shell::theme::ZOOM_STEPS {
        let m = Metrics::at(zoom);
        for v in [
            m.cell,
            m.gap,
            m.mark,
            m.mark_left,
            m.mark_inset,
            m.grid,
            m.height,
        ] {
            assert_eq!(v, v.round(), "{v} at {zoom}");
        }
        assert!(m.gap >= 1. && m.mark >= 1., "a gap and a mark at {zoom}");
        assert!(m.mark_inset * 2. < m.cell, "the mark fits at {zoom}");
        assert_eq!((m.cell - m.mark) % 2., 0., "the mark centers at {zoom}");
    }
    assert_eq!(Metrics::at(2.).height, 196.);
}

/// Zoomed in, the strip grows with its text, so the readout keeps all
/// four lines inside it, and the day list grows too.
#[gpui_kit::test]
fn zoom_grows_the_strip_and_the_day_list(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let measure = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let strip = window.find("day-chart").bounds();
            let last = window.find("day-chart-legend").bounds();
            assert!(
                last.bottom() <= strip.bottom(),
                "the readout's last line fits: {last:?} in {strip:?}"
            );
            // The legend fits the readout's width too, inside its padding.
            let readout = window.find("day-chart-readout").bounds();
            assert!(
                last.right() <= readout.right() - window.rem_size(),
                "the legend fits: {last:?} in {readout:?}"
            );
            // The grid's last row and today's date fit too.
            let today = window.find("day-chart-today").bounds();
            assert!(today.bottom() <= strip.bottom(), "{today:?} in {strip:?}");
            strip.size.height
        })
        .unwrap()
    };
    cx.update_window(handle, |_, _, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
    })
    .unwrap();
    for zoom in [0.5, 0.75, 1.25] {
        cx.update(|cx| crate::shell::theme::set_zoom(zoom, cx));
        measure(cx);
    }
    cx.update(|cx| crate::shell::theme::set_zoom(1., cx));
    let small = measure(cx);
    cx.update(|cx| crate::shell::theme::set_zoom(2., cx));
    let big = measure(cx);
    assert!(big > small * 1.9, "{small:?} grows to {big:?}");

    cx.update_window(handle, |_, window, cx| {
        window.click("day-2026-11-10", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let list = window.find("day-tasks").bounds();
        assert_eq!(list.size.width, window.rem_size() * 30.);
    })
    .unwrap();
}

/// The strip comes back after any trip away from a project.
#[gpui_kit::test]
fn the_strip_comes_back_after_leaving_the_project(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    for (scope, shown) in [
        (Scope::Project("app".into()), true),
        (Scope::All, false),
        (Scope::Project("app".into()), true),
        (Scope::Project("server".into()), true),
        (Scope::Team("LLM".into()), false),
        (Scope::Project("server".into()), true),
    ] {
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |this, cx| this.set_scope(scope.clone(), cx));
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let found = window.try_find("day-chart").is_some();
            assert_eq!(found, shown, "{scope:?}");
            if shown {
                let strip = window.find("day-chart").bounds();
                assert!(
                    strip.size.height > gpui_kit::px(40.),
                    "{scope:?}: {strip:?}"
                );
            }
        })
        .unwrap();
    }
}

/// Hover opens a day's list without the keyboard, the pointer can cross
/// onto it, and it closes a moment after the pointer leaves both. A click
/// still pins it with the keyboard.
#[gpui_kit::test]
fn hovering_a_day_shows_its_list(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let tasks = |cx: &mut TestAppContext| cx.read(|cx| view.read(cx).day_tasks().clone());
    let state = |cx: &mut TestAppContext| {
        let t = tasks(cx);
        cx.read(|cx| (t.read(cx).is_open(), t.read(cx).is_pinned()))
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        window.hover("day-2026-11-10", cx);
    })
    .unwrap();
    assert_eq!(state(cx), (true, false), "hover opens it, unpinned");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // Onto the list: it stays.
        window.hover("day-tasks", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    assert_eq!(state(cx), (true, false), "the pointer on the list keeps it");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.hover("day-chart-readout", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    assert_eq!(state(cx), (false, false), "leaving both closes it");

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("day-2026-11-10", cx);
    })
    .unwrap();
    assert_eq!(state(cx), (true, true), "a click pins it");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.hover("day-chart-readout", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    assert_eq!(state(cx), (true, true), "a pinned list ignores the pointer");
}

/// The pointer can climb from a day to its list over the days above it:
/// they wait while it moves up, however long the list was read first, and
/// a day it rests on takes over after a moment. A move down is at once.
#[gpui_kit::test]
fn the_pointer_can_climb_to_the_list(cx: &mut TestAppContext) {
    use crate::issues::day_chart::AIM_FOR;
    let (handle, view) = open(cx);
    let shown = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let tasks = view.read(cx).day_tasks().read(cx);
            tasks
                .rows(cx)
                .into_iter()
                .map(|r| r.key.to_string())
                .collect::<Vec<_>>()
        })
    };
    let hover = |id: &'static str, cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.hover(id, cx))
            .unwrap();
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
    })
    .unwrap();
    // Wed Nov 4 holds LLM-107.
    hover("day-2026-11-04", cx);
    assert_eq!(shown(cx), ["LLM-107"]);
    // Down the same week to Sun Nov 8 (LLM-103): it takes over at once.
    hover("day-2026-11-08", cx);
    assert_eq!(shown(cx), ["LLM-103"]);
    // The owner reads the list, then climbs over Mon Nov 2 (LLM-109).
    cx.executor().advance_clock(AIM_FOR * 3);
    hover("day-2026-11-02", cx);
    assert_eq!(shown(cx), ["LLM-103"], "the climb keeps the list");
    cx.executor().advance_clock(AIM_FOR / 2);
    assert_eq!(shown(cx), ["LLM-103"]);
    // A slow climb inside Nov 2 keeps waiting while it rises.
    cx.update_window(handle, |_, window, cx| {
        let mut at = window.find("day-2026-11-02").bounds().center();
        at.y -= gpui_kit::px(2.);
        window.dispatch_event(
            gpui_kit::PlatformInput::MouseMove(gpui_kit::MouseMoveEvent {
                position: at,
                pressed_button: None,
                modifiers: Default::default(),
            }),
            cx,
        );
    })
    .unwrap();
    // A dip of a px is jitter, and the climb goes on.
    cx.update_window(handle, |_, window, cx| {
        let mut at = window.find("day-2026-11-02").bounds().center();
        at.y -= gpui_kit::px(1.);
        window.dispatch_event(
            gpui_kit::PlatformInput::MouseMove(gpui_kit::MouseMoveEvent {
                position: at,
                pressed_button: None,
                modifiers: Default::default(),
            }),
            cx,
        );
    })
    .unwrap();
    assert_eq!(shown(cx), ["LLM-103"], "a dip is jitter");
    cx.executor().advance_clock(AIM_FOR * 3 / 4);
    assert_eq!(shown(cx), ["LLM-103"], "still rising");
    // The pointer rests on Nov 2, so it takes over.
    cx.executor().advance_clock(AIM_FOR);
    assert_eq!(shown(cx), ["LLM-109"]);

    // A click mid climb pins the clicked day, and the readout shows it.
    hover("day-2026-11-08", cx);
    cx.update_window(handle, |_, window, cx| window.click("day-2026-11-02", cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let readout = window.find("day-chart-readout").bounds();
        let ring = window.find("day-ring").bounds();
        let nov_2 = window.find("day-2026-11-02").bounds();
        assert!(nov_2.contains(&ring.center()), "the ring is on Nov 2");
        assert!(readout.size.width > gpui_kit::px(0.));
    })
    .unwrap();
    assert_eq!(shown(cx), ["LLM-109"]);
    cx.update_window(handle, |_, window, cx| window.press("escape", cx))
        .unwrap();

    // A move up two weeks aside is no climb to the list: Fri Oct 23
    // (LLM-119) takes over at once.
    hover("day-2026-11-08", cx);
    assert_eq!(shown(cx), ["LLM-103"]);
    hover("day-2026-10-23", cx);
    assert_eq!(shown(cx), ["LLM-119"]);
}

/// The hovered day's ring sits just outside its cell, empty days too.
#[gpui_kit::test]
fn the_hovered_day_has_a_ring(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        // Thu Nov 5 has no task.
        window.hover("day-2026-11-05", cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let ring = window.find("day-ring").bounds();
        let slot = window.find("day-2026-11-05").bounds();
        assert_eq!(
            ring.origin,
            slot.origin - gpui_kit::point(gpui_kit::px(1.), gpui_kit::px(1.))
        );
    })
    .unwrap();
}

/// Moving to a day with more tasks keeps the card and glides its height
/// to the new content, instead of jumping.
#[gpui_kit::test]
fn the_card_glides_to_the_next_days_height(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    cx.update(|cx| crate::shell::motion::set(true, cx));
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            // LLM-107 moves to Sun Nov 8, so that day holds two tasks.
            this.store().update(cx, |store, cx| {
                store.modify(IssueId::from_u128(107), |i| i.added.day = 8);
                cx.notify();
            });
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        // LLM-109 alone, on Mon Nov 2.
        window.hover("day-2026-11-02", cx);
    })
    .unwrap();
    let card = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            window.find("day-tasks").bounds().size.height
        })
        .unwrap()
    };
    let one = card(cx);
    // Down the same week, so the move is at once.
    cx.update_window(handle, |_, window, cx| window.hover("day-2026-11-08", cx))
        .unwrap();
    let during = card(cx);
    cx.executor()
        .advance_clock(crate::shell::motion::CARD_GLIDE * 3);
    let two = card(cx);
    assert!(two > one, "{one:?} grows to {two:?}");
    assert!(
        during < two,
        "the card does not jump to the new height: {one:?}, {during:?}, {two:?}"
    );
}

/// `g a`, `:activity` and View > Toggle Activity Strip hide and show the
/// strip, close an open day list, and save the choice.
#[gpui_kit::test]
fn the_strip_can_be_hidden_and_shown(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let strip = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("day-chart").is_some()
        })
        .unwrap()
    };
    view.update(cx, |this, cx| {
        this.set_scope(Scope::Project("app".into()), cx)
    });
    assert!(strip(cx));
    cx.update_window(handle, |_, window, cx| window.click("day-2026-11-10", cx))
        .unwrap();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("escape", cx);
        window.press("g", cx);
        window.press("a", cx);
    })
    .unwrap();
    assert!(!strip(cx), "g a hides it");
    cx.read(|cx| {
        let this = view.read(cx);
        assert!(!this.day_tasks().read(cx).is_open());
        assert!(!this.current_settings(cx).activity_strip, "saved");
    });

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.run_command("activity", window, cx))
    })
    .unwrap();
    assert!(strip(cx), ":activity shows it");

    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::app_menus::MenuActivityStrip), cx)
    })
    .unwrap();
    assert!(!strip(cx), "the View menu hides it");
}

/// In a window narrower than the card, the card shrinks to the window
/// less 8 px on each side, instead of running off the right edge (LLM-565).
#[gpui_kit::test]
fn the_card_stays_inside_a_narrow_window(cx: &mut TestAppContext) {
    use gpui_kit::{Bounds, WindowBounds, point, px, size};
    cx.update(crate::init);
    let width = px(470.);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.), px(0.)),
            size(width, px(700.)),
        ))),
        ..Default::default()
    };
    let (handle, view) = cx.update(|cx| {
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .unwrap()
    });
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
        window.render_frame(cx);
        // The card is 30 rem, wider than this window.
        window.click("day-2026-11-10", cx);
    })
    .unwrap();
    // The click's event reaches the workspace when the update ends.
    let card = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            assert_eq!(window.viewport_size().width, width);
            window.find("day-tasks").bounds()
        })
        .unwrap();
    assert!(card.left() >= px(8.), "left edge {:?}", card.left());
    assert!(
        card.right() <= width - px(8.),
        "right edge {:?} in a {width:?} window",
        card.right()
    );
}

/// LLM-652: the strip counts the store once per change, not on each
/// draw, as the inbox does.
#[gpui_kit::test]
fn the_strip_counts_once_per_store_change(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let chart = cx.read(|cx| view.read(cx).day_chart().clone());
    let builds = |cx: &TestAppContext| cx.read(|cx| chart.read(cx).builds.get());
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.set_scope(Scope::Project("app".into()), cx)
        });
        window.render_frame(cx);
    })
    .unwrap();
    let first = builds(cx);
    assert!(first >= 1);

    // Draws with no store change count nothing.
    cx.update_window(handle, |_, window, cx| {
        for _ in 0..3 {
            chart.update(cx, |_, cx| cx.notify());
            window.render_frame(cx);
        }
    })
    .unwrap();
    assert_eq!(builds(cx), first);

    // A store change counts once, however often it draws after.
    let renamed = cx.read(|cx| {
        let mut issue = view
            .read(cx)
            .store()
            .read(cx)
            .iter()
            .next()
            .unwrap()
            .clone();
        issue.title = "Renamed".into();
        issue
    });
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.upsert_issue(renamed, cx));
        window.render_frame(cx);
        chart.update(cx, |_, cx| cx.notify());
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(builds(cx), first + 1);
}
