//! The review screen's GitHub feedback side: the review threads'
//! fetch, the poll that keeps them current while the page is open, the
//! toasts new comments and reviews raise, and the answers the threads
//! carry — replies posted immediately, resolves stood natively.
//!
//! The state itself lives in the [`feedback store`](super::feedback):
//! this file is the screen's orchestration around it — the fetches'
//! crossings, the caches' writes, the sidebar's rebuild, and the
//! toasts' word. The stands the landings ride over, the baselines the
//! news weighs, and the optimistic cards' keep-or-leave all belong to
//! the store; what comes back from a landing is the store's report —
//! the news worth toasting — and this file carries it.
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

use gpui_kit::{
    AppContext as _, Context, Focusable as _, WeakEntity, Window,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        diff::DiffSide,
        notification::Notification,
    },
};
use rediff_core::github::{PullRequestReview, ReviewCommentSide, ThreadComment};

use crate::{app::Toast, cache, entity, worker};

use super::{CommentInput, ReviewScreen};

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
        // An answer already standing outranks the cache: this session's
        // fetch is fresher than the last one stored.
        if self.feedback.threads().is_some() {
            return;
        }
        if let Some(threads) = cache::threads::lookup(dir, &self.repo_root, number)
            && self.feedback.stand_cached_threads(threads)
        {
            tracing::debug!(
                "the threads cache stood up for pull request #{number} — this session's fetch replaces it when it lands"
            );
            self.rebuild_sidebar_rows(cx);
        } else {
            tracing::debug!(
                "the threads cache holds nothing for pull request #{number} — the first fetch stands them up"
            );
        }
    }

    /// The refetch a publish owes: the just-published comments reappear
    /// as GitHub threads with ~zero gap — the threads and the reviews
    /// both re-read at once. The store's publish window stands behind
    /// the call: a refetch that fails right behind the publish carries
    /// the publish's own word — the comments are on GitHub; they stand
    /// at the next successful refresh.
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
    /// threads, the reviews beside them, and the head's checks and
    /// runs awaiting approval — when a pull-request review stands. A
    /// fetch in flight speaks for itself — every read guards its own
    /// footing: the replies must not interleave, and a slow API must
    /// not queue polls behind it. The tick rides quiet: a background
    /// read carries no status-bar entry.
    pub(super) fn feedback_tick(&mut self, cx: &mut Context<Self>) {
        // A target that is no pull request has no feedback to read.
        if !self.is_pr_review() {
            return;
        }
        self.fetch_threads(cx);
        self.fetch_reviews_quiet(cx);
        self.fetch_checks_quiet(cx);
    }

    /// The threads' fetch: the worker reads the pull request's review
    /// threads and the answer stands up — the cache stores it for the
    /// next open, the baseline diffs it, and the toasts ride. Quiet by
    /// design: a background read carries no status-bar entry, and its
    /// failure toasts the streak's first complaint only. A read already
    /// in flight is not queued behind. The open's first fetch rides it
    /// from [`start`](super::ReviewScreen::start), the poll
    /// from [`feedback_tick`](Self::feedback_tick), and the publish's
    /// refetch from [`refetch_after_publish`](Self::refetch_after_publish).
    pub(super) fn fetch_threads(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if !self.feedback.begin_threads_fetch() {
            return;
        }
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchReviewThreads {
            repo,
            number,
            reply: tx,
        }) {
            self.feedback.end_threads_fetch();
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
                    screen.feedback.end_threads_fetch();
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

    /// A threads fetch landed with an answer: the store's landing rides
    /// the in-flight stands over it and reports the news; the cache
    /// stores the stood answer for the next open, the sidebar's
    /// counters rebuild over the fresh resolution index, and the news
    /// toasts ride.
    fn on_threads_landed(
        &mut self,
        threads: Vec<rediff_core::github::ReviewThread>,
        cx: &mut Context<Self>,
    ) {
        let news = self
            .feedback
            .land_threads(threads, self.reviewer.login.as_deref());
        // The cache stands the stood answer: the in-flight stands ride
        // over it, so the next open reads what this session renders.
        if let Some(number) = self.pr_number()
            && let Some(threads) = self.feedback.threads()
        {
            cache::threads::store(
                cache::threads::default_dir().as_deref(),
                &self.repo_root,
                number,
                threads,
            );
            tracing::debug!(
                "the threads cache stands the fresh answer for pull request #{number} — the next open renders it at once"
            );
        }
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
        if !self.feedback.begin_reviews_fetch() {
            return;
        }
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequestReviews {
            repo,
            number,
            reply: tx,
        }) {
            self.feedback.end_reviews_fetch();
            return;
        }
        // The fetch stands under way: the page renders with it.
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.feedback.end_reviews_fetch();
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
    /// the raw answer, the store's landing rides the in-flight stands
    /// over it and reports the news — newly submitted reviews toast
    /// with their author and verdict.
    fn on_reviews_polled(&mut self, reviews: Vec<PullRequestReview>, cx: &mut Context<Self>) {
        if let Some(number) = self.pr_number() {
            cache::reviews::store(
                cache::reviews::default_dir().as_deref(),
                &self.repo_root,
                number,
                &reviews,
            );
        }
        let news = self
            .feedback
            .land_polled_reviews(reviews, self.reviewer.login.as_deref());
        self.rebuild_sidebar_rows(cx);
        for review in &news {
            self.toast_new_review(review, cx);
        }
        cx.notify();
    }

    /// A feedback read failed: the previous data stands — the cache
    /// keeps it between sessions, the standing answer keeps rendering —
    /// and the streak's first complaint toasts; the rest of the streak
    /// stays quiet until a landing clears it. The store carries the
    /// streak's word and the publish window's; the toast is this
    /// file's.
    fn on_feedback_failed(&mut self, err: &str, cx: &mut Context<Self>) {
        tracing::warn!("the review feedback poll failed: {err}");
        if let Some(message) = self.feedback.feedback_failed(err) {
            crate::app::toast(self.weak.as_ref(), Toast::Error, message, cx);
        }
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
    /// the reply lands immediately: the store stands the optimistic
    /// card up beneath the comment it answers at once, at full strength
    /// once GitHub confirms the post and reverted on the failure, which
    /// toasts the API's complaint. The answer's new comment ID stands
    /// against the poll's toasts, so the reply never toasts itself
    /// back; the posted card leaves with the fetch that brings the real
    /// reply.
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
        let seq = self.feedback.begin_reply(database_id, &body);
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
            self.feedback.revert_reply(seq);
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
                            screen.feedback.confirm_reply(seq, id);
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
                            screen.feedback.revert_reply(seq);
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
                            screen.feedback.revert_reply(seq);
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
    /// store's removal stands optimistic at once — the comment leaves
    /// every store that carries it, and the in-flight stand keeps the
    /// poll's landing from standing it back out — and the refusal
    /// reverts it through the refetch, toasting the API's complaint in
    /// as many words. The posted optimistic card standing in for the
    /// comment withdraws alike: the withdrawal keys on the comment's ID
    /// either way.
    pub(super) fn delete_thread_comment(&mut self, database_id: u64, cx: &mut Context<Self>) {
        if self.pr_number().is_none() {
            return;
        }
        // The optimistic removal and the in-flight stand stand up in
        // one call — the comment leaves the stores at once.
        self.feedback.begin_delete(database_id);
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
            self.feedback.end_delete(database_id);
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
                    screen.feedback.end_delete(database_id);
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
        let weak = self.weak_self.clone();
        let input = cx.new(|cx| CommentInput::new(window, cx, "Write a comment…", weak));
        input.update(cx, |input, cx| {
            input.set_value(body, window, cx);
        });
        input.focus_handle(cx).focus(window, cx);
        self.feedback.open_edit_draft(database_id, input);
        cx.notify();
    }

    /// Discard the open edit composer without saving.
    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_edit_draft();
        cx.notify();
    }

    /// Save the open edit composer: the box's text rewrites the comment
    /// it stands beneath — the composer closes either way, the new body
    /// standing over the comment at once, and the refusal restoring the
    /// old, toasting the API's complaint in as many words.
    pub(super) fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_edit_draft() else {
            return;
        };
        let body = draft.input.read(cx).value(cx).trim().to_owned();
        cx.notify();
        if body.is_empty() {
            // Nothing to edit with: the composer simply closes.
            return;
        }
        self.update_thread_comment(draft.parent_database_id, body, cx);
    }

    /// Rewrite the comment `database_id` carries: the store stands the
    /// new body over it in every store that carries it at once, the old
    /// body standing against the refusal's restore — and the poll's
    /// landing in the window stands the new body over until the answer
    /// lands. The sheet's save rides it alike: one text, every store.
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
        let Some(old_body) = self.feedback.comment_body(database_id) else {
            return;
        };
        if old_body == new_body {
            // Nothing changed: the comment stands as it is.
            return;
        }
        self.feedback
            .begin_edit(database_id, old_body, new_body.clone());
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
            if let Some((old, _)) = self.feedback.end_edit(database_id) {
                self.feedback.set_comment_body(database_id, &old);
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
                    let restored = screen.feedback.end_edit(database_id);
                    match outcome {
                        Some(worker::Outcome::CommentUpdated(Ok(()))) => {
                            // The edit is on GitHub: the next fetch
                            // carries the new body as its own.
                        }
                        Some(worker::Outcome::CommentUpdated(Err(err))) => {
                            // The refusal reverts the body and toasts its
                            // complaint.
                            if let Some((old, _)) = restored {
                                screen.feedback.set_comment_body(database_id, &old);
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
                                screen.feedback.set_comment_body(database_id, &old);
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
        // The optimistic flip: the thread stands the new way at once —
        // a thread the store does not carry flips nothing.
        if !self.feedback.flip_thread_resolved(&thread_id, resolved) {
            return;
        }
        cx.notify();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::ResolveThread {
            thread_id: thread_id.clone(),
            resolved,
            reply: tx,
        }) {
            // The worker is gone: the flip reverts with the toast.
            self.feedback.flip_thread_resolved(&thread_id, !resolved);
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
                        screen.feedback.flip_thread_resolved(&thread_id, !resolved);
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
        let weak = self.weak_self.clone();
        let input = cx.new(|cx| CommentInput::new(window, cx, "Write a reply…", weak));
        input.focus_handle(cx).focus(window, cx);
        self.feedback.open_reply_draft(database_id, input);
        cx.notify();
    }

    /// Discard the open reply composer without posting.
    pub(super) fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_reply_draft();
        cx.notify();
    }

    /// Save the open reply composer: the box's text posts as a reply
    /// under the comment it stands beneath — the composer closes either
    /// way, the optimistic card standing in its place.
    pub(super) fn save_reply(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_reply_draft() else {
            return;
        };
        let body = draft.input.read(cx).value(cx).trim().to_owned();
        cx.notify();
        if body.is_empty() {
            // Nothing to post: the composer simply closes.
            return;
        }
        self.reply_to_thread_comment(draft.parent_database_id, body, cx);
    }
}
