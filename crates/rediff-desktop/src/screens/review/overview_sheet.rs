//! The overview sheet: the pull request's own page, sliding in from the
//! left when the header's Overview button picks it — the two ends the
//! request stands between, its description over the author's face, and
//! the conversation comments posted on the request itself. The reviews
//! and the review threads ride their own surfaces — the sidebar's list
//! and the diff's inline cards — and the sheet carries none of them.
//!
//! The conversation's comment box stands at the sheet's foot: a new
//! comment posts onto the request from there, the shared composer's
//! own shape.
//!
//! The sheet reads the screen's discussion answer: the fetch the
//! session's start stands up and the watcher's refresh keeps current
//! ([`super::discussion`]). A fetch still in flight stands the
//! spinner; one that failed stands its complaint with the retry, the
//! dispatch pane's own shape. The view observes the screen — the sheet
//! layer only re-renders when the window state changes — so the fetch's
//! landing redraws it through the view's own notification, the review
//! sheet's own posture.

use std::collections::HashMap;

use gpui_kit::{
    App, Context, Entity, InteractiveElement as _, IntoElement, Render, WeakEntity, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Placement, WindowExt as _, button::Button, h_flex,
        scroll::ScrollableElement as _, sheet::Sheet, v_flex,
    },
    div,
    prelude::*,
};

use rediff_core::github::PullRequestDiscussion;

use crate::{
    entity,
    ui::{self, avatar},
};

use super::{
    CommentInput, ReviewScreen,
    comment_controls::{
        CommentSurface, comment_action_row, comment_copy_control, composer_box, edit_composer,
    },
    discussion, sheet,
    view::{author_name, render_body_segments},
};

/// The fraction of the window the sheet covers: the description and
/// the conversation's Markdown need width — one reading column, the
/// review sheet's own.
const SHEET_FRACTION: f32 = 0.4;

// ----------------------------------------------------------------------
// The screen's side: the open
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// Open the pull request's overview sheet: the two ends, the
    /// description, and the conversation, sliding in from the left. A
    /// sheet already standing gives its place — the sheet layer keeps a
    /// single top, so this is the belt to the overlay's braces.
    pub(super) fn open_overview_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        sheet::close_active(window, cx);
        // The comment box stands up once, here — the sheet's own, kept
        // across opens: a draft survives the sheet's close.
        if self.overview_comment_input.is_none() {
            let weak = self.weak_self.clone();
            self.overview_comment_input =
                Some(cx.new(|cx| CommentInput::new(window, cx, "Write a comment…", weak)));
        }
        // The screen's own handle rides the sheet: the view reads the
        // screen through it. A session without one stands no sheet —
        // the root sets the handle right after construction, so a click
        // never meets it missing.
        let Some(weak) = self.weak_self.clone() else {
            return;
        };
        // The view stands up once, here — the builder reuses it: the
        // sheet module's liveness discipline.
        let view = cx.new(|cx| OverviewSheetView::new(weak.clone(), cx));
        window.open_sheet_at(Placement::Left, cx, overview_sheet_builder(weak, view));
    }
}

// ----------------------------------------------------------------------
// The sheet itself
// ----------------------------------------------------------------------

/// The overview sheet's body: the pull request's own page, read off
/// the screen at every render. The view observes the screen — the
/// sheet layer only re-renders when the window state changes — so the
/// fetch's landing redraws it through the view's own notification.
struct OverviewSheetView {
    weak: WeakEntity<ReviewScreen>,
    /// The screen's observation, standing with the view: dropping the
    /// subscription would silence the sheet. Never read — it stands
    /// only to be dropped with the view.
    _observation: Option<gpui_kit::Subscription>,
}

impl OverviewSheetView {
    fn new(weak: WeakEntity<ReviewScreen>, cx: &mut Context<Self>) -> Self {
        let observation = weak
            .upgrade()
            .map(|screen| cx.observe(&screen, |_, _, cx| cx.notify()));
        Self {
            weak,
            _observation: observation,
        }
    }
}

/// One render's read of the screen: the discussion answer, the fetch's
/// stand over it, the fold state the bodies' `<details>` blocks ride,
/// the comment box's entity, and the stands the conversation's controls
/// read — the reviewer's login and the open edit composer's draft.
struct OverviewSnapshot {
    discussion: Option<PullRequestDiscussion>,
    fetching: bool,
    details_open: HashMap<String, bool>,
    input: Option<Entity<CommentInput>>,
    reviewer_login: Option<String>,
    edit_parent: Option<u64>,
    edit_input: Option<Entity<CommentInput>>,
}

