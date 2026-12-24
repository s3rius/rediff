//! The review screen's GitHub feedback side: the review threads'
//! fetch, the poll that keeps them current while the page is open, the
//! toasts new comments and reviews raise, and the answers the threads
//! carry — replies posted immediately, resolves stood natively.
//!
//! The threads — GitHub's own grouping of a pull request's feedback
//! into resolved-able threads — ride the open's fetch and the poll's
//! cadence alike: the cache stands the last fetched answer up at the
//! open, the fetch replaces it when it lands, and a failed fetch keeps
//! the previous data standing (the streak's first complaint toasting,
//! the rest quiet — the pull-request watcher's own rule). The reviews
//! ride beside them: the same poll refreshes both, and the two reads
//! fail on their own footing.
//!
//! The poll's news is measured, not guessed: every landing diffs
//! against the previous one — new comments toast with their author and
//! file (the toast jumps to the comment), newly submitted reviews toast
//! with their author and verdict. The reviewer's own actions never
//! toast — their comments and reviews stand out of the news — and
//! resolve-only changes are silent: the diff weighs comments and
//! reviews, nothing else.

use std::collections::{HashMap, HashSet};

use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, WeakEntity, Window,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        diff::DiffSide,
        input::TextareaState,
        notification::Notification,
    },
};
use rediff_core::github::{PullRequestReview, ReviewCommentSide, ReviewThread, ThreadComment};

use crate::{app::Toast, entity, reviews_cache, thread_cache, worker};

use super::ReviewScreen;

/// The open reply composer: the thread comment being answered and the
/// box that collects the reply. It rides beneath the comment it answers
/// — a reply is written where it sits, never in a popup — and posts
/// immediately: Save stands the optimistic card up and dispatches.
pub(super) struct ReplyDraft {
    /// The database ID of the comment being answered.
    pub parent_database_id: u64,
    /// The box collecting the reply's text.
    pub input: Entity<TextareaState>,
}

/// The review screen's feedback poll: the threads' fetch, the reviews'
/// fetch beside it, the toasts their landings raise, and the replies
/// and resolves the threads answer with.
impl ReviewScreen {
    // ------------------------------------------------------------------
    // The poll
    // ------------------------------------------------------------------

