//! Images pasted into a description (LLM-976).

use std::path::Path;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ClipboardEntry, ClipboardItem, Entity, ExternalPaths,
    Image, ImageFormat, TestAppContext, WindowOptions,
};
use llmtodo_api_types::Attachment;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::model::backend::{Backend, Event, Request, Write, WriteKind};
use crate::model::images::NamedImage;
use crate::shell::workspace::Workspace;

/// Opens the app with LLM-101 open. With `edit`, its editor is open too.
fn open(
    edit: bool,
    cx: &mut TestAppContext,
) -> (
    AnyWindowHandle,
    Entity<Workspace>,
    UnboundedReceiver<Request>,
) {
    cx.update(crate::init);
    let (handle, view) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| Workspace::new(window, cx))
        })
        .unwrap()
    });
    let (backend, requests) = Backend::detached();
    view.update(cx, |this, _| this.attach_backend(backend));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
        if edit {
            window.press("e", cx);
        }
        window.render_frame(cx);
    })
    .unwrap();
    (handle, view, requests)
}

/// Bytes the app takes for a PNG, different for each `tail`.
fn png(tail: &str) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n", tail.as_bytes()].concat()
}

fn screenshot(tail: &str) -> ClipboardItem {
    ClipboardItem::new_image(&Image::from_bytes(ImageFormat::Png, png(tail)))
}

/// What Finder puts on the clipboard for copied files.
fn files(paths: &[&Path]) -> ClipboardItem {
    let mut item = ClipboardItem::new_string("names from Finder".into());
    let paths = ExternalPaths(paths.iter().map(|p| p.to_path_buf()).collect());
    item.entries.insert(0, ClipboardEntry::ExternalPaths(paths));
    item
}

fn paste(handle: AnyWindowHandle, item: ClipboardItem, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(item);
        window.press("cmd-v", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn text(view: &Entity<Workspace>, cx: &App) -> String {
    view.read(cx).editor(cx).read(cx).value().to_string()
}

fn sent(requests: &mut UnboundedReceiver<Request>) -> Vec<NamedImage> {
    let mut images = Vec::new();
    while let Ok(request) = requests.try_recv() {
        if let Request::Write {
            key,
            write: Write::AttachImage(image),
            ..
        } = request
        {
            assert_eq!(key, "LLM-101");
            images.push(image);
        }
    }
    images
}

fn attachment(n: u8, title: &str, url: &str) -> Attachment {
    serde_json::from_value(serde_json::json!({
        "id": format!("01a1c453-1260-7779-be1c-619faeb9d9{n:02}"),
        "issue_id": "01a1c453-1260-7779-be1c-619faeb9d999",
        "kind": "file", "url": url, "title": title, "source": "manual",
        "metadata": {"mime": "image/png", "size": 9},
        "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-01T10:00:00Z",
    }))
    .unwrap()
}

#[gpui_kit::test]
fn a_pasted_screenshot_becomes_a_link_and_an_upload(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(true, cx);
    let before = cx.read(|cx| text(&view, cx));
    paste(handle, screenshot("one"), cx);
    let images = sent(&mut requests);
    assert_eq!(images.len(), 1);
    let first = &images[0];
    assert_eq!(first.name, "image-1.png");
    assert_eq!(*first.bytes, png("one"));
    assert!(first.url.starts_with("/v1/files/"), "{}", first.url);
    let link = format!("[image-1.png]({})", first.url);
    cx.read(|cx| {
        // A plain link at the cursor, not an embedded picture.
        assert_eq!(text(&view, cx), format!("{link}{before}"));
        assert_eq!(view.read(cx).message(), "Attaching image-1.png");
    });

    // The next one gets the next number, also before the server answers.
    paste(handle, screenshot("two"), cx);
    let images = sent(&mut requests);
    assert_eq!(images[0].name, "image-2.png");

    // One the task already holds is linked under its name, not sent again.
    let id = cx.read(|cx| view.read(cx).store().read(cx).by_key("LLM-101").unwrap().id);
    let held = attachment(1, "renamed.png", &first.url);
    view.update(cx, |this, cx| {
        this.store()
            .update(cx, |store, _| store.set_attachments(id, vec![held]));
    });
    paste(handle, screenshot("one"), cx);
    assert!(sent(&mut requests).is_empty());
    cx.read(|cx| {
        assert!(text(&view, cx).contains(&format!("[renamed.png]({})", first.url)));
        assert_eq!(view.read(cx).message(), "The task already has this image");
    });
}

#[gpui_kit::test]
fn copied_image_files_keep_their_names_and_other_files_paste_as_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let a = file("Login page.PNG", &png("a"));
    let b = file("menu.png", &png("b"));
    let notes = file("notes.txt", b"words");
    let fake = file("fake.png", b"words");
    // macOS apps such as Preview copy TIFF, which the server does not take.
    let tiff = dir.path().join("scan.tiff");
    image::RgbImage::new(2, 2).save(&tiff).unwrap();

    let (handle, view, mut requests) = open(true, cx);
    paste(handle, files(&[&a, &b]), cx);
    let images = sent(&mut requests);
    let names: Vec<&str> = images.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["Login page.PNG", "menu.png"]);

    paste(handle, files(&[&tiff]), cx);
    let images = sent(&mut requests);
    assert_eq!(images[0].name, "scan.png");
    assert!(images[0].bytes.starts_with(b"\x89PNG"));

    let before = cx.read(|cx| text(&view, cx));
    paste(handle, files(&[&fake]), cx);
    cx.read(|cx| {
        assert_eq!(text(&view, cx), before);
        let message = view.read(cx).message();
        assert!(message.contains("Could not paste fake.png"), "{message}");
    });

    paste(handle, files(&[&a, &notes]), cx);
    assert!(sent(&mut requests).is_empty());
    cx.read(|cx| assert!(text(&view, cx).contains("names from Finder")));
}

