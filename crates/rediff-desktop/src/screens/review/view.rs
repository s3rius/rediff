//! The review screen's elements: the header, the outdated banner, the
//! unified left sidebar, the center pane, and the diff annotations
//! (file detail cards, comment cards, the inline composer). The panes
//! are methods on [`ReviewScreen`] — they read the screen's state
//! directly instead of carrying it through parameter lists; the small
//! builders below are free functions over owned snapshots, because the
//! click handlers they wire outlive this render.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gpui_kit::{
    ClipboardItem, Context, DragMoveEvent, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, MouseButton, MouseDownEvent, StatefulInteractiveElement as _,
    WeakEntity, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        dialog::{DialogButtonProps, DialogFooter, DialogId},
        diff::{
            Diff, DiffAnnotation, DiffChangeIndicator, DiffFile, DiffFileStatus, DiffLinePosition,
            DiffLineRange, DiffSide, DiffSpanHighlight, DiffTextPosition,
        },
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        input::{Enter, Input, InputState, Textarea, TextareaState},
        menu::{DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement as _,
        spinner::Spinner,
        tag::Tag,
        text::TextView,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};
use rediff_core::{
    SplitChunk,
    config::ContextMode,
    github::{ReviewEvent, ThreadComment},
    observer::SplitEvent,
};

use crate::{
    app::RediffApp,
    comments::{DiffComment, comment_id, comments_clipboard, side_name},
    entity,
    settings::{DiffModePref, TestsFilter, UiSettings},
    ui::menu::{layout_dropdown, tests_dropdown, wrap_switch},
    worker::{ReviewProgress, ReviewTarget},
};

use super::{
    ReviewScreen, SaveComment, SidebarSection, checks,
    comment_controls::{CommentSurface, comment_action_row, edit_composer, reply_composer},
    details, discussion, hover, peek,
    threads::OptimisticReply,
};

/// The entry: the whole review page.
pub(super) fn render(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> gpui_kit::AnyElement {
    // Every review stands on the diff from its open: the header carries
    // the pull request's description once, the sidebar lists the
    // reviews, and the diff carries the threads inline.
    v_flex()
        .size_full()
        .child(screen.header())
        // The outdated banner: the repository moved under the session
        // since the split ran — it stands between the header and the
        // panes until the reviewer re-splits or leaves.
        .when(screen.outdated, |this| {
            this.child(screen.outdated_banner(cx))
        })
        .child(
            // `h_flex` centers its children across the cross axis
            // (gpui-base), so every pane carries an explicit `h_full` to
            // fill the row — without it each collapses to header height,
            // centered. The sidebar waits for the split: while it runs
            // the diff pane owns the whole width. The sidebar rides in
            // the row beside the diff — it never overlays it — and the
            // diff takes whatever width is left.
            h_flex()
                .flex_1()
                .min_h_0()
                .when(!screen.loading, |this| {
                    this.child(screen.sidebar(cx))
                        .when(!screen.sidebar_collapsed, |this| {
                            // The resize edge rides between the sidebar and the
                            // diff: drag it to widen or narrow the bar. The folded
                            // rail is a fixed width, so it carries no edge.
                            this.child(sidebar_resize_band(screen.weak_self.as_ref()))
                        })
                })
                .child(screen.center_pane(cx))
                .into_any_element(),
        )
        .into_any_element()
}

// ----------------------------------------------------------------------
// The settings the view reads
// ----------------------------------------------------------------------

/// The global UI settings the view reads at render time: highlighting,
/// the Tests filter, the diff style preference, and wrapping — written
/// from Settings and the sidebar's View section alike. The defaults stand
/// in while the root is gone.
struct ViewSettings {
    highlight: bool,
    tests: TestsFilter,
    mode: DiffModePref,
    wrap: bool,
}

impl ViewSettings {
    fn read(weak: Option<&WeakEntity<RediffApp>>, cx: &gpui_kit::App) -> Self {
        entity::read_weak(weak, cx, |root| {
            let ui = &root.ui;
            Self {
                highlight: ui.syntax_highlight,
                tests: ui.tests_filter,
                mode: ui.diff_mode,
                wrap: ui.wrap,
            }
        })
        .unwrap_or_else(|| {
            // The settings' own defaults stand in while the root is gone.
            let defaults = UiSettings::default();
            Self {
                highlight: defaults.syntax_highlight,
                tests: defaults.tests_filter,
                mode: defaults.diff_mode,
                wrap: defaults.wrap,
            }
        })
    }
}

// ----------------------------------------------------------------------
// The header and the banner
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// The header: back to the picker + what is being reviewed —
    /// directly above the sidebar. The diff viewer's settings live in
    /// the sidebar's View section now: they belong beside the review's
    /// own panels, not in a corner icon far from them. A pull request's
    /// verdict rides the row too — approved or changes requested: the
    /// answer the request carries is the review page's first question.
    fn header(&self) -> gpui_kit::AnyElement {
        // The handler outlives the render — own the handle.
        let weak_back = self.weak_self.clone();
        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .px_2()
            .py_1()
            .child(
                Button::new("back-to-branches")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back to picker")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_back.as_ref(), cx, Self::go_back);
                    }),
            )
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(reviewing_title(&self.target)),
            )
            .when_some(
                self.pr_reviews
                    .as_ref()
                    .and_then(|reviews| rediff_core::github::review_verdict(reviews)),
                |this, verdict| {
                    // The request's verdict at a glance: the approval or
                    // the request for changes the reviews stand — the
                    // blocking one winning, GitHub's merge box doing the
                    // same.
                    let (tag, label) = match verdict {
                        rediff_core::github::PullRequestVerdict::Approved => {
                            (Tag::success().outline().small(), "Approved")
                        }
                        rediff_core::github::PullRequestVerdict::ChangesRequested => {
                            (Tag::danger().outline().small(), "Changes requested")
                        }
                    };
                    this.child(
                        div()
                            .debug_selector(|| "pr-verdict-tag".to_owned())
                            .child(tag.child(label)),
                    )
                },
            )
            .into_any_element()
    }

    /// The outdated banner: a warning strip between the header and the
    /// panes — the repository moved under the session since the split
    /// ran. What the strip carries is the watch's verdict, and each
    /// escape stands only while it has something to do: the index
    /// moved, the diff on screen is outdated and the re-split reads the
    /// fresh index; files stand outside the index that the split never
    /// baselined, and the stage-all escape folds them in by staging
    /// every one of them and splitting again. A re-split of an
    /// unchanged index would re-split the same diff, and a stage-all
    /// with nothing outside the index would stage nothing — neither
    /// button stands in that state. The strip stays until the reviewer
    /// acts or the page's end.
    fn outdated_banner(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let staged_review = matches!(self.target, ReviewTarget::WorkingTree);
        let (label, note) = match &self.target {
            ReviewTarget::Branch { .. } => (
                "Re-split branch",
                "The repository changed since this branch was split — the diff on screen is outdated.".to_owned(),
            ),
            ReviewTarget::WorkingTree => {
                // The staged review's note names what moved: the
                // index's move, the leftovers outside it, or both.
                let files = |count: usize| {
                    format!(
                        "{count} file{}",
                        if count == 1 { "" } else { "s" }
                    )
                };
                let note = if self.staged_moved {
                    let mut note = "The repository changed since these changes were split — the diff on screen is outdated.".to_owned();
                    if self.leftovers > 0 {
                        use std::fmt::Write as _;
                        let _ = write!(
                            note,
                            ", and {} not in the index stay out of it.",
                            files(self.leftovers)
                        );
                    }
                    note
                } else {
                    format!(
                        "{} not in the index — untracked and unstaged changes stay out of the staged review.",
                        files(self.leftovers)
                    )
                };
                ("Re-split changes", note)
            }
            ReviewTarget::PullRequest { .. } => (
                "Re-split pull request",
                "The pull request's head moved since it was split — the diff on screen is outdated.".to_owned(),
            ),
        };
        // The escapes' stands: the staged review's re-split rides on
        // the index's move and its stage-all on files standing outside
        // the index; the other targets' news — a moved tip, a moved
        // head — is the re-split's own, and it stands with the banner.
        let resplit_stands = !staged_review || self.staged_moved;
        let stage_all_stands = staged_review && self.leftovers > 0;
        // The handler outlives the render — own the handle.
        let weak = self.weak_self.clone();
        let weak_stage = weak.clone();
        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            // A faint wash of the warning color: the strip reads as an
            // alert in both themes without shouting over the diff.
            .bg(cx.theme().colors.warning.alpha(0.12))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(cx.theme().warning),
            )
            .child(div().flex_1().text_sm().child(note))
            .when(resplit_stands, |this| {
                this.child(
                    Button::new("resplit-outdated")
                        .debug_selector(|| "resplit-outdated".to_owned())
                        .warning()
                        .small()
                        .icon(IconName::RefreshCw)
                        .label(label)
                        .tooltip("Run the split again over the repository as it stands now")
                        .on_click(move |_, _, cx| {
                            entity::with_weak(weak.as_ref(), cx, Self::resplit);
                        }),
                )
            })
            // The staged review alone carries the stage-all escape: its
            // review reads the index, so the leftovers outside it are
            // what this button folds in — stage every one of them, then
            // split again over the fresh index. A branch or pull-request
            // review reads committed changes the checkout's index never
            // touches, and carries no stage-all.
            .when(stage_all_stands, |this| {
                this.child(
                    Button::new("stage-all-resplit")
                        .debug_selector(|| "stage-all-resplit".to_owned())
                        .warning()
                        .small()
                        .icon(gpui_kit::assets::IconName::PackagePlus)
                        .label(if self.staging {
                            "Staging…"
                        } else {
                            "Stage all and split"
                        })
                        .disabled(self.staging)
                        .tooltip("Run git add -A: stage every uncommitted change, then split again so the review reads them")
                        .on_click(move |_, _, cx| {
                            entity::with_weak(weak_stage.as_ref(), cx, Self::stage_all_and_resplit);
                        }),
                )
            })
            .into_any_element()
    }
}

/// The header's "Reviewing …" title: what the review weighs, in the
/// page's one heading — the pull request by its number and name, the
/// branch by its name, the staged changes as such. The header stands
/// as the page's one title.
fn reviewing_title(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::PullRequest { number, title, .. } if !title.trim().is_empty() => {
            format!("Reviewing PR#{number}: {title}")
        }
        ReviewTarget::PullRequest { number, .. } => format!("Reviewing PR#{number}"),
        ReviewTarget::Branch { branch } => format!("Reviewing branch {branch}"),
        ReviewTarget::WorkingTree => "Reviewing staged changes".to_owned(),
    }
}

// ----------------------------------------------------------------------
// The unified sidebar
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// The review screen's one sidebar, down the window's left edge: the
    /// fold toggle on the top strip and the collapsible sections —
    /// reviews, patches, files, comments, view — plus the review
    /// controls a pull-request review carries alone. Each section
    /// carries its own actions: the re-generate control closes the
    /// patches list, the copy control heads the comments, and the view
    /// section carries the diff viewer's settings. It rides in the flex
    /// row beside the diff: it never overlays the diff, the diff takes
    /// the width that is left, and every section stays open until its
    /// own button closes it. The patches list starts open; the reviews,
    /// files, comments, the view settings, and the review controls
    /// start closed. Folded — the top strip's toggle — it shrinks to a
    /// slim rail whose one button unfolds it, and the diff takes the
    /// window's whole width.
    fn sidebar(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let weak = self.weak_self.clone();
        if self.sidebar_collapsed {
            return collapsed_sidebar(weak, cx);
        }
        let patches_count = self.visible_chunk_indices(cx).len();
        let files_count = self.diff_state.read(cx).files().len();
        let comments_count = self.comments.len();

        v_flex()
            .debug_selector(|| "review-sidebar".to_owned())
            .h_full()
            // The reviewer's dragged width when there is one; the
            // default `rems(20.)` otherwise.
            .w(self.sidebar_width.map_or_else(
                || gpui_kit::DefiniteLength::from(rems(20.)),
                gpui_kit::DefiniteLength::from,
            ))
            .flex_none()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(sidebar_top_strip(weak.as_ref(), cx))
            // Checks: the head commit's check runs — above the reviews
            // list, a pull-request review carries the section alone.
            // Every completed Actions row opens its run's log sheet;
            // every other row carrying a page opens it in the browser.
            .when(self.pr_number().is_some(), |this| {
                this.child(checks_header(self, cx))
                    .when(self.checks_open, |this| {
                        this.child(checks::check_rows(self, cx))
                    })
            })
            // Reviews: the pull request's submitted reviews, above the
            // chunk list — a pull-request review carries the section
            // alone. Every row opens its review's sheet.
            .when(self.pr_number().is_some(), |this| {
                this.child(section_header(
                    SidebarSection::Reviews,
                    "Reviews",
                    self.sidebar_reviews
                        .as_ref()
                        .map(Vec::len)
                        .map(|count| sidebar_count(count, cx)),
                    self.reviews_open,
                    weak.clone(),
                ))
                .when(self.reviews_open, |this| {
                    this.child(review_sidebar_rows(self, cx))
                })
            })
            // Patches: the list, closed by the re-generate control.
            .child(section_header(
                SidebarSection::Patches,
                "Patches",
                Some(sidebar_count(patches_count, cx)),
                self.patches_open,
                weak.clone(),
            ))
            .when(self.patches_open, |this| {
                this.child(patch_rows(self, cx)).child(regenerate_footer(
                    self.weak_self.as_ref(),
                    &self.target,
                    cx,
                ))
            })
            .child(section_header(
                SidebarSection::Files,
                "Files",
                Some(sidebar_count(files_count, cx)),
                self.files_open,
                weak.clone(),
            ))
            .when(self.files_open, |this| {
                this.child(file_sidebar_rows(self, cx))
            })
            // Comments: headed by the copy control, over the rows.
            .child(section_header(
                SidebarSection::Comments,
                "Comments",
                Some(sidebar_count(comments_count, cx)),
                self.comments_open,
                weak.clone(),
            ))
            .when(self.comments_open, |this| {
                this.child(copy_comments_strip(self))
                    .child(comment_rows(self, cx))
            })
            // View: the diff viewer's settings — Tests, layout, wrap.
            .child(section_header(
                SidebarSection::View,
                "View",
                None,
                self.view_open,
                weak.clone(),
            ))
            .when(self.view_open, |this| {
                this.child(view_settings_rows(self, cx))
            })
            // Pull Request: the GitHub review controls — the verdict
            // buttons and the review comment — at the sidebar's bottom.
            // Only a pull-request review carries the section: a branch
            // or working-tree review has nothing to publish to.
            .when(self.pr_number().is_some(), |this| {
                this.child(section_header(
                    SidebarSection::PullRequest,
                    "Pull Request",
                    None,
                    self.pr_open,
                    weak,
                ))
                .when(self.pr_open, |this| this.child(pr_review_rows(self, cx)))
            })
            .into_any_element()
    }
}

/// A sidebar section's toggle button: the disclosure chevron, the title,
/// and — for the sections that hold a list — the badge on the right:
/// the row count for most, the per-state mini-badges for the Checks
/// section. Clicking it opens or closes the section's list — one
/// section's toggle never touches another's state.
fn section_header(
    section: SidebarSection,
    title: &'static str,
    badge: Option<gpui_kit::AnyElement>,
    open: bool,
    weak: Option<WeakEntity<ReviewScreen>>,
) -> Button {
    let id = match section {
        SidebarSection::Checks => "sidebar-checks-toggle",
        SidebarSection::Reviews => "sidebar-reviews-toggle",
        SidebarSection::Patches => "sidebar-patches-toggle",
        SidebarSection::Files => "sidebar-files-toggle",
        SidebarSection::Comments => "sidebar-comments-toggle",
        SidebarSection::View => "sidebar-view-toggle",
        SidebarSection::PullRequest => "sidebar-pr-toggle",
    };
    let verb = if open { "Hide" } else { "Show" };
    let mut button = Button::new(id)
        .debug_selector(|| id.to_owned())
        .ghost()
        .small()
        .w_full()
        .justify_start()
        .icon(if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
        .label(title)
        .accessibility_label(format!("{verb} the {title} section"))
        .tooltip(format!("{verb} the {title} list"))
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                screen.toggle_sidebar_section(section, cx);
            });
        });
    if let Some(badge) = badge {
        button = button.child(badge);
    } else {
        // No badge standing: the Button's own content row centers the
        // icon and label otherwise, and every header must stand the
        // same — an empty auto-margin child still pushes them to the
        // left, the badge's own footing.
        button = button.child(div().ml_auto());
    }
    button
}

