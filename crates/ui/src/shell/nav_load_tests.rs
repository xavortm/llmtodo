//! LLM-643: moving through the list with the preview open loads only the
//! task the selection rests on. Holding Down sends no request for the
//! tasks it passes, and one step still loads at once.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::model::backend::{Backend, Request};
use crate::model::scope::Scope;
use crate::shell::workspace::{LOAD_SETTLE, Workspace};

fn open(
    cx: &mut TestAppContext,
) -> (
    AnyWindowHandle,
    Entity<Workspace>,
    UnboundedReceiver<Request>,
) {
    cx.update(crate::init);
    let (handle, view) = cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .expect("open test window")
    });
    let (backend, requests) = Backend::detached();
    view.update(cx, |this, _| this.attach_backend(backend));
    (handle, view, requests)
}

/// The keys of the detail and history requests sent since the last call.
fn loads(requests: &mut UnboundedReceiver<Request>) -> (Vec<String>, Vec<String>) {
    let (mut fetched, mut history) = (Vec::new(), Vec::new());
    while let Ok(r) = requests.try_recv() {
        match r {
            Request::Fetch { key } => fetched.push(key),
            Request::History { key } => history.push(key),
            _ => {}
        }
    }
    (fetched, history)
}

fn press(handle: AnyWindowHandle, keys: &[&str], cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        for key in keys {
            window.press(key, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
}

fn open_key(view: &Entity<Workspace>, cx: &mut TestAppContext) -> String {
    cx.read(|cx| {
        let this = view.read(cx);
        let id = this.detail(cx).expect("a task is open").issue;
        this.issue(id, cx).key.to_string()
    })
}

fn settle(cx: &mut TestAppContext) {
    cx.executor().advance_clock(LOAD_SETTLE);
    cx.run_until_parked();
}

#[gpui_kit::test]
fn holding_down_loads_only_the_task_it_stops_on(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    press(handle, &["enter"], cx);
    let first = open_key(&view, cx);
    let (fetched, history) = loads(&mut requests);
    assert_eq!(fetched, std::slice::from_ref(&first));
    assert_eq!(history, [first]);
    settle(cx);

    // A held key: many steps with no pause between them.
    press(handle, &["j", "j", "j", "j", "j"], cx);
    let stop = open_key(&view, cx);
    let (fetched, history) = loads(&mut requests);
    // The first step loads at once. The tasks passed after it do not.
    assert!(fetched.len() <= 1, "{fetched:?}");
    assert!(history.len() <= 1, "{history:?}");
    assert!(!fetched.contains(&stop) && !history.contains(&stop));

    // Once the selection rests, the task it rests on loads, once.
    settle(cx);
    let (fetched, history) = loads(&mut requests);
    assert_eq!(fetched, std::slice::from_ref(&stop));
    assert_eq!(history, [stop]);
    settle(cx);
    assert_eq!(loads(&mut requests), (vec![], vec![]));
}

#[gpui_kit::test]
fn one_step_loads_at_once(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    press(handle, &["enter"], cx);
    settle(cx);
    loads(&mut requests);

    press(handle, &["j"], cx);
    let next = open_key(&view, cx);
    let (fetched, history) = loads(&mut requests);
    assert_eq!(fetched, std::slice::from_ref(&next));
    assert_eq!(history, [next]);
    // Nothing more once it settles.
    settle(cx);
    assert_eq!(loads(&mut requests), (vec![], vec![]));

    // Back up to a task loaded before: its history is asked again, its
    // git panel is not.
    press(handle, &["k"], cx);
    let back = open_key(&view, cx);
    settle(cx);
    let (fetched, history) = loads(&mut requests);
    assert!(fetched.is_empty(), "{fetched:?}");
    assert_eq!(history, [back]);
}

/// Key repeat at 40 ms, down and back up, for longer than `LOAD_SETTLE`
/// in all. The answer for the first task arrives mid-hold, as it does from
/// a real server, and must not ask for the task selected then.
#[gpui_kit::test]
fn a_held_key_with_answers_arriving_loads_only_where_it_stops(cx: &mut TestAppContext) {
    let repeat = std::time::Duration::from_millis(40);
    let (handle, view, mut requests) = open(cx);
    press(handle, &["enter"], cx);
    settle(cx);
    loads(&mut requests);

    let mut fetched_on_the_way = Vec::new();
    let mut history_on_the_way = Vec::new();
    let mut first = String::new();
    for (ix, key) in ["j", "j", "j", "j", "k", "k", "j", "j"].iter().enumerate() {
        press(handle, &[key], cx);
        if ix == 1 {
            // The first step's answer arrives a step later, while the key
            // is still held, as a round trip to a real server does.
            view.update(cx, |this, cx| {
                let issue = this.issue_by_key(&first, cx).clone();
                this.upsert_issue(issue, cx);
            });
        }
        let (fetched, history) = loads(&mut requests);
        if ix == 0 {
            // The first step loads at once.
            assert_eq!(fetched.len(), 1, "{fetched:?}");
            assert_eq!(history.len(), 1, "{history:?}");
            first = fetched[0].clone();
        } else {
            fetched_on_the_way.extend(fetched);
            history_on_the_way.extend(history);
        }
        cx.executor().advance_clock(repeat);
        cx.run_until_parked();
    }
    let (fetched, history) = loads(&mut requests);
    fetched_on_the_way.extend(fetched);
    history_on_the_way.extend(history);
    assert!(fetched_on_the_way.is_empty(), "{fetched_on_the_way:?}");
    assert!(history_on_the_way.is_empty(), "{history_on_the_way:?}");

    let stop = open_key(&view, cx);
    settle(cx);
    let (fetched, history) = loads(&mut requests);
    assert_eq!(fetched, std::slice::from_ref(&stop));
    assert_eq!(history, [stop]);
}

/// A click right after a step loads at once: it never waits for the gate.
#[gpui_kit::test]
fn a_click_after_a_step_loads_at_once(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    press(handle, &["enter"], cx);
    settle(cx);
    press(handle, &["j"], cx);
    loads(&mut requests);

    let id = cx.read(|cx| view.read(cx).issue_by_key("LLM-105", cx).id);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.click_row(id, crate::issues::list::RowClick::Plain, window, cx)
        });
    })
    .unwrap();
    let (fetched, history) = loads(&mut requests);
    assert_eq!(fetched, ["LLM-105"]);
    assert_eq!(history, ["LLM-105"]);
}

