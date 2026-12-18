//! The Review view (§5.2, §6.4): files sidebar (left, collapsible), the
//! diff (center), chunks sidebar (right, collapsible). The diff owns its
//! scrolling — never nest it in another scroll region. The screen's state
//! and behavior live on [`ReviewScreen`](crate::screens::review::ReviewScreen);
//! this file draws it.

use std::{cell::Cell, collections::HashMap, rc::Rc};

use gpui_kit::{
    ClipboardItem, Context, Entity, Focusable as _, MouseButton, WeakEntity, Window,
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, WindowExt as _,
        button::Button,
        button::ButtonVariants as _,
        dialog::DialogButtonProps,
        dialog::DialogFooter,
        dialog::DialogId,
        diff::{
            Diff, DiffAnnotation, DiffChangeIndicator, DiffFile, DiffFileStatus, DiffLinePosition,
            DiffLineRange, DiffSide, DiffState,
        },
        empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
        h_flex,
        input::{Input, InputState, Textarea, TextareaState},
        list::{List, ListDelegate, ListItem, ListState},
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::{
    entity,
    screens::review::{DiffComment, ReviewScreen, SaveComment, side_name},
    settings::{DiffModePref, TestsFilter},
    ui::menu::options_menu,
    worker::{ReviewDescription, ReviewTarget},
};
use rediff_core::{SplitEvent, SplitStage};

/// The loading line a split event reads as (§ progress): the stage's
/// label, a counted tick, or the note verbatim. `None` before the first
/// event of the dispatch arrives — the callers fall back to their own
/// text until then.
fn split_status_line(event: Option<&SplitEvent>) -> Option<String> {
    match event {
        None => None,
        Some(SplitEvent::Stage(stage)) => Some(stage.label().to_owned()),
        Some(SplitEvent::Item { stage, done, total }) => Some(match stage {
            SplitStage::Analyzing => format!("Analyzing files {done}/{total}"),
            other => format!("{} {done}/{total}", other.label()),
        }),
        Some(SplitEvent::Note(note)) => Some(note.clone()),
    }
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

/// What a file's detail card reveals beyond the default header (§6.4):
/// the facts the parsed patch carries that the header does not show —
/// the untruncated path, the detected language, the binary flag and
/// Git's extended headers (file modes, similarity, rename sources).
/// Snapshotted at render time from the parsed files: the Diff's
/// header/annotation callbacks receive `App` — never this screen's
/// context — and must not read the diff state during render.
pub struct FileDetails {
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
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.select_chunk(ix.row, cx);
                    });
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
    pub const fn new(weak: Option<WeakEntity<ReviewScreen>>, files: Vec<FileRow>) -> Self {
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
                        .child(div().flex_none().text_sm().text_color(muted).child(stats)),
                )
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.scroll_to_file(&path, cx);
                    });
                }),
        )
    }
}

