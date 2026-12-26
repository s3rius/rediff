//! The review sheet: a pull request review's own page — its message and
//! every comment it carries — sliding in from the left when the
//! sidebar's reviews list picks a row. The sheet answers what a single
//! jump could not: a review with a dozen comments showed one landing
//! spot, and the comment-only reviews' messages stood nowhere at all.
//!
//! Every comment the review carries stands in it — roots over their
//! replies, the replies padded to the right of the message they answer
//! — and every comment whose anchor line stands in the installed view
//! carries the jump arrow at its corner: the click closes the sheet and
//! travels the diff to the line. A comment whose anchor moved out of
//! the view wears its reason's tag above its message — the same
//! verdict the diff's displaced pins ride.
//!
//! The replies post through the threads' own footing: the sheet's
//! composer stands in the sheet, the post rides
//! [`ReviewScreen::reply_to_thread_comment`], and the optimistic card
//! stands beneath the comment it answers — the very card the diff's
//! inline thread would stand. The composer is the sheet's own: the
//! inline threads' composer stands beside it, never shared.
//!
//! The sheet's body is an entity view: the window's sheet layer only
//! re-renders when the window state changes, so the view observes the
//! screen — a poll that brings a reply back, a fetch that lands a
//! review — and re-renders through its own notification.

use std::collections::{HashMap, HashSet};

use gpui_kit::{
    App, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement, Render, WeakEntity,
    Window,
    component::{
        ActiveTheme as _, Placement, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        diff::DiffSide,
        h_flex,
        scroll::ScrollableElement as _,
        sheet::Sheet,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::*,
};

use rediff_core::{
    SplitChunk,
    github::{PullRequestReview, ReviewCommentSide, ReviewThread, ThreadComment},
};

use crate::{
    entity,
    ui::{avatar, tag},
};

use super::{
    CommentInput, ReviewScreen,
    comment_controls::{
        CommentSurface, comment_action_row, comment_copy_control, edit_composer, reply_composer,
    },
    discussion,
    feedback::{OptimisticReply, ThreadPinReason, reply_roots, thread_anchor_resolves},
    sheet,
    view::{author_name, render_body_segments},
};

/// The fraction of the window the sheet covers: a review's comments
/// need width — the message and its replies ride one column.
const SHEET_FRACTION: f32 = 0.4;

// ----------------------------------------------------------------------
// The shapes the sheet carries
// ----------------------------------------------------------------------

/// The anchor's verdict over the split — the sheet's stand on a
/// comment's line. The jump reaches every chunk of the split — it
/// carries the view to the chunk that holds the line — so the verdict
/// reads the split's whole carry, never the installed view alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentPlacement {
    /// The split carries the anchor line — the comment jumps to it.
    Inline,
    /// No chunk of the split carries the anchor line: it moved with a
    /// re-split.
    Outdated,
    /// No anchor line — a file-level comment, nowhere to jump to.
    Unanchored,
}

impl CommentPlacement {
    /// The reason's tag the message wears above it — `None` for the
    /// stands that carry no mark: the jumpable ones ride their line,
    /// and a file-level comment has no anchor to have moved.
    const fn tag(self) -> Option<ThreadPinReason> {
        match self {
            Self::Outdated => Some(ThreadPinReason::Outdated),
            Self::Inline | Self::Unanchored => None,
        }
    }
}

/// The anchor's verdict: the split carries the line and the comment
/// stands jumpable; the split lost it and the comment stands outdated;
/// no anchor stands unanchored.
const fn comment_placement(resolves: bool, anchored: bool) -> CommentPlacement {
    match (anchored, resolves) {
        (false, _) => CommentPlacement::Unanchored,
        (true, true) => CommentPlacement::Inline,
        (true, false) => CommentPlacement::Outdated,
    }
}

/// One message the sheet draws — a review comment or a reply beneath
/// it: the author's face and name, the body, the jump's anchor, and
/// (for a root) the replies standing beneath it.
struct SheetMessage {
    /// The selector's stable key: the comment's database ID, or the
    /// in-flight reply's sequence — the ids never cross the sheet's.
    key: String,
    author: String,
    avatar_url: Option<String>,
    body: String,
    /// The posting stamp, when the message carries one — the
    /// reviewer's in-flight replies stand without one until GitHub
    /// confirms the post.
    created_at: Option<String>,
    /// The database ID the reply control and the placement map key on
    /// — `None` for the reviewer's in-flight replies: GitHub carries
    /// none of them yet.
    database_id: Option<u64>,
    /// The file, side, and line the message's jump rides — `None` for
    /// the file-level comments and the in-flight replies.
    anchor: Option<(String, DiffSide, u32)>,
    /// The reviewer's own reply standing in flight: `Some(true)` while
    /// the post weighs, `Some(false)` once GitHub has confirmed it.
    pending: Option<bool>,
    /// The replies beneath this message — a root's, flattened: a
    /// reply's reply rides with its root, the inline threads' own
    /// reading order.
    replies: Vec<Self>,
}