/// The history of a task passed on the way arrives after the selection
/// moved on, so it is dropped. Coming back to that task asks again.
#[gpui_kit::test]
fn a_task_whose_history_was_dropped_asks_again_on_return(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    press(handle, &["enter"], cx);
    settle(cx);
    loads(&mut requests);

    press(handle, &["j"], cx);
    let b = open_key(&view, cx);
    assert_eq!(loads(&mut requests).1, std::slice::from_ref(&b));
    press(handle, &["j"], cx);
    // B's answer arrives while C shows, and is dropped.
    view.update(cx, |this, cx| {
        this.apply_event(
            crate::model::backend::Event::History {
                key: b.clone(),
                history: Box::new(
                    serde_json::from_value(serde_json::json!({"revisions": [], "activity": []}))
                        .unwrap(),
                ),
            },
            cx,
        )
    });
    press(handle, &["k"], cx);
    assert_eq!(open_key(&view, cx), b);
    settle(cx);
    assert_eq!(loads(&mut requests).1, [b]);
}

/// The views and documents asked for: a saved view by name, a document by ID.
fn scope_asks(requests: &mut UnboundedReceiver<Request>) -> Vec<String> {
    let mut asked = Vec::new();
    while let Ok(r) = requests.try_recv() {
        match r {
            Request::ViewIssues { name } => asked.push(format!("view {name}")),
            Request::Document { id } => asked.push(format!("doc {id}")),
            _ => {}
        }
    }
    asked
}

