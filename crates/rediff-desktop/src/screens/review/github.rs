//! The GitHub side of the review screen: publishing the review's
//! comments — and the review's verdict — to the pull request being
//! reviewed, and the reviewer's own avatar — asked of the API when the
//! stored sign-in carries no image yet. Two publishes ride from here:
//! the approve/reject review, which carries every unpublished comment
//! as inline review comments under the verdict, and the comment-only
//! sync, which posts the unpublished comments on their own without a
//! review. A publish in flight stands the buttons down until its answer
//! lands; the comments it carried are marked published — by their very
//! identity, so a comment written mid-flight is never swept along — and
//! persisted, so the next publish carries exactly what is new.

use gpui_kit::{Context, WeakEntity};
use rediff_core::github::{ReviewComment, ReviewCommentSide, ReviewEvent};

use crate::{app::Toast, comments::DiffComment, worker};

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
    /// collected, and every unpublished comment riding as an inline
    /// review comment. The review body is optional: an approval without
    /// one stands as GitHub accepts it.
    pub(super) fn submit_review(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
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
        self.begin_publish(cx);
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::SubmitPullRequestReview {
            repo,
            number,
            event,
            body,
            comments,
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
        Self::await_publish(ids, rx, true, cx);
    }

    /// The sync button: publish the review's comments without a review —
    /// every unpublished comment posted on its own at the pull request's
    /// head — and carry the pending deletions: the comments GitHub holds
    /// that the reviewer deleted locally. Nothing to publish and nothing
    /// to delete: a hint, not a dispatch.
    pub(super) fn sync_comments(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.publishing {
            return;
        }
        let comments = self.review_comments();
        let deletions = self.pending_deletions.clone();
        if comments.is_empty() && deletions.is_empty() {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Info,
                "No new comments to sync",
                cx,
            );
            return;
        }
        let ids = self.unpublished_comment_ids();
        self.begin_publish(cx);
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::SyncPullRequestComments {
            repo,
            number,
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
        Self::await_publish(ids, rx, false, cx);
    }

    /// The publish is under way: the buttons stand down until the
    /// answer lands.
    fn begin_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = true;
        cx.notify();
    }

    /// The publish is over: the buttons stand up again.
    fn end_publish(&mut self, cx: &mut Context<Self>) {
        self.publishing = false;
        cx.notify();
    }

    /// Wait for the publish's answer off the worker: the success marks
    /// the comments it carried — by the identities dispatched with it —
    /// published and toasts what landed; a review's success also clears
    /// the review comment box, the form reset after the submission
    /// landed. The failure toasts the API's complaint and leaves the
    /// comments unpublished — and the box standing — so the next
    /// publish retries them.
    fn await_publish(
        ids: Vec<String>,
        rx: futures::channel::oneshot::Receiver<worker::Outcome>,
        review: bool,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                screen.end_publish(cx);
                match outcome {
                    Some(worker::Outcome::Published(Ok(report))) => {
                        // The sync's deletions are done: the queue
                        // empties before the store persists, so the
                        // emptied queue stands on disk too. A review
                        // carries no deletions — its queue stands for
                        // the sync to carry.
                        if !review {
                            screen.pending_deletions.clear();
                        }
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
                            publish_message(review, ids.len(), report.deleted),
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

/// The success toast a publish lands with: the review's own word when a
/// review stood — its comment count riding beside it — the plain count
/// when the sync posted comments on their own, and the deletions' count
/// beside whatever the sync published.
fn publish_message(review: bool, published: usize, deleted: usize) -> String {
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
    if review {
        // A review carries no deletions: the sync is the action that
        // empties the queue.
        if published == 0 {
            "Review submitted to GitHub".to_owned()
        } else {
            format!("Review submitted to GitHub — {comments} published")
        }
    } else if published == 0 {
        format!("{deletions} from GitHub")
    } else if deleted == 0 {
        format!("{comments} published to GitHub")
    } else {
        format!("{comments} published to GitHub — {deletions}")
    }
}

#[cfg(test)]
mod tests {
    use super::publish_message;

    #[test]
    fn the_success_toast_names_what_landed() {
        // A review with comments carries the count beside its word.
        assert_eq!(
            publish_message(true, 3, 0),
            "Review submitted to GitHub — 3 comments published"
        );
        assert_eq!(
            publish_message(true, 1, 0),
            "Review submitted to GitHub — 1 comment published"
        );
        // A review without comments stands on its own word.
        assert_eq!(publish_message(true, 0, 0), "Review submitted to GitHub");
        // The sync's toast is the plain count…
        assert_eq!(
            publish_message(false, 2, 0),
            "2 comments published to GitHub"
        );
        assert_eq!(
            publish_message(false, 1, 0),
            "1 comment published to GitHub"
        );
        // …with the deletions' count beside whatever it published.
        assert_eq!(
            publish_message(false, 0, 1),
            "1 comment deleted from GitHub"
        );
        assert_eq!(
            publish_message(false, 0, 3),
            "3 comments deleted from GitHub"
        );
        assert_eq!(
            publish_message(false, 2, 1),
            "2 comments published to GitHub — 1 comment deleted"
        );
    }
}