/// The review's own comments as the sheet's messages: the roots in
/// their own order, each over the replies nested beneath it — a reply
/// nests under its chain's root when the root stands among the
/// review's own comments (a reply's reply rides with the root, the
/// flat reading the inline threads carry), and a reply whose root
/// rides another review — or whose chain the threads lost — stands
/// flat: the thread's home stands in the root's review's sheet. The
/// reviewer's in-flight replies stand beneath the comment they answer,
/// newest last — wherever that comment stands in the sheet.
fn sheet_messages(
    review: &PullRequestReview,
    threads: &[ReviewThread],
    optimistic: &[OptimisticReply],
) -> Vec<SheetMessage> {
    // Every comment the threads carry, by database ID — the replies'
    // roots resolve through it.
    let by_database_id: HashMap<u64, &ThreadComment> = threads
        .iter()
        .flat_map(|thread| thread.comments.iter())
        .map(|comment| (comment.database_id, comment))
        .collect();
    // The replies' roots: every comment the threads mark as a reply
    // walks its chain to the root — the shared map the sidebar's
    // folding reads too.
    let root_of: HashMap<u64, u64> = reply_roots(threads);
    // The replies beneath each root, in the threads' own order.
    let mut replies_by_root: HashMap<u64, Vec<u64>> = HashMap::new();
    for thread in threads {
        for comment in &thread.comments {
            let Some(root_id) = root_of.get(&comment.database_id).copied() else {
                continue;
            };
            // A chain that ends at the comment itself lost its parent
            // to the threads' list: the comment stands alone, no root
            // carries it beneath itself.
            if root_id != comment.database_id {
                replies_by_root
                    .entry(root_id)
                    .or_default()
                    .push(comment.database_id);
            }
        }
    }
    // The review's own comment IDs — a reply nests under its root when
    // the root stands among them.
    let own_ids: HashSet<u64> = review.comments.iter().map(|comment| comment.id).collect();
    // The roots: the review's own comments that stand un-nested — a
    // thread's root, an unthreaded comment, a reply whose chain is
    // lost, or a reply whose root rides another review.
    let mut roots: Vec<SheetMessage> = review
        .comments
        .iter()
        .filter(|comment| {
            // The threads carry no reply mark on it: the comment
            // stands as a root of its own. A reply stands flat when
            // its chain ended at itself (the threads lost the parent)
            // or its root rides another review — the root's sheet
            // carries the thread.
            root_of
                .get(&comment.id)
                .is_none_or(|root_id| *root_id == comment.id || !own_ids.contains(root_id))
        })
        .map(|root| {
            // The threads' real replies, in the threads' own order.
            let replies: Vec<SheetMessage> = replies_by_root.get(&root.id).map_or_default(|ids| {
                ids.iter()
                    .filter_map(|id| by_database_id.get(id).copied())
                    .map(reply_message)
                    .collect()
            });
            SheetMessage {
                key: root.id.to_string(),
                author: root.author.clone(),
                avatar_url: root.avatar_url.clone(),
                body: root.body.clone(),
                created_at: Some(root.created_at.clone()),
                database_id: Some(root.id),
                anchor: root
                    .line
                    .map(|line| (root.path.clone(), side_of(root.side), line)),
                pending: None,
                replies,
            }
        })
        .collect();
    // The reviewer's in-flight replies stand beneath the comment they
    // answer — root or nested alike — the posting order, newest last;
    // one whose parent left the sheet stands flat rather than lost.
    for reply in optimistic {
        let message = SheetMessage {
            key: format!("optimistic-{}", reply.seq),
            author: "you".to_owned(),
            avatar_url: None,
            body: reply.body.clone(),
            created_at: None,
            database_id: None,
            anchor: None,
            pending: Some(!reply.posted),
            replies: Vec::new(),
        };
        match find_sheet_message_mut(&mut roots, reply.parent_database_id) {
            Some(parent) => parent.replies.push(message),
            None => roots.push(message),
        }
    }
    roots
}

/// The sheet message carrying the comment `database_id` answers — an
/// in-flight reply's parent — wherever it stands: a root or a reply
/// beneath one.
fn find_sheet_message_mut(
    messages: &mut [SheetMessage],
    database_id: u64,
) -> Option<&mut SheetMessage> {
    for message in messages.iter_mut() {
        if message.database_id == Some(database_id) {
            return Some(message);
        }
        if let Some(found) = find_sheet_message_mut(&mut message.replies, database_id) {
            return Some(found);
        }
    }
    None
}

/// A thread's reply as the sheet's message: the flat reading — its own
/// author, body, and anchor, no replies beneath (the chain's root
/// carries the whole beneath it).
fn reply_message(comment: &ThreadComment) -> SheetMessage {
    SheetMessage {
        key: comment.database_id.to_string(),
        author: comment.author.clone(),
        avatar_url: comment.avatar_url.clone(),
        body: comment.body.clone(),
        created_at: Some(comment.created_at.clone()),
        database_id: Some(comment.database_id),
        anchor: comment
            .line
            .map(|line| (comment.path.clone(), side_of(comment.side), line)),
        pending: None,
        replies: Vec::new(),
    }
}

/// The comment's side as the diff viewer reads it.
const fn side_of(side: ReviewCommentSide) -> DiffSide {
    match side {
        ReviewCommentSide::Original => DiffSide::Original,
        ReviewCommentSide::Modified => DiffSide::Modified,
    }
}

/// Every message in the sheet's walk — the roots and every reply
/// beneath them, however deep the nesting stands.
fn sheet_message_walk(messages: &[SheetMessage]) -> Vec<&SheetMessage> {
    let mut walked = Vec::new();
    for message in messages {
        walked.push(message);
        walked.extend(sheet_message_walk(&message.replies));
    }
    walked
}

/// One render's read of the screen: the review's messages, the handle
/// the placement judgement rides, and the sheet composer's stand.
struct SheetSnapshot {
    review: Option<PullRequestReview>,
    messages: Vec<SheetMessage>,
    reviewer_avatar: Option<String>,
    /// The comment the sheet's open composer answers, and its box —
    /// the screen's sheet-side draft, read once per render.
    reply_parent: Option<u64>,
    reply_input: Option<Entity<CommentInput>>,
    /// Which of the messages' anchor lines the split's chunks still
    /// carry — the verdict the jump and the outdated mark ride, keyed
    /// by the comment's database ID.
    resolves: HashMap<u64, bool>,
    /// The reviewer's stands over the messages' `<details>` blocks —
    /// the screen's own map, read once per render like the composer's.
    details_open: HashMap<String, bool>,
    /// The reviewer's login — the messages their own name stands on
    /// carry the edit and the withdrawal.
    reviewer_login: Option<String>,
    /// The message the sheet's open edit composer stands beneath, and
    /// its box — the screen's sheet-side draft, read once per render.
    edit_parent: Option<u64>,
    edit_input: Option<Entity<CommentInput>>,
}

/// One render's read of the screen for the sheet `review_id` carries:
/// the review, its messages nested over the threads' and the
/// reviewer's replies, the composer stands, and the handles the
/// placement judgements ride.
fn sheet_snapshot(screen: &ReviewScreen, review_id: u64) -> SheetSnapshot {
    let review = screen.feedback.reviews().and_then(|reviews| {
        reviews
            .iter()
            .find(|review| review.id == review_id)
            .cloned()
    });
    let empty_threads: Vec<ReviewThread> = Vec::new();
    let threads = screen.feedback.threads().unwrap_or(&empty_threads);
    let messages = review.as_ref().map_or_default(|review| {
        sheet_messages(review, threads, screen.feedback.optimistic_replies())
    });
    // The anchor-resolve map: the verdict the jump and the outdated
    // mark ride — computed once per render, off the split's raw diffs.
    let chunks: &[SplitChunk] = screen.diff_view.chunks().map_or(&[], Vec::as_slice);
    let mut resolves: HashMap<u64, bool> = HashMap::new();
    for message in sheet_message_walk(&messages) {
        if let (Some(id), Some((path, side, line))) = (message.database_id, &message.anchor) {
            resolves.insert(
                id,
                thread_anchor_resolves(chunks, path, *side, *line as usize),
            );
        }
    }
    SheetSnapshot {
        reply_parent: screen
            .feedback
            .sheet_reply_draft()
            .map(|draft| draft.parent_database_id),
        reply_input: screen
            .feedback
            .sheet_reply_draft()
            .map(|draft| draft.input.clone()),
        reviewer_avatar: screen.reviewer.avatar_url.clone(),
        resolves,
        details_open: screen.details_open.clone(),
        reviewer_login: screen.reviewer.login.clone(),
        edit_parent: screen
            .feedback
            .sheet_edit_draft()
            .map(|draft| draft.parent_database_id),
        edit_input: screen
            .feedback
            .sheet_edit_draft()
            .map(|draft| draft.input.clone()),
        review,
        messages,
    }
}

