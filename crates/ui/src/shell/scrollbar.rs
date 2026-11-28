//! The scrollbar every scrolling panel draws (LLM-653). It is GPUI Kit's
//! own `Scrollbar`, with one look and one show rule, so each panel calls
//! [`scroll_area`] or [`scrollbar`] and never builds its own.
//!
//! - It draws only when the content is taller than the panel.
//! - It fades in while the panel scrolls, or while the pointer is on its
//!   track at the right edge, and fades out about two seconds after. With
//!   "Always show scroll bars" on in macOS settings, it stays.
//! - A drag on the thumb scrolls, and a click on the track jumps there.
//! - Its colors are the theme's. Its thumb is thinner than GPUI Kit's: at
//!   most 8 px from the edge, inside the 8 px or more of padding that every
//!   panel's rows keep at the right, so it never covers text or controls.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode};
use gpui_kit::{App, Div, ElementId, IntoElement, ParentElement as _, Styled as _, div, px};

/// The width the track takes from the panel's right edge.
pub const TRACK_WIDTH: f32 = 10.;

/// The show rule: on scroll or on hover of the track, unless the system
/// asks for scrollbars that always show.
pub fn mode(cx: &App) -> ScrollbarMode {
    match cx.theme().scrollbar_mode {
        ScrollbarMode::Always => ScrollbarMode::Always,
        ScrollbarMode::Scrolling | ScrollbarMode::Hover => ScrollbarMode::Hover,
    }
}

/// A vertical scrollbar for the scroll container that tracks `handle`. It
/// lays out over its parent, so put it in a `relative` parent next to the
/// scroll container, not inside it: inside, it would count as content.
pub fn scrollbar<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    cx: &App,
) -> Scrollbar {
    Scrollbar::vertical(handle)
        .id(id)
        .mode(mode(cx))
        .styles(|styles| {
            styles
                .track(|track| track.width(px(TRACK_WIDTH)))
                .track_hover(|track| track.width(px(TRACK_WIDTH)))
                .track_active(|track| track.width(px(TRACK_WIDTH)))
                .thumb(|thumb| thumb.width(px(4.)).inset(px(3.)))
                .thumb_hover(|thumb| thumb.width(px(6.)).inset(px(2.)))
                .thumb_active(|thumb| thumb.width(px(6.)).inset(px(2.)))
        })
}

/// `body`, a scroll container that tracks `handle`, with the panel
/// scrollbar over its right edge. The wrapper is a column that may shrink,
/// so give it the size the body had (`flex_1`, `size_full`, `max_h`), and
/// give the body `flex_1().min_h_0()` or `size_full()` inside it.
pub fn scroll_area<H: ScrollbarHandle + Clone>(
    id: impl Into<ElementId>,
    handle: &H,
    body: impl IntoElement,
    cx: &App,
) -> Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .child(body)
        .child(scrollbar(id, handle, cx))
}
