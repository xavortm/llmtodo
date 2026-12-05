//! The review panel at the top of the task view.
//!
//! A ticket in a review status shows its `+++ Review` section: the steps as a
//! numbered list and the checks as a list. Under them sit the reviewer
//! agent's notes from this round, when it passed the ticket on (LLM-593),
//! then a feedback field and the Approve and Request changes buttons.
//! Earlier rounds show below, oldest first.
//! A ticket that left its review status shows only its rounds, so an answer
//! changes the panel at once.
//!
//! The panel sends nothing itself. A button emits `AnswerReview`, and the
//! workspace sends it with the feedback field's text.
//!
//! A ticket with a recorded preview build shows Try it above the steps
//! (LLM-591). It emits `TryIt`, and the workspace starts the preview.

use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, input::Textarea, v_flex,
};
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
};
use llmtodo_api_types::{ReviewAnswer, ReviewVerdict};

use crate::model::data::{Issue, WaitingOn, reviewer_name};
use crate::model::store::IssueStore;
use crate::model::try_it::{Previews, RunState};
use crate::shell::tooltip::{Card, with_card};
use crate::shell::view_events::{ViewEvent, ViewEvents};
use crate::shell::widgets::{filled_button, inbox_button};

/// What the panel needs besides the issue.
pub struct PanelState<'a> {
    pub answers: &'a [ReviewAnswer],
    pub feedback: Option<Entity<gpui_kit::component::input::TextareaState>>,
    /// The verdict on its way to the server, for this issue.
    pub sending: Option<ReviewVerdict>,
    pub error: Option<SharedString>,
    /// The owner dragged the panel to a height, so it fills its wrapper
    /// instead of following its content.
    pub fill: bool,
    /// The panel's scroll position, for its scrollbar (LLM-653).
    pub scroll: gpui_kit::ScrollHandle,
    /// The Try it button, or None when the ticket has no preview build.
    pub try_it: Option<TryIt>,
}

/// The Try it button's state (LLM-591).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TryIt {
    /// The build can run. The state is where its preview is, if one ran.
    Ready(Option<RunState>),
    /// The build cannot run, with a short reason.
    Off(&'static str),
}

/// Try it for `issue`, from its recorded build and the running previews.
pub fn try_it_state(issue: &Issue, store: &IssueStore, previews: &Previews) -> Option<TryIt> {
    let build = store.preview_build(issue.id)?;
    let host = crate::model::backend::local_host();
    Some(
        match crate::model::try_it::check(&issue.key, build, host.as_deref()) {
            Ok(_) => TryIt::Ready(previews.state(&issue.key)),
            Err(reason) => TryIt::Off(reason),
        },
    )
}

/// The tallest the panel gets, in rem. Past it, the panel scrolls.
const PANEL_MAX_REM: f32 = 22.;

pub fn verdict_text(v: ReviewVerdict) -> &'static str {
    match v {
        ReviewVerdict::Approved => "Approved",
        ReviewVerdict::ChangesRequested => "Changes requested",
        ReviewVerdict::Passed => "Passed",
    }
}

