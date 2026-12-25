//! The feedback store: everything the session carries of GitHub's side
//! of the review — the fetched feedback (the pull request's description,
//! its submitted reviews, its review threads), the drafts and composers
//! the reviewer writes over it, the optimistic stands over GitHub's
//! answers, the baselines the poll's news is measured against, and the
//! annotation vocabulary the thread rendering consumes.
//!
//! One store owns the state; the screens and the sheets ask it, never
//! touch its fields. A publish verdict, a poll landing, a posted reply,
//! a withdrawn comment — every flow that rides five files' fields
//! today rides the store's interface instead: the landings re-apply the
//! pending stands in one place, the news diffs weigh one baseline each,
//! and the fetches' in-flight guards stand on one footing apiece.
//!
//! The store holds no GPUI context of its own — it is a plain field of
//! the review screen — and its methods carry no toasts, no caches, no
//! sidebar rebuilds: those are the screen's orchestration around the
//! store's word. What returns from a landing is the store's report —
//! the news worth toasting — and what the screen does with it is the
//! screen's business.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::{
    Entity,
    component::{diff::DiffFile, diff::DiffSide, input::TextareaState},
};
use rediff_core::SplitChunk;
use rediff_core::github::{PullRequestDiscussion, PullRequestReview, ReviewThread, ThreadComment};

use crate::comments::{self, DiffComment, Reviewer};

// ----------------------------------------------------------------------
// The store's shapes
// ----------------------------------------------------------------------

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

/// The inline composer's draft: the range being commented and the box
/// that collects the text. The composer rides the annotation beneath the
/// range's last line — a comment is written where it sits, never in a
/// popup.
pub(super) struct DraftComment {
    pub path: String,
    pub side: DiffSide,
    pub start: usize,
    pub end: usize,
    pub input: Entity<TextareaState>,
}

/// Why a thread rides displaced: the reason tag its pin carries. The
/// verdict rides the placement judgement — [`thread_anchor_resolves`] —
/// extended from the local comments' outdated judgement to the fetched
/// ones: it drives the tag alone, never the counters (resolved only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadPinReason {
    /// The anchor line stands in the split's diff, but between the
    /// rendered change clusters — or the Tests filter sliced its hunk
    /// out of the installed view.
    Gap,
    /// The anchor line moved with a re-split: no chunk of the split
    /// carries it any more.
    Outdated,
    /// The thread is file-level — no line to ride; the pin stands at
    /// the file block's top.
    FileLevel,
}

impl ThreadPinReason {
    /// The tag's word.
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Gap => "gap",
            Self::Outdated => "outdated",
            Self::FileLevel => "file-level",
        }
    }
}

// ----------------------------------------------------------------------
// The store
// ----------------------------------------------------------------------

/// The review screen's feedback store: a plain field of the screen,
/// holding the fetched feedback, the drafts and composers, the
/// optimistic stands, the baselines, and the comments cluster. Every
/// access rides its interface — the snapshots read, the operations
/// write — and the orchestration around it (toasts, caches, the
/// sidebar's rebuild, the fetches' crossings) stays the screen's.
// The bools are the fetched feedback's own footing: each read carries
// its answer, its landed marker, and its in-flight guard — one bool
// apiece, the same shape the review screen's flags ride.
#[expect(clippy::struct_excessive_bools)]
#[derive(Default)]
pub(super) struct FeedbackStore {
    // — The fetched feedback: the description, the reviews, the threads —
    /// The pull request's own page — its description, the two ends it
    /// stands between, and the conversation comments — as the last
    /// fetch or refresh landed it. The Overview sheet reads it.
    discussion: Option<PullRequestDiscussion>,
    /// Whether a description fetch has landed since the session
    /// started — the watcher's refresh reads whether one ever did.
    discussion_fetched: bool,
    /// A description fetch is in flight: a second fetch does not queue
    /// behind it.
    discussion_fetching: bool,
    /// The pull request's submitted reviews — each over the verdict it
    /// carries and the inline comments it rides.
    reviews: Option<Vec<PullRequestReview>>,
    /// Whether a reviews fetch has landed since the session started —
    /// the watcher's refresh reads whether one ever did.
    reviews_fetched: bool,
    /// A reviews fetch is in flight: a second fetch does not queue
    /// behind it.
    reviews_fetching: bool,
    /// The pull request's review threads — GitHub's own grouping of
    /// the request's feedback into resolved-able threads.
    threads: Option<Vec<ReviewThread>>,
    /// A threads fetch is in flight: the poll does not queue behind
    /// it, and a slow API never stacks polls.
    threads_fetching: bool,

    // — The poll's news: the baselines and the reviewer's own footprint —
    /// The comment database IDs the previous threads' answer carried —
    /// the baseline the poll's diff weighs new comments against.
    /// `None` until the first fetch lands: the first answer stands its
    /// baseline silently — what moved before the poll stood up is news
    /// the poll never saw.
    comment_baseline: Option<HashSet<u64>>,
    /// The review IDs the previous reviews' answer carried — the
    /// baseline the poll's diff weighs new reviews against. `None`
    /// until the first landing stands it, silently.
    review_baseline: Option<HashSet<u64>>,
    /// The database IDs of the reviewer's own just-posted replies —
    /// the poll's toasts stay silent on them: the reviewer's own
    /// actions never toast.
    own_comment_ids: HashSet<u64>,

