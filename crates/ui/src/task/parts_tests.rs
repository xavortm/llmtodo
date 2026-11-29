//! LLM-656: the eye menu shows or hides parts of the task view.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

use crate::shell::tests::{open_task_with_settings, task_part_entry};
use crate::task::parts::Part;

fn open_menu(handle: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("detail-parts-button", cx);
        window.render_frame(cx);
    })
    .unwrap();
}

/// Clicks the checkbox of `part` in the open eye menu.
fn click_part(handle: AnyWindowHandle, part: Part, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.within("popup-menu").click(task_part_entry(part), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_eye_menu_hides_a_part_and_saves_the_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui.json");
    let (handle, view) = open_task_with_settings(&path, Default::default(), cx);
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("labels-group").is_some());
        assert!(window.try_find("cost-line").is_some());
    })
    .unwrap();

    // Two clicks in one go: the menu stays open after the first.
    open_menu(handle, cx);
    click_part(handle, Part::Labels, cx);
    cx.update_window(handle, |_, window, _| {
        assert!(
            window.try_find("popup-menu").is_some(),
            "the menu stays open"
        );
        assert!(window.try_find("labels-group").is_none());
        assert!(window.try_find("cost-line").is_some());
        let menu = window.within("popup-menu");
        assert_eq!(
            menu.find(task_part_entry(Part::Labels)).checked(),
            Some(false)
        );
        assert_eq!(menu.find(task_part_entry(Part::Cost)).checked(), Some(true));
    })
    .unwrap();
    click_part(handle, Part::Cost, cx);
    cx.update_window(handle, |_, window, cx| {
        assert!(window.try_find("cost-line").is_none());
        assert_eq!(
            window
                .within("popup-menu")
                .find(task_part_entry(Part::Cost))
                .checked(),
            Some(false)
        );
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).current_settings(cx).hidden_task_parts,
            ["labels", "cost"]
        );
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let saved = crate::settings::SettingsStore::at(path.clone()).load();
    assert_eq!(saved.hidden_task_parts, ["labels", "cost"]);

    // The same boxes bring them back.
    open_menu(handle, cx);
    click_part(handle, Part::Labels, cx);
    click_part(handle, Part::Cost, cx);
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("labels-group").is_some());
        assert!(window.try_find("cost-line").is_some());
    })
    .unwrap();
    cx.read(|cx| {
        assert!(
            view.read(cx)
                .current_settings(cx)
                .hidden_task_parts
                .is_empty()
        )
    });
}

/// The small items of the meta line come first, then a line, then the
/// panels.
#[gpui_kit::test]
fn a_line_splits_the_small_items_from_the_panels(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (handle, _) = open_task_with_settings(&dir.path().join("ui.json"), Default::default(), cx);
    open_menu(handle, cx);
    cx.update_window(handle, |_, window, _| {
        let menu = window.within("popup-menu");
        let top = |part| menu.find(task_part_entry(part)).bounds().top();
        let deps = menu.find(task_part_entry(Part::Deps)).bounds();
        let lock = menu.find(task_part_entry(Part::Lock)).bounds();
        let labels = menu.find(task_part_entry(Part::Labels)).bounds();
        let priority = menu.find(task_part_entry(Part::Priority)).bounds();
        // The gap between two groups is wider than between two items.
        let item_gap = top(Part::Labels) - priority.bottom();
        let group_gap = lock.top() - deps.bottom();
        assert!(group_gap > item_gap, "{group_gap:?} <= {item_gap:?}");
        assert!(labels.top() >= priority.bottom());
    })
    .unwrap();
}

#[gpui_kit::test]
fn hidden_parts_come_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let settings = crate::settings::UiSettings {
        // An unknown name is ignored.
        hidden_task_parts: vec![
            "priority".into(),
            "labels".into(),
            "cost".into(),
            "deps".into(),
            "gone".into(),
        ],
        ..Default::default()
    };
    let (handle, view) = open_task_with_settings(&dir.path().join("ui.json"), settings, cx);
    cx.update_window(handle, |_, window, _| {
        // Every group of the meta line is hidden, so the line is gone.
        assert!(window.try_find("detail-meta").is_none());
        assert!(window.try_find("detail-title").is_some());
        assert!(window.try_find("detail-parts-button").is_some());
    })
    .unwrap();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).current_settings(cx).hidden_task_parts,
            ["priority", "labels", "cost", "deps"]
        );
    });
}

/// The Labels menu takes several labels without closing (LLM-656).
#[gpui_kit::test]
fn the_labels_menu_stays_open_for_several_labels(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (handle, view) =
        open_task_with_settings(&dir.path().join("ui.json"), Default::default(), cx);
    let labels_now = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let view = view.read(cx);
            let id = view.detail(cx).unwrap().issue;
            view.store().read(cx).get(id).unwrap().labels.len()
        })
    };
    let before = labels_now(cx);
    cx.update_window(handle, |_, window, cx| {
        window.click("labels", cx);
        window.render_frame(cx);
    })
    .unwrap();
    let checked = |ix: usize, cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window
                .within("popup-menu")
                .find(("labels-item", ix))
                .checked()
                .unwrap()
        })
        .unwrap()
    };
    let (first, second) = (checked(0, cx), checked(1, cx));
    for ix in [0usize, 1] {
        cx.update_window(handle, |_, window, cx| {
            window.within("popup-menu").click(("labels-item", ix), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    assert!(
        cx.update_window(handle, |_, window, _| window
            .try_find("popup-menu")
            .is_some())
            .unwrap(),
        "the menu stays open"
    );
    assert_eq!(checked(0, cx), !first);
    assert_eq!(checked(1, cx), !second);
    let change = |on: bool| if on { -1 } else { 1 };
    assert_eq!(
        labels_now(cx) as i32,
        before as i32 + change(first) + change(second)
    );
}

/// The description hides in the preview, and the editor still shows.
#[gpui_kit::test]
fn the_eye_menu_hides_the_description(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (handle, view) =
        open_task_with_settings(&dir.path().join("ui.json"), Default::default(), cx);
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("preview").is_some());
    })
    .unwrap();
    open_menu(handle, cx);
    click_part(handle, Part::Description, cx);
    cx.update_window(handle, |_, window, cx| {
        assert!(window.try_find("preview").is_none());
        assert!(window.try_find("detail-title").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).current_settings(cx).hidden_task_parts,
            ["description"]
        );
    });
    // Editing shows the description again: the editor and its header.
    cx.update_window(handle, |_, window, cx| {
        window.press("e", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).detail(cx).map(|d| d.mode),
            Some(crate::task::task_view::DetailMode::Editing)
        );
        assert!(window.try_find("mode-toggle").is_some());
    })
    .unwrap();
}
