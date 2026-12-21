//! The review screen's two sidebar lists and their delegates: the chunks
//! list (stack order, position number + title) and the files list (path,
//! status, ±counts), plus the row data they render.

use gpui_kit::{
    Context, WeakEntity, Window,
    component::{
        ActiveTheme as _, IndexPath,
        diff::{DiffFile, DiffFileStatus},
        h_flex,
        list::{ListDelegate, ListItem, ListState},
    },
    div,
    prelude::*,
};

use super::ReviewScreen;
use crate::entity;

/// One file row of the current chunk.
pub(super) struct FileRow {
    pub path: String,
    pub status: DiffFileStatus,
    pub additions: usize,
    pub deletions: usize,
}

impl FileRow {
    pub(super) fn from_diff_file(file: &DiffFile) -> Self {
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
pub(super) struct ChunkListDelegate {
    weak: Option<WeakEntity<ReviewScreen>>,
    titles: Vec<String>,
    /// The highlighted row, or `None` when the Tests filter hides the
    /// selected chunk (it has no row to light up).
    selected: Option<usize>,
}

impl ChunkListDelegate {
    pub(super) const fn new(
        weak: Option<WeakEntity<ReviewScreen>>,
        titles: Vec<String>,
        selected: Option<usize>,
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
    pub(super) fn set_titles(&mut self, titles: Vec<String>) {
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
        let selected = self.selected == Some(ix.row);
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
        self.selected = ix.map(|ix| ix.row);
    }
}

/// The files sidebar's delegate: the current chunk's files — path,
/// status, ±counts.
pub(super) struct FileListDelegate {
    weak: Option<WeakEntity<ReviewScreen>>,
    files: Vec<FileRow>,
    /// The arrow-highlighted row; Enter on it (or a click) still scrolls
    /// the diff to the file.
    selected: Option<usize>,
}

impl FileListDelegate {
    pub(super) const fn new(weak: Option<WeakEntity<ReviewScreen>>, files: Vec<FileRow>) -> Self {
        Self {
            weak,
            files,
            selected: None,
        }
    }

    /// Swap the file set in place. The list entity is retained across
    /// chunk switches (replacing it never reliably re-bound the pane's
    /// List element), so the rows change through mutation + notify.
    pub(super) fn set_files(&mut self, files: Vec<FileRow>) {
        self.files = files;
    }

    /// The file path at row `row`.
    pub(super) fn path_at(&self, row: usize) -> Option<&str> {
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
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        // Arrow keys move the highlight (the ListState drives this); the
        // row activates — scrolls the diff to the file — on Enter or a
        // click, not on the highlight alone.
        self.selected = ix.map(|ix| ix.row);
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
        let selected = self.selected == Some(ix.row);
        let weak = self.weak.clone();
        let muted = cx.theme().muted_foreground;

        Some(
            ListItem::new(("file", ix.row))
                .h_8()
                .selected(selected)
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
