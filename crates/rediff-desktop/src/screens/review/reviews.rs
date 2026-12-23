//! The pull request's reviews — the Reviews tab's whole life: the
//! fetch from GitHub (each submitted review over the verdict it
//! carries and the inline comments it rides), the pane's state, and
//! the refresh the root's PR watcher raises. These are the reviews
//! reviewers submitted on the request — approvals, requests for
//! changes — not the reviewer's own comments: those live in
//! [`crate::comments`] and [`super::comments`], and publish through
//! [`super::github`].
//!
//! The fetch stands up on the session's start, beside the discussion's:
//! the cached answer — the last fetched reviews,
//! [`crate::reviews_cache`]'s — stands at the open and the fetch
//! replaces it when it lands. The header's verdict badge reads the
//! same answer on every tab: whether the request was approved is the
//! review page's first question. The root's PR watcher raises
//! [`ReviewScreen::note_pr_request_updated`] when the request the page
//! reviews moves: a fetch already landed refreshes, so the pane reads
//! the fresh list.

use gpui_kit::{Context, WeakEntity};

use crate::{app::Toast, reviews_cache, worker};

use super::ReviewScreen;

impl ReviewScreen {
    /// Fetch the pull request's reviews: the pane's rows stand on the
    /// answer — each submitted review over its verdict and the inline
    /// comments it carries — and the header's verdict badge reads them
    /// too. Guarded — a fetch in flight is not queued behind, and a
    /// target that is no pull request has nothing to fetch. The status
    /// bar carries the fetch from its start to its end. The failure
    /// toasts the API's complaint; whatever the pane held before
    /// stands — the cached answer keeps rendering, and with nothing
    /// beneath it the pane's complaint takes the place. The answer
    /// lands in the cache: the next open stands it up at once.
    pub(super) fn fetch_reviews(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.reviews_fetching {
            return;
        }
        self.reviews_fetching = true;
        // A retry rides over the last fetch's complaint: the pane's
        // loading line takes the wait while the new fetch runs.
        self.reviews_failed = false;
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
            self.reviews_failed = true;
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
                        // The reviews could not be read: the pane
                        // stands the complaint over its own place — or
                        // keeps rendering the answer standing beneath.
                        screen.reviews_failed = true;
                    }
                    // The job was dropped or the worker went away
                    // mid-fetch: the complaint stands the same way.
                    _ => {
                        screen.reviews_failed = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stand the cached reviews up at the open: the last fetched
    /// answer renders at once and this session's fetch replaces it
    /// when it lands. A miss stands nothing — the pane's loading line
    /// takes the wait. An answer already standing outranks the cache:
    /// this session's fetch is fresher than the last one stored.
    pub(super) fn load_cached_reviews(&mut self, dir: Option<&std::path::Path>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.pr_reviews.is_some() {
            return;
        }
        if let Some(reviews) = reviews_cache::lookup(dir, &self.repo_root, number) {
            self.pr_reviews = Some(reviews);
        }
    }

    /// A reviews fetch landed with an answer: the reviews stand as the
    /// pane's rows, replacing whatever stood before — the cached answer
    /// or a prior refresh — and the header's verdict badge reads them.
    /// Crate-visible: the root's tests stand reviews up without the
    /// network's round trip.
    pub(crate) fn note_reviews_landed(
        &mut self,
        reviews: Vec<rediff_core::github::PullRequestReview>,
        cx: &mut Context<Self>,
    ) {
        self.pr_reviews = Some(reviews);
        self.reviews_fetched = true;
        self.reviews_failed = false;
        cx.notify();
    }

    /// The reviews as the pane draws them: the query's filter standing
    /// between — a review matches when it, or any comment riding it,
    /// carries the query. The same list the pane renders.
    pub(super) fn visible_reviews(&self) -> Vec<&rediff_core::github::PullRequestReview> {
        let Some(reviews) = self.pr_reviews.as_ref() else {
            return Vec::new();
        };
        let query = self.chunk_query.trim();
        reviews
            .iter()
            .filter(|review| {
                query.is_empty()
                    || review.author.to_lowercase().contains(query)
                    || review.body.to_lowercase().contains(query)
                    || review.comments.iter().any(|comment| {
                        comment.author.to_lowercase().contains(query)
                            || comment.body.to_lowercase().contains(query)
                    })
            })
            .collect()
    }
}
