//! The Review screen's entity (§5.2, §6.4): one review session — the
//! branch, its split iteration, the selection, the two sidebars, and the
//! retained diff state. The screen owns the whole session: dispatch,
//! outcome, chunk switching, list rebuilding. The Project screen creates
//! it and pushes it; the page pops itself on its back button and picks
//! the diff mode up from Settings while covered.

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Subscription, WeakEntity,
    base::{NavMotion, NavStackState},
    component::{
        diff::{DiffFile, DiffState},
        input::InputState,
        list::{ListEvent, ListState},
        IndexPath,
    },
};
use rediff_core::{Iteration, RediffConfig};

use crate::{
    app::RediffApp,
    entity,
    screens::project::ProjectScreen,
    settings::TestsFilter,
    views::review_view::{ChunkListDelegate, FileListDelegate, FileRow},
    worker::{self, Outcome, WorkerHandle},
};

/// The viewer's context setting while a chunk's diff shows (§6.4):
/// unchanged lines beyond it fold behind the disclosure buttons, which
/// step twenty lines at a time through the display patch's whole-file
/// context. The reveal clears folding; installing a chunk restores this.
const DIFF_CONTEXT_LINES: usize = 3;

/// The files a chunk installs (§6.4): each of its files swapped for the
/// display patch's version — the file's whole diff, fetched with
/// whole-file context — when the display patch carries it, so the
/// viewer's fold disclosures can reveal the entire file instead of
/// stopping at the chunk's context. Without the display patch (or for a
/// file it does not carry), the chunk's own parsed file is installed.
fn installed_files(chunk_files: Vec<DiffFile>, display: &[DiffFile]) -> Vec<DiffFile> {
    chunk_files
        .into_iter()
        .map(|file| {
            display
                .iter()
                .find(|shown| shown.path().as_str() == file.path().as_str())
                .cloned()
                .unwrap_or(file)
        })
        .collect()
}

pub struct ReviewScreen {
    /// Toasts reach the root through it.
    pub(crate) weak: Option<WeakEntity<RediffApp>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    /// Set by the root right after construction; the sidebar delegates'
    /// row clicks come back through it.
    pub(crate) weak_self: Option<WeakEntity<Self>>,
    window_handle: AnyWindowHandle,
    worker: WorkerHandle,
    /// Stamps the dispatched job; a superseded result is ignored (§5.4).
    generation: u64,
    /// The diff view mode last applied to the state; synced from the
    /// Settings screen's setting while the page is covered.
    diff_mode: gpui_kit::component::diff::DiffMode,

    pub branch: String,
    pub loading: bool,
    pub iteration: Option<Iteration>,
    pub selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    pub last_installed_chunk: usize,
    /// The display patch (§6.4): every file of the review diff carrying
    /// its whole file, fetched with whole-file context by the worker.
    /// Installing a chunk swaps each of its files for this set's version,
    /// so the fold disclosures can reveal an entire file. Empty when the
    /// display fetch failed — the chunks' own diffs are installed then.
    display: Vec<DiffFile>,
    /// The file whose whole contents currently replace the chunk diff
    /// (§6.4), unfolded; `None` while the folded diff shows.
    pub revealed_file: Option<String>,
    /// What a re-generation re-dispatches with (§6.4): the repo root and
    /// config `start` ran the review with — kept because the re-generate
    /// control re-runs the same flow, possibly steered by a comment.
    repo: Option<PathBuf>,
    config: Option<RediffConfig>,
    pub diff_state: Entity<DiffState>,
    pub chunks_list: Option<Entity<ListState<ChunkListDelegate>>>,
    pub files_list: Option<Entity<ListState<FileListDelegate>>>,
    /// The files pane starts collapsed; its toggle opens it.
    pub files_collapsed: bool,
    pub chunks_collapsed: bool,
    /// The files whose detail card is open below their diff header (§6.4).
    /// The header's info toggle drives it; the view builds each card's
    /// content from the parsed files at render time. Cleared when a new
    /// chunk installs — `set_files` resets expansion for the same reason.
    pub expanded_files: HashSet<String>,
    /// Subscriptions to the sidebar lists; replaced with the lists.
    chunk_sub: Option<Subscription>,
    files_sub: Option<Subscription>,
}

