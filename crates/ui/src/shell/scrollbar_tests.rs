//! UI integration tests for the panel scrollbar (LLM-653): the show rule,
//! a click on the track, and a drag of the thumb, in the issue list (a
//! virtual list), the sidebar, the filter panel and the Settings view.

use gpui_kit::component::Theme;
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, TestAppContext, Window,
    WindowBounds, WindowOptions, point, px, size,
};

use crate::shell::tests::mouse;
use crate::shell::workspace::Workspace;

/// A short window, so every panel has more content than room.
fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Workspace>) {
    // The bar shows from the first frame, so a click needs no hover first.
    open_with(ScrollbarMode::Always, size(px(1000.), px(240.)), cx)
}

fn open_with(
    mode: ScrollbarMode,
    window_size: gpui_kit::Size<Pixels>,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<Workspace>) {
    cx.update(crate::init);
    cx.update(|cx| Theme::set_scrollbar_mode(mode, cx));
    cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    window_size,
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| Workspace::new(window, cx)),
        )
        .expect("open test window")
    })
}

fn run(handle: AnyWindowHandle, view: &Entity<Workspace>, command: &str, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |this, cx| this.run_command(command, window, cx));
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn press(window: &mut Window, at: Point<Pixels>, cx: &mut App) {
    let modifiers = Default::default();
    mouse(
        window,
        MouseMoveEvent {
            position: at,
            pressed_button: None,
            modifiers,
        },
        cx,
    );
    mouse(
        window,
        MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers,
            click_count: 1,
            first_mouse: false,
        },
        cx,
    );
}

fn release(window: &mut Window, at: Point<Pixels>, cx: &mut App) {
    mouse(
        window,
        MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Default::default(),
            click_count: 1,
        },
        cx,
    );
}

/// A point on the track, `x` from the panel's right edge, near its bottom.
fn track_bottom(bounds: Bounds<Pixels>, x: f32) -> Point<Pixels> {
    point(bounds.right() - px(x), bounds.bottom() - px(6.))
}

/// A click on the track near the bottom of `scroll`'s panel scrolls it
/// down.
fn track_click_scrolls(handle: AnyWindowHandle, scroll: &ScrollHandle, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = scroll.bounds();
        assert!(bounds.size.height > px(0.), "the panel is drawn");
        assert!(scroll.max_offset().y > px(0.), "the panel has more to show");
        assert_eq!(scroll.offset().y, px(0.));
        let at = track_bottom(bounds, 4.);
        press(window, at, cx);
        release(window, at, cx);
        window.render_frame(cx);
        assert!(scroll.offset().y < px(0.), "the click scrolled down");
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_bar_shows_on_hover_unless_the_system_always_shows_it(cx: &mut TestAppContext) {
    cx.update(crate::init);
    cx.update(|cx| {
        for (system, shown) in [
            (ScrollbarMode::Scrolling, ScrollbarMode::Hover),
            (ScrollbarMode::Hover, ScrollbarMode::Hover),
            (ScrollbarMode::Always, ScrollbarMode::Always),
        ] {
            Theme::set_scrollbar_mode(system, cx);
            assert_eq!(crate::shell::scrollbar::mode(cx), shown, "{system:?}");
        }
    });
}

#[gpui_kit::test]
fn the_issue_list_thumb_drags_to_the_last_row(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let scroll = cx.read(|cx| view.read(cx).list().read(cx).scroll_handle().clone());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let base = scroll.0.borrow().base_handle.clone();
        let bounds = base.bounds();
        let max = base.max_offset().y;
        assert!(max > px(0.), "the list has more rows than room");
        assert_eq!(base.offset().y, px(0.));
        // The thumb starts at the top of the track. A drag past the bottom
        // takes the list to its last row, no further: the thumb's size
        // matches the virtual list's full height.
        let from = point(bounds.right() - px(5.), bounds.top() + px(8.));
        press(window, from, cx);
        let to = point(from.x, bounds.bottom() + px(40.));
        mouse(
            window,
            MouseMoveEvent {
                position: to,
                pressed_button: Some(MouseButton::Left),
                modifiers: Default::default(),
            },
            cx,
        );
        release(window, to, cx);
        window.render_frame(cx);
        assert_eq!(base.offset().y, -max, "the drag reached the last row");

        // A click on the track near the top jumps back up.
        let at = point(bounds.right() - px(4.), bounds.top() + px(4.));
        press(window, at, cx);
        release(window, at, cx);
        window.render_frame(cx);
        assert!(base.offset().y > -max, "the click scrolled up");
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_click_on_the_sidebar_track_scrolls_it(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    run(handle, &view, "sidebar", cx);
    let scroll = cx.read(|cx| view.read(cx).sidebar().read(cx).scroll_handle().clone());
    track_click_scrolls(handle, &scroll, cx);
}

#[gpui_kit::test]
fn a_click_on_the_settings_track_scrolls_it(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    run(handle, &view, "settings", cx);
    let scroll = cx.read(|cx| {
        view.read(cx)
            .settings_view()
            .read(cx)
            .scroll_handle()
            .clone()
    });
    track_click_scrolls(handle, &scroll, cx);
}

#[gpui_kit::test]
fn a_click_on_the_filter_panel_track_scrolls_it(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    run(handle, &view, "filters", cx);
    let scroll = cx.read(|cx| {
        view.read(cx)
            .filter_panel()
            .read(cx)
            .scroll_handle()
            .clone()
    });
    track_click_scrolls(handle, &scroll, cx);
}

/// The bar takes clicks only while it shows: at rest in hover mode, a
/// click at the list's right edge reaches the row under it.
#[gpui_kit::test]
fn a_hidden_bar_lets_clicks_through(cx: &mut TestAppContext) {
    let (handle, view) = open_with(ScrollbarMode::Scrolling, size(px(1000.), px(240.)), cx);
    let scroll = cx.read(|cx| view.read(cx).list().read(cx).scroll_handle().clone());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).selected(cx), 0);
        let bounds = scroll.0.borrow().base_handle.bounds();
        let at = track_bottom(bounds, 4.);
        // No move first, so the pointer never hovers the track.
        mouse(
            window,
            MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            },
            cx,
        );
        release(window, at, cx);
        window.render_frame(cx);
        // The row took the click, not the track: it is picked, and the
        // list moved only as far as keeping it in view takes.
        assert_ne!(view.read(cx).selected(cx), 0, "the click picked a row");
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_click_on_the_description_track_scrolls_it(cx: &mut TestAppContext) {
    // Wide enough that the task view shows beside the list.
    let (handle, view) = open_with(ScrollbarMode::Always, size(px(1200.), px(760.)), cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // LLM-102 has a long description.
        window.press("j", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    let scroll = cx.read(|cx| view.read(cx).task_view().read(cx).preview_scroll.clone());
    track_click_scrolls(handle, &scroll, cx);
}
