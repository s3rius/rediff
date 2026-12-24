//! The pull request's reviews — their fetch from GitHub (each submitted
//! review over the verdict it carries and the inline comments it
//! rides), the standing answers, and the refresh the root's PR watcher
//! raises. These are the reviews reviewers submitted on the request —
//! approvals, requests for changes — not the reviewer's own comments:
//! those live in [`crate::comments`] and [`super::comments`], and
//! publish through [`super::github`].
//!
//! The fetch stands up on the session's start, beside the description's:
//! the cached answer — the last fetched reviews,
//! [`crate::reviews_cache`]'s — stands at the open and the fetch
//! replaces it when it lands. The header's verdict badge reads the
//! same answer. The root's PR watcher raises
//! [`ReviewScreen::note_pr_request_updated`] when the request the page
//! reviews moves: a fetch already landed refreshes, so the list reads
//! the fresh reviews.
//!
//! The same answer feeds the sidebar's reviews list: every review in
//! chronological order over its resolved/total counters (joined with
//! the review threads' resolution index — see [`super::threads`]), the
//! reply-created shells folded into the review that owns the thread
//! (see [`super::threads::reply_roots`]). [`ReviewScreen::rebuild_sidebar_rows`]
//! stands the rows up from the standing answers; every landing of the
//! reviews' or the threads' fetch rebuilds them.

use gpui_kit::{Context, WeakEntity};

use crate::{app::Toast, reviews_cache, worker};

use super::{ReviewScreen, SidebarReviewRow};