impl ReviewScreen {
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        branch: String,
        diff_mode: gpui_kit::component::diff::DiffMode,
        cx: &mut Context<Self>,
    ) -> Self {
        // The diff state lives for the whole review session: one retained
        // entity, `set_files` on every chunk change (§4.4).
        let diff_state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(diff_mode));
        Self {
            weak,
            stack,
            weak_self: None,
            window_handle,
            worker,
            generation: 0,
            diff_mode,
            branch,
            loading: true,
            iteration: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            display: Vec::new(),
            revealed_file: None,
            repo: None,
            config: None,
            diff_state,
            chunks_list: None,
            files_list: None,
            files_collapsed: true,
            chunks_collapsed: false,
            expanded_files: HashSet::new(),
            chunk_sub: None,
            files_sub: None,
        }
    }

    /// The screen's own weak handle, set right after construction — the
    /// delegates need it before the first render.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// The header's back button (§5.2): pop to the branch list. The page
    /// underneath refreshes — a checkout ran while it was covered.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.pop(NavMotion::Immediate, cx);
            if let Some(project) = stack
                .current()
                .cloned()
                .and_then(|view| view.downcast::<ProjectScreen>().ok())
            {
                project.update(cx, ProjectScreen::refresh_branches);
            }
        });
        cx.notify();
    }

    /// Dispatch the review job (§5.4) and wait for it on this screen.
    /// `false` when the worker is gone — the caller then unwinds the
    /// page's stack transition itself.
    pub fn start(&mut self, repo: PathBuf, config: RediffConfig, cx: &Context<Self>) -> bool {
        self.generation += 1;
        let generation = self.generation;
        // The re-generate control re-dispatches the same flow (§6.4) —
        // keep what the job took.
        self.repo = Some(repo.clone());
        self.config = Some(config.clone());
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::Review {
                repo,
                branch: self.branch.clone(),
                config,
                generation,
                reply: tx,
            })
        {
            return false;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.on_review_outcome(generation, outcome, cx);
                });
            }
        })
        .detach();
        true
    }

    fn on_review_outcome(
        &mut self,
        generation: u64,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // Stale results are ignored (§5.4): a newer branch took over.
        if generation != self.generation {
            return;
        }
        self.loading = false;
        match outcome {
            Some(Outcome::Review(Ok(result))) => {
                // The display patch rides back with the iteration (§6.4):
                // whole-file versions of every file, ready for the viewer.
                self.display = result.display;
                self.iteration = Some(result.iteration);
                // The selection lands on the first chunk the Tests filter
                // shows — chunk 0 may be filtered out.
                let visible = self.visible_chunk_indices(cx);
                self.selected_chunk = visible.first().copied().unwrap_or(0);
                self.install_chunk(cx);
                self.rebuild_chunks_list(cx);
            }
            Some(Outcome::Review(Err(err))) => crate::app::toast(self.weak.as_ref(), err, cx),
            _ => crate::app::toast(self.weak.as_ref(), "the review was lost — try again", cx),
        }
        cx.notify();
    }

    /// Parse the selected chunk's diff and install it into the retained
    /// [`DiffState`](gpui_kit::component::diff::DiffState); rebuild the
    /// files sidebar around it (§6.4). Parse errors notify; the review
    /// stays.
    fn install_chunk(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(chunk) = self
            .iteration
            .as_ref()
            .and_then(|iteration| iteration.stack.get(self.selected_chunk))
        else {
            return false;
        };
        let chunk_diff = chunk.diff.clone();
        let diff_state = self.diff_state.clone();

        let chunk_files = match DiffFile::parse(&chunk_diff) {
            Ok(files) => files,
            Err(err) => {
                crate::app::toast(self.weak.as_ref(), format!("cannot render the diff: {err}"), cx);
                return false;
            }
        };
        // Each file's display version carries its whole file (§6.4), so
        // the viewer's fold disclosures — which step twenty lines at a
        // time — can reveal the entire file instead of stopping at the
        // chunk's context. Without the display patch, the chunk's own
        // files are installed.
        let files = installed_files(chunk_files, &self.display);
        // Installing a chunk always lands on the diff view: a revealed
        // file belongs to the chunk that was on screen when it opened.
        self.revealed_file = None;
        diff_state.update(cx, |state, cx| {
            state.set_mode(self.diff_mode, cx);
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
        true
    }

    /// (Re)build the chunk list: the chunks the Tests filter shows, in
    /// stack order — position number + title (§5.2). The list entity is
    /// created once and its rows swapped in place afterwards: replacing
    /// the `ListState` never reliably re-binds the pane's List element
    /// (the lesson the files sidebar is built on), and in-place mutation
    /// is safe even from inside this very list's confirm events.
    fn rebuild_chunks_list(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        let titles: Vec<String> = visible
            .iter()
            .filter_map(|&ix| {
                self.iteration
                    .as_ref()
                    .and_then(|iteration| iteration.stack.get(ix))
            })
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

        let delegate = ChunkListDelegate::new(
            self.weak_self.clone(),
            titles,
            selected_row.unwrap_or(usize::MAX),
        );
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            self.chunk_sub = Some(cx.subscribe(&list, |screen, _list, ev: &ListEvent, cx| {
                // Selection moves with arrow keys *and* clicks (Select),
                // Enter confirms (Confirm): both mean "review this
                // chunk" (§6.4), so both swap the diff and file list.
                match ev {
                    ListEvent::Confirm(ix) | ListEvent::Select(ix) => {
                        screen.select_chunk(ix.row, cx);
                    }
                    // ESC deselects; the reviewed chunk stays.
                    ListEvent::Cancel => {}
                }
            }));
            self.chunks_list = Some(list);
            // Highlight the chunk under review from the start (§6.4).
            self.set_chunks_selection(selected_row, cx);
        }
    }

    /// Move the chunks sidebar's highlight to `stack`'s row (§6.4);
    /// `None` drops the highlight — the Tests filter hides the selected
    /// chunk, so it has no row to light up. The List paints selection
    /// from its `selected_index` — it overrides each row's own `.selected`
    /// — so that is what must move; setting it needs a window, which the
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

    /// (Re)build the files sidebar: the current chunk's parsed files
    /// (§6.4). Row click scrolls the diff to the file's header.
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
    /// to its stack index, then re-install that chunk's diff (§6.4).
    pub fn select_chunk(&mut self, row: usize, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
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
            // fired, and §6.7 says stay put — so the highlight goes back
            // to the chunk whose content is on screen instead of pointing
            // at a chunk we could not install.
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

    /// The stack indices of the chunks the Tests filter shows, in stack
    /// order — the rows of the chunks sidebar. `With` keeps every chunk,
    /// `Without` drops the ones carrying test hunks, `Only` keeps just
    /// those (the Options menu).
    fn visible_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let filter = entity::read_weak(self.weak.as_ref(), cx, |root| {
            root.settings.read(cx).ui.tests_filter
        })
        .unwrap_or_default();
        self.iteration
            .as_ref()
            .map_or_default(|iteration| {
                (0..iteration.stack.len())
                    .filter(|&ix| match filter {
                        TestsFilter::With => true,
                        TestsFilter::Without => iteration.stack[ix].test_hunks.is_empty(),
                        TestsFilter::Only => !iteration.stack[ix].test_hunks.is_empty(),
                    })
                    .collect()
            })
    }

    /// (total chunks, chunks the Tests filter shows) — the center pane
    /// tells "nothing to review" apart from "everything is filtered out".
    pub fn chunk_counts(&self, cx: &gpui_kit::App) -> (usize, usize) {
        let total = self
            .iteration
            .as_ref()
            .map_or(0, |iteration| iteration.stack.len());
        (total, self.visible_chunk_indices(cx).len())
    }

    /// The Options menu changed the Tests filter: recompute the visible
    /// chunks, move the selection onto a visible one when the current
    /// chunk is filtered out, and rebuild the sidebar around the new set.
    pub fn apply_tests_filter(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        if !visible.is_empty() && !visible.contains(&self.selected_chunk) {
            self.selected_chunk = visible[0];
            self.install_chunk(cx);
        }
        self.rebuild_chunks_list(cx);
        cx.notify();
    }

    /// A files-sidebar row: scroll the diff to that file's header (§6.4).
    pub fn scroll_to_file(&self, path: &str, cx: &mut Context<Self>) {
        let diff_state = self.diff_state.clone();
        let path = path.to_owned();
        diff_state.update(cx, move |state, cx| state.scroll_to_file(&path, cx));
    }

    /// Open or close the detail card below a file's diff header (§6.4).
    /// The card's content is built at render time from the parsed files;
    /// the screen only tracks which files have it open.
    pub fn toggle_file_details(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded_files.remove(path) {
            self.expanded_files.insert(path.to_owned());
        }
        cx.notify();
    }

    /// Reveal a file unfolded, in place of the folded diff (§6.4): the
    /// version already installed — its display version, the file's whole
    /// diff against the review's ref — with folding cleared, so the
    /// entire file is on screen at once. The folded view's disclosures
    /// remain the way to step through the file twenty lines at a time;
    /// this is the all-at-once shortcut. A file the installed set does
    /// not carry notifies instead (§6.7).
    pub fn reveal_file_contents(&mut self, path: String, cx: &mut Context<Self>) {
        let file = self
            .diff_state
            .read(cx)
            .files()
            .iter()
            .find(|file| file.path().as_str() == path.as_str())
            .cloned();
        let Some(file) = file else {
            crate::app::toast(self.weak.as_ref(), format!("cannot reveal {path}"), cx);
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
        cx.notify();
    }

    /// Back to the chunk's diff from a revealed file (§6.4): re-installing
    /// the chunk restores the diff and clears the reveal — a chunk that
    /// fails to parse keeps the revealed view, the notification having
    /// already fired (§6.7).
    pub fn hide_file_contents(&mut self, cx: &mut Context<Self>) {
        self.install_chunk(cx);
    }

    pub fn toggle_files_collapsed(&mut self, cx: &mut Context<Self>) {
        self.files_collapsed = !self.files_collapsed;
        cx.notify();
    }

    pub fn toggle_chunks_collapsed(&mut self, cx: &mut Context<Self>) {
        self.chunks_collapsed = !self.chunks_collapsed;
        cx.notify();
    }

    /// Submit the re-generate dialog (§6.4): the trimmed comment — when
    /// there is one — steers the regrouping; empty means a plain re-run.
    /// The input entity belongs to the opening that captured it. The job
    /// carries the running generation: a branch switch supersedes it, and
    /// its outcome installs like any review's (§5.4).
    pub fn submit_reprompt(
        &mut self,
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) {
        let comment = input.read(cx).value().trim().to_owned();
        let comment = if comment.is_empty() {
            None
        } else {
            Some(comment)
        };
        let Some(repo) = self.repo.clone() else {
            crate::app::toast(self.weak.as_ref(), "the repository is unknown", cx);
            return;
        };
        let Some(config) = self.config.clone() else {
            crate::app::toast(self.weak.as_ref(), "the review configuration is unknown", cx);
            return;
        };
        // The re-run replaces the diff view with the spinner (§5.4).
        self.loading = true;
        cx.notify();
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self
            .worker
            .send(worker::Job::Regenerate {
                repo,
                branch: self.branch.clone(),
                config,
                comment,
                generation,
                reply: tx,
            })
        {
            self.loading = false;
            crate::app::toast(self.weak.as_ref(), "the review was lost — try again", cx);
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.on_review_outcome(generation, outcome, cx);
                });
            }
        })
        .detach();
    }

    /// Apply a diff mode to the retained state (§6.6) — called when the
    /// setting changed in Settings while this page was covered.
    pub fn apply_diff_mode(
        &mut self,
        mode: gpui_kit::component::diff::DiffMode,
        cx: &mut Context<Self>,
    ) {
        self.diff_mode = mode;
        let diff_state = self.diff_state.clone();
        diff_state.update(cx, |state, cx| state.set_mode(mode, cx));
    }

}

