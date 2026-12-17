//! The Review view (§5.2, §6.4): files sidebar (left, collapsible), the
//! diff (center), chunks sidebar (right, collapsible). The diff owns its
//! scrolling — never nest it in another scroll region.

use gpui_kit::{
    Context, Entity, Subscription, WeakEntity, Window, div, prelude::*, rems,
    component::{
        ActiveTheme as _, IconName, IndexPath, Sizable as _, button::Button,
        button::ButtonVariants as _,
        diff::{Diff, DiffChangeIndicator, DiffFile, DiffFileStatus, DiffState},
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        list::{List, ListDelegate, ListState, ListItem},
        spinner::Spinner,
        v_flex,
    },
};
use rediff_core::Iteration;

use crate::app::RediffApp;

/// The review screen's state: one retained [`DiffState`], the two sidebars,
/// and the selection.
pub struct ReviewState {
    pub branch: String,
    pub loading: bool,
    pub iteration: Option<Iteration>,
    pub selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    pub last_installed_chunk: usize,
    pub diff_state: Entity<DiffState>,
    pub chunks_list: Option<Entity<ListState<ChunkListDelegate>>>,
    pub files_list: Option<Entity<ListState<FileListDelegate>>>,
    pub files_collapsed: bool,
    pub chunks_collapsed: bool,
    /// Subscriptions to the sidebar lists; replaced with the lists.
    pub chunk_sub: Option<Subscription>,
    pub files_sub: Option<Subscription>,
}

/// One file row of the current chunk.
pub struct FileRow {
    pub path: String,
    pub status: DiffFileStatus,
    pub additions: usize,
    pub deletions: usize,
}

impl FileRow {
    pub fn from_diff_file(file: &DiffFile) -> Self {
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

/// The chunks sidebar's delegate: stack order, position number + title.
pub struct ChunkListDelegate {
    weak: Option<WeakEntity<RediffApp>>,
    titles: Vec<String>,
    pub selected: usize,
}

impl ChunkListDelegate {
    pub const fn new(weak: Option<WeakEntity<RediffApp>>, titles: Vec<String>, selected: usize) -> Self {
        Self {
            weak,
            titles,
            selected,
        }
    }
}

impl ListDelegate for ChunkListDelegate {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _cx: &gpui_kit::App) -> usize {
        self.titles.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let title = self.titles.get(ix.row)?.clone();
        let selected = self.selected == ix.row;
        let weak = self.weak.clone();
        let muted = cx.theme().muted_foreground;

        Some(
            ListItem::new(("chunk", ix.row))
                .h_8()
                .selected(selected)
                .accessibility_label(format!("{}. {title}", ix.row + 1))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_sm()
                                .text_color(muted)
                                .child(format!("{}.", ix.row + 1)),
                        )
                        .child(div().text_ellipsis().child(title)),
                )
                .on_click(move |_, _, cx| {
                    if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                        app.update(cx, |app, cx| app.select_chunk(ix.row, cx));
                    }
                }),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        if let Some(ix) = ix {
            self.selected = ix.row;
        }
    }
}

/// The files sidebar's delegate: the current chunk's files — path, status,
/// ±counts (§6.4).
pub struct FileListDelegate {
    weak: Option<WeakEntity<RediffApp>>,
    files: Vec<FileRow>,
}

impl FileListDelegate {
    pub const fn new(weak: Option<WeakEntity<RediffApp>>, files: Vec<FileRow>) -> Self {
        Self { weak, files }
    }

    /// Swap the file set in place. The list entity is retained across
    /// chunk switches (replacing it never reliably re-bound the pane's
    /// List element), so the rows change through mutation + notify.
    pub fn set_files(&mut self, files: Vec<FileRow>) {
        self.files = files;
    }

    /// The file path at row `row`.
    pub fn path_at(&self, row: usize) -> Option<&str> {
        self.files.get(row).map(|file| file.path.as_str())
    }
}

impl ListDelegate for FileListDelegate {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _cx: &gpui_kit::App) -> usize {
        self.files.len()
    }

    fn set_selected_index(
        &mut self,
        _ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        // The files list is activate-only: clicking (or Enter) scrolls the
        // diff; there is no persistent selection to track.
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let file = self.files.get(ix.row)?;
        let path = file.path.clone();
        let symbol = file.symbol();
        let stats = format!("+{} −{}", file.additions, file.deletions);
        let weak = self.weak.clone();
        let muted = cx.theme().muted_foreground;

        Some(
            ListItem::new(("file", ix.row))
                .h_8()
                .accessibility_label(format!("{path} ({stats})"))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .gap_1()
                                .overflow_hidden()
                                .child(div().flex_none().text_sm().text_color(muted).child(symbol))
                                .child(div().text_ellipsis().child(path.clone())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_sm()
                                .text_color(muted)
                                .child(stats),
                        ),
                )
                .on_click(move |_, _, cx| {
                    if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                        app.update(cx, |app, cx| app.scroll_to_file(&path, cx));
                    }
                }),
        )
    }
}

