//! The Review screen: one review session — the review target, its split
//! iteration, the selection, the two sidebars, and the retained diff
//! state. The screen owns the whole session: dispatch, outcome, chunk
//! switching, list rebuilding, the repo watcher that tells the reviewer
//! when the split went stale, and the re-split that answers it. The
//! Project screen creates it and pushes it; the page pops itself on its
//! back button and picks the diff mode up from the UI settings while
//! covered.
//!
//! The screen is big, so it is split by concern:
//!
//! - [`session`] — the worker dispatch, the progress drain, the repo
//!   watcher, regenerate/resplit, and the diff-mode policy;
//! - [`chunks`] — chunk and file selection, the Tests filter, the two
//!   sidebar lists, reveal/copy/detail toggles;
//! - [`find`] — the diff viewer's find bar: the query over the installed
//!   diff's lines, its matches and their highlights;
//! - [`comments`] — the reviewer's comments: the store, its persistence,
//!   and the inline composer;
//! - [`peek`] — the peek sheets: Ctrl/Cmd+click on a symbol resolves it
//!   through the language servers and slides the answer in from the
//!   right, sheet stacking as the reviewer travels deeper;
//! - [`hover`] — the hover docs card: Ctrl/Cmd+hover over a symbol asks
//!   the language servers for its docs, and the root raises a card
//!   beside the mouse with them;
//! - [`view`] — the elements: header, banner, panes, diff annotations;
//! - [`delegates`] — the sidebar lists' delegates and row types.

mod chunks;
mod comments;
mod delegates;
mod find;
mod hover;
mod peek;
mod session;
mod view;

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, IntoElement, Render,
    Subscription, WeakEntity, Window,
    base::{NavMotion, NavStackState},
    component::{
        diff::{DiffFile, DiffMode, DiffSpanHighlight, DiffState},
        input::{InputEvent, InputState},
        list::ListState,
    },
};
use rediff_core::{SplitChunk, observer::SplitEvent};

use crate::{
    app::RediffApp,
    settings::DiffModePref,
    worker::{self, CancelToken, ReviewTarget, WorkerHandle},
};

// The page's own actions: the composer's save key, the find bar's
// opening, the diff's change jumps, and the running split's cancel.
// The save binding is registered with the page and handled on the
// composer itself — local to the comment; the other four are bound at
// the app level and handled at the root, which knows which page is on
// top.
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(
        review,
        [
            SaveComment,
            FindInDiff,
            NextChange,
            PreviousChange,
            CancelSplit
        ]
    );
}
pub use actions::{CancelSplit, FindInDiff, NextChange, PreviousChange, SaveComment};

use comments::DraftComment;
use delegates::{ChunkListDelegate, FileListDelegate};
use find::Find;
use view::render;

/// The Review screen's state. `loading` and `outdated` are independent
/// session flags; the two pane-collapse toggles are independent UI
/// state — none of them bundles into a single mode.
#[expect(clippy::struct_excessive_bools)]
pub struct ReviewScreen {
    /// Toasts reach the root through it.
    weak: Option<WeakEntity<RediffApp>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    /// Set by the root right after construction; the sidebar delegates'
    /// row clicks come back through it.
    weak_self: Option<WeakEntity<Self>>,
    window_handle: AnyWindowHandle,
    worker: WorkerHandle,
    /// Stamps the dispatched job; a superseded result is ignored.
    generation: u64,
    /// The running dispatch's cancel token: the CANCEL button and ESC
    /// fire it, the worker aborts the split with it. `None` outside a
    /// dispatch.
    cancel: Option<CancelToken>,
    /// The diff mode last applied to the state: the persisted style
    /// preference resolved against the installed chunk's files, picked
    /// up again while the page is covered.
    diff_mode: DiffMode,