/// The sheet's stands over the conversation's comments: the reviewer's
/// login — the row's Edit and Delete stand on their own alone — and
/// the open edit composer's draft.
struct OverviewControls<'a> {
    reviewer_login: Option<&'a str>,
    edit_parent: Option<u64>,
    edit_input: Option<&'a Entity<CommentInput>>,
}

impl Render for OverviewSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = self.weak.clone();
        // One read of the screen: the answer, the fetch's stand, the
        // fold state, the comment box, and the controls' stands.
        let snapshot = entity::read_weak(Some(&weak), cx, |screen| OverviewSnapshot {
            discussion: screen.feedback.discussion().cloned(),
            fetching: screen.feedback.discussion_fetching(),
            details_open: screen.details_open.clone(),
            input: screen.overview_comment_input.clone(),
            reviewer_login: screen.reviewer.login.clone(),
            edit_parent: screen
                .feedback
                .overview_edit_draft()
                .map(|draft| draft.parent_database_id),
            edit_input: screen
                .feedback
                .overview_edit_draft()
                .map(|draft| draft.input.clone()),
        });
        let Some(snapshot) = snapshot else {
            // The screen went underneath the sheet: nothing stands.
            return div().into_any_element();
        };
        let weak_render = self.weak.clone();
        let controls = OverviewControls {
            reviewer_login: snapshot.reviewer_login.as_deref(),
            edit_parent: snapshot.edit_parent,
            edit_input: snapshot.edit_input.as_ref(),
        };
        // The three stands, one at a time: the answer's content, the
        // fetch's spinner, or the failed fetch's complaint.
        let body = match snapshot.discussion {
            Some(discussion) => overview_content(
                &discussion,
                &snapshot.details_open,
                &controls,
                &weak_render,
                cx,
            ),
            // The fetch still stands up: the spinner takes the sheet's
            // place until its answer lands.
            None if snapshot.fetching => div()
                .flex_1()
                .min_h_0()
                .debug_selector(|| "overview-sheet-loading".to_owned())
                .child(ui::status::loading_pane(
                    "Fetching the pull request's overview…",
                    cx,
                ))
                .into_any_element(),
            // No answer ever landed: the fetch failed — the complaint
            // with the retry. The fetch toasts the API's complaint
            // itself; the sheet stands the quiet one.
            None => overview_failure(&weak_render, cx),
        };
        v_flex()
            .size_full()
            .debug_selector(|| "overview-sheet".to_owned())
            .child(body)
            // The conversation's comment box stands under the reading
            // column, always in reach while the words scroll.
            .child(overview_composer_footer(
                snapshot.input.as_ref(),
                &weak_render,
                cx,
            ))
            .into_any_element()
    }
}

