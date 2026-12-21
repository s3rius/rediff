//! The review screen's elements: the header, the outdated banner, the
//! two collapsible sidebars, the center pane, and the diff annotations
//! (file detail cards, comment cards, the inline composer). The panes
//! are methods on [`ReviewScreen`] — they read the screen's state
//! directly instead of carrying it through parameter lists; the small
//! builders below are free functions over owned snapshots, because the
//! click handlers they wire outlive this render.

use std::{cell::Cell, collections::HashMap, rc::Rc};

use gpui_kit::{
    ClipboardItem, Context, Entity, Focusable as _, FontWeight, MouseButton, WeakEntity, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        dialog::{DialogButtonProps, DialogFooter, DialogId},
        diff::{
            Diff, DiffAnnotation, DiffChangeIndicator, DiffFile, DiffLinePosition, DiffLineRange,
            DiffSide, DiffSpanHighlight, DiffTextPosition,
        },
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        input::{Enter, Input, InputState, Textarea, TextareaState},
        list::{List, ListDelegate, ListState},
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};
use rediff_core::observer::SplitEvent;

use crate::{
    app::RediffApp,
    comments::{DiffComment, side_name},
    entity,
    settings::{DiffModePref, TestsFilter, UiSettings},
    ui::menu::options_menu,
    worker::ReviewTarget,
};

use super::{ReviewScreen, SaveComment, hover, peek};

/// The entry: the whole review page.
pub(super) fn render(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> gpui_kit::AnyElement {
    v_flex()
        .size_full()
        .child(screen.header(cx))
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
            // centered. The sidebars wait for the split: while it runs
            // the diff pane owns the whole width, and each pane appears
            // with the stack it describes.
            h_flex()
                .flex_1()
                .min_h_0()
                .when(!screen.loading, |this| this.child(screen.files_pane(cx)))
                .child(screen.center_pane(cx))
                .when(!screen.loading, |this| this.child(screen.chunks_pane(cx))),
        )
        .into_any_element()
}

// ----------------------------------------------------------------------
// The settings the view reads
// ----------------------------------------------------------------------

/// The global UI settings the view reads at render time: highlighting,
/// the Tests filter, the diff style preference, and wrapping — written
/// from Settings and the Options menu alike. The defaults stand in while
/// the root is gone.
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
    /// The header row: back to the picker + what is being reviewed, with
    /// the copy-all control and the Options menu right-aligned — directly
    /// above the review stack sidebar.
    fn header(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let settings = ViewSettings::read(self.weak.as_ref(), cx);
        // The handler outlives the render — own the handle.
        let weak_back = self.weak_self.clone();
        let mut row = h_flex()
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
                    .child(reviewing_title(&self.target, self.description.as_ref())),
            );
        // The copy-all control and the menu ride the right edge — both
        // need this page's handle; the menu writes the settings through
        // the root's.
        if let (Some(root), Some(review)) = (self.weak.as_ref(), self.weak_self.as_ref()) {
            row = row
                .child(div().ml_auto().child(copy_comments_button(Some(review))))
                .child(div().child(options_menu(
                    root,
                    review,
                    settings.tests,
                    settings.mode,
                    settings.wrap,
                )));
        }
        row.into_any_element()
    }

    /// The outdated banner: a warning strip between the header and the
    /// panes — the repository moved under the session since the split
    /// ran, so the diff on screen is outdated. The re-split button runs
    /// the review flow again over the repository as it stands now; the
    /// strip stays until that click or the page's end.
    fn outdated_banner(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let (label, note) = match &self.target {
            ReviewTarget::Branch { .. } => (
                "Re-split branch",
                "The repository changed since this branch was split — the diff on screen is outdated.",
            ),
            ReviewTarget::WorkingTree => (
                "Re-split changes",
                "The repository changed since these changes were split — the diff on screen is outdated.",
            ),
        };
        // The handler outlives the render — own the handle.
        let weak = self.weak_self.clone();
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
            .child(
                Button::new("resplit-outdated")
                    .warning()
                    .small()
                    .icon(IconName::RefreshCw)
                    .label(label)
                    .tooltip("Run the split again over the repository as it stands now")
                    .on_click(move |_, _, cx| {
                        entity::with_weak(weak.as_ref(), cx, Self::resplit);
                    }),
            )
            .into_any_element()
    }
}

/// The name the review goes by before its result names it: the branch,
/// or the working tree.
fn source_label(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::Branch { branch } => branch.clone(),
        ReviewTarget::WorkingTree => "uncommitted changes".to_owned(),
    }
}

