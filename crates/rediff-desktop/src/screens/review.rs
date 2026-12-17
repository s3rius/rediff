//! The Review screen's entity (§5.2, §6.4): one review session — the
//! branch, its split iteration, the selection, the two sidebars, and the
//! retained diff state. The screen owns the whole session: dispatch,
//! outcome, chunk switching, list rebuilding. The Project screen creates
//! it and pushes it; the page pops itself on its back button and picks
//! the diff mode up from Settings while covered.

use std::path::PathBuf;

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Subscription, WeakEntity,
    base::{NavMotion, NavStackState},
    component::{
        diff::{DiffFile, DiffState},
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
    pub diff_state: Entity<DiffState>,
    pub chunks_list: Option<Entity<ListState<ChunkListDelegate>>>,
    pub files_list: Option<Entity<ListState<FileListDelegate>>>,
    pub files_collapsed: bool,
    pub chunks_collapsed: bool,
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
            diff_state,
            chunks_list: None,
            files_list: None,
            files_collapsed: false,
            chunks_collapsed: false,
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
            Some(Outcome::Review(Ok(iteration))) => {
                self.iteration = Some(iteration);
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

        let files = match DiffFile::parse(&chunk_diff) {
            Ok(files) => files,
            Err(err) => {
                crate::app::toast(self.weak.as_ref(), format!("cannot render the diff: {err}"), cx);
                return false;
            }
        };
        diff_state.update(cx, |state, cx| {
            state.set_mode(self.diff_mode, cx);
            state.set_files(files, cx);
        });
        self.last_installed_chunk = self.selected_chunk;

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

    pub fn toggle_files_collapsed(&mut self, cx: &mut Context<Self>) {
        self.files_collapsed = !self.files_collapsed;
        cx.notify();
    }

    pub fn toggle_chunks_collapsed(&mut self, cx: &mut Context<Self>) {
        self.chunks_collapsed = !self.chunks_collapsed;
        cx.notify();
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