impl ReviewScreen {
    /// Fetch the pull request's reviews: the sidebar's list stands on
    /// the answer — each submitted review over its verdict and the
    /// inline comments it carries — and the header's verdict badge
    /// reads them too. Guarded — a fetch in flight is not queued
    /// behind, and a target that is no pull request has nothing to
    /// fetch. The status bar carries the fetch from its start to its
    /// end. The failure toasts the API's complaint; whatever the page
    /// held before stands — the cached answer keeps rendering, and the
    /// failure only toasts. The answer lands in the cache: the next
    /// open stands it up at once.
    pub(super) fn fetch_reviews(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.reviews_fetching {
            return;
        }
        self.reviews_fetching = true;
        crate::app::busy(
            self.weak.as_ref(),
            crate::app::BUSY_REVIEWS,
            Some("Fetching reviews…"),
            cx,
        );
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequestReviews {
            repo,
            number,
            reply: tx,
        }) {
            self.reviews_fetching = false;
            crate::app::busy(self.weak.as_ref(), crate::app::BUSY_REVIEWS, None, cx);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        // The root's handle rides the fetch: should the page go before
        // the answer lands, the status bar's entry still clears.
        let root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(screen) = this.upgrade() else {
                // The page is gone: the fetch's business ends anyway —
                // the status bar's entry clears through the root.
                crate::app::busy(root.as_ref(), crate::app::BUSY_REVIEWS, None, cx);
                return;
            };
            screen.update(cx, |screen, cx| {
                screen.reviews_fetching = false;
                // The fetch's business ends with the answer, whatever
                // the answer was.
                crate::app::busy(screen.weak.as_ref(), crate::app::BUSY_REVIEWS, None, cx);
                match outcome {
                    Some(worker::Outcome::PullRequestReviews(Ok(reviews))) => {
                        // The answer stands in the cache: the next
                        // open renders it at once, this session's fetch
                        // replacing it as it lands.
                        reviews_cache::store(
                            reviews_cache::default_dir().as_deref(),
                            &screen.repo_root,
                            number,
                            &reviews,
                        );
                        screen.note_reviews_landed(reviews, cx);
                    }
                    Some(worker::Outcome::PullRequestReviews(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("could not load the pull request's reviews: {err}"),
                            cx,
                        );
                    }
                    // The job was dropped or the worker went away
                    // mid-fetch: the answer standing keeps rendering.
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stand the cached reviews up at the open: the last fetched
    /// answer renders at once and this session's fetch replaces it
    /// when it lands. A miss stands nothing — the sidebar's list waits
    /// for the fetch's answer. An answer already standing outranks the
    /// cache: this session's fetch is fresher than the last one stored.
    pub(super) fn load_cached_reviews(
        &mut self,
        dir: Option<&std::path::Path>,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.pr_reviews.is_some() {
            return;
        }
        if let Some(reviews) = reviews_cache::lookup(dir, &self.repo_root, number) {
            self.pr_reviews = Some(reviews);
            self.rebuild_sidebar_rows(cx);
        }
    }

    /// A reviews fetch landed with an answer: the reviews stand, the
    /// header's verdict badge reads them, and the sidebar's list
    /// rebuilds over them.
    /// Crate-visible: the root's tests stand reviews up without the
    /// network's round trip.
    pub(crate) fn note_reviews_landed(
        &mut self,
        reviews: Vec<rediff_core::github::PullRequestReview>,
        cx: &mut Context<Self>,
    ) {
        // The in-flight stands ride over the answer — the same footing
        // the threads' landing rides, the sheet's reading of it.
        let reviews = super::threads::apply_pending_review_stands(
            reviews,
            &self.pending_deletes,
            &self.pending_edits,
        );
        self.pr_reviews = Some(reviews);
        self.reviews_fetched = true;
        self.rebuild_sidebar_rows(cx);
        cx.notify();
    }

    /// Rebuild the sidebar's reviews list from the standing answers:
    /// every review in chronological order (oldest first), each over its
    /// resolved/total counters and the anchor its row's click lands on —
    /// the review's first unresolved comment, or its first comment when
    /// every comment stands resolved. The threads' answer feeds the
    /// counters: a threads landing rebuilds the list too (a resolve
    /// moves the counters, never the rows' order). No reviews' answer
    /// standing leaves the list standing — the quiet loading line
    /// waits for the reviews' first landing, not the threads'.
    pub(super) fn rebuild_sidebar_rows(&mut self, cx: &mut Context<Self>) {
        if self.pr_reviews.is_some() {
            let rows = sidebar_rows(self.pr_reviews.as_deref(), self.review_threads.as_deref());
            // TEMPORARY DIAGNOSTIC — remove once the vanished-rows
            // mystery stands solved: the standing answers and the rows
            // they stand up, on disk where the reader can reach them.
            if let Ok(mut log) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/opencode/rediff-sidebar-debug.log")
            {
                use std::io::Write as _;
                let reviews: Vec<String> = self
                    .pr_reviews
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|review| {
                        let comments: Vec<String> = review
                            .comments
                            .iter()
                            .map(|comment| comment.id.to_string())
                            .collect();
                        format!("{}[{}]", review.id, comments.join(","))
                    })
                    .collect();
                let roots: Vec<String> =
                    super::threads::reply_roots(self.review_threads.as_deref().unwrap_or_default())
                        .iter()
                        .map(|(id, root)| format!("{id}->{root}"))
                        .collect();
                let row_ids: Vec<u64> = rows.iter().map(|row| row.id).collect();
                let _ = writeln!(
                    log,
                    "reviews=[{}] roots=[{}] rows={row_ids:?}",
                    reviews.join(" "),
                    roots.join(" ")
                );
            }
            self.sidebar_reviews = Some(rows);
        }
        cx.notify();
    }
}

/// The sidebar's rows from the standing answers: every review in
/// chronological order (oldest first), each over its counters — the
/// reply-created shells folded into the review that owns the thread
/// (see [`reply_roots`]): a review standing with nothing but replies
/// stands no row of its own, its replies rendering within the root's
/// review alone. The row carries no anchor of its own any more — its
/// click opens the review's sheet, and the jump stands on each comment
/// within it.
///
/// The order rides `submitted_at` — the API's own ISO 8601 stamps sort
/// as strings, the shape's fixed format making the lex order the time
/// order; a stamp the shape allows but the endpoint never sends stands
/// first. The counters ride [`review_counters`]: the REST attribution
/// joined with the threads' resolution index.
pub(super) fn sidebar_rows(
    reviews: Option<&[rediff_core::github::PullRequestReview]>,
    threads: Option<&[rediff_core::github::ReviewThread]>,
) -> Vec<SidebarReviewRow> {
    use rediff_core::github::ReviewThread;

    let Some(reviews) = reviews else {
        return Vec::new();
    };
    let empty_threads: Vec<ReviewThread> = Vec::new();
    let threads = threads.unwrap_or(&empty_threads);
    let counters = rediff_core::github::review_counters(reviews, threads);
    // The fold: a shell stands with nothing but replies — every
    // comment a reply whose chain the threads still carry a root for.
    // A shell carrying a chain-lost reply keeps its row: that reply
    // stands flat in the shell's own sheet, and folding would lose it.
    let reply_roots = super::threads::reply_roots(threads);
    let folded = |review: &rediff_core::github::PullRequestReview| {
        !review.comments.is_empty()
            && review.comments.iter().all(|comment| {
                reply_roots
                    .get(&comment.id)
                    .is_some_and(|root_id| *root_id != comment.id)
            })
    };

    let mut ordered: Vec<&rediff_core::github::PullRequestReview> =
        reviews.iter().filter(|review| !folded(review)).collect();
    // Stable sort: reviews sharing a stamp keep the API's order.
    ordered.sort_by(|a, b| {
        a.submitted_at
            .as_deref()
            .unwrap_or_default()
            .cmp(b.submitted_at.as_deref().unwrap_or_default())
    });

    ordered
        .into_iter()
        .map(|review| SidebarReviewRow {
            id: review.id,
            author: review.author.clone(),
            avatar_url: review.avatar_url.clone(),
            state: review.state,
            submitted_at: review.submitted_at.clone(),
            counters: counters.get(&review.id).copied().unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rediff_core::github::{
        PullRequestReview, ReviewCommentSide, ReviewCounters, ReviewState, ReviewThread,
        ReviewThreadComment, ThreadComment,
    };

    /// A review for the rows tests: the ID, the stamp, and its comments.
    fn review(
        id: u64,
        submitted_at: Option<&str>,
        comments: Vec<ReviewThreadComment>,
    ) -> PullRequestReview {
        PullRequestReview {
            id,
            author: format!("author_{id}"),
            avatar_url: None,
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: submitted_at.map(str::to_owned),
            comments,
        }
    }

    /// A review comment riding the review: `line` stands `None` for the
    /// comments GitHub anchors nowhere.
    fn comment(id: u64, path: &str, line: Option<u32>) -> ReviewThreadComment {
        ReviewThreadComment {
            id,
            author: format!("author_{id}"),
            avatar_url: None,
            body: "text".to_owned(),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: path.to_owned(),
            line,
            side: ReviewCommentSide::Modified,
        }
    }

    /// A thread comment for the resolution index.
    fn thread_comment(database_id: u64) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: format!("COMMENT_{database_id}"),
            author: "octo".to_owned(),
            avatar_url: None,
            body: "text".to_owned(),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "src/main.rs".to_owned(),
            line: Some(42),
            side: ReviewCommentSide::Modified,
            reply_to: None,
        }
    }

    /// A thread over the given comment IDs, resolved or not.
    fn thread(resolved: bool, database_ids: &[u64]) -> ReviewThread {
        ReviewThread {
            node_id: format!("THREAD_{database_ids:?}"),
            resolved,
            comments: database_ids.iter().map(|id| thread_comment(*id)).collect(),
        }
    }

    /// No answer stands no rows — the list stands empty until the
    /// reviews' first answer lands.
    #[test]
    fn no_answer_stands_no_rows() {
        assert!(sidebar_rows(None, None).is_empty());
        assert!(sidebar_rows(Some(&[]), None).is_empty());
    }

    /// The rows stand in chronological order — oldest first — whatever
    /// order the API's list arrived in; a review without a stamp stands
    /// first (the shape allows it; the endpoint never sends it).
    #[test]
    fn the_rows_stand_in_chronological_order() {
        let reviews = [
            review(2, Some("2026-12-24T12:00:00Z"), vec![]),
            review(1, Some("2026-12-24T10:00:00Z"), vec![]),
            review(3, Some("2026-12-24T14:00:00Z"), vec![]),
        ];
        let rows = sidebar_rows(Some(&reviews), None);
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the stamps order the rows oldest first"
        );
    }

    /// A thread comment standing as a reply — the threads mark it.
    fn reply_thread_comment(database_id: u64, reply_to: &str) -> ThreadComment {
        ThreadComment {
            reply_to: Some(reply_to.to_owned()),
            ..thread_comment(database_id)
        }
    }

    /// The reply-created shell folds into the review that owns the
    /// thread: a review standing with nothing but replies stands no row
    /// of its own — its replies render within the root's review alone.
    #[test]
    fn the_reply_created_shell_folds_into_its_root_review() {
        let reviews = [
            review(
                1,
                Some("2026-12-24T10:00:00Z"),
                vec![comment(10, "src/a.rs", Some(1))],
            ),
            review(
                2,
                Some("2026-12-24T11:00:00Z"),
                vec![comment(11, "src/a.rs", Some(1))],
            ),
        ];
        // The thread carries the root and the reply beneath it.
        let threads = [ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: false,
            comments: vec![thread_comment(10), reply_thread_comment(11, "COMMENT_10")],
        }];
        let rows = sidebar_rows(Some(&reviews), Some(&threads));
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![1],
            "the shell folds into the review that owns the thread"
        );
    }