/// The header's "Reviewing …" title: the source alone while the review
/// runs, the full breadcrumb — source against its comparison — once the
/// result names it.
fn reviewing_title(
    target: &ReviewTarget,
    description: Option<&crate::worker::ReviewDescription>,
) -> String {
    let (source, comparison) = description.map_or_else(
        || (source_label(target), None),
        |description| (description.source.clone(), description.comparison.clone()),
    );
    match comparison {
        // A branch review weighs against its base: `feature → main @ 4a2f1c9`.
        Some(comparison) if matches!(target, ReviewTarget::Branch { .. }) => {
            format!("Reviewing {source} → {comparison}")
        }
        // The working tree sits on a branch: `uncommitted changes on main`.
        Some(comparison) => format!("Reviewing {source} on {comparison}"),
        None => format!("Reviewing {source}"),
    }
}

// ----------------------------------------------------------------------
// The sidebars
// ----------------------------------------------------------------------

/// A sidebar pane's static shape: which edge it rides, its width when
/// open, and the ids and labels its controls carry.
struct PaneSpec {
    left: bool,
    width: f32,
    id: &'static str,
    title: &'static str,
    header: &'static str,
    icons: (IconName, IconName),
}

const FILES_PANE: PaneSpec = PaneSpec {
    left: true,
    width: 18.,
    id: "files-toggle",
    title: "Files",
    header: "Files in this chunk",
    icons: (IconName::PanelLeftOpen, IconName::PanelLeftClose),
};

const CHUNKS_PANE: PaneSpec = PaneSpec {
    left: false,
    width: 20.,
    id: "chunks-toggle",
    title: "Chunks",
    header: "Review stack",
    icons: (IconName::PanelRightOpen, IconName::PanelRightClose),
};

impl ReviewScreen {
    /// The files sidebar: the current chunk's files.
    fn files_pane(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        side_pane(
            &FILES_PANE,
            self.files_collapsed,
            self.files_list.clone(),
            None,
            cx,
            pane_toggle(self.weak_self.clone(), Self::toggle_files_collapsed),
        )
    }

    /// The chunks sidebar: the review stack, with the re-generate control
    /// as its footer.
    fn chunks_pane(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let footer = regenerate_footer(self.weak_self.as_ref(), &self.target, cx);
        side_pane(
            &CHUNKS_PANE,
            self.chunks_collapsed,
            self.chunks_list.clone(),
            Some(footer),
            cx,
            pane_toggle(self.weak_self.clone(), Self::toggle_chunks_collapsed),
        )
    }
}

/// One collapsible sidebar pane: a toggle strip on top, the list below
/// when expanded, and — when the pane carries one — a footer strip at
/// the end of the list. Both sidebars are this, mirrored; collapsed the
/// pane shrinks to its toggle strip so it never occupies blank space.
fn side_pane<D: ListDelegate>(
    spec: &PaneSpec,
    collapsed: bool,
    list: Option<Entity<ListState<D>>>,
    footer: Option<gpui_kit::AnyElement>,
    cx: &gpui_kit::App,
    on_toggle: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::AnyElement {
    let (open, close) = (spec.icons.0.clone(), spec.icons.1.clone());
    let muted = cx.theme().muted_foreground;
    let mut pane = v_flex()
        .h_full()
        .flex_none()
        .border_color(cx.theme().border);
    pane = if spec.left {
        pane.border_r_1()
    } else {
        pane.border_l_1()
    };
    let mut pane = pane
        .when(!collapsed, |this| this.w(rems(spec.width)))
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .px_1()
                .py_1()
                .child(collapse_toggle(
                    spec.id,
                    if collapsed { open } else { close },
                    spec.title,
                    on_toggle,
                ))
                .when(!collapsed, |this| {
                    this.child(div().px_2().text_sm().text_color(muted).child(spec.header))
                }),
        );

    if !collapsed && let Some(list) = list {
        pane = pane.child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(List::new(&list)),
        );
    }
    if !collapsed && let Some(footer) = footer {
        pane = pane.child(footer);
    }
    pane.into_any_element()
}

/// A sidebar toggle handler: upgrade the screen handle and run `f`.
fn pane_toggle(
    weak: Option<WeakEntity<ReviewScreen>>,
    f: fn(&mut ReviewScreen, &mut Context<ReviewScreen>),
) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static {
    move |_, _, cx| {
        entity::with_weak(weak.as_ref(), cx, f);
    }
}

/// The pane's collapse/expand button: hides the list completely.
fn collapse_toggle(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(tooltip)
        .on_click(on_click)
}