    // — The optimistic stands: what a landing rides over —
    /// The replies the reviewer posted that GitHub has not carried back
    /// yet: each stands optimistic in its thread — a card beneath the
    /// comment it answers — until the fetch brings the real one or the
    /// failure reverts it.
    optimistic_replies: Vec<OptimisticReply>,
    /// The last optimistic reply's sequence number — every new reply
    /// takes the next one, so a landing or a failure finds the reply it
    /// answers for and no neighbour's.
    next_reply_seq: u64,
    /// The comments the reviewer's delete is in flight on: GitHub has
    /// not carried the removal back yet — a poll landing in the window
    /// stands the comments out until the answer lands either way. Keyed
    /// by the comment's database ID.
    pending_deletes: HashSet<u64>,
    /// The comments the reviewer's edit is in flight on: the old body
    /// and the new — a poll landing in the window stands the new body
    /// over, and the failure restores the old. Keyed by the comment's
    /// database ID.
    pending_edits: HashMap<u64, (String, String)>,
    /// A publish just landed and its refetch is owed: a fetch failure
    /// right behind it carries the publish's own word — the
    /// just-published comments are on GitHub; they stand at the next
    /// successful refresh.
    just_published: bool,
    /// The feedback poll's failure streak has toasted its complaint —
    /// the rest of the streak stays quiet until one lands, the
    /// pull-request watcher's own rule.
    feedback_error_toasted: bool,

    // — The comments cluster: the drafts over the diff —
    /// The review's comments: one per diff position, spanning every
    /// chunk of the split — and every change lands on disk in the
    /// review's comments file, so closing the app keeps them and
    /// reopening the same review reads them back. Comments belong to
    /// this review's target alone; they never cross reviews.
    inline_comments: Vec<DiffComment>,
    /// The comments whose covered lines no longer read as they did when
    /// the comment was written — the [`comment_id`](comments::comment_id)s
    /// of the outdated ones. Recomputed whenever the store or the split
    /// changes; the cards, the sidebar rows, and the copy control all
    /// read the verdict from here.
    comment_outdated: HashSet<String>,
    /// The file the comments ride: derived from the repo and the target
    /// when the review starts, written on every change. `None` while the
    /// identity is unknown or the platform has no data directory —
    /// comments then live in memory alone.
    comment_path: Option<PathBuf>,
    /// The open inline composer: at most one position being commented;
    /// the view draws its box beneath that line.
    draft: Option<DraftComment>,

    // — The composers: the reply and the edit, inline and in the sheet —
    /// The open edit composer — the thread comment being edited and
    /// its box, standing beneath the comment it answers. One at a
    /// time, the same footing the reply composer rides.
    edit_draft: Option<ReplyDraft>,
    /// The review sheet's open edit composer — the sheet's own, standing
    /// beside the inline threads', never shared with it: the sheet's
    /// edits are written in the sheet.
    sheet_edit_draft: Option<ReplyDraft>,
    /// The overview sheet's open edit composer — the conversation
    /// comment being edited and its box, standing beside the review
    /// sheet's own, never shared with it: the sheet's edits are
    /// written in the sheet.
    overview_edit_draft: Option<ReplyDraft>,
    /// The open reply composer — the thread comment being answered and
    /// its box. One reply at a time, the same footing the draft
    /// composer rides.
    reply_draft: Option<ReplyDraft>,
    /// The review sheet's open reply composer — the sheet's own draft,
    /// standing beside the inline threads' composer, never shared with
    /// it: the sheet's replies are written in the sheet.
    sheet_reply_draft: Option<ReplyDraft>,
}

impl FeedbackStore {
    // ------------------------------------------------------------------
    // The fetched feedback: snapshots and the fetches' guards
    // ------------------------------------------------------------------

    /// Whether a description fetch has landed since the session
    /// started.
    pub(super) const fn discussion_fetched(&self) -> bool {
        self.discussion_fetched
    }

    /// A description fetch stands up: `false` when one is already in
    /// flight — a second fetch does not queue behind it.
    pub(super) const fn begin_discussion_fetch(&mut self) -> bool {
        if self.discussion_fetching {
            return false;
        }
        self.discussion_fetching = true;
        true
    }

    /// The description fetch's in-flight stand comes down, whatever
    /// the answer was.
    pub(super) const fn end_discussion_fetch(&mut self) {
        self.discussion_fetching = false;
    }

    /// A description fetch is in flight: a second fetch does not queue
    /// behind it — the Overview sheet's spinner reads the stand, and
    /// the watcher's refresh judges on it.
    pub(super) const fn discussion_fetching(&self) -> bool {
        self.discussion_fetching
    }

    /// The pull request's own page as the last landing stood it —
    /// `None` until one lands.
    pub(super) const fn discussion(&self) -> Option<&PullRequestDiscussion> {
        self.discussion.as_ref()
    }

    /// The conversation comment `comment_id` carries' body, from the
    /// discussion — a comment the discussion does not carry stands as
    /// none.
    pub(super) fn conversation_comment_body(&self, comment_id: u64) -> Option<String> {
        self.discussion.as_ref().and_then(|discussion| {
            discussion
                .comments
                .iter()
                .find(|comment| comment.id == comment_id)
                .map(|comment| comment.body.clone())
        })
    }

    /// Rewrite the conversation comment `comment_id` carries' body —
    /// the discussion's own, the overview sheet standing the one text.
    pub(super) fn set_conversation_comment_body(&mut self, comment_id: u64, body: &str) {
        if let Some(discussion) = self.discussion.as_mut() {
            for comment in &mut discussion.comments {
                if comment.id == comment_id {
                    body.clone_into(&mut comment.body);
                }
            }
        }
    }

    /// Withdraw the conversation comment `comment_id` carries from the
    /// discussion — the overview sheet's optimistic removal. Returns
    /// whether the comment stood: one the discussion no longer carries
    /// withdraws nothing.
    pub(super) fn remove_conversation_comment(&mut self, comment_id: u64) -> bool {
        let Some(discussion) = self.discussion.as_mut() else {
            return false;
        };
        let stood = discussion
            .comments
            .iter()
            .any(|comment| comment.id == comment_id);
        if stood {
            discussion
                .comments
                .retain(|comment| comment.id != comment_id);
        }
        stood
    }

