//! The chunk and file side of the review screen: installing a chunk's
//! diff into the retained state, the Tests filter over the chunk stack,
//! the two sidebar lists, and the per-file toggles (detail card, copy
//! feedback, reveal, pane collapse).

use std::time::Duration;

use gpui_kit::{
    AppContext as _, Context, WeakEntity,
    component::{
        IndexPath,
        diff::DiffFile,
        list::{ListEvent, ListState},
    },
};
use rediff_core::SplitChunk;

use crate::{app::Toast, chunk_display, entity, settings::TestsFilter};

use super::{
    ReviewScreen,
    delegates::{ChunkListDelegate, FileListDelegate, FileRow},
};

/// The viewer's context setting while a chunk's diff shows: unchanged
/// lines beyond it fold behind the disclosure buttons, which step twenty
/// lines at a time through the display patch's whole-file context. The
/// reveal clears folding; installing a chunk restores this.
const DIFF_CONTEXT_LINES: usize = 3;

/// How long the copy control's "Copied" bubble stays up: two seconds —
/// long enough to read, short enough to clear itself.
const COPIED_FEEDBACK: Duration = Duration::from_secs(2);

impl ReviewScreen {
    /// Parse the selected chunk's diff and install it into the retained
    /// [`DiffState`]; rebuild the files sidebar around it. Parse errors
    /// notify; the review stays.
    pub(super) fn install_chunk(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(chunk) = self
            .chunks
            .as_ref()
            .and_then(|chunks| chunks.get(self.selected_chunk))
        else {
            return false;
        };
        // The Tests filter slices the chunk's diff by hunk: `Without`
        // hides its test hunks, `Only` keeps just those. The core's
        // diffs already carry whole-file context, so the viewer's
        // fold disclosures reveal the entire file.
        let filter = self.tests_filter(cx);
        let chunk_diff = match filter {
            TestsFilter::With => chunk.diff.clone(),
            TestsFilter::Without => {
                chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, |id| {
                    !chunk.test_hunks.contains(&id)
                })
            }
            TestsFilter::Only => chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, |id| {
                chunk.test_hunks.contains(&id)
            }),
        };
        let diff_state = self.diff_state.clone();

        let files = match DiffFile::parse(&chunk_diff) {
            Ok(files) => files,
            Err(err) => {
                crate::app::toast(
                    self.weak.as_ref(),
                    Toast::Error,
                    format!("cannot render the diff: {err}"),
                    cx,
                );
                return false;
            }
        };
        // Installing a chunk always lands on the diff view: a revealed
        // file belongs to the chunk that was on screen when it opened,
        // and so does the spot a same-file jump marked — the new diff
        // carries no mark of its own yet.
        self.revealed_file = None;
        self.jump_highlight = None;
        // The style resolves against the chunk's own files: Dynamic reads
        // them, the explicit styles stand as they are. With the root
        // gone, the last applied mode stands.
        let pref = entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode);
        let mode = pref.map_or(self.diff_mode, |pref| {
            super::resolve_diff_style(pref, &files)
        });
        self.diff_mode = mode;
        diff_state.update(cx, |state, cx| {
            state.set_mode(mode, cx);
            // Back to folded context — the reveal showed the file
            // unfolded; `set_files` keeps the setting, so restore it.
            state.set_context_lines(Some(DIFF_CONTEXT_LINES), cx);
            state.set_files(files, cx);
        });
        self.last_installed_chunk = self.selected_chunk;
        // The open detail cards belong to the previous chunk's files;
        // `set_files` resets expansion for the same reason.
        self.expanded_files.clear();

        self.rebuild_files_list(cx);
        // The find bar's matches belong to the installed diff: rescan
        // under its standing query (the bar, if open, counts the new set).
        self.refresh_find(cx);
        true
    }

    /// (Re)build the chunk list: the chunks the Tests filter shows, in
    /// stack order — position number + title. The list entity is created
    /// once and its rows swapped in place afterwards: replacing the
    /// `ListState` never reliably re-binds the pane's List element (the
    /// lesson the files sidebar is built on), and in-place mutation is
    /// safe even from inside this very list's confirm events.
    /// The topbar search changed: refilter the chunk list by title.
    pub(super) fn on_search_changed(
        &mut self,
        input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
        cx: &mut Context<Self>,
    ) {
        self.chunk_query = input.read(cx).value().trim().to_lowercase();
        self.rebuild_chunks_list(cx);
        cx.notify();
    }

    pub(super) fn rebuild_chunks_list(&mut self, cx: &mut Context<Self>) {
        // Tests filter and the topbar query together decide the rows;
        // the delegate only ever sees this final set.
        let visible = self.searchable_chunk_indices(cx);
        let titles: Vec<String> = visible
            .iter()
            .filter_map(|&ix| self.chunks.as_ref()?.get(ix))
            .map(|chunk| chunk.title.clone())
            .collect();
        // The highlight is a row of the filtered list, not a stack index —
        // `None` when the Tests filter hides the selected chunk.
        let selected_row = visible
            .iter()
            .position(|&stack| stack == self.selected_chunk);

        if let Some(list) = self.chunks_list.clone() {
            // Rows swap in place; the ListState repaints from the delegate.
            list.update(cx, |list, cx| {
                list.delegate_mut().set_titles(titles);
                cx.notify();
            });
            self.set_chunks_selection(selected_row, cx);
            return;
        }

        let delegate = ChunkListDelegate::new(self.weak_self.clone(), titles, selected_row);
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            self.chunk_sub = Some(cx.subscribe(&list, |screen, _list, ev: &ListEvent, cx| {
                // Selection moves with arrow keys *and* clicks (Select),
                // Enter confirms (Confirm): both mean "review this
                // chunk", so both swap the diff and file list.
                match ev {
                    ListEvent::Confirm(ix) | ListEvent::Select(ix) => {
                        screen.select_chunk(ix.row, cx);
                    }
                    // ESC deselects; the reviewed chunk stays.
                    ListEvent::Cancel => {}
                }
            }));
            self.chunks_list = Some(list);
            // Highlight the chunk under review from the start.
            self.set_chunks_selection(selected_row, cx);
        }
    }

    /// Move the chunks sidebar's highlight to `stack`'s row; `None` drops
    /// the highlight — the Tests filter hides the selected chunk, so it
    /// has no row to light up. The List paints selection from its
    /// `selected_index` — it overrides each row's own `.selected` — so
    /// that is what must move; setting it needs a window, which the
    /// handle provides.
    fn set_chunks_selection(&self, row: Option<usize>, cx: &mut Context<Self>) {
        let Some(list) = self.chunks_list.clone() else {
            return;
        };
        let _ = self.window_handle.update(cx, move |_view, window, cx| {
            list.update(cx, |list, cx| {
                list.set_selected_index(row.map(IndexPath::new), window, cx);
                cx.notify();
            });
        });
    }

    /// (Re)build the files sidebar: the current chunk's parsed files. Row
    /// click scrolls the diff to the file's header.
    fn rebuild_files_list(&mut self, cx: &mut Context<Self>) {
        let files: Vec<FileRow> = self
            .diff_state
            .read(cx)
            .files()
            .iter()
            .map(FileRow::from_diff_file)
            .collect();
        // Mutate the retained list in place. Swapping the `ListState`
        // entity never reliably re-bound the pane's List element (the
        // sidebar froze on the first chunk's files while every other pane
        // updated), whereas delegate mutation + notify repaints — the same
        // mechanism that keeps the chunk highlight in step.
        if let Some(list) = self.files_list.clone() {
            list.update(cx, |list, cx| {
                list.delegate_mut().set_files(files);
                cx.notify();
            });
            // The rows are the new chunk's files: the arrow highlight
            // has no row to stay on.
            let _ = self.window_handle.update(cx, |_view, window, cx| {
                list.update(cx, |list, cx| {
                    list.set_selected_index(None, window, cx);
                    cx.notify();
                });
            });
            return;
        }
        let delegate = FileListDelegate::new(self.weak_self.clone(), files);
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            let sub = cx.subscribe(&list, |screen, _list, ev: &ListEvent, cx| {
                if let ListEvent::Confirm(ix) = ev
                    && let Some(path) = screen.file_path_at(ix.row, cx)
                {
                    screen.scroll_to_file(&path, cx);
                }
            });
            self.files_sub = Some(sub);
            self.files_list = Some(list);
        }
    }

    /// The file path at files-sidebar row `row`, if any.
    fn file_path_at(&self, row: usize, cx: &gpui_kit::App) -> Option<String> {
        self.files_list
            .as_ref()
            .and_then(|list| list.read(cx).delegate().path_at(row))
            .map(str::to_owned)
    }

    /// Select a chunks-sidebar row: map the row through the Tests filter
    /// to its stack index, then re-install that chunk's diff.
    pub(super) fn select_chunk(&mut self, row: usize, cx: &mut Context<Self>) {
        // Rows are positions in the searchable set — the same set
        // `rebuild_chunks_list` handed the delegate.
        let visible = self.searchable_chunk_indices(cx);
        let Some(&stack_index) = visible.get(row) else {
            return;
        };
        if stack_index == self.selected_chunk {
            return;
        }
        let previous_installed = self.last_installed_chunk;
        self.selected_chunk = stack_index;
        // Highlight in place — see `rebuild_chunks_list` for why the list
        // entity itself is not replaced here.
        self.set_chunks_selection(Some(row), cx);
        if !self.install_chunk(cx) {
            // The chunk's diff failed to parse: the notification already
            // fired, and the app's rule is to stay put — so the highlight
            // goes back to the chunk whose content is on screen instead
            // of pointing at a chunk we could not install.
            self.selected_chunk = previous_installed;
            self.set_chunks_selection(
                visible
                    .iter()
                    .position(|&stack| stack == previous_installed),
                cx,
            );
        }
        cx.notify();
    }

    /// The stack indices of the chunks the Tests filter shows and the
    /// topbar query keeps (a title or the diff's own text containing it
    /// — file paths ride in the diff's headers), in stack order — the
    /// rows of the chunks sidebar. With an empty query this is exactly
    /// [`visible_chunk_indices`](Self::visible_chunk_indices).
    pub(super) fn searchable_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let query = &self.chunk_query;
        self.visible_chunk_indices(cx)
            .into_iter()
            .filter(|&ix| {
                query.is_empty()
                    || self
                        .chunks
                        .as_ref()
                        .and_then(|chunks| chunks.get(ix))
                        .is_some_and(|chunk| {
                            chunk.title.to_lowercase().contains(query.as_str())
                                || chunk.diff.to_lowercase().contains(query.as_str())
                        })
            })
            .collect()
    }

    /// An arrow key from the root's capture — the search or the root
    /// handle holding focus: step the chunks sidebar's highlight one row
    /// down (`down`) or up through the searchable set, clamped at both
    /// ends; a step from no highlight lands on the first row. The
    /// stepped chunk installs immediately — the same live switch a click
    /// makes. A query change does not select: typing filters the rows,
    /// the arrows pick among them.
    pub fn navigate_chunks(&mut self, down: bool, cx: &mut Context<Self>) {
        let visible = self.searchable_chunk_indices(cx);
        let current = visible.iter().position(|&ix| ix == self.selected_chunk);
        let Some(next) = step_row(current, down, visible.len()) else {
            return;
        };
        if Some(next) != current {
            self.select_chunk(next, cx);
        }
    }

    /// The stack indices of the chunks the Tests filter shows, in stack
    /// order — the rows of the chunks sidebar.
    pub(super) fn visible_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let filter = self.tests_filter(cx);
        self.chunks.as_ref().map_or_default(|chunks| {
            (0..chunks.len())
                .filter(|&ix| chunk_visible(&chunks[ix], filter))
                .collect()
        })
    }

    /// The Tests filter the root's UI settings hold right now.
    fn tests_filter(&self, cx: &gpui_kit::App) -> TestsFilter {
        entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.tests_filter).unwrap_or_default()
    }

    /// (total chunks, chunks the Tests filter shows) — the center pane
    /// tells "nothing to review" apart from "everything is filtered out".
    pub(super) fn chunk_counts(&self, cx: &gpui_kit::App) -> (usize, usize) {
        let total = self.chunks.as_ref().map_or(0, Vec::len);
        (total, self.visible_chunk_indices(cx).len())
    }

    /// The Options menu changed the Tests filter: recompute the visible
    /// chunks, move the selection onto a visible one when the current
    /// chunk is filtered out, and rebuild the sidebar around the new set.
    /// The installed chunk's hunks are sliced by the filter too, so the
    /// diff re-installs even when the selection survives.
    pub fn apply_tests_filter(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        if !visible.is_empty() {
            if !visible.contains(&self.selected_chunk) {
                self.selected_chunk = visible[0];
            }
            self.install_chunk(cx);
        }
        self.rebuild_chunks_list(cx);
        cx.notify();
    }

    /// A files-sidebar row: scroll the diff to that file's header.
    pub(super) fn scroll_to_file(&self, path: &str, cx: &mut Context<Self>) {
        let diff_state = self.diff_state.clone();
        let path = path.to_owned();
        diff_state.update(cx, move |state, cx| state.scroll_to_file(&path, cx));
    }

    /// Open or close the detail card below a file's diff header. The
    /// card's content is built at render time from the parsed files; the
    /// screen only tracks which files have it open.
    pub(super) fn toggle_file_details(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded_files.remove(path) {
            self.expanded_files.insert(path.to_owned());
        }
        cx.notify();
    }

    /// A click on a file header's copy control: the clipboard already
    /// carries the path; flag the file so its "Copied" bubble rides the
    /// control for [`COPIED_FEEDBACK`], then let the flag clear itself. A
    /// newer copy supersedes the flag — the comparison keeps an older
    /// timer from wiping fresh feedback.
    pub(super) fn mark_copied(&mut self, path: String, cx: &mut Context<Self>) {
        self.copied_file = Some(path.clone());
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK).await;
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                if screen.copied_file.as_deref() == Some(path.as_str()) {
                    screen.copied_file = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Reveal a file unfolded, in place of the folded diff: the version
    /// already installed — its display version, the file's whole diff
    /// against the review's ref — with folding cleared, so the entire
    /// file is on screen at once. The folded view's disclosures remain
    /// the way to step through the file twenty lines at a time; this is
    /// the all-at-once shortcut. A file the installed set does not carry
    /// notifies instead.
    pub(super) fn reveal_file_contents(&mut self, path: String, cx: &mut Context<Self>) {
        let file = self
            .diff_state
            .read(cx)
            .files()
            .iter()
            .find(|file| file.path().as_str() == path.as_str())
            .cloned();
        let Some(file) = file else {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                format!("cannot reveal {path}"),
                cx,
            );
            return;
        };
        self.revealed_file = Some(path);
        // The detail cards belong to the diff view being replaced.
        self.expanded_files.clear();
        let diff_state = self.diff_state.clone();
        diff_state.update(cx, |state, cx| {
            // Unfolded: every line shows, nothing left to click through.
            state.set_context_lines(None, cx);
            state.set_files([file], cx);
        });
        // The revealed file replaces the chunk diff: rescan the bar's
        // matches under its standing query.
        self.refresh_find(cx);
        cx.notify();
    }

    /// Back to the chunk's diff from a revealed file: re-installing the
    /// chunk restores the diff and clears the reveal — a chunk that fails
    /// to parse keeps the revealed view, the notification having already
    /// fired.
    pub(super) fn hide_file_contents(&mut self, cx: &mut Context<Self>) {
        self.install_chunk(cx);
    }

    pub(super) fn toggle_files_collapsed(&mut self, cx: &mut Context<Self>) {
        self.files_collapsed = !self.files_collapsed;
        cx.notify();
    }

    pub(super) fn toggle_chunks_collapsed(&mut self, cx: &mut Context<Self>) {
        self.chunks_collapsed = !self.chunks_collapsed;
        cx.notify();
    }
}