// ----------------------------------------------------------------------
// The sheet itself
// ----------------------------------------------------------------------

/// The review sheet's body: one review's message and comments, read
/// off the screen at every render. The view observes the screen — the
/// sheet layer only re-renders when the window state changes — so a
/// poll's reply or a fetch's landing redraws it through the view's own
/// notification.
struct ReviewSheetView {
    weak: WeakEntity<ReviewScreen>,
    review_id: u64,
    /// The screen's observation, standing with the view: dropping the
    /// subscription would silence the sheet. The screen's every
    /// notification re-renders it through it — the poll that brings a
    /// reply back, the fetch that lands a review, the reply the
    /// reviewer posts from the sheet itself. Never read — it stands
    /// only to be dropped with the view.
    _observation: Option<gpui_kit::Subscription>,
}

impl ReviewSheetView {
    fn new(weak: WeakEntity<ReviewScreen>, review_id: u64, cx: &mut Context<Self>) -> Self {
        let observation = weak
            .upgrade()
            .map(|screen| cx.observe(&screen, |_, _, cx| cx.notify()));
        Self {
            weak,
            review_id,
            _observation: observation,
        }
    }
}

impl Render for ReviewSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = self.weak.clone();
        let review_id = self.review_id;
        // One read of the screen: the review, its messages nested over
        // the threads' and the reviewer's replies, the composer's
        // stand, and the handles the placement judgements ride.
        let snapshot =
            entity::read_weak(Some(&weak), cx, |screen| sheet_snapshot(screen, review_id));
        let Some(snapshot) = snapshot else {
            // The screen went underneath the sheet: nothing stands.
            return div().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let weak_render = self.weak.clone();
        let description = snapshot
            .review
            .as_ref()
            .filter(|review| !review.body.trim().is_empty());
        v_flex()
            .size_full()
            .debug_selector(|| "review-sheet".to_owned())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .debug_selector(|| "review-sheet-body".to_owned())
                    // The review's message — its description — over
                    // the comments, the details folding riding it
                    // alike.
                    .when_some(description, |this, review| {
                        this.child(
                            div()
                                .debug_selector(|| "review-sheet-description".to_owned())
                                .child(render_body_segments(
                                    &discussion::replace_emoji_shortcodes(&review.body),
                                    &format!("review-sheet-description-{}", review.id),
                                    "",
                                    &snapshot.details_open,
                                    Some(&weak_render),
                                    cx,
                                )),
                        )
                    })
                    // A review carrying neither message nor comment
                    // stands the quiet line.
                    .when(
                        snapshot.messages.is_empty() && description.is_none(),
                        |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child("This review carries no comments."),
                            )
                        },
                    )
                    .children(
                        snapshot
                            .messages
                            .iter()
                            .map(|message| sheet_message(message, &snapshot, &weak_render, cx)),
                    ),
            )
            .into_any_element()
    }
}

/// One message as the sheet draws it: the author's face, name, and
/// posting time over the body, the copy control and the jump arrow at
/// the line's right when the anchor line stands in the installed view,
/// the reason's tag above the message when the anchor moved out of it,
/// and the reply control — with the composer and the replies beneath.
fn sheet_message(
    message: &SheetMessage,
    snapshot: &SheetSnapshot,
    weak_screen: &WeakEntity<ReviewScreen>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    // GitHub's shape: the emoji shortcodes stand up as the emoji
    // themselves before the Markdown reads them.
    let body = discussion::replace_emoji_shortcodes(&message.body);
    // The placement: the anchor's verdict over the split.
    let placement = sheet_placement(message, snapshot);
    // The author line, the copy control and the jump's arrow riding at
    // its right — the copy at the message's top, the arrow in the
    // corner.
    let author_line = sheet_author_line(message, snapshot, cx)
        .child(div().flex_1())
        .when_some(
            comment_copy_control(message.database_id, &message.body, CommentSurface::Sheet),
            gpui_kit::ParentElement::child,
        )
        .when_some(sheet_jump(message, placement, weak_screen), |this, jump| {
            this.child(jump)
        });
    // The controls — Reply on every comment GitHub carries, Edit and
    // Delete on the reviewer's own — the shared row both surfaces ride.
    // The in-flight replies carry none: GitHub has nothing to act on
    // yet (their database_id stands None).
    let action_row = comment_action_row(
        &message.author,
        snapshot.reviewer_login.as_deref(),
        message.database_id,
        &message.body,
        CommentSurface::Sheet,
        Some(weak_screen),
    );
    // The reply composer, when it answers this message.
    let reply_box = (snapshot.reply_parent == message.database_id && message.database_id.is_some())
        .then(|| {
            reply_composer(
                snapshot.reply_input.as_ref(),
                CommentSurface::Sheet,
                Some(weak_screen),
            )
        });
    // The edit composer, when it stands beneath this message.
    let edit_box = (snapshot.edit_parent == message.database_id && message.database_id.is_some())
        .then(|| {
            edit_composer(
                snapshot.edit_input.as_ref(),
                CommentSurface::Sheet,
                Some(weak_screen),
            )
        });

    let mut element = v_flex()
        .debug_selector(move || format!("review-sheet-message-{}", message.key))
        .gap_1()
        .child(author_line);
    // The reason's tag above the message when the anchor moved out of
    // the installed view.
    if let Some(reason) = placement.tag() {
        element = element.child(
            div()
                .debug_selector(move || format!("review-sheet-tag-{}", message.key))
                .child(Tag::warning().outline().small().child(reason.label())),
        );
    }
    element = element
        .child(render_body_segments(
            &body,
            &format!("review-sheet-{}", message.key),
            "",
            &snapshot.details_open,
            Some(weak_screen),
            cx,
        ))
        .when_some(action_row, gpui_kit::ParentElement::child);
    if let Some(reply_box) = reply_box {
        element = element.child(reply_box);
    }
    if let Some(edit_box) = edit_box {
        element = element.child(edit_box);
    }
    // The replies beneath, padded to the right of the message they
    // answer — the inline threads' own indentation.
    if !message.replies.is_empty() {
        element = element.child(
            v_flex()
                .debug_selector(move || format!("review-sheet-replies-{}", message.key))
                .pl_6()
                .gap_2()
                .children(
                    message
                        .replies
                        .iter()
                        .map(|reply| sheet_message(reply, snapshot, weak_screen, cx)),
                ),
        );
    }
    element.into_any_element()
}

