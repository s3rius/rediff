//! The verdict tags: the answer a review or a pull request carries, as
//! the app wears it on every surface — outlined and small, success for
//! the approval, danger for the request for changes. One rule, written
//! once: the picker's rows, the review page's header, and the reviews
//! list read alike.

use gpui_kit::{
    App, IntoElement,
    component::{ActiveTheme as _, Sizable as _, tag::Tag},
    div,
    prelude::*,
};
use rediff_core::github::{PullRequestVerdict, ReviewDecision, ReviewState};

/// The review's state as the tag reads it: the verdict the approval or
/// the request for changes carries — a comment standing as one, a
/// dismissal as another, and a pending review as quiet text: nothing
/// has landed to tag.
pub fn review_state_tag(state: ReviewState, cx: &App) -> gpui_kit::AnyElement {
    match state {
        ReviewState::Approved => Tag::success()
            .outline()
            .small()
            .child("Approved")
            .into_any_element(),
        ReviewState::ChangesRequested => Tag::danger()
            .outline()
            .small()
            .child("Changes requested")
            .into_any_element(),
        ReviewState::Commented => Tag::info()
            .outline()
            .small()
            .child("Commented")
            .into_any_element(),
        ReviewState::Dismissed => Tag::warning()
            .outline()
            .small()
            .child("Dismissed")
            .into_any_element(),
        ReviewState::Pending => div()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child("Pending")
            .into_any_element(),
    }
}

/// The pull-request row's verdict tag: GitHub's own decision, the
/// list's answer to "was it approved?" — a request carrying no verdict
/// stands no tag at all.
pub fn review_decision_tag(decision: ReviewDecision) -> Tag {
    match decision {
        ReviewDecision::Approved => verdict_tag(true),
        ReviewDecision::ChangesRequested => verdict_tag(false),
    }
}

/// The pull request's verdict as the review page's header reads it:
/// the approval or the request for changes the reviews stand — the
/// blocking one winning, GitHub's merge box doing the same.
pub fn pull_request_verdict_tag(verdict: PullRequestVerdict) -> Tag {
    match verdict {
        PullRequestVerdict::Approved => verdict_tag(true),
        PullRequestVerdict::ChangesRequested => verdict_tag(false),
    }
}

/// The verdict's tag in the app's one spelling: the approval stands
/// success-green, the request for changes stands danger-red — outlined,
/// small, a mark beside the row or badge it stands for, not a wall.
fn verdict_tag(approved: bool) -> Tag {
    let (tag, label) = if approved {
        (Tag::success(), "Approved")
    } else {
        (Tag::danger(), "Changes requested")
    };
    tag.outline().small().child(label)
}