/// The Checks section's header: the toggle with its per-state
/// mini-badges — the rows ride the sidebar's chain beneath it.
fn checks_header(screen: &ReviewScreen, cx: &gpui_kit::App) -> Button {
    section_header(
        SidebarSection::Checks,
        "Checks",
        checks::checks_header_badge(screen, cx),
        screen.checks_open,
        screen.weak_self.clone(),
    )
}

/// The plain row count a section header's badge slot carries: the
/// section's row count, muted, at the right.
fn sidebar_count(count: usize, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    div()
        .ml_auto()
        .text_sm()
        .text_color(muted)
        .child(count.to_string())
        .into_any_element()
}

/// One file of the current chunk, as the files sidebar's row reads it:
/// path, status, and ±counts.
struct FileRow {
    path: String,
    status: DiffFileStatus,
    additions: usize,
    deletions: usize,
}

impl FileRow {
    fn from_diff_file(file: &DiffFile) -> Self {
        Self {
            path: file.path().to_string(),
            status: file.status(),
            additions: file.additions(),
            deletions: file.deletions(),
        }
    }

    /// A compact git-status glyph for the row.
    const fn symbol(&self) -> &'static str {
        match self.status {
            DiffFileStatus::Added => "+",
            DiffFileStatus::Deleted => "−",
            DiffFileStatus::Modified => "~",
            DiffFileStatus::Renamed => "R",
            DiffFileStatus::Copied => "C",
            // `#[non_exhaustive]`: anything newer renders as a dot.
            _ => "·",
        }
    }
}

/// The patches section's rows: the searchable chunks in stack order — a
/// position number beside the patch's title. The title wraps across as
/// many lines as it needs, so a long title reads whole instead of
/// trailing into an ellipsis; the row under review lights up. The
/// highlight is derived from the selection at every render, so a click,
/// an arrow step, or a comment jump all carry it along.
fn patch_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let hover = cx.theme().list_hover;
    let active = cx.theme().list_active;
    let highlighted = screen.highlighted_chunk_row(cx);

    let rows = screen
        .searchable_chunk_indices(cx)
        .into_iter()
        .enumerate()
        .map(|(row, stack)| {
            let title = screen
                .chunks
                .as_ref()
                .and_then(|chunks| chunks.get(stack))
                .map_or_else(String::new, |chunk| chunk.title.clone());
            let selected = highlighted == Some(row);
            // The row's handler outlives the render — own the handle.
            let weak_row = screen.weak_self.clone();
            v_flex()
                .id(("chunk-row", row))
                .debug_selector(|| format!("chunk-row-{row}"))
                .cursor_pointer()
                .rounded(cx.theme().radius)
                // `min_w_0` keeps the row from being floored by its
                // content's width, so the title wraps inside the sidebar
                // instead of stretching past it.
                .min_w_0()
                .px_2()
                .py_1()
                .when(selected, |this| this.bg(active))
                .hover(move |this| this.bg(if selected { active } else { hover }))
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak_row.as_ref(), cx, move |screen, cx| {
                        screen.select_chunk(row, cx);
                    });
                })
                .child(
                    h_flex()
                        .gap_2()
                        // Top-aligned: a title that wraps to several
                        // lines keeps its number beside the first.
                        .items_start()
                        .min_w_0()
                        .child(
                            div()
                                .flex_none()
                                .text_sm()
                                .text_color(muted)
                                .child(format!("{}.", row + 1)),
                        )
                        // No ellipsis: the title wraps to whole lines.
                        .child(div().flex_1().min_w_0().text_sm().child(title)),
                )
                .into_any_element()
        });

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(rows)
        .into_any_element()
}

/// The files section's rows: the current chunk's parsed files — a status
/// glyph, the path, and the ±counts. The path wraps across as many lines
/// as it needs, so a long path reads whole; the row the reviewer last
/// clicked lights up. A click scrolls the diff to the file's header.
fn file_sidebar_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let hover = cx.theme().list_hover;
    let active = cx.theme().list_active;
    let selected = screen.selected_file;
    // The installed diff's files, read once: the rows borrow the guard,
    // which stands until the pane below is built.
    let installed = screen.diff_state.read(cx);
    let rows = installed
        .files()
        .iter()
        .map(FileRow::from_diff_file)
        .enumerate()
        .map(|(row, file)| {
            let symbol = file.symbol();
            let stats = format!("+{} −{}", file.additions, file.deletions);
            let is_selected = selected == Some(row);
            // The row's handler outlives the render — own the handle and the
            // path it scrolls to.
            let weak_row = screen.weak_self.clone();
            let path = file.path.clone();
            v_flex()
                .id(("file-row", row))
                .debug_selector(|| format!("file-row-{row}"))
                .cursor_pointer()
                .rounded(cx.theme().radius)
                .min_w_0()
                .px_2()
                .py_1()
                .when(is_selected, |this| this.bg(active))
                .hover(move |this| this.bg(if is_selected { active } else { hover }))
                // The path shows in the row first (a clone of it); the click
                // handler takes the owned path last.
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .justify_between()
                        .min_w_0()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .items_start()
                                .child(div().flex_none().text_sm().text_color(muted).child(symbol))
                                // No ellipsis: the path wraps to whole lines.
                                .child(div().flex_1().min_w_0().text_sm().child(path.clone())),
                        )
                        .child(div().flex_none().text_sm().text_color(muted).child(stats)),
                )
                .on_click(move |_, _, cx| {
                    let path = path.clone();
                    entity::with_weak(weak_row.as_ref(), cx, move |screen, cx| {
                        screen.selected_file = Some(row);
                        screen.scroll_to_file(&path, cx);
                        cx.notify();
                    });
                })
                .into_any_element()
        });

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(rows)
        .into_any_element()
}

/// The comments section's rows: this review's comments, oldest position
/// first as the store holds them, over the pending deletions — the
/// comments the reviewer deleted locally and GitHub may still carry,
/// struck through and tagged, each with its restore control.
/// The sidebar's reviews list: every submitted review of the pull
/// request in chronological order, each row over the reviewer's face
/// and name, the verdict's tag, the resolved/total counter, and the
/// posting time. A row's click opens the review's sheet — its message
/// and every comment it carries, sliding in from the left — so every
/// review's contents stand readable, the comment-only ones among them.
/// The reviewer's own rows carry a subtle "you" marker.
fn review_sidebar_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;

    let Some(rows) = screen.sidebar_reviews.as_ref() else {
        // No reviews' answer has stood up yet — the open's fetch is in
        // flight or the cache missed: the quiet line stands the wait.
        return div()
            .flex_1()
            .min_h_0()
            .px_3()
            .py_2()
            .child(div().text_sm().text_color(muted).child("No reviews yet."))
            .into_any_element();
    };
    if rows.is_empty() {
        return div()
            .flex_1()
            .min_h_0()
            .px_3()
            .py_2()
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("No reviews on this pull request yet."),
            )
            .into_any_element();
    }

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(rows.iter().map(|row| review_sidebar_row(screen, row, cx)))
        .into_any_element()
}

/// One review as the sidebar's list draws it: the face and the name on
/// the first line with the verdict's tag at its right, the counter and
/// the posting time on the second. The row opens the review's sheet
/// when it carries one.
fn review_sidebar_row(
    screen: &ReviewScreen,
    row: &super::SidebarReviewRow,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let hover = cx.theme().list_hover;
    // The reviewer's own rows carry the subtle marker.
    let mine = screen
        .reviewer
        .login
        .as_deref()
        .is_some_and(|login| login == row.author && !row.author.is_empty());
    // The counter's tooltip in its literal words — the two numbers the
    // row wears stand behind it.
    let counter_tooltip = "Resolved | Total comments from this review".to_owned();
    let counter = format!("{}/{}", row.counters.resolved, row.counters.total);
    // The posting time reads at a glance — `3 days ago` — over the
    // absolute stamp's tooltip. A pending review carries no stamp yet:
    // no time stands.
    let relative = row
        .submitted_at
        .as_deref()
        .map_or_else(String::new, discussion::relative_time);
    let absolute = row
        .submitted_at
        .as_deref()
        .map_or_else(String::new, discussion::format_timestamp);
    // The row's handler outlives the render — own the handle it rides.
    let weak_row = screen.weak_self.clone();
    let review_id = row.id;
    v_flex()
        .id(format!("review-sidebar-row-{}", row.id))
        .debug_selector(move || format!("review-sidebar-row-{}", row.id))
        .min_w_0()
        .px_2()
        .py_1()
        .rounded(cx.theme().radius)
        .cursor_pointer()
        .hover(move |this| this.bg(hover))
        .on_click(move |_, window, cx| {
            // The outer closure is `Fn`: the inner one owns its own copy
            // of the handle per click.
            let weak_row = weak_row.clone();
            entity::with_weak(weak_row.as_ref(), cx, move |screen, cx| {
                // The click opens the review's sheet — its message and
                // every comment it carries.
                screen.open_review_sheet(review_id, window, cx);
            });
        })
        // The author's line: the face, the name, the "you" marker, and
        // the verdict's tag at the right.
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .min_w_0()
                .child(comment_avatar(row.avatar_url.as_deref(), &row.author, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(muted)
                        .child(row.author.clone()),
                )
                .when(mine, |this| {
                    this.child(div().text_xs().text_color(muted).child("you"))
                })
                .child(review_state_tag(row.state, cx)),
        )
        // The counters' line: the resolved/total stand, then the
        // posting time — indented to stand with the name's start.
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .min_w_0()
                .pl_6()
                .child(
                    div()
                        .id(format!("review-sidebar-counter-{}", row.id))
                        .tooltip(move |_, cx| {
                            cx.new(|_| {
                                gpui_kit::component::tooltip::Tooltip::new(counter_tooltip.clone())
                            })
                            .into()
                        })
                        .text_xs()
                        .text_color(muted)
                        .child(counter),
                )
                .when(!relative.is_empty(), |this| {
                    this.child(
                        div()
                            .id(format!("review-sidebar-time-{}", row.id))
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    gpui_kit::component::tooltip::Tooltip::new(absolute.clone())
                                })
                                .into()
                            })
                            .text_xs()
                            .text_color(muted)
                            .child(relative),
                    )
                }),
        )
        .into_any_element()
}

fn comment_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;

    if screen.comments.is_empty() {
        return div()
            .flex_1()
            .min_h_0()
            .px_3()
            .py_2()
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("No comments on this review yet."),
            )
            .into_any_element();
    }

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(
            screen
                .comments
                .iter()
                .map(|comment| comment_row(screen, comment, cx)),
        )
        .into_any_element()
}

/// One comment row: it reads as its author — the avatar or the initial,
/// the name — over the position (path, lines, side) and the comment's
/// text, with the outlined tags at the author's right and the copy
/// control beside them. A click travels to the comment: its patch
/// installs and the diff scrolls to the line; the copy button's own
/// click stays out of the row's.
fn comment_row(
    screen: &ReviewScreen,
    comment: &DiffComment,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let hover = cx.theme().list_hover;
    let id = comment_id(&comment.path, comment.side, comment.start, comment.end);
    let outdated = screen.comment_outdated.contains(&id);
    let position = if comment.start == comment.end {
        format!("{}:{}", comment.path, comment.start)
    } else {
        format!("{}:{}-{}", comment.path, comment.start, comment.end)
    };
    let text = comment.text.clone();
    let author = comment.author.clone();
    // The row's face: the comment's own stamp, the reviewer's avatar
    // standing in until one is stamped — the API's backfill answer.
    let avatar_url = comment
        .avatar_url
        .clone()
        .or_else(|| screen.reviewer.avatar());
    // The row's handler outlives the render — own the handle and the
    // coordinates it travels to.
    let weak_row = screen.weak_self.clone();
    let (path, side, start, end) = (
        comment.path.clone(),
        comment.side,
        comment.start,
        comment.end,
    );
    // The copy handler owns the comment's clipboard text — one row's
    // worth, position and text alike.
    let weak_copy = screen.weak_self.clone();
    let copied = comments_clipboard(std::iter::once(comment));
    v_flex()
        .id(id.clone())
        .debug_selector(|| format!("comment-row-{id}"))
        .cursor_pointer()
        .rounded(cx.theme().radius)
        // `min_w_0` keeps the row from being floored by its content's
        // width, so the position and text wrap inside the sidebar
        // instead of stretching past it.
        .min_w_0()
        .px_2()
        .py_1()
        .hover(move |this| this.bg(hover))
        .on_click(move |_, _, cx| {
            // The outer closure is `Fn`: the inner one gets its own
            // copy of the path per click.
            let path = path.clone();
            entity::with_weak(weak_row.as_ref(), cx, move |screen, cx| {
                screen.jump_to_comment(&path, side, start, end, cx);
            });
        })
        .child(
            // The author's line: the face, the name, and — at the
            // right — the outdated tag and the copy control.
            h_flex()
                .gap_1()
                .items_center()
                .min_w_0()
                .child(comment_avatar(avatar_url.as_deref(), &author, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(muted)
                        .child(author),
                )
                .when(outdated, |this| this.child(outdated_tag()))
                .child(copy_comment_button(weak_copy, &id, copied)),
        )
        .child(
            // The position — filename, lines, side — recedes as muted
            // grey; no ellipsis, so a long one wraps to whole lines.
            div()
                .min_w_0()
                .text_sm()
                .text_color(muted)
                .child(format!("{position} ({})", side_name(side))),
        )
        .child(
            // The comment itself reads in full-strength foreground;
            // no ellipsis, so it wraps to whole lines.
            div().min_w_0().text_sm().child(text),
        )
        .into_any_element()
}

/// The author's face at comment scale: the avatar image when there is
/// one — the image cache loads it off the render, the author's initial
/// standing in while it loads and if it fails — or the initial alone in
/// a muted disc.
pub(super) fn comment_avatar(
    avatar_url: Option<&str>,
    author: &str,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let size = gpui_kit::px(16.);
    let muted = cx.theme().muted_foreground;
    // The initial: the author's first character, upper-cased — a `?`
    // stands in for a name that carries none.
    let initial = author
        .chars()
        .next()
        .map_or('?', |c| c.to_uppercase().next().unwrap_or(c))
        .to_string();
    let disc = move || {
        // The closure stands as `Fn` — the fallback may be drawn more
        // than once — so the initial is cloned per draw, never moved.
        let initial = initial.clone();
        div()
            .w(size)
            .h(size)
            .rounded_full()
            .bg(muted.alpha(0.25))
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .child(div().text_xs().text_color(muted).child(initial))
            .into_any_element()
    };
    match avatar_url {
        Some(url) => div()
            .w(size)
            .h(size)
            .rounded_full()
            .overflow_hidden()
            .flex_none()
            .child(
                gpui_kit::img(url)
                    .w_full()
                    .h_full()
                    .object_fit(gpui_kit::ObjectFit::Cover)
                    .with_fallback(disc),
            )
            .into_any_element(),
        None => disc(),
    }
}

/// One comment row's copy control: the comment — its position and its
/// text, the same shape the copy-all control writes — to the clipboard.
/// The row beneath it is clickable (a click travels to the comment), so
/// the button's press stops its propagation: copying a comment must not
/// jump to it.
fn copy_comment_button(
    weak: Option<WeakEntity<ReviewScreen>>,
    id: &str,
    text: String,
) -> gpui_kit::Div {
    div()
        .flex_none()
        // The press belongs to the button alone — the row's jump never
        // sees it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            Button::new(format!("copy-comment-{id}"))
                .debug_selector(|| "copy-comment".to_owned())
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .tooltip("Copy this comment")
                .accessibility_label("Copy this comment")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        crate::app::toast(
                            screen.weak.as_ref(),
                            crate::app::Toast::Success,
                            "Comment copied",
                            cx,
                        );
                    });
                }),
        )
}

/// The outlined warning tag: a comment whose lines no longer read as it
/// spoke to them. Small, outlined, warning-tinted — a mark, not a wall.
fn outdated_tag() -> gpui_kit::Div {
    div()
        .debug_selector(|| "comment-outdated-tag".to_owned())
        .child(Tag::warning().outline().small().child("outdated"))
}

