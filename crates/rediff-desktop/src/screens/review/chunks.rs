//! The chunk and file side of the review screen: the diff & chunks
//! group's standing state, installing a chunk's diff into the retained
//! state, the Tests filter over the chunk stack, the patches sidebar's
//! selection (its rows the view derives from the searchable set), and
//! the per-file toggles (detail card, copy feedback, reveal) plus the
//! sidebar's section toggles.

use std::{collections::HashSet, time::Duration};

use gpui_kit::{
    Context, Entity, Subscription, WeakEntity,
    component::{
        diff::{DiffFile, DiffMode, DiffSpanHighlight, DiffState},
        input::InputState,
    },
};
use rediff_core::SplitChunk;

use crate::{app::Toast, entity, settings::TestsFilter};

use super::{ReviewScreen, SidebarSection, find::Find};

/// The viewer's context setting while a chunk's diff shows: unchanged
/// lines beyond it fold behind the disclosure buttons, which step twenty
/// lines at a time through the display patch's whole-file context. The
/// reveal clears folding; installing a chunk restores this.
const DIFF_CONTEXT_LINES: usize = 3;

/// How long the copy control's "Copied" bubble stays up: two seconds —
/// long enough to read, short enough to clear itself.
const COPIED_FEEDBACK: Duration = Duration::from_secs(2);

/// The diff & chunks group: what the diff viewer stands on — the
/// installed diff and its mode, the chunk stack and the selection, the
/// reveal/jump/copy marks, the open detail cards, the chunk query, the
/// topbar search, and the find bar. Every access rides its interface —
/// the snapshots read, the operations write — and the installation,
/// filtering, and bar machinery around it stays the screen's.
pub(super) struct DiffView {
    /// The diff mode last applied to the state: the persisted style
    /// preference resolved against the installed chunk's files, picked
    /// up again while the page is covered.
    diff_mode: DiffMode,
    /// The split chunks, in review order — `None` until the first
    /// result lands.
    chunks: Option<Vec<SplitChunk>>,
    /// The chunk the selection stands on — the sidebar's row the
    /// reviewer clicked, the step's landing, the Tests filter's first
    /// visible.
    selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    last_installed_chunk: usize,
    /// The file whose whole contents currently replace the chunk diff,
    /// unfolded; `None` while the folded diff shows.
    revealed_file: Option<String>,
    /// The span a same-file go-to-definition jumped to and marked —
    /// the definition's own bytes on its line, until the next jump
    /// replaces it or a new chunk installs. See [`peek`](super::peek).
    jump_highlight: Option<DiffSpanHighlight>,
    /// The file whose copy control is showing the "Copied" bubble: the
    /// control's click sets it, a timer clears it — a newer copy
    /// supersedes it.
    copied_file: Option<String>,
    /// The installed diff's retained state: the parsed files the
    /// viewer paints, the mode and context setting ride it, and the
    /// jump/scroll commands land on it.
    diff_state: Entity<DiffState>,
    /// The files whose detail card is open below their diff header. The
    /// header's info toggle drives it; the view builds each card's
    /// content from the parsed files at render time. Cleared when a new
    /// chunk installs — `set_files` resets expansion for the same
    /// reason.
    expanded_files: HashSet<String>,
    /// The standing chunk query, lowercased and trimmed.
    chunk_query: String,
    /// The topbar's search input, owned here so typing filters this
    /// screen's chunk list. `None` until the deferred build lands it
    /// (see [`spawn_window_bound`](super::ReviewScreen::spawn_window_bound))
    /// or the window is gone underneath. Read by the root during its
    /// render.
    search: Option<Entity<InputState>>,
    /// The search input's subscription; kept alive for the screen's
    /// lifetime — dropping it detaches the wiring. The deferred build
    /// stands it up with the input itself.
    search_sub: Option<Subscription>,
    /// The open find bar over the installed diff, if any — `None` while
    /// the bar is closed. See [`find`](super::find).
    find: Option<Find>,
}

