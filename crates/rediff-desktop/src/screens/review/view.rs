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
        scroll::{ScrollableElement as _, Scrollbar},
        spinner::Spinner,
        tab::{Tab, TabBar},
        tag::Tag,
        text::TextView,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};
use rediff_core::{config::ContextMode, github::ReviewEvent, observer::SplitEvent};

use crate::{
    app::RediffApp,
    comments::{DiffComment, PendingDeletion, comment_id, comments_clipboard, side_name},
    entity,
    settings::{DiffModePref, TestsFilter, UiSettings},
    ui::menu::{layout_dropdown, tests_dropdown, wrap_switch},
    worker::{ReviewProgress, ReviewTarget},
};

use super::{
    ReviewScreen, ReviewTab, SaveComment, SidebarSection, discussion, has_discussion_content,
    hover, peek,
};

/// The entry: the whole review page.
pub(super) fn render(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> gpui_kit::AnyElement {
    // The tabs stand down for now: every review — pull request
    // included — stands on the diff from its open, the split having
    // dispatched at the open. With the tabs stood up a pull-request
    // review would stand on the conversation instead, the split
    // waiting for the Diff tab's click; the Discussion tab, once stood
    // up, takes the window's whole width over the diff.
    let discussion_up = screen.discussion_visible();
    let reviews_up = screen.reviews_visible();
    let tabs_stand = screen.tabs_stand();
    v_flex()
        .size_full()
        .child(screen.header())
        // The outdated banner: the repository moved under the session
        // since the split ran — it stands between the header and the
        // panes until the reviewer re-splits or leaves.
        .when(screen.outdated, |this| {
            this.child(screen.outdated_banner(cx))
        })
        .when(tabs_stand, |this| this.child(screen.review_tab_bar(cx)))
        .child(if discussion_up {
            screen.discussion_pane(cx)
        } else if reviews_up {
            screen.reviews_pane(cx)
        } else {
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
                .into_any_element()
        })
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
    /// The header row: back to the picker + what is being reviewed —
    /// directly above the sidebar. The diff viewer's settings live in
    /// the sidebar's View section now: they belong beside the review's
    /// own panels, not in a corner icon far from them. A pull request's
    /// verdict rides the row too — approved or changes requested, on
    /// every tab: the answer the request carries is the review page's
    /// first question.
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
/// branch by its name, the staged changes as such. The discussion pane
/// carries no title of its own: the header stands as the one.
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
    /// fold toggle on the top strip and the four collapsible sections —
    /// patches, files, comments, view — plus the review controls a
    /// pull-request review carries alone. Each section carries its own
    /// actions: the re-generate control closes the patches list, the
    /// copy control heads the comments, and the view section carries the
    /// diff viewer's settings. It rides in the flex row beside the diff:
    /// it never overlays the diff, the diff takes the width that is
    /// left, and every section stays open until its own button closes
    /// it. The patches list starts open; files, comments, the view
    /// settings, and the review controls start closed. Folded — the top
    /// strip's toggle — it shrinks to a slim rail whose one button
    /// unfolds it, and the diff takes the window's whole width.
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
            // Patches: the list, closed by the re-generate control.
            .child(section_header(
                SidebarSection::Patches,
                "Patches",
                Some(patches_count),
                self.patches_open,
                weak.clone(),
                cx,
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
                Some(files_count),
                self.files_open,
                weak.clone(),
                cx,
            ))
            .when(self.files_open, |this| {
                this.child(file_sidebar_rows(self, cx))
            })
            // Comments: headed by the copy control, over the rows.
            .child(section_header(
                SidebarSection::Comments,
                "Comments",
                Some(comments_count),
                self.comments_open,
                weak.clone(),
                cx,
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
                cx,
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
                    cx,
                ))
                .when(self.pr_open, |this| this.child(pr_review_rows(self, cx)))
            })
            .into_any_element()
    }
}