/// The review's state as the sidebar's tag reads it: the verdict the
/// approval or the request for changes carries — the same colors the
/// header's badge rides — a comment standing as one, a dismissal as
/// another, and a pending review as quiet text: nothing has landed to
/// tag.
pub(super) fn review_state_tag(
    state: rediff_core::github::ReviewState,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    match state {
        rediff_core::github::ReviewState::Approved => Tag::success()
            .outline()
            .small()
            .child("Approved")
            .into_any_element(),
        rediff_core::github::ReviewState::ChangesRequested => Tag::danger()
            .outline()
            .small()
            .child("Changes requested")
            .into_any_element(),
        rediff_core::github::ReviewState::Commented => Tag::info()
            .outline()
            .small()
            .child("Commented")
            .into_any_element(),
        rediff_core::github::ReviewState::Dismissed => Tag::warning()
            .outline()
            .small()
            .child("Dismissed")
            .into_any_element(),
        rediff_core::github::ReviewState::Pending => div()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child("Pending")
            .into_any_element(),
    }
}

/// The author's name as the page draws it: a link to their GitHub
/// profile — the click opens it in the browser. A name GitHub reports
/// none for (a deleted account) stands as plain text: there is no
/// profile to open. The `scope` names the item the link rides — the
/// description's and the threads' names never collide on GitHub's own
/// ids.
pub(super) fn author_name(
    scope: &str,
    item_id: u64,
    author: &str,
    _cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    if author.is_empty() {
        return div().text_sm().into_any_element();
    }
    let url = format!("https://github.com/{author}");
    Button::new(format!("{scope}-author-link-{item_id}"))
        .debug_selector(move || format!("{scope}-author-link-{item_id}"))
        .link()
        .small()
        .label(author.to_owned())
        .on_click(move |_, _, cx| {
            cx.open_url(&url);
        })
        .into_any_element()
}

/// The conversation's Markdown view: the text as Markdown with the
/// discussion's extensions on it — GitHub's alert markers stand as
/// tinted surfaces. Every view of the page rides it alike: a thread
/// comment, the review sheet's bodies. Every fenced code block in it
/// carries the copy control in its corner — the code rides to the
/// clipboard verbatim.
pub(super) fn discussion_markdown(id: impl Into<gpui_kit::ElementId>, text: &str) -> TextView {
    TextView::markdown(id, text)
        .markdown_extensions(discussion_markdown_extensions())
        .code_block_actions(|code_block, _, _| {
            let code = code_block.code().to_string();
            Button::new("copy-code")
                .debug_selector(|| "copy-code-button".to_owned())
                .ghost()
                .xsmall()
                .icon(gpui_kit::assets::IconName::Copy)
                .tooltip("Copy code")
                .accessibility_label("Copy code")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                })
        })
}

/// The Markdown extensions the page's Markdown views ride: GitHub's
/// alert markers — `> [!NOTE]` and kin — stand as tinted surfaces
/// with their icon and title, GitHub's own shape. The names match
/// case-insensitively, so `[!NOTE]` opens the `note` surface.
fn discussion_markdown_extensions() -> gpui_kit::component::text::MarkdownExtensions {
    gpui_kit::component::text::MarkdownExtensions::default()
        .block_surface("note", |_, cx| {
            alert_surface(cx, IconName::Info, "Note", cx.theme().colors.info)
        })
        .block_surface("tip", |_, cx| {
            alert_surface(
                cx,
                gpui_kit::assets::IconName::Lightbulb,
                "Tip",
                cx.theme().colors.success,
            )
        })
        .block_surface("important", |_, cx| {
            alert_surface(
                cx,
                IconName::CircleAlert,
                "Important",
                cx.theme().colors.accent,
            )
        })
        .block_surface("warning", |_, cx| {
            alert_surface(
                cx,
                IconName::TriangleAlert,
                "Warning",
                cx.theme().colors.warning,
            )
        })
        .block_surface("caution", |_, cx| {
            alert_surface(
                cx,
                gpui_kit::assets::IconName::OctagonAlert,
                "Caution",
                cx.theme().colors.danger,
            )
        })
}

/// One alert surface's container: the tint, the shape, and the icon
/// over the title — the Markdown's blocks ride appended beneath.
fn alert_surface(
    cx: &gpui_kit::App,
    icon: impl Into<Icon>,
    title: &str,
    color: gpui_kit::Hsla,
) -> gpui_kit::Div {
    div()
        .bg(color.alpha(0.12))
        .rounded(cx.theme().radius)
        .p_3()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(icon).size_4().text_color(color))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(title.to_owned()),
                ),
        )
}

/// The comment body as the page draws it: the prose Markdown through
/// the conversation's view, and every `<details>` block GitHub would
/// fold — its summary line over the content it hides — as a box whose
/// header click flips the fold. The hidden Markdown rides the same
/// view, so the flavor stands within it alike, and nested details fold
/// in their turn. `owner` names the comment the body rides; `path` the
/// block's place within it — empty at the top, `0` or `0/1` beneath.
pub(super) fn render_body_segments(
    body: &str,
    owner: &str,
    path: &str,
    open_state: &HashMap<String, bool>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let segments = details::split_details(body);
    let base = details_key(owner, path);
    // A body carrying no details stands the one Markdown view it was.
    if let [details::BodySegment::Markdown(text)] = segments.as_slice() {
        return discussion_markdown(format!("body-prose-{base}"), text)
            .w_full()
            .into_any_element();
    }
    let muted = cx.theme().muted_foreground;
    let mut root = v_flex().gap_2().w_full();
    for (ix, segment) in segments.iter().enumerate() {
        match segment {
            details::BodySegment::Markdown(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                root = root.child(discussion_markdown(format!("body-prose-{base}-{ix}"), text));
            }
            details::BodySegment::Details {
                summary,
                initially_open,
                inner,
            } => {
                // The block's path within the body — `0` at the top,
                // `0/1` for a nested one — and the state key naming it.
                let block_path = if path.is_empty() {
                    ix.to_string()
                } else {
                    format!("{path}/{ix}")
                };
                let key = details_key(owner, &block_path);
                let open = open_state.get(&key).copied().unwrap_or(*initially_open);
                // The header's click: the block stands at the opposite
                // of its default — the `open` attribute's own stand.
                let weak_toggle = weak.cloned();
                let key_toggle = key.clone();
                let default_toggle = *initially_open;
                let box_label_id = key.clone();
                let header_label_id = key.clone();
                let content_label_id = key.clone();
                let has_summary = !summary.trim().is_empty();
                root = root.child(
                    v_flex()
                        .debug_selector(move || format!("details-box-{box_label_id}"))
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            // The header: the arrow — `>` folded, `v`
                            // standing — over the summary. The whole
                            // header is the click that flips the fold,
                            // GitHub's own shape.
                            h_flex()
                                .id(format!("details-header-{key}"))
                                .debug_selector(move || format!("details-header-{header_label_id}"))
                                .cursor_pointer()
                                .gap_2()
                                .items_center()
                                .px_2()
                                .py_1()
                                .on_click(move |_, _, cx| {
                                    let key = key_toggle.clone();
                                    entity::with_weak(
                                        weak_toggle.as_ref(),
                                        cx,
                                        move |screen, cx| {
                                            screen.toggle_details_open(key, default_toggle, cx);
                                        },
                                    );
                                })
                                .child(
                                    Icon::new(if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size_3()
                                    .text_color(muted),
                                )
                                .when(has_summary, |this| {
                                    this.child(discussion_markdown(
                                        format!("details-summary-{key}"),
                                        summary,
                                    ))
                                }),
                        )
                        // The hidden Markdown, standing only while the
                        // block stands open — nested segments fold in
                        // their turn.
                        .when(open, |this| {
                            this.child(
                                div()
                                    .debug_selector(move || {
                                        format!("details-content-{content_label_id}")
                                    })
                                    .px_2()
                                    .pb_2()
                                    .child(render_body_segments(
                                        inner,
                                        owner,
                                        &block_path,
                                        open_state,
                                        weak,
                                        cx,
                                    )),
                            )
                        }),
                );
            }
        }
    }
    root.into_any_element()
}

/// The state key naming a block: the owner comment's id and the block's
/// path within it — `owner` at the top, `owner/0` beneath.
fn details_key(owner: &str, path: &str) -> String {
    if path.is_empty() {
        owner.to_owned()
    } else {
        format!("{owner}/{path}")
    }
}

/// The View section's rows: the diff viewer's settings — the Tests
/// filter, the layout (diff style), and line wrapping. Each row reads
/// as its label over its control: a dropdown carrying the current value
/// for the two choices, a switch for the flag. Every control writes the
/// global UI settings through the root and applies to this review on the
/// spot — the same write path the Settings page uses.
fn view_settings_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let settings = ViewSettings::read(screen.weak.as_ref(), cx);
    // The controls need the root to write the settings through and this
    // page's handle to apply them; without the root the rows still draw
    // — their clicks simply have nowhere to write.
    let root = screen.weak.clone();
    let review = screen.weak_self.clone();
    v_flex()
        .debug_selector(|| "view-settings-rows".to_owned())
        .flex_none()
        .gap_1()
        .px_2()
        .py_1()
        .pb_2()
        .child(view_setting_row(
            "Tests",
            tests_dropdown(root.as_ref(), review.as_ref(), settings.tests),
        ))
        .child(view_setting_row(
            "Layout",
            layout_dropdown(root.as_ref(), review.as_ref(), settings.mode),
        ))
        .child(view_setting_row(
            "Wrap lines",
            // The switch carries no selector of its own — the wrapper
            // gives the test hook.
            div()
                .debug_selector(|| "view-wrap-switch".to_owned())
                .child(wrap_switch(root.as_ref(), review.as_ref(), settings.wrap)),
        ))
        .into_any_element()
}

/// One View-section row: the setting's label on the left, its control
/// right-aligned — the same reading the sidebar's other rows carry, at
/// the settings' scale.
fn view_setting_row(label: &'static str, control: impl IntoElement) -> gpui_kit::AnyElement {
    h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .min_w_0()
        .child(div().text_sm().child(label))
        .child(control)
        .into_any_element()
}

/// The Pull Request section's rows: the review comment the verdict
/// carries, and the verdict itself — Approve and Request changes, the
/// API's word for rejecting. Every comment in the store rides along
/// with the review; the muted line under the buttons counts them. One
/// publish stands at a time: both buttons stand down while it is in
/// flight.
fn pr_review_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let drafts = screen.draft_comments().len();
    let weak_approve = screen.weak_self.clone();
    let weak_reject = screen.weak_self.clone();
    // The two verdict buttons share the row evenly: `flex_1` on each —
    // grow from a zero basis. A full width would not do: the button's
    // own render stands flex-shrink at zero, so two full-width buttons
    // overflow the row and the second lands outside the sidebar, under
    // the diff pane.
    let approve = Button::new("pr-approve")
        .debug_selector(|| "pr-approve".to_owned())
        .small()
        .flex_1()
        .icon(IconName::Check)
        .label("Approve")
        .tooltip("Approve the pull request — every new comment rides along with the review")
        .accessibility_label("Approve the pull request")
        .disabled(screen.publishing)
        .loading(screen.publishing)
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_approve.as_ref(), cx, |screen, cx| {
                screen.submit_review(ReviewEvent::Approve, cx);
            });
        });
    let reject = Button::new("pr-request-changes")
        .debug_selector(|| "pr-request-changes".to_owned())
        .outline()
        .small()
        .flex_1()
        .icon(IconName::CircleX)
        .label("Request changes")
        .tooltip("Reject the pull request — every new comment rides along with the review")
        .accessibility_label("Request changes on the pull request")
        .disabled(screen.publishing)
        .loading(screen.publishing)
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_reject.as_ref(), cx, |screen, cx| {
                screen.submit_review(ReviewEvent::RequestChanges, cx);
            });
        });
    v_flex()
        .debug_selector(|| "pr-review-rows".to_owned())
        .flex_none()
        .gap_2()
        .px_2()
        .py_1()
        .pb_2()
        // The review comment the verdict carries — optional, GitHub
        // accepts an approval without one.
        .when_some(screen.review_body.clone(), |this, body| {
            this.child(Textarea::new(&body).w_full().h(rems(3.)))
        })
        .child(h_flex().gap_1().child(approve).child(reject))
        .child(div().text_xs().text_color(muted).child(if drafts == 0 {
            "No new comments to publish".to_owned()
        } else if drafts == 1 {
            "1 comment will ride along with the review".to_owned()
        } else {
            format!("{drafts} comments will ride along with the review")
        }))
        .into_any_element()
}

/// The sidebar's top strip: the fold toggle on the right edge. It folds
/// the whole sidebar away so the diff takes the window's whole width.
fn sidebar_top_strip(
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    h_flex()
        .flex_none()
        .items_center()
        .justify_end()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(collapse_sidebar_button(weak))
        .into_any_element()
}

/// The comments section's heading control: copies this review's comments
/// — and only the ones that are not outdated; another review's comments
/// are not in this store to begin with. It heads the section, over the
/// rows. Publishing rides the review itself: the verdict's buttons carry
/// the comments to GitHub — there is no sync control of its own anymore.
fn copy_comments_strip(screen: &ReviewScreen) -> gpui_kit::AnyElement {
    let weak_copy = screen.weak_self.clone();
    let row = h_flex().gap_1().child(copy_comments_button(weak_copy));
    div()
        .flex_none()
        .px_2()
        .py_1()
        .child(row)
        .into_any_element()
}

/// The fold toggle: folds the whole sidebar away. Icon-only — the strip's
/// right-edge control.
fn collapse_sidebar_button(weak: Option<&WeakEntity<ReviewScreen>>) -> Button {
    // The handler outlives the render — own the handle.
    let weak = weak.cloned();
    Button::new("sidebar-collapse")
        .debug_selector(|| "sidebar-collapse".to_owned())
        .ghost()
        .small()
        .icon(IconName::PanelLeftClose)
        .tooltip("Hide the sidebar")
        .accessibility_label("Hide the sidebar")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, ReviewScreen::toggle_sidebar_collapsed);
        })
}

/// The folded sidebar: a slim rail down the left edge whose one button
/// unfolds it again. The diff takes the width the rail leaves — the
/// review experience undisturbed, the sidebar one click away.
fn collapsed_sidebar(
    weak: Option<WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    v_flex()
        .h_full()
        .w(rems(3.))
        .flex_none()
        .items_center()
        .border_r_1()
        .border_color(cx.theme().border)
        .pt_1()
        .child(expand_sidebar_button(weak))
        .into_any_element()
}

/// The unfold toggle on the folded rail: brings the sidebar back, every
/// section exactly as the reviewer left it.
fn expand_sidebar_button(weak: Option<WeakEntity<ReviewScreen>>) -> Button {
    Button::new("sidebar-expand")
        .debug_selector(|| "sidebar-expand".to_owned())
        .ghost()
        .small()
        .icon(IconName::PanelLeftOpen)
        .tooltip("Show the sidebar")
        .accessibility_label("Show the sidebar")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, ReviewScreen::toggle_sidebar_collapsed);
        })
}

/// The sidebar resize edge's drag payload. GPUI tells drags apart by their
/// payload's type, so this marker keeps the band's drag distinct from every
/// other drag in the window; there is exactly one sidebar band, so it
/// carries no data. The drag renders nothing — what moves is the sidebar's
/// width, not a preview under the cursor.
struct ResizeSidebar;