pub fn render(screen: &ReviewScreen, cx: &Context<ReviewScreen>) -> gpui_kit::AnyElement {
    // The diff-view settings live in the global UI settings — written by
    // the Settings screen and by this page's Options menu alike. The
    // snapshot feeds the Diff element and the Options menu's checkmarks.
    let (highlight, tests_filter, view_mode, wrap) =
        entity::read_weak(screen.weak.as_ref(), cx, |root| {
            let ui = &root.settings.read(cx).ui;
            (ui.syntax_highlight, ui.tests_filter, ui.diff_mode, ui.wrap)
        })
        .unwrap_or((true, TestsFilter::With, DiffModePref::Unified, false));
    let weak_review = screen.weak_self.clone();

    // Snapshot everything the panes need: the panes take owned data so no
    // borrow of the screen outlives the header that reads it.
    let target = screen.target.clone();
    let description = screen.description.clone();
    let loading = screen.loading;
    let files_collapsed = screen.files_collapsed;
    let chunks_collapsed = screen.chunks_collapsed;
    let files_list = screen.files_list.clone();
    let chunks_list = screen.chunks_list.clone();
    let diff_state = screen.diff_state.clone();
    let (chunk_count, visible_count) = screen.chunk_counts(cx);
    let muted = cx.theme().muted_foreground;
    // While a file's contents are revealed they replace the chunk diff in
    // the retained state, and the header's actions switch to the way back.
    let revealed = screen.revealed_file.clone();
    // The copy control's "Copied" tooltip (§6.4): the file flagged as
    // copied reads it until the screen's timer clears the flag.
    let copied = screen.copied_file.clone();
    // The loading line the split's progress reports (§ progress): the
    // header and the center pane read the same one.
    let split_line = split_status_line(screen.last_event.as_ref());
    // The chunks pane's footer: the re-generate control at the end of
    // the chunk list.
    let chunks_footer = regenerate_footer(weak_review.as_ref(), &target, cx);

    // The detail cards and their annotations (§6.4): snapshotted once,
    // owned by the render below.
    let (details, mut annotations) = detail_cards(screen, cx);
    // The session's comments ride the diff as line annotations (§6.4),
    // and the open composer's position and box travel with them.
    let (comments, comment_annotations) = comment_snapshot(screen);
    annotations.extend(comment_annotations);
    let (draft_at, draft_input) = draft_snapshot(screen);

    v_flex()
        .size_full()
        .child(header(
            &target,
            description.as_ref(),
            weak_review.as_ref(),
            tests_filter,
            view_mode,
            wrap,
        ))
        // The outdated banner (§ watcher): the repository moved under
        // the session since the split ran — it stands between the
        // header and the panes until the reviewer re-splits or leaves.
        .when(screen.outdated, |this| {
            this.child(outdated_banner(weak_review.as_ref(), &target, cx))
        })
        .child(
            // `h_flex` centers its children across the cross axis (gpui-base),
            // so every pane carries an explicit `h_full` to fill the row —
            // without it each collapses to header height, centered.
            h_flex()
                .flex_1()
                .min_h_0()
                // The sidebars wait for the split: while it runs the diff
                // pane owns the whole width, and each pane appears with
                // the stack it describes.
                .when(!loading, |this| {
                    this.child(side_pane(
                        files_collapsed,
                        true,
                        18.,
                        "files-toggle",
                        "Files",
                        "Files in this chunk",
                        (IconName::PanelLeftOpen, IconName::PanelLeftClose),
                        files_list,
                        None,
                        cx,
                        pane_toggle(weak_review.clone(), ReviewScreen::toggle_files_collapsed),
                    ))
                })
                .child(center_pane(
                    loading,
                    &target,
                    chunk_count,
                    visible_count,
                    &diff_state,
                    highlight,
                    wrap,
                    muted,
                    annotations,
                    details,
                    revealed,
                    copied,
                    comments,
                    draft_at,
                    draft_input,
                    weak_review.clone(),
                    split_line.as_deref(),
                ))
                .when(!loading, |this| {
                    this.child(side_pane(
                        chunks_collapsed,
                        false,
                        20.,
                        "chunks-toggle",
                        "Chunks",
                        "Review stack",
                        (IconName::PanelRightOpen, IconName::PanelRightClose),
                        chunks_list,
                        Some(chunks_footer),
                        cx,
                        pane_toggle(weak_review, ReviewScreen::toggle_chunks_collapsed),
                    ))
                }),
        )
        .into_any_element()
}

/// The detail cards (§6.4): one per expanded file, rendered below the
/// file's header. The Diff callbacks see `App` — never this screen's
/// context — and must not read the diff state during render, so every
/// card's facts are snapshotted here and the closures capture the
/// snapshot; the toggle state itself lives on the screen.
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

/// The comment store's lookup shape (§6.4): diff position → text.
/// A comment range's position (§6.4): path, side and the covered lines.
type DraftAt = (String, DiffSide, usize, usize);