/// A sidebar section's toggle button: the disclosure chevron, the title,
/// and — for the sections that hold a list — the row count on the right.
/// Clicking it opens or closes the section's list — one section's toggle
/// never touches another's state.
fn section_header(
    section: SidebarSection,
    title: &'static str,
    count: Option<usize>,
    open: bool,
    weak: Option<WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> Button {
    let id = match section {
        SidebarSection::Patches => "sidebar-patches-toggle",
        SidebarSection::Files => "sidebar-files-toggle",
        SidebarSection::Comments => "sidebar-comments-toggle",
        SidebarSection::View => "sidebar-view-toggle",
        SidebarSection::PullRequest => "sidebar-pr-toggle",
    };
    let muted = cx.theme().muted_foreground;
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
    if let Some(count) = count {
        button = button.child(
            div()
                .ml_auto()
                .text_sm()
                .text_color(muted)
                .child(count.to_string()),
        );
    }
    button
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
fn comment_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;

    if screen.comments.is_empty() && screen.pending_deletions.is_empty() {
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

    let rows = screen
        .comments
        .iter()
        .map(|comment| comment_row(screen, comment, cx))
        // The pending deletions ride beneath: the comments GitHub may still
        // carry, each with its restore control.
        .chain(
            screen
                .pending_deletions
                .iter()
                .enumerate()
                .map(|(ix, deletion)| deleted_comment_row(screen, deletion, ix, cx)),
        );

    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(rows)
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
                .when(comment.published, |this| this.child(published_tag()))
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

/// A pending deletion's row: the comment the reviewer deleted locally
/// and GitHub may still carry — struck through, tagged `deleted`, with
/// the restore control on the author's line. The queue stands until a
/// publish deletes the comment from GitHub; until then this row offers
/// it back. The row does not travel to the diff — the comment left it —
/// only restores.
fn deleted_comment_row(
    screen: &ReviewScreen,
    deletion: &PendingDeletion,
    ix: usize,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let position = if deletion.start == deletion.end {
        format!("{}:{}", deletion.path, deletion.start)
    } else {
        format!("{}:{}-{}", deletion.path, deletion.start, deletion.end)
    };
    let text = deletion.text.clone();
    let author = deletion.author.clone();
    // The row's face: the stamp the comment carried, the reviewer's
    // avatar standing in until one is stamped.
    let avatar_url = deletion
        .avatar_url
        .clone()
        .or_else(|| screen.reviewer.avatar());
    let weak_restore = screen.weak_self.clone();
    v_flex()
        .debug_selector(|| "deleted-comment-row".to_owned())
        .rounded(cx.theme().radius)
        .min_w_0()
        .px_2()
        .py_1()
        .child(
            // The author's line: the face, the name, and — at the right —
            // the deleted tag and the restore control.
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
                .child(deleted_tag())
                .child(restore_deletion_button(weak_restore, ix, screen.publishing)),
        )
        .child(
            // The position — filename, lines, side — recedes as muted
            // grey; no ellipsis, so a long one wraps to whole lines.
            div()
                .min_w_0()
                .text_sm()
                .text_color(muted)
                .child(format!("{position} ({})", side_name(deletion.side))),
        )
        .child(
            // The comment itself: struck through and muted — it left the
            // review, the line simply remembers it.
            div()
                .min_w_0()
                .text_sm()
                .text_color(muted)
                .line_through()
                .child(text),
        )
        .into_any_element()
}

/// The outlined danger tag over a deleted comment's row: the comment
/// left the store, and GitHub carries it until a publish lands.
fn deleted_tag() -> gpui_kit::Div {
    div()
        .debug_selector(|| "comment-deleted-tag".to_owned())
        .child(Tag::danger().outline().small().child("deleted"))
}

/// The deleted row's restore control: the comment goes back into the
/// store — published, its ID and its face whole — and leaves the queue,
/// so the next publish leaves it on GitHub. It stands down while a
/// publish is in flight: the queue stands still until the publish
/// lands. Labeled, not iconed — the card's Edit and Delete stand the
/// same way.
fn restore_deletion_button(
    weak: Option<WeakEntity<ReviewScreen>>,
    ix: usize,
    publishing: bool,
) -> Button {
    Button::new(format!("restore-deletion-{ix}"))
        .debug_selector(|| "restore-deletion".to_owned())
        .ghost()
        .xsmall()
        .label("Restore")
        .tooltip("Restore the comment — it returns to the list, and the next publish leaves it on GitHub")
        .accessibility_label("Restore the deleted comment")
        .disabled(publishing)
        .on_click(move |_, _, cx| {
            entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                screen.restore_deletion(ix, cx);
            });
        })
}

/// The author's face at comment scale: the avatar image when there is
/// one — the image cache loads it off the render, the author's initial
/// standing in while it loads and if it fails — or the initial alone in
/// a muted disc.
fn comment_avatar(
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

/// The outlined tag over a comment GitHub already carries: the
/// publish's verdict made visible, so the rows say which comments have
/// no business riding the next publish — the published ones stand on
/// GitHub already, and the next publish carries only what is new.
fn published_tag() -> gpui_kit::Div {
    div()
        .debug_selector(|| "comment-published-tag".to_owned())
        .child(Tag::success().outline().small().child("published"))
}

// ----------------------------------------------------------------------
// The discussion — the pull request's conversation, the tab's pane
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// The review's tab bar: Discussion over Reviews over Diff —
    /// standing on every pull-request review from its open, whatever
    /// the discussion carries: a cached answer, an empty pane, or the
    /// fetch's complaint. The click stands the picked tab up: the
    /// discussion and reviews panes take the window's whole width,
    /// the diff's sidebar and panes ride beneath the Diff tab. The bar
    /// stands down with the tabs ([`TABS_STAND`](super::TABS_STAND)) —
    /// no review draws it for now.
    pub(super) fn review_tab_bar(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let selected = match self.review_tab {
            ReviewTab::Discussion => 0,
            ReviewTab::Reviews => 1,
            ReviewTab::Diff => 2,
        };
        // The click handler outlives the render — own the handle.
        let weak = self.weak_self.clone();
        div()
            .flex_none()
            .px_4()
            .debug_selector(|| "review-tabs".to_owned())
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                TabBar::new("review-tab-bar")
                    .underline()
                    .selected_index(selected)
                    .on_click(move |ix, window, cx| {
                        let tab = match *ix {
                            0 => ReviewTab::Discussion,
                            1 => ReviewTab::Reviews,
                            _ => ReviewTab::Diff,
                        };
                        // The window rides the click: the search's
                        // label follows the tab, and its setter takes
                        // the window at hand — a handle round trip
                        // from inside event dispatch would re-enter
                        // the window's own update.
                        entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                            screen.set_review_tab(tab, cx);
                            screen.sync_search_placeholder(window, cx);
                        });
                    })
                    .children([
                        Tab::new().label("Discussion"),
                        Tab::new().label("Reviews"),
                        Tab::new().label("Diff"),
                    ]),
            )
            .into_any_element()
    }

    /// The Discussion pane: the pull request's whole conversation in
    /// GitHub's shape — the description as the first item, an
    /// `Activity` heading over the comments, and the comment box at
    /// the bottom. It takes the window's whole width: the diff's
    /// sidebar and panes ride beneath the Diff tab. While the answer
    /// rides the pane stands on its loading line; a fetch that fell
    /// over stands the complaint and its retry over a cache with
    /// nothing beneath it; a conversation carrying nothing stands the
    /// quiet line over the comment box. The search's query filters
    /// the comments while the pane stands.
    pub(super) fn discussion_pane(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        // The pane stands on whatever the conversation holds: the
        // answer (cached or fresh) renders; without one, the fetch's
        // complaint stands over nothing — a failed refresh beneath a
        // standing answer keeps the answer rendering, its complaint
        // only toasting.
        let body: gpui_kit::AnyElement = match self.pr_timeline.as_ref() {
            None if self.discussion_failed => {
                let weak_retry = self.weak_self.clone();
                div()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| "discussion-failed".to_owned())
                            .text_sm()
                            .text_color(muted)
                            .child("The discussion could not be loaded."),
                    )
                    .child(
                        Button::new("retry-discussion")
                            .debug_selector(|| "retry-discussion".to_owned())
                            .label("Retry")
                            .on_click(move |_, _, cx| {
                                entity::with_weak(weak_retry.as_ref(), cx, |screen, cx| {
                                    screen.fetch_discussion(cx);
                                });
                            }),
                    )
                    .into_any_element()
            }
            // The wait: the answer rides, and the pane's loading line
            // takes it.
            None => div()
                .flex_1()
                .min_h_0()
                .px_3()
                .py_2()
                .child(
                    div()
                        .debug_selector(|| "discussion-loading".to_owned())
                        .text_sm()
                        .text_color(muted)
                        .child("Loading the discussion…"),
                )
                .into_any_element(),
            Some(timeline) => self.discussion_timeline(timeline, cx),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .child(body)
            .when_some(self.comment_box(cx), gpui_kit::ParentElement::child)
            .into_any_element()
    }

    /// The conversation's rows: the description as the first item, the
    /// `Activity` heading over the comments, and between them the
    /// empty-match's or the quiet line's stand. The pane's own scroll
    /// container, tracked by the screen's handle: the keyboard walk
    /// brings the selected comment into view through it, and the
    /// scrollbar overlay rides the same handle — the pair the
    /// component's Scrollable composes inside itself, stood up here so
    /// the comments are the container's direct children (the handle
    /// counts them by index).
    fn discussion_timeline(
        &self,
        timeline: &rediff_core::github::PullRequestDiscussion,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        // The query filters the conversation's comments — the same
        // list the pane draws and the keyboard walk steps.
        let comments = self.visible_comments();
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                v_flex()
                    .id("discussion-scroll")
                    .size_full()
                    .track_scroll(&self.discussion_scroll)
                    .overflow_y_scroll()
                    .gap_2()
                    .px_4()
                    .py_3()
                    // The description: the conversation's first item —
                    // the request's own opening, in the comments' shape.
                    .when(!timeline.body.trim().is_empty(), |this| {
                        this.child(self.discussion_item(
                            0,
                            &timeline.author,
                            timeline.author_avatar.as_deref(),
                            &timeline.created_at,
                            &timeline.body,
                            cx,
                        ))
                    })
                    // Activity: the heading over the comments. The
                    // reserved border keeps its text in line with the
                    // items' content beneath.
                    .when(!timeline.comments.is_empty(), |this| {
                        this.child(
                            div()
                                .debug_selector(|| "discussion-activity".to_owned())
                                .text_lg()
                                .font_weight(FontWeight::SEMIBOLD)
                                .pt_2()
                                .flex_none()
                                .border_1()
                                .border_color(gpui_kit::transparent_black())
                                .child("Activity"),
                        )
                    })
                    // The comments, in the order they were posted — the
                    // query's filter standing between, the keyboard
                    // selection outlined.
                    .children(comments.iter().map(|comment| {
                        self.discussion_item(
                            comment.id,
                            &comment.author,
                            comment.avatar_url.as_deref(),
                            &comment.created_at,
                            &comment.body,
                            cx,
                        )
                    }))
                    // A query that matches no comment says so.
                    .when(
                        comments.is_empty() && !timeline.comments.is_empty(),
                        |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .flex_none()
                                    .child("No comments match."),
                            )
                        },
                    )
                    // A request carrying nothing to discuss — no
                    // description beyond whitespace, no comment: the
                    // pane's quiet line stands over the comment box,
                    // the tab standing regardless.
                    .when(!has_discussion_content(timeline), |this| {
                        this.child(
                            div()
                                .debug_selector(|| "discussion-empty".to_owned())
                                .text_sm()
                                .text_color(muted)
                                .flex_none()
                                .child("No conversation yet."),
                        )
                    }),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::vertical(&self.discussion_scroll)
                        .id("discussion-scrollbar")
                        .viewport_from_layout(),
                ),
            )
            .into_any_element()
    }

    /// The pane's comment box: the textarea over the post button — the
    /// one piece of the conversation the reviewer writes. It stands
    /// once the timeline has landed and the window-bound textarea is
    /// built; a pull-request review alone carries both. The post rides
    /// the worker to GitHub; the refresh that follows stands the new
    /// comment in the timeline.
    fn comment_box(&self, cx: &gpui_kit::App) -> Option<gpui_kit::AnyElement> {
        let input = self.discussion_input.clone()?;
        // The box stands once the timeline has landed.
        self.pr_timeline.as_ref()?;
        let weak_post = self.weak_self.clone();
        Some(
            div()
                .flex_none()
                .px_4()
                .py_3()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(Textarea::new(&input).w_full().h(rems(3.)))
                .child(
                    h_flex().justify_end().pt_2().child(
                        Button::new("discussion-post")
                            .debug_selector(|| "discussion-post".to_owned())
                            .primary()
                            .small()
                            .label("Comment")
                            .disabled(
                                self.posting_comment || input.read(cx).value().trim().is_empty(),
                            )
                            .loading(self.posting_comment)
                            .on_click(move |_, _, cx| {
                                entity::with_weak(
                                    weak_post.as_ref(),
                                    cx,
                                    Self::post_discussion_comment,
                                );
                            }),
                    ),
                )
                .into_any_element(),
        )
    }

    /// One conversation item — the description or a comment — in GitHub's
    /// shape: the author's face and name over the posting time, the item's
    /// text beneath. The text stands indented from the author line's left
    /// edge — a few pixels' shift, the reading GitHub's conversation
    /// carries — and rides the Markdown's blocks: prose and collapsibles
    /// alike. The shortcodes in the text stand up as the emoji themselves
    /// before the render reads them, and the keyboard selection outlines
    /// the comment it stands on.
    fn discussion_item(
        &self,
        item_id: u64,
        author: &str,
        avatar_url: Option<&str>,
        stamp_source: &str,
        body: &str,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        // The keyboard selection outlines the comment it names — the
        // description (item `0`, never a comment's GitHub id) never.
        let selected = self.selected_comment == Some(item_id);
        // The posting time reads at a glance — `3 days ago` — and the
        // tooltip carries the absolute stamp's own words.
        let relative = discussion::relative_time(stamp_source);
        let absolute = discussion::format_timestamp(stamp_source);
        // GitHub's shape: the emoji shortcodes stand up as the emoji
        // themselves before the Markdown reads them.
        let body = discussion::replace_emoji_shortcodes(body);
        // The keyboard selection's outline: the border stands reserved
        // on every item — transparent until the selection names this
        // one — so stepping never shifts the conversation's layout.
        // The blue is the theme's own list-active border: the same
        // blue family the projects list highlights its active row with.
        let outline = if selected {
            cx.theme().list_active_border
        } else {
            gpui_kit::transparent_black()
        };
        v_flex()
            .debug_selector(move || format!("discussion-item-{item_id}"))
            .min_w_0()
            // The scroll container's children keep their natural
            // height — the pane scrolls them rather than squeezing
            // them into the viewport.
            .flex_none()
            .gap_1()
            .border_1()
            .border_color(outline)
            // The author line: the face, the name — a link to the
            // profile — and the posting time right after it.
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(comment_avatar(avatar_url, author, cx))
                    .child(author_name("discussion", item_id, author, cx))
                    .child(
                        div()
                            .id(format!("discussion-time-{item_id}"))
                            .tooltip(move |_, cx| {
                                cx.new(|_| {
                                    gpui_kit::component::tooltip::Tooltip::new(absolute.clone())
                                })
                                .into()
                            })
                            .text_xs()
                            .text_color(muted)
                            .child(relative),
                    ),
            )
            // The item's text: indented to stand with the username's
            // start — the avatar's width plus the row's gap between —
            // and starting right beneath the author line.
            .child(
                div().pl_6().min_w_0().children(
                    discussion::split_discussion_blocks(&body)
                        .into_iter()
                        .enumerate()
                        .map(|(ix, block)| {
                            let path = ix.to_string();
                            self.discussion_block("discussion", item_id, &path, &block, cx)
                        }),
                ),
            )
            .into_any_element()
    }

    /// One block of a conversation item's text as the pane draws it: prose
    /// as a Markdown view with the conversation's extensions on it — the
    /// alert surfaces, and the renderer's own autolinking turns bare URLs
    /// into links; a `<details>` block as a collapsible — the summary's
    /// header toggles the body's stand, and the body's own text rides the
    /// same Markdown view.
    ///
    /// The `scope` names the pane the block rides — `discussion`,
    /// `review`, `review-comment`: every id and selector the block
    /// carries names its scope, so the reviews' items never collide
    /// with the conversation's on GitHub's own ids — a review and a
    /// comment carrying the same number stand as different blocks.
    /// The `path` names the block's stand within its item — the index
    /// chain through the nesting, `1` for a top-level block, `1-0` for
    /// the first block within the one at `1`: every id and selector
    /// the block carries names the path, so nested blocks never
    /// collide with the ones standing above or around them.
    fn discussion_block(
        &self,
        scope: &str,
        item_id: u64,
        path: &str,
        block: &discussion::DiscussionBlock,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        match block {
            discussion::DiscussionBlock::Prose(text) => {
                // The Markdown view carries the block's id; the wrapper
                // stands its selector so the test harness can see the
                // block's stand, the details' selectors alike.
                let id = format!("{scope}-prose-{item_id}-{path}");
                let selector = id.clone();
                div()
                    .debug_selector(move || selector)
                    .min_w_0()
                    .child(discussion_markdown(id, text))
                    .into_any_element()
            }
            discussion::DiscussionBlock::Details {
                summary,
                blocks,
                open,
            } => {
                let key = format!("{scope}-{item_id}-{path}");
                let default = *open;
                let is_open = self.details_open.get(&key).copied().unwrap_or(default);
                let weak_toggle = self.weak_self.clone();
                let mut element = v_flex()
                    .debug_selector(move || format!("{scope}-details-{item_id}-{path}"))
                    .min_w_0()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child({
                        // The summary's content stands rendered as the
                        // conversation's own Markdown — HTML and inline
                        // markup alike, GitHub's own shape for the
                        // `<summary>` block — rather than as plain text:
                        // the button's accessibility label carries the
                        // summary's words for the screen reader, the
                        // Markdown view carries what the eye sees.
                        let summary_id = format!("{scope}-details-summary-{item_id}-{path}");
                        Button::new(format!("{scope}-details-toggle-{item_id}-{path}"))
                            .debug_selector(move || {
                                format!("{scope}-details-toggle-{item_id}-{path}")
                            })
                            .ghost()
                            .small()
                            .w_full()
                            .icon(if is_open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .accessibility_label(summary.clone())
                            .child(discussion_markdown(summary_id, summary))
                            .on_click(move |_, _, cx| {
                                let key = key.clone();
                                entity::with_weak(weak_toggle.as_ref(), cx, move |screen, cx| {
                                    screen.toggle_details(key, default, cx);
                                });
                            })
                    });
                if is_open {
                    // The body's blocks render as blocks of their own —
                    // prose and nested `<details>` alike — each carrying
                    // the path one index deeper, GitHub's own nesting.
                    element = element.child(
                        div()
                            .debug_selector(move || {
                                format!("{scope}-details-body-{item_id}-{path}")
                            })
                            .px_3()
                            .pb_2()
                            .children(blocks.iter().enumerate().map(|(nix, block)| {
                                let nested = format!("{path}-{nix}");
                                self.discussion_block(scope, item_id, &nested, block, cx)
                            })),
                    );
                }
                element.into_any_element()
            }
        }
    }
}

