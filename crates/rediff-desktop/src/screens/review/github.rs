//! The GitHub side of the review screen: publishing the review's
//! comments — and the review's verdict — to the pull request being
//! reviewed, the request's own merge and close, and the reviewer's own
//! avatar — asked of the API when the stored sign-in carries no image
//! yet. One publish rides from here: the review itself — approve,
//! request changes, or comment without a verdict — which carries every
//! comment in the store as inline review comments under it. Beside it
//! stand the request's two ends — the merge into the base branch and
//! the close without merging — each riding one at a time under the
//! pull-request section's buttons. A publish in flight stands
//! the buttons down until its answer lands; the comments it carried
//! leave the store by their very identity once it does — GitHub carries
//! them now, and the refetch that follows stands them up as threads — so
//! a comment written mid-flight is never swept along, and the store
//! keeps only what is new after the publish.

use std::rc::Rc;

use gpui_kit::{Context, WeakEntity};
use rediff_core::github::{ReviewComment, ReviewCommentSide, ReviewEvent};

use crate::{activity::Activity, app::Toast, comments::DiffComment, dispatch, worker};

use super::ReviewScreen;

/// The pull request's final disposition the pull-request section's
/// buttons post — the request's two ends: merged into the branch it
/// merges into, or closed without merging. One rides at a time: the
/// pressed button stands the spinner while its sibling stands down
/// until the answer lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrAction {
    /// Merge the pull request into its base branch.
    Merge,
    /// Close the pull request without merging it.
    Close,
}

impl ReviewScreen {
    /// The pull request number this review reviews, `None` for a target
    /// that is no pull request — the branch and working-tree reviews
    /// have nothing to publish to.
    pub(super) const fn pr_number(&self) -> Option<u64> {
        match &self.target {
            crate::worker::ReviewTarget::PullRequest { number, .. } => Some(*number),
            _ => None,
        }
    }

    /// The review's comments as drafts — every comment the store
    /// carries: GitHub carries none of them until a publish lands, and
    /// the publish removes exactly the comments it carried.
    pub(super) fn draft_comments(&self) -> &[DiffComment] {
        self.feedback.comments()
    }

    /// The drafts' identities — the same ids the cards, the sidebar
    /// rows, and the outdated set share. A publish removes exactly
    /// these from the store once its answer lands — GitHub carries
    /// them now — never a comment written while it was in flight.
    pub(super) fn draft_comment_ids(&self) -> Vec<String> {
        self.draft_comments()
            .iter()
            .map(|comment| {
                crate::comments::comment_id(&comment.path, comment.side, comment.start, comment.end)
            })
            .collect()
    }

    /// The drafts as the API's inline review comments: each anchored at
    /// the range's last line on its side — GitHub's own anchor for a
    /// comment that covers several lines.
    pub(super) fn review_comments(&self) -> Vec<ReviewComment> {
        self.draft_comments()
            .iter()
            .map(|comment| ReviewComment {
                path: comment.path.clone(),
                side: match comment.side {
                    gpui_kit::component::diff::DiffSide::Original => ReviewCommentSide::Original,
                    gpui_kit::component::diff::DiffSide::Modified => ReviewCommentSide::Modified,
                },
                // The anchor: the range's last line — the line the
                // comment's card rides, in GitHub's own unit.
                line: comment.end.try_into().unwrap_or(u32::MAX),
                body: comment.text.clone(),
            })
            .collect()
    }

    /// The reviewer's avatar, when the stored sign-in names the account
    /// but carries no avatar image — a sign-in stored before the field
    /// existed. The worker asks the API for the account's face and
    /// stands the answer back in the store; the reviewer carries it
    /// from then on, and every comment the screen writes is stamped
    /// with it. Best-effort: a failure leaves the author's initial
    /// standing in the avatar's place.
    pub fn maybe_fetch_reviewer_avatar(&self, cx: &Context<Self>) {
        // Nothing to ask for: the avatar stands, or no account does.
        if self.reviewer.avatar_url.is_some() || self.reviewer.login.is_none() {
            return;
        }
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchUserAvatar { reply: tx }) {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    if let Some(worker::Outcome::UserAvatar(Ok(user))) = outcome {
                        screen.reviewer.avatar_url = user.avatar_url;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The review section's buttons: submit the review for the pull
    /// request — the event (approve, request changes, or comment), the
    /// section's box's comment, and every comment in the store riding
    /// as an inline review comment. The review body is optional: an
    /// approval without one stands as GitHub accepts it. Crate-visible:
    /// the root's status-bar test publishes through it.
    pub(crate) fn submit_review(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        // One publish at a time: a second click while the first runs
        // would queue a duplicate review.
        if self.publishing {
            return;
        }
        let body = self
            .review_body
            .as_ref()
            .map(|body| body.read(cx).value(cx).trim().to_owned())
            .filter(|body| !body.is_empty());
        let comments = self.review_comments();
        let ids = self.draft_comment_ids();
        self.begin_publish(cx);
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::SubmitPullRequestReview {
                repo,
                number,
                event,
                body,
                comments,
                reply: tx,
            },
            rx,
            dispatch::Crossing {
                bar: Some((Activity::Publish, "Publishing to GitHub…".to_owned())),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.end_publish(cx);
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(move |screen: &mut Self, outcome, cx| {
                    screen.end_publish(cx);
                    match outcome {
                        Some(worker::Outcome::Published(Ok(()))) => {
                            // The landed comments leave the store: GitHub
                            // carries them now, and the refetch that follows
                            // stands them up as threads with ~zero gap —
                            // only the identities the publish confirmed
                            // land go (a failure keeps every draft for the
                            // retry).
                            screen.remove_published(&ids, cx);
                            // The refetch rides at once: the threads and
                            // the reviews both re-read, and a failure right
                            // behind the publish carries the publish's own
                            // word.
                            screen.feedback.note_published();
                            screen.refetch_after_publish(cx);
                            // The review landed: the box resets — the
                            // submission stands, not a draft to repeat.
                            // A window gone underneath leaves the box
                            // standing; the submission stands either way.
                            if let Some(body) = screen.review_body.clone() {
                                let window_handle = screen.window_handle;
                                let _ = window_handle.update(cx, |_, window, cx| {
                                    body.update(cx, |body, cx| {
                                        body.set_value("", window, cx);
                                    });
                                });
                            }
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Success,
                                publish_message(ids.len()),
                                cx,
                            );
                        }
                        Some(worker::Outcome::Published(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not publish to GitHub: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away
                        // mid-publish: nothing landed.
                        _ => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                "the GitHub publish was lost — try again",
                                cx,
                            );
                        }
                    }
                }),
            },
        );
    }