/// The sheet's content once the answer stands: the two ends' line, the
/// description over the author's face, and the conversation comments
/// beneath — the GitHub reading order, the request's own opening
/// first.
fn overview_content(
    discussion: &PullRequestDiscussion,
    details_open: &HashMap<String, bool>,
    controls: &OverviewControls<'_>,
    weak: &WeakEntity<ReviewScreen>,
    cx: &App,
) -> gpui_kit::AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    let line = provenance_line(
        &discussion.base_ref,
        discussion.head_repo.as_deref(),
        &discussion.head_ref,
        discussion.fork,
    );
    let mut column = v_flex()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_3()
        .py_2()
        .gap_3()
        .debug_selector(|| "overview-sheet-body".to_owned());
    if !line.is_empty() {
        // The row: the line's text — which ends with the branch name —
        // and beside it the copy control. The branch alone rides the
        // copy: a fork's repository prefix stands out of it. A head
        // GitHub reports none stands no branch to copy, and stands no
        // control.
        let mut row = h_flex()
            .gap_1()
            .debug_selector(|| "overview-sheet-provenance".to_owned())
            .font_family(mono)
            .text_sm()
            .child(div().child(line));
        if !discussion.head_ref.is_empty() {
            row = row.child(ui::copy::copy_button(
                "overview-provenance-branch",
                discussion.head_ref.clone(),
                "Copy the branch name",
            ));
        }
        column = column.child(row);
    }
    // The description: the request's own opening — the author's face
    // and name over the posting time, the Markdown body beneath. The
    // description carries no controls: it is the request's opening,
    // not a comment to answer or withdraw.
    column = column.child(overview_message(
        &OverviewMessage {
            owner: "overview-description",
            item_id: 0,
            author: &discussion.author,
            avatar_url: discussion.author_avatar.as_deref(),
            created_at: &discussion.created_at,
            body: &discussion.body,
            empty_note: Some("The author left the description blank."),
        },
        None,
        details_open,
        weak,
        cx,
    ));
    // The conversation comments beneath, oldest first — the request's
    // own words, not the diff's feedback: the reviews ride their own
    // surfaces. The reviewer's own carry the controls row; the edit
    // composer stands beneath the comment it answers.
    column = column.children(discussion.comments.iter().map(|comment| {
        let owner = format!("overview-comment-{}", comment.id);
        overview_message(
            &OverviewMessage {
                owner: &owner,
                item_id: comment.id,
                author: &comment.author,
                avatar_url: comment.avatar_url.as_deref(),
                created_at: &comment.created_at,
                body: &comment.body,
                empty_note: None,
            },
            Some(controls),
            details_open,
            weak,
            cx,
        )
    }));
    column.into_any_element()
}

/// The two ends as the sheet's line reads them: the base branch, the
/// arrow, and the head — `owner/name:` prefixing the branch when the
/// head lives in a fork's repository. A deleted fork (no repository
/// reported) stands the branch alone: there is no repository to name.
/// A side GitHub reports none for stands out of the line entirely.
fn provenance_line(base: &str, head_repo: Option<&str>, head_ref: &str, fork: bool) -> String {
    let mut head = String::new();
    if fork && let Some(repo) = head_repo {
        head.push_str(repo);
        head.push(':');
    }
    head.push_str(head_ref);
    match (base.is_empty(), head.is_empty()) {
        (false, false) => format!("{base} ← {head}"),
        (false, true) => base.to_owned(),
        (true, false) => head,
        (true, true) => String::new(),
    }
}

/// One message the sheet draws — the description or a conversation
/// comment: everything the author line and the body read.
struct OverviewMessage<'a> {
    /// The owner namespace the body's ids ride — distinct across the
    /// surfaces, the sheet's and the diff's and the review sheet's
    /// alike, so no keyed state ever crosses them.
    owner: &'a str,
    /// The item's id — the comment's database ID, `0` for the
    /// description: the author link's and the time's ids key on it.
    item_id: u64,
    author: &'a str,
    avatar_url: Option<&'a str>,
    created_at: &'a str,
    body: &'a str,
    /// The quiet line a blank body stands in its place — `None` for
    /// the comments, which GitHub never carries blank.
    empty_note: Option<&'a str>,
}

/// One message as the sheet draws it: the author's face, name, and
/// posting time over the body, the Markdown riding the page's own
/// segments view with the screen's fold state. The conversation's
/// comments carry the controls row beneath — `Some(controls)`; the
/// description stands without one.
fn overview_message(
    message: &OverviewMessage<'_>,
    controls: Option<&OverviewControls<'_>>,
    details_open: &HashMap<String, bool>,
    weak: &WeakEntity<ReviewScreen>,
    cx: &App,
) -> gpui_kit::Div {
    // GitHub's shape: the emoji shortcodes stand up as the emoji
    // themselves before the Markdown reads them.
    let body = discussion::replace_emoji_shortcodes(message.body);
    let muted = cx.theme().muted_foreground;
    // The copy control stands at the author line's right — the comment's
    // top — the comment's own text riding the clipboard. The description
    // stands without one: it is the request's opening, not a comment.
    let copy = comment_copy_control(
        controls.map(|_| message.item_id),
        message.body,
        CommentSurface::Overview,
    );
    let mut element = v_flex()
        .debug_selector(move || format!("overview-sheet-message-{}", message.owner))
        .gap_1()
        .child(overview_author_line(
            message.owner,
            message.item_id,
            message.author,
            message.avatar_url,
            message.created_at,
            copy,
            cx,
        ));
    match (body.trim().is_empty(), message.empty_note) {
        (false, _) => {
            element = element.child(render_body_segments(
                &body,
                message.owner,
                "",
                details_open,
                Some(weak),
                cx,
            ));
        }
        (true, Some(note)) => {
            element = element.child(div().text_sm().text_color(muted).child(note.to_owned()));
        }
        // The blank comment stands without a body — GitHub carries
        // none, and the author line stands on its own.
        (true, None) => {}
    }
    // The controls row: Edit and Delete stand on the reviewer's own
    // comments alone — the conversation's carry no reply, the sheet's
    // comment box answering anew. The edit composer stands beneath
    // the comment it answers, when it stands open.
    if let Some(controls) = controls {
        if let Some(row) = comment_action_row(
            message.author,
            controls.reviewer_login,
            Some(message.item_id),
            message.body,
            CommentSurface::Overview,
            Some(weak),
        ) {
            element = element.child(row);
        }
        if controls.edit_parent == Some(message.item_id) {
            element = element.child(edit_composer(
                controls.edit_input,
                CommentSurface::Overview,
                Some(weak),
            ));
        }
    }
    element
}

