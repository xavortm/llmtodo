//! Images in descriptions (LLM-976). A pasted image becomes a link in the
//! text, such as `[image-1.png](/v1/files/<hash>)`, and an attachment of the
//! issue. The attached images show in a strip under the description.

use std::path::PathBuf;

use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardEntry, ClipboardItem, InteractiveElement as _, IntoElement as _,
    ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, div, img, prelude::FluentBuilder as _, rems, retain_all,
};
use llmtodo_api_types::Attachment;

use crate::model::data::IssueId;
use crate::model::images::{NewImage, Pasted, is_image_file, load, read_file};
use crate::shell::tooltip::{Card, with_card};
use crate::shell::view_events::{ViewEvent, ViewEvents};

/// The images on the clipboard, or `None` when the paste is text: words, or
/// copied files that are not all images.
pub fn from_clipboard(item: &ClipboardItem) -> Option<Pasted> {
    let mut paths: Vec<&PathBuf> = Vec::new();
    let mut image = None;
    let mut text = false;
    for entry in item.entries() {
        match entry {
            ClipboardEntry::ExternalPaths(p) => paths.extend(p.paths()),
            ClipboardEntry::Image(i) => image = image.or(Some(i)),
            ClipboardEntry::String(s) => text |= !s.text().is_empty(),
        }
    }
    let read: Result<Vec<NewImage>, String> = if !paths.is_empty() {
        if !paths.iter().all(|p| is_image_file(p)) {
            return None;
        }
        paths.into_iter().map(|p| read_file(p)).collect()
    } else if text {
        return None;
    } else {
        load(None, image?.bytes().to_vec()).map(|i| vec![i])
    };
    Some(read.map_or_else(Pasted::Refused, Pasted::Images))
}

/// The width of one image in the strip, and the height of its picture.
const TILE_WIDTH_REM: f32 = 7.;
const TILE_HEIGHT_REM: f32 = 4.5;

/// The strip of attached images under the description, or `None` when the
/// issue has none. A click opens an image in the browser, as its link in
/// the text does. `locked` hides the Remove buttons.
pub fn strip(
    issue: IssueId,
    images: &[Attachment],
    server: Option<&str>,
    locked: bool,
    events: &ViewEvents,
    cx: &App,
) -> Option<AnyElement> {
    if images.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let tiles = images.iter().enumerate().map(|(ix, a)| {
        let name: SharedString = a.title.clone().unwrap_or_else(|| "Image".into()).into();
        let url = server.map(|s| format!("{}{}", s.trim_end_matches('/'), a.url));
        let group = SharedString::from(format!("detail-image-{ix}"));
        let muted = theme.muted_foreground;
        let missing = move || {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::ImageOff).small().text_color(muted))
                .into_any_element()
        };
        let picture = div()
            .id(("detail-image-open", ix))
            .test_support()
            .w_full()
            .h(rems(TILE_HEIGHT_REM))
            .overflow_hidden()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .map(|this| match url {
                Some(url) => this
                    .cursor_pointer()
                    .child(
                        img(SharedString::from(url.clone()))
                            .size_full()
                            // GPUI does not clip a child to its
                            // parent's rounded corners.
                            .rounded(theme.radius)
                            .object_fit(ObjectFit::Cover)
                            .with_fallback(missing),
                    )
                    .on_click(move |_, _, cx| cx.open_url(&url)),
                None => this.child(missing()),
            });
        let remove = (!locked).then(|| {
            let (events, id) = (events.clone(), a.id);
            div()
                .absolute()
                .top_1()
                .right_1()
                .invisible()
                .group_hover(group.clone(), |s| s.visible())
                .child(with_card(
                    ("detail-image-remove-tip", ix),
                    Button::new(("detail-image-remove", ix))
                        .xsmall()
                        .secondary()
                        .icon(IconName::X)
                        .on_click(move |_, window, cx| {
                            events.emit(ViewEvent::RemoveImage { issue, id }, window, cx);
                        }),
                    Card::text("Remove the image from this task"),
                ))
        });
        v_flex()
            .id(group.clone())
            .test_support()
            .group(group)
            .relative()
            .flex_none()
            .w(rems(TILE_WIDTH_REM))
            .gap_1()
            .child(picture)
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_xs()
                    .text_color(muted)
                    .child(name),
            )
            .children(remove)
    });
    Some(
        h_flex()
            // The pictures leave memory when another task opens.
            .image_cache(retain_all(SharedString::from(format!("images-{issue}"))))
            .id("detail-images")
            .test_support()
            .flex_none()
            .w_full()
            .items_start()
            .gap_2()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .children(tiles)
            .into_any_element(),
    )
}