    /// The pull request's final disposition — the pull-request
    /// section's merge and close buttons fire it. The merge posts the request
    /// into the branch it merges into ([`PrAction::Merge`]); the close
    /// stands it closed without merging ([`PrAction::Close`]). One
    /// disposition rides at a time: the pressed button stands the
    /// spinner and its sibling stands down until the answer lands. The
    /// success toasts; GitHub's refusal toasts too — the reviewer asked
    /// for this directly, unlike the background reads' standing
    /// complaints. A landed merge takes the trip home as well — the
    /// request has left for its base branch, and the review has
    /// nothing left to review ([`note_pull_request_merged`](Self::note_pull_request_merged)).
    pub(super) fn finalize_pull_request(&mut self, action: PrAction, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        // One disposition at a time: a second press while the first
        // rides would post two ends of one request.
        if self.pr_action.is_some() {
            return;
        }
        self.pr_action = Some(action);
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let job = match action {
            PrAction::Merge => worker::Job::MergePullRequest {
                repo,
                number,
                reply: tx,
            },
            PrAction::Close => worker::Job::ClosePullRequest {
                repo,
                number,
                reply: tx,
            },
        };
        if !self.worker.send(job) {
            self.pr_action = None;
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            cx.notify();
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.pr_action = None;
                    match outcome {
                        Some(worker::Outcome::PullRequestMerged(Ok(()))) => {
                            screen.note_pull_request_merged(cx);
                        }
                        Some(worker::Outcome::PullRequestMerged(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not merge the pull request: {err}"),
                                cx,
                            );
                        }
                        Some(worker::Outcome::PullRequestClosed(Ok(()))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Success,
                                "Pull request closed",
                                cx,
                            );
                        }
                        Some(worker::Outcome::PullRequestClosed(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not close the pull request: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away:
                        // the section stands as it was, the next press
                        // asks again.
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The merge landed: the request has left for its base branch —
    /// the review has nothing left to review. The toast stands over
    /// the root; the trip home is the back button's own, the page
    /// underneath — the picker — the landing spot.
    pub(super) fn note_pull_request_merged(&mut self, cx: &mut Context<Self>) {
        crate::app::toast(
            self.weak.as_ref(),
            Toast::Success,
            "Pull request merged",
            cx,
        );
        self.go_back(cx);
    }

    /// The publish is under way: the buttons stand down until the
    /// answer lands — the status bar's entry rides the dispatch's
    /// crossing.
    fn begin_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = true;
        cx.notify();
    }

    /// The publish is over: the buttons stand up again, and the status
    /// bar's entry goes with the crossing's ending.
    fn end_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = false;
        cx.notify();
    }

    /// Remove the comments whose identities stand in `ids` from the
    /// store — the publish just landed carrying exactly those. GitHub
    /// carries them now: they live on as the pull request's threads,
    /// and the refetch that follows stands them up with ~zero gap. The
    /// store keeps only what is new after the publish.
    pub(super) fn remove_published(&mut self, ids: &[String], cx: &mut Context<Self>) {
        self.feedback.remove_comments(ids);
        self.persist_comments(cx);
        cx.notify();
    }
}

/// The success toast a publish lands with: the review's own word, the
/// published comments' count riding beside it.
fn publish_message(published: usize) -> String {
    match published {
        0 => "Review submitted to GitHub".to_owned(),
        1 => "Review submitted to GitHub — 1 comment published".to_owned(),
        n => format!("Review submitted to GitHub — {n} comments published"),
    }
}

#[cfg(test)]
mod tests {
    use super::publish_message;

    #[test]
    fn the_success_toast_names_what_landed() {
        // A review with comments carries the count beside its word.
        assert_eq!(
            publish_message(3),
            "Review submitted to GitHub — 3 comments published"
        );
        assert_eq!(
            publish_message(1),
            "Review submitted to GitHub — 1 comment published"
        );
        // A review without comments stands on its own word.
        assert_eq!(publish_message(0), "Review submitted to GitHub");
    }
}