impl gpui_kit::Render for ReviewScreen {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        // The diff mode may have changed in Settings while this page was
        // covered; pick the current setting up before rendering.
        let weak = self.weak.clone();
        let mode = entity::with_weak(weak.as_ref(), cx, |root, cx| {
            match root.settings.read(cx).ui.diff_mode {
                crate::settings::DiffModePref::Unified => gpui_kit::component::diff::DiffMode::Unified,
                crate::settings::DiffModePref::Split => gpui_kit::component::diff::DiffMode::Split,
            }
        });
        if let Some(mode) = mode
            && self.diff_mode != mode
        {
            self.apply_diff_mode(mode, cx);
        }
        crate::views::review_view::render(self, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A forty-line file, its twentieth line changed: the chunk diff, as
    /// the review fetch carries it — three lines of context around the
    /// change and nothing more.
    fn chunk_patch() -> String {
        use std::fmt::Write as _;
        let mut patch = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -17,7 +17,7 @@\n",
        );
        for n in 17..=23 {
            if n == 20 {
                patch.push_str("-line 20\n+CHANGED\n");
            } else {
                writeln!(patch, " line {n}").expect("writing into a String");
            }
        }
        patch
    }

    /// The same file's whole diff — what the worker's display fetch
    /// carries: every unchanged line rides along (§6.4).
    fn display_patch() -> String {
        use std::fmt::Write as _;
        let mut patch =
            String::from("diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,40 +1,40 @@\n");
        for n in 1..=40 {
            if n == 20 {
                patch.push_str("-line 20\n+CHANGED\n");
            } else {
                writeln!(patch, " line {n}").expect("writing into a String");
            }
        }
        patch
    }