    /// The main repo root — the watcher fingerprints against it.
    repo_root: PathBuf,
    /// What this session reviews: the staged index or a branch.
    pub target: ReviewTarget,
    /// The header breadcrumb the worker named; `None` while the review
    /// runs.
    description: Option<worker::ReviewDescription>,
    /// The loading state takes the page while a dispatch runs. Read from
    /// outside (the Project screen's duplicate-click guard).
    pub loading: bool,
    /// A failed dispatch's message: the center pane renders it with a
    /// retry instead of falling through to an empty state. Mutually
    /// exclusive with `loading` — a dispatch in flight clears it.
    failed: Option<String>,
    /// The last progress event the running dispatch's split reported:
    /// the page's loading line reads it. `None` until the first event of
    /// the dispatch arrives.
    last_event: Option<SplitEvent>,
    /// The split chunks, in review order — `None` until the first
    /// result lands.
    chunks: Option<Vec<SplitChunk>>,
    selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    last_installed_chunk: usize,
    /// The repo-state fingerprint the split ran on: the branch tip SHA
    /// or the working tree digest the worker named with its result.
    /// `None` until the first result lands — or when the fingerprint
    /// could not be determined, which leaves the review unwatched.
    fingerprint: Option<String>,
    /// The repository moved under the session since the split ran: the
    /// diff on screen is outdated. The banner stays until the reviewer
    /// re-splits or leaves the page.
    outdated: bool,
    /// The file whose whole contents currently replace the chunk diff,
    /// unfolded; `None` while the folded diff shows.
    revealed_file: Option<String>,
    /// The span a same-file go-to-definition jumped to and marked —
    /// the definition's own bytes on its line, until the next jump
    /// replaces it or a new chunk installs. See [`peek`].
    jump_highlight: Option<DiffSpanHighlight>,
    /// The file whose copy control is showing the "Copied" bubble: the
    /// control's click sets it, a timer clears it — a newer copy
    /// supersedes it.
    copied_file: Option<String>,
    diff_state: Entity<DiffState>,
    /// The review's comments: one per diff position, spanning every
    /// chunk of the split — and every change lands on disk in the
    /// review's comments file, so closing the app keeps them and
    /// reopening the same review reads them back.
    comments: Vec<crate::comments::DiffComment>,
    /// The file the comments ride: derived from the repo and the target
    /// when the review starts, written on every change. `None` while the
    /// identity is unknown or the platform has no data directory —
    /// comments then live in memory alone.
    comment_path: Option<PathBuf>,
    /// The open inline composer: at most one position being commented;
    /// the view draws its box beneath that line.
    draft: Option<DraftComment>,
    chunks_list: Option<Entity<ListState<ChunkListDelegate>>>,
    files_list: Option<Entity<ListState<FileListDelegate>>>,
    /// The files pane starts collapsed; its toggle opens it.
    pub files_collapsed: bool,
    pub chunks_collapsed: bool,
    /// The files whose detail card is open below their diff header. The
    /// header's info toggle drives it; the view builds each card's
    /// content from the parsed files at render time. Cleared when a new
    /// chunk installs — `set_files` resets expansion for the same
    /// reason.
    expanded_files: HashSet<String>,
    /// Subscriptions to the sidebar lists; replaced with the lists.
    chunk_sub: Option<Subscription>,
    files_sub: Option<Subscription>,
    /// The topbar's search input, owned here so typing filters this
    /// screen's chunk list. `None` only while the window handle refused
    /// a creation at birth. Read by the root during its render.
    pub(crate) search: Option<Entity<InputState>>,
    /// The standing chunk query, lowercased and trimmed.
    chunk_query: String,
    /// The search input's subscription; kept alive for the screen's
    /// lifetime — dropping it detaches the wiring.
    #[expect(dead_code)]
    search_sub: Option<Subscription>,
    /// The open find bar over the installed diff, if any — `None` while
    /// the bar is closed. See [`find`].
    find: Option<Find>,
    /// The peek sheets stacked on the window, top sheet last — the
    /// Ctrl/Cmd+click answers the reviewer travels through. See
    /// [`peek`].
    peek_sheets: Vec<Entity<peek::PeekSheetView>>,
    /// Stamps the peek dispatches; an answer lands only on the sheet
    /// whose request it carries, and only while that sheet stands on top.
    peek_generation: u64,
    /// Stamps the hover dispatches; an answer lands only while its stamp
    /// stands — a newer hover supersedes the query that raised it. See
    /// [`hover`].
    hover_generation: u64,
    /// The word the standing hover query asks for — file, one-based
    /// line, and the word itself — `None` while no query stands. The
    /// same word again neither re-dispatches nor re-stamps.
    hover_query: Option<(String, usize, String)>,
    /// The mouse's spot at the last hover dispatch, in the window's
    /// coordinates: the root's card lands beside it when the answer
    /// arrives.
    hover_anchor: gpui_kit::Point<gpui_kit::Pixels>,
    /// The span the standing hover query would underline — the word
    /// the pointer stands on, held back until the servers answer
    /// whether the symbol has a definition. See [`hover`].
    hover_pending_underline: Option<DiffSpanHighlight>,
    /// The underline the diff draws for the hovered symbol — the
    /// standing gesture's proof that the symbol is clickable. See
    /// [`hover`].
    hover_underline: Option<DiffSpanHighlight>,
    /// The peek sheet the standing hover gesture stands in — `None`
    /// while the gesture stands over the diff: the answer's underline
    /// routes to the home the query dispatched from. See [`hover`].
    hover_sheet: Option<Entity<peek::PeekSheetView>>,
}