/// The chunks pane's footer: the re-generate control at the end of the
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
/// which runs the same submit.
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
    };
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

        // A failed dispatch: the message with a retry — a failure must
        // never read as "no changes to review".
        if let Some(error) = self.failed.as_deref() {
            return pane.child(self.failed_pane(error, cx)).into_any_element();
        }

        let (chunk_count, visible_count) = self.chunk_counts(cx);
        if chunk_count == 0 {
            let description = match &self.target {
                ReviewTarget::Branch { .. } => {
                    "This branch has no diff against its branching point."
                }
                ReviewTarget::WorkingTree => "There are no uncommitted changes to review.",
            };
            return pane
                .child(empty_state("No changes to review", description))
                .into_any_element();
        }
        // The Tests filter hides every chunk — nothing of the diff to show.
        if visible_count == 0 {
            return pane
                .child(empty_state(
                    "No chunks to review",
                    "Every chunk is hidden by the current Tests filter.",
                ))
                .into_any_element();
        }

        // The detail cards and the comment annotations: snapshotted once,
        // owned by the element tree below; each closure keeps its own
        // owned handle on the snapshots it renders from.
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
                            move |hit, event, window, cx| {
                                peek::symbol_click(weak.as_ref(), hit, event, window, cx)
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
                                draft_at.as_ref(),
                                draft_input.as_ref(),
                                weak_comment.as_ref(),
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

    /// The loading state: the spinner, the split's latest progress
    /// line, and the way out — CANCEL fires the dispatch's cancel
    /// token and pops the page home; ESC takes the same trip.
    fn loading_view(&self, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let loading_line = split_status_line(self.last_event.as_ref())
            .unwrap_or_else(|| format!("Splitting {}…", source_label(&self.target)));
        // The handler outlives the render — own the handle.
        let weak_cancel = self.weak_self.clone();
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                centered()
                    .child(Spinner::new())
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(loading_line),
                    )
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

/// The loading line a split event reads as: the stage's label, a counted
/// tick, or the note verbatim. `None` before the first event of the
/// dispatch arrives — the caller falls back to its own text until then.
fn split_status_line(event: Option<&SplitEvent>) -> Option<String> {
    match event {
        None => None,
        Some(SplitEvent::GettingDiff) => Some("Getting the diff…".to_owned()),
        Some(SplitEvent::ParsingDiff) => Some("Parsing the diff…".to_owned()),
        Some(SplitEvent::LSPServerStarted { server, .. }) => Some(format!("{server} started")),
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

/// A comment's annotation id: it names the whole range so the Diff's ids
/// stay unique — and it is the comment's identity everywhere downstream:
/// the card and the composer find their comment by this id, never by the
/// shared anchor line alone.
fn comment_id(path: &str, side: DiffSide, start: usize, end: usize) -> String {
    format!("comment-{}-{}-{start}-{end}", path, side_name(side))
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
fn render_annotation_content(
    annotation: &DiffAnnotation,
    details: &HashMap<String, FileDetails>,
    comments: &Rc<Vec<DiffComment>>,
    draft_at: Option<&DraftAt>,
    draft_input: Option<&Entity<TextareaState>>,
    weak: Option<&WeakEntity<ReviewScreen>>,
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
                || render_comment_card(&id, comments, weak),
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
/// their actions.
fn render_comment_card(
    annotation_id: &str,
    comments: &Rc<Vec<DiffComment>>,
    weak: Option<&WeakEntity<ReviewScreen>>,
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
    h_flex()
        .debug_selector(|| "comment-card".to_owned())
        .items_start()
        .gap_2()
        // A press here must not start a line selection — the controls
        // own their presses.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(div().flex_1().min_w_0().text_sm().child(text))
        .child(edit)
        .child(delete)
        .into_any_element()
}

/// The header's copy-all control: every comment of the split to the
/// clipboard, each with its position — path, line and side over the
/// comment's lines.
fn copy_comments_button(weak: Option<&WeakEntity<ReviewScreen>>) -> Button {
    let weak = weak.cloned();
    Button::new("copy-comments")
        .ghost()
        .small()
        .label("Copy comments")
        .tooltip("Copy all comments with their positions")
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
                let count = screen.comments.len();
                cx.write_to_clipboard(ClipboardItem::new_string(screen.all_comments_clipboard()));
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

    /// The details of the single file `patch` describes.
    fn details_of(patch: &str) -> FileDetails {
        let files = DiffFile::parse(patch).expect("the patch parses");
        assert_eq!(files.len(), 1, "the patch describes one file");
        FileDetails::from_diff_file(&files[0])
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
        // The id spells the whole range...
        assert_eq!(
            comment_id("f.txt", DiffSide::Modified, 8, 10),
            "comment-f.txt-modified-8-10"
        );
        // ...and the annotation's id round-trips through it exactly, so
        // the card's by-id lookup matches the annotation that rendered.
        let annotation = comment_annotation("f.txt", DiffSide::Modified, 8, 10);
        assert_eq!(
            annotation.id().to_string(),
            comment_id("f.txt", DiffSide::Modified, 8, 10)
        );
    }
}
