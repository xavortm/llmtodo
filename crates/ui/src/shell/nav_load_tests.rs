//! LLM-643: moving through the list with the preview open loads only the
//! task the selection rests on. Holding Down sends no request for the
//! tasks it passes, and one step still loads at once.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::model::backend::{Backend, Request};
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