impl ReviewScreen {
    // Eight positional handles is the shape every gpui screen
    // constructor grows to; a params struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        repo_root: PathBuf,
        target: ReviewTarget,
        diff_mode: DiffMode,
        cx: &mut Context<Self>,
    ) -> Self {
        // The diff state lives for the whole review session: one retained
        // entity, `set_files` on every chunk change.
        let diff_state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(diff_mode));
        // The composer's save key belongs to this page: the binding only
        // fires while the comment box holds the focus.
        cx.bind_keys([
            gpui_kit::KeyBinding::new("ctrl-enter", SaveComment, Some("CommentComposer")),
            gpui_kit::KeyBinding::new("cmd-enter", SaveComment, Some("CommentComposer")),
        ]);
        // The watcher rides the page from birth: it wakes, finds the page
        // not on top yet (the push comes right after), and starts asking
        // once the result gives it a baseline.
        Self::spawn_repo_watch(cx);
        // The topbar's search input, built through the window handle —
        // the page's constructor gets no window of its own. A refusal
        // (the window already gone) leaves the search absent; the
        // topbar then simply does not draw.
        let search = window_handle
            .update(cx, |_view, window, cx| {
                cx.new(|cx| {
                    let mut input = InputState::new(window, cx);
                    input.set_placeholder("Search chunks…", window, cx);
                    input
                })
            })
            .ok();
        let search_sub = search.as_ref().map(|search| {
            cx.subscribe(search, |screen, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    screen.on_search_changed(&input, cx);
                }
            })
        });
        Self {
            weak,
            stack,
            weak_self: None,
            window_handle,
            worker,
            repo_root,
            generation: 0,
            cancel: None,
            diff_mode,
            target,
            description: None,
            loading: true,
            failed: None,
            last_event: None,
            chunks: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            fingerprint: None,
            outdated: false,
            revealed_file: None,
            jump_highlight: None,
            copied_file: None,
            diff_state,
            comments: Vec::new(),
            comment_path: None,
            draft: None,
            chunks_list: None,
            files_list: None,
            files_collapsed: true,
            chunks_collapsed: false,
            expanded_files: HashSet::new(),
            chunk_sub: None,
            files_sub: None,
            search,
            chunk_query: String::new(),
            search_sub,
            find: None,
            peek_sheets: Vec::new(),
            peek_generation: 0,
            hover_generation: 0,
            hover_query: None,
            hover_anchor: gpui_kit::Point::new(gpui_kit::px(0.), gpui_kit::px(0.)),
            hover_pending_underline: None,
            hover_underline: None,
            hover_sheet: None,
        }
    }

    /// The `/` keybinding: put the cursor in the topbar search. Takes
    /// the window the action listener already holds — a
    /// `window_handle.update` round trip would re-enter `update_window`
    /// while key dispatch holds it, and fail with "window not found".
    /// (`&mut Window` is required by `FocusHandle::focus` — clippy's
    /// needless-pass-by-ref-mut false-positives through the temporary
    /// chain.)
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = self.search.clone() else {
            return;
        };
        search.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// The screen's own weak handle, set right after construction — the
    /// delegates need it before the first render.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// The header's back button: pop to the picker. The diff is no
    /// longer being watched, so the language servers stop — the
    /// splitters and the worktree stay for the next review of this
    /// project. The page underneath refreshes: the tree may have
    /// moved outside the app while this page was covered.
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        // The peek sheets are the review's — they go with the page.
        self.close_peek_sheets(cx);
        // So does the hover docs card standing over the diff.
        crate::app::clear_hover_card(self.weak.as_ref(), cx);
        // Fire-and-forget: the worker processes it in order, after any
        // split still in flight, and the servers restart lazily on
        // the next review.
        if !self.worker.send(worker::Job::StopLsp) {
            tracing::warn!("the review worker is gone — language servers stop at shutdown");
        }
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.pop(NavMotion::Immediate, cx);
            if let Some(project) = stack.current().cloned().and_then(|view| {
                view.downcast::<crate::screens::project::ProjectScreen>()
                    .ok()
            }) {
                project.update(cx, crate::screens::project::ProjectScreen::refresh_branches);
            }
        });
        cx.notify();
    }

    /// The CANCEL button or ESC over a running split: fire the
    /// dispatch's cancel token — the worker drops whatever the split
    /// waits on with the future — and take the trip home: the back
    /// button's own pop, the language servers' shutdown and all.
    pub fn cancel_split(&mut self, cx: &mut Context<Self>) {
        if !self.loading {
            return;
        }
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.go_back(cx);
    }
}