/// The anchor's verdict for one message over the split: the jump
/// reaches every chunk of it, so the verdict rides the split's own
/// carry — [`thread_anchor_resolves`] behind it — never the installed
/// view's render.
fn sheet_placement(message: &SheetMessage, snapshot: &SheetSnapshot) -> CommentPlacement {
    if message.anchor.is_none() {
        return comment_placement(false, false);
    }
    let resolves = message
        .database_id
        .and_then(|id| snapshot.resolves.get(&id))
        .copied()
        .unwrap_or(false);
    comment_placement(resolves, true)
}

/// The author line: the face (the reviewer's own for the in-flight
/// replies), the name's link, and the posting time over the absolute
/// stamp's tooltip.
fn sheet_author_line(
    message: &SheetMessage,
    snapshot: &SheetSnapshot,
    cx: &gpui_kit::App,
) -> gpui_kit::Div {
    let muted = cx.theme().muted_foreground;
    let pending = message.pending.is_some();
    let avatar = if pending {
        avatar::comment_avatar(snapshot.reviewer_avatar.as_deref(), "you", cx)
    } else {
        avatar::comment_avatar(message.avatar_url.as_deref(), &message.author, cx)
    };
    let name = if pending {
        div()
            .text_sm()
            .text_color(muted)
            .child("you")
            .into_any_element()
    } else {
        author_name(
            "review-sheet",
            message.database_id.unwrap_or_default(),
            &message.author,
            cx,
        )
    };
    let time = message.created_at.as_deref().map(|created_at| {
        let relative = discussion::relative_time(created_at);
        let absolute = discussion::format_timestamp(created_at);
        (relative, absolute)
    });
    h_flex()
        .gap_2()
        .items_center()
        .min_w_0()
        .child(avatar)
        .child(name)
        .when_some(time, |this, (relative, absolute)| {
            this.child(
                div()
                    .id(format!("review-sheet-time-{}", message.key))
                    .tooltip(move |_, cx| {
                        cx.new(|_| gpui_kit::component::tooltip::Tooltip::new(absolute.clone()))
                            .into()
                    })
                    .text_xs()
                    .text_color(muted)
                    .child(relative),
            )
        })
        // The posting stand rides the in-flight replies.
        .when(message.pending == Some(true), |this| {
            this.child(div().text_xs().text_color(muted).child("posting…"))
        })
}

/// The jump: the arrow stands in the corner when the anchor line
/// renders — the click closes the sheet and travels the diff.
fn sheet_jump(
    message: &SheetMessage,
    placement: CommentPlacement,
    weak_screen: &WeakEntity<ReviewScreen>,
) -> Option<gpui_kit::AnyElement> {
    let jumpable = placement == CommentPlacement::Inline && message.anchor.is_some();
    jumpable.then(|| {
        let weak_jump = weak_screen.clone();
        let anchor = message.anchor.clone();
        Button::new(format!("review-sheet-jump-{}", message.key))
            .debug_selector(move || format!("review-sheet-jump-{}", message.key))
            .ghost()
            .xsmall()
            .icon(gpui_kit::assets::IconName::ArrowUpRight)
            // The ghost variant's resting foreground sinks into the
            // sheet's ground — the arrow stands white, the icon
            // riding the button's text colour.
            .text_color(gpui_kit::white())
            .tooltip("Jump to comment")
            .accessibility_label("Jump to comment")
            .on_click(move |_, window, cx| {
                // The outer closure is `Fn`: the inner one gets its own
                // copies per click.
                let weak_jump = weak_jump.clone();
                let anchor = anchor.clone();
                entity::with_weak(Some(&weak_jump), cx, move |screen, cx| {
                    // The sheet closes beneath the jump — the diff
                    // stands whole where it lands.
                    sheet::close_active(window, cx);
                    if let Some((path, side, line)) = anchor {
                        screen.jump_to_comment(&path, side, line as usize, line as usize, cx);
                    }
                });
            })
            .into_any_element()
    })
}

