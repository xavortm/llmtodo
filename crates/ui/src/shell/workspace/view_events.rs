//! Runs what the views ask for. See `shell/view_events.rs`.

use super::*;
use crate::shell::view_events::{IssueAction, ViewEvent};

impl Workspace {
    pub(crate) fn on_view_event(
        &mut self,
        event: ViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ViewEvent::ShowMessage(message) => self.show_message(message, cx),
            ViewEvent::OpenKey(key) => self.open_key(&key, cx),
            ViewEvent::OnIssue(id, action) => self.with_issue(id, cx, |this, id, cx| {
                this.run_issue_action(id, action, window, cx);
            }),
            ViewEvent::MoveDown => self.move_down(&MoveDown, window, cx),
            ViewEvent::MoveUp => self.move_up(&MoveUp, window, cx),
            ViewEvent::ClickRow { id, click } => self.click_row(id, click, window, cx),
            ViewEvent::ClickHeader {
                row,
                title,
                collapsed,
            } => self.click_header(row, &title, collapsed, window, cx),
            ViewEvent::SortBy(key) => self.sort_by(key, cx),
            ViewEvent::GroupBy(group) => self.group_by(group, cx),
            ViewEvent::SetFilter(text) => self.set_filter_text(&text, window, cx),
            ViewEvent::ToggleFilterPanel => {
                let open = self.filter_panel.read(cx).is_open();
                self.set_filter_panel(!open, window, cx);
            }
            ViewEvent::CloseFilterPanel => self.set_filter_panel(false, window, cx),
            ViewEvent::NewIssue => self.new_issue(&NewIssue, window, cx),
            ViewEvent::CloseAllGroups => self.close_all_groups(&CloseAllGroups, window, cx),
            ViewEvent::OpenAllGroups => self.open_all_groups(&OpenAllGroups, window, cx),
            ViewEvent::PickScope(scope) => {
                self.set_scope(scope, cx);
                self.focus_list_from_sidebar(window, cx);
            }
            ViewEvent::ToggleSidebarGroup(team) => self.toggle_sidebar_group(Some(team), cx),
            ViewEvent::SwitchTracker(ix) => {
                self.switch_tracker(ix, cx);
            }
            ViewEvent::SetProjectColor { slug, color } => {
                self.message = self.set_project_color(&slug, color, cx).into();
                cx.notify();
            }
            ViewEvent::MoveProject { slug, onto } => {
                self.message = self.move_project(&slug, &onto, cx).into();
                cx.notify();
            }
            ViewEvent::EditDescription => self.edit_description(&EditDescription, window, cx),
            ViewEvent::ShowPreview => self.show_preview(window, cx),
            ViewEvent::SetTab(ix) => self.set_tab(ix, cx),
            ViewEvent::PanelResized => self.persist_soon(cx),
            ViewEvent::RunCommand(command) => self.run_command(&command, window, cx),
            ViewEvent::OpenPaletteWith(text) => self.open_palette_with(&text, window, cx),
            ViewEvent::ChangeDependency { id, verb, other } => {
                self.change_dependency(id, &verb, &other, cx);
            }
            ViewEvent::PasteImages(pasted) => self.paste_images(pasted, window, cx),
            ViewEvent::RemoveImage { issue, id } => self.remove_image(issue, id, cx),
            ViewEvent::AnswerQuestion {
                issue,
                number,
                answer,
            } => self.answer_question(issue, number, answer, window, cx),
            ViewEvent::UndoAnswer => self.undo_answer(cx),
            ViewEvent::AnswerReview { issue, verdict } => {
                let batch = verdict == llmtodo_api_types::ReviewVerdict::Approved
                    && self.approve_marked(issue, cx);
                if !batch {
                    self.answer_review(issue, verdict, window, cx);
                }
            }
            ViewEvent::TryIt { issue } => self.try_it(issue, cx),
            ViewEvent::EditDocument => self.edit_document(window, cx),
            ViewEvent::LeaveDocEditor => self.leave_doc_editor(window, cx),
            ViewEvent::SetHideClosed(on) => self.set_hide_closed(on, cx),
            ViewEvent::SetHideClosedDays(days) => self.set_hide_closed_days(days, cx),
            ViewEvent::SetVimEditor(on) => self.set_vim_editor(on, cx),
            ViewEvent::SetAppearance(choice) => self.set_appearance(choice, window, cx),
            ViewEvent::SetColorTheme(name) => self.set_color_theme(name, window, cx),
            ViewEvent::SetOpenLastView(on) => self.set_open_last_view(on, cx),
            ViewEvent::SetMascot(on) => self.set_mascot(on, cx),
            ViewEvent::SetUpAgents => self.set_up_agents(cx),
            ViewEvent::SetAnimations(on) => self.set_animations(on, window, cx),
            ViewEvent::SetStrikeDone(on) => self.set_strike_done(on, cx),
            ViewEvent::SetSimplifyUi(on) => self.set_simplify_ui(on, window, cx),
            ViewEvent::SetZoom(level) => self.set_zoom(level, cx),
            ViewEvent::SetBackground { slot, key, value } => {
                self.set_background(slot, key, value, cx)
            }
            ViewEvent::ChooseBackground(slot) => self.choose_background(slot, cx),
            ViewEvent::PreviewBackground(path) => self.open_background_preview(path, cx),
            ViewEvent::EditBackgroundsLive => self.open_background_panel(window, cx),
            ViewEvent::Step(event) => {
                self.stepping(|this| this.on_view_event(*event, window, cx));
            }
        }
    }

    fn run_issue_action(
        &mut self,
        id: IssueId,
        action: IssueAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.run_on_marks(id, &action, window, cx) {
            return;
        }
        match action {
            IssueAction::CopyKey => {
                if self.copy_key(id, cx) {
                    self.flash("Copied", window, cx);
                }
            }
            IssueAction::SetStatus(status) => self.set_status(id, status, cx),
            IssueAction::SetPriority(priority) => self.set_priority(id, priority, cx),
            IssueAction::ToggleLabel(label) => self.toggle_label(id, label, cx),
            IssueAction::SetWaitingOn(waiting) => self.set_waiting_on(id, waiting, cx),
            IssueAction::SetParent(parent) => self.set_parent(id, parent, cx),
            IssueAction::EditDescription => {
                if let Some(row) = self.list.read(cx).row_of(id) {
                    self.list_do(cx, |list, cx| list.select(row, cx));
                }
                self.edit_description(&EditDescription, window, cx);
            }
            IssueAction::Restore => self.restore_trashed(id, cx),
            IssueAction::Delete => self.delete_issue(id, cx),
        }
    }

    /// LLM-153: a status, label or delete from the row menu or a drop
    /// applies to every marked task when `id` is one of them. LLM-190: so
    /// does Copy ID, from the menu or a click on a task's ID. Returns
    /// whether it ran that way.
    fn run_on_marks(
        &mut self,
        id: IssueId,
        action: &IssueAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let marked = self.marked(cx);
        if marked.len() < 2 || !marked.contains(&id) {
            return false;
        }
        if let IssueAction::SetParent(parent) = action {
            for each in &marked {
                self.set_parent(*each, parent.clone(), cx);
            }
            if let Some(p) = parent {
                self.message = format!("{} tasks are now under {p}", marked.len()).into();
            } else {
                self.message = format!("{} tasks have no parent now", marked.len()).into();
            }
            cx.notify();
            return true;
        }
        if matches!(action, IssueAction::CopyKey) {
            if let Some(count) = self.copy_keys(&marked, cx) {
                self.flash(format!("Copied {count} IDs"), window, cx);
            }
            // A click on a row's ID reaches the row next, and the row's
            // plain click would end the multi-selection.
            cx.stop_propagation();
            return true;
        }
        let (verb, arg) = match action {
            IssueAction::SetStatus(status) => ("status", status.name.to_string()),
            IssueAction::SetPriority(priority) => ("priority", priority.as_str().to_string()),
            IssueAction::ToggleLabel(label) => ("label", label.name.to_string()),
            IssueAction::Delete => ("delete", String::new()),
            _ => return false,
        };
        let Some(message) = self.run_bulk(verb, &arg, cx) else {
            return false;
        };
        self.message = message.into();
        cx.notify();
        true
    }
}
