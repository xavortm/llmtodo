//! Checkbox entries for menus where the owner may pick several options
//! (LLM-656): the list's column menu, the task view's eye menu and the
//! label menus. A pick-one menu, such as priority or status, keeps GPUI
//! Kit's check mark.
//!
//! A click on an entry toggles it and leaves the menu open, so the owner
//! can change several at once. GPUI Kit's menu closes after every click,
//! so the row handles the click itself and stops it there. The box reads
//! its state each time the menu draws, so it follows the click at once.
//! Enter on a selected entry goes through the menu and still closes it.

use std::rc::Rc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, menu::PopupMenuItem};
use gpui_kit::{
    App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
    rems,
};

/// The inner padding of a GPUI Kit menu item. The row reaches over it, so
/// a click anywhere on the entry toggles it.
const ITEM_PADDING: f32 = 0.5;

/// A menu entry with a checkbox. `checked` reads the current state and
/// `toggle` flips it. A disabled entry shows its box dimmed and ignores
/// clicks.
pub fn check_item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: impl Fn(&App) -> bool + 'static,
    disabled: bool,
    toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> PopupMenuItem {
    let id = id.into();
    let label = label.into();
    let toggle = Rc::new(toggle);
    let on_key = toggle.clone();
    PopupMenuItem::element(move |_, cx| {
        let on = checked(cx);
        let toggle = toggle.clone();
        h_flex()
            .id(id.clone())
            .test_support()
            .aria_toggled(if on {
                gpui_kit::Toggled::True
            } else {
                gpui_kit::Toggled::False
            })
            .flex_1()
            .self_stretch()
            .mx(rems(-ITEM_PADDING))
            .px(rems(ITEM_PADDING))
            .gap_2()
            .items_center()
            .child(check_box(on, disabled, cx))
            .child(div().flex_1().child(label.clone()))
            .when(!disabled, |row| {
                row.on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    toggle(window, cx);
                    window.refresh();
                })
            })
    })
    .disabled(disabled)
    .on_click(move |_, window, cx| on_key(window, cx))
}

/// The box: a bordered square, filled with a check mark when on. It draws
/// as GPUI Kit's small `Checkbox` does.
fn check_box(on: bool, disabled: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (fill, border) = if on {
        (theme.primary, theme.primary)
    } else {
        (gpui_kit::transparent_black(), theme.input)
    };
    let dim = |c: gpui_kit::Hsla| if disabled { c.opacity(0.5) } else { c };
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(rems(0.875))
        .rounded(theme.radius.min(px(4.)))
        .border_1()
        .border_color(dim(border))
        .bg(dim(fill))
        .when(on, |b| {
            b.child(
                Icon::new(IconName::Check)
                    .xsmall()
                    .text_color(theme.primary_foreground),
            )
        })
}