/// The sidebar's resize edge: a thin, full-height band along the boundary
/// with the diff. Press and drag to widen or narrow the bar — the width
/// tracks the pointer as a delta from where the press landed, clamped to a
/// usable range, so the sidebar never collapses to nothing or bleeds across
/// the window.
fn sidebar_resize_band(weak: Option<&WeakEntity<ReviewScreen>>) -> gpui_kit::AnyElement {
    // Each handler outlives the render and is its own `move` closure, so
    // each owns a handle of its own.
    let weak_press = weak.cloned();
    let weak_drag = weak.cloned();
    div()
        .id("sidebar-resize-band")
        .debug_selector(|| "sidebar-resize-band".to_owned())
        .w(gpui_kit::px(6.))
        .h_full()
        .flex_none()
        // The band occludes: nothing behind it — the sidebar's edge, the
        // diff — reads the pointer while it sits on the handle.
        .occlude()
        .cursor_col_resize()
        .on_drag(ResizeSidebar, |_, _, _, cx| {
            cx.stop_propagation();
            cx.new(|_| gpui_kit::Empty)
        })
        // Record where the pointer pressed and how wide the bar stood
        // there: the drag measures from that anchor.
        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, window, cx| {
            let default = rems(20.).to_pixels(window.rem_size());
            let press_x = e.position.x;
            entity::with_weak(weak_press.as_ref(), cx, move |screen, _cx| {
                let width = screen.sidebar_width.unwrap_or(default);
                screen.resize_origin = Some((press_x, width));
            });
        })
        .on_drag_move(move |e: &DragMoveEvent<ResizeSidebar>, window, cx| {
            let rem = window.rem_size();
            let min = rems(12.).to_pixels(rem);
            let max = rems(40.).to_pixels(rem);
            let pointer_x = e.event.position.x;
            entity::with_weak(weak_drag.as_ref(), cx, move |screen, cx| {
                if let Some((press_x, width)) = screen.resize_origin {
                    let next = width + (pointer_x - press_x);
                    screen.sidebar_width = Some(if next < min {
                        min
                    } else if next > max {
                        max
                    } else {
                        next
                    });
                    cx.notify();
                }
            });
        })
        .into_any_element()
}

/// The patches section's footer: the re-generate control closing the
/// chunk list — the split runs again over the reviewed changes, steered
/// by an optional comment the dialog collects.
fn regenerate_footer(
    weak: Option<&WeakEntity<ReviewScreen>>,
    target: &ReviewTarget,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let weak = weak.cloned();
    let target = target.clone();
    let button = Button::new("regenerate-split")
        .debug_selector(|| "regenerate-split".to_owned())
        .ghost()
        .small()
        .w_full()
        .icon(IconName::RefreshCw)
        .label("Regenerate split")
        .tooltip("Run the split again; an optional comment steers the regrouping")
        .on_click(move |_, window, cx| {
            open_regen_dialog(weak.as_ref(), &target, window, cx);
        });
    div()
        .flex_none()
        .px_1()
        .py_1()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(button)
        .into_any_element()
}

/// Open the re-generate dialog. The comment input belongs to this
/// opening — created before the builder runs, since the dialog layer may
/// rebuild it — and the layer owns the overlay, Esc, and the one-time
/// initial focus. A plain `Dialog` renders no buttons of its own: the
/// footer composes them — Cancel closes through the dialog's own id,
/// Regenerate submits through the screen's weak handle and then closes.
/// The `on_ok` prop keeps the keyboard path: Enter dispatches Confirm,
/// which runs the same submit. The context-mode selector stands at the
/// configured mode when the dialog opens — one switch for this split,
/// held on the screen; the config file never carries it.
fn open_regen_dialog(
    weak: Option<&WeakEntity<ReviewScreen>>,
    target: &ReviewTarget,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let input = cx.new(|cx| {
        InputState::new(window, cx).placeholder("e.g. keep tests with their prod change")
    });
    // The dialog's wording follows what is being re-split.
    let changes = match target {
        ReviewTarget::Branch { .. } => "The split runs again over this branch's changes.",
        ReviewTarget::WorkingTree => "The split runs again over your uncommitted changes.",
        ReviewTarget::PullRequest { .. } => {
            "The split runs again over this pull request's changes."
        }
    };
    // The selector prefills with the configured mode, read through the
    // screen's root handle the way the view settings ride. While the
    // root is gone the default stands in.
    let configured = entity::read_weak(weak, cx, |screen| {
        entity::read_weak(screen.weak.as_ref(), cx, |root| {
            root.config.llm.context_mode
        })
    })
    .flatten()
    .unwrap_or_default();
    entity::with_weak(weak, cx, |screen, _| {
        screen.regen_context_mode = Some(configured);
    });
    let weak = weak.cloned();
    // The dialog's id arrives with `open_dialog`'s return; the buttons
    // close through it once the user can click them.
    let dialog_id = Rc::new(Cell::new(None::<DialogId>));
    let id_ref = dialog_id.clone();
    let initial_focus = Cell::new(true);
    let id = window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let id_cancel = id_ref.clone();
        let cancel = Button::new("reprompt-cancel")
            .ghost()
            .small()
            .label("Cancel")
            .on_click(move |_, window, cx| {
                if let Some(id) = id_cancel.get() {
                    window.close_dialog_by_id(id, cx);
                }
            });
        let weak_submit = weak.clone();
        let input_submit = input.clone();
        let id_submit = id_ref.clone();
        let submit = Button::new("reprompt-submit")
            .small()
            .label("Regenerate")
            .on_click(move |_, window, cx| {
                entity::with_weak(weak_submit.as_ref(), cx, |screen, cx| {
                    screen.submit_reprompt(&input_submit, cx);
                });
                if let Some(id) = id_submit.get() {
                    window.close_dialog_by_id(id, cx);
                }
            });
        let weak_ok = weak.clone();
        let input_ok = input.clone();
        dialog
            .title("Regenerate split")
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "{changes} An optional comment tells the model how to regroup."
                    )),
            )
            .child(Input::new(&input).w_full())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Context mode"),
                    )
                    .child(regen_context_selector(weak.as_ref(), cx)),
            )
            .button_props(DialogButtonProps::default().on_ok(move |_, _, cx| {
                entity::with_weak(weak_ok.as_ref(), cx, |screen, cx| {
                    screen.submit_reprompt(&input_ok, cx);
                });
                true
            }))
            .footer(DialogFooter::new().child(cancel).child(submit))
    });
    dialog_id.set(Some(id));
}

/// The regenerate dialog's context-mode selector: the standing pick as
/// its label over the dropdown; the menu checks it and offers the
/// other. The pick rides the screen — one split's switch, never the
/// config's — and a click switches it, repainting the label.
fn regen_context_selector(
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> impl gpui_kit::IntoElement {
    let current = entity::read_weak(weak, cx, |screen| screen.regen_context_mode)
        .flatten()
        .unwrap_or_default();
    let weak_menu = weak.cloned();
    Button::new("regen-context-mode")
        .debug_selector(|| "regen-context-mode".to_owned())
        .ghost()
        .small()
        .label(context_mode_label(current))
        .child(Icon::new(IconName::ChevronDown).size_3())
        .tooltip("How much diff context this split carries — for this split alone")
        .accessibility_label("Context mode")
        .dropdown_menu(move |menu, _window, _cx| {
            menu.item(regen_context_item(
                "Minimal",
                ContextMode::Minimal,
                current == ContextMode::Minimal,
                weak_menu.clone(),
            ))
            .item(regen_context_item(
                "Full",
                ContextMode::Full,
                current == ContextMode::Full,
                weak_menu.clone(),
            ))
        })
}

/// One context-mode row: checked when it is the standing pick; clicking
/// switches this split's context mode on the screen.
fn regen_context_item(
    label: &'static str,
    mode: ContextMode,
    checked: bool,
    weak: Option<WeakEntity<ReviewScreen>>,
) -> PopupMenuItem {
    PopupMenuItem::new(label)
        .checked(checked)
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.regen_context_mode = Some(mode);
                cx.notify();
            });
        })
}

/// The context mode as the selector's label spells it.
const fn context_mode_label(mode: ContextMode) -> &'static str {
    match mode {
        ContextMode::Minimal => "Minimal",
        ContextMode::Full => "Full",
    }
}

// ----------------------------------------------------------------------
// The center pane
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// Center: loading spinner, failure pane, empty states, or the diff
    /// itself. The diff wraps long lines when the setting is on. Every
    /// file header carries the detail toggle and the reveal control: the
    /// card below an expanded file's header is application content
    /// supplied as a file annotation, and the reveal shows the file's
    /// whole contents in place of the chunk diff — on a revealed file the
    /// same slot carries the way back.
    fn center_pane(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let settings = ViewSettings::read(self.weak.as_ref(), cx);
        let pane = div().flex_1().min_w_0().h_full();

        if self.loading {
            return self.loading_view(cx);
        }

        // A failed or blocked dispatch takes the pane: the failure's
        // retry, or the block's fetch button — never "no changes".
        if let Some(state_pane) = self.dispatch_pane(cx) {
            return pane.child(state_pane).into_any_element();
        }

        let (chunk_count, visible_count) = self.chunk_counts(cx);
        if let Some(empty) = self.empty_pane(chunk_count, visible_count) {
            return pane.child(empty).into_any_element();
        }

        // The detail cards and the comment annotations: snapshotted once,
        // owned by the element tree below; each closure keeps its own
        // owned handle on the snapshots it renders from. The outdated
        // verdicts ride along: a card tags itself when its comment's id
        // stands in the set.
        let (details, mut annotations) = detail_cards(self, cx);
        let (comments, comment_annotations) = comment_snapshot(self);
        annotations.extend(comment_annotations);
        // The review threads ride beside them: one annotation per thread
        // whose anchor renders — inline or pinned inside its file's
        // block — and the card snapshots the render callback reads.
        let (thread_cards, thread_annotations) = thread_snapshot(self, cx);
        annotations.extend(thread_annotations);
        let (draft_at, draft_input) = draft_snapshot(self);

        let details_card = details.clone();
        let details_toggle = details;
        let weak_review = self.weak_self.clone();
        let weak_copy = weak_review.clone();
        let weak_comment = weak_review.clone();
        let weak_find = weak_review.clone();
        let outdated_card: Rc<HashSet<String>> = Rc::new(self.comment_outdated.clone());
        // The jumped-to comment's card flashes while this flag stands; a
        // timer clears it and the next render drops the wash.
        let comment_flash = self.comment_flash.clone();
        // The reviewer's avatar — the face the comment cards' stand in
        // until a comment carries a stamp of its own.
        let reviewer_avatar = self.reviewer.avatar();
        // The thread rendering's state: the render callback reads it
        // through this one handle.
        let thread_state = thread_render_state(self, thread_cards);
        let revealed = self.revealed_file.clone();
        let copied = self.copied_file.clone();
        let highlights = span_highlights(self, cx);

        // The find bar rides above the diff while it is open; the diff
        // fills what is left of the pane.
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .when_some(
                find_bar(self, weak_find, cx),
                gpui_kit::ParentElement::child,
            )
            .child(
                div().flex_1().min_h_0().child(
                    Diff::new(&self.diff_state)
                        .w_full()
                        .h_full()
                        .line_number(true)
                        .syntax_highlight(settings.highlight)
                        .soft_wrap(settings.wrap)
                        .change_indicator(DiffChangeIndicator::Signs)
                        .annotations(annotations)
                        .span_highlights(highlights)
                        // The add button beside the hovered or selected lines starts
                        // a comment.
                        .on_add_annotation(add_comment_handler(weak_review.clone()))
                        // Ctrl/Cmd+click on a symbol: the peek sheets —
                        // the answer slides in from the right, and a click
                        // inside travels deeper still.
                        .on_text_click({
                            let weak = weak_review.clone();
                            move |hit, event, _window, cx| {
                                peek::symbol_click(weak.as_ref(), hit, event, cx)
                            }
                        })
                        // Ctrl/Cmd+hover on a symbol: the docs card —
                        // the root raises it beside the mouse with what
                        // the language servers say about the symbol.
                        .on_text_hover(diff_hover_handler(weak_review.clone()))
                        // The copy control rides the slot immediately after the path,
                        // so it sits next to the file name in both the header and the
                        // pinned copy.
                        .render_header_title_suffix(move |file, _, cx| {
                            copy_path_button(file, copied.as_deref(), weak_copy.as_ref(), cx)
                        })
                        // File annotations render their detail card; comment
                        // annotations render their card — or the open composer's
                        // box — beneath the line; thread annotations render their
                        // thread card.
                        .render_annotation(move |annotation, _, cx| {
                            render_annotation_content(
                                annotation,
                                &details_card,
                                &comments,
                                &outdated_card,
                                &thread_state,
                                comment_flash.as_deref(),
                                draft_at.as_ref(),
                                draft_input.as_ref(),
                                weak_comment.as_ref(),
                                reviewer_avatar.as_deref(),
                                cx,
                            )
                        })
                        .render_header_suffix(move |file, _, _| {
                            header_actions(
                                file,
                                &details_toggle,
                                revealed.as_deref(),
                                weak_review.as_ref(),
                            )
                        }),
                ),
            )
            .into_any_element()
    }

    /// The pane's empty state: no chunks at all — the target carries no
    /// diff against its branching point — or every chunk hidden by the
    /// Tests filter. `None` when there is a diff to show.
    fn empty_pane(
        &self,
        chunk_count: usize,
        visible_count: usize,
    ) -> Option<impl gpui_kit::IntoElement> {
        if chunk_count == 0 {
            let description = match &self.target {
                ReviewTarget::Branch { .. } => {
                    "This branch has no diff against its branching point."
                }
                ReviewTarget::WorkingTree => "There are no uncommitted changes to review.",
                ReviewTarget::PullRequest { .. } => {
                    "This pull request has no diff against its branching point."
                }
            };
            return Some(empty_state("No changes to review", description));
        }
        // The Tests filter hides every chunk — nothing of the diff to show.
        (visible_count == 0).then(|| {
            empty_state(
                "No chunks to review",
                "Every chunk is hidden by the current Tests filter.",
            )
        })
    }

    /// The loading state: the spinner, the pane's fun line, and the way
    /// out — CANCEL fires the dispatch's cancel token and pops the page
    /// home; ESC takes the same trip. The status bar carries what
    /// actually runs — the bar is the source of truth; the pane stands
    /// on the mood.
    fn loading_view(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let mood = self.loading_mood.clone();
        // The handler outlives the render — own the handle.
        let weak_cancel = self.weak_self.clone();
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                centered()
                    .child(Spinner::new())
                    .child(div().text_color(cx.theme().muted_foreground).child(mood))
                    .child(
                        Button::new("cancel-split")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .debug_selector(|| "cancel-split".to_owned())
                            .tooltip("Cancel the split and go back (Esc)")
                            .on_click(move |_, _, cx| {
                                entity::with_weak(weak_cancel.as_ref(), cx, Self::cancel_split);
                            }),
                    ),
            )
            .into_any_element()
    }

    /// The pane a failed or blocked dispatch stands in front of: the
    /// failure's retry, or the block's fetch button — the reviewer's
    /// decision, made in-app. `None` while the review stands whole.
    fn dispatch_pane(&self, cx: &Context<Self>) -> Option<gpui_kit::AnyElement> {
        if let Some(error) = self.failed.as_deref() {
            return Some(self.failed_pane(error, cx).into_any_element());
        }
        if let Some((message, base)) = self.blocked.as_ref() {
            return Some(self.blocked_pane(message, base, cx).into_any_element());
        }
        None
    }

    /// The failure pane: the message with a retry button — a failed
    /// dispatch must never read as "no changes to review".
    fn failed_pane(&self, error: &str, cx: &Context<Self>) -> impl IntoElement {
        let weak_retry = self.weak_self.clone();
        centered()
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(cx.theme().warning),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(error.to_owned()),
            )
            .child(
                Button::new("retry-review")
                    .label("Try again")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_retry.as_ref(), cx, Self::retry);
                    }),
            )
    }

    /// The blocked pane: the pull request's base branch has commits
    /// the checkout has not fetched — the message, and the button
    /// that runs `git fetch origin <base>` and re-runs the review on
    /// what it lands. The fetch in flight stands the button down
    /// until its answer does.
    fn blocked_pane(&self, message: &str, base: &str, cx: &Context<Self>) -> impl IntoElement {
        let weak_fetch = self.weak_self.clone();
        let tooltip = format!("Run git fetch origin {base} — the review re-runs on what it lands");
        centered()
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(cx.theme().warning),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message.to_owned()),
            )
            .child(
                Button::new("fetch-base-branch")
                    .debug_selector(|| "fetch-base-branch".to_owned())
                    .label(if self.base_fetching {
                        "Fetching…"
                    } else {
                        "Fetch base branch"
                    })
                    .disabled(self.base_fetching)
                    .tooltip(tooltip)
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_fetch.as_ref(), cx, Self::fetch_base);
                    }),
            )
    }
}

/// The centered column the loading and failure states ride in.
fn centered() -> gpui_kit::Div {
    v_flex().size_full().items_center().justify_center().gap_3()
}

/// A centered empty state: a title over a description.
fn empty_state(title: &'static str, description: &'static str) -> impl IntoElement {
    Empty::new().header(
        EmptyHeader::new()
            .title(EmptyTitle::new().child(title))
            .description(EmptyDescription::new().child(description)),
    )
}

