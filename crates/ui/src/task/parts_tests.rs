//! LLM-656: the eye menu shows or hides parts of the task view.

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

use crate::shell::tests::{open_task_with_settings, task_part_entry};
use crate::task::parts::Part;

/// Clicks the eye button and the menu entry of `part`.
fn click_part(handle: AnyWindowHandle, part: Part, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("detail-parts-button", cx);
        window.render_frame(cx);
    })
    .unwrap();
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
        assert!(window.try_find("detail-parts-button").is_some());
        assert!(window.try_find("labels-group").is_some());
    })
    .unwrap();

    click_part(handle, Part::Labels, cx);
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("labels-group").is_none());
        // The rest of the meta line stays.
        assert!(window.try_find("cost-line").is_some());
    })
    .unwrap();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).current_settings(cx).hidden_task_parts,
            ["labels"]
        );
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let saved = crate::settings::SettingsStore::at(path.clone()).load();
    assert_eq!(saved.hidden_task_parts, ["labels"]);

    // The next time it opens, the checks match the view.
    cx.update_window(handle, |_, window, cx| {
        window.click("detail-parts-button", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let menu = window.within("popup-menu");
        assert_eq!(
            menu.find(task_part_entry(Part::Labels)).checked(),
            Some(false)
        );
        assert_eq!(menu.find(task_part_entry(Part::Cost)).checked(), Some(true));
        window.press("escape", cx);
    })
    .unwrap();

    click_part(handle, Part::Labels, cx);
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("labels-group").is_some());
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