/// The panel, or None when the ticket is not in a review status and has no
/// rounds.
pub fn panel(
    issue: &Issue,
    state: PanelState<'_>,
    events: ViewEvents,
    cx: &App,
) -> Option<AnyElement> {
    let in_review = issue.status.review;
    // The pass of this round shows above the buttons, not again below.
    let earlier = match state.answers.split_last() {
        Some((last, rest)) if in_review && last.verdict == ReviewVerdict::Passed => rest,
        _ => state.answers,
    };
    if !in_review && state.answers.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let mono = theme.mono_font_family.clone();
    let heading = |text: &'static str| {
        div()
            .text_xs()
            .text_color(muted)
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .child(text)
    };
    let mut body: Vec<AnyElement> = Vec::new();
    // An approval with an open PR waits on an agent to merge it.
    // The answers load with the task, so they can be newer than the
    // ticket's own last review.
    let approved_waiting = issue.approved_waiting()
        || (in_review
            && issue.waiting_on == Some(WaitingOn::Agent)
            && state
                .answers
                .last()
                .is_some_and(|a| a.verdict == ReviewVerdict::Approved));
    if in_review && let Some(try_it) = &state.try_it {
        body.push(try_it_row(issue, try_it, events.clone(), cx));
    }
    if in_review {
        match llmtodo_core::review(&issue.description) {
            Some(r) if !r.steps.is_empty() || !r.checks.is_empty() => {
                body.push(heading("Steps to reproduce").into_any_element());
                for (ix, step) in r.steps.iter().enumerate() {
                    body.push(
                        h_flex()
                            .id(("review-step", ix))
                            .test_support()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .w_5()
                                    .font_family(mono.clone())
                                    .text_color(muted)
                                    .child(format!("{}.", ix + 1)),
                            )
                            .child(div().flex_1().min_w_0().child(step.clone()))
                            .into_any_element(),
                    );
                }
                body.push(heading("What to check").into_any_element());
                for (ix, check) in r.checks.iter().enumerate() {
                    body.push(
                        h_flex()
                            .id(("review-check", ix))
                            .test_support()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .w_5()
                                    .pt_0p5()
                                    .child(Icon::new(IconName::Check).xsmall().text_color(muted)),
                            )
                            .child(div().flex_1().min_w_0().child(check.clone()))
                            .into_any_element(),
                    );
                }
            }
            _ => body.push(
                div()
                    .id("review-no-section")
                    .test_support()
                    .text_color(muted)
                    .child("This ticket has no review steps. You can still answer.")
                    .into_any_element(),
            ),
        }
        // A pass moves the ticket into the owner's status, so a pass as the
        // newest answer belongs to this round.
        let passed = state
            .answers
            .last()
            .filter(|a| a.verdict == ReviewVerdict::Passed && !approved_waiting);
        if let Some(pass) = passed {
            body.push(agent_notes(pass, cx));
        }
        if approved_waiting {
            body.push(
                div()
                    .id("review-waiting-merge")
                    .test_support()
                    // 8 px under the checks, as the feedback field.
                    .pt_0p5()
                    .text_color(muted)
                    .child(crate::model::data::APPROVED_WAITING_TIP)
                    .into_any_element(),
            );
        } else {
            // An error or earlier rounds below keep the same 8 px step.
            let followed = state.error.is_some() || !earlier.is_empty();
            body.push(controls(issue, &state, events, followed, cx));
        }
    }
    if let Some(error) = &state.error {
        body.push(
            div()
                .id("review-error")
                .test_support()
                .text_color(theme.danger)
                .child(error.clone())
                .into_any_element(),
        );
    }
    let rounds = rounds(earlier, cx);
    let title = if in_review { "Review" } else { "Review rounds" };
    let round_now = state.answers.len() + 1;
    let panel = v_flex()
        .id("review-panel")
        .test_support()
        .size_full()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&state.scroll)
        .px_3()
        .py_2()
        .gap_1p5()
        .text_sm()
        .child(
            h_flex()
                .gap_2()
                .child(
                    Icon::new(IconName::ClipboardCheck)
                        .xsmall()
                        .text_color(muted),
                )
                .child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child(title))
                .when(in_review && !approved_waiting, |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("Round {round_now}")),
                    )
                }),
        )
        .children(body)
        .children(rounds);
    // The scrollbar sits beside the scroll container, in a wrapper that
    // takes the panel's size and its bottom border.
    Some(
        crate::shell::scrollbar::scroll_area("review-panel-scrollbar", &state.scroll, panel, cx)
            .flex_none()
            .w_full()
            .map(|this| {
                if state.fill {
                    this.size_full()
                } else {
                    this.max_h(gpui_kit::rems(PANEL_MAX_REM))
                }
            })
            .border_b_1()
            .border_color(theme.border)
            .into_any_element(),
    )
}

/// The feedback field and the two buttons.
fn controls(
    issue: &Issue,
    state: &PanelState<'_>,
    events: ViewEvents,
    followed: bool,
    cx: &App,
) -> AnyElement {
    let id = issue.id;
    let sending = state.sending;
    let button = |verdict: ReviewVerdict, label: &'static str, tip: &'static str| {
        let events = events.clone();
        let busy = sending == Some(verdict);
        let element = match verdict {
            ReviewVerdict::Approved => "review-approve",
            ReviewVerdict::ChangesRequested => "review-request-changes",
            ReviewVerdict::Passed => "review-pass",
        };
        with_card(
            SharedString::from(format!("{element}-tip")),
            match verdict {
                ReviewVerdict::Approved => filled_button(element, sending.is_some(), cx),
                ReviewVerdict::ChangesRequested | ReviewVerdict::Passed => {
                    inbox_button(element, false, cx).disabled(sending.is_some())
                }
            }
            .label(if busy { "Sending…" } else { label })
            .on_click(move |_, window, cx| {
                events.emit(ViewEvent::AnswerReview { issue: id, verdict }, window, cx);
            }),
            Card::text(tip),
        )
    };
    // LLM-659: one even step of 8 px above the field, between the field and
    // the buttons, and under the buttons. The panel's gap gives 6 px above,
    // and the top padding the rest. Under the buttons the panel's padding
    // gives 8 px, or the gap and the bottom padding when more follows.
    v_flex()
        .gap_2()
        .pt_0p5()
        .when(followed, |this| this.pb_0p5())
        .children(state.feedback.as_ref().map(|input| {
            div()
                .id("review-feedback")
                .test_support()
                .w_full()
                .child(Textarea::new(input).small())
        }))
        .child(
            h_flex()
                .gap_2()
                .child(button(
                    ReviewVerdict::Approved,
                    "Approve",
                    "Close the ticket. With an open PR, an agent merges it first",
                ))
                .child(button(
                    ReviewVerdict::ChangesRequested,
                    "Request changes",
                    "Send the feedback to an agent. The ticket goes back to In Progress",
                )),
        )
        .into_any_element()
}