    /// A description fetch landed with an answer: the session's state
    /// stands over it, replacing whatever stood before.
    pub(super) fn note_discussion_landed(&mut self, discussion: PullRequestDiscussion) {
        self.discussion = Some(discussion);
        self.discussion_fetched = true;
    }

    /// The pull request's submitted reviews, as the last landing stood
    /// them.
    pub(super) fn reviews(&self) -> Option<&[PullRequestReview]> {
        self.reviews.as_deref()
    }

    /// Whether a reviews fetch has landed since the session started.
    pub(super) const fn reviews_fetched(&self) -> bool {
        self.reviews_fetched
    }

    /// A reviews fetch stands up: `false` when one is already in
    /// flight.
    pub(super) const fn begin_reviews_fetch(&mut self) -> bool {
        if self.reviews_fetching {
            return false;
        }
        self.reviews_fetching = true;
        true
    }

    /// The reviews fetch's in-flight stand comes down, whatever the
    /// answer was.
    pub(super) const fn end_reviews_fetch(&mut self) {
        self.reviews_fetching = false;
    }

    /// A reviews fetch is in flight: a second fetch does not queue
    /// behind it. The fetches' own guards stand the production read;
    /// the tests read the flag to judge the watcher's refresh.
    #[cfg(test)]
    pub(super) const fn reviews_fetching(&self) -> bool {
        self.reviews_fetching
    }

    /// A cached reviews answer stands up at the open — `false` when an
    /// answer already stands: this session's fetch is fresher than the
    /// cache.
    pub(super) fn stand_cached_reviews(&mut self, reviews: Vec<PullRequestReview>) -> bool {
        if self.reviews.is_some() {
            return false;
        }
        self.reviews = Some(reviews);
        true
    }

    /// A reviews fetch landed with an answer: the in-flight stands ride
    /// over it — the sheet's reading of the deletion and the edit alike
    /// — and the reviews stand. The news, the baseline, and the streak
    /// belong to the poll's landing ([`land_polled_reviews`](Self::land_polled_reviews));
    /// the open's fetch and the root's tests ride this quiet path.
    pub(super) fn note_reviews_landed(&mut self, reviews: Vec<PullRequestReview>) {
        let reviews =
            apply_pending_review_stands(reviews, &self.pending_deletes, &self.pending_edits);
        self.reviews = Some(reviews);
        self.reviews_fetched = true;
    }

    /// The poll's reviews landing: the streak clears, the news weighs
    /// the baseline (the reviewer's own reviews and the reply-created
    /// shells standing out), the baseline stands for the next diff, and
    /// the in-flight stands ride over the answer. Returns the news
    /// worth toasting — the screen's business to carry.
    pub(super) fn land_polled_reviews(
        &mut self,
        reviews: Vec<PullRequestReview>,
        my_login: Option<&str>,
    ) -> Vec<PullRequestReview> {
        // A landing clears the failure streak — the same footing the
        // threads' landing rides.
        self.feedback_error_toasted = false;
        let news = newsworthy_reviews(
            self.review_baseline.as_ref(),
            &reviews,
            self.threads.as_deref().unwrap_or_default(),
            my_login,
        );
        self.review_baseline = Some(review_ids(&reviews));
        self.note_reviews_landed(reviews);
        news
    }

    /// The pull request's review threads, as the last landing stood
    /// them.
    pub(super) fn threads(&self) -> Option<&[ReviewThread]> {
        self.threads.as_deref()
    }

    /// A threads fetch stands up: `false` when one is already in
    /// flight — the poll does not queue behind it, and a slow API never
    /// stacks polls.
    pub(super) const fn begin_threads_fetch(&mut self) -> bool {
        if self.threads_fetching {
            return false;
        }
        self.threads_fetching = true;
        true
    }

    /// The threads fetch's in-flight stand comes down, whatever the
    /// answer was.
    pub(super) const fn end_threads_fetch(&mut self) {
        self.threads_fetching = false;
    }

    /// A cached threads answer stands up at the open — `false` when an
    /// answer already stands: this session's fetch is fresher than the
    /// cache.
    pub(super) fn stand_cached_threads(&mut self, threads: Vec<ReviewThread>) -> bool {
        if self.threads.is_some() {
            return false;
        }
        self.threads = Some(threads);
        true
    }

