//! Images pasted into a description, and removed from a task (LLM-976).

use llmtodo_api_types::AttachmentId;

use super::*;
use crate::model::images::{Pasted, place};

impl Workspace {
    /// Links the pasted images in the open editor, in place of the
    /// selection, and sends them to the server. The link holds the image's
    /// hash, so it is right before the server answers.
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
        let images = match pasted {
            Pasted::Images(images) => images,
            Pasted::Refused(why) => {
                self.message = why.into();
                return;
            }
        };
        // An agent may have claimed the task while the editor was open.
        if !self.editable(id, cx) {
            return;
        }
        if self.backend.is_none() {
            self.message = "No server to store the image on".into();
            return;
        }
        let held = self.store.read(cx).images(id);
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