/// The link is in the text before the server answers, so a failure says
/// which link is dead.
#[gpui_kit::test]
fn a_failed_upload_names_the_image(cx: &mut TestAppContext) {
    let (handle, view, _requests) = open(true, cx);
    paste(handle, screenshot("one"), cx);
    let why = "Could not attach image-1.png to LLM-101: no space left. Delete its link and paste the image again";
    view.update(cx, |this, cx| {
        this.apply_event(
            Event::WriteFailed {
                key: "LLM-101".into(),
                kind: WriteKind::AttachImage,
                message: "no space left".into(),
                stale: false,
                summary: Some(why.into()),
            },
            cx,
        );
    });
    cx.read(|cx| assert!(view.read(cx).message().contains(why)));
}

#[gpui_kit::test]
fn attached_images_show_under_the_description_and_can_be_removed(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(false, cx);
    let id = cx.read(|cx| view.read(cx).store().read(cx).by_key("LLM-101").unwrap().id);
    let set = |all: Vec<Attachment>, cx: &mut TestAppContext| {
        view.update(cx, |this, cx| {
            this.store().update(cx, |store, cx| {
                store.set_attachments(id, all);
                cx.notify();
            });
        });
    };
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("detail-images").is_none());
    })
    .unwrap();

    let mut link = attachment(3, "Spec", "https://example.com/spec");
    link.metadata = serde_json::json!({});
    set(
        vec![
            attachment(1, "a.png", "/v1/files/aa"),
            attachment(2, "b.png", "/v1/files/bb"),
            link,
        ],
        cx,
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let strip = window.find("detail-images").bounds();
        assert!(window.find("detail-image-1").visible());
        assert!(
            window.try_find("detail-image-2").is_none(),
            "a link is no image"
        );
        // The strip stays when the editor opens.
        window.press("e", cx);
        window.render_frame(cx);
        assert_eq!(window.find("detail-images").bounds().size, strip.size);

        window.hover("detail-image-0", cx);
        window.render_frame(cx);
        window.click(("detail-image-remove", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    let removed = std::iter::from_fn(|| requests.try_recv().ok()).any(|r| {
        matches!(r, Request::Write { write: Write::RemoveImage { id }, .. } if id.ends_with("d901"))
    });
    assert!(removed);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("detail-image-1").is_none());
        assert!(window.try_find("detail-image-0").is_some());
        assert_eq!(view.read(cx).message(), "Removed a.png");
    })
    .unwrap();
}

/// A TIFF or BMP file is often not compressed. Its PNG counts, not the file.
#[gpui_kit::test]
fn a_big_bmp_file_counts_as_the_png_it_becomes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("screen.bmp");
    image::RgbImage::new(2800, 2600).save(&path).unwrap();
    let size = std::fs::metadata(&path).unwrap().len() as usize;
    assert!(size > llmtodo_core::MAX_IMAGE_BYTES);
    let (handle, _view, mut requests) = open(true, cx);
    paste(handle, files(&[&path]), cx);
    let images = sent(&mut requests);
    assert_eq!(images[0].name, "screen.png");
    assert!(images[0].bytes.len() < 1024 * 1024);
}

/// Images are read off the main thread, so the editor can close first.
#[gpui_kit::test]
fn an_image_read_after_the_editor_closed_is_not_linked(cx: &mut TestAppContext) {
    let (handle, view, mut requests) = open(true, cx);
    cx.update_window(handle, |_, window, cx| {
        cx.write_to_clipboard(screenshot("late"));
        window.press("cmd-v", cx);
        assert_eq!(view.read(cx).message(), "Reading the image");
        window.press("escape", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(sent(&mut requests).is_empty());
    cx.read(|cx| {
        let message = view.read(cx).message();
        assert!(message.contains("Paste it again"), "{message}");
    });
}