    /// The poll's threads landing: the in-flight stands ride over the
    /// answer — a comment the delete is in flight on stands out, one
    /// the edit is in flight on stands the new body — the streak and
    /// the publish window close with it, the optimistic cards the
    /// answer carries leave with it, the news weighs the baseline, the
    /// baseline stands for the next diff, and the threads stand.
    /// Returns the news worth toasting; the screen caches the stood
    /// threads and carries the news.
    pub(super) fn land_threads(
        &mut self,
        threads: Vec<ReviewThread>,
        my_login: Option<&str>,
    ) -> Vec<ThreadComment> {
        let threads = apply_pending_stands(threads, &self.pending_deletes, &self.pending_edits);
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
            my_login,
            &self.own_comment_ids,
        );
        // The baseline stands for the next diff: every comment this
        // answer carries is known news from here on.
        self.comment_baseline = Some(thread_comment_ids(&threads));
        self.threads = Some(threads);
        news
    }

    // ------------------------------------------------------------------
    // The failure streak and the publish window
    // ------------------------------------------------------------------

    /// A feedback read failed: the word the streak's complaint carries,
    /// or `None` when the streak has already toasted — the rest of the
    /// streak stays quiet until a landing clears it. A failure right
    /// behind a publish carries the publish's own word: the
    /// just-published comments are on GitHub all the same; they stand
    /// at the next successful refresh. The toast itself is the
    /// screen's.
    pub(super) fn feedback_failed(&mut self, err: &str) -> Option<String> {
        if self.feedback_error_toasted {
            return None;
        }
        self.feedback_error_toasted = true;
        Some(if self.just_published {
            // The publish window's first complaint carries the
            // publish's own word.
            self.just_published = false;
            format!(
                "could not refresh the pull request's feedback — the published comments \
                 are on GitHub; they will stand at the next refresh ({err})"
            )
        } else {
            format!("could not refresh the pull request's feedback: {err}")
        })
    }

    /// A publish just landed: the refetch it owes stands up, and a
    /// fetch failure right behind it carries the publish's own word.
    pub(super) const fn note_published(&mut self) {
        self.just_published = true;
    }

    // ------------------------------------------------------------------
    // The optimistic stands: replies, deletions, edits, resolves
    // ------------------------------------------------------------------

    /// The replies the reviewer posted that GitHub has not carried
    /// back yet.
    pub(super) fn optimistic_replies(&self) -> &[OptimisticReply] {
        &self.optimistic_replies
    }

    /// A reply's optimistic card stands up beneath the comment it
    /// answers; returns the reply's sequence number — every reply
    /// takes the next one, so the landing or the failure finds its own
    /// and no neighbour's.
    pub(super) fn begin_reply(&mut self, parent_database_id: u64, body: &str) -> u64 {
        self.next_reply_seq += 1;
        let seq = self.next_reply_seq;
        self.optimistic_replies.push(OptimisticReply {
            seq,
            parent_database_id,
            body: body.to_owned(),
            posted: false,
            comment_id: None,
        });
        seq
    }

    /// The reply landed: its card stands at full strength under the
    /// comment's real ID, and the ID stands against the poll's toasts —
    /// the next fetch sees it and stays silent on it.
    pub(super) fn confirm_reply(&mut self, seq: u64, comment_id: u64) {
        self.own_comment_ids.insert(comment_id);
        if let Some(reply) = self.optimistic_replies.iter_mut().find(|r| r.seq == seq) {
            reply.posted = true;
            reply.comment_id = Some(comment_id);
        }
    }

    /// The reply failed or was lost: its card reverts — GitHub carries
    /// no reply.
    pub(super) fn revert_reply(&mut self, seq: u64) {
        self.optimistic_replies.retain(|reply| reply.seq != seq);
    }

    /// The comments the reviewer's delete is in flight on. The store's
    /// own stands ride the production read; the tests read the set to
    /// judge the withdrawal's stand.
    #[cfg(test)]
    pub(super) const fn pending_deletes(&self) -> &HashSet<u64> {
        &self.pending_deletes
    }

    /// A deletion stands up: the comment leaves every store that
    /// carries it at once — the threads' and the reviews' alike — a
    /// thread emptied by it standing no more, and the posted optimistic
    /// card standing in for it leaving with it; the in-flight stand
    /// keeps a poll landing in the window from standing it back out.
    pub(super) fn begin_delete(&mut self, database_id: u64) {
        self.withdraw_comment(database_id);
        self.pending_deletes.insert(database_id);
    }

    /// The deletion's in-flight stand ends with the answer either way:
    /// the removal stands, or the refetch restores.
    pub(super) fn end_delete(&mut self, database_id: u64) {
        self.pending_deletes.remove(&database_id);
    }

    /// An edit stands up: the new body stands over the comment in every
    /// store that carries it at once, the old body standing against the
    /// refusal's restore, and the in-flight stand keeps a poll landing
    /// in the window from standing the old body back over.
    pub(super) fn begin_edit(&mut self, database_id: u64, old_body: String, new_body: String) {
        self.set_comment_body(database_id, &new_body);
        self.pending_edits.insert(database_id, (old_body, new_body));
    }

    /// The edit's in-flight stand ends with the answer: returns the
    /// stands' bodies — the refusal and the loss restore the old, the
    /// success lets GitHub carry the new as its own.
    pub(super) fn end_edit(&mut self, database_id: u64) -> Option<(String, String)> {
        self.pending_edits.remove(&database_id)
    }

    /// The comment `database_id` carries' body, from the stores that
    /// carry it — the threads' first, the reviews' beside it. A comment
    /// no store carries stands as none.
    pub(super) fn comment_body(&self, database_id: u64) -> Option<String> {
        if let Some(threads) = self.threads.as_ref() {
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
        if let Some(reviews) = self.reviews.as_ref() {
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
    pub(super) fn set_comment_body(&mut self, database_id: u64, body: &str) {
        if let Some(threads) = self.threads.as_mut() {
            for thread in threads {
                for comment in &mut thread.comments {
                    if comment.database_id == database_id {
                        body.clone_into(&mut comment.body);
                    }
                }
            }
        }
        if let Some(reviews) = self.reviews.as_mut() {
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
        if let Some(threads) = self.threads.as_mut() {
            for thread in threads.iter_mut() {
                thread
                    .comments
                    .retain(|comment| comment.database_id != database_id);
            }
            threads.retain(|thread| !thread.comments.is_empty());
        }
        if let Some(reviews) = self.reviews.as_mut() {
            for review in reviews.iter_mut() {
                review.comments.retain(|comment| comment.id != database_id);
            }
        }
        self.optimistic_replies
            .retain(|reply| reply.comment_id != Some(database_id));
    }

    /// Set the thread `thread_id` carries resolved or unresolved — the
    /// whole thread stands or falls together. The optimistic flip and
    /// its revert ride the same call: the refusal stands the thread the
    /// way GitHub does. Returns whether the thread stands — a thread
    /// the store does not carry flips nothing.
    pub(super) fn flip_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> bool {
        if let Some(threads) = self.threads.as_mut()
            && let Some(thread) = threads
                .iter_mut()
                .find(|thread| thread.node_id == thread_id)
        {
            thread.resolved = resolved;
            return true;
        }
        false
    }

    // ------------------------------------------------------------------
    // The composers: the reply and the edit, inline and in the sheet
    // ------------------------------------------------------------------

    /// The open reply composer, if any.
    pub(super) const fn reply_draft(&self) -> Option<&ReplyDraft> {
        self.reply_draft.as_ref()
    }

    /// The reply composer stands beneath the comment `database_id`
    /// carries: a composer standing elsewhere is replaced — one reply
    /// at a time.
    pub(super) fn open_reply_draft(
        &mut self,
        parent_database_id: u64,
        input: Entity<TextareaState>,
    ) {
        self.reply_draft = Some(ReplyDraft {
            parent_database_id,
            input,
        });
    }

    /// Discard the open reply composer without posting.
    pub(super) fn close_reply_draft(&mut self) {
        self.reply_draft = None;
    }

    /// Take the open reply composer — the save rides it: the composer
    /// closes either way, the optimistic card standing in its place.
    pub(super) const fn take_reply_draft(&mut self) -> Option<ReplyDraft> {
        self.reply_draft.take()
    }

    /// The open edit composer, if any.
    pub(super) const fn edit_draft(&self) -> Option<&ReplyDraft> {
        self.edit_draft.as_ref()
    }

    /// The edit composer stands beneath the comment `database_id`
    /// carries.
    pub(super) fn open_edit_draft(
        &mut self,
        parent_database_id: u64,
        input: Entity<TextareaState>,
    ) {
        self.edit_draft = Some(ReplyDraft {
            parent_database_id,
            input,
        });
    }

    /// Discard the open edit composer without saving.
    pub(super) fn close_edit_draft(&mut self) {
        self.edit_draft = None;
    }

    /// Take the open edit composer — the save rides it: the composer
    /// closes either way.
    pub(super) const fn take_edit_draft(&mut self) -> Option<ReplyDraft> {
        self.edit_draft.take()
    }

    /// The review sheet's open reply composer, if any — the sheet's
    /// own, standing beside the inline threads', never shared with it.
    pub(super) const fn sheet_reply_draft(&self) -> Option<&ReplyDraft> {
        self.sheet_reply_draft.as_ref()
    }

    /// The sheet's reply composer stands beneath the comment
    /// `database_id` carries.
    pub(super) fn open_sheet_reply_draft(
        &mut self,
        parent_database_id: u64,
        input: Entity<TextareaState>,
    ) {
        self.sheet_reply_draft = Some(ReplyDraft {
            parent_database_id,
            input,
        });
    }

    /// Discard the sheet's open reply composer without posting.
    pub(super) fn close_sheet_reply_draft(&mut self) {
        self.sheet_reply_draft = None;
    }

    /// Take the sheet's open reply composer — its save rides it.
    pub(super) const fn take_sheet_reply_draft(&mut self) -> Option<ReplyDraft> {
        self.sheet_reply_draft.take()
    }

    /// The review sheet's open edit composer, if any — the sheet's
    /// own, standing beside the inline threads', never shared with it.
    pub(super) const fn sheet_edit_draft(&self) -> Option<&ReplyDraft> {
        self.sheet_edit_draft.as_ref()
    }

    /// The sheet's edit composer stands beneath the comment
    /// `database_id` carries.
    pub(super) fn open_sheet_edit_draft(
        &mut self,
        parent_database_id: u64,
        input: Entity<TextareaState>,
    ) {
        self.sheet_edit_draft = Some(ReplyDraft {
            parent_database_id,
            input,
        });
    }

    /// Discard the sheet's open edit composer without saving.
    pub(super) fn close_sheet_edit_draft(&mut self) {
        self.sheet_edit_draft = None;
    }

    /// Take the sheet's open edit composer — its save rides it.
    pub(super) const fn take_sheet_edit_draft(&mut self) -> Option<ReplyDraft> {
        self.sheet_edit_draft.take()
    }

    /// The overview sheet's open edit composer, if any — the sheet's
    /// own, standing beside the review sheet's, never shared with it.
    pub(super) const fn overview_edit_draft(&self) -> Option<&ReplyDraft> {
        self.overview_edit_draft.as_ref()
    }

    /// The sheet's edit composer stands beneath the conversation
    /// comment `comment_id` carries.
    pub(super) fn open_overview_edit_draft(
        &mut self,
        comment_id: u64,
        input: Entity<TextareaState>,
    ) {
        self.overview_edit_draft = Some(ReplyDraft {
            parent_database_id: comment_id,
            input,
        });
    }

    /// Discard the sheet's open edit composer without saving.
    pub(super) fn close_overview_edit_draft(&mut self) {
        self.overview_edit_draft = None;
    }

    /// Take the sheet's open edit composer — its save rides it.
    pub(super) const fn take_overview_edit_draft(&mut self) -> Option<ReplyDraft> {
        self.overview_edit_draft.take()
    }

    // ------------------------------------------------------------------
    // The comments cluster: the drafts over the diff
    // ------------------------------------------------------------------

    /// The review's comments — every draft over the split's diff.
    pub(super) fn comments(&self) -> &[DiffComment] {
        &self.inline_comments
    }

    /// The comment covering a diff range, if any: the composer pre-fills
    /// from it, and the card renders its text.
    pub(super) fn comment_at(
        &self,
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
    ) -> Option<&DiffComment> {
        self.inline_comments
            .iter()
            .find(|comment| comment.covers(path, side, start, end))
    }

    /// Whether a comment is outdated: its covered lines no longer read
    /// as they did when it was written.
    pub(super) fn is_comment_outdated(&self, comment: &DiffComment) -> bool {
        self.comment_outdated.contains(&comments::comment_id(
            &comment.path,
            comment.side,
            comment.start,
            comment.end,
        ))
    }

    /// The outdated verdicts' set: the [`comment_id`](comments::comment_id)s
    /// of the comments whose covered lines no longer read as they did
    /// when they were written. The render rides a snapshot of it.
    pub(super) const fn comment_outdated(&self) -> &HashSet<String> {
        &self.comment_outdated
    }

    /// Save the comment over a diff range: the store's entry for it is
    /// replaced, a new one pushed; an empty text removes it. A written
    /// comment stamps the lines' current content as it stands — the
    /// baseline its outdated verdict is judged against later — and the
    /// reviewer's face: the author name and avatar the session's
    /// identity carries. The store spans every chunk of the split —
    /// switching chunks keeps it, and each chunk's view renders the
    /// comments its lines carry.
    ///
    /// Every comment the store carries is a draft: GitHub carries none
    /// of them until a publish lands, so a removal simply loses the
    /// comment — there is nothing on GitHub for it to take with it.
    // The write's own shape: the range, the text, and the split and
    // identity the write-time stamp rides — a params struct would only
    // rename them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn save_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        text: &str,
        chunks: Option<&[SplitChunk]>,
        reviewer: &Reviewer,
    ) {
        let text = text.trim().to_owned();
        match self
            .inline_comments
            .iter()
            .position(|comment| comment.covers(&path, side, start, end))
        {
            Some(ix) if text.is_empty() => {
                // The comment goes — the store simply loses it.
                self.inline_comments.remove(ix);
            }
            Some(ix) => self.inline_comments[ix].text = text,
            None if !text.is_empty() => {
                // The lines' content at write time: resolved from the
                // split's raw diffs, the same source the verdict reads.
                // Unresolvable (no split yet) stamps empty — the next
                // refresh judges it then.
                let line_content = chunks
                    .and_then(|chunks| resolve_comment_content(chunks, &path, side, start, end))
                    .unwrap_or_default();
                self.inline_comments.push(DiffComment {
                    path,
                    side,
                    start,
                    end,
                    text,
                    line_content,
                    // The reviewer's face at write time — the name and
                    // the avatar the session's identity carries. The
                    // comment is a draft: GitHub does not carry it yet.
                    author: reviewer.display_name(),
                    avatar_url: reviewer.avatar(),
                });
            }
            None => {}
        }
    }

    /// Recompute the outdated verdicts over the whole store: each
    /// comment's stored line content against the split's current
    /// content at its range. A comment whose lines no longer resolve —
    /// the file left the split, the lines moved — is outdated; so is
    /// one whose lines read differently.
    ///
    /// A no-op until the split lands: comments load before the first
    /// result, and there is nothing to judge them against yet — the
    /// outcome refreshes them the moment the chunks arrive.
    pub(super) fn refresh_comment_outdated(&mut self, chunks: &[SplitChunk]) {
        let outdated = self
            .inline_comments
            .iter()
            .filter(|comment| {
                let current = resolve_comment_content(
                    chunks,
                    &comment.path,
                    comment.side,
                    comment.start,
                    comment.end,
                );
                // Unresolved or different content: the line the comment
                // sat on is no longer the line it spoke to.
                current.as_deref() != Some(comment.line_content.as_str())
            })
            .map(|comment| {
                comments::comment_id(&comment.path, comment.side, comment.start, comment.end)
            })
            .collect();
        self.comment_outdated = outdated;
    }

    /// Remove the comments whose identities stand in `ids` from the
    /// store — the publish just landed carrying exactly those, so they
    /// leave by their very identity: a comment written mid-flight is
    /// never swept along, and the store keeps only what is new after
    /// the publish.
    pub(super) fn remove_comments(&mut self, ids: &[String]) {
        self.inline_comments.retain(|comment| {
            !ids.contains(&comments::comment_id(
                &comment.path,
                comment.side,
                comment.start,
                comment.end,
            ))
        });
    }

    /// The file the comments ride, if the identity is known and the
    /// platform has a data directory.
    pub(super) fn comment_path(&self) -> Option<&Path> {
        self.comment_path.as_deref()
    }

    /// Note the review's comments file and read it into the store: the
    /// file derives from the repo and the target, so reopening the same
    /// review reads the same comments — this review's alone. The path
    /// already standing reads nothing again; between loads the
    /// in-memory store is authoritative.
    pub(super) fn note_comment_path(&mut self, path: PathBuf) {
        if self.comment_path.as_deref() == Some(path.as_path()) {
            return;
        }
        self.comment_path = Some(path);
        self.read_stored_comments();
    }

    /// Read the file at the store's comment path into the store — the
    /// open's read, stood again over whatever the memory carries. A
    /// path never noted stands nothing to read.
    pub(super) fn read_stored_comments(&mut self) {
        let Some(path) = self.comment_path.clone() else {
            return;
        };
        self.inline_comments = comments::load(&path);
    }

    // ------------------------------------------------------------------
    // The inline composer's draft
    // ------------------------------------------------------------------

    /// The open inline composer, if any: at most one position being
    /// commented.
    pub(super) const fn draft(&self) -> Option<&DraftComment> {
        self.draft.as_ref()
    }

    /// The inline composer stands over the diff range the draft carries:
    /// a draft standing elsewhere is replaced.
    pub(super) fn open_draft(&mut self, draft: DraftComment) {
        self.draft = Some(draft);
    }

    /// Discard the open inline composer without saving.
    pub(super) fn close_draft(&mut self) {
        self.draft = None;
    }

    /// Take the open inline composer — the save rides it: the composer
    /// closes either way.
    pub(super) const fn take_draft(&mut self) -> Option<DraftComment> {
        self.draft.take()
    }
}

// ----------------------------------------------------------------------
// The annotation vocabulary: the ids and the placement judgement
// ----------------------------------------------------------------------

/// The annotation ID a thread's card rides: `thread-{node_id}` for a
/// line-anchored thread — inline or pinned — and `thread-file-{node_id}`
/// for a file-level one. The prefixes never cross the comment cards'
/// (`comment-…`) or each other's.
pub(super) fn thread_line_annotation_id(node_id: &str) -> String {
    format!("thread-{node_id}")
}

pub(super) fn thread_file_annotation_id(node_id: &str) -> String {
    format!("thread-file-{node_id}")
}

pub(super) fn is_file_thread_annotation(id: &str) -> bool {
    id.starts_with("thread-file-")
}

pub(super) fn is_line_thread_annotation(id: &str) -> bool {
    id.starts_with("thread-") && !is_file_thread_annotation(id)
}

/// Whether the split's raw diffs carry the anchor line — the judgement
/// the local comments' outdated verdict rides, extended to the fetched
/// ones. A line no chunk carries moved with a re-split; a line a chunk
/// carries but the installed view does not render stands between its
/// change clusters (or the Tests filter sliced its hunk out).
pub(super) fn thread_anchor_resolves(
    chunks: &[SplitChunk],
    path: &str,
    side: DiffSide,
    line: usize,
) -> bool {
    for chunk in chunks {
        // The cheap pre-filter: a chunk that never mentions the path
        // cannot carry its file — skip the parse.
        if !chunk.diff.contains(path) {
            continue;
        }
        let Ok(files) = DiffFile::parse(&chunk.diff) else {
            continue;
        };
        let Some(file) = files.iter().find(|file| file.path().as_str() == path) else {
            continue;
        };
        if file
            .source_lines()
            .any(|(position, _)| position.side() == side && position.line() == line)
        {
            return true;
        }
    }
    false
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

// ----------------------------------------------------------------------
// The jump's patch judgement
// ----------------------------------------------------------------------

/// Whether `diff` marks one of `start..=end` on `side` as one of its own
/// changes — an added line on the modified side, a deleted one on the
/// original — in the section for `path`. The patch that owns a change
/// marks it; the patches that merely render the line as context (a file
/// scattered over several patches renders whole in each) do not. Pure
/// text surgery over the unified-diff shape: the `@@` header seeds the
/// two line counters, a context line advances both, a `-` the original
/// and a `+` the modified.
pub(super) fn marks_change(
    diff: &str,
    path: &str,
    side: DiffSide,
    start: usize,
    end: usize,
) -> bool {
    let mut in_section = false;
    let mut old_line = 0;
    let mut new_line = 0;
    for raw in diff.lines() {
        if let Some(header) = raw.strip_prefix("diff --git ") {
            in_section = header.contains(path);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("@@ ") {
            // `@@ -old_start[,old_count] +new_start[,new_count] @@`
            let mut parts = rest.split(' ');
            if let Some(o) = parts.next().and_then(|p| p.strip_prefix('-')) {
                old_line = o
                    .split(',')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
            if let Some(n) = parts.next().and_then(|p| p.strip_prefix('+')) {
                new_line = n
                    .split(',')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
            continue;
        }
        if raw.starts_with('\\') {
            // `\ No newline at end of file` — no line of its own.
            continue;
        }
        match raw.bytes().next() {
            Some(b' ') => {
                // Context: a line of both sides, a change on neither.
                old_line += 1;
                new_line += 1;
            }
            Some(b'-') => {
                if side == DiffSide::Original && (start..=end).contains(&old_line) {
                    return true;
                }
                old_line += 1;
            }
            Some(b'+') => {
                if side == DiffSide::Modified && (start..=end).contains(&new_line) {
                    return true;
                }
                new_line += 1;
            }
            _ => {}
        }
    }
    false
}

/// The current content of the lines a comment covers, resolved from
/// the split's raw chunk diffs: the first chunk carrying the file
/// whose lines on the comment's side span the range completely wins,
/// and its lines — each without its ending — join into the string
/// [`comments::lines_content`] compares against. `None` when no
/// chunk carries the whole range: the file left the split, or the
/// lines moved past it.
///
/// The raw chunk diffs are the source, not the installed view: the
/// Tests filter slices hunks out of the install without touching a
/// line's content, and a comment must keep its verdict across chunk
/// switches and filter changes alike.
pub(super) fn resolve_comment_content(
    chunks: &[SplitChunk],
    path: &str,
    side: DiffSide,
    start: usize,
    end: usize,
) -> Option<String> {
    for chunk in chunks {
        // The cheap pre-filter: a chunk that never mentions the path
        // cannot carry its file — skip the parse.
        if !chunk.diff.contains(path) {
            continue;
        }
        let Ok(files) = DiffFile::parse(&chunk.diff) else {
            continue;
        };
        let Some(file) = files.iter().find(|file| file.path().as_str() == path) else {
            continue;
        };
        let wanted = (start..=end).collect::<Vec<_>>();
        let mut content: Vec<String> = Vec::new();
        for (position, text) in file.source_lines() {
            if position.side() == side && wanted.contains(&position.line()) {
                content.push(text.to_string());
            }
        }
        // Every line of the range must resolve on this chunk's
        // rendering — a partial hit is another chunk's business.
        if content.len() == wanted.len() {
            return Some(comments::lines_content(content));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk_display;
    use rediff_core::github::{ReviewCommentSide, ReviewState};

    /// A chunk carrying the hunk around line 10 — the shape the split
    /// produces: lines 3 through 17 render, line 10 changed to TEN.
    fn chunk_with_ten() -> SplitChunk {
        SplitChunk {
            title: "chunk 0".to_owned(),
            diff: chunk_display::fixtures::chunk_patch(10, "TEN"),
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
            hunk_ids: vec![0],
            test_hunks: Vec::new(),
        }
    }

    /// The anchor judgement — the outdated verdict extended to the
    /// fetched comments: a line the split's chunks carry resolves; a
    /// line beyond them moved with a re-split and does not.
    #[test]
    fn the_anchor_judgement_weighs_the_chunks() {
        let chunks = [chunk_with_ten()];
        assert!(
            thread_anchor_resolves(&chunks, "f.txt", DiffSide::Modified, 10),
            "the changed line resolves"
        );
        assert!(
            thread_anchor_resolves(&chunks, "f.txt", DiffSide::Original, 10),
            "the original side's line resolves too"
        );
        assert!(
            thread_anchor_resolves(&chunks, "f.txt", DiffSide::Modified, 3),
            "a context line of the hunk resolves"
        );
        assert!(
            !thread_anchor_resolves(&chunks, "f.txt", DiffSide::Modified, 50),
            "a line beyond the chunk does not resolve"
        );
        assert!(
            !thread_anchor_resolves(&chunks, "other.txt", DiffSide::Modified, 10),
            "a file no chunk carries does not resolve"
        );
        assert!(
            !thread_anchor_resolves(&[], "f.txt", DiffSide::Modified, 10),
            "no chunks at all resolves nothing"
        );
    }

    /// The thread's annotation ids stand apart from the comment cards'
    /// and from each other's: a file-level thread's never reads as a
    /// line-anchored one's, and neither ever crosses a comment's.
    #[test]
    fn the_thread_annotation_ids_stand_apart() {
        assert!(is_line_thread_annotation("thread-PRRT_123"));
        assert!(!is_file_thread_annotation("thread-PRRT_123"));
        assert!(is_file_thread_annotation("thread-file-PRRT_123"));
        assert!(!is_line_thread_annotation("thread-file-PRRT_123"));
        assert!(!is_line_thread_annotation("comment-f.txt-modified-10-10"));
        assert!(!is_file_thread_annotation("comment-f.txt-modified-10-10"));
        assert_eq!(thread_line_annotation_id("PRRT_123"), "thread-PRRT_123");
        assert_eq!(
            thread_file_annotation_id("PRRT_123"),
            "thread-file-PRRT_123"
        );
    }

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

    // ------------------------------------------------------------------
    // The jump's patch judgement — direct tests
    // ------------------------------------------------------------------

    /// A unified diff over one file: the `@@` header seeds the line
    /// counters, the lines follow.
    fn diff(body: &str) -> String {
        format!("diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n{body}")
    }

    /// The patch that owns a change marks it: a deleted line on the
    /// original side, an added one on the modified — each at its own
    /// side's line number; the lines past the change stand unmarked.
    #[test]
    fn the_owning_patch_marks_its_change() {
        let d = diff(" context\n-added\n+inserted\n context");
        assert!(
            marks_change(&d, "f.txt", DiffSide::Original, 2, 2),
            "the deleted line is marked on the original side"
        );
        assert!(
            marks_change(&d, "f.txt", DiffSide::Modified, 2, 2),
            "the inserted line is marked on the modified side"
        );
        assert!(
            !marks_change(&d, "f.txt", DiffSide::Modified, 3, 3),
            "the line past the change stands unmarked"
        );
    }

    /// A patch merely rendering the line as context marks nothing: a
    /// file scattered over several patches renders whole in each, and
    /// only the patch whose own edits mark the line owns it.
    #[test]
    fn a_context_line_marks_no_change() {
        let d = diff(" context\n more context\n yet more");
        assert!(
            !marks_change(&d, "f.txt", DiffSide::Modified, 1, 3),
            "context marks no change on either side"
        );
        assert!(!marks_change(&d, "f.txt", DiffSide::Original, 1, 3));
    }

    /// The judgement keys on the file: another file's section — the
    /// `diff --git` header's own — stands out of this path's verdict,
    /// and that file's section marks its own change.
    #[test]
    fn another_files_change_marks_nothing() {
        let d = format!(
            "{}\ndiff --git a/g.txt b/g.txt\n--- a/g.txt\n+++ b/g.txt\n@@ -1,2 +1,3 @@\n context\n+added\n more",
            diff(" context")
        );
        assert!(
            !marks_change(&d, "f.txt", DiffSide::Modified, 1, 2),
            "f.txt's section carries no change of its own"
        );
        assert!(
            marks_change(&d, "g.txt", DiffSide::Modified, 2, 2),
            "g.txt's own section marks its own added line"
        );
    }

    /// The range weighs every line it covers: a range straddling the
    /// change is marked by it; a line the patch never reaches is not.
    #[test]
    fn the_range_weighs_every_line_it_covers() {
        let d = diff(" one\n two\n-added\n+inserted\n five");
        assert!(
            marks_change(&d, "f.txt", DiffSide::Modified, 1, 4),
            "the range covers the inserted line"
        );
        assert!(
            !marks_change(&d, "f.txt", DiffSide::Modified, 5, 6),
            "the lines past the change stand unmarked"
        );
    }

    /// The no-newline marker carries no line of its own: it neither
    /// shifts the counters nor marks a change.
    #[test]
    fn the_no_newline_marker_carries_no_line() {
        let d = format!("{}\n\\ No newline at end of file", diff(" context\n-added"));
        assert!(marks_change(&d, "f.txt", DiffSide::Original, 2, 2));
    }
}