/// The find bar above the diff: the query input, the match count, and
/// the prev/next/close controls. Enter in the input steps the matches
/// forward (Shift+Enter back) — captured on the bar, ahead of the input's
/// own key handling.
fn find_bar(
    screen: &ReviewScreen,
    weak: Option<WeakEntity<ReviewScreen>>,
    cx: &Context<ReviewScreen>,
) -> Option<gpui_kit::AnyElement> {
    let find = screen.find.as_ref()?;
    let muted = cx.theme().muted_foreground;

    let count = if find.matches.is_empty() {
        "No results".to_owned()
    } else {
        format!("{}/{}", find.current + 1, find.matches.len())
    };

    // The click handlers outlive this render: every one keeps its own
    // owned handle.
    let weak_capture = weak.clone();
    let weak_next = weak.clone();
    let weak_close = weak.clone();
    let weak_prev = weak;

    Some(
        h_flex()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .capture_action(move |action: &Enter, _, cx| {
                entity::with_weak(weak_capture.as_ref(), cx, |screen, cx| {
                    if action.shift {
                        screen.find_prev(cx);
                    } else {
                        screen.find_next(cx);
                    }
                });
                cx.stop_propagation();
            })
            .child(
                div()
                    .w(rems(18.))
                    .child(Input::new(&find.input).cleanable(true)),
            )
            .child(div().flex_none().text_sm().text_color(muted).child(count))
            .child(
                Button::new("find-prev")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronUp)
                    .accessibility_label("Previous match")
                    .tooltip("Previous match (Shift+Enter)")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_prev.as_ref(), cx, |screen, cx| {
                            screen.find_prev(cx);
                        });
                    }),
            )
            .child(
                Button::new("find-next")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronDown)
                    .accessibility_label("Next match")
                    .tooltip("Next match (Enter)")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_next.as_ref(), cx, |screen, cx| {
                            screen.find_next(cx);
                        });
                    }),
            )
            .child(
                Button::new("find-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .accessibility_label("Close the find bar")
                    .tooltip("Close the find bar (Esc)")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak_close.as_ref(), cx, |screen, cx| {
                            screen.close_find(cx);
                        });
                    }),
            )
            .into_any_element(),
    )
}

/// The bar's matches as span highlights: every match carries the
/// component's default warning tint, the counted one a stronger tint
/// under an underline.
fn find_highlights(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> Vec<DiffSpanHighlight> {
    let Some(find) = screen.find.as_ref() else {
        return Vec::new();
    };
    let current = cx.theme().warning.opacity(0.9);
    find.matches
        .iter()
        .enumerate()
        .map(|(ix, m)| {
            let highlight = DiffSpanHighlight::new(m.position.clone(), m.span.clone());
            if ix == find.current {
                highlight.with_background(current).with_underline()
            } else {
                highlight
            }
        })
        .collect()
}

/// The diff's span highlights: the search hits' spans, the hover
/// underline the standing gesture draws once the servers say the
/// hovered symbol has a definition — the clickable proof — and the span
/// a same-file go-to-definition jumped to and marked. All stand with or
/// without the find bar open; the jump's mark rides last, over the
/// rest.
fn span_highlights(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> Vec<DiffSpanHighlight> {
    let mut highlights = find_highlights(screen, cx);
    if let Some(underline) = &screen.hover_underline {
        highlights.push(underline.clone());
    }
    if let Some(jump) = &screen.jump_highlight {
        highlights.push(jump.clone());
    }
    highlights
}

/// The status bar's line a dispatch's progress report reads as: the
/// worker's phase's label, or the split stage's. `None` before the
/// first report of the dispatch arrives — the bar stands on the
/// dispatch's first word until then. Crate-visible: the session's
/// progress drain rides it for the bar — the bar is the source of
/// truth of what runs.
pub(super) fn progress_status_line(progress: Option<&ReviewProgress>) -> Option<String> {
    match progress {
        None => None,
        Some(ReviewProgress::ResolvingRefs) => Some("Resolving what to review…".to_owned()),
        Some(ReviewProgress::StoppingServers) => Some("Stopping language servers…".to_owned()),
        Some(ReviewProgress::CheckingBase { branch }) => Some(format!(
            "Checking base branch `{branch}` against {}…",
            rediff_core::git::GITHUB_REMOTE
        )),
        Some(ReviewProgress::FetchingPullHead { number }) => {
            Some(format!("Fetching pull request #{number} from GitHub…"))
        }
        Some(ReviewProgress::EnsuringLanguageServers) => {
            Some("Checking language servers…".to_owned())
        }
        Some(ReviewProgress::ComputingDiff) => Some("Computing the diff…".to_owned()),
        Some(ReviewProgress::CacheHit) => Some("Serving the stored review…".to_owned()),
        Some(ReviewProgress::CacheMiss) => {
            Some("No stored split for this diff — reviewing it fresh…".to_owned())
        }
        Some(ReviewProgress::UpdatingWorktree) => Some("Updating the worktree…".to_owned()),
        Some(ReviewProgress::Split(event)) => split_status_line(Some(event)),
    }
}

/// The status bar's line a split event reads as: the stage's label, a
/// counted tick, or the note verbatim.
fn split_status_line(event: Option<&SplitEvent>) -> Option<String> {
    match event {
        None => None,
        Some(SplitEvent::UpdatingWorktree) => Some("Updating the worktree…".to_owned()),
        Some(SplitEvent::GettingDiff) => Some("Getting the diff…".to_owned()),
        Some(SplitEvent::ParsingDiff) => Some("Parsing the diff…".to_owned()),
        Some(SplitEvent::LSPServerStarted { server, .. }) => Some(format!("{server} started")),
        Some(SplitEvent::LSPWaiting { server }) => Some(format!("Waiting for {server}…")),
        Some(SplitEvent::GettingLSPReferences {
            processed, total, ..
        }) => Some(format!("Analyzing files {processed}/{total}")),
        Some(SplitEvent::PromptingModel) => Some("Asking the model…".to_owned()),
        Some(SplitEvent::SplitRejected { .. }) => Some("Revising the grouping…".to_owned()),
        Some(SplitEvent::Completed) => Some("Done".to_owned()),
    }
}

// ----------------------------------------------------------------------
// File header actions
// ----------------------------------------------------------------------

/// The header's action slot: the detail toggle, plus — while the chunk's
/// diff shows — the control revealing the file unfolded. On a revealed
/// file the slot carries only the way back to the diff.
fn header_actions(
    file: &DiffFile,
    details: &HashMap<String, FileDetails>,
    revealed: Option<&str>,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let path = file.path();
    if revealed == Some(path.as_str()) {
        return back_to_diff(path.as_str(), weak).into_any_element();
    }
    let mut actions = h_flex()
        .gap_1()
        .child(file_details_toggle(file, details, weak));
    if revealable(file) {
        actions = actions.child(view_file_contents(path.as_str(), weak));
    }
    actions.into_any_element()
}

/// The copy control next to a file header's path: the file's path on the
/// clipboard. A click writes it and — while the screen's copy flag stands
/// — a "Copied" bubble in the tooltip's own styling rides beside the
/// button; the flag clears itself after a moment. The resting hint stays
/// the hover tooltip: a press dismisses that until the pointer leaves the
/// button, so the click's feedback cannot be the tooltip itself. The
/// header renders per file — and again in the pinned copy — so the
/// handler owns the text it copies, one click at a time.
fn copy_path_button(
    file: &DiffFile,
    copied: Option<&str>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let path = file.path().to_string();
    // The comparison rides before the handler takes the path.
    let is_copied = copied == Some(path.as_str());
    let weak = weak.cloned();
    let button = Button::new(format!("copy-path-{path}"))
        .ghost()
        .xsmall()
        .icon(IconName::Copy)
        .tooltip("Copy path")
        .accessibility_label(format!("Copy the path {path}"))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.mark_copied(path.clone(), cx);
            });
        });
    if !is_copied {
        return button.into_any_element();
    }
    h_flex()
        .gap_1()
        .child(button)
        .child(copied_bubble(cx))
        .into_any_element()
}

/// The "Copied" confirmation: the tooltip's own styling — popover wash,
/// border, radius — shrunk to the word. It rides beside the copy button
/// while the screen's copy flag stands.
fn copied_bubble(cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    div()
        .flex_shrink_0()
        .bg(cx.theme().popover)
        .text_color(cx.theme().popover_foreground)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius)
        .py_0p5()
        .px_2()
        .text_xs()
        .child("Copied")
        .into_any_element()
}

/// Whether a file can be revealed unfolded: textual (a binary file has
/// no lines to step through) and present in the diff (a deleted file's
/// modified path is `None`).
fn revealable(file: &DiffFile) -> bool {
    !file.is_binary() && file.modified_path().is_some()
}

/// The header's detail toggle: opens or closes the file's detail card
/// below the header. The screen tracks which files are open; the card's
/// content is built from the snapshot at render time.
fn file_details_toggle(
    file: &DiffFile,
    details: &HashMap<String, FileDetails>,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> Button {
    let path = file.path().to_string();
    let open = details.contains_key(path.as_str());
    // The handler outlives the render — it reaches the screen through
    // its own owned weak handle.
    let weak = weak.cloned();
    Button::new(format!("details-{path}"))
        .ghost()
        .xsmall()
        .icon(IconName::Info)
        .tooltip(if open {
            "Hide file details"
        } else {
            "File details"
        })
        .accessibility_label(if open {
            format!("Hide details of {path}")
        } else {
            format!("Show details of {path}")
        })
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.toggle_file_details(&path, cx);
            });
        })
}

/// The header's reveal control: the file unfolded in place of the folded
/// diff — its whole diff against the review's ref, carried by the
/// display patch, shown with folding cleared: the entire file on screen
/// at once. The folded view's disclosures remain the step-by-step way
/// through it.
fn view_file_contents(path: &str, weak: Option<&WeakEntity<ReviewScreen>>) -> Button {
    let weak = weak.cloned();
    let path = path.to_owned();
    Button::new(format!("view-file-{path}"))
        .ghost()
        .xsmall()
        .icon(IconName::FileText)
        .tooltip("View whole file")
        .accessibility_label(format!("View the whole file: {path}"))
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.reveal_file_contents(path.clone(), cx);
            });
        })
}

/// The revealed file's way back to the chunk's diff.
fn back_to_diff(path: &str, weak: Option<&WeakEntity<ReviewScreen>>) -> Button {
    let weak = weak.cloned();
    let path = path.to_owned();
    Button::new(format!("back-to-diff-{path}"))
        .ghost()
        .xsmall()
        .icon(IconName::ArrowLeft)
        .tooltip("Back to diff")
        .accessibility_label(format!("Back to the diff of {path}"))
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, ReviewScreen::hide_file_contents);
        })
}

// ----------------------------------------------------------------------
// The detail cards
// ----------------------------------------------------------------------

/// What a file's detail card reveals beyond the default header: the
/// facts the parsed patch carries that the header does not show — the
/// untruncated path, the detected language, the binary flag and Git's
/// extended headers (file modes, similarity, rename sources).
/// Snapshotted at render time from the parsed files: the Diff's
/// header/annotation callbacks receive `App` — never this screen's
/// context — and must not read the diff state during render.
struct FileDetails {
    path: String,
    language: String,
    binary: bool,
    extended_headers: Vec<String>,
}

impl FileDetails {
    fn from_diff_file(file: &DiffFile) -> Self {
        Self {
            // The same rename notation the default header uses, but
            // untruncated — the full path is the point of the card.
            path: match (file.original_path(), file.modified_path()) {
                (Some(old), Some(new)) if old != new => format!("{old} → {new}"),
                _ => file.path().to_string(),
            },
            language: file.language().to_string(),
            binary: file.is_binary(),
            extended_headers: file
                .extended_headers()
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

/// The detail cards: one per expanded file, rendered below the file's
/// header. The Diff callbacks see `App` — never this screen's context —
/// and must not read the diff state during render, so every card's
/// facts are snapshotted here and the closures capture the snapshot;
/// the toggle state itself lives on the screen.
fn detail_cards(
    screen: &ReviewScreen,
    cx: &Context<ReviewScreen>,
) -> (Rc<HashMap<String, FileDetails>>, Vec<DiffAnnotation>) {
    let details = Rc::new(
        screen
            .expanded_files
            .iter()
            .filter_map(|path| {
                screen
                    .diff_state
                    .read(cx)
                    .files()
                    .iter()
                    .find(|file| file.path().as_str() == path.as_str())
                    .map(|file| (path.clone(), FileDetails::from_diff_file(file)))
            })
            .collect::<HashMap<_, _>>(),
    );
    let annotations = details
        .keys()
        .map(|path| DiffAnnotation::file(path.clone(), path.clone()))
        .collect();
    (details, annotations)
}

/// The detail card below a file's header: the facts the parsed patch
/// carries that the default header does not show. Supplied to the Diff
/// as a file annotation — the snapshot lookup is by the annotation's
/// path, which is the file's own path.
fn render_file_details(
    annotation: &DiffAnnotation,
    details: &HashMap<String, FileDetails>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let Some(details) = details.get(annotation.path().as_str()) else {
        // The file left the diff between the toggle and this render.
        return div().into_any_element();
    };
    let muted = cx.theme().muted_foreground;
    let row = |label: &'static str, value: String| {
        h_flex()
            .gap_2()
            .text_xs()
            .child(div().w_24().flex_none().text_color(muted).child(label))
            .child(div().child(value))
    };
    v_flex()
        .gap_1()
        .child(row("Path", details.path.clone()))
        .child(row("Language", details.language.clone()))
        .when(details.binary, |this| {
            this.child(row("Binary", "yes".to_owned()))
        })
        // Git's own lines — modes, similarity, rename sources — read
        // better verbatim than re-labelled.
        .children(
            details
                .extended_headers
                .iter()
                .map(|header| div().text_xs().text_color(muted).child(header.clone())),
        )
        .into_any_element()
}

// ----------------------------------------------------------------------
// The comments
// ----------------------------------------------------------------------

/// A comment range's position: path, side and the covered lines.
type DraftAt = (String, DiffSide, usize, usize);

/// The open composer's position and box: the render callback draws the
/// box at its position and nowhere else.
fn draft_snapshot(screen: &ReviewScreen) -> (Option<DraftAt>, Option<Entity<TextareaState>>) {
    (
        screen
            .draft
            .as_ref()
            .map(|draft| (draft.path.clone(), draft.side, draft.start, draft.end)),
        screen.draft.as_ref().map(|draft| draft.input.clone()),
    )
}

/// One comment's line annotation: the id names the whole range, and the
/// position anchors at the range's last line — the card and the composer
/// ride beneath it.
fn comment_annotation(path: &str, side: DiffSide, start: usize, end: usize) -> DiffAnnotation {
    DiffAnnotation::line(
        comment_id(path, side, start, end),
        DiffLinePosition::new(path, side, end),
    )
}

/// The session's comments as the Diff consumes them: the store snapshot
/// the cards read their text and controls from, and one line annotation
/// per comment — every comment is supplied, and the ones whose lines the
/// installed view carries render beneath their line, so the chunks that
/// show the file share them.
fn comment_snapshot(screen: &ReviewScreen) -> (Rc<Vec<DiffComment>>, Vec<DiffAnnotation>) {
    // The draft's range owns its annotation while it stands — the
    // composer replaces the card there.
    let draft = screen.draft.as_ref();
    let under_draft = |comment: &DiffComment| {
        draft.is_some_and(|draft| comment.covers(&draft.path, draft.side, draft.start, draft.end))
    };
    let comments: Rc<Vec<DiffComment>> = Rc::new(
        screen
            .comments
            .iter()
            .filter(|comment| !under_draft(comment))
            .cloned()
            .collect(),
    );
    let mut annotations = comments
        .iter()
        .map(|comment| comment_annotation(&comment.path, comment.side, comment.start, comment.end))
        .collect::<Vec<_>>();
    if let Some(draft) = draft {
        annotations.push(comment_annotation(
            &draft.path,
            draft.side,
            draft.start,
            draft.end,
        ));
    }
    (comments, annotations)
}

/// The comment's coordinates from a selection range: a range on one side
/// stands as it is; a range spanning both sides — a drag that crossed the
/// change — comments the line the gesture ended on. The end rides on
/// `end_side` while the anchor side's start means nothing on that side,
/// so a spanning range covers that one line: the cursor's.
fn comment_range(range: &DiffLineRange) -> (DiffSide, usize, usize) {
    let side = range.end_side();
    if range.side() == side {
        (side, range.start(), range.end())
    } else {
        (side, range.end(), range.end())
    }
}

/// The add button's handler: open the inline composer at the range the
/// reviewer pointed at — the selection when the line is part of it, the
/// line alone otherwise. The box rides beneath that line.
fn add_comment_handler(
    weak: Option<WeakEntity<ReviewScreen>>,
) -> impl Fn(&DiffLineRange, &mut Window, &mut gpui_kit::App) + 'static {
    move |range: &DiffLineRange, window, cx| {
        let (side, start, end) = comment_range(range);
        entity::with_weak(weak.as_ref(), cx, |screen, cx| {
            screen.start_comment(range.path().to_string(), side, start, end, window, cx);
        });
    }
}

/// The diff's Ctrl/Cmd+hover handler: the docs card and the underline —
/// the gesture's home is the review diff itself. See [`hover`].
fn diff_hover_handler(
    weak: Option<WeakEntity<ReviewScreen>>,
) -> impl Fn(Option<&DiffTextPosition>, gpui_kit::Modifiers, &mut Window, &mut gpui_kit::App) + 'static
{
    move |hit, modifiers, window, cx| {
        hover::symbol_hover(
            weak.as_ref(),
            hit,
            modifiers,
            window,
            cx,
            hover::HoverGesture::Diff,
        );
    }
}

/// The render callback's dispatch: file annotations carry the detail
/// card — or a file-level thread's card — and line annotations carry the
/// open composer's box at the draft's own annotation, the saved comment's
/// card at the comment its id names, or the review thread's card at the
/// thread its id names. The ids carry the whole position, so two cards
/// ending on one line never cross wires.
#[allow(clippy::too_many_arguments)]
fn render_annotation_content(
    annotation: &DiffAnnotation,
    details: &HashMap<String, FileDetails>,
    comments: &Rc<Vec<DiffComment>>,
    outdated: &Rc<HashSet<String>>,
    threads: &ThreadRenderState,
    flash: Option<&str>,
    draft_at: Option<&DraftAt>,
    draft_input: Option<&Entity<TextareaState>>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    reviewer_avatar: Option<&str>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let id = annotation.id().to_string();
    annotation.position().map_or_else(
        || {
            // A file annotation: a file-level thread's card, or the
            // file's detail card.
            if is_file_thread_annotation(&id) {
                threads.cards.get(&id).map_or_else(
                    || div().into_any_element(),
                    |card| render_thread_card(card, threads, weak, reviewer_avatar, cx),
                )
            } else {
                render_file_details(annotation, details, cx)
            }
        },
        |_| {
            // A thread's card: inline at its anchor or pinned inside its
            // file's block.
            if is_line_thread_annotation(&id) {
                return threads.cards.get(&id).map_or_else(
                    || div().into_any_element(),
                    |card| render_thread_card(card, threads, weak, reviewer_avatar, cx),
                );
            }
            let draft_here = draft_at.is_some_and(|(path, side, start, end)| {
                id == comment_id(path, *side, *start, *end)
            });
            draft_input.as_ref().filter(|_| draft_here).map_or_else(
                || render_comment_card(&id, comments, outdated, flash, weak, reviewer_avatar, cx),
                |input| render_comment_composer(input, weak),
            )
        },
    )
}

/// The inline composer beneath the line being commented: the rich box
/// plus its controls — a comment is written where it sits, never in a
/// popup. Save writes the store, Cancel discards the draft.
fn render_comment_composer(
    input: &Entity<TextareaState>,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> gpui_kit::AnyElement {
    let weak_save = weak.cloned();
    let weak_cancel = weak.cloned();
    let weak_action = weak.cloned();
    let cancel = Button::new("comment-cancel")
        .ghost()
        .small()
        .label("Cancel")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_cancel.as_ref(), cx, ReviewScreen::cancel_draft);
        });
    let save = Button::new("comment-save")
        .small()
        .label("Save")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_save.as_ref(), cx, ReviewScreen::save_draft);
        });
    v_flex()
        .debug_selector(|| "comment-composer".to_owned())
        .gap_1()
        .py_1()
        // The box's context carries the Ctrl+Enter save binding, and the
        // binding's handler lives here — local to the comment, not at the
        // app's root.
        .key_context("CommentComposer")
        .on_action(move |_: &SaveComment, _window, cx| {
            entity::with_weak(weak_action.as_ref(), cx, ReviewScreen::save_draft);
        })
        // A press inside the box must not start a line selection — the
        // controls own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(Textarea::new(input).w_full().h(rems(4.)))
        .child(h_flex().gap_1().justify_end().child(cancel).child(save))
        .into_any_element()
}