/// The author line: the face, the name's link to their GitHub profile,
/// the posting time over the absolute stamp's tooltip, and — when one
/// stands — the copy control at the line's right, the comment's top.
/// The review sheet's own reading, its pieces alike.
fn overview_author_line(
    owner: &str,
    item_id: u64,
    author: &str,
    avatar_url: Option<&str>,
    created_at: &str,
    copy: Option<gpui_kit::AnyElement>,
    cx: &App,
) -> gpui_kit::Div {
    let muted = cx.theme().muted_foreground;
    let mut line = h_flex()
        .gap_2()
        .items_center()
        .min_w_0()
        .child(avatar::comment_avatar(avatar_url, author, cx))
        .child(author_name(owner, item_id, author, cx));
    if !created_at.trim().is_empty() {
        // The time reads at a glance — `3 days ago` — over the
        // absolute stamp's tooltip.
        let relative = discussion::relative_time(created_at);
        let absolute = discussion::format_timestamp(created_at);
        line = line.child(
            div()
                .id(format!("{owner}-time-{item_id}"))
                .tooltip(move |_, cx| {
                    cx.new(|_| gpui_kit::component::tooltip::Tooltip::new(absolute.clone()))
                        .into()
                })
                .text_xs()
                .text_color(muted)
                .child(relative),
        );
    }
    if let Some(copy) = copy {
        // The copy rides the line's right — the comment's top, the
        // code block's copy riding its own corner.
        line = line.child(div().flex_1()).child(copy);
    }
    line
}

/// The sheet's stand over a fetch that failed: the complaint with the
/// retry, the dispatch pane's own shape. The retry rides the fetch's
/// own guard — a fetch in flight stands the click down.
fn overview_failure(weak: &WeakEntity<ReviewScreen>, cx: &App) -> gpui_kit::AnyElement {
    let weak_retry = weak.clone();
    ui::status::centered()
        .child(
            Icon::new(IconName::TriangleAlert)
                .size_4()
                .text_color(cx.theme().warning),
        )
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("The overview could not be loaded."),
        )
        .child(
            Button::new("overview-retry")
                .debug_selector(|| "overview-retry".to_owned())
                .label("Try again")
                .on_click(move |_, _, cx| {
                    entity::with_weak(Some(&weak_retry), cx, |screen, cx| {
                        screen.fetch_discussion(cx);
                    });
                }),
        )
        .into_any_element()
}

/// The sheet's footer: the conversation's comment box — the textarea
/// and its Cancel and post controls, the shared composer's own shape,
/// Ctrl+Enter posting alike — standing under the reading column,
/// always in reach while the words scroll. The post rides
/// [`ReviewScreen::post_overview_comment`]; Cancel empties the box for
/// another try. The box stands up at the sheet's open; until one
/// stands, the footer stands nothing.
fn overview_composer_footer(
    input: Option<&Entity<CommentInput>>,
    weak: &WeakEntity<ReviewScreen>,
    cx: &App,
) -> gpui_kit::AnyElement {
    let Some(input) = input else {
        return div().into_any_element();
    };
    let weak_cancel = weak.clone();
    let weak_save = weak.clone();
    div()
        .flex_none()
        .border_t_1()
        .border_color(cx.theme().border)
        .px_3()
        .pb_2()
        .child(composer_box(
            "overview-comment",
            input,
            "Comment",
            move |cx| {
                entity::with_weak(
                    Some(&weak_cancel),
                    cx,
                    ReviewScreen::cancel_overview_comment,
                );
            },
            move |cx| {
                entity::with_weak(Some(&weak_save), cx, ReviewScreen::post_overview_comment);
            },
        ))
        .into_any_element()
}