impl DiffView {
    /// The group stands up with the screen: the retained state rides
    /// in from the birth setup, the mode from the constructor.
    pub(super) fn new(diff_state: Entity<DiffState>, diff_mode: DiffMode) -> Self {
        Self {
            diff_mode,
            chunks: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            revealed_file: None,
            jump_highlight: None,
            copied_file: None,
            diff_state,
            expanded_files: HashSet::new(),
            chunk_query: String::new(),
            search: None,
            search_sub: None,
            find: None,
        }
    }

    // — The installed diff —

    /// The retained state the viewer paints — the entity handle, cloned
    /// cheaply for the reads and commands that ride it.
    pub(super) fn diff_state(&self) -> Entity<DiffState> {
        self.diff_state.clone()
    }

    /// The diff mode last applied.
    pub(super) const fn diff_mode(&self) -> DiffMode {
        self.diff_mode
    }

    /// The mode lands — the style resolves against the installed
    /// chunk's files and applies.
    pub(super) const fn set_diff_mode(&mut self, mode: DiffMode) {
        self.diff_mode = mode;
    }

    // — The chunk stack —

    /// The split chunks, as the last result stood them.
    pub(super) const fn chunks(&self) -> Option<&Vec<SplitChunk>> {
        self.chunks.as_ref()
    }

    /// The chunks' result lands (or stands down).
    pub(super) fn set_chunks(&mut self, chunks: Option<Vec<SplitChunk>>) {
        self.chunks = chunks;
    }

    /// Test-only: the standing chunks, mutable — a fixture reshapes a
    /// chunk's title to drive the sidebar's row.
    #[cfg(test)]
    pub(super) const fn chunks_mut(&mut self) -> Option<&mut Vec<SplitChunk>> {
        self.chunks.as_mut()
    }

    /// The chunk the selection stands on.
    pub(super) const fn selected_chunk(&self) -> usize {
        self.selected_chunk
    }

    /// The selection lands on a chunk.
    pub(super) const fn set_selected_chunk(&mut self, chunk: usize) {
        self.selected_chunk = chunk;
    }

    /// The chunk whose content is actually on screen.
    pub(super) const fn last_installed_chunk(&self) -> usize {
        self.last_installed_chunk
    }

    /// The installed chunk stands as the selection's — a switch that
    /// lands carries it.
    pub(super) const fn set_last_installed_chunk(&mut self, chunk: usize) {
        self.last_installed_chunk = chunk;
    }

    // — The marks —

    /// The file whose whole contents currently replace the chunk diff.
    pub(super) fn revealed_file(&self) -> Option<&str> {
        self.revealed_file.as_deref()
    }

    /// The reveal stands (or falls with a new chunk).
    pub(super) fn set_revealed_file(&mut self, file: Option<String>) {
        self.revealed_file = file;
    }

    /// The span a same-file jump marked.
    pub(super) const fn jump_highlight(&self) -> Option<&DiffSpanHighlight> {
        self.jump_highlight.as_ref()
    }

    /// The jump's mark stands (or falls with a new chunk).
    pub(super) fn set_jump_highlight(&mut self, highlight: Option<DiffSpanHighlight>) {
        self.jump_highlight = highlight;
    }

    /// The file whose copy control shows the "Copied" bubble.
    pub(super) fn copied_file(&self) -> Option<&str> {
        self.copied_file.as_deref()
    }

    /// The copy's bubble stands (or the timer clears it).
    pub(super) fn set_copied_file(&mut self, file: Option<String>) {
        self.copied_file = file;
    }

    // — The detail cards —

    /// The files whose detail card stands open.
    pub(super) const fn expanded_files(&self) -> &HashSet<String> {
        &self.expanded_files
    }

    /// A file's detail card flips: open when it stood closed, closed
    /// when it stood open.
    pub(super) fn toggle_expanded_file(&mut self, path: &str) {
        if !self.expanded_files.remove(path) {
            self.expanded_files.insert(path.to_owned());
        }
    }

    /// The open detail cards fall with a new chunk.
    pub(super) fn clear_expanded_files(&mut self) {
        self.expanded_files.clear();
    }