    /// A review carrying a root of its own keeps its row, replies and
    /// all — the shell standing is the all-replies review alone.
    #[test]
    fn a_review_carrying_a_root_of_its_own_keeps_its_row() {
        let reviews = [review(
            1,
            Some("2026-12-24T10:00:00Z"),
            vec![
                comment(10, "src/a.rs", Some(1)),
                comment(11, "src/a.rs", Some(1)),
            ],
        )];
        let threads = [ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: false,
            comments: vec![thread_comment(10), reply_thread_comment(11, "COMMENT_10")],
        }];
        let rows = sidebar_rows(Some(&reviews), Some(&threads));
        assert_eq!(rows.len(), 1, "the review with a root of its own stands");
    }

    /// A shell carrying a chain-lost reply keeps its row: that reply
    /// stands flat in the shell's own sheet, and folding would lose it.
    #[test]
    fn a_shell_carrying_a_chain_lost_reply_keeps_its_row() {
        let reviews = [review(
            2,
            Some("2026-12-24T11:00:00Z"),
            vec![comment(11, "src/a.rs", Some(1))],
        )];
        // The thread carries 11 answering a parent no thread carries:
        // its climb ends at itself.
        let threads = [ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: false,
            comments: vec![reply_thread_comment(11, "COMMENT_LOST")],
        }];
        let rows = sidebar_rows(Some(&reviews), Some(&threads));
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![2],
            "the chain-lost reply keeps its review's row"
        );
    }

    /// The counters join the answers: a review's comments in resolved
    /// threads count resolved, the rest of its comments the total —
    /// unthreaded comments included — and a review without threads
    /// stands 0/N.
    #[test]
    fn the_counters_join_the_answers() {
        let reviews = [
            review(
                1,
                Some("2026-12-24T10:00:00Z"),
                vec![
                    comment(10, "src/a.rs", Some(1)),
                    comment(20, "src/a.rs", Some(2)),
                ],
            ),
            review(
                2,
                Some("2026-12-24T11:00:00Z"),
                vec![comment(30, "src/b.rs", Some(3))],
            ),
        ];
        let threads = [thread(true, &[10]), thread(false, &[20])];
        let rows = sidebar_rows(Some(&reviews), Some(&threads));
        assert_eq!(
            rows[0].counters,
            ReviewCounters {
                resolved: 1,
                total: 2
            }
        );
        // Comment 30 rides no thread: it counts toward the total alone.
        assert_eq!(
            rows[1].counters,
            ReviewCounters {
                resolved: 0,
                total: 1
            }
        );
    }
}
