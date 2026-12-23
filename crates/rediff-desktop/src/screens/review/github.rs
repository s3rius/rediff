//! The GitHub side of the review screen: publishing the review's
//! comments — and the review's verdict — to the pull request being
//! reviewed, and the reviewer's own avatar — asked of the API when the
//! stored sign-in carries no image yet. One publish rides from here:
//! the approve/reject review, which carries every unpublished comment
//! as inline review comments under the verdict, and the pending
//! deletions beside them — the sync happens upon the publish, there is
//! no sync of its own. A publish in flight stands the buttons down
//! until its answer lands; the comments it carried are marked
//! published — by their very identity, so a comment written mid-flight
//! is never swept along — and persisted, so the next publish carries
//! exactly what is new.

use gpui_kit::{Context, WeakEntity};
use rediff_core::github::{ReviewComment, ReviewCommentSide, ReviewEvent};

use crate::{
    app::{RediffApp, Toast},
    comments::DiffComment,
    worker,
};

use super::ReviewScreen;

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

    /// The review's comments GitHub does not carry yet — the ones a
    /// publish carries, in the store's order.
    pub(super) fn unpublished_comments(&self) -> Vec<&DiffComment> {
        self.comments
            .iter()
            .filter(|comment| !comment.published)
            .collect()
    }

    /// The unpublished comments' identities — the same ids the cards,
    /// the sidebar rows, and the outdated set share. A publish marks
    /// exactly these published once its answer lands, never a comment
    /// written while it was in flight.
    pub(super) fn unpublished_comment_ids(&self) -> Vec<String> {
        self.unpublished_comments()
            .into_iter()
            .map(|comment| {
                crate::comments::comment_id(&comment.path, comment.side, comment.start, comment.end)
            })
            .collect()
    }

    /// The unpublished comments as the API's inline review comments:
    /// each anchored at the range's last line on its side — GitHub's own
    /// anchor for a comment that covers several lines.
    pub(super) fn review_comments(&self) -> Vec<ReviewComment> {
        self.unpublished_comments()
            .into_iter()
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

    /// The approve/reject button: submit the review for the pull
    /// request — the verdict event, the review comment the section's box
    /// collected, every unpublished comment riding as an inline review
    /// comment, and the pending deletions riding beside them: the sync
    /// happens upon the publish. The review body is optional: an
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
            .map(|body| body.read(cx).value().trim().to_owned())
            .filter(|body| !body.is_empty());
        let comments = self.review_comments();
        let ids = self.unpublished_comment_ids();
        let deletions = self.pending_deletions.clone();
        self.begin_publish(cx);
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::SubmitPullRequestReview {
            repo,
            number,
            event,
            body,
            comments,
            deletions,
            reply: tx,
        }) {
            self.end_publish(cx);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        Self::await_publish(ids, rx, true, self.weak.clone(), cx);
    }

    /// The publish is under way: the buttons stand down until the
    /// answer lands, and the status bar carries it.
    fn begin_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = true;
        crate::app::busy(
            self.weak.as_ref(),
            crate::app::BUSY_PUBLISH,
            Some("Publishing to GitHub…"),
            cx,
        );
        cx.notify();
    }

    /// The publish is over: the buttons stand up again, and the status
    /// bar's entry goes with them.
    fn end_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = false;
        crate::app::busy(self.weak.as_ref(), crate::app::BUSY_PUBLISH, None, cx);
        cx.notify();
    }

    /// Wait for the publish's answer off the worker: the success marks
    /// the comments it carried — by the identities dispatched with it —
    /// published, empties the deletion queue the publish carried, and
    /// toasts what landed; the review's success also clears the review
    /// comment box, the form reset after the submission landed. The
    /// failure toasts the API's complaint and leaves the comments
    /// unpublished — and the box standing — so the next publish retries
    /// them.
    fn await_publish(
        ids: Vec<String>,
        rx: futures::channel::oneshot::Receiver<worker::Outcome>,
        review: bool,
        weak_root: Option<WeakEntity<RediffApp>>,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(screen) = this.upgrade() else {
                // The page is gone: the publish's business ends
                // anyway — the status bar's entry clears through the
                // root's handle, which rides along.
                crate::app::busy(weak_root.as_ref(), crate::app::BUSY_PUBLISH, None, cx);
                return;
            };
            screen.update(cx, |screen, cx| {
                screen.end_publish(cx);
                match outcome {
                    Some(worker::Outcome::Published(Ok(report))) => {
                        // The publish carried the deletion queue:
                        // the queue empties before the store persists,
                        // so the emptied queue stands on disk too.
                        screen.pending_deletions.clear();
                        screen.mark_published(&ids, &report.ids, cx);
                        if review {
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
                        }
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Success,
                            publish_message(ids.len(), report.deleted),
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
            });
        })
        .detach();
    }

    /// Mark the comments whose identities stand in `ids` published —
    /// the publish just landed with exactly those — and stand the
    /// publish's GitHub IDs beside them: the deletion's key when one is
    /// deleted later. The verdict persists: the next publish carries
    /// only what is new after it.
    pub(super) fn mark_published(
        &mut self,
        ids: &[String],
        github_ids: &[Option<u64>],
        cx: &mut Context<Self>,
    ) {
        for (ix, id) in ids.iter().enumerate() {
            // The ID the publish captured stands beside the comment —
            // an uncaptured one leaves whatever stands.
            let github_id = github_ids.get(ix).and_then(|id| *id);
            if let Some(comment) = self.comments.iter_mut().find(|comment| {
                crate::comments::comment_id(&comment.path, comment.side, comment.start, comment.end)
                    == *id
            }) {
                comment.published = true;
                if github_id.is_some() {
                    comment.github_id = github_id;
                }
            }
        }
        self.persist_comments(cx);
        cx.notify();
    }
}

/// The success toast a publish lands with: the review's own word, the
/// published comments' count riding beside it, and the deletions'
/// count beside whatever it published — the review rides both.
fn publish_message(published: usize, deleted: usize) -> String {
    let comments = if published == 1 {
        "1 comment".to_owned()
    } else {
        format!("{published} comments")
    };
    let deletions = if deleted == 1 {
        "1 comment deleted".to_owned()
    } else {
        format!("{deleted} comments deleted")
    };
    match (published, deleted) {
        (0, 0) => "Review submitted to GitHub".to_owned(),
        (_, 0) => format!("Review submitted to GitHub — {comments} published"),
        (0, _) => format!("Review submitted to GitHub — {deletions}"),
        (_, _) => format!("Review submitted to GitHub — {comments} published — {deletions}"),
    }
}

#[cfg(test)]
mod tests {
    use super::publish_message;

    #[test]
    fn the_success_toast_names_what_landed() {
        // A review with comments carries the count beside its word.
        assert_eq!(
            publish_message(3, 0),
            "Review submitted to GitHub — 3 comments published"
        );
        assert_eq!(
            publish_message(1, 0),
            "Review submitted to GitHub — 1 comment published"
        );
        // A review without comments stands on its own word.
        assert_eq!(publish_message(0, 0), "Review submitted to GitHub");
        // The deletions' count rides beside the review's word…
        assert_eq!(
            publish_message(0, 1),
            "Review submitted to GitHub — 1 comment deleted"
        );
        assert_eq!(
            publish_message(0, 3),
            "Review submitted to GitHub — 3 comments deleted"
        );
        // …and beside whatever it published.
        assert_eq!(
            publish_message(2, 1),
            "Review submitted to GitHub — 2 comments published — 1 comment deleted"
        );
    }
}