/// One arrow step over `len` rows, clamped at both ends: an empty set
/// has no row, a row-less start lands on the first.
fn step_row(selected: Option<usize>, down: bool, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (selected, down) {
        (None, _) => 0,
        (Some(ix), true) => (ix + 1).min(len - 1),
        (Some(ix), false) => ix.saturating_sub(1),
    })
}

/// Whether a chunk shows under the Tests filter: `With` keeps every
/// chunk; `Without` hides its test hunks — the chunk drops out when only
/// test hunks remain; `Only` keeps a chunk's test hunks — the chunk drops
/// out when it carries none.
const fn chunk_visible(chunk: &SplitChunk, filter: TestsFilter) -> bool {
    match filter {
        TestsFilter::With => true,
        // `test_hunks` only ever lists the chunk's own hunks, so the
        // difference counts the production ones.
        TestsFilter::Without => chunk.hunk_ids.len() > chunk.test_hunks.len(),
        TestsFilter::Only => !chunk.test_hunks.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(hunks: Vec<u32>, test_hunks: Vec<u32>) -> SplitChunk {
        SplitChunk {
            title: "chunk".to_owned(),
            diff: String::new(),
            hunk_ids: hunks,
            test_hunks,
        }
    }

    #[test]
    fn a_chunk_survives_without_when_a_production_hunk_remains() {
        // The reported case: hunks 0, 1, 2, 7 with tests 1, 2, 7 —
        // hunk 0 is production, so the chunk shows under `Without`.
        let mixed = chunk(vec![0, 1, 2, 7], vec![1, 2, 7]);
        assert!(chunk_visible(&mixed, TestsFilter::With));
        assert!(chunk_visible(&mixed, TestsFilter::Without));
        assert!(chunk_visible(&mixed, TestsFilter::Only));

        // A chunk of nothing but tests drops out of `Without`.
        let pure_test = chunk(vec![5, 6], vec![5, 6]);
        assert!(chunk_visible(&pure_test, TestsFilter::With));
        assert!(!chunk_visible(&pure_test, TestsFilter::Without));
        assert!(chunk_visible(&pure_test, TestsFilter::Only));

        // A chunk without tests drops out of `Only`.
        let pure_prod = chunk(vec![3], Vec::new());
        assert!(chunk_visible(&pure_prod, TestsFilter::With));
        assert!(chunk_visible(&pure_prod, TestsFilter::Without));
        assert!(!chunk_visible(&pure_prod, TestsFilter::Only));
    }
}