fn run(handle: AnyWindowHandle, view: &Entity<Workspace>, command: &str, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.run_command(command, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

fn scope(view: &Entity<Workspace>, cx: &mut TestAppContext) -> Scope {
    cx.read(|cx| view.read(cx).scope(cx))
}

/// Holds j to the end of the sidebar at key-repeat speed, then k back up
/// to the last scope that `stop` picks. Returns what it asked on the way.
fn walk_and_back(
    handle: AnyWindowHandle,
    view: &Entity<Workspace>,
    requests: &mut UnboundedReceiver<Request>,
    stop: impl Fn(&Scope) -> bool,
    catalog_mid_hold: bool,
    cx: &mut TestAppContext,
) -> Vec<String> {
    let repeat = std::time::Duration::from_millis(40);
    run(handle, view, "sidebar", cx);
    press(handle, &["h"], cx);
    settle(cx);
    scope_asks(requests);
    let mut on_the_way = Vec::new();
    let mut passed = false;
    for ix in 0..30 {
        press(handle, &["j"], cx);
        let here = stop(&scope(view, cx));
        passed |= here;
        if here && catalog_mid_hold && ix > 0 {
            // A live catalog change arrives while the key is held.
            view.update(cx, |this, cx| {
                let catalog = this.store().read(cx).catalog.clone();
                this.apply_catalog(catalog, cx);
            });
        }
        let asked = scope_asks(requests);
        if ix > 0 {
            on_the_way.extend(asked);
        }
        cx.executor().advance_clock(repeat);
        cx.run_until_parked();
    }
    assert!(passed, "the walk passes the scope to stop on");
    for _ in 0..30 {
        if stop(&scope(view, cx)) {
            break;
        }
        press(handle, &["k"], cx);
        cx.executor().advance_clock(repeat);
        cx.run_until_parked();
    }
    on_the_way.extend(scope_asks(requests));
    on_the_way
}

/// LLM-644: holding j in the sidebar passes saved views and documents
/// without asking the server for each. The view it rests on asks once.
#[gpui_kit::test]
fn holding_j_in_the_sidebar_asks_only_for_the_view_it_stops_on(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    let on_the_way = walk_and_back(
        handle,
        &view,
        &mut requests,
        |s| matches!(s, Scope::View(_)),
        false,
        cx,
    );
    assert!(on_the_way.is_empty(), "{on_the_way:?}");
    let Scope::View(name) = scope(&view, cx) else {
        panic!("rests on a saved view");
    };
    settle(cx);
    assert_eq!(scope_asks(&mut requests), [format!("view {name}")]);
    settle(cx);
    assert!(scope_asks(&mut requests).is_empty());
}

/// The same for a document: the one it rests on asks once.
#[gpui_kit::test]
fn holding_j_in_the_sidebar_asks_only_for_the_document_it_stops_on(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    let on_the_way = walk_and_back(
        handle,
        &view,
        &mut requests,
        |s| matches!(s, Scope::Document(_)),
        true,
        cx,
    );
    assert!(on_the_way.is_empty(), "{on_the_way:?}");
    assert!(matches!(scope(&view, cx), Scope::Document(_)));
    settle(cx);
    let asked = scope_asks(&mut requests);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("doc "), "{asked:?}");
}

/// A view picked by name right after a sidebar step asks at once, and the
/// step's gate asks nothing more when it ends.
#[gpui_kit::test]
fn a_view_picked_after_a_sidebar_step_asks_once(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(cx);
    run(handle, &view, "sidebar", cx);
    press(handle, &["h"], cx);
    settle(cx);
    press(handle, &["j"], cx);
    press(handle, &["j"], cx);
    scope_asks(&mut requests);
    view.update(cx, |this, cx| {
        this.set_scope(Scope::View("Open bugs".into()), cx)
    });
    assert_eq!(scope_asks(&mut requests), ["view Open bugs"]);
    settle(cx);
    assert!(scope_asks(&mut requests).is_empty());
}

/// One Ctrl-O back to another scope, with a task open that fits there,
/// loads the task it lands on at once. A held Ctrl-O loads only where it
/// stops.
#[gpui_kit::test]
fn back_loads_at_once_and_a_held_back_only_where_it_stops(cx: &mut TestAppContext) {
    let repeat = std::time::Duration::from_millis(40);
    let (handle, view, mut requests) = open(cx);
    // Each round leaves one entry in All and one in the team, each with
    // its own task open.
    press(handle, &["enter"], cx);
    for _ in 0..4 {
        press(handle, &["j"], cx);
        settle(cx);
        run(handle, &view, "team llm", cx);
        press(handle, &["j"], cx);
        settle(cx);
        run(handle, &view, "all", cx);
    }
    run(handle, &view, "team llm", cx);
    press(handle, &["j"], cx);
    settle(cx);
    loads(&mut requests);

    // One step back, from the team to All: its task loads at once.
    press(handle, &["ctrl-o"], cx);
    assert_eq!(scope(&view, cx), Scope::All);
    let back = open_key(&view, cx);
    assert_eq!(loads(&mut requests).1, [back]);
    settle(cx);
    loads(&mut requests);

    // Held: nothing loads on the way after the first step.
    let mut on_the_way = Vec::new();
    for ix in 0..5 {
        press(handle, &["ctrl-o"], cx);
        let (fetched, history) = loads(&mut requests);
        if ix > 0 {
            on_the_way.extend(fetched);
            on_the_way.extend(history);
        }
        cx.executor().advance_clock(repeat);
        cx.run_until_parked();
    }
    let (fetched, history) = loads(&mut requests);
    on_the_way.extend(fetched);
    on_the_way.extend(history);
    assert!(on_the_way.is_empty(), "{on_the_way:?}");
    let stop = open_key(&view, cx);
    settle(cx);
    assert_eq!(loads(&mut requests).1, [stop]);
}