/// The open composer's position and box (§6.4): the render callback
/// draws the box at its position and nowhere else.
fn draft_snapshot(screen: &ReviewScreen) -> (Option<DraftAt>, Option<Entity<TextareaState>>) {
    (
        screen
            .draft
            .as_ref()
            .map(|draft| (draft.path.clone(), draft.side, draft.start, draft.end)),
        screen.draft.as_ref().map(|draft| draft.input.clone()),
    )
}

/// A comment's annotation id (§6.4): it names the whole range so the
/// Diff's ids stay unique — and it is the comment's identity everywhere
/// downstream: the card and the composer find their comment by this id,
/// never by the shared anchor line alone.
fn comment_id(path: &str, side: DiffSide, start: usize, end: usize) -> String {
    format!("comment-{}-{}-{start}-{end}", path, side_name(side))
}

/// One comment's line annotation (§6.4): the id names the whole range,
/// and the position anchors at the range's last line — the card and the
/// composer ride beneath it.
fn comment_annotation(path: &str, side: DiffSide, start: usize, end: usize) -> DiffAnnotation {
    DiffAnnotation::line(
        comment_id(path, side, start, end),
        DiffLinePosition::new(path, side, end),
    )
}

/// The session's comments as the Diff consumes them (§6.4): the store
/// snapshot the cards read their text and controls from, and one line
/// annotation per comment — every comment is supplied, and the ones
/// whose lines the installed view carries render beneath their line, so
/// the chunks that show the file share them.
fn comment_snapshot(screen: &ReviewScreen) -> (Rc<Vec<DiffComment>>, Vec<DiffAnnotation>) {
    // The draft's range owns its annotation while it stands — the
    // composer replaces the card there.
    let draft = screen.draft.as_ref();
    let under_draft = |comment: &DiffComment| {
        draft.is_some_and(|draft| {
            draft.path == comment.path
                && draft.side == comment.side
                && draft.start == comment.start
                && draft.end == comment.end
        })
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

/// The name the review goes by before its result names it (§6.4): the
/// branch, or the working tree.
fn source_label(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::Branch { branch } => branch.clone(),
        ReviewTarget::WorkingTree => "uncommitted changes".to_owned(),
    }
}

/// The header's "Reviewing …" title (§6.4): the source alone while the
/// review runs, the full breadcrumb — source against its comparison —
/// once the result names it.
fn reviewing_title(target: &ReviewTarget, description: Option<&ReviewDescription>) -> String {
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

/// The header row: back to the picker + what is being reviewed, with
/// the Options menu right-aligned — directly above the review stack
/// sidebar.
#[allow(clippy::too_many_arguments)]
fn header(
    target: &ReviewTarget,
    description: Option<&ReviewDescription>,
    weak_review: Option<&WeakEntity<ReviewScreen>>,
    tests_filter: TestsFilter,
    view_mode: DiffModePref,
    wrap: bool,
) -> gpui_kit::AnyElement {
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
                .child(reviewing_title(target, description)),
        )
        .when_some(weak_review, |this, weak| {
            // The copy-all control rides beside the Options menu (§6.4).
            this.child(div().ml_auto().child(copy_comments_button(Some(weak))))
                .child(div().child(options_menu(weak, tests_filter, view_mode, wrap)))
        })
        .into_any_element()
}

/// The outdated banner (§ watcher): a warning strip between the header
/// and the panes — the repository moved under the session since the
/// split ran, so the diff on screen is outdated. The re-split button
/// runs the review flow again over the repository as it stands now; the
/// strip stays until that click or the page's end.
fn outdated_banner(
    weak: Option<&WeakEntity<ReviewScreen>>,
    target: &ReviewTarget,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let (label, note) = match target {
        ReviewTarget::Branch { .. } => (
            "Re-split branch",
            "The repository changed since this branch was split — the diff on screen is outdated.",
        ),
        ReviewTarget::WorkingTree => (
            "Re-split changes",
            "The repository changed since these changes were split — the diff on screen is outdated.",
        ),
    };
    // The handler outlives the render — own the handle, like every other
    // control here.
    let weak = weak.cloned();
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
                    entity::with_weak(weak.as_ref(), cx, ReviewScreen::resplit);
                }),
        )
        .into_any_element()
}