    fn parse(patch: &str) -> Vec<DiffFile> {
        DiffFile::parse(patch).expect("the patch parses")
    }

    fn texts(file: &DiffFile) -> Vec<String> {
        file.source_lines()
            .map(|(_, text)| text.to_string())
            .collect()
    }

    #[test]
    fn a_chunk_file_installs_its_whole_file_version() {
        let chunk = parse(&chunk_patch());
        let display = parse(&display_patch());
        // The chunk's own version stops at its context …
        let chunk_texts = texts(&chunk[0]);
        assert!(!chunk_texts.contains(&"line 1".to_owned()));
        assert!(!chunk_texts.contains(&"line 40".to_owned()));

        // … the installed one is the display version: the whole file, so
        // the disclosures can reveal all of it. The change stays marked.
        let installed = installed_files(chunk, &display);
        assert_eq!(installed.len(), 1);
        let installed_texts = texts(&installed[0]);
        assert_eq!(installed_texts.first().map(String::as_str), Some("line 1"));
        assert_eq!(
            installed_texts.last().map(String::as_str),
            Some("line 40")
        );
        assert!(installed_texts.contains(&"CHANGED".to_owned()));
        // Both sides of the change ride along: the deleted line on the
        // original side, its replacement on the modified one.
        assert!(installed_texts.contains(&"line 20".to_owned()));
    }

    #[test]
    fn without_the_display_patch_the_chunk_files_install_unchanged() {
        let chunk = parse(&chunk_patch());
        let installed = installed_files(chunk, &[]);
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].path(), parse(&chunk_patch())[0].path());
        // The narrow context is all the chunk carries.
        let texts = texts(&installed[0]);
        assert!(texts.contains(&"line 17".to_owned()));
        assert!(!texts.contains(&"line 1".to_owned()));
    }
}