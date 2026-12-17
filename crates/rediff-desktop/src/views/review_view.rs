//! The Review view (§5.2, §6.4): files sidebar (left, collapsible), the
//! diff (center), chunks sidebar (right, collapsible). The diff owns its
//! scrolling — never nest it in another scroll region. The screen's state
//! and behavior live on [`ReviewScreen`](crate::screens::review::ReviewScreen);
//! this file draws it.

use gpui_kit::{
    Context, Entity, WeakEntity, Window, div, prelude::*, rems,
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

use crate::{
    entity,
    screens::review::ReviewScreen,
    settings::{DiffModePref, TestsFilter},
    ui::menu::options_menu,
};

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
    weak: Option<WeakEntity<ReviewScreen>>,
    titles: Vec<String>,
    pub selected: usize,
}

impl ChunkListDelegate {
    pub const fn new(
        weak: Option<WeakEntity<ReviewScreen>>,
        titles: Vec<String>,
        selected: usize,
    ) -> Self {
        Self {
            weak,
            titles,
            selected,
        }
    }

    /// Swap the row set in place — the list entity is retained across
    /// Tests filter changes (replacing it never reliably re-binds the
    /// pane's List element, the same lesson the files sidebar is built
    /// on), so the rows change through mutation + notify.
    pub fn set_titles(&mut self, titles: Vec<String>) {
        self.titles = titles;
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
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| screen.select_chunk(ix.row, cx));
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
    weak: Option<WeakEntity<ReviewScreen>>,
    files: Vec<FileRow>,
}

impl FileListDelegate {
    pub const fn new(
        weak: Option<WeakEntity<ReviewScreen>>,
        files: Vec<FileRow>,
    ) -> Self {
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
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| screen.scroll_to_file(&path, cx));
                }),
        )
    }
}

pub fn render(
    screen: &ReviewScreen,
    cx: &Context<ReviewScreen>,
) -> gpui_kit::AnyElement {
    // The diff-view settings live in the global UI settings — written by
    // the Settings screen and by this page's Options menu alike. The
    // snapshot feeds the Diff element and the Options menu's checkmarks.
    let (highlight, tests_filter, view_mode, wrap) = entity::read_weak(
        screen.weak.as_ref(),
        cx,
        |root| {
            let ui = &root.settings.read(cx).ui;
            (
                ui.syntax_highlight,
                ui.tests_filter,
                ui.diff_mode,
                ui.wrap,
            )
        },
    )
    .unwrap_or((true, TestsFilter::With, DiffModePref::Unified, false));
    let weak_review = screen.weak_self.clone();

    // Snapshot everything the panes need: the panes take owned data so no
    // borrow of the screen outlives the header that reads it.
    let branch = screen.branch.clone();
    let loading = screen.loading;
    let files_collapsed = screen.files_collapsed;
    let chunks_collapsed = screen.chunks_collapsed;
    let files_list = screen.files_list.clone();
    let chunks_list = screen.chunks_list.clone();
    let diff_state = screen.diff_state.clone();
    let (chunk_count, visible_count) = screen.chunk_counts(cx);
    let muted = cx.theme().muted_foreground;

    v_flex()
        .size_full()
        .child(header(
            &branch,
            loading,
            cx,
            weak_review.as_ref(),
            tests_filter,
            view_mode,
            wrap,
        ))
        .child(
            // `h_flex` centers its children across the cross axis (gpui-base),
            // so every pane carries an explicit `h_full` to fill the row —
            // without it each collapses to header height, centered.
            h_flex()
                .flex_1()
                .min_h_0()
                .child(side_pane(
                    files_collapsed,
                    true,
                    18.,
                    "files-toggle",
                    "Files",
                    "Files in this chunk",
                    (IconName::PanelLeftOpen, IconName::PanelLeftClose),
                    files_list,
                    cx,
                    pane_toggle(weak_review.clone(), ReviewScreen::toggle_files_collapsed),
                ))
                .child(center_pane(
                    loading,
                    &branch,
                    chunk_count,
                    visible_count,
                    &diff_state,
                    highlight,
                    wrap,
                    muted,
                ))
                .child(side_pane(
                    chunks_collapsed,
                    false,
                    20.,
                    "chunks-toggle",
                    "Chunks",
                    "Review stack",
                    (IconName::PanelRightOpen, IconName::PanelRightClose),
                    chunks_list,
                    cx,
                    pane_toggle(weak_review, ReviewScreen::toggle_chunks_collapsed),
                )),
        )
        .into_any_element()
}

/// The header row: back to the branch list + what is being reviewed, with
/// the Options menu right-aligned — directly above the review stack
/// sidebar.
fn header(
    branch: &str,
    loading: bool,
    cx: &Context<ReviewScreen>,
    weak_review: Option<&WeakEntity<ReviewScreen>>,
    tests_filter: TestsFilter,
    view_mode: DiffModePref,
    wrap: bool,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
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
                .on_click({
                    // The handler outlives the render — own the handle.
                    let weak_review = weak_review.cloned();
                    move |_, _, cx| {
                        entity::with_weak(weak_review.as_ref(), cx, ReviewScreen::go_back);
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
        })
        .when_some(weak_review, |this, weak| {
            this.child(
                div()
                    .ml_auto()
                    .child(options_menu(weak, tests_filter, view_mode, wrap)),
            )
        })
        .into_any_element()
}

/// One collapsible sidebar pane (§5.2): a toggle strip on top, the list
/// below when expanded. Both sidebars are this, mirrored; collapsed the
/// pane shrinks to its toggle strip so it never occupies blank space.
#[allow(clippy::too_many_arguments)]
fn side_pane<D: ListDelegate>(
    collapsed: bool,
    left: bool,
    width: f32,
    id: &'static str,
    title: &'static str,
    header: &'static str,
    icons: (IconName, IconName),
    list: Option<Entity<ListState<D>>>,
    cx: &gpui_kit::App,
    on_toggle: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::AnyElement {
    let (open, close) = icons;
    let muted = cx.theme().muted_foreground;
    let mut pane = v_flex()
        .h_full()
        .flex_none()
        .border_color(cx.theme().border);
    pane = if left {
        pane.border_r_1()
    } else {
        pane.border_l_1()
    };
    let mut pane = pane
        .when(!collapsed, |this| this.w(rems(width)))
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .px_1()
                .py_1()
                .child(collapse_toggle(
                    id,
                    if collapsed { open } else { close },
                    title,
                    on_toggle,
                ))
                .when(!collapsed, |this| {
                    this.child(div().px_2().text_sm().text_color(muted).child(header))
                }),
        );

    if !collapsed && let Some(list) = list {
        pane = pane
            .child(div().flex_1().min_h_0().overflow_hidden().child(List::new(&list)));
    }
    pane.into_any_element()
}

/// Center: loading spinner, empty states, or the diff itself. The diff
/// wraps long lines when the Options menu's `wrap` flag is on.
#[allow(clippy::too_many_arguments)]
fn center_pane(
    loading: bool,
    branch: &str,
    chunk_count: usize,
    visible_count: usize,
    diff_state: &Entity<DiffState>,
    highlight: bool,
    wrap: bool,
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

    // The Tests filter hides every chunk — nothing of the diff to show.
    if visible_count == 0 {
        return pane
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .child(
                        Empty::new().header(
                            EmptyHeader::new()
                                .title(EmptyTitle::new().child("No chunks to review"))
                                .description(
                                    EmptyDescription::new()
                                        .child("Every chunk is hidden by the current Tests filter."),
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
            .soft_wrap(wrap)
            .change_indicator(DiffChangeIndicator::Signs),
    )
    .into_any_element()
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