/// One collapsible sidebar pane (§5.2): a toggle strip on top, the list
/// below when expanded, and — when the pane carries one — a footer strip
/// at the end of the list. Both sidebars are this, mirrored; collapsed
/// the pane shrinks to its toggle strip so it never occupies blank space.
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
    footer: Option<gpui_kit::AnyElement>,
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
    let mut pane = pane.when(!collapsed, |this| this.w(rems(width))).child(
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

/// The chunks pane's footer (§6.4): the re-generate control at the end
/// of the chunk list — the split runs again over the reviewed changes,
/// steered by an optional comment the dialog collects.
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

/// Open the re-generate dialog (§6.4). The comment input belongs to this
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
    // The dialog's wording follows what is being re-split (§6.4).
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

/// Center: loading spinner, empty states, or the diff itself. The diff
/// wraps long lines when the Options menu's `wrap` flag is on. Every file
/// header carries the detail toggle and the reveal control (§6.4): the
/// card below an expanded file's header is application content supplied
/// as a file annotation, and the reveal shows the file's whole contents
/// in place of the chunk diff — on a revealed file the same slot carries
/// the way back.
#[allow(clippy::too_many_arguments)]
fn center_pane(
    loading: bool,
    target: &ReviewTarget,
    chunk_count: usize,
    visible_count: usize,
    diff_state: &Entity<DiffState>,
    highlight: bool,
    wrap: bool,
    muted: gpui_kit::Hsla,
    annotations: Vec<DiffAnnotation>,
    details: Rc<HashMap<String, FileDetails>>,
    revealed: Option<String>,
    copied: Option<String>,
    comments: Rc<Vec<DiffComment>>,
    draft_at: Option<DraftAt>,
    draft_input: Option<Entity<TextareaState>>,
    weak_review: Option<WeakEntity<ReviewScreen>>,
    split_line: Option<&str>,
) -> gpui_kit::AnyElement {
    let pane = div().flex_1().min_w_0().h_full();
    if loading {
        let loading_line = split_line.map_or_else(
            || format!("Splitting {}…", source_label(target)),
            str::to_owned,
        );
        return pane
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(Spinner::new())
                    .child(div().text_color(muted).child(loading_line)),
            )
            .into_any_element();
    }

    if chunk_count == 0 {
        return pane
            .child(
                v_flex().size_full().items_center().justify_center().child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .title(EmptyTitle::new().child("No changes to review"))
                            .description(EmptyDescription::new().child(match target {
                                ReviewTarget::Branch { .. } => {
                                    "This branch has no diff against its branching point."
                                }
                                ReviewTarget::WorkingTree => {
                                    "There are no uncommitted changes to review."
                                }
                            })),
                    ),
                ),
            )
            .into_any_element();
    }

    // The Tests filter hides every chunk — nothing of the diff to show.
    if visible_count == 0 {
        return pane
            .child(
                v_flex().size_full().items_center().justify_center().child(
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

    // Each closure keeps its own handle on the snapshot: the card
    // renders below the header, the toggle rides the header's suffix
    // slot — a slot the pinned header repeats, so the control stays
    // reachable while a long file scrolls.
    let details_card = details.clone();
    let details_toggle = details;
    // The copy control's handler reaches the screen through its own
    // owned weak handle, like the header's other controls.
    let weak_copy = weak_review.clone();
    // The comment cards' edit control reopens the dialog (§6.4).
    let weak_comment = weak_review.clone();
    pane.child(
        Diff::new(diff_state)
            .w_full()
            .h_full()
            .line_number(true)
            .syntax_highlight(highlight)
            .soft_wrap(wrap)
            .change_indicator(DiffChangeIndicator::Signs)
            .annotations(annotations)
            // The add button beside the hovered or selected lines starts
            // a comment (§6.4).
            .on_add_annotation(add_comment_handler(weak_review.clone()))
            // The copy control rides the slot immediately after the path,
            // so it sits next to the file name in both the header and the
            // pinned copy.
            .render_header_title_suffix(move |file, _, cx| {
                copy_path_button(file, copied.as_deref(), weak_copy.as_ref(), cx)
            })
            // File annotations render their detail card; comment
            // annotations render their card — or the open composer's
            // box — beneath the line (§6.4).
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

/// The header's action slot (§6.4): the detail toggle, plus — while the
/// chunk's diff shows — the control revealing the file unfolded. On a
/// revealed file the slot carries only the way back to the diff.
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

/// The copy control next to a file header's path (§6.4): the file's path
/// on the clipboard. A click writes it and — while the screen's copy
/// flag stands — a "Copied" bubble in the tooltip's own styling rides
/// beside the button; the flag clears itself after a moment. The
/// resting hint stays the hover tooltip: a press dismisses that until
/// the pointer leaves the button, so the click's feedback cannot be
/// the tooltip itself. The header renders per file — and again in the
/// pinned copy — so the handler owns the text it copies, one click at
/// a time.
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

/// The "Copied" confirmation (§6.4): the tooltip's own styling —
/// popover wash, border, radius — shrunk to the word. It rides beside
/// the copy button while the screen's copy flag stands.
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

/// The header's detail toggle (§6.4): opens or closes the file's detail
/// card below the header. The screen tracks which files are open; the
/// card's content is built from the snapshot at render time.
fn file_details_toggle(
    file: &DiffFile,
    details: &HashMap<String, FileDetails>,
    weak: Option<&WeakEntity<ReviewScreen>>,
) -> Button {
    let path = file.path().to_string();
    let open = details.contains_key(path.as_str());
    // The handler outlives the render — it reaches the screen through
    // its own owned weak handle, like every other row control here.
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

/// The header's reveal control (§6.4): the file unfolded in place of the
/// folded diff — its whole diff against the review's ref, carried by the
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

/// The revealed file's way back to the chunk's diff (§6.4).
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

/// The comment's coordinates from a selection range (§6.4): a range on
/// one side stands as it is; a range spanning both sides — a drag that
/// crossed the change — comments the line the gesture ended on. The end
/// rides on `end_side` while the anchor side's start means nothing on
/// that side, so a spanning range covers that one line: the cursor's.
fn comment_range(range: &DiffLineRange) -> (DiffSide, usize, usize) {
    let side = range.end_side();
    if range.side() == side {
        (side, range.start(), range.end())
    } else {
        (side, range.end(), range.end())
    }
}

/// The add button's handler (§6.4): open the inline composer at the
/// range the reviewer pointed at — the selection when the line is part
/// of it, the line alone otherwise. The box rides beneath that line.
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

/// The render callback's dispatch (§6.4): file annotations carry the
/// detail card; line annotations carry the open composer's box at the
/// draft's own annotation and the saved comment's card at the comment
/// its id names — the id carries the whole range, so two comments
/// ending on one line never cross wires.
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

/// The inline composer beneath the line being commented (§6.4): the
/// rich box plus its controls — a comment is written where it sits,
/// never in a popup. Save writes the store, Cancel discards the draft.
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
        // The box's context carries the Ctrl+Enter save binding (§6.4),
        // and the binding's handler lives here — local to the comment,
        // not at the app's root.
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

/// The comment card beneath an annotated line (§6.4): the comment's
/// text with the edit and delete controls — controls inside annotation
/// content own their actions.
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

/// The header's copy-all control (§6.4): every comment of the split to
/// the clipboard, each with its position — path, line and side over the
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
                    crate::app::toast_info(screen.weak.as_ref(), "No comments yet", cx);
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
                crate::app::toast_success(screen.weak.as_ref(), message, cx);
            });
        })
}

/// The detail card below a file's header (§6.4): the facts the parsed
/// patch carries that the default header does not show. Supplied to the
/// Diff as a file annotation — the snapshot lookup is by the annotation's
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