// ----------------------------------------------------------------------
// The screen's side: the open, the close, and the composer
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// Open the review `review_id`'s sheet: its message and every
    /// comment it carries, sliding in from the left. A sheet already
    /// standing gives its place — the overlay keeps the list
    /// unreachable while one stands, so this is the belt to the
    /// overlay's braces.
    pub(super) fn open_review_sheet(
        &self,
        review_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        sheet::close_active(window, cx);
        // The screen's own handle rides the sheet: the view reads the
        // screen through it. A session without one stands no sheet —
        // the root sets the handle right after construction, so a click
        // never meets it missing.
        let Some(weak) = self.weak_self.clone() else {
            return;
        };
        // The view stands up once, here — the builder reuses it: the
        // sheet module's liveness discipline.
        let view = cx.new(|cx| ReviewSheetView::new(weak.clone(), review_id, cx));
        window.open_sheet_at(
            Placement::Left,
            cx,
            review_sheet_builder(weak, review_id, view),
        );
    }

    /// Open the sheet's reply composer beneath the comment
    /// `database_id` carries: the box takes the reply's text and
    /// focuses itself. The sheet's composer stands on the sheet's own
    /// draft — the inline threads' composer stands beside it, never
    /// shared with it.
    pub(super) fn start_sheet_reply(
        &mut self,
        database_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = self.weak_self.clone();
        let input = cx.new(|cx| CommentInput::new(window, cx, "Write a reply…", weak));
        input.focus_handle(cx).focus(window, cx);
        self.feedback.open_sheet_reply_draft(database_id, input);
        cx.notify();
    }

    /// Discard the sheet's open reply composer without posting.
    pub(super) fn cancel_sheet_reply(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_sheet_reply_draft();
        cx.notify();
    }

    /// Save the sheet's open reply composer: the box's text posts as a
    /// reply under the comment it stands beneath — the composer closes
    /// either way, the optimistic card standing in its place.
    pub(super) fn save_sheet_reply(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_sheet_reply_draft() else {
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

    /// Open the sheet's edit composer beneath the message `database_id`
    /// carries: the box takes the message's current text and focuses
    /// itself. The composer is written where it sits, never in a popup —
    /// the sheet's reply composer's own shape.
    pub(super) fn start_sheet_edit(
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
        self.feedback.open_sheet_edit_draft(database_id, input);
        cx.notify();
    }

    /// Discard the sheet's open edit composer without saving.
    pub(super) fn cancel_sheet_edit(&mut self, cx: &mut Context<Self>) {
        self.feedback.close_sheet_edit_draft();
        cx.notify();
    }

    /// Save the sheet's open edit composer: the box's text rewrites the
    /// message it stands beneath — the composer closes either way, the
    /// new body standing over the message at once, and the refusal
    /// restoring the old, toasting the API's complaint in as many words.
    pub(super) fn save_sheet_edit(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.feedback.take_sheet_edit_draft() else {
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
}

/// The window's sheet builder for a review sheet: the sheet's title
/// bar carries the review's own header — the reviewer's face and name
/// over the verdict's tag and the posting time — and its body is the
/// review's view entity.
fn review_sheet_builder(
    weak: WeakEntity<ReviewScreen>,
    review_id: u64,
    view: Entity<ReviewSheetView>,
) -> impl Fn(Sheet, &mut Window, &mut App) -> Sheet + 'static {
    sheet::scaffold(SHEET_FRACTION, move |sheet, _, cx| {
        // The title's line: the review as the list's row reads it. A
        // review the list no longer carries stands the empty title —
        // the sheet's body carries the quiet line.
        let review = entity::read_weak(Some(&weak), cx, |screen| {
            screen.feedback.reviews().and_then(|reviews| {
                reviews
                    .iter()
                    .find(|review| review.id == review_id)
                    .cloned()
            })
        })
        .flatten();
        let title = review.map_or_else(
            || div().into_any_element(),
            |review| {
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(avatar::comment_avatar(
                        review.avatar_url.as_deref(),
                        &review.author,
                        cx,
                    ))
                    .child(author_name(
                        "review-sheet-title",
                        review_id,
                        &review.author,
                        cx,
                    ))
                    .child(tag::review_state_tag(review.state, cx))
                    .when_some(review.submitted_at.as_deref(), |this, submitted_at| {
                        // The posting time reads at a glance — `3 days
                        // ago` — over the absolute stamp's tooltip.
                        let relative = discussion::relative_time(submitted_at);
                        let absolute = discussion::format_timestamp(submitted_at);
                        this.child(
                            div()
                                .id(format!("review-sheet-title-time-{review_id}"))
                                .tooltip(move |_, cx| {
                                    cx.new(|_| {
                                        gpui_kit::component::tooltip::Tooltip::new(absolute.clone())
                                    })
                                    .into()
                                })
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(relative),
                        )
                    })
                    .into_any_element()
            },
        );
        sheet.title(title).child(view.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screens::review::SidebarSection;
    use rediff_core::github::{PullRequestReview, ReviewCommentSide, ReviewState, ReviewThread};

    /// A review for the messages tests: the ID and its comments.
    fn review(
        id: u64,
        comments: Vec<rediff_core::github::ReviewThreadComment>,
    ) -> PullRequestReview {
        PullRequestReview {
            id,
            author: format!("author_{id}"),
            avatar_url: None,
            state: ReviewState::Commented,
            body: "The message.".to_owned(),
            submitted_at: Some("2026-12-24T10:00:00Z".to_owned()),
            comments,
        }
    }

    /// A review comment riding the review.
    fn comment(id: u64) -> rediff_core::github::ReviewThreadComment {
        rediff_core::github::ReviewThreadComment {
            id,
            author: format!("author_{id}"),
            avatar_url: None,
            body: format!("comment {id}"),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "src/main.rs".to_owned(),
            line: Some(42),
            side: ReviewCommentSide::Modified,
        }
    }

    /// A thread comment: `reply_to` names the comment it answers.
    fn thread_comment(database_id: u64, reply_to: Option<&str>) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: format!("COMMENT_{database_id}"),
            author: format!("author_{database_id}"),
            avatar_url: None,
            body: format!("comment {database_id}"),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "src/main.rs".to_owned(),
            line: Some(42),
            side: ReviewCommentSide::Modified,
            reply_to: reply_to.map(str::to_owned),
        }
    }

    /// One thread over the given comments.
    fn thread(comments: Vec<ThreadComment>) -> ReviewThread {
        ReviewThread {
            node_id: format!("THREAD_{}", comments.len()),
            resolved: false,
            comments,
        }
    }

    /// The in-flight reply for the nesting tests.
    fn optimistic(seq: u64, parent_database_id: u64, posted: bool) -> OptimisticReply {
        OptimisticReply {
            seq,
            parent_database_id,
            body: "in flight".to_owned(),
            posted,
            comment_id: None,
        }
    }

    /// The roots stand in their own order, each over the thread's
    /// replies nested beneath it — and a comment the threads mark as
    /// a reply never stands as a root twice.
    #[test]
    fn the_roots_stand_with_their_replies_nested() {
        let review = review(1, vec![comment(10), comment(11), comment(12)]);
        let threads = [thread(vec![
            thread_comment(10, None),
            thread_comment(11, Some("COMMENT_10")),
            thread_comment(12, None),
        ])];
        let messages = sheet_messages(&review, &threads, &[]);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.key.clone())
                .collect::<Vec<_>>(),
            vec!["10", "12"],
            "the reply stands out of the roots"
        );
        assert_eq!(
            messages[0]
                .replies
                .iter()
                .map(|reply| reply.key.clone())
                .collect::<Vec<_>>(),
            vec!["11"],
            "the reply nests beneath the comment it answers"
        );
        assert_eq!(messages[0].replies[0].database_id, Some(11));
    }

    /// A reply's reply rides with its root: the chain flattens beneath
    /// the top comment, the inline threads' own reading order.
    #[test]
    fn a_reply_to_a_reply_rides_with_its_root() {
        let review = review(1, vec![comment(10), comment(11), comment(12)]);
        let threads = [thread(vec![
            thread_comment(10, None),
            thread_comment(11, Some("COMMENT_10")),
            thread_comment(12, Some("COMMENT_11")),
        ])];
        let messages = sheet_messages(&review, &threads, &[]);
        assert_eq!(messages.len(), 1, "the chain stands as one root");
        assert_eq!(
            messages[0]
                .replies
                .iter()
                .map(|reply| reply.key.clone())
                .collect::<Vec<_>>(),
            vec!["11", "12"],
            "both replies ride beneath the root, in the threads' order"
        );
    }

    /// A comment no thread carries stands as a root of its own — the
    /// honest default for the unthreaded ones.
    #[test]
    fn unthreaded_comments_stand_as_roots() {
        let review = review(1, vec![comment(10), comment(20)]);
        let threads = [thread(vec![thread_comment(10, None)])];
        let messages = sheet_messages(&review, &threads, &[]);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.key.clone())
                .collect::<Vec<_>>(),
            vec!["10", "20"],
            "the unthreaded comment stands as a root"
        );
    }

    /// The reviewer's in-flight replies stand beneath the comment they
    /// answer — root or nested alike — newest last, and carry no
    /// database ID or anchor: GitHub has nothing to jump to or answer
    /// yet. One whose parent left the sheet stands flat rather than
    /// lost.
    #[test]
    fn the_in_flight_replies_stand_beneath_the_comment_they_answer() {
        let review = review(1, vec![comment(10), comment(11)]);
        let threads = [thread(vec![
            thread_comment(10, None),
            thread_comment(11, Some("COMMENT_10")),
        ])];
        let optimistic = vec![
            optimistic(1, 11, false),
            optimistic(2, 10, true),
            optimistic(3, 99, false),
        ];
        let messages = sheet_messages(&review, &threads, &optimistic);
        // The root stands, and the parentless in-flight reply beside
        // it — the reply to 11 rides beneath 11, not out of the sheet.
        assert_eq!(
            messages.len(),
            2,
            "the root stands, and the parentless in-flight reply beside it"
        );
        let root = &messages[0];
        assert_eq!(root.key, "10");
        assert_eq!(
            root.replies
                .iter()
                .map(|reply| reply.key.clone())
                .collect::<Vec<_>>(),
            vec!["11", "optimistic-2"],
            "the real reply, then the in-flight one beneath the root"
        );
        assert_eq!(
            root.replies[1].pending,
            Some(false),
            "the confirmed post stands posted, no longer posting"
        );
        assert_eq!(root.replies[1].database_id, None);
        assert_eq!(root.replies[1].anchor, None);
        // The in-flight reply to the nested comment rides beneath it.
        assert_eq!(
            root.replies[0]
                .replies
                .iter()
                .map(|reply| reply.key.clone())
                .collect::<Vec<_>>(),
            vec!["optimistic-1"],
            "the nested comment carries the in-flight reply beneath it"
        );
        assert_eq!(
            root.replies[0].replies[0].pending,
            Some(true),
            "the unconfirmed post stands posting"
        );
        // The parentless in-flight reply stands flat.
        assert_eq!(messages[1].key, "optimistic-3");
        assert_eq!(messages[1].pending, Some(true));
        assert_eq!(messages[1].database_id, None);
    }

    /// An in-flight reply still weighing stands `posting`: the pending
    /// stand rides `!posted`.
    #[test]
    fn the_posting_stand_reads_off_the_confirmation() {
        let review = review(1, vec![comment(10)]);
        let optimistic = vec![optimistic(7, 10, false)];
        let messages = sheet_messages(&review, &[], &optimistic);
        assert_eq!(messages[0].replies.len(), 1);
        assert_eq!(
            messages[0].replies[0].pending,
            Some(true),
            "the unconfirmed post stands posting"
        );
    }

    /// The split's carry judges the placement: a chunk carries the
    /// line and the comment stands jumpable; no chunk carries it,
    /// outdated; no anchor, unanchored — whatever the installed view
    /// renders, the jump carrying the view to the chunk that holds
    /// the line.
    #[test]
    fn the_split_carry_judges_the_placement() {
        // The split carries the line: inline, and the comment jumps.
        assert_eq!(comment_placement(true, true), CommentPlacement::Inline);
        // The split lost the line: outdated.
        assert_eq!(comment_placement(false, true), CommentPlacement::Outdated);
        // No anchor at all: unanchored, whatever else stands.
        assert_eq!(comment_placement(true, false), CommentPlacement::Unanchored);
        assert_eq!(
            comment_placement(false, false),
            CommentPlacement::Unanchored
        );
    }

    /// The reason's tag: outdated wears its mark; the jumpable and the
    /// unanchored stand unmarked.
    #[test]
    fn the_reasons_tag_stands_on_the_outdated() {
        assert_eq!(
            CommentPlacement::Outdated.tag(),
            Some(ThreadPinReason::Outdated)
        );
        assert_eq!(CommentPlacement::Inline.tag(), None);
        assert_eq!(CommentPlacement::Unanchored.tag(), None);
    }

    /// A reply whose root rides another review stands flat in this
    /// review's sheet — the thread's home stands in the root's review,
    /// and the reply-created review carries its own post all the same.
    #[test]
    fn a_reply_whose_root_rides_another_review_stands_flat() {
        // The review carries nothing but the reply — a reply-created
        // review, GitHub's own filing of the reply under its own post.
        let review = review(2, vec![comment(11)]);
        let threads = [thread(vec![
            thread_comment(10, None),
            thread_comment(11, Some("COMMENT_10")),
        ])];
        let messages = sheet_messages(&review, &threads, &[]);
        assert_eq!(
            messages.iter().map(|m| m.key.clone()).collect::<Vec<_>>(),
            vec!["11"],
            "the reply stands flat — its root rides another review"
        );
        assert!(messages[0].replies.is_empty(), "nothing nests beneath it");
    }

    /// A reply whose chain the threads lost — its parent stands in no
    /// thread — stands flat rather than vanishing out of the sheet.
    #[test]
    fn a_reply_whose_chain_is_lost_stands_flat() {
        let review = review(1, vec![comment(11), comment(12)]);
        // The thread carries 12 answering 11, but 11 itself answers a
        // parent no thread carries: its climb ends at itself.
        let threads = [thread(vec![
            thread_comment(11, Some("COMMENT_LOST")),
            thread_comment(12, Some("COMMENT_11")),
        ])];
        let messages = sheet_messages(&review, &threads, &[]);
        // The chain-lost reply stands as a root of its own — and the
        // reply beneath it rides with it, the chain's top the climb
        // reaches.
        assert_eq!(
            messages.iter().map(|m| m.key.clone()).collect::<Vec<_>>(),
            vec!["11"],
            "the chain-lost reply stands as a root of its own"
        );
        assert_eq!(
            messages[0]
                .replies
                .iter()
                .map(|r| r.key.clone())
                .collect::<Vec<_>>(),
            vec!["12"],
            "the reply beneath rides with the chain-lost root"
        );
    }

    // ------------------------------------------------------------------
    // The sheet's standing: the window-root fixture and the render tests
    // ------------------------------------------------------------------

    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{Entity, Modifiers, base::Root, component::WindowExt};

    use crate::{chunk_display::fixtures::chunk_patch, worker::ReviewTarget};

    /// Park the executor and draw the window a few times: layout
    /// settles over frames, and the sheet only stands once the layer
    /// has drawn it.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// Whether the window carries an open sheet.
    fn sheet_open(cx: &mut gpui_kit::VisualTestContext) -> bool {
        cx.update(WindowExt::has_active_sheet)
    }

    /// A review comment anchored at `f.txt`'s line, for the render tests.
    fn anchored_comment(id: u64, line: Option<u32>) -> rediff_core::github::ReviewThreadComment {
        rediff_core::github::ReviewThreadComment {
            id,
            author: format!("author_{id}"),
            avatar_url: None,
            body: format!("comment {id}"),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "f.txt".to_owned(),
            line,
            side: ReviewCommentSide::Modified,
        }
    }

    /// A thread comment anchored at `f.txt`'s line, for the render tests.
    fn anchored_thread_comment(
        database_id: u64,
        line: u32,
        reply_to: Option<String>,
    ) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: format!("COMMENT_{database_id}"),
            author: format!("author_{database_id}"),
            avatar_url: None,
            body: format!("comment {database_id}"),
            created_at: "2026-12-24T10:00:00Z".to_owned(),
            path: "f.txt".to_owned(),
            line: Some(line),
            side: ReviewCommentSide::Modified,
            reply_to,
        }
    }

    /// A pull-request review screen on a window root that carries
    /// sheets: the chunk installed (f.txt's lines 3–17 rendered), the
    /// reviews and the threads seeded — what the open's fetches would
    /// stand up, minus the network.
    fn sheet_over(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (Entity<ReviewScreen>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        // Reduced motion: the sheet's entrance animation settles on its
        // first frame — mid-slide, the drawn sheet and the click's target
        // disagree, and the test's clock never carries the slide to its
        // end. The component's own sheet tests ride the same switch.
        cx.update(|cx| cx.set_reduce_motion(true));
        let worker = crate::worker::spawn();
        let stack = cx.new(|_| gpui_kit::base::NavStackState::new());
        let slot: Rc<RefCell<Option<Entity<ReviewScreen>>>> = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view({
            let slot = slot.clone();
            move |window, cx| {
                let screen = cx.new(|cx| {
                    ReviewScreen::new(
                        None,
                        stack,
                        window.window_handle(),
                        worker.clone(),
                        None,
                        std::path::PathBuf::from("."),
                        ReviewTarget::PullRequest {
                            number: 12,
                            title: "Add a thing".to_owned(),
                            base: "main".to_owned(),
                        },
                        gpui_kit::component::diff::DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                let weak = screen.downgrade();
                screen.update(cx, |screen, _| screen.set_weak_self(weak));
                *slot.borrow_mut() = Some(screen.clone());
                Root::new(screen, window, cx)
            }
        });
        let screen = slot.borrow().clone().expect("the screen was built");
        screen.update(cx, |screen, cx| {
            screen.session.finish_dispatch();
            screen
                .diff_view
                .set_chunks(Some(vec![rediff_core::SplitChunk {
                    title: "chunk 0".to_owned(),
                    diff: chunk_patch(10, "TEN"),
                    diff_without_tests: String::new(),
                    diff_only_tests: String::new(),
                    hunk_ids: vec![0],
                    test_hunks: Vec::new(),
                }]));
            let _ = screen.install_chunk(cx);
            screen.sidebar.toggle_section(SidebarSection::Reviews);
        });
        // The review over its two comments — one anchored at a rendered
        // line, one at a line the installed view does not carry — and
        // the thread over the first comment's reply.
        screen.update(cx, |screen, cx| {
            screen.note_reviews_landed(
                vec![PullRequestReview {
                    id: 50,
                    author: "octo".to_owned(),
                    avatar_url: None,
                    state: ReviewState::Commented,
                    body: "Looks good overall.".to_owned(),
                    submitted_at: Some("2026-12-24T10:00:00Z".to_owned()),
                    comments: vec![
                        anchored_comment(10, Some(10)),
                        anchored_comment(100, Some(100)),
                    ],
                }],
                cx,
            );
            screen.feedback.stand_cached_threads(vec![ReviewThread {
                node_id: "THREAD_50".to_owned(),
                resolved: false,
                comments: vec![
                    anchored_thread_comment(10, 10, None),
                    anchored_thread_comment(11, 10, Some("COMMENT_10".to_owned())),
                ],
            }]);
            cx.notify();
        });
        settle(cx);
        (screen, cx)
    }

    /// The sidebar's review row opens the sheet — the very gesture the
    /// list carries — and the sheet stands the review whole: its
    /// message over the comments, the reply nested beneath the comment
    /// it answers, the jump arrow on the comment whose anchor line
    /// renders, and the outdated tag on the one whose anchor moved out
    /// of the installed view.
    #[gpui_kit::test]
    fn the_review_row_opens_its_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (_screen, cx) = sheet_over(cx);
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        assert!(sheet_open(cx), "the row's click opened the sheet");
        assert!(
            cx.debug_bounds("review-sheet-description").is_some(),
            "the review's message stands"
        );
        assert!(
            cx.debug_bounds("review-sheet-message-10").is_some(),
            "the first comment stands"
        );
        assert!(
            cx.debug_bounds("review-sheet-jump-10").is_some(),
            "the anchored comment carries the jump arrow"
        );
        assert!(
            cx.debug_bounds("review-sheet-replies-10").is_some(),
            "the reply stands beneath the comment it answers"
        );
        assert!(
            cx.debug_bounds("review-sheet-message-11").is_some(),
            "the reply's own card stands"
        );
        assert!(
            cx.debug_bounds("review-sheet-message-100").is_some(),
            "the second comment stands"
        );
        assert!(
            cx.debug_bounds("review-sheet-tag-100").is_some(),
            "the displaced comment wears its outdated tag"
        );
        assert!(
            cx.debug_bounds("review-sheet-jump-100").is_none(),
            "a comment out of the view carries no jump"
        );
        assert!(
            cx.debug_bounds("review-sheet-tag-10").is_none(),
            "the comment standing at its line wears no tag"
        );
    }

    /// The review's own message — the sheet's topmost one — folds its
    /// `<details>` blocks as the comments beneath do: the box stands at
    /// its summary, and the header's click flips the fold.
    #[gpui_kit::test]
    fn the_review_message_folds_its_details(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = sheet_over(cx);
        // The review's message carries a details block: the review
        // stands up again over the body it carries — the sheet reads
        // the landing whole.
        screen.update(cx, |screen, cx| {
            screen.note_reviews_landed(
                vec![PullRequestReview {
                    id: 50,
                    author: "octo".to_owned(),
                    avatar_url: None,
                    state: ReviewState::Commented,
                    body: "<details>\n<summary>Details</summary>\n\nHidden content.\n\n</details>"
                        .to_owned(),
                    submitted_at: Some("2026-12-24T10:00:00Z".to_owned()),
                    comments: vec![
                        anchored_comment(10, Some(10)),
                        anchored_comment(100, Some(100)),
                    ],
                }],
                cx,
            );
        });
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("review-sheet-description").is_some(),
            "the review's message stands"
        );
        assert!(
            cx.debug_bounds("details-box-review-sheet-description-50/0")
                .is_some(),
            "the message's details block stands"
        );
        assert!(
            cx.debug_bounds("details-content-review-sheet-description-50/0")
                .is_none(),
            "the hidden content stands folded"
        );
        let header = cx
            .debug_bounds("details-header-review-sheet-description-50/0")
            .expect("the header draws");
        cx.simulate_click(header.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("details-content-review-sheet-description-50/0")
                .is_some(),
            "the header's click unfolds the block"
        );
    }

    /// The reviewer's own sheet message carries the edit and the
    /// withdrawal — GitHub's controls on their own words — while
    /// another's carries neither; and the delete click withdraws the
    /// message from the sheet at once.
    #[gpui_kit::test]
    fn the_own_sheet_message_carries_the_edit_and_the_delete(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = sheet_over(cx);
        screen.update(cx, |screen, _| {
            screen.reviewer.login = Some("author_10".to_owned());
        });
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("review-sheet-reply-10").is_some(),
            "the reviewer's own message carries the reply"
        );
        assert!(
            cx.debug_bounds("review-sheet-edit-10").is_some(),
            "the reviewer's own message carries the edit"
        );
        assert!(
            cx.debug_bounds("review-sheet-delete-10").is_some(),
            "the reviewer's own message carries the withdrawal"
        );
        assert!(
            cx.debug_bounds("review-sheet-reply-100").is_some(),
            "another's message still carries the reply — it stands on every comment"
        );
        assert!(
            cx.debug_bounds("review-sheet-edit-100").is_none(),
            "another's message carries no edit"
        );
        assert!(
            cx.debug_bounds("review-sheet-delete-100").is_none(),
            "another's message carries no withdrawal"
        );
        // The delete click withdraws the message from the sheet.
        let delete = cx
            .debug_bounds("review-sheet-delete-10")
            .expect("the withdrawal control draws");
        cx.simulate_click(delete.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("review-sheet-message-10").is_none(),
            "the message leaves the sheet"
        );
    }

    /// The jump arrow's click closes the sheet and travels the diff:
    /// the sheet gives way to the view the comment speaks to.
    #[gpui_kit::test]
    fn the_jump_closes_the_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (_screen, cx) = sheet_over(cx);
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        assert!(sheet_open(cx), "the sheet stands");
        let jump = cx
            .debug_bounds("review-sheet-jump-10")
            .expect("the jump arrow stands on the anchored comment");
        cx.simulate_click(jump.center(), Modifiers::default());
        settle(cx);
        assert!(!sheet_open(cx), "the jump closed the sheet beneath it");
    }

    /// The sheet's composer posts the reply: the Reply control opens
    /// the composer beneath the comment, the typed text posts
    /// immediately — the composer closes and the optimistic card
    /// stands beneath the comment it answers, padded to its right.
    #[gpui_kit::test]
    fn the_sheet_composer_posts_an_optimistic_reply(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = sheet_over(cx);
        // This test reads the optimistic stand the post stands up: the
        // worker's answer — fast-failing without a sign-in, as on CI —
        // must not revert it before the read, so the inbox is drained
        // but never answered.
        screen.update(cx, |screen, _| {
            screen.worker = crate::worker::spawn_silent();
        });
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        // The Reply control opens the composer beneath the comment.
        let reply_button = cx
            .debug_bounds("review-sheet-reply-10")
            .expect("the reply control draws");
        cx.simulate_click(reply_button.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("sheet-reply-composer").is_some(),
            "the composer opens beneath the comment it answers"
        );
        // Real typing lands in the box, and the post key stands the
        // reply up: the composer closes, the optimistic card stands.
        cx.simulate_input("Looks good to me.");
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        let (draft_gone, posted) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.feedback.sheet_reply_draft().is_none(),
                screen
                    .feedback
                    .optimistic_replies()
                    .iter()
                    .map(|reply| (reply.parent_database_id, reply.posted, reply.body.clone()))
                    .collect::<Vec<_>>(),
            )
        });
        assert!(draft_gone, "the composer closed after the post");
        assert_eq!(
            posted,
            vec![(10, false, "Looks good to me.".to_owned())],
            "the reply stands optimistic beneath the comment it answers"
        );
        assert!(
            cx.debug_bounds("review-sheet-message-optimistic-1")
                .is_some(),
            "the optimistic card stands in the sheet"
        );
    }

    /// The sheet's messages carry the copy control: a message's own
    /// text rides to the clipboard at one click.
    #[gpui_kit::test]
    fn the_sheet_messages_carry_the_copy_control(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = sheet_over(cx);
        // This test reads what the click stands up: the worker's answer
        // must not land mid-read, so the inbox is drained but never
        // answered.
        screen.update(cx, |screen, _| {
            screen.worker = crate::worker::spawn_silent();
        });
        let row = cx
            .debug_bounds("review-sidebar-row-50")
            .expect("the review's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        let copy = cx
            .debug_bounds("review-sheet-copy-10")
            .expect("the sheet's message carries its copy control");
        cx.simulate_click(copy.center(), Modifiers::default());
        settle(cx);
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            clipboard.as_deref(),
            Some("comment 10"),
            "the message's own text rides the copy"
        );
    }
}
