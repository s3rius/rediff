//! The pull request's conversation comments — the Discussion section's
//! whole life: the fetch from GitHub, the section's state, and the
//! refresh the root's PR watcher raises. These are the comments posted
//! on the request itself — a bot's summary, the review discussion —
//! not the diff's inline comments: the reviewer's own comments and
//! their store live in [`crate::comments`] and [`super::comments`].
//!
//! The fetch stands up on the section's first open — a section never
//! opened never asks — and rides the refresh control from then on. The
//! root's PR watcher raises [`note_pr_discussion_updated`](Self::note_pr_discussion_updated)
//! when the request the page reviews moves: a section already fetched
//! refreshes, so opening it reads the fresh list.

use gpui_kit::{Context, WeakEntity};

use crate::{app::Toast, worker};

use super::ReviewScreen;

impl ReviewScreen {
    /// Fetch the pull request's conversation comments: the section's
    /// rows stand on the answer. Guarded — a fetch in flight is not
    /// queued behind, and a target that is no pull request has nothing
    /// to fetch. The failure toasts the API's complaint; whatever the
    /// section held before stands.
    pub(super) fn fetch_discussion(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.discussion_fetching {
            return;
        }
        self.discussion_fetching = true;
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequestComments {
            repo,
            number,
            reply: tx,
        }) {
            self.discussion_fetching = false;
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
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                screen.discussion_fetching = false;
                match outcome {
                    Some(worker::Outcome::PullRequestComments(Ok(comments))) => {
                        screen.pr_discussion = comments;
                        screen.discussion_fetched = true;
                    }
                    Some(worker::Outcome::PullRequestComments(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("could not load the pull request's comments: {err}"),
                            cx,
                        );
                    }
                    // The job was dropped or the worker went away
                    // mid-fetch: the section stands as it was.
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The root's PR watcher raised an update for the request this
    /// page reviews: a section already fetched refreshes — opening it
    /// reads the fresh list — while one never opened stands until its
    /// first open fetches it anyway. A fetch in flight is left to
    /// land; its answer is the fresh list all the same.
    pub fn note_pr_discussion_updated(&mut self, cx: &mut Context<Self>) {
        if self.discussion_fetched && !self.discussion_fetching {
            self.fetch_discussion(cx);
        }
    }
}

/// A comment's posting time as the row reads it: the API's ISO 8601
/// stamp (`2026-12-22T23:15:37Z`) reduced to `2026-12-22 23:15 UTC` —
/// the minute stands, the seconds and the `Z` go. A stamp that does
/// not carry the shape stands as it is: the row shows what GitHub
/// said.
pub(super) fn format_timestamp(stamp: &str) -> String {
    let stamp = stamp.trim();
    // The shape the API carries: `YYYY-MM-DDTHH:MM:SSZ` — the first
    // sixteen characters are the date and the hour with the minute.
    if stamp.len() >= 16 && stamp.as_bytes()[4] == b'-' && stamp.as_bytes()[10] == b'T' {
        format!("{} UTC", stamp[..16].replace('T', " "))
    } else {
        stamp.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::format_timestamp;

    #[test]
    fn the_stamp_reduces_to_its_minute_in_utc() {
        // The shape GitHub's API carries: the seconds and the zone
        // designator go, the UTC label stands in their place.
        assert_eq!(
            format_timestamp("2026-12-22T23:15:37Z"),
            "2026-12-22 23:15 UTC"
        );
        // Surrounding whitespace rides along and is trimmed.
        assert_eq!(
            format_timestamp("  2026-01-02T03:04:05Z "),
            "2026-01-02 03:04 UTC"
        );
    }

    #[test]
    fn a_stamp_that_is_not_the_shape_stands_as_it_is() {
        // A truncated, malformed, or empty stamp: the row shows what
        // GitHub said rather than guessing at a shape.
        assert_eq!(format_timestamp(""), "");
        assert_eq!(format_timestamp("not a timestamp"), "not a timestamp");
        assert_eq!(format_timestamp("2026-12-22"), "2026-12-22");
    }
}