    // — The chunk query —

    /// The standing chunk query, lowercased and trimmed.
    pub(super) fn chunk_query(&self) -> &str {
        &self.chunk_query
    }

    /// The query lands from the topbar's input.
    pub(super) fn set_chunk_query(&mut self, query: String) {
        self.chunk_query = query;
    }

    // — The topbar search —

    /// The topbar's search input, when the deferred build landed it.
    pub(super) const fn search(&self) -> Option<&Entity<InputState>> {
        self.search.as_ref()
    }

    /// The search input and its subscription stand up with the
    /// deferred build.
    pub(super) fn set_search(&mut self, search: Option<Entity<InputState>>) {
        self.search = search;
    }

    /// The subscription stands with the input — kept alive for the
    /// screen's lifetime.
    pub(super) fn set_search_sub(&mut self, sub: Option<Subscription>) {
        self.search_sub = sub;
    }

    // — The find bar —

    /// The open find bar, if any.
    pub(super) const fn find(&self) -> Option<&Find> {
        self.find.as_ref()
    }

    /// The open find bar, mutable — the bar's own query, matches, and
    /// count ride it.
    pub(super) const fn find_mut(&mut self) -> Option<&mut Find> {
        self.find.as_mut()
    }

    /// The bar stands (or closes with the bar).
    pub(super) fn set_find(&mut self, find: Option<Find>) {
        self.find = find;
    }
}

impl ReviewScreen {
    /// Parse the selected chunk's diff and install it into the retained
    /// [`DiffState`]; rebuild the files sidebar around it. Parse errors
    /// notify; the review stays.
    pub(super) fn install_chunk(&mut self, cx: &mut Context<Self>) -> bool {
        let selected = self.diff_view.selected_chunk();
        let Some(chunk) = self
            .diff_view
            .chunks()
            .and_then(|chunks| chunks.get(selected))
        else {
            return false;
        };
        // The Tests filter picks the chunk's diff: `With` stands whole,
        // `Without` and `Only` take the variants the core rendered at
        // split time. The core's diffs already carry whole-file
        // context, so the viewer's fold disclosures reveal the entire
        // file.
        let filter = self.tests_filter(cx);
        let chunk_diff = match filter {
            TestsFilter::With => chunk.diff.clone(),
            TestsFilter::Without => Self::filtered_diff(chunk, false),
            TestsFilter::Only => Self::filtered_diff(chunk, true),
        };
        let diff_state = self.diff_view.diff_state();

        let files = match DiffFile::parse(&chunk_diff) {
            Ok(files) => crate::highlight::with_extra_languages(files),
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
        self.diff_view.set_revealed_file(None);
        self.diff_view.set_jump_highlight(None);
        // The style resolves against the chunk's own files: Dynamic reads
        // them, the explicit styles stand as they are. With the root
        // gone, the last applied mode stands.
        let pref = entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode);
        let mode = match pref {
            Some(pref) => super::resolve_diff_style(pref, &files),
            None => self.diff_view.diff_mode(),
        };
        self.diff_view.set_diff_mode(mode);
        diff_state.update(cx, |state, cx| {
            state.set_mode(mode, cx);
            // Back to folded context — the reveal showed the file
            // unfolded; `set_files` keeps the setting, so restore it.
            state.set_context_lines(Some(DIFF_CONTEXT_LINES), cx);
            state.set_files(files, cx);
        });
        self.diff_view
            .set_last_installed_chunk(self.diff_view.selected_chunk());
        // The open detail cards belong to the previous chunk's files;
        // `set_files` resets expansion for the same reason. The files
        // sidebar's highlight has no row on the new chunk to stay on.
        self.diff_view.clear_expanded_files();
        self.sidebar.select_file(None);

        // The find bar's matches belong to the installed diff: rescan
        // under its standing query (the bar, if open, counts the new set).
        self.refresh_find(cx);
        true
    }

