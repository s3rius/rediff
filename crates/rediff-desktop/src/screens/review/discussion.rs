//! The pull request's discussion — the Discussion tab's whole life:
//! the fetch from GitHub (the request's details over its conversation
//! comments), the pane's state, and the refresh the root's PR watcher
//! raises. These are the comments posted on the request itself — a
//! bot's summary, the review discussion — not the diff's inline
//! comments: the reviewer's own comments and their store live in
//! [`crate::comments`] and [`super::comments`].
//!
//! The fetch stands up on the session's start: the cached answer —
//! the last fetched conversation, [`crate::discussion_cache`]'s —
//! stands at the open and the fetch replaces it when it lands. The
//! root's PR watcher raises
//! [`note_pr_request_updated`](ReviewScreen::note_pr_request_updated)
//! when the request the page reviews moves: a fetch already landed
//! refreshes, so the pane reads the fresh list. The reviews' own life
//! rides [`super::reviews`].

use std::borrow::Cow;

use gpui_kit::{Context, WeakEntity};

use crate::{app::Toast, discussion_cache, worker};

use super::ReviewScreen;

impl ReviewScreen {
    /// Fetch the pull request's discussion: the pane's rows stand on
    /// the answer — the request's details over its conversation
    /// comments. Guarded — a fetch in flight is not queued behind, and
    /// a target that is no pull request has nothing to fetch. The
    /// status bar carries the fetch from its start to its end. The
    /// failure toasts the API's complaint; whatever the pane held
    /// before stands — the cached answer keeps rendering, and with
    /// nothing beneath it the pane's complaint takes the place — the
    /// page never falls through to the diff on its own anymore. The
    /// answer lands in the cache: the next open stands it up at once.
    pub(super) fn fetch_discussion(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.discussion_fetching {
            return;
        }
        self.discussion_fetching = true;
        // A retry rides over the last fetch's complaint: the pane's
        // loading line takes the wait while the new fetch runs.
        self.discussion_failed = false;
        crate::app::busy(
            self.weak.as_ref(),
            crate::app::BUSY_DISCUSSION,
            Some("Fetching the discussion…"),
            cx,
        );
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequestDiscussion {
            repo,
            number,
            reply: tx,
        }) {
            self.discussion_fetching = false;
            self.discussion_failed = true;
            crate::app::busy(self.weak.as_ref(), crate::app::BUSY_DISCUSSION, None, cx);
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
                crate::app::busy(root.as_ref(), crate::app::BUSY_DISCUSSION, None, cx);
                return;
            };
            screen.update(cx, |screen, cx| {
                screen.discussion_fetching = false;
                // The fetch's business ends with the answer, whatever
                // the answer was.
                crate::app::busy(screen.weak.as_ref(), crate::app::BUSY_DISCUSSION, None, cx);
                match outcome {
                    Some(worker::Outcome::PullRequestDiscussion(Ok(timeline))) => {
                        // The answer stands in the cache: the next
                        // open renders it at once, this session's fetch
                        // replacing it as it lands.
                        discussion_cache::store(
                            discussion_cache::default_dir().as_deref(),
                            &screen.repo_root,
                            number,
                            &timeline,
                        );
                        screen.note_discussion_landed(timeline, cx);
                    }
                    Some(worker::Outcome::PullRequestDiscussion(Err(err))) => {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            Toast::Error,
                            format!("could not load the pull request's discussion: {err}"),
                            cx,
                        );
                        // The conversation could not be read: the pane
                        // stands the complaint over its own place — or
                        // keeps rendering the answer standing beneath.
                        screen.discussion_failed = true;
                    }
                    // The job was dropped or the worker went away
                    // mid-fetch: the complaint stands the same way —
                    // the pane never falls through to the diff.
                    _ => {
                        screen.discussion_failed = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stand the cached conversation up at the open: the last fetched
    /// answer renders at once and this session's fetch replaces it
    /// when it lands. A miss stands nothing — the pane's loading line
    /// takes the wait. An answer already standing outranks the cache:
    /// this session's fetch is fresher than the last one stored.
    pub(super) fn load_cached_discussion(&mut self, dir: Option<&std::path::Path>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.pr_timeline.is_some() {
            return;
        }
        if let Some(timeline) = discussion_cache::lookup(dir, &self.repo_root, number) {
            self.pr_timeline = Some(timeline);
        }
    }

    /// A discussion fetch landed with an answer: the timeline stands
    /// as the pane's rows, replacing whatever stood before — the
    /// cached answer or a prior refresh. The reviewer's tab stands
    /// wherever they left it: a landing never moves it. Crate-visible:
    /// the root's keyboard test stands a conversation up without the
    /// network's round trip.
    pub(crate) fn note_discussion_landed(
        &mut self,
        timeline: rediff_core::github::PullRequestDiscussion,
        cx: &mut Context<Self>,
    ) {
        self.pr_timeline = Some(timeline);
        self.discussion_fetched = true;
        self.discussion_failed = false;
        // The search's label follows the pane.
        self.sync_search_placeholder_off_window(cx);
    }

    /// The root's PR watcher raised an update for the request this
    /// page reviews: each section whose fetch already landed refreshes
    /// — the pane reads the fresh list — while one that never landed
    /// stands until the start's fetch does anyway. A fetch in flight
    /// is left to land; its answer is the fresh list all the same. The
    /// conversation and the reviews refresh on their own footing: one
    /// section's state never gates the other's.
    pub fn note_pr_request_updated(&mut self, cx: &mut Context<Self>) {
        if self.discussion_fetched && !self.discussion_fetching {
            self.fetch_discussion(cx);
        }
        if self.reviews_fetched && !self.reviews_fetching {
            self.fetch_reviews(cx);
        }
    }

    /// The comment box's post: the textarea's text rides the worker to
    /// GitHub as a conversation comment on the request — posted on the
    /// request itself, the shape the pane's timeline carries. One post
    /// stands at a time: a second click while the first runs stands
    /// down. The status bar carries the post from its start to its
    /// end. The answer: success empties the box and refreshes the
    /// discussion, so the comment stands in the timeline a moment
    /// later; the failure toasts the API's complaint and leaves the
    /// text standing for another try. Crate-visible: the root's
    /// status-bar test posts through it.
    pub(crate) fn post_discussion_comment(&mut self, cx: &mut Context<Self>) {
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
        crate::app::busy(
            self.weak.as_ref(),
            crate::app::BUSY_POST_COMMENT,
            Some("Posting comment…"),
            cx,
        );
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
            crate::app::busy(self.weak.as_ref(), crate::app::BUSY_POST_COMMENT, None, cx);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        // The root's handle rides the post: should the page go before
        // the answer lands, the status bar's entry still clears.
        let root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(screen) = this.upgrade() else {
                // The page is gone: the post's business ends anyway —
                // the status bar's entry clears through the root.
                crate::app::busy(root.as_ref(), crate::app::BUSY_POST_COMMENT, None, cx);
                return;
            };
            screen.update(cx, |screen, cx| {
                // The post's business ends with the answer, whatever
                // the answer was.
                crate::app::busy(
                    screen.weak.as_ref(),
                    crate::app::BUSY_POST_COMMENT,
                    None,
                    cx,
                );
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

    /// The review page's keyboard step — the arrow keys and vim's
    /// `j`/`k`: the conversation's comments while the discussion pane
    /// stands, the diff's chunks otherwise. The reviews pane stands
    /// still: its rows carry no selection to step — the pane rides the
    /// wheel. The same step either way.
    pub fn navigate(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.discussion_visible() {
            self.navigate_comments(down, cx);
        } else if !self.reviews_visible() {
            self.navigate_chunks(down, cx);
        }
    }

    /// The conversation's keyboard walk: step the selection through
    /// the visible comments — the query's filter standing between —
    /// clamped at both ends; a step from no selection, or one the
    /// query filtered out, lands on the first. The stepped comment
    /// scrolls into view and the pane outlines it.
    pub fn navigate_comments(&mut self, down: bool, cx: &mut Context<Self>) {
        if !self.discussion_visible() {
            return;
        }
        let visible = self.visible_comments();
        let current = self
            .selected_comment
            .and_then(|id| visible.iter().position(|comment| comment.id == id));
        // step_row clamps into the set — an empty one steps nowhere.
        let Some(next) = super::chunks::step_row(current, down, visible.len()) else {
            return;
        };
        if current == Some(next) {
            return;
        }
        let comment = visible[next];
        self.selected_comment = Some(comment.id);
        cx.notify();
        self.scroll_comment_into_view(next);
    }

    /// vim's `gg`: the conversation's top — the first comment.
    pub fn go_to_first_comment(&mut self, cx: &mut Context<Self>) {
        self.jump_comments(false, cx);
    }

    /// vim's `G`: the conversation's bottom — the last comment.
    pub fn go_to_last_comment(&mut self, cx: &mut Context<Self>) {
        self.jump_comments(true, cx);
    }

    /// A jump to one of the conversation's ends: the selection stands
    /// on the first or the last visible comment — the query's filter
    /// standing between — and the pane outlines and scrolls to it. A
    /// pane whose query shows no comment stands still.
    fn jump_comments(&mut self, to_end: bool, cx: &mut Context<Self>) {
        if !self.discussion_visible() {
            return;
        }
        let visible = self.visible_comments();
        let Some(ix) = (!visible.is_empty()).then(|| if to_end { visible.len() - 1 } else { 0 })
        else {
            return;
        };
        let comment = visible[ix];
        if self.selected_comment == Some(comment.id) {
            return;
        }
        self.selected_comment = Some(comment.id);
        cx.notify();
        self.scroll_comment_into_view(ix);
    }

    /// The conversation's comments as the pane draws them: the query's
    /// filter standing between — the same list the pane renders and
    /// the keyboard walk steps.
    pub(super) fn visible_comments(&self) -> Vec<&rediff_core::github::PullRequestComment> {
        let Some(timeline) = self.pr_timeline.as_ref() else {
            return Vec::new();
        };
        let query = self.chunk_query.trim();
        timeline
            .comments
            .iter()
            .filter(|comment| {
                query.is_empty()
                    || comment.author.to_lowercase().contains(query)
                    || comment.body.to_lowercase().contains(query)
            })
            .collect()
    }

    /// Bring the comment at `position` in the visible list into view:
    /// the pane's scroll container counts its direct children, and
    /// ahead of the comments stand the description and the Activity
    /// heading whenever they render.
    fn scroll_comment_into_view(&self, position: usize) {
        let ahead = self.pr_timeline.as_ref().map_or(0, |timeline| {
            usize::from(!timeline.body.trim().is_empty())
                + usize::from(!timeline.comments.is_empty())
        });
        self.discussion_scroll.scroll_to_item(ahead + position);
    }
}

/// The conversation's Markdown with GitHub's emoji shortcodes stood up
/// as the emoji themselves: `:rocket:` rides out as 🚀 — the shortcode
/// library's lookup standing behind every name, GitHub's own aliases
/// and all (`:+1:` among them). A name the library does not know stays
/// the literal text it is, GitHub's way — and a pair of colons that
/// frames no shortcode's name (a time, a URL, a Rust path) stands
/// untouched as well.
pub(super) fn replace_emoji_shortcodes(text: &str) -> Cow<'_, str> {
    let mut hit = false;
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    let mut ix = 0;
    while let Some(relative) = text[ix..].find(':') {
        let open = ix + relative;
        // The closing colon — a name without one stands as text.
        let Some(relative_close) = text[open + 1..].find(':') else {
            break;
        };
        let close = open + 1 + relative_close;
        match emojis::get_by_shortcode(&text[open + 1..close]) {
            Some(emoji) => {
                out.push_str(&text[start..open]);
                out.push_str(emoji.as_str());
                hit = true;
                ix = close + 1;
                start = ix;
            }
            // An unknown shortcode stands as the literal text it is.
            None => ix = close + 1,
        }
    }
    if !hit {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[start..]);
    Cow::Owned(out)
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

/// The length of the opening tag's name — `<details`.
const OPEN_TAG_LEN: usize = "<details".len();
/// The length of the closing tag's name — `</details`.
const CLOSE_TAG_LEN: usize = "</details".len();
/// The length of the summary's closing tag — `</summary>`.
const CLOSE_SUMMARY_LEN: usize = "</summary>".len();

/// One block of a conversation item's Markdown as the pane renders it:
/// prose standing as Markdown, or a `<details>` block standing as a
/// collapsible — GitHub's own shape for long output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiscussionBlock {
    /// Prose — the Markdown as it stands.
    Prose(String),
    /// A `<details>` block: the summary's text as its header, the
    /// content beneath as blocks of its own — prose and nested
    /// `<details>` alike, GitHub's own nesting — and the stand its
    /// `open` attribute carries: GitHub's blocks open collapsed unless
    /// they carry it.
    Details {
        summary: String,
        blocks: Vec<Self>,
        open: bool,
    },
}

/// Split a conversation item's Markdown into prose and `<details>`
/// blocks, in the order they stand. The scan rides the line shapes
/// GitHub's own Markdown carries: a line-opening `<details>` opens a
/// block, and a `<summary>` tag's text stands as the header. The
/// blocks nest the way GitHub's do: the content between a block's tags
/// is read again as blocks of its own, so a `<details>` standing
/// inside one collapses within it. A block that never closes runs to
/// the Markdown's end.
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
        if !opens_details(&lower) {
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
        // The content rides the depth-aware collection: the nested
        // tags balance, and the closing one that empties the depth is
        // the block's own.
        let (inner, rest) = collect_details_content(&lines, &mut ix, &line[tag_end..]);
        blocks.push(parse_details_inner(&inner, open));
        // Whatever stands after the closing tag on its line is the
        // outer content's — prose it joins.
        if !rest.trim().is_empty() {
            prose.push_str(&rest);
            prose.push('\n');
        }
    }
    if !prose.trim().is_empty() {
        blocks.push(DiscussionBlock::Prose(prose));
    }
    blocks
}

/// Whether the line opens a `<details>` block: the tag stands at the
/// line's start — leading whitespace aside, GitHub's own rule for the
/// collapsible — with a boundary after the name, so `<detailsfoo`
/// stands as ordinary text.
fn opens_details(lower: &str) -> bool {
    let trimmed = lower.trim_start();
    let offset = lower.len() - trimmed.len();
    trimmed.starts_with("<details") && tag_boundary(lower, offset + OPEN_TAG_LEN)
}

/// Collect one `<details>` block's content — what stands between its
/// opening tag and its closing one — with the depth standing on the
/// nested tags: every well-formed opening tag opens one more level,
/// every closing one closes a level, and the closing tag that empties
/// the depth is the block's own. Tags mid-line count like any other,
/// GitHub's HTML allowing them wherever they stand. Returns the
/// content and whatever of the closing line stands after the closing
/// tag — the outer content's first chunk.
fn collect_details_content(lines: &[&str], ix: &mut usize, opener_rest: &str) -> (String, String) {
    let mut depth = 1usize;
    let mut inner = String::new();
    // The opener line's remainder stands as the content's first chunk;
    // the lines join it as the scan walks on. Two positions walk the
    // chunk: `scanned`, where the tag search stands — carrying past
    // each line as it joins — and `consumed`, where the content stood
    // when it last stood in the block: everything between them is
    // content the next tag's arrival carries into the block.
    let mut chunk = String::from(opener_rest);
    let mut lower = chunk.to_ascii_lowercase();
    let mut scanned = 0usize;
    let mut consumed = 0usize;
    loop {
        if let Some((pos, closing, tag_len)) = next_details_tag(&lower, scanned) {
            // The content between the consumed point and this tag
            // stands in the block's content.
            inner.push_str(&chunk[consumed..pos]);
            if closing && depth == 1 {
                // The block's own closing tag: the chunk's remainder
                // stands after it — the outer content's first chunk.
                let rest = chunk[pos + tag_len..].to_owned();
                return (inner, rest);
            }
            if closing {
                // A nested block's closing tag: it belongs to the
                // nested content — the read that follows matches it
                // with the opener standing before it.
                depth -= 1;
                inner.push_str(&chunk[pos..pos + tag_len]);
            } else {
                // An opening tag: its name stands in the content — the
                // read that follows takes the tag as its own,
                // attributes and angle included.
                depth += 1;
                inner.push_str(&chunk[pos..pos + OPEN_TAG_LEN]);
            }
            // The tag's text has stood in the content; the scan and
            // the consumed point carry past it together.
            scanned = pos + if closing { tag_len } else { OPEN_TAG_LEN };
            consumed = scanned;
        } else {
            // No tag stands in the chunk's remainder: the next line
            // joins it, the scan carrying on where it left off.
            scanned = chunk.len();
            let Some(line) = lines.get(*ix) else {
                // The Markdown ended: the block never closes — it runs
                // to its end.
                inner.push_str(&chunk[consumed..]);
                return (inner, String::new());
            };
            *ix += 1;
            chunk.push('\n');
            chunk.push_str(line);
            lower.push('\n');
            lower.push_str(&line.to_ascii_lowercase());
        }
    }
}

/// The next well-formed details tag in `lower` at or after `from`: its
/// position, whether it closes, and the length of the tag text the
/// scan carries past. A closing tag's text runs through its angle —
/// `</details >` and kin stand whole; an opening tag's name is what
/// the scan carries past, its attributes and angle belonging to the
/// nested content's text.
fn next_details_tag(lower: &str, from: usize) -> Option<(usize, bool, usize)> {
    let open = first_tag_at(lower, from, "<details");
    let close = first_tag_at(lower, from, "</details");
    match (open, close) {
        (Some(o), Some(c)) if c < o => Some((c, true, closing_tag_len(lower, c))),
        (Some(o), _) => Some((o, false, OPEN_TAG_LEN)),
        (None, Some(c)) => Some((c, true, closing_tag_len(lower, c))),
        (None, None) => None,
    }
}

/// The first well-formed occurrence of `tag`'s name at or after
/// `from`: a boundary after the name — the angle closing it, or
/// whitespace before its attributes — so a name running into other
/// letters (`<detailsfoo`) is no tag at all.
fn first_tag_at(lower: &str, from: usize, tag: &str) -> Option<usize> {
    let mut pos = from;
    while let Some(found) = lower[pos..].find(tag) {
        let at = pos + found;
        if tag_boundary(lower, at + tag.len()) {
            return Some(at);
        }
        pos = at + 1;
    }
    None
}

/// A closing tag's full text: the name through its angle — `</details >`
/// stands whole, whitespace and all. A malformed tag without its angle
/// carries past the name alone.
fn closing_tag_len(lower: &str, at: usize) -> usize {
    let after = at + CLOSE_TAG_LEN;
    lower[after..]
        .find('>')
        .map_or(CLOSE_TAG_LEN, |angle| CLOSE_TAG_LEN + angle + 1)
}

/// Whether the byte at `i` stands as a tag name's boundary — the angle
/// closing the name, or whitespace between name and attributes.
fn tag_boundary(lower: &str, i: usize) -> bool {
    matches!(
        lower.as_bytes().get(i),
        Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')
    )
}

/// Whether a `<details>` opening tag carries the `open` attribute —
/// GitHub's blocks open collapsed unless it stands. The tag's own
/// `>` rides the last attribute, so it splits with the rest.
fn has_open_attribute(tag: &str) -> bool {
    tag.split([' ', '\t', '"', '\'', '=', '>'])
        .any(|token| token == "open")
}

/// Read one `<details>` block's inner content — what stands between
/// the opening tag and the closing one — into its summary, its body's
/// blocks, and the `open` stand. The content reads again as blocks of
/// its own — prose and nested `<details>` alike — so the nesting
/// GitHub allows collapses within the block. A block carrying no
/// summary stands under a plain "Details" header.
fn parse_details_inner(inner: &str, open: bool) -> DiscussionBlock {
    let (summary, body) = split_summary(inner);
    DiscussionBlock::Details {
        summary: summary
            .filter(|summary| !summary.trim().is_empty())
            .unwrap_or_else(|| "Details".to_owned()),
        blocks: split_discussion_blocks(&body),
        open,
    }
}

/// The summary tag's text and the block's body. The summary stands as
/// the header only when its tag precedes any nested block's: a nested
/// `<details>` standing first means the outer block carries no summary
/// of its own — the plain header takes its place, and the nested
/// block's own header stands within. Content standing beside the
/// summary tag — before it or after the closing one — joins the body.
fn split_summary(inner: &str) -> (Option<String>, String) {
    let lower = inner.to_ascii_lowercase();
    let nested = first_tag_at(&lower, 0, "<details");
    if let Some(start) = first_tag_at(&lower, 0, "<summary")
        && nested.is_none_or(|nested| start < nested)
        && let Some(angle) = lower[start..].find('>')
        && let Some(close) = lower[start + angle + 1..].find("</summary>")
    {
        let tag_end = start + angle + 1;
        let summary_end = tag_end + close;
        let summary = inner[tag_end..summary_end].trim().to_owned();
        let before = inner[..start].trim();
        let after = inner[summary_end + CLOSE_SUMMARY_LEN..].trim();
        return (Some(summary), join_trimmed(before, after));
    }
    (None, inner.trim().to_owned())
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
        replace_emoji_shortcodes, split_discussion_blocks, stamp_epoch_secs,
    };

    /// The conversation's Markdown view stands markup as rendering, not
    /// as text — the guarantee the `<summary>` block's rendered header
    /// rides on: the words stand, the markup stands no more.
    #[gpui_kit::test]
    fn the_markdown_view_stands_markup_as_rendering(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        cx.update(gpui_kit::init);
        let md = cx
            .new(|cx| gpui_kit::component::text::TextViewState::markdown("Toggle <b>me!</b>", cx));
        for _ in 0..8 {
            cx.run_until_parked();
        }
        let rendered = cx.update(|cx| md.read(cx).rendered_text().as_str().to_owned());
        assert_eq!(
            rendered.trim(),
            "Toggle me!",
            "the markup stands as rendering"
        );
        // The whole inline armory rides the same view: code, a link,
        // an image — the words stand, the tags stand no more.
        let md = cx.new(|cx| {
            gpui_kit::component::text::TextViewState::markdown(
                "use <code>foo()</code> and <a href=\"u\">a link</a>",
                cx,
            )
        });
        for _ in 0..8 {
            cx.run_until_parked();
        }
        let rendered = cx.update(|cx| md.read(cx).rendered_text().as_str().to_owned());
        assert!(rendered.contains("foo()"), "the code stands: {rendered:?}");
        assert!(
            rendered.contains("a link"),
            "the link's words stand: {rendered:?}"
        );
        assert!(
            !rendered.contains('<'),
            "no markup stands raw: {rendered:?}"
        );
    }

    /// The shortcodes stand up as the emoji themselves — the name and
    /// its aliases alike — and the text around them stands as it was.
    #[test]
    fn the_shortcodes_stand_up_as_the_emoji() {
        assert_eq!(replace_emoji_shortcodes("launch :rocket:"), "launch 🚀");
        // GitHub's aliases ride the same lookup: `:+1:` is the thumb.
        assert_eq!(replace_emoji_shortcodes(":+1: nice"), "👍 nice");
        // Two shortcodes side by side each stand up.
        let both = replace_emoji_shortcodes(":eyes::heart:");
        assert!(both.contains('👀'), "the eyes stand up: {both}");
        assert!(both.contains("❤"), "the heart stands up: {both}");
        assert!(!both.contains(':'), "no shortcode stands: {both}");
    }

    /// A name the library does not know stays the literal text it is,
    /// GitHub's way — and so does any pair of colons framing no
    /// shortcode's name: a time, a URL, a Rust path.
    #[test]
    fn unknown_shortcodes_and_stray_colons_stand_as_text() {
        assert_eq!(
            replace_emoji_shortcodes(":not_a_real_emoji_name_xyz:"),
            ":not_a_real_emoji_name_xyz:"
        );
        assert_eq!(replace_emoji_shortcodes("at 12:30 sharp"), "at 12:30 sharp");
        assert_eq!(
            replace_emoji_shortcodes("see https://example.com/x"),
            "see https://example.com/x"
        );
        assert_eq!(
            replace_emoji_shortcodes("Vec::<i32>::new()"),
            "Vec::<i32>::new()"
        );
        // A lone colon, and a name without its closing one, stand too.
        assert_eq!(replace_emoji_shortcodes("a: b"), "a: b");
        assert_eq!(replace_emoji_shortcodes(":rocket"), ":rocket");
    }

    /// Text carrying no shortcode at all stands borrowed — the common
    /// comment allocates nothing for the pass.
    #[test]
    fn plain_text_stands_borrowed() {
        assert!(matches!(
            replace_emoji_shortcodes("Looks good to me."),
            std::borrow::Cow::Borrowed(_)
        ));
    }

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
    /// header, the content beneath as the body's blocks.
    #[test]
    fn the_blocks_split_prose_from_details() {
        let markdown = "Before.\n\n<details>\n<summary>Full log</summary>\n\n```\nthe log\n```\n\n</details>\n\nAfter.";
        let blocks = split_discussion_blocks(markdown);
        assert_eq!(blocks.len(), 3, "prose, block, prose");
        match &blocks[0] {
            DiscussionBlock::Prose(text) => assert_eq!(text.trim(), "Before."),
            DiscussionBlock::Details { .. } => panic!("expected prose, got details"),
        }
        match &blocks[1] {
            DiscussionBlock::Details {
                summary,
                blocks,
                open,
            } => {
                assert_eq!(summary, "Full log");
                assert!(!open);
                assert_eq!(blocks.len(), 1, "the log stands as one prose block");
                match &blocks[0] {
                    DiscussionBlock::Prose(text) => assert_eq!(text.trim(), "```\nthe log\n```"),
                    DiscussionBlock::Details { .. } => panic!("expected prose, got details"),
                }
            }
            DiscussionBlock::Prose(_) => panic!("expected details, got prose"),
        }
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
                blocks: vec![DiscussionBlock::Prose("B\n".to_owned())],
                open: true,
            }
        );

        let single = split_discussion_blocks("<details><summary>S</summary>B</details>");
        assert_eq!(
            single,
            vec![DiscussionBlock::Details {
                summary: "S".to_owned(),
                blocks: vec![DiscussionBlock::Prose("B\n".to_owned())],
                open: false,
            }]
        );

        let headerless = split_discussion_blocks("<details>\njust the body\n</details>");
        assert_eq!(
            headerless,
            vec![DiscussionBlock::Details {
                summary: "Details".to_owned(),
                blocks: vec![DiscussionBlock::Prose("just the body\n".to_owned())],
                open: false,
            }]
        );

        let unclosed = split_discussion_blocks("<details>\n<summary>S</summary>\nB");
        assert_eq!(
            unclosed,
            vec![DiscussionBlock::Details {
                summary: "S".to_owned(),
                blocks: vec![DiscussionBlock::Prose("B\n".to_owned())],
                open: false,
            }]
        );
    }

    /// The blocks nest the way GitHub's do: a `<details>` standing
    /// inside one collapses within it, its own summary its own header
    /// — and the depth balances, so the outer block's closing tag is
    /// the one that stands after the nested one. No stray closing tag
    /// leaks into the prose.
    #[test]
    fn the_details_blocks_nest() {
        let markdown = "<details>\n<summary>Outer</summary>\n\n<details>\n<summary>In</summary>\ninner\n</details>\n\n</details>";
        let blocks = split_discussion_blocks(markdown);
        assert_eq!(blocks.len(), 1, "the nesting stands as one block");
        match &blocks[0] {
            DiscussionBlock::Details {
                summary,
                blocks,
                open,
            } => {
                assert_eq!(summary, "Outer");
                assert!(!open);
                assert_eq!(blocks.len(), 1, "the nested block stands within");
                match &blocks[0] {
                    DiscussionBlock::Details {
                        summary,
                        blocks,
                        open,
                    } => {
                        assert_eq!(summary, "In");
                        assert!(!open);
                        assert_eq!(*blocks, vec![DiscussionBlock::Prose("inner\n".to_owned())]);
                    }
                    DiscussionBlock::Prose(_) => panic!("expected the nested details"),
                }
            }
            DiscussionBlock::Prose(_) => panic!("expected the outer details"),
        }
    }

    /// A mid-line nested tag balances the depth like any other: the
    /// closing tag that empties it is the block's own, and whatever
    /// stands after that closing tag on its line joins the prose —
    /// never lost.
    #[test]
    fn the_mid_line_tags_balance_and_the_rest_joins_the_prose() {
        let markdown =
            "<details>\n<summary>S</summary>\na <details>b</details> c\n</details> trailing";
        let blocks = split_discussion_blocks(markdown);
        assert_eq!(blocks.len(), 2, "the block, then the prose after it");
        match &blocks[0] {
            DiscussionBlock::Details {
                summary, blocks, ..
            } => {
                assert_eq!(summary, "S");
                // The mid-line nested tag stands as content's text —
                // not a line-opening block — but it balanced the depth,
                // so the body carries it whole.
                match &blocks[0] {
                    DiscussionBlock::Prose(text) => {
                        assert!(text.contains("a <details>b</details> c"), "{text:?}");
                    }
                    DiscussionBlock::Details { .. } => panic!("expected prose"),
                }
            }
            DiscussionBlock::Prose(_) => panic!("expected the block"),
        }
        match &blocks[1] {
            DiscussionBlock::Prose(text) => assert_eq!(text.trim(), "trailing"),
            DiscussionBlock::Details { .. } => panic!("expected the trailing prose"),
        }
    }

    /// The summary stands as the header only when it precedes any
    /// nested block's: a nested `<details>` standing first leaves the
    /// outer block without one — the plain header stands, and the
    /// stray summary tag rides the body's text.
    #[test]
    fn the_summary_stands_only_before_a_nested_block() {
        let nested_first = split_discussion_blocks(
            "<details>\n<details>\n<summary>In</summary>\ninner\n</details>\n</details>",
        );
        match &nested_first[0] {
            DiscussionBlock::Details { summary, .. } => {
                assert_eq!(summary, "Details", "the outer block carries no summary");
            }
            DiscussionBlock::Prose(_) => panic!("expected the outer details"),
        }

        // The empty summary tag stands under the plain header too.
        let empty = split_discussion_blocks("<details>\n<summary></summary>\nB\n</details>");
        match &empty[0] {
            DiscussionBlock::Details { summary, .. } => assert_eq!(summary, "Details"),
            DiscussionBlock::Prose(_) => panic!("expected the details"),
        }
    }

    /// The body's HTML rides through as content's text — tables, bold,
    /// the whole armory: the parse keeps it whole, and the Markdown
    /// view beneath stands it up as HTML the way the pane renders the
    /// conversation's own.
    #[test]
    fn the_html_rides_the_body_whole() {
        let markdown = "<details>\n<summary>Log</summary>\n\n<table><tr><td>cell</td></tr></table>\n\nsee <b>bold</b>\n\n</details>";
        let blocks = split_discussion_blocks(markdown);
        match &blocks[0] {
            DiscussionBlock::Details {
                summary, blocks, ..
            } => {
                assert_eq!(summary, "Log");
                // The body stands as its prose — the HTML within it
                // rides whole for the Markdown view to stand up.
                assert_eq!(blocks.len(), 1);
                match &blocks[0] {
                    DiscussionBlock::Prose(text) => {
                        assert!(
                            text.contains("<table><tr><td>cell</td></tr></table>"),
                            "{text:?}"
                        );
                        assert!(text.contains("see <b>bold</b>"), "{text:?}");
                    }
                    DiscussionBlock::Details { .. } => panic!("expected prose"),
                }
            }
            DiscussionBlock::Prose(_) => panic!("expected the details"),
        }
    }

    /// A tag name running into other letters is no tag at all:
    /// `<detailsfoo` stands as ordinary prose, and the block beneath a
    /// real `<details>` is untouched by it.
    #[test]
    fn a_name_running_into_other_letters_is_no_tag() {
        let blocks = split_discussion_blocks(
            "<detailsfoo>\n\n<details>\n<summary>S</summary>\nB\n</details>",
        );
        assert!(
            matches!(&blocks[0], DiscussionBlock::Prose(text) if text.contains("<detailsfoo>"))
        );
        assert!(matches!(&blocks[1], DiscussionBlock::Details { summary, .. } if summary == "S"));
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