/// The comment card beneath an annotated line: the comment's text with
/// the edit and delete controls — controls inside annotation content own
/// their actions. A comment whose lines no longer read as it spoke to
/// them carries the outlined warning tag between its text and controls.
fn render_comment_card(
    annotation_id: &str,
    comments: &Rc<Vec<DiffComment>>,
    outdated: &Rc<HashSet<String>>,
    flash: Option<&str>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    reviewer_avatar: Option<&str>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    // The annotation's id names the comment's whole range — the card
    // reads the comment standing behind that id, never a neighbour
    // ending on the same line.
    let Some(comment) = comments.iter().find(|comment| {
        annotation_id == comment_id(&comment.path, comment.side, comment.start, comment.end)
    }) else {
        // The comment left the store between the render and this card.
        return div().into_any_element();
    };
    let path = comment.path.clone();
    let (side, start, end) = (comment.side, comment.start, comment.end);
    let text = comment.text.clone();
    let author = comment.author.clone();
    let avatar_url = comment.avatar_url.clone();
    let is_outdated = outdated.contains(annotation_id);
    // A jump just landed here: the card's border lights up so the eye
    // catches it. The warning tint — the app's own "look here" colour,
    // worn by the search hits and the definition jumps — reads against
    // every surface the card sits on, in both themes.
    let flashing = flash.is_some_and(|id| id == annotation_id);
    let flash_border = cx.theme().warning;
    let weak_edit = weak.cloned();
    let path_edit = path.clone();
    // Labeled, not iconed: the embedded icon bundle carries neither a
    // pen nor a trash can, and an unembedded icon renders as an empty,
    // invisible button.
    let edit = Button::new(format!("comment-edit-{path}-{start}-{end}"))
        .ghost()
        .xsmall()
        .label("Edit")
        .tooltip("Edit the comment")
        .on_click(move |_, window, cx| {
            entity::with_weak(weak_edit.as_ref(), cx, |screen, cx| {
                screen.start_comment(path_edit.clone(), side, start, end, window, cx);
            });
        });
    let weak_delete = weak.cloned();
    let path_delete = path.clone();
    let delete = Button::new(format!("comment-delete-{path}-{start}-{end}"))
        .ghost()
        .xsmall()
        .label("Delete")
        .tooltip("Delete the comment")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak_delete.as_ref(), cx, |screen, cx| {
                screen.save_comment(path_delete.clone(), side, start, end, "", cx);
            });
        });
    v_flex()
        .debug_selector(|| "comment-card".to_owned())
        .gap_1()
        // The jump's flash: the border lights up for a moment. It stands
        // reserved — transparent at rest — so lighting it changes the
        // card's colour and nothing else: no shift, the diff's lines
        // stay put.
        .border_2()
        .border_color(if flashing {
            flash_border
        } else {
            gpui_kit::transparent_black()
        })
        .rounded(cx.theme().radius)
        // A press here must not start a line selection — the controls
        // own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        // The author's line: the face and the name, receding as muted
        // grey — the card's face the comment's own stamp, the
        // reviewer's avatar standing in until one is stamped. The
        // outdated mark stands alone on the line: every comment the
        // store carries is a draft until its publish lands.
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .min_w_0()
                // The card's face: the comment's own stamp, the
                // reviewer's avatar standing in until one is stamped.
                .child(comment_avatar(
                    avatar_url.as_deref().or(reviewer_avatar),
                    &author,
                    cx,
                ))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(author),
                )
                .when(is_outdated, |this| this.child(outdated_tag())),
        )
        .child(
            h_flex()
                .items_start()
                .gap_2()
                .child(div().flex_1().min_w_0().text_sm().child(text))
                .child(edit)
                .child(delete),
        )
        .into_any_element()
}

/// The sidebar's copy-all control: this review's comments to the
/// clipboard, each with its position — path, line and side over the
/// comment's lines. Only the comments that are not outdated ride: a
/// comment whose lines moved is stale advice, and another review's
/// comments are not in this store to begin with — the copy is scoped to
/// this exact review, never global.
fn copy_comments_button(weak: Option<WeakEntity<ReviewScreen>>) -> Button {
    Button::new("copy-comments")
        .debug_selector(|| "copy-comments".to_owned())
        .ghost()
        .small()
        .flex_1()
        .icon(IconName::Copy)
        .label("Copy comments")
        .tooltip("Copy this review's comments with their positions — outdated ones are left out")
        .accessibility_label("Copy this review's comments")
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                if screen.comments.is_empty() {
                    // A hint, not a failure: the plain toast that fades.
                    crate::app::toast(
                        screen.weak.as_ref(),
                        crate::app::Toast::Info,
                        "No comments yet",
                        cx,
                    );
                    return;
                }
                let copyable = screen.copyable_comments();
                if copyable.is_empty() {
                    // Every comment is outdated: there is nothing worth
                    // copying — say so rather than write an empty clip.
                    crate::app::toast(
                        screen.weak.as_ref(),
                        crate::app::Toast::Info,
                        "Every comment is outdated — nothing to copy",
                        cx,
                    );
                    return;
                }
                let count = copyable.len();
                cx.write_to_clipboard(ClipboardItem::new_string(
                    screen.current_comments_clipboard(),
                ));
                let message = if count == 1 {
                    "1 comment copied".to_owned()
                } else {
                    format!("{count} comments copied")
                };
                // A confirmation, not a failure: the plain toast that fades.
                crate::app::toast(
                    screen.weak.as_ref(),
                    crate::app::Toast::Success,
                    message,
                    cx,
                );
            });
        })
}

// ----------------------------------------------------------------------
// The review threads: placement, cards, and the reply composer
// ----------------------------------------------------------------------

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

/// One review thread as the Diff's render callback draws it: the
/// comments root-first, the resolved stand, and the placement facts a
/// displaced pin's label reads.
pub(super) struct ThreadCard {
    /// The thread's GraphQL node ID — the resolve button keys on it.
    pub node_id: String,
    /// Whether GitHub marks the thread resolved.
    pub resolved: bool,
    /// The thread's comments in GitHub's order — the root first, its
    /// replies beneath.
    pub comments: Vec<ThreadComment>,
    /// The pin's label — the remembered `path:line`, or the path alone
    /// for a file-level thread — when the thread rides displaced. `None`
    /// for a thread standing inline at its own anchor.
    pub pin_label: Option<String>,
    /// The reason tag when the thread rides displaced. `None` for a
    /// thread standing inline at its own anchor.
    pub reason: Option<ThreadPinReason>,
}

/// The thread rendering's state: the card snapshots keyed by annotation
/// id, the expanded stands, the optimistic replies, and the open reply
/// composer — the render callback reads them through this one handle,
/// never through the screen's context (the Diff callbacks see `App`).
pub(super) struct ThreadRenderState {
    /// One card per supplied thread annotation, keyed by its id.
    pub cards: Rc<HashMap<String, ThreadCard>>,
    /// The resolved threads the reviewer expanded.
    pub expanded: Rc<HashSet<String>>,
    /// The threads the reviewer folded away to their line.
    pub folded: Rc<HashSet<String>>,
    /// The reviewer's stands over the bodies' `<details>` blocks, keyed
    /// by the owner comment's id and the block's path within it.
    pub details_open: Rc<HashMap<String, bool>>,
    /// The replies the reviewer posted that GitHub has not carried back
    /// yet — the optimistic cards stand beneath the comments they
    /// answer.
    pub optimistic: Rc<Vec<OptimisticReply>>,
    /// The comment the open reply composer answers, and its box.
    pub reply_parent: Option<u64>,
    pub reply_input: Option<Entity<TextareaState>>,
    /// The reviewer's login — the comments their own name stands on
    /// carry the edit and the withdrawal.
    pub my_login: Option<String>,
    /// The comment the open edit composer stands beneath, and its box.
    pub edit_parent: Option<u64>,
    pub edit_input: Option<Entity<TextareaState>>,
}

/// The thread rendering's state over the screen: the card snapshots,
/// the expanded and folded stands, the details stands, the optimistic
/// replies, both composers' stands, and the reviewer's login — the
/// render callback reads them all through this one handle.
fn thread_render_state(
    screen: &ReviewScreen,
    cards: Rc<HashMap<String, ThreadCard>>,
) -> ThreadRenderState {
    ThreadRenderState {
        cards,
        expanded: Rc::new(screen.expanded_threads.clone()),
        folded: Rc::new(screen.folded_threads.clone()),
        details_open: Rc::new(screen.details_open.clone()),
        optimistic: Rc::new(screen.optimistic_replies.clone()),
        reply_parent: screen
            .reply_draft
            .as_ref()
            .map(|draft| draft.parent_database_id),
        reply_input: screen.reply_draft.as_ref().map(|draft| draft.input.clone()),
        my_login: screen.reviewer.login.clone(),
        edit_parent: screen
            .edit_draft
            .as_ref()
            .map(|draft| draft.parent_database_id),
        edit_input: screen.edit_draft.as_ref().map(|draft| draft.input.clone()),
    }
}

/// The annotation ID a thread's card rides: `thread-{node_id}` for a
/// line-anchored thread — inline or pinned — and `thread-file-{node_id}`
/// for a file-level one. The prefixes never cross the comment cards'
/// (`comment-…`) or each other's.
fn thread_line_annotation_id(node_id: &str) -> String {
    format!("thread-{node_id}")
}

fn thread_file_annotation_id(node_id: &str) -> String {
    format!("thread-file-{node_id}")
}

fn is_file_thread_annotation(id: &str) -> bool {
    id.starts_with("thread-file-")
}

fn is_line_thread_annotation(id: &str) -> bool {
    id.starts_with("thread-") && !is_file_thread_annotation(id)
}

/// The review threads as the Diff consumes them: one card snapshot per
/// supplied thread annotation, keyed by its id, and the annotations
/// themselves.
///
/// The placement rides the installed view and the split's raw diffs,
/// recomputed on every render — a re-split that brings a line into view
/// re-attaches its thread inline automatically. A thread whose anchor
/// renders stands beneath its line; a file-level thread pins at the
/// file block's top; a displaced one pins inside its file's block at the
/// nearest rendered line, carrying its remembered anchor and its
/// reason's tag. A thread whose file stands in no chunk of the installed
/// view renders nowhere — it remains visible on GitHub (the accepted
/// limitation for a branch that moved under the review).
fn thread_snapshot(
    screen: &ReviewScreen,
    cx: &Context<ReviewScreen>,
) -> (Rc<HashMap<String, ThreadCard>>, Vec<DiffAnnotation>) {
    let mut cards = HashMap::new();
    let mut annotations = Vec::new();
    let Some(threads) = screen.review_threads.as_ref() else {
        return (Rc::new(cards), annotations);
    };
    let diff_state = screen.diff_state.read(cx);
    let files = diff_state.files();
    let chunks: &[SplitChunk] = screen.chunks.as_deref().unwrap_or_default();
    for thread in threads {
        // The thread stands at its root comment's anchor — the file,
        // side, and line the thread rides. An empty thread carries no
        // anchor and renders nowhere.
        let Some(root) = thread.comments.first() else {
            continue;
        };
        let path = root.path.clone();
        let side = match root.side {
            rediff_core::github::ReviewCommentSide::Original => DiffSide::Original,
            rediff_core::github::ReviewCommentSide::Modified => DiffSide::Modified,
        };
        let Some(line) = root.line else {
            // File-level: the pin stands at the file block's top, the
            // path alone standing in for the line it has none of.
            let id = thread_file_annotation_id(&thread.node_id);
            annotations.push(DiffAnnotation::file(id.clone(), path.clone()));
            cards.insert(
                id,
                ThreadCard {
                    node_id: thread.node_id.clone(),
                    resolved: thread.resolved,
                    comments: thread.comments.clone(),
                    pin_label: Some(path),
                    reason: Some(ThreadPinReason::FileLevel),
                },
            );
            continue;
        };
        let line = line as usize;
        let position = DiffLinePosition::new(path.as_str(), side, line);
        if diff_state.has_line(&position) {
            // Inline: the anchor line renders — the card rides beneath it.
            let id = thread_line_annotation_id(&thread.node_id);
            annotations.push(DiffAnnotation::line(id.clone(), position));
            cards.insert(
                id,
                ThreadCard {
                    node_id: thread.node_id.clone(),
                    resolved: thread.resolved,
                    comments: thread.comments.clone(),
                    pin_label: None,
                    reason: None,
                },
            );
            continue;
        }
        // Displaced: pin inside the file's block at the nearest rendered
        // line. A file the installed view does not carry stands nowhere.
        let Some(nearest) = nearest_rendered_line(files, &path, side, line) else {
            continue;
        };
        let reason = if thread_anchor_resolves(chunks, &path, side, line) {
            ThreadPinReason::Gap
        } else {
            ThreadPinReason::Outdated
        };
        let id = thread_line_annotation_id(&thread.node_id);
        annotations.push(DiffAnnotation::line(id.clone(), nearest));
        cards.insert(
            id,
            ThreadCard {
                node_id: thread.node_id.clone(),
                resolved: thread.resolved,
                comments: thread.comments.clone(),
                pin_label: Some(format!("{path}:{line}")),
                reason: Some(reason),
            },
        );
    }
    (Rc::new(cards), annotations)
}