pub fn render(app: &RediffApp, cx: &Context<RediffApp>) -> gpui_kit::AnyElement {
    let Some(review) = app.review.as_ref() else {
        return div().into_any_element();
    };

    // Snapshot everything the panes need: the panes take owned data so no
    // borrow of `app`/`review` outlives the header that reads them.
    let branch = review.branch.clone();
    let loading = review.loading;
    let files_collapsed = review.files_collapsed;
    let chunks_collapsed = review.chunks_collapsed;
    let files_list = review.files_list.clone();
    let chunks_list = review.chunks_list.clone();
    let diff_state = review.diff_state.clone();
    let chunk_count = review
        .iteration
        .as_ref()
        .map_or(0, |iteration| iteration.stack.len());
    let highlight = app.ui.syntax_highlight;
    let weak = app.weak.clone();
    let weak_back = weak.clone();
    let muted = cx.theme().muted_foreground;
    let border = cx.theme().border;

    v_flex()
        .size_full()
        // Header: back to the branch list + what is being reviewed.
        .child(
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
                        .tooltip("Back to branches")
                        .on_click(move |_, _, cx| {
                            if let Some(app) = weak_back.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                                app.update(cx, super::super::app::RediffApp::back_to_branches);
                            }
                        }),
                )
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child(format!("Reviewing {branch}")),
                )
                .when(loading, |this| {
                    this.child(Spinner::new().small()).child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("Splitting…"),
                    )
                }),
        )
        .child(
            // `h_flex` centers its children across the cross axis (gpui-base),
            // so every pane carries an explicit `h_full` to fill the row —
            // without it each collapses to header height, centered.
            h_flex()
                .flex_1()
                .min_h_0()
                .child(files_pane(
                    files_collapsed,
                    files_list,
                    weak.clone(),
                    muted,
                    border,
                ))
                .child(center_pane(
                    loading,
                    &branch,
                    chunk_count,
                    &diff_state,
                    highlight,
                    muted,
                ))
                .child(chunks_pane(chunks_collapsed, chunks_list, weak, muted, border)),
        )
        .into_any_element()
}

/// Left sidebar: the current chunk's files; clicking a row scrolls the diff
/// to that file's header. Collapsible via button, expanded by default.
#[allow(clippy::too_many_arguments)]
fn files_pane(
    collapsed: bool,
    list: Option<Entity<ListState<FileListDelegate>>>,
    weak: Option<WeakEntity<RediffApp>>,
    muted: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    let pane = v_flex()
        .h_full()
        .flex_none()
        .border_r_1()
        .border_color(border)
        // Collapsed the pane shrinks to its toggle strip; expanded it is a
        // full sidebar. A fixed width in both states would leave the
        // collapsed one occupying blank space.
        .when(!collapsed, |this| this.w(rems(18.)))
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .px_1()
                .py_1()
                .child(collapse_toggle(
                    "files-toggle",
                    if collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeftClose
                    },
                    "Files",
                    move |_, _, cx| {
                        if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                            app.update(cx, super::super::app::RediffApp::toggle_files_collapsed);
                        }
                    },
                ))
                .when(!collapsed, |this| {
                    this.child(
                        div()
                            .px_2()
                            .text_sm()
                            .text_color(muted)
                            .child("Files in this chunk"),
                    )
                }),
        );

    let pane = if collapsed {
        pane
    } else {
        match list {
            Some(list) => pane.child(div().flex_1().min_h_0().overflow_hidden().child(List::new(&list))),
            None => pane,
        }
    };
    pane.into_any_element()
}

/// Center: loading spinner, empty state, or the diff itself.
#[allow(clippy::too_many_arguments)]
fn center_pane(
    loading: bool,
    branch: &str,
    chunk_count: usize,
    diff_state: &Entity<DiffState>,
    highlight: bool,
    muted: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    let pane = div().flex_1().min_w_0().h_full();
    if loading {
        return pane
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(Spinner::new())
                    .child(
                        div()
                            .text_color(muted)
                            .child(format!("Splitting {branch}…")),
                    ),
            )
            .into_any_element();
    }

    if chunk_count == 0 {
        return pane
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .child(
                        Empty::new().header(
                            EmptyHeader::new()
                                .title(EmptyTitle::new().child("No changes to review"))
                                .description(
                                    EmptyDescription::new()
                                        .child("This branch has no diff against its branching point."),
                                ),
                        ),
                    ),
            )
            .into_any_element();
    }

    pane.child(
        Diff::new(diff_state)
            .w_full()
            .h_full()
            .line_number(true)
            .syntax_highlight(highlight)
            .change_indicator(DiffChangeIndicator::Signs),
    )
    .into_any_element()
}

/// Right sidebar: the review stack — chunk order + titles; first selected
/// by default. Collapsible.
#[allow(clippy::too_many_arguments)]
fn chunks_pane(
    collapsed: bool,
    list: Option<Entity<ListState<ChunkListDelegate>>>,
    weak: Option<WeakEntity<RediffApp>>,
    muted: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    let pane = v_flex()
        .h_full()
        .flex_none()
        .border_l_1()
        .border_color(border)
        // Collapsed: toggle strip only — see files_pane.
        .when(!collapsed, |this| this.w(rems(20.)))
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .px_1()
                .py_1()
                .child(collapse_toggle(
                    "chunks-toggle",
                    if collapsed {
                        IconName::PanelRightOpen
                    } else {
                        IconName::PanelRightClose
                    },
                    "Chunks",
                    move |_, _, cx| {
                        if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                            app.update(cx, super::super::app::RediffApp::toggle_chunks_collapsed);
                        }
                    },
                ))
                .when(!collapsed, |this| {
                    this.child(
                        div()
                            .px_2()
                            .text_sm()
                            .text_color(muted)
                            .child("Review stack"),
                    )
                }),
        );

    let pane = if collapsed {
        pane
    } else {
        match list {
            Some(list) => pane.child(div().flex_1().min_h_0().overflow_hidden().child(List::new(&list))),
            None => pane,
        }
    };
    pane.into_any_element()
}

/// The pane's collapse/expand button (§5.2): hides the list completely.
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