/// The window's sheet builder for an overview sheet: the sheet's title
/// bar carries the word over the request's number, and its body is the
/// view entity.
fn overview_sheet_builder(
    weak: WeakEntity<ReviewScreen>,
    view: Entity<OverviewSheetView>,
) -> impl Fn(Sheet, &mut Window, &mut App) -> Sheet + 'static {
    sheet::scaffold(SHEET_FRACTION, move |sheet, _, cx| {
        // The title's number: the request the sheet stands over — a
        // target that is no pull request stands the word alone.
        let number = entity::read_weak(Some(&weak), cx, ReviewScreen::pr_number).flatten();
        let muted = cx.theme().muted_foreground;
        let title = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .debug_selector(|| "overview-sheet-title".to_owned())
                    .child("Overview"),
            )
            .when_some(number, |this, number| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(format!("PR#{number}")),
                )
            });
        sheet.title(title).child(view.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::ReviewTarget;

    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{Modifiers, base::Root};
    use rediff_core::github::PullRequestComment;

    #[test]
    fn the_forks_line_names_its_repository() {
        assert_eq!(
            provenance_line("main", Some("contributor/repo"), "feature", true),
            "main ← contributor/repo:feature"
        );
    }

    #[test]
    fn a_same_repository_line_stands_the_branch_alone() {
        // Not a fork: the repository adds nothing the branch does not
        // already say.
        assert_eq!(
            provenance_line("main", Some("owner/repo"), "feature", false),
            "main ← feature"
        );
    }

    #[test]
    fn a_deleted_forks_line_names_no_repository() {
        // The fork stands, but GitHub reports no repository to name:
        // the branch stands alone beside the base.
        assert_eq!(provenance_line("main", None, "ghost", true), "main ← ghost");
    }

    #[test]
    fn a_side_github_reports_none_stands_out_of_the_line() {
        // The head side missing: the base stands alone; both missing,
        // the line stands empty and the sheet draws none.
        assert_eq!(provenance_line("main", None, "", true), "main");
        assert_eq!(provenance_line("", Some("o/r"), "", false), "");
    }

    /// A pull-request review screen on a window root that carries
    /// sheets: seeded by the caller's stand — the discussion answer,
    /// the fetch's footing, whatever the test reads. The repo root
    /// stands at a path no repository carries: any fetch fails on it
    /// deterministically, never reaching the network.
    fn overview_over(
        cx: &mut gpui_kit::TestAppContext,
        seed: impl FnOnce(&mut ReviewScreen),
    ) -> (Entity<ReviewScreen>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        // Reduced motion: the sheet's entrance animation settles on its
        // first frame — the review sheet's tests ride the same switch.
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
                        std::path::PathBuf::from("/nonexistent-rediff-overview-test"),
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
            seed(screen);
            cx.notify();
        });
        settle(cx);
        (screen, cx)
    }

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

    /// Stand the overview sheet over the seeded screen: the header
    /// button's click, made directly.
    fn open_overview(cx: &mut gpui_kit::VisualTestContext, screen: &Entity<ReviewScreen>) {
        let screen = screen.clone();
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.open_overview_sheet(window, cx);
            });
        });
        settle(cx);
    }

    /// The description the sheet's tests stand up: a fork's request
    /// with one conversation comment beneath it.
    fn landed_discussion() -> PullRequestDiscussion {
        PullRequestDiscussion {
            body: "Fixes the thing.".to_owned(),
            author: "octo".to_owned(),
            author_avatar: None,
            created_at: "2026-12-01T10:00:00Z".to_owned(),
            head_repo: Some("contributor/repo".to_owned()),
            head_ref: "feature".to_owned(),
            base_ref: "main".to_owned(),
            fork: true,
            comments: vec![PullRequestComment {
                id: 7,
                author: "bot".to_owned(),
                avatar_url: None,
                body: "The bot's summary.".to_owned(),
                created_at: "2026-12-02T09:00:00Z".to_owned(),
            }],
        }
    }

    /// The header's Overview button stands on a pull-request review —
    /// the sheet's door — and its click stands the sheet over the
    /// landed answer: the two ends' line, the description, and the
    /// conversation comment all stand in it.
    #[gpui_kit::test]
    fn the_overview_button_opens_the_sheet_over_the_discussion(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.note_discussion_landed(landed_discussion());
        });
        assert!(
            cx.debug_bounds("overview-button").is_some(),
            "the header carries the Overview button"
        );
        open_overview(cx, &screen);
        assert!(
            cx.debug_bounds("overview-sheet").is_some(),
            "the sheet stands"
        );
        assert!(
            cx.debug_bounds("overview-sheet-provenance").is_some(),
            "the two ends' line stands"
        );
        assert!(
            cx.debug_bounds("overview-sheet-message-overview-description")
                .is_some(),
            "the description stands"
        );
        assert!(
            cx.debug_bounds("overview-sheet-message-overview-comment-7")
                .is_some(),
            "the conversation comment stands"
        );
        // The conversation's comment box stands at the sheet's foot.
        assert!(
            cx.debug_bounds("overview-comment-composer").is_some(),
            "the comment box stands"
        );
    }

    /// A fetch still in flight stands the sheet's spinner — the wait
    /// the sheet stands while the answer weighs, no complaint yet.
    #[gpui_kit::test]
    fn the_in_flight_fetch_stands_the_sheet_spinner(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.feedback.begin_discussion_fetch();
        });
        open_overview(cx, &screen);
        assert!(
            cx.debug_bounds("overview-sheet-loading").is_some(),
            "the wait stands"
        );
        assert!(
            cx.debug_bounds("overview-retry").is_none(),
            "the complaint stands nowhere over a wait"
        );
    }

    /// No answer ever landed and no fetch stands up: the fetch failed —
    /// the sheet stands the complaint with its retry.
    #[gpui_kit::test]
    fn the_failed_fetch_stands_the_complaint_with_its_retry(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |_| {});
        open_overview(cx, &screen);
        assert!(
            cx.debug_bounds("overview-retry").is_some(),
            "the retry stands"
        );
    }

    /// Run the executor until `cond` holds: a worker's answer arrives
    /// from its own thread, and no single park is guaranteed to catch
    /// the wake-up it triggers.
    fn wait_for(
        cx: &mut gpui_kit::VisualTestContext,
        mut cond: impl FnMut(&mut gpui_kit::VisualTestContext) -> bool,
    ) {
        for _ in 0..200 {
            cx.cx.dispatcher.run_until_parked();
            if cond(cx) {
                return;
            }
        }
        cx.cx.dispatcher.run_until_parked();
    }

    /// The box's text set through its entity, the way a reviewer's
    /// stroke lands it.
    fn type_into_box(
        cx: &mut gpui_kit::VisualTestContext,
        input: &Entity<CommentInput>,
        text: &str,
    ) {
        let input = input.clone();
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
            });
        });
    }

    /// The comment box's post rides the worker: the text stands while
    /// the post runs and a second press stands down, the failure lands
    /// with the text left for another try — the repository with no
    /// origin fails the post before any network.
    #[gpui_kit::test]
    fn the_comment_post_rides_the_worker_and_keeps_its_text(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |_| {});
        open_overview(cx, &screen);
        // The box stands up at the open, and the text rides it.
        let input = screen
            .update(cx, |screen, _| screen.overview_comment_input.clone())
            .expect("the open stood the box up");
        type_into_box(cx, &input, "A thought.");
        // The repo stands nowhere near the machine's own: a repository
        // with no origin fails the post before any network.
        let repo = crate::testutil::repo_with_branches();
        screen.update(cx, |screen, _| {
            screen.repo_root = repo.path().to_path_buf();
        });
        // The post's answer arrives from the worker's own thread: the
        // test scheduler records such a wake as non-determinism unless
        // parking stands allowed.
        cx.cx.dispatcher.allow_parking();
        screen.update(cx, |screen, cx| {
            screen.post_overview_comment(cx);
            assert!(screen.posting_comment, "the post went out");
            // A second press while the first runs stands down.
            screen.post_overview_comment(cx);
            assert!(screen.posting_comment, "the in-flight post stands");
        });
        // The failure lands: the stand comes down…
        let screen_for_wait = screen.clone();
        wait_for(cx, move |cx| {
            screen_for_wait.update(cx, |screen, _| !screen.posting_comment)
        });
        // …and the text stands for another try.
        let stands = input.update(cx, |input, cx| input.value(cx));
        assert_eq!(stands, "A thought.", "the text stands for another try");
    }

    /// An empty box posts nothing: the guard stands the post down
    /// before any worker rides.
    #[gpui_kit::test]
    fn an_empty_box_posts_nothing(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |_| {});
        open_overview(cx, &screen);
        screen.update(cx, |screen, cx| {
            screen.post_overview_comment(cx);
            assert!(!screen.posting_comment, "the empty box posts nothing");
        });
    }

    /// The box's cancel empties it: the text goes, the box stands for
    /// another try.
    #[gpui_kit::test]
    fn the_cancel_empties_the_box(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |_| {});
        open_overview(cx, &screen);
        let input = screen
            .update(cx, |screen, _| screen.overview_comment_input.clone())
            .expect("the open stood the box up");
        type_into_box(cx, &input, "A thought.");
        screen.update(cx, ReviewScreen::cancel_overview_comment);
        let stands = input.update(cx, |input, cx| input.value(cx));
        assert_eq!(stands, "", "the box stands empty");
    }

    /// The reviewer's own conversation comments carry the controls:
    /// Edit and Delete stand beneath them — the conversation is flat,
    /// so no Reply stands, the sheet's box answering anew — while
    /// another author's comment stands bare.
    #[gpui_kit::test]
    fn the_reviewers_own_conversation_comments_carry_the_controls(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (screen, cx) = overview_over(cx, |screen| {
            let mut discussion = landed_discussion();
            discussion.comments.push(PullRequestComment {
                id: 8,
                author: "octo".to_owned(),
                avatar_url: None,
                body: "A stranger's word.".to_owned(),
                created_at: "2026-12-02T10:00:00Z".to_owned(),
            });
            screen.note_discussion_landed(discussion);
            screen.reviewer.login = Some("bot".to_owned());
        });
        open_overview(cx, &screen);
        assert!(
            cx.debug_bounds("overview-edit-7").is_some(),
            "the reviewer's own comment carries its Edit"
        );
        assert!(
            cx.debug_bounds("overview-delete-7").is_some(),
            "the reviewer's own comment carries its Delete"
        );
        assert!(
            cx.debug_bounds("overview-reply-7").is_none(),
            "the conversation stands no Reply — the sheet's box answers anew"
        );
        assert!(
            cx.debug_bounds("overview-edit-8").is_none()
                && cx.debug_bounds("overview-delete-8").is_none(),
            "another author's comment stands bare"
        );
    }

    /// The reviewer's own conversation comment rewrites in place: Edit
    /// opens the composer beneath the comment over its current text,
    /// and the save key rewrites the body at once — the new text stands
    /// over the comment while the job waits unanswered on the worker.
    #[gpui_kit::test]
    fn the_reviewers_own_comment_rewrites_in_place(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.note_discussion_landed(landed_discussion());
            screen.reviewer.login = Some("bot".to_owned());
        });
        // This test reads the rewrite the save stands up: the worker's
        // answer must not revert it before the read, so the inbox is
        // drained but never answered.
        screen.update(cx, |screen, _| {
            screen.worker = crate::worker::spawn_silent();
        });
        open_overview(cx, &screen);
        let edit_button = cx
            .debug_bounds("overview-edit-7")
            .expect("the reviewer's own comment carries its Edit");
        cx.simulate_click(edit_button.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("overview-edit-composer").is_some(),
            "the edit composer stands beneath the comment it answers"
        );
        // The box stands over the comment's current text; the new text
        // rides the box the way a reviewer's stroke lands it.
        let input = screen
            .update(cx, |screen, _| {
                screen
                    .feedback
                    .overview_edit_draft()
                    .map(|draft| draft.input.clone())
            })
            .expect("the composer stands its draft");
        type_into_box(cx, &input, "A better summary.");
        // The save key rewrites the body at once: the composer closes,
        // the new text stands over the comment.
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        let (draft_gone, body) = cx.update(|_window, cx| {
            let screen = screen.read(cx);
            (
                screen.feedback.overview_edit_draft().is_none(),
                screen.feedback.conversation_comment_body(7),
            )
        });
        assert!(draft_gone, "the composer closed after the save");
        assert_eq!(
            body.as_deref(),
            Some("A better summary."),
            "the new text stands over the comment"
        );
        assert!(
            cx.debug_bounds("overview-edit-composer").is_none(),
            "the composer stands nowhere after the save"
        );
    }

    /// The reviewer's own conversation comment withdraws at once:
    /// Delete lifts it from the conversation the moment the press
    /// lands — the removal stands optimistic while the job waits
    /// unanswered on the worker.
    #[gpui_kit::test]
    fn the_reviewers_own_comment_withdraws_at_once(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.note_discussion_landed(landed_discussion());
            screen.reviewer.login = Some("bot".to_owned());
        });
        // This test reads the withdrawal the press stands up: the
        // worker's answer must not revert it before the read, so the
        // inbox is drained but never answered.
        screen.update(cx, |screen, _| {
            screen.worker = crate::worker::spawn_silent();
        });
        open_overview(cx, &screen);
        let delete_button = cx
            .debug_bounds("overview-delete-7")
            .expect("the reviewer's own comment carries its Delete");
        cx.simulate_click(delete_button.center(), Modifiers::default());
        settle(cx);
        assert!(
            cx.debug_bounds("overview-sheet-message-overview-comment-7")
                .is_none(),
            "the comment leaves the conversation at once"
        );
        let stood = screen.update(cx, |screen, _| {
            screen.feedback.conversation_comment_body(7).is_some()
        });
        assert!(!stood, "the discussion stands no trace of the comment");
    }

    /// The provenance line stands the copy control beside the branch
    /// name: the click carries the branch alone to the clipboard — a
    /// fork's repository prefix stands out of the copy — and the
    /// "Copied!" word answers beside the control.
    #[gpui_kit::test]
    fn the_provenance_line_copies_the_branch_alone(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.note_discussion_landed(landed_discussion());
        });
        open_overview(cx, &screen);
        // The line stands: a fork's request — the repository prefixes
        // the branch.
        assert!(
            cx.debug_bounds("overview-sheet-provenance").is_some(),
            "the two ends' line stands"
        );
        let copy = cx
            .debug_bounds("overview-provenance-branch")
            .expect("the copy control stands beside the line");
        cx.simulate_click(copy.center(), Modifiers::default());
        settle(cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("feature"),
            "the branch alone rides the copy — the fork's repository stands out"
        );
        assert!(
            cx.debug_bounds("overview-provenance-branch-copied")
                .is_some(),
            "the word answers beside the control"
        );
    }

    /// The conversation's comments carry the copy control: the
    /// comment's own text rides to the clipboard at one click, and the
    /// word answers beside the control. Whose words they are makes no
    /// difference — and with no Reply and no Edit or Delete in sight,
    /// the control stands at the comment's top alone.
    #[gpui_kit::test]
    fn the_conversation_comments_carry_the_copy_control(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            screen.note_discussion_landed(landed_discussion());
        });
        open_overview(cx, &screen);
        let copy = cx
            .debug_bounds("overview-copy-7")
            .expect("the conversation comment carries its copy control");
        cx.simulate_click(copy.center(), Modifiers::default());
        settle(cx);
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            clipboard.as_deref(),
            Some("The bot's summary."),
            "the comment's own text rides the copy"
        );
        assert!(
            cx.debug_bounds("overview-copy-7-copied").is_some(),
            "the word answers beside the control"
        );
    }

    /// A line with no branch stands no copy control: GitHub reports no
    /// head, and there is no branch to copy.
    #[gpui_kit::test]
    fn a_line_with_no_branch_stands_no_copy_control(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = overview_over(cx, |screen| {
            let mut discussion = landed_discussion();
            discussion.head_ref = String::new();
            screen.note_discussion_landed(discussion);
        });
        open_overview(cx, &screen);
        assert!(
            cx.debug_bounds("overview-sheet-provenance").is_some(),
            "the line stands over the base alone"
        );
        assert!(
            cx.debug_bounds("overview-provenance-branch").is_none(),
            "no branch to copy stands no control"
        );
    }
}