/// Whether the split's raw diffs carry the anchor line — the judgement
/// [`refresh_comment_outdated`](super::ReviewScreen::refresh_comment_outdated)
/// rides for the local comments, extended to the fetched ones. A line no
/// chunk carries moved with a re-split; a line a chunk carries but the
/// installed view does not render stands between its change clusters (or
/// the Tests filter sliced its hunk out).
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

/// The nearest rendered line to the anchor: the installed file's own
/// source lines — the anchor's side first, then either — the distance
/// the eye reads as "near" when the pin stands in for the line it
/// replaced. `None` when the file stands in no rendered line at all.
///
/// The nearest line rides the patch's own lines: a line the view folds
/// away (context beyond the view's folded window) carries no annotation
/// row, and the pin stands nowhere — the same standing a local comment
/// on a folded line takes. The split's chunks carry git's own three
/// context lines (`SPLIT_CONTEXT`), the view's folded window the same
/// three, so a production hunk renders whole and its edges stand
/// rendered: the fold only ever swallows a pin on a diff carrying more
/// context than the split produces.
fn nearest_rendered_line(
    files: &[DiffFile],
    path: &str,
    side: DiffSide,
    line: usize,
) -> Option<DiffLinePosition> {
    let file = files.iter().find(|file| file.path().as_str() == path)?;
    // The rank: the anchor's side stands first, then the nearer line,
    // then the lower number — a deterministic stand.
    let rank = |position: &DiffLinePosition| {
        (
            usize::from(position.side() != side),
            position.line().abs_diff(line),
            position.line(),
        )
    };
    file.source_lines()
        .map(|(position, _)| position)
        .min_by_key(|position| rank(position))
}

/// The thread card beneath its annotated line: the root comment's card
/// with its replies nested beneath, the resolve button, and the reply
/// controls. A resolved thread stands collapsed by nature — a strip
/// naming the comments it carries, expandable on click; an expanded one
/// (or an unresolved one) stands whole. A displaced pin carries its
/// remembered anchor and its reason's tag above the comments.
fn render_thread_card(
    card: &ThreadCard,
    state: &ThreadRenderState,
    weak: Option<&WeakEntity<ReviewScreen>>,
    reviewer_avatar: Option<&str>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    // The fold: standing closed, the box keeps its header line alone —
    // the arrow and the click that open it.
    let folded = state.folded.contains(&card.node_id);
    // Resolved and not expanded: the strip stands in the card's place —
    // the thread's comments ride beneath the click that opens it.
    if card.resolved && !state.expanded.contains(&card.node_id) {
        return render_resolved_strip(card, weak, cx);
    }
    let weak_resolve = weak.cloned();
    let resolve_node_id = card.node_id.clone();
    let resolved = card.resolved;
    let resolve_label_id = card.node_id.clone();
    let resolve = Button::new(format!("thread-resolve-{}", card.node_id))
        .debug_selector(move || format!("thread-resolve-{resolve_label_id}"))
        .ghost()
        .xsmall()
        .label(if resolved { "Unresolve" } else { "Resolve" })
        .tooltip(if resolved {
            "Unresolve this thread on GitHub"
        } else {
            "Resolve this thread on GitHub"
        })
        .on_click(move |_, _, cx| {
            // The outer closure is `Fn`: the inner one gets its own
            // copy of the node ID per click.
            let node_id = resolve_node_id.clone();
            entity::with_weak(weak_resolve.as_ref(), cx, move |screen, cx| {
                screen.set_thread_resolved(node_id, !resolved, cx);
            });
        });
    let collapse = card.resolved.then(|| {
        let weak_collapse = weak.cloned();
        let collapse_node_id = card.node_id.clone();
        let collapse_label_id = card.node_id.clone();
        Button::new(format!("thread-collapse-{}", card.node_id))
            .debug_selector(move || format!("thread-collapse-{collapse_label_id}"))
            .ghost()
            .xsmall()
            .label("Collapse")
            .tooltip("Collapse the thread back to its strip")
            .on_click(move |_, _, cx| {
                let node_id = collapse_node_id.clone();
                entity::with_weak(weak_collapse.as_ref(), cx, move |screen, cx| {
                    screen.toggle_thread_expanded(node_id, cx);
                });
            })
    });
    // The header: the box's line over the comments — the fold closing
    // the box down to it.
    let header = render_fold_header(card, folded, weak, cx);
    // A displaced pin's header: the remembered anchor (or the path
    // alone for a file-level thread) and the reason's tag — the line
    // the thread rode no longer renders.
    let pin_label = card
        .reason
        .zip(card.pin_label.as_ref())
        .map(|(reason, label)| (label.clone(), reason.label()));
    let card_label_id = card.node_id.clone();
    let pin_label_id = card.node_id.clone();
    let box_label_id = card.node_id.clone();
    v_flex()
        .debug_selector(move || format!("thread-card-{card_label_id}"))
        .gap_1()
        // A press here must not start a line selection — the controls
        // own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .when_some(pin_label, |this, (label_text, tag)| {
            this.child(
                h_flex()
                    .id(format!("thread-pin-{pin_label_id}"))
                    .debug_selector(move || format!("thread-pin-{pin_label_id}"))
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(muted)
                    .child(label_text)
                    .child(Tag::warning().outline().small().child(tag)),
            )
        })
        // The thread's box: the header line over the comments it
        // carries — the fold closing the box down to its header.
        .child(
            v_flex()
                .debug_selector(move || format!("thread-box-{box_label_id}"))
                .gap_1()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .p_2()
                .child(header)
                .when(!folded, |this| {
                    // The comments: the root first, its replies beneath.
                    this.children(card.comments.iter().map(|comment| {
                        render_thread_comment(comment, state, weak, reviewer_avatar, cx)
                    }))
                    // The thread's own controls: the resolve stand, and
                    // — for a resolved thread standing whole — the
                    // collapse back to its strip.
                    .child(
                        h_flex()
                            .gap_1()
                            .justify_end()
                            .child(resolve)
                            .when_some(collapse, gpui_kit::ParentElement::child),
                    )
                }),
        )
        .into_any_element()
}