// ----------------------------------------------------------------------
// The reviews — the pull request's submitted reviews, the tab's pane
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// The Reviews pane: the pull request's submitted reviews in
    /// GitHub's shape — each review's verdict over its message, and
    /// the review's inline comments beneath it, padded to the right of
    /// the message so the review's words and its comments read apart.
    /// It takes the window's whole width: the discussion pane's shape
    /// stood up for the reviews' rows. While the answer rides the pane
    /// stands on its loading line; a fetch that fell over stands the
    /// complaint and its retry over a cache with nothing beneath it; a
    /// request carrying no review stands the quiet line. The search's
    /// query filters the reviews while the pane stands.
    pub(super) fn reviews_pane(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        // The pane stands on whatever the reviews hold: the answer
        // (cached or fresh) renders; without one, the fetch's
        // complaint stands over nothing — a failed refresh beneath a
        // standing answer keeps the answer rendering, its complaint
        // only toasting.
        let body: gpui_kit::AnyElement = match self.pr_reviews.as_ref() {
            None if self.reviews_failed => {
                let weak_retry = self.weak_self.clone();
                div()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| "reviews-failed".to_owned())
                            .text_sm()
                            .text_color(muted)
                            .child("The reviews could not be loaded."),
                    )
                    .child(
                        Button::new("retry-reviews")
                            .debug_selector(|| "retry-reviews".to_owned())
                            .label("Retry")
                            .on_click(move |_, _, cx| {
                                entity::with_weak(weak_retry.as_ref(), cx, |screen, cx| {
                                    screen.fetch_reviews(cx);
                                });
                            }),
                    )
                    .into_any_element()
            }
            // The wait: the answer rides, and the pane's loading line
            // takes it.
            None => div()
                .flex_1()
                .min_h_0()
                .px_3()
                .py_2()
                .child(
                    div()
                        .debug_selector(|| "reviews-loading".to_owned())
                        .text_sm()
                        .text_color(muted)
                        .child("Loading the reviews…"),
                )
                .into_any_element(),
            Some(reviews) => self.reviews_timeline(reviews, cx),
        };
        v_flex().flex_1().min_h_0().child(body).into_any_element()
    }

    /// The reviews' rows, oldest submission first — the order the fetch
    /// stands them in. The pane's own scroll container, the discussion
    /// pane's shape stood up for the reviews: the scrollbar overlay
    /// rides the same handle. A query that matches no review says so;
    /// a request carrying no review stands the quiet line, the tab
    /// standing regardless.
    fn reviews_timeline(
        &self,
        reviews: &[rediff_core::github::PullRequestReview],
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        // The query filters the reviews — the same list the pane draws.
        let visible = self.visible_reviews();
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                v_flex()
                    .id("reviews-scroll")
                    .size_full()
                    .track_scroll(&self.reviews_scroll)
                    .overflow_y_scroll()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .children(visible.iter().map(|review| self.review_item(review, cx)))
                    // A query that matches no review says so.
                    .when(visible.is_empty() && !reviews.is_empty(), |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .flex_none()
                                .child("No reviews match."),
                        )
                    })
                    // A request carrying no review — the pane's quiet
                    // line over nothing else.
                    .when(reviews.is_empty(), |this| {
                        this.child(
                            div()
                                .debug_selector(|| "reviews-empty".to_owned())
                                .text_sm()
                                .text_color(muted)
                                .flex_none()
                                .child("No reviews yet."),
                        )
                    }),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::vertical(&self.reviews_scroll)
                        .id("reviews-scrollbar")
                        .viewport_from_layout(),
                ),
            )
            .into_any_element()
    }

    /// One review as the pane draws it — the conversation item's shape:
    /// the reviewer's face and name over the posting time, the verdict's
    /// tag closing the author line, the review's message beneath
    /// indented to stand with the username's start. The review's inline
    /// comments ride beneath, padded to the right of the message — a
    /// rule between them and their own indentation — so the review's
    /// message and its comment list read apart at a glance.
    fn review_item(
        &self,
        review: &rediff_core::github::PullRequestReview,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        // The submission time reads at a glance — `3 days ago` — and
        // the tooltip carries the absolute stamp's own words. A pending
        // review carries no stamp yet: no time stands.
        let relative = review
            .submitted_at
            .as_deref()
            .map_or_else(String::new, discussion::relative_time);
        let absolute = review
            .submitted_at
            .as_deref()
            .map_or_else(String::new, discussion::format_timestamp);
        // GitHub's shape: the emoji shortcodes stand up as the emoji
        // themselves before the Markdown reads them.
        let body = discussion::replace_emoji_shortcodes(&review.body);
        v_flex()
            .debug_selector(move || format!("review-item-{}", review.id))
            .min_w_0()
            // The scroll container's children keep their natural
            // height — the pane scrolls them rather than squeezing
            // them into the viewport.
            .flex_none()
            .gap_1()
            // The author line: the face, the name — a link to the
            // profile — the posting time after it, and the verdict's
            // tag closing the row.
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(comment_avatar(
                        review.avatar_url.as_deref(),
                        &review.author,
                        cx,
                    ))
                    .child(author_name("review", review.id, &review.author, cx))
                    .when(!relative.is_empty(), |this| {
                        this.child(
                            div()
                                .id(format!("review-time-{}", review.id))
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
                    .child(review_state_tag(review.state, cx)),
            )
            // The review's message: indented to stand with the
            // username's start, beneath the author line. A review
            // carrying no message stands the tag and the comments
            // alone.
            .when(!review.body.trim().is_empty(), |this| {
                this.child(
                    div()
                        .debug_selector(move || format!("review-message-{}", review.id))
                        .pl_6()
                        .min_w_0()
                        .children(
                            discussion::split_discussion_blocks(&body)
                                .into_iter()
                                .enumerate()
                                .map(|(ix, block)| {
                                    let path = ix.to_string();
                                    self.discussion_block("review", review.id, &path, &block, cx)
                                }),
                        ),
                )
            })
            // The review's comments: padded to the right of the
            // message — a rule between them and their own
            // indentation — so the review's message and its comment
            // list read apart.
            .when(!review.comments.is_empty(), |this| {
                this.child(
                    div()
                        .debug_selector(move || format!("review-comments-{}", review.id))
                        .ml_10()
                        .border_l_1()
                        .border_color(cx.theme().border)
                        .pl_3()
                        .flex_none()
                        .gap_2()
                        .children(
                            review
                                .comments
                                .iter()
                                .map(|comment| self.review_comment_item(comment, cx)),
                        ),
                )
            })
            .into_any_element()
    }

    /// One of a review's inline comments as the pane draws it — the
    /// conversation item's shape at the review's indentation: the
    /// commenter's face and name over the posting time, the anchor —
    /// the file and the line the comment rides — right after them, and
    /// the comment's text beneath.
    fn review_comment_item(
        &self,
        comment: &rediff_core::github::ReviewThreadComment,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        let relative = discussion::relative_time(&comment.created_at);
        let absolute = discussion::format_timestamp(&comment.created_at);
        // GitHub's shape: the emoji shortcodes stand up as the emoji
        // themselves before the Markdown reads them.
        let body = discussion::replace_emoji_shortcodes(&comment.body);
        // The anchor: the file and the line the comment rides — the
        // path alone when GitHub reports no line (the anchor moved or
        // went out-of-date).
        let anchor = comment.line.map_or_else(
            || comment.path.clone(),
            |line| format!("{}:{}", comment.path, line),
        );
        v_flex()
            .debug_selector(move || format!("review-comment-item-{}", comment.id))
            .min_w_0()
            .flex_none()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(comment_avatar(
                        comment.avatar_url.as_deref(),
                        &comment.author,
                        cx,
                    ))
                    .child(author_name(
                        "review-comment",
                        comment.id,
                        &comment.author,
                        cx,
                    ))
                    .child(
                        div()
                            .id(format!("review-comment-time-{}", comment.id))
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
                    .child(
                        div()
                            .id(format!("review-comment-anchor-{}", comment.id))
                            .ml_auto()
                            .text_xs()
                            .text_color(muted)
                            .child(anchor),
                    ),
            )
            .child(
                div().pl_6().min_w_0().children(
                    discussion::split_discussion_blocks(&body)
                        .into_iter()
                        .enumerate()
                        .map(|(ix, block)| {
                            let path = ix.to_string();
                            self.discussion_block("review-comment", comment.id, &path, &block, cx)
                        }),
                ),
            )
            .into_any_element()
    }
}

/// The review's state as the pane's tag reads it: the verdict the
/// approval or the request for changes carries — the same colors the
/// header's badge rides — a comment standing as one, a dismissal as
/// another, and a pending review as quiet text: nothing has landed to
/// tag.
fn review_state_tag(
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

/// The author's name as the conversation draws it: a link to their
/// GitHub profile — the click opens it in the browser. A name GitHub
/// reports none for (a deleted account) stands as plain text: there
/// is no profile to open. The `scope` names the pane the link rides —
/// the conversation's and the reviews' items never collide on GitHub's
/// own ids.
fn author_name(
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
/// tinted surfaces. Every view of the pane rides it alike: a comment,
/// the description, a collapsible's body.
fn discussion_markdown(id: impl Into<gpui_kit::ElementId>, text: &str) -> TextView {
    TextView::markdown(id, text).markdown_extensions(discussion_markdown_extensions())
}

/// The Markdown extensions the conversation's views ride: GitHub's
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
/// API's word for rejecting. Every unpublished comment rides along with
/// the review; the muted line under the buttons counts them. One publish
/// stands at a time: both buttons stand down while it is in flight.
fn pr_review_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let unpublished = screen.unpublished_comments().len();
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
        .child(
            div()
                .text_xs()
                .text_color(muted)
                .child(if unpublished == 0 {
                    "No new comments to publish".to_owned()
                } else if unpublished == 1 {
                    "1 comment will ride along with the review".to_owned()
                } else {
                    format!("{unpublished} comments will ride along with the review")
                }),
        )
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
/// the new comments and the deletion queue to GitHub — there is no sync
/// control of its own anymore.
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
                        // box — beneath the line.
                        .render_annotation(move |annotation, _, cx| {
                            render_annotation_content(
                                annotation,
                                &details_card,
                                &comments,
                                &outdated_card,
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
/// card; line annotations carry the open composer's box at the draft's
/// own annotation and the saved comment's card at the comment its id
/// names — the id carries the whole range, so two comments ending on one
/// line never cross wires.
#[allow(clippy::too_many_arguments)]
fn render_annotation_content(
    annotation: &DiffAnnotation,
    details: &HashMap<String, FileDetails>,
    comments: &Rc<Vec<DiffComment>>,
    outdated: &Rc<HashSet<String>>,
    flash: Option<&str>,
    draft_at: Option<&DraftAt>,
    draft_input: Option<&Entity<TextareaState>>,
    weak: Option<&WeakEntity<ReviewScreen>>,
    reviewer_avatar: Option<&str>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    annotation.position().map_or_else(
        || render_file_details(annotation, details, cx),
        |_| {
            let id = annotation.id().to_string();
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
        // grey above the comment they wrote — and the two verdict tags
        // side by side: the publish's verdict and the outdated mark
        // read together, not across two rows.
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
                .when(comment.published, |this| this.child(published_tag()))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The header's title: what the review weighs — the pull request
    /// by its number and name, the branch by its name, the staged
    /// changes as such. The discussion pane carries no title of its
    /// own: the header stands as the one.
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

    /// A view that draws one Markdown text the way the discussion pane
    /// draws a comment's prose, recording the URL of every link it
    /// draws — the very URL a click would hand to the browser.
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