    /// The chunk's diff under a Tests-filter variant: `only_tests`
    /// picks `Only`'s view, otherwise `Without`'s. The core renders
    /// both at split time and the chunk carries them — whole-file
    /// sections with exactly that selection marked, however the
    /// hunks spread over files, so a file carrying several clusters
    /// still slices apart cleanly.
    ///
    /// A chunk without test hunks carries neither variant: `Without`
    /// is then the whole diff, and `Only` has nothing to show — the
    /// filter hides such a chunk anyway.
    fn filtered_diff(chunk: &SplitChunk, only_tests: bool) -> String {
        if chunk.test_hunks.is_empty() {
            return if only_tests {
                String::new()
            } else {
                chunk.diff.clone()
            };
        }
        if only_tests {
            chunk.diff_only_tests.clone()
        } else {
            chunk.diff_without_tests.clone()
        }
    }

    /// The topbar search changed: refilter the chunk rows by title. The
    /// view derives the rows from the searchable set at render, so the
    /// query landing is all the repaint needs.
    pub(super) fn on_search_changed(
        &mut self,
        input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
        cx: &mut Context<Self>,
    ) {
        self.diff_view
            .set_chunk_query(input.read(cx).value().trim().to_lowercase());
        cx.notify();
    }

    /// The patches sidebar's highlighted row: the chunk under review's
    /// position within the searchable set — the row that lights up.
    /// `None` when the Tests filter hides the selected chunk (it has no
    /// row to light up). Derived from `selected_chunk` at every render,
    /// so it always follows — a click, an arrow step, or a comment jump
    /// all move it with the selection.
    pub(super) fn highlighted_chunk_row(&self, cx: &gpui_kit::App) -> Option<usize> {
        self.searchable_chunk_indices(cx)
            .iter()
            .position(|&ix| ix == self.diff_view.selected_chunk())
    }

    /// Select a chunks-sidebar row: map the row through the Tests filter
    /// to its stack index, then re-install that chunk's diff.
    pub(super) fn select_chunk(&mut self, row: usize, cx: &mut Context<Self>) {
        // Rows are positions in the searchable set — the same set the
        // sidebar's rows are drawn from.
        let visible = self.searchable_chunk_indices(cx);
        let Some(&stack_index) = visible.get(row) else {
            return;
        };
        if stack_index == self.diff_view.selected_chunk() {
            return;
        }
        let previous_installed = self.diff_view.last_installed_chunk();
        // The highlight rides `selected_chunk`: the view derives the lit
        // row from it, so moving the selection is all it takes.
        self.diff_view.set_selected_chunk(stack_index);
        if !self.install_chunk(cx) {
            // The chunk's diff failed to parse: the notification already
            // fired, and the app's rule is to stay put — so the selection
            // goes back to the chunk whose content is on screen instead
            // of pointing at a chunk we could not install.
            self.diff_view.set_selected_chunk(previous_installed);
        }
        cx.notify();
    }