/// The box's header line: the arrow — `>` folded, `v` standing — over
/// the count of the comments the box carries. The whole header is the
/// click that flips the fold; folded, it is the line the box keeps.
fn render_fold_header(
    card: &ThreadCard,
    folded: bool,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let weak_header = weak.cloned();
    let header_node_id = card.node_id.clone();
    let header_label_id = card.node_id.clone();
    let count = card.comments.len();
    let count_label = if count == 1 { "comment" } else { "comments" };
    h_flex()
        .id(format!("thread-fold-header-{}", card.node_id))
        .debug_selector(move || format!("thread-fold-header-{header_label_id}"))
        .cursor_pointer()
        .gap_2()
        .items_center()
        .on_click(move |_, _, cx| {
            let node_id = header_node_id.clone();
            entity::with_weak(weak_header.as_ref(), cx, move |screen, cx| {
                screen.toggle_thread_folded(node_id, cx);
            });
        })
        .child(
            Icon::new(if folded {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size_3()
            .text_color(muted),
        )
        .child(format!("{count} {count_label}"))
        .into_any_element()
}

/// A resolved thread's strip: the check, the word, and the count of the
/// comments it carries — the whole click travels to the expand that
/// opens the thread.
fn render_resolved_strip(
    card: &ThreadCard,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let weak_strip = weak.cloned();
    let strip_node_id = card.node_id.clone();
    let strip_label_id = card.node_id.clone();
    let count = card.comments.len();
    let label = if count == 1 {
        "comment".to_owned()
    } else {
        "comments".to_owned()
    };
    h_flex()
        .id(format!("thread-strip-{}", card.node_id))
        .debug_selector(move || format!("thread-strip-{strip_label_id}"))
        .cursor_pointer()
        .gap_2()
        .items_center()
        .px_3()
        .py_2()
        .rounded(cx.theme().radius)
        .text_sm()
        .text_color(muted)
        .on_click(move |_, _, cx| {
            let node_id = strip_node_id.clone();
            entity::with_weak(weak_strip.as_ref(), cx, move |screen, cx| {
                screen.toggle_thread_expanded(node_id, cx);
            });
        })
        .child(
            Icon::new(IconName::Check)
                .size_3()
                .text_color(cx.theme().success),
        )
        .child(format!("resolved — {count} {label}"))
        .into_any_element()
}

/// One of a thread's comments: the author's face and name over the
/// posting time, the body as Markdown (the discussion's own treatment),
/// the reply control — and, beneath, the open reply composer or the
/// optimistic replies standing in for the ones GitHub has not carried
/// back yet.
fn render_thread_comment(
    comment: &ThreadComment,
    state: &ThreadRenderState,
    weak: Option<&WeakEntity<ReviewScreen>>,
    reviewer_avatar: Option<&str>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let relative = discussion::relative_time(&comment.created_at);
    let absolute = discussion::format_timestamp(&comment.created_at);
    // GitHub's shape: the emoji shortcodes stand up as the emoji
    // themselves before the Markdown reads them.
    let body = discussion::replace_emoji_shortcodes(&comment.body);
    let database_id = comment.database_id;
    // A reply stands indented beneath the comment it answers — the
    // root's replies nest one level in, the card's own reading order.
    let is_reply = comment.reply_to.is_some();
    // The controls — Reply on every comment GitHub carries, Edit and
    // Delete on the reviewer's own — the shared row both surfaces ride.
    let action_row = comment_action_row(
        &comment.author,
        state.my_login.as_deref(),
        Some(database_id),
        &comment.body,
        CommentSurface::Thread,
        weak,
    );
    v_flex()
        .debug_selector(move || format!("thread-comment-{database_id}"))
        .gap_1()
        .when(is_reply, gpui_kit::Styled::pl_6)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .min_w_0()
                .child(comment_avatar(
                    comment.avatar_url.as_deref().or(reviewer_avatar),
                    &comment.author,
                    cx,
                ))
                .child(author_name(
                    "thread-comment",
                    database_id,
                    &comment.author,
                    cx,
                ))
                .child(
                    div()
                        .id(format!("thread-comment-time-{database_id}"))
                        .tooltip(move |_, cx| {
                            cx.new(|_| gpui_kit::component::tooltip::Tooltip::new(absolute.clone()))
                                .into()
                        })
                        .text_xs()
                        .text_color(muted)
                        .child(relative),
                ),
        )
        .child(render_body_segments(
            &body,
            &format!("thread-comment-{database_id}"),
            "",
            &state.details_open,
            weak,
            cx,
        ))
        // The controls: the shared row both surfaces ride — Reply on
        // every comment GitHub carries, Edit and Delete on the
        // reviewer's own.
        .when_some(action_row, gpui_kit::ParentElement::child)
        // The open composers, when they answer this comment.
        .when(state.reply_parent == Some(database_id), |this| {
            this.child(reply_composer(
                state.reply_input.as_ref(),
                CommentSurface::Thread,
                weak,
            ))
        })
        .when(state.edit_parent == Some(database_id), |this| {
            this.child(edit_composer(
                state.edit_input.as_ref(),
                CommentSurface::Thread,
                weak,
            ))
        })
        // The optimistic replies beneath: the reviewer's own, standing
        // in for the ones GitHub has not carried back yet.
        .children(
            state
                .optimistic
                .iter()
                .filter(|reply| reply.parent_database_id == database_id)
                .map(|reply| render_optimistic_reply(reply, reviewer_avatar, weak, cx)),
        )
        .into_any_element()
}

/// An optimistic reply's card: the reviewer's own reply standing in for
/// the one GitHub has not carried back yet — muted while the post is
/// still in flight, at full strength once it has landed. The posted
/// card carries the withdrawal: the reply keys on the comment's real
/// ID, which the post's answer stands. An in-flight post carries no
/// API to withdraw through — the card simply stands until the answer
/// lands.
fn render_optimistic_reply(
    reply: &OptimisticReply,
    reviewer_avatar: Option<&str>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let pending = !reply.posted;
    let delete_button = (reply.posted && reply.comment_id.is_some()).then(|| {
        let weak_delete = weak.cloned();
        let comment_id = reply
            .comment_id
            .expect("the posted reply carries its comment's ID");
        Button::new(format!("optimistic-delete-{comment_id}"))
            .debug_selector(move || format!("optimistic-delete-{comment_id}"))
            .ghost()
            .xsmall()
            .label("Delete")
            .tooltip("Delete this reply on GitHub")
            .on_click(move |_, _, cx| {
                entity::with_weak(weak_delete.as_ref(), cx, move |screen, cx| {
                    screen.delete_thread_comment(comment_id, cx);
                });
            })
    });
    v_flex()
        .debug_selector(|| "optimistic-reply".to_owned())
        .gap_1()
        // Indented to stand with the replies' own indentation — a
        // reply's reply rides beneath its parent's line.
        .pl_6()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(comment_avatar(reviewer_avatar, "you", cx))
                .child(div().text_sm().text_color(muted).child("you"))
                .when(pending, |this| {
                    this.child(div().text_xs().text_color(muted).child("posting…"))
                }),
        )
        .child(
            div()
                .text_sm()
                .when(pending, |this| this.text_color(muted))
                .child(reply.body.clone()),
        )
        .when_some(delete_button, |this, delete| {
            this.child(h_flex().gap_1().justify_end().child(delete))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk_display;
    use gpui_kit::component::text::{
        MarkdownNode, MarkdownParseContext, MarkdownPlugin, TableData, markdown_ast,
    };

    /// The header's title: what the review weighs — the pull request
    /// by its number and name, the branch by its name, the staged
    /// changes as such. The header stands as the page's one title.
    #[test]
    fn the_header_names_what_the_review_weighs() {
        assert_eq!(
            reviewing_title(&ReviewTarget::PullRequest {
                number: 12,
                title: "Add a thing".to_owned(),
                base: "main".to_owned(),
            }),
            "Reviewing PR#12: Add a thing"
        );
        // A request carrying no title stands at its number alone.
        assert_eq!(
            reviewing_title(&ReviewTarget::PullRequest {
                number: 7,
                title: "   ".to_owned(),
                base: "main".to_owned(),
            }),
            "Reviewing PR#7"
        );
        assert_eq!(
            reviewing_title(&ReviewTarget::Branch {
                branch: "feature-x".to_owned()
            }),
            "Reviewing branch feature-x"
        );
        assert_eq!(
            reviewing_title(&ReviewTarget::WorkingTree),
            "Reviewing staged changes"
        );
    }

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

    /// The nearest rendered line: the anchor's own side stands first,
    /// the nearer line wins, and a file the view does not carry stands
    /// nothing.
    #[test]
    fn the_nearest_line_rides_the_rendered_ones() {
        let files =
            DiffFile::parse(&chunk_display::fixtures::chunk_patch(10, "TEN")).expect("parses");
        // The hunk carries lines 3 through 17 on both sides: line 50's
        // nearest rendered line is 17 — the hunk's last.
        let nearest = nearest_rendered_line(&files, "f.txt", DiffSide::Modified, 50)
            .expect("a rendered line");
        assert_eq!(nearest.line(), 17);
        // Inside the hunk, the anchor's own line is its own nearest.
        let nearest = nearest_rendered_line(&files, "f.txt", DiffSide::Modified, 12)
            .expect("a rendered line");
        assert_eq!(nearest.line(), 12);
        // A file the view does not carry stands nothing.
        assert!(nearest_rendered_line(&files, "other.txt", DiffSide::Modified, 50).is_none());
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

    /// The bar's split line reads every split stage: the readiness wait
    /// names the server it waits for, and no event stands no line.
    #[test]
    fn the_split_stages_read_on_the_bar() {
        assert_eq!(split_status_line(None), None, "no event stands no line");
        assert_eq!(
            split_status_line(Some(&SplitEvent::UpdatingWorktree)),
            Some("Updating the worktree…".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::GettingDiff)),
            Some("Getting the diff…".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::ParsingDiff)),
            Some("Parsing the diff…".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::LSPServerStarted {
                server: "rust-analyzer".to_owned(),
                root: std::path::PathBuf::default(),
            })),
            Some("rust-analyzer started".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::LSPWaiting {
                server: "rust-analyzer".to_owned(),
            })),
            Some("Waiting for rust-analyzer…".to_owned()),
            "the readiness wait names the server"
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::GettingLSPReferences {
                current: "f.rs".to_owned(),
                processed: 3,
                total: 12,
            })),
            Some("Analyzing files 3/12".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::PromptingModel)),
            Some("Asking the model…".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::SplitRejected {
                reason: "the hunks crossed".to_owned()
            })),
            Some("Revising the grouping…".to_owned())
        );
        assert_eq!(
            split_status_line(Some(&SplitEvent::Completed)),
            Some("Done".to_owned())
        );
    }

    /// The worker's own phases read on the bar too — the network trips
    /// ahead of the split name what they wait for, and a split event
    /// riding through reports its stage verbatim.
    #[test]
    fn the_review_phases_read_on_the_bar() {
        assert_eq!(progress_status_line(None), None, "no report stands no line");
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::ResolvingRefs)),
            Some("Resolving what to review…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::StoppingServers)),
            Some("Stopping language servers…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::CheckingBase {
                branch: "main".to_owned()
            })),
            Some("Checking base branch `main` against origin…".to_owned()),
            "the base check names the branch and the remote"
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::FetchingPullHead { number: 42 })),
            Some("Fetching pull request #42 from GitHub…".to_owned()),
            "the head fetch names the pull request"
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::EnsuringLanguageServers)),
            Some("Checking language servers…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::ComputingDiff)),
            Some("Computing the diff…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::CacheHit)),
            Some("Serving the stored review…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::CacheMiss)),
            Some("No stored split for this diff — reviewing it fresh…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::UpdatingWorktree)),
            Some("Updating the worktree…".to_owned())
        );
        assert_eq!(
            progress_status_line(Some(&ReviewProgress::Split(SplitEvent::PromptingModel))),
            Some("Asking the model…".to_owned()),
            "the split's own stages ride through"
        );
    }

    /// The details of the single file `patch` describes.
    fn details_of(patch: &str) -> FileDetails {
        let files = DiffFile::parse(patch).expect("the patch parses");
        assert_eq!(files.len(), 1, "the patch describes one file");
        FileDetails::from_diff_file(&files[0])
    }

    /// A view that draws one Markdown text the way the page draws a
    /// comment's prose, recording the URL of every link it draws — the
    /// very URL a click would hand to the browser.
    struct LinkProbe {
        text: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Render for LinkProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let seen = self.seen.clone();
            div().child(
                TextView::markdown("link-probe", &self.text)
                    .markdown_extensions(discussion_markdown_extensions())
                    .link(move |link, _| {
                        seen.lock().unwrap().push(link.url.to_string());
                        Some(link.clone())
                    }),
            )
        }
    }

    /// A bare URL in a comment stands as a link that opens the URL
    /// itself — no stray angle brackets riding into the destination.
    #[gpui_kit::test]
    fn a_bare_url_in_a_comment_opens_as_a_clean_link(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let body = "See https://example.com/review/abc?openGuide=true and www.example.com/guide.";
        // The pane's prose path exactly: the block's text — raw, as the
        // block splitter hands it — through the same Markdown view a
        // comment rides, with a probe on the link.
        let (_view, cx) = cx.add_window_view(|_, _| LinkProbe {
            text: body.to_owned(),
            seen: seen.clone(),
        });
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
        let drawn = seen.lock().unwrap().clone();
        // Deduplicate across draw frames, keeping order.
        let mut uniq: Vec<String> = Vec::new();
        for u in drawn {
            if !uniq.contains(&u) {
                uniq.push(u);
            }
        }
        assert_eq!(
            uniq,
            vec![
                "https://example.com/review/abc?openGuide=true".to_owned(),
                "http://www.example.com/guide".to_owned(),
            ],
            "both the https URL and the www URL must stand as clean links"
        );
    }

    /// The plain text of an mdast node's subtree — what a struck span
    /// reads as once its markers leave.
    fn mdast_text(node: &markdown_ast::Node) -> String {
        match node {
            markdown_ast::Node::Text(text) => text.value.clone(),
            other => other
                .children()
                .map_or_default(|children| children.iter().map(mdast_text).collect()),
        }
    }

    /// A Markdown plugin that claims GitHub's strikethrough nodes and
    /// records the struck text before the built-in ink takes it — the
    /// probe's witness that GFM's `~strike~` stands parsed.
    struct StrikeProbe(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl MarkdownPlugin for StrikeProbe {
        fn name(&self) -> &'static str {
            "strike-probe"
        }

        fn parse(
            &self,
            node: &markdown_ast::Node,
            _: &MarkdownParseContext<'_>,
        ) -> Option<MarkdownNode> {
            if !matches!(node, markdown_ast::Node::Delete(_)) {
                return None;
            }
            self.0.lock().unwrap().push(mdast_text(node));
            Some(MarkdownNode::new("strike-probe", ()).text(""))
        }
    }

    /// A view that draws one comment's prose the way the page draws it —
    /// `discussion_markdown` with the discussion's own extensions — and
    /// records everything GitHub's flavor adds over `CommonMark`: the
    /// table's cells, the struck span, the task list's checkboxes, and
    /// the autolinked bare URL.
    struct GfmProbe {
        text: String,
        tables: std::sync::Arc<std::sync::Mutex<Vec<TableData>>>,
        strikes: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tasks: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
        links: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Render for GfmProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let tables = self.tables.clone();
            let strikes = self.strikes.clone();
            let tasks = self.tasks.clone();
            let links = self.links.clone();
            // The discussion's extensions, plus two probes: the plugin
            // claims GFM strikethrough, the block parser claims the task
            // list's checked items — each recording before the built-in
            // ink takes the node.
            let extensions = discussion_markdown_extensions()
                .plugin(StrikeProbe(strikes))
                .block_parser(move |node, _| match node {
                    markdown_ast::Node::ListItem(item) if item.checked.is_some() => {
                        tasks.lock().unwrap().push(item.checked.unwrap_or(false));
                        Some(MarkdownNode::new("task-probe", ()).text(""))
                    }
                    _ => None,
                });
            div().child(
                discussion_markdown("gfm-probe", &self.text)
                    .markdown_extensions(extensions)
                    .table_actions(move |data, _, _| {
                        tables.lock().unwrap().push(data.clone());
                        div()
                    })
                    .link(move |link, _| {
                        links.lock().unwrap().push(link.url.to_string());
                        Some(link.clone())
                    }),
            )
        }
    }

    /// Deduplicate across draw frames, keeping order.
    fn uniq<T: PartialEq + Clone>(values: Vec<T>) -> Vec<T> {
        let mut seen: Vec<T> = Vec::new();
        for value in values {
            if !seen.contains(&value) {
                seen.push(value);
            }
        }
        seen
    }

    /// GitHub's flavor stands rendered through the page's prose path:
    /// the table's header and rows, the struck span, the task list's
    /// checkboxes, and the autolinked bare URL — every mark GFM adds
    /// over `CommonMark`, on the very view a comment's body rides.
    #[gpui_kit::test]
    fn githubs_flavor_stands_rendered_in_a_comment(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let tables = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let strikes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tasks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let links = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let body = "\
| Fruit | Color |
| --- | --- |
| apple | red |
| banana | yellow |

The ~struck~ span stays.

- [x] done
- [ ] open

Visit www.example.com/guide today.";
        let (_view, cx) = cx.add_window_view(|_, _| GfmProbe {
            text: body.to_owned(),
            tables: tables.clone(),
            strikes: strikes.clone(),
            tasks: tasks.clone(),
            links: links.clone(),
        });
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
        let drawn_tables = uniq(tables.lock().unwrap().clone());
        assert_eq!(drawn_tables.len(), 1, "the one table stands once");
        let table = &drawn_tables[0];
        assert_eq!(
            table.headers,
            vec!["Fruit".to_owned(), "Color".to_owned()],
            "the table's header stands"
        );
        assert_eq!(
            table.rows,
            vec![
                vec!["apple".to_owned(), "red".to_owned()],
                vec!["banana".to_owned(), "yellow".to_owned()],
            ],
            "the table's rows stand as their cells"
        );
        assert_eq!(
            uniq(strikes.lock().unwrap().clone()),
            vec!["struck".to_owned()],
            "GFM's ~strike~ stands parsed as strikethrough"
        );
        assert_eq!(
            uniq(tasks.lock().unwrap().clone()),
            vec![true, false],
            "the task list's checkboxes stand parsed"
        );
        assert_eq!(
            uniq(links.lock().unwrap().clone()),
            vec!["http://www.example.com/guide".to_owned()],
            "the bare URL autolinks"
        );
    }

    #[test]
    fn a_plain_change_carries_path_and_language() {
        let details = details_of(
            "diff --git a/src/main.rs b/src/main.rs\n\
             --- a/src/main.rs\n\
             +++ b/src/main.rs\n\
             @@ -1 +1 @@\n\
             -old\n\
             +new\n",
        );
        assert_eq!(details.path, "src/main.rs");
        assert_eq!(details.language, "rust");
        assert!(!details.binary);
        assert_eq!(details.extended_headers, Vec::<String>::new());
    }

    #[test]
    fn git_extended_headers_survive_verbatim() {
        // A mode change carries no hunks at all — the header lines are
        // the whole story, which is exactly what the card reveals.
        let details = details_of(
            "diff --git a/run.sh b/run.sh\n\
             old mode 100644\n\
             new mode 100755\n",
        );
        assert_eq!(details.path, "run.sh");
        assert_eq!(
            details.extended_headers,
            ["old mode 100644", "new mode 100755"]
        );
    }

    #[test]
    fn a_rename_shows_both_paths() {
        let details = details_of(
            "diff --git a/old.rs b/new.rs\n\
             similarity index 87%\n\
             rename from old.rs\n\
             rename to new.rs\n\
             --- a/old.rs\n\
             +++ b/new.rs\n\
             @@ -1 +1 @@\n\
             -old\n\
             +new\n",
        );
        assert_eq!(details.path, "old.rs → new.rs");
    }

    #[test]
    fn a_binary_change_is_flagged() {
        let details = details_of(
            "diff --git a/img.png b/img.png\n\
             Binary files a/img.png and b/img.png differ\n",
        );
        assert!(details.binary);
        assert_eq!(
            details.extended_headers,
            ["Binary files a/img.png and b/img.png differ"]
        );
    }

    #[test]
    fn only_text_files_present_in_the_tree_can_be_revealed() {
        let parse = |patch: &str| DiffFile::parse(patch).expect("the patch parses").remove(0);
        // A modified text file is in the working tree.
        assert!(revealable(&parse(
            "diff --git a/src/main.rs b/src/main.rs\n\
             --- a/src/main.rs\n\
             +++ b/src/main.rs\n\
             @@ -1 +1 @@\n\
             -old\n\
             +new\n"
        )));
        // So is an added one.
        assert!(revealable(&parse(
            "diff --git a/new.rs b/new.rs\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/new.rs\n\
             @@ -0,0 +1 @@\n\
             +new\n"
        )));
        // A deleted file is not — its contents are gone.
        assert!(!revealable(&parse(
            "diff --git a/gone.rs b/gone.rs\n\
             deleted file mode 100644\n\
             --- a/gone.rs\n\
             +++ /dev/null\n\
             @@ -1 +0,0 @@\n\
             -old\n"
        )));
        // Neither is a binary one — there is no text to show.
        assert!(!revealable(&parse(
            "diff --git a/img.png b/img.png\n\
             Binary files a/img.png and b/img.png differ\n"
        )));
    }

    #[test]
    fn a_selection_spanning_both_sides_comments_the_line_it_ended_on() {
        // A one-side range stands as it is.
        let one_side = DiffLineRange::new("f.txt", DiffSide::Modified, 8, 12);
        assert_eq!(comment_range(&one_side), (DiffSide::Modified, 8, 12));
        // A single-line hover range.
        let single = DiffLineRange::new("f.txt", DiffSide::Original, 10, 10);
        assert_eq!(comment_range(&single), (DiffSide::Original, 10, 10));
        // The shape `range_between` gives a drag from an original-side
        // line to a modified-side one: the end rides on the cursor's
        // side, and the anchor's start means nothing there — the
        // comment covers the cursor's line.
        let across = DiffLineRange::new("f.txt", DiffSide::Original, 10, 12)
            .with_end_side(DiffSide::Modified);
        assert_eq!(comment_range(&across), (DiffSide::Modified, 12, 12));
        // Symmetric: a drag ending on the original side comments that line.
        let back = DiffLineRange::new("f.txt", DiffSide::Modified, 12, 10)
            .with_end_side(DiffSide::Original);
        assert_eq!(comment_range(&back), (DiffSide::Original, 10, 10));
    }

    #[test]
    fn the_annotation_id_is_the_comments_identity() {
        // The id spells the whole range (its format is tested in
        // `comments`) — and the annotation's id round-trips through it
        // exactly, so the card's by-id lookup matches the annotation
        // that rendered.
        let annotation = comment_annotation("f.txt", DiffSide::Modified, 8, 10);
        assert_eq!(
            annotation.id().to_string(),
            comment_id("f.txt", DiffSide::Modified, 8, 10)
        );
        assert_eq!(annotation.id().to_string(), "comment-f.txt-modified-8-10");
    }

    /// A color from its RGBA bytes — the theme's own spelling, channel
    /// by channel.
    const fn color(r: u8, g: u8, b: u8, a: u8) -> gpui_kit::Rgba {
        gpui_kit::Rgba {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        }
    }

    /// The flash border must read against the surfaces it rings: the
    /// annotation card's own muted wash over the window background, in
    /// both default themes. The warning tint — the app's own "look
    /// here" colour — clears the bar by a wide margin; a grey-on-grey
    /// token would not.
    #[test]
    fn the_flash_border_reads_against_the_default_theme_surfaces() {
        // The visible delta: the opaque border against the wrapper it
        // rings, summed over the RGB channels (0.0–1.0 each).
        let delta = |background: gpui_kit::Rgba, muted: gpui_kit::Rgba, border: gpui_kit::Rgba| {
            let wrapper = background.blend(muted.alpha(0.18));
            (border.r - wrapper.r).abs()
                + (border.g - wrapper.g).abs()
                + (border.b - wrapper.b).abs()
        };
        // Light: white background, neutral-100 muted, warning yellow-500.
        let light = delta(
            color(0xff, 0xff, 0xff, 0xff),
            color(0xf5, 0xf5, 0xf5, 0xff),
            color(0xea, 0xb3, 0x08, 0xff),
        );
        // Dark: neutral-950 background, neutral-800 muted, warning yellow-400.
        let dark = delta(
            color(0x0a, 0x0a, 0x0a, 0xff),
            color(0x26, 0x26, 0x26, 0xff),
            color(0xfa, 0xcc, 0x15, 0xff),
        );
        // The bar: a grey-on-grey token sums under 0.1; the warning ring
        // sums to ~1.3 light and ~1.7 dark — an opaque saturated ring
        // against the greys it sits on.
        assert!(light > 0.5, "the light-mode border reads: {light}");
        assert!(dark > 0.5, "the dark-mode border reads: {dark}");
    }
}
