//! The pull request's own page — the request's opening, fetched from
//! GitHub — beside the text helpers the page's Markdown bodies share:
//! the posting-time reading and the emoji shortcodes. These are the
//! request's own words, not the diff's feedback: the review threads
//! and the reviews ride their own fetches ([`super::threads`],
//! [`super::reviews`]), and the conversation comments — the ones
//! posted on the request itself — ride this fetch too, read by the
//! overview sheet ([`super::overview_sheet`]) alone. The sheet's
//! comment box posts anew onto the same conversation from here.
//!
//! The fetch stands up on the session's start and keeps its answer on
//! the session's state — the overview sheet reads it, no other surface
//! of the page does. The root's PR watcher raises
//! [`note_pr_request_updated`](ReviewScreen::note_pr_request_updated)
//! when the request the page reviews moves: a fetch already landed
//! refreshes, keeping the answer current.

use std::borrow::Cow;
use std::rc::Rc;

use gpui_kit::{AppContext as _, Context, Focusable as _, WeakEntity, Window};

use crate::{activity::Activity, app::Toast, dispatch, worker};

use super::{CommentInput, ReviewScreen};

impl ReviewScreen {
    /// Fetch the pull request's own page: the answer stands on the
    /// session's state — the overview sheet reads it. Guarded
    /// — a fetch in flight is not queued behind, and a target that is no
    /// pull request has nothing to fetch. The status bar carries the
    /// fetch from its start to its end. The failure toasts the API's
    /// complaint; the session simply stands without an answer until one
    /// lands.
    pub(super) fn fetch_discussion(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if !self.feedback.begin_discussion_fetch() {
            return;
        }
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::FetchPullRequestDiscussion {
                repo,
                number,
                reply: tx,
            },
            rx,
            dispatch::Crossing {
                bar: Some((
                    Activity::Discussion,
                    "Fetching the pull request…".to_owned(),
                )),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.feedback.end_discussion_fetch();
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(move |screen: &mut Self, outcome, cx| {
                    screen.feedback.end_discussion_fetch();
                    // The fetch's business ends with the answer, whatever
                    // the answer was.
                    match outcome {
                        Some(worker::Outcome::PullRequestDiscussion(Ok(discussion))) => {
                            screen.note_discussion_landed(discussion);
                        }
                        Some(worker::Outcome::PullRequestDiscussion(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                Toast::Error,
                                format!("could not load the pull request's overview: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away
                        // mid-fetch: the header stands without its item
                        // until an answer lands.
                        _ => {}
                    }
                    cx.notify();
                }),
            },
        );
    }

    /// A description fetch landed with an answer: the session's state
    /// stands over it, replacing whatever stood before. Crate-visible:
    /// the root's tests stand a description up without the network's
    /// round trip.
    pub(crate) fn note_discussion_landed(
        &mut self,
        discussion: rediff_core::github::PullRequestDiscussion,
    ) {
        self.feedback.note_discussion_landed(discussion);
    }

    /// The root's PR watcher raised an update for the request this
    /// page reviews: each fetch already landed refreshes — the session
    /// stands the fresh description, the sidebar's list the fresh
    /// reviews — while one that never landed stands until the start's
    /// fetch does anyway. A fetch in flight is left to land; its answer
    /// is the fresh list all the same. The description and the reviews
    /// refresh on their own footing: one's state never gates the
    /// other's.
    pub fn note_pr_request_updated(&mut self, cx: &mut Context<Self>) {
        // Each fetch guards its own in-flight footing — a fetch in
        // flight is left to land; its answer is the fresh list all the
        // same.
        if self.feedback.discussion_fetched() {
            self.fetch_discussion(cx);
        }
        if self.feedback.reviews_fetched() {
            self.fetch_reviews(cx);
        }
    }

    /// The overview sheet's comment box's post: the textarea's text
    /// rides the worker to GitHub as a conversation comment on the
    /// request — posted on the request itself, the shape the sheet's
    /// conversation carries. One post stands at a time: a second press
    /// while the first runs stands down, and an empty box posts
    /// nothing. The status bar carries the post from its start to its
    /// end. The answer: success empties the box and refreshes the
    /// discussion, so the comment stands in the conversation a moment
    /// later; the failure toasts the API's complaint and leaves the
    /// text standing for another try.
    pub(super) fn post_overview_comment(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        let Some(input) = self.overview_comment_input.clone() else {
            return;
        };
        let body = input.read(cx).value(cx).trim().to_owned();
        if body.is_empty() || self.posting_comment {
            return;
        }
        self.posting_comment = true;
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::PostPullRequestComment {
                repo,
                number,
                body,
                reply: tx,
            },
            rx,
            dispatch::Crossing {
                bar: Some((Activity::PostComment, "Posting comment…".to_owned())),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.posting_comment = false;
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(move |screen: &mut Self, outcome, cx| {
                    // The post's business ends with the answer, whatever
                    // the answer was.
                    screen.posting_comment = false;
                    match outcome {
                        Some(worker::Outcome::CommentPosted(Ok(()))) => {
                            // The box empties — the round trip rides the
                            // window handle — and the discussion refreshes:
                            // the comment stands in it a moment later.
                            if let Some(input) = screen.overview_comment_input.clone() {
                                let window_handle = screen.window_handle;
                                let _ = window_handle.update(cx, |_, window, cx| {
                                    input.update(cx, |input, cx| {
                                        input.set_value("", window, cx);
                                    });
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
                }),
            },
        );
    }

    /// The comment box's cancel: the text goes, the box stands empty
    /// for another try.
    pub(super) fn cancel_overview_comment(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.overview_comment_input.clone() else {
            return;
        };
        let window_handle = self.window_handle;
        let _ = window_handle.update(cx, |_, window, cx| {
            input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
        });
    }

    /// Open the edit composer beneath the conversation comment
    /// `comment_id` carries: the box takes the comment's current text
    /// and focuses itself. The composer is written where it sits,
    /// never in a popup — the review sheet's edit composer's own
    /// shape.
    pub(super) fn start_overview_edit(
        &mut self,
        comment_id: u64,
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
        self.feedback.open_overview_edit_draft(comment_id, input);
        cx.notify();
    }

    /// Discard the open edit composer without saving.
    pub(super) fn cancel_overview_edit(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_overview_edit_draft();
        cx.notify();
    }

    /// Save the open edit composer: the box's text rewrites the
    /// conversation comment it stands beneath — the composer closes
    /// either way, the new body standing over the comment at once, and
    /// the refusal restoring the old, toasting the API's complaint in
    /// as many words.
    pub(super) fn save_overview_edit(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_overview_edit_draft() else {
            return;
        };
        let body = draft.input.read(cx).value(cx).trim().to_owned();
        cx.notify();
        if body.is_empty() {
            // Nothing to edit with: the composer simply closes.
            return;
        }
        self.update_conversation_comment(draft.parent_database_id, body, cx);
    }

    /// Rewrite the conversation comment `comment_id` carries: the new
    /// body stands over it at once, the old body standing against the
    /// refusal's restore — the thread's edit's own footing, on the
    /// conversation's own endpoint.
    pub(super) fn update_conversation_comment(
        &mut self,
        comment_id: u64,
        new_body: String,
        cx: &mut Context<Self>,
    ) {
        // The edit keys on the comment's ID alone — a target that is
        // no pull request carries no conversation to edit.
        if self.pr_number().is_none() {
            return;
        }
        // The comment's old body stands against the restore; a comment
        // the discussion no longer carries stands no edit.
        let Some(old_body) = self.feedback.conversation_comment_body(comment_id) else {
            return;
        };
        if old_body == new_body {
            // Nothing changed: the comment stands as it is.
            return;
        }
        self.feedback
            .set_conversation_comment_body(comment_id, &new_body);
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::UpdatePullRequestComment {
            repo,
            comment_id,
            body: new_body,
            reply: tx,
        }) {
            // The worker is gone: the edit reverts with the toast.
            self.feedback
                .set_conversation_comment_body(comment_id, &old_body);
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
                    match outcome {
                        Some(worker::Outcome::CommentUpdated(Ok(()))) => {
                            // The edit is on GitHub: the next fetch
                            // carries the new body as its own.
                        }
                        Some(worker::Outcome::CommentUpdated(Err(err))) => {
                            // The refusal reverts the body and toasts
                            // its complaint.
                            screen
                                .feedback
                                .set_conversation_comment_body(comment_id, &old_body);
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
                            screen
                                .feedback
                                .set_conversation_comment_body(comment_id, &old_body);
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

    /// Withdraw the conversation comment `comment_id` carries: the
    /// comment leaves the discussion at once — the removal stands
    /// optimistic — and the refusal reverts it through the refetch,
    /// toasting the API's complaint in as many words.
    pub(super) fn delete_conversation_comment(&mut self, comment_id: u64, cx: &mut Context<Self>) {
        // A target that is no pull request carries no conversation to
        // withdraw from.
        if self.pr_number().is_none() {
            return;
        }
        // The comment leaves the conversation at once; one the
        // discussion no longer carries stands no withdrawal.
        if !self.feedback.remove_conversation_comment(comment_id) {
            return;
        }
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::DeletePullRequestComment {
            repo,
            comment_id,
            reply: tx,
        }) {
            // The worker is gone: the removal reverts with the toast —
            // the refetch stands the comment back up.
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            self.fetch_discussion(cx);
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    match outcome {
                        Some(worker::Outcome::CommentDeleted(Ok(()))) => {
                            // The comment is gone from GitHub: nothing
                            // stands — the next fetch carries no news
                            // of it.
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
                            screen.fetch_discussion(cx);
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
                            screen.fetch_discussion(cx);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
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

/// A stamp's age as the page reads it at a glance: relative to now —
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

/// The age between two epoch seconds as the page's words: under a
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
/// the shape is `None`, and the row stands with the stamp as it is.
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

#[cfg(test)]
mod tests {
    use super::{
        DAY, HOUR, MINUTE, format_timestamp, relative_age, replace_emoji_shortcodes,
        stamp_epoch_secs,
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
}