    /// The stack indices of the chunks the Tests filter shows and the
    /// topbar query keeps (a title or the diff's own text containing it
    /// — file paths ride in the diff's headers), in stack order — the
    /// rows of the chunks sidebar. With an empty query this is exactly
    /// [`visible_chunk_indices`](Self::visible_chunk_indices).
    pub(super) fn searchable_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let query = self.diff_view.chunk_query();
        self.visible_chunk_indices(cx)
            .into_iter()
            .filter(|&ix| {
                query.is_empty()
                    || self
                        .diff_view
                        .chunks()
                        .and_then(|chunks| chunks.get(ix))
                        .is_some_and(|chunk| {
                            chunk.title.to_lowercase().contains(query)
                                || chunk.diff.to_lowercase().contains(query)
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
        let current = visible
            .iter()
            .position(|&ix| ix == self.diff_view.selected_chunk());
        let Some(next) = step_row(current, down, visible.len()) else {
            return;
        };
        if Some(next) != current {
            self.select_chunk(next, cx);
        }
    }

    /// The review page's keyboard step — the arrow keys and vim's
    /// `j`/`k`: step the chunks sidebar's highlight one row down or up.
    /// The page stands on the diff from its open; this is the step's
    /// whole walk.
    pub fn navigate(&mut self, down: bool, cx: &mut Context<Self>) {
        self.navigate_chunks(down, cx);
    }

    /// The stack indices of the chunks the Tests filter shows, in stack
    /// order — the rows of the chunks sidebar.
    pub(super) fn visible_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let filter = self.tests_filter(cx);
        self.diff_view.chunks().map_or_default(|chunks| {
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
        let total = self.diff_view.chunks().map_or(0, Vec::len);
        (total, self.visible_chunk_indices(cx).len())
    }

    /// The Tests filter changed — in the sidebar's View section or in
    /// Settings: recompute the visible chunks and move the selection
    /// onto a visible one when the current chunk is filtered out. The
    /// installed chunk's hunks are sliced by the filter too, so the diff
    /// re-installs even when the selection survives; the sidebar's rows
    /// derive from the new set at render.
    pub fn apply_tests_filter(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        if !visible.is_empty() {
            if !visible.contains(&self.diff_view.selected_chunk()) {
                self.diff_view.set_selected_chunk(visible[0]);
            }
            self.install_chunk(cx);
        }
        cx.notify();
    }

    /// A files-sidebar row: scroll the diff to that file's header.
    pub(super) fn scroll_to_file(&self, path: &str, cx: &mut Context<Self>) {
        let diff_state = self.diff_view.diff_state();
        let path = path.to_owned();
        diff_state.update(cx, move |state, cx| state.scroll_to_file(&path, cx));
    }

    /// Open or close the detail card below a file's diff header. The
    /// card's content is built at render time from the parsed files; the
    /// screen only tracks which files have it open.
    pub(super) fn toggle_file_details(&mut self, path: &str, cx: &mut Context<Self>) {
        self.diff_view.toggle_expanded_file(path);
        cx.notify();
    }

    /// A click on a file header's copy control: the clipboard already
    /// carries the path; flag the file so its "Copied" bubble rides the
    /// control for [`COPIED_FEEDBACK`], then let the flag clear itself. A
    /// newer copy supersedes the flag — the comparison keeps an older
    /// timer from wiping fresh feedback.
    pub(super) fn mark_copied(&mut self, path: String, cx: &mut Context<Self>) {
        self.diff_view.set_copied_file(Some(path.clone()));
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK).await;
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                if screen.diff_view.copied_file() == Some(path.as_str()) {
                    screen.diff_view.set_copied_file(None);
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
            .diff_view
            .diff_state()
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
        self.diff_view.set_revealed_file(Some(path));
        // The detail cards belong to the diff view being replaced.
        self.diff_view.clear_expanded_files();
        let diff_state = self.diff_view.diff_state();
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

    /// One of the sidebar's sections was toggled: its list opens or
    /// closes on its own — opening one never closes another, and none of
    /// them overlays the diff; the section simply stays until its button
    /// closes it.
    pub(super) fn toggle_sidebar_section(
        &mut self,
        section: SidebarSection,
        cx: &mut Context<Self>,
    ) {
        self.sidebar.toggle_section(section);
        cx.notify();
    }

    /// The whole sidebar was folded or unfolded: folded, it shrinks to a
    /// slim rail and the diff takes the window's whole width — the review
    /// experience undisturbed. The sections' own open/closed state is
    /// untouched, so unfolding brings every section back exactly as the
    /// reviewer left it.
    pub(super) fn toggle_sidebar_collapsed(&mut self, cx: &mut Context<Self>) {
        self.sidebar.toggle_collapsed();
        cx.notify();
    }
}

/// One arrow step over `len` rows, clamped at both ends: an empty set
/// has no row, a row-less start lands on the first. The conversation's
/// keyboard walk steps its comments through the same step.
pub(super) fn step_row(selected: Option<usize>, down: bool, len: usize) -> Option<usize> {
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
            diff_without_tests: String::new(),
            diff_only_tests: String::new(),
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