    /// The poll's loop: every
    /// [`FEEDBACK_WATCH_INTERVAL`](worker::FEEDBACK_WATCH_INTERVAL) it
    /// wakes, upgrades its handle, and lets
    /// [`feedback_tick`](Self::feedback_tick) re-read the pull
    /// request's feedback — worth polling only while the page shows: a
    /// covered page has no reviewer to toast for. The loop rides the
    /// screen entity: a superseded screen drops with its poll.
    pub(super) fn spawn_feedback_watch(cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(worker::FEEDBACK_WATCH_INTERVAL)
                    .await;
                let Some(screen) = this.upgrade() else {
                    return;
                };
                screen.update(cx, |screen, cx| {
                    if screen.is_current_page(cx) {
                        screen.feedback_tick(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Stand the cached threads up at the open: the last fetched
    /// answer renders at once and this session's fetch replaces it
    /// when it lands. A miss stands nothing — the threads simply appear
    /// at the first fetch. An answer already standing outranks the
    /// cache: this session's fetch is fresher than the last one stored.
    /// The sidebar's counters rebuild over the cached resolution index.
    pub(super) fn load_cached_threads(
        &mut self,
        dir: Option<&std::path::Path>,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.review_threads.is_some() {
            return;
        }
        if let Some(threads) = thread_cache::lookup(dir, &self.repo_root, number) {
            self.review_threads = Some(threads);
            self.rebuild_sidebar_rows(cx);
        }
    }

    /// The refetch a publish owes: the just-published comments reappear
    /// as GitHub threads with ~zero gap — the threads and the reviews
    /// both re-read at once. `just_published` stands behind the call: a
    /// refetch that fails right behind the publish carries the
    /// publish's own word — the comments are on GitHub; they stand at
    /// the next successful refresh.
    pub(super) fn refetch_after_publish(&mut self, cx: &mut Context<Self>) {
        self.fetch_threads(cx);
        self.fetch_reviews_quiet(cx);
    }

    /// The refetch a posted reply owes: the reply stands optimistic
    /// until the fetch carries it back as a real comment — the full
    /// control row and all. Refetching at once closes that window to
    /// the fetch's latency rather than the poll's interval, so the
    /// reviewer never waits out the poll to edit, answer, or withdraw
    /// their own fresh reply. The landing keeps the card until the
    /// fetch actually carries the comment, so a list that lags the
    /// post never drops the reply.
    pub(super) fn refetch_after_post(&mut self, cx: &mut Context<Self>) {
        self.fetch_threads(cx);
        self.fetch_reviews_quiet(cx);
    }

    /// One poll tick: re-read the pull request's feedback — the
    /// threads, the reviews beside them, the head's check runs, and the
    /// runs awaiting approval on the head — when a pull-request review
    /// stands. A fetch in flight speaks for itself — every read guards
    /// its own footing: the replies must not interleave, and a slow API
    /// must not queue polls behind it. The tick rides quiet: a
    /// background read carries no status-bar entry.
    pub(super) fn feedback_tick(&mut self, cx: &mut Context<Self>) {
        // A target that is no pull request has no feedback to read.
        if !self.is_pr_review() {
            return;
        }
        self.fetch_threads(cx);
        self.fetch_reviews_quiet(cx);
        self.fetch_check_runs_quiet(cx);
        self.fetch_pending_runs(cx);
    }

    /// The threads' fetch: the worker reads the pull request's review
    /// threads and the answer stands up — the cache stores it for the
    /// next open, the baseline diffs it, and the toasts ride. Quiet by
    /// design: a background read carries no status-bar entry, and its
    /// failure toasts the streak's first complaint only. A read already
    /// in flight is not queued behind. The open's first fetch rides it
    /// from [`start`](super::session::ReviewScreen::start), the poll
    /// from [`feedback_tick`](Self::feedback_tick), and the publish's
    /// refetch from [`refetch_after_publish`](Self::refetch_after_publish).
    pub(super) fn fetch_threads(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.threads_fetching {
            return;
        }
        self.threads_fetching = true;
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchReviewThreads {
            repo,
            number,
            reply: tx,
        }) {
            self.threads_fetching = false;
            return;
        }
        // The fetch stands under way: the page renders with it.
        cx.notify();
        // The root's handle rides the fetch: should the page go before
        // the answer lands, the landing simply does not — the poll
        // stands until the next tick.
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.threads_fetching = false;
                    match outcome {
                        Some(worker::Outcome::ReviewThreads(Ok(threads))) => {
                            screen.on_threads_landed(threads, cx);
                        }
                        Some(worker::Outcome::ReviewThreads(Err(err))) => {
                            screen.on_feedback_failed(&err, cx);
                        }
                        // The job was dropped or the worker went away
                        // mid-fetch: the streak stands, the next tick
                        // asks again.
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// A threads fetch landed with an answer: the threads stand, the
    /// cache stores them for the next open, and the diff against the
    /// baseline raises the news — new comments toast with their author
    /// and file. The first answer stands its baseline silently: what
    /// moved before the poll stood up is news the poll never saw.
    fn on_threads_landed(&mut self, threads: Vec<ReviewThread>, cx: &mut Context<Self>) {
        // The in-flight stands ride over the answer: a comment the
        // delete is in flight on stands out, and one the edit is in
        // flight on stands the new body, until GitHub's own answers
        // carry them.
        let threads = apply_pending_stands(threads, &self.pending_deletes, &self.pending_edits);
        if let Some(number) = self.pr_number() {
            thread_cache::store(
                thread_cache::default_dir().as_deref(),
                &self.repo_root,
                number,
                &threads,
            );
        }
        // A landing clears the failure streak — and the publish window
        // closes with it: whatever stands now, GitHub carries.
        self.feedback_error_toasted = false;
        self.just_published = false;
        // The fetch brought the real replies: the optimistic cards the
        // answer carries leave with it — the threads' comments stand in
        // their place — while a posted card whose comment this answer
        // does not carry yet stands for the next landing.
        retain_optimistic_cards(&mut self.optimistic_replies, &threads);
        let news = newsworthy_comments(
            self.comment_baseline.as_ref(),
            &threads,
            self.reviewer.login.as_deref(),
            &self.own_comment_ids,
        );
        // The baseline stands for the next diff: every comment this
        // answer carries is known news from here on.
        self.comment_baseline = Some(thread_comment_ids(&threads));
        // The threads stand — the last use of the answer, which moves
        // in whole.
        self.review_threads = Some(threads);
        // The threads' landing moves the counters: the sidebar's list
        // rebuilds over the fresh resolution index.
        self.rebuild_sidebar_rows(cx);
        for comment in &news {
            self.toast_new_comment(comment, cx);
        }
        cx.notify();
    }

    /// The reviews' fetch — the poll's quiet read beside the threads':
    /// no status-bar entry, the streak's first complaint toasting a
    /// failure. A read already in flight is not queued behind. The
    /// status-bar-carrying [`fetch_reviews`](Self::fetch_reviews) stands
    /// for the open and the watcher's refresh; this one keeps the
    /// poll's footing.
    fn fetch_reviews_quiet(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.reviews_fetching {
            return;
        }
        self.reviews_fetching = true;
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequestReviews {
            repo,
            number,
            reply: tx,
        }) {
            self.reviews_fetching = false;
            return;
        }
        // The fetch stands under way: the page renders with it.
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.reviews_fetching = false;
                    match outcome {
                        Some(worker::Outcome::PullRequestReviews(Ok(reviews))) => {
                            screen.on_reviews_polled(reviews, cx);
                        }
                        Some(worker::Outcome::PullRequestReviews(Err(err))) => {
                            screen.on_feedback_failed(&err, cx);
                        }
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// A reviews fetch landed on the poll's footing: the cache stores
    /// the answer, the reviews stand, and the diff against the baseline
    /// raises the news — newly submitted reviews toast with their
    /// author and verdict.
    fn on_reviews_polled(&mut self, reviews: Vec<PullRequestReview>, cx: &mut Context<Self>) {
        if let Some(number) = self.pr_number() {
            reviews_cache::store(
                reviews_cache::default_dir().as_deref(),
                &self.repo_root,
                number,
                &reviews,
            );
        }
        // A landing clears the failure streak — the same footing the
        // threads' landing rides.
        self.feedback_error_toasted = false;
        let empty_threads: Vec<ReviewThread> = Vec::new();
        let news = newsworthy_reviews(
            self.review_baseline.as_ref(),
            &reviews,
            self.review_threads.as_deref().unwrap_or(&empty_threads),
            self.reviewer.login.as_deref(),
        );
        self.review_baseline = Some(review_ids(&reviews));
        // The reviews stand — the last use of the answer, which moves
        // in whole; the landing rebuilds the sidebar's list beside it.
        self.note_reviews_landed(reviews, cx);
        for review in &news {
            self.toast_new_review(review, cx);
        }
        cx.notify();
    }

    /// A feedback read failed: the previous data stands — the cache
    /// keeps it between sessions, the standing answer keeps rendering —
    /// and the streak's first complaint toasts; the rest of the streak
    /// stays quiet until a landing clears it. A failure right behind a
    /// publish carries the publish's own word: the just-published
    /// comments are on GitHub all the same; they stand at the next
    /// successful refresh.
    fn on_feedback_failed(&mut self, err: &str, cx: &mut Context<Self>) {
        tracing::warn!("the review feedback poll failed: {err}");
        if self.feedback_error_toasted {
            return;
        }
        self.feedback_error_toasted = true;
        let message = if self.just_published {
            // The publish window's first complaint carries the
            // publish's own word.
            self.just_published = false;
            format!(
                "could not refresh the pull request's feedback — the published comments \
                 are on GitHub; they will stand at the next refresh ({err})"
            )
        } else {
            format!("could not refresh the pull request's feedback: {err}")
        };
        crate::app::toast(self.weak.as_ref(), Toast::Error, message, cx);
    }

    // ------------------------------------------------------------------
    // The toasts' news
    // ------------------------------------------------------------------

    /// A new comment's toast: the author and the file it speaks to,
    /// with the jump to the comment one click away — a comment without
    /// an anchor line (a file-level thread's) stands the plain word.
    fn toast_new_comment(&self, comment: &ThreadComment, cx: &mut Context<Self>) {
        let author = if comment.author.is_empty() {
            String::new()
        } else {
            format!("{} ", comment.author)
        };
        let message = format!(
            "New comment by {author}on {}",
            entity::display_name(std::path::Path::new(&comment.path))
        );
        // The jump rides the toast when the comment carries an anchor:
        // the card stands at the range's last line — a single-line
        // comment's range is the line alone.
        let weak = self.weak_self.clone();
        let path = comment.path.clone();
        let side = match comment.side {
            ReviewCommentSide::Original => DiffSide::Original,
            ReviewCommentSide::Modified => DiffSide::Modified,
        };
        let line = comment.line.map(|line| line as usize);
        let notification = match line {
            Some(line) => Notification::info(message).action(move |_notification, _window, _cx| {
                let weak = weak.clone();
                let path = path.clone();
                Button::new("jump-to-comment")
                    .small()
                    .ghost()
                    .label("Jump to comment")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                            screen.jump_to_comment(&path, side, line, line, cx);
                        });
                    })
            }),
            None => Notification::info(message),
        };
        crate::app::toast_notification(self.weak.as_ref(), notification, cx);
    }

    /// A newly submitted review's toast: the author and the verdict —
    /// approved, a request for changes, or a comment without one.
    fn toast_new_review(&self, review: &PullRequestReview, cx: &mut Context<Self>) {
        let author = if review.author.is_empty() {
            String::new()
        } else {
            format!("{} ", review.author)
        };
        let verdict = match review.state {
            rediff_core::github::ReviewState::Approved => "approved",
            rediff_core::github::ReviewState::ChangesRequested => "requested changes",
            _ => "commented",
        };
        crate::app::toast(
            self.weak.as_ref(),
            Toast::Info,
            format!("New review by {author}— {verdict}"),
            cx,
        );
    }

    // ------------------------------------------------------------------
    // The answers: replies, resolves, withdrawals, and edits
    // ------------------------------------------------------------------

    /// Post a reply under the thread comment `database_id` carries —
    /// the reply lands immediately: the optimistic card stands beneath
    /// the comment it answers at once, at full strength once GitHub
    /// confirms the post and reverted on the failure, which toasts the
    /// API's complaint. The answer's new comment ID stands against the
    /// poll's toasts, so the reply never toasts itself back; the
    /// posted card leaves with the fetch that brings the real reply.
    pub(super) fn reply_to_thread_comment(
        &mut self,
        database_id: u64,
        body: String,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.pr_number() else {
            return;
        };
        // The optimistic card stands at once — the reply reads as
        // posted while the API still weighs it.
        self.next_reply_seq += 1;
        let seq = self.next_reply_seq;
        self.optimistic_replies.push(OptimisticReply {
            seq,
            parent_database_id: database_id,
            body: body.clone(),
            posted: false,
            comment_id: None,
        });
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::ReplyReviewComment {
            repo,
            number,
            database_id,
            body,
            reply: tx,
        }) {
            // The worker is gone: the card reverts with the toast.
            self.optimistic_replies.retain(|reply| reply.seq != seq);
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
                    match outcome {
                        Some(worker::Outcome::CommentReplied(Ok(id))) => {
                            // The reply landed: its ID stands against
                            // the poll's toasts — the next fetch sees
                            // it and stays silent on it — and the card
                            // stands at full strength until the fetch
                            // brings the real reply.
                            screen.own_comment_ids.insert(id);
                            if let Some(reply) = screen
                                .optimistic_replies
                                .iter_mut()
                                .find(|reply| reply.seq == seq)
                            {
                                reply.posted = true;
                                reply.comment_id = Some(id);
                            }
                            // Refetch at once: the reply stands as a
                            // real comment — full control row and all —
                            // within the fetch's latency rather than the
                            // poll's interval. The landing keeps the card
                            // until the fetch carries the comment back, so
                            // a list that lags the post never drops it.
                            screen.refetch_after_post(cx);
                        }
                        Some(worker::Outcome::CommentReplied(Err(err))) => {
                            // The failure reverts the card — GitHub
                            // carries no reply — and toasts its
                            // complaint.
                            screen.optimistic_replies.retain(|reply| reply.seq != seq);
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not post the reply: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away
                        // mid-reply: the card reverts with the failure's
                        // own word.
                        _ => {
                            screen.optimistic_replies.retain(|reply| reply.seq != seq);
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                "the reply was lost — try again",
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Withdraw the reviewer's own comment `database_id` carries: the
    /// removal stands optimistic at once — the comment leaves every
    /// store that carries it, and the poll's landing stands it out
    /// until GitHub's answer lands — and the refusal reverts it through
    /// the refetch, toasting the API's complaint in as many words. The
    /// posted optimistic card standing in for the comment withdraws
    /// alike: the withdrawal keys on the comment's ID either way.
    pub(super) fn delete_thread_comment(&mut self, database_id: u64, cx: &mut Context<Self>) {
        if self.pr_number().is_none() {
            return;
        }
        // The optimistic removal: the comment leaves the stores at
        // once, a thread emptied by it leaving with it.
        self.withdraw_comment(database_id);
        // The in-flight stand: a poll landing in the window stands the
        // comment out until the answer lands either way.
        self.pending_deletes.insert(database_id);
        // The withdrawal moves the counters: the sidebar's list
        // rebuilds over the fresh stores.
        self.rebuild_sidebar_rows(cx);
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::DeleteReviewComment {
            repo,
            database_id,
            reply: tx,
        }) {
            // The worker is gone: the removal reverts with the toast —
            // the refetch stands the comment back up.
            self.pending_deletes.remove(&database_id);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            self.fetch_threads(cx);
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // The in-flight stand ends with the answer either
                    // way: the removal stands, or the refetch restores.
                    screen.pending_deletes.remove(&database_id);
                    match outcome {
                        Some(worker::Outcome::CommentDeleted(Ok(()))) => {
                            // The comment is gone from GitHub: nothing
                            // stands — the next fetch carries no news of
                            // it.
                        }
                        Some(worker::Outcome::CommentDeleted(Err(err))) => {
                            // The refusal reverts through the refetch —
                            // GitHub still carries the comment — and
                            // toasts its complaint.
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not delete the comment: {err}"),
                                cx,
                            );
                            screen.fetch_threads(cx);
                        }
                        // The job was dropped or the worker went away
                        // mid-deletion: the refetch restores, with the
                        // loss's own word.
                        _ => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                "the deletion was lost — try again",
                                cx,
                            );
                            screen.fetch_threads(cx);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Open the edit composer beneath the comment `database_id` carries:
    /// the box takes the comment's current text and focuses itself. The
    /// composer is written where it sits, never in a popup — the reply
    /// composer's own shape.
    pub(super) fn start_edit(
        &mut self,
        database_id: u64,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a comment…"));
        input.update(cx, |input, cx| {
            input.set_value(body, window, cx);
        });
        input.focus_handle(cx).focus(window, cx);
        self.edit_draft = Some(ReplyDraft {
            parent_database_id: database_id,
            input,
        });
        cx.notify();
    }

    /// Discard the open edit composer without saving.
    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.edit_draft = None;
        cx.notify();
    }

    /// Save the open edit composer: the box's text rewrites the comment
    /// it stands beneath — the composer closes either way, the new body
    /// standing over the comment at once, and the refusal restoring the
    /// old, toasting the API's complaint in as many words.
    pub(super) fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.edit_draft.take() else {
            return;
        };
        let body = draft.input.read(cx).value().trim().to_owned();
        cx.notify();
        if body.is_empty() {
            // Nothing to edit with: the composer simply closes.
            return;
        }
        self.update_thread_comment(draft.parent_database_id, body, cx);
    }

    /// Rewrite the comment `database_id` carries: the new body stands
    /// over it in every store that carries it at once, the old body
    /// standing against the refusal's restore — and the poll's landing
    /// in the window stands the new body over until the answer lands.
    /// The sheet's save rides it alike: one text, every store.
    pub(super) fn update_thread_comment(
        &mut self,
        database_id: u64,
        new_body: String,
        cx: &mut Context<Self>,
    ) {
        // The edit keys on the comment's ID alone — a target that is no
        // pull request carries no comments to edit.
        if self.pr_number().is_none() {
            return;
        }
        // The comment's old body stands against the restore; a comment
        // no store carries anymore stands no edit.
        let Some(old_body) = self.comment_body(database_id) else {
            return;
        };
        if old_body == new_body {
            // Nothing changed: the comment stands as it is.
            return;
        }
        self.set_comment_body(database_id, &new_body);
        self.pending_edits
            .insert(database_id, (old_body, new_body.clone()));
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::UpdateReviewComment {
            repo,
            database_id,
            body: new_body,
            reply: tx,
        }) {
            // The worker is gone: the edit reverts with the toast.
            if let Some((old, _)) = self.pending_edits.remove(&database_id) {
                self.set_comment_body(database_id, &old);
            }
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // The in-flight stand ends with the answer: the edit
                    // stands, or the old body is restored.
                    let restored = screen.pending_edits.remove(&database_id);
                    match outcome {
                        Some(worker::Outcome::CommentUpdated(Ok(()))) => {
                            // The edit is on GitHub: the next fetch
                            // carries the new body as its own.
                        }
                        Some(worker::Outcome::CommentUpdated(Err(err))) => {
                            // The refusal reverts the body and toasts its
                            // complaint.
                            if let Some((old, _)) = restored {
                                screen.set_comment_body(database_id, &old);
                            }
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not edit the comment: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away
                        // mid-edit: the body restores, with the loss's
                        // own word.
                        _ => {
                            if let Some((old, _)) = restored {
                                screen.set_comment_body(database_id, &old);
                            }
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                "the edit was lost — try again",
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The comment `database_id` carries' body, from the stores that
    /// carry it — the threads' first, the reviews' beside it. A comment
    /// no store carries stands as none.
    fn comment_body(&self, database_id: u64) -> Option<String> {
        if let Some(threads) = self.review_threads.as_ref() {
            for thread in threads {
                if let Some(comment) = thread
                    .comments
                    .iter()
                    .find(|comment| comment.database_id == database_id)
                {
                    return Some(comment.body.clone());
                }
            }
        }
        if let Some(reviews) = self.pr_reviews.as_ref() {
            for review in reviews {
                if let Some(comment) = review
                    .comments
                    .iter()
                    .find(|comment| comment.id == database_id)
                {
                    return Some(comment.body.clone());
                }
            }
        }
        None
    }

    /// Rewrite the comment `database_id` carries' body across every
    /// store that carries it — the threads' and the reviews' alike, so
    /// the inline threads and the sheet stand the one text.
    fn set_comment_body(&mut self, database_id: u64, body: &str) {
        if let Some(threads) = self.review_threads.as_mut() {
            for thread in threads {
                for comment in &mut thread.comments {
                    if comment.database_id == database_id {
                        body.clone_into(&mut comment.body);
                    }
                }
            }
        }
        if let Some(reviews) = self.pr_reviews.as_mut() {
            for review in reviews {
                for comment in &mut review.comments {
                    if comment.id == database_id {
                        body.clone_into(&mut comment.body);
                    }
                }
            }
        }
    }

    /// Withdraw the comment `database_id` carries from every store that
    /// carries it — the threads' and the reviews' alike — a thread
    /// emptied by it standing no more, and the posted optimistic card
    /// standing in for it leaving with it.
    fn withdraw_comment(&mut self, database_id: u64) {
        if let Some(threads) = self.review_threads.as_mut() {
            for thread in threads.iter_mut() {
                thread
                    .comments
                    .retain(|comment| comment.database_id != database_id);
            }
            threads.retain(|thread| !thread.comments.is_empty());
        }
        if let Some(reviews) = self.pr_reviews.as_mut() {
            for review in reviews.iter_mut() {
                review.comments.retain(|comment| comment.id != database_id);
            }
        }
        self.optimistic_replies
            .retain(|reply| reply.comment_id != Some(database_id));
    }

    /// Set the thread `thread_id` carries resolved or unresolved — the
    /// whole thread stands or falls together. The local stand flips
    /// optimistic at once; GitHub's refusal (a reviewer without the
    /// repository's write access, most often) reverts it and toasts the
    /// complaint in as many words.
    pub(super) fn set_thread_resolved(
        &mut self,
        thread_id: String,
        resolved: bool,
        cx: &mut Context<Self>,
    ) {
        // The optimistic flip: the thread stands the new way at once.
        let Some(threads) = self.review_threads.as_mut() else {
            return;
        };
        let Some(thread) = threads
            .iter_mut()
            .find(|thread| thread.node_id == thread_id)
        else {
            return;
        };
        thread.resolved = resolved;
        cx.notify();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::ResolveThread {
            thread_id: thread_id.clone(),
            resolved,
            reply: tx,
        }) {
            // The worker is gone: the flip reverts with the toast.
            if let Some(thread) = threads
                .iter_mut()
                .find(|thread| thread.node_id == thread_id)
            {
                thread.resolved = !resolved;
            }
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    let complaint = match outcome {
                        Some(worker::Outcome::ThreadResolved(Ok(()))) => None,
                        Some(worker::Outcome::ThreadResolved(Err(err))) => {
                            Some(format!("could not resolve the thread: {err}"))
                        }
                        _ => Some("the resolve was lost — try again".to_owned()),
                    };
                    if let Some(message) = complaint {
                        // The refusal reverts the optimistic stand:
                        // the thread stands the way GitHub does.
                        if let Some(threads) = screen.review_threads.as_mut()
                            && let Some(thread) = threads
                                .iter_mut()
                                .find(|thread| thread.node_id == thread_id)
                        {
                            thread.resolved = !resolved;
                        }
                        crate::app::toast(screen.weak.as_ref(), Toast::Error, message, cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ------------------------------------------------------------------
    // The thread cards' state: the expanded stands and the reply composer
    // ------------------------------------------------------------------

    /// A resolved thread's strip was clicked: the thread expands or
    /// collapses on its own — the stand rides the screen, so a chunk
    /// switch or a poll's landing keeps the reviewer's choice. Unresolved
    /// threads stand open by nature; the set only ever carries resolved
    /// ones the reviewer opened.
    pub(super) fn toggle_thread_expanded(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if !self.expanded_threads.remove(&thread_id) {
            // Not standing: the click expands it.
            self.expanded_threads.insert(thread_id);
        }
        cx.notify();
    }

    /// The thread's fold control or its line was clicked: the thread
    /// folds away to its line, or unfolds back to its whole card. The
    /// fold rides the reviewer's reading — the line's click stands the
    /// comments back up — and, like the expansion, it keeps standing
    /// across a chunk switch or a poll's landing.
    pub(super) fn toggle_thread_folded(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if !self.folded_threads.remove(&thread_id) {
            // Not standing folded: the click folds it away.
            self.folded_threads.insert(thread_id);
        }
        cx.notify();
    }

    /// A `<details>` block's header was clicked: the block stands at
    /// the opposite of its default — the `open` attribute's own stand —
    /// and the screen keeps the reviewer's stand across renders, the
    /// same footing the thread's expansion and fold ride. The key names
    /// the owner comment and the block's path within it (`0` at the
    /// top, `0/1` for a nested one).
    pub(super) fn toggle_details_open(
        &mut self,
        key: String,
        default_open: bool,
        cx: &mut Context<Self>,
    ) {
        let open = self.details_open.entry(key).or_insert(default_open);
        *open = !*open;
        cx.notify();
    }

    /// Open the reply composer beneath the thread comment `database_id`
    /// carries: the box takes the reply's text and focuses itself. A
    /// composer standing elsewhere is replaced — one reply at a time,
    /// the same footing the draft composer rides.
    pub(super) fn start_reply(
        &mut self,
        database_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| TextareaState::new(window, cx).placeholder("Write a reply…"));
        input.focus_handle(cx).focus(window, cx);
        self.reply_draft = Some(ReplyDraft {
            parent_database_id: database_id,
            input,
        });
        cx.notify();
    }

    /// Discard the open reply composer without posting.
    pub(super) fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        self.reply_draft = None;
        cx.notify();
    }

    /// Save the open reply composer: the box's text posts as a reply
    /// under the comment it stands beneath — the composer closes either
    /// way, the optimistic card standing in its place.
    pub(super) fn save_reply(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.reply_draft.take() else {
            return;
        };
        let body = draft.input.read(cx).value().trim().to_owned();
        cx.notify();
        if body.is_empty() {
            // Nothing to post: the composer simply closes.
            return;
        }
        self.reply_to_thread_comment(draft.parent_database_id, body, cx);
    }
}

// ----------------------------------------------------------------------
// The in-flight stands: what a landing rides over
// ----------------------------------------------------------------------

/// The landed threads through the in-flight stands: a comment the
/// delete is in flight on stands out — a thread emptied by it standing
/// no more — and one the edit is in flight on stands the new body,
/// until GitHub's own answers carry them.
pub(super) fn apply_pending_stands(
    mut threads: Vec<ReviewThread>,
    pending_deletes: &HashSet<u64>,
    pending_edits: &HashMap<u64, (String, String)>,
) -> Vec<ReviewThread> {
    if pending_deletes.is_empty() && pending_edits.is_empty() {
        return threads;
    }
    for thread in &mut threads {
        thread
            .comments
            .retain(|comment| !pending_deletes.contains(&comment.database_id));
        for comment in &mut thread.comments {
            if let Some((_, pending)) = pending_edits.get(&comment.database_id) {
                comment.body.clone_from(pending);
            }
        }
    }
    threads.retain(|thread| !thread.comments.is_empty());
    threads
}

/// The landed reviews through the in-flight stands — the sheet's own
/// reading of the same stands the threads ride: a comment the delete is
/// in flight on stands out of the reviews' inline comments, and one the
/// edit is in flight on stands the new body.
pub(super) fn apply_pending_review_stands(
    mut reviews: Vec<PullRequestReview>,
    pending_deletes: &HashSet<u64>,
    pending_edits: &HashMap<u64, (String, String)>,
) -> Vec<PullRequestReview> {
    if pending_deletes.is_empty() && pending_edits.is_empty() {
        return reviews;
    }
    for review in &mut reviews {
        review
            .comments
            .retain(|comment| !pending_deletes.contains(&comment.id));
        for comment in &mut review.comments {
            if let Some((_, pending)) = pending_edits.get(&comment.id) {
                comment.body.clone_from(pending);
            }
        }
    }
    reviews
}

/// The optimistic cards a threads landing leaves standing: the
/// in-flight ones stand until their own answers land, and a posted one
/// stands until a landing carries its real comment back. The refetch a
/// post owes rides right behind the post, so the API's list can lag the
/// write a moment — a landing that does not carry the comment yet keeps
/// its card standing rather than dropping the reply on the floor; the
/// next landing that carries it stands the real comment in its place.
fn retain_optimistic_cards(optimistic: &mut Vec<OptimisticReply>, threads: &[ReviewThread]) {
    let carried: HashSet<u64> = threads
        .iter()
        .flat_map(|thread| thread.comments.iter())
        .map(|comment| comment.database_id)
        .collect();
    optimistic
        .retain(|reply| !reply.posted || !reply.comment_id.is_some_and(|id| carried.contains(&id)));
}

// ----------------------------------------------------------------------
// The poll's news: pure diffing over the fetches
// ----------------------------------------------------------------------

/// A reply the reviewer posted that GitHub has not carried back yet:
/// the card stands optimistic in its thread — beneath the comment it
/// answers — at full strength once the post is confirmed (`posted`),
/// muted while the API still weighs it. The failure reverts it; the
/// fetch that brings the real reply takes the posted card with it (the
/// thread's own comments stand in its place from then on).
#[derive(Clone)]
pub(super) struct OptimisticReply {
    /// The reply's sequence number — every reply takes the next one, so
    /// the landing or the failure finds its own and no neighbour's.
    pub seq: u64,
    /// The database ID of the comment this reply answers — the card
    /// stands beneath it.
    pub parent_database_id: u64,
    /// The reply's text.
    pub body: String,
    /// Whether GitHub confirmed the post: the card stands at full
    /// strength once it has, muted while the reply is still in flight.
    pub posted: bool,
    /// The real comment's ID, once GitHub confirmed the post — the key
    /// the withdrawal rides while the card still stands in for the one
    /// GitHub carries. `None` while the post is still in flight.
    pub comment_id: Option<u64>,
}

/// Every thread comment's database ID — the baseline the next diff
/// weighs new comments against.
fn thread_comment_ids(threads: &[ReviewThread]) -> HashSet<u64> {
    threads
        .iter()
        .flat_map(|thread| thread.comments.iter())
        .map(|comment| comment.database_id)
        .collect()
}

/// Every review's ID — the baseline the next diff weighs new reviews
/// against.
fn review_ids(reviews: &[PullRequestReview]) -> HashSet<u64> {
    reviews.iter().map(|review| review.id).collect()
}

/// The new comments worth toasting: every comment the fresh threads
/// carry that the baseline never carried, less the reviewer's own —
/// their comments never toast, and their just-posted replies stand out
/// of the news by their IDs. `None` baseline (the poll's first answer)
/// stands no news at all: the baseline stands silently.
pub(super) fn newsworthy_comments(
    baseline: Option<&HashSet<u64>>,
    fresh: &[ReviewThread],
    my_login: Option<&str>,
    own_comment_ids: &HashSet<u64>,
) -> Vec<ThreadComment> {
    let Some(baseline) = baseline else {
        return Vec::new();
    };
    fresh
        .iter()
        .flat_map(|thread| thread.comments.iter())
        .filter(|comment| {
            !baseline.contains(&comment.database_id)
                && !own_comment_ids.contains(&comment.database_id)
                && my_login.is_none_or(|login| comment.author != login)
        })
        .cloned()
        .collect()
}

/// The threads' reply map: every comment the threads mark as a reply,
/// and the root its chain climbs to — a reply of a reply climbs past
/// its parent to the top they share, and a chain the threads lost ends
/// at the comment itself (the map then carries the ID twice, root and
/// all). The sheet's nesting and the sidebar's folding both read it.
pub(super) fn reply_roots(threads: &[ReviewThread]) -> HashMap<u64, u64> {
    let mut roots: HashMap<u64, u64> = HashMap::new();
    for thread in threads {
        let by_node: HashMap<&str, &ThreadComment> = thread
            .comments
            .iter()
            .map(|comment| (comment.node_id.as_str(), comment))
            .collect();
        for comment in &thread.comments {
            if comment.reply_to.is_none() {
                // The thread's root — it carries no entry.
                continue;
            }
            // The climb: the topmost comment the chain reaches — the
            // loop and the lost parent both ending it where it stands.
            let mut root = comment;
            let mut seen = HashSet::new();
            while let Some(parent_node) = root.reply_to.as_deref() {
                if !seen.insert(root.database_id) {
                    break;
                }
                let Some(parent) = by_node.get(parent_node) else {
                    break;
                };
                root = parent;
            }
            roots.insert(comment.database_id, root.database_id);
        }
    }
    roots
}

/// The new reviews worth toasting: every review the fresh list carries
/// that the baseline never carried, less the reviewer's own — and less
/// the empty shells GitHub files every reply under: a reply-created
/// review carries no verdict, no body, and its comments stand nothing
/// but replies — the thread's root rides the root's review — and the
/// comment toast already covers the news they carry.
pub(super) fn newsworthy_reviews(
    baseline: Option<&HashSet<u64>>,
    fresh: &[PullRequestReview],
    threads: &[ReviewThread],
    my_login: Option<&str>,
) -> Vec<PullRequestReview> {
    let Some(baseline) = baseline else {
        return Vec::new();
    };
    // The replies the threads mark — a review standing with nothing
    // but them is a reply-created shell.
    let reply_ids: HashSet<u64> = reply_roots(threads).into_keys().collect();
    fresh
        .iter()
        .filter(|review| {
            !baseline.contains(&review.id)
                && my_login.is_none_or(|login| review.author != login)
                && (review.state.is_verdict()
                    || !review.body.trim().is_empty()
                    || review
                        .comments
                        .iter()
                        .any(|comment| !reply_ids.contains(&comment.id)))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rediff_core::github::ReviewState;

    /// A thread comment for the diff tests: the database ID is all the
    /// diff weighs.
    fn comment(database_id: u64, author: &str) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: format!("COMMENT_{database_id}"),
            author: author.to_owned(),
            avatar_url: None,
            body: "text".to_owned(),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "src/main.rs".to_owned(),
            line: Some(42),
            side: ReviewCommentSide::Modified,
            reply_to: None,
        }
    }

    /// A thread carrying the given comments.
    fn thread(comments: Vec<ThreadComment>) -> ReviewThread {
        ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: false,
            comments,
        }
    }

    /// The reviewer's optimistic reply: the card standing in for the
    /// one GitHub has not carried back — `posted` once the post's
    /// answer lands, carrying the comment's real ID.
    fn optimistic_reply(seq: u64, posted: bool, comment_id: Option<u64>) -> OptimisticReply {
        OptimisticReply {
            seq,
            parent_database_id: 1,
            body: "reply".to_owned(),
            posted,
            comment_id,
        }
    }

    /// A review for the diff tests.
    fn review(id: u64, author: &str, state: ReviewState) -> PullRequestReview {
        PullRequestReview {
            id,
            author: author.to_owned(),
            avatar_url: None,
            state,
            body: String::new(),
            submitted_at: None,
            comments: Vec::new(),
        }
    }

    /// A review comment riding a review, for the shell test.
    fn review_comment(id: u64) -> rediff_core::github::ReviewThreadComment {
        rediff_core::github::ReviewThreadComment {
            id,
            author: "replier".to_owned(),
            avatar_url: None,
            body: "text".to_owned(),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "src/main.rs".to_owned(),
            line: Some(42),
            side: ReviewCommentSide::Modified,
        }
    }

    /// A thread comment standing as a reply — the threads mark it.
    fn reply_thread_comment(database_id: u64, reply_to: &str) -> ThreadComment {
        ThreadComment {
            reply_to: Some(reply_to.to_owned()),
            ..comment(database_id, "replier")
        }
    }

    /// A landing with nothing in flight stands whole — the common case
    /// allocates nothing for the guard.
    #[test]
    fn a_landing_with_nothing_in_flight_stands_whole() {
        let landed = vec![thread(vec![comment(1, "octo"), comment(2, "me")])];
        let stands = apply_pending_stands(landed.clone(), &HashSet::new(), &HashMap::new());
        assert_eq!(stands, landed, "the landing stands whole");
    }

    /// A comment the delete is in flight on stands out of the landed
    /// threads — and a thread the withdrawal empties stands no more.
    #[test]
    fn the_pending_delete_stands_the_comment_out() {
        let landed = vec![
            thread(vec![comment(1, "octo"), comment(2, "me")]),
            thread(vec![comment(3, "me")]),
        ];
        let pending_deletes: HashSet<u64> = [2, 3].into_iter().collect();
        let stands = apply_pending_stands(landed, &pending_deletes, &HashMap::new());
        assert_eq!(
            stands.len(),
            1,
            "the emptied thread leaves with its last comment"
        );
        assert_eq!(
            stands[0]
                .comments
                .iter()
                .map(|c| c.database_id)
                .collect::<Vec<_>>(),
            vec![1],
            "the comment at large stands"
        );
    }

    /// A comment the edit is in flight on stands the new body over the
    /// landed one, until GitHub's own answer carries it.
    #[test]
    fn the_pending_edit_stands_the_new_body_over() {
        let landed = vec![thread(vec![comment(1, "octo")])];
        let mut pending_edits: HashMap<u64, (String, String)> = HashMap::new();
        pending_edits.insert(1, ("text".to_owned(), "rewritten".to_owned()));
        let stands = apply_pending_stands(landed, &HashSet::new(), &pending_edits);
        assert_eq!(stands[0].comments[0].body, "rewritten");
    }

    /// The reviews' landing rides the same stands — the sheet's reading
    /// of the deletion and the edit alike.
    #[test]
    fn the_pending_stands_ride_the_reviews_landing() {
        let mut landed = review(80, "octo", ReviewState::Approved);
        landed.comments = vec![review_comment(1), review_comment(2)];
        let pending_deletes: HashSet<u64> = HashSet::from([1]);
        let mut pending_edits: HashMap<u64, (String, String)> = HashMap::new();
        pending_edits.insert(2, ("text".to_owned(), "rewritten".to_owned()));
        let stands = apply_pending_review_stands(vec![landed], &pending_deletes, &pending_edits);
        assert_eq!(
            stands[0].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![2],
            "the deleted comment stands out of the review"
        );
        assert_eq!(stands[0].comments[0].body, "rewritten");
    }

    /// A posted card leaves with the landing that carries its real
    /// comment back — the thread's comments stand in its place — while
    /// an in-flight card stands until its own answer lands.
    #[test]
    fn a_posted_card_leaves_with_the_landing_that_carries_it() {
        let landed = vec![thread(vec![comment(1, "octo"), comment(7, "me")])];
        let mut optimistic = vec![
            optimistic_reply(10, true, Some(7)),
            optimistic_reply(11, false, None),
        ];
        retain_optimistic_cards(&mut optimistic, &landed);
        assert_eq!(
            optimistic.iter().map(|reply| reply.seq).collect::<Vec<_>>(),
            vec![11],
            "the carried posted card leaves; the in-flight one stands"
        );
    }

    /// A posted card whose comment the landing does not carry yet
    /// stands — the refetch a post owes rides right behind it, so the
    /// API's list can lag the write, and a landing without the comment
    /// must not drop the reply on the floor.
    #[test]
    fn a_posted_card_the_landing_does_not_carry_stands() {
        let landed = vec![thread(vec![comment(1, "octo")])];
        let mut optimistic = vec![optimistic_reply(10, true, Some(7))];
        retain_optimistic_cards(&mut optimistic, &landed);
        assert_eq!(
            optimistic.iter().map(|reply| reply.seq).collect::<Vec<_>>(),
            vec![10],
            "the posted card stands until a landing carries its comment"
        );
    }

    /// The first answer stands no news: its baseline stands silently,
    /// whatever it carries.
    #[test]
    fn the_first_answer_stands_no_news() {
        let fresh = vec![thread(vec![comment(1, "octo")])];
        assert!(
            newsworthy_comments(None, &fresh, Some("me"), &HashSet::new()).is_empty(),
            "the baseline-less answer toasts nothing"
        );
        assert!(
            newsworthy_reviews(
                None,
                &[review(80, "octo", ReviewState::Approved)],
                &[],
                Some("me")
            )
            .is_empty(),
            "the reviews' baseline-less answer toasts nothing either"
        );
    }

    /// The diff weighs the baseline: a comment the previous answer did
    /// not carry is news; one it carried stands known. Replies count
    /// alike — a new reply is news too.
    #[test]
    fn the_comment_diff_weighs_the_baseline() {
        let baseline = HashSet::from([1, 2]);
        let fresh = vec![thread(vec![
            comment(1, "octo"),
            comment(2, "bot"),
            comment(3, "reviewer"),
        ])];
        let news = newsworthy_comments(Some(&baseline), &fresh, None, &HashSet::new());
        assert_eq!(
            news.iter().map(|c| c.database_id).collect::<Vec<_>>(),
            vec![3],
            "only the comment the baseline never carried is news"
        );
    }

    /// The reviewer's own actions never toast: their comments stand out
    /// by their login, and their just-posted replies stand out by their
    /// IDs — the reply's login may be unreadable (a sign-in without a
    /// login) and the ID stands in its place.
    #[test]
    fn the_own_actions_stand_out_of_the_news() {
        let baseline = HashSet::new();
        let fresh = vec![thread(vec![
            comment(1, "me"),
            comment(2, "other"),
            comment(3, ""),
        ])];
        // The login stands out by its name…
        let news = newsworthy_comments(Some(&baseline), &fresh, Some("me"), &HashSet::new());
        assert_eq!(
            news.iter().map(|c| c.database_id).collect::<Vec<_>>(),
            vec![2, 3],
            "the reviewer's own comment stands out; the others are news"
        );
        // …and a just-posted reply stands out by its ID even when the
        // login cannot weigh it.
        let own = HashSet::from([3]);
        let news = newsworthy_comments(Some(&baseline), &fresh, None, &own);
        assert_eq!(
            news.iter().map(|c| c.database_id).collect::<Vec<_>>(),
            vec![1, 2],
            "the tracked reply ID stands out of the news"
        );
    }

    /// A new review toasts with its author and verdict; the reviewer's
    /// own never does; and the reply-created shell — no verdict, no
    /// body, its comments standing nothing but replies — stands out of
    /// the news: the comment toast already covers it. A review
    /// carrying a body, or a comment of its own that stands as no
    /// reply, is news all the same.
    #[test]
    fn the_review_diff_weighs_the_baseline_and_the_shells() {
        let baseline = HashSet::from([80]);
        // The reply-created shell: commented, no body, its one comment
        // a reply the threads mark.
        let mut shell = review(83, "replier", ReviewState::Commented);
        shell.comments = vec![review_comment(90)];
        let fresh = vec![
            review(80, "octo", ReviewState::Approved),
            review(81, "me", ReviewState::Approved),
            review(82, "reviewer", ReviewState::ChangesRequested),
            shell,
        ];
        let threads = vec![thread(vec![reply_thread_comment(90, "COMMENT_89")])];
        let news = newsworthy_reviews(Some(&baseline), &fresh, &threads, Some("me"));
        assert_eq!(
            news.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![82],
            "the known review, the reviewer's own, and the reply shell stand out"
        );
        // A comment-only review with a body of its own is news.
        let mut spoken = review(84, "reviewer", ReviewState::Commented);
        spoken.body = "A few thoughts.".to_owned();
        let news = newsworthy_reviews(Some(&baseline), &[spoken], &[], None);
        assert_eq!(news.len(), 1, "a review with a body carries news");
        // And one carrying a comment of its own that stands as no
        // reply is news without a body.
        let mut rooted = review(85, "reviewer", ReviewState::Commented);
        rooted.comments = vec![review_comment(91)];
        let threads = vec![thread(vec![comment(91, "reviewer")])];
        let news = newsworthy_reviews(Some(&baseline), &[rooted], &threads, None);
        assert_eq!(
            news.len(),
            1,
            "a review carrying a root comment carries news"
        );
    }

    /// The baselines collect what the next diff weighs: every comment's
    /// database ID and every review's ID.
    #[test]
    fn the_baselines_collect_the_ids() {
        let threads = vec![thread(vec![comment(1, "a"), comment(2, "b")])];
        assert_eq!(thread_comment_ids(&threads), HashSet::from([1, 2]));
        let reviews = vec![review(80, "a", ReviewState::Approved)];
        assert_eq!(review_ids(&reviews), HashSet::from([80]));
    }
}