/// The Try it button, with the reason it is off or the last run's error.
fn try_it_row(issue: &Issue, try_it: &TryIt, events: ViewEvents, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let id = issue.id;
    let (label, tip, disabled, note) = match try_it {
        TryIt::Ready(Some(RunState::Starting)) => (
            "Starting…",
            "The preview opens once its demo data is ready",
            true,
            None,
        ),
        TryIt::Ready(Some(RunState::Running)) => (
            "Show preview",
            "Bring the open preview to the front",
            false,
            None,
        ),
        TryIt::Ready(Some(RunState::Failed(error))) => (
            "Try it",
            "Open this ticket's build on demo data",
            false,
            Some((SharedString::from(error.clone()), theme.danger)),
        ),
        TryIt::Ready(None) => (
            "Try it",
            "Open this ticket's build on demo data",
            false,
            None,
        ),
        TryIt::Off(reason) => (
            "Try it",
            "Open this ticket's build on demo data",
            true,
            Some((SharedString::from(*reason), theme.muted_foreground)),
        ),
    };
    let button = inbox_button("review-try-it", false, cx)
        .icon(Icon::new(IconName::Play).xsmall())
        .label(label)
        .disabled(disabled)
        .on_click(move |_, window, cx| {
            events.emit(ViewEvent::TryIt { issue: id }, window, cx);
        });
    h_flex()
        .id("review-try-it-row")
        .test_support()
        .gap_2()
        .pb_0p5()
        .child(with_card("review-try-it-tip", button, Card::text(tip)))
        .children(note.map(|(text, color)| {
            div()
                .id("review-try-it-note")
                .test_support()
                .min_w_0()
                .text_xs()
                .text_color(color)
                .child(text)
        }))
        .into_any_element()
}

/// Who answered: `you` for the owner, `agy` for a reviewer agent.
fn author_name(a: &ReviewAnswer) -> String {
    match &a.author {
        None => "someone".to_string(),
        Some(actor) if actor.is_owner => "you".to_string(),
        Some(actor) if actor.kind == llmtodo_api_types::ActorKind::Agent => reviewer_name(actor),
        Some(actor) => actor.name.clone(),
    }
}

/// The reviewer agent's notes from this round, marked with its name. Each
/// note is one numbered line, as the agent wrote it.
fn agent_notes(pass: &ReviewAnswer, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let who = author_name(pass);
    let notes = llmtodo_core::review_notes(&pass.feedback);
    let heading = if notes.is_empty() {
        format!("{who} passed it with no notes")
    } else {
        format!("{who}'s notes")
    };
    v_flex()
        .id("review-agent-notes")
        .test_support()
        .w_full()
        .gap_1()
        .pt_0p5()
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .child(Icon::new(IconName::Bot).xsmall().text_color(muted))
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(muted)
                        .child(heading),
                )
                .child(
                    div()
                        .text_color(muted)
                        .child(format!("round {}", pass.round)),
                ),
        )
        .children(notes.into_iter().enumerate().map(|(ix, note)| {
            h_flex()
                .id(("review-agent-note", ix))
                .test_support()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .w_5()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(muted)
                        .child(format!("{}.", ix + 1)),
                )
                .child(div().flex_1().min_w_0().child(note))
        }))
        .into_any_element()
}

/// The earlier rounds, oldest first, so they read in order.
fn rounds(answers: &[ReviewAnswer], cx: &App) -> Vec<AnyElement> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    answers
        .iter()
        .map(|a| {
            let who = author_name(a);
            let when = a
                .created_at
                .to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string();
            v_flex()
                .id(("review-round", a.round as usize))
                .test_support()
                .w_full()
                .gap_0p5()
                .pt_1()
                .border_t_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(format!("Round {}: {}", a.round, verdict_text(a.verdict))),
                        )
                        .child(div().text_color(muted).child(format!("by {who}, {when}"))),
                )
                .when(!a.feedback.is_empty(), |d| {
                    d.child(div().text_xs().child(a.feedback.clone()))
                })
                .into_any_element()
        })
        .collect()
}