impl Render for ReviewScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The diff style may have changed in Settings while this page was
        // covered; pick the current setting up before rendering. Dynamic
        // resolves against the files standing in the state right now.
        let pref = crate::entity::read_weak(self.weak.as_ref(), cx, |root| root.ui.diff_mode);
        if let Some(pref) = pref {
            let mode = resolve_diff_style(pref, self.diff_state.read(cx).files());
            if self.diff_mode != mode {
                self.apply_diff_mode(mode, cx);
            }
        }
        render(self, cx)
    }
}

/// The diff style as it lands: the persisted preference resolved against
/// the chunk's files. Dynamic reads them — a chunk whose every file
/// carries only additions or only deletions renders unified, the missing
/// side would otherwise be a column of empty cells; anything mixed keeps
/// the split. An empty chunk stands at split, the default.
fn resolve_diff_style(pref: DiffModePref, files: &[DiffFile]) -> DiffMode {
    match pref {
        DiffModePref::Unified => DiffMode::Unified,
        DiffModePref::Split => DiffMode::Split,
        DiffModePref::Dynamic => {
            let pure = |file: &DiffFile| file.additions() == 0 || file.deletions() == 0;
            if !files.is_empty() && files.iter().all(pure) {
                DiffMode::Unified
            } else {
                DiffMode::Split
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::diff::DiffSide;

    use crate::chunk_display;

    use super::*;

    const ADDED: &str = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n\
--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n";
    const DELETED: &str = "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n\
--- a/gone.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n";
    const MIXED: &str = "diff --git a/old.txt b/old.txt\n--- a/old.txt\n+++ b/old.txt\n\
@@ -1,2 +1,2 @@\n-gone\n+here\n keep\n";

    fn parsed(diff: &str) -> Vec<DiffFile> {
        DiffFile::parse(diff).expect("the fixture parses")
    }

    #[test]
    fn dynamic_style_reads_the_chunk_s_own_mix() {
        let added = parsed(ADDED);
        let deleted = parsed(DELETED);
        let mixed = parsed(MIXED);
        // The fixtures carry what their names say.
        assert_eq!(added[0].additions(), 2);
        assert_eq!(added[0].deletions(), 0);
        assert_eq!(deleted[0].deletions(), 2);
        assert_eq!(deleted[0].additions(), 0);
        assert!(mixed[0].additions() > 0 && mixed[0].deletions() > 0);

        // A chunk of nothing but pure files lands unified.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &added),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &deleted),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(
                DiffModePref::Dynamic,
                &[added[0].clone(), deleted[0].clone()]
            ),
            DiffMode::Unified
        );
        // One mixed file keeps the whole chunk split.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[added[0].clone(), mixed[0].clone()]),
            DiffMode::Split
        );
        // An empty chunk stands at split, the default.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[]),
            DiffMode::Split
        );
        // The explicit styles stand as they are, whatever the files carry.
        assert_eq!(
            resolve_diff_style(DiffModePref::Split, &added),
            DiffMode::Split
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Unified, &mixed),
            DiffMode::Unified
        );
    }

    // The comment feature's end-to-end tests. They drive the real
    // screen — `install_chunk`, `select_chunk`, the store, the render —
    // over the worker's real synthesis pipeline: the creation path, the
    // round trip between chunks, and the close-and-reopen the store
    // exists for.

    /// Park the executor and draw the window a few times: layout settles
    /// over frames, and an annotation's card only exists once its row
    /// has been measured and drawn.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// A review screen on a window with `chunks` landed: every chunk's
    /// diff synthesized over `display` into its display files, the first
    /// chunk installed — what the review outcome produces, minus the
    /// dispatch. Everything downstream is real: `install_chunk`,
    /// `select_chunk`, the store, the render.
    fn review_over<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        mode: DiffMode,
        display: &str,
        chunks: &[String],
    ) -> (Entity<ReviewScreen>, &'a mut gpui_kit::VisualTestContext) {
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let (screen, cx) = cx.add_window_view({
            move |window, cx| {
                ReviewScreen::new(
                    None,
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    PathBuf::from("."),
                    ReviewTarget::WorkingTree,
                    mode,
                    cx,
                )
            }
        });
        // The screen's own weak handle, set right after construction like
        // the picker does — every UI handler reaches the screen through it.
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));
        screen.update(cx, |screen, cx| {
            screen.loading = false;
            screen.chunks = Some(
                chunks
                    .iter()
                    .enumerate()
                    .map(|(ix, diff)| SplitChunk {
                        title: format!("chunk {ix}"),
                        diff: diff.clone(),
                        hunk_ids: vec![0],
                        test_hunks: Vec::new(),
                    })
                    .collect(),
            );
            let _ = display;
            screen.install_chunk(cx);
        });
        settle(cx);
        (screen, cx)
    }

    /// The page underneath a review on the test stack: the pop's
    /// landing spot, as the project screen stands under a real review.
    struct UnderPage;

    impl Render for UnderPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui_kit::div()
        }
    }

    /// A review screen with a dispatch in flight: the spinner takes the
    /// page and the screen carries the cancel token a live dispatch
    /// would — the state `start` leaves the screen in until the worker
    /// answers. The page underneath is the pop's landing spot.
    fn loading_over(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        Entity<ReviewScreen>,
        &mut gpui_kit::VisualTestContext,
        CancelToken,
    ) {
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let under = cx.new(|_| UnderPage);
        stack.update(cx, |stack, cx| {
            stack.push(under, NavMotion::Immediate, cx);
        });
        let view_stack = stack.clone();
        let (screen, cx) = cx.add_window_view({
            move |window, cx| {
                ReviewScreen::new(
                    None,
                    view_stack,
                    window.window_handle(),
                    worker,
                    PathBuf::from("."),
                    ReviewTarget::WorkingTree,
                    DiffMode::Unified,
                    cx,
                )
            }
        });
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));
        // The review rides the stack like the real push does: the
        // pop's trip home is what the cancel test measures.
        stack.update(cx, |stack, cx| {
            stack.push(screen.clone(), NavMotion::Immediate, cx);
        });
        let cancel = CancelToken::new();
        screen.update(cx, |screen, _| {
            screen.loading = true;
            screen.cancel = Some(cancel.clone());
        });
        (screen, cx, cancel)
    }

    /// The baseline: one file, a replacement hunk per chunk, unified.
    /// The comment renders in its own chunk, folds away in the other
    /// one — and stands again once the reviewer comes back.
    #[gpui_kit::test]
    fn a_saved_comment_survives_a_chunk_round_trip(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the saved comment renders under its line in its own chunk"
        );
        // Away to the other chunk: the comment's line folds there with
        // everything outside this chunk's hunks — the card must be gone.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 1, "the trip to chunk B installed");
        assert!(
            cx.debug_bounds("comment-card").is_none(),
            "the comment folds away in the chunk that does not show its line"
        );
        // And back — the comment stands again under its line.
        screen.update(cx, |screen, cx| screen.select_chunk(0, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 0, "the trip back installed chunk A");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the comment survives the round trip between chunks"
        );
    }

    /// The creation path end to end: the composer opens over the line,
    /// the reviewer types with real key events, Ctrl+Enter saves — the
    /// text must reach the store through the binding, the composer must
    /// close, and the card must render in its place.
    #[gpui_kit::test]
    fn typed_text_reaches_the_store_through_the_composer(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        // The reviewer points at the changed line: the composer opens
        // where the add button would have opened it.
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.start_comment("f.txt".to_owned(), DiffSide::Modified, 10, 10, window, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-composer").is_some(),
            "the composer renders beneath the line"
        );
        // Real typing: the keystrokes must land in the box.
        cx.simulate_input("check this");
        let typed = cx.update(|_window, cx| {
            screen
                .read(cx)
                .draft
                .as_ref()
                .map(|draft| draft.input.read(cx).value().to_string())
        });
        assert_eq!(
            typed.as_deref(),
            Some("check this"),
            "the keystrokes reach the box"
        );
        // Ctrl+Enter saves — the page's binding, the composer's handler,
        // the store.
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        let stored = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(stored.len(), 1, "Ctrl+Enter saved the comment");
        assert_eq!(
            stored[0].text, "check this",
            "the saved text is the typed text"
        );
        assert_eq!(stored[0].start, 10);
        assert_eq!(stored[0].end, 10);
        let draft_gone = cx.update(|_window, cx| screen.read(cx).draft.is_none());
        assert!(draft_gone, "the composer closed after the save");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the card renders in place of the composer"
        );
    }

    /// The topbar query filters the chunk list by title: row 0 of the
    /// filtered set is the first matching chunk, not stack index 0.
    #[gpui_kit::test]
    fn the_topbar_query_filters_the_chunk_list(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            screen.chunk_query = "chunk 1".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Row 0 under the query is chunk 1.
            screen.select_chunk(0, cx);
        });
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 1, "the query's row 0 installed chunk 1");
    }

    /// The reviewer's exact complaint as a test: write a comment, close
    /// the app, reopen the same review — the comment must be back. The
    /// comments file is injected so the test never touches the
    /// machine's real data directory; the file's derivation is tested
    /// in `comments`.
    #[gpui_kit::test]
    fn a_comment_survives_closing_and_reopening_the_review(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("comments.json");
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");

        // The first session: the comment is saved — and it lands on disk.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            &[first.clone(), second.clone()],
        );
        screen.update(cx, |screen, _| screen.comment_path = Some(file.clone()));
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        let written = cx.update(|_window, _cx| {
            std::fs::read_to_string(&file).expect("the save wrote the file")
        });
        assert!(
            written.contains("check this"),
            "the comment is on disk: {written}"
        );

        // The second session: a fresh screen over the same file reads
        // the store back.
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, _| screen.comment_path = Some(file));
        screen.update(cx, |screen, _| screen.read_stored_comments());
        let loaded = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(loaded.len(), 1, "the reopened review carries the comment");
        assert_eq!(loaded[0].path, "f.txt");
        assert_eq!(loaded[0].side, DiffSide::Modified);
        assert_eq!(loaded[0].start, 10);
        assert_eq!(loaded[0].end, 10);
        assert_eq!(loaded[0].text, "check this");
    }

    /// The find bar's current match index — `usize::MAX` while the bar
    /// is closed.
    fn find_current(screen: &Entity<ReviewScreen>, cx: &mut gpui_kit::VisualTestContext) -> usize {
        cx.update(|_window, cx| {
            screen
                .read(cx)
                .find
                .as_ref()
                .map_or(usize::MAX, |find| find.current)
        })
    }

    /// The find bar's match count — 0 while the bar is closed.
    fn find_matches_len(
        screen: &Entity<ReviewScreen>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> usize {
        cx.update(|_window, cx| {
            screen
                .read(cx)
                .find
                .as_ref()
                .map_or(0, |find| find.matches.len())
        })
    }

    /// The find bar end to end: opening it focuses the input, typing
    /// scans the installed diff, the step keys walk the matches with
    /// wraparound, and ESC closes the bar.
    #[gpui_kit::test]
    fn the_find_bar_scans_steps_and_closes(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);

        // The root routes Ctrl/Cmd+F to `start_find`; the test calls the
        // method the handler calls.
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| screen.start_find(window, cx));
        });
        settle(cx);

        // Typing scans the installed chunk: the hunk's context lines
        // repeat "line 1" across the change.
        cx.simulate_input("line 1");
        let len = find_matches_len(&screen, cx);
        assert!(len >= 2, "the query scans several matches: {len}");

        // Enter in the input steps the matches — the bar's capture, not
        // the input's own handling: next advances, previous walks back,
        // and previous from the first wraps to the last.
        cx.simulate_keystrokes("enter");
        assert_eq!(find_current(&screen, cx), 1, "Enter steps the match");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(find_current(&screen, cx), 0, "Shift+Enter walks back");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(
            find_current(&screen, cx),
            len - 1,
            "previous wraps to the last match"
        );

        // ESC closes the bar while its input holds focus.
        let closed =
            cx.update(|window, cx| screen.update(cx, |screen, cx| screen.escape_find(window, cx)));
        assert!(closed, "ESC closes the find bar");
        assert_eq!(find_current(&screen, cx), usize::MAX, "the bar is gone");
    }

    /// The bar's matches belong to the installed diff: switching chunks
    /// rescans under the standing query. The first chunk's marker is
    /// absent from the second's diff — the bar counts no results.
    #[gpui_kit::test]
    fn the_find_bar_rescans_when_the_chunk_switches(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| screen.start_find(window, cx));
        });
        settle(cx);
        cx.simulate_input("TEN");
        assert_eq!(find_matches_len(&screen, cx), 1, "the marker matches once");

        // Away to the second chunk: its diff carries no TEN.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            1,
            "the trip installed the second chunk"
        );
        assert_eq!(find_matches_len(&screen, cx), 0, "the rescan finds nothing");
    }

    /// Arrow steps over the chunks sidebar — what the root's capture
    /// routes while the search or the root handle holds focus: the
    /// stepped chunk installs immediately, clamped at both ends.
    #[gpui_kit::test]
    fn arrow_steps_install_chunks_through_the_sidebar(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);

        screen.update(cx, |screen, cx| screen.navigate_chunks(true, cx));
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).selected_chunk),
            1,
            "the step lands on the next chunk"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            1,
            "the stepped chunk installs"
        );

        // Clamped at the last row: it stays put.
        screen.update(cx, |screen, cx| screen.navigate_chunks(true, cx));
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 1);

        // And back down.
        screen.update(cx, |screen, cx| screen.navigate_chunks(false, cx));
        assert_eq!(cx.update(|_window, cx| screen.read(cx).selected_chunk), 0);
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).last_installed_chunk),
            0,
            "the trip back installs the first chunk"
        );
    }

    /// The topbar query reaches the diff's own text: content and paths
    /// (which ride in the diff's headers) match like titles do.
    #[gpui_kit::test]
    fn the_topbar_query_reaches_diff_content(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            // Content, case-folded.
            screen.chunk_query = "ten".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0]);
            screen.chunk_query = "hundred".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![1]);
            // Paths: both chunks' diffs carry f.txt.
            screen.chunk_query = "f.txt".to_owned();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0, 1]);
            screen.chunk_query = String::new();
            assert_eq!(screen.searchable_chunk_indices(cx), vec![0, 1]);
        });
    }

    /// The loading pane stands its way out: while the split runs, the
    /// spinner carries the Cancel button under the progress line.
    #[gpui_kit::test]
    fn the_loading_pane_draws_the_cancel_button(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (_screen, cx, _cancel) = loading_over(cx);
        settle(cx);
        assert!(
            cx.debug_bounds("cancel-split").is_some(),
            "the running split draws its Cancel button under the progress line"
        );
    }

    /// The cancel trip: the dispatch's token fires — the worker aborts
    /// the split with it — and the page pops home, the back button's
    /// own trip, landing on the page underneath.
    #[gpui_kit::test]
    fn cancel_split_fires_the_token_and_pops_home(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (screen, cx, cancel) = loading_over(cx);
        screen.update(cx, ReviewScreen::cancel_split);
        assert!(cancel.is_cancelled(), "the dispatch's cancel token fired");
        let stack = cx.update(|_window, cx| screen.read(cx).stack.clone());
        let on_under = cx.update(|_window, cx| {
            stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<UnderPage>().is_ok())
        });
        assert!(on_under, "the page went home to the one underneath");
    }

    /// The guard: a review that is not splitting cancels nothing — the
    /// button and ESC only ever reach a running dispatch.
    #[gpui_kit::test]
    fn a_finished_review_cancels_nothing(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (screen, cx, cancel) = loading_over(cx);
        screen.update(cx, |screen, _| screen.loading = false);
        screen.update(cx, ReviewScreen::cancel_split);
        assert!(!cancel.is_cancelled(), "the token stands un-fired");
        let stack = cx.update(|_window, cx| screen.read(cx).stack.clone());
        let still_review = cx.update(|_window, cx| {
            stack
                .read(cx)
                .current()
                .cloned()
                .is_some_and(|view| view.downcast::<ReviewScreen>().is_ok())
        });
        assert!(still_review, "the page did not move");
    }
}
