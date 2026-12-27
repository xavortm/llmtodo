//! Images pasted into a description, and removed from a task (LLM-976).

use llmtodo_api_types::AttachmentId;

use super::*;
use crate::model::images::{NewImage, Pasted, place};

impl Workspace {
    /// Reads the pasted images on a background thread, then links them in
    /// the editor and sends them.
    pub(super) fn paste_images(
        &mut self,
        pasted: Pasted,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.detail(cx).filter(|d| d.mode == DetailMode::Editing) else {
            return;
        };
        let id = detail.issue;
        cx.notify();
        // An agent may have claimed the task while the editor was open.
        if !self.editable(id, cx) {
            return;
        }
        if self.backend.is_none() {
            self.message = "No server to store the image on".into();
            return;
        }
        self.message = "Reading the image".into();
        let read = cx.background_spawn(async move { pasted.read() });
        cx.spawn_in(window, async move |this, cx| {
            let read = read.await;
            this.update_in(cx, |this, window, cx| {
                cx.notify();
                match read {
                    Ok(images) => this.link_images(id, images, window, cx),
                    Err(why) => this.message = why.into(),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Links images in the open editor, in place of the selection, and sends
    /// them to the server. The link holds the image's hash, so it is right
    /// before the server answers.
    fn link_images(
        &mut self,
        id: IssueId,
        images: Vec<NewImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = self
            .detail(cx)
            .is_some_and(|d| d.issue == id && d.mode == DetailMode::Editing);
        if !open {
            self.message = "The editor closed before the image was read. Paste it again".into();
            return;
        }
        if !self.editable(id, cx) {
            return;
        }
        let held = self.store.read(cx).images(id);
        let held: Vec<(&str, &str)> = held
            .iter()
            .filter_map(|a| Some((a.title.as_deref()?, a.url.as_str())))
            .collect();
        let editor = self.task.read(cx).editor.clone();
        let (links, send) = place(images, &editor.read(cx).value(), &held);
        editor.update(cx, |state, cx| state.replace(links, window, cx));
        self.message = match send.as_slice() {
            [] => "The task already has this image".into(),
            [one] => format!("Attaching {}", one.name).into(),
            many => format!("Attaching {} images", many.len()).into(),
        };
        for image in send {
            self.send(id, Write::AttachImage(image), WriteKind::AttachImage, cx);
        }
    }

    /// Takes an image off a task. Its link in the text keeps working: the
    /// server keeps the file.
    pub(super) fn remove_image(
        &mut self,
        issue: IssueId,
        id: AttachmentId,
        cx: &mut Context<Self>,
    ) {
        if !self.editable(issue, cx) {
            return;
        }
        let removed = self.store.update(cx, |store, cx| {
            cx.notify();
            store.remove_image(issue, id)
        });
        let Some(image) = removed else {
            return;
        };
        self.message = format!("Removed {}", image.title.as_deref().unwrap_or("the image")).into();
        self.send(
            issue,
            Write::RemoveImage { id: id.to_string() },
            WriteKind::RemoveImage,
            cx,
        );
        cx.notify();
    }
}
