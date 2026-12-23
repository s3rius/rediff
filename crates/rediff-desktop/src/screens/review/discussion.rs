//! The pull request's discussion — the Discussion tab's whole life:
//! the fetch from GitHub (the request's details over its conversation
//! comments), the pane's state, and the refresh the root's PR watcher
//! raises. These are the comments posted on the request itself — a
//! bot's summary, the review discussion — not the diff's inline
//! comments: the reviewer's own comments and their store live in
//! [`crate::comments`] and [`super::comments`].
//!
//! The fetch stands up on the session's start — a pull-request
//! review's tabs stand on the answer — and the root's PR watcher
//! raises [`note_pr_discussion_updated`](Self::note_pr_discussion_updated)
//! when the request the page reviews moves: a fetch already landed
//! refreshes, so the pane reads the fresh list.

use gpui_kit::{Context, WeakEntity};

use crate::{app::Toast, worker};

use super::{ReviewScreen, ReviewTab};

impl ReviewScreen {
    /// Fetch the pull request's discussion: the pane's rows stand on
    /// the answer — the request's details over its conversation
    /// comments. Guarded — a fetch in flight is not queued behind, and
    /// a target that is no pull request has nothing to fetch. The
    /// failure toasts the API's complaint; whatever the pane held
    /// before stands, and the page falls through to the diff — the
    /// deferred split rides. A landing that stands the tabs up picks
    /// the Discussion tab — the request's conversation is what a pull
    /// request opens on.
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
        if !self.worker.send(worker::Job::FetchPullRequestDiscussion {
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
                    Some(worker::Outcome::PullRequestDiscussion(Ok(timeline))) => {
                        screen.note_discussion_landed(timeline, cx);
                    }
                    Some(worker::Outcome::PullRequestDiscussion(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("could not load the pull request's discussion: {err}"),
                            cx,
                        );
                        // The conversation could not be read: the page
                        // falls through to the diff — the split rides
                        // and the search stands back on the chunks.
                        screen.ensure_split(cx);
                        screen.sync_search_placeholder_off_window(cx);
                    }
                    // The job was dropped or the worker went away
                    // mid-fetch: a loading pane that never lands stands
                    // on nothing — the page falls through the same way.
                    _ => {
                        screen.ensure_split(cx);
                        screen.sync_search_placeholder_off_window(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A discussion fetch landed with an answer: the timeline stands
    /// as the pane's rows. A landing that stands the tab bar up — the
    /// tabs stood nowhere before and this answer carries content in
    /// it — picks the Discussion tab: the request's conversation is
    /// what a pull request opens on, GitHub's own shape. A landing
    /// under tabs already standing leaves the reviewer's tab alone;
    /// the refresh reads into whatever tab they stand on. A landing
    /// that stands no tabs — one carrying nothing, or a refresh whose
    /// content collapsed them — falls through to the diff: the
    /// deferred split rides.
    pub(super) fn note_discussion_landed(
        &mut self,
        timeline: rediff_core::github::PullRequestDiscussion,
        cx: &mut Context<Self>,
    ) {
        let tabs_stood = self.tabs_stand();
        self.pr_timeline = Some(timeline);
        self.discussion_fetched = true;
        if !tabs_stood && self.tabs_stand() {
            self.review_tab = ReviewTab::Discussion;
        }
        if !self.tabs_stand() {
            self.ensure_split(cx);
        }
        // The search's label follows the pane: a landing that stands
        // no tabs falls through to the diff, and the query stands back
        // on the chunks.
        self.sync_search_placeholder_off_window(cx);
    }

    /// The root's PR watcher raised an update for the request this
    /// page reviews: a fetch already landed refreshes — the pane reads
    /// the fresh list — while one never landed stands until the start's
    /// fetch does anyway. A fetch in flight is left to land; its answer
    /// is the fresh list all the same.
    pub fn note_pr_discussion_updated(&mut self, cx: &mut Context<Self>) {
        if self.discussion_fetched && !self.discussion_fetching {
            self.fetch_discussion(cx);
        }
    }

    /// The comment box's post: the textarea's text rides the worker to
    /// GitHub as a conversation comment on the request — posted on the
    /// request itself, the shape the pane's timeline carries. One post
    /// stands at a time: a second click while the first runs stands
    /// down. The answer: success empties the box and refreshes the
    /// discussion, so the comment stands in the timeline a moment
    /// later; the failure toasts the API's complaint and leaves the
    /// text standing for another try.
    pub(super) fn post_discussion_comment(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        let Some(input) = self.discussion_input.clone() else {
            return;
        };
        let body = input.read(cx).value().trim().to_owned();
        if body.is_empty() || self.posting_comment {
            return;
        }
        self.posting_comment = true;
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::PostPullRequestComment {
            repo,
            number,
            body,
            reply: tx,
        }) {
            self.posting_comment = false;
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
                screen.posting_comment = false;
                match outcome {
                    Some(worker::Outcome::CommentPosted(Ok(()))) => {
                        // The box empties — the round trip rides the
                        // window handle, safe outside event dispatch —
                        // and the timeline refreshes: the comment stands
                        // in it a moment later.
                        if let Some(input) = screen.discussion_input.clone() {
                            let _ = screen.window_handle.update(cx, |_view, window, cx| {
                                input.update(cx, |input, cx| input.set_value("", window, cx));
                            });
                        }
                        screen.fetch_discussion(cx);
                    }
                    Some(worker::Outcome::CommentPosted(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("could not post the comment: {err}"),
                            cx,
                        );
                    }
                    // The job was dropped or the worker went away
                    // mid-post: the text stands for another try.
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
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

/// The age's buckets, in seconds.
const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// A stamp's age as the pane reads it at a glance: relative to now —
/// `just now`, minutes, hours, days, weeks, months, years — the
/// buckets GitHub's own conversation carries. The tooltip rides the
/// absolute stamp's own words. A stamp that does not carry the API's
/// shape stands as [`format_timestamp`] leaves it.
pub(super) fn relative_time(stamp: &str) -> String {
    let Some(epoch) = stamp_epoch_secs(stamp) else {
        return format_timestamp(stamp);
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs().cast_signed());
    relative_age(epoch, now)
}

/// The age between two epoch seconds as the pane's words: under a
/// minute stands `just now`, then minutes, hours, days — up to the
/// week — weeks — up to the four-week mark — months, up to the year —
/// and years. A stamp from the future stands at `just now` like any
/// other fresh one.
fn relative_age(epoch: i64, now: i64) -> String {
    let age = (now - epoch).max(0);
    if age < MINUTE {
        "just now".to_owned()
    } else if age < HOUR {
        plural(age / MINUTE, "minute")
    } else if age < DAY {
        plural(age / HOUR, "hour")
    } else if age < 7 * DAY {
        plural(age / DAY, "day")
    } else if age < 28 * DAY {
        plural(age / (7 * DAY), "week")
    } else if age < 365 * DAY {
        // The month count never stands at none: the twenty-eight-day
        // mark reads as one month old, not zero.
        plural((age / (30 * DAY)).max(1), "month")
    } else {
        plural(age / (365 * DAY), "year")
    }
}

/// The count's word for its unit: `1 day ago`, `2 days ago`.
fn plural(count: i64, unit: &str) -> String {
    if count == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{count} {unit}s ago")
    }
}

/// The stamp's epoch seconds: the API's ISO 8601 shape —
/// `YYYY-MM-DDTHH:MM:SSZ` — read as UTC. A stamp that does not carry
/// the shape is `None`, and the pane stands with the stamp as it is.
fn stamp_epoch_secs(stamp: &str) -> Option<i64> {
    let bytes = stamp.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    let year: i64 = stamp.get(0..4)?.parse().ok()?;
    let month: i64 = stamp.get(5..7)?.parse().ok()?;
    let day: i64 = stamp.get(8..10)?.parse().ok()?;
    let hour: i64 = stamp.get(11..13)?.parse().ok()?;
    let minute: i64 = stamp.get(14..16)?.parse().ok()?;
    let second: i64 = stamp.get(17..19)?.parse().ok()?;
    Some(days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second)
}

/// Days from the civil epoch (1970-01-01) — Hinnant's algorithm, the
/// calendar arithmetic the relative reading stands on.
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ----------------------------------------------------------------------
// The conversation's Markdown: `<details>` blocks and bare URLs
// ----------------------------------------------------------------------

/// One block of a conversation item's Markdown as the pane renders it:
/// prose standing as Markdown, or a `<details>` block standing as a
/// collapsible — GitHub's own shape for long output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiscussionBlock {
    /// Prose — the Markdown as it stands.
    Prose(String),
    /// A `<details>` block: the summary's text as its header, the
    /// content beneath as Markdown, and the stand its `open` attribute
    /// carries — GitHub's blocks open collapsed unless they carry it.
    Details {
        summary: String,
        body: String,
        open: bool,
    },
}

/// Split a conversation item's Markdown into prose and `<details>`
/// blocks, in the order they stand. The scan rides the line shapes
/// GitHub's own Markdown carries: `<details>` opens a block,
/// `</details>` closes it, and a `<summary>` tag's text stands as the
/// header. A block that never closes runs to the Markdown's end; the
/// blocks do not nest — the first closing tag closes.
pub(super) fn split_discussion_blocks(markdown: &str) -> Vec<DiscussionBlock> {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut blocks: Vec<DiscussionBlock> = Vec::new();
    let mut prose = String::new();
    let mut ix = 0;
    while ix < lines.len() {
        let line = lines[ix];
        ix += 1;
        // The lowercased line maps onto the original's bytes: ASCII
        // folding never moves a byte boundary.
        let lower = line.to_ascii_lowercase();
        if !lower.trim_start().starts_with("<details") {
            prose.push_str(line);
            prose.push('\n');
            continue;
        }
        if !prose.trim().is_empty() {
            blocks.push(DiscussionBlock::Prose(std::mem::take(&mut prose)));
        }
        // The opening tag's own line: its attributes, and whatever of
        // the block stands beside it on the same line.
        let tag_end = lower.find('>').map_or(lower.len(), |end| end + 1);
        let open = has_open_attribute(&lower[..tag_end]);
        let rest = &line[tag_end..];
        let rest_lower = &lower[tag_end..];
        let mut parts: Vec<&str> = Vec::new();
        if let Some(close) = rest_lower.find("</details>") {
            parts.push(&rest[..close]);
        } else {
            if !rest.trim().is_empty() {
                parts.push(rest);
            }
            while ix < lines.len() {
                let inner = lines[ix];
                ix += 1;
                let inner_lower = inner.to_ascii_lowercase();
                if let Some(close) = inner_lower.find("</details>") {
                    parts.push(&inner[..close]);
                    break;
                }
                parts.push(inner);
            }
        }
        blocks.push(parse_details_inner(&parts.join("\n"), open));
    }
    if !prose.trim().is_empty() {
        blocks.push(DiscussionBlock::Prose(prose));
    }
    blocks
}

/// Whether a `<details>` opening tag carries the `open` attribute —
/// GitHub's blocks open collapsed unless it stands. The tag's own
/// `>` rides the last attribute, so it splits with the rest.
fn has_open_attribute(tag: &str) -> bool {
    tag.split([' ', '\t', '"', '\'', '=', '>'])
        .any(|token| token == "open")
}

/// Read one `<details>` block's inner content — what stands between
/// the opening tag and the closing one — into its summary, body, and
/// the `open` stand. The summary tag's text is the header; content
/// standing beside the tag — before it or after the closing one —
/// joins the body. A block carrying no summary stands under a plain
/// "Details" header.
fn parse_details_inner(inner: &str, open: bool) -> DiscussionBlock {
    let lower = inner.to_ascii_lowercase();
    if let Some(start) = lower.find("<summary")
        && let Some(tag_end) = lower[start..].find('>').map(|end| start + end + 1)
        && let Some(close) = lower[tag_end..].find("</summary>")
    {
        let summary_end = tag_end + close;
        let summary = inner[tag_end..summary_end].trim().to_owned();
        let before = inner[..start].trim();
        let after = inner[summary_end + "</summary>".len()..].trim();
        return DiscussionBlock::Details {
            summary: if summary.is_empty() {
                "Details".to_owned()
            } else {
                summary
            },
            body: join_trimmed(before, after),
            open,
        };
    }
    DiscussionBlock::Details {
        summary: "Details".to_owned(),
        body: inner.trim().to_owned(),
        open,
    }
}

/// Two trimmed halves of a details block's content, joined as the
/// body: either standing alone, or a blank line between them.
fn join_trimmed(before: &str, after: &str) -> String {
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => after.to_owned(),
        (false, true) => before.to_owned(),
        (false, false) => format!("{before}\n\n{after}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DAY, DiscussionBlock, HOUR, MINUTE, format_timestamp, relative_age,
        split_discussion_blocks, stamp_epoch_secs,
    };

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

    /// The epoch reading: the API's shape parses to its UTC seconds —
    /// the civil epoch itself and the app's own test stamp stand as
    /// computed — and a stamp that is not the shape reads as none.
    #[test]
    fn the_stamp_reads_its_epoch() {
        assert_eq!(stamp_epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            stamp_epoch_secs("2026-12-22T23:15:37Z"),
            Some(1_797_981_337)
        );
        assert_eq!(stamp_epoch_secs(""), None);
        assert_eq!(stamp_epoch_secs("not a timestamp"), None);
        assert_eq!(stamp_epoch_secs("2026-12-22"), None);
        // An offset instead of the `Z`: not the shape, stands as none.
        assert_eq!(stamp_epoch_secs("2026-12-22T23:15:37+00:00"), None);
    }

    /// The age reads in its buckets: `just now` under the minute,
    /// then minutes, hours, days to the week, weeks to the four-week
    /// mark, months to the year, and years — with the plural standing
    /// where the count demands it.
    #[test]
    fn the_age_reads_in_its_buckets() {
        let now: i64 = 1_700_000_000;
        assert_eq!(relative_age(now - 30, now), "just now");
        assert_eq!(
            relative_age(now + 100, now),
            "just now",
            "the future reads fresh"
        );
        assert_eq!(relative_age(now - MINUTE, now), "1 minute ago");
        assert_eq!(relative_age(now - 59 * MINUTE, now), "59 minutes ago");
        assert_eq!(relative_age(now - HOUR, now), "1 hour ago");
        assert_eq!(relative_age(now - 5 * HOUR, now), "5 hours ago");
        assert_eq!(relative_age(now - DAY, now), "1 day ago");
        assert_eq!(relative_age(now - 6 * DAY, now), "6 days ago");
        assert_eq!(relative_age(now - 7 * DAY, now), "1 week ago");
        assert_eq!(relative_age(now - 21 * DAY, now), "3 weeks ago");
        assert_eq!(relative_age(now - 28 * DAY, now), "1 month ago");
        assert_eq!(relative_age(now - 365 * DAY + 1, now), "12 months ago");
        assert_eq!(relative_age(now - 400 * DAY, now), "1 year ago");
    }

    /// The prose around a `<details>` block stands as prose, the block
    /// between its tags as a collapsible: the summary's text as the
    /// header, the content beneath as the body.
    #[test]
    fn the_blocks_split_prose_from_details() {
        let markdown = "Before.\n\n<details>\n<summary>Full log</summary>\n\n```\nthe log\n```\n\n</details>\n\nAfter.";
        let blocks = split_discussion_blocks(markdown);
        assert_eq!(blocks.len(), 3, "prose, block, prose");
        match &blocks[0] {
            DiscussionBlock::Prose(text) => assert_eq!(text.trim(), "Before."),
            DiscussionBlock::Details { .. } => panic!("expected prose, got details"),
        }
        assert_eq!(
            blocks[1],
            DiscussionBlock::Details {
                summary: "Full log".to_owned(),
                body: "```\nthe log\n```".to_owned(),
                open: false,
            }
        );
        match &blocks[2] {
            DiscussionBlock::Prose(text) => assert_eq!(text.trim(), "After."),
            DiscussionBlock::Details { .. } => panic!("expected prose, got details"),
        }
    }

    /// A block carrying the `open` attribute stands open; one standing
    /// on a single line splits the same; one carrying no summary
    /// stands under a plain header; one that never closes runs to the
    /// Markdown's end.
    #[test]
    fn the_details_shapes_stand() {
        let open = split_discussion_blocks("<details open>\n<summary>S</summary>\nB\n</details>");
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0],
            DiscussionBlock::Details {
                summary: "S".to_owned(),
                body: "B".to_owned(),
                open: true,
            }
        );

        let single = split_discussion_blocks("<details><summary>S</summary>B</details>");
        assert_eq!(
            single,
            vec![DiscussionBlock::Details {
                summary: "S".to_owned(),
                body: "B".to_owned(),
                open: false,
            }]
        );

        let headerless = split_discussion_blocks("<details>\njust the body\n</details>");
        assert_eq!(
            headerless,
            vec![DiscussionBlock::Details {
                summary: "Details".to_owned(),
                body: "just the body".to_owned(),
                open: false,
            }]
        );

        let unclosed = split_discussion_blocks("<details>\n<summary>S</summary>\nB");
        assert_eq!(
            unclosed,
            vec![DiscussionBlock::Details {
                summary: "S".to_owned(),
                body: "B".to_owned(),
                open: false,
            }]
        );
    }

    /// Plain Markdown stands as a single prose block — the common
    /// comment carries no collapsible at all.
    #[test]
    fn prose_without_details_stands_as_one_block() {
        let blocks = split_discussion_blocks("Looks good to me.\n\n- one\n- two");
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            DiscussionBlock::Prose(text) => {
                assert_eq!(text.trim(), "Looks good to me.\n\n- one\n- two");
            }
            DiscussionBlock::Details { .. } => panic!("expected prose, got details"),
        }
    }
}
